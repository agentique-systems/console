//! Requests from the operating system to stop (spec §6.7: the daemon stops cleanly; §11.4
//! "Debugging": `consoled --foreground`).
//!
//! A detached daemon has no console and no controlling terminal, and is stopped through the
//! IPC protocol. A foreground daemon shares the console or terminal of whatever started it,
//! and the OS tells it to stop in its own ways:
//!
//! | [`ControlEvent`] | Windows (console control event) | Linux and macOS (signal) |
//! |---|---|---|
//! | [`Interrupt`](ControlEvent::Interrupt) | `CTRL_C_EVENT` | `SIGINT` |
//! | [`Break`](ControlEvent::Break) | `CTRL_BREAK_EVENT` | — |
//! | [`Close`](ControlEvent::Close) | `CTRL_CLOSE_EVENT` | `SIGHUP` |
//! | [`Terminate`](ControlEvent::Terminate) | `CTRL_LOGOFF_EVENT`, `CTRL_SHUTDOWN_EVENT` | `SIGTERM` |
//!
//! `SIGQUIT` keeps its default action (a core dump), as does every other signal.
//!
//! # Delivery
//!
//! Events are handed to the callback of the installed [`ControlHandler`] on one dedicated
//! thread, one at a time, in the order in which they reached the process. The callback never
//! runs on the installing thread, never on a signal handler's stack, and never while this
//! module holds a lock; it may block, and it may call back into this module. A panic in the
//! callback is caught and logged.
//!
//! Because delivery is serial, an event waits while the callback is busy with an earlier one.
//! There is one delivery thread per process, for good: **a callback that never returns stalls
//! delivery for every later handler of the process as well.** A handler installed after it
//! gets no event (on Windows its events are declined once the queue is full, or when it is
//! dropped). A callback may block for as long as the process is meant to live, not longer.
//! The number of events that may wait is bounded: on Windows 16 (`QUEUE_CAPACITY`; a further
//! event is declined and takes the course it would take without a handler), elsewhere the
//! capacity of a pipe (at least 16 KiB, one byte per signal; a further signal is dropped).
//!
//! An event belongs to the handler that was installed when it arrived. It is never delivered
//! to a handler that was installed later. (A signal "arrives" when its handler function
//! runs, which is the earliest moment a process can know of it.) See [`ControlHandler`] for
//! what dropping does to events that are still waiting.
//!
//! # What happens after the callback returns
//!
//! * **Windows, `Interrupt` and `Break`:** the event counts as handled. Nothing else happens.
//! * **Windows, `Close` and `Terminate`:** the OS ends the process as soon as the callback
//!   returns, and after [`CLOSE_GRACE`] at the latest even if it has not returned. A callback
//!   that wants the process to finish its own shutdown must therefore **block** until that
//!   shutdown is done (or simply for [`CLOSE_GRACE`], while the main thread exits).
//! * **Linux and macOS, every event:** nothing else happens; the signal's default action is
//!   replaced. The process keeps running until it exits by itself.
//!
//! # What is left alone
//!
//! * **Windows:** the process attribute "ignore Ctrl-C" (set by
//!   `SetConsoleCtrlHandler(NULL, TRUE)`, inherited, and set for every process created with
//!   `CREATE_NEW_PROCESS_GROUP`). While it is set, Windows does not report Ctrl-C to any
//!   handler; `Break` and `Close` still arrive.
//! * **Linux and macOS:** a signal that is ignored when the handler is installed stays
//!   ignored (`nohup` for `SIGHUP`, a shell's background job for `SIGINT`).
//! * A process without a console (Windows) gets no events at all; installing still succeeds.
//! * **Windows:** other handler routines. The routine of this module is registered with the
//!   first install and keeps that position in the process's chain for good: routines that
//!   other code registers later are asked first, also for a [`ControlHandler`] that is
//!   installed after them, and a routine that answers `TRUE` keeps the event from this module.

use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as imp;

/// A request from the operating system to stop (spec §6.7). See the [module table](self) for
/// what produces each event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ControlEvent {
    /// Ctrl-C in the console; `SIGINT`.
    Interrupt,
    /// Ctrl-Break in the console. Windows only.
    Break,
    /// The console window or pseudoconsole was closed; `SIGHUP`.
    Close,
    /// The user logs off or the system shuts down; `SIGTERM`.
    Terminate,
}

/// How long the process may keep running after a [`ControlEvent::Close`] or
/// [`ControlEvent::Terminate`] reached it.
///
/// * **Windows:** what the OS grants. Five seconds after the event the process is terminated,
///   whether or not the callback has returned (measured on Windows 10 build 19045 for
///   `CTRL_CLOSE_EVENT`; the system default for logoff and shutdown is the same).
/// * **Linux and macOS:** the OS sets no limit for a handled `SIGHUP` or `SIGTERM`. Whoever
///   sent it may follow up with `SIGKILL` after a limit of its own (systemd: 90 s by default;
///   launchd: 20 s). The constant has the Windows value there, so that a shutdown that fits
///   the budget on one platform fits it on all.
pub const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// The type-erased callback of a handler.
type Callback = dyn Fn(ControlEvent) + Send + Sync;

/// The installed handler: its callback, and a number that no other handler of this process
/// ever has. Events carry the number of the handler they arrived under.
///
/// On Windows the delivery thread reads both. On Linux and macOS the pipe keeps that record
/// (`unix.rs`) and the value only reserves the slot.
#[cfg_attr(unix, allow(dead_code))]
struct Live {
    generation: u64,
    callback: Arc<Callback>,
}

/// The live [`ControlHandler`], if there is one. The lock is held only to read or replace the
/// value, never while a callback runs or while the OS is called.
static CURRENT: Mutex<Option<Live>> = Mutex::new(None);

/// The generation of the most recently installed handler.
static GENERATIONS: AtomicU64 = AtomicU64::new(0);

/// Locks [`CURRENT`]. A poisoned lock is still usable: the value is replaced as a whole.
fn current() -> MutexGuard<'static, Option<Live>> {
    CURRENT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The generation of the handler that is installed right now. (The signal handler of Linux
/// and macOS cannot take a lock, so only the Windows routine asks.)
#[cfg(any(windows, test))]
fn live_generation() -> Option<u64> {
    current().as_ref().map(|live| live.generation)
}

/// The callback of the installed handler, if that handler is `generation`.
#[cfg(windows)]
fn live_callback(generation: u64) -> Option<Arc<Callback>> {
    // The guard is dropped at the end of this statement: the callback runs without the lock.
    current()
        .as_ref()
        .filter(|live| live.generation == generation)
        .map(|live| live.callback.clone())
}

/// Runs `callback` for `event` on the calling thread, which is the platform's delivery
/// thread. A panic is caught and logged.
fn run(callback: Arc<Callback>, event: ControlEvent) {
    // The closure owns the callback, so a panic in its destructor is caught as well (this
    // may be the last reference when the handler is dropped during the call).
    if panic::catch_unwind(AssertUnwindSafe(move || callback(event))).is_err() {
        tracing::error!(?event, "the control event callback panicked");
    }
}

/// The process's handler for [`ControlEvent`]s (spec §6.7). Installed for the life of the
/// value; dropping it restores the previous behaviour.
///
/// There is at most one per process. See the [module documentation](self) for how and when
/// the callback runs.
///
/// # Dropping
///
/// Dropping never waits, so it is safe inside the callback and while the callback blocks.
/// From the moment `drop` returns, an event that arrives is handled as it was before the
/// handler was installed. For the events that arrived earlier, exactly this holds:
///
/// * A call of the callback that has begun runs to its end.
/// * **Windows:** an event that is waiting for the callback is declined at once, also when
///   the callback never returns: Windows asks the routines registered before this module's,
///   and then takes its default action (the process exits). One event at most can escape
///   this: the one that the delivery thread took from the queue just before the drop, whose
///   call then still begins.
/// * **Linux and macOS:** a signal that this module had already recorded cannot be given
///   back to the OS. It is delivered to the callback of the dropped handler, in order, after
///   `drop` has returned; the callback is released when those signals are through. It is
///   never delivered to a handler that is installed later.
/// * **Linux and macOS, a signal in the instant of the drop:** `drop` waits (for
///   microseconds, never for the callback) until no handler function is running, so every
///   signal is either recorded for this handler or not recorded at all. One whose handler
///   function runs when the handler is already disarmed is not recorded: the function raises
///   it again, for the action that is in place at that moment. While `drop` is waiting for
///   that function, this is the restored action. A function that the kernel had dispatched
///   but that had not started to run when `drop` finished cannot be waited for; its signal is
///   handled as one that arrives when the function does run, by whatever is installed then.
///   If other code has installed its own signal action over this module's, the signal of
///   that instant is dropped instead of raised (raising it would loop).
#[derive(Debug)]
pub struct ControlHandler {
    platform: imp::Installed,
}

impl ControlHandler {
    /// Installs `on_event` as the process's handler for control events.
    ///
    /// `on_event` runs on a thread that is not the caller's and may block: for
    /// [`ControlEvent::Close`] and [`ControlEvent::Terminate`] Windows ends the process when
    /// it returns, or after [`CLOSE_GRACE`].
    ///
    /// # Errors
    ///
    /// * [`io::ErrorKind::AlreadyExists`] while another `ControlHandler` is alive. The live
    ///   handler is not replaced.
    /// * Any error of the OS when the delivery thread, the handler routine, or the signal
    ///   actions cannot be set up. Nothing stays installed then.
    ///
    /// A process without a console (Windows) is not an error: no events will arrive.
    pub fn install(
        on_event: impl Fn(ControlEvent) + Send + Sync + 'static,
    ) -> io::Result<ControlHandler> {
        let callback: Arc<Callback> = Arc::new(on_event);
        let generation = {
            let mut slot = current();
            if slot.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a control handler is already installed in this process",
                ));
            }
            let generation = GENERATIONS.fetch_add(1, Ordering::Relaxed) + 1;
            *slot = Some(Live { generation, callback: Arc::clone(&callback) });
            generation
        };
        // The slot is reserved, so no other thread can be in `imp::install` now.
        match imp::install(generation, callback) {
            Ok(platform) => Ok(ControlHandler { platform }),
            Err(error) => {
                uninstall_callback();
                Err(error)
            }
        }
    }
}

/// Empties [`CURRENT`]. The callback is dropped after the lock has been released, because its
/// destructor is foreign code.
fn uninstall_callback() {
    let live = current().take();
    drop(live);
}

impl Drop for ControlHandler {
    /// See "Dropping" in the documentation of the type.
    fn drop(&mut self) {
        // The platform side frees the slot (`uninstall_callback`) at the point of its own
        // sequence where that is right.
        self.platform.restore();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// The handler is a property of the process: tests that install one take turns.
    pub(super) static PROCESS: Mutex<()> = Mutex::new(());

    pub(super) fn exclusive() -> MutexGuard<'static, ()> {
        PROCESS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[test]
    fn a_second_handler_is_refused_until_the_first_is_dropped() {
        let _exclusive = exclusive();
        let first = ControlHandler::install(|_| {}).expect("first install");
        let generation = live_generation().expect("installed");
        let second = ControlHandler::install(|_| {}).expect_err("second install");
        assert_eq!(second.kind(), io::ErrorKind::AlreadyExists);
        // The refused install did not disturb the live handler.
        assert_eq!(live_generation(), Some(generation));
        drop(first);
        assert_eq!(live_generation(), None);
        let again = ControlHandler::install(|_| {}).expect("install after drop");
        // Every handler has a number of its own.
        assert!(live_generation().is_some_and(|next| next > generation));
        drop(again);
        assert_eq!(live_generation(), None);
    }

    #[test]
    fn a_panic_in_the_callback_or_in_its_destructor_is_contained() {
        struct PanicsOnDrop;
        impl Drop for PanicsOnDrop {
            fn drop(&mut self) {
                panic!("deliberate panic in the destructor of a control callback");
            }
        }

        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let callback: Arc<Callback> = Arc::new(|event| {
            CALLS.fetch_add(1, Ordering::SeqCst);
            panic!("deliberate panic in a control callback: {event:?}");
        });
        run(Arc::clone(&callback), ControlEvent::Break);
        run(callback, ControlEvent::Close);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);

        let guard = PanicsOnDrop;
        let last_reference: Arc<Callback> = Arc::new(move |_| {
            let _ = &guard;
        });
        run(last_reference, ControlEvent::Interrupt);
    }

    #[test]
    fn handlers_can_be_moved_and_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ControlHandler>();
        assert_send_sync::<ControlEvent>();
    }
}
