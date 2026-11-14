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

use std::io;
use std::panic::{self, AssertUnwindSafe};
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

/// The type-erased callback of the installed handler.
type Callback = dyn Fn(ControlEvent) + Send + Sync;

/// The callback of the live [`ControlHandler`], if there is one. The lock is held only to read
/// or replace the value, never while the callback runs or while the OS is called.
static CURRENT: Mutex<Option<Arc<Callback>>> = Mutex::new(None);

/// Locks [`CURRENT`]. A poisoned lock is still usable: the value is replaced as a whole.
fn current() -> MutexGuard<'static, Option<Arc<Callback>>> {
    CURRENT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a handler is installed right now. (The signal handler of Linux and macOS cannot
/// take a lock, so only the Windows routine asks.)
#[cfg(any(windows, test))]
fn is_installed() -> bool {
    current().is_some()
}

/// Runs the installed callback for `event` on the calling thread, which is the platform's
/// delivery thread. Returns `false` when no handler is installed.
fn dispatch(event: ControlEvent) -> bool {
    // The guard is dropped at the end of this statement: the callback runs without the lock.
    let callback = current().clone();
    let Some(callback) = callback else { return false };
    // The closure owns the callback, so a panic in its destructor is caught as well (this
    // may be the last reference when the handler is dropped during the call).
    if panic::catch_unwind(AssertUnwindSafe(move || callback(event))).is_err() {
        tracing::error!(?event, "the control event callback panicked");
    }
    true
}

/// The process's handler for [`ControlEvent`]s (spec §6.7). Installed for the life of the
/// value; dropping it restores the previous behaviour.
///
/// There is at most one per process. See the [module documentation](self) for how and when
/// the callback runs.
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
        {
            let mut slot = current();
            if slot.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a control handler is already installed in this process",
                ));
            }
            *slot = Some(callback);
        }
        // The slot is reserved, so no other thread can be in `imp::install` now.
        match imp::install() {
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
    let callback = current().take();
    drop(callback);
}

impl Drop for ControlHandler {
    /// Restores the previous behaviour. Does not wait for a callback that is running: it
    /// finishes on the delivery thread. Events that have not been delivered yet are treated
    /// as if no handler had been installed.
    fn drop(&mut self) {
        // First the OS side, so that no event is swallowed between the two steps.
        self.platform.restore();
        uninstall_callback();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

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
        let second = ControlHandler::install(|_| {}).expect_err("second install");
        assert_eq!(second.kind(), io::ErrorKind::AlreadyExists);
        // The refused install did not disturb the live handler.
        assert!(is_installed());
        drop(first);
        assert!(!is_installed());
        let again = ControlHandler::install(|_| {}).expect("install after drop");
        drop(again);
        assert!(!is_installed());
    }

    #[test]
    fn events_go_to_the_installed_callback_and_to_nobody_after_drop() {
        let _exclusive = exclusive();
        assert!(!dispatch(ControlEvent::Interrupt), "nothing is installed");

        let (sender, receiver) = mpsc::channel();
        let handler = ControlHandler::install(move |event| {
            let _ = sender.send(event);
        })
        .expect("install");
        let all = [
            ControlEvent::Interrupt,
            ControlEvent::Break,
            ControlEvent::Close,
            ControlEvent::Terminate,
        ];
        for event in all {
            assert!(dispatch(event));
        }
        assert_eq!(receiver.try_iter().collect::<Vec<_>>(), all);

        drop(handler);
        assert!(!dispatch(ControlEvent::Break));
        // The callback, and with it the sender, is gone.
        assert!(receiver.recv().is_err());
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
        assert!(dispatch(ControlEvent::Break), "the panic does not escape");
        assert!(dispatch(ControlEvent::Break), "and the handler keeps working");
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
            let _ = sender.send((is_installed(), nested));
        })
        .expect("install");
        assert!(dispatch(ControlEvent::Interrupt));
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
            let _ = sender.send(is_installed());
        })
        .expect("install");
        *slot.lock().expect("slot") = Some(handler);
        assert!(dispatch(ControlEvent::Close));
        assert_eq!(receiver.recv().ok(), Some(false));
        assert!(!dispatch(ControlEvent::Close));
    }

    #[test]
    fn handlers_can_be_moved_and_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ControlHandler>();
        assert_send_sync::<ControlEvent>();
    }
}
