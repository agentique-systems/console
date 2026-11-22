//! The command-line commands of the `console` binary (spec §6.1, §9.2). Without one the binary
//! opens the window.

pub mod show;

/// A command.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum Command {
    /// Show a file as rich output of the run that runs this (an image, CSV/TSV/JSON as a table,
    /// Markdown, or text); outside Console, print it as text.
    Show(show::ShowArgs),
}

/// Runs `command` and returns the process's exit code.
#[must_use]
pub fn run(command: &Command) -> std::process::ExitCode {
    match command {
        Command::Show(args) => show::run(args),
    }
}
