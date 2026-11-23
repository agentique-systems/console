//! Tests for the document view: deltas into the height index, frames (visible cells, live
//! runs, lines to fetch), collapse, retention, and resubscription.

use std::path::PathBuf;

use console_domain::document::{Delta, Document, NewCell, OutputCell, SystemNotice};
use console_domain::env::EnvPath;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::output::{LogicalLine, OutputSize, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use proptest::prelude::*;

use super::*;
use crate::model::{Applied, SyncError, SyncState};
use crate::viewport::ScrollAnchor;

const ROW: u64 = 10;
const CHROME: u64 = 5;

fn layout(width_cols: u32) -> Layout {
    Layout { width_cols, metrics: 1, row_height: ROW, cell_chrome: CHROME }
}

fn size(lines: u64, longest: u64) -> OutputSize {
    OutputSize { lines, bytes: lines * 10, longest_line_cells: longest, ..OutputSize::default() }
}

fn seg(text: &str) -> LogicalLine {
    LogicalLine::segment(StyledText::plain(text).unwrap(), 0, false)
}

fn numbered(range: std::ops::Range<u64>) -> Vec<LogicalLine> {
    range.map(|n| seg(&format!("line {n}"))).collect()
}

/// A daemon-side document and a view replicating it.
struct World {
    daemon: Document,
    view: DocumentView,
}

impl World {
    fn new(width_cols: u32, config: ViewConfig) -> Self {
        let daemon = Document::new(DocumentId::new(), SurfaceId::new());
        let mut view = DocumentView::new(config, layout(width_cols));
        assert_eq!(view.begin_subscribe(), None);
        view.on_subscribed(true, 0);
        view.install_snapshot(Document::from_snapshot(daemon.snapshot()).unwrap());
        Self { daemon, view }
    }

    fn standard() -> Self {
        Self::new(10, ViewConfig::default())
    }

    fn push(&mut self, delta: &Delta) {
        assert_eq!(self.view.apply_delta(delta), Ok(Applied::Applied));
    }

    /// Appends a command cell of one text line and starts its run.
    fn command(&mut self) -> (CellId, RunId) {
        // A kernel session runs one command at a time: every command gets its own.
        let (cell, run, kernel) = (CellId::new(), RunId::new(), KernelSessionId::new());
        let appended =
            self.daemon.append_command(cell, run, kernel, "echo".into(), RunOrigin::User).unwrap();
        self.push(&appended);
        let started = self
            .daemon
            .start_run(run, 1, Timestamp(1), Some(EnvPath::Host(PathBuf::from("C:\\src"))), true, 0)
            .unwrap();
        self.push(&started);
        (cell, run)
    }

    fn grow(&mut self, run: RunId, lines: u64, longest: u64) {
        let delta = self.daemon.grow_output(OutputSource::Run(run), size(lines, longest)).unwrap();
        self.push(&delta);
    }

    fn finish(&mut self, run: RunId) {
        let delta = self
            .daemon
            .finish_run(run, RunStatus::Succeeded, Timestamp(1_000), None, false)
            .unwrap();
        self.push(&delta);
    }

    fn height(&self, cell: CellId) -> (u64, bool) {
        self.view.index().height_of(cell).unwrap()
    }

    fn order(&self) -> Vec<CellId> {
        self.view.index().iter_from(0).map(|info| info.id).collect()
    }
}

fn source(run: RunId) -> OutputSource {
    OutputSource::Run(run)
}

// ---- the index follows the document -----------------------------------------------------

#[test]
fn an_estimate_uses_the_line_count_and_the_longest_line() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    // One text line of chrome (5 + 10) and an empty output.
    assert_eq!(world.height(cell), (15, false));
    // 10 lines, the longest 25 cells at 10 columns: 3 rows for it, so 12 rows in all.
    world.grow(run, 10, 25);
    assert_eq!(world.height(cell), (15 + 12 * ROW, false));
    // A narrower pane re-estimates every cell.
    world.view.set_layout(layout(5));
    assert_eq!(world.height(cell), (15 + (10 + 4) * ROW, false));
}

#[test]
fn a_snapshot_builds_the_index_in_document_order() {
    let mut daemon = Document::new(DocumentId::new(), SurfaceId::new());
    let ids: Vec<CellId> = (0..5).map(|_| CellId::new()).collect();
    let mut after = None;
    for id in &ids {
        daemon.insert_cell(*id, after, NewCell::Markdown("note".into())).unwrap();
        after = Some(*id);
    }
    let mut view = DocumentView::new(ViewConfig::default(), layout(10));
    view.begin_subscribe();
    view.on_subscribed(true, daemon.seq());
    let pages = console_protocol::client::snapshot_pages(&daemon.snapshot(), 120).unwrap();
    assert!(pages.len() > 1);
    let last = pages.len() - 1;
    for (n, page) in pages.into_iter().enumerate() {
        assert_eq!(view.push_snapshot_page(page), Ok(n == last));
    }
    let order: Vec<CellId> = view.index().iter_from(0).map(|info| info.id).collect();
    assert_eq!(order, ids);
    assert_eq!(view.sync_state(), SyncState::Live);
}

#[derive(Debug, Clone)]
enum Op {
    Append,
    InsertAfter(prop::sample::Index),
    Move(prop::sample::Index, prop::sample::Index),
    Delete(prop::sample::Index),
    Output(prop::sample::Index, u64),
    Finish(prop::sample::Index),
}

fn op() -> impl Strategy<Value = Op> {
    use prop::sample::Index as I;
    prop_oneof![
        3 => Just(Op::Append),
        2 => any::<I>().prop_map(Op::InsertAfter),
        2 => (any::<I>(), any::<I>()).prop_map(|(a, b)| Op::Move(a, b)),
        2 => any::<I>().prop_map(Op::Delete),
        2 => (any::<I>(), 1u64..40).prop_map(|(a, n)| Op::Output(a, n)),
        1 => any::<I>().prop_map(Op::Finish),
    ]
}

proptest! {
    /// Whatever the daemon does to the document, the index lists the same cells in the same
    /// order, a viewport anchored somewhere stays valid, every cell's position is where the
    /// document has it, and the running runs are the document's.
    #[test]
    fn the_index_mirrors_the_document_under_random_deltas(ops in prop::collection::vec(op(), 1..40)) {
        let mut world = World::standard();
        let viewport = world.view.add_viewport(50, ScrollAnchor::default(), false);
        let mut outputs: Vec<(CellId, RunId, u64)> = Vec::new();
        for op in ops {
            let cells: Vec<CellId> = world.daemon.cells().iter().map(|c| c.id).collect();
            let delta = match op {
                Op::Append => {
                    let (cell, run) = world.command();
                    outputs.push((cell, run, 0));
                    continue;
                }
                Op::InsertAfter(at) => {
                    let after = if cells.is_empty() { None } else { Some(cells[at.index(cells.len())]) };
                    let Ok(delta) = world.daemon.insert_cell(CellId::new(), after, NewCell::Markdown("n".into())) else { continue };
                    delta
                }
                Op::Move(a, b) if cells.len() > 1 => {
                    let cell = cells[a.index(cells.len())];
                    let others: Vec<CellId> = cells.iter().copied().filter(|c| *c != cell).collect();
                    let after = Some(others[b.index(others.len())]);
                    let Ok(delta) = world.daemon.move_cell(cell, after) else { continue };
                    delta
                }
                Op::Delete(at) if !cells.is_empty() => {
                    let cell = world.daemon.cell(cells[at.index(cells.len())]).unwrap().clone();
                    // Refused while a run of the cell is queued or running.
                    let Ok(delta) = world.daemon.delete_cell(cell.id, cell.revision) else { continue };
                    delta
                }
                Op::Output(at, lines) => {
                    outputs.retain(|(cell, _, _)| world.daemon.cell(*cell).is_some());
                    if outputs.is_empty() { continue; }
                    let n = at.index(outputs.len());
                    let (_, run, seen) = outputs[n];
                    let lines = seen + lines;
                    outputs[n].2 = lines;
                    let Ok(delta) = world.daemon.grow_output(source(run), size(lines, lines)) else { continue };
                    delta
                }
                Op::Finish(at) => {
                    let running: Vec<RunId> = world
                        .daemon
                        .runs()
                        .filter(|run| run.status == RunStatus::Running)
                        .map(|run| run.id)
                        .collect();
                    if running.is_empty() { continue; }
                    let run = running[at.index(running.len())];
                    let Ok(delta) = world.daemon.finish_run(run, RunStatus::Succeeded, Timestamp(9), None, false) else { continue };
                    delta
                }
                _ => continue,
            };
            world.push(&delta);
            world.view.scroll_by(viewport, -7);
            let expected: Vec<CellId> = world.daemon.cells().iter().map(|c| c.id).collect();
            prop_assert_eq!(world.order(), expected);
            prop_assert!(world.view.index().validate().is_ok());
            prop_assert_eq!(world.view.document(), Some(&world.daemon));
            prop_assert_eq!(world.view.positions.len(), world.daemon.cells().len());
            for (at, cell) in world.daemon.cells().iter().enumerate() {
                prop_assert_eq!(world.view.positions.get(&cell.id), Some(&at));
                prop_assert_eq!(world.view.cell(cell.id), Some(cell));
            }
            let running: BTreeSet<RunId> = world
                .daemon
                .runs()
                .filter(|run| run.status == RunStatus::Running)
                .map(|run| run.id)
                .collect();
            prop_assert_eq!(world.view.running_runs(), &running);
        }
    }
}

#[test]
fn a_cell_deleted_under_an_anchored_viewport_moves_the_anchor_to_the_next_cell() {
    let mut world = World::standard();
    let cells: Vec<CellId> = (0..4).map(|_| world.command().0).collect();
    for run in world.daemon.runs().map(|run| run.id).collect::<Vec<_>>() {
        world.finish(run);
    }
    let viewport =
        world.view.add_viewport(20, ScrollAnchor { cell: Some(cells[1]), row: 0 }, false);
    let before = world.view.viewport(viewport).unwrap().anchor;
    assert_eq!(before.cell, Some(cells[1]));
    // Deleting the anchor cell moves the anchor to its successor.
    let revision = world.daemon.cell(cells[1]).unwrap().revision;
    let delta = world.daemon.delete_cell(cells[1], revision).unwrap();
    world.push(&delta);
    assert_eq!(world.view.viewport(viewport).unwrap().anchor.cell, Some(cells[2]));
    assert_eq!(world.order(), vec![cells[0], cells[2], cells[3]]);
}

// ---- frames: visible cells, live runs, lines to fetch -----------------------------------

#[test]
fn a_frame_asks_for_the_visible_lines_once_and_measures_what_arrives() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 10, 10);
    let viewport = world.view.add_viewport(100, ScrollAnchor::default(), true);

    let frame = world.view.frame(viewport, 0).unwrap();
    assert_eq!(
        frame.fetch,
        vec![LineRequest { source: source(run), first_line: 0, max_lines: 10 }]
    );
    // The request is in flight: the next frame does not repeat it.
    assert!(world.view.frame(viewport, 0).unwrap().fetch.is_empty());
    assert!(!world.height(cell).1);

    // Ten lines of at most 10 cells: one row each, exactly the estimate, now measured.
    world.view.receive_lines(source(run), 0, numbered(0..10));
    let frame = world.view.frame(viewport, 0).unwrap();
    assert!(frame.fetch.is_empty());
    assert_eq!(world.height(cell), (15 + 10 * ROW, true));
}

#[test]
fn a_failed_fetch_is_asked_for_again() {
    let mut world = World::standard();
    let (_, run) = world.command();
    world.grow(run, 10, 10);
    let viewport = world.view.add_viewport(100, ScrollAnchor::default(), true);
    assert_eq!(world.view.frame(viewport, 0).unwrap().fetch.len(), 1);
    world.view.fetch_failed(source(run), 0);
    assert_eq!(world.view.frame(viewport, 0).unwrap().fetch.len(), 1);
}

#[test]
fn counted_lines_correct_the_estimate_and_move_the_layout() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 4, 10);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.frame(viewport, 0).unwrap();
    // Two of the four lines are 25 cells: 3 rows each at 10 columns.
    let lines = vec![seg("short"), seg(&"x".repeat(25)), seg(&"y".repeat(25)), seg("end")];
    world.view.receive_lines(source(run), 0, lines);
    world.view.frame(viewport, 0).unwrap();
    assert_eq!(world.height(cell), (15 + (1 + 3 + 3 + 1) * ROW, true));
}

/// The row a line starts at counts the wrapped rows of the lines above it once they are
/// counted, one row each before; a line the cell does not show has none.
#[test]
fn the_row_of_a_line_counts_the_wrapped_rows_above_it() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 4, 10);
    assert_eq!(world.view.output_row_of(cell, source(run), 3), Some(3), "one row each");
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.frame(viewport, 0).unwrap();
    let lines = vec![seg("short"), seg(&"x".repeat(25)), seg(&"y".repeat(25)), seg("end")];
    world.view.receive_lines(source(run), 0, lines);
    world.view.frame(viewport, 0).unwrap();
    // 1 + 3 + 3 rows above line 3, as `output_rows` lays them out.
    assert_eq!(world.view.output_row_of(cell, source(run), 3), Some(7));
    assert!(matches!(world.view.output_rows(cell, 7..8)[..], [OutputRow::Text { .. }]));
    assert_eq!(world.view.output_row_of(cell, source(run), 4), None, "not a line it holds");
    assert_eq!(world.view.output_row_of(cell, OutputSource::Run(RunId::new()), 0), None);
}

/// The line a row shows is the inverse of the row a line starts at, the "hidden lines" row
/// (the first line of the tail) and the "earlier output removed" row (the first kept line)
/// included; a row past the end is the last line.
#[test]
fn the_line_at_a_row_is_the_inverse_of_the_row_of_a_line() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 5_000, 10);
    let at = |world: &World, row: u64| world.view.line_at_row(cell, row);
    assert_eq!(at(&world, 0), Some((source(run), 0)));
    assert_eq!(at(&world, 49), Some((source(run), 49)));
    assert_eq!(at(&world, 50), Some((source(run), 4_950)), "the hidden lines row");
    assert_eq!(at(&world, 100), Some((source(run), 4_999)));
    assert_eq!(at(&world, 500), Some((source(run), 4_999)), "past the end");
    for line in [0, 49, 4_950, 4_999] {
        let row = world.view.output_row_of(cell, source(run), line).unwrap();
        assert_eq!(at(&world, row), Some((source(run), line)), "line {line}");
    }
    let delta = world.daemon.remove_output(source(run), 1_000).unwrap();
    world.push(&delta);
    assert_eq!(at(&world, 0), Some((source(run), 1_000)), "the removed row");
    assert_eq!(at(&world, 1), Some((source(run), 1_000)));
}

#[test]
fn only_the_lines_of_a_tall_cell_that_are_visible_are_asked_for() {
    let config = ViewConfig {
        fetch_margin_lines: 2,
        collapse_after_lines: 100_000,
        ..ViewConfig::default()
    };
    let mut world = World::new(10, config);
    let (cell, run) = world.command();
    world.grow(run, 1_000, 10);
    let viewport = world.view.add_viewport(100, ScrollAnchor::default(), false);
    world.view.scroll_to_offset(viewport, 15 + 500 * ROW);
    let frame = world.view.frame(viewport, 0).unwrap();
    assert_eq!(frame.visible.cells.len(), 1);
    assert_eq!(frame.visible.cells[0].id, cell);
    // The viewport shows rows 500..510 of the output, plus two lines of margin.
    assert_eq!(
        frame.fetch,
        vec![LineRequest { source: source(run), first_line: 498, max_lines: 14 }]
    );
}

/// A pane that follows a finished output whose lines wrap shows its last line (spec §8.2
/// "Follow mode"), although only the lines near its end are ever fetched: the rows counted so
/// far correct the cell's estimate, so its last rows are its last lines.
#[test]
fn a_followed_output_whose_lines_wrap_ends_with_its_last_line() {
    let config = ViewConfig { fetch_margin_lines: 2, ..ViewConfig::default() };
    let mut world = World::new(10, config);
    let (cell, run) = world.command();
    // 200 lines of 25 cells each: 3 rows apiece at 10 columns.
    world.grow(run, 200, 25);
    world.finish(run);
    let viewport = world.view.add_viewport(10 * ROW, ScrollAnchor::default(), true);
    let line = |n: u64| seg(&format!("{n:>25}"));
    let mut asked = 0;
    for _ in 0..10 {
        let frame = world.view.frame(viewport, 0).unwrap();
        for fetch in frame.fetch {
            asked += u64::from(fetch.max_lines);
            let lines = (fetch.first_line..fetch.first_line + u64::from(fetch.max_lines)).map(line);
            world.view.receive_lines(fetch.source, fetch.first_line, lines.collect());
        }
    }
    assert!(asked < 50, "only lines near the end are fetched, not {asked}");
    let frame = world.view.frame(viewport, 0).unwrap();
    let shown = frame.visible.cells.iter().find(|c| c.id == cell).expect("the cell is in view");
    let chrome = CHROME + ROW;
    let rows = shown.span.start.saturating_sub(chrome) / ROW
        ..shown.span.end.saturating_sub(chrome).div_ceil(ROW);
    let texts: Vec<String> = world
        .view
        .output_rows(cell, rows)
        .iter()
        .map(|row| match row {
            OutputRow::Text { line, .. } => line.text().trim().to_owned(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(texts.last().map(String::as_str), Some("199"), "{texts:?}");
    assert!(world.view.viewport(viewport).unwrap().follow_output);
    assert!(!world.height(cell).1, "not every line is counted");
}

#[test]
fn requests_are_split_at_the_most_lines_per_request() {
    let config = ViewConfig { max_fetch_lines: 8, fetch_margin_lines: 0, ..ViewConfig::default() };
    let mut world = World::new(10, config);
    let (_, run) = world.command();
    world.grow(run, 20, 10);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    let fetch = world.view.frame(viewport, 0).unwrap().fetch;
    let asked: Vec<(u64, u32)> = fetch.iter().map(|r| (r.first_line, r.max_lines)).collect();
    assert_eq!(asked, vec![(0, 8), (8, 8), (16, 4)]);
}

#[test]
fn running_cells_in_view_are_live_and_finished_ones_are_not() {
    let mut world = World::standard();
    let (_, first) = world.command();
    let (_, second) = world.command();
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    let mut live = world.view.frame(viewport, 0).unwrap().live_runs;
    live.sort();
    let mut both = vec![first, second];
    both.sort();
    assert_eq!(live, both);
    world.finish(first);
    assert_eq!(world.view.frame(viewport, 0).unwrap().live_runs, vec![second]);
}

#[test]
fn live_runs_that_are_scrolled_out_of_view_are_not_listed() {
    let mut world = World::standard();
    let (top, _) = world.command();
    for _ in 0..30 {
        let (_, run) = world.command();
        world.finish(run);
    }
    let viewport = world.view.add_viewport(30, ScrollAnchor::default(), true);
    let frame = world.view.frame(viewport, 0).unwrap();
    assert!(frame.live_runs.is_empty());
    assert!(frame.visible.cells.iter().all(|c| c.id != top));
}

// ---- collapse (spec §3.4) --------------------------------------------------------------

#[test]
fn output_beyond_the_limit_shows_its_head_and_tail_until_expanded() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 5_000, 10);
    assert!(world.view.is_collapsed(cell));
    // 50 head rows, 50 tail rows, one row for the hidden lines.
    assert_eq!(world.height(cell), (15 + 101 * ROW, false));
    let viewport = world.view.add_viewport(100_000, ScrollAnchor::default(), true);
    let frame = world.view.frame(viewport, 0).unwrap();
    let asked: Vec<(u64, u32)> = frame.fetch.iter().map(|r| (r.first_line, r.max_lines)).collect();
    assert_eq!(asked, vec![(0, 50), (4_950, 50)]);

    world.view.receive_lines(source(run), 0, numbered(0..50));
    world.view.receive_lines(source(run), 4_950, numbered(4_950..5_000));
    world.view.frame(viewport, 0).unwrap();
    assert_eq!(world.height(cell), (15 + 101 * ROW, true));

    let rows = world.view.output_rows(cell, 0..101);
    assert_eq!(rows.len(), 101);
    assert!(matches!(rows[49], OutputRow::Text { .. }));
    assert_eq!(rows[50], OutputRow::Hidden { lines: 4_900 });
    let OutputRow::Text { line, .. } = &rows[100] else { panic!("tail row") };
    assert_eq!(line.text(), "line 4999");

    world.view.set_expanded(cell, true);
    assert!(!world.view.is_collapsed(cell));
    assert_eq!(world.height(cell), (15 + 5_000 * ROW, false));
}

#[test]
fn output_at_the_limit_is_not_collapsed() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 2_000, 10);
    assert!(!world.view.is_collapsed(cell));
    world.grow(run, 2_001, 10);
    assert!(world.view.is_collapsed(cell));
}

// ---- output rows -----------------------------------------------------------------------

#[test]
fn output_rows_wrap_at_the_panes_width_and_mark_missing_lines_pending() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 3, 25);
    world.view.receive_lines(source(run), 0, vec![seg("hello"), seg(&"x".repeat(25))]);
    let rows = world.view.output_rows(cell, 0..10);
    // "hello", the 25-cell line as 10 + 10 + 5, then line 2 which is not here yet.
    assert_eq!(rows.len(), 5);
    let widths: Vec<u32> = rows
        .iter()
        .map(|row| match row {
            OutputRow::Text { span, .. } => span.cells,
            other => panic!("expected text, got {other:?}"),
        })
        .take(4)
        .collect();
    assert_eq!(widths, vec![5, 10, 10, 5]);
    assert_eq!(rows[4], OutputRow::Pending);
}

#[test]
fn output_rows_start_inside_a_wrapped_line() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 2, 25);
    world.view.receive_lines(source(run), 0, vec![seg(&"x".repeat(25)), seg("tail")]);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.frame(viewport, 0).unwrap(); // counts the lines
    let rows = world.view.output_rows(cell, 2..4);
    let cells: Vec<u32> = rows
        .iter()
        .map(|row| match row {
            OutputRow::Text { span, .. } => span.cells,
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    // The last row of the 25-cell line, then "tail".
    assert_eq!(cells, vec![5, 4]);
}

#[test]
fn removed_lines_show_a_notice_and_leave_the_cache() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 10, 10);
    world.view.receive_lines(source(run), 0, numbered(0..10));
    assert!(world.view.cache().contains(source(run), 2));
    let delta = world.daemon.remove_output(source(run), 4).unwrap();
    world.push(&delta);
    assert!(!world.view.cache().contains(source(run), 2));
    assert!(world.view.cache().contains(source(run), 4));
    let rows = world.view.output_rows(cell, 0..3);
    assert_eq!(rows[0], OutputRow::Removed);
    let OutputRow::Text { line, .. } = &rows[1] else { panic!("first kept line") };
    assert_eq!(line.text(), "line 4");
}

// ---- layout changes --------------------------------------------------------------------

#[test]
fn a_new_width_forgets_measurements_and_row_counts() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 2, 25);
    world.view.receive_lines(source(run), 0, vec![seg(&"x".repeat(25)), seg("tail")]);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.frame(viewport, 0).unwrap();
    assert_eq!(world.height(cell), (15 + 4 * ROW, true));
    world.view.set_layout(layout(25));
    // Re-estimated at the new width, not measured.
    assert_eq!(world.height(cell), (15 + 2 * ROW, false));
    world.view.frame(viewport, 0).unwrap();
    assert_eq!(world.height(cell), (15 + 2 * ROW, true));
}

#[test]
fn a_pane_can_report_its_own_measured_height() {
    let mut world = World::standard();
    let (cell, _) = world.command();
    let revision = world.view.index().info(cell).unwrap().revision;
    assert!(world.view.set_measured(cell, revision, 77));
    assert_eq!(world.height(cell), (77, true));
    // A stale revision is ignored.
    assert!(!world.view.set_measured(cell, revision + 5, 99));
}

// ---- cache and cleanup ------------------------------------------------------------------

#[test]
fn the_line_cache_stays_inside_its_budget() {
    let config = ViewConfig { line_cache_bytes: 2_000, ..ViewConfig::default() };
    let mut world = World::new(10, config);
    let (_, run) = world.command();
    world.grow(run, 1_000, 10);
    for first in (0..1_000).step_by(100) {
        world.view.receive_lines(source(run), first, numbered(first..first + 100));
        assert!(world.view.cache().bytes() <= 2_000);
    }
    assert!(world.view.cache().len() < 100);
}

#[test]
fn deleting_a_cell_drops_its_lines() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 10, 10);
    world.view.receive_lines(source(run), 0, numbered(0..10));
    world.finish(run);
    let revision = world.daemon.cell(cell).unwrap().revision;
    let delta = world.daemon.delete_cell(cell, revision).unwrap();
    world.push(&delta);
    assert!(world.view.cache().is_empty());
    assert_eq!(world.view.index().len(), 0);
}

// ---- resubscription ---------------------------------------------------------------------

#[test]
fn a_gap_resumes_after_the_held_sequence_number() {
    let mut world = World::standard();
    let (_, run) = world.command(); // seq 2
    let missed = world.daemon.grow_output(source(run), size(3, 3)).unwrap();
    let ahead = world.daemon.grow_output(source(run), size(5, 5)).unwrap();
    assert_eq!(world.view.apply_delta(&ahead), Err(SyncError::Gap { expected: 3, got: 4 }));
    assert_eq!(world.view.sync_state(), SyncState::Stale);
    // The old document stays on screen while resubscribing.
    assert_eq!(world.view.index().len(), 1);
    assert_eq!(world.view.begin_subscribe(), Some(2));
    world.view.on_subscribed(false, 4);
    world.push(&missed);
    world.push(&ahead);
    assert_eq!(world.view.sync_state(), SyncState::Live);
    assert_eq!(world.view.document(), Some(&world.daemon));
}

#[test]
fn a_new_daemon_instance_drops_the_document_and_the_cache() {
    let mut world = World::standard();
    assert!(!world.view.bind_instance([1; 16]));
    let (_, run) = world.command();
    world.grow(run, 10, 10);
    world.view.receive_lines(source(run), 0, numbered(0..10));
    assert!(world.view.bind_instance([2; 16]));
    assert_eq!(world.view.sync_state(), SyncState::Stale);
    assert!(world.view.document().is_none());
    assert!(world.view.cache().is_empty());
    assert_eq!(world.view.index().len(), 0);
    assert_eq!(world.view.begin_subscribe(), None);
}

#[test]
fn a_viewport_following_the_end_keeps_following_as_cells_arrive() {
    let mut world = World::standard();
    let viewport = world.view.add_viewport(50, ScrollAnchor::default(), true);
    for _ in 0..10 {
        world.command();
    }
    let view = &world.view;
    assert!(view.viewport(viewport).unwrap().is_at_end(view.index()));
    assert_eq!(
        view.viewport(viewport).unwrap().top(view.index()),
        view.index().total_height() - 50
    );
}

// ---- markers, hidden output, extra rows ---------------------------------------------------

fn part(text: &str) -> LogicalLine {
    LogicalLine::segment(StyledText::plain(text).unwrap(), 0, true)
}

#[test]
fn a_cleared_marker_ends_the_line_in_progress_and_takes_a_row_of_its_own() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 4, 10);
    // "abcd" continues, but the marker after it ends the logical line (spec §5.3).
    let lines = vec![part("abcd"), LogicalLine::cleared(), part("ef"), seg("gh")];
    world.view.receive_lines(source(run), 0, lines);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.frame(viewport, 0).unwrap();
    // "abcd", the marker, "efgh": three rows.
    assert_eq!(world.height(cell), (15 + 3 * ROW, true));
    let rows = world.view.output_rows(cell, 0..10);
    let shown: Vec<String> = rows
        .iter()
        .map(|row| match row {
            OutputRow::Text { line, span } => line.row(span).text.to_owned(),
            OutputRow::Cleared => "--".to_owned(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(shown, ["abcd", "--", "efgh"]);
    // A window that starts at the marker starts with it.
    assert_eq!(world.view.output_rows(cell, 1..2), vec![OutputRow::Cleared]);
}

#[test]
fn hidden_output_takes_no_rows_and_is_not_fetched() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 10, 10);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.receive_lines(source(run), 0, numbered(0..10));
    world.view.frame(viewport, 0).unwrap();
    assert_eq!(world.height(cell), (15 + 10 * ROW, true));

    world.view.set_output_hidden(cell, true);
    assert!(world.view.is_output_hidden(cell));
    assert_eq!(world.height(cell), (15, true));
    assert!(world.view.output_rows(cell, 0..10).is_empty());
    // More output arrives while hidden: nothing is asked for.
    world.grow(run, 20, 10);
    assert!(world.view.frame(viewport, 0).unwrap().fetch.is_empty());
    assert_eq!(world.height(cell), (15, true));

    // Shown again: the new lines are asked for, the counted ones are kept.
    world.view.set_output_hidden(cell, false);
    let frame = world.view.frame(viewport, 0).unwrap();
    assert_eq!(frame.fetch.len(), 1);
    assert_eq!(frame.fetch[0].first_line, 10);
}

#[test]
fn kernel_startup_output_starts_hidden() {
    let mut world = World::standard();
    let startup = CellId::new();
    let output = OutputCell {
        kernel_session: KernelSessionId::new(),
        started_at: Timestamp(5),
        output: size(3, 10),
        sealed: true,
    };
    let appended =
        world.daemon.append_notice(startup, SystemNotice::StartupOutput(output)).unwrap();
    world.push(&appended);
    assert!(world.view.is_output_hidden(startup));
    assert_eq!(world.height(startup), (CHROME, false));
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    assert!(world.view.frame(viewport, 0).unwrap().fetch.is_empty());

    world.view.set_output_hidden(startup, false);
    let frame = world.view.frame(viewport, 0).unwrap();
    assert_eq!(frame.fetch.len(), 1);

    // A view configured otherwise shows it.
    let config = ViewConfig { hide_startup_output: false, ..ViewConfig::default() };
    let mut other = World::new(10, config);
    let appended =
        other.daemon.append_notice(startup, SystemNotice::StartupOutput(output)).unwrap();
    other.push(&appended);
    assert!(!other.view.is_output_hidden(startup));
}

#[test]
fn extra_rows_add_to_the_height_and_keep_it_measured() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 2, 10);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.receive_lines(source(run), 0, numbered(0..2));
    world.view.frame(viewport, 0).unwrap();
    assert_eq!(world.height(cell), (15 + 2 * ROW, true));

    world.view.set_extra_rows(cell, 5);
    assert_eq!(world.view.extra_rows(cell), 5);
    assert_eq!(world.height(cell), (15 + 7 * ROW, true));
    // Output rows end where the output ends; the extra rows are the caller's.
    assert_eq!(world.view.output_rows(cell, 0..7).len(), 2);
    let frame = world.view.frame(viewport, 0).unwrap();
    assert!(frame.fetch.is_empty());
    assert_eq!(world.height(cell), (15 + 7 * ROW, true));

    // An estimate counts them too.
    world.grow(run, 4, 10);
    assert_eq!(world.height(cell), (15 + (4 + 5) * ROW, false));

    world.view.set_extra_rows(cell, 0);
    assert_eq!(world.height(cell).0, 15 + 4 * ROW);
}

/// Spec §9.1, §9.3: the rows of a cell's typed output items and recognized view are below its
/// output and its extra rows, count in its height (measured or estimated), need no lines, and
/// stay when the output is hidden by the alternative view.
#[test]
fn item_rows_add_to_the_height_below_the_extra_rows() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 2, 10);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    world.view.receive_lines(source(run), 0, numbered(0..2));
    world.view.frame(viewport, 0).unwrap();
    assert_eq!(world.height(cell), (15 + 2 * ROW, true));

    world.view.set_extra_rows(cell, 3);
    world.view.set_item_rows(cell, 4);
    assert_eq!(world.view.item_rows(cell), 4);
    assert_eq!(world.height(cell), (15 + 9 * ROW, true));
    assert_eq!(world.view.output_rows(cell, 0..9).len(), 2, "the item rows need no lines");
    let frame = world.view.frame(viewport, 0).unwrap();
    assert!(frame.fetch.is_empty());
    assert_eq!(world.height(cell), (15 + 9 * ROW, true));

    // An estimate counts them, and a hidden output keeps them.
    world.grow(run, 4, 10);
    assert_eq!(world.height(cell), (15 + (4 + 7) * ROW, false));
    world.view.set_output_hidden(cell, true);
    assert_eq!(world.height(cell).0, 15 + 7 * ROW);
    world.view.set_output_hidden(cell, false);

    // A replaced output (a rendered view in its place) takes no rows and is not fetched, and is
    // not hidden.
    world.view.set_output_replaced(cell, true);
    assert!(world.view.is_output_replaced(cell) && !world.view.is_output_hidden(cell));
    assert_eq!(world.height(cell).0, 15 + 7 * ROW);
    assert!(world.view.output_rows(cell, 0..9).is_empty());
    assert!(world.view.frame(viewport, 0).unwrap().fetch.is_empty());
    world.view.set_output_replaced(cell, false);
    assert_eq!(world.height(cell).0, 15 + (4 + 7) * ROW);

    world.view.set_item_rows(cell, 0);
    world.view.set_extra_rows(cell, 0);
    assert_eq!(world.height(cell).0, 15 + 4 * ROW);

    // A deleted cell's rows are forgotten.
    world.view.set_item_rows(cell, 2);
    world.finish(run);
    let revision = world.daemon.cell(cell).unwrap().revision;
    let deleted = world.daemon.delete_cell(cell, revision).unwrap();
    world.push(&deleted);
    assert_eq!(world.view.item_rows(cell), 0);
}

#[test]
fn lines_asked_by_a_frame_are_in_flight_until_they_arrive_or_fail() {
    let mut world = World::standard();
    let (_, run) = world.command();
    world.grow(run, 3, 10);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), true);
    assert!(!world.view.in_flight(source(run)));
    let frame = world.view.frame(viewport, 0).unwrap();
    assert_eq!(frame.fetch.len(), 1);
    assert!(world.view.in_flight(source(run)));
    world.view.fetch_failed(source(run), 0);
    assert!(!world.view.in_flight(source(run)));
    world.view.frame(viewport, 0).unwrap();
    world.view.receive_lines(source(run), 0, numbered(0..3));
    assert!(!world.view.in_flight(source(run)));
}

#[test]
fn settings_of_deleted_cells_are_dropped() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.view.set_output_hidden(cell, true);
    world.view.set_extra_rows(cell, 3);
    world.finish(run);
    let revision = world.daemon.cell(cell).unwrap().revision;
    let deleted = world.daemon.delete_cell(cell, revision).unwrap();
    world.push(&deleted);
    assert!(!world.view.is_output_hidden(cell));
    assert_eq!(world.view.extra_rows(cell), 0);
}

// ---- run history and rows of the chrome (spec §3.6, §3.7) --------------------------------------

/// Spec §3.6: an earlier run of a cell is shown in its place, with its own output fetched like
/// any other; `None` shows the latest run again.
#[test]
fn a_cell_shows_an_earlier_run_in_place_of_its_latest() {
    let mut world = World::standard();
    let (cell, first) = world.command();
    world.grow(first, 3, 5);
    world.finish(first);
    // Run again: a second run of the same cell, with one line.
    let second = RunId::new();
    let revision = world.daemon.cell(cell).unwrap().revision;
    let kernel = world.daemon.run(first).unwrap().kernel_session;
    let queued = world.daemon.run_cell(cell, revision, second, kernel, RunOrigin::User).unwrap();
    world.push(&queued);
    let started = world.daemon.start_run(second, 2, Timestamp(2), None, true, 0).unwrap();
    world.push(&started);
    world.grow(second, 1, 5);
    world.finish(second);
    assert_eq!(world.height(cell).0, 15 + ROW);
    let viewport = world.view.add_viewport(1_000, ScrollAnchor::default(), false);
    let frame = world.view.frame(viewport, 0).unwrap();
    let asked: Vec<OutputSource> = frame.fetch.iter().map(|fetch| fetch.source).collect();
    assert_eq!(asked, [source(second)]);

    world.view.set_shown_run(cell, Some(first));
    assert_eq!(world.view.shown_run(cell), Some(first));
    assert_eq!(world.height(cell).0, 15 + 3 * ROW);
    let frame = world.view.frame(viewport, 0).unwrap();
    let asked: Vec<OutputSource> = frame.fetch.iter().map(|fetch| fetch.source).collect();
    assert_eq!(asked, [source(first)]);
    world.view.receive_lines(source(first), 0, numbered(0..3));
    let rows = world.view.output_rows(cell, 0..3);
    assert!(
        matches!(&rows[0], OutputRow::Text { line, .. } if line.text() == "line 0"),
        "{rows:?}"
    );

    world.view.set_shown_run(cell, None);
    assert_eq!(world.view.shown_run(cell), None);
    assert_eq!(world.height(cell).0, 15 + ROW);
    // A run that is not the cell's is not shown.
    world.view.set_shown_run(cell, Some(RunId::new()));
    assert_eq!(world.view.shown_run(cell), None);
    assert_eq!(world.height(cell).0, 15 + ROW);
}

/// Rows a pane draws in a cell's chrome (its runs, rendered Markdown) are counted above the
/// output, in command and Markdown cells alike.
#[test]
fn header_rows_are_counted_with_the_chrome() {
    let mut world = World::standard();
    let (cell, run) = world.command();
    world.grow(run, 2, 5);
    assert_eq!(world.height(cell).0, 15 + 2 * ROW);
    world.view.set_header_rows(cell, 3);
    assert_eq!(world.view.header_rows(cell), 3);
    assert_eq!(world.height(cell).0, 15 + 3 * ROW + 2 * ROW);
    world.view.set_header_rows(cell, 0);
    assert_eq!(world.height(cell).0, 15 + 2 * ROW);

    let note = CellId::new();
    let inserted =
        world.daemon.insert_cell(note, None, NewCell::Markdown("# a\nb".into())).unwrap();
    world.push(&inserted);
    assert_eq!(world.height(note).0, CHROME + 2 * ROW);
    world.view.set_header_rows(note, 4);
    assert_eq!(world.height(note).0, CHROME + 6 * ROW);
    // Deleting the cell forgets them.
    let revision = world.daemon.cell(note).unwrap().revision;
    let deleted = world.daemon.delete_cell(note, revision).unwrap();
    world.push(&deleted);
    assert_eq!(world.view.header_rows(note), 0);
}
