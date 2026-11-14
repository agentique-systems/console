//! The root view of the main window: the placeholder application shell (spec §4.1).

use console_protocol::Channel;
use gpui::{Div, FontWeight, Role, SharedString, Stateful, Window, div, prelude::*, px, rgb};

/// Stable identifiers of the shell elements.
///
/// Each string is used three ways: as the GPUI element id, as the *author id* that AccessKit
/// exposes outside the process (UI Automation `AutomationId` on Windows, `AXIdentifier` on
/// macOS, AT-SPI `AccessibleId` on Linux), and as the `debug_selector` that headless tests
/// pass to `VisualTestContext::debug_bounds`. Keep them stable: assistive-technology scripts
/// and UI tests address elements by these names (spec §7.5).
pub mod a11y_id {
    /// The sidebar region that lists workspaces and named views.
    pub const SIDEBAR: &str = "console.sidebar";
    /// The "Workspaces" heading inside the sidebar.
    pub const SIDEBAR_HEADING: &str = "console.sidebar.heading";
    /// The content region that will hold the docked panes of the active view.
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

/// The GUI's view of its connection to the daemon, shown in the status bar (spec §4.1).
///
/// The status is always shown as text, never by colour alone (spec §7.5). Work package M0-10
/// connects the GUI to the daemon and adds the connected states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStatus {
    /// No connection to the daemon.
    Disconnected,
}

impl DaemonStatus {
    /// The text shown in the status bar and announced by assistive technology.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "Daemon: disconnected",
        }
    }
}

/// Root view of the main window: sidebar, content region and status bar (spec §4.1).
///
/// The view is a projection of daemon state (spec §7.1). It owns no PTY, process or other
/// resource, so dropping it or closing its window terminates nothing (spec §4.5).
pub struct RootView {
    channel: Channel,
    daemon_status: DaemonStatus,
}

impl RootView {
    /// Creates the root view for the daemon of `channel`. It starts disconnected.
    #[must_use]
    pub fn new(channel: Channel) -> Self {
        Self { channel, daemon_status: DaemonStatus::Disconnected }
    }

    /// The release channel whose daemon this window belongs to (spec §6.7).
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// The daemon connection status shown in the status bar.
    #[must_use]
    pub fn daemon_status(&self) -> DaemonStatus {
        self.daemon_status
    }
}

impl Render for RootView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(color::SURFACE))
            .text_color(rgb(color::TEXT))
            .text_sm()
            .child(div().flex().flex_1().min_h_0().child(sidebar()).child(content()))
            .child(status_bar(self.daemon_status))
    }
}

/// An element with one stable name for GPUI, for assistive technology and for tests; see
/// [`a11y_id`].
fn identified(id: &'static str) -> Stateful<Div> {
    div().id(id).accessibility_id(id).debug_selector(|| id.to_owned())
}

/// A region or heading: an element with an id, an accessible role and a label (spec §7.5).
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

/// A piece of text that is its own accessibility node (spec §7.5).
///
/// The node has [`Role::Label`] and carries the text as its *value*, which is where AccessKit
/// reads the name of a label from (UI Automation `Name` on Windows). GPUI's own `text!`
/// element does the same but cannot carry an external accessibility id, so it is not used.
fn text_node(id: &'static str, text: &'static str) -> Stateful<Div> {
    identified(id).role(Role::Label).aria_value(text).child(text)
}

/// The sidebar region: workspaces and named views (spec §4.1). Placeholder content.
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

/// The content region: the docked panes of the active view (spec §4.1). Empty for now.
fn content() -> Stateful<Div> {
    labelled(a11y_id::CONTENT, Role::Main, "Content").flex_1().min_w_0()
}

/// The status bar across the bottom of the window (spec §4.1).
fn status_bar(status: DaemonStatus) -> Stateful<Div> {
    labelled(a11y_id::STATUS_BAR, Role::Status, "Status bar")
        .h(px(STATUS_BAR_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .px_2()
        .bg(rgb(color::PANEL))
        .border_t_1()
        .border_color(rgb(color::BORDER))
        .child(daemon_status(status))
}

/// The daemon connection status, as text (spec §7.5: no colour-only status).
fn daemon_status(status: DaemonStatus) -> Stateful<Div> {
    text_node(a11y_id::DAEMON_STATUS, status.label())
}

#[cfg(test)]
mod tests {
    //! Accessibility semantics, element by element (spec §7.5).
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
    /// the platform adapters use). A `Label` node that only has a label has no name: the first
    /// real run of this window showed the daemon status with an empty UI Automation name for
    /// exactly that reason, while a test on `Node::label` alone passed.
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
        let bar = status_bar(DaemonStatus::Disconnected);
        assert_node(&bar, a11y_id::STATUS_BAR, Role::Status, "Status bar");
    }

    #[test]
    fn daemon_status_is_named_by_its_text() {
        let status = daemon_status(DaemonStatus::Disconnected);
        assert_node(&status, a11y_id::DAEMON_STATUS, Role::Label, "Daemon: disconnected");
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

    /// Spec §12: UI crates never touch PTY handles or VT-library internals; the UI talks to
    /// the daemon only through `console-protocol`.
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
        ] {
            assert!(!manifest.contains(forbidden), "console-ui must not depend on {forbidden}");
        }
    }
}
