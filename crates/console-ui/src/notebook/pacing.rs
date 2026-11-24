//! When a notebook pane draws output that streams in (spec §8.2 "Output updates are batched per
//! frame"; §1.5 M-08: other surfaces stay responsive during a flood), without GPUI.
//!
//! Output that streams in (a running run's lines, its growth, a live screen that is not echoing
//! a key) is drawn at most every [`STREAM_FRAME`], in a pane that does not have the keyboard at
//! most every [`BACKGROUND_STREAM_FRAME`]: at once when that much time has passed since the pane
//! was last drawn, else by one timer that draws the pane when it has. A window draws all its
//! panes in one frame, so another pane's stream is what a key's echo waits for (spec §1.5 M-08:
//! typing in one surface while another floods). Anything else,
//! fetched history and a key's echo among it, is drawn by the next frame; so is a run that
//! starts or ends and a live screen's first state: the keyboard may move to the live cell they
//! show, and keys reach only what was drawn.

use std::time::{Duration, Instant};

use console_domain::document::DocumentChange;
use console_domain::ids::RunId;
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;

use crate::daemon::DaemonEvent;

/// While output streams into a pane, the pane is drawn at most this often.
pub(crate) const STREAM_FRAME: Duration = Duration::from_millis(33);

/// While output streams into a pane that does not have the keyboard, the pane is drawn at most
/// this often *(tunable)*: ten frames a second still show it moving.
pub(crate) const BACKGROUND_STREAM_FRAME: Duration = Duration::from_millis(100);

/// A live screen's update this soon after a key went to its program is that key's echo, drawn
/// by the next frame (spec §1.5 M-03).
pub(crate) const ECHO_WINDOW: Duration = Duration::from_millis(500);

/// How the pane redraws for one daemon event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Redraw {
    /// By the next frame.
    Now,
    /// By a timer that fires after this long: start it.
    After(Duration),
    /// By the timer that runs already.
    Waiting,
}

/// The pane's side of the pacing: when it was last drawn, when a key last went to its program,
/// and whether a timer waits to draw it.
#[derive(Debug, Default)]
pub(crate) struct Pacing {
    drawn_at: Option<Instant>,
    typed_at: Option<Instant>,
    waiting: bool,
}

impl Pacing {
    /// The pane was drawn at `now`; a timer that waited is no longer needed.
    pub(crate) fn drawn(&mut self, now: Instant) {
        self.drawn_at = Some(now);
        self.waiting = false;
    }

    /// A key went to the attached run's program at `now`.
    pub(crate) fn typed(&mut self, now: Instant) {
        self.typed_at = Some(now);
    }

    /// The timer fired: the pane is drawn by the next frame.
    pub(crate) fn fired(&mut self) {
        self.waiting = false;
    }

    /// How to redraw for `event`, which arrived at `now`; `attached` is the run the keyboard
    /// goes to, `running` tells whether a run is running, and `focused` whether the pane has the
    /// keyboard.
    pub(crate) fn redraw(
        &mut self,
        event: &DaemonEvent,
        attached: Option<RunId>,
        running: impl Fn(RunId) -> bool,
        now: Instant,
        focused: bool,
    ) -> Redraw {
        if !self.streams(event, attached, running, now) {
            return Redraw::Now;
        }
        if self.waiting {
            return Redraw::Waiting;
        }
        let frame = if focused { STREAM_FRAME } else { BACKGROUND_STREAM_FRAME };
        let since = self.drawn_at.map_or(frame, |at| now.saturating_duration_since(at));
        let wait = frame.saturating_sub(since);
        if wait.is_zero() {
            return Redraw::Now;
        }
        self.waiting = true;
        Redraw::After(wait)
    }

    /// Whether `event` only brings output that streams in: a running run's lines, a live
    /// screen's update that is neither its first state nor the echo of a key, running runs that
    /// grew, items.
    fn streams(
        &self,
        event: &DaemonEvent,
        attached: Option<RunId>,
        running: impl Fn(RunId) -> bool,
        now: Instant,
    ) -> bool {
        match event {
            // Lines fetched for a scroll, "go to the start", or a find are history: drawn now.
            DaemonEvent::Lines(lines) => match lines.source {
                OutputSource::Run(run) => running(run),
                OutputSource::Cell(_) => false,
            },
            DaemonEvent::Screen(update) => {
                let echo = Some(update.run) == attached
                    && self
                        .typed_at
                        .is_some_and(|at| now.saturating_duration_since(at) < ECHO_WINDOW);
                !echo && !update.reset
            }
            DaemonEvent::Delta(delta) => delta.changes.iter().all(|change| match change {
                // Growth of a run that was running and still is; not its start or its end.
                DocumentChange::RunUpdated(run) => {
                    running(run.id) && run.status == RunStatus::Running
                }
                DocumentChange::ItemAdded(_) | DocumentChange::ItemRemoved(_) => true,
                _ => false,
            }),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::document::Delta;
    use console_domain::ids::{CellId, DocumentId, ItemId};
    use console_domain::kernel::TerminalSize;
    use console_domain::output::OutputSize;
    use console_domain::screen::{Cursor, ScreenModes, ScreenUpdate};

    use super::*;
    use crate::daemon::OutputLines;

    fn lines(source: OutputSource) -> DaemonEvent {
        DaemonEvent::Lines(OutputLines {
            source,
            first_line: 0,
            lines: Vec::new(),
            size: OutputSize::default(),
        })
    }

    fn screen(run: RunId) -> DaemonEvent {
        DaemonEvent::Screen(ScreenUpdate {
            run,
            reset: false,
            size: TerminalSize::new(80, 24).unwrap(),
            alternate: false,
            cursor: Cursor::default(),
            modes: ScreenModes::default(),
            title: None,
            cwd: None,
            rows: Default::default(),
            more: false,
        })
    }

    fn delta(changes: Vec<DocumentChange>) -> DaemonEvent {
        DaemonEvent::Delta(Delta { document: DocumentId::new(), seq: 1, changes })
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_running_runs_lines_wait_for_their_frame_and_one_timer_draws_them() {
        let (run, t0) = (RunId::new(), Instant::now());
        let running = |r: RunId| r == run;
        let mut pacing = Pacing::default();
        pacing.drawn(t0);
        // 10 ms after a frame: one timer, for the 23 ms left.
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, t0 + 10 * MS, true),
            Redraw::After(23 * MS)
        );
        // More lines while it waits start no other timer.
        for at in [12, 20, 32] {
            let now = t0 + at * MS;
            assert_eq!(
                pacing.redraw(&lines(OutputSource::Run(run)), None, running, now, true),
                Redraw::Waiting
            );
        }
        // So does an item that went (a run's growth and its items stream in too).
        let item = delta(vec![DocumentChange::ItemRemoved(ItemId::new())]);
        assert_eq!(pacing.redraw(&item, None, running, t0 + 32 * MS, true), Redraw::Waiting);
        // The timer fires and the pane is drawn: the trailing redraw happened.
        pacing.fired();
        pacing.drawn(t0 + 33 * MS);
        // Lines 40 ms after that frame are drawn by the next one.
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, t0 + 73 * MS, true),
            Redraw::Now
        );
    }

    #[test]
    fn a_frame_drawn_for_another_reason_takes_the_timers_place() {
        let (run, t0) = (RunId::new(), Instant::now());
        let running = |r: RunId| r == run;
        let mut pacing = Pacing::default();
        pacing.drawn(t0);
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, t0 + 5 * MS, true),
            Redraw::After(28 * MS)
        );
        // The window drew the pane meanwhile (its timer is dropped with it): the next lines
        // wait for their own frame again.
        pacing.drawn(t0 + 8 * MS);
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, t0 + 9 * MS, true),
            Redraw::After(32 * MS)
        );
    }

    #[test]
    fn fetched_history_is_drawn_at_once() {
        let (finished, t0) = (RunId::new(), Instant::now());
        let mut pacing = Pacing::default();
        pacing.drawn(t0);
        let none = |_: RunId| false;
        // A finished run's lines (a scroll, "go to the start", a find) and an output cell's.
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(finished)), None, none, t0 + MS, true),
            Redraw::Now
        );
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Cell(CellId::new())), None, none, t0 + MS, true),
            Redraw::Now
        );
        // Also while another run streams and its timer waits.
        let other = RunId::new();
        let running = |r: RunId| r == other;
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(other)), None, running, t0 + MS, true),
            Redraw::After(32 * MS)
        );
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(finished)), None, running, t0 + 2 * MS, true),
            Redraw::Now
        );
    }

    #[test]
    fn a_keys_echo_is_drawn_by_the_next_frame() {
        let (run, other, t0) = (RunId::new(), RunId::new(), Instant::now());
        let running = |_: RunId| true;
        let mut pacing = Pacing::default();
        pacing.drawn(t0);
        // The attached program's screen, without a key: streamed output.
        assert_eq!(
            pacing.redraw(&screen(run), Some(run), running, t0 + MS, true),
            Redraw::After(32 * MS)
        );
        pacing.fired();
        pacing.drawn(t0 + 33 * MS);
        // A key went to it: its screen is the echo, drawn now, also right after a frame.
        pacing.typed(t0 + 34 * MS);
        assert_eq!(
            pacing.redraw(&screen(run), Some(run), running, t0 + 35 * MS, true),
            Redraw::Now
        );
        // Another run's screen is not.
        assert_eq!(
            pacing.redraw(&screen(other), Some(run), running, t0 + 36 * MS, true),
            Redraw::After(30 * MS)
        );
        // Half a second after the key, the screen streams again.
        pacing.fired();
        pacing.drawn(t0 + 600 * MS);
        assert_eq!(
            pacing.redraw(&screen(run), Some(run), running, t0 + 601 * MS, true),
            Redraw::After(32 * MS)
        );
    }

    /// A run that starts or ends, and a live screen's first state, are drawn by the next
    /// frame: the keyboard may move to the live cell they show, and keys reach only what was
    /// drawn.
    #[test]
    fn a_run_that_starts_or_ends_and_a_screens_first_state_are_drawn_at_once() {
        use console_domain::ids::KernelSessionId;
        use console_domain::run::{Run, RunOrigin};
        let (cell, kernel, t0) = (CellId::new(), KernelSessionId::new(), Instant::now());
        let queued = Run::queued(RunId::new(), cell, kernel, "python".into(), RunOrigin::User)
            .expect("a run");
        let run = queued.id;
        let started = Run {
            status: RunStatus::Running,
            execution_number: Some(1),
            started_at: Some(console_domain::time::Timestamp(1)),
            ..queued.clone()
        };
        let mut pacing = Pacing::default();
        pacing.drawn(t0);
        let not_yet = |_: RunId| false;
        let updated = |run: &Run| delta(vec![DocumentChange::RunUpdated(run.clone())]);
        assert_eq!(pacing.redraw(&updated(&started), None, not_yet, t0 + MS, true), Redraw::Now);
        let running = |r: RunId| r == run;
        let mut first = screen(run);
        if let DaemonEvent::Screen(update) = &mut first {
            update.reset = true;
        }
        assert_eq!(pacing.redraw(&first, Some(run), running, t0 + 2 * MS, true), Redraw::Now);
        // Its growth streams in.
        assert_eq!(
            pacing.redraw(&updated(&started), Some(run), running, t0 + 3 * MS, true),
            Redraw::After(30 * MS)
        );
        pacing.fired();
        pacing.drawn(t0 + 33 * MS);
        let ended = Run {
            status: RunStatus::Succeeded,
            ended_at: Some(console_domain::time::Timestamp(2)),
            ..started.clone()
        };
        assert_eq!(
            pacing.redraw(&updated(&ended), Some(run), running, t0 + 34 * MS, true),
            Redraw::Now
        );
    }

    /// A pane without the keyboard draws its stream at most every
    /// [`super::BACKGROUND_STREAM_FRAME`]; the pane with it every [`STREAM_FRAME`].
    #[test]
    fn a_pane_without_the_keyboard_draws_its_stream_less_often() {
        let (run, t0) = (RunId::new(), Instant::now());
        let running = |r: RunId| r == run;
        let mut pacing = Pacing::default();
        pacing.drawn(t0);
        let wait = super::BACKGROUND_STREAM_FRAME - 10 * MS;
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, t0 + 10 * MS, false),
            Redraw::After(wait)
        );
        pacing.fired();
        pacing.drawn(t0 + super::BACKGROUND_STREAM_FRAME);
        let later = t0 + super::BACKGROUND_STREAM_FRAME + 40 * MS;
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, later, false),
            Redraw::After(60 * MS)
        );
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, later, true),
            Redraw::Waiting,
            "one timer at a time"
        );
    }

    #[test]
    fn an_idle_pane_starts_no_timer() {
        let (run, t0) = (RunId::new(), Instant::now());
        let running = |r: RunId| r == run;
        let mut pacing = Pacing::default();
        // Never drawn, or drawn long ago: streamed output is drawn by the next frame.
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, t0, true),
            Redraw::Now
        );
        pacing.drawn(t0);
        assert_eq!(
            pacing.redraw(&lines(OutputSource::Run(run)), None, running, t0 + STREAM_FRAME, true),
            Redraw::Now
        );
        assert_eq!(
            pacing.redraw(
                &lines(OutputSource::Run(run)),
                None,
                running,
                t0 + 10 * STREAM_FRAME,
                true
            ),
            Redraw::Now
        );
        // Anything that is not streamed output never waits.
        let later = t0 + 10 * STREAM_FRAME + MS;
        let moved = delta(vec![DocumentChange::CellMoved { cell: CellId::new(), after: None }]);
        assert_eq!(pacing.redraw(&moved, None, running, later, true), Redraw::Now);
        assert_eq!(
            pacing.redraw(&DaemonEvent::ScreenEnded(run), None, running, later, true),
            Redraw::Now
        );
        assert!(!pacing.waiting);
    }
}
