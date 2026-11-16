//! Shared helpers for cross-crate integration tests (spec §14.1, §15.1).
//!
//! The daemon integration harness (spec §3.10 invariant, §6.8, §7):
//!
//! * [`harness`] — [`DaemonHarness`]: a real `consoled` on a unique channel with its own
//!   private data directory, started directly or by a client's autostart, and stopped on every
//!   exit path.
//! * [`script`] — [`ClientScript`] and [`ClientProcess`]: real client processes that the test
//!   can gate, watch, kill, or put into a job object.
//! * [`raw`] — [`RawClient`]: a connection below the client library, for version skew,
//!   foreign client kinds, never reading, and garbage.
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

pub use harness::{DaemonHarness, STEP, eventually, wait_until};
pub use raw::{RawClient, Received};
pub use script::{ClientProcess, ClientScript, Line, Step};
