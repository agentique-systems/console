//! What the publisher holds for one subscriber. Every part is bounded by
//! [`PublisherLimits`](super::PublisherLimits) and by the number of blocks that are open; none
//! grows with the document or with the session's output.

use std::collections::{HashMap, VecDeque};
use std::mem::size_of;

use console_domain::{BlockId, Timestamp};
use console_protocol::pb;

use super::types::PublisherLimits;

/// The part of the document a subscriber wants content for (spec §6.5 "Viewport
/// subscriptions").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Window {
    /// The newest `n` blocks.
    Tail(u32),
    /// The blocks from `first` to `last` in document order, both included, after clamping.
    /// When either is no longer in the document the range selects nothing.
    /// `blocks` is how many blocks it covered when it was set; removals only make it fewer.
    Range { first: BlockId, last: BlockId, blocks: u32 },
    /// No block.
    Empty,
}

/// A width the subscriber asked for that has not stood for the debounce interval yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingWidth {
    /// As the client stated it.
    pub requested: u32,
    /// After clamping.
    pub cols: u16,
    /// When it takes effect.
    pub due: Timestamp,
}

/// A snapshot that is being sent page by page.
#[derive(Debug)]
pub(super) struct Paging {
    /// The sequence number the snapshot describes.
    pub resume_seq: u64,
    /// Number of blocks of the snapshot: the document's length at `resume_seq`.
    pub total: usize,
    /// Position of the next block to send.
    pub next: usize,
    /// Number of the next page.
    pub page: u32,
    /// The blocks that were open at `resume_seq`, as they were then. Closed blocks do not
    /// change, so they are read when their page is built.
    pub captured: HashMap<BlockId, pb::BlockInfo>,
    /// Bytes of `captured`.
    pub captured_bytes: usize,
}

/// Where a subscriber stands.
#[derive(Debug)]
pub(super) enum Phase {
    /// It is being sent a snapshot; deltas wait in the log.
    Paging(Paging),
    /// It reads the delta log from `sent_seq`.
    Following,
}

/// Closed blocks are being laid out again for the subscriber's width, from the newest block
/// to the oldest: the newest are the ones on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Sweep {
    /// The block examined last; `None` before the first. Positions shift when blocks are
    /// removed, an id does not; if this block is removed the sweep starts over.
    pub last: Option<BlockId>,
    /// The width the subscriber's row counts are for, when it is known: blocks whose row
    /// count is the same at both widths need no message.
    pub old_cols: Option<u16>,
}

/// A row request that waits for a condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeferredFetch {
    pub request_id: u64,
    pub block: BlockId,
    pub first_row: u64,
    pub max_rows: u32,
    /// As the client stated it.
    pub cols: u32,
}

/// The blocks in a subscriber's window whose rows it was not sent, each with the lowest such
/// row. A plain list: its memory is the number of marks it was sized for, whatever came and
/// went (a hash table's capacity depends on its history).
#[derive(Debug, Default)]
pub(super) struct DirtyMarks {
    marks: Vec<(BlockId, u64)>,
}

impl DirtyMarks {
    pub(super) fn len(&self) -> usize {
        self.marks.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (BlockId, u64)> + '_ {
        self.marks.iter().copied()
    }

    /// Notes that rows of `block` from `first` on were not sent. The list holds at most
    /// `most` marks: when it is full the mark is dropped, and the client fetches instead.
    pub(super) fn mark(&mut self, block: BlockId, first: u64, most: usize) {
        if let Some((_, lowest)) = self.marks.iter_mut().find(|(marked, _)| *marked == block) {
            *lowest = (*lowest).min(first);
        } else if self.marks.len() < most {
            if self.marks.len() == self.marks.capacity() {
                // Exactly the room for `most` marks, once.
                self.marks.reserve_exact(most - self.marks.len());
            }
            self.marks.push((block, first));
        }
    }

    pub(super) fn remove(&mut self, block: BlockId) {
        self.marks.retain(|(marked, _)| *marked != block);
    }

    /// Keeps the marks `keep` accepts, and no more room than `most` marks need.
    pub(super) fn prune(&mut self, most: usize, mut keep: impl FnMut(BlockId) -> bool) {
        self.marks.retain(|(block, _)| keep(*block));
        self.marks.shrink_to(most);
    }

    /// Every row of every marked block has to be sent again.
    pub(super) fn reset_rows(&mut self) {
        for (_, lowest) in &mut self.marks {
            *lowest = 0;
        }
    }

    pub(super) fn clear(&mut self) {
        self.marks = Vec::new();
    }

    /// Bytes held: [`DIRTY_MARK_BYTES`] per mark the list has room for.
    pub(super) fn bytes(&self) -> usize {
        self.marks.capacity() * DIRTY_MARK_BYTES
    }
}

/// Bytes of one dirty mark.
pub(super) const DIRTY_MARK_BYTES: usize = size_of::<(BlockId, u64)>();

#[derive(Debug)]
pub(super) struct Subscriber {
    /// Id of its subscribe request: snapshot pages are replies to it.
    pub request_id: u64,
    /// Its width as the client stated it; row requests name this value.
    pub requested_cols: u32,
    /// Its width in effect: closed blocks are laid out for it.
    pub cols: u16,
    pub pending_width: Option<PendingWidth>,
    pub window: Window,
    pub phase: Phase,
    /// The last sequence number sent to it (or the one its state is of).
    pub sent_seq: u64,
    /// The transport's queue as last reported.
    pub reported_backlog: usize,
    /// Bytes handed out since that report.
    pub unreported: usize,
    pub dirty: DirtyMarks,
    /// The size of the alt screen it was told about; `None` when it was told there is none.
    pub alt_known: Option<(u16, u16)>,
    /// The next alt-screen row to send, and how many are still to send.
    pub alt_next: u32,
    pub alt_remaining: u32,
    /// The alt screen has to be sent in full, whatever the subscriber was told before: it
    /// resumed from a sequence number, and the rows of the alt screen it holds may be those
    /// of an earlier one (a screen larger than a delta is sent over several).
    pub alt_resend: bool,
    pub sweep: Option<Sweep>,
    /// Re-layout results not sent yet: at most one delta's worth.
    pub sweep_ready: Vec<pb::BlockInfo>,
    pub sweep_ready_bytes: usize,
    pub deferred: VecDeque<DeferredFetch>,
}

impl Subscriber {
    pub(super) fn new(request_id: u64, requested_cols: u32, cols: u16, window: Window) -> Self {
        Self {
            request_id,
            requested_cols,
            cols,
            pending_width: None,
            window,
            phase: Phase::Following,
            sent_seq: 0,
            reported_backlog: 0,
            unreported: 0,
            dirty: DirtyMarks::default(),
            alt_known: None,
            alt_next: 0,
            alt_remaining: 0,
            alt_resend: false,
            sweep: None,
            sweep_ready: Vec::new(),
            sweep_ready_bytes: 0,
            deferred: VecDeque::new(),
        }
    }

    /// The publisher's estimate of the transport's queue for this subscriber.
    pub(super) fn backlog(&self) -> usize {
        self.reported_backlog.saturating_add(self.unreported)
    }

    /// The subscriber cannot keep up (spec §6.4): no row payloads, no bulk work.
    pub(super) fn slow(&self, limit: usize) -> bool {
        self.backlog() > limit
    }

    pub(super) fn following(&self) -> bool {
        matches!(self.phase, Phase::Following)
    }

    /// It has been sent every sequence number up to `head`.
    pub(super) fn live(&self, head: u64) -> bool {
        self.following() && self.sent_seq == head
    }

    /// The re-layout results that wait fill a delta: no more blocks are examined until they
    /// are sent.
    pub(super) fn page_full(&self, limits: &PublisherLimits) -> bool {
        self.sweep_ready.len() >= limits.snapshot_page_blocks.max(1) as usize
            || self.sweep_ready_bytes >= limits.max_delta_bytes
    }

    /// It has work of its own that a delta can carry now. Rows wait while a synchronized
    /// update is open (`in_sync`). Re-layout results count when they fill a delta or are the
    /// last ones, so that a re-layout takes as few sequence numbers as it can.
    pub(super) fn wants_private(&self, in_sync: bool, limits: &PublisherLimits) -> bool {
        let page = !self.sweep_ready.is_empty() && (self.sweep.is_none() || self.page_full(limits));
        page || (!in_sync && (!self.dirty.is_empty() || self.alt_remaining > 0 || self.alt_resend))
    }

    /// The most dirty marks kept for this subscriber's window: twice its blocks and eight
    /// more (marks of blocks that left the window are dropped when the list is full), and
    /// never more than `max_window_blocks`.
    pub(super) fn dirty_capacity(&self, max_window_blocks: usize) -> usize {
        let blocks = match self.window {
            Window::Tail(blocks) | Window::Range { blocks, .. } => blocks as usize,
            Window::Empty => 0,
        };
        (2 * blocks + 8).min(max_window_blocks)
    }

    /// Bytes held for this subscriber.
    pub(super) fn bytes(&self) -> usize {
        let paging = match &self.phase {
            Phase::Paging(paging) => {
                paging.captured_bytes
                    + paging.captured.capacity()
                        * (size_of::<BlockId>() + size_of::<pb::BlockInfo>())
            }
            Phase::Following => 0,
        };
        size_of::<Self>()
            + paging
            + self.dirty.bytes()
            + self.sweep_ready.capacity() * size_of::<pb::BlockInfo>()
            + self.sweep_ready_bytes
            + self.deferred.capacity() * size_of::<DeferredFetch>()
    }
}
