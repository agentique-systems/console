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
//! # The windows
//!
//! One window is a workbench ([`workbench`], spec §3.1, §3.9, §3.10): a sidebar of workspaces
//! and views, and the shown view as a split layout of notebook panes ([`notebook`], spec §3.2).
//! The application has one or several windows (spec §2.2 "one process, many windows", F-032),
//! each with the whole workbench and its own connection to the daemon, so that each is a client
//! of its own: the daemon serializes their input and keeps the terminal size of the window that
//! typed last (spec §4.6, §7.6). Which windows show which views, and where they are, is the
//! GUI's own cache state (spec §10.4): the windows come back on the next start
//! ([`open_windows`], [`workbench::windows`]).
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
//!   platform and so cannot be called from a headless test; each window gets a clone of it.
//!   [`open_main_window`] and [`open_windows`], which tests do call, take their connectors as an
//!   argument and have no way to make one: a test gets a connection only by passing a connector,
//!   and a real one only by writing `ClientConnector::new` itself. A test in this file checks
//!   that this stays so.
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
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use console_domain::ids::{SurfaceId, ViewId};
use console_protocol::Channel;
use gpui::{
    App, AppContext as _, Bounds, DisplayId, Global, TitlebarOptions, WindowBounds, WindowHandle,
    WindowOptions, point, px, size,
};

use crate::daemon::{ClientConnector, Connector, DaemonConnection, DaemonStart, WorkbenchState};
use crate::workbench::windows::{
    DisplayArea, MAX_WINDOWS, SavedBounds, SavedWindow, WindowSet, WindowState, to_restore,
};
use crate::workbench::{Selection, cache};

pub use daemon::DaemonStatus;
use root::WindowStart;
pub use root::{
    CACHE_DELAY, RootView, ShellText, TOAST_TIME, a11y_id, divider_id, sidebar_button_id,
    sidebar_item_id,
};

/// Title of the main window (spec §3.1). It also labels the root of the accessibility tree.
pub const WINDOW_TITLE: &str = "Console";

/// The title of the window numbered `number` (from 1; the smallest number no open window has,
/// `WindowSet::next_number`): [`WINDOW_TITLE`] for 1, `Console (2)` for 2, and so on, so that a
/// person, the taskbar and assistive technology tell the windows apart (F-032, spec §8.5).
#[must_use]
pub fn window_title(number: usize) -> String {
    if number <= 1 { WINDOW_TITLE.to_owned() } else { format!("{WINDOW_TITLE} ({number})") }
}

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

/// Runs the GUI application: starts GPUI on the current platform, opens its windows
/// ([`open_windows`]) and blocks until the application quits (spec §8.1).
///
/// This is the only function that connects to a real daemon, as [`AppOptions::daemon`] says;
/// every window has a connection of its own (spec §7.6).
///
/// The application quits when its last window is closed on Windows and Linux, and on an
/// explicit quit (*Quit*, and on macOS GPUI's default `QuitMode`). Quitting ends no kernel
/// session and no process (spec §3.10); the GUI owns none. A daemon this application started
/// keeps running. Whatever ends it, the window cache keeps the windows that were open.
///
/// The application comes to the foreground only with [`AppOptions::activate`].
///
/// # Errors
///
/// Returns [`RunError`] if the first window cannot be opened. On macOS the event loop ends by
/// terminating the process, so this function does not return there once the application has
/// started.
pub fn run(options: AppOptions) -> Result<(), RunError> {
    let failure = Rc::new(RefCell::new(None));
    let failure_in_app = Rc::clone(&failure);
    let connector = client_connector(&options).map(|connector| {
        Rc::new(move || Some(Box::new(connector.clone()) as Box<dyn Connector>)) as ConnectorFactory
    });

    gpui_platform::application().run(move |cx: &mut App| {
        // Spec §10.4: the windows open when the application quits come back on the next start,
        // whatever ends it: the windows close after this.
        cx.on_app_quit(|cx| {
            cx.default_global::<AppWindows>().set.quit();
            async {}
        })
        .detach();
        match open_windows(cx, &options, connector) {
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

/// Makes the connection of a window to the daemon: every window is a client of its own (spec
/// §7.6). `None` when there is no connector to give: the window is offline.
pub type ConnectorFactory = Rc<dyn Fn() -> Option<Box<dyn Connector>>>;

/// How many notebooks the windows of this GUI made are remembered *(tunable)*: enough for the
/// views being made at any one time.
const MADE_HERE: usize = 64;

/// What the windows of the application share (a GPUI global): the window set, how another
/// window is opened (the options and the connector it was started with), and the notebooks its
/// windows made.
#[derive(Default)]
pub(crate) struct AppWindows {
    /// The open windows, and what the window cache keeps of them (spec §10.4).
    pub(crate) set: WindowSet,
    options: AppOptions,
    connector: Option<ConnectorFactory>,
    /// Notebooks the windows of this GUI made, newest last: a view another window of the GUI
    /// makes for one of them does not switch a window that did not ask (spec §2.2).
    made_here: VecDeque<SurfaceId>,
}

impl Global for AppWindows {}

impl AppWindows {
    /// A window of this GUI made `surfaces`.
    pub(crate) fn made(&mut self, surfaces: impl IntoIterator<Item = SurfaceId>) {
        for surface in surfaces {
            if self.made_here.len() == MADE_HERE {
                self.made_here.pop_front();
            }
            self.made_here.push_back(surface);
        }
    }

    /// Whether a window of this GUI made `surface`.
    pub(crate) fn was_made_here(&self, surface: SurfaceId) -> bool {
        self.made_here.contains(&surface)
    }
}

/// Opens the application's windows for the channel in `options` (spec §3.1, §10.4, F-032):
/// those the window cache kept ([`AppOptions::cache_dir`]) whose view still exists, each where
/// it was and showing what it showed, else one window. Every window gets a connection of its own
/// from `connector`, and a window opened later (*New window*) too; with `None` they are
/// offline. The first window shows [`AppOptions::show_view`].
///
/// Like [`open_main_window`], this function cannot make a connector.
///
/// # Errors
///
/// Returns [`RunError`] if the first window cannot be opened where the options say; one that
/// follows and cannot be opened is left out.
pub fn open_windows(
    cx: &mut App,
    options: &AppOptions,
    connector: Option<ConnectorFactory>,
) -> Result<Vec<WindowHandle<RootView>>, RunError> {
    open_set(cx, options, connector, MAX_WINDOWS)
}

/// [`open_windows`], at most `at_most` of them.
fn open_set(
    cx: &mut App,
    options: &AppOptions,
    connector: Option<ConnectorFactory>,
    at_most: usize,
) -> Result<Vec<WindowHandle<RootView>>, RunError> {
    // The cache is read before any window is up: an open window answers every message at once
    // (spec §8.5), and the windows to open are in it.
    let cached = options.cache_dir.as_deref().and_then(cache::load);
    let (state, windows) = match cached {
        Some((state, windows)) => {
            let windows = to_restore(&state, windows);
            (Some(state), windows)
        }
        None => (None, vec![SavedWindow::default()]),
    };
    // The window shows the keymap file's notice, if it has one (spec §10.6).
    keymap::install(cx, options.keymap.as_deref());
    let app = cx.default_global::<AppWindows>();
    app.options = options.clone();
    app.connector = connector;
    let mut opened = Vec::new();
    for (index, saved) in windows.into_iter().take(at_most).enumerate() {
        let restore = state.clone().map(|state| (state, saved.selection.clone()));
        let show_view = if index == 0 { options.show_view } else { None };
        match open_window(cx, restore, saved, show_view) {
            Ok(window) => opened.push(window),
            Err(error) if opened.is_empty() => return Err(error),
            Err(error) => tracing::warn!(%error, "a window of the window set did not open"),
        }
    }
    Ok(opened)
}

/// Opens one window of the application (spec §3.1, F-032): with the options and a connection
/// from the connector the application was started with, where `saved` says (when that is on a
/// display, and the options ask for no other place), showing the workbench `restore` holds with
/// its selection until the daemon lists its own, and `show_view` once listed.
pub(crate) fn open_window(
    cx: &mut App,
    restore: Option<(WorkbenchState, Selection)>,
    saved: SavedWindow,
    show_view: Option<ViewId>,
) -> Result<WindowHandle<RootView>, RunError> {
    let app = cx.default_global::<AppWindows>();
    let options = app.options.clone();
    let connector = app.connector.as_ref().and_then(|make| make());
    let title = window_title(app.set.next_number());
    let mut window_options = main_window_options(cx, &options)?;
    if options.placement == WindowPlacement::Default
        && let Some(bounds) = saved.bounds.and_then(|bounds| on_a_display(cx, &bounds))
    {
        window_options.window_bounds = Some(window_bounds(bounds));
    }
    window_options.titlebar =
        Some(TitlebarOptions { title: Some(title.clone().into()), ..Default::default() });
    let channel = options.channel.clone();
    let cache_dir = options.cache_dir.clone();
    let clipboard_grace = options.clipboard_grace;
    cx.open_window(window_options, move |window, cx| {
        // The platform has the title from the window options already. Setting it here as well
        // gives it to the accessibility tree, and to the test platform, which keeps no other.
        window.set_window_title(&title);
        let key = cx.default_global::<AppWindows>().set.opened(saved);
        let connection =
            connector.map(|connector| cx.new(|cx| DaemonConnection::new(connector, cx)));
        let start = WindowStart { channel, cache_dir, clipboard_grace, key, restore };
        cx.new(|cx| {
            let mut root = RootView::new(start, connection, window, cx);
            if let Some(view) = show_view {
                root.show_view(view);
            }
            root
        })
    })
    .map_err(|error| RunError::OpenWindow(error.into()))
}

/// The bounds a window opens at, from what the cache kept.
fn window_bounds(saved: SavedBounds) -> WindowBounds {
    let bounds = Bounds {
        origin: point(px(saved.x), px(saved.y)),
        size: size(px(saved.width), px(saved.height)),
    };
    match saved.state {
        WindowState::Windowed => WindowBounds::Windowed(bounds),
        WindowState::Maximized => WindowBounds::Maximized(bounds),
        WindowState::Fullscreen => WindowBounds::Fullscreen(bounds),
    }
}

/// What the cache keeps of a window's bounds.
pub(crate) fn saved_bounds(bounds: WindowBounds) -> SavedBounds {
    let (inner, state) = match bounds {
        WindowBounds::Windowed(bounds) => (bounds, WindowState::Windowed),
        WindowBounds::Maximized(bounds) => (bounds, WindowState::Maximized),
        WindowBounds::Fullscreen(bounds) => (bounds, WindowState::Fullscreen),
    };
    SavedBounds {
        x: f32::from(inner.origin.x),
        y: f32::from(inner.origin.y),
        width: f32::from(inner.size.width),
        height: f32::from(inner.size.height),
        state,
    }
}

/// Where a window the cache kept at `saved` opens on the displays that are there now
/// ([`workbench::windows::placed`]): wholly on the display it overlaps most; `None` when it is
/// on none (a display unplugged since does not take a window off the screen).
fn on_a_display(cx: &App, saved: &SavedBounds) -> Option<SavedBounds> {
    let displays: Vec<DisplayArea> = cx
        .displays()
        .iter()
        .map(|display| {
            let bounds = display.bounds();
            let (origin, size) = (bounds.origin, bounds.size);
            (
                f32::from(origin.x),
                f32::from(origin.y),
                f32::from(size.width),
                f32::from(size.height),
            )
        })
        .collect();
    workbench::windows::placed(*saved, &displays)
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
/// the daemon reached through `connector`; `None` opens it offline. It shows the first window
/// the window cache kept, if any ([`open_windows`] opens them all); a window it opens later is
/// offline, the one connector being this window's.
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
    let once = RefCell::new(connector);
    let connector: ConnectorFactory = Rc::new(move || once.borrow_mut().take());
    let opened = open_set(cx, options, Some(connector), 1)?;
    opened.into_iter().next().ok_or_else(|| RunError::OpenWindow("no window opened".into()))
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
        // Nor do the functions that open the windows: every window's connector is passed in.
        for signature in [
            ["pub fn open_", "windows("].concat(),
            ["fn open_", "set("].concat(),
            ["pub(crate) fn open_", "window("].concat(),
        ] {
            let body = function(library, &signature);
            for forbidden in
                ["ClientConnector", factory.as_str(), "DaemonStart", ".daemon", "DaemonLaunch"]
            {
                assert!(!body.contains(forbidden), "`{signature}` mentions {forbidden}");
            }
        }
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

    /// Spec §10.4: a window comes back wholly on a display that is there, never larger than
    /// it; a window on no display opens where a new one does.
    #[gpui::test]
    fn a_restored_window_comes_back_on_a_display(cx: &mut gpui::TestAppContext) {
        let display = cx.update(|cx| cx.displays().first().map(|display| display.bounds()));
        let display = display.expect("the test platform has a display");
        let (left, top) = (f32::from(display.origin.x), f32::from(display.origin.y));
        let (width, height) = (f32::from(display.size.width), f32::from(display.size.height));
        let at = |x: f32, y: f32, w: f32, h: f32| SavedBounds {
            x,
            y,
            width: w,
            height: h,
            state: WindowState::Windowed,
        };
        fn placed(cx: &mut gpui::TestAppContext, saved: SavedBounds) -> Option<SavedBounds> {
            cx.update(|cx| on_a_display(cx, &saved))
        }

        let inside = at(left + 10., top + 20., 400., 300.);
        assert_eq!(placed(cx, inside), Some(inside), "where it was");
        // Mostly off the right edge: moved wholly onto the display.
        let off = placed(cx, at(left + width - 50., top, 400., 300.)).unwrap();
        assert_eq!((off.x, off.y, off.width), (left + width - 400., top, 400.));
        // Larger than the display: no larger than it, at its corner.
        let big = placed(cx, at(left - 100., top - 100., width * 2., height * 2.)).unwrap();
        assert_eq!((big.x, big.y, big.width, big.height), (left, top, width, height));
        // On no display (one unplugged since), or not sane: where a new window opens.
        assert_eq!(placed(cx, at(left + width + 5_000., top, 400., 300.)), None);
        assert_eq!(placed(cx, at(left, top, f32::NAN, 300.)), None);
        assert_eq!(placed(cx, at(left, top, 10., 300.)), None, "too small to be a window");
    }
}
