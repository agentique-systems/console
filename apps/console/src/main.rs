//! `console`: the GPUI desktop application and CLI entry point (spec §6.1).
//!
//! The GUI is a client of the per-user daemon. It owns no PTY and no process: closing the
//! window or quitting this program terminates nothing (spec §4.5). When no daemon serves the
//! channel, the GUI starts one, detached, and that daemon outlives it (spec §6.7).

use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use console_protocol::Channel;
use console_ui::{AppOptions, DaemonLaunch, WindowPlacement};

/// Console: a terminal-born development environment.
#[derive(Debug, Parser)]
#[command(name = "console", version, about)]
struct Cli {
    /// Release channel whose daemon this window belongs to (spec §6.7).
    #[arg(long, value_name = "NAME", default_value_t = Channel::stable())]
    channel: Channel,

    /// Connect only to a daemon that is already running; never start one.
    #[arg(long, conflicts_with = "no_daemon")]
    connect_only: bool,

    /// Open the window without any connection to the daemon.
    #[arg(long)]
    no_daemon: bool,

    /// Directory for everything a daemon started by this window stores, instead of the
    /// per-user locations (spec §10.1). Passed to the daemon as `--data-dir`.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["connect_only", "no_daemon"])]
    data_dir: Option<PathBuf>,

    /// Open the window without bringing it to the foreground or giving it the keyboard
    /// focus. The window opens where it otherwise would.
    #[arg(long, hide_short_help = true)]
    no_activate: bool,

    /// Open the window on a display that is not the primary one, and do not open it at all if
    /// there is no other display. For tests that show a real window on a machine somebody is
    /// using.
    #[arg(long, hide_short_help = true)]
    avoid_primary_display: bool,
}

impl From<Cli> for AppOptions {
    fn from(cli: Cli) -> Self {
        let daemon = if cli.no_daemon {
            DaemonLaunch::Offline
        } else if cli.connect_only {
            DaemonLaunch::ConnectOnly
        } else {
            DaemonLaunch::Autostart
        };
        let placement = if cli.avoid_primary_display {
            WindowPlacement::AvoidPrimaryDisplay
        } else {
            WindowPlacement::Default
        };
        Self {
            channel: cli.channel,
            activate: !cli.no_activate,
            placement,
            daemon,
            data_dir: cli.data_dir,
        }
    }
}

fn main() -> anyhow::Result<()> {
    // Must come first (spec §6.7): when the GUI is inside a job that forbids breakaway, it
    // starts the daemon through a broker, which runs this executable once more as a helper.
    // Such a run does its work inside this call and must exit without opening a window.
    if let Some(code) = console_platform::spawn::broker_helper_main() {
        std::process::exit(code);
    }
    let options = AppOptions::from(Cli::parse());
    console_ui::run(options).context("Console could not start its window")
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;
    use clap::error::ErrorKind;

    use super::*;

    fn options(args: &[&str]) -> Result<AppOptions, clap::Error> {
        Cli::try_parse_from(args).map(AppOptions::from)
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn channel_defaults_to_stable() {
        assert_eq!(options(&["console"]).unwrap().channel, Channel::stable());
    }

    #[test]
    fn channel_flag_selects_the_channel() {
        let preview = options(&["console", "--channel", "preview"]).unwrap();
        assert_eq!(preview.channel, Channel::preview());

        let custom = options(&["console", "--channel=t-01j9z3k7"]).unwrap();
        assert_eq!(custom.channel.as_str(), "t-01j9z3k7");
    }

    #[test]
    fn invalid_channel_is_rejected() {
        for bad in ["", "Dev", "a/b", "..", "-dev"] {
            let error = options(&["console", &format!("--channel={bad}")]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ValueValidation, "{bad:?}");
        }
    }

    #[test]
    fn unknown_arguments_are_rejected() {
        let error = options(&["console", "--no-such-flag"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnknownArgument);
    }

    /// Without flags the product behaviour: come to the foreground where a window normally
    /// opens, connect to the daemon and start it when it is absent, in the per-user
    /// directories. The binary asks for the daemon itself: the library's default is offline,
    /// so that nothing but this program reaches the user's daemon unasked.
    #[test]
    fn the_defaults_are_the_product_defaults() {
        let product = options(&["console"]).unwrap();
        assert_eq!(
            product,
            AppOptions {
                channel: Channel::stable(),
                activate: true,
                placement: WindowPlacement::Default,
                daemon: DaemonLaunch::Autostart,
                data_dir: None,
            }
        );
        assert_eq!(AppOptions::default().daemon, DaemonLaunch::Offline);
        assert_ne!(product, AppOptions::default());
    }

    /// Required test 8.
    #[test]
    fn the_daemon_flags_select_how_the_window_connects() {
        assert_eq!(options(&["console"]).unwrap().daemon, DaemonLaunch::Autostart);
        assert_eq!(options(&["console", "--no-daemon"]).unwrap().daemon, DaemonLaunch::Offline);
        assert_eq!(
            options(&["console", "--connect-only"]).unwrap().daemon,
            DaemonLaunch::ConnectOnly
        );
        // The two contradict each other.
        let both = options(&["console", "--no-daemon", "--connect-only"]).unwrap_err();
        assert_eq!(both.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn no_activate_opens_the_window_without_the_focus() {
        assert!(options(&["console"]).unwrap().activate);
        let quiet = options(&["console", "--no-activate", "--channel", "t-probe"]).unwrap();
        assert!(!quiet.activate);
        assert_eq!(quiet.daemon, DaemonLaunch::Autostart, "the flags are independent");
        assert!(!options(&["console", "--no-activate", "--no-daemon"]).unwrap().activate);
        // No focus is not a request to move the window.
        assert_eq!(quiet.placement, WindowPlacement::Default);
    }

    #[test]
    fn avoid_primary_display_is_a_switch_of_its_own() {
        assert_eq!(options(&["console"]).unwrap().placement, WindowPlacement::Default);
        let away = options(&["console", "--avoid-primary-display"]).unwrap();
        assert_eq!(away.placement, WindowPlacement::AvoidPrimaryDisplay);
        assert!(away.activate, "the placement does not decide about the focus");
        let both = options(&["console", "--avoid-primary-display", "--no-activate"]).unwrap();
        assert_eq!((both.placement, both.activate), (WindowPlacement::AvoidPrimaryDisplay, false));
    }

    #[test]
    fn data_dir_goes_to_the_daemon_this_window_starts() {
        let options_with = options(&["console", "--data-dir", "some-dir"]).unwrap();
        assert_eq!(options_with.data_dir, Some(PathBuf::from("some-dir")));
        assert_eq!(options_with.daemon, DaemonLaunch::Autostart);
        // A window that starts no daemon has nobody to give the directory to.
        for other in ["--no-daemon", "--connect-only"] {
            let error = options(&["console", "--data-dir", "some-dir", other]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{other}");
        }
    }

    #[test]
    fn the_help_lists_the_daemon_flags() {
        let help = Cli::command().render_long_help().to_string();
        for flag in [
            "--channel",
            "--connect-only",
            "--no-daemon",
            "--data-dir",
            "--no-activate",
            "--avoid-primary-display",
        ] {
            assert!(help.contains(flag), "{flag} is missing from --help");
        }
        // The switches for probes and tests stay out of the short summary.
        let summary = Cli::command().render_help().to_string();
        assert!(!summary.contains("--no-activate"));
        assert!(!summary.contains("--avoid-primary-display"));
        assert!(summary.contains("--no-daemon"));
    }

    /// Spec §6.7: an executable that may start the daemon runs the broker hook before
    /// anything else, or a daemon started from inside a job dies with that job.
    #[test]
    fn main_runs_the_broker_hook_before_anything_else() {
        let source = include_str!("main.rs");
        let body = source.split_once("fn main() -> anyhow::Result<()> {").expect("main exists").1;
        let first_statement = body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("//"))
            .expect("main has a body");
        assert_eq!(
            first_statement,
            "if let Some(code) = console_platform::spawn::broker_helper_main() {"
        );
    }
}
