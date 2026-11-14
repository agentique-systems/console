//! What the publisher holds for one subscriber. Every part is bounded by
//! [`PublisherLimits`](super::PublisherLimits) and by the number of blocks that are open; none
//! grows with the document or with the session's output.

use std::collections::{HashMap, VecDeque};
use std::mem::size_of;

use console_domain::{BlockId, Timestamp};
use console_protocol::pb;

/// The part of the document a subscriber wants content for (spec §6.5 "Viewport
/// subscriptions"), in terms of the publisher's block order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Window {
    /// The newest `n` blocks.
    Tail(u32),
    /// The blocks whose order numbers lie in `first..=last`. The ids are those the range was
    /// made from, for the rare case that the order numbers have to be assigned anew.
    Range { first: u64, last: u64, first_id: BlockId, last_id: BlockId },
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

/// Closed blocks are being laid out again for the subscriber's width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Sweep {
    /// Order number of the next block to examine.
    pub next: u64,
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
    /// Blocks in its window whose rows it was not sent, with the lowest such row.
    pub dirty: HashMap<BlockId, u64>,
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
    /// Re-layout results not sent yet: at most one page.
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
            dirty: HashMap::new(),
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

    /// It has work of its own that a delta can carry now. Rows wait while a synchronized
    /// update is open (`in_sync`).
    pub(super) fn wants_private(&self, in_sync: bool) -> bool {
        !self.sweep_ready.is_empty()
            || (!in_sync && (!self.dirty.is_empty() || self.alt_remaining > 0 || self.alt_resend))
    }

    /// Notes that rows of `block` from `first` on were not sent. `cap` bounds the table: when
    /// it is full the mark is dropped, and the client fetches the rows instead.
    pub(super) fn mark_dirty(&mut self, block: BlockId, first: u64, cap: usize) {
        if let Some(lowest) = self.dirty.get_mut(&block) {
            *lowest = (*lowest).min(first);
        } else if self.dirty.len() < cap {
            self.dirty.insert(block, first);
        }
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
            + self.dirty.capacity() * (size_of::<BlockId>() + size_of::<u64>() + 8)
            + self.sweep_ready.capacity() * size_of::<pb::BlockInfo>()
            + self.sweep_ready_bytes
            + self.deferred.capacity() * size_of::<DeferredFetch>()
    }
}
