//! Shared helpers for cross-crate integration tests (spec §14.1).
//!
//! The daemon integration harness (WP M0-11; spec §4.5 invariant, §6.5, §6.7, §14.3 Spike C):
//!
//! * [`harness`] — [`DaemonHarness`]: a real `consoled` on a unique channel with its own data
//!   directory, started directly or by a client's autostart, and stopped on every exit path.
//! * [`script`] — [`ClientScript`] and [`ClientProcess`]: real client processes that the test
//!   can gate, watch, kill, or put into a job object.
//! * [`shadow`] — [`ToyShadow`]: a client's copy of a resource that refuses every gap,
//!   duplicate, and inconsistent resume.
//! * [`raw`] — [`RawClient`]: a connection below the client library, for version skew,
//!   leaving in the middle of a replay, never reading, and garbage.
//! * [`os`] — process handles, job objects, process groups, and process statistics.
//! * [`runner`] — the `main` of a test executable that may start the daemon.
//!
//! Every process a scenario starts is one it can stop, and nothing here ever acts on a
//! process the test did not start; [`harness`] and [`os`] say how.

pub mod harness;
pub mod os;
pub mod raw;
pub mod runner;
pub mod script;
pub mod shadow;
pub mod spike;

pub use harness::{DaemonHarness, STEP, eventually, wait_until};
pub use raw::{RawClient, Received};
pub use script::{ClientProcess, ClientScript, Line, Step};
pub use shadow::{ShadowError, ToyShadow};
