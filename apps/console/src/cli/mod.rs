//! The commands of `console` (spec §6.1, F-044): `show` (spec §9.2), `runbook open|export`
//! (spec §3.7), `daemon status|stop` (spec §6.8), and `ls`. Without a command, `console` starts
//! the window ([`window`]).
//!
//! # Exit status
//!
//! * `0` — done.
//! * `1` — it failed: the daemon refused, a file could not be read or written, a runbook is
//!   not one Console imports. The reason is on standard error.
//! * `2` — the command line is wrong (and `console show`: the file cannot be read).
//! * `3` — no daemon runs on the channel (`daemon status|stop`, `ls`, `runbook export`), which
//!   never start one.
//!
//! What a command reports goes to standard output; errors and notices go to standard error,
//! each prefixed with `console:`. Names the daemon holds (workspaces, views, notebooks) are
//! untrusted text: they are printed without control characters ([`plain`]).

pub mod daemon;
pub mod ls;
pub mod runbook;
pub mod show;
pub mod window;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use console_client::{Autostart, Client, ClientError, ClientOptions, default_daemon_program};
use console_protocol::Channel;
use console_protocol::common::handshake::ClientKind;

/// Done.
pub const SUCCESS: u8 = 0;
/// It failed; the reason is on standard error.
pub const FAILURE: u8 = 1;
/// The command line is wrong.
pub const USAGE: u8 = 2;
/// No daemon runs on the channel.
pub const NOT_RUNNING: u8 = 3;

/// How long a command waits for the daemon: to connect (and start it, where a command may) and
/// for each answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// Where the key bindings are, for `--help` (spec §10.6).
const HELP: &str = "Without a command, console starts the window (console-gui) and returns. \
Key bindings: keymap.toml in Console's configuration directory (Windows: %APPDATA%\\Console, \
macOS: ~/Library/Application Support/Console, Linux: $XDG_CONFIG_HOME/console; another channel \
than stable: Console-<channel>). Ctrl+Shift+P (Cmd+Shift+P on macOS) in the window lists every \
command with its keys. Exit status: 0 done, 1 failed, 2 wrong command line, 3 no daemon runs.";

/// Console: a terminal-born development environment.
#[derive(Debug, clap::Parser)]
#[command(name = "console", version, about, after_help = HELP)]
pub struct Cli {
    /// The channel and the data directory, for every command.
    #[command(flatten)]
    pub global: Global,
    /// The window's options, without a command.
    #[command(flatten)]
    pub window: window::WindowArgs,
    /// A command; without one, the window starts.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The options of every command.
#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub struct Global {
    /// Release channel whose daemon to use (spec §6.8). Inside a kernel session `CONSOLE_CHANNEL`
    /// names the channel of its own daemon, so `console` reaches it without this option.
    #[arg(
        long,
        value_name = "NAME",
        env = "CONSOLE_CHANNEL",
        default_value_t = Channel::stable(),
        global = true
    )]
    pub channel: Channel,

    /// Directory for everything a daemon started from here stores, instead of the per-user
    /// locations (spec §10.1). Passed to the daemon as `--data-dir`.
    #[arg(long, value_name = "DIR", global = true)]
    pub data_dir: Option<PathBuf>,
}

/// A command.
#[derive(Debug, Clone, PartialEq, Eq, clap::Subcommand)]
pub enum Command {
    /// Show a file as rich output of the run that runs this (an image, CSV/TSV/JSON as a table,
    /// Markdown, or text); outside Console, print it as text.
    Show(show::ShowArgs),
    /// Open a Markdown file as a runbook, or export a notebook as one.
    Runbook {
        /// What to do.
        #[command(subcommand)]
        command: runbook::RunbookCommand,
    },
    /// Show the daemon's status, or stop it.
    Daemon {
        /// What to do.
        #[command(subcommand)]
        command: daemon::DaemonCommand,
    },
    /// List the workspaces with their views, and the notebooks.
    Ls,
}

/// Why a command failed: its exit status and what standard error says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The exit status.
    pub code: u8,
    /// The message, without the `console:` prefix.
    pub message: String,
}

impl Failure {
    /// A failure with exit status [`FAILURE`].
    pub fn new(message: impl Into<String>) -> Self {
        Self { code: FAILURE, message: message.into() }
    }

    /// The failure for `error` of the daemon connection, while doing `what`.
    #[must_use]
    pub fn client(what: &str, error: &ClientError, channel: &Channel) -> Self {
        match error {
            ClientError::NotRunning => not_running(channel),
            _ => Self::new(format!("{what}: {error}")),
        }
    }
}

/// The failure of a command that needs a running daemon when none runs.
#[must_use]
pub fn not_running(channel: &Channel) -> Failure {
    Failure { code: NOT_RUNNING, message: format!("no daemon is running on the channel {channel}") }
}

/// The exit status of `result`, its message written to standard error.
#[must_use]
pub fn finish(result: Result<(), Failure>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::from(SUCCESS),
        Err(failure) => {
            eprintln!("console: {}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

/// Runs the command line: a command, or the window without one.
#[must_use]
pub fn run(cli: Cli) -> ExitCode {
    let Some(command) = cli.command else {
        return finish(window::start(&cli.global, &cli.window, None));
    };
    if let Some(flag) = cli.window.given() {
        eprintln!("console: {flag} is an option of the window, not of a command");
        return ExitCode::from(USAGE);
    }
    match command {
        Command::Show(args) => show::run(&args),
        Command::Runbook { command } => finish(runbook::run(&cli.global, &command)),
        Command::Daemon { command } => finish(daemon::run(&cli.global, &command)),
        Command::Ls => finish(ls::run(&cli.global)),
    }
}

/// Connects to the channel's daemon without starting one ([`NOT_RUNNING`] when none runs).
///
/// # Errors
///
/// A [`Failure`] that says why there is no connection.
pub fn connect(global: &Global) -> Result<Client, Failure> {
    connect_within(global, CONNECT_TIMEOUT)
}

/// [`connect`], waiting at most `timeout` for the daemon's answer.
///
/// # Errors
///
/// A [`Failure`] with [`NOT_RUNNING`] when no daemon runs.
pub fn connect_within(global: &Global, timeout: Duration) -> Result<Client, Failure> {
    let mut options = ClientOptions::new(global.channel.clone(), ClientKind::Cli);
    options.connect_timeout = timeout;
    Client::connect(&options)
        .map_err(|error| Failure::client("cannot reach the daemon", &error, &global.channel))
}

/// Connects to the channel's daemon, starting it (the newest build installed beside this
/// program, spec §6.8) when none runs, with the data directory of `global`.
///
/// # Errors
///
/// A [`Failure`] that says why there is no connection.
pub fn connect_or_start(global: &Global) -> Result<Client, Failure> {
    let daemon_program = default_daemon_program()
        .map_err(|error| Failure::new(format!("cannot find the daemon program: {error}")))?;
    let mut options = ClientOptions::new(global.channel.clone(), ClientKind::Cli);
    options.connect_timeout = CONNECT_TIMEOUT;
    options.autostart = Autostart::IfAbsent {
        daemon_program,
        data_dir: global.data_dir.clone(),
        daemon_args: Vec::new(),
    };
    Client::connect(&options)
        .map_err(|error| Failure::client("cannot reach the daemon", &error, &global.channel))
}

/// `text` as it is safe to print: control characters (C0, DEL, C1) and the format characters
/// that move or hide text ([`is_hidden`]) become `?`, and at most `max` characters are kept (`…`
/// marks a cut). Names come from the daemon's store and may have been set by anyone with access
/// to it.
#[must_use]
pub fn plain(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (count, c) in text.chars().enumerate() {
        if count == max {
            out.push('…');
            break;
        }
        out.push(if c.is_control() || is_hidden(c) { '?' } else { c });
    }
    out
}

/// True for a format character that a terminal does not show where it stands but that moves,
/// hides, or breaks the text around it: the Arabic letter mark, the zero-width characters and
/// directional marks, the line and paragraph separators, the bidirectional embeddings,
/// overrides, and isolates, the word joiner and the invisible operators, and the byte order mark.
#[must_use]
pub fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// `text` as it is safe to show on a terminal whole: like [`plain`], but lines and tabs stay,
/// and nothing is cut.
#[must_use]
pub fn plain_lines(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if c.is_control() || is_hidden(c) => '?',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory as _, Parser as _};

    use super::*;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn without_a_command_the_window_starts() {
        let cli = Cli::try_parse_from(["console"]).unwrap();
        assert_eq!(cli.command, None);
        assert_eq!(cli.global.channel, Channel::stable());
        assert_eq!(cli.window.given(), None);
        let cli = Cli::try_parse_from(["console", "--channel", "t-a", "--no-activate"]).unwrap();
        assert_eq!(cli.global.channel.as_str(), "t-a");
        assert_eq!(cli.window.given(), Some("--no-activate"));
    }

    /// Spec §6.8: inside a kernel session `CONSOLE_CHANNEL` names its daemon's channel, which
    /// `--channel` defaults to (`tests/cli.rs` runs the commands in a kernel without it).
    #[test]
    fn the_channel_defaults_to_the_kernels_variable() {
        let command = Cli::command();
        let channel = command.get_arguments().find(|arg| arg.get_id() == "channel");
        let env = channel.and_then(clap::Arg::get_env);
        assert_eq!(env, Some(std::ffi::OsStr::new("CONSOLE_CHANNEL")));
    }

    #[test]
    fn the_channel_and_the_data_directory_go_anywhere_on_the_line() {
        let cli = Cli::try_parse_from(["console", "daemon", "status", "--channel", "t-b"]).unwrap();
        assert_eq!(cli.global.channel.as_str(), "t-b");
        assert_eq!(cli.command, Some(Command::Daemon { command: daemon::DaemonCommand::Status }));
        let cli = Cli::try_parse_from(["console", "--data-dir", "d", "ls"]).unwrap();
        assert_eq!(cli.global.data_dir, Some(PathBuf::from("d")));
        assert_eq!(cli.command, Some(Command::Ls));
    }

    #[test]
    fn the_commands_parse() {
        let cli = Cli::try_parse_from(["console", "show", "results.csv"]).unwrap();
        let Some(Command::Show(show)) = cli.command else { panic!("a show command") };
        assert_eq!(show.path, PathBuf::from("results.csv"));
        assert_eq!(show.format, None);
        let cli = Cli::try_parse_from(["console", "show", "-", "--as", "csv"]).unwrap();
        let Some(Command::Show(show)) = cli.command else { panic!("a show command") };
        assert_eq!((show.path, show.format), (PathBuf::from("-"), Some(show::Format::Csv)));
        assert!(Cli::try_parse_from(["console", "show"]).is_err(), "a file is needed");

        let cli = Cli::try_parse_from(["console", "runbook", "open", "deploy.md"]).unwrap();
        let Some(Command::Runbook { command: runbook::RunbookCommand::Open(open) }) = cli.command
        else {
            panic!("runbook open")
        };
        assert_eq!(open.file, PathBuf::from("deploy.md"));
        assert_eq!((open.profile, open.workspace, open.no_window), (None, None, false));
        let cli = Cli::try_parse_from([
            "console", "runbook", "export", "Deploy", "out.md", "--output", "--force",
        ])
        .unwrap();
        let Some(Command::Runbook { command: runbook::RunbookCommand::Export(export) }) =
            cli.command
        else {
            panic!("runbook export")
        };
        assert_eq!(export.notebook, "Deploy");
        assert_eq!(export.file, PathBuf::from("out.md"));
        assert!(export.output && export.force);
        let cli = Cli::try_parse_from(["console", "daemon", "stop", "--force"]).unwrap();
        assert_eq!(
            cli.command,
            Some(Command::Daemon { command: daemon::DaemonCommand::Stop { force: true } })
        );
        assert!(Cli::try_parse_from(["console", "daemon"]).is_err(), "status or stop");
    }

    #[test]
    fn the_windows_options_contradict_each_other_and_need_no_command() {
        for (args, conflict) in [
            (&["console", "--no-daemon", "--connect-only"][..], true),
            (&["console", "--no-daemon", "--data-dir", "d"][..], true),
            (&["console", "--connect-only", "--data-dir", "d"][..], true),
            (&["console", "--data-dir", "d", "--no-activate"][..], false),
        ] {
            assert_eq!(Cli::try_parse_from(args).is_err(), conflict, "{args:?}");
        }
        let cli = Cli::try_parse_from(["console", "--no-daemon", "ls"]).unwrap();
        assert_eq!(cli.window.given(), Some("--no-daemon"), "refused when it runs");
    }

    #[test]
    fn names_are_printed_without_controls_and_bounded() {
        assert_eq!(plain("Tests", 40), "Tests");
        assert_eq!(plain("a\u{1b}[2Jb\u{7f}c\u{9b}d", 40), "a?[2Jb?c?d");
        assert_eq!(plain("x\u{202e}y\u{200b}", 40), "x?y?");
        for hidden in ['\u{061c}', '\u{2028}', '\u{2029}', '\u{feff}', '\u{2060}', '\u{2064}'] {
            assert_eq!(plain(&format!("a{hidden}b"), 40), "a?b", "{hidden:?}");
        }
        assert_eq!(plain_lines("a\u{1b}[2J\tb\r\nc\u{202e}"), "a?[2J\tb?\nc?");
        assert_eq!(plain("abcdef", 3), "abc…");
        assert_eq!(plain("abc", 3), "abc");
    }

    #[test]
    fn the_help_says_what_the_exit_statuses_mean() {
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("3 no daemon runs"), "{help}");
        for command in ["show", "runbook", "daemon", "ls"] {
            assert!(help.contains(command), "{command}");
        }
    }
}
