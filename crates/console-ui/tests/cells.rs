//! Headless tests of the cell chrome (spec §3.4, §4.9, §8.5, §1.5 M-09).
//!
//! They follow the pattern of `root_view.rs`: a GPUI app on the test platform, no OS window and
//! no GPU. What a header says is decided by `console_ui::cell::header_content` and tested as
//! tables next to it; these tests check what the elements do in a window: which parts are
//! painted and where, keyboard focus and activation, collapsing, and frame requests. The
//! accessibility nodes are asserted element by element in `src/cell`, because the test
//! platform builds no AccessKit tree (see `root_view.rs`).

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use console_document_view::{ViewConfig, collapsed_lines};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{CellId, KernelSessionId, RunId};
use console_domain::output::OutputSize;
use console_domain::run::{Run, RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use console_ui::cell::{
    CellAction, CellTheme, CommandHeaderModel, HeaderContent, HeaderPart, Notice, NoticeModel,
    action_id, cell_notice, collapsed_notice, collapsed_notice_id, command_header,
    command_header_from, header_content, header_id, notice_id, part_id,
};
use gpui::{
    App, Bounds, Context, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, Pixels,
    Render, TestAppContext, VisualTestContext, Window, WindowHandle, div, prelude::*, px,
};

/// When the commands of these tests started, in milliseconds since the epoch.
const STARTED_MS: u64 = 1_000_000;

/// What the view shows below (or instead of) the command header.
#[derive(Clone, PartialEq)]
enum Extra {
    /// Nothing.
    None,
    /// Only the collapsed-lines notice, for this many hidden lines.
    Notice(u64),
    /// The heading of an output or system cell, instead of the command header.
    CellNotice(Notice, u64, bool),
}

/// A view that shows one cell's chrome at the top of the window, as the notebook pane does.
struct ChromeView {
    model: CommandHeaderModel,
    theme: CellTheme,
    extra: Extra,
    /// Whether the command header is in the element tree at all. A pane that virtualises does
    /// not build the chrome of a cell outside its visible range.
    show_header: bool,
    /// Whether the header is in the tree but clipped away: inside a container without height
    /// that hides its overflow, as a cell scrolled out of a list that does not virtualise.
    clip_header: bool,
    /// Content the caller computed earlier, drawn with `command_header_from` in place of the
    /// model.
    cached: Option<Arc<HeaderContent>>,
    /// The wall clock the view reads when it renders, in milliseconds since the epoch.
    clock_ms: Rc<Cell<u64>>,
    /// Every action the chrome emitted.
    actions: Rc<RefCell<Vec<(CellId, CellAction)>>>,
    /// Whether the view applies `ToggleCollapse`, as the pane does.
    apply_toggle: bool,
    /// The clock value of every render.
    renders: Vec<u64>,
}

impl ChromeView {
    fn new(model: CommandHeaderModel) -> Self {
        Self {
            clock_ms: Rc::new(Cell::new(model.now.0)),
            model,
            theme: CellTheme::dark(),
            extra: Extra::None,
            show_header: true,
            clip_header: false,
            cached: None,
            actions: Rc::default(),
            apply_toggle: false,
            renders: Vec::new(),
        }
    }
}

impl Render for ChromeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = self.clock_ms.get();
        self.renders.push(now);
        self.model.now = Timestamp(now);

        // The chrome only emits; what an action does is the caller's business.
        let view = cx.weak_entity();
        let on_action = move |cell: CellId, action: CellAction, _: &mut Window, cx: &mut App| {
            view.update(cx, |view, cx| {
                view.actions.borrow_mut().push((cell, action));
                if view.apply_toggle && action == CellAction::ToggleCollapse {
                    view.model.collapsed = !view.model.collapsed;
                    cx.notify();
                }
            })
            .expect("the view is alive while its elements are");
        };

        let cell = self.model.cell;
        let column = div().size_full().flex().flex_col();
        match &self.extra {
            Extra::Notice(hidden_lines) => {
                column.child(collapsed_notice(cell, *hidden_lines, &self.theme, on_action))
            }
            Extra::CellNotice(notice, lines, collapsed) => {
                let model = NoticeModel {
                    cell,
                    notice: notice.clone(),
                    lines: *lines,
                    collapsed: *collapsed,
                };
                column.child(cell_notice(&model, &self.theme, on_action))
            }
            Extra::None if !self.show_header => column,
            Extra::None => {
                let preview = self.model.collapsed.then(|| hidden_lines(&self.model)).flatten();
                let header = match &self.cached {
                    Some(content) => {
                        let content = Arc::clone(content);
                        command_header_from(cell, content, &self.theme, on_action.clone())
                            .into_any_element()
                    }
                    None => command_header(&self.model, &self.theme, on_action.clone())
                        .into_any_element(),
                };
                let header = if self.clip_header {
                    div().h(px(0.)).flex_none().overflow_hidden().child(header).into_any_element()
                } else {
                    header
                };
                column.child(header).children(
                    preview.map(|hidden| collapsed_notice(cell, hidden, &self.theme, on_action)),
                )
            }
        }
    }
}

/// The lines collapsed output of `model` hides, as the pane decides it
/// (`console_document_view`, spec §3.4); `None` when it is short enough to show whole.
fn hidden_lines(model: &CommandHeaderModel) -> Option<u64> {
    let config = ViewConfig::default();
    let (head, tail) = collapsed_lines(
        model.output_lines(),
        config.collapse_after_lines,
        config.collapse_head_lines,
        config.collapse_tail_lines,
    )?;
    Some(tail.start - head.end)
}

/// Run 7 of `cargo test` on the host: 12 s, exit 0, 40 lines, verified.
fn succeeded_run(cell: CellId) -> Run {
    Run {
        id: RunId::new(),
        cell,
        kernel_session: KernelSessionId::new(),
        execution_number: Some(7),
        submitted_text: "cargo test".to_owned(),
        origin: RunOrigin::User,
        verified: true,
        status: RunStatus::Succeeded,
        started_at: Some(Timestamp(STARTED_MS)),
        ended_at: Some(Timestamp(STARTED_MS + 12_000)),
        cwd_before: None,
        cwd_after: None,
        output: OutputSize {
            lines: 40,
            bytes: 400,
            longest_line_cells: 20,
            ..OutputSize::default()
        },
        interactive: false,
        type_ahead_discarded: 0,
        marks: Default::default(),
    }
}

/// A finished, verified `cargo test` on the host: 12 s, exit 0, 40 lines, not collapsed.
fn finished() -> CommandHeaderModel {
    let cell = CellId::new();
    CommandHeaderModel {
        cell,
        text: "cargo test".to_owned(),
        run: Some(succeeded_run(cell)),
        earlier_runs: 0,
        exec_env: ExecEnv::Host,
        now: Timestamp(STARTED_MS + 60_000),
        collapsed: false,
        can_run: true,
    }
}

/// The run of `model`, to change it.
fn run(model: &mut CommandHeaderModel) -> &mut Run {
    model.run.as_mut().expect("the model has a run")
}

/// The same command, still running, `elapsed_ms` after its start.
fn running(elapsed_ms: u64) -> CommandHeaderModel {
    let mut model = finished();
    run(&mut model).status = RunStatus::Running;
    run(&mut model).ended_at = None;
    model.now = Timestamp(STARTED_MS + elapsed_ms);
    model
}

/// A header with every part: failed, in a directory, in WSL, unverified, from a runbook, with
/// earlier runs, collapsed.
fn full() -> CommandHeaderModel {
    let mut model = finished();
    let run = run(&mut model);
    run.status = RunStatus::Failed(101);
    run.cwd_before =
        Some(EnvPath::Wsl { distro: "Ubuntu".to_owned(), path: "/home/u/app".to_owned() });
    run.verified = false;
    run.origin = RunOrigin::Runbook;
    run.output.lines = 12_000;
    model.exec_env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
    model.earlier_runs = 2;
    model.collapsed = true;
    model
}

fn open(
    cx: &mut TestAppContext,
    view: ChromeView,
) -> (WindowHandle<ChromeView>, VisualTestContext) {
    let window = cx.add_window(|_window, _cx| view);
    let cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    (window, cx)
}

/// The painted bounds of the element with debug selector `id`, if it was painted.
fn bounds_of(cx: &mut VisualTestContext, id: String) -> Option<Bounds<Pixels>> {
    // `debug_bounds` wants a `'static` selector; a test may leak a few short strings.
    cx.debug_bounds(Box::leak(id.into_boxed_str()))
}

/// The painted bounds of an element that must be there and have a real area.
#[track_caller]
fn painted(cx: &mut VisualTestContext, id: String) -> Bounds<Pixels> {
    let Some(bounds) = bounds_of(cx, id.clone()) else { panic!("`{id}` was not painted") };
    assert!(
        bounds.size.width > px(0.) && bounds.size.height > px(0.),
        "`{id}` has no area: {bounds:?}"
    );
    bounds
}

fn part(cx: &mut VisualTestContext, cell: CellId, part: HeaderPart) -> Option<Bounds<Pixels>> {
    bounds_of(cx, part_id(cell, part))
}

/// True when `inner` lies inside `outer`.
fn inside(inner: Bounds<Pixels>, outer: Bounds<Pixels>) -> bool {
    inner.left() >= outer.left()
        && inner.right() <= outer.right()
        && inner.top() >= outer.top()
        && inner.bottom() <= outer.bottom()
}

fn actions(window: WindowHandle<ChromeView>, cx: &VisualTestContext) -> Vec<CellAction> {
    window
        .read_with(cx, |view, _| view.actions.borrow().iter().map(|(_, action)| *action).collect())
        .unwrap()
}

fn renders(window: WindowHandle<ChromeView>, cx: &VisualTestContext) -> Vec<u64> {
    window.read_with(cx, |view, _| view.renders.clone()).unwrap()
}

/// Changes the view and renders it again, as a delta from the daemon would.
fn change(
    window: WindowHandle<ChromeView>,
    cx: &mut VisualTestContext,
    change: impl FnOnce(&mut ChromeView),
) {
    window
        .update(cx, |view, _, cx| {
            change(view);
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
}

/// Moves the keyboard focus to the next tab stop, as Tab will.
fn focus_next(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.focus_next(cx));
    cx.run_until_parked();
}

/// Presses and releases `key` ("enter" or "space") on the focused element.
fn press(cx: &mut VisualTestContext, key: &'static str) {
    let keystroke = Keystroke::parse(key).expect("a valid keystroke");
    cx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke });
}

/// The elements own what they draw. A view builds its model, content and theme inside
/// `render`; the elements it returns must not borrow from them. (In edition 2024 a function
/// that returns `impl IntoElement` borrows from every reference it takes unless it says
/// otherwise; these functions say `use<…>`.)
#[test]
fn elements_borrow_nothing_from_their_arguments() {
    fn owned(_: impl IntoElement + 'static) {}
    let on_action = |_: CellId, _: CellAction, _: &mut Window, _: &mut App| {};
    let cell = CellId::new();

    owned(command_header(&finished(), &CellTheme::dark(), on_action));
    let content = Arc::new(header_content(&full()));
    owned(command_header_from(cell, content, &CellTheme::light(), on_action));
    owned(collapsed_notice(cell, 3, &CellTheme::dark(), on_action));
    let notice = NoticeModel { cell, notice: Notice::KernelRestarted, lines: 0, collapsed: false };
    owned(cell_notice(&notice, &CellTheme::high_contrast(), on_action));
}

// --- what the header shows -----------------------------------------------------------------

#[gpui::test]
fn header_paints_every_part_that_was_received(cx: &mut TestAppContext) {
    let model = full();
    let cell = model.cell;
    let offered = header_content(&model).actions;
    let (_window, mut cx) = open(cx, ChromeView::new(model));
    let viewport = cx.update(|window, _| window.viewport_size());

    let header = painted(&mut cx, header_id(cell));
    assert_eq!(header.origin, gpui::point(px(0.), px(0.)));
    assert_eq!(header.size.width, viewport.width, "a header is as wide as its pane");

    let number = painted(&mut cx, part_id(cell, HeaderPart::Number));
    let command = painted(&mut cx, part_id(cell, HeaderPart::Command));
    assert!(inside(number, header) && inside(command, header));
    assert!(number.right() <= command.left(), "the number stands before the command");

    let facts = [
        HeaderPart::Status,
        HeaderPart::Duration,
        HeaderPart::Cwd,
        HeaderPart::EnvTag,
        HeaderPart::TrustBadge,
        HeaderPart::Origin,
        HeaderPart::EarlierRuns,
        HeaderPart::Lines,
    ];
    let mut painted_facts = Vec::new();
    for fact in facts {
        let bounds = painted(&mut cx, part_id(cell, fact));
        assert!(inside(bounds, header), "{fact:?} at {bounds:?} is outside {header:?}");
        painted_facts.push((fact, bounds));
    }
    // The facts are on one line below the command, in reading order.
    for pair in painted_facts.windows(2) {
        let ((left_part, left), (right_part, right)) = (pair[0], pair[1]);
        assert!(left.right() <= right.left(), "{left_part:?} overlaps {right_part:?}");
        assert!(left.top() >= command.bottom(), "{left_part:?} is not below the command");
    }

    assert!(!offered.is_empty());
    for action in offered {
        let button = painted(&mut cx, action_id(cell, action));
        assert!(inside(button, header), "{action:?} at {button:?} is outside {header:?}");
    }
}

#[gpui::test]
fn absent_fields_paint_nothing(cx: &mut TestAppContext) {
    // A cell without text and without a run: nothing of a run is shown or invented.
    let mut model = finished();
    model.text = String::new();
    model.run = None;
    let cell = model.cell;
    let (_window, mut cx) = open(cx, ChromeView::new(model));

    painted(&mut cx, header_id(cell));
    // The status part is there: "not run" is a statement, not a guess.
    painted(&mut cx, part_id(cell, HeaderPart::Status));
    for absent in [
        HeaderPart::Number,
        HeaderPart::Command,
        HeaderPart::StatusIcon,
        HeaderPart::Duration,
        HeaderPart::Cwd,
        HeaderPart::EnvTag,
        HeaderPart::TrustBadge,
        HeaderPart::Origin,
        HeaderPart::EarlierRuns,
        HeaderPart::Lines,
    ] {
        assert_eq!(part(&mut cx, cell, absent), None, "{absent:?} was painted");
    }
    // Nothing to collapse, copy, run again or interrupt.
    for action in CellAction::ALL {
        assert_eq!(bounds_of(&mut cx, action_id(cell, action)), None, "{action:?}");
    }
}

#[gpui::test]
fn each_part_follows_its_own_field(cx: &mut TestAppContext) {
    let model = finished();
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));
    let shown = |cx: &mut VisualTestContext, part_kind| part(cx, cell, part_kind).is_some();

    assert!(shown(&mut cx, HeaderPart::Number));
    assert!(shown(&mut cx, HeaderPart::Command));
    assert!(shown(&mut cx, HeaderPart::Duration));
    for part in [HeaderPart::Cwd, HeaderPart::EnvTag, HeaderPart::TrustBadge, HeaderPart::Lines] {
        assert!(!shown(&mut cx, part), "{part:?}");
    }

    change(window, &mut cx, |view| run(&mut view.model).verified = false);
    assert!(shown(&mut cx, HeaderPart::TrustBadge), "unverified metadata is labelled");
    assert!(!shown(&mut cx, HeaderPart::EnvTag));
    change(window, &mut cx, |view| run(&mut view.model).verified = true);
    assert!(!shown(&mut cx, HeaderPart::TrustBadge), "verified metadata has no badge");

    change(window, &mut cx, |view| {
        view.model.exec_env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
    });
    assert!(shown(&mut cx, HeaderPart::EnvTag));
    assert!(!shown(&mut cx, HeaderPart::Cwd));

    change(window, &mut cx, |view| {
        run(&mut view.model).cwd_before = Some(EnvPath::Host(PathBuf::from("C:\\src\\console")));
    });
    assert!(shown(&mut cx, HeaderPart::Cwd));

    change(window, &mut cx, |view| view.model.earlier_runs = 1);
    assert!(shown(&mut cx, HeaderPart::EarlierRuns));

    change(window, &mut cx, |view| run(&mut view.model).ended_at = None);
    assert!(!shown(&mut cx, HeaderPart::Duration), "no end time, no duration");

    change(window, &mut cx, |view| view.model.text = String::new());
    assert!(!shown(&mut cx, HeaderPart::Command), "no command text, no command line");
}

/// The test platform's text system gives every character the same advance, so the width of a
/// one-line text part is proportional to the number of characters in it. That ties what is
/// painted to what `header_content` decided.
#[gpui::test]
fn painted_text_is_the_text_of_the_content(cx: &mut TestAppContext) {
    let mut model = finished();
    run(&mut model).cwd_before = Some(EnvPath::Host(PathBuf::from("/srv")));
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));
    let width = |cx: &mut VisualTestContext, part_kind| {
        f32::from(part(cx, cell, part_kind).expect("the part is painted").size.width)
    };
    let content = |cx: &VisualTestContext| {
        window.read_with(cx, |view, _| header_content(&view.model)).unwrap()
    };

    let first = content(&cx);
    assert_eq!(first.duration.as_deref(), Some("12 s"));
    assert_eq!(first.cwd.as_deref(), Some("/srv"));
    let (duration_width, cwd_width) =
        (width(&mut cx, HeaderPart::Duration), width(&mut cx, HeaderPart::Cwd));
    assert!((duration_width - cwd_width).abs() < 0.5, "both are four characters");

    change(window, &mut cx, |view| {
        run(&mut view.model).ended_at = Some(Timestamp(STARTED_MS + 185_000));
        run(&mut view.model).cwd_before = Some(EnvPath::Host(PathBuf::from("/srv/app/src")));
    });
    let second = content(&cx);
    assert_eq!(second.duration.as_deref(), Some("3 m 05 s"));
    assert_eq!(second.cwd.as_deref(), Some("/srv/app/src"));
    assert!((width(&mut cx, HeaderPart::Duration) - duration_width * 2.).abs() < 0.5);
    assert!((width(&mut cx, HeaderPart::Cwd) - cwd_width * 3.).abs() < 0.5);
}

/// Spec §3.4, §8.5 ("icon, text, and colour, never colour alone"): the status part of the
/// painted header holds two things, a glyph and the words of the status. Which glyph and which
/// words is pinned next to `status_presentation`; this test pins that the element draws both,
/// the glyph first, with the lengths they must have.
#[gpui::test]
fn the_status_part_paints_a_glyph_and_the_words(cx: &mut TestAppContext) {
    let mut model = finished();
    // Forty characters in the font size of the status: a fortieth of their width is the
    // advance of one character. (Layout rounds the edges of every element to whole pixels,
    // so a width is exact to within a pixel; forty characters make that error small.)
    run(&mut model).cwd_before = Some(EnvPath::Host(PathBuf::from(format!("/{}", "a".repeat(39)))));
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));
    let advance = f32::from(painted(&mut cx, part_id(cell, HeaderPart::Cwd)).size.width) / 40.;
    assert!(advance > 4., "one character is {advance} px wide");

    let check = |cx: &mut VisualTestContext, words: &str| {
        let content = window.read_with(cx, |view, _| header_content(&view.model)).unwrap();
        assert_eq!(content.status.as_ref().map(|status| status.text.as_str()), Some(words));

        let status = painted(cx, part_id(cell, HeaderPart::Status));
        let icon = painted(cx, part_id(cell, HeaderPart::StatusIcon));
        let text = painted(cx, part_id(cell, HeaderPart::StatusText));
        assert!(inside(icon, status) && inside(text, status), "{words}: {icon:?} {text:?}");
        assert!(icon.right() <= text.left(), "{words}: the glyph stands before the words");
        // One glyph, and as many characters as the status has: a character more or less is
        // a whole advance, far more than the pixel of rounding that is allowed for here.
        assert!((f32::from(icon.size.width) - advance).abs() <= 1., "{words}: {icon:?}");
        let expected = advance * words.chars().count() as f32;
        assert!((f32::from(text.size.width) - expected).abs() <= 1.5, "{words}: {text:?}");
        // The part is the two of them and the gap between them, and nothing more.
        let both = f32::from(icon.size.width + text.size.width);
        let whole = f32::from(status.size.width);
        assert!(whole > both && whole < both + advance, "{words}: {status:?}");
    };

    check(&mut cx, "succeeded");
    change(window, &mut cx, |view| run(&mut view.model).status = RunStatus::Failed(101));
    check(&mut cx, "failed · exit 101");
    change(window, &mut cx, |view| run(&mut view.model).status = RunStatus::Unknown);
    check(&mut cx, "exit unknown");
    change(window, &mut cx, |view| run(&mut view.model).status = RunStatus::Interrupted);
    check(&mut cx, "interrupted");
    change(window, &mut cx, |view| run(&mut view.model).status = RunStatus::Queued);
    check(&mut cx, "queued");
    change(window, &mut cx, |view| {
        run(&mut view.model).status = RunStatus::Running;
        run(&mut view.model).ended_at = None;
    });
    check(&mut cx, "running");
    // Reduced motion changes the glyph, not that there is one.
    cx.update(|_, cx| cx.set_reduce_motion(true));
    cx.run_until_parked();
    check(&mut cx, "running");
}

/// Content the caller computed earlier is drawn as it is.
#[gpui::test]
fn prebuilt_content_is_what_the_header_draws(cx: &mut TestAppContext) {
    let model = full();
    let cell = model.cell;
    let content = Arc::new(header_content(&model));
    let mut view = ChromeView::new(model);
    view.cached = Some(Arc::clone(&content));
    let (window, mut cx) = open(cx, view);

    // Every part of the content is painted, and the actions work as with fresh content.
    for part in [
        HeaderPart::Number,
        HeaderPart::Command,
        HeaderPart::StatusIcon,
        HeaderPart::StatusText,
        HeaderPart::Duration,
        HeaderPart::Cwd,
        HeaderPart::EnvTag,
        HeaderPart::TrustBadge,
        HeaderPart::Origin,
        HeaderPart::EarlierRuns,
        HeaderPart::Lines,
    ] {
        painted(&mut cx, part_id(cell, part));
    }
    let again = painted(&mut cx, action_id(cell, CellAction::RunAgain));
    cx.simulate_click(again.center(), Modifiers::none());
    assert_eq!(actions(window, &cx), [CellAction::RunAgain]);

    // The header draws the content it was given and derives nothing from the model: the
    // model changes, the cached content does not, and neither does the header.
    change(window, &mut cx, |view| {
        run(&mut view.model).verified = true;
        run(&mut view.model).cwd_before = None;
    });
    painted(&mut cx, part_id(cell, HeaderPart::TrustBadge));
    painted(&mut cx, part_id(cell, HeaderPart::Cwd));

    // New content, as a new revision of the cell would bring it.
    change(window, &mut cx, |view| {
        view.cached = Some(Arc::new(header_content(&view.model)));
    });
    assert_eq!(part(&mut cx, cell, HeaderPart::TrustBadge), None);
    assert_eq!(part(&mut cx, cell, HeaderPart::Cwd), None);
}

#[gpui::test]
fn a_multi_line_command_makes_the_header_taller(cx: &mut TestAppContext) {
    let model = finished();
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));
    let one_line = painted(&mut cx, part_id(cell, HeaderPart::Command)).size.height;
    let header_height = painted(&mut cx, header_id(cell)).size.height;

    change(window, &mut cx, |view| {
        view.model.text = "foreach ($f in ls) {\n  $f\n}".to_owned();
    });
    let three_lines = painted(&mut cx, part_id(cell, HeaderPart::Command)).size.height;
    assert_eq!(three_lines, one_line * 3.);
    assert_eq!(painted(&mut cx, header_id(cell)).size.height, header_height + one_line * 2.);

    // Ten lines: three are shown and one line says how many are not. The header stays small.
    change(window, &mut cx, |view| view.model.text = "line\n".repeat(10));
    let cut = painted(&mut cx, part_id(cell, HeaderPart::Command)).size.height;
    assert!(cut > three_lines, "the note for the hidden lines takes a line");
    assert!(cut < one_line * 5., "{cut:?}");
}

// --- keyboard, actions -----------------------------------------------------------------------

#[gpui::test]
fn focus_goes_from_the_header_through_the_actions_and_each_emits(cx: &mut TestAppContext) {
    let model = finished();
    let cell = model.cell;
    let offered = header_content(&model).actions;
    assert_eq!(
        offered,
        [CellAction::ToggleCollapse, CellAction::CopyCommand, CellAction::RunAgain]
    );
    let (window, mut cx) = open(cx, ChromeView::new(model));
    assert!(cx.update(|window, cx| window.focused(cx)).is_none(), "nothing is focused at first");

    // First stop: the header itself. It can be focused and performs nothing.
    focus_next(&mut cx);
    let header_focus =
        cx.update(|window, cx| window.focused(cx)).expect("the header takes the focus");
    press(&mut cx, "enter");
    press(&mut cx, "space");
    assert_eq!(actions(window, &cx), [], "the header emits no action");

    // Then every action, in order; Enter activates the focused one.
    for (index, action) in offered.iter().enumerate() {
        focus_next(&mut cx);
        press(&mut cx, "enter");
        let emitted = actions(window, &cx);
        assert_eq!(emitted.len(), index + 1, "{action:?} emitted once");
        assert_eq!(emitted[index], *action, "tab stop {} is {action:?}", index + 2);
    }

    // Every action carries the cell it belongs to.
    let cells: Vec<CellId> = window
        .read_with(&cx, |view, _| view.actions.borrow().iter().map(|(c, _)| *c).collect())
        .unwrap();
    assert!(cells.iter().all(|emitted| *emitted == cell));

    // After the last action the focus is back on the header.
    focus_next(&mut cx);
    let focused = cx.update(|window, cx| window.focused(cx)).expect("something is focused");
    assert_eq!(focused, header_focus);
    press(&mut cx, "enter");
    assert_eq!(actions(window, &cx).len(), offered.len());

    // The view did not apply any action: emitting changes nothing by itself.
    let model = window.read_with(&cx, |view, _| view.model.clone()).unwrap();
    assert!(!model.collapsed);
    assert_eq!(model.text, "cargo test");
}

#[gpui::test]
fn space_activates_an_action_like_enter(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, ChromeView::new(finished()));
    focus_next(&mut cx); // header
    focus_next(&mut cx); // collapse
    focus_next(&mut cx); // copy command
    press(&mut cx, "space");
    assert_eq!(actions(window, &cx), [CellAction::CopyCommand]);

    // Another key activates nothing.
    press(&mut cx, "a");
    press(&mut cx, "escape");
    assert_eq!(actions(window, &cx), [CellAction::CopyCommand]);
}

#[gpui::test]
fn a_click_emits_the_action_of_the_button(cx: &mut TestAppContext) {
    let model = finished();
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));

    for action in [CellAction::RunAgain, CellAction::CopyCommand] {
        let button = painted(&mut cx, action_id(cell, action));
        cx.simulate_click(button.center(), Modifiers::none());
    }
    assert_eq!(actions(window, &cx), [CellAction::RunAgain, CellAction::CopyCommand]);

    // A click on the header outside its buttons emits nothing.
    let status = painted(&mut cx, part_id(cell, HeaderPart::Status));
    cx.simulate_click(status.center(), Modifiers::none());
    assert_eq!(actions(window, &cx).len(), 2);
}

#[gpui::test]
fn a_running_cell_offers_interrupt(cx: &mut TestAppContext) {
    let model = running(4_000);
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));
    assert_eq!(bounds_of(&mut cx, action_id(cell, CellAction::RunAgain)), None);
    let interrupt = painted(&mut cx, action_id(cell, CellAction::Interrupt));
    cx.simulate_click(interrupt.center(), Modifiers::none());
    assert_eq!(actions(window, &cx), [CellAction::Interrupt]);
}

#[gpui::test]
fn without_command_text_the_focus_skips_what_is_not_offered(cx: &mut TestAppContext) {
    let mut model = finished();
    model.text = String::new();
    let (window, mut cx) = open(cx, ChromeView::new(model));

    focus_next(&mut cx); // header
    focus_next(&mut cx);
    press(&mut cx, "enter");
    assert_eq!(actions(window, &cx), [CellAction::ToggleCollapse]);
    // Back on the header: there is no other stop.
    focus_next(&mut cx);
    press(&mut cx, "enter");
    assert_eq!(actions(window, &cx), [CellAction::ToggleCollapse]);
}

/// The collapse toggle follows the rule of every other action: it is drawn, and is a tab stop,
/// only when the content offers it.
#[gpui::test]
fn a_header_without_the_collapse_action_has_no_toggle(cx: &mut TestAppContext) {
    let model = finished();
    let cell = model.cell;
    let mut content = header_content(&model);
    content.actions.retain(|action| *action != CellAction::ToggleCollapse);
    let mut view = ChromeView::new(model);
    view.cached = Some(Arc::new(content));
    let (window, mut cx) = open(cx, view);

    // No toggle is painted; the command text and the other actions are.
    assert_eq!(bounds_of(&mut cx, action_id(cell, CellAction::ToggleCollapse)), None);
    let header = painted(&mut cx, header_id(cell));
    let command = painted(&mut cx, part_id(cell, HeaderPart::Command));
    assert!(inside(command, header));
    let offered = [CellAction::CopyCommand, CellAction::RunAgain];
    for action in offered {
        painted(&mut cx, action_id(cell, action));
    }

    // The focus goes from the header straight to the first action that is offered, through
    // the others, and back to the header: there is no stop for a toggle.
    focus_next(&mut cx);
    let header_focus = cx.update(|window, cx| window.focused(cx)).expect("the header");
    for _ in offered {
        focus_next(&mut cx);
        press(&mut cx, "enter");
    }
    assert_eq!(actions(window, &cx), offered);
    focus_next(&mut cx);
    assert_eq!(cx.update(|window, cx| window.focused(cx)), Some(header_focus));
}

// --- collapse --------------------------------------------------------------------------------

#[gpui::test]
fn collapse_toggles_and_shows_the_hidden_line_notice(cx: &mut TestAppContext) {
    let mut model = finished();
    run(&mut model).output.lines = 2_001;
    let cell = model.cell;
    let offered = header_content(&model).actions.len();
    let mut view = ChromeView::new(model);
    view.apply_toggle = true;
    let (window, mut cx) = open(cx, view);
    let collapsed =
        |cx: &VisualTestContext| window.read_with(cx, |view, _| view.model.collapsed).unwrap();

    assert!(!collapsed(&cx));
    assert_eq!(bounds_of(&mut cx, collapsed_notice_id(cell)), None, "nothing is hidden yet");
    assert_eq!(part(&mut cx, cell, HeaderPart::Lines), None);

    // Collapse with the keyboard: header, then the collapse button.
    focus_next(&mut cx);
    focus_next(&mut cx);
    press(&mut cx, "enter");
    assert_eq!(actions(window, &cx), [CellAction::ToggleCollapse]);
    assert!(collapsed(&cx));

    let header = painted(&mut cx, header_id(cell));
    let notice = painted(&mut cx, collapsed_notice_id(cell));
    assert!(notice.top() >= header.bottom(), "the notice is below the header");
    assert_eq!(notice.size.width, header.size.width);
    painted(&mut cx, part_id(cell, HeaderPart::Lines));

    // The collapse button kept the focus: Enter expands again.
    press(&mut cx, "enter");
    assert!(!collapsed(&cx));
    assert_eq!(bounds_of(&mut cx, collapsed_notice_id(cell)), None);

    // Collapse again, then expand from the notice: it is the next tab stop after the actions.
    press(&mut cx, "enter");
    assert!(collapsed(&cx));
    for _ in 0..offered {
        focus_next(&mut cx);
    }
    press(&mut cx, "space");
    assert!(!collapsed(&cx), "the notice emits ToggleCollapse");
    assert_eq!(actions(window, &cx), [CellAction::ToggleCollapse; 4]);

    // And with the mouse.
    change(window, &mut cx, |view| view.model.collapsed = true);
    let notice = painted(&mut cx, collapsed_notice_id(cell));
    cx.simulate_click(notice.center(), Modifiers::none());
    assert!(!collapsed(&cx));
    assert_eq!(bounds_of(&mut cx, collapsed_notice_id(cell)), None);
}

#[gpui::test]
fn collapsed_output_that_is_not_long_has_no_notice(cx: &mut TestAppContext) {
    let mut model = finished();
    model.collapsed = true;
    run(&mut model).output.lines = ViewConfig::default().collapse_after_lines;
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));

    painted(&mut cx, part_id(cell, HeaderPart::Lines));
    assert_eq!(bounds_of(&mut cx, collapsed_notice_id(cell)), None, "no line is hidden");

    change(window, &mut cx, |view| run(&mut view.model).output.lines += 1);
    painted(&mut cx, collapsed_notice_id(cell));
}

#[gpui::test]
fn a_notice_for_no_hidden_line_is_empty(cx: &mut TestAppContext) {
    let model = finished();
    let cell = model.cell;
    let mut view = ChromeView::new(model);
    view.extra = Extra::Notice(0);
    let (window, mut cx) = open(cx, view);

    // Nothing is hidden: nothing is painted, and there is no tab stop.
    assert_eq!(bounds_of(&mut cx, collapsed_notice_id(cell)), None);
    focus_next(&mut cx);
    assert!(cx.update(|window, cx| window.focused(cx)).is_none());

    // One hidden line: the notice is there, takes the focus, and emits when activated.
    change(window, &mut cx, |view| view.extra = Extra::Notice(1));
    let viewport = cx.update(|window, _| window.viewport_size());
    let notice = painted(&mut cx, collapsed_notice_id(cell));
    assert_eq!(notice.size.width, viewport.width);
    focus_next(&mut cx);
    press(&mut cx, "enter");
    assert_eq!(actions(window, &cx), [CellAction::ToggleCollapse]);
    let emitted_for = window.read_with(&cx, |view, _| view.actions.borrow()[0].0).unwrap();
    assert_eq!(emitted_for, cell);
}

// --- output and system cells (spec §2.3, §4.4 item 7, §4.5 rule 2) ---------------------------

#[gpui::test]
fn a_notice_with_output_offers_its_toggle_and_one_without_offers_nothing(cx: &mut TestAppContext) {
    let model = finished();
    let cell = model.cell;
    let mut view = ChromeView::new(model);
    view.extra = Extra::CellNotice(Notice::StartupOutput, 12, true);
    let (window, mut cx) = open(cx, view);
    let viewport = cx.update(|window, _| window.viewport_size());

    let heading = painted(&mut cx, notice_id(cell));
    assert_eq!(heading.size.width, viewport.width);
    let toggle = painted(&mut cx, action_id(cell, CellAction::ToggleCollapse));
    assert!(inside(toggle, heading));
    // No command header, and no action but the toggle.
    assert_eq!(bounds_of(&mut cx, header_id(cell)), None);
    for action in [CellAction::CopyCommand, CellAction::RunAgain, CellAction::Interrupt] {
        assert_eq!(bounds_of(&mut cx, action_id(cell, action)), None, "{action:?}");
    }

    // The heading, then the toggle, are tab stops; Enter on the toggle emits.
    focus_next(&mut cx);
    focus_next(&mut cx);
    press(&mut cx, "enter");
    assert_eq!(actions(window, &cx), [CellAction::ToggleCollapse]);

    // "Kernel restarted" has no output: a heading, a tab stop, nothing to activate.
    change(window, &mut cx, |view| {
        view.extra = Extra::CellNotice(Notice::KernelRestarted, 0, false);
    });
    painted(&mut cx, notice_id(cell));
    assert_eq!(bounds_of(&mut cx, action_id(cell, CellAction::ToggleCollapse)), None);
}

// --- frames (spec §1.5 M-09) -------------------------------------------------------------------

/// Delivers the window's pending next-frame callbacks and returns how many there were; see
/// `terminal_grid.rs`. The chrome never asks for an animation frame, so this is always zero.
fn deliver_next_frame(cx: &mut VisualTestContext) -> usize {
    cx.update(|window, cx| window.simulate_next_frame(cx))
}

/// Lets `ms` milliseconds pass, a tenth of a second at a time. The view's clock advances with
/// the executor's, as a wall clock would. Returns the frame requests that were seen.
fn pass_time(window: WindowHandle<ChromeView>, cx: &mut VisualTestContext, ms: u64) -> usize {
    assert_eq!(ms % 100, 0, "time passes in whole tenths of a second");
    let clock = window.read_with(cx, |view, _| Rc::clone(&view.clock_ms)).unwrap();
    let mut frame_requests = 0;
    for _ in 0..ms / 100 {
        clock.set(clock.get() + 100);
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        frame_requests += deliver_next_frame(cx);
    }
    frame_requests
}

#[gpui::test]
fn the_header_of_a_finished_run_requests_no_frame(cx: &mut TestAppContext) {
    for model in [finished(), full()] {
        let (window, mut cx) = open(cx, ChromeView::new(model));
        assert_eq!(renders(window, &cx).len(), 1);
        assert_eq!(deliver_next_frame(&mut cx), 0, "painting the header asked for a frame");

        // Ten seconds pass: no timer fires, no frame is asked for, nothing is rendered.
        assert_eq!(pass_time(window, &mut cx, 10_000), 0);
        assert_eq!(renders(window, &cx).len(), 1);

        // Control: the harness does render again when something changes.
        change(window, &mut cx, |view| run(&mut view.model).verified = false);
        assert_eq!(renders(window, &cx).len(), 2);
        assert_eq!(pass_time(window, &mut cx, 3_000), 0);
        assert_eq!(renders(window, &cx).len(), 2);
    }
}

#[gpui::test]
fn interrupted_unknown_and_queued_runs_request_no_frame(cx: &mut TestAppContext) {
    let mut interrupted = finished();
    run(&mut interrupted).status = RunStatus::Interrupted;
    let mut unknown = finished();
    run(&mut unknown).status = RunStatus::Unknown;
    let mut queued = finished();
    run(&mut queued).status = RunStatus::Queued;

    for model in [interrupted, unknown, queued] {
        let (window, mut cx) = open(cx, ChromeView::new(model));
        assert_eq!(pass_time(window, &mut cx, 5_000), 0);
        assert_eq!(renders(window, &cx).len(), 1);
    }
}

#[gpui::test]
fn the_header_of_a_running_run_is_drawn_once_per_second(cx: &mut TestAppContext) {
    // The window opens 300 ms into the command.
    let model = running(300);
    let cell = model.cell;
    let (window, mut cx) = open(cx, ChromeView::new(model));
    let start = STARTED_MS;
    assert_eq!(renders(window, &cx), [start + 300]);
    assert_eq!(
        part(&mut cx, cell, HeaderPart::Duration).map(|b| b.size.width > px(0.)),
        Some(true)
    );

    // Ten seconds: the header is drawn when each second of the running time begins, and at
    // no other time. No animation frame is ever asked for.
    assert_eq!(pass_time(window, &mut cx, 10_000), 0);
    let drawn = renders(window, &cx);
    let expected: Vec<u64> =
        std::iter::once(start + 300).chain((1..=10).map(|second| start + second * 1000)).collect();
    assert_eq!(drawn, expected);
    for pair in drawn[1..].windows(2) {
        assert!(pair[1] - pair[0] >= 1000, "two frames within a second: {pair:?}");
    }
    let content = window.read_with(&cx, |view, _| header_content(&view.model)).unwrap();
    assert_eq!(content.duration.as_deref(), Some("10 s"));
}

#[gpui::test]
fn other_renders_do_not_add_timers(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, ChromeView::new(running(0)));

    // Output arrives five times a second for five seconds: 25 renders for the output, and
    // still one per second for the clock. If every paint started a timer of its own, the
    // clock alone would cause far more than five.
    for _ in 0..25 {
        pass_time(window, &mut cx, 200);
        change(window, &mut cx, |view| run(&mut view.model).output.lines += 1);
    }
    assert_eq!(renders(window, &cx).len(), 1 + 25 + 5);
}

#[gpui::test]
fn a_clock_that_stands_still_cannot_make_the_header_spin(cx: &mut TestAppContext) {
    // One millisecond before a second boundary, and the caller's clock never moves.
    let (window, mut cx) = open(cx, ChromeView::new(running(999)));
    let stuck = window.read_with(&cx, |view, _| Rc::clone(&view.clock_ms)).unwrap();
    for _ in 0..500 {
        cx.executor().advance_clock(Duration::from_millis(10));
        cx.run_until_parked();
        assert_eq!(deliver_next_frame(&mut cx), 0);
    }
    assert_eq!(stuck.get(), STARTED_MS + 999);
    // Five seconds: the first wake-up after 1 ms, then one per second.
    assert_eq!(renders(window, &cx).len(), 1 + 5);
}

/// What is guaranteed: a header that is not in the element tree wakes nothing. Being out of
/// sight is not enough; see `a_header_that_is_only_clipped_still_wakes_its_view`.
#[gpui::test]
fn the_clock_stops_when_the_run_ends_or_leaves_the_element_tree(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, ChromeView::new(running(0)));
    pass_time(window, &mut cx, 3_000);
    assert_eq!(renders(window, &cx).len(), 1 + 3);

    // The run ends: one render for the change, and none after it.
    change(window, &mut cx, |view| {
        let run = run(&mut view.model);
        run.status = RunStatus::Succeeded;
        run.ended_at = Some(Timestamp(STARTED_MS + 3_000));
    });
    assert_eq!(renders(window, &cx).len(), 1 + 3 + 1);
    assert_eq!(pass_time(window, &mut cx, 5_000), 0);
    assert_eq!(renders(window, &cx).len(), 1 + 3 + 1);

    // A running cell whose header the view no longer builds (a pane that virtualises builds
    // chrome only for its visible range) costs nothing.
    let (window, mut cx) = open(&mut cx, ChromeView::new(running(0)));
    pass_time(window, &mut cx, 2_000);
    assert_eq!(renders(window, &cx).len(), 1 + 2);
    change(window, &mut cx, |view| view.show_header = false);
    let before = renders(window, &cx).len();
    assert_eq!(pass_time(window, &mut cx, 5_000), 0);
    assert_eq!(renders(window, &cx).len(), before);

    // Built again: the clock runs again.
    change(window, &mut cx, |view| view.show_header = true);
    pass_time(window, &mut cx, 3_000);
    assert_eq!(renders(window, &cx).len(), before + 1 + 3);
}

/// The limit of the guarantee, pinned so that nobody relies on more: GPUI paints the children
/// of a container also when they are clipped away, so a running header that is in the tree
/// but out of sight still wakes its view once per second. The pane must not keep such headers
/// in the tree.
#[gpui::test]
fn a_header_that_is_only_clipped_still_wakes_its_view(cx: &mut TestAppContext) {
    let model = running(0);
    let cell = model.cell;
    let mut view = ChromeView::new(model);
    view.clip_header = true;
    let (window, mut cx) = open(cx, view);

    // The header is in the tree, inside a container without height that hides its overflow.
    let header = bounds_of(&mut cx, header_id(cell)).expect("the header is in the tree");
    assert!(header.size.height > px(0.), "the header itself has its height; it is clipped");
    assert_eq!(pass_time(window, &mut cx, 5_000), 0);
    assert_eq!(renders(window, &cx).len(), 1 + 5, "one wake-up per second, although unseen");
}

/// Wake-ups are on a grid of whole seconds of running time. A timer that fires late is followed
/// by the next point of the grid, not by "a second later", so the lateness does not add up and
/// no second of the running time is skipped.
#[gpui::test]
fn late_timers_do_not_make_the_running_time_skip_a_second(cx: &mut TestAppContext) {
    // The window opens 250 ms into the command: the grid is at 750 ms, 1750 ms, … from now.
    let (window, mut cx) = open(cx, ChromeView::new(running(250)));
    let clock = window.read_with(&cx, |view, _| Rc::clone(&view.clock_ms)).unwrap();

    // Time passes in steps of 300 ms while the UI thread is busy: the scheduler's clock is moved
    // without running anything (`advance_clock` would run every timer at its exact time), and
    // only then do the timers that are due run. So every timer fires up to 250 ms late.
    for _ in 0..40 {
        clock.set(clock.get() + 300);
        cx.dispatcher.scheduler().clock().advance(Duration::from_millis(300));
        cx.run_until_parked();
        assert_eq!(deliver_next_frame(&mut cx), 0);
    }

    let drawn = renders(window, &cx);
    let seconds: Vec<u64> = drawn.iter().map(|now| (now - STARTED_MS) / 1000).collect();
    // Twelve seconds passed: every second from 0 to 12 was shown, in order, once.
    assert_eq!(seconds, (0..=12).collect::<Vec<u64>>(), "renders at {drawn:?}");
    // Each wake-up came with the first step after its point of the grid.
    for (second, now) in seconds.iter().zip(&drawn).skip(1) {
        let late = (now - STARTED_MS) - second * 1000;
        assert!(late < 300, "second {second} was shown {late} ms late");
    }
}

#[gpui::test]
fn reduced_motion_keeps_the_time_and_stops_the_mark(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_reduce_motion(true));

    // The running time is information, not motion: it still updates once per second.
    let (window, mut cx) = open(cx, ChromeView::new(running(0)));
    assert_eq!(pass_time(window, &mut cx, 5_000), 0);
    assert_eq!(renders(window, &cx).len(), 1 + 5);

    // Without a known start there is no running time, and the mark stands still: nothing in
    // the header changes with time, and it is not drawn again.
    let mut untimed = running(0);
    run(&mut untimed).started_at = None;
    let (window, mut cx) = open(&mut cx, ChromeView::new(untimed.clone()));
    assert_eq!(pass_time(window, &mut cx, 5_000), 0);
    assert_eq!(renders(window, &cx).len(), 1);

    // With motion allowed the mark of the same header steps once per second.
    cx.update(|_, cx| cx.set_reduce_motion(false));
    let (window, mut cx) = open(&mut cx, ChromeView::new(untimed));
    assert_eq!(pass_time(window, &mut cx, 5_000), 0);
    let drawn = renders(window, &cx).len();
    assert!((1 + 4..=1 + 5).contains(&drawn), "{drawn} renders in five seconds");
}

// --- measurement (indicative) -------------------------------------------------------------------

/// A pane full of cells: thirty command headers, one of them running.
struct ManyHeaders {
    models: Vec<CommandHeaderModel>,
    theme: CellTheme,
}

impl Render for ManyHeaders {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().flex().flex_col().children(
            self.models.iter().map(|model| command_header(model, &self.theme, |_, _, _, _| {})),
        )
    }
}

/// Prints what a frame of thirty headers costs on the UI thread (render, layout, paint).
///
/// The numbers are **indicative only**: dev profile, the test platform's placeholder text
/// system and no GPU. Nothing is asserted about time; the test asserts only that every frame
/// painted every header. Read the output with `--no-capture`.
#[gpui::test]
fn measure_a_pane_of_thirty_headers(cx: &mut TestAppContext) {
    const HEADERS: u32 = 30;
    const FRAMES: u32 = 200;

    let mut models: Vec<CommandHeaderModel> = (0..HEADERS).map(|_| full()).collect();
    models[0] = running(12_400);
    let cells: Vec<CellId> = models.iter().map(|model| model.cell).collect();

    let started = std::time::Instant::now();
    for _ in 0..FRAMES {
        for model in &models {
            std::hint::black_box(header_content(std::hint::black_box(model)));
        }
    }
    let content = started.elapsed() / (FRAMES * HEADERS);

    let window = cx.add_window(|_window, _cx| ManyHeaders { models, theme: CellTheme::dark() });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();

    let started = std::time::Instant::now();
    for frame in 0..FRAMES {
        window
            .update(&mut cx, |view, _, cx| {
                // A new revision of one cell, as a delta would bring it.
                run(&mut view.models[1]).output.lines = 12_000 + u64::from(frame);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
    }
    let frame = started.elapsed() / FRAMES;

    for cell in cells {
        painted(&mut cx, header_id(cell));
    }
    println!(
        "MEASURE headers={HEADERS} frames={FRAMES} header_content={content:?}/header \
         frame={frame:?} (render+layout+paint, headless, dev profile; indicative only)"
    );
}
