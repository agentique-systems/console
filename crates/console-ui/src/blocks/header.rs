//! The header elements of a block (spec §4.6, §7.5).
//!
//! [`command_header`] draws exactly what [`header_content`] decided. The header is one
//! accessibility node (a group named by [`accessible_label`](super::accessible_label)) with a
//! button node per action. Its other parts are plain text without nodes of their own, so a
//! screen reader announces each fact once.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use console_domain::BlockId;
use gpui::{
    App, Bounds, Div, ElementId, GlobalElementId, InspectorElementId, LayoutId, Pixels, Position,
    Role, SharedString, Stateful, Style, Task, Window, div, prelude::*, px,
};

use super::model::{
    BlockAction, CommandHeaderModel, HeaderContent, HeaderPart, RunningClock, action_id,
    header_content, header_id, part_id,
};
use super::status::running_glyph;
use super::text::DisplayCommand;
use super::theme::BlockTheme;

/// The text of the trust badge on a header with unverified metadata (spec §5.2, §5.4 rule 2).
pub const UNVERIFIED_BADGE: &str = "unverified";

/// The debug selector of a generic-output header, for headless tests.
pub const GENERIC_OUTPUT_HEADER_ID: &str = "console.block.generic-output.header";

/// How often the header of a running command is drawn again (spec §2.4 M-07).
const TICK: Duration = Duration::from_secs(1);

/// The callback every action of a block is emitted through.
pub(crate) type ActionHandler = Rc<dyn Fn(BlockId, BlockAction, &mut Window, &mut App)>;

/// The header of a command block (spec §4.6): command text, status as icon and text,
/// duration, working directory, execution environment, the "unverified" badge, and the
/// actions.
///
/// * **Nothing invented** (spec §5.4 rule 6): a part whose data is absent is not drawn.
/// * **Untrusted text** (spec §13.2): command text and working directory are drawn as plain
///   text, bounded, with hidden characters made visible; see [`header_content`].
/// * **Keyboard** (spec §7.5): the header and then each action are tab stops, in that order.
///   Enter or Space on an action emits its [`BlockAction`] through `on_action`, as a click
///   does. Nothing is performed here; `Rerun` runs nothing.
/// * **Frames** (spec §2.4 M-07): the header of a closed command asks for no frame. While the
///   command runs, the header wakes the view that shows it once per second, and only while it
///   is painted; the view then calls this function again with a new
///   [`now`](CommandHeaderModel::now). With [`App::reduce_motion`] the running mark stands
///   still.
///
/// The element ids are derived from the block id ([`header_id`], [`action_id`]), so several
/// headers can be siblings. Font family and base font size are inherited from the container:
/// the block list sets the terminal font there, which has ligatures off, so that `!=` in a
/// command is not drawn as one glyph.
pub fn command_header(
    model: &CommandHeaderModel,
    theme: &BlockTheme,
    on_action: impl Fn(BlockId, BlockAction, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    CommandHeader {
        block: model.block,
        content: header_content(model),
        theme: theme.clone(),
        on_action: Rc::new(on_action),
    }
}

/// The header of a `GenericOutput` block (spec §4.6, §5.4 `NotIntegrated`).
///
/// Without shell integration there is no metadata, and none is invented: the header is a
/// thin line between two regions of output. It has no text, no status, no action and no
/// accessibility node; the output region below it is the node.
pub fn generic_output_header(theme: &BlockTheme) -> impl IntoElement {
    generic_output_line(theme)
}

fn generic_output_line(theme: &BlockTheme) -> Div {
    div()
        .debug_selector(|| GENERIC_OUTPUT_HEADER_ID.to_owned())
        .w_full()
        .h(px(1.))
        .flex_none()
        .bg(theme.border)
}

/// [`command_header`] as a component: it needs the application to know whether motion is
/// reduced.
#[derive(IntoElement)]
struct CommandHeader {
    block: BlockId,
    content: HeaderContent,
    theme: BlockTheme,
    on_action: ActionHandler,
}

impl RenderOnce for CommandHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        header_element(self.block, &self.content, &self.theme, cx.reduce_motion(), &self.on_action)
    }
}

/// A [`String`] id as a GPUI element id.
pub(crate) fn element_id(id: &str) -> ElementId {
    ElementId::Name(SharedString::from(id.to_owned()))
}

/// The header: a focusable group with the command and the actions above the facts.
fn header_element(
    block: BlockId,
    content: &HeaderContent,
    theme: &BlockTheme,
    reduce_motion: bool,
    on_action: &ActionHandler,
) -> Stateful<Div> {
    let id = header_id(block);
    let focus_ring = theme.focus_ring;

    let other_actions =
        content.actions.iter().filter(|action| **action != BlockAction::ToggleCollapse);
    let top =
        div()
            .flex()
            .items_start()
            .gap_2()
            .child(action_button(
                block,
                BlockAction::ToggleCollapse,
                content.collapsed,
                theme,
                on_action,
            ))
            .child(command_part(block, &content.command, theme))
            .child(div().flex_none().flex().gap_1().children(
                other_actions.map(|action| {
                    action_button(block, *action, content.collapsed, theme, on_action)
                }),
            ));

    div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector(move || id)
        .role(Role::Group)
        .aria_label(content.label.clone())
        .tab_index(0)
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap_1()
        .px_2()
        .py_1()
        .bg(theme.background)
        .border_1()
        .border_color(theme.border)
        .focus(move |style| style.border_color(focus_ring))
        .text_color(theme.text)
        .text_sm()
        .child(top)
        .child(facts_row(block, content, theme, reduce_motion))
}

/// The command text, or an empty spacer when no command text was received.
fn command_part(block: BlockId, command: &DisplayCommand, theme: &BlockTheme) -> Div {
    let column = div().flex_1().min_w_0().flex().flex_col();
    if command.is_empty() {
        return column;
    }
    let id = part_id(block, HeaderPart::Command);
    column
        .debug_selector(move || id)
        .children(command.lines.iter().map(|line| {
            // An empty line of a multi-line command keeps its height.
            let text = if line.is_empty() { " " } else { line.as_str() };
            div().truncate().child(SharedString::from(text.to_owned()))
        }))
        .children(
            command
                .hidden_lines_note()
                .map(|note| div().text_xs().text_color(theme.muted_text).child(note)),
        )
}

/// One fact of the header, findable in headless tests by [`part_id`].
fn part(block: BlockId, part: HeaderPart) -> Div {
    let id = part_id(block, part);
    div().debug_selector(move || id)
}

/// Status, duration, working directory, environment tag, trust badge and row count.
fn facts_row(
    block: BlockId,
    content: &HeaderContent,
    theme: &BlockTheme,
    reduce_motion: bool,
) -> Div {
    let glyph = match content.running {
        Some(clock) => running_glyph(clock.clock_ms, reduce_motion),
        None => content.status.icon.glyph(),
    };
    let status = part(block, HeaderPart::Status)
        .flex_none()
        .flex()
        .gap_1()
        .text_color(theme.status_color(content.status.role))
        .child(glyph)
        .child(content.status.text.clone());

    let mut row = div().flex().flex_wrap().items_center().gap_2().text_xs().child(status);
    if let Some(duration) = &content.duration {
        row = row.child(
            part(block, HeaderPart::Duration)
                .flex_none()
                .text_color(theme.muted_text)
                .child(duration.clone()),
        );
    }
    if let Some(cwd) = &content.cwd {
        row = row.child(
            part(block, HeaderPart::Cwd)
                .min_w_0()
                .truncate()
                .text_color(theme.muted_text)
                .child(cwd.clone()),
        );
    }
    if let Some(tag) = &content.env_tag {
        row = row.child(
            part(block, HeaderPart::EnvTag)
                .flex_none()
                .px_1()
                .rounded_sm()
                .bg(theme.tag_background)
                .text_color(theme.tag_text)
                .child(tag.clone()),
        );
    }
    if content.unverified {
        row = row.child(
            part(block, HeaderPart::TrustBadge)
                .flex_none()
                .px_1()
                .rounded_sm()
                .border_1()
                .border_color(theme.badge_text)
                .bg(theme.badge_background)
                .text_color(theme.badge_text)
                .child(UNVERIFIED_BADGE),
        );
    }
    if let Some(rows) = &content.rows {
        row = row.child(
            part(block, HeaderPart::Rows)
                .flex_none()
                .text_color(theme.muted_text)
                .child(format!("collapsed · {rows}")),
        );
    }
    if let Some(first_delay) = content.running.and_then(|clock| tick_delay(clock, reduce_motion)) {
        row = row.child(SecondTicker { first_delay });
    }
    row
}

/// How long after it is first painted the header of a running command must be drawn again;
/// `None` when nothing in it changes with time.
///
/// The running time and the running mark change when a whole second of `clock` ends. A header
/// that shows no running time, with motion reduced, shows nothing that changes.
fn tick_delay(clock: RunningClock, reduce_motion: bool) -> Option<Duration> {
    (clock.timed || !reduce_motion).then(|| Duration::from_millis(1000 - clock.clock_ms % 1000))
}

/// The button of one action: a tab stop that emits the action on click, Enter or Space.
fn action_button(
    block: BlockId,
    action: BlockAction,
    collapsed: bool,
    theme: &BlockTheme,
    on_action: &ActionHandler,
) -> Stateful<Div> {
    let id = action_id(block, action);
    let label = action.label(collapsed);
    // The collapse toggle is a disclosure triangle; its name and its expanded state are in
    // the accessibility node, and its shape, not a colour, shows the state.
    let face = match action {
        BlockAction::ToggleCollapse if collapsed => "▸",
        BlockAction::ToggleCollapse => "▾",
        _ => label,
    };
    let focus_ring = theme.focus_ring;
    let on_action = Rc::clone(on_action);

    let button = div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector(move || id)
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .flex_none()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .focus(move |style| style.border_color(focus_ring))
        .text_xs()
        .text_color(theme.action_text)
        .on_click(move |_, window, cx| on_action(block, action, window, cx))
        .child(face);
    match action {
        BlockAction::ToggleCollapse => button.aria_expanded(!collapsed),
        BlockAction::Rerun => {
            button.aria_description("Types the command into the prompt. Does not run it.")
        }
        _ => button,
    }
}

/// Wakes the view it is painted in once per second (spec §2.4 M-07, brief: "running time
/// updates at most once per second and only while the block is visible").
///
/// It draws nothing. While it is painted it keeps one timer; when the timer fires, the view
/// is notified, renders again with a new `now`, and the next paint starts the next timer.
/// The timer lives in the element state: when the header is no longer painted (the command
/// ended, or its block left the viewport) GPUI drops the state and with it the timer.
struct SecondTicker {
    /// The delay of the first timer: the rest of the current second of the running clock.
    /// Every later timer is a whole [`TICK`], so the view is never woken more often than once
    /// per second, whatever clock the caller supplies.
    first_delay: Duration,
}

/// The timer of a [`SecondTicker`], kept between frames.
struct TickerState {
    /// True until the timer has fired.
    armed: Rc<Cell<bool>>,
    /// Dropping the task cancels the timer.
    _timer: Task<()>,
}

impl IntoElement for SecondTicker {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SecondTicker {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::Name(SharedString::new_static("second-ticker")))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        // No size and out of the flow: the ticker takes no room in the row.
        let style = Style { position: Position::Absolute, ..Style::default() };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // GPUI gives an element that has an id its global id.
        let Some(id) = id else { return };
        let view = window.current_view();
        let first_delay = self.first_delay;
        window.with_element_state(id, |state: Option<TickerState>, window| {
            let state = match state {
                Some(state) if state.armed.get() => state,
                previous => {
                    let delay = if previous.is_some() { TICK } else { first_delay };
                    let armed = Rc::new(Cell::new(true));
                    let fired = Rc::clone(&armed);
                    let timer = window.spawn(cx, async move |cx| {
                        cx.background_executor().timer(delay).await;
                        fired.set(false);
                        // The window may be gone by now; then there is nothing to draw.
                        cx.update(|_, cx| cx.notify(view)).ok();
                    });
                    TickerState { armed, _timer: timer }
                }
            };
            ((), state)
        });
    }
}

#[cfg(test)]
mod tests {
    //! Accessibility semantics of the header, element by element (spec §7.5), in the way of
    //! `root.rs`: the test platform builds no AccessKit tree, so the tests ask the real
    //! elements for the node data GPUI would publish. Layout, focus and frames are tested on
    //! a headless window in `tests/blocks.rs`.

    use console_domain::{BlockLifecycle, CommandMeta, ExecEnv, ExitInfo, Timestamp, Trust};
    use gpui::accesskit::{Action, Node};

    use super::*;

    fn model() -> CommandHeaderModel {
        CommandHeaderModel {
            block: BlockId::new(),
            meta: CommandMeta {
                command: Some("cargo test".to_owned()),
                cwd: None,
                started_at: Some(Timestamp(1_000)),
                ended_at: Some(Timestamp(13_000)),
                exit: Some(ExitInfo::Code(101)),
            },
            lifecycle: BlockLifecycle::Finished,
            trust: Trust::Unverified,
            exec_env: ExecEnv::Host,
            now: Timestamp(20_000),
            collapsed: false,
            total_rows: 40,
        }
    }

    fn no_action() -> ActionHandler {
        Rc::new(|_, _, _, _| {})
    }

    /// The AccessKit node GPUI would build for `element`, with its element id.
    fn node_of(element: &Stateful<Div>) -> (ElementId, Node) {
        let id = Element::id(element).expect("an accessible element has an id");
        let role = element.a11y_role().expect("an accessible element has a role");
        let mut node = Node::new(role);
        element.write_a11y_info(&mut node);
        (id, node)
    }

    #[test]
    fn the_header_is_a_focusable_group_named_by_the_accessible_label() {
        let model = model();
        let content = header_content(&model);
        let header =
            header_element(model.block, &content, &BlockTheme::dark(), false, &no_action());
        let (id, node) = node_of(&header);

        let expected_id = header_id(model.block);
        assert_eq!(id, element_id(&expected_id));
        assert_eq!(node.role(), Role::Group);
        assert_eq!(node.label(), Some("cargo test, failed, exit code 101, 12 seconds, unverified"));
        assert_eq!(node.label(), Some(super::super::accessible_label(&model).as_str()));
        assert_eq!(node.author_id(), Some(expected_id.as_str()), "exposed outside the process");
        assert!(node.supports_action(Action::Focus), "the header is a tab stop");
        assert!(!node.supports_action(Action::Click), "the header itself performs nothing");
    }

    #[test]
    fn every_action_is_a_named_button_that_can_be_focused_and_clicked() {
        let block = BlockId::new();
        let theme = BlockTheme::dark();
        for action in BlockAction::ALL {
            let button = action_button(block, action, false, &theme, &no_action());
            let (id, node) = node_of(&button);
            let expected_id = action_id(block, action);
            assert_eq!(id, element_id(&expected_id));
            assert_eq!(node.role(), Role::Button, "{action:?}");
            assert_eq!(node.label(), Some(action.label(false)), "{action:?}");
            assert_eq!(node.author_id(), Some(expected_id.as_str()), "{action:?}");
            assert!(node.supports_action(Action::Focus), "{action:?} is a tab stop");
            assert!(node.supports_action(Action::Click), "{action:?} can be activated");
        }
    }

    #[test]
    fn the_collapse_button_states_whether_the_output_is_expanded() {
        let block = BlockId::new();
        let theme = BlockTheme::dark();
        let toggle = |collapsed| {
            node_of(&action_button(
                block,
                BlockAction::ToggleCollapse,
                collapsed,
                &theme,
                &no_action(),
            ))
            .1
        };

        let expanded = toggle(false);
        assert_eq!(expanded.label(), Some("Collapse output"));
        assert_eq!(expanded.is_expanded(), Some(true));

        let collapsed = toggle(true);
        assert_eq!(collapsed.label(), Some("Expand output"));
        assert_eq!(collapsed.is_expanded(), Some(false));

        // Only the toggle has an expanded state.
        let copy =
            node_of(&action_button(block, BlockAction::CopyOutput, false, &theme, &no_action())).1;
        assert_eq!(copy.is_expanded(), None);
    }

    #[test]
    fn rerun_says_that_it_runs_nothing() {
        let button = action_button(
            BlockId::new(),
            BlockAction::Rerun,
            false,
            &BlockTheme::dark(),
            &no_action(),
        );
        let (_, node) = node_of(&button);
        assert_eq!(node.label(), Some("Rerun"));
        assert_eq!(node.description(), Some("Types the command into the prompt. Does not run it."));
    }

    #[test]
    fn a_generic_output_header_has_no_node_and_no_metadata() {
        let line = generic_output_line(&BlockTheme::dark());
        assert_eq!(Element::id(&line), None, "no id: the line is not in the accessibility tree");
        assert_eq!(line.a11y_role(), None);
    }

    #[test]
    fn the_header_is_drawn_again_only_when_something_changes_with_time() {
        let timed = |clock_ms| RunningClock { clock_ms, timed: true };
        let untimed = |clock_ms| RunningClock { clock_ms, timed: false };

        // To the end of the current second of the running time, never sooner than that
        // and never later than a whole second.
        assert_eq!(tick_delay(timed(0), false), Some(Duration::from_millis(1000)));
        assert_eq!(tick_delay(timed(300), false), Some(Duration::from_millis(700)));
        assert_eq!(tick_delay(timed(12_999), true), Some(Duration::from_millis(1)));
        assert_eq!(tick_delay(timed(13_000), true), Some(Duration::from_millis(1000)));

        // No running time: only the running mark moves, and not with reduced motion.
        assert_eq!(tick_delay(untimed(5_250), false), Some(Duration::from_millis(750)));
        assert_eq!(tick_delay(untimed(5_250), true), None);
    }
}
