//! Headless tests for the main window (spec §4.1, §7.1, §4.5). **Copy this pattern** in later
//! UI work packages.
//!
//! # The pattern
//!
//! * `#[gpui::test] fn name(cx: &mut TestAppContext)` gives a GPUI app on the *test platform*:
//!   no OS window, no GPU, no display, and a deterministic single-threaded executor. It needs
//!   the `test-support` feature of `gpui` in `[dev-dependencies]`.
//! * Open the window through the same function the real app uses ([`open_main_window`]), not a
//!   test-only constructor, so the test covers the production path.
//! * `VisualTestContext::from_window` then gives a `Window` + `App` pair. `App::open_window`
//!   draws one frame before it returns; call `cx.run_until_parked()` after anything that
//!   schedules work.
//! * Layout is asserted through `debug_selector` names: `cx.debug_bounds("<selector>")` returns
//!   the painted bounds of an element. Selectors are recorded only in debug builds of GPUI with
//!   `test-support`, so they cost nothing in the shipped app. Console uses one string per
//!   element for the GPUI id, the external accessibility id and the selector
//!   ([`console_ui::a11y_id`]).
//! * State is asserted on the entity: `window.read_with(&cx, |view, _| ..)`. Text is asserted
//!   on what the last frame showed ([`RootView::shown`]), and the title on the opened window.
//! * **No test here reaches a daemon.** The windows are opened with [`DaemonLaunch::Offline`];
//!   `daemon.rs` opens them with a scripted daemon instead. A headless test must never open
//!   the main window with the product default, which connects to the user's own daemon and
//!   starts one if it is absent.
//!
//! # What the test platform cannot do (pinned GPUI, Zed v1.28.1)
//!
//! It never activates accessibility, so no AccessKit tree is built in these tests; see
//! `test_platform_builds_no_accessibility_tree`. Role and label of each element are asserted
//! element by element in `src/root.rs`, and the real tree is checked from outside the process
//! with `tests/uia_probe.ps1` (Windows UI Automation).

use console_protocol::Channel;
use console_ui::{
    AppOptions, DaemonLaunch, DaemonStatus, RootView, WINDOW_TITLE, a11y_id, main_window_options,
    open_main_window,
};
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, WindowHandle, px, size};

/// Options for a window that talks to no daemon and does not ask for the focus.
fn offline() -> AppOptions {
    AppOptions { activate: false, daemon: DaemonLaunch::Offline, ..AppOptions::default() }
}

/// Opens the main window on the test platform, exactly as `console_ui::run` does.
fn open(
    cx: &mut TestAppContext,
    options: &AppOptions,
) -> (WindowHandle<RootView>, VisualTestContext) {
    let window = cx
        .update(|cx| open_main_window(cx, options))
        .expect("the test platform can always open a window");
    let cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    (window, cx)
}

/// The painted bounds of a shell element, which must exist and have a real area.
fn painted(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    let bounds =
        cx.debug_bounds(selector).unwrap_or_else(|| panic!("element `{selector}` was not painted"));
    assert!(
        bounds.size.width > px(0.) && bounds.size.height > px(0.),
        "element `{selector}` has no area: {bounds:?}"
    );
    bounds
}

#[gpui::test]
fn root_view_renders_headless(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, &offline());

    // Exactly one window, and it is a test window: nothing appeared on screen.
    assert_eq!(cx.windows().len(), 1);

    // Spec §4.1: the status bar reports the daemon connection as text. This window has none.
    let status = window.read_with(&cx, |root, cx| root.daemon_status(cx)).unwrap();
    assert_eq!(status, DaemonStatus::Offline);
    assert!(window.read_with(&cx, |root, _| root.connection().is_none()).unwrap());
    // What the frame showed, not what a constant says (STATUS F-5).
    let shown = window.read_with(&cx, |root, _| root.shown().clone()).unwrap();
    assert_eq!(shown.status, "Daemon: offline");
    assert_eq!(shown.toy, "Toy resource: none");
    assert_eq!(shown.warning, None);

    // The status text, the toy resource and the sidebar heading were laid out and painted.
    painted(&mut cx, a11y_id::DAEMON_STATUS);
    painted(&mut cx, a11y_id::TOY);
    painted(&mut cx, a11y_id::SIDEBAR_HEADING);
    assert_eq!(cx.debug_bounds(a11y_id::DAEMON_WARNING), None);
}

/// Spec §2.4 M-07: an offline window has nothing that could wake it. It renders its first
/// frame and then nothing, and it never asks for another frame.
#[gpui::test]
fn an_offline_window_is_rendered_once_and_then_idle(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, &offline());
    let frames = window.read_with(&cx, |root, _| root.render_count()).unwrap();
    assert!(frames >= 1);
    for _ in 0..50 {
        cx.executor().advance_clock(std::time::Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 0);
    }
    assert_eq!(window.read_with(&cx, |root, _| root.render_count()).unwrap(), frames);
}

#[gpui::test]
fn shell_regions_follow_the_default_layout(cx: &mut TestAppContext) {
    let (_window, mut cx) = open(cx, &offline());
    let viewport = cx.update(|window, _| window.viewport_size());

    let sidebar = painted(&mut cx, a11y_id::SIDEBAR);
    let heading = painted(&mut cx, a11y_id::SIDEBAR_HEADING);
    let content = painted(&mut cx, a11y_id::CONTENT);
    let toy = painted(&mut cx, a11y_id::TOY);
    let status_bar = painted(&mut cx, a11y_id::STATUS_BAR);
    let daemon_status = painted(&mut cx, a11y_id::DAEMON_STATUS);

    // Spec §4.1: sidebar on the left, content to its right, status bar across the bottom.
    assert_eq!(sidebar.left(), px(0.));
    assert_eq!(sidebar.top(), px(0.));
    assert_eq!(content.left(), sidebar.right());
    assert_eq!(content.right(), viewport.width);
    assert_eq!(sidebar.bottom(), status_bar.top());
    assert_eq!(content.bottom(), status_bar.top());
    assert_eq!(status_bar.left(), px(0.));
    assert_eq!(status_bar.right(), viewport.width);
    assert_eq!(status_bar.bottom(), viewport.height);

    // The heading sits inside the sidebar, the daemon status inside the status bar.
    assert!(sidebar.contains(&heading.origin), "{heading:?} not in {sidebar:?}");
    assert!(status_bar.contains(&daemon_status.origin), "{daemon_status:?} not in {status_bar:?}");
    // The toy resource sits inside the content region, and the status at the right end of
    // the status bar.
    assert!(content.contains(&toy.origin), "{toy:?} not in {content:?}");
    assert!(daemon_status.right() <= status_bar.right());
    assert!(daemon_status.left() > sidebar.right(), "the short status is right-aligned");
}

#[gpui::test]
fn shell_keeps_its_layout_when_the_window_is_resized(cx: &mut TestAppContext) {
    let (_window, mut cx) = open(cx, &offline());
    let sidebar_width = painted(&mut cx, a11y_id::SIDEBAR).size.width;

    let small = size(px(640.), px(400.));
    cx.simulate_resize(small);
    cx.run_until_parked();

    let sidebar = painted(&mut cx, a11y_id::SIDEBAR);
    let content = painted(&mut cx, a11y_id::CONTENT);
    let status_bar = painted(&mut cx, a11y_id::STATUS_BAR);
    assert_eq!(sidebar.size.width, sidebar_width, "the sidebar keeps a fixed width");
    assert_eq!(content.right(), small.width);
    assert_eq!(status_bar.bottom(), small.height);
    assert_eq!(status_bar.right(), small.width);
}

#[gpui::test]
fn window_is_titled_console(cx: &mut TestAppContext) {
    assert_eq!(WINDOW_TITLE, "Console");
    let options = cx.update(|cx| main_window_options(cx, &offline()));
    let title = options.titlebar.and_then(|titlebar| titlebar.title);
    assert_eq!(title.as_deref(), Some("Console"));

    // STATUS F-5: the title of the window that was really opened.
    let (_window, mut cx) = open(cx, &offline());
    assert_eq!(cx.window_title().as_deref(), Some("Console"));
}

/// STATUS F-25: the window takes the keyboard focus only when the options say so. Probes and
/// tests open it without, so it cannot take the focus from whoever uses the machine.
#[gpui::test]
fn the_window_asks_for_the_focus_only_when_activated(cx: &mut TestAppContext) {
    let product = AppOptions::default();
    assert!(product.activate, "the product comes to the foreground");
    let focused = cx.update(|cx| main_window_options(cx, &product));
    assert!(focused.focus);
    assert_eq!(focused.display_id, None, "the product opens on the primary display");

    let quiet = cx.update(|cx| main_window_options(cx, &offline()));
    assert!(!quiet.focus, "a window that is not activated must not take the focus");
    assert!(quiet.show, "it is still shown: a probe reads it");
    // The test platform has one display, so there is no other display to prefer.
    assert_eq!(quiet.display_id, None);
}

#[gpui::test]
fn channel_option_reaches_the_root_view(cx: &mut TestAppContext) {
    assert_eq!(AppOptions::default().channel, Channel::stable());

    let options = AppOptions { channel: Channel::preview(), ..offline() };
    let (window, cx) = open(cx, &options);
    let channel = window.read_with(&cx, |root, _| root.channel().clone()).unwrap();
    assert_eq!(channel, Channel::preview());
}

/// Characterisation of the pinned GPUI (Zed v1.28.1): accessibility is *enabled* for a test
/// window, but the test platform never *activates* it (`TestWindow` keeps the no-op
/// `PlatformWindow::a11y_init`), so no AccessKit tree is built headless.
///
/// If this test fails after a GPUI upgrade, the test platform has learned to build a tree:
/// replace it with assertions on `Window::debug_a11y_tree_json` for the nodes in
/// [`console_ui::a11y_id`].
#[gpui::test]
fn test_platform_builds_no_accessibility_tree(cx: &mut TestAppContext) {
    let (_window, mut cx) = open(cx, &offline());
    let (enabled, active, tree) = cx.update(|window, _| {
        (window.is_a11y_enabled(), window.is_a11y_active(), window.debug_a11y_tree_json())
    });
    assert!(enabled, "Console must not opt out of accessibility (spec §7.5)");
    assert!(!active, "the test platform activated accessibility: assert on the real tree now");
    assert_eq!(tree, None);
}

/// Spec §4.5: closing a window never terminates a resource. An offline window has no
/// connection either, so closing it only removes the window. (`daemon.rs` closes a connected
/// one.)
#[gpui::test]
fn closing_the_window_only_removes_the_window(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, &offline());
    let root = window.entity(&cx).unwrap().downgrade();

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();

    assert!(cx.windows().is_empty());
    assert!(root.upgrade().is_none(), "the root view is released with its window");
}
