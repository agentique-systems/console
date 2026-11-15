//! Safe wrapper around ConPTY for native Windows sessions (spec §5.3, §6.6, §11.2, F-040).
//!
//! * [`ConptyApi::load`] loads either the pinned side-by-side build (`conpty.dll` +
//!   `OpenConsole.exe`, ADR-015) by absolute path, or the in-box implementation.
//! * [`ConptySession::spawn`] creates a pseudoconsole, starts a child attached to it inside a
//!   per-session Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), and returns the session
//!   with its [`OutputReader`] and [`InputWriter`].
//!
//! The bindings are direct `windows`-crate calls (ADR-018). The product path is the
//! cross-platform `console_pty::Pty`, which is built on this module; the module stays public
//! for the ConPTY measurements and for tests that need a specific build.
//!
//! ConPTY is not a byte-transparent channel (spec §5.3 "ConPTY caveat"). What each build does
//! to the byte stream is measured by this crate's `conpty` integration tests and recorded in
//! `docs/progress/spikes/M0-04-conpty.md` and ADR-015.

mod api;
mod cmdline;
mod error;
mod session;

pub use api::{ConptyApi, ConptyBuild};
pub use error::ConptyError;
pub use session::{ConptySession, InputWriter, KILL_EXIT_CODE, OutputReader, SpawnConfig};

pub(crate) use session::anonymous_pipe;
