//! GPUI frontend for Console (spec §7, §12: `console-ui`).
//!
//! GPUI entities are projections of daemon state. This crate talks to the daemon only
//! through `console-protocol`; it never touches PTYs or VT-library internals, and dropping
//! an entity or closing a window never terminates a resource (spec §4.5).
//!
//! GPUI is pinned to one upstream Zed revision (ADR-016, spec §7.1) and all GPUI-specific
//! code stays in this crate: `apps/console` only calls [`run`].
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
//! `tests/root_view.rs` documents the headless test pattern for this crate.

pub mod blocks;
pub mod input;
mod root;
pub mod session;
pub mod terminal;

use std::cell::RefCell;
use std::rc::Rc;

use console_protocol::Channel;
use gpui::{
    App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowHandle, WindowOptions, px,
    size,
};

pub use root::{DaemonStatus, RootView, a11y_id};

/// Title of the main window (spec §4.1). It also labels the root of the accessibility tree.
pub const WINDOW_TITLE: &str = "Console";

/// Initial size of the main window, in logical pixels.
const INITIAL_WINDOW_SIZE: (f32, f32) = (1100., 700.);
/// Smallest size the main window can be resized to, in logical pixels.
const MIN_WINDOW_SIZE: (f32, f32) = (480., 320.);

/// Start-up options of the GUI application (spec §6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppOptions {
    /// The release channel whose daemon the GUI belongs to (spec §6.7). One daemon runs per
    /// user per channel; `console --channel <name>` selects it.
    pub channel: Channel,
}

impl Default for AppOptions {
    /// The stable channel.
    fn default() -> Self {
        Self { channel: Channel::stable() }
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
/// resource (spec §4.5); the GUI owns none.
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
        Ok(_) => cx.activate(true),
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

/// The options the main window is opened with: titled [`WINDOW_TITLE`], centred on the
/// primary display, resizable.
#[must_use]
pub fn main_window_options(cx: &App) -> WindowOptions {
    let (width, height) = INITIAL_WINDOW_SIZE;
    let (min_width, min_height) = MIN_WINDOW_SIZE;
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(width), px(height)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions { title: Some(WINDOW_TITLE.into()), ..Default::default() }),
        window_min_size: Some(size(px(min_width), px(min_height))),
        ..Default::default()
    }
}

/// Opens the main window with a [`RootView`] for the channel in `options` (spec §4.1).
///
/// [`run`] calls this once at start-up. Headless tests call it on the GPUI test platform, so
/// they exercise the same path as the real application.
///
/// # Errors
///
/// Returns [`RunError::OpenWindow`] if the platform cannot open a window.
pub fn open_main_window(
    cx: &mut App,
    options: &AppOptions,
) -> Result<WindowHandle<RootView>, RunError> {
    let channel = options.channel.clone();
    cx.open_window(main_window_options(cx), |_window, cx| cx.new(|_| RootView::new(channel)))
        .map_err(|error| RunError::OpenWindow(error.into()))
}
