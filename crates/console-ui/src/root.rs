//! The root view of the main window: the application shell (spec §3.1) and what the window
//! knows about its daemon (spec §2.2, §3.1 "Daemon: connected").
//!
//! The content region holds the one pane of the view: a notebook surface
//! ([`NotebookPane`], spec §3.2). A one-pane view shows no split UI (spec §3.1).

use console_protocol::Channel;
use gpui::{
    App, Div, Entity, FontWeight, Role, SharedString, Stateful, Subscription, Window, div,
    prelude::*, px, rgb,
};

use crate::daemon::{DaemonConnection, DaemonStatus};
use crate::notebook::NotebookPane;

/// Stable identifiers of the shell elements.
///
/// Each string is used three ways: as the GPUI element id, as the *author id* that AccessKit
/// exposes outside the process (UI Automation `AutomationId` on Windows, `AXIdentifier` on
/// macOS, AT-SPI `AccessibleId` on Linux), and as the `debug_selector` that headless tests
/// pass to `VisualTestContext::debug_bounds`. Keep them stable: assistive-technology scripts
/// and UI tests address elements by these names (spec §8.5).
pub mod a11y_id {
    /// The sidebar region that lists workspaces and named views.
    pub const SIDEBAR: &str = "console.sidebar";
    /// The "Workspaces" heading inside the sidebar.
    pub const SIDEBAR_HEADING: &str = "console.sidebar.heading";
    /// The content region that holds the panes of the active view.
    pub const CONTENT: &str = "console.content";
    /// The status bar across the bottom of the window.
    pub const STATUS_BAR: &str = "console.status-bar";
    /// The daemon connection status inside the status bar.
    pub const DAEMON_STATUS: &str = "console.status-bar.daemon";
}

/// Placeholder palette. Themes are a later milestone; these values only have to keep the
/// text readable (contrast above 7:1 against the backgrounds).
mod color {
    pub const SURFACE: u32 = 0x1e1e2e;
    pub const PANEL: u32 = 0x181825;
    pub const BORDER: u32 = 0x45475a;
    pub const TEXT: u32 = 0xcdd6f4;
}

/// Width of the sidebar, in logical pixels.
const SIDEBAR_WIDTH: f32 = 220.;
/// Height of the status bar, in logical pixels.
const STATUS_BAR_HEIGHT: f32 = 26.;

/// The text a frame of the shell shows about the daemon (spec §3.1, §8.5).
///
/// Each string is drawn and is also the accessible name of its element, so what a screen
/// reader announces is what is on screen. [`RootView::shown`] returns the text of the last
/// frame that was rendered.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellText {
    /// The status line: [`DaemonStatus::label`].
    pub status: String,
}

impl ShellText {
    /// The text for a connection in this state.
    #[must_use]
    pub fn of(status: &DaemonStatus) -> Self {
        Self { status: status.label() }
    }
}

/// Root view of the main window: sidebar, content region and status bar (spec §3.1).
///
/// The view is a projection of daemon state (spec §2.2). It owns no process and nothing of the
/// daemon's, so dropping it or closing its window ends nothing (spec §3.10): the connection
/// worker stops, the connection closes, and the daemon carries on.
pub struct RootView {
    channel: Channel,
    /// `None`: the window was started without a daemon connection.
    connection: Option<Entity<DaemonConnection>>,
    /// The pane of the view.
    pane: Entity<NotebookPane>,
    shown: ShellText,
    renders: u64,
    /// Redraws the window when the connection has something new to show.
    _connection_changed: Option<Subscription>,
}

impl RootView {
    /// Creates the root view for the daemon of `channel`.
    ///
    /// With a `connection` the view shows what that entity knows and is redrawn when it
    /// changes, and only then (spec §1.5 M-09); its pane shows the notebook the daemon
    /// places there. Without one the window is offline and the pane empty. The pane's input
    /// editor has the keyboard focus in `window`.
    #[must_use]
    pub fn new(
        channel: Channel,
        connection: Option<Entity<DaemonConnection>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let connection_changed =
            connection.as_ref().map(|connection| cx.observe(connection, |_, _, cx| cx.notify()));
        let pane = cx.new(|cx| NotebookPane::new(connection.clone(), window, cx));
        Self {
            channel,
            connection,
            pane,
            shown: ShellText::default(),
            renders: 0,
            _connection_changed: connection_changed,
        }
    }

    /// The release channel whose daemon this window belongs to (spec §6.8).
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// The entity that follows the daemon, unless the window is offline.
    #[must_use]
    pub fn connection(&self) -> Option<&Entity<DaemonConnection>> {
        self.connection.as_ref()
    }

    /// The pane of the view.
    #[must_use]
    pub fn pane(&self) -> &Entity<NotebookPane> {
        &self.pane
    }

    /// The daemon connection status shown in the status bar.
    #[must_use]
    pub fn daemon_status(&self, cx: &App) -> DaemonStatus {
        match &self.connection {
            Some(connection) => connection.read(cx).status().clone(),
            None => DaemonStatus::Offline,
        }
    }

    /// The text of the last frame that was rendered; empty before the first one.
    ///
    /// Tests assert on this rather than on the state: a change that was not followed by a
    /// frame does not show up here.
    #[must_use]
    pub fn shown(&self) -> &ShellText {
        &self.shown
    }

    /// How many frames of this view have been rendered. An idle window renders none (spec
    /// §1.5 M-09); tests and diagnostics read the count.
    #[must_use]
    pub fn render_count(&self) -> u64 {
        self.renders
    }
}

impl Render for RootView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.shown = ShellText::of(&self.daemon_status(cx));
        self.renders += 1;
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(color::SURFACE))
            .text_color(rgb(color::TEXT))
            .text_sm()
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(sidebar())
                    .child(content().child(self.pane.clone())),
            )
            .child(status_bar(&self.shown))
    }
}

/// An element with one stable name for GPUI, for assistive technology and for tests; see
/// [`a11y_id`].
fn identified(id: &'static str) -> Stateful<Div> {
    div().id(id).accessibility_id(id).debug_selector(|| id.to_owned())
}

/// A region or heading: an element with an id, an accessible role and a label (spec §8.5).
///
/// GPUI leaves an element out of the accessibility tree unless it has both an id and a role.
/// Text inside a labelled element is added as a plain string child, which has no id and so no
/// node of its own: the parent already carries the same string as its label, and a second
/// node would make a screen reader announce the text twice.
///
/// Not for [`Role::Label`]: AccessKit takes the name of a label node from its *value* and
/// ignores its label, so such an element would be nameless. Use [`text_node`] for text.
fn labelled(id: &'static str, role: Role, label: impl Into<SharedString>) -> Stateful<Div> {
    debug_assert!(
        role != Role::Label,
        "a `Role::Label` node is named by its value: use `text_node`"
    );
    identified(id).role(role).aria_label(label)
}

/// A piece of text that is its own accessibility node (spec §8.5).
///
/// The node has [`Role::Label`] and carries the text as its *value*, which is where AccessKit
/// reads the name of a label from (UI Automation `Name` on Windows). GPUI's own `text!`
/// element does the same but cannot carry an external accessibility id, so it is not used.
///
/// The text is drawn as it is given. A string that may come from outside this process must
/// have passed through [`display_line`](crate::daemon::display_line) first;
/// [`DaemonStatus::label`] sees to that.
fn text_node(id: &'static str, text: impl Into<SharedString>) -> Stateful<Div> {
    let text = text.into();
    identified(id).role(Role::Label).aria_value(text.clone()).child(text)
}

/// The sidebar region: workspaces and named views (spec §3.1). Placeholder content.
fn sidebar() -> Stateful<Div> {
    labelled(a11y_id::SIDEBAR, Role::Navigation, "Sidebar")
        .w(px(SIDEBAR_WIDTH))
        .flex_none()
        .flex()
        .flex_col()
        .p_2()
        .bg(rgb(color::PANEL))
        .border_r_1()
        .border_color(rgb(color::BORDER))
        .child(sidebar_heading())
}

/// The "Workspaces" heading of the sidebar.
fn sidebar_heading() -> Stateful<Div> {
    const TEXT: &str = "Workspaces";
    labelled(a11y_id::SIDEBAR_HEADING, Role::Heading, TEXT)
        .aria_level(2)
        .font_weight(FontWeight::BOLD)
        .child(TEXT)
}

/// The content region: the pane of the view (spec §3.1, §3.9).
fn content() -> Stateful<Div> {
    labelled(a11y_id::CONTENT, Role::Main, "Content").flex_1().min_w_0().min_h_0().flex().flex_col()
}

/// The status bar across the bottom of the window (spec §3.1): the connection status. The bar
/// has the status role, whose content assistive technology treats as advisory information that
/// changes.
fn status_bar(text: &ShellText) -> Stateful<Div> {
    labelled(a11y_id::STATUS_BAR, Role::Status, "Status bar")
        .h(px(STATUS_BAR_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .gap_4()
        .px_2()
        .bg(rgb(color::PANEL))
        .border_t_1()
        .border_color(rgb(color::BORDER))
        .overflow_hidden()
        .child(daemon_status(text))
}

/// The daemon connection status, as text (spec §8.5: no colour-only status).
///
/// This is the one element of the shell that draws text from outside the process (the
/// daemon's version, error messages). The string is sanitised and bounded by
/// [`DaemonStatus::label`]; the element in addition clips it to its own box: combining marks
/// are drawn above and below their line and would otherwise paint over the neighbours. A long
/// text is cut on screen with an ellipsis; the accessible name keeps the whole (bounded) text.
fn daemon_status(text: &ShellText) -> Stateful<Div> {
    text_node(a11y_id::DAEMON_STATUS, text.status.clone()).min_w_0().truncate()
}

#[cfg(test)]
mod tests {
    //! Accessibility semantics, element by element (spec §8.5).
    //!
    //! GPUI builds an AccessKit node for an element from `Element::id`, `Element::a11y_role`
    //! and `Element::write_a11y_info`. The test platform never builds the tree itself (see
    //! `tests/root_view.rs`), so these tests ask the real elements of the shell for exactly
    //! that data. The assembled tree is checked on a real window by `tests/uia_probe.ps1`.

    use gpui::ElementId;
    use gpui::accesskit::Node;

    use super::*;

    /// The AccessKit node GPUI would build for `element`, with its element id.
    fn node_of(element: &Stateful<Div>) -> (ElementId, Node) {
        let id = Element::id(element).expect("a labelled element has an id");
        let role = element.a11y_role().expect("a labelled element has a role");
        let mut node = Node::new(role);
        element.write_a11y_info(&mut node);
        (id, node)
    }

    /// The name that assistive technology is given for `node`.
    ///
    /// AccessKit takes the name of a `Role::Label` node from its *value* and the name of every
    /// other node from its *label* (`accesskit_consumer::Node::label_comes_from_value`, which
    /// the platform adapters use). A `Label` node that only has a label has no name.
    fn accessible_name(node: &Node) -> Option<&str> {
        if node.role() == Role::Label { node.value() } else { node.label() }
    }

    #[track_caller]
    fn assert_node(element: &Stateful<Div>, id: &'static str, role: Role, name: &str) {
        let (element_id, node) = node_of(element);
        assert_eq!(element_id, ElementId::from(id));
        assert_eq!(node.role(), role);
        assert_eq!(accessible_name(&node), Some(name));
        assert_eq!(node.author_id(), Some(id), "the id is exposed outside the process");
    }

    #[test]
    fn sidebar_is_a_navigation_landmark() {
        assert_node(&sidebar(), a11y_id::SIDEBAR, Role::Navigation, "Sidebar");
    }

    #[test]
    fn sidebar_heading_is_a_workspaces_heading() {
        let heading = sidebar_heading();
        assert_node(&heading, a11y_id::SIDEBAR_HEADING, Role::Heading, "Workspaces");
        assert_eq!(node_of(&heading).1.level(), Some(2));
    }

    #[test]
    fn content_is_the_main_landmark() {
        assert_node(&content(), a11y_id::CONTENT, Role::Main, "Content");
    }

    #[test]
    fn status_bar_is_a_status_region() {
        let bar = status_bar(&ShellText::of(&DaemonStatus::Offline));
        assert_node(&bar, a11y_id::STATUS_BAR, Role::Status, "Status bar");
    }

    /// The accessible name of the status node is the status text, in every state, and changes
    /// with it.
    #[test]
    fn daemon_status_is_named_by_its_text_in_every_state() {
        let states = [
            (DaemonStatus::Offline, "Daemon: offline"),
            (DaemonStatus::Connecting { attempt: 1 }, "Daemon: connecting"),
            (DaemonStatus::connected("0.1.0"), "Daemon: connected (version 0.1.0)"),
            (
                DaemonStatus::reconnecting(2, "the daemon closed the connection"),
                "Daemon: disconnected, reconnecting (attempt 2): the daemon closed the connection",
            ),
            (
                DaemonStatus::incompatible("The running daemon is older than this window."),
                "Daemon: incompatible. The running daemon is older than this window.",
            ),
        ];
        for (status, name) in states {
            let element = daemon_status(&ShellText::of(&status));
            assert_node(&element, a11y_id::DAEMON_STATUS, Role::Label, name);
        }
    }

    /// A hostile version string reaches neither the screen nor a screen reader as control
    /// characters; the element carries the sanitised text.
    #[test]
    fn daemon_strings_reach_the_element_sanitised() {
        let hostile = DaemonStatus::Connected { version: "1\u{1b}[2J\u{202e}x".to_owned() };
        let element = daemon_status(&ShellText::of(&hostile));
        let (_, node) = node_of(&element);
        let name = accessible_name(&node).expect("the status has a name");
        assert_eq!(name, "Daemon: connected (version 1⟨U+001B⟩[2J⟨U+202E⟩x)");
    }

    /// Text from the daemon cannot paint outside its own box, and nothing the status bar draws
    /// leaves the bar.
    #[test]
    fn daemon_text_is_clipped_to_its_box() {
        use gpui::Overflow;

        let shown = ShellText::of(&DaemonStatus::reconnecting(1, "a\u{301}\u{301}\u{301}"));
        let mut status = daemon_status(&shown);
        assert_eq!(status.style().overflow.x, Some(Overflow::Hidden));
        assert_eq!(status.style().overflow.y, Some(Overflow::Hidden));
        let mut bar = status_bar(&shown);
        assert_eq!(bar.style().overflow.x, Some(Overflow::Hidden));
        assert_eq!(bar.style().overflow.y, Some(Overflow::Hidden));
    }

    /// `labelled` names an element through its label, which AccessKit ignores for
    /// `Role::Label`; text nodes must be built with `text_node`.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "use `text_node`")]
    fn labelled_rejects_the_label_role() {
        let _ = labelled("console.test", Role::Label, "never named");
    }

    #[test]
    fn accessibility_ids_are_unique() {
        let ids = [
            a11y_id::SIDEBAR,
            a11y_id::SIDEBAR_HEADING,
            a11y_id::CONTENT,
            a11y_id::STATUS_BAR,
            a11y_id::DAEMON_STATUS,
        ];
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    /// Spec §14.2: `console-ui` never reaches a pseudoterminal, the emulator, or the store; it
    /// reaches the daemon only through the IPC client (`console-client`) and the contract
    /// crates.
    ///
    /// This looks at the manifest of this crate only, and is stricter than needed there: it
    /// also keeps out crates the GUI has no use for. What the crate may reach through its
    /// dependencies is the `dep-direction` rule of `cargo xtask hygiene`, on the resolved graph.
    #[test]
    fn manifest_has_no_daemon_side_dependency() {
        let manifest = include_str!("../Cargo.toml");
        for forbidden in [
            "console-pty",
            "console-terminal",
            "console-platform",
            "console-store",
            "console-mux",
            "console-blocks",
            "console-wsl",
            "console-shell",
            "consoled",
        ] {
            assert!(!manifest.contains(forbidden), "console-ui must not depend on {forbidden}");
        }
        assert!(manifest.contains("console-client"), "the daemon is reached through the client");
    }
}
