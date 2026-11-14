//! GPUI frontend for Console (spec §7, §12: `console-ui`).
//!
//! GPUI entities are projections of daemon state. This crate talks to the daemon only
//! through `console-protocol`; it never touches PTYs or VT-library internals, and dropping
//! an entity or closing a window never terminates a resource (spec §4.5).
//!
//! GPUI is pinned to one upstream Zed revision (ADR-016, spec §7.1) and all GPUI-specific
//! code stays in this crate: `apps/console` only calls [`run`].
//!
//! # The daemon
//!
//! The window is a client of the per-user daemon (spec §6.1): [`daemon`] connects, starting
//! the daemon if it is absent, follows a daemon-owned resource, and reconnects by itself.
//! [`AppOptions::daemon`] chooses between that, connecting only, and no connection at all.
//!
//! # Accessibility (spec §7.5)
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

pub mod blocks;
pub mod daemon;
pub mod input;
mod root;
pub mod terminal;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use console_protocol::Channel;
use gpui::{
    App, AppContext as _, Bounds, DisplayId, TitlebarOptions, WindowBounds, WindowHandle,
    WindowOptions, px, size,
};

use crate::daemon::{ClientConnector, Connector, DaemonConnection, DaemonStart};

pub use daemon::DaemonStatus;
pub use root::{RootView, ShellText, a11y_id};

/// Title of the main window (spec §4.1). It also labels the root of the accessibility tree.
pub const WINDOW_TITLE: &str = "Console";

/// Initial size of the main window, in logical pixels.
const INITIAL_WINDOW_SIZE: (f32, f32) = (1100., 700.);
/// Smallest size the main window can be resized to, in logical pixels.
const MIN_WINDOW_SIZE: (f32, f32) = (480., 320.);

/// How a window relates to the daemon (spec §6.1, §6.7 "Start and discovery").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DaemonLaunch {
    /// Connect to the channel's daemon and start it when it is absent. The product default.
    #[default]
    Autostart,
    /// Connect to a daemon that is already running, and keep trying; never start one.
    ConnectOnly,
    /// No connection at all: the window shows the shell and [`DaemonStatus::Offline`].
    Offline,
}

/// Start-up options of the GUI application (spec §6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppOptions {
    /// The release channel whose daemon the GUI belongs to (spec §6.7). One daemon runs per
    /// user per channel; `console --channel <name>` selects it.
    pub channel: Channel,
    /// Whether the application comes to the foreground and its window takes the keyboard
    /// focus when it opens. On for the product. Probes and tests turn it off: the window then
    /// opens without the focus and, when a second display exists, not on the primary one, so
    /// it does not disturb whoever is using the machine.
    pub activate: bool,
    /// Whether the window connects to the daemon, and whether it may start it.
    pub daemon: DaemonLaunch,
    /// Passed as `--data-dir` to a daemon this window starts: everything the daemon stores
    /// goes under this directory. `None`: the per-user locations of the channel (spec §10.1).
    /// Tests always set it.
    pub data_dir: Option<PathBuf>,
}

impl Default for AppOptions {
    /// The stable channel, activated, starting the daemon when it is absent.
    fn default() -> Self {
        Self {
            channel: Channel::stable(),
            activate: true,
            daemon: DaemonLaunch::default(),
            data_dir: None,
        }
    }
}

/// Why the GUI application could not run.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The platform could not open the main window.
    #[error("failed to open the main window")]
    OpenWindow(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
}

/// Runs the GUI application: starts GPUI on the current platform, opens the main window and
/// blocks until the application quits (spec §7.1).
///
/// The application quits when its last window is closed on Windows and Linux, and on an
/// explicit quit on macOS (GPUI's default `QuitMode`). Quitting never terminates a daemon
/// resource (spec §4.5); the GUI owns none. A daemon this window started keeps running.
///
/// The application comes to the foreground only with [`AppOptions::activate`].
///
/// # Errors
///
/// Returns [`RunError::OpenWindow`] if the main window cannot be opened. On macOS the event
/// loop ends by terminating the process, so this function does not return there once the
/// application has started.
pub fn run(options: AppOptions) -> Result<(), RunError> {
    let failure = Rc::new(RefCell::new(None));
    let failure_in_app = Rc::clone(&failure);

    gpui_platform::application().run(move |cx: &mut App| match open_main_window(cx, &options) {
        Ok(_) => {
            if options.activate {
                cx.activate(true);
            }
        }
        Err(error) => {
            *failure_in_app.borrow_mut() = Some(error);
            cx.quit();
        }
    });

    match failure.take() {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// The display a window that must not disturb opens on: the first one that is not the primary
/// display. `None` when there is no other display; GPUI then uses the primary one.
fn quiet_display<Id: Copy + PartialEq>(displays: &[Id], primary: Option<Id>) -> Option<Id> {
    displays.iter().copied().find(|display| Some(*display) != primary)
}

/// The options the main window is opened with: titled [`WINDOW_TITLE`], resizable, centred on
/// its display.
///
/// With [`AppOptions::activate`] that is the primary display and the window takes the focus.
/// Without it the window opens unfocused and on another display when there is one.
#[must_use]
pub fn main_window_options(cx: &App, options: &AppOptions) -> WindowOptions {
    let (width, height) = INITIAL_WINDOW_SIZE;
    let (min_width, min_height) = MIN_WINDOW_SIZE;
    let display: Option<DisplayId> = if options.activate {
        None
    } else {
        let displays: Vec<DisplayId> = cx.displays().iter().map(|display| display.id()).collect();
        quiet_display(&displays, cx.primary_display().map(|display| display.id()))
    };
    WindowOptions {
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
    }
}

/// Opens the main window with a [`RootView`] for the channel in `options` (spec §4.1) and,
/// unless [`AppOptions::daemon`] is [`DaemonLaunch::Offline`], starts connecting to the
/// channel's daemon over the local IPC endpoint.
///
/// [`run`] calls this once at start-up.
///
/// # Errors
///
/// Returns [`RunError::OpenWindow`] if the platform cannot open a window.
pub fn open_main_window(
    cx: &mut App,
    options: &AppOptions,
) -> Result<WindowHandle<RootView>, RunError> {
    let start = match options.daemon {
        DaemonLaunch::Autostart => {
            Some(DaemonStart::IfAbsent { data_dir: options.data_dir.clone() })
        }
        DaemonLaunch::ConnectOnly => Some(DaemonStart::Never),
        DaemonLaunch::Offline => None,
    };
    let connector = start.map(|start| {
        Box::new(ClientConnector::new(options.channel.clone(), start)) as Box<dyn Connector>
    });
    open_main_window_with(cx, options, connector)
}

/// Opens the main window with the daemon reached through `connector`; `None` opens it offline.
/// [`AppOptions::daemon`] is not looked at.
///
/// This is [`open_main_window`] with the IPC client replaced. Headless tests call it on the
/// GPUI test platform with a scripted connector (or none), so they exercise the same window,
/// view and connection worker as the real application without a daemon.
///
/// # Errors
///
/// Returns [`RunError::OpenWindow`] if the platform cannot open a window.
pub fn open_main_window_with(
    cx: &mut App,
    options: &AppOptions,
    connector: Option<Box<dyn Connector>>,
) -> Result<WindowHandle<RootView>, RunError> {
    let channel = options.channel.clone();
    cx.open_window(main_window_options(cx, options), |window, cx| {
        // The platform has the title from the window options already. Setting it here as well
        // gives it to the accessibility tree, and to the test platform, which keeps no other.
        window.set_window_title(WINDOW_TITLE);
        let connection =
            connector.map(|connector| cx.new(|cx| DaemonConnection::new(connector, cx)));
        cx.new(|cx| RootView::new(channel, connection, cx))
    })
    .map_err(|error| RunError::OpenWindow(error.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_product_default_activates_and_starts_the_daemon() {
        let options = AppOptions::default();
        assert_eq!(options.channel, Channel::stable());
        assert!(options.activate);
        assert_eq!(options.daemon, DaemonLaunch::Autostart);
        assert_eq!(options.data_dir, None);
    }

    #[test]
    fn a_quiet_window_avoids_the_primary_display_when_there_is_another() {
        assert_eq!(quiet_display(&[7, 9], Some(7)), Some(9));
        assert_eq!(quiet_display(&[9, 7], Some(7)), Some(9));
        assert_eq!(quiet_display(&[7, 9, 11], Some(9)), Some(7));
        // One display: there is nothing to avoid, and GPUI uses the primary display.
        assert_eq!(quiet_display(&[7], Some(7)), None);
        assert_eq!(quiet_display::<u32>(&[], None), None);
    }

    /// Spec §7.5: Console never opts out of accessibility, and [`run`] is the only place that
    /// could. STATUS F-25: the application is activated in exactly one place, behind
    /// [`AppOptions::activate`]. (The needles are split so that this test does not find
    /// itself.)
    #[test]
    fn run_keeps_accessibility_on_and_activates_only_when_asked() {
        let source = include_str!("lib.rs");
        let code: String = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!code.contains(&["new_", "inaccessible"].concat()));
        assert!(code.contains(&["gpui_platform::appli", "cation()"].concat()));

        let activation = ["cx.acti", "vate("].concat();
        assert_eq!(code.matches(&activation).count(), 1, "one activation, in `run`");
        let guarded = format!("if options.activate {{\n                {activation}true);");
        assert!(code.contains(&guarded), "the activation is behind `AppOptions::activate`");
        assert!(!code.contains(&[".activate_", "window("].concat()));
        assert!(
            code.contains(&["focus: options", ".activate,"].concat()),
            "the focus follows the option"
        );
    }
}
