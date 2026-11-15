//! Headless tests of the session view (spec §4.6, §5.5, §5.7, §7.2, §7.4, §7.5, §13.2, §2.4
//! M-07): `console_ui::session::SessionView` on GPUI's test platform, driven by a scripted
//! daemon (`session/fake.rs`). No OS window, no GPU, no input injected into the desktop.
//!
//! The test platform has a placeholder text system, so the tests assert what the view hands
//! to its painters (`SessionView::last_frame`: header content, row snapshots, positions),
//! where the elements are painted (debug selectors), what goes to the transport, and how
//! many frames are drawn. Pixels of text are the grid painter's and the chrome's business
//! and are tested there.
//!
//! The tests are in `session/`: `flow.rs` (required tests 1 to 6), `io.rs` (7 to 9 and 13),
//! `idle.rs` (10), `scale.rs` (11), `hostile.rs` (12).

#[path = "session/fake.rs"]
mod fake;
#[path = "session/flow.rs"]
mod flow;
#[path = "session/hostile.rs"]
mod hostile;
#[path = "session/idle.rs"]
mod idle;
#[path = "session/io.rs"]
mod io;
#[path = "session/rules.rs"]
mod rules;
#[path = "session/scale.rs"]
mod scale;

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use console_domain::{BlockId, Timestamp};
use console_protocol::pb;
use console_render::document::{Request, ViewLimits};
use console_ui::session::{
    FrameBlock, FrameRecord, SessionMessage, SessionRequest, SessionView, SessionViewOptions,
    SessionViewStats, default_key_bindings,
};
use console_ui::terminal::{CellMetrics, default_terminal_font, region_text};
use fake::{Daemon, Outbox, STARTED_MS};
use gpui::{
    Bounds, Context, Entity, Focusable, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke,
    Modifiers, MouseButton, Pixels, Render, ScrollDelta, ScrollEvent, Size, TestAppContext,
    VisualTestContext, Window, WindowHandle, div, point, prelude::*, px,
};

/// The pane most tests use, in logical pixels.
const PANE: Size<Pixels> = Size { width: px(800.), height: px(600.) };
/// The font size of the tests.
const FONT_SIZE: Pixels = px(13.);

/// Limits small enough that a few dozen rows exercise chunked fetches and collapsing.
fn limits() -> ViewLimits {
    ViewLimits {
        fetch_chunk_rows: 16,
        collapse_limit_rows: 20,
        collapse_head_rows: 3,
        collapse_tail_rows: 3,
        ..ViewLimits::default()
    }
}

/// The options of the tests: a steady cursor and a wall clock five seconds after the
/// scripted commands started.
fn options() -> SessionViewOptions {
    SessionViewOptions {
        font_size: FONT_SIZE,
        limits: limits(),
        cursor_blink: false,
        wall_clock: Some(Timestamp(STARTED_MS + 5_000)),
        ..SessionViewOptions::default()
    }
}

/// The window's root: it gives the session view a pane of a size the test chooses, at the
/// window's top-left corner.
struct Host {
    /// The view; `None` once a test has closed the pane.
    session: Option<Entity<SessionView>>,
    pane: Size<Pixels>,
    /// Sizes the pane takes in the next draws, one per draw, as while a window border is
    /// dragged: every frame sees another size.
    drag: VecDeque<Size<Pixels>>,
    /// Left-button presses, moves with the left button held, and releases that reached the
    /// pane's owner: events the terminal did not keep for the program (a selection drag).
    pointer: Rc<Cell<[usize; 3]>>,
}

impl Render for Host {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(next) = self.drag.pop_front() {
            self.pane = next;
        }
        let count = |pointer: &Rc<Cell<[usize; 3]>>, index: usize| {
            let pointer = Rc::clone(pointer);
            move || {
                let mut seen = pointer.get();
                seen[index] += 1;
                pointer.set(seen);
            }
        };
        let (down, moved, up) =
            (count(&self.pointer, 0), count(&self.pointer, 1), count(&self.pointer, 2));
        div().size_full().child(
            div()
                .id("pane")
                .w(self.pane.width)
                .h(self.pane.height)
                .flex_none()
                .on_mouse_down(MouseButton::Left, move |_, _, _| down())
                .on_mouse_move(move |event, _, _| {
                    if event.pressed_button == Some(MouseButton::Left) {
                        moved();
                    }
                })
                .on_mouse_up(MouseButton::Left, move |_, _, _| up())
                .children(self.session.clone()),
        )
    }
}

/// How the fixture plays the daemon's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answers {
    /// Every request is answered at once.
    All,
    /// Subscribe requests are answered; row requests wait in [`Fixture::held`].
    HoldRows,
    /// Nothing is answered: the test delivers every message itself.
    None,
}

/// One answer of the scripted daemon.
enum Answer {
    /// A message for `SessionView::receive`.
    Message(SessionMessage),
    /// The answer to a window request, with the request.
    Window(pb::DocumentSetWindowRequest, pb::DocumentSetWindowResponse),
}

/// A session view in a headless window, its transport, and the scripted daemon.
struct Fixture {
    cx: VisualTestContext,
    host: WindowHandle<Host>,
    session: Entity<SessionView>,
    outbox: Outbox,
    daemon: Daemon,
    answers: Answers,
    /// Requests of the outbox the fixture has looked at.
    seen: usize,
    /// Row requests that were not answered.
    held: Vec<pb::BlockRowsRequest>,
}

impl Fixture {
    fn open(cx: &mut TestAppContext, daemon: Daemon) -> Self {
        Self::open_with(cx, daemon, options(), PANE, Answers::All)
    }

    fn open_with(
        cx: &mut TestAppContext,
        daemon: Daemon,
        options: SessionViewOptions,
        pane: Size<Pixels>,
        answers: Answers,
    ) -> Self {
        let outbox = Outbox::default();
        let (document, transport) = (daemon.document, outbox.clone());
        let host = cx.add_window(move |window, cx| {
            let session =
                cx.new(|cx| SessionView::new(document, Box::new(transport), options, window, cx));
            Host { session: Some(session), pane, drag: VecDeque::new(), pointer: Rc::default() }
        });
        let mut cx = VisualTestContext::from_window(host.into(), cx);
        cx.update(|window, cx| {
            cx.bind_keys(default_key_bindings());
            // The user's window is the active one. (The test platform activates
            // asynchronously.)
            window.activate_window();
        });
        let session =
            host.read_with(&cx, |host, _| host.session.clone()).unwrap().expect("a new pane");
        let mut fixture =
            Self { cx, host, session, outbox, daemon, answers, seen: 0, held: Vec::new() };
        fixture.settle();
        fixture
    }

    /// Lets everything run that is due, and plays the daemon's answers, until nothing moves.
    fn settle(&mut self) {
        loop {
            self.cx.run_until_parked();
            let pending = self.outbox.since(self.seen);
            if pending.is_empty() {
                break;
            }
            self.seen += pending.len();
            let mut answers = Vec::new();
            for request in pending {
                let fetch = match &request {
                    SessionRequest::Document(Request::FetchRows(fetch)) => Some(fetch.clone()),
                    _ => None,
                };
                match (self.answers, fetch, &request) {
                    (Answers::None, Some(fetch), _) | (Answers::HoldRows, Some(fetch), _) => {
                        self.held.push(fetch);
                    }
                    (Answers::None, None, _) => {}
                    (_, _, SessionRequest::Document(Request::SetWindow(window))) => {
                        let response = self.daemon.window(window);
                        answers.push(Answer::Window(window.clone(), response));
                    }
                    (Answers::All | Answers::HoldRows, _, _) => {
                        answers.extend(self.daemon.answer(&request).map(Answer::Message));
                    }
                }
            }
            self.answer_all(answers);
        }
    }

    /// Hands answers to the view in order, as one batch. A window answer goes to
    /// `SessionView::receive_window` (the transport seam has no message for it yet).
    fn answer_all(&mut self, answers: Vec<Answer>) {
        if answers.is_empty() {
            return;
        }
        let session = self.session.clone();
        self.cx.update(|_, cx| {
            for answer in answers {
                session.update(cx, |view, cx| match answer {
                    Answer::Message(message) => view.receive(message, cx),
                    Answer::Window(request, response) => {
                        view.receive_window(&request, &response, cx);
                    }
                });
            }
        });
    }

    /// Hands messages to the view in order, as one batch: what arrives between two frames is
    /// drawn by one frame.
    fn receive_all(&mut self, messages: Vec<SessionMessage>) {
        if messages.is_empty() {
            return;
        }
        let session = self.session.clone();
        self.cx.update(|_, cx| {
            for message in messages {
                session.update(cx, |view, cx| view.receive(message, cx));
            }
        });
    }

    /// Hands one message to the view, without letting anything else run.
    fn receive(&mut self, message: SessionMessage) {
        self.receive_all(vec![message]);
    }

    /// Hands one message to the view and settles.
    fn deliver(&mut self, message: SessionMessage) {
        self.receive(message);
        self.settle();
    }

    /// Answers the row requests that were held, in the order they were made, and those that
    /// their answers lead to, until every row on screen is there.
    fn release_rows(&mut self) {
        for _ in 0..256 {
            if self.held.is_empty() {
                break;
            }
            let held = std::mem::take(&mut self.held);
            let answers = held.iter().map(|request| self.daemon.rows(request)).collect();
            self.receive_all(answers);
            self.settle();
        }
        assert!(self.held.is_empty(), "the view keeps asking for rows: {:?}", self.held);
    }

    /// Presses and releases `key` on the focused element: GPUI activates a focused control
    /// when Enter or Space is released on the element it was pressed on.
    fn press(&mut self, key: &'static str) {
        let keystroke = Keystroke::parse(key).expect("a valid keystroke");
        self.cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        self.cx.simulate_event(KeyUpEvent { keystroke });
        self.settle();
    }

    fn view<R>(
        &mut self,
        f: impl FnOnce(&mut SessionView, &mut Window, &mut Context<SessionView>) -> R,
    ) -> R {
        let result = self.session.update_in(&mut self.cx, f);
        self.settle();
        result
    }

    fn frame(&self) -> FrameRecord {
        self.session.read_with(&self.cx, |view, _| view.last_frame().clone())
    }

    fn stats(&self) -> SessionViewStats {
        self.session.read_with(&self.cx, |view, _| view.stats())
    }

    fn following(&self) -> bool {
        self.session.read_with(&self.cx, |view, _| view.is_following())
    }

    /// Every request sent so far.
    fn sent(&self) -> Vec<SessionRequest> {
        self.outbox.all()
    }

    /// The input bytes among the requests from position `from` on, joined.
    fn input_since(&self, from: usize) -> Vec<u8> {
        self.outbox
            .since(from)
            .into_iter()
            .filter_map(|request| match request {
                SessionRequest::Input(bytes) => Some(bytes),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// The `Resize` requests sent so far, as `(cols, rows)`.
    fn resizes(&self) -> Vec<(u16, u16)> {
        self.sent()
            .into_iter()
            .filter_map(|request| match request {
                SessionRequest::Resize { cols, rows } => Some((cols, rows)),
                _ => None,
            })
            .collect()
    }

    /// Gives the pane another size, as a split or a window resize would.
    fn resize(&mut self, pane: Size<Pixels>) {
        self.host
            .update(&mut self.cx, |host, _, cx| {
                host.pane = pane;
                cx.notify();
            })
            .unwrap();
        self.settle();
    }

    /// Drags the pane through `sizes`: every draw sees the next one, and the pane rests at
    /// the last.
    fn drag(&mut self, sizes: &[Size<Pixels>]) {
        let sizes: VecDeque<Size<Pixels>> = sizes.iter().copied().collect();
        self.host
            .update(&mut self.cx, |host, _, cx| {
                host.drag = sizes;
                cx.notify();
            })
            .unwrap();
        self.settle();
        let left = self.host.read_with(&self.cx, |host, _| host.drag.len()).unwrap();
        assert_eq!(left, 0, "the drag was not drawn to its end");
    }

    /// Turns the wheel over the middle of the pane: a positive `dy` moves the content down,
    /// towards older output.
    fn wheel(&mut self, dy: f32) {
        self.wheel_at(point(PANE.width / 2., PANE.height / 2.), dy);
    }

    fn wheel_at(&mut self, position: gpui::Point<Pixels>, dy: f32) {
        self.cx.simulate_event(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
            modifiers: Modifiers::none(),
            ..ScrollEvent::default()
        });
        self.settle();
    }

    /// Gives the terminal the keyboard focus.
    fn focus(&mut self) {
        let focus = self.session.read_with(&self.cx, |view, cx| view.focus_handle(cx));
        self.cx.update(|window, cx| window.focus(&focus, cx));
        self.settle();
    }

    fn keys(&mut self, keystrokes: &str) {
        self.cx.simulate_keystrokes(keystrokes);
        self.settle();
    }

    /// The painted bounds of the element with debug selector `id`, if it was painted in the
    /// last frame.
    fn bounds(&mut self, id: String) -> Option<Bounds<Pixels>> {
        // `debug_bounds` wants a `'static` selector; a test may leak a few short strings.
        self.cx.debug_bounds(Box::leak(id.into_boxed_str()))
    }

    /// The cell metrics the view measures in this window.
    fn metrics(&mut self) -> CellMetrics {
        self.cx.update(|window, cx| {
            let font = default_terminal_font(cx);
            CellMetrics::measure(&font, FONT_SIZE, window)
        })
    }

    /// Lets `ms` milliseconds pass, a tenth of a second at a time, and returns how many
    /// animation frames were asked for meanwhile (the view never asks for one).
    fn pass_time(&mut self, ms: u64) -> usize {
        assert_eq!(ms % 100, 0, "time passes in whole tenths of a second");
        let mut frame_requests = 0;
        for _ in 0..ms / 100 {
            self.cx.executor().advance_clock(Duration::from_millis(100));
            self.settle();
            frame_requests += self.cx.update(|window, cx| window.simulate_next_frame(cx));
        }
        frame_requests
    }
}

/// The block `id` of a frame; it must be on screen.
#[track_caller]
fn shown(frame: &FrameRecord, id: BlockId) -> &FrameBlock {
    frame.blocks.iter().find(|block| block.id == id).unwrap_or_else(|| {
        let ids: Vec<BlockId> = frame.blocks.iter().map(|block| block.id).collect();
        panic!("block {id} is not on screen; the frame has {ids:?}")
    })
}

/// The text of the rows of a block that are on screen, as assistive technology reads it.
#[track_caller]
fn rows_text(block: &FrameBlock) -> String {
    region_text(&block.rows.as_ref().expect("the block has rows on screen").snapshot, 0)
}

/// Asserts that two lengths are the same to within a device pixel.
#[track_caller]
fn assert_px(actual: Pixels, expected: Pixels, what: &str) {
    let difference = f32::from(actual - expected).abs();
    assert!(difference <= 0.51, "{what}: {actual:?}, expected {expected:?}");
}
