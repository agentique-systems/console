//! GPUI frontend for Console (spec §8, §14.1: `console-ui`).
//!
//! GPUI entities are projections of daemon state (spec §2.2). This crate reaches the daemon
//! only through the IPC client (`console-client`) and the contract crates; it never touches a
//! pseudoterminal or the emulator (spec §14.2), and dropping an entity or closing a window
//! never ends a kernel session or any process (spec §3.10).
//!
//! GPUI is pinned to one upstream Zed revision (ADR-016, spec §8.1) and all GPUI-specific code
//! stays in this crate: the window's program, `apps/console-gui`, only calls [`run`] (ADR-117).
//!
//! # The window
//!
//! One window is a workbench ([`workbench`], spec §3.1, §3.9, §3.10): a sidebar of workspaces
//! and views, and the shown view as a split layout of notebook panes ([`notebook`], spec §3.2).
//! Each pane shows a notebook surface: its cells with their chrome ([`cell`]), finished output
//! and live screens on the terminal grid ([`terminal`]), the input editor below them ([`editor`],
//! spec §3.3), and the key capture of the live cell ([`keys`], spec §3.5, §8.3). Markdown cells are
//! rendered with `pulldown-cmark` ([`markdown`], spec §3.7, §12.2).
//!
//! Every command of the window is a named action in one registry ([`commands`], spec §3.1,
//! F-018), with its default keys per platform; the user's keymap file replaces those it names
//! ([`keymap`], spec §10.6), and the command palette lists them ([`palette`]). [`init`] binds
//! the keys.
//!
//! # The daemon
//!
//! The window is a client of the per-user daemon (spec §6.1): [`daemon`] connects, starting the
//! daemon if it is absent, shows the state of the connection, reconnects by itself, and passes
//! what the daemon says to the notebook. A program's clipboard write (OSC 52) reaches the
//! system clipboard only through the window, after the daemon allowed it or the user did
//! ([`clipboard`], spec §12.2).
//!
//! **Nothing in this crate reaches a real daemon by default.** A real connection touches the
//! person's own environment: it creates the per-user directories of the channel, connects to
//! the daemon that serves it, and may start one. So:
//!
//! * [`AppOptions::default`] is offline. The product binary asks for
//!   [`DaemonLaunch::Autostart`] explicitly.
//! * The IPC connector is built in exactly one place, inside [`run`], which starts the real
//!   platform and so cannot be called from a headless test. [`open_main_window`], which tests
//!   do call, takes its connector as an argument and has no way to make one: a test gets a
//!   connection only by passing a connector, and a real one only by writing
//!   `ClientConnector::new` itself. A test in this file checks that this stays so.
//!
//! # Accessibility (spec §8.5)
//!
//! The pinned GPUI builds an AccessKit tree per window and hands it to the platform adapter
//! (UI Automation on Windows, NSAccessibility on macOS, AT-SPI on Linux). Console never opts
//! out (`Application::new_inaccessible`). An element appears in the tree only when it has
//! both an id and a role, so every element that carries meaning is built with both, plus a
//! name; see [`a11y_id`]. AccessKit reads the name of a `Role::Label` node from its *value*
//! and the name of every other node from its *label*: a label node that only has a label is
//! announced as nothing.
//!
//! # Tests
//!
//! `tests/root_view.rs` documents the headless test pattern for this crate; `tests/daemon.rs`
//! drives the window with a scripted daemon.

pub mod cell;
pub mod clipboard;
pub mod commands;
pub mod daemon;
pub mod editor;
pub mod keymap;
pub mod keys;
pub mod markdown;
pub mod notebook;
pub mod palette;
#[cfg(feature = "profile")]
pub mod profile;
pub mod rich;
mod root;
pub mod terminal;
pub mod workbench;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use console_domain::ids::ViewId;
use console_protocol::Channel;
use gpui::{
    App, AppContext as _, Bounds, DisplayId, TitlebarOptions, WindowBounds, WindowHandle,
    WindowOptions, px, size,
};

use crate::daemon::{ClientConnector, Connector, DaemonConnection, DaemonStart};

pub use daemon::DaemonStatus;
pub use root::{
    CACHE_DELAY, RootView, ShellText, TOAST_TIME, a11y_id, divider_id, sidebar_button_id,
    sidebar_item_id,
};

/// Title of the main window (spec §3.1). It also labels the root of the accessibility tree.
pub const WINDOW_TITLE: &str = "Console";

/// Initial size of the main window, in logical pixels.
const INITIAL_WINDOW_SIZE: (f32, f32) = (1100., 700.);
/// Smallest size the main window can be resized to, in logical pixels.
const MIN_WINDOW_SIZE: (f32, f32) = (480., 320.);

/// How the application relates to the daemon (spec §6.1, §6.8 "Start and discovery").
///
/// Only [`run`] acts on it. There is deliberately no default: whoever wants a connection
/// says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonLaunch {
    /// Connect to the channel's daemon and start it when it is absent. What the product
    /// binary asks for.
    Autostart,
    /// Connect to a daemon that is already running, and keep trying; never start one.
    ConnectOnly,
    /// No connection at all: the window shows the shell and [`DaemonStatus::Offline`].
    Offline,
}

/// Where the main window opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowPlacement {
    /// Where GPUI puts a new window: centred on the primary display.
    #[default]
    Default,
    /// On a display that is not the primary one. For tests that must show a real window on a
    /// machine somebody is using: if there is no other display, the window is not opened at
    /// all ([`RunError::NoOtherDisplay`]) rather than put in front of that person.
    AvoidPrimaryDisplay,
}

/// Start-up options of the GUI application (spec §6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppOptions {
    /// The release channel whose daemon the GUI belongs to (spec §6.8). One daemon runs per
    /// user per channel; `console --channel <name>` selects it.
    pub channel: Channel,
    /// Whether the application comes to the foreground and its window takes the keyboard
    /// focus when it opens. This is about the focus only; where the window opens is
    /// [`placement`](Self::placement).
    pub activate: bool,
    /// Where the window opens.
    pub placement: WindowPlacement,
    /// Whether [`run`] connects to the daemon, and whether it may start it.
    pub daemon: DaemonLaunch,
    /// Passed as `--data-dir` to a daemon this application starts: everything the daemon
    /// stores goes under this directory. `None`: the per-user locations of the channel
    /// (spec §10.1). Tests always set it.
    pub data_dir: Option<PathBuf>,
    /// Where the window keeps its own cache of the workbench, shown before the daemon answers
    /// (spec §10.4): a directory private to the user, which must exist. `None`: no cache.
    pub cache_dir: Option<PathBuf>,
    /// How long a clipboard question takes no answer after it appeared, changed, or got the
    /// focus (spec §12.2): [`clipboard::KEY_GRACE`], or longer for tests on a desktop that
    /// must click within it; a shorter value counts as [`clipboard::KEY_GRACE`].
    pub clipboard_grace: Duration,
    /// The user's keymap file ([`keymap`], spec §10.6), read when the window opens; it need not
    /// exist. `None`: the default keys only.
    pub keymap: Option<PathBuf>,
    /// A view to show once the daemon lists it (`console runbook open` starts the window with
    /// the view it made). `None`: the view the window showed last.
    pub show_view: Option<ViewId>,
}

impl Default for AppOptions {
    /// The stable channel, activated, in the default place, and **offline**: the library
    /// default reaches no daemon. `apps/console-gui` sets [`DaemonLaunch::Autostart`] itself.
    fn default() -> Self {
        Self {
            channel: Channel::stable(),
            activate: true,
            placement: WindowPlacement::Default,
            daemon: DaemonLaunch::Offline,
            data_dir: None,
            cache_dir: None,
            clipboard_grace: clipboard::KEY_GRACE,
            keymap: None,
            show_view: None,
        }
    }
}

/// Why the GUI application could not run.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The platform could not open the main window.
    #[error("failed to open the main window")]
    OpenWindow(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
    /// [`WindowPlacement::AvoidPrimaryDisplay`] was asked for and the primary display is the
    /// only one. No window was opened.
    #[error("there is no display other than the primary one to open the window on")]
    NoOtherDisplay,
}

/// Runs the GUI application: starts GPUI on the current platform, opens the main window and
/// blocks until the application quits (spec §8.1).
///
/// This is the only function that connects to a real daemon, as [`AppOptions::daemon`] says.
///
/// The application quits when its last window is closed on Windows and Linux, and on an
/// explicit quit on macOS (GPUI's default `QuitMode`). Quitting ends no kernel session and no
/// process (spec §3.10); the GUI owns none. A daemon this application started keeps running.
///
/// The application comes to the foreground only with [`AppOptions::activate`].
///
/// # Errors
///
/// Returns [`RunError`] if the main window cannot be opened. On macOS the event loop ends by
/// terminating the process, so this function does not return there once the application has
/// started.
pub fn run(options: AppOptions) -> Result<(), RunError> {
    let failure = Rc::new(RefCell::new(None));
    let failure_in_app = Rc::clone(&failure);
    let connector =
        client_connector(&options).map(|connector| Box::new(connector) as Box<dyn Connector>);

    gpui_platform::application().run(move |cx: &mut App| {
        match open_main_window(cx, &options, connector) {
            Ok(_) => {
                if options.activate {
                    cx.activate(true);
                }
            }
            Err(error) => {
                *failure_in_app.borrow_mut() = Some(error);
                cx.quit();
            }
        }
    });

    match failure.take() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// The IPC connector [`AppOptions::daemon`] asks for; `None` for an offline application.
///
/// The one place in this crate that builds a real connector, and [`run`] is its one caller.
fn client_connector(options: &AppOptions) -> Option<ClientConnector> {
    let start = match options.daemon {
        DaemonLaunch::Autostart => DaemonStart::IfAbsent { data_dir: options.data_dir.clone() },
        DaemonLaunch::ConnectOnly => DaemonStart::Never,
        DaemonLaunch::Offline => return None,
    };
    Some(ClientConnector::new(options.channel.clone(), start))
}

/// The first display that is not the primary one, if there is one.
fn other_display<Id: Copy + PartialEq>(displays: &[Id], primary: Option<Id>) -> Option<Id> {
    displays.iter().copied().find(|display| Some(*display) != primary)
}

/// The options the main window is opened with: titled [`WINDOW_TITLE`], resizable, centred on
/// its display. The window asks for the keyboard focus only with [`AppOptions::activate`],
/// and it is moved off the primary display only with
/// [`WindowPlacement::AvoidPrimaryDisplay`]; the two are independent.
///
/// # Errors
///
/// Returns [`RunError::NoOtherDisplay`] if the placement asks for another display and there
/// is none.
pub fn main_window_options(cx: &App, options: &AppOptions) -> Result<WindowOptions, RunError> {
    let (width, height) = INITIAL_WINDOW_SIZE;
    let (min_width, min_height) = MIN_WINDOW_SIZE;
    let display: Option<DisplayId> = match options.placement {
        WindowPlacement::Default => None,
        WindowPlacement::AvoidPrimaryDisplay => {
            let displays: Vec<DisplayId> =
                cx.displays().iter().map(|display| display.id()).collect();
            let primary = cx.primary_display().map(|display| display.id());
            Some(other_display(&displays, primary).ok_or(RunError::NoOtherDisplay)?)
        }
    };
    Ok(WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            display,
            size(px(width), px(height)),
            cx,
        ))),
        display_id: display,
        titlebar: Some(TitlebarOptions { title: Some(WINDOW_TITLE.into()), ..Default::default() }),
        focus: options.activate,
        window_min_size: Some(size(px(min_width), px(min_height))),
        ..Default::default()
    })
}

/// Binds the default keys of the whole application: the input editor's, the sidebar's, the
/// dialogs', the find field's and the palette's own, and every command's (spec §3.1, §3.3,
/// §3.8, §3.9, §8.3; [`keymap::install`] without a keymap file). Binding again replaces what
/// was bound. [`open_main_window`] binds the keys with the user's keymap file instead.
pub fn init(cx: &mut App) {
    keymap::install(cx, None);
}

/// Opens the main window with a [`RootView`] for the channel in `options` (spec §3.1), with
/// the daemon reached through `connector`; `None` opens it offline.
///
/// [`AppOptions::daemon`] is not looked at here, and this function cannot make a connector:
/// see the crate documentation. [`run`] passes the IPC connector; headless tests pass a
/// scripted one or none, and so exercise the same window, view and connection worker as the
/// application without a daemon.
///
/// # Errors
///
/// Returns [`RunError`] if the window cannot be opened where the options say.
pub fn open_main_window(
    cx: &mut App,
    options: &AppOptions,
    connector: Option<Box<dyn Connector>>,
) -> Result<WindowHandle<RootView>, RunError> {
    let channel = options.channel.clone();
    let cache_dir = options.cache_dir.clone();
    let clipboard_grace = options.clipboard_grace;
    let show_view = options.show_view;
    let window_options = main_window_options(cx, options)?;
    // The window shows the keymap file's notice, if it has one (spec §10.6).
    keymap::install(cx, options.keymap.as_deref());
    cx.open_window(window_options, |window, cx| {
        // The platform has the title from the window options already. Setting it here as well
        // gives it to the accessibility tree, and to the test platform, which keeps no other.
        window.set_window_title(WINDOW_TITLE);
        let connection =
            connector.map(|connector| cx.new(|cx| DaemonConnection::new(connector, cx)));
        cx.new(|cx| {
            let mut root =
                RootView::new(channel, connection, cache_dir, clipboard_grace, window, cx);
            if let Some(view) = show_view {
                root.show_view(view);
            }
            root
        })
    })
    .map_err(|error| RunError::OpenWindow(error.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This file without its comments, with every run of white space as one blank: the tests
    /// below look for code, however it is laid out.
    fn code() -> String {
        let lines =
            include_str!("lib.rs").lines().filter(|line| !line.trim_start().starts_with("//"));
        lines.flat_map(str::split_whitespace).collect::<Vec<_>>().join(" ")
    }

    /// The text of the function that starts with `signature`, up to the next function.
    fn function<'a>(code: &'a str, signature: &str) -> &'a str {
        let start = code.find(signature).unwrap_or_else(|| panic!("no `{signature}`"));
        let rest = &code[start..];
        let end =
            rest[signature.len()..].find(" fn ").map_or(rest.len(), |at| at + signature.len());
        &rest[..end]
    }

    /// The library default reaches no daemon: it would be the person's own.
    #[test]
    fn the_library_default_is_offline_and_builds_no_connector() {
        let options = AppOptions::default();
        assert_eq!(options.channel, Channel::stable());
        assert_eq!(options.daemon, DaemonLaunch::Offline);
        assert_eq!(options.placement, WindowPlacement::Default);
        assert_eq!(options.data_dir, None);
        assert_eq!(options.cache_dir, None);
        assert_eq!(options.keymap, None);
        assert_eq!(options.show_view, None);
        assert!(options.activate);
        assert!(client_connector(&options).is_none());
    }

    #[test]
    fn a_connector_is_built_only_when_the_options_ask_for_one() {
        let data_dir = PathBuf::from("some-dir");
        let autostart = AppOptions {
            daemon: DaemonLaunch::Autostart,
            data_dir: Some(data_dir.clone()),
            ..AppOptions::default()
        };
        let connector = client_connector(&autostart).expect("autostart connects");
        assert_eq!(connector.start(), &DaemonStart::IfAbsent { data_dir: Some(data_dir) });

        let connect_only =
            AppOptions { daemon: DaemonLaunch::ConnectOnly, ..AppOptions::default() };
        let connector = client_connector(&connect_only).expect("connect-only connects");
        assert_eq!(connector.start(), &DaemonStart::Never);

        let offline = AppOptions { daemon: DaemonLaunch::Offline, ..autostart };
        assert!(client_connector(&offline).is_none());
    }

    /// The guard of the crate documentation: the real connector is built in one place, that
    /// place is called from [`run`] only, and [`open_main_window`] neither builds a connector
    /// nor looks at the option that asks for one. (The needles are split so that this test
    /// does not find itself.)
    #[test]
    fn only_run_can_reach_a_real_daemon() {
        let code = code();
        let constructor = ["ClientConnector", "::new("].concat();
        let factory = ["client_", "connector("].concat();
        assert_eq!(code.matches(&constructor).count(), 1, "one place builds the IPC connector");
        assert!(function(&code, &format!("fn {factory}")).contains(&constructor));

        // Outside the tests the factory is named twice: its definition and its call in `run`.
        let library = code.split_once("#[cfg(test)]").expect("the tests come last").0;
        assert_eq!(library.matches(&factory).count(), 2);
        assert!(function(library, "pub fn run(").contains(&factory));

        let open = function(library, &["pub fn open_main", "_window("].concat());
        for forbidden in
            ["ClientConnector", factory.as_str(), "DaemonStart", ".daemon", "DaemonLaunch"]
        {
            assert!(!open.contains(forbidden), "`open_main_window` mentions {forbidden}");
        }
        assert!(open.contains("connector: Option<Box<dyn Connector>>"));
    }

    #[test]
    fn another_display_is_one_that_is_not_the_primary() {
        assert_eq!(other_display(&[7, 9], Some(7)), Some(9));
        assert_eq!(other_display(&[9, 7], Some(7)), Some(9));
        assert_eq!(other_display(&[7, 9, 11], Some(9)), Some(7));
        assert_eq!(other_display(&[7], Some(7)), None);
        assert_eq!(other_display::<u32>(&[], None), None);
    }

    /// Spec §8.5: Console never opts out of accessibility, and [`run`] is the only place that
    /// could. The application is activated in exactly one place, behind
    /// [`AppOptions::activate`], and nothing but that option decides about the focus.
    #[test]
    fn run_keeps_accessibility_on_and_activates_only_when_asked() {
        let code = code();
        assert!(!code.contains(&["new_", "inaccessible"].concat()));
        assert!(code.contains(&["gpui_platform::appli", "cation()"].concat()));

        let activation = ["cx.acti", "vate("].concat();
        assert_eq!(code.matches(&activation).count(), 1, "one activation, in `run`");
        let guarded = format!("if options.activate {{ {activation}true); }}");
        assert!(code.contains(&guarded), "the activation is behind `AppOptions::activate`");
        assert!(!code.contains(&[".activate_", "window("].concat()));
        assert!(
            code.contains(&["focus: options", ".activate,"].concat()),
            "the focus follows the option"
        );
        // The placement never decides about the focus, nor the focus about the placement.
        let window_options = function(&code, "pub fn main_window_options(");
        assert_eq!(window_options.matches("options.activate").count(), 1);
        assert_eq!(window_options.matches("options.placement").count(), 1);
    }
}
