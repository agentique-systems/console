//! The header element of a command cell (spec §3.4, §8.5).
//!
//! [`command_header`] draws exactly what [`header_content`] decided. The header is one
//! accessibility node (a group named by [`accessible_label`](super::accessible_label)) with a
//! button node per action. Its other parts are plain text without nodes of their own, so a
//! screen reader announces each fact once.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use console_domain::ids::CellId;
use gpui::{
    App, Bounds, Div, ElementId, FocusHandle, GlobalElementId, InspectorElementId, LayoutId,
    Pixels, Position, Role, SharedString, Stateful, Style, Task, Window, div, prelude::*,
};

use super::model::{
    CellAction, CommandHeaderModel, HeaderContent, HeaderPart, IMPORTED_MARKER, NOT_RUN,
    RunningClock, action_id, header_content, header_id, part_id,
};
use super::status::running_glyph;
use super::text::DisplayCommand;
use super::theme::CellTheme;

/// The text of the trust badge on a header with unverified metadata (spec §4.9).
pub const UNVERIFIED_BADGE: &str = "unverified";

/// How often the header of a running command is drawn again.
const TICK: Duration = Duration::from_secs(1);

/// The callback every action of a cell is emitted through.
pub(crate) type ActionHandler = Rc<dyn Fn(CellId, CellAction, &mut Window, &mut App)>;

/// The header of a command cell (spec §3.4): execution number, command text, status as icon
/// and text, duration, working directory, execution environment, the "unverified" badge, the
/// runbook marker, the earlier runs, and the actions.
///
/// * **Nothing invented**: a part whose data is absent is not drawn.
/// * **Untrusted text** (spec §12.2): command text and working directory are drawn as plain
///   text, bounded, with hidden characters made visible; see [`header_content`].
/// * **Keyboard** (spec §8.5): the header and then each action are tab stops, in that order.
///   Enter or Space on an action emits its [`CellAction`] through `on_action`, as a click
///   does. Nothing is performed here.
/// * **Frames** (spec §1.5 M-09): the header of a finished run asks for no frame. While the
///   run runs, the header wakes the view that shows it once per second of running time, as
///   long as the header is **in the element tree**; the view then calls this function again
///   with a new [`now`](CommandHeaderModel::now). With [`App::reduce_motion`] the running mark
///   stands still.
///
///   What is guaranteed is exactly that: a header that is not in the tree wakes nothing. GPUI
///   paints the children of a scrolling container also when they are clipped away, so a
///   running header that is merely scrolled out of sight still wakes its view. The cell list
///   must virtualise: build headers only for the cells in its visible range (spec §8.2).
///
/// The element ids are derived from the cell id ([`header_id`], [`action_id`]), so several
/// headers can be siblings. Font family and base font size are inherited from the container.
///
/// This function runs [`header_content`] on every call. A caller that renders often keeps the
/// content and uses [`command_header_from`].
///
/// The element owns what it draws: it borrows neither `model` nor `theme` (`use<F>`).
pub fn command_header<F>(
    model: &CommandHeaderModel,
    theme: &CellTheme,
    on_action: F,
) -> impl IntoElement + use<F>
where
    F: Fn(CellId, CellAction, &mut Window, &mut App) + 'static,
{
    command_header_from(model.cell, Arc::new(header_content(model)), theme, on_action)
}

/// [`command_header`] for content the caller already has.
///
/// [`header_content`] reads the whole command text, and its result changes only when the cell
/// or its run does, or once per second while the run runs. The notebook computes it when that
/// happens, keeps the [`Arc`], and passes it here on every render; nothing is derived again
/// and no string is copied to hand it over.
pub fn command_header_from<F>(
    cell: CellId,
    content: Arc<HeaderContent>,
    theme: &CellTheme,
    on_action: F,
) -> impl IntoElement + use<F>
where
    F: Fn(CellId, CellAction, &mut Window, &mut App) + 'static,
{
    CommandHeader {
        cell,
        content,
        theme: theme.clone(),
        focus: None,
        on_action: Rc::new(on_action),
    }
}

/// [`command_header_from`] in a notebook pane: the header takes the keyboard focus through
/// `focus`, which the pane holds to know which cell its cell commands act on (spec §3.6, §8.5).
pub fn command_header_focusable<F>(
    cell: CellId,
    content: Arc<HeaderContent>,
    theme: &CellTheme,
    focus: FocusHandle,
    on_action: F,
) -> impl IntoElement + use<F>
where
    F: Fn(CellId, CellAction, &mut Window, &mut App) + 'static,
{
    let on_action: ActionHandler = Rc::new(on_action);
    CommandHeader { cell, content, theme: theme.clone(), focus: Some(focus), on_action }
}

/// [`command_header`] as a component: it needs the application to know whether motion is
/// reduced.
#[derive(IntoElement)]
struct CommandHeader {
    cell: CellId,
    content: Arc<HeaderContent>,
    theme: CellTheme,
    focus: Option<FocusHandle>,
    on_action: ActionHandler,
}

impl RenderOnce for CommandHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let motion = cx.reduce_motion();
        header_element(self.cell, &self.content, &self.theme, motion, &self.on_action)
            .when_some(self.focus, |header, focus| header.track_focus(&focus))
    }
}

/// A [`String`] id as a GPUI element id.
pub(crate) fn element_id(id: &str) -> ElementId {
    ElementId::Name(SharedString::from(id.to_owned()))
}

/// The container of one untrusted string (spec §12.2): the text is clipped to the box of its
/// own line. Combining marks are drawn above and below the line they stand on; without the
/// clip a stack of them would paint over the neighbours of the element. Every untrusted
/// string of the chrome is drawn through this function.
pub(crate) fn untrusted_text(text: impl Into<SharedString>) -> Div {
    div().overflow_hidden().child(text.into())
}

/// The header: a focusable group with the number, the command and the actions above the
/// facts.
fn header_element(
    cell: CellId,
    content: &HeaderContent,
    theme: &CellTheme,
    reduce_motion: bool,
    on_action: &ActionHandler,
) -> Stateful<Div> {
    let id = header_id(cell);
    let focus_ring = theme.focus_ring;

    // The collapse toggle stands before the command and the run history is the "earlier runs"
    // fact; the other actions are buttons after the command.
    let other_actions = content
        .actions
        .iter()
        .filter(|action| !matches!(action, CellAction::ToggleCollapse | CellAction::ShowHistory));
    // The collapse toggle stands before the command text. Like every other action it is
    // drawn, and is a tab stop, only when the content offers it.
    let toggle = content.actions.contains(&CellAction::ToggleCollapse).then(|| {
        action_button(cell, CellAction::ToggleCollapse, content.collapsed, theme, on_action)
    });
    let number = content.number.as_ref().map(|number| {
        part(cell, HeaderPart::Number)
            .flex_none()
            .text_color(theme.muted_text)
            .child(number.clone())
    });
    let top = div()
        .flex()
        .items_start()
        .gap_2()
        .children(toggle)
        .children(number)
        .child(command_part(cell, &content.command, theme))
        .child(div().flex_none().flex().gap_1().children(other_actions.map(|action| {
            labelled_button(cell, *action, action.label_in(content), theme, on_action)
        })));

    div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector(move || id)
        .role(Role::Group)
        .aria_label(content.label.clone())
        .tab_index(0)
        .w_full()
        .flex_none()
        // Nothing a header draws leaves the header.
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap_1()
        .px_2()
        .py_1()
        .bg(theme.background)
        .border_1()
        .border_color(if content.current { focus_ring } else { theme.border })
        .focus(move |style| style.border_color(focus_ring))
        .text_color(theme.text)
        .text_sm()
        .child(top)
        .child(facts_row(cell, content, theme, reduce_motion, on_action))
}

/// The command text, or an empty spacer when the run was given no text.
fn command_part(cell: CellId, command: &DisplayCommand, theme: &CellTheme) -> Div {
    let column = div().flex_1().min_w_0().flex().flex_col();
    if command.is_empty() {
        return column;
    }
    column
        .debug_selector(move || part_id(cell, HeaderPart::Command))
        .children(command.lines.iter().map(|line| {
            // An empty line of a multi-line command keeps its height.
            let text = if line.is_empty() { " " } else { line.as_str() };
            untrusted_text(text.to_owned()).whitespace_nowrap().text_ellipsis()
        }))
        .children(
            command
                .hidden_lines_note()
                .map(|note| div().text_xs().text_color(theme.muted_text).child(note)),
        )
}

/// One fact of the header, findable in headless tests by [`part_id`]. The selector is a
/// string that only debug builds with test support record; it is not built anywhere else.
fn part(cell: CellId, part: HeaderPart) -> Div {
    div().debug_selector(move || part_id(cell, part))
}

/// The two children of the status part: the glyph and the words (spec §3.4: "icon, text, and
/// colour, never colour alone"). The colour is added by the element around them. `None` for a
/// cell without a run.
fn status_face(content: &HeaderContent, reduce_motion: bool) -> Option<(&'static str, &str)> {
    let status = content.status.as_ref()?;
    let glyph = match content.running {
        Some(clock) => running_glyph(clock.clock_ms, reduce_motion),
        None => status.icon.glyph(),
    };
    Some((glyph, &status.text))
}

/// A small framed tag: the environment, the trust badge, the runbook marker.
fn tag(cell: CellId, which: HeaderPart, text: impl Into<SharedString>) -> Div {
    part(cell, which).flex_none().px_1().rounded_sm().child(untrusted_text(text))
}

/// Status, duration, working directory, environment tag, trust badge, runbook marker, earlier
/// runs and line count.
fn facts_row(
    cell: CellId,
    content: &HeaderContent,
    theme: &CellTheme,
    reduce_motion: bool,
    on_action: &ActionHandler,
) -> Div {
    let mut row = div().flex().flex_wrap().items_center().gap_2().text_xs();
    match (status_face(content, reduce_motion), &content.status) {
        (Some((glyph, text)), Some(status)) => {
            row = row.child(
                part(cell, HeaderPart::Status)
                    .flex_none()
                    .flex()
                    .gap_1()
                    .text_color(theme.status_color(status.role))
                    .child(part(cell, HeaderPart::StatusIcon).flex_none().child(glyph))
                    .child(part(cell, HeaderPart::StatusText).flex_none().child(text.to_owned())),
            );
        }
        _ => {
            row = row.child(
                part(cell, HeaderPart::Status)
                    .flex_none()
                    .text_color(theme.muted_text)
                    .child(NOT_RUN),
            );
        }
    }
    if let Some(duration) = &content.duration {
        row = row.child(
            part(cell, HeaderPart::Duration)
                .flex_none()
                .text_color(theme.muted_text)
                .child(duration.clone()),
        );
    }
    if let Some(cwd) = &content.cwd {
        row = row.child(
            part(cell, HeaderPart::Cwd)
                .min_w_0()
                .text_color(theme.muted_text)
                .child(untrusted_text(cwd.clone()).whitespace_nowrap().text_ellipsis()),
        );
    }
    if let Some(env) = &content.env_tag {
        row = row.child(
            tag(cell, HeaderPart::EnvTag, env.clone())
                .bg(theme.tag_background)
                .text_color(theme.tag_text),
        );
    }
    if content.unverified {
        row = row.child(
            tag(cell, HeaderPart::TrustBadge, UNVERIFIED_BADGE)
                .border_1()
                .border_color(theme.badge_text)
                .bg(theme.badge_background)
                .text_color(theme.badge_text),
        );
    }
    if let Some(origin) = content.origin {
        row = row.child(
            tag(cell, HeaderPart::Origin, origin)
                .bg(theme.tag_background)
                .text_color(theme.tag_text),
        );
    }
    if content.imported {
        row = row.child(
            tag(cell, HeaderPart::Imported, IMPORTED_MARKER)
                .bg(theme.tag_background)
                .text_color(theme.tag_text),
        );
    }
    let marks: Vec<&str> = [(content.pinned, "pinned"), (content.bookmarked, "bookmarked")]
        .into_iter()
        .filter_map(|(set, mark)| set.then_some(mark))
        .collect();
    if !marks.is_empty() {
        row = row.child(
            tag(cell, HeaderPart::Marks, marks.join(" · "))
                .bg(theme.tag_background)
                .text_color(theme.tag_text),
        );
    }
    if content.selected {
        row = row.child(
            tag(cell, HeaderPart::Selected, "selected")
                .border_1()
                .border_color(theme.focus_ring)
                .text_color(theme.tag_text),
        );
    }
    if let Some(earlier) = &content.earlier_runs {
        let fact = part(cell, HeaderPart::EarlierRuns).flex_none().text_color(theme.muted_text);
        if content.actions.contains(&CellAction::ShowHistory) {
            // The fact opens the run history (spec §3.6 "one click away").
            let id = action_id(cell, CellAction::ShowHistory);
            let on_action = Rc::clone(on_action);
            let focus_ring = theme.focus_ring;
            let face = if content.history_open {
                format!("▾ {earlier}")
            } else {
                format!("▸ {earlier}")
            };
            row = row.child(
                fact.id(element_id(&id))
                    .accessibility_id(id)
                    .role(Role::Button)
                    .aria_label(earlier.clone())
                    .aria_expanded(content.history_open)
                    .aria_description("Shows the cell's runs; choose one to see its output.")
                    .tab_index(0)
                    .px_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(theme.border)
                    .focus(move |style| style.border_color(focus_ring))
                    .on_click(move |_, window, cx| {
                        on_action(cell, CellAction::ShowHistory, window, cx)
                    })
                    .child(face),
            );
        } else {
            row = row.child(fact.child(earlier.clone()));
        }
    }
    if let Some(showing) = &content.showing {
        row = row.child(
            tag(cell, HeaderPart::Showing, showing.clone())
                .bg(theme.tag_background)
                .text_color(theme.tag_text),
        );
    }
    if let Some(draft) = &content.draft {
        row =
            row.child(part(cell, HeaderPart::Draft).min_w_0().text_color(theme.muted_text).child(
                untrusted_text(format!("draft: {draft}")).whitespace_nowrap().text_ellipsis(),
            ));
    }
    if let Some(lines) = &content.lines {
        row = row.child(
            part(cell, HeaderPart::Lines)
                .flex_none()
                .text_color(theme.muted_text)
                .child(format!("collapsed · {lines}")),
        );
    }
    if let Some(first_delay) = content.running.and_then(|clock| tick_delay(clock, reduce_motion)) {
        row = row.child(SecondTicker { first_delay });
    }
    row
}

/// How long after it is first painted the header of a running run must be drawn again; `None`
/// when nothing in it changes with time.
///
/// The running time and the running mark change when a whole second of `clock` ends. A header
/// that shows no running time, with motion reduced, shows nothing that changes.
fn tick_delay(clock: RunningClock, reduce_motion: bool) -> Option<Duration> {
    (clock.timed || !reduce_motion).then(|| Duration::from_millis(1000 - clock.clock_ms % 1000))
}

/// The button of one action: a tab stop that emits the action on click, Enter or Space.
fn action_button(
    cell: CellId,
    action: CellAction,
    collapsed: bool,
    theme: &CellTheme,
    on_action: &ActionHandler,
) -> Stateful<Div> {
    let button = labelled_button(cell, action, action.label(collapsed), theme, on_action);
    match action {
        CellAction::ToggleCollapse => {
            button.aria_expanded(!collapsed).child(if collapsed { "▸" } else { "▾" })
        }
        _ => button,
    }
}

/// [`action_button`] with the name `label`: a mark's button names what it does now ("Pin run",
/// "Unpin run"). The collapse toggle's face is its triangle ([`action_button`] adds it).
fn labelled_button(
    cell: CellId,
    action: CellAction,
    label: &'static str,
    theme: &CellTheme,
    on_action: &ActionHandler,
) -> Stateful<Div> {
    let id = action_id(cell, action);
    // The collapse toggle is a disclosure triangle; its name and its expanded state are in
    // the accessibility node, and its shape, not a colour, shows the state.
    let face = match action {
        CellAction::ToggleCollapse => None,
        _ => Some(label),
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
        .on_click(move |_, window, cx| on_action(cell, action, window, cx))
        .children(face);
    match action {
        CellAction::ToggleCollapse => button,
        CellAction::Pin => button.aria_description(
            "Pinned and bookmarked runs keep their output longest when space runs out.",
        ),
        CellAction::Bookmark => {
            button.aria_description("Bookmarked runs are listed by Show bookmarks.")
        }
        CellAction::RunAgain => {
            button.aria_description("Runs the command again in the kernel's current state.")
        }
        CellAction::Interrupt => {
            button.aria_description("Interrupts the program the command is running.")
        }
        CellAction::Cancel => button.aria_description("Withdraws the queued run."),
        CellAction::Edit => button.aria_description(
            "Edits the command in place; Enter runs it, Escape keeps it as a draft.",
        ),
        CellAction::Compare => button.aria_description(
            "Shows this run and the one before it side by side, and the differences.",
        ),
        CellAction::CopyCommand | CellAction::ShowHistory => button,
    }
}

/// Wakes the view it is painted in once per second of running time (spec §1.5 M-09: no frame
/// that shows nothing new).
///
/// It draws nothing. While it is in the element tree it keeps one timer; when the timer
/// fires, the view is notified, renders again with a new `now`, and the next paint starts
/// the next timer.
///
/// * **When.** The first wake-up is at the next whole second of the running time
///   (`first_delay`). Every later one is a whole number of [`TICK`]s after the first: the
///   wake-ups lie on a fixed grid, one second apart, on the executor's clock. A timer that
///   fires late is followed by the next grid point, not by "one second later", so lateness
///   does not add up and no second of the running time is skipped on the way.
/// * **How often.** At most one wake-up per grid point, so at most one per second, whatever
///   clock the caller supplies afterwards: `now` is read only for the first delay.
/// * **How long.** The timer lives in GPUI element state, which GPUI drops when the element
///   is not painted in a frame. A header that is no longer in the element tree (the run
///   ended, or the cell list no longer builds the cell) therefore wakes nothing. GPUI paints
///   clipped children too, so being scrolled out of sight is not enough; see
///   [`command_header`].
struct SecondTicker {
    /// The delay of the first timer: the rest of the current second of the running clock.
    first_delay: Duration,
}

/// The timer of a [`SecondTicker`], kept between frames.
struct TickerState {
    /// When the timer fires, on the executor's clock: a point of the grid.
    due: Instant,
    /// True until the timer has fired.
    armed: Rc<Cell<bool>>,
    /// Dropping the task cancels the timer.
    _timer: Task<()>,
}

/// The first point after `now` of the grid that `due` lies on. A timer that fired on time
/// (`now == due`) is followed by `due + TICK`; one that fired late by less than a second also;
/// one that fired later skips the points that are already past.
fn next_tick(due: Instant, now: Instant) -> Instant {
    let late = now.saturating_duration_since(due);
    let ticks = late.as_millis() / TICK.as_millis() + 1;
    due + TICK.saturating_mul(u32::try_from(ticks).unwrap_or(u32::MAX))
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
        // The executor's clock, not `Instant::now`: tests run on simulated time.
        let now = cx.background_executor().now();
        window.with_element_state(id, |state: Option<TickerState>, window| {
            let state = match state {
                Some(state) if state.armed.get() => state,
                previous => {
                    let due = match previous {
                        Some(previous) => next_tick(previous.due, now),
                        None => now + first_delay,
                    };
                    let delay = due.saturating_duration_since(now);
                    let armed = Rc::new(Cell::new(true));
                    let fired = Rc::clone(&armed);
                    let timer = window.spawn(cx, async move |cx| {
                        cx.background_executor().timer(delay).await;
                        fired.set(false);
                        // The window may be gone by now; then there is nothing to draw.
                        cx.update(|_, cx| cx.notify(view)).ok();
                    });
                    TickerState { due, armed, _timer: timer }
                }
            };
            ((), state)
        });
    }
}

#[cfg(test)]
mod tests {
    //! Accessibility semantics of the header, element by element (spec §8.5), in the way of
    //! `root.rs`: the test platform builds no AccessKit tree, so the tests ask the real
    //! elements for the node data GPUI would publish. Layout, focus and frames are tested on
    //! a headless window in `tests/cells.rs`.

    use console_domain::env::ExecEnv;
    use console_domain::ids::{KernelSessionId, RunId};
    use console_domain::output::OutputSize;
    use console_domain::run::{Run, RunOrigin, RunStatus};
    use console_domain::time::Timestamp;
    use gpui::accesskit::{Action, Node};

    use super::*;

    fn run(cell: CellId, status: RunStatus) -> Run {
        Run {
            id: RunId::new(),
            cell,
            kernel_session: KernelSessionId::new(),
            execution_number: Some(3),
            submitted_text: "cargo test".to_owned(),
            origin: RunOrigin::User,
            verified: false,
            status,
            started_at: Some(Timestamp(1_000)),
            ended_at: (status != RunStatus::Running).then_some(Timestamp(13_000)),
            cwd_before: None,
            cwd_after: None,
            output: OutputSize {
                lines: 40,
                bytes: 400,
                longest_line_cells: 10,
                ..OutputSize::default()
            },
            interactive: false,
            type_ahead_discarded: 0,
            marks: Default::default(),
        }
    }

    fn model() -> CommandHeaderModel {
        let cell = CellId::new();
        CommandHeaderModel {
            cell,
            text: "cargo test".to_owned(),
            run: Some(run(cell, RunStatus::Failed(101))),
            earlier_runs: 0,
            exec_env: ExecEnv::Host,
            now: Timestamp(20_000),
            collapsed: false,
            can_run: true,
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
        let header = header_element(model.cell, &content, &CellTheme::dark(), false, &no_action());
        let (id, node) = node_of(&header);

        let expected_id = header_id(model.cell);
        assert_eq!(id, element_id(&expected_id));
        assert_eq!(node.role(), Role::Group);
        assert_eq!(
            node.label(),
            Some("run 3, failed, exit code 101, 12 seconds, unverified, command: \"cargo test\"")
        );
        assert_eq!(node.label(), Some(super::super::accessible_label(&model).as_str()));
        assert_eq!(node.author_id(), Some(expected_id.as_str()), "exposed outside the process");
        assert!(node.supports_action(Action::Focus), "the header is a tab stop");
        assert!(!node.supports_action(Action::Click), "the header itself performs nothing");
    }

    #[test]
    fn every_action_is_a_named_button_that_can_be_focused_and_clicked() {
        let cell = CellId::new();
        let theme = CellTheme::dark();
        for action in CellAction::ALL {
            let button = action_button(cell, action, false, &theme, &no_action());
            let (id, node) = node_of(&button);
            let expected_id = action_id(cell, action);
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
        let cell = CellId::new();
        let theme = CellTheme::dark();
        let toggle = |collapsed| {
            node_of(&action_button(
                cell,
                CellAction::ToggleCollapse,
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
            node_of(&action_button(cell, CellAction::CopyCommand, false, &theme, &no_action())).1;
        assert_eq!(copy.is_expanded(), None);
    }

    #[test]
    fn run_again_and_interrupt_say_what_they_do() {
        let theme = CellTheme::dark();
        let described = |action| {
            node_of(&action_button(CellId::new(), action, false, &theme, &no_action()))
                .1
                .description()
                .map(str::to_owned)
        };
        assert_eq!(
            described(CellAction::RunAgain).as_deref(),
            Some("Runs the command again in the kernel's current state.")
        );
        assert_eq!(
            described(CellAction::Interrupt).as_deref(),
            Some("Interrupts the program the command is running.")
        );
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

    /// Wake-ups lie on a grid one second apart, so a timer that fires late does not push every
    /// later wake-up back.
    #[test]
    fn the_next_wake_up_is_the_next_point_of_the_grid() {
        let due = Instant::now();
        let after = |late_ms| next_tick(due, due + Duration::from_millis(late_ms)) - due;

        assert_eq!(after(0), Duration::from_secs(1), "on time: one second later");
        assert_eq!(after(2), Duration::from_secs(1), "2 ms late: 998 ms later, not 1000");
        assert_eq!(after(999), Duration::from_secs(1));
        // A point that is already past is not caught up on: one wake-up, at the next point.
        assert_eq!(after(1_000), Duration::from_secs(2));
        assert_eq!(after(2_500), Duration::from_secs(3));
        assert_eq!(after(3_600_000), Duration::from_secs(3_601));
        // The next point is always in the future, and never more than a second away.
        for late_ms in [0, 1, 500, 999, 1_000, 1_001, 59_999] {
            let now = due + Duration::from_millis(late_ms);
            let wait = next_tick(due, now) - now;
            assert!(wait > Duration::ZERO && wait <= TICK, "{late_ms} ms late: {wait:?}");
        }
        // A clock that is behind the due time (it cannot be) still gives a later point.
        assert_eq!(next_tick(due + TICK, due) - due, Duration::from_secs(2));
    }

    /// The status part holds a glyph **and** words, and which ones.
    #[test]
    fn the_status_part_holds_the_glyph_and_the_words_of_the_status() {
        let face = |status: RunStatus, now_ms: u64, reduce_motion| {
            let mut model = model();
            let cell = model.cell;
            model.run = Some(run(cell, status));
            model.now = Timestamp(now_ms);
            let content = header_content(&model);
            let (glyph, text) = status_face(&content, reduce_motion).expect("a run has a status");
            (glyph, text.to_owned())
        };
        let text = |words: &str| words.to_owned();

        assert_eq!(face(RunStatus::Succeeded, 0, false), ("✓", text("succeeded")));
        assert_eq!(face(RunStatus::Failed(101), 0, false), ("✗", text("failed · exit 101")));
        assert_eq!(face(RunStatus::Interrupted, 0, false), ("■", text("interrupted")));
        assert_eq!(face(RunStatus::Unknown, 0, false), ("?", text("exit unknown")));

        // Running: the run started at 1 s; `now` decides the step of the mark.
        assert_eq!(face(RunStatus::Running, 1_000, false), ("◐", text("running")));
        assert_eq!(face(RunStatus::Running, 2_000, false), ("◓", text("running")));
        assert_eq!(face(RunStatus::Running, 3_999, false), ("◑", text("running")));
        assert_eq!(face(RunStatus::Running, 4_000, false), ("◒", text("running")));
        for now_ms in [1_000, 2_000, 3_999, 4_000] {
            assert_eq!(face(RunStatus::Running, now_ms, true), ("●", text("running")));
        }

        // A cell without a run has no status face; the row says "not run" instead.
        let mut model = model();
        model.run = None;
        assert_eq!(status_face(&header_content(&model), false), None);
    }

    /// Untrusted text cannot paint outside its own box.
    #[test]
    fn untrusted_text_is_clipped_to_its_box() {
        use gpui::Overflow;

        let mut text = untrusted_text("a\u{301}\u{301}\u{301}");
        assert_eq!(text.style().overflow.x, Some(Overflow::Hidden));
        assert_eq!(text.style().overflow.y, Some(Overflow::Hidden));

        // And nothing a header draws leaves the header.
        let model = model();
        let content = header_content(&model);
        let mut header =
            header_element(model.cell, &content, &CellTheme::dark(), false, &no_action());
        assert_eq!(header.style().overflow.x, Some(Overflow::Hidden));
        assert_eq!(header.style().overflow.y, Some(Overflow::Hidden));
    }

    #[test]
    fn prebuilt_content_is_drawn_as_it_is() {
        // `command_header` is `command_header_from` with fresh content: one path for both.
        let model = model();
        let content = Arc::new(header_content(&model));
        let _fresh = command_header(&model, &CellTheme::dark(), |_, _, _, _| {});
        let _cached = command_header_from(
            model.cell,
            Arc::clone(&content),
            &CellTheme::dark(),
            |_, _, _, _| {},
        );
        // Handing the content over copies no string: the element holds the same allocation.
        assert_eq!(Arc::strong_count(&content), 2);
    }
}
