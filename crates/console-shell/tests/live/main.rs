//! Live tests of the shell integration (WP M1-06; spec §5.4, §5.5 items 3–5, §6.6, §14.3
//! Spike A, scenarios A, F, L): real shells, started from [`console_shell::plan_injection`],
//! driven through the pinned ConPTY.
//!
//! The tests are gated twice. At compile time by `cfg(windows)`, because ConPTY exists only
//! there (this is test code; the library has no OS-specific code). At run time by what is
//! installed: a missing shell or a missing pinned ConPTY prints a visible `SKIP:` line.
//!
//! Every test has timeouts on all waits, drains the output on a reader thread, runs in a
//! temporary home directory so that no user file is read or written, and ends with
//! [`harness::Shell::finish`], which fails if a shell or console host is left behind or if the
//! bootstrap token or a session nonce appeared anywhere outside OSC 7711.
//!
//! The harness is the controller side of ADR-008 Amendment B: it starts each shell with a
//! bootstrap token and feeds every OSC 7711 of the session, from its first byte, to a
//! [`console_shell::SessionAuth`]. "Verified marker" in these tests means what that state
//! machine verified.
//!
//! The harness answers the console host's cursor-position requests (`CSI 6 n`) the way the
//! daemon's terminal will. Without an answer the pinned host waits about half a second after
//! every run of markers, and input typed during that wait can be lost (measured in this work
//! package; see `docs/progress/spikes/M1-06-shells.md`).
//!
//! No test opens a window: a pseudoconsole has none, and its console host runs hidden.
#![cfg(windows)]

mod flow;
mod harness;

mod bash;
mod cmd;
mod powershell;
mod rekey;
mod shells;
