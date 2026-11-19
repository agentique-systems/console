//! Contract tests of the PTY adapter (WP M1-07; spec §14.1 "Platform adapters": contract
//! tests that every `console-pty` implementation must pass, same test code, run on each OS).
//!
//! `suite` holds the ten contract tests. They drive the product API (`console_pty::Pty`)
//! against the platform's default backend, through the fixture program `pty-fixture`, which
//! is built from this crate for every platform, so that no shell influences the result.
//! `win_only` and `unix_only` hold what only one platform has: ConPTY's start-up noise and the
//! review follow-ups there; sessions, controlling terminals, and `EIO` here. `keys` is not a
//! contract test: it drives `console-terminal`'s key encoder through the same pseudoterminals
//! to programs that report what they read (spec §5.5, ADR-105).
//!
//! Every wait has a timeout (`support::TIMEOUT`), and nextest ends any test after two minutes.

mod support;

#[cfg(windows)]
#[path = "../shared/pinned.rs"]
mod pinned;
#[cfg(windows)]
#[path = "../shared/proctable.rs"]
mod proctable;

mod inherit;
mod keys;
mod suite;
#[cfg(unix)]
mod unix_only;
#[cfg(windows)]
mod win_only;
