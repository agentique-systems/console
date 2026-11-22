//! `console`: the GPUI desktop application and CLI entry point (spec §6.1).
//!
//! The GUI is a client of the per-user daemon. It owns no pseudoterminal and no process:
//! closing the window or quitting this program ends nothing (spec §3.10). When no daemon serves
//! the channel, the GUI starts one, detached, and that daemon outlives it (spec §6.8).
//!
//! With a command (`console show`, spec §9.2) the binary runs it and opens no window ([`cli`]).

mod cli;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use clap::Parser;
use console_protocol::Channel;
use console_ui::clipboard::KEY_GRACE;
use console_ui::{AppOptions, DaemonLaunch, WindowPlacement};

/// Where the key bindings are, for `--help` (spec §10.6).
const KEYMAP_HELP: &str = "Key bindings: keymap.toml in Console's configuration directory \
(Windows: %APPDATA%\\Console, macOS: ~/Library/Application Support/Console, Linux: \
$XDG_CONFIG_HOME/console; another channel than stable: Console-<channel>). Ctrl+Shift+P \
(Cmd+Shift+P on macOS) lists every command with its keys.";

/// Console: a terminal-born development environment.
#[derive(Debug, Parser)]
#[command(name = "console", version, about, after_help = KEYMAP_HELP)]
struct Cli {
    /// Release channel whose daemon this window belongs to (spec §6.8).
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

    /// How long, in milliseconds, a clipboard question takes no answer after it appeared or
    /// changed (spec §12.2). Only lengthens the 750 ms default; for tests on a desktop that
    /// must click within it.
    #[arg(long, value_name = "MS", hide = true)]
    clipboard_grace_ms: Option<u64>,

    /// A command to run instead of opening the window.
    #[command(subcommand)]
    command: Option<cli::Command>,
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
            // Found by `main` (`gui_cache_dir`): it reads the environment.
            cache_dir: None,
            clipboard_grace: cli
                .clipboard_grace_ms
                .map_or(KEY_GRACE, |ms| Duration::from_millis(ms).max(KEY_GRACE)),
            // Found by `main` (`keymap_file`): it reads the environment.
            keymap: None,
        }
    }
}

/// The environment variable that names a file the window writes its log to (diagnostics, spec
/// §10.1): GPUI's messages (for example "Accessibility activated") and Console's own, at the
/// info level. Unset: no log. For tests on the build farm's desktops; a person's install keeps
/// no GUI log.
const GUI_LOG_VARIABLE: &str = "CONSOLE_GUI_LOG";

fn main() -> anyhow::Result<std::process::ExitCode> {
    let cli = Cli::parse();
    if let Some(command) = &cli.command {
        return Ok(cli::run(command));
    }
    init_log();
    let mut options = AppOptions::from(cli);
    options.cache_dir = gui_cache_dir(&options);
    options.keymap = keymap_file(&options);
    console_ui::run(options).context("Console could not start its window")?;
    Ok(std::process::ExitCode::SUCCESS)
}

/// The user's keymap file (spec §10.6): [`console_ui::keymap::FILE_NAME`] in the channel's
/// configuration directory (spec §10.1). It need not exist; nothing is created. `None` when the
/// directory cannot be found: the default keys apply.
fn keymap_file(options: &AppOptions) -> Option<PathBuf> {
    let dirs = console_platform::dirs::Dirs::for_channel(&options.channel).ok()?;
    Some(dirs.config.join(console_ui::keymap::FILE_NAME))
}

/// Writes the log to the file [`GUI_LOG_VARIABLE`] names, if it names one. A file that cannot
/// be opened means no log; the window starts all the same.
fn init_log() {
    let Some(path) = std::env::var_os(GUI_LOG_VARIABLE).filter(|path| !path.is_empty()) else {
        return;
    };
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    // `try_init` also takes over the `log` records GPUI writes.
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .with_writer(std::sync::Mutex::new(file))
        .try_init();
}

/// Where the window keeps its own cache of the workbench (spec §10.4): `gui` in the data
/// directory a daemon this window starts uses, else in the channel's per-user data directory
/// (spec §10.1). Created private to the user (spec §10.5). `None` when it cannot be: the window
/// then simply waits for the daemon.
fn gui_cache_dir(options: &AppOptions) -> Option<PathBuf> {
    let data = match &options.data_dir {
        Some(dir) => dir.clone(),
        None => console_platform::dirs::Dirs::for_channel(&options.channel).ok()?.data,
    };
    let dir = data.join("gui");
    console_platform::fs::create_private_dir_all(&dir).ok()?;
    Some(dir)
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
    fn show_is_a_command_that_opens_no_window() {
        let cli = Cli::try_parse_from(["console", "show", "results.csv"]).unwrap();
        let Some(cli::Command::Show(show)) = cli.command else { panic!("a show command") };
        assert_eq!(show.path, PathBuf::from("results.csv"));
        assert_eq!(show.format, None);
        let cli = Cli::try_parse_from(["console", "show", "-", "--as", "csv"]).unwrap();
        let Some(cli::Command::Show(show)) = cli.command else { panic!("a show command") };
        assert_eq!((show.path, show.format), (PathBuf::from("-"), Some(cli::show::Format::Csv)));
        assert!(Cli::try_parse_from(["console", "show"]).is_err(), "a file is needed");
        assert_eq!(Cli::try_parse_from(["console"]).unwrap().command, None);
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
                cache_dir: None,
                clipboard_grace: KEY_GRACE,
                keymap: None,
            }
        );
        assert_eq!(AppOptions::default().daemon, DaemonLaunch::Offline);
        assert_ne!(product, AppOptions::default());
    }

    /// The clipboard question's grace time: 750 ms, longer only on request, never shorter.
    #[test]
    fn the_clipboard_grace_only_lengthens() {
        assert_eq!(options(&["console"]).unwrap().clipboard_grace, KEY_GRACE);
        let slow = options(&["console", "--clipboard-grace-ms", "3000"]).unwrap();
        assert_eq!(slow.clipboard_grace, Duration::from_secs(3));
        let fast = options(&["console", "--clipboard-grace-ms", "0"]).unwrap();
        assert_eq!(fast.clipboard_grace, KEY_GRACE);
    }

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
        // Spec §10.6: the keymap file's documented location.
        assert!(summary.contains("keymap.toml"), "{summary}");
    }
}
