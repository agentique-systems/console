//! The harness of the Spike A suite (spec §14.3 Spike A and Spike E part 1; WP M1-21): real
//! shells, started through the session runtime the way the daemon starts them, judged by the
//! block document they produce.
//!
//! * [`shells`] — which shells and tools this machine has, through
//!   `console_platform::profiles` (it never starts a process).
//! * [`fixture`] — [`fixture::Live`]: one session in a hermetic home, with a tee on the
//!   pseudoterminal, event-driven waits under one time limit, and the proof that nothing the
//!   suite started is left alive.
//! * [`view`] — [`view::DocView`]: a copy of the block document that a test can assert on.
//! * [`stream`] — the raw byte stream: where an escape sequence arrived relative to the text
//!   around it, and a printable form that never shows a secret of the verified channel.
//! * [`report`] — one result file per row, and the result document made from them.
//! * [`runner`] — the `main` of the suite: the part of the libtest command line that
//!   `cargo test` and `cargo-nextest` use, one row per test, a hard limit per row.
//!
//! # Rules the harness keeps (COMMON.md "The machine is in use by a person")
//!
//! * Every process is started in a pseudoterminal by the session runtime, so nothing shows a
//!   window; it is ended through the runtime. Nothing is found by name, no process table is
//!   walked, and the only processes ever looked at are those the harness started, through the
//!   handle it took when it started them.
//! * A launch that the operating system refuses with "access denied" is reported and never
//!   repeated in another form: the first refusal of a shell is recorded for the whole run,
//!   and later rows of that shell do not start it again.
//! * Nothing here writes into the repository. Results go below the system's temporary
//!   directory ([`report::run_dir`]).

pub mod fixture;
pub mod report;
pub mod runner;
pub mod shells;
pub mod stream;
pub mod view;
