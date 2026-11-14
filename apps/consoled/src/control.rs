//! Requests to stop that reach the daemon from outside the IPC protocol: console control
//! events and termination signals (brief item 9; WP M0-04 review; spec §6.7, §11.4).
//!
//! The PTY layer clears the process-wide "ignore Ctrl-C" attribute when it spawns sessions, so
//! the daemon must not rely on being immune: it handles these events.
//!
//! # What is graceful
//!
//! The daemon installs `console_platform::control::ControlHandler` at start, **always**, with
//! or without `--foreground`: a detached daemon has no console, so on Windows the handler
//! simply never fires there, while on Linux and macOS a detached daemon is exactly what
//! `SIGTERM` (service managers, `kill`) and `SIGHUP` are sent to.
//!
//! | Platform | Graceful stop on |
//! |---|---|
//! | Windows | Ctrl-C, Ctrl-Break, closing the console window, and logoff or system shutdown where Windows delivers them to a console process. For the last three Windows ends the process when the handler returns and after 5 s at the latest (`CLOSE_GRACE`), so the shutdown has that long. |
//! | Linux, macOS | `SIGINT`, `SIGTERM`, `SIGHUP` (compile-checked only until CI runs there). |
//!
//! **Shutdown path:** such a request stops the daemon the way a forced `DaemonStop` does. The
//! endpoint closes, every connection gets up to [`Limits::flush_timeout`] (2 s) to receive
//! what is queued for it, live resources end with the process, and the exit code is 0.
//!
//! **A second interrupt forces the exit.** When a stop has already been requested through
//! the handler and another Ctrl-C (`SIGINT`) arrives, the daemon does not wait for its
//! shutdown any longer: the process exits at once with
//! [`exit_code::FORCED`](crate::exit_code::FORCED). That is the way out of a shutdown that
//! hangs.
//!
//! An event this build does not know (`ControlEvent` is non-exhaustive) is a request to stop.
//!
//! # The seam
//!
//! The daemon is platform-neutral (spec §11.1 rule 4). Between the platform's handler, whose
//! callback runs on a thread of the operating system's choosing and may block, and the
//! daemon's async serving loop sits [`bridge`], with two halves:
//!
//! * [`StopSink`] goes into the callback: [`on_event`] is the whole policy;
//! * [`BridgedEvents`] goes to the daemon as its [`ControlEvents`]:
//!   [`ControlEvents::stop_requested`] is how the daemon learns that it should stop, and
//!   [`ControlEvents::shutdown_finished`] is how the callback learns that the daemon *has*
//!   stopped. The second half exists because of console close and logoff on Windows: the
//!   process is ended as soon as the callback returns, so the callback has to block until the
//!   daemon is done.
//!
//! The tests never produce a real control event or signal (the console is shared with the
//! test runner and with a person); they call [`on_event`] and the bridge directly.
//!
//! [`Limits::flush_timeout`]: crate::hub::Limits::flush_timeout

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use console_platform::control::ControlEvent;
use tokio::sync::Notify;

/// Completes when the daemon is asked to stop; an error means the source could not be
/// installed and will never fire.
pub type StopRequested = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// A source of "stop now" requests from outside the IPC protocol.
pub trait ControlEvents: Send {
    /// The future that completes at the first request. Called once, before the daemon accepts
    /// connections, and polled inside the daemon's runtime.
    fn stop_requested(&mut self) -> StopRequested;

    /// The daemon has finished stopping: no connection is open, the endpoint and the instance
    /// lock are released, and the process is about to exit. Called exactly once, at the very
    /// end, whatever made the daemon stop. A source whose OS callback is blocked until the
    /// shutdown is complete releases it here.
    fn shutdown_finished(&mut self) {}
}

/// No source at all, for tests of the serving loop.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoControlEvents;

impl ControlEvents for NoControlEvents {
    fn stop_requested(&mut self) -> StopRequested {
        Box::pin(std::future::pending())
    }
}

/// What the two ends of a [`bridge`] share.
#[derive(Debug, Default)]
struct Bridge {
    /// Wakes the daemon's serving loop.
    wake: Notify,
    /// Whether a stop has been requested through the sink.
    requested: AtomicBool,
    finished: Mutex<bool>,
    changed: Condvar,
}

impl Bridge {
    fn finish(&self) {
        *self.finished.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }
}

/// The end of a [`bridge`] that an OS callback holds. Cheap to clone; usable from any thread.
#[derive(Debug, Clone)]
pub struct StopSink {
    bridge: Arc<Bridge>,
}

impl StopSink {
    /// Asks the daemon to stop and returns at once. Returns `true` for the request that
    /// started the stop and `false` when one had already been made through this bridge, which
    /// then changes nothing.
    pub fn request_stop(&self) -> bool {
        let first = !self.bridge.requested.swap(true, Ordering::SeqCst);
        self.bridge.wake.notify_one();
        first
    }

    /// Asks the daemon to stop, then blocks the calling thread until the daemon has finished
    /// stopping or `grace` has passed. Returns whether it finished in time.
    ///
    /// For callbacks after whose return the operating system ends the process (console close
    /// and logoff on Windows). Must not be called on a thread of the daemon's runtime: the
    /// daemon could then not stop.
    pub fn request_stop_and_wait(&self, grace: Duration) -> bool {
        self.request_stop();
        let deadline = Instant::now().checked_add(grace);
        let mut finished = self.bridge.finished.lock().unwrap_or_else(PoisonError::into_inner);
        while !*finished {
            // In slices, so that no platform is asked to wait for an unrepresentable time.
            let slice = Duration::from_secs(3600);
            let left = match deadline {
                Some(deadline) => deadline.saturating_duration_since(Instant::now()).min(slice),
                None => slice,
            };
            if left.is_zero() {
                break;
            }
            finished = match self.bridge.changed.wait_timeout(finished, left) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        *finished
    }

    /// Whether the daemon has said that its shutdown is finished.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        *self.bridge.finished.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The end of a [`bridge`] that the daemon holds.
#[derive(Debug)]
pub struct BridgedEvents {
    bridge: Arc<Bridge>,
}

impl ControlEvents for BridgedEvents {
    fn stop_requested(&mut self) -> StopRequested {
        let bridge = Arc::clone(&self.bridge);
        Box::pin(async move {
            bridge.wake.notified().await;
            Ok(())
        })
    }

    fn shutdown_finished(&mut self) {
        self.bridge.finish();
    }
}

impl Drop for BridgedEvents {
    fn drop(&mut self) {
        // A daemon that goes away without saying so must not leave an OS callback waiting.
        self.bridge.finish();
    }
}

/// Connects a callback-style source of stop requests to the daemon: the [`StopSink`] goes
/// into the callback, the [`BridgedEvents`] to the daemon. See the module documentation.
#[must_use]
pub fn bridge() -> (StopSink, BridgedEvents) {
    let bridge = Arc::new(Bridge::default());
    (StopSink { bridge: Arc::clone(&bridge) }, BridgedEvents { bridge })
}

/// The daemon's whole reaction to one control event; the body of the callback it gives to
/// `console_platform::control::ControlHandler::install`. Runs on the platform's delivery
/// thread, which delivers one event at a time, in order.
///
/// * `Close`, `Terminate`: ask for a stop and **block** until the daemon has finished
///   stopping, for `grace` at most. On Windows the process is ended when this returns.
/// * `Interrupt`: ask for a stop and return. If a stop had already been requested through
///   this sink, call `force_exit` instead: the user is not willing to wait.
/// * `Break`, and any event a later platform version adds: ask for a stop and return.
///
/// `force_exit` ends the process in production
/// ([`exit_code::FORCED`](crate::exit_code::FORCED)); the tests pass a recorder.
pub fn on_event(sink: &StopSink, event: ControlEvent, grace: Duration, force_exit: &dyn Fn()) {
    match event {
        ControlEvent::Close | ControlEvent::Terminate => {
            let finished = sink.request_stop_and_wait(grace);
            tracing::info!(?event, finished, "stop request from the operating system handled");
        }
        ControlEvent::Interrupt => {
            if !sink.request_stop() {
                tracing::warn!("second interrupt during the shutdown: exiting at once");
                force_exit();
            }
        }
        // `Break`, and whatever the enum grows: never ignore a request to stop.
        _ => {
            sink.request_stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// Generous: the machine may be busy building.
    const STEP: Duration = Duration::from_secs(20);

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
    }

    /// Whether the daemon side of the bridge is asked to stop (waits for it, generously).
    fn daemon_was_asked(events: &mut BridgedEvents) -> bool {
        let requested = events.stop_requested();
        runtime().block_on(async { tokio::time::timeout(STEP, requested).await }).is_ok()
    }

    fn must_not_force() {
        panic!("a first request must not force the exit");
    }

    #[test]
    fn a_request_from_another_thread_reaches_the_daemon_side() {
        let (sink, mut events) = bridge();
        let requested = events.stop_requested();
        let thread = std::thread::spawn(move || sink.request_stop());
        let result = runtime().block_on(async { tokio::time::timeout(STEP, requested).await });
        assert!(matches!(result, Ok(Ok(()))), "{result:?}");
        assert!(thread.join().unwrap(), "the first request reports that it started the stop");
    }

    #[test]
    fn a_request_made_before_anybody_listens_is_not_lost_and_only_the_first_counts() {
        let (sink, mut events) = bridge();
        assert!(sink.request_stop());
        assert!(!sink.request_stop());
        assert!(!sink.request_stop());
        assert!(daemon_was_asked(&mut events));
    }

    /// Every kind of event stops the daemon; none is ignored.
    #[test]
    fn interrupt_and_break_ask_for_a_stop_and_return_at_once() {
        for event in [ControlEvent::Interrupt, ControlEvent::Break] {
            let (sink, mut events) = bridge();
            let begun = Instant::now();
            on_event(&sink, event, STEP, &must_not_force);
            assert!(begun.elapsed() < Duration::from_secs(5), "{event:?} must not wait");
            assert!(daemon_was_asked(&mut events), "{event:?}");
            assert!(!sink.is_finished());
        }
    }

    /// The reason the seam has two halves: for the events after which Windows ends the
    /// process, the callback returns only when the daemon has finished stopping.
    #[test]
    fn close_and_terminate_wait_until_shutdown_finished_and_not_longer() {
        for event in [ControlEvent::Close, ControlEvent::Terminate] {
            let (sink, mut events) = bridge();
            let returned = Arc::new(AtomicBool::new(false));
            let callback = {
                let (sink, returned) = (sink.clone(), Arc::clone(&returned));
                std::thread::spawn(move || {
                    on_event(&sink, event, STEP, &must_not_force);
                    returned.store(true, Ordering::SeqCst);
                })
            };

            // The daemon hears the request and takes its time to stop.
            assert!(daemon_was_asked(&mut events), "{event:?}");
            std::thread::sleep(Duration::from_millis(200));
            assert!(!returned.load(Ordering::SeqCst), "{event:?} returned before the shutdown");

            events.shutdown_finished();
            callback.join().unwrap();
            assert!(returned.load(Ordering::SeqCst) && sink.is_finished());
        }
    }

    #[test]
    fn a_waiting_callback_gives_up_after_the_grace_period() {
        let (sink, _events) = bridge();
        let begun = Instant::now();
        on_event(&sink, ControlEvent::Close, Duration::from_millis(150), &must_not_force);
        assert!(begun.elapsed() >= Duration::from_millis(150));
        assert!(begun.elapsed() < STEP);
        assert!(!sink.is_finished());
        assert!(!sink.request_stop_and_wait(Duration::ZERO));
    }

    #[test]
    fn a_daemon_that_is_dropped_releases_the_callback() {
        let (sink, events) = bridge();
        let callback = {
            let sink = sink.clone();
            std::thread::spawn(move || sink.request_stop_and_wait(STEP))
        };
        std::thread::sleep(Duration::from_millis(50));
        drop(events);
        assert!(callback.join().unwrap());
        // Later callers return at once.
        assert!(sink.request_stop_and_wait(STEP));
    }

    /// The way out of a shutdown that hangs: a second Ctrl-C does not wait for it.
    #[test]
    fn a_second_interrupt_forces_the_exit_and_a_first_one_never_does() {
        let forced = AtomicUsize::new(0);
        let force = || {
            forced.fetch_add(1, Ordering::SeqCst);
        };
        let (sink, mut events) = bridge();

        on_event(&sink, ControlEvent::Interrupt, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 0, "the first interrupt stops gracefully");
        assert!(daemon_was_asked(&mut events));

        // The shutdown is in progress (nobody has called `shutdown_finished`).
        on_event(&sink, ControlEvent::Interrupt, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 1);
        on_event(&sink, ControlEvent::Interrupt, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 2, "every further interrupt forces as well");

        // An interrupt after a stop that another event started forces too ...
        let (sink, _events) = bridge();
        on_event(&sink, ControlEvent::Break, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 2);
        on_event(&sink, ControlEvent::Interrupt, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 3);

        // ... but only an interrupt does: repeated Ctrl-Break stays a plain stop request.
        on_event(&sink, ControlEvent::Break, STEP, &force);
        assert_eq!(forced.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn no_control_events_never_fires() {
        let requested = NoControlEvents.stop_requested();
        let result = runtime()
            .block_on(async { tokio::time::timeout(Duration::from_millis(100), requested).await });
        assert!(result.is_err(), "a serving loop without a source must not be stopped by one");
    }
}
