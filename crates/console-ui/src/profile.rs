//! The window's frame timer (feature `profile`; spec §1.5 M-06, M-08; M3 plan decision 12).
//!
//! Without a GPU, a frame's time is measured as the CPU time the window's thread spends on it
//! inside the process: building the panes' elements (`render`), their layout (`layout`: the
//! panes' `request_layout`, and the layout pass of the whole window that runs before the first
//! prepaint), `prepaint` (shaping the rows that changed), and `paint` (emitting the scene). The
//! GPU's (or the software rasterizer's) work after that is not part of it; the desktop drivers'
//! screen probe covers it from outside.
//!
//! Every notebook pane wraps its element in [`Timed`]. A frame starts with the first pane that
//! renders after a paint and ends with the last pane's paint, so its `span` covers every pane
//! and what the window lays out between them. What the window's thread does between frames for
//! the panes (applying what the daemon said, [`event`]) is counted with the next frame.
//!
//! The timer writes one line per frame to the file named by [`LOG_VAR`], when it is set at the
//! first frame, and does nothing otherwise. Each line is tab-separated:
//!
//! ```text
//! f  <unix ms at the frame's start>  <span µs>  <render µs>  <layout µs>  <prepaint µs>
//!    <paint µs>  <panes>  <rows shaped>  <events since the last frame>  <their µs>
//! ```
//!
//! The file is flushed at most every [`FLUSH_EVERY`] and is bounded by [`MAX_FRAMES`] lines.

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, IntoElement,
    LayoutId, Pixels, Window,
};

/// The environment variable that names the frame log; nothing is timed without it.
pub const LOG_VAR: &str = "CONSOLE_FRAME_LOG";

/// How often the frame log is flushed to its file, at most.
pub const FLUSH_EVERY: Duration = Duration::from_millis(500);

/// The most frames one log holds (about an hour at 60 frames a second).
pub const MAX_FRAMES: u64 = 216_000;

/// One frame as the timer saw it.
#[derive(Debug, Default, Clone, Copy)]
struct Frame {
    /// When the first pane began to render.
    started: Option<Instant>,
    /// The wall-clock time of `started`, in ms since the Unix epoch.
    started_unix_ms: u128,
    /// When the last pane's paint ended.
    ended: Option<Instant>,
    /// The first prepaint and the first paint of the frame began.
    first_prepaint: Option<Instant>,
    first_paint: Option<Instant>,
    /// Time inside the panes' own phases.
    render: Duration,
    layout: Duration,
    prepaint: Duration,
    paint: Duration,
    panes: u32,
    rows_shaped: u64,
    /// A pane painted: the next render begins another frame.
    painted: bool,
}

/// The timer of the window's thread.
struct Timer {
    out: Option<BufWriter<File>>,
    frame: Frame,
    frames: u64,
    events: u64,
    event_time: Duration,
    flushed: Instant,
}

impl Timer {
    fn new() -> Self {
        let out =
            std::env::var_os(LOG_VAR).and_then(|path| File::create(path).ok()).map(BufWriter::new);
        Timer {
            out,
            frame: Frame::default(),
            frames: 0,
            events: 0,
            event_time: Duration::ZERO,
            flushed: Instant::now(),
        }
    }

    fn enabled(&self) -> bool {
        self.out.is_some() && self.frames < MAX_FRAMES
    }

    /// Writes the frame in progress, if a pane painted in it, and starts the next.
    fn close(&mut self) {
        let frame = std::mem::take(&mut self.frame);
        let (Some(started), Some(ended), true) = (frame.started, frame.ended, frame.painted) else {
            self.frame = frame;
            return;
        };
        let us = |d: Duration| d.as_micros();
        // The layout of the whole window runs after every pane's `request_layout` and before
        // the first prepaint; the panes' own layout time is inside that stretch.
        let layout_pass = match (frame.first_prepaint, frame.started) {
            (Some(prepaint), Some(start)) => {
                prepaint.saturating_duration_since(start).saturating_sub(frame.render)
            }
            _ => frame.layout,
        };
        let prepaint_pass = match (frame.first_prepaint, frame.first_paint) {
            (Some(prepaint), Some(paint)) => paint.saturating_duration_since(prepaint),
            _ => frame.prepaint,
        };
        let paint_pass =
            frame.first_paint.map_or(frame.paint, |paint| ended.saturating_duration_since(paint));
        let line = format!(
            "f\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            frame.started_unix_ms,
            us(ended.saturating_duration_since(started)),
            us(frame.render),
            us(layout_pass.max(frame.layout)),
            us(prepaint_pass.max(frame.prepaint)),
            us(paint_pass.max(frame.paint)),
            frame.panes,
            frame.rows_shaped,
            self.events,
            us(self.event_time),
        );
        self.events = 0;
        self.event_time = Duration::ZERO;
        self.frames += 1;
        if let Some(out) = self.out.as_mut() {
            // A measurement aid: a write that fails ends the log, never the window.
            if out.write_all(line.as_bytes()).is_err() {
                self.out = None;
            } else if self.flushed.elapsed() >= FLUSH_EVERY {
                self.flushed = Instant::now();
                if out.flush().is_err() {
                    self.out = None;
                }
            }
        }
    }
}

thread_local! {
    static TIMER: RefCell<Timer> = RefCell::new(Timer::new());
}

fn with(f: impl FnOnce(&mut Timer)) {
    TIMER.with(|timer| {
        let mut timer = timer.borrow_mut();
        if timer.enabled() {
            f(&mut timer);
        }
    });
}

/// A pane begins to render: the start of its part of a frame, and of a new frame after a
/// paint. Returns the time to pass to [`Timed::new`].
#[must_use]
pub fn render_started() -> Instant {
    let now = Instant::now();
    with(|timer| {
        if timer.frame.painted {
            timer.close();
        }
        if timer.frame.started.is_none() {
            timer.frame.started = Some(now);
            timer.frame.started_unix_ms =
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis());
        }
        timer.frame.panes += 1;
    });
    now
}

/// The window's thread applied one thing the daemon said to a pane, which took `took`.
pub fn event(took: Duration) {
    with(|timer| {
        timer.events += 1;
        timer.event_time += took;
    });
}

/// A terminal region shaped `rows` rows in this frame (spec §8.2: rows are shaped once, then
/// reused while they do not change).
pub fn rows_shaped(rows: usize) {
    with(|timer| timer.frame.rows_shaped += rows as u64);
}

/// A pane's element, timed through the phases of the frame.
pub struct Timed {
    child: AnyElement,
}

impl Timed {
    /// Wraps a pane's element; `started` is what [`render_started`] returned at the beginning
    /// of the pane's `render`, whose time ends here.
    pub fn new(child: impl IntoElement, started: Instant) -> Self {
        let child = child.into_any_element();
        let now = Instant::now();
        with(|timer| timer.frame.render += now.saturating_duration_since(started));
        Timed { child }
    }
}

impl IntoElement for Timed {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Timed {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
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
        let started = Instant::now();
        let layout = self.child.request_layout(window, cx);
        let took = started.elapsed();
        with(|timer| timer.frame.layout += took);
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let started = Instant::now();
        with(|timer| {
            timer.frame.first_prepaint.get_or_insert(started);
        });
        // Where the focus went is the containing element's to know; this one only times.
        let _focus = self.child.prepaint(window, cx);
        let took = started.elapsed();
        with(|timer| timer.frame.prepaint += took);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let started = Instant::now();
        with(|timer| {
            timer.frame.first_paint.get_or_insert(started);
        });
        self.child.paint(window, cx);
        let ended = Instant::now();
        with(|timer| {
            timer.frame.paint += ended.saturating_duration_since(started);
            timer.frame.ended = Some(ended);
            timer.frame.painted = true;
        });
    }
}
