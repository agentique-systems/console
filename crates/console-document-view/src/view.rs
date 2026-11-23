//! The per-surface document view: the replica, the height index, the viewports, and the cache
//! of fetched lines, tied together so that the notebook view only draws (spec §8.2).
//!
//! ```text
//! snapshot pages, deltas ─▶ DocumentModel ─▶ HeightIndex ─▶ Viewport ─▶ Frame
//!                                                                         ├─ visible cells
//! fetch_output replies ──▶ LineCache ─▶ rows at the pane's width ◀────────┤  live runs to subscribe
//!                                                                         └─ line ranges to fetch
//! ```
//!
//! # What a cell shows
//!
//! - **Command cell:** its text, then the output of its latest run. Earlier runs are reached
//!   through the run history, not drawn in the cell (spec §3.6).
//! - **Output cell** and **startup output:** the output addressed by the cell (spec §7.4).
//! - Everything else (Markdown, notices) has no output and is laid out by the caller.
//!
//! A cell's height is `chrome + rows × row_height`. `chrome` is the caller's per-cell constant
//! plus one row per line of the cell's own text. Until the output lines are fetched, `rows` is
//! estimated from the output's line count and longest line ([`CellEstimate::for_output`]);
//! once every line the cell shows is cached, the rows are counted by wrapping each logical line
//! at the pane's width with `console-text`, and the height is recorded as measured. A pane that
//! lays a cell out differently reports its own height with [`DocumentView::set_measured`].
//!
//! Two per-cell settings change what a cell shows: [`DocumentView::set_output_hidden`] hides
//! its output (it takes no rows and its lines are not fetched; kernel startup output starts
//! hidden, spec §4.4 item 7), and [`DocumentView::set_extra_rows`] adds rows the pane draws
//! below the output, such as a running run's live screen (spec §3.5).
//! [`DocumentView::set_item_rows`] adds the rows of the typed output items and the recognized
//! view the pane draws below those (spec §9.1, §9.3): they are part of the cell's height, so
//! scrolling and find place everything after them correctly, and they need no lines.
//!
//! # Logical lines and markers
//!
//! Segments with `continues` are joined into one logical line (spec §7.4 kind 2). A "cleared
//! here" marker ([`LineKind::Cleared`](console_domain::output::LineKind::Cleared), spec §5.3) is a row of its own
//! ([`OutputRow::Cleared`]), and it ends a logical line in progress even when the segment
//! before it has `continues`.
//!
//! # Collapse (spec §3.4)
//!
//! Output of more than [`ViewConfig::collapse_after_lines`] lines shows only its head and its
//! tail and one "hidden lines" row between them, until [`DocumentView::set_expanded`] shows all
//! of it. Search, copy, and export are not affected: they fetch lines themselves.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use console_domain::document::{Cell, CellKind, Delta, Document, DocumentChange, SystemNotice};
use console_domain::ids::{CellId, RunId};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::RunStatus;
use console_protocol::client::pb;
use console_text::{Line, RowSpan};

use crate::cache::{DEFAULT_LINE_CACHE_BYTES, LineCache};
use crate::collapse::collapsed_lines;
use crate::height_index::{CellEstimate, HeightIndex, LayoutKey};
use crate::model::{Applied, DaemonInstance, DocumentModel, SyncError, SyncState};
use crate::ranges::RangeSet;
use crate::rows::{Joined, RowMap, join};
use crate::viewport::{ScrollAnchor, Viewport, VisibleRange};

/// Limits of a view; every value is tunable (spec §3.4, §10.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewConfig {
    /// Budget of the fetched-lines cache in bytes (spec §10.3: 64 MB per window).
    pub line_cache_bytes: usize,
    /// Output of more lines than this is collapsed (spec §3.4: 2,000).
    pub collapse_after_lines: u64,
    /// Lines shown at the start of a collapsed output.
    pub collapse_head_lines: u64,
    /// Lines shown at the end of a collapsed output.
    pub collapse_tail_lines: u64,
    /// Lines fetched beyond the visible ones on each side.
    pub fetch_margin_lines: u64,
    /// Most lines asked for in one request.
    pub max_fetch_lines: u32,
    /// Kernel startup output starts hidden (spec §4.4 item 7: "collapsed").
    pub hide_startup_output: bool,
}

impl Default for ViewConfig {
    fn default() -> Self {
        Self {
            line_cache_bytes: DEFAULT_LINE_CACHE_BYTES,
            collapse_after_lines: 2_000,
            collapse_head_lines: 50,
            collapse_tail_lines: 50,
            fetch_margin_lines: 32,
            max_fetch_lines: 256,
            hide_startup_output: true,
        }
    }
}

/// What the layout is measured in: the pane's width and the font, in layout units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Width of the text area in terminal columns.
    pub width_cols: u32,
    /// Opaque identifier of the font metrics; measured heights are valid for one value.
    pub metrics: u64,
    /// Height of one text row.
    pub row_height: u64,
    /// Height of a cell's fixed parts (header, padding), not counting its own text lines.
    pub cell_chrome: u64,
}

impl Layout {
    fn key(&self) -> LayoutKey {
        LayoutKey { width_cols: self.width_cols, metrics: self.metrics }
    }
}

/// Names a viewport (a pane's scroll state) held by a [`DocumentView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ViewportId(u64);

/// Lines to ask the daemon for (`fetch_output`, spec §7.4 kind 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineRequest {
    /// The stream.
    pub source: OutputSource,
    /// First line index.
    pub first_line: u64,
    /// Most lines to return.
    pub max_lines: u32,
}

/// What one pane needs for one frame ([`DocumentView::frame`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The cells and rows to lay out.
    pub visible: VisibleRange,
    /// Runs that are running in a visible cell: subscribe to their screens (spec §7.4 kind 3).
    pub live_runs: Vec<RunId>,
    /// Lines to fetch. Each request is recorded as in flight; the next frame does not repeat
    /// it until [`DocumentView::receive_lines`] or [`DocumentView::fetch_failed`].
    pub fetch: Vec<LineRequest>,
}

/// One row of a cell's output ([`DocumentView::output_rows`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputRow {
    /// "Earlier output removed by retention" (spec §10.3).
    Removed,
    /// The lines hidden by collapse, with the "show all" control (spec §3.4).
    Hidden {
        /// Number of hidden lines.
        lines: u64,
    },
    /// A line that is being fetched; it takes one row until it arrives.
    Pending,
    /// "Cleared here": the program erased the display or the scrollback at this point of its
    /// output (spec §5.3). A separator; copy and search skip it.
    Cleared,
    /// A row of a wrapped logical line.
    Text {
        /// The whole logical line the row belongs to (shared by its rows).
        line: Arc<Line>,
        /// Which part of the line this row is; `line.row(&span)` has its text, styles, links.
        span: RowSpan,
    },
}

/// A cell's output as the view sees it.
struct Display {
    cell: CellId,
    source: Option<OutputSource>,
    size: OutputSize,
    run: Option<(RunId, RunStatus)>,
    text_lines: u64,
}

/// How a cell's output is laid out.
struct Shape {
    /// Kept lines: `first_line..lines`.
    kept: Range<u64>,
    /// Head and tail as absolute line ranges when collapsed.
    collapsed: Option<(Range<u64>, Range<u64>)>,
    /// 1 when a "removed" row precedes the output.
    notice: u64,
}

fn display_of(document: &Document, cell: &Cell, shown: &HashMap<CellId, RunId>) -> Display {
    let from_cell = |output: &console_domain::document::OutputCell| Display {
        cell: cell.id,
        source: Some(OutputSource::Cell(cell.id)),
        size: output.output,
        run: None,
        text_lines: 0,
    };
    match &cell.kind {
        CellKind::Command(command) => {
            // The run the caller shows in its place, else the latest (spec §3.6 run history).
            let run = shown
                .get(&cell.id)
                .filter(|run| command.runs.contains(*run))
                .or_else(|| command.runs.last())
                .and_then(|id| document.run(*id));
            Display {
                cell: cell.id,
                source: run.map(|run| OutputSource::Run(run.id)),
                size: run.map(|run| run.output).unwrap_or_default(),
                run: run.map(|run| (run.id, run.status)),
                text_lines: command.text.lines().count().max(1) as u64,
            }
        }
        CellKind::Markdown { source } => Display {
            cell: cell.id,
            source: None,
            size: OutputSize::default(),
            run: None,
            text_lines: source.lines().count().max(1) as u64,
        },
        CellKind::Output(output) => from_cell(output),
        CellKind::System(SystemNotice::StartupOutput(output)) => from_cell(output),
        CellKind::System(_) => Display {
            cell: cell.id,
            source: None,
            size: OutputSize::default(),
            run: None,
            text_lines: 1,
        },
    }
}

/// The documents, indexes, and caches of one surface, shared by all panes showing it.
pub struct DocumentView {
    config: ViewConfig,
    layout: Layout,
    model: DocumentModel,
    index: HeightIndex,
    cache: LineCache,
    rows: HashMap<OutputSource, RowMap>,
    /// Lines below this index were removed (retention); the cache and rows were pruned to it.
    kept_from: HashMap<OutputSource, u64>,
    inflight: HashMap<OutputSource, RangeSet>,
    expanded: HashSet<CellId>,
    /// The caller's choice to hide a cell's output, or to show it; absent: the default.
    hidden: HashMap<CellId, bool>,
    /// Rows the caller draws below a cell's output.
    extra_rows: HashMap<CellId, u64>,
    /// Rows the caller draws below those for the cell's typed output items (spec §9.1).
    item_rows: HashMap<CellId, u64>,
    /// Cells whose output the caller replaces with a rendered view (spec §9.3).
    replaced: HashSet<CellId>,
    /// Rows the caller draws in a cell's chrome besides its own text.
    header_rows: HashMap<CellId, u64>,
    /// The run a command cell shows in place of its latest one.
    shown: HashMap<CellId, RunId>,
    viewports: BTreeMap<ViewportId, Viewport>,
    next_viewport: u64,
    /// Where each cell is in the document's order, so that a lookup by ID costs the same in a
    /// document of 10,000 cells as in one of ten (spec §19.2 Spike S: no per-frame work
    /// proportional to history). Kept in step with every delta and snapshot.
    positions: HashMap<CellId, usize>,
    /// The runs whose status is `Running`, kept in step the same way.
    running: BTreeSet<RunId>,
}

impl DocumentView {
    /// An empty view.
    #[must_use]
    pub fn new(config: ViewConfig, layout: Layout) -> Self {
        Self {
            cache: LineCache::new(config.line_cache_bytes),
            index: HeightIndex::new(layout.row_height, layout.key()),
            config,
            layout,
            model: DocumentModel::new(),
            rows: HashMap::new(),
            kept_from: HashMap::new(),
            inflight: HashMap::new(),
            expanded: HashSet::new(),
            hidden: HashMap::new(),
            extra_rows: HashMap::new(),
            item_rows: HashMap::new(),
            replaced: HashSet::new(),
            header_rows: HashMap::new(),
            shown: HashMap::new(),
            viewports: BTreeMap::new(),
            next_viewport: 0,
            positions: HashMap::new(),
            running: BTreeSet::new(),
        }
    }

    // ---- synchronization (spec §7.4 kind 1) ------------------------------------------

    /// The replica and its state.
    #[must_use]
    pub fn model(&self) -> &DocumentModel {
        &self.model
    }

    /// The synchronization state.
    #[must_use]
    pub fn sync_state(&self) -> SyncState {
        self.model.state()
    }

    /// The replicated document.
    #[must_use]
    pub fn document(&self) -> Option<&Document> {
        self.model.document()
    }

    /// A cell of the document by ID, in constant time (`Document::cell` searches the cells in
    /// order).
    #[must_use]
    pub fn cell(&self, id: CellId) -> Option<&Cell> {
        cell_in(self.model.document()?, &self.positions, id)
    }

    /// The runs of the document whose status is `Running` (spec §3.6: at most one per kernel
    /// session), without a pass over every run.
    #[must_use]
    pub fn running_runs(&self) -> &BTreeSet<RunId> {
        &self.running
    }

    /// Records the daemon instance of the connection. A different instance than before drops
    /// the document and every cache and returns true: subscribe again.
    pub fn bind_instance(&mut self, instance: DaemonInstance) -> bool {
        if !self.model.bind_instance(instance) {
            return false;
        }
        self.cache.clear();
        self.rows.clear();
        self.kept_from.clear();
        self.inflight.clear();
        self.expanded.clear();
        self.extra_rows.clear();
        self.item_rows.clear();
        self.replaced.clear();
        self.rebuild_index();
        true
    }

    /// Call when sending `subscribe_document`; returns its `resume_after`.
    pub fn begin_subscribe(&mut self) -> Option<u64> {
        let resume = self.model.begin_subscribe();
        if resume.is_none() {
            self.rebuild_index();
        }
        resume
    }

    /// The daemon's `document_subscribed` answer.
    pub fn on_subscribed(&mut self, snapshot: bool, seq: u64) {
        self.model.on_subscribed(snapshot, seq);
    }

    /// The daemon ended the subscription; the next [`begin_subscribe`](Self::begin_subscribe)
    /// resumes.
    pub fn on_unsubscribed(&mut self) {
        self.model.on_unsubscribed();
    }

    /// Adds a snapshot page; the last one replaces the document. Returns true then.
    pub fn push_snapshot_page(
        &mut self,
        page: pb::DocumentSnapshotPage,
    ) -> Result<bool, SyncError> {
        let result = self.model.push_page(page);
        if matches!(result, Ok(true) | Err(_)) {
            self.rebuild_index();
        }
        result
    }

    /// Installs a complete snapshot, replacing the document.
    pub fn install_snapshot(&mut self, document: Document) {
        self.model.install(document);
        self.rebuild_index();
    }

    /// Applies the next delta of the document and updates the height index and the viewports.
    ///
    /// On a gap the document is kept and [`sync_state`](Self::sync_state) is
    /// [`SyncState::Stale`]; subscribe again with the returned resume point from
    /// [`begin_subscribe`](Self::begin_subscribe). On any other error the document is dropped.
    pub fn apply_delta(&mut self, delta: &Delta) -> Result<Applied, SyncError> {
        // What the delta deletes is gone from the document afterwards: note it now.
        let mut gone: Vec<OutputSource> = Vec::new();
        let mut removed_run_cells: Vec<CellId> = Vec::new();
        if let Some(document) = self.model.document() {
            for change in &delta.changes {
                match change {
                    DocumentChange::CellDeleted(id) => {
                        if let Some(cell) = cell_in(document, &self.positions, *id) {
                            gone.extend(sources_of(cell));
                        }
                    }
                    DocumentChange::RunRemoved(id) => {
                        if let Some(run) = document.run(*id) {
                            gone.push(OutputSource::Run(*id));
                            removed_run_cells.push(run.cell);
                        }
                    }
                    _ => {}
                }
            }
        }
        let result = self.model.apply(delta);
        match result {
            Ok(Applied::Applied) => {
                self.reindex_after(delta);
                for source in gone {
                    self.forget(source);
                }
                self.update_index(delta, &removed_run_cells);
            }
            Ok(Applied::Ignored) => {}
            Err(_) => {
                if self.model.document().is_none() {
                    self.rebuild_index();
                }
            }
        }
        result
    }

    fn forget(&mut self, source: OutputSource) {
        self.cache.remove_source(source);
        self.rows.remove(&source);
        self.kept_from.remove(&source);
        self.inflight.remove(&source);
    }

    // ---- layout ---------------------------------------------------------------------

    /// The current layout.
    #[must_use]
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Changes the width, the font, or the row height (spec §8.2 invalidation keyed by cell
    /// revision, width, font metrics). Measured heights become estimates again, row counts
    /// are forgotten, and every estimate follows the new width.
    pub fn set_layout(&mut self, layout: Layout) {
        if layout == self.layout {
            return;
        }
        if layout.width_cols != self.layout.width_cols {
            self.rows.clear();
        }
        self.layout = layout;
        self.index.set_layout(layout.row_height, layout.key());
        if let Some(document) = self.model.document() {
            for cell in document.cells() {
                let estimate = self.estimate(document, cell);
                if let Some(info) = self.index.info(cell.id) {
                    self.index.update(cell.id, info.revision, estimate);
                }
            }
        }
        self.changed();
    }

    /// Records the height a pane measured for a cell (its own layout of the cell). Ignored
    /// when `revision` is no longer the cell's revision in the index ([`HeightIndex::index`]
    /// shows it) or the layout changed since.
    pub fn set_measured(&mut self, cell: CellId, revision: u64, height: u64) -> bool {
        let applied = self.index.set_measured(cell, revision, self.layout.key(), height);
        if applied {
            self.changed();
        }
        applied
    }

    /// Shows all of a collapsed output, or collapses it again (spec §3.4 "show all").
    pub fn set_expanded(&mut self, cell: CellId, expanded: bool) {
        let changed =
            if expanded { self.expanded.insert(cell) } else { self.expanded.remove(&cell) };
        if changed {
            self.refresh(cell);
            self.changed();
        }
    }

    /// True when the cell's output is collapsed right now.
    #[must_use]
    pub fn is_collapsed(&self, cell: CellId) -> bool {
        let Some(document) = self.model.document() else { return false };
        let Some(cell) = cell_in(document, &self.positions, cell) else { return false };
        let display = display_of(document, cell, &self.shown);
        self.shape(cell.id, &display).collapsed.is_some()
    }

    /// Hides a cell's output, or shows it (spec §3.4; kernel startup output starts hidden,
    /// §4.4 item 7). A hidden output takes no rows, and its lines are not fetched.
    pub fn set_output_hidden(&mut self, cell: CellId, hidden: bool) {
        let before = self.is_output_hidden(cell);
        self.hidden.insert(cell, hidden);
        if before != hidden {
            self.relayout(cell);
        }
    }

    /// True when the cell's output is hidden: the caller's choice, else the default
    /// ([`ViewConfig::hide_startup_output`]).
    #[must_use]
    pub fn is_output_hidden(&self, cell: CellId) -> bool {
        if let Some(choice) = self.hidden.get(&cell) {
            return *choice;
        }
        self.config.hide_startup_output
            && self
                .model
                .document()
                .and_then(|document| cell_in(document, &self.positions, cell))
                .is_some_and(|cell| {
                    matches!(cell.kind, CellKind::System(SystemNotice::StartupOutput(_)))
                })
    }

    /// Sets the rows the caller draws below a cell's output, such as a running run's live
    /// screen (spec §3.5); 0 for none. The cell's height includes them.
    pub fn set_extra_rows(&mut self, cell: CellId, rows: u64) {
        let before = self.extra_rows(cell);
        if rows == 0 {
            self.extra_rows.remove(&cell);
        } else {
            self.extra_rows.insert(cell, rows);
        }
        if before != rows {
            self.relayout(cell);
        }
    }

    /// The rows the caller draws below a cell's output.
    #[must_use]
    pub fn extra_rows(&self, cell: CellId) -> u64 {
        self.extra_rows.get(&cell).copied().unwrap_or(0)
    }

    /// Sets the rows the caller draws for a cell's typed output items and its recognized view,
    /// below its output and its extra rows (spec §9.1, §9.3); 0 for none. The cell's height
    /// includes them, measured or estimated alike; they need no lines.
    pub fn set_item_rows(&mut self, cell: CellId, rows: u64) {
        let before = self.item_rows(cell);
        if rows == 0 {
            self.item_rows.remove(&cell);
        } else {
            self.item_rows.insert(cell, rows);
        }
        if before != rows {
            self.relayout(cell);
        }
    }

    /// The rows the caller draws for a cell's typed output items and recognized view.
    #[must_use]
    pub fn item_rows(&self, cell: CellId) -> u64 {
        self.item_rows.get(&cell).copied().unwrap_or(0)
    }

    /// Replaces a cell's output with what the caller draws in its item rows, or shows it again
    /// (spec §9.3: a recognized output's rendered view). Unlike a hidden output, which the user
    /// chose, it is the same output in another form: it takes no rows and its lines are not
    /// fetched, and [`Self::is_output_hidden`] does not change.
    pub fn set_output_replaced(&mut self, cell: CellId, replaced: bool) {
        let changed =
            if replaced { self.replaced.insert(cell) } else { self.replaced.remove(&cell) };
        if changed {
            self.relayout(cell);
        }
    }

    /// Whether a cell's output is replaced by a rendered view ([`Self::set_output_replaced`]).
    #[must_use]
    pub fn is_output_replaced(&self, cell: CellId) -> bool {
        self.replaced.contains(&cell)
    }

    /// Whether a cell's output takes no rows: hidden, or replaced.
    fn shows_no_output(&self, cell: CellId) -> bool {
        self.is_output_hidden(cell) || self.replaced.contains(&cell)
    }

    /// Every row the caller draws below a cell's output: the extra rows, then the item rows.
    fn below_rows(&self, cell: CellId) -> u64 {
        self.extra_rows(cell).saturating_add(self.item_rows(cell))
    }

    /// Sets the rows the caller draws in a cell's chrome besides the cell's own text, above its
    /// output: the list of its runs (spec §3.6), Markdown rendered taller than its source, an
    /// editor taller than the text (spec §3.7); 0 for none. The cell's height includes them.
    pub fn set_header_rows(&mut self, cell: CellId, rows: u64) {
        let before = self.header_rows(cell);
        if rows == 0 {
            self.header_rows.remove(&cell);
        } else {
            self.header_rows.insert(cell, rows);
        }
        if before != rows {
            self.relayout(cell);
        }
    }

    /// The rows the caller draws in a cell's chrome besides its own text.
    #[must_use]
    pub fn header_rows(&self, cell: CellId) -> u64 {
        self.header_rows.get(&cell).copied().unwrap_or(0)
    }

    /// Shows `run`, one of a command cell's earlier runs, in place of its latest run, or with
    /// `None` the latest run again (spec §3.6: earlier runs are kept in the cell's run history,
    /// one click away, each with its own output). The run's output is fetched, wrapped and
    /// collapsed like any cell's. A run that is not one of the cell's is not shown.
    pub fn set_shown_run(&mut self, cell: CellId, run: Option<RunId>) {
        let before = self.shown.get(&cell).copied();
        match run {
            Some(run) => self.shown.insert(cell, run),
            None => self.shown.remove(&cell),
        };
        if before != run {
            self.relayout(cell);
        }
    }

    /// The run a command cell shows in place of its latest run, if [`Self::set_shown_run`]
    /// chose one and it is still the cell's.
    #[must_use]
    pub fn shown_run(&self, cell: CellId) -> Option<RunId> {
        let run = self.shown.get(&cell).copied()?;
        let document = self.model.document()?;
        match &cell_in(document, &self.positions, cell)?.kind {
            CellKind::Command(command) if command.runs.contains(&run) => Some(run),
            _ => None,
        }
    }

    // ---- the height index and viewports ----------------------------------------------

    /// The height index over the cells in document order.
    #[must_use]
    pub fn index(&self) -> &HeightIndex {
        &self.index
    }

    /// Adds a viewport (a pane showing this document).
    pub fn add_viewport(&mut self, height: u64, anchor: ScrollAnchor, follow: bool) -> ViewportId {
        self.next_viewport += 1;
        let id = ViewportId(self.next_viewport);
        let mut viewport = Viewport::restore(anchor, follow, height);
        viewport.on_content_changed(&self.index);
        self.viewports.insert(id, viewport);
        id
    }

    /// Removes a viewport.
    pub fn remove_viewport(&mut self, id: ViewportId) {
        self.viewports.remove(&id);
    }

    /// A viewport's scroll state.
    #[must_use]
    pub fn viewport(&self, id: ViewportId) -> Option<&Viewport> {
        self.viewports.get(&id)
    }

    /// A user scroll by `delta` layout units (negative is up); see [`Viewport::scroll_by`].
    pub fn scroll_by(&mut self, id: ViewportId, delta: i64) {
        if let Some(viewport) = self.viewports.get_mut(&id) {
            viewport.scroll_by(&self.index, delta);
        }
    }

    /// Moves a viewport's top edge to an absolute offset; see [`Viewport::scroll_to_offset`].
    pub fn scroll_to_offset(&mut self, id: ViewportId, top: u64) {
        if let Some(viewport) = self.viewports.get_mut(&id) {
            viewport.scroll_to_offset(&self.index, top);
        }
    }

    /// Jumps to the end and follows output again; see [`Viewport::scroll_to_end`].
    pub fn scroll_to_end(&mut self, id: ViewportId) {
        if let Some(viewport) = self.viewports.get_mut(&id) {
            viewport.scroll_to_end(&self.index);
        }
    }

    /// Scrolls so that `cell` is at the top edge; see [`Viewport::scroll_cell_to_top`].
    pub fn scroll_cell_to_top(&mut self, id: ViewportId, cell: CellId) -> bool {
        self.viewports
            .get_mut(&id)
            .is_some_and(|viewport| viewport.scroll_cell_to_top(&self.index, cell))
    }

    /// The pane was resized to `height` layout units.
    pub fn set_viewport_height(&mut self, id: ViewportId, height: u64) {
        if let Some(viewport) = self.viewports.get_mut(&id) {
            viewport.height = height;
            viewport.on_content_changed(&self.index);
        }
    }

    fn changed(&mut self) {
        for viewport in self.viewports.values_mut() {
            viewport.on_content_changed(&self.index);
        }
    }

    // ---- lines -----------------------------------------------------------------------

    /// The fetched-lines cache.
    #[must_use]
    pub fn cache(&self) -> &LineCache {
        &self.cache
    }

    /// Stores the lines of a `fetch_output` reply (spec §7.4 kind 2): lines `first_line..` of
    /// `source`. Lines are immutable, so a copy already cached is simply replaced.
    pub fn receive_lines(
        &mut self,
        source: OutputSource,
        first_line: u64,
        lines: Vec<LogicalLine>,
    ) {
        let chunk = first_line..first_line.saturating_add(u64::from(self.config.max_fetch_lines));
        if let Some(inflight) = self.inflight.get_mut(&source) {
            inflight.remove(&chunk);
        }
        let known_from = self.kept_from.get(&source).copied().unwrap_or(0);
        let skip = usize::try_from(known_from.saturating_sub(first_line)).unwrap_or(usize::MAX);
        let first = first_line.max(known_from);
        self.cache.insert_range(source, first, lines.into_iter().skip(skip).collect());
    }

    /// Stores the lines of an `OutputLines` message. A line that cannot be converted ends the
    /// batch: the rest is fetched again.
    pub fn receive_output_lines(&mut self, message: pb::OutputLines) -> bool {
        let Some(source) = message.source.and_then(|source| OutputSource::try_from(source).ok())
        else {
            return false;
        };
        let mut lines = Vec::with_capacity(message.lines.len());
        for line in message.lines {
            match LogicalLine::try_from(line) {
                Ok(line) => lines.push(line),
                Err(_) => break,
            }
        }
        self.receive_lines(source, message.first_line, lines);
        true
    }

    /// Whether lines of `source` are being fetched for the view (asked by a frame, not yet
    /// received or failed).
    #[must_use]
    pub fn in_flight(&self, source: OutputSource) -> bool {
        self.inflight.get(&source).is_some_and(|ranges| !ranges.is_empty())
    }

    /// A `fetch_output` request failed or was dropped: ask again in a later frame.
    pub fn fetch_failed(&mut self, source: OutputSource, first_line: u64) {
        let chunk = first_line..first_line.saturating_add(u64::from(self.config.max_fetch_lines));
        if let Some(inflight) = self.inflight.get_mut(&source) {
            inflight.remove(&chunk);
        }
    }

    // ---- the frame -------------------------------------------------------------------

    /// What `viewport` needs now: the visible cells, the live runs among them, and the line
    /// ranges to fetch (§7.4: "viewport-sized IPC"). `overdraw` is in layout units.
    ///
    /// Lines already cached are counted into rows at the pane's width; a cell whose shown
    /// lines are all counted gets a measured height, which moves the layout, so the returned
    /// range is computed after that. O(log n) in the number of cells, plus the visible cells and
    /// the lines they show.
    pub fn frame(&mut self, id: ViewportId, overdraw: u64) -> Option<Frame> {
        let first = self.viewports.get(&id)?.visible(&self.index, overdraw);
        let mut live_runs = Vec::new();
        let mut wanted: Vec<(OutputSource, Range<u64>)> = Vec::new();
        let mut changed = false;
        if let Some(document) = self.model.document() {
            for visible in &first.cells {
                let Some(cell) = cell_in(document, &self.positions, visible.id) else { continue };
                let display = display_of(document, cell, &self.shown);
                if let Some((run, RunStatus::Running)) = display.run {
                    live_runs.push(run);
                }
                let chrome = self.chrome(&display);
                let extra = self.below_rows(cell.id).saturating_mul(self.layout.row_height);
                let height = if self.shows_no_output(cell.id) {
                    Some(chrome.saturating_add(extra))
                } else {
                    let Some(source) = display.source else { continue };
                    let shape = self.shape(cell.id, &display);
                    // The extra and item rows are below the output: they need no lines.
                    let span = visible.span.start
                        ..visible.span.end.min(visible.height.saturating_sub(extra));
                    let ranges = self.wanted_lines(source, &shape, chrome, &span);
                    let map = self.rows.entry(source).or_default();
                    for range in &ranges {
                        map.count(
                            &self.cache,
                            source,
                            shape.kept.start,
                            range.clone(),
                            self.layout.width_cols,
                        );
                        wanted.push((source, range.clone()));
                    }
                    measured_height(map, &shape, &self.layout, chrome)
                        .map(|height| height.saturating_add(extra))
                };
                let before = self.index.height_of(cell.id);
                match height {
                    Some(height) => {
                        self.index.set_measured(
                            cell.id,
                            visible.revision,
                            self.layout.key(),
                            height,
                        );
                    }
                    // Not every line it shows is counted: its estimate takes the rows counted
                    // so far ([`DocumentView::estimate`]), at the same revision.
                    None => {
                        let estimate = self.estimate(document, cell);
                        self.index.update(cell.id, visible.revision, estimate);
                    }
                }
                changed |= before != self.index.height_of(cell.id);
            }
        }
        let fetch = self.requests(wanted);
        let visible = if changed {
            self.changed();
            self.viewports.get(&id)?.visible(&self.index, overdraw)
        } else {
            first
        };
        self.trim_row_maps(&visible);
        Some(Frame { visible, live_runs, fetch })
    }

    /// The line ranges a cell's visible part needs.
    fn wanted_lines(
        &self,
        source: OutputSource,
        shape: &Shape,
        chrome: u64,
        span: &Range<u64>,
    ) -> Vec<Range<u64>> {
        let row_height = self.layout.row_height.max(1);
        let from = (span.start.saturating_sub(chrome) / row_height).saturating_sub(shape.notice);
        let to = span.end.saturating_sub(chrome).div_ceil(row_height).saturating_sub(shape.notice);
        if let Some((head, tail)) = &shape.collapsed {
            // The head or the tail when any of its rows is in the window: a pane at the end of
            // a long output does not fetch its head again each time retention moves it.
            let head_rows = self
                .rows
                .get(&source)
                .map_or(head.end - head.start, |map| map.rows_or_one_each(head));
            let mut wanted = Vec::new();
            if from < head_rows {
                wanted.push(head.clone());
            }
            // The row after the head is the "hidden lines" row.
            if to > head_rows.saturating_add(1) {
                wanted.push(tail.clone());
            }
            return wanted;
        }
        if to <= from || shape.kept.is_empty() {
            return Vec::new();
        }
        let map = self.rows.get(&source);
        let line_at = |row: u64| {
            map.map_or(shape.kept.start + row, |map| map.at_row(shape.kept.start, row).line)
        };
        let margin = self.config.fetch_margin_lines;
        let start = line_at(from).saturating_sub(margin).max(shape.kept.start);
        let end = line_at(to - 1).saturating_add(1).saturating_add(margin).min(shape.kept.end);
        if start < end { std::iter::once(start..end).collect() } else { Vec::new() }
    }

    /// Turns wanted ranges into requests for what is neither cached nor in flight, and records
    /// them as in flight.
    fn requests(&mut self, wanted: Vec<(OutputSource, Range<u64>)>) -> Vec<LineRequest> {
        let mut requests = Vec::new();
        let step = u64::from(self.config.max_fetch_lines.max(1));
        for (source, range) in wanted {
            for gap in self.cache.missing(source, range) {
                let inflight = self.inflight.entry(source).or_default();
                for part in inflight.gaps(&gap) {
                    let mut at = part.start;
                    while at < part.end {
                        let end = part.end.min(at + step);
                        requests.push(LineRequest {
                            source,
                            first_line: at,
                            max_lines: u32::try_from(end - at).unwrap_or(u32::MAX),
                        });
                        inflight.insert(at..end);
                        at = end;
                    }
                }
            }
        }
        requests
    }

    /// Row maps are a convenience: drop those of streams that are not on screen once there are
    /// many, so that they stay bounded (spec §10.3).
    fn trim_row_maps(&mut self, visible: &VisibleRange) {
        const KEEP: usize = 32;
        if self.rows.len() <= KEEP {
            return;
        }
        let Some(document) = self.model.document() else { return };
        let on_screen: HashSet<OutputSource> = visible
            .cells
            .iter()
            .filter_map(|v| cell_in(document, &self.positions, v.id))
            .filter_map(|cell| display_of(document, cell, &self.shown).source)
            .collect();
        self.rows.retain(|source, map| on_screen.contains(source) && !map.is_empty());
    }

    /// The rows `rows` (counted from the first row of the cell's output, below its own text)
    /// of a cell's output at the current width, in order. Lines that are not cached yet are
    /// [`OutputRow::Pending`]. Rows past the end are not returned.
    pub fn output_rows(&mut self, cell: CellId, rows: Range<u64>) -> Vec<OutputRow> {
        let Some(document) = self.model.document() else { return Vec::new() };
        let Some(cell) = cell_in(document, &self.positions, cell) else { return Vec::new() };
        if self.shows_no_output(cell.id) {
            return Vec::new();
        }
        let display = display_of(document, cell, &self.shown);
        let Some(source) = display.source else { return Vec::new() };
        let shape = self.shape(cell.id, &display);
        let wanted = rows.end.saturating_sub(rows.start);
        let mut out: Vec<OutputRow> = Vec::new();
        let mut position = rows.start;
        if shape.notice == 1 {
            if position == 0 {
                out.push(OutputRow::Removed);
            } else {
                position -= 1;
            }
        }
        let remaining = |out: &Vec<OutputRow>| wanted.saturating_sub(out.len() as u64);
        if let Some((head, tail)) = &shape.collapsed {
            // At most head + tail lines: build them all and slice.
            let mut all = self.emit(source, head.clone(), 0, u64::MAX);
            all.push(OutputRow::Hidden { lines: tail.start - head.end });
            all.extend(self.emit(source, tail.clone(), 0, u64::MAX));
            let skip = usize::try_from(position).unwrap_or(usize::MAX);
            let take = usize::try_from(remaining(&out)).unwrap_or(usize::MAX);
            out.extend(all.into_iter().skip(skip).take(take));
            return out;
        }
        let at =
            self.rows.get(&source).map_or(RowAtStart::plain(shape.kept.start, position), |map| {
                let at = map.at_row(shape.kept.start, position);
                RowAtStart { line: at.line, skip_rows: at.row_in_line }
            });
        if at.line < shape.kept.end {
            let limit = remaining(&out);
            out.extend(self.emit(source, at.line..shape.kept.end, at.skip_rows, limit));
        }
        out
    }

    /// The row of `cell`'s output, counted as [`DocumentView::output_rows`] counts them, where
    /// line `line` of `source` starts: the rows of the lines above it as the view counted them
    /// at the current width where it has, one row each where it has not. `None` when the cell
    /// does not show that line: its output is hidden, it shows another stream (an earlier run),
    /// the line is not kept, or it is in the hidden middle of a collapsed output.
    pub fn output_row_of(&self, cell: CellId, source: OutputSource, line: u64) -> Option<u64> {
        let document = self.model.document()?;
        let cell = cell_in(document, &self.positions, cell)?;
        if self.shows_no_output(cell.id) {
            return None;
        }
        let display = display_of(document, cell, &self.shown);
        if display.source != Some(source) {
            return None;
        }
        let shape = self.shape(cell.id, &display);
        if !shape.kept.contains(&line) {
            return None;
        }
        let rows = |lines: Range<u64>| {
            self.rows
                .get(&source)
                .map_or(lines.end - lines.start, |map| map.rows_or_one_each(&lines))
        };
        let above = match &shape.collapsed {
            None => rows(shape.kept.start..line),
            Some((head, _)) if head.contains(&line) => rows(head.start..line),
            // The head, the "hidden lines" row, then the tail.
            Some((head, tail)) if tail.contains(&line) => {
                rows(head.clone()) + 1 + rows(tail.start..line)
            }
            Some(_) => return None,
        };
        Some(shape.notice + above)
    }

    /// The line of `cell`'s output that row `row` shows, counted as
    /// [`DocumentView::output_rows`] counts rows (the inverse of
    /// [`DocumentView::output_row_of`]): the "earlier output removed" row stands for the first
    /// kept line, the "hidden lines" row of a collapsed output for the first line of its tail,
    /// and a row past the end for the last line. The rows of each line are those the view has
    /// counted at the pane's width, one row each for lines it has not fetched yet. `None` when
    /// the cell shows no output.
    #[must_use]
    pub fn line_at_row(&self, cell: CellId, row: u64) -> Option<(OutputSource, u64)> {
        let document = self.model.document()?;
        let cell = cell_in(document, &self.positions, cell)?;
        if self.shows_no_output(cell.id) {
            return None;
        }
        let display = display_of(document, cell, &self.shown);
        let source = display.source?;
        let shape = self.shape(cell.id, &display);
        let map = self.rows.get(&source);
        let at = |first: u64, row: u64| map.map_or(first + row, |map| map.at_row(first, row).line);
        let row = row.saturating_sub(shape.notice);
        let line = match &shape.collapsed {
            None => at(shape.kept.start, row),
            Some((head, tail)) => {
                let head_rows = map.map_or(head.end - head.start, |map| map.rows_or_one_each(head));
                match row.checked_sub(head_rows) {
                    None => at(head.start, row),
                    Some(0) => tail.start,
                    Some(below) => at(tail.start, below - 1),
                }
            }
        };
        Some((source, line.min(shape.kept.end.saturating_sub(1)).max(shape.kept.start)))
    }

    /// Emits rows of the segments in `lines`, skipping `skip` rows of the first logical line,
    /// until `limit` rows or the range ends.
    fn emit(
        &mut self,
        source: OutputSource,
        lines: Range<u64>,
        mut skip: u64,
        limit: u64,
    ) -> Vec<OutputRow> {
        let cols = self.layout.width_cols;
        let mut out = Vec::new();
        let mut at = lines.start;
        while at < lines.end && (out.len() as u64) < limit {
            match join(at, |index| self.cache.get(source, index)) {
                Joined::Incomplete => {
                    out.push(OutputRow::Pending);
                    at += 1;
                }
                Joined::Marker => {
                    if skip == 0 {
                        out.push(OutputRow::Cleared);
                    }
                    at += 1;
                }
                Joined::Text { segments, end } => {
                    let line = Arc::new(Line::from_segments(segments.iter().map(|s| &**s)));
                    for span in line
                        .wrap(cols)
                        .into_iter()
                        .skip(usize::try_from(skip).unwrap_or(usize::MAX))
                    {
                        if (out.len() as u64) >= limit {
                            break;
                        }
                        out.push(OutputRow::Text { line: Arc::clone(&line), span });
                    }
                    at = end;
                }
            }
            skip = 0;
        }
        out
    }

    // ---- shapes and estimates --------------------------------------------------------

    fn shape(&self, cell: CellId, display: &Display) -> Shape {
        let kept = display.size.first_line..display.size.lines.max(display.size.first_line);
        let total = kept.end - kept.start;
        let collapsed = if self.expanded.contains(&cell) {
            None
        } else {
            collapsed_lines(
                total,
                self.config.collapse_after_lines,
                self.config.collapse_head_lines,
                self.config.collapse_tail_lines,
            )
            .map(|(head, tail)| {
                (
                    kept.start + head.start..kept.start + head.end,
                    kept.start + tail.start..kept.start + tail.end,
                )
            })
        };
        Shape { kept, collapsed, notice: u64::from(display.size.first_line > 0) }
    }

    fn chrome(&self, display: &Display) -> u64 {
        let rows = display.text_lines.saturating_add(self.header_rows(display.cell));
        self.layout.cell_chrome.saturating_add(rows.saturating_mul(self.layout.row_height))
    }

    fn estimate(&self, document: &Document, cell: &Cell) -> CellEstimate {
        let display = display_of(document, cell, &self.shown);
        let chrome = self.chrome(&display);
        let extra = self.below_rows(cell.id);
        if self.shows_no_output(cell.id) {
            return CellEstimate { rows: extra, chrome };
        }
        let shape = self.shape(cell.id, &display);
        // The rows counted so far, one row for each line not counted yet: also a lower bound,
        // and one whose last rows are the last lines (`RowMap::at_row` counts the same way),
        // so a pane at the end of a tall cell shows its end before every line of it is
        // fetched (spec §8.2 "Follow mode").
        let counted = |lines: &Range<u64>| {
            display
                .source
                .and_then(|source| self.rows.get(&source))
                .map_or(lines.end - lines.start, |map| map.rows_or_one_each(lines))
        };
        let rows = match &shape.collapsed {
            Some((head, tail)) => {
                let lines = (head.end - head.start) + (tail.end - tail.start);
                lines.max(counted(head).saturating_add(counted(tail))) + 1 + shape.notice
            }
            None => CellEstimate::for_output(
                shape.kept.end - shape.kept.start,
                display.size.longest_line_cells,
                self.layout.width_cols,
                0,
            )
            .rows
            .max(counted(&shape.kept))
            .saturating_add(shape.notice),
        };
        CellEstimate { rows: rows.saturating_add(extra), chrome }
    }

    /// The height of a cell from its counted rows, when every line it shows is counted.
    fn measure(&self, document: &Document, cell: &Cell) -> Option<u64> {
        let display = display_of(document, cell, &self.shown);
        let chrome = self.chrome(&display);
        let extra = self.below_rows(cell.id).saturating_mul(self.layout.row_height);
        if self.shows_no_output(cell.id) {
            return Some(chrome.saturating_add(extra));
        }
        let source = display.source?;
        let shape = self.shape(cell.id, &display);
        let map = self.rows.get(&source)?;
        Some(measured_height(map, &shape, &self.layout, chrome)?.saturating_add(extra))
    }

    /// Lays one cell out again after one of its settings changed, not its content: from its
    /// counted rows when every line it shows is counted, else as an estimate.
    fn relayout(&mut self, id: CellId) {
        let Some(document) = self.model.document() else { return };
        let Some(cell) = cell_in(document, &self.positions, id) else { return };
        let Some(info) = self.index.info(id) else { return };
        let estimate = self.estimate(document, cell);
        let measured = self.measure(document, cell);
        let revision = info.revision + 1;
        self.index.update(id, revision, estimate);
        if let Some(height) = measured {
            self.index.set_measured(id, revision, self.layout.key(), height);
        }
        self.changed();
    }

    // ---- keeping the index in step with the document -----------------------------------

    /// Re-estimates one cell after its content changed; a new revision discards its measured
    /// height. Returns false when the cell is not in the index.
    fn refresh(&mut self, id: CellId) -> bool {
        let Some(document) = self.model.document() else { return false };
        let Some(cell) = cell_in(document, &self.positions, id) else { return true };
        let estimate = self.estimate(document, cell);
        let display = display_of(document, cell, &self.shown);
        let Some(info) = self.index.info(id) else { return false };
        self.index.update(id, info.revision + 1, estimate);
        if let Some(source) = display.source {
            self.prune(source, display.size.first_line);
        }
        true
    }

    /// Drops what the daemon removed from a stream (retention or clear, spec §10.3).
    fn prune(&mut self, source: OutputSource, first_line: u64) {
        let known = self.kept_from.get(&source).copied().unwrap_or(0);
        if first_line > known {
            self.kept_from.insert(source, first_line);
            self.cache.remove_below(source, first_line);
            if let Some(map) = self.rows.get_mut(&source) {
                map.remove_below(first_line);
            }
        }
    }

    fn rebuild_index(&mut self) {
        self.reindex();
        let mut index = HeightIndex::new(self.layout.row_height, self.layout.key());
        if let Some(document) = self.model.document() {
            for cell in document.cells() {
                let estimate = self.estimate(document, cell);
                // Cell IDs are unique in a document, so the push cannot fail.
                let _ = index.push(cell.id, cell.revision, estimate);
            }
            for cell in document.cells() {
                if let Some(source) = display_of(document, cell, &self.shown).source {
                    let first = display_of(document, cell, &self.shown).size.first_line;
                    let known = self.kept_from.get(&source).copied().unwrap_or(0);
                    if first > known {
                        self.kept_from.insert(source, first);
                        self.cache.remove_below(source, first);
                        self.rows.remove(&source);
                    }
                }
            }
            self.expanded.retain(|id| cell_in(document, &self.positions, *id).is_some());
            self.hidden.retain(|id, _| cell_in(document, &self.positions, *id).is_some());
            self.extra_rows.retain(|id, _| cell_in(document, &self.positions, *id).is_some());
            self.item_rows.retain(|id, _| cell_in(document, &self.positions, *id).is_some());
            self.replaced.retain(|id| cell_in(document, &self.positions, *id).is_some());
            self.header_rows.retain(|id, _| cell_in(document, &self.positions, *id).is_some());
            self.shown.retain(|id, _| cell_in(document, &self.positions, *id).is_some());
        }
        self.index = index;
        self.changed();
    }

    /// Finds every cell's position and the running runs again: after a snapshot, or when the
    /// document was dropped.
    fn reindex(&mut self) {
        self.positions.clear();
        self.running.clear();
        if let Some(document) = self.model.document() {
            self.positions.extend(document.cells().iter().enumerate().map(|(at, c)| (c.id, at)));
            self.running.extend(
                document.runs().filter(|run| run.status == RunStatus::Running).map(|run| run.id),
            );
        }
    }

    /// Keeps the positions and the running runs in step with an applied delta: cells appended
    /// at the end and runs that changed cost their own number, anything else that moves cells
    /// finds every position again.
    fn reindex_after(&mut self, delta: &Delta) {
        let Some(document) = self.model.document() else {
            self.positions.clear();
            self.running.clear();
            return;
        };
        let cells = document.cells();
        let mut inserted = 0usize;
        let mut moved = false;
        let mut deleted = false;
        for change in &delta.changes {
            match change {
                DocumentChange::CellInserted { .. } => inserted += 1,
                DocumentChange::CellMoved { .. } => moved = true,
                DocumentChange::CellDeleted(_) => deleted = true,
                DocumentChange::RunUpdated(run) => {
                    if document.run(run.id).is_some_and(|run| run.status == RunStatus::Running) {
                        self.running.insert(run.id);
                    } else {
                        self.running.remove(&run.id);
                    }
                }
                DocumentChange::RunRemoved(run) => {
                    self.running.remove(run);
                }
                DocumentChange::CellUpdated(_)
                | DocumentChange::ItemAdded(_)
                | DocumentChange::ItemRemoved(_) => {}
            }
        }
        if deleted {
            // A deleted cell's runs are gone with it.
            self.running.retain(|run| document.run(*run).is_some());
        }
        if inserted == 0 && !moved && !deleted {
            return;
        }
        let known = self.positions.len();
        let appended = !moved
            && !deleted
            && known + inserted == cells.len()
            && cells[known..].iter().all(|cell| !self.positions.contains_key(&cell.id));
        if appended {
            self.positions.extend(cells.iter().enumerate().skip(known).map(|(at, c)| (c.id, at)));
        } else {
            self.positions.clear();
            self.positions.extend(cells.iter().enumerate().map(|(at, c)| (c.id, at)));
        }
    }

    fn update_index(&mut self, delta: &Delta, removed_run_cells: &[CellId]) {
        let mut consistent = true;
        for change in &delta.changes {
            consistent = match change {
                DocumentChange::CellInserted { after, cell } => self.insert_cell(*after, cell.id),
                DocumentChange::CellUpdated(cell) => self.refresh(cell.id),
                DocumentChange::CellMoved { cell, after } => {
                    self.take_out(*cell);
                    self.insert_cell(*after, *cell)
                }
                DocumentChange::CellDeleted(id) => {
                    self.take_out(*id);
                    self.expanded.remove(id);
                    self.hidden.remove(id);
                    self.extra_rows.remove(id);
                    self.item_rows.remove(id);
                    self.replaced.remove(id);
                    self.header_rows.remove(id);
                    self.shown.remove(id);
                    true
                }
                DocumentChange::RunUpdated(run) => self.refresh(run.cell),
                DocumentChange::RunRemoved(_) => true,
                // The rows of typed output items are the caller's ([`Self::set_item_rows`]):
                // it lays them out again when it sees the change.
                DocumentChange::ItemAdded(_) | DocumentChange::ItemRemoved(_) => true,
            };
            if !consistent {
                break;
            }
        }
        if consistent {
            for cell in removed_run_cells {
                consistent &= self.refresh(*cell);
            }
        }
        if consistent {
            self.changed();
        } else {
            self.rebuild_index();
        }
    }

    /// Takes a cell out of the index, telling the viewports first.
    fn take_out(&mut self, id: CellId) {
        for viewport in self.viewports.values_mut() {
            viewport.before_remove(&self.index, id);
        }
        self.index.remove(id);
    }

    /// Puts a cell, as the document now has it, into the index after `after`.
    fn insert_cell(&mut self, after: Option<CellId>, id: CellId) -> bool {
        let Some(document) = self.model.document() else { return false };
        // Deleted later in the same delta: nothing to show.
        let Some(cell) = cell_in(document, &self.positions, id) else { return true };
        let at = match after {
            None => 0,
            Some(previous) => match self.index.index_of(previous) {
                Some(position) => position + 1,
                None => return false,
            },
        };
        let estimate = self.estimate(document, cell);
        let revision = cell.revision;
        let source = display_of(document, cell, &self.shown).source;
        let first_line = display_of(document, cell, &self.shown).size.first_line;
        if self.index.insert(at, id, revision, estimate).is_err() {
            return false;
        }
        if let Some(source) = source {
            self.prune(source, first_line);
        }
        true
    }
}

/// Where the first emitted row of an output starts.
struct RowAtStart {
    line: u64,
    skip_rows: u64,
}

impl RowAtStart {
    /// Without counted lines every line takes one row.
    fn plain(first_kept: u64, row: u64) -> Self {
        Self { line: first_kept.saturating_add(row), skip_rows: 0 }
    }
}

/// The measured height of a cell whose shown lines are all counted.
fn measured_height(map: &RowMap, shape: &Shape, layout: &Layout, chrome: u64) -> Option<u64> {
    let rows = match &shape.collapsed {
        Some((head, tail)) => map.rows(head)?.checked_add(map.rows(tail)?)?.checked_add(1)?,
        None => map.rows(&shape.kept)?,
    };
    Some(rows.saturating_add(shape.notice).saturating_mul(layout.row_height).saturating_add(chrome))
}

/// The cell `id` of `document`, found through `positions` (kept in step with the document),
/// and by a search of the cells should a position not hold it.
fn cell_in<'d>(
    document: &'d Document,
    positions: &HashMap<CellId, usize>,
    id: CellId,
) -> Option<&'d Cell> {
    let Some(&at) = positions.get(&id) else { return document.cell(id) };
    let cell = document.cells().get(at).filter(|cell| cell.id == id);
    // The index follows every delta; a position that names another cell is a bug in
    // `reindex_after`, which release builds survive by the search below.
    debug_assert!(cell.is_some(), "the index places cell {id:?} at {at}, where it is not");
    cell.or_else(|| document.cell(id))
}

/// The output streams a cell holds.
fn sources_of(cell: &Cell) -> Vec<OutputSource> {
    match &cell.kind {
        CellKind::Command(command) => {
            command.runs.iter().map(|run| OutputSource::Run(*run)).collect()
        }
        CellKind::Output(_) | CellKind::System(SystemNotice::StartupOutput(_)) => {
            vec![OutputSource::Cell(cell.id)]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;
