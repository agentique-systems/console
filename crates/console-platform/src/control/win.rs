//! Windows: console control events (spec §6.7, §11.4).
//!
//! `SetConsoleCtrlHandler` registers a routine that Windows calls on a **new thread** for
//! every event. For `CTRL_C_EVENT` and `CTRL_BREAK_EVENT` the routine's return value says
//! whether the event was handled. For `CTRL_CLOSE_EVENT`, `CTRL_LOGOFF_EVENT`, and
//! `CTRL_SHUTDOWN_EVENT` the process is terminated when the routine returns, or after the
//! system's timeout, so the routine has to block for as long as the application needs.
//!
//! How this module uses that:
//!
//! * **The routine is registered once per process and never removed.** While no
//!   [`ControlHandler`](super::ControlHandler) is alive it returns `FALSE` at once, which is
//!   what Windows does with an event that no routine handles: the next routine is asked, and
//!   in the end the default one, which exits the process. "Dropping restores the previous
//!   behaviour" therefore needs no call to `SetConsoleCtrlHandler`, and that matters: removal
//!   would have to be safe while one of Windows' threads is inside the routine, blocked for a
//!   `Close` (the documented way to use it), from any thread, including the delivery thread.
//! * **Every routine thread hands its event to one delivery thread** and waits until the
//!   callback has returned. That makes delivery serial and ordered by arrival, and it keeps
//!   the blocking contract of `Close`: the routine returns only after the callback did.
//! * A process without a console never gets an event. Registering the routine still succeeds
//!   there.
//!
//! The process attribute "ignore Ctrl-C" is not touched: see the parent module.

use std::io;
use std::sync::mpsc;
use std::sync::{Mutex, PoisonError};

use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows::core::BOOL;

use super::ControlEvent;
use crate::dirs::win::io_error;

/// One event on its way from a routine thread to the delivery thread.
struct Delivery {
    event: ControlEvent,
    /// Tells the routine thread that the callback has returned. Dropped without a message
    /// when no handler was installed any more.
    done: mpsc::SyncSender<()>,
}

/// The queue of the delivery thread; `None` until the first handler is installed. From then
/// on the routine is registered and the thread runs, for the life of the process.
static QUEUE: Mutex<Option<mpsc::Sender<Delivery>>> = Mutex::new(None);

/// What [`install`] did. Nothing has to be undone on Windows: see the module documentation.
#[derive(Debug)]
pub(super) struct Installed;

impl Installed {
    /// Restores the previous behaviour: the routine declines every event once the callback
    /// slot is empty, which the caller does next.
    pub(super) fn restore(&mut self) {}
}

/// Makes sure that the delivery thread runs and that the routine is registered.
pub(super) fn install() -> io::Result<Installed> {
    let mut queue = QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
    if queue.is_none() {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("console-control".to_owned())
            .spawn(move || deliver(&receiver))?;
        // Holding `QUEUE` across this call cannot deadlock with `routine`: the routine is not
        // registered before the call succeeds, and the call is never made again afterwards.
        // If the call fails, `sender` is dropped and the delivery thread ends.
        // SAFETY: `routine` is a function with the signature Windows expects, it stays valid
        // for the life of the process, and it never unwinds.
        unsafe { SetConsoleCtrlHandler(Some(routine), true) }.map_err(io_error)?;
        *queue = Some(sender);
    }
    Ok(Installed)
}

/// The delivery thread: runs the callback for one event at a time, in order of arrival.
fn deliver(queue: &mpsc::Receiver<Delivery>) {
    for delivery in queue {
        if super::dispatch(delivery.event) {
            // The buffer has room for this one message, so the send never blocks. The routine
            // thread is waiting for it.
            let _ = delivery.done.send(());
        }
        // Otherwise `done` is dropped, which tells the routine that nobody took the event.
    }
}

/// Maps a `dwCtrlType` to an event. `None` for values this module does not know.
fn event_for(ctrl_type: u32) -> Option<ControlEvent> {
    match ctrl_type {
        CTRL_C_EVENT => Some(ControlEvent::Interrupt),
        CTRL_BREAK_EVENT => Some(ControlEvent::Break),
        CTRL_CLOSE_EVENT => Some(ControlEvent::Close),
        CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => Some(ControlEvent::Terminate),
        _ => None,
    }
}

/// The `HandlerRoutine`. Windows calls it on a thread of its own for every event.
///
/// Returns `TRUE` (handled) for Ctrl-C and Ctrl-Break that the callback received. Returns
/// `FALSE` in every other case: when no handler is installed, so that the event takes the
/// course it would take without this module; and after a `Close`, logoff, or shutdown has
/// been delivered, where the return value only decides whether older routines are asked as
/// well before the process ends.
extern "system" fn routine(ctrl_type: u32) -> BOOL {
    let Some(event) = event_for(ctrl_type) else { return BOOL::from(false) };
    let Some(finished) = enqueue(event) else { return BOOL::from(false) };
    // Blocks until the callback has returned. For `Close` and `Terminate` this is what keeps
    // the process alive while the application shuts down.
    let delivered = finished.recv().is_ok();
    let handled = delivered && matches!(event, ControlEvent::Interrupt | ControlEvent::Break);
    BOOL::from(handled)
}

/// Queues `event` for the delivery thread. The returned channel yields a message when the
/// callback has returned, and closes without one when no handler took the event. `None` when
/// no handler is installed.
fn enqueue(event: ControlEvent) -> Option<mpsc::Receiver<()>> {
    // Decline at once when nothing is installed, without waiting for the delivery thread: it
    // may be busy with a callback of a handler that has been dropped since.
    if !super::is_installed() {
        return None;
    }
    let queue = QUEUE.lock().unwrap_or_else(PoisonError::into_inner).clone()?;
    let (done, finished) = mpsc::sync_channel(1);
    queue.send(Delivery { event, done }).ok()?;
    Some(finished)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::super::ControlHandler;
    use super::super::tests::exclusive;
    use super::*;

    #[test]
    fn control_types_map_to_events() {
        assert_eq!(event_for(CTRL_C_EVENT), Some(ControlEvent::Interrupt));
        assert_eq!(event_for(CTRL_BREAK_EVENT), Some(ControlEvent::Break));
        assert_eq!(event_for(CTRL_CLOSE_EVENT), Some(ControlEvent::Close));
        assert_eq!(event_for(CTRL_LOGOFF_EVENT), Some(ControlEvent::Terminate));
        assert_eq!(event_for(CTRL_SHUTDOWN_EVENT), Some(ControlEvent::Terminate));
        for unknown in [3, 4, 7, u32::MAX] {
            assert_eq!(event_for(unknown), None);
        }
    }

    // The tests below call the routine directly, as Windows would on a thread of its own.
    // No console control event is generated anywhere in this file.

    #[test]
    fn the_routine_declines_everything_while_no_handler_is_installed() {
        let _exclusive = exclusive();
        for ctrl_type in 0..8 {
            assert!(!routine(ctrl_type).as_bool(), "{ctrl_type}");
        }
        // Also after a handler has come and gone, when the routine is really registered.
        drop(ControlHandler::install(|_| {}).expect("install"));
        for ctrl_type in 0..8 {
            assert!(!routine(ctrl_type).as_bool(), "{ctrl_type}");
        }
    }

    #[test]
    fn interrupt_and_break_are_handled_and_the_rest_is_passed_on() {
        let _exclusive = exclusive();
        let (sender, receiver) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            let _ = sender.send((event, std::thread::current().name().map(str::to_owned)));
        })
        .expect("install");
        let run = |ctrl_type| std::thread::spawn(move || routine(ctrl_type).as_bool()).join();
        assert_eq!(run(CTRL_C_EVENT).ok(), Some(true));
        assert_eq!(run(CTRL_BREAK_EVENT).ok(), Some(true));
        assert_eq!(run(CTRL_CLOSE_EVENT).ok(), Some(false));
        assert_eq!(run(CTRL_LOGOFF_EVENT).ok(), Some(false));
        assert_eq!(run(CTRL_SHUTDOWN_EVENT).ok(), Some(false));
        assert_eq!(run(4).ok(), Some(false));
        drop(handler);

        let seen: Vec<_> = receiver.iter().collect();
        let events: Vec<_> = seen.iter().map(|(event, _)| *event).collect();
        assert_eq!(
            events,
            [
                ControlEvent::Interrupt,
                ControlEvent::Break,
                ControlEvent::Close,
                ControlEvent::Terminate,
                ControlEvent::Terminate,
            ]
        );
        // Always the delivery thread: never the routine's thread, never the installer's.
        assert!(seen.iter().all(|(_, thread)| thread.as_deref() == Some("console-control")));
    }

    /// What `Close` relies on: the routine does not return before the callback has.
    #[test]
    fn the_routine_returns_only_after_the_callback() {
        let _exclusive = exclusive();
        const CALLBACK_TIME: Duration = Duration::from_millis(300);
        let finished = Arc::new(AtomicBool::new(false));
        let in_callback = Arc::clone(&finished);
        let handler = ControlHandler::install(move |_| {
            std::thread::sleep(CALLBACK_TIME);
            in_callback.store(true, Ordering::SeqCst);
        })
        .expect("install");
        let handled = std::thread::spawn(|| routine(CTRL_CLOSE_EVENT).as_bool()).join();
        assert!(finished.load(Ordering::SeqCst), "the routine returned before the callback");
        assert_eq!(handled.ok(), Some(false));
        drop(handler);
    }

    /// Events that arrive while the callback is busy wait their turn and keep their order.
    #[test]
    fn a_burst_is_delivered_serially_in_order_of_arrival() {
        let _exclusive = exclusive();
        let (sender, receiver) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let busy = Arc::new(AtomicBool::new(false));
        let overlapped = Arc::new(AtomicBool::new(false));
        let (in_callback, saw_overlap) = (Arc::clone(&busy), Arc::clone(&overlapped));
        let handler = ControlHandler::install(move |event| {
            if in_callback.swap(true, Ordering::SeqCst) {
                saw_overlap.store(true, Ordering::SeqCst);
            }
            // The first callback stays busy until the whole burst has arrived.
            let _ = gate.lock().unwrap_or_else(PoisonError::into_inner).recv();
            in_callback.store(false, Ordering::SeqCst);
            let _ = sender.send(event);
        })
        .expect("install");
        let burst = [
            ControlEvent::Break,
            ControlEvent::Interrupt,
            ControlEvent::Interrupt,
            ControlEvent::Break,
            ControlEvent::Close,
            ControlEvent::Terminate,
            ControlEvent::Interrupt,
        ];
        // The part of the routine that fixes the order, in a known order.
        let waiting: Vec<_> = burst.iter().map(|&event| enqueue(event).expect("queued")).collect();
        assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err(), "delivered early");
        drop(release); // every callback now passes the gate
        for finished in waiting {
            assert_eq!(finished.recv().ok(), Some(()), "every event is delivered");
        }
        drop(handler);
        assert_eq!(receiver.iter().collect::<Vec<_>>(), burst, "none dropped, none reordered");
        assert!(!overlapped.load(Ordering::SeqCst), "two callbacks ran at once");
    }

    /// Events still queued when the handler is dropped are declined, not delivered late.
    #[test]
    fn queued_events_are_declined_when_the_handler_is_dropped() {
        let _exclusive = exclusive();
        let (entered, has_entered) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let handler = ControlHandler::install(move |event| {
            let _ = entered.send(event);
            let _ = gate.lock().unwrap_or_else(PoisonError::into_inner).recv();
        })
        .expect("install");
        let first = enqueue(ControlEvent::Break).expect("queued");
        assert_eq!(has_entered.recv().ok(), Some(ControlEvent::Break));
        let second = enqueue(ControlEvent::Interrupt).expect("queued");
        drop(handler); // while the first callback is still running
        assert!(enqueue(ControlEvent::Break).is_none(), "nothing is installed any more");
        drop(release);
        assert_eq!(first.recv().ok(), Some(()), "the running callback finished normally");
        assert!(second.recv().is_err(), "the queued event was declined");
        assert!(has_entered.recv().is_err(), "the callback did not run again");
    }
}
