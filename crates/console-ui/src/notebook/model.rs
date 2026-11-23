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
//! as the document view counts it (`chrome + rows × row_height`). The view is told what this
//! pane draws besides: a running run's live screen adds its rows below the output
//! ([`DocumentView::set_extra_rows`]), and hidden output (kernel startup output, spec §4.4
//! item 7; output the user collapsed) takes none ([`DocumentView::set_output_hidden`]). Rows
//! the pane draws in a cell's chrome are counted there too ([`DocumentView::set_header_rows`]):
//! Markdown rendered taller than its source, and what the pane asks for itself
//! ([`NotebookModel::set_pane_rows`]: an editor, the run history). Below the output and the
//! live screen are the typed output items of what the cell shows, and the switch and view of
//! its recognized output (spec §9.1, §9.3; [`crate::rich`]): their rows are counted too
//! ([`DocumentView::set_item_rows`]), and a rendered view replaces the output's rows
//! ([`DocumentView::set_output_replaced`]).
//!
//! # Earlier runs (spec §3.6)
//!
//! A command cell shows its latest run, or one of its earlier runs the user chose
//! ([`NotebookModel::show_run`]); the output of the run shown is fetched and laid out like any.
//! A run that starts in the cell shows the latest run again.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use console_client::find::{Direction, Origin};
use console_document_view::{
    DocumentView, Layout, OutputRow, ScrollAnchor, ViewConfig, ViewportId,
};
use console_domain::document::{
    Cell, CellKind, CommandCell, Document, DocumentChange, OutputCell, SystemNotice,
};
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, ItemId, KernelSessionId, RunId, SurfaceId};
use console_domain::item::OutputItem;
use console_domain::kernel::{KernelLevel, KernelSessionInfo};
use console_domain::output::{OutputSize, OutputSource};
use console_domain::run::{Run, RunStatus};
use console_domain::screen::{Screen, ScreenUpdate};
use console_domain::search::{SearchMatch, SearchPosition, SearchScope};
use console_domain::workspace::ScrollAnchor as PaneAnchor;

use crate::daemon::{DaemonEvent, DaemonRequest, OutputLines, Placement, RequestKind};
use crate::markdown::{self, Rendered};
use crate::rich::recognize::{MAX_RECOGNIZED_BYTES, may_recognize, worth_fetching};
use crate::rich::store::{Block, RichLayout, RichStore, SharedRich};
use crate::terminal::used_rows;

/// Layout units per logical pixel. Heights are integers so that a long document adds up
/// exactly (`console-document-view`, "Units").
pub const UNITS_PER_PX: u64 = 64;

/// How often a stream whose fetch failed or came back empty is asked again at the same size
/// *(tunable)*, each time after the pane's retry delay; then not until the stream changes.
///
/// The daemon may announce that a run's output grew a moment before it can serve the lines
/// (they are being flushed, spec §10.2), and a run that has finished does not grow again: a
/// failure that were never retried would leave those rows blank for good.
pub const MAX_FETCH_RETRIES: u32 = 5;

/// Rows shown above a line that find scrolls to ([`NotebookModel::reveal`], *tunable*).
pub const REVEAL_CONTEXT_ROWS: u64 = 2;

/// Times one frame lays the view out again to keep a revealed line where it goes, as the rows
/// it counted move it ([`NotebookModel::frame`], *tunable*). Each pass counts only lines that
/// came before the frame, so few are needed.
const REVEAL_PASSES: u32 = 3;

/// Bytes of a match's segment before it that the find bar reads out with it *(tunable)*.
const MATCH_EXCERPT_BEFORE: usize = 20;

/// Where a match of a find is among the rows of its cell ([`NotebookModel::match_place`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchPlace {
    /// The cell.
    pub cell: CellId,
    /// The output row its logical line starts at (counted as `DocumentView::output_rows`
    /// counts them).
    pub row: u64,
    /// Its bytes in the text of its logical line.
    pub bytes: Range<usize>,
    /// The text of its segment from a little before it (untrusted output).
    pub excerpt: String,
}

/// The next step towards recognizing a finished run's output ([`NotebookModel::next_recognition`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecognitionStep {
    /// The pane holds the whole output: here is its text.
    FromCache {
        /// The run.
        run: RunId,
        /// Its output.
        text: String,
    },
    /// Fetch the output's first line (into the line cache): whether the rest is worth fetching
    /// depends on it. The run is asked for again once the line is here
    /// ([`RichStore::recognize_later`]).
    FirstLine {
        /// The run.
        run: RunId,
        /// Its stream.
        source: OutputSource,
        /// Its first line kept.
        line: u64,
    },
    /// Fetch the whole output, outside the line cache (`DaemonRequest::FetchText`).
    Fetch {
        /// The run.
        run: RunId,
        /// Its stream.
        source: OutputSource,
        /// Its size.
        size: OutputSize,
    },
}

/// A stream whose last fetch failed or came back empty (spec §7.4 kind 2).
#[derive(Debug, Clone, Copy)]
struct FetchFailure {
    /// The stream's size when it failed.
    size: OutputSize,
    /// Retries made at this size.
    retries: u32,
    /// Not asked again until [`NotebookModel::retry_fetches`] lets it, or the size changes.
    held: bool,
}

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
    /// Where its typed output items and recognized view start, from its top edge, when it has
    /// any ([`NotebookModel::blocks`]).
    pub items_top: Option<u64>,
    /// The rows of those inside the window, counted from their first row.
    pub item_rows: Range<u64>,
}

/// What the pane draws in one frame, and what to ask the daemon for.
#[derive(Debug, Clone, PartialEq, Default)]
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

/// The notebook of one pane: what the daemon said, the view of it, and what was asked for.
pub struct NotebookModel {
    view: DocumentView,
    viewport: ViewportId,
    geometry: Geometry,
    placement: Option<Placement>,
    /// The kernel sessions of the placed surface, by ID.
    kernels: BTreeMap<KernelSessionId, KernelSessionInfo>,
    screens: BTreeMap<RunId, LiveScreen>,
    /// Cells whose collapsed output the user expanded (spec §3.4 "show all").
    expanded: BTreeSet<CellId>,
    /// Cells the document view was given a live screen's rows for.
    live_cells: BTreeSet<CellId>,
    /// Streams whose last fetch failed or came back empty, at the size they had then: held
    /// until a retry is due ([`MAX_FETCH_RETRIES`]) or the stream changes.
    failed: HashMap<OutputSource, FetchFailure>,
    /// A fetch of an item, an image, or an output's text found the link with no room for it:
    /// a frame after the retry delay asks again ([`Self::retry_fetches`]).
    rich_busy: bool,
    /// `None` while there is no connection.
    asked: Option<Asked>,
    /// Runs that started since [`Self::take_started`] was last called, in order.
    started: Vec<RunId>,
    /// The line find went to ([`NotebookModel::reveal`]): kept in view while the rows above
    /// it are counted, until the pane is moved otherwise.
    revealed: Option<(CellId, OutputSource, u64)>,
    /// Markdown cells as rendered: the revision and width they were rendered at.
    markdown: HashMap<CellId, (u64, u32, Arc<Rendered>)>,
    /// Rows each Markdown cell's rendering takes beyond its source lines.
    markdown_rows: HashMap<CellId, u64>,
    /// The Markdown cells must be rendered again: the document or the width changed.
    markdown_dirty: bool,
    /// Rows the pane draws in a cell's chrome for its own reasons, in place of what the cell's
    /// rendering takes.
    pane_rows: HashMap<CellId, u64>,
    /// Cells the document view was given rows of the chrome for.
    header_cells: BTreeSet<CellId>,
    /// Typed output items and recognized output (spec §9.1–§9.5).
    rich: RichStore,
    /// Cells the document view was given item rows for.
    item_cells: BTreeSet<CellId>,
    /// Cells whose output the document view was told is replaced by a rendered view.
    replaced_cells: BTreeSet<CellId>,
    /// Width of one terminal column, in layout units.
    cell_width: u64,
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
            expanded: BTreeSet::new(),
            live_cells: BTreeSet::new(),
            failed: HashMap::new(),
            rich_busy: false,
            asked: None,
            started: Vec::new(),
            revealed: None,
            markdown: HashMap::new(),
            markdown_rows: HashMap::new(),
            markdown_dirty: false,
            pane_rows: HashMap::new(),
            header_cells: BTreeSet::new(),
            rich: RichStore::new(),
            item_cells: BTreeSet::new(),
            replaced_cells: BTreeSet::new(),
            cell_width: 8 * UNITS_PER_PX,
        }
    }

    // ---- the connection --------------------------------------------------------------

    /// A connection to daemon process `instance` is open. Another instance than before voids
    /// the document's sequence numbers, its lines and the live screens (spec §7.2). Nothing is
    /// asked until the placement arrives.
    pub fn connected(&mut self, instance: [u8; 16]) {
        if self.view.bind_instance(instance) {
            self.screens.clear();
            self.failed.clear();
            self.item_cells.clear();
            self.replaced_cells.clear();
        }
        self.rich.connected();
        self.asked = Some(Asked::default());
    }

    /// The connection ended. What is shown stays until the next connection says otherwise.
    pub fn disconnected(&mut self) {
        self.asked = None;
        for screen in self.screens.values_mut() {
            screen.partial = false;
        }
    }

    /// Places the pane: the surface it shows, where (spec §2.2); `None` shows nothing. Returns
    /// what to ask next (the document's subscription, once connected).
    pub fn place(&mut self, placement: Option<Placement>) -> Vec<DaemonRequest> {
        self.set_placement(placement);
        self.subscriptions()
    }

    /// The document this pane shows, if it is placed.
    #[must_use]
    pub fn document_id(&self) -> Option<DocumentId> {
        self.placement.as_ref().map(|placement| placement.surface.document)
    }

    /// Whether `source` is output of the document this pane shows: a run of it, or a cell of
    /// it that holds output.
    #[must_use]
    pub fn has_source(&self, source: OutputSource) -> bool {
        self.size_of(source).is_some()
    }

    /// Whether the pane watches the live screen of `run`.
    #[must_use]
    pub fn watches_screen(&self, run: RunId) -> bool {
        self.screens.contains_key(&run)
            || self.asked.as_ref().is_some_and(|a| a.screens.contains(&run))
    }

    /// The live screens the pane watches: their subscriptions end when the pane is closed.
    #[must_use]
    pub fn watched_screens(&self) -> Vec<RunId> {
        self.asked.as_ref().map(|asked| asked.screens.iter().copied().collect()).unwrap_or_default()
    }

    /// Applies what the daemon said, and returns what to ask next.
    pub fn apply(&mut self, event: DaemonEvent) -> Vec<DaemonRequest> {
        let mut requests = Vec::new();
        match event {
            DaemonEvent::Kernel(info) => {
                if self.surface() == Some(info.surface) {
                    self.kernels.insert(info.id, info);
                }
            }
            DaemonEvent::Snapshot(snapshot) => {
                let ours = self.placement.as_ref().map(|p| p.surface.document);
                if ours == Some(snapshot.document) {
                    match Document::from_snapshot(snapshot) {
                        Ok(document) => {
                            self.view.install_snapshot(document);
                            self.markdown_dirty = true;
                            self.forget_removed_items();
                        }
                        Err(error) => {
                            tracing::warn!(%error, "the document snapshot is inconsistent");
                            self.resubscribe();
                        }
                    }
                }
            }
            DaemonEvent::Delta(delta) => {
                let ours = self.view.document().map(Document::id);
                if ours == Some(delta.document) {
                    let before = self.running();
                    match self.view.apply_delta(&delta) {
                        Ok(_) => {
                            let after = self.running();
                            for run in after.difference(&before) {
                                // A run that starts in a cell shows it (spec §3.6).
                                if let Some(cell) = self.view.document().and_then(|d| d.run(*run)) {
                                    let cell = cell.cell;
                                    self.view.set_shown_run(cell, None);
                                }
                                self.started.push(*run);
                            }
                            self.markdown_dirty |= delta.changes.iter().any(|change| {
                                matches!(
                                    change,
                                    DocumentChange::CellInserted { .. }
                                        | DocumentChange::CellUpdated(_)
                                        | DocumentChange::CellDeleted(_)
                                )
                            });
                            if delta.changes.iter().any(|change| {
                                matches!(
                                    change,
                                    DocumentChange::ItemRemoved(_) | DocumentChange::CellDeleted(_)
                                )
                            }) {
                                self.forget_removed_items();
                            }
                        }
                        Err(error) => {
                            tracing::debug!(%error, "a document delta does not apply; subscribing again");
                            self.resubscribe();
                        }
                    }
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
            DaemonEvent::Lines(lines) => {
                if self.has_source(lines.source) {
                    self.store_lines(lines);
                }
            }
            DaemonEvent::ItemContent(content) => {
                if let Some(item) = self.view.document().and_then(|d| d.item(content.item)) {
                    let item = item.clone();
                    self.rich.content_arrived(&item, content);
                }
            }
            DaemonEvent::Image { item, bytes } => {
                if let Some(item) = self.view.document().and_then(|d| d.item(item)) {
                    let item = item.clone();
                    self.rich.image_arrived(&item, bytes);
                }
            }
            // The input editor's and the find bar's answers: the pane passes them on. The
            // workbench's and the clipboard's are the window's; the last input is the pane's
            // typing indicator.
            DaemonEvent::Completions { .. }
            | DaemonEvent::LastInput { .. }
            | DaemonEvent::History { .. }
            | DaemonEvent::SearchResults { .. }
            | DaemonEvent::SearchBusy { .. }
            | DaemonEvent::PathTranslated { .. }
            | DaemonEvent::LinkResolved { .. }
            | DaemonEvent::Workbench(_)
            | DaemonEvent::WorkbenchChanged(_)
            | DaemonEvent::WorkbenchEnded(_)
            | DaemonEvent::Answered { .. }
            | DaemonEvent::PaneDraft { .. }
            | DaemonEvent::Clipboard(_)
            | DaemonEvent::ClipboardSettled(_)
            | DaemonEvent::Text { .. } => {}
            // Not a failure: the item and the image are asked for again by a frame after the
            // retry delay (the pane asks again for the text).
            DaemonEvent::NoRoom(request) => {
                self.rich.not_sent(&request);
                self.rich_busy = true;
            }
            DaemonEvent::Failed { request, error } => {
                // The daemon's messages carry no terminal output and no command text
                // (`docs/protocols/client.md` "Errors"); still, debug level only.
                tracing::debug!(?request, %error, "a request failed");
                // A failed subscription is not asked for again on this connection; a stream
                // whose fetch failed is not asked again until it changes.
                match request {
                    RequestKind::Fetch { source, first_line } => {
                        self.fetch_failed(source, first_line);
                    }
                    RequestKind::Item(item) => self.rich.content_failed(item),
                    _ => {}
                }
            }
        }
        requests.extend(self.subscriptions());
        requests
    }

    fn surface(&self) -> Option<SurfaceId> {
        self.placement.as_ref().map(|placement| placement.surface.id)
    }

    fn set_placement(&mut self, placement: Option<Placement>) {
        let same_surface = self.surface() == placement.as_ref().map(|p| p.surface.id);
        if !same_surface {
            // Another surface: start from nothing (a view holds one document).
            let height = self.view.viewport(self.viewport).map_or(0, |viewport| viewport.height);
            let mut view = DocumentView::new(ViewConfig::default(), layout_of(self.geometry));
            // Where the pane was left (spec §2.1 "Pane"): following output, or at a cell.
            let (anchor, follow) = match placement.as_ref() {
                Some(p) if !p.follow => match p.scroll {
                    Some(at) => (ScrollAnchor { cell: Some(at.cell), row: 0 }, false),
                    None => (ScrollAnchor::default(), false),
                },
                _ => (ScrollAnchor::default(), true),
            };
            self.viewport = view.add_viewport(height, anchor, follow);
            self.view = view;
            self.kernels.clear();
            self.screens.clear();
            self.expanded.clear();
            self.live_cells.clear();
            self.failed.clear();
            self.started.clear();
            self.revealed = None;
            self.markdown.clear();
            self.markdown_rows.clear();
            self.pane_rows.clear();
            self.header_cells.clear();
            self.rich = self.rich.fresh();
            self.item_cells.clear();
            self.replaced_cells.clear();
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
            // Nothing from there: held, so that a stream whose lines were removed meanwhile is
            // not asked for in a loop; retried a few times, in case they were not there yet.
            self.fetch_failed(source, first_line);
            return;
        }
        self.failed.remove(&source);
        self.view.receive_lines(source, first_line, lines);
    }

    /// A fetch of `source` failed, came back empty, or could not be sent: the range is not in
    /// flight any more, and the stream is held at its size until a retry is due.
    pub fn fetch_failed(&mut self, source: OutputSource, first_line: u64) {
        self.view.fetch_failed(source, first_line);
        let Some(size) = self.size_of(source) else { return };
        let retries = self
            .failed
            .get(&source)
            .filter(|failure| failure.size == size)
            .map_or(0, |f| f.retries);
        self.failed.insert(source, FetchFailure { size, retries, held: true });
    }

    /// Whether a held stream may still be retried: the pane then calls
    /// [`Self::retry_fetches`] after its retry delay.
    #[must_use]
    pub fn fetch_retry_pending(&self) -> bool {
        self.rich_busy
            || self
                .failed
                .values()
                .any(|failure| failure.held && failure.retries < MAX_FETCH_RETRIES)
    }

    /// Lets the next frame ask again for every held stream that has retries left. Returns
    /// whether any was let go.
    pub fn retry_fetches(&mut self) -> bool {
        let mut any = std::mem::take(&mut self.rich_busy);
        for failure in self.failed.values_mut() {
            if failure.held && failure.retries < MAX_FETCH_RETRIES {
                failure.held = false;
                failure.retries += 1;
                any = true;
            }
        }
        any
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

    /// The runs that started while this pane watched, since the last call: a starting run
    /// takes the keyboard focus (spec §3.5). A run found running in a snapshot did not start
    /// now and is not listed.
    pub fn take_started(&mut self) -> Vec<RunId> {
        std::mem::take(&mut self.started)
    }

    /// Whether `run` is running.
    #[must_use]
    pub fn is_running(&self, run: RunId) -> bool {
        self.view
            .document()
            .and_then(|document| document.run(run))
            .is_some_and(|run| run.status == RunStatus::Running)
    }

    /// The run that is running, the most recent one if several are (one per kernel session,
    /// spec §3.6): what Ctrl+C in an empty input editor interrupts (spec §3.5).
    #[must_use]
    pub fn running_run(&self) -> Option<RunId> {
        // Run IDs are UUIDv7: a later run has a larger ID.
        self.running().into_iter().next_back()
    }

    /// Whether the input editor may submit a command now: the document is here, and its kernel
    /// is not a Raw-level session, which is one live cell (spec §4.2). A busy kernel queues the
    /// command (spec §3.6); a surface without a live kernel gets one.
    #[must_use]
    pub fn takes_submissions(&self) -> bool {
        self.view.document().is_some()
            && !self
                .kernel()
                .is_some_and(|info| info.state.is_live() && info.level == KernelLevel::Raw)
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
        let shown = self.view.shown_run(cell);
        let cell = document.cell(cell)?;
        Some(match &cell.kind {
            CellKind::Command(command) => {
                let run = shown.or_else(|| command.runs.last().copied());
                let run = run.and_then(|run| document.run(run));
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
        let shown = self.view.shown_run(cell);
        let cell = document.cell(cell)?;
        match &cell.kind {
            CellKind::Command(command) => {
                let run = document.run(shown.or_else(|| command.runs.last().copied())?)?;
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
        self.view.is_output_hidden(cell)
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
        self.revealed = None;
        // A rendered view in place of the output is hidden with the rest.
        if self.shows_rendered_view(cell) && !self.is_hidden(cell) {
            self.view.set_output_hidden(cell, true);
            return;
        }
        if self.is_hidden(cell) {
            self.view.set_output_hidden(cell, false);
        } else if self.view.is_collapsed(cell) {
            self.expanded.insert(cell);
            self.view.set_expanded(cell, true);
        } else if self.expanded.remove(&cell) {
            self.view.set_expanded(cell, false);
        } else {
            self.view.set_output_hidden(cell, true);
        }
    }

    // ---- cells: the run shown, neighbours, Markdown (spec §3.6, §3.7) ----------------------

    /// The run `cell` shows: one of its earlier runs ([`Self::show_run`]), else its latest.
    #[must_use]
    pub fn shown_run(&self, cell: CellId) -> Option<RunId> {
        let document = self.view.document()?;
        let CellKind::Command(command) = &document.cell(cell)?.kind else { return None };
        self.view.shown_run(cell).or_else(|| command.runs.last().copied())
    }

    /// Whether `cell` shows one of its earlier runs rather than its latest.
    #[must_use]
    pub fn shows_earlier_run(&self, cell: CellId) -> bool {
        self.view.shown_run(cell).is_some()
    }

    /// Shows `run`, one of the runs of command cell `cell`, in its place; the latest run, or
    /// `None`, shows the latest again (spec §3.6: each earlier run "one click away, with its own
    /// output"). Its lines are fetched by the next frames like any others.
    pub fn show_run(&mut self, cell: CellId, run: Option<RunId>) {
        self.revealed = None;
        let latest = self.view.document().and_then(|document| match &document.cell(cell)?.kind {
            CellKind::Command(command) => command.runs.last().copied(),
            _ => None,
        });
        let run = run.filter(|run| Some(*run) != latest);
        self.view.set_shown_run(cell, run);
    }

    /// The cell before `cell` in the document.
    #[must_use]
    pub fn cell_before(&self, cell: CellId) -> Option<CellId> {
        let index = self.view.index();
        let at = index.index_of(cell)?;
        index.get(at.checked_sub(1)?).map(|info| info.id)
    }

    /// The cell after `cell` in the document.
    #[must_use]
    pub fn cell_after(&self, cell: CellId) -> Option<CellId> {
        let index = self.view.index();
        let at = index.index_of(cell)?;
        index.get(at + 1).map(|info| info.id)
    }

    /// The document's last cell.
    #[must_use]
    pub fn last_cell(&self) -> Option<CellId> {
        self.view.document()?.cells().last().map(|cell| cell.id)
    }

    /// The cell right after `after` (`None`: the first cell): where a cell inserted after
    /// `after` is.
    #[must_use]
    pub fn cell_following(&self, after: Option<CellId>) -> Option<CellId> {
        match after {
            Some(after) => self.cell_after(after),
            None => self.view.document()?.cells().first().map(|cell| cell.id),
        }
    }

    /// Where `cell` goes when it moves one place up or down: the cell it follows afterwards
    /// (`None`: the start), or no move at all when it is first or last (spec §3.6 "moved").
    #[must_use]
    pub fn move_target(&self, cell: CellId, up: bool) -> Option<Option<CellId>> {
        let index = self.view.index();
        let at = index.index_of(cell)?;
        if up {
            let before = at.checked_sub(1)?;
            Some(before.checked_sub(1).and_then(|two| index.get(two)).map(|info| info.id))
        } else {
            Some(Some(index.get(at + 1)?.id))
        }
    }

    /// Scrolls so that the top of `cell` is in the pane, when it is not (a cell the keyboard
    /// moved to, spec §8.5). Follow mode ends unless that is the end.
    pub fn reveal_cell(&mut self, cell: CellId) {
        let index = self.view.index();
        let (Some(top), Some(viewport)) =
            (index.offset_of(cell), self.view.viewport(self.viewport))
        else {
            return;
        };
        let shown = viewport.top(index);
        let bottom = shown.saturating_add(viewport.height);
        let header = top.saturating_add(self.geometry.cell_chrome);
        if top < shown || header > bottom {
            self.revealed = None;
            self.view.scroll_to_offset(self.viewport, top);
        }
    }

    /// Markdown cell `cell` as rendered at the pane's width, once a frame rendered it.
    #[must_use]
    pub fn markdown(&self, cell: CellId) -> Option<Arc<Rendered>> {
        let document = self.view.document()?;
        let revision = document.cell(cell)?.revision;
        let (at, cols, rendered) = self.markdown.get(&cell)?;
        (*at == revision && *cols == self.geometry.cols).then(|| Arc::clone(rendered))
    }

    /// Rows the pane draws in `cell`'s chrome besides its text, in place of what a Markdown
    /// cell's rendering takes: an editor, the run history; 0 for none. Counted from the next
    /// frame.
    pub fn set_pane_rows(&mut self, cell: CellId, rows: u64) {
        if rows == 0 {
            self.pane_rows.remove(&cell);
        } else {
            self.pane_rows.insert(cell, rows);
        }
    }

    /// Renders the Markdown cells that changed or whose width changed, and counts the rows
    /// each takes beyond its source lines (spec §3.7). O(Markdown cells) when something
    /// changed, nothing otherwise.
    fn render_markdown(&mut self) {
        self.markdown_dirty = false;
        let Some(document) = self.view.document() else {
            self.markdown.clear();
            self.markdown_rows.clear();
            return;
        };
        let cols = self.geometry.cols;
        let mut kept = HashMap::new();
        let mut rows = HashMap::new();
        for cell in document.cells() {
            let CellKind::Markdown { source } = &cell.kind else { continue };
            let rendered = match self.markdown.remove(&cell.id) {
                Some(entry) if entry.0 == cell.revision && entry.1 == cols => entry,
                _ => (cell.revision, cols, Arc::new(markdown::render(source, cols))),
            };
            let lines = source.lines().count().max(1) as u64;
            let extra = (rendered.2.rows.len() as u64).saturating_sub(lines);
            if extra > 0 {
                rows.insert(cell.id, extra);
            }
            kept.insert(cell.id, rendered);
        }
        self.markdown = kept;
        self.markdown_rows = rows;
    }

    /// Tells the document view the rows of each cell's chrome beyond its text: the pane's own
    /// where it asked for them, else what a Markdown cell's rendering takes.
    fn give_header_rows(&mut self) {
        if self.markdown_dirty {
            self.render_markdown();
        }
        let mut wanted: BTreeMap<CellId, u64> =
            self.markdown_rows.iter().map(|(cell, rows)| (*cell, *rows)).collect();
        for (cell, rows) in &self.pane_rows {
            wanted.insert(*cell, *rows);
        }
        for cell in std::mem::take(&mut self.header_cells) {
            if !wanted.contains_key(&cell) {
                self.view.set_header_rows(cell, 0);
            }
        }
        for (cell, rows) in &wanted {
            self.view.set_header_rows(*cell, *rows);
        }
        self.header_cells = wanted.into_keys().collect();
    }

    // ---- typed output items and recognized output (spec §9.1–§9.5) ------------------------

    /// The pane's typed output items and recognized output.
    #[must_use]
    pub fn rich(&self) -> &RichStore {
        &self.rich
    }

    /// The pane's typed output items and recognized output, to change (sorts, jobs done).
    pub fn rich_mut(&mut self) -> &mut RichStore {
        &mut self.rich
    }

    /// Counts the pane's items in `shared`, the bounds every pane of the window's process
    /// shares (spec §9.5: per kernel session), from now on.
    pub fn share_rich(&mut self, shared: SharedRich) {
        let mut rich = RichStore::with_shared(shared);
        rich.set_layout(self.rich.layout());
        self.rich = rich;
    }

    /// Whether the document this pane shows holds typed output item `item`.
    #[must_use]
    pub fn has_item(&self, item: ItemId) -> bool {
        self.view.document().is_some_and(|document| document.item(item).is_some())
    }

    /// The width of one terminal column, in layout units: images and tables are laid out with
    /// it.
    pub fn set_cell_width(&mut self, units: u64) {
        self.cell_width = units.max(1);
    }

    /// The output stream `cell` shows (its shown run's, or its own), whose items it shows.
    fn shown_source(&self, cell: CellId) -> Option<OutputSource> {
        let document = self.view.document()?;
        let found = document.cell(cell)?;
        match &found.kind {
            CellKind::Command(command) => {
                let run = self.view.shown_run(cell).or_else(|| command.runs.last().copied())?;
                Some(OutputSource::Run(run))
            }
            CellKind::Output(_) | CellKind::System(SystemNotice::StartupOutput(_)) => {
                Some(OutputSource::Cell(cell))
            }
            _ => None,
        }
    }

    /// The typed output items `cell` shows: those of the run it shows, or its own, in the
    /// order they were made; none while its output is hidden.
    #[must_use]
    pub fn items_of(&self, cell: CellId) -> Vec<&OutputItem> {
        let Some(document) = self.view.document() else { return Vec::new() };
        if self.is_hidden(cell) {
            return Vec::new();
        }
        match self.shown_source(cell) {
            Some(source) => document.items_of(source).collect(),
            None => Vec::new(),
        }
    }

    /// The run whose recognized output `cell` offers, if any: its shown run.
    fn recognizable_run(&self, cell: CellId) -> Option<RunId> {
        match self.shown_source(cell)? {
            OutputSource::Run(run) => Some(run),
            OutputSource::Cell(_) => None,
        }
    }

    /// What `cell` shows below its output and live screen, in order, with the rows of each:
    /// the switch and view of its recognized output, then its items ([`crate::rich::store`]).
    #[must_use]
    pub fn blocks(&self, cell: CellId) -> Vec<(Block, u64)> {
        if self.is_hidden(cell) {
            return Vec::new();
        }
        let items = self.items_of(cell);
        let run = self.recognizable_run(cell);
        self.rich
            .blocks(run, &items)
            .into_iter()
            .map(|block| {
                let item = match block {
                    Block::Item { item } => items.iter().find(|i| i.id == item).copied(),
                    _ => None,
                };
                let rows = self.rich.block_rows(&block, item);
                (block, rows)
            })
            .collect()
    }

    /// Switches `cell` between its output and the rendered view of its recognized output
    /// (spec §9.3: the plain output stays the default).
    pub fn toggle_rendered_view(&mut self, cell: CellId) {
        if let Some(run) = self.recognizable_run(cell) {
            self.revealed = None;
            self.rich.toggle_alternative(run);
            self.give_item_rows();
        }
    }

    /// Whether `cell` shows a rendered view in place of its output.
    #[must_use]
    pub fn shows_rendered_view(&self, cell: CellId) -> bool {
        self.recognizable_run(cell).is_some_and(|run| self.rich.shows_alternative(run))
    }

    /// The next step towards recognizing a finished run's whole output (spec §9.3), one run at
    /// a time: its text from the lines the pane holds, when it holds them all; else, when its
    /// first line could begin one of the formats ([`worth_fetching`]), its stream to fetch
    /// whole. A run whose lines the pane is fetching waits for them; one whose first line
    /// begins none of the formats is plain output. The caller hands the text to the store
    /// ([`RichStore::recognize_output`]).
    pub fn next_recognition(&mut self) -> Option<RecognitionStep> {
        if self.rich.recognizing() {
            return None;
        }
        for run in self.rich.wanted_runs() {
            let Some(found) = self.view.document().and_then(|d| d.run(run)) else { continue };
            let (finished, size) = (found.is_finished(), found.output);
            let source = OutputSource::Run(run);
            if !may_recognize(finished, &size) {
                self.rich.recognition_failed(run);
                continue;
            }
            if self.view.in_flight(source) || self.failed.contains_key(&source) {
                continue;
            }
            if let Some(text) = self.cached_text(source, size) {
                self.rich.begin_recognition(run);
                return Some(RecognitionStep::FromCache { run, text });
            }
            let promising = match self.view.cache().peek(source, size.first_line) {
                Some(first) => worth_fetching(first.text.text()),
                // Its first line is not here (its cell shows its end): that line first.
                None => {
                    self.rich.begin_recognition(run);
                    let line = size.first_line;
                    return Some(RecognitionStep::FirstLine { run, source, line });
                }
            };
            if promising {
                self.rich.begin_recognition(run);
                return Some(RecognitionStep::Fetch { run, source, size });
            }
            self.rich.recognition_failed(run);
        }
        None
    }

    /// The whole text of lines `size.first_line..size.lines` of `source`, when the pane holds
    /// every one of them: segments that continue are joined, markers left out (as a copy of
    /// the output is). `None` past [`MAX_RECOGNIZED_BYTES`].
    fn cached_text(&self, source: OutputSource, size: OutputSize) -> Option<String> {
        let cache = self.view.cache();
        let mut text = String::new();
        let mut continues = false;
        for index in size.first_line..size.lines {
            let line = cache.peek(source, index)?;
            if line.is_marker() {
                continue;
            }
            if !text.is_empty() && !continues {
                text.push('\n');
            }
            text.push_str(line.text.text());
            continues = line.continues;
            if text.len() as u64 > MAX_RECOGNIZED_BYTES {
                return None;
            }
        }
        Some(text)
    }

    /// Forgets what the store holds of items the document no longer has.
    fn forget_removed_items(&mut self) {
        if let Some(document) = self.view.document() {
            self.rich.retain_items(|item| document.item(item).is_some());
        }
    }

    /// Tells the document view the rows each cell takes below its output for its items and
    /// recognized view, and whose output a rendered view replaces. O(items + recognized runs).
    fn give_item_rows(&mut self) {
        self.rich.set_layout(RichLayout {
            cols: self.geometry.cols.max(1),
            cell_px: px_of(i64::try_from(self.cell_width).unwrap_or(i64::MAX)),
            row_px: px_of(i64::try_from(self.geometry.row_height).unwrap_or(i64::MAX)),
        });
        let mut cells: BTreeSet<CellId> = BTreeSet::new();
        if let Some(document) = self.view.document() {
            for item in document.items() {
                let cell = match item.target {
                    OutputSource::Run(run) => document.run(run).map(|run| run.cell),
                    OutputSource::Cell(cell) => Some(cell),
                };
                if let Some(cell) = cell.filter(|c| self.shown_source(*c) == Some(item.target)) {
                    cells.insert(cell);
                }
            }
            for run in self.rich.recognized_runs() {
                if let Some(cell) = document.run(run).map(|run| run.cell)
                    && self.recognizable_run(cell) == Some(run)
                {
                    cells.insert(cell);
                }
            }
        }
        let mut rows: BTreeMap<CellId, u64> = BTreeMap::new();
        let mut replaced: BTreeSet<CellId> = BTreeSet::new();
        for cell in cells {
            let total: u64 = self.blocks(cell).iter().map(|(_, rows)| *rows).sum();
            if total > 0 {
                rows.insert(cell, total);
            }
            if self.shows_rendered_view(cell) && !self.is_hidden(cell) {
                replaced.insert(cell);
            }
        }
        for cell in std::mem::take(&mut self.item_cells) {
            if !rows.contains_key(&cell) {
                self.view.set_item_rows(cell, 0);
            }
        }
        for (cell, count) in &rows {
            self.view.set_item_rows(*cell, *count);
        }
        self.item_cells = rows.into_keys().collect();
        for cell in std::mem::take(&mut self.replaced_cells) {
            if !replaced.contains(&cell) {
                self.view.set_output_replaced(cell, false);
            }
        }
        for cell in &replaced {
            self.view.set_output_replaced(*cell, true);
        }
        self.replaced_cells = replaced;
    }

    /// The items in view in this frame, and the runs whose output to recognize: contents and
    /// images are asked for (when connected), recognized Markdown is rendered again at a new
    /// width. Returns the requests to send.
    fn rich_frame(&mut self, visible: &[CellId]) -> Vec<DaemonRequest> {
        let mut in_view: Vec<OutputItem> = Vec::new();
        let mut recognize: Vec<RunId> = Vec::new();
        let mut rendered: Vec<RunId> = Vec::new();
        if let Some(document) = self.view.document() {
            for cell in visible {
                in_view.extend(self.items_of(*cell).into_iter().cloned());
                if let Some(run) = self.recognizable_run(*cell)
                    && let Some(found) = document.run(run)
                    && may_recognize(found.is_finished(), &found.output)
                {
                    recognize.push(run);
                    if self.rich.shows_alternative(run) {
                        rendered.push(run);
                    }
                }
            }
        }
        for run in recognize {
            self.rich.want_recognition(run);
        }
        for run in rendered {
            self.rich.refresh_recognized(run);
        }
        let items: Vec<&OutputItem> = in_view.iter().collect();
        let requests = self.rich.frame(&items);
        if self.asked.is_some() { requests } else { Vec::new() }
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
            self.markdown_dirty |= geometry.cols != self.geometry.cols;
            self.geometry = geometry;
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
        self.revealed = None;
        self.view.scroll_by(self.viewport, delta);
    }

    /// Scrolls to the end and follows output again (spec §8.2).
    pub fn scroll_to_end(&mut self) {
        self.revealed = None;
        self.view.scroll_to_end(self.viewport);
    }

    /// Scrolls to the start of the notebook. The pane no longer follows output, unless the
    /// whole notebook fits in it (its start is then also its end).
    pub fn go_to_notebook_start(&mut self) {
        self.revealed = None;
        self.view.scroll_to_offset(self.viewport, 0);
    }

    /// Scrolls so that the cell at the top of the pane starts at the top, or, when it already
    /// does, the cell before it (Ctrl+Home, spec §8.2). Follow mode ends unless this is the end.
    pub fn go_to_cell_start(&mut self) {
        self.revealed = None;
        let index = self.view.index();
        let Some(viewport) = self.view.viewport(self.viewport) else { return };
        let Some(hit) = index.cell_at(viewport.top(index)) else { return };
        let target = if hit.offset_in_cell > 0 {
            hit.top
        } else {
            hit.index.checked_sub(1).and_then(|before| index.get(before)).map_or(0, |cell| cell.top)
        };
        self.view.scroll_to_offset(self.viewport, target);
    }

    /// Scrolls so that the end of the cell at the top of the pane is at the bottom, or, when it
    /// is above the bottom already, the end of the next cell that ends below it (Ctrl+End, spec
    /// §8.2). At the end of the notebook the pane follows output again.
    pub fn go_to_cell_end(&mut self) {
        self.revealed = None;
        let index = self.view.index();
        let Some(viewport) = self.view.viewport(self.viewport) else { return };
        let (top, height) = (viewport.top(index), viewport.height);
        let Some(hit) = index.cell_at(top) else { return };
        let bottom = top.saturating_add(height);
        let end = index
            .iter_from(hit.index)
            .map(|cell| cell.top.saturating_add(cell.height))
            .find(|end| *end > bottom);
        match end {
            Some(end) => self.view.scroll_to_offset(self.viewport, end.saturating_sub(height)),
            None => self.view.scroll_to_end(self.viewport),
        }
    }

    /// The place of `cell` in the document, from 0; `None` when the document does not hold
    /// it. Find visits matches in this order (spec §3.8).
    #[must_use]
    pub fn place_of(&self, cell: CellId) -> Option<usize> {
        self.view.index().index_of(cell)
    }

    /// Where match `found` is among the rows of its cell, once the lines it is in are fetched
    /// (spec §3.8): the row its logical line starts at, its bytes in that logical line, and the
    /// text of its segment from a little before it, for the find bar to read out. `None` while
    /// a segment of its logical line before it is not fetched, or the cell does not show it.
    #[must_use]
    pub fn match_place(&self, found: &SearchMatch) -> Option<MatchPlace> {
        let source = found.at.source;
        let (shown, size) = self.output_of(found.cell)?;
        if shown != source {
            return None;
        }
        let cache = self.view.cache();
        let segment = cache.peek(source, found.at.line)?;
        let offset = usize::try_from(found.at.offset).ok()?;
        // The logical line's first segment: back while the segment before continues it.
        let (mut start, mut before) = (found.at.line, 0usize);
        while start > size.first_line {
            let previous = cache.peek(source, start - 1)?;
            if !previous.continues || previous.is_marker() {
                break;
            }
            before += previous.text.text().len();
            start -= 1;
        }
        let row = self.view.output_row_of(found.cell, source, start)?;
        let text = segment.text.text();
        let mut from = offset.saturating_sub(MATCH_EXCERPT_BEFORE).min(text.len());
        while !text.is_char_boundary(from) {
            from -= 1;
        }
        let at = before + offset;
        Some(MatchPlace {
            cell: found.cell,
            row,
            bytes: at..at + usize::try_from(found.len).unwrap_or(0),
            excerpt: text[from..].to_owned(),
        })
    }

    /// Scrolls so that line `line` of `source` shows [`REVEAL_CONTEXT_ROWS`] rows below the top
    /// of the pane: a match that find goes to (spec §3.8). `source` is the output of `cell` or
    /// of one of its runs. Output that is hidden, or collapsed with the line in its hidden
    /// middle, is shown first; the lines there are fetched by the next frame like any others
    /// (spec §7.4 "viewport-sized IPC"). The rows above the line are the wrapped rows the view
    /// has counted at the pane's width, one row each for lines it has not fetched yet
    /// (`DocumentView::output_row_of`); as the lines that come are counted, each frame scrolls
    /// to the line again, until the pane is moved otherwise ([`Self::forget_reveal`], a scroll,
    /// a move through the notebook) or the cell no longer shows the line (retention removed it,
    /// the cell ran again). A cell shows only its latest run: a line of an earlier run scrolls
    /// to the start of the cell's output, once. Returns `false` when the document does not hold
    /// the cell.
    pub fn reveal(&mut self, cell: CellId, source: OutputSource, line: u64) -> bool {
        if self.view.index().offset_of(cell).is_none() {
            return false;
        }
        // A line of output a rendered view replaces: the output is shown again.
        if let OutputSource::Run(run) = source
            && self.rich.shows_alternative(run)
        {
            self.rich.show_output(run);
            self.give_item_rows();
        }
        if self.output_of(cell).is_some_and(|(shown, _)| shown == source) {
            if self.is_hidden(cell) {
                self.view.set_output_hidden(cell, false);
            }
            if self.view.is_collapsed(cell) && self.view.output_row_of(cell, source, line).is_none()
            {
                self.expanded.insert(cell);
                self.view.set_expanded(cell, true);
            }
        }
        match self.view.output_row_of(cell, source, line) {
            Some(_) => {
                self.revealed = Some((cell, source, line));
                self.keep_revealed();
            }
            None => {
                self.revealed = None;
                self.scroll_to_output_row(cell, 0);
            }
        }
        true
    }

    /// Scrolls so that typed output item `item` of `cell` starts [`REVEAL_CONTEXT_ROWS`] rows
    /// below the top of the pane: a match in its fallback text that find goes to (spec §9.1).
    /// Hidden output is shown first. Returns whether the document holds the cell and the cell
    /// shows the item.
    pub fn reveal_item(&mut self, cell: CellId, item: ItemId) -> bool {
        self.revealed = None;
        if self.is_hidden(cell) {
            self.view.set_output_hidden(cell, false);
        }
        self.give_item_rows();
        let row = self.geometry.row_height;
        let mut above = 0u64;
        let mut found = false;
        for (block, rows) in self.blocks(cell) {
            if block == (Block::Item { item }) {
                found = true;
                break;
            }
            above += rows;
        }
        let index = self.view.index();
        let (Some(top), Some(height)) = (index.offset_of(cell), index.height_of(cell)) else {
            return false;
        };
        if !found {
            return false;
        }
        let items_top = height.0.saturating_sub(self.view.item_rows(cell).saturating_mul(row));
        let target = top
            .saturating_add(items_top)
            .saturating_add(above.saturating_mul(row))
            .saturating_sub(REVEAL_CONTEXT_ROWS.saturating_mul(row));
        self.view.scroll_to_offset(self.viewport, target);
        true
    }

    /// Whether a line find went to is kept in view ([`Self::reveal`]).
    #[must_use]
    pub fn keeps_revealed(&self) -> bool {
        self.revealed.is_some()
    }

    /// The line find went to stays where it is now: a later frame does not scroll to it again
    /// (the find bar closed, or a command was submitted).
    pub fn forget_reveal(&mut self) {
        self.revealed = None;
    }

    /// Scrolls to the line find went to ([`Self::reveal`]) where the rows counted so far put
    /// it; returns whether the pane moved. Forgets it, and leaves the pane where it is, once its
    /// cell no longer shows it.
    fn keep_revealed(&mut self) -> bool {
        let Some((cell, source, line)) = self.revealed else { return false };
        let Some(rows_above) = self.view.output_row_of(cell, source, line) else {
            self.revealed = None;
            return false;
        };
        self.scroll_to_output_row(cell, rows_above)
    }

    /// Scrolls so that output row `rows_above` of `cell` shows [`REVEAL_CONTEXT_ROWS`] rows
    /// below the top of the pane; returns whether the pane moved.
    fn scroll_to_output_row(&mut self, cell: CellId, rows_above: u64) -> bool {
        let Some(top) = self.view.index().offset_of(cell) else { return false };
        let row = self.geometry.row_height;
        let target = top
            .saturating_add(self.chrome_of(cell))
            .saturating_add(rows_above.saturating_mul(row))
            .saturating_sub(REVEAL_CONTEXT_ROWS.saturating_mul(row));
        let index = self.view.index();
        let Some(viewport) = self.view.viewport(self.viewport) else { return false };
        if target.min(viewport.max_top(index)) == viewport.top(index) {
            return false;
        }
        self.view.scroll_to_offset(self.viewport, target);
        true
    }

    /// Whether line `line` of `source` starts inside the pane, in `cell`'s output (spec
    /// §3.8: the line of a match find went to is shown).
    #[must_use]
    pub fn line_in_view(&self, cell: CellId, source: OutputSource, line: u64) -> bool {
        self.view
            .output_row_of(cell, source, line)
            .is_some_and(|row| self.output_row_in_view(cell, row))
    }

    /// Whether output row `row` of `cell`, counted as [`Self::output_rows`] counts rows, lies
    /// wholly inside the pane.
    #[must_use]
    pub fn output_row_in_view(&self, cell: CellId, row: u64) -> bool {
        let index = self.view.index();
        let (Some(viewport), Some(top)) =
            (self.view.viewport(self.viewport), index.offset_of(cell))
        else {
            return false;
        };
        let height = self.geometry.row_height;
        let at =
            top.saturating_add(self.chrome_of(cell)).saturating_add(row.saturating_mul(height));
        let shown = viewport.top(index);
        at >= shown && at.saturating_add(height) <= shown.saturating_add(viewport.height)
    }

    /// Where a find in `scope` starts, and which way it searches first (spec §3.8): in a pane
    /// that follows output, at the end of the scope's last output, backward, so a line near
    /// the end of a long output is found at once; otherwise at the line at the top of the
    /// pane, forward (at the start of the cell's output for a cell that is not at the top).
    /// `None` when there is no such output: the find starts at the start of its scope.
    #[must_use]
    pub fn find_origin(&self, scope: SearchScope) -> Option<(Origin, Direction)> {
        let document = self.view.document()?;
        let output = |cell: CellId| self.output_of(cell).map(|(source, size)| (cell, source, size));
        let origin = |cell: CellId, source: OutputSource, line: u64, size: OutputSize| Origin {
            cell,
            at: SearchPosition { source, line, offset: 0 },
            lines: size.lines,
            first_line: size.first_line,
        };
        // The cell at the top edge of the pane and how far into it the edge is.
        let index = self.view.index();
        let top = self
            .view
            .viewport(self.viewport)
            .filter(|viewport| !viewport.follow_output)
            .and_then(|viewport| index.cell_at(viewport.top(index)));
        let Some(top) = top else {
            let (cell, source, size) = match scope {
                SearchScope::Cell(cell) => output(cell)?,
                SearchScope::Surface(_) => {
                    document.cells().iter().rev().find_map(|cell| output(cell.id))?
                }
                // An item's fallback text has no place in the pane's output to start from.
                SearchScope::Item(_) => return None,
            };
            return Some((origin(cell, source, size.lines, size), Direction::Backward));
        };
        if let SearchScope::Cell(cell) = scope
            && cell != top.id
        {
            let (cell, source, size) = output(cell)?;
            return Some((origin(cell, source, size.first_line, size), Direction::Forward));
        }
        let (_, _, size) = output(top.id)?;
        let below_chrome = top.offset_in_cell.saturating_sub(self.chrome_of(top.id));
        let output_row = below_chrome / self.geometry.row_height.max(1);
        let (source, line) = self.view.line_at_row(top.id, output_row)?;
        Some((origin(top.id, source, line, size), Direction::Forward))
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

    /// The scroll state to persist with the pane (`set_pane_state`, spec §2.1 "Pane", §8.2):
    /// the cell at the top of the viewport, `None` at the end of the document, and follow
    /// mode. The position inside the cell is not kept: a restored pane starts at the cell.
    #[must_use]
    pub fn pane_scroll(&self) -> (Option<PaneAnchor>, bool) {
        let anchor = self
            .scroll_anchor()
            .and_then(|anchor| anchor.cell)
            .map(|cell| PaneAnchor { cell, line: 0 });
        (anchor, self.follows_output())
    }

    /// The visible cells for this frame, with `overdraw` layout units above and below the
    /// viewport, and the output lines to fetch for them (spec §7.4 "viewport-sized IPC"). A line
    /// find went to is scrolled to again first ([`Self::reveal`]).
    pub fn frame(&mut self, overdraw: u64) -> PaneFrame {
        self.give_live_rows();
        self.give_header_rows();
        self.give_item_rows();
        self.keep_revealed();
        let Some(mut frame) = self.view.frame(self.viewport, overdraw) else {
            return PaneFrame::default();
        };
        // The rows the frame counted move a line find went to: the pane goes with it, and the
        // lines it shows there are counted and asked for in this frame too.
        for _ in 0..REVEAL_PASSES {
            if !self.keep_revealed() {
                break;
            }
            let Some(again) = self.view.frame(self.viewport, overdraw) else { break };
            frame.fetch.extend(again.fetch);
            frame.visible = again.visible;
            frame.live_runs = again.live_runs;
        }
        let mut requests = Vec::new();
        for fetch in frame.fetch {
            let size = self.size_of(fetch.source);
            let held = match self.failed.get(&fetch.source).copied() {
                Some(failure) if Some(failure.size) == size => failure.held,
                // The stream changed since it failed: it is asked afresh.
                Some(_) => {
                    self.failed.remove(&fetch.source);
                    false
                }
                None => false,
            };
            if held || self.asked.is_none() {
                // Not asked: the stream is held at this size, or there is no connection. Not
                // in flight either, so that a later frame may ask.
                self.view.fetch_failed(fetch.source, fetch.first_line);
                continue;
            }
            requests.push(DaemonRequest::Fetch {
                source: fetch.source,
                first_line: fetch.first_line,
                max_lines: fetch.max_lines,
            });
        }

        let visible = frame.visible;
        let shown: Vec<CellId> = visible.cells.iter().map(|cell| cell.id).collect();
        requests.extend(self.rich_frame(&shown));
        let top_offset = i64::try_from(visible.top_offset).unwrap_or(i64::MAX);
        let row = self.geometry.row_height.max(1);
        let cells = visible
            .cells
            .iter()
            .map(|cell| {
                let chrome = self.chrome_of(cell.id);
                let shown = !self.is_hidden(cell.id)
                    && !self.view.is_output_replaced(cell.id)
                    && self.output_of(cell.id).is_some();
                let output_rows = if shown {
                    cell.span.start.saturating_sub(chrome) / row
                        ..cell.span.end.saturating_sub(chrome).div_ceil(row)
                } else {
                    0..0
                };
                // The live screen is the rows below the output, the items the rows below it.
                let items = self.view.item_rows(cell.id).saturating_mul(row);
                let live = self.view.extra_rows(cell.id).saturating_mul(row);
                let items_start = cell.height.saturating_sub(items);
                let live_top = (live > 0).then(|| items_start.saturating_sub(live));
                let items_top = (items > 0).then_some(items_start);
                let item_rows = if items > 0 {
                    cell.span.start.saturating_sub(items_start) / row
                        ..cell.span.end.saturating_sub(items_start).div_ceil(row)
                } else {
                    0..0
                };
                FrameCell {
                    id: cell.id,
                    top: i64::try_from(cell.top).unwrap_or(i64::MAX).saturating_sub(top_offset),
                    height: cell.height,
                    chrome,
                    output_rows,
                    live_top,
                    items_top,
                    item_rows,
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

    /// The height of a cell's header and own text, as the document view counts it.
    fn chrome_of(&self, cell: CellId) -> u64 {
        let text_lines =
            self.view.document().and_then(|d| d.cell(cell)).map_or(0, |cell| match &cell.kind {
                CellKind::Command(command) => command.text.lines().count().max(1) as u64,
                CellKind::Markdown { source } => source.lines().count().max(1) as u64,
                CellKind::Output(_) | CellKind::System(SystemNotice::StartupOutput(_)) => 0,
                CellKind::System(_) => 1,
            });
        let rows = text_lines.saturating_add(self.view.header_rows(cell));
        self.geometry.cell_chrome.saturating_add(rows.saturating_mul(self.geometry.row_height))
    }

    /// The rows a cell's live screen takes, while its run runs and the screen is held.
    fn live_rows(&self, cell: CellId) -> Option<u64> {
        match self.cell_view(cell)? {
            CellView::Command { live: Some(live), .. } => Some(live.rows()),
            _ => None,
        }
    }

    /// Tells the document view the rows of the live screens it holds (spec §3.5): a running
    /// run's screen is drawn below its output, unless the output is hidden. O(live screens).
    fn give_live_rows(&mut self) {
        let mut live = BTreeMap::new();
        if let Some(document) = self.view.document() {
            for run in self.screens.keys() {
                let Some(cell) = document.run(*run).map(|run| run.cell) else { continue };
                if let Some(rows) = self.live_rows(cell).filter(|_| !self.is_hidden(cell)) {
                    live.insert(cell, rows);
                }
            }
        }
        for cell in std::mem::take(&mut self.live_cells) {
            if !live.contains_key(&cell) {
                self.view.set_extra_rows(cell, 0);
            }
        }
        for (cell, rows) in &live {
            self.view.set_extra_rows(*cell, *rows);
        }
        self.live_cells = live.into_keys().collect();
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
