//! The engine behind [`super::SessionEngine`]: everything after the marker scanner.
//!
//! See the documentation of the `engine` module for the design. In short: one VT screen per
//! session; its primary grid shows the region that receives output (the *owner*); when the
//! owner changes, the grid's rows go to the old owner's row store and the grid is cleaned.

use std::collections::HashMap;
use std::mem;

use console_domain::{BlockId, Timestamp, Trust};
use console_terminal::{CursorState, Marker, MarkerSource, Modes, Row, VtScreen};

use super::marker::{self, MarkerVerifier, Osc9, Verification};
use super::watch::{Scan, Special, Stop, StopAt, Watcher};
use super::{Desync, EngineConfig, EngineDiagnostic, EngineError, EngineEvent, EventKind};
use crate::action::{Labeled, SegAction};
use crate::document::{BlockEntry, Document};
use crate::input::{SegInput, ShellMarker};
use crate::rows::RowStore;
use crate::segmenter::Segmenter;

const CAN: u8 = 0x18;

/// `action` without a `Verified` label.
fn unverified(action: &SegAction) -> SegAction {
    let mut action = action.clone();
    if let SegAction::OpenBlock { trust, .. } | SegAction::SetCommandMeta { trust, .. } =
        &mut action
    {
        *trust = Trust::Unverified;
    }
    action
}

/// `cwd` without a `Verified` label if the labels are withdrawn.
fn withdrawn(cwd: Option<Labeled<&str>>, lost: bool) -> Option<Labeled<&str>> {
    cwd.map(|cwd| Labeled {
        value: cwd.value,
        trust: if lost { Trust::Unverified } else { cwd.trust },
    })
}

/// Makes the primary grid blank with the cursor at the top left and leaves every mode, the
/// pen, and the character sets as they are. See "What a region boundary resets" in the
/// `engine` documentation.
///
/// In order: save the pen and character sets (DECSC); default pen, so that the erase does not
/// paint the pen's background; full scroll region; erase the screen; restore the pen (DECRC);
/// origin mode off; cursor home; save again (DECSC), so that the saved-cursor slot of the new
/// region is its top-left corner and not a position in the old one.
const CLEAN: &[u8] = b"\x1b7\x1b[m\x1b[r\x1b[2J\x1b8\x1b[?6l\x1b[H\x1b7";

/// Takes a screen out of the alternate screen whichever way it was entered.
const LEAVE_ALT: &[u8] = b"\x1b[?1049l\x1b[?47l";

/// Replies kept from calls that have no reply buffer; more than this is dropped.
const MAX_LATE_REPLIES: usize = 4096;

/// Where events and replies of one call go.
pub(crate) struct Cx<'a> {
    pub now: Timestamp,
    pub events: &'a mut Vec<EngineEvent>,
    pub replies: &'a mut Vec<u8>,
}

/// The primary grid as it was when the alternate screen was entered or a reset began.
struct Parked {
    /// Rows shown while the block is active.
    rows: Vec<Row>,
    /// How many of them stay when the block closes.
    keep: usize,
    /// Width they were produced at.
    cols: u16,
}

/// A block whose rows changed since the last `RowsChanged` event.
#[derive(Clone, Copy)]
struct PendingRows {
    block: BlockId,
    /// First row that may have changed.
    first: u64,
}

/// Which scrolled rows of a feed are kept.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scrolled {
    /// Rows of the primary grid, unless the alternate grid is shown.
    Keep,
    /// Rows the final byte of a sequence that leaves the alternate screen brings out: they
    /// left the hidden primary grid when it was resized.
    KeepLeavingAlt,
    /// None: an erase pushed them out.
    Drop,
}

pub(crate) struct Inner<V, S> {
    config: EngineConfig,
    screen: V,
    cols: u16,
    rows: u16,
    seg: Segmenter,
    doc: Document,
    verifier: Box<dyn MarkerVerifier>,
    /// The verifier gave up on the session: nothing is verified any more (ADR-008
    /// Amendment B).
    poisoned: bool,
    /// It gave up for a reason that withdrew the labels given before (ADR-021, amendment).
    labels_withdrawn: bool,
    /// The shell contexts still have to end for that, once the alt screen is left.
    poison_close_pending: bool,
    stores: HashMap<BlockId, S>,
    watch: Watcher,
    revision: u64,
    /// Scratch buffer for segmentation actions.
    actions: Vec<SegAction>,
    /// The open terminal regions, in the order they opened.
    open_regions: Vec<BlockId>,

    /// The region whose live rows are on the primary grid.
    owner: Option<BlockId>,
    /// Rows of the owner's history before this index, at the PTY width, are final: they
    /// belong to logical lines that are closed.
    owner_stable: u64,
    /// The last row appended to the owner's history was soft-wrapped: its line is open.
    owner_line_open: bool,
    /// Touching bytes reached the primary grid since it was last cleaned: it may hold
    /// something, or its cursor may have moved.
    dirty: bool,
    /// The primary grid holds what a region left behind that no longer owns it. It is
    /// cleaned as soon as the stream is between sequences and the primary grid is active.
    clean_pending: bool,
    /// The screen shows its alternate grid.
    screen_alt: bool,
    parked: Option<Parked>,
    /// Bytes that drew nothing and arrived while no region owned the grid.
    deferred: usize,
    /// Rows that scrolled off during the run that opens a region, for that region.
    run_rows: Vec<Row>,
    /// A row with content scrolled off during the current run.
    run_drew: bool,

    /// A command cleared its screen and nothing was drawn since (ADR-021 §3).
    clear_watch: bool,
    /// The next region that opens is scrolled to the top (Scenario M).
    scroll_pending: bool,
    /// The screen is about to report that it cleared its history (ED 3).
    expect_cleared: bool,
    /// The idle period passed while the stream was inside a sequence or a character: the
    /// block is split as soon as that is complete, so that its last bytes stay with it.
    idle_split_pending: bool,

    pending_rows: Option<PendingRows>,
    pending_alt: bool,
    bell: bool,
    reported_modes: Modes,
    sync_deadline: Option<Timestamp>,
    last_output: Option<Timestamp>,
    reported_cwd: Option<(String, Trust)>,
    pub(crate) late_replies: Vec<u8>,
    /// Work of the current call beyond one unit per byte; see "Bounds" in the `engine`
    /// documentation.
    pub(crate) work: usize,
}

fn after(now: Timestamp, delay: std::time::Duration) -> Timestamp {
    Timestamp(now.0.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)))
}

fn blank(row: &Row) -> bool {
    row.runs.is_empty()
}

fn row_bytes(row: &Row) -> usize {
    row.text.capacity() + row.runs.capacity() * mem::size_of::<console_terminal::StyleRun>()
}

impl<V: VtScreen, S: RowStore + Default> Inner<V, S> {
    pub(crate) fn new(
        doc: Document,
        seg: Segmenter,
        config: EngineConfig,
        verifier: Box<dyn MarkerVerifier>,
    ) -> Result<Self, EngineError> {
        let screen = V::new(config.cols, config.rows, config.screen)?;
        let (cols, rows) = screen.size();
        let reported_modes = screen.modes();
        Ok(Self {
            config,
            screen,
            cols,
            rows,
            seg,
            doc,
            verifier,
            poisoned: false,
            labels_withdrawn: false,
            poison_close_pending: false,
            stores: HashMap::new(),
            watch: Watcher::default(),
            revision: 0,
            actions: Vec::new(),
            open_regions: Vec::new(),
            owner: None,
            owner_stable: 0,
            owner_line_open: false,
            dirty: false,
            clean_pending: false,
            screen_alt: false,
            parked: None,
            deferred: 0,
            run_rows: Vec::new(),
            run_drew: false,
            clear_watch: false,
            scroll_pending: false,
            expect_cleared: false,
            idle_split_pending: false,
            pending_rows: None,
            pending_alt: false,
            bell: false,
            reported_modes,
            sync_deadline: None,
            last_output: None,
            reported_cwd: None,
            late_replies: Vec::new(),
            work: 0,
        })
    }

    // ---- read access ---------------------------------------------------------------------

    pub(crate) fn document(&self) -> &Document {
        &self.doc
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn segmenter(&self) -> &Segmenter {
        &self.seg
    }

    pub(crate) fn modes(&self) -> Modes {
        self.screen.modes()
    }

    pub(crate) fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.watch.title()
    }

    pub(crate) fn store(&self, block: BlockId) -> Option<&S> {
        self.stores.get(&block)
    }

    pub(crate) fn step_budget(&self) -> usize {
        self.config.max_bytes_per_step.max(1)
    }

    /// Work units of one hand-over of the grid: reading it, cleaning it, or an erase or
    /// scroll of all of it.
    pub(crate) fn grid_cost(&self) -> usize {
        usize::from(self.cols) * usize::from(self.rows) / 16 + 64
    }

    /// Work units of one row: a row that scrolls off, or a sequence that edits one row.
    pub(crate) fn row_cost(&self) -> usize {
        usize::from(self.cols) / 16 + 1
    }

    /// The alt-screen context is active for routing (segmentation's view; spec §5.7).
    fn alt(&self) -> bool {
        self.doc.alt_screen().is_some()
    }

    fn row_blank(&self, row: usize) -> bool {
        // Row indices are below the screen height, which fits `u16`.
        blank(&self.screen.row(row as u16))
    }

    /// How many rows of the primary grid belong to its owner: `.0` while the block is active
    /// (through the cursor's row), `.1` when it gives the grid up (a blank cursor row and
    /// everything below it is trimmed; blank rows above the cursor are lines the program
    /// wrote).
    fn extent(&self) -> (usize, usize) {
        let cursor = usize::from(self.screen.cursor().row);
        let mut live = usize::from(self.screen.size().1).max(cursor + 1);
        while live > cursor + 1 && self.row_blank(live - 1) {
            live -= 1;
        }
        let keep = if live == cursor + 1 && self.row_blank(cursor) { cursor } else { live };
        (live, keep)
    }

    /// Number of rows the owner has on the grid right now.
    fn live_count(&self) -> usize {
        if self.clean_pending {
            0
        } else if let Some(parked) = &self.parked {
            parked.rows.len()
        } else if self.screen_alt {
            0
        } else {
            self.extent().0
        }
    }

    fn live_row(&self, index: usize) -> Row {
        match &self.parked {
            Some(parked) => parked.rows.get(index).cloned().unwrap_or_default(),
            // Below the screen height, which fits `u16`.
            None => self.screen.row(index as u16),
        }
    }

    fn history_rows(&mut self, block: BlockId, cols: u16) -> u64 {
        self.stores.get_mut(&block).map_or(0, |store| store.row_count(cols))
    }

    pub(crate) fn row_count(&mut self, block: BlockId, cols: u16) -> Option<u64> {
        self.doc.get(block)?;
        let live = if self.owner == Some(block) { self.live_count() as u64 } else { 0 };
        Some(self.history_rows(block, cols) + live)
    }

    pub(crate) fn block_rows(
        &mut self,
        block: BlockId,
        cols: u16,
        first: u64,
        max: u32,
    ) -> Option<Vec<Row>> {
        self.doc.get(block)?;
        let history = self.history_rows(block, cols);
        let mut out = match self.stores.get_mut(&block) {
            Some(store) if first < history => store.rows(cols, first, max),
            _ => Vec::new(),
        };
        if self.owner == Some(block) {
            let wanted = (max as usize).saturating_sub(out.len());
            let start = usize::try_from(first.saturating_sub(history)).unwrap_or(usize::MAX);
            let live = self.live_count();
            out.extend((start..live).take(wanted).map(|index| self.live_row(index)));
        }
        Some(out)
    }

    /// The row of the owner's rows, at the PTY width, at which the primary grid's top row
    /// is: the region's origin (ADR-022). The owner's rows are its history followed by the
    /// grid's rows from the top, so its history ends there and grid row `k` is this row plus
    /// `k`, whatever the grid holds below the cursor. `None` exactly when
    /// [`cursor`](Self::cursor) is.
    pub(crate) fn screen_first_row(&mut self) -> Option<u64> {
        let owner = self.owner?;
        if self.clean_pending || self.screen_alt {
            return None;
        }
        Some(self.history_rows(owner, self.cols))
    }

    pub(crate) fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)> {
        let first = self.screen_first_row()?;
        let owner = self.owner?;
        let cursor = self.screen.cursor();
        Some((owner, first + u64::from(cursor.row), cursor))
    }

    /// The VT screen, for tests that compare the engine's rows with it.
    #[cfg(test)]
    pub(crate) fn screen(&self) -> &V {
        &self.screen
    }

    pub(crate) fn alt_rows(&self) -> Option<Vec<Row>> {
        (self.alt() && self.screen_alt)
            .then(|| (0..self.screen.size().1).map(|row| self.screen.row(row)).collect())
    }

    pub(crate) fn alt_cursor(&self) -> Option<CursorState> {
        (self.alt() && self.screen_alt).then(|| self.screen.cursor())
    }

    /// Heap bytes of each block's history, in document order.
    pub(crate) fn store_bytes(&self) -> Vec<(BlockId, usize)> {
        self.doc
            .blocks()
            .filter_map(|entry| {
                let id = entry.envelope.id;
                self.stores.get(&id).map(|store| (id, store.bytes()))
            })
            .collect()
    }

    /// Bytes the document holds: per block its entry, its place in the index, and the
    /// command line and working directory a marker supplied.
    pub(crate) fn document_bytes(&self) -> usize {
        // An index entry is an id and a position, with the table's overhead.
        const INDEX_ENTRY: usize = 48;
        self.doc
            .blocks()
            .map(|entry| {
                let strings = entry.command.as_ref().map_or(0, |command| {
                    command.command.as_ref().map_or(0, |text| text.value.capacity())
                        + command.cwd.as_ref().map_or(0, |cwd| cwd.value.capacity())
                });
                mem::size_of::<BlockEntry>() + INDEX_ENTRY + strings
            })
            .sum()
    }

    pub(crate) fn transient_bytes(&self) -> usize {
        let parked = self.parked.as_ref().map_or(0, |p| p.rows.iter().map(row_bytes).sum());
        self.watch.bytes()
            + parked
            + self.run_rows.iter().map(row_bytes).sum::<usize>()
            + self.late_replies.capacity()
            + self.actions.capacity() * mem::size_of::<SegAction>()
            + self.open_regions.capacity() * mem::size_of::<BlockId>()
    }

    pub(crate) fn evict(
        &mut self,
        block: BlockId,
    ) -> Result<Vec<BlockEntry>, crate::document::DocumentError> {
        let evicted = self.doc.evict(block)?;
        for entry in &evicted {
            self.stores.remove(&entry.envelope.id);
        }
        if self.pending_rows.is_some_and(|p| self.doc.get(p.block).is_none()) {
            self.pending_rows = None;
        }
        self.revision += 1;
        Ok(evicted)
    }

    // ---- events --------------------------------------------------------------------------

    fn emit(&mut self, kind: EventKind, cx: &mut Cx<'_>) {
        if !matches!(kind, EventKind::Diagnostic(_)) {
            self.revision += 1;
        }
        cx.events.push(EngineEvent { revision: self.revision, kind });
    }

    fn diagnostic(&mut self, diagnostic: EngineDiagnostic, cx: &mut Cx<'_>) {
        self.emit(EventKind::Diagnostic(diagnostic), cx);
    }

    fn desync(&mut self, what: Desync, cx: &mut Cx<'_>) {
        self.diagnostic(EngineDiagnostic::Desync(what), cx);
    }

    /// Notes that rows of `block` may change: for the owner from the start of its open
    /// logical line (rows before it are final), for any other block from the end of its
    /// history.
    fn mark_rows(&mut self, block: BlockId, cx: &mut Cx<'_>) {
        let first = if self.owner == Some(block) {
            self.owner_stable
        } else {
            self.history_rows(block, self.cols)
        };
        match &mut self.pending_rows {
            Some(pending) if pending.block == block => pending.first = pending.first.min(first),
            _ => {
                self.flush_rows(true, cx);
                self.pending_rows = Some(PendingRows { block, first });
            }
        }
    }

    /// Notes that every row of `block` may have changed.
    fn mark_all_rows(&mut self, block: BlockId, cx: &mut Cx<'_>) {
        self.mark_rows(block, cx);
        if let Some(pending) = &mut self.pending_rows {
            pending.first = 0;
        }
    }

    /// Emits the pending `RowsChanged`. Without `force` it stays pending during a
    /// synchronized update (spec §5.5 item 7).
    fn flush_rows(&mut self, force: bool, cx: &mut Cx<'_>) {
        if !force && self.sync_deadline.is_some() {
            return;
        }
        let Some(pending) = self.pending_rows.take() else {
            return;
        };
        let live = if self.owner == Some(pending.block) { self.live_count() as u64 } else { 0 };
        let total = self.history_rows(pending.block, self.cols) + live;
        let first_row = pending.first.min(total);
        self.emit(
            EventKind::RowsChanged {
                block: pending.block,
                first_row,
                row_count: total - first_row,
            },
            cx,
        );
    }

    fn flush_alt(&mut self, force: bool, cx: &mut Cx<'_>) {
        if !force && self.sync_deadline.is_some() {
            return;
        }
        if mem::take(&mut self.pending_alt) && self.alt() {
            self.emit(EventKind::AltScreenRowsChanged { first_row: 0, count: self.rows }, cx);
        }
    }

    /// Start of a `feed` call: a synchronized update that is overdue ends here, so that a
    /// worker that only feeds cannot hold rows back for longer (spec §5.5 item 7).
    pub(crate) fn begin_feed(&mut self, cx: &mut Cx<'_>) {
        self.work = 0;
        self.last_output = Some(cx.now);
        if self.expire_sync(cx) {
            // Report what was held at once: the bytes of this call may open a new update.
            self.flush_rows(true, cx);
            self.flush_alt(true, cx);
        }
    }

    /// Ends a synchronized update whose time is up. Returns whether it did.
    fn expire_sync(&mut self, cx: &mut Cx<'_>) -> bool {
        let overdue = self.sync_deadline.is_some_and(|deadline| deadline <= cx.now);
        if overdue {
            // The update is over for the clients, whatever the program does.
            self.screen.end_synchronized_update();
            self.sync_deadline = None;
        }
        overdue
    }

    /// End of a public call: mode changes, the bell, and the row events that are due.
    pub(crate) fn finish_call(&mut self, cx: &mut Cx<'_>) {
        self.settle(cx);
        let modes = self.screen.modes();
        if !modes.synchronized_update {
            self.sync_deadline = None;
        } else if self.sync_deadline.is_none() {
            self.sync_deadline = Some(after(cx.now, self.config.sync_timeout));
        }
        if modes != self.reported_modes {
            self.reported_modes = modes;
            self.emit(EventKind::ModesChanged, cx);
        }
        if mem::take(&mut self.bell) {
            self.emit(EventKind::Bell, cx);
        }
        self.flush_rows(false, cx);
        self.flush_alt(false, cx);
    }

    // ---- stores --------------------------------------------------------------------------

    /// Appends rows to a block's history and keeps track of where the owner's open logical
    /// line starts. The rows are appended in two parts, up to the last row that ends a line
    /// and after it, so that the store can be asked for its row count in between: that is
    /// the index up to which rows are final.
    fn append(&mut self, block: BlockId, cols: u16, mut rows: Vec<Row>) {
        if rows.is_empty() {
            return;
        }
        let store = self.stores.entry(block).or_default();
        let last_closing = rows.iter().rposition(|row| !row.wrapped);
        let (stable, open) = match last_closing {
            Some(index) => {
                let tail = rows.split_off(index + 1);
                store.append(cols, rows);
                let stable = store.row_count(self.cols);
                let open = !tail.is_empty();
                store.append(cols, tail);
                (Some(stable), open)
            }
            None => {
                store.append(cols, rows);
                (None, true)
            }
        };
        if self.owner == Some(block) {
            if let Some(stable) = stable {
                self.owner_stable = stable;
            }
            self.owner_line_open = open;
        }
    }

    /// Ends the open line of a block's history: what would have continued it is gone.
    fn seal(&mut self, block: BlockId, cx: &mut Cx<'_>) {
        if !self.stores.contains_key(&block) {
            return;
        }
        let owner = self.owner == Some(block);
        if owner && self.owner_line_open {
            // The soft-wrap flag of the line's last row changes.
            self.mark_rows(block, cx);
        }
        if let Some(store) = self.stores.get_mut(&block) {
            store.seal();
            if owner {
                self.owner_stable = store.row_count(self.cols);
                self.owner_line_open = false;
            }
        }
    }

    // ---- the screen ----------------------------------------------------------------------

    /// Feeds bytes to the screen and hands on what comes out: replies to the PTY, scrolled
    /// rows to the owner's history.
    fn feed_screen(&mut self, bytes: &[u8], scrolled: Scrolled, cx: &mut Cx<'_>) {
        let mut rest = bytes;
        while !rest.is_empty() {
            let used = self.screen.feed(rest);
            rest = &rest[used.min(rest.len())..];
            let out = self.screen.take_scrolled_rows();
            if out.cleared && !mem::take(&mut self.expect_cleared) {
                self.desync(Desync::HistoryCleared, cx);
            }
            self.work = self.work.saturating_add(out.rows.len().saturating_mul(self.row_cost()));
            let keep = match scrolled {
                Scrolled::Keep => !self.screen_alt,
                Scrolled::KeepLeavingAlt => true,
                Scrolled::Drop => false,
            };
            if keep && !out.rows.is_empty() && !self.clean_pending {
                if self.clear_watch {
                    self.run_drew |= out.rows.iter().any(|row| !blank(row));
                }
                match self.owner {
                    Some(owner) => self.append(owner, self.cols, out.rows),
                    None => self.run_rows.extend(out.rows),
                }
            }
            let replies = self.screen.take_replies();
            cx.replies.extend_from_slice(&replies);
            if used == 0 {
                // The screen contract forbids this; never spin on it.
                self.desync(Desync::Screen, cx);
                break;
            }
        }
    }

    /// Cleans the primary grid for the next region. Only called between sequences and while
    /// the primary grid is active.
    fn clean(&mut self, cx: &mut Cx<'_>) {
        self.screen.feed_all(CLEAN);
        // Rows the erase pushed out were harvested before, or belong to nobody.
        let _ = self.screen.take_scrolled_rows();
        let replies = self.screen.take_replies();
        cx.replies.extend_from_slice(&replies);
        self.clean_pending = false;
        self.dirty = false;
        self.work = self.work.saturating_add(self.grid_cost());
        let cursor = self.screen.cursor();
        if cursor.row != 0 || cursor.col != 0 {
            self.desync(Desync::Screen, cx);
        }
        if let Some(owner) = self.owner {
            // A region that got the grid while it was stale shows its cursor row now.
            self.mark_rows(owner, cx);
        }
    }

    /// Remembers the primary grid for its owner before the screen stops showing it.
    fn park(&mut self) {
        self.parked = None;
        if self.owner.is_some() && !self.clean_pending {
            let (live, keep) = self.extent();
            self.work = self.work.saturating_add(self.grid_cost());
            // Below the screen height, which fits `u16`.
            let rows = (0..live).map(|row| self.screen.row(row as u16)).collect();
            self.parked = Some(Parked { rows, keep, cols: self.cols });
        }
    }

    /// Moves the rows the owner has on the grid into its history: the block closes, or
    /// another region takes the grid.
    fn release_owner(&mut self, cx: &mut Cx<'_>) {
        let Some(block) = self.owner else {
            return;
        };
        // The cursor row is no longer shown, so the block's row count changes in any case.
        self.mark_rows(block, cx);
        let parked = self.parked.take();
        if !self.clean_pending && self.dirty {
            let (rows, cols) = match parked {
                Some(mut parked) => {
                    parked.rows.truncate(parked.keep);
                    (parked.rows, parked.cols)
                }
                // Not reachable: the grid is parked whenever the alternate grid takes over.
                None if self.screen_alt => (Vec::new(), self.cols),
                None => {
                    let keep = self.extent().1;
                    // Below the screen height, which fits `u16`.
                    ((0..keep).map(|row| self.screen.row(row as u16)).collect(), self.cols)
                }
            };
            self.work = self.work.saturating_add(self.grid_cost());
            self.append(block, cols, rows);
            self.clean_pending = true;
        }
        // The rows below were trimmed and the grid is cleaned next, so nothing continues the
        // last row, whatever its wrap flag says: its logical line ends here.
        self.seal(block, cx);
        self.owner = None;
        self.owner_line_open = false;
    }

    fn set_owner(&mut self, block: BlockId, cx: &mut Cx<'_>) {
        self.owner = Some(block);
        // Its history, if it has one, was sealed when it gave the grid up.
        self.owner_stable = self.history_rows(block, self.cols);
        self.owner_line_open = false;
        if mem::take(&mut self.scroll_pending) {
            self.emit(EventKind::ScrollBlockToTop { id: block }, cx);
        }
        // The cursor's row shows from now on.
        self.mark_rows(block, cx);
    }

    /// Forgets what bytes without an owner left behind: they belong to no block. Such bytes
    /// can have moved the cursor, so the grid is cleaned before a region gets it.
    fn forget_unowned(&mut self) {
        self.deferred = 0;
        self.run_rows.clear();
        if self.owner.is_none() && self.dirty {
            self.clean_pending = true;
        }
    }

    // ---- segmentation --------------------------------------------------------------------

    fn seg_handle(&mut self, input: SegInput, cx: &mut Cx<'_>) {
        let mut actions = mem::take(&mut self.actions);
        actions.clear();
        self.seg.handle(input, &mut actions);
        for action in &actions {
            self.apply(action, cx);
        }
        self.actions = actions;
    }

    /// After an input that can move the active region: a marker, a clear, the idle timeout,
    /// the end of the session.
    fn after_boundary(&mut self, cx: &mut Cx<'_>) {
        // The owner is still open but output no longer goes to it: a shell context appeared
        // or went away (spec §5.4 rule 3). The region that is active now gets the grid.
        if self.owner.is_some() && self.owner != self.seg.active_region_id() {
            self.release_owner(cx);
        }
        let cwd = withdrawn(self.seg.cwd(), self.labels_withdrawn);
        let same = match (&cwd, &self.reported_cwd) {
            (None, None) => true,
            (Some(new), Some((path, trust))) => new.value == path && new.trust == *trust,
            _ => false,
        };
        if !same {
            self.reported_cwd = cwd.map(|cwd| (cwd.value.to_owned(), cwd.trust));
            self.emit(EventKind::CwdChanged, cx);
        }
    }

    /// The innermost shell's working directory with its label, which is `Unverified` once
    /// the labels are withdrawn.
    pub(super) fn cwd(&self) -> Option<Labeled<&str>> {
        withdrawn(self.seg.cwd(), self.labels_withdrawn)
    }

    fn apply(&mut self, action: &SegAction, cx: &mut Cx<'_>) {
        // Once the labels are withdrawn nothing is labelled verified any more, also not by a
        // shell context that has yet to end (ADR-021, amendment). A guard: the segmenter
        // opens nothing between the loss and the end of the contexts (they end at once, or
        // the alt screen is shown and takes all output).
        let withdrawn;
        let action = if self.labels_withdrawn {
            withdrawn = unverified(action);
            &withdrawn
        } else {
            action
        };
        if self.doc.apply(action, cx.now).is_err() {
            // Segmentation and the document are fed the same stream, so this does not happen.
            self.desync(Desync::Document, cx);
            return;
        }
        match action {
            SegAction::OpenBlock { id, kind, parent, trust } => {
                self.flush_rows(true, cx);
                self.emit(
                    EventKind::BlockOpened { id: *id, kind: *kind, parent: *parent, trust: *trust },
                    cx,
                );
                if kind.is_terminal_region() {
                    self.open_regions.push(*id);
                    if self.owner.is_some() {
                        // Not reachable: a region only opens for the innermost shell, whose
                        // previous region closed or was released before.
                        self.desync(Desync::Route, cx);
                        self.release_owner(cx);
                    }
                    self.set_owner(*id, cx);
                }
            }
            SegAction::RouteOutput { block, .. } => {
                if self.owner != Some(*block) {
                    if self.owner.is_some() {
                        self.desync(Desync::Route, cx);
                        self.release_owner(cx);
                    }
                    self.set_owner(*block, cx);
                }
                self.mark_rows(*block, cx);
                let rows = mem::take(&mut self.run_rows);
                self.append(*block, self.cols, rows);
            }
            SegAction::RouteAltScreen { .. } => self.pending_alt = true,
            SegAction::CloseBlock { id, lifecycle, .. } => {
                self.open_regions.retain(|region| region != id);
                if self.owner == Some(*id) {
                    self.release_owner(cx);
                } else {
                    self.seal(*id, cx);
                }
                if self.pending_rows.is_some_and(|pending| pending.block == *id) {
                    self.flush_rows(true, cx);
                }
                self.emit(EventKind::BlockClosed { id: *id, lifecycle: *lifecycle }, cx);
            }
            SegAction::SetCommandMeta { block, .. } => {
                self.emit(EventKind::BlockMetaChanged { id: *block }, cx);
            }
            SegAction::EnterAltScreen { .. } => {
                self.flush_rows(true, cx);
                self.emit(EventKind::AltScreen { active: true }, cx);
                self.pending_alt = true;
            }
            SegAction::LeaveAltScreen => {
                self.pending_alt = false;
                self.emit(EventKind::AltScreen { active: false }, cx);
            }
            SegAction::ScrollPromptToTop => match self.owner {
                Some(owner) => {
                    // A clear at the prompt: the prompt's screen is about to be erased.
                    self.seal(owner, cx);
                    self.emit(EventKind::ScrollBlockToTop { id: owner }, cx);
                }
                None => self.scroll_pending = true,
            },
            SegAction::ClearActiveScreen { block, scrollback } => {
                self.clear_watch = true;
                self.run_drew = false;
                if *scrollback {
                    self.mark_all_rows(*block, cx);
                    if let Some(store) = self.stores.get_mut(block) {
                        store.clear();
                    }
                    if self.owner == Some(*block) {
                        self.owner_stable = 0;
                        self.owner_line_open = false;
                    }
                } else {
                    self.mark_rows(*block, cx);
                    // The erased screen no longer continues the last row of the history.
                    self.seal(*block, cx);
                }
            }
            SegAction::Diagnostic(diagnostic) => {
                self.diagnostic(EngineDiagnostic::Segmentation(*diagnostic), cx);
            }
        }
    }

    // ---- VT bytes ------------------------------------------------------------------------

    /// Processes bytes for the VT screen, in order. `counted` is false for the `CAN` the
    /// scanner puts in place of a marker: it is not a byte of the stream.
    pub(crate) fn on_vt(&mut self, bytes: &[u8], counted: bool, cx: &mut Cx<'_>) {
        let mut rest = bytes;
        while !rest.is_empty() {
            self.settle(cx);
            let alt = self.alt();
            // While no region owns the grid and the pen may have a background colour, an
            // erase, an insert, or a scroll can leave cells that show, which is output like a
            // printed character. Only the screen knows, so the scan stops after every such
            // byte and the screen is asked. (A stale grid is not asked: what it shows
            // belongs to a region that left.)
            let probing = !alt && self.owner.is_none() && !self.clean_pending;
            let stop_at = StopAt {
                safe: self.idle_split_pending || (self.clean_pending && !self.screen_alt),
                touch: probing,
                // A region opens with the first drawing byte; while a clear is pending, every
                // drawing byte is checked against the screen.
                draw: !alt && (self.owner.is_none() || self.clear_watch),
            };
            let scan = self.watch.scan(rest, stop_at);
            let probe = scan.probe && !scan.draw;
            let (head, tail) = rest.split_at(scan.len);
            rest = tail;
            self.bell |= scan.bell;
            self.work = self
                .work
                .saturating_add(usize::from(scan.heavy).saturating_mul(self.grid_cost()))
                .saturating_add(usize::from(scan.line_ops).saturating_mul(self.row_cost()))
                .saturating_add(scan.units as usize);
            match scan.stop {
                Some(Stop::Special(special)) => {
                    let (before, last) = head.split_at(head.len() - 1);
                    self.run(before, scan, counted, false, cx);
                    self.special(special, last[0], cx);
                    self.run_rows.clear();
                }
                Some(Stop::TitleChanged) => {
                    self.run(head, scan, counted, probe, cx);
                    self.emit(EventKind::TitleChanged, cx);
                }
                None => self.run(head, scan, counted, probe, cx),
            }
        }
        self.settle(cx);
    }

    /// Does what had to wait for the stream to be between sequences and characters: the
    /// idle split, and cleaning the primary grid for the next region.
    fn settle(&mut self, cx: &mut Cx<'_>) {
        if !self.watch.at_safe_point() {
            return;
        }
        if mem::take(&mut self.idle_split_pending) {
            self.forget_unowned();
            self.seg_handle(SegInput::IdleTimeout, cx);
            self.after_boundary(cx);
        }
        if self.poison_close_pending && !self.alt() {
            // Verification is lost: every shell context ends the way it does when its shell
            // is gone, and the session goes on without integration. This waits for the end
            // of the alt screen, which belongs to the program that is still running.
            self.poison_close_pending = false;
            self.forget_unowned();
            self.seg_handle(SegInput::SessionEnded, cx);
            self.after_boundary(cx);
        }
        if self.clean_pending && !self.screen_alt {
            self.clean(cx);
        }
    }

    /// Whether any cell of the grid shows something.
    fn grid_shows(&mut self) -> bool {
        self.work = self.work.saturating_add(self.grid_cost());
        (0..usize::from(self.screen.size().1)).any(|row| !self.row_blank(row))
    }

    /// Feeds a run of bytes that holds no special sequence and accounts for it. With `probe`
    /// the run ends with a touching byte whose effect on the grid has to be looked at.
    fn run(&mut self, bytes: &[u8], scan: Scan, counted: bool, probe: bool, cx: &mut Cx<'_>) {
        if bytes.is_empty() {
            return;
        }
        self.run_rows.clear();
        if let Some(owner) = self.owner
            && !self.alt()
        {
            self.mark_rows(owner, cx);
        }
        if self.alt() {
            // Also for bytes that are not counted: the scanner's stand-in for a marker can end
            // a cut-off character on the alt screen, which then shows U+FFFD (STATUS F-62).
            self.pending_alt = true;
        }
        let unowned = self.owner.is_none() && !self.alt();
        if unowned {
            // No region owns the grid, so the grid is blank. Rows that scroll off before the
            // byte that may open a region are blank too and belong to no block, however the
            // stream is cut into calls; rows that this byte itself pushes out (a REP can
            // fill many, a scroll can paint the pen's background) belong to the region it
            // opens, if they show anything. The scan stopped right after that byte.
            let opening = usize::from(scan.draw || probe);
            let (before, last) = bytes.split_at(bytes.len() - opening);
            self.feed_screen(before, Scrolled::Drop, cx);
            self.feed_screen(last, Scrolled::Keep, cx);
        } else {
            self.feed_screen(bytes, Scrolled::Keep, cx);
        }
        let alt = self.screen.modes().alt_screen;
        if alt != self.screen_alt {
            // The screen switched grids at a sequence the watcher did not announce.
            self.desync(Desync::AltScreen, cx);
            self.switched(alt, cx);
        }
        let mut draw = scan.draw;
        if unowned && !self.alt() && !self.clean_pending && (scan.draw || probe) {
            // Whether the byte left a cell that shows is for the screen to say: a printed
            // blank does not, an erase or a scroll with a background colour does. A character
            // or a control character can only have changed the row the cursor is left on
            // (the last character of a REP is there; a line feed at the bottom of the scroll
            // region brings in a new row there). A sequence that erases or scrolls can paint
            // anywhere.
            let anywhere = !scan.draw && bytes.last().is_some_and(|&last| last >= 0x20);
            draw = self.run_rows.iter().any(|row| !blank(row))
                || if anywhere {
                    self.grid_shows()
                } else {
                    self.work = self.work.saturating_add(self.row_cost());
                    !self.row_blank(usize::from(self.screen.cursor().row))
                };
        }
        if counted {
            self.account(bytes.len(), scan.touch, draw, cx);
        } else if scan.touch && !self.alt() {
            self.dirty = true;
        }
    }

    /// Reports bytes to segmentation, which routes them (spec §5.3).
    fn account(&mut self, len: usize, touch: bool, draw: bool, cx: &mut Cx<'_>) {
        if self.alt() {
            let input = SegInput::Output { len, cursor_at_line_start: true, draws: true };
            self.seg_handle(input, cx);
            return;
        }
        self.dirty |= touch;
        if self.owner.is_none() && !draw {
            // Nothing shows and no region is open: these bytes do not open one. They are
            // counted with the next byte that leaves a cell non-blank, or with no block if a
            // marker comes first. Rows they scrolled off are blank.
            self.deferred += len;
            self.run_rows.clear();
            return;
        }
        let len = len + mem::take(&mut self.deferred);
        let cursor = self.screen.cursor();
        let mut draws = draw;
        if self.clear_watch && draw {
            // The screen was blank when the watch began, so a character that shows makes the
            // cursor's row (or a row that scrolled off) non-blank.
            self.work = self.work.saturating_add(self.row_cost());
            draws = mem::take(&mut self.run_drew)
                || (!self.screen_alt && !self.row_blank(usize::from(cursor.row)));
            if draws {
                self.clear_watch = false;
            }
        }
        let cursor_at_line_start = cursor.col == 0 && !cursor.pending_wrap;
        self.seg_handle(SegInput::Output { len, cursor_at_line_start, draws }, cx);
        self.run_rows.clear();
    }

    /// The screen changed between its primary and alternate grid.
    fn switched(&mut self, alt: bool, cx: &mut Cx<'_>) {
        self.screen_alt = alt;
        if alt {
            self.forget_unowned();
        } else {
            self.parked = None;
            if let Some(owner) = self.owner {
                self.mark_rows(owner, cx);
            }
        }
        self.seg_handle(SegInput::AltScreen { entered: alt }, cx);
    }

    fn special(&mut self, special: Special, last: u8, cx: &mut Cx<'_>) {
        match special {
            Special::AltSwitch => self.alt_switch(last, cx),
            Special::Clear { scrollback } => self.clear(scrollback, last, cx),
            Special::Reset => self.reset(last, cx),
        }
    }

    /// The final byte of a DECSET/DECRST that names an alternate-screen mode (spec §5.7).
    fn alt_switch(&mut self, last: u8, cx: &mut Cx<'_>) {
        let was = self.screen_alt;
        let cursor = self.screen.cursor();
        // Entering erases the alternate grid.
        self.work = self.work.saturating_add(self.grid_cost());
        if was {
            if let Some(owner) = self.owner {
                self.mark_rows(owner, cx);
            }
            // Rows that left the hidden primary grid in a resize come out with this byte:
            // they belong to the region that owns the primary grid (spec §5.3, §5.5 item 6).
            self.feed_screen(&[last], Scrolled::KeepLeavingAlt, cx);
            if self.owner.is_none() {
                self.run_rows.clear();
            }
        } else {
            self.park();
            self.feed_screen(&[last], Scrolled::Keep, cx);
        }
        let now = self.screen.modes().alt_screen;
        if now == was {
            if !was {
                self.parked = None;
            }
            self.account(1, false, false, cx);
            return;
        }
        // The sequence belongs to the side it was sent from.
        if was {
            self.account(1, false, false, cx);
        } else if self.owner.is_some() && !self.alt() {
            let len = 1 + mem::take(&mut self.deferred);
            let cursor_at_line_start = cursor.col == 0 && !cursor.pending_wrap;
            self.seg_handle(SegInput::Output { len, cursor_at_line_start, draws: false }, cx);
        }
        self.switched(now, cx);
    }

    /// The final byte of ED 2 or ED 3 (spec §5.5 item 4).
    fn clear(&mut self, scrollback: bool, last: u8, cx: &mut Cx<'_>) {
        self.work = self.work.saturating_add(self.grid_cost());
        if !self.alt() {
            // Before the screen is erased: a block that this clear closes keeps its rows.
            self.seg_handle(SegInput::Clear { scrollback }, cx);
            self.after_boundary(cx);
            self.expect_cleared = scrollback && !self.screen_alt;
        }
        // Rows the erase pushes out are gone: the block was told to clear its screen, or it
        // closed and its rows were taken before.
        self.feed_screen(&[last], Scrolled::Drop, cx);
        self.expect_cleared = false;
        // With a background colour in the pen the erase paints the whole grid: that is
        // output, and opens a region if none is open.
        let paints = !self.alt()
            && self.owner.is_none()
            && !self.clean_pending
            && self.watch.pen_background_may_show()
            && self.grid_shows();
        self.account(1, paints, paints, cx);
    }

    /// The final byte of RIS: a full reset. For segmentation it is a clear of the screen.
    fn reset(&mut self, last: u8, cx: &mut Cx<'_>) {
        let was = self.screen_alt;
        self.work = self.work.saturating_add(self.grid_cost());
        if !was {
            self.park();
        }
        self.feed_screen(&[last], Scrolled::Drop, cx);
        if self.watch.reset_title() {
            self.emit(EventKind::TitleChanged, cx);
        }
        if was {
            self.account(1, false, false, cx);
            let now = self.screen.modes().alt_screen;
            if !now {
                // The primary grid was reset too, so the parked rows are all that is left of
                // it; keep them until the clear below has been handled.
                let parked = self.parked.take();
                self.switched(false, cx);
                self.parked = parked;
            }
        }
        if !self.alt() {
            self.seg_handle(SegInput::Clear { scrollback: false }, cx);
            self.after_boundary(cx);
        }
        if was
            && !self.screen_alt
            && let Some(owner) = self.owner
            && let Some(mut parked) = self.parked.take()
        {
            // The reset ended the alt screen and the block goes on. Rows of the primary grid
            // that no longer fit the screen after a resize had left it for the VT library's
            // scrollback, which the reset has wiped; they were never erased as far as the
            // user could see, so they stay in the block. The rows of the last screenful are
            // the visible ones the reset erased.
            let scrolled_off = parked.rows.len().saturating_sub(usize::from(self.rows));
            parked.rows.truncate(scrolled_off);
            self.mark_rows(owner, cx);
            self.append(owner, parked.cols, parked.rows);
            self.seal(owner, cx);
        }
        if !self.screen_alt {
            self.parked = None;
        }
        if !was {
            self.account(1, false, false, cx);
        }
        if let Some(owner) = self.owner {
            self.mark_rows(owner, cx);
        }
    }

    // ---- markers -------------------------------------------------------------------------

    pub(crate) fn on_marker(&mut self, marker: Marker, cx: &mut Cx<'_>) {
        // Bytes without a region before a marker belong to no block.
        self.forget_unowned();
        match marker {
            Marker::Osc133 { kind, params } => match marker::open_marker(kind, &params) {
                Some(marker) => self.shell_marker(marker, cx),
                None => self.ignored(MarkerSource::Osc(133), cx),
            },
            Marker::Osc7 { uri } => match marker::decode_osc7(&uri) {
                Some(path) => {
                    let kind = crate::input::MarkerKind::Cwd(path);
                    self.shell_marker(ShellMarker::new(kind, false), cx);
                }
                None => self.ignored(MarkerSource::Osc(7), cx),
            },
            Marker::Osc { number: console_terminal::CONSOLE_OSC, payload } => {
                // After the verifier gave up it is not asked again: nothing it could say
                // would be trusted.
                let verification = if self.poisoned {
                    Verification::Rejected
                } else {
                    self.verifier.verify(&payload)
                };
                match verification {
                    Verification::Verified(verified) => {
                        let (markers, hello) = marker::verified_markers(verified);
                        if let Some(hello) = hello {
                            let kind = EventKind::ShellHello {
                                shell: hello.shell,
                                version: hello.version,
                            };
                            self.emit(kind, cx);
                        }
                        for marker in markers {
                            self.shell_marker(marker, cx);
                        }
                    }
                    Verification::Rejected => {
                        self.diagnostic(EngineDiagnostic::PrivateMarkerRejected, cx);
                    }
                    Verification::Poisoned(reason) => {
                        self.poisoned = true;
                        self.poison_close_pending = true;
                        if reason.withdraws_labels() {
                            // The labels go at once, whatever is on the screen (ADR-021,
                            // amendment); only ending the shell contexts may have to wait.
                            self.labels_withdrawn = true;
                            self.doc.revoke_verification();
                            if let Some((_, trust)) = &mut self.reported_cwd {
                                *trust = Trust::Unverified;
                            }
                        }
                        self.emit(EventKind::VerificationLost { reason }, cx);
                    }
                }
            }
            Marker::Osc { number: 9, payload } => match marker::parse_osc9(&payload) {
                Osc9::Cwd(path) => {
                    let kind = crate::input::MarkerKind::Cwd(path.to_owned());
                    self.shell_marker(ShellMarker::new(kind, false), cx);
                }
                Osc9::Progress { state, percent } => {
                    self.emit(EventKind::Progress { state, percent }, cx);
                }
                Osc9::Notify(body) => {
                    let kind = EventKind::Notification { title: None, body: body.to_owned() };
                    self.emit(kind, cx);
                }
                Osc9::Unsupported => self.ignored(MarkerSource::Osc(9), cx),
            },
            Marker::Osc { number: 777, payload } => match marker::parse_osc777(&payload) {
                Some((title, body)) => {
                    let kind = EventKind::Notification {
                        title: title.map(str::to_owned),
                        body: body.to_owned(),
                    };
                    self.emit(kind, cx);
                }
                None => self.ignored(MarkerSource::Osc(777), cx),
            },
            Marker::Osc { number, .. } => self.ignored(MarkerSource::Osc(number), cx),
            // Kitty graphics arrive here; they are not handled yet (spec §8.1, P1).
            Marker::Apc { .. } => self.ignored(MarkerSource::Apc, cx),
            Marker::Oversized { source, dropped } => {
                self.diagnostic(EngineDiagnostic::MarkerOversized { source, dropped }, cx);
            }
        }
        // A marker is always between sequences: the next region finds its screen ready.
        self.settle(cx);
    }

    fn ignored(&mut self, source: MarkerSource, cx: &mut Cx<'_>) {
        self.diagnostic(EngineDiagnostic::MarkerIgnored { source }, cx);
    }

    fn shell_marker(&mut self, marker: ShellMarker, cx: &mut Cx<'_>) {
        self.seg_handle(SegInput::Marker(marker), cx);
        self.after_boundary(cx);
    }

    // ---- time, size, end -----------------------------------------------------------------

    /// While not integrated, an open block is split after the idle period (spec §5.4).
    fn idle_deadline(&self) -> Option<Timestamp> {
        let open = self.seg.state().depth == 0 && self.doc.innermost_region().is_some();
        (open && !self.idle_split_pending)
            .then(|| after(self.last_output.unwrap_or_default(), self.config.idle_timeout))
    }

    pub(crate) fn next_deadline(&self) -> Option<Timestamp> {
        match (self.sync_deadline, self.idle_deadline()) {
            (Some(sync), Some(idle)) => Some(sync.min(idle)),
            (sync, idle) => sync.or(idle),
        }
    }

    pub(crate) fn tick(&mut self, cx: &mut Cx<'_>) {
        // `finish_call` reports the rows that were held.
        self.expire_sync(cx);
        if self.idle_deadline().is_some_and(|deadline| deadline <= cx.now) {
            self.idle_split_pending = true;
        }
        self.finish_call(cx);
    }

    pub(crate) fn resize(&mut self, cols: u16, rows: u16, cx: &mut Cx<'_>) {
        self.screen.resize(cols, rows);
        (self.cols, self.rows) = self.screen.size();
        let scrolled = self.screen.take_scrolled_rows();
        let replies = self.screen.take_replies();
        cx.replies.extend_from_slice(&replies);
        // History is laid out at the PTY width, so the rows of every open block have new
        // numbers. Closed blocks get no hint: their content is final, at any width.
        for index in 0..self.open_regions.len() {
            let block = self.open_regions[index];
            if self.owner == Some(block) {
                continue;
            }
            let row_count = self.history_rows(block, self.cols);
            self.emit(EventKind::RowsChanged { block, first_row: 0, row_count }, cx);
        }
        if let Some(owner) = self.owner {
            if !self.clean_pending && !self.screen_alt {
                self.append(owner, self.cols, scrolled.rows);
            }
            // An open line was produced at another width: until it ends, appending to it can
            // change every row of it, and where it starts at this width is not known.
            self.owner_stable =
                if self.owner_line_open { 0 } else { self.history_rows(owner, self.cols) };
            self.mark_all_rows(owner, cx);
        }
        if self.alt() {
            self.pending_alt = true;
        }
        self.finish_call(cx);
    }

    /// The child exited or the PTY was lost: everything closes (spec §5.4).
    pub(crate) fn end(&mut self, cx: &mut Cx<'_>) {
        self.idle_split_pending = false;
        self.poison_close_pending = false;
        // Cancel a sequence or character that was cut off. What the screen makes of it (a
        // replacement character) still belongs to the region that received the bytes.
        self.watch.cancel();
        if let Some(owner) = self.owner {
            self.mark_rows(owner, cx);
        }
        self.feed_screen(&[CAN], Scrolled::Keep, cx);
        self.forget_unowned();
        self.seg_handle(SegInput::SessionEnded, cx);
        self.after_boundary(cx);
        // Leave the screen ready for output that should not come any more but is never
        // dropped: leave the alternate grid, clean.
        if self.screen_alt {
            self.screen.feed_all(LEAVE_ALT);
            self.screen_alt = self.screen.modes().alt_screen;
        }
        self.parked = None;
        let _ = self.screen.take_scrolled_rows();
        let replies = self.screen.take_replies();
        cx.replies.extend_from_slice(&replies);
        if !self.screen_alt {
            self.clean(cx);
        }
        self.screen.end_synchronized_update();
        self.clear_watch = false;
        self.sync_deadline = None;
        self.finish_call(cx);
        self.flush_rows(true, cx);
    }

    /// Keeps replies of a call without a reply buffer for the next `feed`.
    pub(crate) fn keep_late_replies(&mut self, mut replies: Vec<u8>) {
        replies.truncate(MAX_LATE_REPLIES.saturating_sub(self.late_replies.len()));
        self.late_replies.append(&mut replies);
    }
}

#[cfg(test)]
mod tests {
    use console_domain::{BlockKind, ExitInfo};

    use super::*;
    use crate::action::CommandMetaUpdate;

    #[test]
    fn an_action_loses_a_verified_label_and_nothing_else() {
        let id = BlockId::new();
        let open =
            |trust| SegAction::OpenBlock { id, kind: BlockKind::Prompt, parent: None, trust };
        assert_eq!(unverified(&open(Trust::Verified)), open(Trust::Unverified));
        assert_eq!(unverified(&open(Trust::Unverified)), open(Trust::Unverified));
        let exit = |trust| SegAction::SetCommandMeta {
            block: id,
            meta: CommandMetaUpdate::Exit(ExitInfo::Code(3)),
            trust,
        };
        assert_eq!(unverified(&exit(Trust::Verified)), exit(Trust::Unverified));
        let route = SegAction::RouteOutput { block: id, len: 7 };
        assert_eq!(unverified(&route), route);
    }
}
