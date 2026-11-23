//! `console`: the command-line program (spec §6.1, §13.3, F-044; ADR-117).
//!
//! * `console show`, `console runbook open|export`, `console daemon status|stop`, `console ls`:
//!   commands that print to the terminal they run in, inside a kernel of Console or outside it
//!   ([`cli`]). On Windows this is a console-subsystem program, so a command blocks its shell
//!   and writes to it as any command does.
//! * Without a command it starts the window, the separate program `console-gui` installed
//!   beside it, detached, and returns at once (a Windows-subsystem program on Windows, spec
//!   §13.3).
//!
//! It has no GPUI on any platform (a hygiene rule), so it runs where no display libraries are,
//! inside a WSL2 distribution included (spec §9.2). It holds its build in use while it runs
//! (`console_platform::builds`, spec §6.8).

mod cli;

use std::process::ExitCode;

use clap::Parser as _;

fn main() -> ExitCode {
    let line = cli::Cli::parse();
    // A program of a build holds it while it runs; a build a collection removed while this
    // started is gone, siblings included.
    let _build = match console_platform::builds::hold_current() {
        Ok(build) => build,
        Err(error) => {
            eprintln!("console: {error}");
            return ExitCode::from(cli::FAILURE);
        }
    };
    cli::run(line)
}
