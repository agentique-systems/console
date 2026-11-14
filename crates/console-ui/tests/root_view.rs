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
//! * State is asserted on the entity: `window.read_with(&cx, |view, _| ..)`.
//!
//! # What the test platform cannot do (pinned GPUI, Zed v1.28.1)
//!
//! It never activates accessibility, so no AccessKit tree is built in these tests; see
//! `test_platform_builds_no_accessibility_tree`. Role and label of each element are asserted
//! element by element in `src/root.rs`, and the real tree is checked from outside the process
//! with `tests/uia_probe.ps1` (Windows UI Automation).

use console_protocol::Channel;
use console_ui::{
    AppOptions, DaemonStatus, RootView, WINDOW_TITLE, a11y_id, main_window_options,
    open_main_window,
};
use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, WindowHandle, px, size};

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
    let (window, mut cx) = open(cx, &AppOptions::default());

    // Exactly one window, and it is a test window: nothing appeared on screen.
    assert_eq!(cx.windows().len(), 1);

    // Spec §4.1: the status bar reports the daemon connection as text.
    let status = window.read_with(&cx, |root, _| root.daemon_status()).unwrap();
    assert_eq!(status, DaemonStatus::Disconnected);
    assert_eq!(status.label(), "Daemon: disconnected");

    // The status text and the sidebar heading were laid out and painted.
    painted(&mut cx, a11y_id::DAEMON_STATUS);
    painted(&mut cx, a11y_id::SIDEBAR_HEADING);
}

#[gpui::test]
fn shell_regions_follow_the_default_layout(cx: &mut TestAppContext) {
    let (_window, mut cx) = open(cx, &AppOptions::default());
    let viewport = cx.update(|window, _| window.viewport_size());

    let sidebar = painted(&mut cx, a11y_id::SIDEBAR);
    let heading = painted(&mut cx, a11y_id::SIDEBAR_HEADING);
    let content = painted(&mut cx, a11y_id::CONTENT);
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
}

#[gpui::test]
fn shell_keeps_its_layout_when_the_window_is_resized(cx: &mut TestAppContext) {
    let (_window, mut cx) = open(cx, &AppOptions::default());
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
    let options = cx.update(|cx| main_window_options(cx));
    let title = options.titlebar.and_then(|titlebar| titlebar.title);
    assert_eq!(title.as_deref(), Some("Console"));
}

#[gpui::test]
fn channel_option_reaches_the_root_view(cx: &mut TestAppContext) {
    assert_eq!(AppOptions::default().channel, Channel::stable());

    let options = AppOptions { channel: Channel::preview() };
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
    let (_window, mut cx) = open(cx, &AppOptions::default());
    let (enabled, active, tree) = cx.update(|window, _| {
        (window.is_a11y_enabled(), window.is_a11y_active(), window.debug_a11y_tree_json())
    });
    assert!(enabled, "Console must not opt out of accessibility (spec §7.5)");
    assert!(!active, "the test platform activated accessibility: assert on the real tree now");
    assert_eq!(tree, None);
}

/// Spec §4.5: closing a window never terminates a resource. In this work package the UI owns
/// no resource at all (no daemon connection, no process spawning), so closing the window only
/// removes the window.
#[gpui::test]
fn closing_the_window_only_removes_the_window(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, &AppOptions::default());
    let root = window.entity(&cx).unwrap().downgrade();

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();

    assert!(cx.windows().is_empty());
    assert!(root.upgrade().is_none(), "the root view is released with its window");
}
