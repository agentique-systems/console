//! Starting the window (spec §6.1, §13.3; ADR-117): `console` without a command starts the GUI
//! program `console-gui`, installed beside it, detached, and returns at once. The window's
//! options are passed on as they were given.
//!
//! The window is started detached as the daemon is (`console_platform::spawn`, spec §6.8): it
//! outlives the terminal it was started from. On Windows from inside a job object that forbids
//! breakaway (some terminals' and tools'), nothing is started and the command says why.

use std::ffi::OsString;
use std::path::PathBuf;

use console_domain::ids::ViewId;
use console_platform::dirs::Dirs;
use console_platform::spawn::{DetachedCommand, spawn_detached};

use super::{Failure, Global};

/// The window's program, without the platform's suffix.
pub const GUI_PROGRAM_NAME: &str = "console-gui";

/// The file in the channel's log directory that receives what the window writes to standard
/// output and standard error (spec §10.1 "Logs").
pub const GUI_STDIO_LOG: &str = "console-gui.stdio.log";

/// The window's options (spec §6.1): given without a command, passed on to `console-gui`.
#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub struct WindowArgs {
    /// The window connects only to a daemon that is already running; it never starts one.
    #[arg(long, conflicts_with_all = ["no_daemon", "data_dir"])]
    pub connect_only: bool,

    /// The window opens without any connection to the daemon.
    #[arg(long, conflicts_with = "data_dir")]
    pub no_daemon: bool,

    /// The window opens without coming to the foreground or taking the keyboard focus.
    #[arg(long, hide_short_help = true)]
    pub no_activate: bool,

    /// The window opens on a display that is not the primary one, or not at all if there is
    /// no other display. For tests on a machine somebody is using.
    #[arg(long, hide_short_help = true)]
    pub avoid_primary_display: bool,

    /// How long, in milliseconds, a clipboard question takes no answer after it appeared
    /// (spec §12.2); only lengthens the default. For tests on a desktop.
    #[arg(long, value_name = "MS", hide = true)]
    pub clipboard_grace_ms: Option<u64>,
}

impl WindowArgs {
    /// The first window option given, as it is written; `None` when none is.
    #[must_use]
    pub fn given(&self) -> Option<&'static str> {
        [
            (self.connect_only, "--connect-only"),
            (self.no_daemon, "--no-daemon"),
            (self.no_activate, "--no-activate"),
            (self.avoid_primary_display, "--avoid-primary-display"),
            (self.clipboard_grace_ms.is_some(), "--clipboard-grace-ms"),
        ]
        .into_iter()
        .find_map(|(given, flag)| given.then_some(flag))
    }

    /// The arguments of `console-gui` for these options, the channel and data directory of
    /// `global`, and the view to show (`show_view`).
    #[must_use]
    pub fn gui_args(&self, global: &Global, show_view: Option<ViewId>) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["--channel".into(), global.channel.as_str().into()];
        if let Some(dir) = &global.data_dir {
            // The window does not share this process's working directory.
            let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.clone());
            args.push("--data-dir".into());
            args.push(dir.into_os_string());
        }
        for (given, flag) in [
            (self.connect_only, "--connect-only"),
            (self.no_daemon, "--no-daemon"),
            (self.no_activate, "--no-activate"),
            (self.avoid_primary_display, "--avoid-primary-display"),
        ] {
            if given {
                args.push(flag.into());
            }
        }
        if let Some(ms) = self.clipboard_grace_ms {
            args.push("--clipboard-grace-ms".into());
            args.push(ms.to_string().into());
        }
        if let Some(view) = show_view {
            args.push("--show-view".into());
            args.push(view.to_string().into());
        }
        args
    }
}

/// The window's program beside this one.
///
/// # Errors
///
/// When the current executable's path is unknown.
pub fn gui_program() -> Result<PathBuf, Failure> {
    let exe = std::env::current_exe()
        .map_err(|error| Failure::new(format!("cannot find this program: {error}")))?;
    Ok(exe.with_file_name(format!("{GUI_PROGRAM_NAME}{}", std::env::consts::EXE_SUFFIX)))
}

/// The data directory of `global`: the one given, else the channel's per-user one (spec
/// §10.1).
///
/// # Errors
///
/// When the per-user directories cannot be found.
pub fn data_dir(global: &Global) -> Result<PathBuf, Failure> {
    match &global.data_dir {
        Some(dir) => Ok(std::path::absolute(dir).unwrap_or_else(|_| dir.clone())),
        None => Dirs::for_channel(&global.channel)
            .map(|dirs| dirs.data)
            .map_err(|error| Failure::new(format!("cannot find Console's directories: {error}"))),
    }
}

/// Whether a window is open on the data directory of `global` (`console_client::window`).
#[must_use]
pub fn is_open(global: &Global) -> bool {
    data_dir(global).is_ok_and(|data| {
        console_client::window::is_open(&console_client::window::cache_dir(&data))
    })
}

/// Starts the window detached, with `args`'s options and the view `show_view`, and returns.
///
/// # Errors
///
/// When `console-gui` is not beside this program or cannot be started.
pub fn start(global: &Global, args: &WindowArgs, show_view: Option<ViewId>) -> Result<(), Failure> {
    let program = gui_program()?;
    if !program.is_file() {
        return Err(Failure::new(format!(
            "the window's program {} is missing; it belongs beside this one",
            program.display()
        )));
    }
    let dirs = if global.data_dir.is_some() {
        Dirs::under_root(&data_dir(global)?, &global.channel)
    } else {
        Dirs::for_channel(&global.channel)
            .map_err(|error| Failure::new(format!("cannot find Console's directories: {error}")))?
    };
    dirs.create_all()
        .map_err(|error| Failure::new(format!("cannot create Console's directories: {error}")))?;
    let command = DetachedCommand {
        program,
        args: args.gui_args(global, show_view),
        env: Vec::new(),
        cwd: None,
        log_file: dirs.logs.join(GUI_STDIO_LOG),
    };
    spawn_detached(&command)
        .map(drop)
        .map_err(|error| Failure::new(format!("cannot start the window: {error}")))
}

#[cfg(test)]
mod tests {
    use console_protocol::Channel;

    use super::*;

    fn global(data_dir: Option<&str>) -> Global {
        Global { channel: Channel::new("t-window").unwrap(), data_dir: data_dir.map(PathBuf::from) }
    }

    #[test]
    fn the_window_gets_the_options_as_given() {
        let plain = WindowArgs::default().gui_args(&global(None), None);
        assert_eq!(plain, ["--channel", "t-window"].map(OsString::from));
        let all = WindowArgs {
            connect_only: true,
            no_daemon: false,
            no_activate: true,
            avoid_primary_display: true,
            clipboard_grace_ms: Some(3000),
        };
        let view = ViewId::new();
        let view_text = view.to_string();
        let args = all.gui_args(&global(None), Some(view));
        let words: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            words,
            [
                "--channel",
                "t-window",
                "--connect-only",
                "--no-activate",
                "--avoid-primary-display",
                "--clipboard-grace-ms",
                "3000",
                "--show-view",
                view_text.as_str(),
            ]
        );
        assert_eq!(all.given(), Some("--connect-only"));
        // The data directory is made absolute: the window starts elsewhere.
        let args = WindowArgs::default().gui_args(&global(Some("rel")), None);
        assert_eq!(args[2], OsString::from("--data-dir"));
        assert!(PathBuf::from(&args[3]).is_absolute());
        assert!(PathBuf::from(&args[3]).ends_with("rel"));
    }

    #[test]
    fn the_window_program_is_beside_this_one() {
        let program = gui_program().unwrap();
        assert_eq!(program.parent(), std::env::current_exe().unwrap().parent());
        assert_eq!(program.file_stem().unwrap(), GUI_PROGRAM_NAME);
    }

    #[test]
    fn no_window_is_open_on_a_fresh_directory() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().to_str().unwrap().to_owned();
        assert!(!is_open(&global(Some(&dir))));
        let cache = console_client::window::cache_dir(temp.path());
        std::fs::create_dir_all(&cache).unwrap();
        let held = console_client::window::hold(&cache).unwrap();
        assert!(is_open(&global(Some(&dir))));
        drop(held);
        assert!(!is_open(&global(Some(&dir))));
    }
}
