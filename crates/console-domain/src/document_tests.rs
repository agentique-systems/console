//! Tests for documents: cell operations, runs and their order of execution, immutability of
//! finished runs, and replicas built from snapshots and deltas (spec §2.3, §3.6, §4.5, §7.4).

use std::collections::BTreeMap;
use std::path::PathBuf;

use proptest::prelude::*;

use super::*;
use crate::run::RunOrigin;

fn doc() -> Document {
    Document::new(DocumentId::new(), SurfaceId::new())
}

fn cwd() -> Option<EnvPath> {
    Some(EnvPath::Host(PathBuf::from("C:\\src")))
}

fn command(d: &Document, id: CellId) -> CommandCell {
    match &d.cell(id).unwrap().kind {
        CellKind::Command(c) => c.clone(),
        other => panic!("not a command cell: {other:?}"),
    }
}

/// Appends a command and starts its run as execution `n`.
fn started(d: &mut Document, kernel: KernelSessionId, n: u64) -> (CellId, RunId) {
    let (cell, run) = (CellId::new(), RunId::new());
    d.append_command(cell, run, kernel, format!("echo {n}"), RunOrigin::User).unwrap();
    d.start_run(run, n, Timestamp(10 * n), cwd(), true, 0).unwrap();
    (cell, run)
}

#[test]
fn every_operation_is_one_delta_with_the_next_sequence_number() {
    let mut d = doc();
    let a = CellId::new();
    let first = d.insert_cell(a, None, NewCell::Markdown("# Deploy".into())).unwrap();
    assert_eq!(first.seq, 1);
    let second = d.edit_cell(a, 1, "# Deploy staging".into()).unwrap();
    assert_eq!(second.seq, 2);
    assert_eq!(d.seq(), 2);
    assert_eq!(d.cell(a).unwrap().revision, 2);
}

#[test]
fn a_command_is_editable_until_its_first_run_then_edits_make_a_draft() {
    // Spec §2.3, §3.6 "Edit and run": every run keeps the exact text it ran.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let cell = CellId::new();
    d.insert_cell(cell, None, NewCell::Command("cargo test".into())).unwrap();
    d.edit_cell(cell, 1, "cargo test --all".into()).unwrap();
    assert_eq!(command(&d, cell).text, "cargo test --all");
    assert_eq!(command(&d, cell).draft, None);

    let first = RunId::new();
    d.run_cell(cell, 2, first, kernel, RunOrigin::User).unwrap();
    d.edit_cell(cell, 3, "cargo test parser".into()).unwrap();
    let c = command(&d, cell);
    assert_eq!(
        (c.text.as_str(), c.draft.as_deref()),
        ("cargo test --all", Some("cargo test parser"))
    );

    let second = RunId::new();
    d.run_cell(cell, 4, second, kernel, RunOrigin::User).unwrap();
    let c = command(&d, cell);
    assert_eq!(c.text, "cargo test parser");
    assert_eq!(c.draft, None);
    assert_eq!(c.runs, vec![first, second]);
    assert_eq!(d.run(first).unwrap().submitted_text, "cargo test --all");
    assert_eq!(d.run(second).unwrap().submitted_text, "cargo test parser");

    // Editing back to the current text drops the draft.
    d.edit_cell(cell, 5, "other".into()).unwrap();
    d.edit_cell(cell, 6, "cargo test parser".into()).unwrap();
    assert_eq!(command(&d, cell).draft, None);
}

#[test]
fn a_stale_revision_is_rejected_and_changes_nothing() {
    // Spec §7.3: edits carry a revision; a stale one is rejected.
    let mut d = doc();
    let cell = CellId::new();
    d.insert_cell(cell, None, NewCell::Command("ls".into())).unwrap();
    d.edit_cell(cell, 1, "ls -la".into()).unwrap();
    let before = d.clone();
    assert_eq!(
        d.edit_cell(cell, 1, "dir".into()),
        Err(DocumentError::StaleRevision { expected: 1, actual: 2 })
    );
    assert_eq!(
        d.delete_cell(cell, 1),
        Err(DocumentError::StaleRevision { expected: 1, actual: 2 })
    );
    assert_eq!(
        d.run_cell(cell, 7, RunId::new(), KernelSessionId::new(), RunOrigin::User),
        Err(DocumentError::StaleRevision { expected: 7, actual: 2 })
    );
    assert_eq!(d, before);
}

#[test]
fn cells_insert_and_move_anywhere_without_touching_runs() {
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (ran, run) = started(&mut d, kernel, 1);
    let (a, b) = (CellId::new(), CellId::new());
    d.insert_cell(a, None, NewCell::Markdown("intro".into())).unwrap();
    d.insert_cell(b, Some(a), NewCell::Command("pwd".into())).unwrap();
    let order: Vec<_> = d.cells().iter().map(|c| c.id).collect();
    assert_eq!(order, vec![a, b, ran]);
    let run_before = d.run(run).unwrap().clone();
    let revision = d.cell(ran).unwrap().revision;
    d.move_cell(ran, None).unwrap();
    d.move_cell(a, Some(b)).unwrap();
    let order: Vec<_> = d.cells().iter().map(|c| c.id).collect();
    assert_eq!(order, vec![ran, b, a]);
    assert_eq!(d.run(run), Some(&run_before), "moving never changes a run (spec §3.6)");
    assert_eq!(d.cell(ran).unwrap().revision, revision);
    assert!(d.move_cell(a, Some(a)).is_err());
    let stranger = CellId::new();
    assert_eq!(d.move_cell(a, Some(stranger)), Err(DocumentError::CellNotFound(stranger)));
}

/// A long document finds each cell through its index after cells are inserted, moved and
/// deleted anywhere, and its runs' checks (one running run, numbers in order, a cell's list of
/// runs) hold without a pass over them (spec §3.6, §19.2 Spike S).
#[test]
fn a_long_document_keeps_its_index_through_every_kind_of_change() {
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let mut runs = Vec::new();
    for n in 1..=2_000 {
        let (cell, run) = started(&mut d, kernel, n);
        d.finish_run(run, RunStatus::Succeeded, Timestamp(10 * n + 5), cwd(), false).unwrap();
        runs.push((cell, run));
    }
    let (first, _) = runs[0];
    let (last, _) = runs[1_999];
    let middle = CellId::new();
    d.insert_cell(middle, Some(runs[999].0), NewCell::Markdown("halfway".into())).unwrap();
    d.move_cell(last, None).unwrap();
    d.delete_cell(first, d.cell(first).unwrap().revision).unwrap();
    assert!(d.index_is_current());
    assert_eq!(d.cells()[0].id, last);
    assert_eq!(d.cells()[1_000].id, middle);
    for (at, cell) in d.cells().iter().enumerate() {
        assert_eq!(d.position(cell.id), Some(at));
    }
    assert!(d.cell(first).is_none() && d.run(runs[0].1).is_none());
    // Execution numbers go on above the last; a second running run is refused.
    let (_, running) = started(&mut d, kernel, 2_001);
    let (cell, queued) = (CellId::new(), RunId::new());
    d.append_command(cell, queued, kernel, "pwd".into(), RunOrigin::User).unwrap();
    assert_eq!(
        d.start_run(queued, 2_002, Timestamp(30_000), cwd(), true, 0),
        Err(DocumentError::ExecutionOrder(queued))
    );
    d.finish_run(running, RunStatus::Succeeded, Timestamp(30_001), cwd(), false).unwrap();
    assert_eq!(
        d.start_run(queued, 1_500, Timestamp(30_002), cwd(), true, 0),
        Err(DocumentError::ExecutionOrder(queued)),
        "a number below one the session used"
    );
    d.start_run(queued, 2_002, Timestamp(30_002), cwd(), true, 0).unwrap();
    assert!(d.index_is_current());
    let replica = Document::from_snapshot(d.snapshot()).unwrap();
    assert!(replica.index_is_current());
    assert_eq!(replica, d);
}

#[test]
fn output_and_system_cells_are_not_editable_and_markdown_does_not_run() {
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (out, notice, md) = (CellId::new(), CellId::new(), CellId::new());
    d.append_output_cell(out, kernel, Timestamp(1)).unwrap();
    d.append_notice(notice, SystemNotice::KernelRestarted { kernel_session: kernel }).unwrap();
    d.insert_cell(md, None, NewCell::Markdown("notes".into())).unwrap();
    assert_eq!(d.edit_cell(out, 1, "x".into()), Err(DocumentError::WrongCellKind(out)));
    assert_eq!(d.edit_cell(notice, 1, "x".into()), Err(DocumentError::WrongCellKind(notice)));
    assert_eq!(
        d.run_cell(md, 1, RunId::new(), kernel, RunOrigin::User),
        Err(DocumentError::WrongCellKind(md))
    );
}

#[test]
fn a_cell_with_an_active_run_cannot_be_deleted() {
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (cell, run) = started(&mut d, kernel, 1);
    let revision = d.cell(cell).unwrap().revision;
    assert_eq!(
        d.delete_cell(cell, revision),
        Err(DocumentError::WrongRunStatus { run, status: RunStatus::Running })
    );
    d.finish_run(run, RunStatus::Succeeded, Timestamp(20), cwd(), false).unwrap();
    d.delete_cell(cell, revision).unwrap();
    assert!(d.cell(cell).is_none());
    assert!(d.run(run).is_none(), "the cell's runs go with it");
}

#[test]
fn execution_numbers_increase_and_one_run_runs_at_a_time() {
    // Spec §3.6: sequential per kernel session; numbers in the order runs started.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (_, first) = started(&mut d, kernel, 1);
    let (cell, second) = (CellId::new(), RunId::new());
    d.append_command(cell, second, kernel, "b".into(), RunOrigin::User).unwrap();
    assert_eq!(
        d.start_run(second, 2, Timestamp(30), cwd(), true, 0),
        Err(DocumentError::ExecutionOrder(second)),
        "another run of this kernel session is running"
    );
    d.finish_run(first, RunStatus::from_exit_code(0), Timestamp(25), cwd(), false).unwrap();
    assert_eq!(
        d.start_run(second, 1, Timestamp(30), cwd(), true, 0),
        Err(DocumentError::ExecutionOrder(second))
    );
    d.start_run(second, 2, Timestamp(30), cwd(), true, 0).unwrap();
    // Another kernel session numbers its runs independently (a restart starts again at 1).
    let restarted = KernelSessionId::new();
    let (_, other) = started(&mut d, restarted, 1);
    assert_eq!(d.run(other).unwrap().execution_number, Some(1));
}

#[test]
fn a_finished_run_never_changes_except_by_losing_output() {
    // Spec P-06 and §10.3.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (_, run) = started(&mut d, kernel, 1);
    let size = OutputSize { lines: 3, bytes: 30, longest_line_cells: 12, ..OutputSize::default() };
    d.grow_output(OutputSource::Run(run), size).unwrap();
    d.finish_run(run, RunStatus::Failed(101), Timestamp(40), cwd(), false).unwrap();
    let finished = d.run(run).unwrap().clone();

    assert!(d.finish_run(run, RunStatus::Succeeded, Timestamp(41), cwd(), false).is_err());
    let grown = OutputSize { lines: 4, ..size };
    assert_eq!(
        d.grow_output(OutputSource::Run(run), grown),
        Err(DocumentError::OutputChange(OutputSource::Run(run)))
    );
    assert_eq!(d.run(run), Some(&finished));

    d.remove_output(OutputSource::Run(run), 2).unwrap();
    assert_eq!(d.run(run).unwrap().output.first_line, 2);
    assert!(d.remove_output(OutputSource::Run(run), 1).is_err(), "removed lines never return");
    assert!(d.remove_output(OutputSource::Run(run), 4).is_err(), "past the last line");

    // A replica refuses a delta that changes a finished run in any other way.
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let tampered = Run { status: RunStatus::Succeeded, ..d.run(run).unwrap().clone() };
    let delta = Delta {
        document: d.id(),
        seq: d.seq() + 1,
        changes: vec![DocumentChange::RunUpdated(tampered)],
    };
    assert_eq!(replica.apply(&delta), Err(DocumentError::FinishedRun(run)));
}

#[test]
fn an_end_before_the_start_is_recorded_at_the_start() {
    // The session host's and the daemon's clocks may differ: never refuse a run's end for it.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (_, run) = started(&mut d, kernel, 1);
    let started_at = d.run(run).unwrap().started_at.unwrap();
    d.finish_run(run, RunStatus::Succeeded, Timestamp(started_at.0 - 5), None, false).unwrap();
    assert_eq!(d.run(run).unwrap().ended_at, Some(started_at));
}

#[test]
fn a_started_run_keeps_its_discarded_type_ahead() {
    // Spec §4.4 item 4: the count is recorded when the run starts and reported with it.
    let mut d = doc();
    let (cell, run) = (CellId::new(), RunId::new());
    d.append_command(cell, run, KernelSessionId::new(), "cat".into(), RunOrigin::User).unwrap();
    d.start_run(run, 1, Timestamp(5), None, true, 7).unwrap();
    assert_eq!(d.run(run).unwrap().type_ahead_discarded, 7);
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let changed = Run { type_ahead_discarded: 8, ..d.run(run).unwrap().clone() };
    let delta = Delta {
        document: d.id(),
        seq: d.seq() + 1,
        changes: vec![DocumentChange::RunUpdated(changed)],
    };
    assert!(replica.apply(&delta).is_err(), "a started run's start never changes");
}

#[test]
fn a_cell_lists_a_bounded_number_of_runs() {
    // Every cell must fit one frame (spec §7.2).
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let cell = CellId::new();
    let full: Vec<RunId> = (0..crate::limits::MAX_RUNS_PER_CELL).map(|_| RunId::new()).collect();
    let snapshot = Snapshot {
        cells: vec![Cell {
            id: cell,
            kind: CellKind::Command(CommandCell {
                text: "x".into(),
                draft: None,
                runs: full.clone(),
                imported: false,
            }),
            revision: 1,
        }],
        runs: full
            .iter()
            .map(|r| Run {
                status: RunStatus::Interrupted,
                ended_at: Some(Timestamp(1)),
                ..Run::queued(*r, cell, kernel, "x".into(), RunOrigin::User).unwrap()
            })
            .collect(),
        ..d.snapshot()
    };
    d = Document::from_snapshot(snapshot).unwrap();
    assert_eq!(
        d.run_cell(cell, 1, RunId::new(), kernel, RunOrigin::User),
        Err(DocumentError::TooManyRuns(cell))
    );
}

#[test]
fn a_run_that_never_started_ends_interrupted_or_is_withdrawn() {
    // Spec §4.5 rule 3 and §3.6 "No hidden replay".
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (cell, dispatched) = (CellId::new(), RunId::new());
    d.append_command(cell, dispatched, kernel, "a".into(), RunOrigin::User).unwrap();
    assert!(d.finish_run(dispatched, RunStatus::Succeeded, Timestamp(5), None, false).is_err());
    d.finish_run(dispatched, RunStatus::Interrupted, Timestamp(5), None, false).unwrap();
    assert!(d.run(dispatched).unwrap().never_started());

    let queued = RunId::new();
    let revision = d.cell(cell).unwrap().revision;
    d.run_cell(cell, revision, queued, kernel, RunOrigin::User).unwrap();
    d.remove_run(queued).unwrap();
    assert!(d.run(queued).is_none());
    assert_eq!(command(&d, cell).runs, vec![dispatched]);
    assert_eq!(
        d.remove_run(dispatched),
        Err(DocumentError::WrongRunStatus { run: dispatched, status: RunStatus::Interrupted })
    );
}

#[test]
fn background_output_cells_grow_until_sealed() {
    // Spec §4.5 rule 2: background output goes to an Output cell, one per burst.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let cell = CellId::new();
    d.append_output_cell(cell, kernel, Timestamp(7)).unwrap();
    let size = OutputSize { lines: 1, bytes: 4, longest_line_cells: 4, ..OutputSize::default() };
    d.grow_output(OutputSource::Cell(cell), size).unwrap();
    d.seal_output(cell).unwrap();
    assert!(d.cell(cell).unwrap().output().unwrap().sealed);
    assert!(d.grow_output(OutputSource::Cell(cell), OutputSize { lines: 2, ..size }).is_err());
    assert!(d.seal_output(cell).is_err());
    d.remove_output(OutputSource::Cell(cell), 1).unwrap();

    // Startup output is a System cell that holds output the same way (spec §4.4 item 7).
    let startup = CellId::new();
    let held = OutputCell {
        kernel_session: kernel,
        started_at: Timestamp(1),
        output: OutputSize::default(),
        sealed: false,
    };
    d.append_notice(startup, SystemNotice::StartupOutput(held)).unwrap();
    d.grow_output(OutputSource::Cell(startup), size).unwrap();
    d.seal_output(startup).unwrap();
}

#[test]
fn replicas_reject_gaps_and_foreign_deltas() {
    let mut d = doc();
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let one = d.insert_cell(CellId::new(), None, NewCell::Markdown("a".into())).unwrap();
    let two = d.insert_cell(CellId::new(), None, NewCell::Markdown("b".into())).unwrap();
    assert_eq!(replica.apply(&two), Err(DocumentError::OutOfSequence { expected: 1, got: 2 }));
    let foreign = Delta { document: DocumentId::new(), ..one.clone() };
    assert_eq!(replica.apply(&foreign), Err(DocumentError::WrongDocument));
    replica.apply(&one).unwrap();
    replica.apply(&two).unwrap();
    assert_eq!(replica, d);
}

#[test]
fn snapshots_with_inconsistent_runs_are_refused() {
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (cell, run) = started(&mut d, kernel, 1);
    let good = d.snapshot();
    assert_eq!(Document::from_snapshot(good.clone()).as_ref(), Ok(&d));

    let mut orphan = good.clone();
    orphan.runs.push(Run::queued(RunId::new(), cell, kernel, "x".into(), RunOrigin::User).unwrap());
    assert!(Document::from_snapshot(orphan).is_err(), "a run its cell does not list");

    let mut missing = good.clone();
    missing.runs.clear();
    assert!(Document::from_snapshot(missing).is_err(), "a listed run that does not exist");

    let mut twice = good.clone();
    let (cell2, run2) = (CellId::new(), RunId::new());
    twice.cells.push(Cell {
        id: cell2,
        kind: CellKind::Command(CommandCell {
            text: "y".into(),
            draft: None,
            runs: vec![run2],
            imported: false,
        }),
        revision: 1,
    });
    twice.runs.push(Run {
        id: run2,
        cell: cell2,
        started_at: Some(Timestamp(99)),
        ..d.run(run).unwrap().clone()
    });
    assert_eq!(
        Document::from_snapshot(twice).map(|_| ()),
        Err(DocumentError::ExecutionOrder(run2)),
        "two runs of one kernel session with the same number, both running"
    );
}

// ---------------------------------------------------------------------------------------------
// Property test: a model daemon drives a document with random operations. Every replica built
// from any snapshot plus the later deltas equals the daemon's document (spec §7.4 kind 1), and
// the rules of spec §3.6 and P-06 hold throughout.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Op {
    InsertCommand(usize),
    InsertMarkdown(usize),
    Edit(usize),
    Move(usize, usize),
    Delete(usize),
    Submit,
    RunAgain(usize),
    Start,
    Grow(u8),
    Finish(i32),
    Prune(usize, u8),
    Cancel,
    Background,
    Seal(usize),
    Restart,
    Snapshot,
    Item(usize),
    ClearItems(usize),
    Mark(usize),
}

fn any_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        2 => (0usize..16).prop_map(Op::InsertCommand),
        1 => (0usize..16).prop_map(Op::InsertMarkdown),
        2 => (0usize..16).prop_map(Op::Edit),
        1 => (0usize..16, 0usize..16).prop_map(|(a, b)| Op::Move(a, b)),
        1 => (0usize..16).prop_map(Op::Delete),
        3 => Just(Op::Submit),
        2 => (0usize..16).prop_map(Op::RunAgain),
        4 => Just(Op::Start),
        3 => (1u8..5).prop_map(Op::Grow),
        3 => (-2i32..3).prop_map(Op::Finish),
        1 => (0usize..16, 0u8..4).prop_map(|(a, b)| Op::Prune(a, b)),
        1 => Just(Op::Cancel),
        1 => Just(Op::Background),
        1 => (0usize..16).prop_map(Op::Seal),
        1 => Just(Op::Restart),
        2 => Just(Op::Snapshot),
        3 => (0usize..16).prop_map(Op::Item),
        1 => (0usize..16).prop_map(Op::ClearItems),
        1 => (0usize..16).prop_map(Op::Mark),
    ]
}

struct Model {
    doc: Document,
    kernel: KernelSessionId,
    started: BTreeMap<KernelSessionId, u64>,
    clock: u64,
    deltas: Vec<Delta>,
    snapshots: Vec<Snapshot>,
    finished: BTreeMap<RunId, Run>,
}

impl Model {
    fn pick_cell(&self, i: usize) -> Option<CellId> {
        let cells = self.doc.cells();
        (!cells.is_empty()).then(|| cells[i % cells.len()].id)
    }

    fn running(&self) -> Option<RunId> {
        self.doc
            .runs()
            .find(|r| r.kernel_session == self.kernel && r.status == RunStatus::Running)
            .map(|r| r.id)
    }

    fn oldest_queued(&self) -> Option<RunId> {
        self.doc
            .runs()
            .find(|r| r.kernel_session == self.kernel && r.status == RunStatus::Queued)
            .map(|r| r.id)
    }

    fn step(&mut self, op: Op) -> Option<Delta> {
        self.clock += 1;
        let at = Timestamp(self.clock);
        let kernel = self.kernel;
        let result = match op {
            Op::InsertCommand(i) => {
                let after = self.pick_cell_static(i);
                self.doc.insert_cell(CellId::new(), after, NewCell::Command(format!("cmd {i}")))
            }
            Op::InsertMarkdown(i) => {
                let after = self.pick_cell_static(i);
                self.doc.insert_cell(CellId::new(), after, NewCell::Markdown(format!("note {i}")))
            }
            Op::Edit(i) => {
                let cell = self.pick_cell(i)?;
                let revision = self.doc.cell(cell)?.revision;
                self.doc.edit_cell(cell, revision, format!("edited {i}"))
            }
            Op::Move(a, b) => {
                let (cell, after) = (self.pick_cell(a)?, self.pick_cell(b));
                self.doc.move_cell(cell, after.filter(|x| *x != cell))
            }
            Op::Delete(i) => {
                let cell = self.pick_cell(i)?;
                let revision = self.doc.cell(cell)?.revision;
                self.doc.delete_cell(cell, revision)
            }
            Op::Submit => self.doc.append_command(
                CellId::new(),
                RunId::new(),
                kernel,
                "submitted".into(),
                RunOrigin::User,
            ),
            Op::RunAgain(i) => {
                let cell = self.pick_cell(i)?;
                let revision = self.doc.cell(cell)?.revision;
                self.doc.run_cell(cell, revision, RunId::new(), kernel, RunOrigin::Runbook)
            }
            Op::Start => {
                if self.running().is_some() {
                    return None;
                }
                let run = self.oldest_queued()?;
                let n = self.started.get(&kernel).copied().unwrap_or(0) + 1;
                let delta = self.doc.start_run(run, n, at, cwd(), true, n % 3);
                if delta.is_ok() {
                    self.started.insert(kernel, n);
                }
                delta
            }
            Op::Grow(k) => {
                let run = self.running()?;
                let old = self.doc.run(run)?.output;
                let size = OutputSize {
                    lines: old.lines + u64::from(k),
                    bytes: old.bytes + 10 * u64::from(k),
                    longest_line_cells: old.longest_line_cells.max(u64::from(k) * 3),
                    first_line: old.first_line,
                    removed: old.removed,
                };
                self.doc.grow_output(OutputSource::Run(run), size)
            }
            Op::Finish(code) => {
                let run = self.running()?;
                self.doc.finish_run(run, RunStatus::from_exit_code(code), at, cwd(), code < 0)
            }
            Op::Prune(i, k) => {
                let runs: Vec<Run> =
                    self.doc.runs().filter(|r| r.status != RunStatus::Queued).cloned().collect();
                let run = runs.get(i % runs.len().max(1))?;
                let first = (run.output.first_line + u64::from(k)).min(run.output.lines);
                self.doc.remove_output(OutputSource::Run(run.id), first)
            }
            Op::Cancel => {
                let run = self.oldest_queued()?;
                self.doc.remove_run(run)
            }
            Op::Background => self.doc.append_output_cell(CellId::new(), kernel, at),
            Op::Seal(i) => {
                let cell = self.pick_cell(i)?;
                self.doc.seal_output(cell)
            }
            Op::Restart => {
                // The old kernel ends: its running run is interrupted, its queue withdrawn
                // (spec §4.5 rule 3, §3.6 "No hidden replay"), then the new one is announced.
                if let Some(run) = self.running() {
                    let delta =
                        self.doc.finish_run(run, RunStatus::Interrupted, at, None, false).ok()?;
                    self.deltas.push(delta);
                }
                while let Some(run) = self.oldest_queued() {
                    let delta = self.doc.remove_run(run).ok()?;
                    self.deltas.push(delta);
                }
                self.kernel = KernelSessionId::new();
                let notice = SystemNotice::KernelRestarted { kernel_session: self.kernel };
                self.doc.append_notice(CellId::new(), notice)
            }
            Op::Snapshot => {
                self.snapshots.push(self.doc.snapshot());
                return None;
            }
            Op::Item(i) => {
                // A started run or an Output cell of the current kernel session (spec §9.1).
                let mut targets: Vec<OutputSource> = self
                    .doc
                    .runs()
                    .filter(|r| r.status != RunStatus::Queued && r.kernel_session == kernel)
                    .map(|r| OutputSource::Run(r.id))
                    .collect();
                targets.extend(
                    self.doc
                        .cells()
                        .iter()
                        .filter(|c| {
                            matches!(&c.kind, CellKind::Output(o) if o.kernel_session == kernel)
                        })
                        .map(|c| OutputSource::Cell(c.id)),
                );
                let target = *targets.get(i % targets.len().max(1))?;
                let run = match target {
                    OutputSource::Run(run) => Some(run),
                    OutputSource::Cell(_) => None,
                };
                let mut deltas = self.doc.add_item(item(target, run, kernel)).ok()?;
                let last = deltas.pop();
                self.deltas.extend(deltas);
                return last;
            }
            Op::ClearItems(i) => {
                let targets: Vec<OutputSource> = self.doc.items().map(|item| item.target).collect();
                let target = *targets.get(i % targets.len().max(1))?;
                let size = match target {
                    OutputSource::Run(run) => self.doc.run(run)?.output,
                    OutputSource::Cell(cell) => self.doc.cell(cell)?.output()?.output,
                };
                self.doc.clear_output(target, size.lines)
            }
            Op::Mark(i) => {
                let runs: Vec<RunId> = self.doc.runs().map(|r| r.id).collect();
                let run = *runs.get(i % runs.len().max(1))?;
                let marks = RunMarks { pinned: i % 2 == 0, bookmarked: i % 3 == 0 };
                return self.doc.set_run_marks(run, marks).ok().flatten();
            }
        };
        result.ok()
    }

    fn pick_cell_static(&self, i: usize) -> Option<CellId> {
        if i.is_multiple_of(3) { None } else { self.pick_cell(i) }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

    #[test]
    fn replicas_converge_and_the_rules_hold(ops in proptest::collection::vec(any_op(), 1..120)) {
        let mut model = Model {
            doc: doc(),
            kernel: KernelSessionId::new(),
            started: BTreeMap::new(),
            clock: 0,
            deltas: Vec::new(),
            snapshots: Vec::new(),
            finished: BTreeMap::new(),
        };
        model.snapshots.push(model.doc.snapshot());
        for op in ops {
            let before = model.doc.clone();
            match model.step(op.clone()) {
                Some(delta) => model.deltas.push(delta),
                None => {
                    if !matches!(op, Op::Restart) {
                        prop_assert_eq!(&model.doc, &before, "a refused operation changed the document");
                    }
                }
            }
            // P-06: once finished, a run changes only by losing output lines (and its marks).
            for run in model.doc.runs() {
                if let Some(old) = model.finished.get(&run.id) {
                    prop_assert!(old.output.only_removes(&run.output) || old.output == run.output);
                    prop_assert_eq!(&Run { output: old.output, marks: old.marks, ..run.clone() }, old);
                }
            }
            // Items stay within their bounds and on targets of the document.
            prop_assert!(model.doc.items().count() <= MAX_ITEMS_PER_DOCUMENT);
            prop_assert!(model.doc.item_bytes() <= MAX_ITEM_BYTES_PER_DOCUMENT);
            for found in model.doc.items() {
                let attached = match found.target {
                    OutputSource::Run(run) => model.doc.run(run).is_some(),
                    OutputSource::Cell(cell) => model.doc.cell(cell).is_some(),
                };
                prop_assert!(attached, "an item outlived its target");
            }
            for run in model.doc.runs().filter(|r| r.is_finished()) {
                model.finished.entry(run.id).or_insert_with(|| run.clone());
            }
            // §3.6: at most one running run per kernel session.
            let mut running = std::collections::BTreeSet::new();
            for run in model.doc.runs().filter(|r| r.status == RunStatus::Running) {
                prop_assert!(running.insert(run.kernel_session));
            }
            // The index follows every change, refused ones included.
            prop_assert!(model.doc.index_is_current(), "the index is stale after {:?}", op);
        }
        // Sequence numbers are 1, 2, 3, … without gaps.
        let seqs: Vec<u64> = model.deltas.iter().map(|d| d.seq).collect();
        let expected: Vec<u64> = (1..=seqs.len() as u64).collect();
        prop_assert_eq!(seqs, expected);
        // Any snapshot plus the later deltas rebuilds the daemon's document.
        for snapshot in &model.snapshots {
            let k = snapshot.seq;
            let mut replica = Document::from_snapshot(snapshot.clone()).unwrap();
            for delta in model.deltas.iter().filter(|d| d.seq > k) {
                replica.apply(delta).unwrap();
            }
            prop_assert!(replica.index_is_current());
            prop_assert_eq!(&replica, &model.doc);
        }
        prop_assert_eq!(Document::from_snapshot(model.doc.snapshot()).unwrap(), model.doc.clone());
    }
}

// --- Contract C-2.3: imported cells, run marks, removals, typed output items --------------------

#[test]
fn an_imported_runbook_is_a_document_whose_commands_are_marked_and_never_ran() {
    // Spec §3.7: "creates a new surface whose command cells have no runs. Nothing runs on
    // open. Cells from an imported file carry an imported marker until the user has run or
    // edited them."
    let (a, b, c) = (CellId::new(), CellId::new(), CellId::new());
    let cells = vec![
        (a, NewCell::Markdown("# Deploy".into())),
        (b, NewCell::Command("Get-Date".into())),
        (c, NewCell::Command("Get-Process".into())),
    ];
    let mut d = Document::import(DocumentId::new(), SurfaceId::new(), cells).unwrap();
    assert_eq!(d.seq(), 0);
    assert_eq!(d.runs().count(), 0, "nothing ran");
    assert!(!d.cell(a).unwrap().imported() && d.cell(b).unwrap().imported());
    // The first run of an imported cell is the runbook's, whatever it was asked as.
    let kernel = KernelSessionId::new();
    let run = RunId::new();
    d.run_cell(b, 1, run, kernel, RunOrigin::User).unwrap();
    assert_eq!(d.run(run).unwrap().origin, RunOrigin::Runbook);
    assert!(!d.cell(b).unwrap().imported(), "running clears the marker");
    let again = RunId::new();
    d.run_cell(b, 2, again, kernel, RunOrigin::User).unwrap();
    assert_eq!(d.run(again).unwrap().origin, RunOrigin::User);
    // An edit clears it too.
    d.edit_cell(c, 1, "Get-Process pwsh".into()).unwrap();
    assert!(!d.cell(c).unwrap().imported());
    // Bounded.
    let many = (0..=crate::limits::MAX_RUNBOOK_CELLS)
        .map(|_| (CellId::new(), NewCell::Markdown(String::new())))
        .collect();
    assert_eq!(
        Document::import(DocumentId::new(), SurfaceId::new(), many),
        Err(DocumentError::TooManyCells)
    );
}

#[test]
fn a_cell_never_becomes_imported_and_an_imported_one_has_no_runs() {
    let mut d = doc();
    let cell = CellId::new();
    d.insert_cell(cell, None, NewCell::Command("ls".into())).unwrap();
    let mut marked = d.cell(cell).unwrap().clone();
    if let CellKind::Command(command) = &mut marked.kind {
        command.imported = true;
    }
    marked.revision = 2;
    let changes = vec![DocumentChange::CellUpdated(marked)];
    let delta = Delta { document: d.id(), seq: d.seq() + 1, changes };
    assert_eq!(d.apply(&delta), Err(DocumentError::Inconsistent("a cell became imported")));
    let ran = Cell {
        id: CellId::new(),
        kind: CellKind::Command(CommandCell {
            text: "ls".into(),
            draft: None,
            runs: vec![RunId::new()],
            imported: true,
        }),
        revision: 1,
    };
    assert!(ran.validate().is_err());
}

#[test]
fn marks_change_on_a_run_of_any_status_and_nothing_else_does() {
    // Spec §3.4 "pin run, bookmark"; P-06: a finished run is otherwise immutable.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (_, run) = started(&mut d, kernel, 1);
    d.finish_run(run, RunStatus::Succeeded, Timestamp(50), cwd(), false).unwrap();
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let pinned = RunMarks { pinned: true, bookmarked: false };
    let delta = d.set_run_marks(run, pinned).unwrap().expect("a change");
    assert_eq!(d.run(run).unwrap().marks, pinned);
    assert_eq!(d.set_run_marks(run, pinned).unwrap(), None, "a repeat changes nothing");
    replica.apply(&delta).unwrap();
    assert_eq!(replica, d, "a replica takes the marks of a finished run");
    // A queued run takes marks too.
    let (cell, queued) = (CellId::new(), RunId::new());
    d.append_command(cell, queued, kernel, "ls".into(), RunOrigin::User).unwrap();
    let both = RunMarks { pinned: true, bookmarked: true };
    d.set_run_marks(queued, both).unwrap().expect("a change");
    assert!(d.run(queued).unwrap().marks.any());
    // With the marks, nothing else of a finished run may change.
    let tampered = Run { marks: both, status: RunStatus::Failed(1), ..d.run(run).unwrap().clone() };
    let changes = vec![DocumentChange::RunUpdated(tampered)];
    let delta = Delta { document: d.id(), seq: d.seq() + 1, changes };
    assert_eq!(d.apply(&delta), Err(DocumentError::FinishedRun(run)));
}

#[test]
fn removals_say_why_and_a_growing_stream_keeps_the_reason() {
    // Spec §10.3: "earlier output removed" (retention while it runs), "output removed by
    // retention", and the user's clear are told apart.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (_, run) = started(&mut d, kernel, 1);
    let source = OutputSource::Run(run);
    let size = OutputSize { lines: 10, bytes: 100, longest_line_cells: 9, ..OutputSize::default() };
    d.grow_output(source, size).unwrap();
    d.remove_output(source, 2).unwrap();
    assert_eq!(d.run(run).unwrap().output.removed, None, "not recorded, as by a daemon of 2.2");
    d.remove_output_by(source, 4, OutputRemoval::Retention).unwrap();
    let retained = d.run(run).unwrap().output;
    assert_eq!((retained.first_line, retained.removed), (4, Some(OutputRemoval::Retention)));
    // A store that keeps no reason reports sizes without one: growth keeps the reason, and a
    // removal reported with the growth takes the reason it gives.
    d.grow_output(source, OutputSize { lines: 12, bytes: 120, first_line: 4, ..size }).unwrap();
    assert_eq!(d.run(run).unwrap().output.removed, Some(OutputRemoval::Retention));
    let retained = Some(OutputRemoval::Retention);
    let size = OutputSize { lines: 14, bytes: 140, first_line: 6, removed: retained, ..size };
    d.grow_output(source, size).unwrap();
    assert_eq!(d.run(run).unwrap().output.first_line, 6);
    d.finish_run(run, RunStatus::Succeeded, Timestamp(60), cwd(), false).unwrap();
    d.clear_output(source, 14).unwrap();
    let cleared = d.run(run).unwrap().output;
    assert_eq!((cleared.first_line, cleared.removed), (14, Some(OutputRemoval::Cleared)));
    assert!(d.clear_output(source, 14).is_err(), "nothing left to clear");
}

fn item(target: OutputSource, run: Option<RunId>, kernel: KernelSessionId) -> OutputItem {
    OutputItem {
        id: crate::ids::ItemId::new(),
        target,
        kind: "console.table".into(),
        schema_version: 1,
        fallback_preview: "a b\n1 2".into(),
        fallback_bytes: 7,
        state: crate::item::ItemState::Ok,
        payload_bytes: 40,
        assets: Vec::new(),
        provenance: crate::item::Provenance { kernel_session: kernel, run, producer_pid: Some(7) },
        created_at: Timestamp(20),
    }
}

#[test]
fn items_attach_to_started_runs_and_output_cells_and_go_with_them() {
    // Spec §2.3, §9.1: typed output is attached to the run that produced it, or to an Output
    // cell; deleting the cell, or clearing its output, removes it.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (cell, run) = started(&mut d, kernel, 1);
    let table = item(OutputSource::Run(run), Some(run), kernel);
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let deltas = d.add_item(table.clone()).unwrap();
    assert_eq!(deltas.len(), 1, "room for it");
    let delta = &deltas[0];
    assert!(matches!(delta.changes[0], DocumentChange::RunUpdated(_)), "with its target");
    replica.apply(delta).unwrap();
    assert_eq!(replica, d);
    // An item change without its target's record is refused: a reader that knows no items
    // gets the delta without it, which must not be empty (client.md "Versions").
    let alone = item(OutputSource::Run(run), Some(run), kernel);
    let changes = vec![DocumentChange::ItemAdded(alone)];
    let lonely = Delta { document: d.id(), seq: d.seq() + 1, changes };
    assert_eq!(
        d.clone().apply(&lonely),
        Err(DocumentError::Inconsistent("an item change without its target's record"))
    );
    // Without the item change, the same delta applies to a replica that knows no items.
    let mut older =
        Document::from_snapshot(Snapshot { items: Vec::new(), ..replica.snapshot() }).unwrap();
    let without = Delta {
        document: d.id(),
        seq: older.seq() + 1,
        changes: vec![DocumentChange::RunUpdated(d.run(run).unwrap().clone())],
    };
    older.apply(&without).unwrap();
    assert_eq!(d.items_of(OutputSource::Run(run)).count(), 1);
    assert_eq!(d.add_item(table.clone()), Err(DocumentError::DuplicateItem(table.id)));
    // A snapshot carries items, and a replica built from it equals the document.
    assert_eq!(Document::from_snapshot(d.snapshot()).unwrap(), d);

    // Not attached to a run that never started, nor to a command cell, nor elsewhere.
    let (queued_cell, queued) = (CellId::new(), RunId::new());
    d.append_command(queued_cell, queued, kernel, "ls".into(), RunOrigin::User).unwrap();
    let early = item(OutputSource::Run(queued), Some(queued), kernel);
    assert!(matches!(d.add_item(early), Err(DocumentError::InvalidItem { .. })));
    let command = item(OutputSource::Cell(cell), None, kernel);
    assert!(matches!(d.add_item(command), Err(DocumentError::InvalidItem { .. })));
    // Nor to a run or an Output cell of another kernel session: a host names only its own.
    let foreign = item(OutputSource::Run(run), Some(run), KernelSessionId::new());
    let refused = d.clone().add_item(foreign);
    assert!(matches!(
        refused,
        Err(DocumentError::InvalidItem { error: ItemError::BadProvenance, .. })
    ));

    // An Output cell holds items; clearing its output removes them in the same delta.
    let output = CellId::new();
    d.append_output_cell(output, kernel, Timestamp(30)).unwrap();
    let other = item(OutputSource::Cell(output), None, KernelSessionId::new());
    assert!(matches!(d.add_item(other), Err(DocumentError::InvalidItem { .. })));
    let text = item(OutputSource::Cell(output), None, kernel);
    d.add_item(text.clone()).unwrap();
    d.seal_output(output).unwrap();
    let cleared = d.clear_output(OutputSource::Cell(output), 0).unwrap();
    assert!(cleared.changes.contains(&DocumentChange::ItemRemoved(text.id)));
    assert!(d.item(text.id).is_none());

    // Deleting a cell removes its runs' items.
    d.finish_run(run, RunStatus::Succeeded, Timestamp(40), cwd(), false).unwrap();
    let revision = d.cell(cell).unwrap().revision;
    d.delete_cell(cell, revision).unwrap();
    assert!(d.item(table.id).is_none());
}

#[test]
fn an_item_is_replaced_in_place_by_an_error_item() {
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (_, run) = started(&mut d, kernel, 1);
    let table = item(OutputSource::Run(run), Some(run), kernel);
    d.add_item(table.clone()).unwrap();
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let error = OutputItem {
        state: crate::item::ItemState::Error("an asset was lost".into()),
        payload_bytes: 0,
        ..table.clone()
    };
    let delta = d.replace_item(error.clone()).unwrap();
    replica.apply(&delta).unwrap();
    assert_eq!(replica, d);
    assert_eq!(d.item(table.id), Some(&error));
    assert_eq!(d.items_of(OutputSource::Run(run)).count(), 1);
    // Only an item that is there, where it is.
    let unknown = item(OutputSource::Run(run), Some(run), kernel);
    assert_eq!(d.replace_item(unknown.clone()), Err(DocumentError::ItemNotFound(unknown.id)));
    let moved = OutputItem { target: OutputSource::Cell(CellId::new()), ..table };
    assert!(d.replace_item(moved).is_err());
}

/// Appends a command whose run ran as execution `n` and succeeded (one run at a time, spec
/// §3.6); items still attach to it.
fn ran(d: &mut Document, kernel: KernelSessionId, n: u64) -> RunId {
    let (_, run) = started(d, kernel, n);
    d.finish_run(run, RunStatus::Succeeded, Timestamp(10 * n + 5), cwd(), false).unwrap();
    run
}

/// Adds `item` and applies every delta to `replica`; returns how many deltas made room first.
fn add_to_both(d: &mut Document, replica: &mut Document, item: OutputItem) -> usize {
    let deltas = d.add_item(item).unwrap();
    for delta in &deltas {
        replica.apply(delta).unwrap();
    }
    deltas.len() - 1
}

#[test]
fn a_full_target_makes_room_by_removing_its_oldest_item() {
    // Bounds a document's metadata (spec §7.4 kind 1): a new item is never refused for room.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let (_, run) = started(&mut d, kernel, 1);
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let source = OutputSource::Run(run);
    let first = item(source, Some(run), kernel);
    add_to_both(&mut d, &mut replica, first.clone());
    for _ in 1..MAX_ITEMS_PER_TARGET {
        assert_eq!(add_to_both(&mut d, &mut replica, item(source, Some(run), kernel)), 0);
    }
    assert_eq!(d.item_count(source), MAX_ITEMS_PER_TARGET);
    let deltas = d.clone().add_item(item(source, Some(run), kernel)).unwrap();
    assert_eq!(deltas.len(), 2, "a removal of its own, then the add");
    assert_eq!(
        deltas[0].changes,
        [
            DocumentChange::RunUpdated(d.run(run).unwrap().clone()),
            DocumentChange::ItemRemoved(first.id)
        ]
    );
    assert_eq!(add_to_both(&mut d, &mut replica, item(source, Some(run), kernel)), 1);
    assert_eq!(d.item_count(source), MAX_ITEMS_PER_TARGET);
    assert!(d.item(first.id).is_none(), "the oldest went");
    assert_eq!(replica, d);
}

#[test]
fn a_full_document_removes_unmarked_items_first() {
    // Spec §10.3: pinned and bookmarked runs are pruned last; the document's items stay within
    // their count and bytes (spec §7.4: a snapshot of a few megabytes).
    let mut d = doc();
    let kernel = KernelSessionId::new();
    let runs: Vec<RunId> = (1..=5).map(|n| ran(&mut d, kernel, n)).collect();
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let per_run = MAX_ITEMS_PER_DOCUMENT / 4;
    for run in &runs[..4] {
        for _ in 0..per_run {
            add_to_both(&mut d, &mut replica, item(OutputSource::Run(*run), Some(*run), kernel));
        }
    }
    assert_eq!(d.items().count(), MAX_ITEMS_PER_DOCUMENT);
    // The oldest items are the first run's; pin it, and the second run's oldest goes instead.
    let pinned = RunMarks { pinned: true, bookmarked: false };
    replica.apply(&d.set_run_marks(runs[0], pinned).unwrap().unwrap()).unwrap();
    let oldest_unmarked = d.items_of(OutputSource::Run(runs[1])).next().unwrap().id;
    let newest = OutputSource::Run(runs[4]);
    assert_eq!(add_to_both(&mut d, &mut replica, item(newest, Some(runs[4]), kernel)), 1);
    assert_eq!(d.item_count(OutputSource::Run(runs[0])), per_run, "pinned: kept");
    assert!(d.item(oldest_unmarked).is_none());
    assert_eq!(d.items().count(), MAX_ITEMS_PER_DOCUMENT);
    assert_eq!(replica, d);

    // By bytes: items with the longest preview fill the budget before the count does.
    let mut d = doc();
    let runs: Vec<RunId> = (1..=5).map(|n| ran(&mut d, kernel, n)).collect();
    let mut replica = Document::from_snapshot(d.snapshot()).unwrap();
    let preview = "x".repeat(crate::limits::MAX_ITEM_PREVIEW_BYTES);
    let big = |run: RunId| OutputItem {
        fallback_preview: preview.clone(),
        fallback_bytes: 900_000,
        ..item(OutputSource::Run(run), Some(run), kernel)
    };
    let mut removed = 0;
    for i in 0..MAX_ITEMS_PER_DOCUMENT {
        removed += add_to_both(&mut d, &mut replica, big(runs[i % runs.len()]));
        assert!(d.item_bytes() <= MAX_ITEM_BYTES_PER_DOCUMENT);
    }
    assert!(removed > 0, "the bytes ran out before the count");
    assert!(d.items().count() < MAX_ITEMS_PER_DOCUMENT);
    assert_eq!(replica, d);
    assert_eq!(Document::from_snapshot(d.snapshot()).unwrap(), d);
}

#[test]
fn items_outside_a_run_go_to_the_last_output_cell_of_their_session() {
    // Spec §9.1 "Target": an Output cell if no run is in progress.
    let mut d = doc();
    let kernel = KernelSessionId::new();
    assert_eq!(d.output_cell_for_item(kernel), None, "an empty document");
    let burst = CellId::new();
    d.append_output_cell(burst, kernel, Timestamp(1)).unwrap();
    assert_eq!(d.output_cell_for_item(kernel), Some(burst));
    assert_eq!(d.output_cell_for_item(KernelSessionId::new()), None, "another session's");
    started(&mut d, kernel, 1);
    assert_eq!(d.output_cell_for_item(kernel), None, "no longer the last cell");
    let made = CellId::new();
    d.append_item_cell(made, kernel, Timestamp(2)).unwrap();
    let held = d.cell(made).unwrap().output().copied().unwrap();
    assert!(held.sealed && held.output.lines == 0, "sealed, without lines");
    assert_eq!(d.output_cell_for_item(kernel), Some(made));
    d.add_item(item(OutputSource::Cell(made), None, kernel)).unwrap();
}
