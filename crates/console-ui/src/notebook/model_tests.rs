//! The notebook model against a scripted daemon: a real `Document` on the daemon's side, whose
//! operations produce the snapshots and deltas the model receives (spec §7.4).

use std::path::PathBuf;

use console_domain::document::{Delta, Document, SystemNotice};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId};
use console_domain::kernel::{
    KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSize, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::screen::{Cursor, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;

use super::*;
use crate::daemon::{DaemonEvent, DaemonRequest, OutputLines, Placement, RequestKind};

const INSTANCE: [u8; 16] = [1; 16];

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

    fn placement(&self) -> DaemonEvent {
        DaemonEvent::Placement(Some(Placement {
            view: console_domain::ids::ViewId::new(),
            pane: console_domain::ids::PaneId::new(),
            surface: self.surface.clone(),
        }))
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
        self.document.start_run(run, number, Timestamp(1_000), None, true).expect("start")
    }

    fn grow(&mut self, run: RunId, lines: u64) -> Delta {
        let size = OutputSize { lines, bytes: lines * 10, longest_line_cells: 10, first_line: 0 };
        self.document.grow_output(OutputSource::Run(run), size).expect("grow")
    }

    fn finish(&mut self, run: RunId, status: RunStatus) -> Delta {
        self.document.finish_run(run, status, Timestamp(2_000), None, false).expect("finish")
    }
}

fn line(text: &str) -> LogicalLine {
    LogicalLine {
        text: StyledText::plain(text).unwrap(),
        cells: text.len() as u32,
        continues: false,
    }
}

fn lines(source: OutputSource, first_line: u64, count: u64) -> DaemonEvent {
    let size =
        OutputSize { lines: first_line + count, bytes: 0, longest_line_cells: 0, first_line: 0 };
    DaemonEvent::Lines(OutputLines {
        source,
        first_line,
        lines: (first_line..first_line + count).map(|i| line(&format!("line {i}"))).collect(),
        size,
    })
}

fn screen_update(run: RunId, reset: bool, alternate: bool, rows: &[(u16, &str)]) -> ScreenUpdate {
    ScreenUpdate {
        run,
        reset,
        size: TerminalSize::new(80, 24).unwrap(),
        alternate,
        cursor: Cursor { visible: true, ..Cursor::default() },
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

/// A model connected to `daemon`, placed, and with its snapshot installed.
fn connected(daemon: &Daemon) -> NotebookModel {
    let mut model = NotebookModel::new();
    model.connected(INSTANCE);
    model.apply(daemon.placement());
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
    assert_eq!(model.apply(daemon.placement()), Vec::new(), "nothing is asked while disconnected");
    model.connected(INSTANCE);
    let requests = model.apply(daemon.placement());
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
    let cells: Vec<CellId> = model
        .cells()
        .map(|view| match view {
            CellView::Command { cell, .. } => cell.id,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(cells, vec![cell]);
    assert!(model.can_run());
    assert_eq!(model.exec_env(), ExecEnv::Host);
}

#[test]
fn a_running_run_gets_its_live_screen_and_loses_it_when_it_finishes() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("python");
    let mut model = connected(&daemon);

    let requests = model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    assert_eq!(requests, vec![DaemonRequest::SubscribeScreen(run)]);

    // Updates before the reset do not apply; the reset builds the screen.
    model.apply(DaemonEvent::Screen(screen_update(run, true, false, &[(0, ">>> ")])));
    let live = model.screen(run).expect("a live screen");
    assert_eq!(live.screen.rows()[0].text.text(), ">>> ");
    assert_eq!(live.revision, 1);
    model.apply(DaemonEvent::Screen(screen_update(run, false, false, &[(1, "4")])));
    assert_eq!(model.screen(run).expect("a live screen").revision, 2);
    assert_eq!(model.full_screen_run(), None);

    // The cell shows the screen while the run runs.
    let live_shown =
        model.cells().any(|view| matches!(view, CellView::Command { live: Some(_), .. }));
    assert!(live_shown);

    // Finished: the screen is no longer shown, and nothing is asked about it (the daemon ends
    // the subscription itself).
    let requests = model.apply(DaemonEvent::Delta(daemon.finish(run, RunStatus::Succeeded)));
    assert!(!requests.iter().any(|r| matches!(r, DaemonRequest::UnsubscribeScreen(_))));
    assert!(model.screen(run).is_none());
    model.apply(DaemonEvent::ScreenEnded(run));
    assert!(model.screen(run).is_none());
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
fn an_update_that_does_not_apply_resubscribes_the_screen() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("vim");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    // An update for a screen that is not held, without a reset.
    let requests = model.apply(DaemonEvent::Screen(screen_update(run, false, false, &[])));
    assert_eq!(
        requests,
        vec![DaemonRequest::UnsubscribeScreen(run), DaemonRequest::SubscribeScreen(run)]
    );
}

#[test]
fn output_lines_are_fetched_in_pieces_one_at_a_time() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("cargo build");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    let source = OutputSource::Run(run);

    let requests = model.apply(DaemonEvent::Delta(daemon.grow(run, 1_200)));
    assert_eq!(fetches(&requests), vec![(source, 0, FETCH_LINES)]);
    // One fetch in flight per stream: growing again asks nothing new.
    assert!(fetches(&model.apply(DaemonEvent::Delta(daemon.grow(run, 1_300)))).is_empty());

    // The answer may be shorter than asked; the next piece starts after it.
    let requests = model.apply(lines(source, 0, 300));
    assert_eq!(fetches(&requests), vec![(source, 300, FETCH_LINES)]);
    assert_eq!(model.lines(source, 0..1_000).count(), 300);
    assert_eq!(model.line_revision(source), 1);

    let requests = model.apply(lines(source, 300, 500));
    assert_eq!(fetches(&requests), vec![(source, 800, FETCH_LINES)]);
    let requests = model.apply(lines(source, 800, 500));
    assert!(fetches(&requests).is_empty(), "all 1,300 lines are here");
    assert_eq!(model.lines(source, 0..1_300).count(), 1_300);
}

#[test]
fn large_output_is_collapsed_and_only_its_head_and_tail_are_fetched() {
    let mut daemon = Daemon::new();
    let (cell, run, _) = daemon.submit("cargo test");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    let source = OutputSource::Run(run);

    let requests = model.apply(DaemonEvent::Delta(daemon.grow(run, 10_000)));
    assert!(model.is_collapsed(cell));
    assert_eq!(fetches(&requests), vec![(source, 0, 10)]);
    let requests = model.apply(lines(source, 0, 10));
    assert_eq!(fetches(&requests), vec![(source, 9_990, 10)]);
    assert!(fetches(&model.apply(lines(source, 9_990, 10))).is_empty());

    let view = model
        .cells()
        .find_map(|view| match view {
            CellView::Command { output, .. } => output,
            _ => None,
        })
        .expect("an output");
    assert_eq!(view.shown, vec![0..10, 9_990..10_000]);
    assert_eq!(view.preview.as_ref().map(CollapsedPreview::hidden_lines), Some(9_980));

    // Expanding shows the last lines and fetches them.
    let requests = model.toggle_collapsed(cell);
    assert!(!model.is_collapsed(cell));
    assert_eq!(fetches(&requests), vec![(source, 10_000 - EXPANDED_LINES, FETCH_LINES)]);
}

#[test]
fn a_failed_fetch_is_not_repeated_until_the_stream_changes() {
    let mut daemon = Daemon::new();
    let (_cell, run, _) = daemon.submit("ls");
    let mut model = connected(&daemon);
    model.apply(DaemonEvent::Delta(daemon.start(run, 1)));
    let source = OutputSource::Run(run);
    assert_eq!(fetches(&model.apply(DaemonEvent::Delta(daemon.grow(run, 5)))).len(), 1);

    let failed = DaemonEvent::Failed { request: RequestKind::Fetch(source), error: "busy".into() };
    assert!(fetches(&model.apply(failed)).is_empty());
    // An unrelated event asks nothing again.
    assert!(
        fetches(&model.apply(daemon.kernel_info(KernelState::Idle, KernelLevel::Full))).is_empty()
    );
    // A stream that answers with no line is not asked in a loop either.
    let requests = model.apply(DaemonEvent::Delta(daemon.grow(run, 6)));
    assert_eq!(fetches(&requests), vec![(source, 0, 6)]);
    let empty = DaemonEvent::Lines(OutputLines {
        source,
        first_line: 0,
        lines: Vec::new(),
        size: OutputSize::default(),
    });
    assert!(fetches(&model.apply(empty)).is_empty());
    // The stream grows: asked again.
    assert_eq!(
        fetches(&model.apply(DaemonEvent::Delta(daemon.grow(run, 7)))),
        vec![(source, 0, 7)]
    );
}

#[test]
fn a_delta_that_does_not_apply_subscribes_again_for_a_snapshot() {
    let mut daemon = Daemon::new();
    let mut model = connected(&daemon);
    let (_cell, _run, _first) = daemon.submit("one");
    // The model missed the first delta: the second is out of sequence.
    let (_cell, _run, second) = daemon.submit("two");
    let requests = model.apply(DaemonEvent::Delta(second));
    assert!(model.document().is_none());
    assert_eq!(
        requests,
        vec![DaemonRequest::SubscribeDocument {
            document: daemon.surface.document,
            resume_after: None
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
    model.connected(INSTANCE);
    let requests = model.apply(daemon.placement());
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
    let requests = model.apply(daemon.placement());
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
    model.apply(other.placement());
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
    model.apply(daemon.kernel_info(
        KernelState::Ended(console_domain::kernel::KernelExit::Code(0)),
        KernelLevel::Full,
    ));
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
fn startup_output_starts_collapsed_and_background_output_does_not() {
    let mut daemon = Daemon::new();
    let startup = CellId::new();
    let output = console_domain::document::OutputCell {
        kernel_session: daemon.kernel,
        started_at: Timestamp(5),
        output: OutputSize { lines: 3, bytes: 30, longest_line_cells: 10, first_line: 0 },
        sealed: true,
    };
    daemon.document.append_notice(startup, SystemNotice::StartupOutput(output)).expect("notice");
    let background = CellId::new();
    daemon.document.append_output_cell(background, daemon.kernel, Timestamp(9)).expect("output");
    let mut model = NotebookModel::new();
    model.connected(INSTANCE);
    model.apply(daemon.placement());
    let requests = model.apply(daemon.snapshot());

    assert!(model.is_collapsed(startup));
    assert!(!model.is_collapsed(background));
    // Collapsed output that fits its previews shows nothing, so nothing is fetched for it.
    assert!(fetches(&requests).is_empty());
    let requests = model.toggle_collapsed(startup);
    assert_eq!(fetches(&requests), vec![(OutputSource::Cell(startup), 0, 3)]);
    let kinds: Vec<&str> = model
        .cells()
        .map(|view| match view {
            CellView::System { .. } => "system",
            CellView::BackgroundOutput { .. } => "output",
            CellView::Command { .. } => "command",
            CellView::Markdown { .. } => "markdown",
        })
        .collect();
    assert_eq!(kinds, ["system", "output"]);
}
