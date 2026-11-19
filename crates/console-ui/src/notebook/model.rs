//! The notebook of one pane, without a window (spec §2.2, §3.2, §3.4, §3.5, §7.4, §8.2).
//!
//! [`NotebookModel`] is a projection of daemon state plus the window's own view state. The
//! document, the fetched lines, wrapping, the height index, the viewport with its follow mode,
//! and collapse beyond 2,000 lines are `console-document-view`'s ([`DocumentView`]); this
//! module adds what a pane needs around it: where the surface is placed, its kernel, the live
//! screens of running runs (spec §7.4 kind 3), output a pane hides, and the requests to send.
//! It performs no I/O and reads no clock, so every rule here is tested without GPUI.
//!
//! # What is asked for
//!
//! * **The document** (spec §7.4 kind 1): subscribed once placed; a new daemon instance, a
//!   delta that does not apply, or the end of the subscription subscribes again, resuming after
//!   the last delta when the document is still held.
//! * **Live screens** (kind 3): the running runs of the document. There is at most one per
//!   kernel session (spec §3.6), and it is kept even while its cell is scrolled away, so that a
//!   program that switches to the alternate screen fills the pane wherever the view is
//!   (spec §5.4). After a subscription, updates are ignored until the one with `reset`; the
//!   daemon ends the subscription itself when the run finishes.
//! * **Output lines** (kind 2): what [`DocumentView::frame`] asks for: the visible line ranges
//!   plus a margin, never what is cached or in flight (spec §7.4 "viewport-sized IPC").
//!
//! # Heights
//!
//! Heights are integer layout units ([`UNITS_PER_PX`] per logical pixel). A cell is laid out
//! as the document view counts it (`chrome + rows × row_height`), except where this pane draws
//! more or less: a running run's live screen adds its rows below the output, and hidden output
//! (kernel startup output, spec §4.4 item 7; output the user collapsed) takes none. Those
//! heights are recorded with [`DocumentView::set_measured`] in each frame.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;

use console_document_view::{
    DocumentView, Layout, OutputRow, ScrollAnchor, ViewConfig, ViewportId, VisibleCell,
};
use console_domain::document::{Cell, CellKind, CommandCell, Document, OutputCell, SystemNotice};
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::kernel::{KernelLevel, KernelSessionInfo};
use console_domain::output::{OutputSize, OutputSource};
use console_domain::run::{Run, RunStatus};
use console_domain::screen::{Screen, ScreenUpdate};

use crate::daemon::{DaemonEvent, DaemonRequest, OutputLines, Placement, RequestKind};
use crate::terminal::used_rows;

/// Layout units per logical pixel. Heights are integers so that a long document adds up
/// exactly (`console-document-view`, "Units").
pub const UNITS_PER_PX: u64 = 64;

/// Logical pixels as layout units, rounded; nothing below zero.
#[must_use]
pub fn units(px: f32) -> u64 {
    if px.is_nan() || px <= 0. {
        return 0;
    }
    // Rounded and clamped, so the cast is exact.
    (f64::from(px) * UNITS_PER_PX as f64).round().min(u64::MAX as f64) as u64
}

/// Layout units as logical pixels.
#[must_use]
pub fn px_of(units: i64) -> f32 {
    (units as f64 / UNITS_PER_PX as f64) as f32
}

/// How the pane lays cells out, in layout units, from its font and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Columns of text the pane's width holds: finished output wraps here (spec §3.8).
    pub cols: u32,
    /// Height of one row of text.
    pub row_height: u64,
    /// Height of a cell's fixed parts: header frame, facts row, gaps (not its text lines).
    pub cell_chrome: u64,
    /// Opaque identifier of the font metrics; measured heights are valid for one value.
    pub metrics: u64,
}

impl Default for Geometry {
    fn default() -> Self {
        Self { cols: 80, row_height: 16 * UNITS_PER_PX, cell_chrome: 42 * UNITS_PER_PX, metrics: 0 }
    }
}

/// A live screen as the pane holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveScreen {
    /// The screen.
    pub screen: Screen,
    /// Increases with every completed change; the grid caches by it.
    pub revision: u64,
    /// A change arrived in parts (`ScreenUpdate::more`) and its last part is still missing:
    /// the screen is not shown changed until it arrives (spec §7.4 kind 3).
    partial: bool,
}

impl LiveScreen {
    /// Rows the screen takes inside the document: the rows in use (spec §3.5).
    #[must_use]
    pub fn rows(&self) -> u64 {
        used_rows(&self.screen) as u64
    }
}

/// What one cell of the document is (spec §2.3), with what the pane shows of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellView<'a> {
    /// A command cell and its latest run.
    Command {
        /// The cell.
        cell: &'a Cell,
        /// Its content.
        command: &'a CommandCell,
        /// Its latest run.
        run: Option<&'a Run>,
        /// The latest run's live screen, while it runs.
        live: Option<&'a LiveScreen>,
    },
    /// An `Output` cell: a burst of background output (spec §4.5 rule 2).
    BackgroundOutput {
        /// The cell.
        cell: &'a Cell,
        /// Its content.
        output: &'a OutputCell,
    },
    /// A `System` cell (spec §2.3).
    System {
        /// The cell.
        cell: &'a Cell,
        /// What it says.
        notice: &'a SystemNotice,
    },
    /// A Markdown cell, shown as its source text.
    Markdown {
        /// The cell.
        cell: &'a Cell,
        /// The source.
        source: &'a str,
    },
}

/// One cell of a frame: where it is and what it shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameCell {
    /// The cell.
    pub id: CellId,
    /// Its top edge, from the top of the viewport (negative: above it), in layout units.
    pub top: i64,
    /// Its height, in layout units.
    pub height: u64,
    /// Height of its header and own text.
    pub chrome: u64,
    /// The rows of its output inside the window, counted from its first output row; empty
    /// when its output is hidden or not in the window.
    pub output_rows: Range<u64>,
    /// Where its live screen starts, from its top edge, while its run runs.
    pub live_top: Option<u64>,
}

/// What the pane draws in one frame, and what to ask the daemon for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneFrame {
    /// The visible cells, in document order.
    pub cells: Vec<FrameCell>,
    /// Requests the frame needs: output lines to fetch.
    pub requests: Vec<DaemonRequest>,
}

/// What the pane asked for on the open connection.
#[derive(Debug, Default)]
struct Asked {
    /// The document whose subscription was asked for.
    document: Option<DocumentId>,
    /// Runs whose live screens are subscribed.
    screens: BTreeSet<RunId>,
    /// Subscribed screens whose first update since the subscription has not arrived: updates
    /// before the one with `reset` belong to an earlier subscription and are ignored.
    awaiting_reset: BTreeSet<RunId>,
}

/// A height this pane recorded for a cell it lays out differently from the document view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Recorded {
    /// The index revision it was recorded at.
    revision: u64,
    /// The height the document view counted, without the pane's own parts.
    base: u64,
    /// The height recorded.
    total: u64,
}

/// The notebook of one pane: what the daemon said, the view of it, and what was asked for.
pub struct NotebookModel {
    view: DocumentView,
    viewport: ViewportId,
    geometry: Geometry,
    placement: Option<Placement>,
    /// The kernel sessions of the placed surface, by ID.
    kernels: BTreeMap<KernelSessionId, KernelSessionInfo>,
    screens: BTreeMap<RunId, LiveScreen>,
    /// The user's choice to hide a cell's output, or to show it; absent: the default
    /// (kernel startup output is hidden, spec §4.4 item 7).
    hidden: BTreeMap<CellId, bool>,
    /// Cells whose collapsed output the user expanded (spec §3.4 "show all").
    expanded: BTreeSet<CellId>,
    /// Heights this pane recorded, by cell.
    recorded: HashMap<CellId, Recorded>,
    /// Streams whose last fetch failed or came back empty, at the size they had then: not
    /// asked again until the stream changes.
    failed: HashMap<OutputSource, OutputSize>,
    /// `None` while there is no connection.
    asked: Option<Asked>,
}

impl Default for NotebookModel {
    fn default() -> Self {
        Self::new()
    }
}

impl NotebookModel {
    /// An empty notebook: nothing placed, nothing asked, at the end of the document and
    /// following output (spec §8.2 "Follow mode").
    #[must_use]
    pub fn new() -> Self {
        let geometry = Geometry::default();
        let mut view = DocumentView::new(ViewConfig::default(), layout_of(geometry));
        let viewport = view.add_viewport(0, ScrollAnchor::default(), true);
        Self {
            view,
            viewport,
            geometry,
            placement: None,
            kernels: BTreeMap::new(),
            screens: BTreeMap::new(),
            hidden: BTreeMap::new(),
            expanded: BTreeSet::new(),
            recorded: HashMap::new(),
            failed: HashMap::new(),
            asked: None,
        }
    }

    // ---- the connection --------------------------------------------------------------

    /// A connection to daemon process `instance` is open. Another instance than before voids
    /// the document's sequence numbers, its lines and the live screens (spec §7.2). Nothing is
    /// asked until the placement arrives.
    pub fn connected(&mut self, instance: [u8; 16]) {
        if self.view.bind_instance(instance) {
            self.screens.clear();
            self.recorded.clear();
            self.failed.clear();
        }
        self.asked = Some(Asked::default());
    }

    /// The connection ended. What is shown stays until the next connection says otherwise.
    pub fn disconnected(&mut self) {
        self.asked = None;
        for screen in self.screens.values_mut() {
            screen.partial = false;
        }
    }

    /// Applies what the daemon said, and returns what to ask next.
    pub fn apply(&mut self, event: DaemonEvent) -> Vec<DaemonRequest> {
        let mut requests = Vec::new();
        match event {
            DaemonEvent::Placement(placement) => self.place(placement),
            DaemonEvent::Kernel(info) => {
                if self.surface() == Some(info.surface) {
                    self.kernels.insert(info.id, info);
                }
            }
            DaemonEvent::Snapshot(snapshot) => {
                let ours = self.placement.as_ref().map(|p| p.surface.document);
                if ours == Some(snapshot.document) {
                    match Document::from_snapshot(snapshot) {
                        Ok(document) => self.view.install_snapshot(document),
                        Err(error) => {
                            tracing::warn!(%error, "the document snapshot is inconsistent");
                            self.resubscribe();
                        }
                    }
                }
            }
            DaemonEvent::Delta(delta) => {
                let ours = self.view.document().map(Document::id);
                if ours == Some(delta.document)
                    && let Err(error) = self.view.apply_delta(&delta)
                {
                    tracing::debug!(%error, "a document delta does not apply; subscribing again");
                    self.resubscribe();
                }
            }
            DaemonEvent::DocumentEnded(document) => {
                if self.asked.as_ref().is_some_and(|asked| asked.document == Some(document)) {
                    self.view.on_unsubscribed();
                    self.resubscribe();
                }
            }
            DaemonEvent::Screen(update) => requests.extend(self.apply_screen(&update)),
            DaemonEvent::ScreenEnded(run) => {
                if let Some(asked) = self.asked.as_mut() {
                    asked.screens.remove(&run);
                }
                self.screens.remove(&run);
            }
            DaemonEvent::Lines(lines) => self.store_lines(lines),
            DaemonEvent::Failed { request, error } => {
                // The daemon's messages carry no terminal output and no command text
                // (`docs/protocols/client.md` "Errors"); still, debug level only.
                tracing::debug!(?request, %error, "a request failed");
                // A failed subscription is not asked for again on this connection; a stream
                // whose fetch failed is not asked again until it changes.
                if let RequestKind::Fetch { source, first_line } = request {
                    self.view.fetch_failed(source, first_line);
                    if let Some(size) = self.size_of(source) {
                        self.failed.insert(source, size);
                    }
                }
            }
        }
        requests.extend(self.subscriptions());
        requests
    }

    fn surface(&self) -> Option<SurfaceId> {
        self.placement.as_ref().map(|placement| placement.surface.id)
    }

    fn place(&mut self, placement: Option<Placement>) {
        let same_surface = self.surface() == placement.as_ref().map(|p| p.surface.id);
        if !same_surface {
            // Another surface: start from nothing (a view holds one document).
            let height = self.view.viewport(self.viewport).map_or(0, |viewport| viewport.height);
            let mut view = DocumentView::new(ViewConfig::default(), layout_of(self.geometry));
            self.viewport = view.add_viewport(height, ScrollAnchor::default(), true);
            self.view = view;
            self.kernels.clear();
            self.screens.clear();
            self.hidden.clear();
            self.expanded.clear();
            self.recorded.clear();
            self.failed.clear();
        }
        self.placement = placement;
    }

    /// Asks for the document again on the next [`Self::subscriptions`].
    fn resubscribe(&mut self) {
        if let Some(asked) = self.asked.as_mut() {
            asked.document = None;
        }
    }

    fn apply_screen(&mut self, update: &ScreenUpdate) -> Vec<DaemonRequest> {
        let subscribed = self.asked.as_ref().is_some_and(|a| a.screens.contains(&update.run));
        if !subscribed {
            return Vec::new();
        }
        if let Some(asked) = self.asked.as_mut()
            && asked.awaiting_reset.contains(&update.run)
        {
            if !update.reset {
                return Vec::new();
            }
            asked.awaiting_reset.remove(&update.run);
        }
        if !self.screens.contains_key(&update.run) {
            // An update without a reset for a screen that is not held cannot apply.
            if !update.reset {
                return self.resubscribe_screen(update.run);
            }
            let blank =
                LiveScreen { screen: Screen::new(update.size), revision: 0, partial: false };
            self.screens.insert(update.run, blank);
        }
        let Some(live) = self.screens.get_mut(&update.run) else { return Vec::new() };
        match live.screen.apply(update) {
            Ok(()) => {
                live.partial = update.more;
                if !update.more {
                    live.revision += 1;
                }
                Vec::new()
            }
            Err(error) => {
                tracing::debug!(%error, "a live-screen update does not apply; subscribing again");
                self.resubscribe_screen(update.run)
            }
        }
    }

    fn resubscribe_screen(&mut self, run: RunId) -> Vec<DaemonRequest> {
        self.screens.remove(&run);
        if let Some(asked) = self.asked.as_mut() {
            asked.screens.remove(&run);
        }
        vec![DaemonRequest::UnsubscribeScreen(run)]
    }

    fn store_lines(&mut self, fetched: OutputLines) {
        let OutputLines { source, first_line, lines, size: _ } = fetched;
        if lines.is_empty() {
            // Nothing from there: not asked again until the stream changes, so that a stream
            // whose lines were removed meanwhile is not asked for in a loop.
            self.view.fetch_failed(source, first_line);
            if let Some(size) = self.size_of(source) {
                self.failed.insert(source, size);
            }
            return;
        }
        self.view.receive_lines(source, first_line, lines);
    }

    /// The document and live-screen subscriptions to ask for now.
    fn subscriptions(&mut self) -> Vec<DaemonRequest> {
        let Some(mut asked) = self.asked.take() else { return Vec::new() };
        let mut requests = Vec::new();
        if let Some(placement) = &self.placement {
            let document = placement.surface.document;
            if asked.document != Some(document) {
                let resume_after = self.view.begin_subscribe();
                requests.push(DaemonRequest::SubscribeDocument { document, resume_after });
                asked.document = Some(document);
            }
        }
        // A run that stopped running leaves the set without a request: the daemon ends its
        // screen subscription itself when the run finishes (`client.md` "unsubscribed").
        let running = self.running();
        for run in running.difference(&asked.screens) {
            requests.push(DaemonRequest::SubscribeScreen(*run));
            asked.awaiting_reset.insert(*run);
        }
        asked.awaiting_reset.retain(|run| running.contains(run));
        self.screens.retain(|run, _| running.contains(run));
        asked.screens = running;
        self.asked = Some(asked);
        requests
    }

    fn running(&self) -> BTreeSet<RunId> {
        self.view
            .document()
            .iter()
            .flat_map(|d| d.runs())
            .filter(|run| run.status == RunStatus::Running)
            .map(|run| run.id)
            .collect()
    }

    fn size_of(&self, source: OutputSource) -> Option<OutputSize> {
        let document = self.view.document()?;
        match source {
            OutputSource::Run(run) => document.run(run).map(|run| run.output),
            OutputSource::Cell(cell) => {
                document.cell(cell).and_then(Cell::output).map(|o| o.output)
            }
        }
    }

    // ---- what the daemon said ----------------------------------------------------------

    /// Where the shown surface is placed.
    #[must_use]
    pub fn placement(&self) -> Option<&Placement> {
        self.placement.as_ref()
    }

    /// The document, once its snapshot has arrived.
    #[must_use]
    pub fn document(&self) -> Option<&Document> {
        self.view.document()
    }

    /// The kernel session the surface shows: its live one, else the most recent one
    /// (spec §2.2: a surface binds at most one live kernel session).
    #[must_use]
    pub fn kernel(&self) -> Option<&KernelSessionInfo> {
        self.kernels
            .values()
            .rev()
            .find(|info| info.state.is_live())
            .or_else(|| self.kernels.values().next_back())
    }

    /// Whether the surface's kernel takes new runs now: it is live and not Raw level, where the
    /// whole session is one live cell (spec §4.2). A busy kernel queues them (spec §3.6).
    #[must_use]
    pub fn can_run(&self) -> bool {
        self.kernel().is_some_and(|info| info.state.is_live() && info.level != KernelLevel::Raw)
    }

    /// Where the kernel runs (spec §3.4: the header shows it when it is not the host).
    #[must_use]
    pub fn exec_env(&self) -> ExecEnv {
        self.kernel().map_or(ExecEnv::Host, |info| info.launch.env.clone())
    }

    /// The live screen of `run`, if it is held.
    #[must_use]
    pub fn screen(&self, run: RunId) -> Option<&LiveScreen> {
        self.screens.get(&run)
    }

    /// The running run whose program uses the alternate screen: its cell fills the pane
    /// (spec §3.5, §5.4).
    #[must_use]
    pub fn full_screen_run(&self) -> Option<RunId> {
        self.running()
            .into_iter()
            .find(|run| self.screens.get(run).is_some_and(|live| live.screen.alternate()))
    }

    /// What `cell` is, with its latest run and live screen.
    #[must_use]
    pub fn cell_view(&self, cell: CellId) -> Option<CellView<'_>> {
        let document = self.view.document()?;
        let cell = document.cell(cell)?;
        Some(match &cell.kind {
            CellKind::Command(command) => {
                let run = command.runs.last().and_then(|run| document.run(*run));
                let live = run
                    .filter(|run| run.status == RunStatus::Running)
                    .and_then(|run| self.screens.get(&run.id));
                CellView::Command { cell, command, run, live }
            }
            CellKind::Output(output) => CellView::BackgroundOutput { cell, output },
            CellKind::System(notice) => CellView::System { cell, notice },
            CellKind::Markdown { source } => CellView::Markdown { cell, source },
        })
    }

    /// The output of `cell`: its stream and size; `None` for a cell without output, and for a
    /// run that never started.
    #[must_use]
    pub fn output_of(&self, cell: CellId) -> Option<(OutputSource, OutputSize)> {
        let document = self.view.document()?;
        let cell = document.cell(cell)?;
        match &cell.kind {
            CellKind::Command(command) => {
                let run = document.run(*command.runs.last()?)?;
                (!run.never_started()).then_some((OutputSource::Run(run.id), run.output))
            }
            _ => cell.output().map(|output| (OutputSource::Cell(cell.id), output.output)),
        }
    }

    // ---- the window's own state ----------------------------------------------------------

    /// Whether `cell`'s output is hidden: the user's choice, else hidden for kernel startup
    /// output (spec §4.4 item 7).
    #[must_use]
    pub fn is_hidden(&self, cell: CellId) -> bool {
        if let Some(choice) = self.hidden.get(&cell) {
            return *choice;
        }
        self.view.document().and_then(|d| d.cell(cell)).is_some_and(|cell| {
            matches!(cell.kind, CellKind::System(SystemNotice::StartupOutput(_)))
        })
    }

    /// Whether `cell`'s output is collapsed: hidden, or shown as head and tail only (spec §3.4).
    #[must_use]
    pub fn is_collapsed(&self, cell: CellId) -> bool {
        self.is_hidden(cell) || self.view.is_collapsed(cell)
    }

    /// Collapses or expands `cell`'s output (spec §3.4): hidden output is shown; output shown
    /// as head and tail is shown whole; output shown whole goes back to head and tail when it
    /// is long, and is hidden otherwise.
    pub fn toggle_collapsed(&mut self, cell: CellId) {
        if self.is_hidden(cell) {
            self.hidden.insert(cell, false);
            self.restore_height(cell);
        } else if self.view.is_collapsed(cell) {
            self.expanded.insert(cell);
            self.view.set_expanded(cell, true);
        } else if self.expanded.remove(&cell) {
            self.view.set_expanded(cell, false);
        } else {
            self.hidden.insert(cell, true);
        }
    }

    // ---- layout and scrolling (spec §8.2) ------------------------------------------------

    /// The pane's geometry: its width in columns and its font.
    #[must_use]
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// Lays the document out for a new width or font.
    pub fn set_geometry(&mut self, geometry: Geometry) {
        if geometry != self.geometry {
            self.geometry = geometry;
            self.recorded.clear();
            self.view.set_layout(layout_of(geometry));
        }
    }

    /// The pane's body is `height` layout units high.
    pub fn set_viewport_height(&mut self, height: u64) {
        if self.view.viewport(self.viewport).is_some_and(|viewport| viewport.height != height) {
            self.view.set_viewport_height(self.viewport, height);
        }
    }

    /// A user scroll by `delta` layout units, negative up (spec §8.2: scrolling up stops
    /// following output).
    pub fn scroll_by(&mut self, delta: i64) {
        self.view.scroll_by(self.viewport, delta);
    }

    /// Scrolls to the end and follows output again (spec §8.2).
    pub fn scroll_to_end(&mut self) {
        self.view.scroll_to_end(self.viewport);
    }

    /// Whether the pane follows new output (spec §8.2 "Follow mode").
    #[must_use]
    pub fn follows_output(&self) -> bool {
        self.view.viewport(self.viewport).is_some_and(|viewport| viewport.follow_output)
    }

    /// The pane's scroll anchor, as a pane records it (spec §2.1 "Pane").
    #[must_use]
    pub fn scroll_anchor(&self) -> Option<ScrollAnchor> {
        self.view.viewport(self.viewport).map(|viewport| viewport.anchor)
    }

    /// The visible cells for this frame, with `overdraw` layout units above and below the
    /// viewport, and the output lines to fetch for them (spec §7.4 "viewport-sized IPC").
    pub fn frame(&mut self, overdraw: u64) -> PaneFrame {
        let Some(frame) = self.view.frame(self.viewport, overdraw) else {
            return PaneFrame::default();
        };
        let mut requests = Vec::new();
        for fetch in frame.fetch {
            let hidden = self.cell_of(fetch.source).is_some_and(|cell| self.is_hidden(cell));
            let failed = self
                .failed
                .get(&fetch.source)
                .is_some_and(|size| self.size_of(fetch.source).as_ref() == Some(size));
            if hidden || failed || self.asked.is_none() {
                // Not asked: the lines are not shown, the stream failed at this size, or there
                // is no connection. Not in flight either, so that a later frame may ask.
                self.view.fetch_failed(fetch.source, fetch.first_line);
                continue;
            }
            self.failed.remove(&fetch.source);
            requests.push(DaemonRequest::Fetch {
                source: fetch.source,
                first_line: fetch.first_line,
                max_lines: fetch.max_lines,
            });
        }

        // Cells this pane lays out differently: record their heights, then look again.
        let mut moved = false;
        for visible in &frame.visible.cells {
            moved |= self.record_height(visible);
        }
        let visible = match self.view.viewport(self.viewport) {
            Some(viewport) if moved => viewport.visible(self.view.index(), overdraw),
            _ => frame.visible,
        };

        let top_offset = i64::try_from(visible.top_offset).unwrap_or(i64::MAX);
        let row = self.geometry.row_height.max(1);
        let cells = visible
            .cells
            .iter()
            .map(|cell| {
                let chrome = self.chrome_of(cell.id);
                let shown = !self.is_hidden(cell.id) && self.output_of(cell.id).is_some();
                let output_rows = if shown {
                    cell.span.start.saturating_sub(chrome) / row
                        ..cell.span.end.saturating_sub(chrome).div_ceil(row)
                } else {
                    0..0
                };
                let live_top = self
                    .live_rows(cell.id)
                    .and_then(|_| self.recorded.get(&cell.id))
                    .map(|recorded| recorded.base);
                FrameCell {
                    id: cell.id,
                    top: i64::try_from(cell.top).unwrap_or(i64::MAX).saturating_sub(top_offset),
                    height: cell.height,
                    chrome,
                    output_rows,
                    live_top,
                }
            })
            .collect();
        PaneFrame { cells, requests }
    }

    /// Rows `rows` of `cell`'s output at the pane's width (spec §3.8), counted from its first
    /// output row.
    pub fn output_rows(&mut self, cell: CellId, rows: Range<u64>) -> Vec<OutputRow> {
        self.view.output_rows(cell, rows)
    }

    /// The cell that shows `source`.
    fn cell_of(&self, source: OutputSource) -> Option<CellId> {
        match source {
            OutputSource::Cell(cell) => Some(cell),
            OutputSource::Run(run) => self.view.document()?.run(run).map(|run| run.cell),
        }
    }

    /// The height of a cell's header and own text, as the document view counts it.
    fn chrome_of(&self, cell: CellId) -> u64 {
        let text_lines =
            self.view.document().and_then(|d| d.cell(cell)).map_or(0, |cell| match &cell.kind {
                CellKind::Command(command) => command.text.lines().count().max(1) as u64,
                CellKind::Markdown { source } => source.lines().count().max(1) as u64,
                CellKind::Output(_) | CellKind::System(SystemNotice::StartupOutput(_)) => 0,
                CellKind::System(_) => 1,
            });
        self.geometry
            .cell_chrome
            .saturating_add(text_lines.saturating_mul(self.geometry.row_height))
    }

    /// The rows a cell's live screen takes, while its run runs and the screen is held.
    fn live_rows(&self, cell: CellId) -> Option<u64> {
        match self.cell_view(cell)? {
            CellView::Command { live: Some(live), .. } => Some(live.rows()),
            _ => None,
        }
    }

    /// Gives the index back the height the document view counted for `cell`, when the height
    /// this pane recorded is still the one it holds. The next frame then asks for what the cell
    /// shows as the document view lays it out.
    fn restore_height(&mut self, cell: CellId) {
        let Some(recorded) = self.recorded.remove(&cell) else { return };
        if let Some(info) = self.view.index().info(cell)
            && info.revision == recorded.revision
            && info.height == recorded.total
        {
            self.view.set_measured(cell, info.revision, recorded.base);
        }
    }

    /// Records the height of a cell that this pane lays out differently from the document
    /// view; returns whether the index changed.
    fn record_height(&mut self, visible: &VisibleCell) -> bool {
        let id = visible.id;
        let current = visible.height;
        let base = match self.recorded.get(&id) {
            Some(recorded)
                if recorded.revision == visible.revision && recorded.total == current =>
            {
                recorded.base
            }
            _ => current,
        };
        let total = if self.is_hidden(id) {
            self.chrome_of(id)
        } else if let Some(rows) = self.live_rows(id) {
            base.saturating_add(rows.saturating_mul(self.geometry.row_height))
        } else {
            // Laid out as the document view counts it again: give the index back its height.
            return match self.recorded.remove(&id) {
                Some(recorded)
                    if recorded.revision == visible.revision
                        && recorded.total == current
                        && recorded.base != current =>
                {
                    self.view.set_measured(id, visible.revision, recorded.base)
                }
                _ => false,
            };
        };
        self.recorded.insert(id, Recorded { revision: visible.revision, base, total });
        total != current && self.view.set_measured(id, visible.revision, total)
    }
}

/// The document view's layout for a geometry.
fn layout_of(geometry: Geometry) -> Layout {
    Layout {
        width_cols: geometry.cols.max(1),
        metrics: geometry.metrics,
        row_height: geometry.row_height.max(1),
        cell_chrome: geometry.cell_chrome,
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
