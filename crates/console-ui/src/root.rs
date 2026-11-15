//! The root view of the main window: the application shell (spec §4.1), what the window knows
//! about its daemon (spec §6.1, §7.1), and the window's terminal session (spec §4.1, §4.5).
//!
//! # The terminal session
//!
//! When the window's connection has a shell ([`Connector::shell`](crate::daemon::Connector)),
//! the connection worker creates a session (or attaches to the one the window showed, as
//! long as the same daemon still has it) and the root view shows it in a
//! [`SessionView`] in the content region. The root view is the pane's owner
//! (`console_ui::session`, "What the owner does"): it creates the view with a
//! [`DaemonTransport`](crate::daemon::DaemonTransport), installs the view's key bindings,
//! asks the user about a paste that needs confirmation, and performs the block actions
//! (a rerun is typed at the prompt and never submitted; a command is copied).
//!
//! The status bar shows the session's state, integration, flags, and input that was not
//! typed ([`session_label`]); when the session is lost or has ended it offers to start a new
//! one. Closing the window detaches and never ends the session (spec §4.5).

use std::time::Duration;

use console_domain::DocumentId;
use console_protocol::Channel;
use gpui::{
    App, ClipboardItem, Div, Entity, Focusable, FontWeight, Global, Role, SharedString, Stateful,
    Subscription, Task, Window, div, prelude::*, px, rgb,
};

use crate::blocks::BlockAction;
use crate::daemon::{
    DaemonConnection, DaemonStatus, TerminalShown, ToyState, session_label, toy_label,
};
use crate::input::PasteRisk;
use crate::session::{SessionView, SessionViewOptions, default_key_bindings};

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
    /// The pane of the terminal session inside the content region; present once the window
    /// has a session to show.
    pub const SESSION: &str = "console.content.session";
    /// The session's status inside the status bar: state, integration, flags.
    pub const SESSION_STATUS: &str = "console.status-bar.session";
    /// The button that starts a new session; present while the session is lost or ended.
    pub const NEW_SESSION: &str = "console.status-bar.new-session";
    /// The question about a paste that needs confirmation; present while one waits.
    pub const PASTE_QUESTION: &str = "console.status-bar.paste";
    /// The button that pastes the text in question.
    pub const PASTE_CONFIRM: &str = "console.status-bar.paste.confirm";
    /// The button that drops the text in question.
    pub const PASTE_CANCEL: &str = "console.status-bar.paste.cancel";
}

/// How long the notice of a block action stays in the status line *(tunable)*.
pub const NOTICE_TIME: Duration = Duration::from_secs(4);

/// The label of the button that starts a new session.
pub const NEW_SESSION_LABEL: &str = "Start a new session";
/// The label of the button that answers a paste question with yes.
pub const PASTE_CONFIRM_LABEL: &str = "Paste";
/// The label of the button that answers a paste question with no.
pub const PASTE_CANCEL_LABEL: &str = "Do not paste";

/// Marks an application whose session view key bindings are installed.
struct SessionKeysBound;

impl Global for SessionKeysBound {}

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
    /// The session status line ([`session_label`]); `None` for a window without a session.
    pub session: Option<String>,
    /// Whether the "start a new session" button is shown.
    pub offer_new_session: bool,
    /// The question about a paste that waits for the user's answer.
    pub paste_question: Option<String>,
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
        Self {
            status: status.label(),
            toy: toy_label(toy, toy_live),
            warning,
            session: None,
            offer_new_session: false,
            paste_question: None,
        }
    }
}

/// The question for a paste that needs the user's answer (spec §7.4, §13.2 "Paste").
#[must_use]
pub fn paste_question(text: &str, reason: PasteRisk) -> String {
    match reason {
        PasteRisk::MultiLine => {
            let lines = text.lines().count().max(2);
            format!(
                "The paste has {lines} lines, and the shell would run each line as it arrives. \
                 Paste it?"
            )
        }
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
    /// The view of the session, and the document it shows.
    session: Option<(DocumentId, Entity<SessionView>)>,
    /// What the last block action did, when there is something to say; it clears itself.
    notice: Option<String>,
    /// Clears [`notice`](Self::notice) after [`NOTICE_TIME`]; dropping it cancels that.
    notice_timer: Option<Task<()>>,
    shown: ShellText,
    renders: u64,
    /// Redraws the window when the connection has something new to show.
    _connection_changed: Option<Subscription>,
    /// Redraws the window when the session view changes (a paste question).
    _session_changed: Option<Subscription>,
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
        if connection.as_ref().is_some_and(|c| c.read(cx).terminal().is_some())
            && !cx.has_global::<SessionKeysBound>()
        {
            // Scoped to the session view's key context; installed once per application.
            cx.bind_keys(default_key_bindings());
            cx.set_global(SessionKeysBound);
        }
        Self {
            channel,
            connection,
            session: None,
            notice: None,
            notice_timer: None,
            shown: ShellText::default(),
            renders: 0,
            _connection_changed: connection_changed,
            _session_changed: None,
        }
    }

    /// The view of the window's terminal session, once it has one (spec §4.1).
    #[must_use]
    pub fn session_view(&self) -> Option<&Entity<SessionView>> {
        self.session.as_ref().map(|(_, view)| view)
    }

    /// Shows the session the connection names, in a new view when it is another one than the
    /// view shows. A session that is lost or starting names no new document: the last view
    /// stays, with what it showed.
    fn sync_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else { return };
        let Some(document) = connection.read(cx).terminal().and_then(TerminalShown::document)
        else {
            return;
        };
        if self.session.as_ref().is_some_and(|(shown, _)| *shown == document) {
            return;
        }
        let transport = connection.read(cx).transport(document);
        let options = SessionViewOptions::default();
        let view =
            cx.new(|cx| SessionView::new(document, Box::new(transport), options, window, cx));
        connection.update(cx, |connection, cx| connection.attach_view(document, &view, cx));
        self._session_changed = Some(cx.observe(&view, |_, _, cx| cx.notify()));
        // The keyboard goes to the new terminal, inside this window only.
        let focus = view.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| window.focus(&focus, cx));
        self.session = Some((document, view));
    }

    /// Performs the block actions the session view sent (spec §4.6): a rerun types the
    /// command at the prompt, as a paste, and never submits it; a copy writes the clipboard.
    fn perform_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else { return };
        let actions = connection.update(cx, |connection, _| connection.take_actions());
        for (document, block, action) in actions {
            let Some((_, view)) = self.session.as_ref().filter(|(shown, _)| *shown == document)
            else {
                continue;
            };
            let command = view
                .read(cx)
                .document()
                .block(block)
                .and_then(|block| block.command.as_ref())
                .and_then(|meta| meta.command.clone());
            let notice = match (action, command) {
                (BlockAction::Rerun, Some(command)) => {
                    let view = view.clone();
                    window.defer(cx, move |window, cx| {
                        view.update(cx, |view, cx| view.paste(&command, window, cx));
                    });
                    None
                }
                (BlockAction::CopyCommand, Some(command)) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(command));
                    Some("command copied".to_owned())
                }
                (BlockAction::Rerun | BlockAction::CopyCommand, None) => {
                    Some("the block has no command".to_owned())
                }
                (BlockAction::CopyOutput, _) => Some("copying output is not available yet".into()),
                (BlockAction::Bookmark, _) => Some("bookmarks are not available yet".to_owned()),
                (BlockAction::Export, _) => Some("export is not available yet".to_owned()),
                (BlockAction::ToggleCollapse, _) => continue,
            };
            self.show_notice(notice, cx);
        }
    }

    /// Shows `notice` in the status line for [`NOTICE_TIME`]; `None` clears the notice.
    fn show_notice(&mut self, notice: Option<String>, cx: &mut Context<Self>) {
        self.notice_timer = notice.is_some().then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(NOTICE_TIME).await;
                let _ = this.update(cx, |root, cx| {
                    root.notice = None;
                    root.notice_timer = None;
                    cx.notify();
                });
            })
        });
        self.notice = notice;
    }

    /// Starts a new session in place of one that is lost, could not be started, or has ended:
    /// what the "start a new session" button does.
    pub fn start_new_session(&mut self, cx: &mut Context<Self>) {
        if let Some(connection) = &self.connection {
            connection.update(cx, |connection, _| connection.start_new_session());
        }
    }

    fn answer_paste(&mut self, paste: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, view)) = &self.session {
            view.update(cx, |view, cx| view.confirm_paste(paste, window, cx));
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
        let Some(connection) = &self.connection else {
            return ShellText::of(&DaemonStatus::Offline, None, false, None);
        };
        let connection = connection.read(cx);
        let mut text = ShellText::of(
            connection.status(),
            connection.toy(),
            connection.toy_is_live(),
            connection.warning(),
        );
        if let Some(terminal) = connection.terminal() {
            let mut terminal = terminal.clone();
            terminal.refused_inputs = connection.refused_inputs();
            let mut label = session_label(&terminal);
            if let Some(notice) = &self.notice {
                label.push_str("; ");
                label.push_str(notice);
            }
            text.session = Some(label);
            text.offer_new_session = terminal.offers_new_session();
        }
        text.paste_question = self.session.as_ref().and_then(|(_, view)| {
            view.read(cx).pending_paste().map(|paste| paste_question(&paste.text, paste.reason))
        });
        text
    }
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_session(window, cx);
        self.perform_actions(window, cx);
        self.shown = self.text(cx);
        self.renders += 1;
        let session = self.session.as_ref().map(|(_, view)| view.clone());
        let new_session =
            cx.listener(|root, _: &gpui::ClickEvent, _, cx| root.start_new_session(cx));
        let paste = cx.listener(|root, _: &gpui::ClickEvent, window, cx| {
            root.answer_paste(true, window, cx);
        });
        let no_paste = cx.listener(|root, _: &gpui::ClickEvent, window, cx| {
            root.answer_paste(false, window, cx);
        });
        let actions = StatusActions {
            new_session: Box::new(new_session),
            paste: Box::new(paste),
            no_paste: Box::new(no_paste),
        };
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
                    .child(content(&self.shown).children(session.map(session_pane))),
            )
            .child(status_bar(&self.shown, status_controls(&self.shown, actions)))
    }
}

/// A click handler of the status bar.
type OnClick = Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static>;

/// What the status bar's buttons do.
struct StatusActions {
    new_session: OnClick,
    paste: OnClick,
    no_paste: OnClick,
}

/// The pane of the terminal session: it takes the room the content region has left.
fn session_pane(view: Entity<SessionView>) -> Stateful<Div> {
    identified(a11y_id::SESSION).flex_1().min_h_0().relative().overflow_hidden().child(view)
}

/// A button of the status bar (spec §7.5): a tab stop with a role and a name, activated by
/// a click, Enter or Space.
fn status_button(id: &'static str, label: &'static str, on_click: OnClick) -> Stateful<Div> {
    labelled(id, Role::Button, label)
        .tab_index(0)
        .flex_none()
        .px_1()
        .border_1()
        .border_color(rgb(color::BORDER))
        .rounded_sm()
        .on_click(on_click)
        .child(label)
}

/// The status bar's session part: the session status, the offer of a new session, the paste
/// question with its two answers. They go before the daemon's status.
fn status_controls(text: &ShellText, actions: StatusActions) -> Vec<Stateful<Div>> {
    let mut controls = Vec::new();
    if let Some(question) = &text.paste_question {
        controls.push(text_node(a11y_id::PASTE_QUESTION, question.clone()).min_w_0().truncate());
        controls.push(status_button(a11y_id::PASTE_CONFIRM, PASTE_CONFIRM_LABEL, actions.paste));
        controls.push(status_button(a11y_id::PASTE_CANCEL, PASTE_CANCEL_LABEL, actions.no_paste));
    }
    if let Some(session) = &text.session {
        controls.push(session_status(session.clone()));
    }
    if text.offer_new_session {
        controls.push(status_button(a11y_id::NEW_SESSION, NEW_SESSION_LABEL, actions.new_session));
    }
    controls
}

/// The session status, as text (spec §7.5: no colour-only status). It is built from daemon
/// data through bounded, sanitised text ([`session_label`]) and clipped to its box.
fn session_status(text: String) -> Stateful<Div> {
    text_node(a11y_id::SESSION_STATUS, text).flex_1().min_w_0().truncate()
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

/// The content region: the docked panes of the active view (spec §4.1). A window with a
/// terminal session shows the session there; a window without one shows the daemon-owned toy
/// resource instead. (The toy is followed either way: [`ShellText::toy`] has its text.)
fn content(text: &ShellText) -> Stateful<Div> {
    let toy = text.session.is_none().then(|| toy_resource(text));
    labelled(a11y_id::CONTENT, Role::Main, "Content")
        .flex_1()
        .min_w_0()
        .p_2()
        .flex()
        .flex_col()
        .gap_1()
        .children(toy)
}

/// The toy resource: value and sequence number, as text (spec §6.5).
fn toy_resource(text: &ShellText) -> Stateful<Div> {
    text_node(a11y_id::TOY, text.toy.clone()).flex_none()
}

/// The status bar across the bottom of the window (spec §4.1): the session's `controls`, a
/// warning about the daemon, if one applies, and the connection status. The bar has the status
/// role, whose content assistive technology treats as advisory information that changes.
fn status_bar(text: &ShellText, controls: Vec<Stateful<Div>>) -> Stateful<Div> {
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
        .children(controls)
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
        let bar = status_bar(&text(&DaemonStatus::Offline, None), Vec::new());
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
        let mut bar = status_bar(&shown, Vec::new());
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
