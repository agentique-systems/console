//! [`Publisher`]: its state, its public calls, and the phases of a subscription. Building
//! the deltas themselves is in `render.rs`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::mem::size_of;

use console_blocks::engine::{EngineEvent, EventKind, VerificationLoss};
use console_domain::{BlockId, DocumentId, Timestamp};
use console_protocol::pb;
use console_terminal::MAX_COLS;
use prost::Message;

use super::log::{DeltaLog, LogOp};
use super::source::{BlockFacts, DocumentSource};
use super::sub::{
    DeferredFetch, Held, LAZY_SNAPSHOTS, Listed, Paging, PendingWidth, Phase, Plan, Subscriber,
    Sweep, Window,
};
use super::types::{
    Outbound, PublishError, PublisherLimits, PublisherMemory, PublisherStats, SubscriberId,
};
use super::wire::{self, MAX_ALT_SCREEN_ROWS, SizedRow};

/// A closed block is announced with its source revision shifted by this many bits. The bits
/// below count the changes the publisher announces for an open block between two changes of
/// its source revision (a resize lays its rows out anew without touching the block).
pub(super) const REVISION_SHIFT: u32 = 20;

/// Most snapshot pages one call sends to one subscriber.
const PAGES_PER_CALL: u32 = 4;

/// Most deltas one call sends to one subscriber that is behind the log.
const CATCH_UP_PER_CALL: u32 = 64;

/// Most blocks a held snapshot reads ahead of its pages in one call.
pub(super) const COPY_PER_CALL: usize = 4096;

/// Why a snapshot starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restart {
    /// The client subscribed.
    First,
    /// What the document did: a block that was still to be sent was removed, the deltas the
    /// subscriber needs left the log, or the document did not hold what the publisher was
    /// told. These count towards a held snapshot.
    Document,
    /// The subscriber waited for a place among the held snapshots.
    Waited,
}

/// What the publisher announced last for a block that is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OpenRec {
    /// Its announced revision.
    pub revision: u64,
    /// Its announced row count, at the PTY width.
    pub row_count: u64,
}

/// What one call changed about one block.
#[derive(Debug, Clone, Copy)]
pub(super) struct Change {
    pub block: BlockId,
    /// The block is new.
    pub opened: bool,
    /// Metadata or lifecycle changed.
    pub meta: bool,
    /// The lowest row a change hint named, in rows at the PTY width.
    pub rows_from: Option<u64>,
    /// The block was open before the call: its rows were laid out at the PTY width.
    pub was_open: bool,
    /// The revision announced before the call.
    pub base: Option<u64>,
    /// The revision announced with the call.
    pub revision: u64,
}

/// One entry of a call's changes, in the order they are announced.
#[derive(Debug, Clone, Copy)]
enum Slot {
    Block(usize),
    VerificationLost(i32),
}

/// The changes of one call, merged per block.
#[derive(Debug, Default)]
pub(super) struct Batch {
    pub changes: Vec<Change>,
    pub index: HashMap<BlockId, usize>,
    slots: Vec<Slot>,
    /// `Some` when the alt screen started, ended, or changed; `true` when its rows were
    /// reported as changed.
    pub alt: Option<bool>,
    scroll: Option<BlockId>,
    /// An event named a block the publisher cannot place.
    inconsistent: bool,
}

impl Batch {
    fn change(&mut self, block: BlockId) -> &mut Change {
        let at = match self.index.get(&block) {
            Some(at) => *at,
            None => {
                let at = self.changes.len();
                self.changes.push(Change {
                    block,
                    opened: false,
                    meta: false,
                    rows_from: None,
                    was_open: false,
                    base: None,
                    revision: 0,
                });
                self.index.insert(block, at);
                self.slots.push(Slot::Block(at));
                at
            }
        };
        &mut self.changes[at]
    }
}

/// The rows at the end of a block, read once per call and shared by all subscribers.
#[derive(Debug)]
pub(super) struct Tail {
    /// Row index of `rows[0]`; the block has `first + rows.len()` rows.
    pub first: u64,
    pub rows: Vec<SizedRow>,
}

/// The alt screen in wire form, read once per call.
#[derive(Debug)]
pub(super) struct AltWire {
    pub cols: u16,
    pub rows: Vec<SizedRow>,
    pub cursor: Option<pb::Cursor>,
}

/// What one public call has read from the source so far. Emptied when the next call starts.
#[derive(Debug, Default)]
pub(super) struct Scratch {
    pub facts: HashMap<BlockId, Option<BlockFacts>>,
    pub counts: HashMap<(BlockId, u16), Option<u64>>,
    pub tails: HashMap<(BlockId, u16), Tail>,
    pub before: HashMap<BlockId, Option<BlockId>>,
    pub alt: Option<Option<AltWire>>,
}

/// The cursor as it was last announced: the block that holds it and its wire form.
pub(super) type CursorPub = (BlockId, pb::Cursor);

/// Publishes one session's document to its subscribers (spec §5.6, §6.3, §6.4, §6.5;
/// contract C-1.2). See the [module documentation](super) for the rules and for how the
/// session worker drives it.
#[derive(Debug)]
pub struct Publisher {
    pub(super) document: Vec<u8>,
    document_id: DocumentId,
    pub(super) limits: PublisherLimits,
    /// Most changes announced for an open block between two changes of its source revision.
    pub(super) local_max: u64,
    /// How often a subscription's snapshot may start over for what the document did before
    /// the next one is held: [`LAZY_SNAPSHOTS`]. Tests lower it.
    pub(super) lazy_snapshots: u32,
    /// Most snapshot pages one call sends to one subscriber: [`PAGES_PER_CALL`]. Tests lower
    /// it, so that small documents take several calls to page.
    pub(super) pages_per_call: u32,
    /// The highest sequence number a [`Plan`] led a subscriber to. Up to it, a number does
    /// not mean the same state to every subscriber: no replay starts below it.
    plan_floor: u64,
    /// Public calls so far: a held snapshot reads ahead at most once per call.
    calls: u64,
    now: Timestamp,
    synced: bool,
    /// PTY size and synchronized-update state of the source when the current call began.
    pty: (u16, u16),
    in_sync: bool,
    /// Number of blocks the document must hold by what the publisher was told: the blocks it
    /// found, plus those opened, minus those reported as removed. Another number means
    /// blocks were removed without a report.
    blocks: usize,
    /// When a sequence number was last assigned for subscribers' own work.
    last_private: Option<Timestamp>,
    pub(super) open: HashMap<BlockId, OpenRec>,
    pub(super) cursor: Option<CursorPub>,
    /// Verification was withdrawn from the document (contract C-1.3): the wire reason.
    pub(super) lost: Option<i32>,
    pub(super) log: DeltaLog,
    subs: BTreeMap<SubscriberId, Subscriber>,
    pub(super) scratch: Scratch,
    pub(super) stats: PublisherStats,
}

/// The revision a closed block is announced with.
pub(super) fn closed_revision(source_revision: u64) -> u64 {
    source_revision.min(u64::MAX >> REVISION_SHIFT) << REVISION_SHIFT
}

fn deadline(now: Timestamp, delay: std::time::Duration) -> Timestamp {
    Timestamp(now.0.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)))
}

fn block_id(field: &'static str, bytes: &[u8]) -> Result<BlockId, PublishError> {
    BlockId::from_bytes(bytes).map_err(|_| PublishError::InvalidBlockId { field })
}

fn opt_block_id(field: &'static str, bytes: &[u8]) -> Result<Option<BlockId>, PublishError> {
    if bytes.is_empty() { Ok(None) } else { block_id(field, bytes).map(Some) }
}

/// A subscriber's width: 0 is refused, anything above the widest screen is lowered to it.
fn width(cols: u32) -> Result<u16, PublishError> {
    if cols == 0 {
        return Err(PublishError::InvalidCols);
    }
    Ok(u16::try_from(cols).unwrap_or(u16::MAX).min(MAX_COLS))
}

impl Publisher {
    /// A publisher for `document` with no subscribers.
    #[must_use]
    pub fn new(document: DocumentId, limits: PublisherLimits) -> Self {
        Self {
            document: document.to_bytes().to_vec(),
            document_id: document,
            limits,
            local_max: (1 << REVISION_SHIFT) - 1,
            lazy_snapshots: LAZY_SNAPSHOTS,
            pages_per_call: PAGES_PER_CALL,
            plan_floor: 0,
            calls: 0,
            now: Timestamp(0),
            synced: false,
            pty: (0, 0),
            in_sync: false,
            blocks: 0,
            last_private: None,
            open: HashMap::new(),
            cursor: None,
            lost: None,
            log: DeltaLog::default(),
            subs: BTreeMap::new(),
            scratch: Scratch::default(),
            stats: PublisherStats::default(),
        }
    }

    /// The document this publisher serves.
    #[must_use]
    pub fn document(&self) -> DocumentId {
        self.document_id
    }

    /// The limits in effect.
    #[must_use]
    pub fn limits(&self) -> &PublisherLimits {
        &self.limits
    }

    /// The last sequence number assigned (spec §6.5 "per-document sequence numbers"); 0
    /// before the first.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.log.head()
    }

    /// Number of subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.subs.len()
    }

    /// Counters of the work done so far.
    #[must_use]
    pub fn stats(&self) -> PublisherStats {
        self.stats
    }

    /// Memory held (spec §13.1): bounded by the limits and by the number of blocks that are
    /// open, whatever the document holds and whatever clients ask for.
    #[must_use]
    pub fn memory(&self) -> PublisherMemory {
        let per_subscriber = self.subs.values().map(Subscriber::bytes);
        PublisherMemory {
            open_bytes: self.open.capacity()
                * (size_of::<BlockId>() + size_of::<OpenRec>() + size_of::<u64>()),
            log_entries: self.log.len(),
            log_bytes: self.log.bytes(),
            subscribers: self.subs.len(),
            subscriber_bytes: per_subscriber.clone().sum(),
            largest_subscriber_bytes: per_subscriber.max().unwrap_or(0),
        }
    }

    /// The transport's queue for `subscriber` holds `queued_bytes` (spec §6.4). The publisher
    /// adds what it hands out afterwards to this number until the next report; a subscriber
    /// whose estimate is above [`PublisherLimits::max_pending_bytes_per_subscriber`] is sent
    /// no row payloads and no bulk work. Call it after the messages of a call were queued and
    /// whenever the queue has drained, then look at [`next_deadline`](Self::next_deadline).
    pub fn set_backlog(&mut self, subscriber: SubscriberId, queued_bytes: usize) {
        if let Some(sub) = self.subs.get_mut(&subscriber) {
            sub.reported_backlog = queued_bytes;
            sub.unreported = 0;
        }
    }

    /// Ends a subscription. Row requests of the subscriber that were still waiting are
    /// answered with an error frame each ([`PublishError::NotSubscribed`]), so that no
    /// request is left without an answer; on a connection that is gone the caller drops
    /// them.
    pub fn unsubscribe(&mut self, subscriber: SubscriberId, out: &mut Vec<Outbound>) {
        if let Some(sub) = self.subs.remove(&subscriber) {
            for fetch in sub.deferred {
                out.push(PublishError::NotSubscribed.reply(subscriber, fetch.request_id));
            }
        }
    }

    /// The earliest time a sequence number may be assigned for subscribers' own work (the
    /// rows a slow subscriber was not sent, the results of a re-layout, the rest of an alt
    /// screen): [`PublisherLimits::private_work_interval`] after the last one. Such a number
    /// costs every other subscriber an empty delta and the delta log a record, so they are
    /// paced whatever a single subscriber does.
    fn private_due(&self) -> Timestamp {
        match self.last_private {
            // A clock that went back does not hold the work up.
            Some(last) if last <= self.now => {
                deadline(last, self.limits.private_work_interval).max(self.now)
            }
            _ => self.now,
        }
    }

    /// When [`tick`](Self::tick) has work, if ever: a width change that is due, work for a
    /// subscriber that can take it now (the time of the last call, which means "at once"),
    /// or the next sequence number for subscribers' own work. It changes with every call,
    /// [`set_backlog`](Self::set_backlog) included.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Timestamp> {
        let head = self.log.head();
        let limit = self.limits.max_pending_bytes_per_subscriber;
        let mut due: Option<Timestamp> = None;
        let mut earliest = |at: Timestamp| due = Some(due.map_or(at, |due: Timestamp| due.min(at)));
        // When a subscriber that waits for a place among the held snapshots can have one:
        // now, or when the holder that takes nothing has run out of patience.
        let place = if self.has_place() {
            Some(self.now)
        } else {
            let holders = self.subs.values().filter(|sub| sub.holds_snapshot());
            holders.map(|sub| self.place_due(sub).max(self.now)).min()
        };
        for sub in self.subs.values() {
            if let Some(pending) = sub.pending_width {
                earliest(pending.due);
            }
            if self.wants_copy(sub) {
                // A held snapshot reads ahead whether or not its subscriber is slow.
                earliest(self.now);
            }
            if sub.slow(limit) {
                continue;
            }
            // Pages of a snapshot, deltas for a subscriber behind the log, and the next
            // blocks of a re-layout: work that assigns no sequence number. A subscriber that
            // waits for a place among the held snapshots has work when there is one.
            let bulk = match sub.phase {
                Phase::Waiting => {
                    if let Some(place) = place {
                        earliest(place);
                    }
                    false
                }
                Phase::Paging(_) => true,
                Phase::Following => {
                    sub.sent_seq < head || (sub.sweep.is_some() && !sub.page_full(&self.limits))
                }
            };
            if bulk {
                earliest(self.now);
            } else if sub.wants_private(self.in_sync, &self.limits) {
                earliest(self.private_due());
            }
        }
        due
    }

    // ---- reading the source, once per call -------------------------------------------

    fn begin(&mut self, source: &mut dyn DocumentSource, now: Timestamp) {
        self.calls += 1;
        self.now = now;
        self.scratch = Scratch::default();
        self.pty = source.pty_size();
        self.in_sync = source.synchronized_update();
        if !self.synced {
            self.synced = true;
            self.find_open(source);
        }
    }

    /// PTY width of the source.
    pub(super) fn pty_cols(&self) -> u16 {
        self.pty.0
    }

    /// A synchronized update is open: what would show the half-done change waits.
    pub(super) fn in_sync(&self) -> bool {
        self.in_sync
    }

    pub(super) fn facts(
        &mut self,
        source: &dyn DocumentSource,
        id: BlockId,
    ) -> Option<&BlockFacts> {
        let stats = &mut self.stats;
        self.scratch
            .facts
            .entry(id)
            .or_insert_with(|| {
                stats.source_calls += 1;
                source.block(id)
            })
            .as_ref()
    }

    pub(super) fn count(
        &mut self,
        source: &mut dyn DocumentSource,
        id: BlockId,
        cols: u16,
    ) -> Option<u64> {
        let stats = &mut self.stats;
        *self.scratch.counts.entry((id, cols)).or_insert_with(|| {
            stats.source_calls += 1;
            source.row_count(id, cols)
        })
    }

    /// The row space of a block for a subscriber `cols` wide: the width its rows are laid out
    /// at (the PTY's while it is open), its row count there, its announced revision, and
    /// whether it is open.
    pub(super) fn space(
        &mut self,
        source: &mut dyn DocumentSource,
        cols: u16,
        id: BlockId,
    ) -> Option<(u16, u64, u64, bool)> {
        let facts = self.facts(source, id)?;
        let (open, revision) = (!facts.lifecycle.is_closed(), facts.revision);
        if open {
            let pty = self.pty_cols();
            match self.open.get(&id) {
                Some(rec) => Some((pty, rec.row_count, rec.revision, true)),
                None => Some((pty, self.count(source, id, pty)?, closed_revision(revision), true)),
            }
        } else {
            Some((cols, self.count(source, id, cols)?, closed_revision(revision), false))
        }
    }

    /// The `BlockInfo` of a block for a subscriber `cols` wide.
    pub(super) fn info(
        &mut self,
        source: &mut dyn DocumentSource,
        cols: u16,
        id: BlockId,
    ) -> Option<pb::BlockInfo> {
        let (_, row_count, revision, open) = self.space(source, cols, id)?;
        // Only an open block holds the cursor. Metadata of closed blocks can wait to be sent
        // (the results of a re-layout do): it must never claim the cursor.
        let holder = self.cursor.as_ref().filter(|(holder, _)| open && *holder == id);
        let cursor = holder.map(|(_, cursor)| *cursor);
        let facts = self.scratch.facts.get(&id)?.as_ref()?;
        let mut info = wire::block_info(facts, revision, row_count, cursor);
        if self.lost.is_some() {
            // No block is reported as verified once verification was withdrawn (C-1.3),
            // whether or not the source has relabelled its blocks.
            info.trust = pb::Trust::Unverified as i32;
        }
        Some(info)
    }

    /// The alt screen in wire form, when it is active.
    pub(super) fn alt(&mut self, source: &dyn DocumentSource) -> Option<&AltWire> {
        let stats = &mut self.stats;
        self.scratch
            .alt
            .get_or_insert_with(|| {
                stats.source_calls += 1;
                source.alt_screen().map(|alt| AltWire {
                    cols: alt.cols,
                    rows: alt.rows.iter().take(MAX_ALT_SCREEN_ROWS).map(SizedRow::new).collect(),
                    cursor: alt
                        .cursor
                        .map(|cursor| wire::cursor(u64::from(cursor.row), None, &cursor)),
                })
            })
            .as_ref()
    }

    // ---- the block list -----------------------------------------------------------------

    /// Finds the blocks that are open and counts the blocks. O(blocks): done once, and again
    /// only when the document turns out not to hold what the publisher was told.
    fn find_open(&mut self, source: &mut dyn DocumentSource) {
        self.open.clear();
        self.blocks = source.block_count();
        let pty = source.pty_size().0;
        for position in 0..self.blocks {
            let Some(id) = source.block_id_at(position) else { break };
            if source.block_lifecycle(id).is_some_and(|lifecycle| !lifecycle.is_closed()) {
                let revision = closed_revision(source.block(id).map_or(0, |facts| facts.revision));
                let row_count = source.row_count(id, pty).unwrap_or(0);
                self.open.insert(id, OpenRec { revision, row_count });
            }
        }
        self.cursor = self.read_cursor(source);
        if self.blocks > 0 {
            // The document was not empty at sequence number 0: nothing can be replayed.
            self.log.reset();
        }
    }

    /// The document does not hold what the publisher was told: the caller removed blocks
    /// without saying so. Everything is read again and every subscriber gets a snapshot.
    fn resync(&mut self, source: &mut dyn DocumentSource) {
        tracing::warn!(
            blocks = source.block_count(),
            "document publisher reads its document again"
        );
        self.stats.resyncs += 1;
        self.find_open(source);
        if self.blocks == 0 {
            self.log.reset();
        }
        self.scratch = Scratch::default();
        for id in self.sub_ids() {
            let Some(mut sub) = self.subs.remove(&id) else { continue };
            self.start_snapshot(source, &mut sub, Restart::Document);
            self.subs.insert(id, sub);
        }
    }

    fn read_cursor(&mut self, source: &mut dyn DocumentSource) -> Option<CursorPub> {
        self.stats.source_calls += 1;
        // An open block is laid out at the PTY width for every subscriber, so the row and the
        // screen's first row are in each subscriber's row space as the source gives them.
        source.cursor().map(|cursor| {
            (cursor.block, wire::cursor(cursor.row, cursor.screen_first_row, &cursor.state))
        })
    }

    /// The block before `id` in document order.
    pub(super) fn before(&mut self, source: &dyn DocumentSource, id: BlockId) -> Option<BlockId> {
        if let Some(before) = self.scratch.before.get(&id) {
            return *before;
        }
        let before = source
            .position_of(id)
            .and_then(|position| position.checked_sub(1))
            .and_then(|position| source.block_id_at(position));
        self.scratch.before.insert(id, before);
        before
    }

    /// The positions a window covers right now, both included. Positions are read for one
    /// call and never kept: they shift when blocks are removed.
    pub(super) fn window_bounds(
        &self,
        source: &dyn DocumentSource,
        window: Window,
    ) -> Option<(usize, usize)> {
        match window {
            Window::Empty | Window::Tail(0) => None,
            Window::Tail(blocks) => {
                let len = source.block_count();
                (len > 0).then(|| (len.saturating_sub(blocks as usize), len - 1))
            }
            Window::Range { first, last, blocks } => {
                Self::range_bounds(source, first, last, blocks as usize)
            }
        }
    }

    /// The positions the range `first..=last` covers, at most `most` blocks. An end that is
    /// not in the document (it was removed, or never was there) does not make the range
    /// select nothing: the range keeps its other end and reaches `most` blocks from it, and
    /// with neither end it is the newest `most` blocks. With both ends, the last `most`
    /// blocks of the range. Only a reversed range and an empty document select nothing.
    fn range_bounds(
        source: &dyn DocumentSource,
        first: BlockId,
        last: BlockId,
        most: usize,
    ) -> Option<(usize, usize)> {
        let len = source.block_count();
        if len == 0 || most == 0 {
            return None;
        }
        match (source.position_of(first), source.position_of(last)) {
            (Some(from), Some(to)) => {
                (from <= to).then(|| (from.max((to + 1).saturating_sub(most)), to))
            }
            (None, Some(to)) => Some(((to + 1).saturating_sub(most), to)),
            (Some(from), None) => Some((from, from.saturating_add(most - 1).min(len - 1))),
            (None, None) => Some((len.saturating_sub(most), len - 1)),
        }
    }

    /// The window `first..=last` as it is in effect: its ends resolved to blocks of the
    /// document and clamped to [`PublisherLimits::max_window_blocks`] blocks, as
    /// [`range_bounds`](Self::range_bounds) says.
    fn range_window(&self, source: &dyn DocumentSource, first: BlockId, last: BlockId) -> Window {
        let most = self.limits.max_window_blocks as usize;
        let Some((from, to)) = Self::range_bounds(source, first, last, most) else {
            return Window::Empty;
        };
        match (source.block_id_at(from), source.block_id_at(to)) {
            // At most `max_window_blocks`, a `u32`.
            (Some(first), Some(last)) => {
                Window::Range { first, last, blocks: (to + 1 - from) as u32 }
            }
            _ => Window::Empty,
        }
    }

    fn window(
        &self,
        source: &dyn DocumentSource,
        window: Option<&pb::ViewportWindow>,
    ) -> Result<Window, PublishError> {
        let Some(window) = window else { return Ok(Window::Empty) };
        let first = opt_block_id("window.first_block", &window.first_block)?;
        let last = opt_block_id("window.last_block", &window.last_block)?;
        if window.follow_tail {
            return Ok(Window::Tail(window.tail_blocks.min(self.limits.max_window_blocks)));
        }
        Ok(match (first, last) {
            (Some(first), Some(last)) => self.range_window(source, first, last),
            _ => Window::Empty,
        })
    }

    /// A window as it is in effect, in wire form (contract C-1.4).
    fn window_in_effect(window: Window) -> pb::ViewportWindow {
        match window {
            Window::Tail(blocks) => {
                pb::ViewportWindow { follow_tail: true, tail_blocks: blocks, ..Default::default() }
            }
            Window::Range { first, last, .. } => pb::ViewportWindow {
                first_block: first.to_bytes().to_vec(),
                last_block: last.to_bytes().to_vec(),
                ..Default::default()
            },
            Window::Empty => pb::ViewportWindow::default(),
        }
    }

    fn check_document(&self, document_id: &[u8]) -> Result<(), PublishError> {
        if document_id == self.document.as_slice() {
            Ok(())
        } else {
            Err(PublishError::WrongDocument)
        }
    }

    fn sub_ids(&self) -> Vec<SubscriberId> {
        self.subs.keys().copied().collect()
    }

    // ---- sending ---------------------------------------------------------------------

    pub(super) fn send_reply(
        &mut self,
        id: SubscriberId,
        sub: &mut Subscriber,
        request_id: u64,
        body: pb::server_frame::Body,
        bytes: usize,
        out: &mut Vec<Outbound>,
    ) {
        sub.unreported = sub.unreported.saturating_add(bytes);
        out.push(Outbound::Reply { subscriber: id, request_id, body });
    }

    pub(super) fn send_stream(
        &mut self,
        id: SubscriberId,
        sub: &mut Subscriber,
        delta: pb::DocumentDelta,
        out: &mut Vec<Outbound>,
    ) {
        self.stats.deltas += 1;
        self.stats.ops += delta.ops.len() as u64;
        sub.unreported = sub.unreported.saturating_add(delta.encoded_len() + 8);
        out.push(Outbound::Stream {
            subscriber: id,
            body: pb::server_frame::Body::DocumentDelta(delta),
        });
    }

    // ---- engine events -----------------------------------------------------------------

    /// The engine events of one `feed`, `resize`, `tick`, or `session_ended` call, in order
    /// (ADR-022 "Duties of the session worker"). Call it after such a call and before any
    /// other call to the publisher: the events describe changes the source already shows.
    /// After an engine call that produced no event it may be left out, as the session
    /// runtime does: such a call changes nothing the publisher reads (a cursor that moved or
    /// was hidden comes with a row hint; during a synchronized update the cursor stands).
    /// Calling it with no events is harmless: it costs one read of the cursor.
    ///
    /// Assigns the next sequence numbers, records what changed in the delta log, and appends
    /// one `DocumentDelta` per sequence number for every subscriber that is up to date. The
    /// work is O(events + changed blocks × subscribers + rows sent) and does not depend on
    /// the number of blocks in the document.
    pub fn on_engine_events(
        &mut self,
        source: &mut dyn DocumentSource,
        events: &[EngineEvent],
        now: Timestamp,
        out: &mut Vec<Outbound>,
    ) {
        if !self.synced {
            // The first call: the source already shows what the events say.
            self.begin(source, now);
            self.after_call(source, out);
            return;
        }
        self.begin(source, now);
        let batch = self.merge(source, events);
        if batch.inconsistent || self.blocks != source.block_count() {
            self.resync(source);
        } else {
            self.publish(source, &batch, out);
        }
        self.after_call(source, out);
    }

    /// The caller removed these blocks from the document (a retention policy, a clear-history
    /// action; `SessionEngine::evict` returns them). Every subscriber is told with
    /// `block_removed` ops. A subscriber in the middle of a snapshot goes on with it when
    /// the blocks it has not been sent yet are all still there; otherwise the snapshot
    /// starts over with its next page (see "Subscribing" in the module documentation).
    ///
    /// The work is linear in `removed`, whatever its length: one lookup per id, one pass
    /// over each subscriber's dirty marks, and one op per removed block and subscriber
    /// ([`PublisherStats::removal_steps`] counts them).
    pub fn on_blocks_removed(
        &mut self,
        source: &mut dyn DocumentSource,
        removed: &[BlockId],
        now: Timestamp,
        out: &mut Vec<Outbound>,
    ) {
        self.begin(source, now);
        // A block that is still in the document was not removed; one named twice was
        // removed once.
        let mut gone: HashSet<BlockId> = HashSet::with_capacity(removed.len());
        let mut ops: Vec<LogOp> = Vec::with_capacity(removed.len());
        for id in removed {
            self.stats.removal_steps += 1;
            if source.position_of(*id).is_none() && gone.insert(*id) {
                self.open.remove(id);
                ops.push(LogOp::Removed(*id));
            }
        }
        if self.cursor.as_ref().is_some_and(|(holder, _)| gone.contains(holder)) {
            self.cursor = None;
        }
        self.blocks = self.blocks.saturating_sub(ops.len());
        if self.blocks != source.block_count() {
            self.resync(source);
        } else if !ops.is_empty() {
            let window_limit = self.limits.max_window_blocks as usize;
            for sub in self.subs.values_mut() {
                let before = sub.dirty.visits();
                sub.dirty.prune(sub.dirty_capacity(window_limit), |block| !gone.contains(&block));
                self.stats.removal_steps += sub.dirty.visits() - before;
            }
            for chunk in ops.chunks(self.limits.max_ops_per_delta.max(1)) {
                let seq = self.push_record(chunk.to_vec());
                let before = self.stats.ops;
                self.deliver(source, seq, None, out);
                self.stats.removal_steps += self.stats.ops - before;
            }
        }
        self.after_call(source, out);
    }

    fn push_record(&mut self, ops: Vec<LogOp>) -> u64 {
        self.stats.seqs += 1;
        self.log.push(ops, self.limits.delta_log_len, self.limits.delta_log_bytes)
    }

    /// Merges the events of one call per block and brings the publisher's records of open
    /// blocks and of the cursor up to date.
    fn merge(&mut self, source: &mut dyn DocumentSource, events: &[EngineEvent]) -> Batch {
        let mut batch = Batch::default();
        for event in events {
            match &event.kind {
                EventKind::BlockOpened { id, .. } => {
                    self.blocks += 1;
                    batch.change(*id).opened = true;
                }
                EventKind::BlockMetaChanged { id } | EventKind::BlockClosed { id, .. } => {
                    batch.change(*id).meta = true;
                }
                EventKind::RowsChanged { block, first_row, .. } => {
                    let change = batch.change(*block);
                    change.rows_from =
                        Some(change.rows_from.map_or(*first_row, |from| from.min(*first_row)));
                }
                EventKind::AltScreen { .. } => batch.alt = Some(batch.alt.unwrap_or(false)),
                EventKind::AltScreenRowsChanged { .. } => batch.alt = Some(true),
                EventKind::ScrollBlockToTop { id } => batch.scroll = Some(*id),
                // The only source of the op (contract C-1.3), once per document, and only
                // for a reason that withdraws the labels given so far: then the engine has
                // relabelled its whole document, without a new revision for any block. For
                // `Revoked` no label changed and no op is sent; clients would relabel
                // blocks that the document still calls verified.
                EventKind::VerificationLost { reason }
                    if reason.withdraws_labels() && self.lost.is_none() =>
                {
                    let reason = match reason {
                        VerificationLoss::ConflictingHello => {
                            Some(pb::VerificationLostReason::ConflictingHello)
                        }
                        VerificationLoss::InvalidHello => {
                            Some(pb::VerificationLostReason::InvalidHello)
                        }
                        // The wire's `REVOKED` is for `SessionInfo` only and never in this
                        // op (contract C-1.5): whatever `withdraws_labels` says, no op.
                        VerificationLoss::Revoked => None,
                    };
                    if let Some(reason) = reason {
                        self.lost = Some(reason as i32);
                        batch.slots.push(Slot::VerificationLost(reason as i32));
                    }
                }
                // Session facts (modes, title, working directory, bell, notifications,
                // progress) travel in session events, not in the document.
                _ => {}
            }
        }

        // The cursor moves without an event of its own. During a synchronized update the
        // announced cursor stands, like the rows (spec §5.5 item 7).
        if !self.in_sync() {
            let cursor = self.read_cursor(source);
            if cursor != self.cursor {
                let old = self.cursor.take().map(|(block, _)| block);
                let new = cursor.as_ref().map(|(block, _)| *block);
                self.cursor = cursor;
                // The block that lost the cursor gets an op that says so.
                for block in [old, new].into_iter().flatten() {
                    if source.position_of(block).is_some() {
                        batch.change(block);
                    }
                }
                // And it gets it first: when the changes of this call are split over several
                // deltas, no delta leaves two blocks with the cursor. The block was there
                // before the call, so its op depends on no other op of the call.
                if let Some(at) = old.and_then(|old| batch.index.get(&old)).copied()
                    && let Some(slot) = batch
                        .slots
                        .iter()
                        .position(|slot| matches!(slot, Slot::Block(b) if *b == at))
                {
                    let slot = batch.slots.remove(slot);
                    batch.slots.insert(0, slot);
                }
            }
        }

        let pty = self.pty_cols();
        for at in 0..batch.changes.len() {
            let mut change = batch.changes[at];
            let facts = self.facts(source, change.block).map(|f| (f.lifecycle, f.revision));
            let Some((lifecycle, source_revision)) = facts else {
                // Named by an event and not in the document.
                batch.inconsistent = true;
                continue;
            };
            let closed = closed_revision(source_revision);
            let open_now = !lifecycle.is_closed();
            if !open_now && self.cursor.as_ref().is_some_and(|(holder, _)| *holder == change.block)
            {
                // A closed block does not hold the cursor, whatever the screen says next:
                // during a synchronized update the announced cursor stands, and it must not
                // stand on a block that has closed. The ops built for this block below
                // say so.
                self.cursor = None;
            }
            if change.opened {
                change.revision = closed;
                if open_now {
                    let row_count = self.count(source, change.block, pty).unwrap_or(0);
                    self.open.insert(change.block, OpenRec { revision: closed, row_count });
                }
            } else if let Some(mut rec) = self.open.get(&change.block).copied() {
                change.was_open = true;
                change.base = Some(rec.revision);
                if open_now {
                    if change.meta || change.rows_from.is_some() {
                        if closed > rec.revision {
                            rec.revision = closed;
                        } else if rec.revision - closed < self.local_max {
                            rec.revision += 1;
                        }
                    }
                    if change.rows_from.is_some() {
                        rec.row_count = self.count(source, change.block, pty).unwrap_or(0);
                    }
                    self.open.insert(change.block, rec);
                    change.revision = rec.revision;
                } else {
                    self.open.remove(&change.block);
                    change.revision = closed.max(rec.revision);
                }
            } else if open_now {
                // An open block the publisher has no record of.
                batch.inconsistent = true;
            } else {
                // A closed block: all that can change is that it no longer holds the cursor.
                change.base = Some(closed);
                change.revision = closed;
            }
            batch.changes[at] = change;
        }
        batch
    }

    /// Assigns sequence numbers to the changes of one call and sends them.
    fn publish(&mut self, source: &mut dyn DocumentSource, batch: &Batch, out: &mut Vec<Outbound>) {
        let mut ops = Vec::with_capacity(batch.slots.len() + 2);
        for slot in &batch.slots {
            ops.push(match *slot {
                Slot::VerificationLost(reason) => LogOp::VerificationLost(reason),
                Slot::Block(at) => {
                    let change = &batch.changes[at];
                    if change.opened {
                        LogOp::Opened(change.block)
                    } else {
                        let rows = change.rows_from.is_some();
                        LogOp::Changed {
                            block: change.block,
                            revision: change.revision,
                            forced: rows && change.base == Some(change.revision),
                        }
                    }
                }
            });
        }
        if batch.alt.is_some() {
            ops.push(LogOp::Alt);
        }
        if let Some(block) = batch.scroll {
            ops.push(LogOp::ScrollTop(block));
        }
        if self.lost.is_some() && batch.slots.iter().any(|s| matches!(s, Slot::VerificationLost(_)))
        {
            self.downgrade_held_infos();
        }
        for chunk in ops.chunks(self.limits.max_ops_per_delta.max(1)) {
            let seq = self.push_record(chunk.to_vec());
            self.deliver(source, seq, Some(batch), out);
        }
    }

    /// Block metadata that waits to be sent was read before verification was withdrawn.
    fn downgrade_held_infos(&mut self) {
        let unverified = pb::Trust::Unverified as i32;
        for sub in self.subs.values_mut() {
            for info in &mut sub.sweep_ready {
                info.trust = unverified;
            }
            if let Phase::Paging(paging) = &mut sub.phase {
                paging.captured.values_mut().for_each(|info| info.trust = unverified);
                // O(blocks read ahead), once per document.
                if let Some(held) = &mut paging.held {
                    held.ahead.iter_mut().for_each(|info| info.trust = unverified);
                }
            }
        }
    }

    /// Sends the delta of `seq` to every subscriber that has been sent everything before it.
    fn deliver(
        &mut self,
        source: &mut dyn DocumentSource,
        seq: u64,
        fresh: Option<&Batch>,
        out: &mut Vec<Outbound>,
    ) {
        for id in self.sub_ids() {
            let Some(mut sub) = self.subs.remove(&id) else { continue };
            if sub.following() && sub.sent_seq + 1 == seq {
                self.send_delta(source, id, &mut sub, seq, fresh, out);
                self.settle(&mut sub);
            }
            self.subs.insert(id, sub);
        }
    }

    /// What every call ends with: row requests that waited and can be answered now.
    fn after_call(&mut self, source: &mut dyn DocumentSource, out: &mut Vec<Outbound>) {
        for id in self.sub_ids() {
            let Some(mut sub) = self.subs.remove(&id) else { continue };
            if !sub.deferred.is_empty() {
                self.release_fetches(source, id, &mut sub, out);
            }
            self.subs.insert(id, sub);
        }
    }

    // ---- requests ----------------------------------------------------------------------

    /// Subscribes `subscriber` (spec §6.5 "Viewport subscriptions", "Reliability").
    ///
    /// * **Replay** when `last_seq` is not 0, not after the current sequence number, still
    ///   within the delta log, and `force_snapshot` is not set: one response with
    ///   `snapshot = false` and `resume_seq = last_seq`, then the deltas after it, each built
    ///   from the log's record and the document as it is now. If `layout_cols` is not
    ///   `cols`, the row counts the client retains are for another width (or it retains
    ///   none, 0): closed blocks are then laid out again for the subscriber's width, as
    ///   after a width change (contract C-1.4).
    /// * **Snapshot** otherwise: pages of at most
    ///   [`PublisherLimits::snapshot_page_blocks`] blocks and about
    ///   [`PublisherLimits::snapshot_page_bytes`], all describing the document at one
    ///   sequence number. The first pages are appended here, the rest by
    ///   [`tick`](Self::tick); deltas assigned meanwhile follow the last page.
    ///
    /// A snapshot that cannot be finished (the deltas after it are no longer in the log, a
    /// block it had not sent yet was removed) starts over under the same request id, from
    /// page 0 (contract C-1.4), at most twice in a row before a held snapshot sees it
    /// through. So does the stream of a subscriber that fell behind the log before it had
    /// caught up. The module documentation ("Subscribing") lists every reason and the
    /// progress guarantee.
    ///
    /// The window is clamped as [`set_window`](Self::set_window) describes. `cols` 0 is
    /// refused (`INVALID_REQUEST`); a width above 1,000 columns is served at 1,000. A
    /// subscriber that is subscribed already is subscribed anew, and its waiting row requests
    /// are refused.
    pub fn subscribe(
        &mut self,
        source: &mut dyn DocumentSource,
        subscriber: SubscriberId,
        request_id: u64,
        request: &pb::DocumentSubscribeRequest,
        now: Timestamp,
        out: &mut Vec<Outbound>,
    ) -> Result<(), PublishError> {
        self.check_document(&request.document_id)?;
        let cols = width(request.cols)?;
        if !self.subs.contains_key(&subscriber) && self.subs.len() >= self.limits.max_subscribers {
            return Err(PublishError::TooManySubscribers { limit: self.limits.max_subscribers });
        }
        self.begin(source, now);
        if self.blocks != source.block_count() {
            self.resync(source);
        }
        let window = self.window(source, request.window.as_ref())?;
        if let Some(old) = self.subs.remove(&subscriber) {
            for fetch in old.deferred {
                out.push(PublishError::Superseded.reply(subscriber, fetch.request_id));
            }
        }
        let mut sub = Subscriber::new(request_id, request.cols, cols, window);
        let head = self.log.head();
        let last = request.last_seq;
        // A number up to that of a plan means the document's state only to a subscriber
        // that followed the log; one that was sent a plan holds another state there.
        let floor = self.log.floor().max(self.plan_floor);
        let replay = !request.force_snapshot && last != 0 && last <= head && last >= floor;
        if replay {
            self.stats.replays += 1;
            sub.sent_seq = last;
            // The records since `last` say whether the alt screen started or ended, but not
            // which of its rows this client was sent before: it gets the whole screen again.
            sub.alt_resend = true;
            // The width the client's row counts of closed blocks are for; 0: it has none.
            let layout = width(request.layout_cols).ok();
            if layout != Some(cols) {
                sub.sweep = Some(Sweep { last: None, old_cols: layout });
            }
            let response = pb::DocumentSubscribeResponse {
                snapshot: false,
                resume_seq: last,
                ..Default::default()
            };
            let bytes = wire::op_bytes(&response);
            let body = pb::server_frame::Body::DocumentSubscribe(response);
            self.send_reply(subscriber, &mut sub, request_id, body, bytes, out);
            self.catch_up(source, subscriber, &mut sub, out);
        } else {
            self.start_snapshot(source, &mut sub, Restart::First);
            self.send_pages(source, subscriber, &mut sub, out);
        }
        self.subs.insert(subscriber, sub);
        self.after_call(source, out);
        Ok(())
    }

    /// Moves a subscriber's window and states its width (spec §6.5 "Scrolling moves the
    /// window").
    ///
    /// * The window takes effect at once. Nothing is sent for it: the rows a client holds
    ///   for a block are of the block's revision or it holds none, inside the window and
    ///   outside, so from now on the blocks inside get `rows` and the others
    ///   `block_changed`.
    /// * A window of more than [`PublisherLimits::max_window_blocks`] blocks is clamped to
    ///   its **last** blocks, the ones nearest the live end. An end of a range that is not
    ///   in the document (it was removed, as the oldest blocks are by retention) is
    ///   resolved, not refused: the range keeps its other end and reaches up to the limit
    ///   from there, and a range with neither end is the newest blocks. A range whose ends
    ///   are reversed selects nothing. The response carries the window in effect (contract
    ///   C-1.4): the clamped tail count, the first and last block of the resolved range, or
    ///   an empty window.
    /// * A range whose end is removed **later** stays in effect the same way, with the
    ///   number of blocks it had when it was set: it keeps its other end, and with neither
    ///   end it is the newest blocks. No message says so; the client's next request states
    ///   its window anew.
    /// * `cols` 0 is refused (`INVALID_REQUEST`); a width above 1,000 is clamped, and the
    ///   response says so. A new width takes effect when it has stood for
    ///   [`PublisherLimits::width_change_debounce`]; then closed blocks are laid out for it,
    ///   newest first and a bounded number per [`tick`](Self::tick), and every block whose
    ///   row count changed gets a `block_changed`. Until then row requests at the new width
    ///   wait.
    pub fn set_window(
        &mut self,
        source: &mut dyn DocumentSource,
        subscriber: SubscriberId,
        request_id: u64,
        request: &pb::DocumentSetWindowRequest,
        now: Timestamp,
        out: &mut Vec<Outbound>,
    ) -> Result<(), PublishError> {
        self.check_document(&request.document_id)?;
        let cols = width(request.cols)?;
        if !self.subs.contains_key(&subscriber) {
            return Err(PublishError::NotSubscribed);
        }
        self.begin(source, now);
        if self.blocks != source.block_count() {
            self.resync(source);
        }
        let window = self.window(source, request.window.as_ref())?;
        let Some(mut sub) = self.subs.remove(&subscriber) else {
            return Err(PublishError::NotSubscribed);
        };
        sub.window = window;
        sub.dirty.prune(sub.dirty_capacity(self.limits.max_window_blocks as usize), |_| true);
        sub.pending_width = (request.cols != sub.requested_cols).then(|| PendingWidth {
            requested: request.cols,
            cols,
            due: deadline(now, self.limits.width_change_debounce),
        });
        let response = pb::DocumentSetWindowResponse {
            window: Some(Self::window_in_effect(window)),
            cols: u32::from(cols),
        };
        let bytes = wire::op_bytes(&response);
        let body = pb::server_frame::Body::DocumentSetWindow(response);
        self.send_reply(subscriber, &mut sub, request_id, body, bytes, out);
        self.subs.insert(subscriber, sub);
        self.after_call(source, out);
        Ok(())
    }

    /// Answers a row request (spec §5.6 "Clients fetch historical ranges on demand").
    ///
    /// The response holds rows `[first_row, …)` of the block in the subscriber's row space
    /// (its own width for a closed block, the PTY's for an open one): at most `max_rows`,
    /// [`PublisherLimits::max_fetch_rows`], and about [`PublisherLimits::max_fetch_bytes`],
    /// and none past `row_count`. `first_row` past the end and `max_rows` 0 give no rows and
    /// the right `row_count`.
    ///
    /// **Ordering (C-1.2).** The response is appended to `out` when the subscriber has been
    /// sent every delta up to the current sequence number, and it carries the block's
    /// revision of that moment: it follows every delta that brought the block there and
    /// precedes every delta that changes it further. Until that holds the request waits:
    /// while the subscriber is being sent a snapshot or is behind the log, while its new
    /// width has not taken effect (for a closed block), and while a synchronized update is
    /// open (for an open block, whose rows are in the middle of a change). A waiting request
    /// is answered by a later call, with an error frame if its block is gone by then.
    pub fn fetch_rows(
        &mut self,
        source: &mut dyn DocumentSource,
        subscriber: SubscriberId,
        request_id: u64,
        request: &pb::BlockRowsRequest,
        now: Timestamp,
        out: &mut Vec<Outbound>,
    ) -> Result<(), PublishError> {
        self.check_document(&request.document_id)?;
        let block = block_id("block_id", &request.block_id)?;
        width(request.cols)?;
        let Some(mut sub) = self.subs.remove(&subscriber) else {
            return Err(PublishError::NotSubscribed);
        };
        self.begin(source, now);
        let fetch = DeferredFetch {
            request_id,
            block,
            first_row: request.first_row,
            max_rows: request.max_rows,
            cols: request.cols,
        };
        let result = match self.try_fetch(source, subscriber, &mut sub, &fetch, out) {
            Ok(true) => Ok(()),
            Ok(false) if sub.deferred.len() >= self.limits.max_deferred_fetches => {
                Err(PublishError::TooManyFetches { limit: self.limits.max_deferred_fetches })
            }
            Ok(false) => {
                self.stats.deferred_fetches += 1;
                sub.deferred.push_back(fetch);
                Ok(())
            }
            Err(error) => Err(error),
        };
        self.subs.insert(subscriber, sub);
        result
    }

    /// Answers `fetch` if it can be answered now. `Ok(false)`: it has to wait.
    fn try_fetch(
        &mut self,
        source: &mut dyn DocumentSource,
        id: SubscriberId,
        sub: &mut Subscriber,
        fetch: &DeferredFetch,
        out: &mut Vec<Outbound>,
    ) -> Result<bool, PublishError> {
        let lifecycle = source.block_lifecycle(fetch.block).ok_or(PublishError::UnknownBlock)?;
        let open = !lifecycle.is_closed();
        let pending = sub.pending_width.is_some_and(|pending| pending.requested == fetch.cols);
        if fetch.cols != sub.requested_cols && !pending {
            return Err(PublishError::WidthMismatch);
        }
        let waits = !sub.live(self.log.head())
            || (open && self.in_sync())
            || (!open && fetch.cols != sub.requested_cols);
        if waits {
            return Ok(false);
        }
        let (cols, row_count, revision, _) =
            self.space(source, sub.cols, fetch.block).ok_or(PublishError::UnknownBlock)?;
        let most = u64::from(fetch.max_rows.min(self.limits.max_fetch_rows))
            .min(row_count.saturating_sub(fetch.first_row));
        let mut rows = Vec::new();
        if most > 0 {
            self.stats.source_calls += 1;
            // `most` is at most `max_fetch_rows`, a `u32`.
            let read = source.rows(fetch.block, cols, fetch.first_row, most as u32);
            let mut bytes = 0;
            for row in read.unwrap_or_default().iter().take(most as usize) {
                let row = SizedRow::new(row);
                if !rows.is_empty() && bytes + row.bytes > self.limits.max_fetch_bytes {
                    break;
                }
                bytes += row.bytes;
                rows.push(row.row);
            }
        }
        self.stats.fetches += 1;
        self.stats.rows += rows.len() as u64;
        let response =
            pb::BlockRowsResponse { revision, row_count, first_row: fetch.first_row, rows };
        let bytes = wire::op_bytes(&response);
        let body = pb::server_frame::Body::BlockRows(response);
        self.send_reply(id, sub, fetch.request_id, body, bytes, out);
        Ok(true)
    }

    fn release_fetches(
        &mut self,
        source: &mut dyn DocumentSource,
        id: SubscriberId,
        sub: &mut Subscriber,
        out: &mut Vec<Outbound>,
    ) {
        for _ in 0..sub.deferred.len() {
            let Some(fetch) = sub.deferred.pop_front() else { break };
            match self.try_fetch(source, id, sub, &fetch, out) {
                Ok(true) => {}
                Ok(false) => sub.deferred.push_back(fetch),
                Err(error) => out.push(error.reply(id, fetch.request_id)),
            }
        }
    }

    // ---- time-driven work --------------------------------------------------------------

    /// Does the work that waits for time or for a subscriber's queue: width changes that are
    /// due, further snapshot pages, deltas for subscribers that are behind the log, the next
    /// part of a re-layout, and the rows a subscriber was not sent while it was slow. Each
    /// call does a bounded amount for each subscriber; call it when
    /// [`next_deadline`](Self::next_deadline) has passed.
    ///
    /// Work that concerns single subscribers needs a sequence number when no change of the
    /// document carries it, and every other subscriber then gets an empty delta. At most one
    /// such number is assigned per [`PublisherLimits::private_work_interval`], for all
    /// subscribers together, whatever any of them does.
    pub fn tick(
        &mut self,
        source: &mut dyn DocumentSource,
        now: Timestamp,
        out: &mut Vec<Outbound>,
    ) {
        self.begin(source, now);
        if self.blocks != source.block_count() {
            self.resync(source);
        }
        let limit = self.limits.max_pending_bytes_per_subscriber;
        let mut private = false;
        for id in self.sub_ids() {
            let Some(mut sub) = self.subs.remove(&id) else { continue };
            if sub.pending_width.is_some_and(|pending| pending.due <= now) {
                self.apply_width(&mut sub);
            }
            if matches!(sub.phase, Phase::Waiting) && !sub.slow(limit) {
                self.start_snapshot(source, &mut sub, Restart::Waited);
            }
            if !self.copy_ahead(source, &mut sub) {
                self.start_snapshot(source, &mut sub, Restart::Document);
            }
            if !sub.following() {
                self.send_pages(source, id, &mut sub, out);
            }
            if sub.following() && sub.sent_seq < self.log.head() {
                self.catch_up(source, id, &mut sub, out);
            }
            if sub.live(self.log.head()) && !sub.slow(limit) {
                self.sweep(source, &mut sub);
                private |= sub.wants_private(self.in_sync, &self.limits);
            }
            self.subs.insert(id, sub);
        }
        if private && self.private_due() <= now {
            // A sequence number of its own for work that concerns single subscribers; the
            // others get an empty delta, since no subscriber may see a gap.
            self.stats.idle_seqs += 1;
            self.last_private = Some(now);
            let seq = self.push_record(Vec::new());
            self.deliver(source, seq, None, out);
        }
        self.after_call(source, out);
    }

    /// A subscriber's new width takes effect.
    fn apply_width(&mut self, sub: &mut Subscriber) {
        let Some(pending) = sub.pending_width.take() else { return };
        let old = sub.cols;
        sub.requested_cols = pending.requested;
        sub.cols = pending.cols;
        if old == sub.cols {
            return;
        }
        self.stats.relayouts += 1;
        if sub.following() {
            // The row counts the client holds are for `old`, unless a re-layout was under
            // way: then they are for more than one width.
            let known = sub.sweep.is_none() && sub.sweep_ready.is_empty();
            sub.sweep = Some(Sweep { last: None, old_cols: known.then_some(old) });
            sub.sweep_ready.clear();
            sub.sweep_ready_bytes = 0;
            // Rows of closed blocks are numbered anew.
            sub.dirty.reset_rows();
        }
        // A snapshot that is being paged is not started over: it stays at the width it
        // began with ([`Paging::cols`]), and the re-layout starts after its last page. So a
        // client cannot keep its own snapshot from finishing by changing its width.
    }

    /// Examines the next closed blocks of a re-layout, from the newest block to the oldest,
    /// and keeps a `BlockInfo` for each whose row count the subscriber has to learn: at most
    /// [`PublisherLimits::snapshot_page_blocks`] blocks per call, and none while the results
    /// that wait fill a delta. The results are sent when they fill a delta or the re-layout
    /// is over, so it takes as few sequence numbers as its size allows.
    fn sweep(&mut self, source: &mut dyn DocumentSource, sub: &mut Subscriber) {
        let Some(mut sweep) = sub.sweep else { return };
        // The blocks before this position are still to examine.
        let mut position = match sweep.last.map(|last| source.position_of(last)) {
            None => source.block_count(),
            Some(Some(position)) => position,
            Some(None) => {
                // The block examined last was removed: where the sweep stood is unknown.
                sweep.last = None;
                source.block_count()
            }
        };
        let mut examined = 0;
        while position > 0
            && examined < self.limits.snapshot_page_blocks.max(1)
            && !sub.page_full(&self.limits)
        {
            position -= 1;
            examined += 1;
            let Some(id) = source.block_id_at(position) else { break };
            sweep.last = Some(id);
            // An open block is laid out at the PTY width, and gets its count when it closes.
            if !source.block_lifecycle(id).is_some_and(|lifecycle| lifecycle.is_closed()) {
                continue;
            }
            // A block without rows has none at any width.
            let rows = self.count(source, id, sub.cols).unwrap_or(0);
            let same = rows == 0
                || sweep.old_cols.is_some_and(|old| self.count(source, id, old) == Some(rows));
            if same {
                continue;
            }
            if let Some(info) = self.info(source, sub.cols, id) {
                sub.sweep_ready_bytes += wire::op_bytes(&info);
                sub.sweep_ready.push(info);
            }
        }
        sub.sweep = (position > 0).then_some(sweep);
    }

    // ---- snapshots and catching up -------------------------------------------------------

    /// Starts a snapshot of the document as it is now.
    ///
    /// Its pages are read from the document as they are sent: the blocks that are open are
    /// copied here, so that the pages show them as they were at the snapshot's sequence
    /// number however long the paging takes; closed blocks do not change. Such a snapshot
    /// cannot be finished when a block it has not read yet is removed, or (unless it is
    /// held) when the deltas after it leave the log; it then starts over
    /// ([`Restart::Document`]).
    ///
    /// **Progress.** After [`LAZY_SNAPSHOTS`] such restarts in a row, the next snapshot of
    /// the subscription is **held** ([`Held`]): it reads the document ahead of its pages,
    /// at most [`COPY_PER_CALL`] blocks per call ([`Publisher::copy_ahead`]), and once it has
    /// read every block nothing the document does can make it start over. If the log has
    /// lost the deltas after it by the time its last page is sent, they are worked out from
    /// the document ([`Publisher::plan_catch_up`]). A held snapshot starts only while fewer
    /// than [`PublisherLimits::max_held_snapshots`] subscribers hold one and the copies
    /// hold less than [`PublisherLimits::max_held_bytes`]; otherwise the subscriber waits
    /// ([`Phase::Waiting`]) and is sent nothing meanwhile, until there is room or a holder
    /// has taken nothing for [`PublisherLimits::held_snapshot_patience`]
    /// ([`Publisher::take_place`]).
    fn start_snapshot(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &mut Subscriber,
        cause: Restart,
    ) {
        match cause {
            Restart::First => sub.restarts = 0,
            Restart::Document => {
                self.stats.snapshot_restarts += 1;
                sub.restarts = sub.restarts.saturating_add(1);
            }
            Restart::Waited => {}
        }
        sub.listed = None;
        sub.plan = None;
        sub.dirty.clear();
        sub.sweep = None;
        sub.sweep_ready = Vec::new();
        sub.sweep_ready_bytes = 0;
        sub.alt_remaining = 0;
        sub.alt_resend = false;
        let held = sub.restarts >= self.lazy_snapshots && self.limits.max_held_snapshots > 0;
        if held {
            // `sub` is not among `self.subs` while a call works on it.
            sub.phase = Phase::Waiting;
            if !self.has_place() && !self.take_place() {
                return;
            }
            sub.progress = self.now;
            self.stats.held_snapshots += 1;
        }
        self.stats.snapshots += 1;
        let total = source.block_count();
        let mut captured = HashMap::with_capacity(self.open.len());
        let mut captured_bytes = 0;
        let open: Vec<BlockId> = self.open.keys().copied().collect();
        for id in open {
            if let Some(info) = self.info(source, sub.cols, id) {
                captured_bytes += wire::op_bytes(&info);
                captured.insert(id, info);
            }
        }
        let held = held.then(|| {
            Box::new(Held {
                listed: Listed {
                    open: captured.keys().copied().collect(),
                    lost: self.lost.is_some(),
                    ..Listed::default()
                },
                ..Held::default()
            })
        });
        sub.phase = Phase::Paging(Paging {
            resume_seq: self.log.head(),
            cols: sub.cols,
            total,
            sent: 0,
            page: 0,
            captured,
            captured_bytes,
            read: 0,
            next: source.block_id_at(0),
            last: total.checked_sub(1).and_then(|last| source.block_id_at(last)),
            held,
        });
        // A held snapshot reads its first blocks ahead at once: a document of up to
        // `COPY_PER_CALL` blocks is held whole before anything else can happen to it. (A
        // snapshot that has just started can always be read.)
        self.copy_ahead(source, sub);
    }

    /// Number of subscribers that hold a copy of the block list.
    fn holders(&self) -> usize {
        self.subs.values().filter(|sub| sub.holds_snapshot()).count()
    }

    /// Bytes the held snapshots hold, for all subscribers among `self.subs`.
    fn held_in_use(&self) -> usize {
        self.subs.values().map(Subscriber::held_bytes).sum()
    }

    /// A held snapshot may start: fewer holders than allowed, and room in the byte budget.
    fn has_place(&self) -> bool {
        self.holders() < self.limits.max_held_snapshots
            && self.held_in_use() < self.limits.max_held_bytes
    }

    /// When a holder that takes nothing has had its place for long enough to lose it.
    fn place_due(&self, sub: &Subscriber) -> Timestamp {
        deadline(sub.progress, self.limits.held_snapshot_patience)
    }

    /// Frees a place among the held snapshots for a subscriber that waits, if a holder has
    /// taken neither a page nor a delta for [`PublisherLimits::held_snapshot_patience`]: the
    /// one that has taken nothing for the longest loses its copy. So a connection that has
    /// stopped draining cannot keep the others from their snapshots.
    ///
    /// A holder that was still paging waits for a place in turn. So does one that was being
    /// sent deltas worked out from the document ([`Plan`]): its state is known only through
    /// what it has been told, and the rest of the plan is lost with the copy, so it needs a
    /// snapshot. One that reads the log keeps reading it, and gets a snapshot like any
    /// subscriber if the log no longer reaches it.
    fn take_place(&mut self) -> bool {
        let now = self.now;
        let stuck = self
            .subs
            .iter()
            .filter(|(_, sub)| sub.holds_snapshot() && self.place_due(sub) <= now)
            .min_by_key(|(_, sub)| sub.progress)
            .map(|(id, _)| *id);
        let Some(sub) = stuck.and_then(|id| self.subs.get_mut(&id)) else { return false };
        self.stats.places_taken += 1;
        sub.listed = None;
        let planned = sub.plan.take().is_some();
        if !sub.following() || planned {
            sub.phase = Phase::Waiting;
        }
        true
    }

    /// Reads the next blocks of a snapshot from the document, in order: at most `most`
    /// blocks, and beyond the first, while their encoded size is below `most_bytes` and
    /// their size in memory below `memory`. A held snapshot lists their ids. `None`: a block
    /// not read yet was removed, and the snapshot cannot be finished.
    fn read_blocks(
        &mut self,
        source: &mut dyn DocumentSource,
        paging: &mut Paging,
        most: usize,
        most_bytes: usize,
        memory: usize,
    ) -> Option<Vec<pb::BlockInfo>> {
        let remaining = paging.total - paging.read;
        let mut blocks: Vec<pb::BlockInfo> = Vec::new();
        if remaining == 0 || most == 0 {
            return Some(blocks);
        }
        // Blocks are added at the end only, so the blocks still to read are those from
        // `next` to `last`: all of them are there exactly when both ends are and nothing is
        // missing between them.
        let from = source.position_of(paging.next?)?;
        let to = source.position_of(paging.last?)?;
        if to < from || to - from + 1 != remaining {
            return None;
        }
        let (mut size, mut held_bytes) = (0, 0);
        let mut position = from;
        while blocks.len() < remaining.min(most)
            && (blocks.is_empty() || (size < most_bytes && held_bytes < memory))
        {
            let block = source.block_id_at(position)?;
            let info = match paging.captured.get(&block) {
                Some(info) => info.clone(),
                None => self.info(source, paging.cols, block)?,
            };
            size += wire::op_bytes(&info);
            held_bytes += wire::info_bytes(&info) + size_of::<BlockId>();
            if let Some(held) = &mut paging.held {
                held.listed.ids.push(block);
            }
            blocks.push(info);
            position += 1;
        }
        paging.read += blocks.len();
        paging.next = source.block_id_at(position);
        Some(blocks)
    }

    /// Reads a held snapshot's next blocks ahead of its pages: at most [`COPY_PER_CALL`]
    /// blocks, once per call and subscriber (also when its snapshot started over in this
    /// call), whether or not the subscriber is slow, and only while the held copies of all
    /// subscribers hold less than [`PublisherLimits::max_held_bytes`] (they pass it by at
    /// most one block). `false`: a block not read yet was removed.
    ///
    /// The stop rule is the measured [`Subscriber::held_bytes`], not the estimate
    /// [`read_blocks`](Self::read_blocks) keeps while it reads: that estimate counts each
    /// block as a new `BlockInfo` and a new id, but a block that fills a spare slot of the
    /// read-ahead (freed by a page sent) or of the id list was counted already, as spare
    /// capacity. So it reads again until the measured bytes reach the budget.
    fn copy_ahead(&mut self, source: &mut dyn DocumentSource, sub: &mut Subscriber) -> bool {
        let others = self.held_in_use();
        let room = |sub: &Subscriber, limit: usize| limit.saturating_sub(others + sub.held_bytes());
        let first_room = room(sub, self.limits.max_held_bytes);
        let Phase::Paging(paging) = &mut sub.phase else { return true };
        // Once per call and subscriber, also when the snapshot started over in this call.
        if paging.held.is_none() || first_room == 0 || paging.read == paging.total {
            return true;
        }
        if sub.copied_in == self.calls {
            return true;
        }
        sub.copied_in = self.calls;
        let mut left = COPY_PER_CALL;
        let mut space = first_room;
        while left > 0 && space > 0 {
            let Phase::Paging(paging) = &mut sub.phase else { return true };
            let Some(blocks) = self.read_blocks(source, paging, left, usize::MAX, space) else {
                return false;
            };
            if blocks.is_empty() {
                break;
            }
            left -= blocks.len();
            self.stats.blocks_copied += blocks.len() as u64;
            if let Some(held) = &mut paging.held {
                for info in blocks {
                    held.ahead_bytes += wire::info_bytes(&info);
                    held.ahead.push_back(info);
                }
            }
            space = room(sub, self.limits.max_held_bytes);
        }
        true
    }

    /// A held snapshot has blocks to read ahead and room for them.
    fn wants_copy(&self, sub: &Subscriber) -> bool {
        matches!(&sub.phase, Phase::Paging(paging) if paging.held.is_some() && paging.read < paging.total)
            && self.held_in_use() < self.limits.max_held_bytes
    }

    /// The blocks of a snapshot's next page: what a held snapshot has read ahead, then
    /// blocks read from the document. `None`: the snapshot cannot be continued.
    fn next_page(
        &mut self,
        source: &mut dyn DocumentSource,
        paging: &mut Paging,
    ) -> Option<Vec<pb::BlockInfo>> {
        let most_blocks = self.limits.snapshot_page_blocks.max(1) as usize;
        let most_bytes = self.limits.snapshot_page_bytes;
        let mut blocks: Vec<pb::BlockInfo> = Vec::new();
        let mut size = 0;
        let mut ahead = false;
        match &mut paging.held {
            Some(held) => {
                while blocks.len() < most_blocks && (blocks.is_empty() || size < most_bytes) {
                    let Some(info) = held.ahead.pop_front() else { break };
                    held.ahead_bytes = held.ahead_bytes.saturating_sub(wire::info_bytes(&info));
                    size += wire::op_bytes(&info);
                    blocks.push(info);
                }
                ahead = !held.ahead.is_empty();
                if !ahead {
                    held.ahead = VecDeque::new();
                }
            }
            // The deltas that follow the snapshot must still be in the log. (A held
            // snapshot works them out from the document if they are not.)
            None if self.log.floor() > paging.resume_seq => return None,
            None => {}
        }
        if !ahead && blocks.len() < most_blocks && (blocks.is_empty() || size < most_bytes) {
            let most = most_blocks - blocks.len();
            let bytes = if blocks.is_empty() { most_bytes } else { most_bytes - size };
            blocks.extend(self.read_blocks(source, paging, most, bytes, usize::MAX)?);
        }
        paging.sent += blocks.len();
        Some(blocks)
    }

    /// Sends the next pages of a subscriber's snapshot: at most [`PAGES_PER_CALL`], and none
    /// while the subscriber is slow.
    fn send_pages(
        &mut self,
        source: &mut dyn DocumentSource,
        id: SubscriberId,
        sub: &mut Subscriber,
        out: &mut Vec<Outbound>,
    ) {
        let limit = self.limits.max_pending_bytes_per_subscriber;
        let mut pages = 0;
        while pages < self.pages_per_call {
            if sub.slow(limit) {
                return;
            }
            let Phase::Paging(paging) = &mut sub.phase else { return };
            let Some(blocks) = self.next_page(source, paging) else {
                // It starts over, with its first page in this call: a snapshot that has
                // just started can always be read, so this happens once per call at most.
                self.start_snapshot(source, sub, Restart::Document);
                continue;
            };
            pages += 1;
            sub.progress = self.now;
            let more = paging.sent < paging.total;
            let (resume_seq, total, page, cols) =
                (paging.resume_seq, paging.total, paging.page, paging.cols);
            paging.page = paging.page.saturating_add(1);
            let mut alt_screen = None;
            if !more {
                let listed = paging.held.take().map(|held| held.listed);
                // The alt screen is beside the block list and is replaced whole: it is sent
                // as it is now, and the deltas after `resume_seq` that concern it send it
                // again.
                sub.alt_known = None;
                if let Some(alt) = self.alt(source) {
                    // At most `MAX_ALT_SCREEN_ROWS` rows, which fits both types.
                    let rows = alt.rows.len() as u16;
                    sub.alt_known = Some((alt.cols, rows));
                    alt_screen = Some(pb::AltScreenDelta {
                        active: true,
                        cols: u32::from(alt.cols),
                        rows: u32::from(rows),
                        first_row: 0,
                        changed_rows: alt.rows.iter().map(|row| row.row.clone()).collect(),
                        cursor: alt.cursor,
                    });
                }
                sub.phase = Phase::Following;
                sub.sent_seq = resume_seq;
                sub.listed = listed;
                if cols != sub.cols {
                    // Its width changed while it was being paged: the row counts of the
                    // snapshot are for the width it began with, and the blocks are laid out
                    // for the new one now.
                    sub.sweep = Some(Sweep { last: None, old_cols: Some(cols) });
                }
                self.settle(sub);
            }
            self.stats.pages += 1;
            let response = pb::DocumentSubscribeResponse {
                snapshot: true,
                resume_seq,
                blocks,
                more,
                alt_screen,
                page,
                total_blocks: total as u64,
            };
            let bytes = wire::op_bytes(&response);
            let body = pb::server_frame::Body::DocumentSubscribe(response);
            self.send_reply(id, sub, sub.request_id, body, bytes, out);
        }
    }

    /// Sends a subscriber that is behind the log the next deltas: at most
    /// [`CATCH_UP_PER_CALL`], and none while it is slow. When the log no longer reaches it,
    /// the deltas are worked out from the document if the publisher knows what the
    /// subscriber holds (it was sent a held snapshot); otherwise it gets a snapshot.
    fn catch_up(
        &mut self,
        source: &mut dyn DocumentSource,
        id: SubscriberId,
        sub: &mut Subscriber,
        out: &mut Vec<Outbound>,
    ) {
        let limit = self.limits.max_pending_bytes_per_subscriber;
        for _ in 0..CATCH_UP_PER_CALL {
            if !sub.following() || sub.sent_seq >= self.log.head() || sub.slow(limit) {
                break;
            }
            let seq = sub.sent_seq + 1;
            sub.progress = self.now;
            if let Some(plan) = &mut sub.plan {
                // The plan's changes are spread evenly over the numbers up to `upto`. Each
                // of them took an op of a record of those numbers (but the alt screen's),
                // so a delta has about as many ops as a record may have.
                let left = usize::try_from(plan.upto.saturating_sub(sub.sent_seq)).unwrap_or(1);
                let take = plan.ops.len().div_ceil(left.max(1));
                let record: Vec<LogOp> = plan.ops.drain(..take).collect();
                if seq >= plan.upto {
                    sub.plan = None;
                }
                self.send_record(source, id, sub, seq, record, None, out);
            } else if self.log.floor() > sub.sent_seq {
                match sub.listed.take() {
                    Some(listed) => self.plan_catch_up(source, sub, listed),
                    None => {
                        self.start_snapshot(source, sub, Restart::Document);
                        self.send_pages(source, id, sub, out);
                        break;
                    }
                }
            } else {
                self.send_delta(source, id, sub, seq, None, out);
            }
        }
        self.settle(sub);
    }

    /// A subscriber that is up to date has a snapshot behind it that was finished: what was
    /// kept of it goes, and the count of its restarts starts again.
    fn settle(&self, sub: &mut Subscriber) {
        if sub.live(self.log.head()) {
            sub.listed = None;
            sub.plan = None;
            sub.restarts = 0;
        }
    }

    /// Works out the deltas a subscriber has missed when the log no longer holds them: the
    /// changes from the blocks it was told of (`listed`) to the document as it is now, as a
    /// [`Plan`] for the sequence numbers up to the current one. A block that is listed and
    /// gone was removed; a block after the last listed one that is still there is new
    /// (blocks are added at the end only); of the others only those that were open can
    /// differ. O(listed + new blocks): one lookup per block, and a read of the few that were
    /// open.
    fn plan_catch_up(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &mut Subscriber,
        mut listed: Listed,
    ) {
        self.stats.diffs += 1;
        let mut ops: VecDeque<LogOp> = VecDeque::new();
        if let (Some(reason), false) = (self.lost, listed.lost) {
            ops.push_back(LogOp::VerificationLost(reason));
        }
        // Position of the last listed block that is still there. Blocks it was told were
        // removed are not listed any more.
        let removed = std::mem::take(&mut listed.removed);
        let mut last = None;
        listed.ids.retain(|id| {
            if removed.contains(id) {
                return false;
            }
            match source.position_of(*id) {
                Some(position) => {
                    last = Some(position);
                    true
                }
                None => {
                    ops.push_back(LogOp::Removed(*id));
                    false
                }
            }
        });
        // Every block that was open is announced as it is now, whether or not it changed,
        // and the rows the client may hold of it are dropped (`forced`): the records that
        // would say what happened to it are gone. They are few. The block that holds the
        // cursor now comes last, so that the one that lost it is told first.
        let holder = self.cursor.as_ref().map(|(holder, _)| *holder);
        let (holding, others): (Vec<BlockId>, Vec<BlockId>) =
            listed.open.iter().partition(|id| Some(**id) == holder);
        for id in others.into_iter().chain(holding) {
            if let Some((_, _, revision, _)) = self.space(source, sub.cols, id) {
                ops.push_back(LogOp::Changed { block: id, revision, forced: true });
            }
        }
        for position in last.map_or(0, |last| last + 1)..source.block_count() {
            let Some(id) = source.block_id_at(position) else { break };
            ops.push_back(LogOp::Opened(id));
            listed.ids.push(id);
        }
        if sub.alt_known.is_some() || self.alt(source).is_some() {
            ops.push_back(LogOp::Alt);
        }
        // What the subscriber will have been told when the plan has been sent.
        listed.lost = self.lost.is_some();
        listed.open = self.open.keys().copied().collect();
        sub.listed = Some(listed);
        self.plan_floor = self.plan_floor.max(self.log.head());
        sub.plan = Some(Plan { ops, upto: self.log.head() });
    }

    #[cfg(test)]
    pub(super) fn subscriber(&self, id: SubscriberId) -> Option<&Subscriber> {
        self.subs.get(&id)
    }
}
