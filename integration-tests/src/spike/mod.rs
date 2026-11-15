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
//! * [`judge`] — the judgements that depend on the shell's integration level (the
//!   prompt-level shape of ADR-021 §2), tested on documents recorded by earlier runs.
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

//!
//! # Opt-in
//!
//! The suite starts real shells for about 16 minutes and has rows that fail by design until
//! product defects are fixed, so it does not run inside merge gates: without
//! [`OPT_IN_ENV`]`=1` every row prints `SKIP:` and passes, and nothing is started or written.

pub mod fixture;
pub mod judge;
#[cfg(test)]
mod recorded;
pub mod report;
pub mod runner;
pub mod shells;
pub mod stream;
pub mod view;

/// The variable that turns the suite on. Not a `CONSOLE_…` name: gates strip those.
pub const OPT_IN_ENV: &str = "SPIKE_A_RUN";

/// What a row says when the suite is not turned on.
pub const OPT_IN_SKIP: &str = "Spike A is opt-in (set SPIKE_A_RUN=1)";

/// Whether `value` (of [`OPT_IN_ENV`]) turns the suite on: exactly `1`.
pub fn opted_in(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// Whether this process runs the suite. The only place that reads [`OPT_IN_ENV`].
pub fn opted_in_here() -> bool {
    opted_in(std::env::var_os(OPT_IN_ENV).as_deref())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn only_one_turns_the_suite_on() {
        assert!(opted_in(Some(OsStr::new("1"))));
        for off in ["", "0", "true", "yes", " 1", "1 "] {
            assert!(!opted_in(Some(OsStr::new(off))), "{off:?}");
        }
        assert!(!opted_in(None));
        assert!(!OPT_IN_ENV.to_ascii_uppercase().starts_with("CONSOLE_"));
        assert!(OPT_IN_SKIP.contains(OPT_IN_ENV));
    }
}
