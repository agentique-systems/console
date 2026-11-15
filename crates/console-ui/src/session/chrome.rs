//! The session view's own elements around the blocks: the sync status line, the "jump to
//! bottom" control, the notes under a block header, and the input method's preedit text
//! (spec §7.2, §7.5).
//!
//! Every one that carries meaning has an id, a role and a name, and says what it says in
//! text: none of them is recognisable by colour alone (spec §7.5).

use console_domain::{BlockId, DocumentId};
use console_render::document::{BlockView, SyncState, VerificationLostReason};
use gpui::{
    AnyElement, App, Div, ElementId, Pixels, Role, SharedString, Size, Stateful, Window, div,
    prelude::*, px,
};

use crate::blocks::{BlockTheme, display_command, generic_output_header};
use crate::terminal::TerminalTheme;

/// Accessible name of the container that holds the blocks of a session (spec §7.5).
pub const LIST_LABEL: &str = "Session blocks";
/// Accessible name of the element that takes the terminal's keyboard input.
pub const TERMINAL_LABEL: &str = "Terminal";
/// Accessible name of the rows of a block. Their text is the node's value, bounded by the
/// rows on screen and by [`REGION_TEXT_MAX_BYTES`](crate::terminal::REGION_TEXT_MAX_BYTES).
pub const ROWS_LABEL: &str = "Terminal output";
/// Accessible name of the alt screen (spec §7.5: "the alt screen exposes the current screen
/// text"), bounded like [`ROWS_LABEL`].
pub const ALT_SCREEN_LABEL: &str = "Terminal screen";
/// Accessible name and visible text of the control that returns to the newest output.
pub const JUMP_LABEL: &str = "Jump to bottom";

/// Columns of a status line, a note, or the preedit text that are shown before the text is
/// cut (spec §13.2).
const LINE_MAX_COLS: usize = 240;

/// A [`String`] id as a GPUI element id.
fn element_id(id: &str) -> ElementId {
    ElementId::Name(SharedString::from(id.to_owned()))
}

/// The id of the view of `document`: its GPUI element id, external accessibility id (spec
/// §7.5) and debug selector. The ids below extend it.
#[must_use]
pub fn root_id(document: DocumentId) -> String {
    format!("console.session.{document}")
}

/// The id of the element that takes the keyboard input of the session of `document`.
#[must_use]
pub fn terminal_id(document: DocumentId) -> String {
    format!("console.session.{document}.terminal")
}

/// The id of the sync status line of `document`.
#[must_use]
pub fn status_id(document: DocumentId) -> String {
    format!("console.session.{document}.status")
}

/// The id of the line that says the session lost its verified channel.
#[must_use]
pub fn trust_status_id(document: DocumentId) -> String {
    format!("console.session.{document}.trust")
}

/// The id of the "jump to bottom" control of `document`.
#[must_use]
pub fn jump_id(document: DocumentId) -> String {
    format!("console.session.{document}.jump")
}

/// The id of the alt-screen grid of `document`.
#[must_use]
pub fn alt_screen_id(document: DocumentId) -> String {
    format!("console.session.{document}.alt")
}

/// The id of the input method's preedit text of `document`.
#[must_use]
pub fn preedit_id(document: DocumentId) -> String {
    format!("console.session.{document}.preedit")
}

/// The id of the notes under the header of `block`.
#[must_use]
pub fn notes_id(block: BlockId) -> String {
    format!("console.block.{block}.notes")
}

/// The debug selector of the box that the chrome of `block` (its header or error block, and
/// its notes) is clipped to, for headless tests. The box is never taller than the pane.
#[must_use]
pub fn chrome_id(block: BlockId) -> String {
    format!("console.block.{block}.chrome")
}

/// One bounded line of text that did not come from this program: hidden characters are made
/// visible and the line is cut at [`LINE_MAX_COLS`] (spec §13.2), by the chrome's own rules.
fn bounded_line(text: &str) -> String {
    display_command(text, 1, LINE_MAX_COLS).lines.into_iter().next().unwrap_or_default()
}

/// What the status line says about the subscription (spec §6.5 "Reliability"), or `None`
/// while the view is in step with the daemon.
///
/// `was_live` tells a first load from a reconnect. A failure names its reason, which is a
/// refusal of the document model and holds identifiers and numbers only; it is bounded like
/// every other text here.
#[must_use]
pub fn sync_text(state: &SyncState, was_live: bool) -> Option<String> {
    match state {
        SyncState::Live => None,
        SyncState::Subscribing if was_live => Some("Reconnecting to the session…".to_owned()),
        SyncState::Subscribing => Some("Loading the session…".to_owned()),
        SyncState::AwaitingSnapshot { ignored_replays: 0 } => {
            Some("Out of step with the daemon: waiting for a fresh copy…".to_owned())
        }
        SyncState::AwaitingSnapshot { ignored_replays } => Some(format!(
            "Out of step with the daemon: waiting for a fresh copy ({ignored_replays} other \
             answers ignored)…"
        )),
        SyncState::Failed { reason } => Some(bounded_line(&format!(
            "This view stopped updating: {reason}. It shows what it last received and resumes \
             with the next connection."
        ))),
    }
}

/// What a block's header cannot show as the daemon sent it (spec §5.6 budgets, §8.2): one
/// note per defect, each a full sentence. Empty for an ordinary block.
#[must_use]
pub fn block_notes(block: &BlockView) -> Vec<&'static str> {
    let mut notes = Vec::new();
    if block.unreadable {
        notes.push("This block holds metadata this version of Console cannot read.");
    }
    if block.truncated.command {
        notes.push("The command text is cut short; copying and rerunning it are not offered.");
    }
    if block.truncated.cwd {
        notes.push("The working directory is too long to show.");
    }
    if block.truncated.kind {
        notes.push("The kind id is cut short.");
    }
    notes
}

/// What a status line is about; it decides the role, the mark and the colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatusKind {
    /// The view is catching up with the daemon ([`sync_text`]).
    Waiting,
    /// The view gave up ([`sync_text`]): an alert.
    Failed,
    /// The session lost its verified channel ([`verification_lost_text`]).
    Unverified,
}

/// What the status line says when the daemon reported that the session's verified channel
/// can no longer be trusted (contract C-1.3; spec §5.2 "Provenance is visible", §13.1): that
/// nothing of this session is verified any more, and why. Every command header carries the
/// "unverified" badge besides; this line says what happened to all of them at once.
///
/// It is shown for as long as the document model says so
/// (`DocumentView::verification_lost`), which is what this view's conversation with the
/// daemon was told. After a reconnect that is answered with a snapshot the model no longer
/// has the reason (the labels arrive already withdrawn): the lasting fact and its reason
/// are part of the session's info, which the owner of the view has and shows.
#[must_use]
pub fn verification_lost_text(reason: VerificationLostReason) -> &'static str {
    match reason {
        VerificationLostReason::ConflictingHello => {
            "This session is no longer verified: a second program announced itself as its \
             shell. Its commands are shown as unverified."
        }
        VerificationLostReason::InvalidHello => {
            "This session is no longer verified: its shell sent an announcement Console does \
             not accept. Its commands are shown as unverified."
        }
        VerificationLostReason::Unspecified => {
            "This session is no longer verified. Its commands are shown as unverified."
        }
    }
}

/// A status line: a mark and a text, over the last good content. A failure is an alert;
/// everything else a status. It offers nothing to click: reconnecting is the connection
/// worker's job.
pub(super) fn status_line(
    id: &str,
    text: &str,
    kind: StatusKind,
    theme: &BlockTheme,
) -> Stateful<Div> {
    let (role, mark, color, background, border) = match kind {
        StatusKind::Waiting => {
            (Role::Status, "…", theme.muted_text, theme.background, theme.border)
        }
        StatusKind::Failed => {
            (Role::Alert, "✗", theme.error_text, theme.error_background, theme.error_text)
        }
        StatusKind::Unverified => {
            (Role::Status, "⚠", theme.badge_text, theme.badge_background, theme.badge_text)
        }
    };
    let selector = id.to_owned();
    div()
        .id(element_id(id))
        .accessibility_id(id.to_owned())
        .debug_selector(move || selector)
        .role(role)
        .aria_label(text.to_owned())
        // Painted over the terminal: a click here is not the program's (spec §5.7).
        .block_mouse_except_scroll()
        .w_full()
        .flex_none()
        .overflow_hidden()
        .flex()
        .gap_1()
        .px_2()
        .py_1()
        .bg(background)
        .border_b_1()
        .border_color(border)
        .text_xs()
        .text_color(color)
        .child(div().flex_none().child(mark))
        .child(div().min_w_0().overflow_hidden().whitespace_nowrap().child(text.to_owned()))
}

/// The "jump to bottom" control, shown while the pane does not follow output (spec §7.2): a
/// button and a tab stop; a click, Enter or Space calls `on_jump`.
pub(super) fn jump_button(
    id: &str,
    theme: &BlockTheme,
    on_jump: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let selector = id.to_owned();
    let focus_ring = theme.focus_ring;
    div()
        .id(element_id(id))
        .accessibility_id(id.to_owned())
        .debug_selector(move || selector)
        .role(Role::Button)
        .aria_label(JUMP_LABEL)
        .tab_index(0)
        // Painted over the terminal: its click is not the program's (spec §5.7).
        .block_mouse_except_scroll()
        .flex_none()
        .px_2()
        .py_1()
        .rounded_sm()
        .bg(theme.background)
        .border_1()
        .border_color(theme.border)
        .focus(move |style| style.border_color(focus_ring))
        .text_xs()
        .text_color(theme.action_text)
        .on_click(move |_, window, cx| on_jump(window, cx))
        .child(format!("↓ {JUMP_LABEL}"))
}

/// The notes under a block header ([`block_notes`]): a text node whose value is the notes.
pub(super) fn notes_element(
    block: BlockId,
    notes: &[&'static str],
    theme: &BlockTheme,
) -> Stateful<Div> {
    let id = notes_id(block);
    let selector = id.clone();
    div()
        .id(element_id(&id))
        .accessibility_id(id)
        .debug_selector(move || selector)
        .role(Role::Label)
        .aria_value(notes.join(" "))
        .w_full()
        .flex_none()
        .overflow_hidden()
        .flex()
        .flex_col()
        .px_2()
        .bg(theme.background)
        .text_xs()
        .text_color(theme.muted_text)
        .children(notes.iter().map(|note| {
            div().overflow_hidden().whitespace_nowrap().text_ellipsis().child(format!("⚠ {note}"))
        }))
}

/// The box of a block's chrome: `body` (the header or the error block) above the block's
/// notes, as wide as the pane.
///
/// However narrow the pane and whatever the text, the chrome of one block is **never taller
/// than the pane**: what does not fit is clipped (spec §13.2). In a pane of ordinary width a
/// header is a few lines.
pub(super) fn chrome_box(
    block: BlockId,
    body: AnyElement,
    notes: &[&'static str],
    theme: &BlockTheme,
    pane: Size<Pixels>,
) -> Div {
    let selector = chrome_id(block);
    div()
        .debug_selector(move || selector)
        .w(pane.width)
        .max_h(pane.height)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(body)
        .children((!notes.is_empty()).then(|| notes_element(block, notes, theme)))
}

/// The box of a generic-output header: the chrome's thin line, centred in a box of a fixed
/// height so that the block's height is known without a layout.
pub(super) fn generic_line(width: Pixels, height: Pixels, theme: &BlockTheme) -> Div {
    div()
        .w(width)
        .h(height)
        .flex()
        .flex_col()
        .justify_center()
        .overflow_hidden()
        .child(generic_output_header(theme))
}

/// The preedit text of the input method, drawn at the cursor (spec §7.4): underlined, on the
/// terminal's background so that it covers the cells under it. It is the user's own typing,
/// bounded and clipped like every other line.
pub(super) fn preedit_element(id: &str, text: &str, theme: &TerminalTheme) -> Stateful<Div> {
    let selector = id.to_owned();
    let shown = bounded_line(text);
    div()
        .id(element_id(id))
        .accessibility_id(id.to_owned())
        .debug_selector(move || selector)
        .role(Role::Label)
        .aria_value(shown.clone())
        .flex_none()
        .overflow_hidden()
        .whitespace_nowrap()
        .bg(theme.background)
        .text_color(theme.foreground)
        .border_b_1()
        .border_color(theme.cursor)
        .child(shown)
}

/// Height of the box of a generic-output header, in logical pixels.
pub(super) const GENERIC_LINE_HEIGHT: Pixels = px(5.);

#[cfg(test)]
mod tests {
    //! Accessibility semantics, element by element, in the way of `blocks/header.rs`: the
    //! test platform builds no AccessKit tree, so the tests ask the real elements for the
    //! node data GPUI would publish.

    use console_render::document::ViewError;
    use gpui::accesskit::{Action, Node};

    use super::*;

    fn node_of(element: &Stateful<Div>) -> (ElementId, Node) {
        let id = Element::id(element).expect("an accessible element has an id");
        let role = element.a11y_role().expect("an accessible element has a role");
        let mut node = Node::new(role);
        element.write_a11y_info(&mut node);
        (id, node)
    }

    #[test]
    fn every_sync_state_but_live_has_a_text() {
        assert_eq!(sync_text(&SyncState::Live, false), None);
        assert_eq!(sync_text(&SyncState::Live, true), None);
        assert_eq!(
            sync_text(&SyncState::Subscribing, false).as_deref(),
            Some("Loading the session…")
        );
        assert_eq!(
            sync_text(&SyncState::Subscribing, true).as_deref(),
            Some("Reconnecting to the session…")
        );
        assert_eq!(
            sync_text(&SyncState::AwaitingSnapshot { ignored_replays: 0 }, true).as_deref(),
            Some("Out of step with the daemon: waiting for a fresh copy…")
        );
        let ignored = sync_text(&SyncState::AwaitingSnapshot { ignored_replays: 3 }, true);
        assert!(ignored.as_deref().is_some_and(|text| text.contains("3 other answers ignored")));

        let failed = SyncState::Failed { reason: ViewError::SnapshotPageMismatch };
        let text = sync_text(&failed, true).expect("a failure is shown");
        assert!(text.starts_with("This view stopped updating: snapshot pages are out of order"));
        assert!(text.ends_with('…') || text.ends_with("connection."), "{text}");
    }

    #[test]
    fn a_failure_text_is_one_bounded_line() {
        let failed = SyncState::Failed { reason: ViewError::Missing("a\nb\u{202e}c") };
        let text = sync_text(&failed, false).expect("a failure is shown");
        assert!(!text.contains('\n') && !text.contains('\u{202e}'), "{text:?}");
        assert!(text.chars().count() <= LINE_MAX_COLS);
    }

    #[test]
    fn the_status_line_is_a_named_status_and_a_failure_is_an_alert() {
        let theme = BlockTheme::dark();
        let (id, node) =
            node_of(&status_line("s.status", "Loading the session…", StatusKind::Waiting, &theme));
        assert_eq!(id, element_id("s.status"));
        assert_eq!(node.role(), Role::Status);
        assert_eq!(node.label(), Some("Loading the session…"));
        assert_eq!(node.author_id(), Some("s.status"));
        assert!(!node.supports_action(Action::Click), "nothing to click");
        assert!(!node.supports_action(Action::Focus), "not a tab stop");

        let (_, node) = node_of(&status_line("s.status", "stopped", StatusKind::Failed, &theme));
        assert_eq!(node.role(), Role::Alert);
        assert_eq!(node.label(), Some("stopped"));
    }

    #[test]
    fn a_lost_verified_channel_is_said_in_words_with_its_reason() {
        let texts = [
            VerificationLostReason::Unspecified,
            VerificationLostReason::ConflictingHello,
            VerificationLostReason::InvalidHello,
        ]
        .map(verification_lost_text);
        for text in texts {
            assert!(text.starts_with("This session is no longer verified"), "{text}");
            assert!(text.ends_with("Its commands are shown as unverified."), "{text}");
            assert!(text.chars().count() <= LINE_MAX_COLS && !text.contains('\n'));
        }
        // Each reason has its own sentence.
        assert!(texts[1].contains("a second program announced itself as its shell"));
        assert!(texts[2].contains("an announcement Console does not accept"));
        assert_ne!(texts[0], texts[1]);

        // The line is a named status, and not a tab stop.
        let theme = BlockTheme::dark();
        let (id, node) = node_of(&status_line("s.trust", texts[1], StatusKind::Unverified, &theme));
        assert_eq!(id, element_id("s.trust"));
        assert_eq!(node.role(), Role::Status);
        assert_eq!(node.label(), Some(texts[1]));
        assert!(!node.supports_action(Action::Focus) && !node.supports_action(Action::Click));
        // Its colours are the pair of the "unverified" badge, which the chrome's theme tests
        // hold to the contrast rule.
        for theme in [BlockTheme::dark(), BlockTheme::light(), BlockTheme::high_contrast()] {
            assert!(theme.text_pairs().iter().any(|(_, text, background)| {
                (*text, *background) == (theme.badge_text, theme.badge_background)
            }));
        }
    }

    #[test]
    fn the_jump_control_is_a_named_button_and_a_tab_stop() {
        let (id, node) = node_of(&jump_button("s.jump", &BlockTheme::dark(), |_, _| {}));
        assert_eq!(id, element_id("s.jump"));
        assert_eq!(node.role(), Role::Button);
        assert_eq!(node.label(), Some(JUMP_LABEL));
        assert_eq!(node.author_id(), Some("s.jump"));
        assert!(node.supports_action(Action::Focus));
        assert!(node.supports_action(Action::Click));
    }

    #[test]
    fn notes_are_a_text_node_that_says_every_note() {
        let block = BlockId::new();
        let notes = ["First note.", "Second note."];
        let (id, node) = node_of(&notes_element(block, &notes, &BlockTheme::dark()));
        assert_eq!(id, element_id(&notes_id(block)));
        assert_eq!(node.role(), Role::Label);
        assert_eq!(node.value(), Some("First note. Second note."));
    }

    #[test]
    fn the_preedit_text_is_bounded_and_named_by_its_value() {
        let long = "か".repeat(1000);
        let (_, node) = node_of(&preedit_element("s.preedit", &long, &TerminalTheme::dark()));
        assert_eq!(node.role(), Role::Label);
        let value = node.value().expect("the preedit text is the value");
        assert!(value.chars().count() <= LINE_MAX_COLS, "{} characters", value.chars().count());
        assert!(value.starts_with("かか"));
    }

    #[test]
    fn ids_are_derived_from_the_document_and_the_block() {
        let document = DocumentId::new();
        let root = root_id(document);
        assert_eq!(root, format!("console.session.{document}"));
        for id in [
            terminal_id(document),
            status_id(document),
            jump_id(document),
            alt_screen_id(document),
            preedit_id(document),
        ] {
            assert!(id.starts_with(&root) && id.len() > root.len(), "{id}");
        }
        let block = BlockId::new();
        assert_eq!(notes_id(block), format!("console.block.{block}.notes"));
    }

    /// A terminal with a mouse mode, a status line over its top rows and the "jump to
    /// bottom" button over a lower corner, as the view paints them.
    struct Covered {
        input: crate::input::TerminalInput,
        jumps: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl gpui::Render for Covered {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let theme = BlockTheme::dark();
            let jumps = self.jumps.clone();
            div()
                .size_full()
                .relative()
                .child(self.input.element(div().w(px(400.)).h(px(300.))))
                .child(div().absolute().top_0().left_0().w(px(400.)).child(status_line(
                    "t.status",
                    "Reconnecting",
                    StatusKind::Waiting,
                    &theme,
                )))
                .child(div().absolute().left(px(250.)).top(px(250.)).child(jump_button(
                    "t.jump",
                    &theme,
                    move |_, _| jumps.set(jumps.get() + 1),
                )))
        }
    }

    /// WP M1-22: a control painted over the terminal keeps its click from the program, and
    /// the cells beside it are still the program's.
    #[gpui::test]
    fn the_status_line_and_the_jump_button_keep_their_clicks_from_the_program(
        cx: &mut gpui::TestAppContext,
    ) {
        use console_input::{MouseMode, TerminalModes};

        use crate::input::{HostOs, InputRequest, TerminalInput};

        let sent = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let jumps = std::rc::Rc::new(std::cell::Cell::new(0));
        let window = cx.add_window({
            let (sent, jumps) = (sent.clone(), jumps.clone());
            move |_, cx| {
                let mut input =
                    TerminalInput::for_host(cx, HostOs::Windows, move |request, _, _| {
                        if let InputRequest::Send { bytes, .. } = request {
                            sent.borrow_mut().push(bytes);
                        }
                    });
                let mouse = MouseMode::ButtonEvent;
                input.set_modes(TerminalModes {
                    mouse,
                    mouse_sgr: true,
                    ..TerminalModes::default()
                });
                input.set_grid(gpui::size(px(10.), px(20.)), 40, 15);
                Covered { input, jumps }
            }
        });
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        let status = cx.debug_bounds("t.status").expect("the status line is painted");
        let jump = cx.debug_bounds("t.jump").expect("the button is painted");
        let none = gpui::Modifiers::none();

        for target in [status.center(), jump.center()] {
            cx.simulate_mouse_down(target, gpui::MouseButton::Left, none);
            cx.simulate_mouse_up(target, gpui::MouseButton::Left, none);
        }
        cx.run_until_parked();
        assert_eq!(*sent.borrow(), Vec::<Vec<u8>>::new(), "no report under a control");
        assert_eq!(jumps.get(), 1, "the button got its click");

        // Beside them, the cells are the program's.
        // Cell (10, 14): below the status line, left of the button.
        let free = gpui::point(px(105.), px(290.));
        assert!(status.bottom() < free.y && !jump.contains(&free));
        cx.simulate_mouse_down(free, gpui::MouseButton::Left, none);
        cx.run_until_parked();
        assert_eq!(*sent.borrow(), [b"\x1b[<0;11;15M".to_vec()], "a report beside the controls");
    }
}
