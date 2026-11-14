//! The root view of the main window: the placeholder application shell (spec §4.1) and what
//! the window knows about its daemon (spec §6.1, §7.1).

use console_protocol::Channel;
use gpui::{
    App, Div, Entity, FontWeight, Role, SharedString, Stateful, Subscription, Window, div,
    prelude::*, px, rgb,
};

use crate::daemon::{DaemonConnection, DaemonStatus, ToyState, toy_label};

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
    /// The daemon-owned toy resource inside the content region: its value and sequence
    /// number. It goes away when real terminal sessions exist.
    pub const TOY: &str = "console.content.toy";
    /// The status bar across the bottom of the window.
    pub const STATUS_BAR: &str = "console.status-bar";
    /// The daemon connection status inside the status bar.
    pub const DAEMON_STATUS: &str = "console.status-bar.daemon";
    /// A warning about the daemon inside the status bar; present only while one applies.
    pub const DAEMON_WARNING: &str = "console.status-bar.warning";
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

/// The text a frame of the shell shows about the daemon (spec §4.1, §7.5).
///
/// Each string is drawn and is also the accessible name of its element, so what a screen
/// reader announces is what is on screen. [`RootView::shown`] returns the text of the last
/// frame that was rendered.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellText {
    /// The status line: [`DaemonStatus::label`].
    pub status: String,
    /// The toy resource: [`toy_label`].
    pub toy: String,
    /// The warning line, while a warning applies.
    pub warning: Option<&'static str>,
}

impl ShellText {
    /// The text for a connection in this state. `toy_live` says whether a subscription keeps
    /// `toy` current; a copy that is not live is shown as the last known value.
    #[must_use]
    pub fn of(
        status: &DaemonStatus,
        toy: Option<&ToyState>,
        toy_live: bool,
        warning: Option<&'static str>,
    ) -> Self {
        Self { status: status.label(), toy: toy_label(toy, toy_live), warning }
    }
}

/// Root view of the main window: sidebar, content region and status bar (spec §4.1).
///
/// The view is a projection of daemon state (spec §7.1). It owns no PTY, process or other
/// resource, so dropping it or closing its window terminates nothing (spec §4.5): the
/// connection worker stops, the connection closes, and the daemon carries on.
pub struct RootView {
    channel: Channel,
    /// `None`: the window was started without a daemon connection.
    connection: Option<Entity<DaemonConnection>>,
    shown: ShellText,
    renders: u64,
    /// Redraws the window when the connection has something new to show.
    _connection_changed: Option<Subscription>,
}

impl RootView {
    /// Creates the root view for the daemon of `channel`.
    ///
    /// With a `connection` the view shows what that entity knows and is redrawn when it
    /// changes, and only then (spec §2.4 M-07). Without one the window is offline.
    #[must_use]
    pub fn new(
        channel: Channel,
        connection: Option<Entity<DaemonConnection>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let connection_changed =
            connection.as_ref().map(|connection| cx.observe(connection, |_, _, cx| cx.notify()));
        Self {
            channel,
            connection,
            shown: ShellText::default(),
            renders: 0,
            _connection_changed: connection_changed,
        }
    }

    /// The release channel whose daemon this window belongs to (spec §6.7).
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// The entity that follows the daemon, unless the window is offline.
    #[must_use]
    pub fn connection(&self) -> Option<&Entity<DaemonConnection>> {
        self.connection.as_ref()
    }

    /// The daemon connection status shown in the status bar.
    #[must_use]
    pub fn daemon_status(&self, cx: &App) -> DaemonStatus {
        match &self.connection {
            Some(connection) => connection.read(cx).status().clone(),
            None => DaemonStatus::Offline,
        }
    }

    /// The window's copy of the toy resource, once it has attached to one.
    #[must_use]
    pub fn toy(&self, cx: &App) -> Option<ToyState> {
        self.connection.as_ref().and_then(|connection| connection.read(cx).toy().copied())
    }

    /// The text of the last frame that was rendered; empty before the first one.
    ///
    /// Tests assert on this rather than on the state: a change that was not followed by a
    /// frame does not show up here.
    #[must_use]
    pub fn shown(&self) -> &ShellText {
        &self.shown
    }

    /// How many frames of this view have been rendered. An idle window renders none
    /// (spec §2.4 M-07); tests and diagnostics read the count.
    #[must_use]
    pub fn render_count(&self) -> u64 {
        self.renders
    }

    /// The text this frame shows, from the connection as it is now.
    fn text(&self, cx: &App) -> ShellText {
        match &self.connection {
            Some(connection) => {
                let connection = connection.read(cx);
                ShellText::of(
                    connection.status(),
                    connection.toy(),
                    connection.toy_is_live(),
                    connection.warning(),
                )
            }
            None => ShellText::of(&DaemonStatus::Offline, None, false, None),
        }
    }
}

impl Render for RootView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.shown = self.text(cx);
        self.renders += 1;
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(color::SURFACE))
            .text_color(rgb(color::TEXT))
            .text_sm()
            .child(div().flex().flex_1().min_h_0().child(sidebar()).child(content(&self.shown)))
            .child(status_bar(&self.shown))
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
///
/// The text is drawn as it is given. A string that may come from outside this process must
/// have passed through [`display_line`](crate::daemon::display_line) first;
/// [`DaemonStatus::label`] and [`toy_label`] see to that.
fn text_node(id: &'static str, text: impl Into<SharedString>) -> Stateful<Div> {
    let text = text.into();
    identified(id).role(Role::Label).aria_value(text.clone()).child(text)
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

/// The content region: the docked panes of the active view (spec §4.1). Until sessions exist
/// it shows the daemon-owned toy resource.
fn content(text: &ShellText) -> Stateful<Div> {
    labelled(a11y_id::CONTENT, Role::Main, "Content")
        .flex_1()
        .min_w_0()
        .p_2()
        .child(toy_resource(text))
}

/// The toy resource: value and sequence number, as text (spec §6.5).
fn toy_resource(text: &ShellText) -> Stateful<Div> {
    text_node(a11y_id::TOY, text.toy.clone())
}

/// The status bar across the bottom of the window (spec §4.1): a warning about the daemon, if
/// one applies, and the connection status. The bar has the status role, whose content
/// assistive technology treats as advisory information that changes.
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
        .children(text.warning.map(daemon_warning))
        .child(daemon_status(text))
}

/// The daemon connection status, as text (spec §7.5: no colour-only status).
///
/// This is the one element of the shell that draws text from outside the process (the
/// daemon's version, error messages). The string is sanitised and bounded by
/// [`DaemonStatus::label`]; the element in addition clips it to its own box, as the block
/// chrome does for untrusted text (spec §13.2): combining marks are drawn above and below
/// their line and would otherwise paint over the neighbours. A long text is cut on screen
/// with an ellipsis; the accessible name keeps the whole (bounded) text.
fn daemon_status(text: &ShellText) -> Stateful<Div> {
    text_node(a11y_id::DAEMON_STATUS, text.status.clone()).min_w_0().truncate()
}

/// A warning about the daemon, as text. It takes the room the status leaves.
fn daemon_warning(warning: &'static str) -> Stateful<Div> {
    text_node(a11y_id::DAEMON_WARNING, warning).flex_1().min_w_0().truncate()
}

#[cfg(test)]
mod tests {
    //! Accessibility semantics, element by element (spec §7.5).
    //!
    //! GPUI builds an AccessKit node for an element from `Element::id`, `Element::a11y_role`
    //! and `Element::write_a11y_info`. The test platform never builds the tree itself (see
    //! `tests/root_view.rs`), so these tests ask the real elements of the shell for exactly
    //! that data. The assembled tree is checked on a real window by `tests/uia_probe.ps1`.

    use console_domain::ResourceId;
    use gpui::ElementId;
    use gpui::accesskit::Node;

    use super::*;
    use crate::daemon::INSIDE_JOB_WARNING;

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

    /// The text of a window in `status`, following `toy`.
    fn text(status: &DaemonStatus, toy: Option<&ToyState>) -> ShellText {
        ShellText::of(status, toy, status.is_connected(), None)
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
        let content = content(&text(&DaemonStatus::Offline, None));
        assert_node(&content, a11y_id::CONTENT, Role::Main, "Content");
    }

    #[test]
    fn status_bar_is_a_status_region() {
        let bar = status_bar(&text(&DaemonStatus::Offline, None));
        assert_node(&bar, a11y_id::STATUS_BAR, Role::Status, "Status bar");
    }

    /// Required test 3: the accessible name of the status node is the status text, in every
    /// state, and changes with it.
    #[test]
    fn daemon_status_is_named_by_its_text_in_every_state() {
        let states = [
            (DaemonStatus::Offline, "Daemon: offline"),
            (DaemonStatus::Connecting { attempt: 1 }, "Daemon: connecting"),
            (DaemonStatus::connected("0.1.0", 4242), "Daemon: connected (version 0.1.0, PID 4242)"),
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
            let element = daemon_status(&text(&status, None));
            assert_node(&element, a11y_id::DAEMON_STATUS, Role::Label, name);
        }
    }

    #[test]
    fn toy_resource_is_named_by_its_value_and_sequence_number() {
        let toy = ToyState { resource: ResourceId::new(), value: 12, seq: 9 };
        let connected = DaemonStatus::connected("0.1.0", 1);
        assert_node(
            &toy_resource(&text(&connected, Some(&toy))),
            a11y_id::TOY,
            Role::Label,
            "Toy resource: value 12, sequence 9",
        );
        assert_node(
            &toy_resource(&text(&DaemonStatus::reconnecting(1, "gone"), Some(&toy))),
            a11y_id::TOY,
            Role::Label,
            "Toy resource: value 12, sequence 9 (last known)",
        );
        assert_node(
            &toy_resource(&text(&DaemonStatus::Offline, None)),
            a11y_id::TOY,
            Role::Label,
            "Toy resource: none",
        );
    }

    #[test]
    fn the_warning_is_a_text_node_of_its_own() {
        assert_node(
            &daemon_warning(INSIDE_JOB_WARNING),
            a11y_id::DAEMON_WARNING,
            Role::Label,
            INSIDE_JOB_WARNING,
        );
    }

    /// Spec §13.2: a hostile version string reaches neither the screen nor a screen reader as
    /// control characters; the element carries the sanitised text.
    #[test]
    fn daemon_strings_reach_the_element_sanitised() {
        let hostile = DaemonStatus::Connected { version: "1\u{1b}[2J\u{202e}x".to_owned(), pid: 5 };
        let element = daemon_status(&text(&hostile, None));
        let (_, node) = node_of(&element);
        let name = accessible_name(&node).expect("the status has a name");
        assert_eq!(name, "Daemon: connected (version 1⟨U+001B⟩[2J⟨U+202E⟩x, PID 5)");
    }

    /// Spec §13.2: text from the daemon cannot paint outside its own box, and nothing the
    /// status bar draws leaves the bar.
    #[test]
    fn daemon_text_is_clipped_to_its_box() {
        use gpui::Overflow;

        let shown = text(&DaemonStatus::reconnecting(1, "a\u{301}\u{301}\u{301}"), None);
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
            a11y_id::TOY,
            a11y_id::STATUS_BAR,
            a11y_id::DAEMON_STATUS,
            a11y_id::DAEMON_WARNING,
        ];
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    /// Spec §12: UI crates never touch PTY handles or VT-library internals; the UI reaches the
    /// daemon only through the IPC client (`console-client`) and the contract crates.
    ///
    /// This looks at the manifest of this crate only, and is stricter than needed there: it
    /// also keeps out crates the GUI has no use for. What the crate may reach through its
    /// dependencies is rule 7 of `cargo xtask hygiene`, on the resolved graph.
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
