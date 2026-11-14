//! Requests to stop that reach the daemon from outside the IPC protocol: console control
//! events and termination signals (brief item 9; WP M0-04 review).
//!
//! A detached daemon has no console and gets no control events. In `--foreground` mode it
//! shares the console of the terminal or IDE that started it, so Ctrl-C reaches it. The PTY
//! layer clears the process-wide "ignore Ctrl-C" attribute when it spawns sessions, so the
//! daemon must not rely on being immune: it handles the event.
//!
//! **Shutdown path:** such a request stops the daemon the way a forced `DaemonStop` does. The
//! endpoint closes, every connection gets up to [`Limits::flush_timeout`] to receive what is
//! queued for it, live resources end with the process, and the exit code is 0.
//!
//! # The seam
//!
//! The daemon is platform-neutral (spec §11.1 rule 4), so the operating-system side lives
//! behind [`ControlEvents`], which has two halves:
//!
//! * [`ControlEvents::stop_requested`] — the daemon learns that it should stop;
//! * [`ControlEvents::shutdown_finished`] — the source learns that the daemon *has* stopped.
//!
//! The second half exists because of how Windows delivers "the console is closing" and
//! "the user is logging off": the process is ended as soon as the handler returns. A handler
//! therefore has to block until the daemon has finished stopping (or the OS's grace period is
//! over), and something must tell it when that is.
//!
//! # What is wired today
//!
//! [`CtrlC`] wraps `tokio::signal::ctrl_c`, which is all that exists on every platform
//! without OS-specific code: Ctrl-C on Windows, `SIGINT` on Linux and macOS. Ctrl-Break,
//! console close, logoff, `SIGTERM`, and `SIGHUP` still end the process through the operating
//! system's default action, without the flush.
//!
//! # Wiring the platform adapter (WP M0-13)
//!
//! `console_platform::control::ControlHandler::install` takes a callback that runs on an OS
//! thread and may block. [`bridge`] is the other end of that callback:
//!
//! ```text
//! let (sink, events) = consoled::control::bridge();
//! let _handler = ControlHandler::install(move |event| match event {
//!     // The OS ends the process when this returns: wait for the daemon.
//!     ControlEvent::Close | ControlEvent::Terminate => {
//!         sink.request_stop_and_wait(CLOSE_GRACE);
//!     }
//!     _ => sink.request_stop(),
//! })?;
//! // ... and pass `events` to the daemon instead of `CtrlC`.
//! ```
//!
//! [`Limits::flush_timeout`]: crate::hub::Limits::flush_timeout

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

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

/// No source: a detached daemon has no console.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoControlEvents;

impl ControlEvents for NoControlEvents {
    fn stop_requested(&mut self) -> StopRequested {
        Box::pin(std::future::pending())
    }
}

/// Ctrl-C on Windows, `SIGINT` on Linux and macOS. The process survives the handler, so
/// nothing waits for [`ControlEvents::shutdown_finished`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CtrlC;

impl ControlEvents for CtrlC {
    fn stop_requested(&mut self) -> StopRequested {
        Box::pin(tokio::signal::ctrl_c())
    }
}

/// What the two ends of a [`bridge`] share.
#[derive(Debug, Default)]
struct Bridge {
    requested: Notify,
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
    /// Asks the daemon to stop and returns at once. Further calls change nothing.
    pub fn request_stop(&self) {
        self.bridge.requested.notify_one();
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
            bridge.requested.notified().await;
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// Generous: the machine may be busy building.
    const STEP: Duration = Duration::from_secs(20);

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
    }

    #[test]
    fn a_request_from_another_thread_reaches_the_daemon_side() {
        let (sink, mut events) = bridge();
        let requested = events.stop_requested();
        let thread = std::thread::spawn(move || sink.request_stop());
        let result = runtime().block_on(async { tokio::time::timeout(STEP, requested).await });
        assert!(matches!(result, Ok(Ok(()))), "{result:?}");
        thread.join().unwrap();
    }

    #[test]
    fn a_request_made_before_anybody_listens_is_not_lost() {
        let (sink, mut events) = bridge();
        sink.request_stop();
        sink.request_stop();
        let requested = events.stop_requested();
        let result = runtime().block_on(async { tokio::time::timeout(STEP, requested).await });
        assert!(matches!(result, Ok(Ok(()))), "{result:?}");
    }

    /// The reason the seam has two halves: the callback returns only when the daemon has
    /// finished stopping, not when it has merely been asked to.
    #[test]
    fn a_waiting_callback_is_released_by_shutdown_finished_and_not_before() {
        let (sink, mut events) = bridge();
        let returned = Arc::new(AtomicBool::new(false));
        let callback = {
            let returned = Arc::clone(&returned);
            std::thread::spawn(move || {
                let finished = sink.request_stop_and_wait(STEP);
                returned.store(true, Ordering::SeqCst);
                finished
            })
        };

        // The daemon hears the request and takes its time to stop.
        let requested = events.stop_requested();
        runtime().block_on(async { tokio::time::timeout(STEP, requested).await }).unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!returned.load(Ordering::SeqCst), "the callback returned before the shutdown");

        events.shutdown_finished();
        assert!(callback.join().unwrap(), "the callback must learn that the shutdown finished");
        assert!(returned.load(Ordering::SeqCst));
    }

    #[test]
    fn a_waiting_callback_gives_up_after_the_grace_period() {
        let (sink, _events) = bridge();
        let begun = Instant::now();
        assert!(!sink.request_stop_and_wait(Duration::from_millis(150)));
        assert!(begun.elapsed() >= Duration::from_millis(150));
        assert!(begun.elapsed() < STEP);
    }

    #[test]
    fn a_daemon_that_is_dropped_releases_the_callback() {
        let (sink, events) = bridge();
        let callback = std::thread::spawn(move || sink.request_stop_and_wait(STEP));
        std::thread::sleep(Duration::from_millis(50));
        drop(events);
        assert!(callback.join().unwrap());
        // Later callers return at once.
        let (sink, events) = bridge();
        drop(events);
        assert!(sink.request_stop_and_wait(STEP));
    }

    #[test]
    fn no_control_events_never_fires() {
        let requested = NoControlEvents.stop_requested();
        let result = runtime()
            .block_on(async { tokio::time::timeout(Duration::from_millis(100), requested).await });
        assert!(result.is_err(), "a daemon without a console must not be stopped by one");
    }
}
