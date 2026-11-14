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
//! * **The routine keeps its position in the chain.** Windows asks the routines in reverse
//!   order of registration. The position of this one is fixed by the first install; a
//!   routine that other code registers later is asked before it, also on behalf of a
//!   `ControlHandler` that is installed after that.
//! * **Every routine thread hands its event to one delivery thread** and waits until the
//!   callback has returned. That makes delivery serial and ordered by arrival, and it keeps
//!   the blocking contract of `Close`: the routine returns only after the callback did.
//! * **There is one delivery thread for the process, and it never ends.** A callback that
//!   never returns therefore stalls delivery for good, also for every handler that is
//!   installed later: the thread stays inside the old callback (a dropped handler's call
//!   that has begun runs to its end; a thread cannot be taken out of foreign code). What
//!   still works then: events of a handler are declined when the queue is full and when the
//!   handler is dropped, both without the delivery thread. So the only routine thread that
//!   waits for good is the one whose event the callback is busy with, and Windows' own
//!   limit for `Close` applies as ever.
//! * **The queue is bounded** ([`QUEUE_CAPACITY`]). Every waiting event is a blocked thread
//!   that Windows created; behind a callback that does not return they would pile up without
//!   limit. An event that finds the queue full is declined (`FALSE`), like an event without a
//!   handler.
//! * **An event belongs to the handler it arrived under** (its generation). When that
//!   handler is dropped, its waiting events are taken out of the queue and declined at once,
//!   by the dropping thread, so that this also works behind a callback that never returns.
//!   An event is never delivered to a handler that was installed later.
//! * A process without a console never gets an event. Registering the routine still succeeds
//!   there.
//!
//! The process attribute "ignore Ctrl-C" is not touched: see the parent module.

use std::collections::VecDeque;
use std::io;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows::core::BOOL;

use super::{Callback, ControlEvent};
use crate::dirs::win::io_error;

/// How many events may wait for the callback, not counting the one it is busy with. A real
/// console produces a handful at most (a key held down, then the window closed); every
/// further one is declined.
pub(super) const QUEUE_CAPACITY: usize = 16;

/// One event on its way from a routine thread to the delivery thread.
struct Delivery {
    event: ControlEvent,
    /// The handler that was installed when the event arrived.
    generation: u64,
    /// Tells the routine thread that the callback has returned. Dropped without a message
    /// when the event is declined.
    done: mpsc::SyncSender<()>,
}

/// The events that wait for the delivery thread, oldest first.
static WAITING: Mutex<VecDeque<Delivery>> = Mutex::new(VecDeque::new());

/// Signalled when an event is added to [`WAITING`].
static ARRIVED: Condvar = Condvar::new();

/// What has been set up in this process, once and for good.
struct Setup {
    /// The delivery thread runs.
    thread: bool,
    /// The routine is registered.
    routine: bool,
}

static SETUP: Mutex<Setup> = Mutex::new(Setup { thread: false, routine: false });

/// Locks [`WAITING`]. Lock order: `WAITING` before the handler slot of the parent module,
/// never the other way round.
fn waiting() -> MutexGuard<'static, VecDeque<Delivery>> {
    WAITING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What [`install`] did: which handler the queued events have to belong to.
#[derive(Debug)]
pub(super) struct Installed {
    generation: u64,
}

impl Installed {
    /// Restores the previous behaviour. From here on the routine declines every event, and
    /// the events that still wait for this handler are declined now: dropping their `done`
    /// end wakes their routine threads, which return `FALSE`.
    pub(super) fn restore(&mut self) {
        // First the slot: an event that arrives from now on finds no handler.
        super::uninstall_callback();
        // `enqueue` reads the slot while it holds `WAITING`, so every event of this
        // generation is in the queue by the time this thread has the lock.
        let declined: VecDeque<Delivery> = {
            let mut waiting = waiting();
            let (declined, kept): (VecDeque<Delivery>, VecDeque<Delivery>) =
                waiting.drain(..).partition(|delivery| delivery.generation == self.generation);
            *waiting = kept;
            declined
        };
        drop(declined);
    }
}

/// Makes sure that the delivery thread runs and that the routine is registered. The callback
/// is not needed here: the delivery thread asks the parent module for it, by generation.
pub(super) fn install(generation: u64, _callback: Arc<Callback>) -> io::Result<Installed> {
    let mut setup = SETUP.lock().unwrap_or_else(PoisonError::into_inner);
    if !setup.thread {
        std::thread::Builder::new().name("console-control".to_owned()).spawn(deliver)?;
        setup.thread = true;
    }
    if !setup.routine {
        // Holding `SETUP` across this call cannot deadlock with `routine`, which never takes
        // that lock.
        // SAFETY: `routine` is a function with the signature Windows expects, it stays valid
        // for the life of the process, and it never unwinds.
        unsafe { SetConsoleCtrlHandler(Some(routine), true) }.map_err(io_error)?;
        setup.routine = true;
    }
    Ok(Installed { generation })
}

/// The delivery thread: runs the callback for one event at a time, in order of arrival.
///
/// It is the only one in the process and it never ends. While it is inside a callback,
/// nothing else is delivered: a callback that never returns stalls every later event, also
/// those of handlers that are installed afterwards (see the module documentation).
fn deliver() {
    loop {
        let delivery = {
            let mut waiting = waiting();
            loop {
                if let Some(delivery) = waiting.pop_front() {
                    break delivery;
                }
                waiting = ARRIVED.wait(waiting).unwrap_or_else(PoisonError::into_inner);
            }
        };
        // No lock is held from here on. The event is delivered only to the handler it
        // arrived under; if that one is gone, `done` is dropped, which declines the event.
        if let Some(callback) = super::live_callback(delivery.generation) {
            super::run(callback, delivery.event);
            // The buffer has room for this one message, so the send never blocks. The routine
            // thread is waiting for it.
            let _ = delivery.done.send(());
        }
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
/// `FALSE` in every other case: when the event is declined (no handler, a full queue, a
/// handler dropped while the event waited), so that the event takes the course it would take
/// without this module; and after a `Close`, logoff, or shutdown has been delivered, where
/// the return value only decides whether older routines are asked as well before the process
/// ends.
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
/// callback has returned, and closes without one when the event is declined later. `None`
/// when it is declined now: no handler is installed, or the queue is full.
fn enqueue(event: ControlEvent) -> Option<mpsc::Receiver<()>> {
    let (done, finished) = mpsc::sync_channel(1);
    let is_full = {
        let mut waiting = waiting();
        // Read under the queue's lock: see `Installed::restore`. Declining here, without
        // the delivery thread, also works while that thread is busy with a callback of a
        // handler that has been dropped since.
        let generation = super::live_generation()?;
        let is_full = waiting.len() >= QUEUE_CAPACITY;
        if !is_full {
            waiting.push_back(Delivery { event, generation, done });
        }
        is_full
    };
    if is_full {
        tracing::warn!(?event, capacity = QUEUE_CAPACITY, "control event queue full; declined");
        return None;
    }
    ARRIVED.notify_one();
    Some(finished)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::super::ControlHandler;
    use super::super::tests::exclusive;
    use super::*;

    /// Long enough for the delivery thread to do what it is not supposed to do.
    const SETTLE: Duration = Duration::from_millis(150);

    /// A callback that reports every event and then waits at a gate until the test opens it
    /// (by dropping `release`). Returns `(callback, entered, release)`.
    #[allow(clippy::type_complexity)]
    fn gated() -> (
        impl Fn(ControlEvent) + Send + Sync + 'static,
        mpsc::Receiver<ControlEvent>,
        mpsc::Sender<()>,
    ) {
        let (entered, has_entered) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let callback = move |event| {
            let _ = entered.send(event);
            let _ = gate.lock().unwrap_or_else(PoisonError::into_inner).recv();
        };
        (callback, has_entered, release)
    }

    /// Delivers `event` the way the routine does, and says whether the callback took it.
    fn deliver_now(event: ControlEvent) -> bool {
        enqueue(event).is_some_and(|finished| finished.recv().is_ok())
    }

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

        // The callback, and with it the sender, is gone: the iteration ends.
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
        assert!(!deliver_now(ControlEvent::Break), "nobody takes events after the drop");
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

    #[test]
    fn a_panicking_callback_is_contained() {
        let _exclusive = exclusive();
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        CALLS.store(0, Ordering::SeqCst);
        let handler = ControlHandler::install(|event| {
            if CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("deliberate panic in a control callback: {event:?}");
            }
        })
        .expect("install");
        assert!(deliver_now(ControlEvent::Break), "the panic does not escape");
        assert!(deliver_now(ControlEvent::Break), "and the handler keeps working");
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
        drop(handler);
    }

    /// The callback runs without a lock of this module: it can install, drop, and ask.
    #[test]
    fn the_callback_may_call_back_into_the_module() {
        let _exclusive = exclusive();
        let (sender, receiver) = mpsc::channel();
        let handler = ControlHandler::install(move |_| {
            let nested = ControlHandler::install(|_| {}).map(drop).map_err(|error| error.kind());
            let _ = sender.send((super::super::live_generation().is_some(), nested));
        })
        .expect("install");
        assert!(deliver_now(ControlEvent::Interrupt));
        let (installed, nested) = receiver.recv().expect("the callback ran");
        assert!(installed);
        assert_eq!(nested, Err(io::ErrorKind::AlreadyExists));
        drop(handler);
    }

    /// A handler dropped from inside its own callback: the running call finishes.
    #[test]
    fn the_handler_may_be_dropped_while_its_callback_runs() {
        let _exclusive = exclusive();
        let slot: Arc<Mutex<Option<ControlHandler>>> = Arc::new(Mutex::new(None));
        let in_callback = Arc::clone(&slot);
        let (sender, receiver) = mpsc::channel();
        let handler = ControlHandler::install(move |_| {
            let taken = in_callback.lock().unwrap_or_else(PoisonError::into_inner).take();
            drop(taken);
            let _ = sender.send(super::super::live_generation());
        })
        .expect("install");
        *slot.lock().expect("slot") = Some(handler);
        assert!(deliver_now(ControlEvent::Close), "the call that had begun ran to its end");
        assert_eq!(receiver.recv().ok(), Some(None), "the slot was free inside the callback");
        assert!(!deliver_now(ControlEvent::Close));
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
        assert!(receiver.recv_timeout(SETTLE).is_err(), "delivered early");
        drop(release); // every callback now passes the gate
        for finished in waiting {
            assert_eq!(finished.recv().ok(), Some(()), "every event is delivered");
        }
        drop(handler);
        assert_eq!(receiver.iter().collect::<Vec<_>>(), burst, "none dropped, none reordered");
        assert!(!overlapped.load(Ordering::SeqCst), "two callbacks ran at once");
    }

    /// The queue is bounded: behind a callback that does not return, at most
    /// `QUEUE_CAPACITY` routine threads wait; every further event is declined at once.
    #[test]
    fn a_full_queue_declines_further_events() {
        let _exclusive = exclusive();
        let (callback, has_entered, release) = gated();
        let handler = ControlHandler::install(callback).expect("install");

        let running = enqueue(ControlEvent::Break).expect("queued");
        assert_eq!(has_entered.recv().ok(), Some(ControlEvent::Break), "the callback is busy");
        let queued: Vec<_> = (0..QUEUE_CAPACITY)
            .map(|index| enqueue(ControlEvent::Interrupt).unwrap_or_else(|| panic!("#{index}")))
            .collect();
        assert!(enqueue(ControlEvent::Interrupt).is_none(), "one more than the capacity");
        assert!(enqueue(ControlEvent::Close).is_none(), "whatever its kind");
        // The routine itself answers "not handled" for such an event, without blocking.
        assert!(!routine(CTRL_BREAK_EVENT).as_bool());

        drop(release);
        assert_eq!(running.recv().ok(), Some(()));
        for finished in queued {
            assert_eq!(finished.recv().ok(), Some(()), "what was queued is delivered");
        }
        assert!(deliver_now(ControlEvent::Break), "and there is room again");
        drop(handler);
    }

    /// Dropping the handler declines its waiting events at once, without the delivery thread:
    /// the callback is still blocked when their routine threads are released.
    #[test]
    fn waiting_events_are_declined_at_once_when_the_handler_is_dropped() {
        let _exclusive = exclusive();
        let (callback, has_entered, release) = gated();
        let handler = ControlHandler::install(callback).expect("install");
        let first = enqueue(ControlEvent::Break).expect("queued");
        assert_eq!(has_entered.recv().ok(), Some(ControlEvent::Break));
        let second = enqueue(ControlEvent::Interrupt).expect("queued");
        let third = enqueue(ControlEvent::Close).expect("queued");

        drop(handler); // while the first callback is still running, and stays so
        assert!(second.recv().is_err(), "declined although the callback has not returned");
        assert!(third.recv().is_err());
        assert!(enqueue(ControlEvent::Break).is_none(), "nothing is installed any more");
        assert!(first.recv_timeout(SETTLE).is_err(), "the running call was not cut short");

        drop(release);
        assert_eq!(first.recv().ok(), Some(()), "the running callback finished normally");
        assert!(has_entered.recv().is_err(), "the callback did not run again and is released");
    }

    /// An event that arrived under one handler is never delivered to the next one.
    #[test]
    fn events_of_a_dropped_handler_do_not_reach_the_next_one() {
        let _exclusive = exclusive();
        let (callback, has_entered, release) = gated();
        let first_handler = ControlHandler::install(callback).expect("install");
        let running = enqueue(ControlEvent::Break).expect("queued");
        assert_eq!(has_entered.recv().ok(), Some(ControlEvent::Break));
        let stale = enqueue(ControlEvent::Close).expect("queued under the first handler");
        drop(first_handler);

        let (sender, received) = mpsc::channel();
        let second_handler = ControlHandler::install(move |event| {
            let _ = sender.send(event);
        })
        .expect("install");
        // An event of the second handler, queued behind the first handler's running call.
        let fresh = enqueue(ControlEvent::Interrupt).expect("queued under the second handler");
        assert!(stale.recv().is_err(), "the first handler's event was declined");

        drop(release);
        assert_eq!(running.recv().ok(), Some(()));
        assert_eq!(fresh.recv().ok(), Some(()));
        drop(second_handler);
        assert_eq!(received.iter().collect::<Vec<_>>(), [ControlEvent::Interrupt]);
    }

    /// The same, for an event that the delivery thread reaches only after the reinstall: the
    /// generation decides, not the fact that some handler is installed.
    #[test]
    fn a_stale_delivery_is_declined_by_its_generation() {
        let _exclusive = exclusive();
        let (sender, received) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            let _ = sender.send(event);
        })
        .expect("install");
        let live = super::super::live_generation().expect("installed");
        // What `enqueue` would have queued just before an install-drop-install.
        let (done, finished) = mpsc::sync_channel(1);
        waiting().push_back(Delivery { event: ControlEvent::Close, generation: live - 1, done });
        ARRIVED.notify_one();
        assert!(finished.recv().is_err(), "declined");
        assert!(deliver_now(ControlEvent::Break));
        drop(handler);
        assert_eq!(received.iter().collect::<Vec<_>>(), [ControlEvent::Break]);
    }
}
