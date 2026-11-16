//! `consoled`: the per-user daemon (spec §6.1, §6.8).
//!
//! Everything is in the library, so the tests can reach it; see the crate documentation of
//! `consoled` for the command line and the exit codes.

fn main() -> std::process::ExitCode {
    consoled::main()
}
