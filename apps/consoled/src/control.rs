//! Requests to stop that reach the daemon from its console (brief item 9; WP M0-04 review).
//!
//! A detached daemon has no console and gets no control events. In `--foreground` mode it
//! shares the console of the terminal or IDE that started it, so Ctrl-C reaches it. The PTY
//! layer clears the process-wide "ignore Ctrl-C" attribute when it spawns sessions, so the
//! daemon must not rely on being immune: it handles the event.
//!
//! **Shutdown path:** a control event stops the daemon the way a forced `DaemonStop` does. The
//! endpoint closes, every connection gets up to [`Limits::flush_timeout`] to receive what is
//! queued for it, live resources end with the process, and the exit code is 0.
//!
//! **What is covered.** The daemon and its tests are platform-neutral (spec §11.1 rule 4), so
//! this module can only use what exists on every platform: [`CtrlC`] wraps
//! `tokio::signal::ctrl_c`, which is Ctrl-C on Windows and `SIGINT` on Linux and macOS.
//! Ctrl-Break, closing the console window, logoff, `SIGTERM`, and `SIGHUP` need
//! OS-specific code and therefore an adapter in `console-platform`, which does not exist yet
//! (contract change request in the WP M0-06 report). Until it does, those events end the
//! process through the operating system's default action, without the flush. The adapter
//! only has to implement [`ControlEvents`].
//!
//! [`Limits::flush_timeout`]: crate::hub::Limits::flush_timeout

use std::future::Future;
use std::io;
use std::pin::Pin;

/// Completes when the user asks the daemon to stop; an error means the source could not be
/// installed and will never fire.
pub type StopRequested = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// A source of "stop now" requests from outside the IPC protocol.
pub trait ControlEvents: Send {
    /// The future that completes at the first request. Called once, inside the daemon's
    /// runtime, before it accepts connections.
    fn stop_requested(self: Box<Self>) -> StopRequested;
}

/// No source: a detached daemon has no console.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoControlEvents;

impl ControlEvents for NoControlEvents {
    fn stop_requested(self: Box<Self>) -> StopRequested {
        Box::pin(std::future::pending())
    }
}

/// Ctrl-C on Windows, `SIGINT` on Linux and macOS.
#[derive(Debug, Clone, Copy, Default)]
pub struct CtrlC;

impl ControlEvents for CtrlC {
    fn stop_requested(self: Box<Self>) -> StopRequested {
        Box::pin(tokio::signal::ctrl_c())
    }
}
