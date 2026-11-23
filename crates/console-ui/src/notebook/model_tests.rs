//! The notebook model against a scripted daemon: a real `Document` on the daemon's side, whose
//! operations produce the snapshots and deltas the model receives (spec §7.4).

use std::path::PathBuf;

use console_domain::document::{Delta, Document, OutputCell, SystemNotice};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId, ViewId,
};
use console_domain::kernel::{
    KernelExit, KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSize, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::screen::{Cursor, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;

use console_protocol::client::ItemContent;

use super::*;
use crate::daemon::{DaemonEvent, DaemonRequest, OutputLines, Placement, RequestKind};

const INSTANCE: [u8; 16] = [1; 16];
/// One row of text: 16 px.
const ROW: u64 = 16 * UNITS_PER_PX;
/// The fixed part of a cell: 42 px.
const CHROME: u64 = 42 * UNITS_PER_PX;
/// A pane 600 px high.
const VIEWPORT: u64 = 600 * UNITS_PER_PX;

/// The daemon's side: the document and the surface it belongs to.
struct Daemon {
    document: Document,
    surface: Surface,
    kernel: KernelSessionId,
}

impl Daemon {
    fn new() -> Self {
        let (surface_id, document_id) = (SurfaceId::new(), DocumentId::new());
        let kernel = KernelSessionId::new();
        let surface = Surface {
            id: surface_id,
            title: "Notebook".to_owned(),
            document: document_id,
            profile: ProfileId::new(),
            kernel: Some(kernel),
            revision: 1,
        };
        Self { document: Document::new(document_id, surface_id), surface, kernel }
    }

    fn placement(&self) -> Placement {
        Placement {
            view: ViewId::new(),
            pane: PaneId::new(),
            surface: self.surface.clone(),
            scroll: None,
            follow: true,
        }
    }

    fn snapshot(&self) -> DaemonEvent {
        DaemonEvent::Snapshot(self.document.snapshot())
    }

    fn kernel_info(&self, state: KernelState, level: KernelLevel) -> DaemonEvent {
        DaemonEvent::Kernel(KernelSessionInfo {
            id: self.kernel,
            surface: self.surface.id,
            launch: LaunchSpec {
                env: ExecEnv::Host,
                program: "pwsh".to_owned(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level,
            },
            level,
            state,
            size: TerminalSize::new(80, 24).unwrap(),
            cwd: Some(EnvPath::Host(PathBuf::from("C:\\src"))),
            fallback_run: None,
            wsl: None,
        })
    }

    /// Submits `text`: a new command cell with a queued run.
    fn submit(&mut self, text: &str) -> (CellId, RunId, Delta) {
        let (cell, run) = (CellId::new(), RunId::new());
        let delta = self
            .document
            .append_command(cell, run, self.kernel, text.to_owned(), RunOrigin::User)
            .expect("append");
        (cell, run, delta)
    }

    fn start(&mut self, run: RunId, number: u64) -> Delta {
        self.document.start_run(run, number, Timestamp(1_000), None, true, 0).expect("start")
    }

    fn grow(&mut self, run: RunId, lines: u64) -> Delta {
        let size = OutputSize {
            lines,
            bytes: lines * 10,
            longest_line_cells: 10,
            ..OutputSize::default()
        };
        self.document.grow_output(OutputSource::Run(run), size).expect("grow")
    }

    fn finish(&mut self, run: RunId, status: RunStatus) -> Delta {
        self.document.finish_run(run, status, Timestamp(2_000), None, false).expect("finish")
    }
}

fn line(text: &str) -> LogicalLine {
    LogicalLine::segment(StyledText::plain(text).unwrap(), text.len() as u32, false)
}

fn lines(source: OutputSource, first_line: u64, count: u64) -> DaemonEvent {
    DaemonEvent::Lines(OutputLines {
        source,
        first_line,
        lines: (first_line..first_line + count).map(|i| line(&format!("line {i}"))).collect(),
        size: OutputSize::default(),
    })
}

fn screen_update(run: RunId, reset: bool, alternate: bool, rows: &[(u16, &str)]) -> ScreenUpdate {
    ScreenUpdate {
        run,
        reset,
        size: TerminalSize::new(80, 24).unwrap(),
        alternate,
        cursor: Cursor { visible: false, ..Cursor::default() },
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: rows
            .iter()
            .map(|(i, text)| {
                (*i, ScreenRow { text: StyledText::plain(*text).unwrap(), wrapped: false })
            })
            .collect(),
        more: false,
    }
}

/// A model connected to `daemon`, placed, laid out in a 600 px pane, with its snapshot.
fn connected(daemon: &Daemon) -> NotebookModel {
    let mut model = NotebookModel::new();
    model.set_geometry(Geometry { cols: 80, row_height: ROW, cell_chrome: CHROME, metrics: 1 });
    model.set_viewport_height(VIEWPORT);
    model.connected(INSTANCE);
    model.place(Some(daemon.placement()));
    model.apply(daemon.snapshot());
    model
}

fn fetches(requests: &[DaemonRequest]) -> Vec<(OutputSource, u64, u32)> {
    requests
        .iter()
        .filter_map(|request| match request {
            DaemonRequest::Fetch { source, first_line, max_lines } => {
                Some((*source, *first_line, *max_lines))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_placed_surface_subscribes_to_its_document_and_shows_the_snapshot() {
    let mut daemon = Daemon::new();
    let (cell, _run, _) = daemon.submit("git status");

    let mut model = NotebookModel::new();
    assert_eq!(
        model.place(Some(daemon.placement())),
        Vec::new(),
        "nothing is asked while disconnected"
    );
    model.connected(INSTANCE);
    let requests = model.place(Some(daemon.placement()));
    assert_eq!(
        requests,
        vec![DaemonRequest::SubscribeDocument {
            document: daemon.surface.document,
            resume_after: None
        }]
    );
    // Asked once only.
    assert_eq!(model.apply(daemon.kernel_info(KernelState::Idle, KernelLevel::Full)), Vec::new());

    model.apply(daemon.snapshot());
    assert!(matches!(model.cell_view(cell), Some(CellView::Command { .. })));
    model.set_viewport_height(VIEWPORT);
    let frame = model.frame(0);
    assert_eq!(frame.cells.iter().map(|c| c.id).collect::<Vec<_>>(), vec![cell]);
    assert!(model.can_run());
    assert_eq!(model.exec_env(), ExecEnv::Host);
    assert!(model.follows_output(), "a new pane follows output (spec §8.2)");
}

#[test]
fn a_running_run_gets_its_live_screen_and_loses_it_when_it_finishes() {
    let mut daemon = Daemon::new();
    let (cell, run, _) = daemon.submit("python");
    let mut model = connected(&daemon);

    let requests = model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    assert_eq!(requests, vec![DaemonRequest::SubscribeScreen(run)]);

    model.apply(DaemonEvent::Screen(screen_update(run, true, false, &[(0, ">>> ")])));
    let live = model.screen(run).expect("a live screen");
    assert_eq!(live.screen.rows()[0].text.text(), ">>> ");
    assert_eq!(live.revision, 1);
    model.apply(DaemonEvent::Screen(screen_update(run, false, false, &[(2, "4")])));
    assert_eq!(model.screen(run).expect("a live screen").revision, 2);
    assert_eq!(model.full_screen_run(), None);

    // The cell is as high as its chrome, its one line of command text, and the three rows in
    // use, and the screen starts below its (empty) output.
    let frame = model.frame(0);
    let shown = frame.cells.iter().find(|c| c.id == cell).expect("the cell is visible");
    assert_eq!(shown.live_top, Some(CHROME + ROW));
    assert_eq!(shown.height, CHROME + ROW + 3 * ROW);

    // Finished: the screen is no longer held, and nothing is asked about it (the daemon ends
    // the subscription itself).
    let requests = model.apply(DaemonEvent::Delta(daemon.finish(run, RunStatus::Succeeded)));
    assert!(!requests.iter().any(|r| matches!(r, DaemonRequest::UnsubscribeScreen(_))));
    assert!(model.screen(run).is_none());
    let frame = model.frame(0);
    let shown = frame.cells.iter().find(|c| c.id == cell).expect("the cell is visible");
    assert_eq!(shown.live_top, None);
    assert_eq!(shown.height, CHROME + ROW);
}

#[test]
fn a_screen_change_in_parts_is_shown_once_its_last_part_arrives() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("htop");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    let mut first = screen_update(run, true, true, &[(0, "top")]);
    first.more = true;
    model.apply(DaemonEvent::Screen(first));
    assert_eq!(model.screen(run).expect("held").revision, 0, "not complete yet");
    model.apply(DaemonEvent::Screen(screen_update(run, false, true, &[(23, "bottom")])));
    assert_eq!(model.screen(run).expect("held").revision, 1);
    // The alternate screen fills the pane (spec §5.4).
    assert_eq!(model.full_screen_run(), Some(run));
}

#[test]
fn updates_before_the_reset_are_ignored_and_one_that_does_not_apply_resubscribes() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("vim");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    // Before the reset that answers the subscription, updates belong to an earlier one.
    let requests = model.apply(DaemonEvent::Screen(screen_update(run, false, false, &[(0, "x")])));
    assert_eq!(requests, Vec::new());
    assert!(model.screen(run).is_none());
    model.apply(DaemonEvent::Screen(screen_update(run, true, false, &[(0, "$")])));
    assert_eq!(model.screen(run).map(|live| live.revision), Some(1));

    // An update of another size without a reset does not apply: subscribe again.
    let mut wrong = screen_update(run, false, false, &[]);
    wrong.size = TerminalSize::new(100, 30).unwrap();
    let requests = model.apply(DaemonEvent::Screen(wrong));
    assert_eq!(
        requests,
        vec![DaemonRequest::UnsubscribeScreen(run), DaemonRequest::SubscribeScreen(run)]
    );
    assert!(model.screen(run).is_none());
    // And again the reset is waited for.
    model.apply(DaemonEvent::Screen(screen_update(run, false, false, &[(0, "x")])));
    assert!(model.screen(run).is_none());
}

#[test]
fn only_the_visible_lines_are_fetched_and_each_once() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("cargo build");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(run, 1_200)));
    let source = OutputSource::Run(run);

    // Following output, the pane shows the end: the last lines and a margin, not all 1,200.
    let asked = fetches(&model.frame(0).requests);
    assert!(!asked.is_empty());
    let total: u64 = asked.iter().map(|(_, _, n)| u64::from(*n)).sum();
    assert!(total < 200, "{asked:?}");
    for (from, first, count) in &asked {
        assert_eq!(*from, source);
        assert!(*count <= 256);
        assert!(first + u64::from(*count) <= 1_200);
    }
    assert_eq!(asked.last().map(|(_, first, n)| first + u64::from(*n)), Some(1_200));
    // In flight: the next frame asks nothing again.
    assert!(fetches(&model.frame(0).requests).is_empty());

    // The answers arrive; nothing that arrived is asked for again.
    for (_, first, count) in &asked {
        model.apply(lines(source, *first, u64::from(*count)));
    }
    let again = fetches(&model.frame(0).requests);
    for (_, first, count) in &again {
        let fetched =
            |line: u64| asked.iter().any(|(_, f, n)| (*f..f + u64::from(*n)).contains(&line));
        assert!(!(*first..first + u64::from(*count)).any(fetched), "{again:?} after {asked:?}");
    }
}

#[test]
fn large_output_shows_head_and_tail_until_expanded() {
    let mut daemon = Daemon::new();
    let (cell, run, _) = daemon.submit("cargo test");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(run, 10_000)));
    assert!(model.is_collapsed(cell), "beyond 2,000 lines (spec §3.4)");
    let source = OutputSource::Run(run);
    let asked = fetches(&model.frame(0).requests);
    let lines_asked: Vec<u64> =
        asked.iter().flat_map(|(_, first, n)| *first..first + u64::from(*n)).collect();
    assert!(lines_asked.iter().all(|line| *line < 100 || *line >= 9_900), "{asked:?}");
    assert!(asked.iter().all(|(s, _, _)| *s == source));

    model.toggle_collapsed(cell);
    assert!(!model.is_collapsed(cell), "show all");
    model.toggle_collapsed(cell);
    assert!(model.is_collapsed(cell), "back to head and tail");
}

/// Spec §3.8: find goes to a match in output no client has loaded, here in the hidden middle
/// of a collapsed output: the output is shown whole, the pane scrolls there, and the next frame
/// fetches the lines around it.
#[test]
fn revealing_a_line_not_loaded_shows_it_and_fetches_it() {
    let mut daemon = Daemon::new();
    let (first_cell, first_run, _) = daemon.submit("cargo test");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(first_run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(first_run, 10_000)));
    model.apply(DaemonEvent::Delta(daemon.finish(first_run, RunStatus::Succeeded)));
    let (second_cell, _, queued) = daemon.submit("ls");
    model.apply(DaemonEvent::Delta(queued));
    assert_eq!(model.place_of(first_cell), Some(0));
    assert_eq!(model.place_of(second_cell), Some(1));
    assert_eq!(model.place_of(CellId::new()), None);
    assert!(model.is_collapsed(first_cell));
    let source = OutputSource::Run(first_run);
    model.frame(0);

    assert!(model.reveal(first_cell, source, 5_000));
    assert!(!model.is_collapsed(first_cell), "shown whole");
    assert!(!model.follows_output());
    let asked = fetches(&model.frame(0).requests);
    let covers = |line: u64| {
        asked
            .iter()
            .any(|(s, first, n)| *s == source && (*first..first + u64::from(*n)).contains(&line))
    };
    assert!(covers(5_000), "{asked:?}");
    assert!(!covers(100) && !covers(9_999), "only around the line: {asked:?}");
    assert!(!model.reveal(CellId::new(), source, 1), "a cell the document does not hold");
}

#[test]
fn small_output_is_hidden_and_shown_by_the_toggle() {
    let mut daemon = Daemon::new();
    let (cell, run, _) = daemon.submit("ls");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(run, 3)));
    assert!(!model.is_collapsed(cell));
    assert_eq!(fetches(&model.frame(0).requests), vec![(OutputSource::Run(run), 0, 3)]);
    model.apply(lines(OutputSource::Run(run), 0, 3));
    let height = |model: &mut NotebookModel| {
        model
            .frame(0)
            .cells
            .iter()
            .find(|c| c.id == cell)
            .map(|c| (c.height, c.output_rows.clone()))
    };
    assert_eq!(height(&mut model), Some((CHROME + ROW + 3 * ROW, 0..3)));

    model.toggle_collapsed(cell);
    assert!(model.is_hidden(cell) && model.is_collapsed(cell));
    assert_eq!(height(&mut model), Some((CHROME + ROW, 0..0)), "only the header is left");
    model.toggle_collapsed(cell);
    assert!(!model.is_collapsed(cell));
    assert_eq!(height(&mut model), Some((CHROME + ROW + 3 * ROW, 0..3)));
}

#[test]
fn a_failed_fetch_is_not_repeated_until_the_stream_changes() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("ls");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(run, 5)));
    let source = OutputSource::Run(run);
    assert_eq!(fetches(&model.frame(0).requests), vec![(source, 0, 5)]);

    let failed = DaemonEvent::Failed {
        request: RequestKind::Fetch { source, first_line: 0 },
        error: "busy".into(),
    };
    model.apply(failed);
    assert!(fetches(&model.frame(0).requests).is_empty(), "not again at the same size");
    // The stream grows: asked again.
    model.apply(DaemonEvent::Delta(daemon.grow(run, 6)));
    assert_eq!(fetches(&model.frame(0).requests), vec![(source, 0, 6)]);
    // An empty answer is not asked again in a loop either.
    let empty = DaemonEvent::Lines(OutputLines {
        source,
        first_line: 0,
        lines: Vec::new(),
        size: OutputSize::default(),
    });
    model.apply(empty);
    assert!(fetches(&model.frame(0).requests).is_empty());
}

/// The daemon announced lines it could not serve yet (a flush in progress) and the run then
/// finished: the stream does not change again, so the lines are asked for again a few times,
/// each when the pane's retry delay has passed, and then left alone.
#[test]
fn an_empty_answer_is_retried_a_bounded_number_of_times() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("git status");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(run, 9)));
    model.apply(DaemonEvent::Delta(daemon.finish(run, RunStatus::Succeeded)));
    let source = OutputSource::Run(run);
    let empty = || {
        DaemonEvent::Lines(OutputLines {
            source,
            first_line: 0,
            lines: Vec::new(),
            size: OutputSize::default(),
        })
    };
    assert_eq!(fetches(&model.frame(0).requests), vec![(source, 0, 9)]);
    assert!(!model.fetch_retry_pending());
    model.apply(empty());
    assert!(fetches(&model.frame(0).requests).is_empty(), "held until the retry is due");
    for _ in 0..MAX_FETCH_RETRIES {
        assert!(model.fetch_retry_pending());
        assert!(model.retry_fetches());
        assert_eq!(fetches(&model.frame(0).requests), vec![(source, 0, 9)], "asked again");
        model.apply(empty());
    }
    assert!(!model.fetch_retry_pending(), "the retries are used up");
    assert!(!model.retry_fetches());
    assert!(fetches(&model.frame(0).requests).is_empty());

    // Lines that do come (a later look, say after a reconnect) clear the hold.
    model.apply(lines(source, 0, 9));
    assert!(!model.fetch_retry_pending());
    assert!(fetches(&model.frame(0).requests).is_empty(), "all nine are cached");
}

/// A fetch that could not even be queued is not left in flight.
#[test]
fn a_fetch_that_was_not_sent_is_asked_for_again() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("ls");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(run, 3)));
    let source = OutputSource::Run(run);
    assert_eq!(fetches(&model.frame(0).requests), vec![(source, 0, 3)]);
    assert!(fetches(&model.frame(0).requests).is_empty(), "in flight");
    model.fetch_failed(source, 0);
    assert!(model.retry_fetches());
    assert_eq!(fetches(&model.frame(0).requests), vec![(source, 0, 3)]);
}

#[test]
fn a_delta_that_does_not_apply_subscribes_again() {
    let mut daemon = Daemon::new();
    let mut model = connected(&daemon);
    let (_cell, _run, _first) = daemon.submit("one");
    // The model missed the first delta: the second is a gap. The document is kept and the
    // subscription resumes after it.
    let (_cell, _run, second) = daemon.submit("two");
    let requests = model.apply(DaemonEvent::Delta(second));
    assert_eq!(
        requests,
        vec![DaemonRequest::SubscribeDocument {
            document: daemon.surface.document,
            resume_after: Some(0)
        }]
    );
    model.apply(daemon.snapshot());
    assert_eq!(model.document().map(Document::seq), Some(2));
}

#[test]
fn reconnecting_resumes_with_the_same_daemon_and_starts_over_with_another() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("cargo run");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Screen(screen_update(run, true, false, &[(0, "Listening")])));
    let seq = model.document().map(Document::seq).expect("a document");

    // The same daemon process: resume after the last delta; the screen is asked for again.
    model.disconnected();
    assert!(model.screen(run).is_some(), "what is shown stays while disconnected");
    assert!(fetches(&model.frame(0).requests).is_empty(), "nothing is asked without a connection");
    model.connected(INSTANCE);
    let requests = model.place(Some(daemon.placement()));
    assert_eq!(
        requests,
        vec![
            DaemonRequest::SubscribeDocument {
                document: daemon.surface.document,
                resume_after: Some(seq)
            },
            DaemonRequest::SubscribeScreen(run),
        ]
    );

    // Another daemon process: its sequence numbers are another series.
    model.disconnected();
    model.connected([2; 16]);
    assert!(model.document().is_none());
    assert!(model.screen(run).is_none());
    let requests = model.place(Some(daemon.placement()));
    assert_eq!(
        requests,
        vec![DaemonRequest::SubscribeDocument {
            document: daemon.surface.document,
            resume_after: None
        }]
    );
}

#[test]
fn another_surface_starts_from_nothing() {
    let mut daemon = Daemon::new();
    daemon.submit("ls");
    let mut model = connected(&daemon);
    assert!(model.document().is_some());
    let other = Daemon::new();
    model.place(Some(other.placement()));
    assert!(model.document().is_none());
    // A snapshot of a document this pane does not show is ignored.
    model.apply(daemon.snapshot());
    assert!(model.document().is_none());
}

#[test]
fn the_kernel_shown_is_the_live_one_and_raw_kernels_take_no_runs() {
    let mut daemon = Daemon::new();
    let mut model = connected(&daemon);
    assert!(!model.can_run(), "no kernel yet");
    model.apply(daemon.kernel_info(KernelState::Idle, KernelLevel::Raw));
    assert!(!model.can_run(), "a Raw kernel is one live cell");
    model.apply(daemon.kernel_info(KernelState::Busy(RunId::new()), KernelLevel::Full));
    assert!(model.can_run(), "a busy kernel queues runs");

    // A restart: the old session ended, the new one is live.
    model.apply(daemon.kernel_info(KernelState::Ended(KernelExit::Code(0)), KernelLevel::Full));
    assert!(!model.can_run());
    daemon.kernel = KernelSessionId::new();
    model.apply(daemon.kernel_info(KernelState::Starting, KernelLevel::Full));
    assert_eq!(model.kernel().map(|k| k.id), Some(daemon.kernel));
    assert!(model.can_run());

    // Kernels of other surfaces are not this pane's.
    let other = Daemon::new();
    model.apply(other.kernel_info(KernelState::Idle, KernelLevel::Full));
    assert_eq!(model.kernel().map(|k| k.id), Some(daemon.kernel));
}

#[test]
fn kernel_startup_output_is_hidden_until_shown() {
    let mut daemon = Daemon::new();
    let startup = CellId::new();
    let output = OutputCell {
        kernel_session: daemon.kernel,
        started_at: Timestamp(5),
        output: OutputSize { lines: 3, bytes: 30, longest_line_cells: 10, ..OutputSize::default() },
        sealed: true,
    };
    daemon.document.append_notice(startup, SystemNotice::StartupOutput(output)).expect("notice");
    let background = CellId::new();
    daemon.document.append_output_cell(background, daemon.kernel, Timestamp(9)).expect("output");
    let mut model = connected(&daemon);

    assert!(model.is_hidden(startup) && model.is_collapsed(startup));
    assert!(!model.is_hidden(background));
    // Hidden output is not fetched, and its cell is only its heading.
    let frame = model.frame(0);
    assert!(fetches(&frame.requests).is_empty());
    let heading = frame.cells.iter().find(|c| c.id == startup).expect("visible");
    assert_eq!((heading.height, heading.output_rows.clone()), (CHROME, 0..0));

    model.toggle_collapsed(startup);
    assert!(!model.is_hidden(startup));
    assert_eq!(fetches(&model.frame(0).requests), vec![(OutputSource::Cell(startup), 0, 3)]);
    let kinds: Vec<&str> = [startup, background]
        .iter()
        .map(|cell| match model.cell_view(*cell) {
            Some(CellView::System { .. }) => "system",
            Some(CellView::BackgroundOutput { .. }) => "output",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["system", "output"]);
}

#[test]
fn scrolling_up_stops_following_and_the_end_follows_again() {
    let mut daemon = Daemon::new();
    for i in 0..60 {
        daemon.submit(&format!("echo {i}"));
    }
    let mut model = connected(&daemon);
    let last = model.frame(0).cells.last().map(|c| c.id);
    assert!(model.follows_output());
    model.scroll_by(-(5 * i64::try_from(ROW).unwrap()));
    assert!(!model.follows_output(), "a scroll up stops following (spec §8.2)");
    // New content does not move a pane that does not follow.
    let before = model.frame(0).cells.first().map(|c| (c.id, c.top));
    let (_cell, _run, delta) = daemon.submit("echo new");
    model.apply(DaemonEvent::Delta(delta));
    assert_eq!(model.frame(0).cells.first().map(|c| (c.id, c.top)), before);
    model.scroll_to_end();
    assert!(model.follows_output());
    assert_ne!(model.frame(0).cells.last().map(|c| c.id), last, "the new cell is at the end");
}

#[test]
fn layout_units_round_to_sixty_fourths_of_a_pixel() {
    assert_eq!(units(16.), 1_024);
    assert_eq!(units(0.5), 32);
    assert_eq!(units(-3.), 0);
    assert_eq!(units(f32::NAN), 0);
    assert!((px_of(1_024) - 16.).abs() < f32::EPSILON);
    assert!((px_of(-64) + 1.).abs() < f32::EPSILON);
}

#[test]
fn a_starting_run_is_reported_once_and_is_the_one_to_interrupt() {
    let mut daemon = Daemon::new();
    let (_, earlier, _) = daemon.submit("sleep 10");
    daemon.start(earlier, 1);
    let mut model = connected(&daemon);
    // Running in the snapshot: it did not start while the pane watched.
    assert!(model.take_started().is_empty());
    assert_eq!(model.running_run(), Some(earlier));
    assert!(model.is_running(earlier));

    let (_, queued, appended) = daemon.submit("python");
    model.apply(DaemonEvent::Delta(appended));
    assert!(model.take_started().is_empty(), "a queued run has not started");
    model.apply(DaemonEvent::Delta(daemon.finish(earlier, RunStatus::Succeeded)));
    model.apply(DaemonEvent::Delta(daemon.start(queued, 2)));
    assert_eq!(model.take_started(), vec![queued]);
    assert!(model.take_started().is_empty());
    assert_eq!(model.running_run(), Some(queued));
    assert!(!model.is_running(earlier));
}

#[test]
fn a_raw_level_kernel_takes_no_submissions_from_the_editor() {
    let daemon = Daemon::new();
    let mut model = NotebookModel::new();
    assert!(!model.takes_submissions(), "no document yet");
    model = connected(&daemon);
    assert!(model.takes_submissions());
    model.apply(daemon.kernel_info(KernelState::Idle, KernelLevel::Raw));
    assert!(!model.takes_submissions());
    model.apply(daemon.kernel_info(KernelState::Idle, KernelLevel::Full));
    assert!(model.takes_submissions());
}

/// A daemon whose notebook holds a finished command of 10,000 lines (collapsed: head and tail),
/// and a model following it, laid out.
fn long_output() -> (Daemon, NotebookModel, CellId, RunId) {
    let mut daemon = Daemon::new();
    let (cell, run, _) = daemon.submit("flood");
    daemon.start(run, 1);
    daemon.grow(run, 10_000);
    daemon.finish(run, RunStatus::Succeeded);
    let mut model = connected(&daemon);
    model.frame(VIEWPORT);
    (daemon, model, cell, run)
}

/// Ctrl+Home and Ctrl+End (spec §8.2): the start of the cell at the top of the pane with its
/// head and the "hidden lines" row, its end with its tail, then the end of the next cell, where
/// the pane follows output again.
#[test]
fn the_cell_keys_go_to_the_start_and_the_end_of_a_long_cell_and_on() {
    let (mut daemon, mut model, flood, _) = long_output();
    let (short, _, queued) = daemon.submit("ls");
    model.apply(DaemonEvent::Delta(queued));
    model.frame(VIEWPORT);
    assert!(model.is_collapsed(flood));

    model.go_to_cell_start();
    assert!(!model.follows_output());
    let frame = model.frame(VIEWPORT);
    let first = &frame.cells[0];
    assert_eq!((first.id, first.top), (flood, 0), "the cell starts at the top of the pane");
    // The head and the row of the hidden lines are drawn (one viewport of overdraw below).
    assert!(first.output_rows.contains(&0) && first.output_rows.contains(&50));
    assert_eq!(model.output_rows(flood, 50..51), vec![OutputRow::Hidden { lines: 9_900 }]);
    // Again at its start: the cell before it, which is none; it stays.
    model.go_to_cell_start();
    assert_eq!(model.frame(VIEWPORT).cells[0].top, 0);

    model.go_to_cell_end();
    let frame = model.frame(0);
    let shown = frame.cells.iter().find(|c| c.id == flood).expect("the cell is in view");
    let bottom = i64::try_from(VIEWPORT).unwrap();
    let end = shown.top + i64::try_from(shown.height).unwrap();
    assert_eq!(end, bottom, "its end at the bottom of the pane");
    assert!(!model.follows_output(), "a cell follows it");
    // Again: the end of the next cell, which is the end of the notebook.
    model.go_to_cell_end();
    assert!(model.follows_output(), "at the end the pane follows output again");
    assert_eq!(model.frame(0).cells.last().map(|c| c.id), Some(short));

    model.go_to_notebook_start();
    assert!(!model.follows_output());
    assert_eq!(model.frame(0).cells[0].top, 0);
    model.scroll_to_end();
    assert!(model.follows_output());
}

/// Spec §3.8, Scenario H: a find in a pane that follows output starts at the end of the last
/// output, backward; in a pane scrolled elsewhere, at the line at its top, forward.
#[test]
fn a_find_starts_where_the_user_is() {
    let (daemon, mut model, flood, run) = long_output();
    let source = OutputSource::Run(run);
    let surface = SearchScope::Surface(daemon.surface.id);
    let (origin, direction) = model.find_origin(surface).expect("an origin");
    assert_eq!((origin.cell, origin.at.source, origin.at.line), (flood, source, 10_000));
    assert_eq!((origin.lines, direction), (10_000, Direction::Backward));
    assert_eq!(model.find_origin(SearchScope::Cell(flood)), Some((origin, direction)));

    model.go_to_notebook_start();
    let (origin, direction) = model.find_origin(surface).expect("an origin");
    assert_eq!((origin.cell, origin.at.line, direction), (flood, 0, Direction::Forward));

    // Scrolled to a line in the middle (find's own move: two rows of context above it).
    assert!(model.reveal(flood, source, 5_000));
    model.frame(VIEWPORT);
    let (origin, direction) = model.find_origin(surface).expect("an origin");
    assert_eq!(origin.at.line + REVEAL_CONTEXT_ROWS, 5_000);
    assert_eq!(direction, Direction::Forward);
}

/// Serves every fetch the frames ask for, with lines of `text`, until a frame asks for none.
fn serve_frames(model: &mut NotebookModel, total: u64, text: impl Fn(u64) -> String) {
    for _ in 0..100 {
        let asked = fetches(&model.frame(VIEWPORT).requests);
        if asked.is_empty() {
            return;
        }
        for (source, first_line, count) in asked {
            let end = (first_line + u64::from(count)).min(total);
            let lines = (first_line..end).map(|i| line(&text(i))).collect();
            let size = OutputSize::default();
            model.apply(DaemonEvent::Lines(OutputLines { source, first_line, lines, size }));
        }
    }
    panic!("the frames never stopped asking");
}

/// Spec §3.8: the line a find goes to stays in the pane while the lines around it arrive and
/// are counted into rows at the pane's width (three rows each here), and a scroll of the
/// user's ends that.
#[test]
fn a_revealed_line_stays_in_view_while_the_rows_above_it_are_counted() {
    let (_daemon, mut model, flood, run) = long_output();
    let source = OutputSource::Run(run);
    let text = |i: u64| format!("{i:05} {}", "x".repeat(200));
    serve_frames(&mut model, 10_000, text);
    assert!(model.reveal(flood, source, 9_900));
    serve_frames(&mut model, 10_000, text);
    assert!(model.line_in_view(flood, source, 9_900), "the line find went to is in the pane");
    assert!(!model.line_in_view(flood, source, 9_899), "two rows of context: the line before");

    model.scroll_by(-(50 * i64::try_from(ROW).unwrap()));
    serve_frames(&mut model, 10_000, text);
    assert!(!model.line_in_view(flood, source, 9_900), "scrolled away, the pane stays there");
}

/// Spec §3.8: a line find went to that the cell no longer shows (retention removed it) is let
/// go, and a line of a run the cell does not show is gone to once and not kept: the pane is not
/// pinned to the start of the cell's output.
#[test]
fn a_revealed_line_that_is_gone_is_let_go() {
    let (mut daemon, mut model, flood, run) = long_output();
    let source = OutputSource::Run(run);
    let text = |i: u64| format!("{i:05} {}", "x".repeat(200));
    assert!(model.reveal(flood, source, 9_900));
    serve_frames(&mut model, 10_000, text);
    assert!(model.keeps_revealed());

    let removed = daemon.document.remove_output(source, 9_950).expect("retention");
    model.apply(DaemonEvent::Delta(removed));
    model.frame(VIEWPORT);
    assert!(!model.keeps_revealed(), "the line is gone");

    assert!(model.reveal(flood, OutputSource::Run(RunId::new()), 5));
    assert!(!model.keeps_revealed(), "a run the cell does not show");
}

// ---- the current cell, earlier runs, Markdown (spec §3.6, §3.7) -------------------------------

/// Spec §3.6: an earlier run of a cell is shown in its place with its own output, fetched
/// like any other; a run that starts in the cell shows the latest again.
#[test]
fn an_earlier_run_is_shown_in_its_cell_until_a_run_starts() {
    let mut daemon = Daemon::new();
    let mut model = connected(&daemon);
    let (cell, first, appended) = daemon.submit("cargo test");
    model.apply(DaemonEvent::Delta(appended));
    for delta in [
        daemon.start(first, 1),
        daemon.grow(first, 3),
        daemon.finish(first, RunStatus::Failed(101)),
    ] {
        model.apply(DaemonEvent::Delta(delta));
    }
    let second = RunId::new();
    let revision = daemon.document.cell(cell).unwrap().revision;
    let kernel = daemon.kernel;
    let queued = daemon.document.run_cell(cell, revision, second, kernel, RunOrigin::User).unwrap();
    model.apply(DaemonEvent::Delta(queued));
    for delta in [
        daemon.start(second, 2),
        daemon.grow(second, 1),
        daemon.finish(second, RunStatus::Succeeded),
    ] {
        model.apply(DaemonEvent::Delta(delta));
    }
    model.take_started();
    assert_eq!(model.shown_run(cell), Some(second));
    assert!(!model.shows_earlier_run(cell));

    model.show_run(cell, Some(first));
    assert_eq!(model.shown_run(cell), Some(first));
    assert!(model.shows_earlier_run(cell));
    assert_eq!(model.output_of(cell).map(|(source, _)| source), Some(OutputSource::Run(first)));
    let Some(CellView::Command { run: Some(run), .. }) = model.cell_view(cell) else {
        panic!("a command cell")
    };
    assert_eq!(run.id, first);
    let frame = model.frame(0);
    assert!(
        fetches(&frame.requests).iter().any(|(source, _, _)| *source == OutputSource::Run(first))
    );

    // The latest run is the latest: showing it is showing nothing earlier.
    model.show_run(cell, Some(second));
    assert!(!model.shows_earlier_run(cell));
    model.show_run(cell, Some(first));
    // A run that starts in the cell shows it.
    let third = RunId::new();
    let revision = daemon.document.cell(cell).unwrap().revision;
    let queued = daemon.document.run_cell(cell, revision, third, kernel, RunOrigin::User).unwrap();
    model.apply(DaemonEvent::Delta(queued));
    model.apply(DaemonEvent::Delta(daemon.start(third, 3)));
    assert_eq!(model.shown_run(cell), Some(third));
    assert!(!model.shows_earlier_run(cell));
}

/// Spec §3.6 "Insert anywhere", "moved": where a cell goes, from its neighbours.
#[test]
fn cells_know_their_neighbours_and_where_they_move() {
    let mut daemon = Daemon::new();
    let mut model = connected(&daemon);
    let ids: Vec<CellId> = (0..3).map(|_| CellId::new()).collect();
    let mut after = None;
    for id in &ids {
        let delta = daemon
            .document
            .insert_cell(*id, after, console_domain::document::NewCell::Markdown("n".into()))
            .unwrap();
        model.apply(DaemonEvent::Delta(delta));
        after = Some(*id);
    }
    model.frame(0);
    assert_eq!(model.last_cell(), Some(ids[2]));
    assert_eq!(model.cell_before(ids[1]), Some(ids[0]));
    assert_eq!(model.cell_before(ids[0]), None);
    assert_eq!(model.cell_after(ids[1]), Some(ids[2]));
    assert_eq!(model.cell_after(ids[2]), None);
    assert_eq!(model.cell_following(None), Some(ids[0]));
    assert_eq!(model.cell_following(Some(ids[0])), Some(ids[1]));
    // Up: after the cell two places up, or to the start; down: after the next one.
    assert_eq!(model.move_target(ids[2], true), Some(Some(ids[0])));
    assert_eq!(model.move_target(ids[1], true), Some(None));
    assert_eq!(model.move_target(ids[0], true), None);
    assert_eq!(model.move_target(ids[0], false), Some(Some(ids[1])));
    assert_eq!(model.move_target(ids[2], false), None);
}

/// Spec §3.7: a Markdown cell is rendered at the pane's width, and rows its rendering takes
/// beyond its source lines are counted in its height, as are rows the pane draws itself.
#[test]
fn markdown_is_rendered_and_its_rows_are_counted() {
    let mut daemon = Daemon::new();
    let mut model = connected(&daemon);
    let note = CellId::new();
    let long = "word ".repeat(40);
    let delta = daemon
        .document
        .insert_cell(note, None, console_domain::document::NewCell::Markdown(long.clone()))
        .unwrap();
    model.apply(DaemonEvent::Delta(delta));
    model.frame(0);
    let rendered = model.markdown(note).expect("rendered by the frame");
    // 200 columns of words at 80 columns: three rows, two more than the one source line.
    assert_eq!(rendered.rows.len(), 3);
    let height = |model: &NotebookModel| model.view.index().height_of(note).map(|(h, _)| h);
    assert_eq!(height(&model), Some(CHROME + 3 * ROW));
    // The pane's own rows (an editor) take the place of the rendering's.
    model.set_pane_rows(note, 5);
    model.frame(0);
    assert_eq!(height(&model), Some(CHROME + 6 * ROW));
    model.set_pane_rows(note, 0);
    model.frame(0);
    assert_eq!(height(&model), Some(CHROME + 3 * ROW));
    // A narrower pane renders it again.
    model.set_geometry(Geometry { cols: 40, row_height: ROW, cell_chrome: CHROME, metrics: 1 });
    model.frame(0);
    assert_eq!(model.markdown(note).map(|r| r.rows.len()), Some(5));
    assert_eq!(height(&model), Some(CHROME + 5 * ROW));
}

// ---- typed output items and recognized output (spec §9.1–§9.5) ---------------------------------

const TABLE_PAYLOAD: &str = r#"{"columns":[{"name":"name","type":"string"},{"name":"duration_ms","type":"number"}],"rows":[["parse",12.4],["render",8.1]]}"#;
const TABLE_TEXT: &str = "name\tduration_ms\nparse\t12.4\nrender\t8.1";

/// A table item of `run`, attached on the daemon's side.
fn attach_table(daemon: &mut Daemon, run: RunId) -> (OutputItem, Vec<Delta>) {
    let item = OutputItem {
        id: ItemId::new(),
        target: OutputSource::Run(run),
        kind: "console.table".into(),
        schema_version: 1,
        fallback_preview: TABLE_TEXT.into(),
        fallback_bytes: TABLE_TEXT.len() as u64,
        state: console_domain::item::ItemState::Ok,
        payload_bytes: TABLE_PAYLOAD.len() as u64,
        assets: Vec::new(),
        provenance: console_domain::item::Provenance {
            kernel_session: daemon.kernel,
            run: Some(run),
            producer_pid: None,
        },
        created_at: Timestamp(1_500),
    };
    let deltas = daemon.document.add_item(item.clone()).expect("attach");
    (item, deltas)
}

/// Runs the rich output's background work as the pane does.
fn rich_work(model: &mut NotebookModel) {
    loop {
        let jobs = model.rich_mut().take_jobs();
        if jobs.is_empty() {
            return;
        }
        for work in jobs {
            model.rich_mut().job_done(work.job.run());
        }
    }
}

/// Spec §9.1: a run's typed output items are laid out below its output, in its height (so
/// scrolling and find place everything after them), and their contents are fetched once they
/// are in view; a table item then takes its title, its column names, and its rows.
#[test]
fn items_take_rows_below_the_output_and_are_fetched_in_view() {
    let mut daemon = Daemon::new();
    let (cell, run, _) = daemon.submit("console show results.csv");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    let (item, deltas) = attach_table(&mut daemon, run);
    for delta in deltas {
        model.apply(DaemonEvent::Delta(delta));
    }
    model.apply(DaemonEvent::Delta(daemon.finish(run, RunStatus::Succeeded)));
    assert!(model.has_item(item.id));

    let frame = model.frame(0);
    assert!(frame.requests.contains(&DaemonRequest::FetchItem(item.id)));
    let shown = frame.cells.iter().find(|c| c.id == cell).expect("the cell is visible");
    // Before its content: its title and the preview's three lines.
    assert_eq!(shown.height, CHROME + ROW + 4 * ROW);
    assert_eq!(shown.items_top, Some(CHROME + ROW));
    assert_eq!(shown.item_rows, 0..4);
    assert_eq!(model.blocks(cell), vec![(Block::Item { item: item.id }, 4)]);
    assert!(!model.frame(0).requests.contains(&DaemonRequest::FetchItem(item.id)), "once");
    // Review: the link had no room for the fetch: it is asked again after the retry delay,
    // not shown as failed.
    assert!(!model.fetch_retry_pending());
    model.apply(DaemonEvent::NoRoom(Box::new(DaemonRequest::FetchItem(item.id))));
    assert!(model.fetch_retry_pending());
    assert!(model.retry_fetches());
    assert!(model.frame(0).requests.contains(&DaemonRequest::FetchItem(item.id)), "again");

    let content = ItemContent {
        item: item.id,
        payload: TABLE_PAYLOAD.into(),
        fallback_text: TABLE_TEXT.into(),
    };
    model.apply(DaemonEvent::ItemContent(content));
    rich_work(&mut model);
    let frame = model.frame(0);
    let shown = frame.cells.iter().find(|c| c.id == cell).expect("the cell is visible");
    assert_eq!(shown.height, CHROME + ROW + (1 + 1 + 2) * ROW);

    // Collapsed, the cell hides its items with its output.
    model.toggle_collapsed(cell);
    let frame = model.frame(0);
    let shown = frame.cells.iter().find(|c| c.id == cell).expect("the cell is visible");
    assert_eq!((shown.height, shown.items_top), (CHROME + ROW, None));
}

/// Spec §9.3: a finished run's whole output that is CSV offers a table view; switched on, the
/// view replaces the output's rows; find going to a line of the output shows it again. A run
/// still running offers nothing.
#[test]
fn a_finished_csv_output_offers_its_table_view() {
    let mut daemon = Daemon::new();
    let (cell, run, _) = daemon.submit("Get-Content results.csv");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    model.apply(DaemonEvent::Delta(daemon.grow(run, 3)));
    model.frame(0);
    assert_eq!(model.next_recognition(), None, "a run in progress is not looked at");
    model.apply(DaemonEvent::Delta(daemon.finish(run, RunStatus::Succeeded)));
    model.frame(0);
    assert_eq!(model.next_recognition(), None, "it waits for the lines the pane is fetching");
    model.apply(csv_lines(run, &["name,duration_ms", "parse,12.4", "render,8.1"]));
    let text = "name,duration_ms\nparse,12.4\nrender,8.1".to_owned();
    assert_eq!(
        model.next_recognition(),
        Some(RecognitionStep::FromCache { run, text: text.clone() }),
        "the whole output is in the pane: no fetch"
    );
    assert_eq!(model.next_recognition(), None, "one at a time");
    model.rich_mut().recognize_output(run, text);
    rich_work(&mut model);
    let frame = model.frame(0);
    let shown = frame.cells.iter().find(|c| c.id == cell).expect("the cell is visible");
    assert_eq!(shown.height, CHROME + ROW + 3 * ROW + ROW, "the output, then the switch");
    assert!(!model.shows_rendered_view(cell), "the plain output is the default");

    model.toggle_rendered_view(cell);
    assert!(model.shows_rendered_view(cell));
    let frame = model.frame(0);
    let shown = frame.cells.iter().find(|c| c.id == cell).expect("the cell is visible");
    assert_eq!(shown.height, CHROME + ROW + ROW + (1 + 2) * ROW, "switch and table, no output");
    assert_eq!(shown.output_rows, 0..0);

    assert!(model.reveal(cell, OutputSource::Run(run), 1));
    assert!(!model.shows_rendered_view(cell), "find shows the output again");
}

/// `lines` as the first lines of `run`'s output, as a fetch returns them.
fn csv_lines(run: RunId, texts: &[&str]) -> DaemonEvent {
    DaemonEvent::Lines(OutputLines {
        source: OutputSource::Run(run),
        first_line: 0,
        lines: texts.iter().map(|text| line(text)).collect(),
        size: OutputSize::default(),
    })
}

/// Spec §9.3, §10.3: output the pane has not loaded whole is fetched whole, outside the line
/// cache, only when its first line could begin one of the formats; plain output is not.
#[test]
fn unloaded_output_is_fetched_only_when_its_first_line_is_promising() {
    for (first, fetched) in [("a,b", true), ("0 hay", false)] {
        let mut daemon = Daemon::new();
        let (_, run, _) = daemon.submit("cat big.log");
        let mut model = connected(&daemon);
        model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
        model.apply(DaemonEvent::Delta(daemon.grow(run, 3_000)));
        model.apply(DaemonEvent::Delta(daemon.finish(run, RunStatus::Succeeded)));
        // Collapsed (spec §3.4): the pane fetches its head and its tail only.
        for _ in 0..4 {
            let requests = model.frame(0).requests;
            for (source, first_line, max_lines) in fetches(&requests) {
                let texts: Vec<String> = (first_line..first_line + u64::from(max_lines))
                    .map(|n| if n == 0 { first.to_owned() } else { "1,2".to_owned() })
                    .collect();
                model.apply(DaemonEvent::Lines(OutputLines {
                    source,
                    first_line,
                    lines: texts.iter().map(|text| line(text)).collect(),
                    size: OutputSize::default(),
                }));
            }
        }
        // The pane shows the end of the output: its first line is asked for first.
        let step = model.next_recognition();
        assert_eq!(
            step,
            Some(RecognitionStep::FirstLine { run, source: OutputSource::Run(run), line: 0 })
        );
        assert_eq!(model.next_recognition(), None, "one at a time");
        model.apply(csv_lines(run, &[first]));
        model.rich_mut().recognize_later(run);
        let step = model.next_recognition();
        if fetched {
            let Some(RecognitionStep::Fetch { run: asked, source, size }) = step else {
                panic!("a fetch: {step:?}")
            };
            assert_eq!((asked, source, size.lines), (run, OutputSource::Run(run), 3_000));
        } else {
            assert_eq!(step, None, "plain output");
            assert_eq!(model.rich().recognized(run), None);
            assert_eq!(model.next_recognition(), None, "and never looked at again");
        }
    }
}
