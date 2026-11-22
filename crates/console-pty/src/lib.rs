//! Pseudoterminal adapter (spec §12: `console-pty`).
//!
//! One API for every platform (spec §5.3 "PTY sources by platform", §11.1 rule 3):
//!
//! * [`Pty::spawn`] starts a program in a new pseudoterminal and returns the session with its
//!   blocking [`PtyReader`] and [`PtyWriter`]. [`Pty::spawn_inheriting`] also hands the child
//!   ends of [`anonymous_pipe`]s as [`InheritedPipe`]s: the transport of the kernel channel
//!   (spec §4.3).
//! * [`Pty`] exposes exactly the operations the domain has (spec §6.6): `resize`,
//!   `interrupt`, `terminate`, `kill`, `try_wait`, and `wait`. Exit statuses are
//!   `console_domain::ExitStatus`.
//! * [`PtyBackend`] says how sessions are hosted: the pinned side-by-side ConPTY build plus a
//!   Job Object per session on Windows (spec §5.3 MUST 1, ADR-111); a POSIX pseudoterminal
//!   with a session and process group of its own on Linux and macOS.
//!
//! OS-specific code is allowed here (spec §11.1 rule 4) and nowhere above this crate: callers
//! use the items re-exported from this file and never a `cfg`.
//!
//! The bindings are direct (ADR-018): the `windows` crate on Windows (module `conpty`, which
//! is also public for the ConPTY measurements of ADR-111), `rustix` elsewhere. [`pin`] names
//! the pinned ConPTY build.

pub mod pin;

#[cfg(windows)]
pub mod conpty;

#[cfg(any(unix, windows))]
mod error;
#[cfg(any(unix, windows))]
mod inherit;
#[cfg(windows)]
mod noise;
#[cfg(any(unix, windows))]
mod pty;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod win;
/// WSL2 kernels: the session host's side of protocol A-1, over the standard streams of
/// `wsl.exe` (spec §6.10, ADR-116), and the verified start of the agent ([`wsl::launch`]).
#[cfg(any(unix, windows))]
pub mod wsl;

#[cfg(any(unix, windows))]
pub use error::PtyError;
#[cfg(any(unix, windows))]
pub use inherit::{InheritedPipe, anonymous_pipe};
#[cfg(any(unix, windows))]
pub use pty::{Pty, PtyBackend, PtyReader, PtySize, PtyWriter, SpawnSpec};
