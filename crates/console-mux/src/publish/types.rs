//! Public value types of the publisher: limits, identities, output, errors, and reports.

use std::time::Duration;

use console_protocol::{RemoteError, STREAM_FRAME_TARGET_LEN, pb};

/// Bounds of one [`Publisher`](super::Publisher) (spec §5.6, §6.4, §13.1). Every bound holds
/// whatever a client asks for and whatever the session prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublisherLimits {
    /// How many sequence numbers the delta log reaches back (spec §6.5 "Reliability"). A
    /// subscriber that resumes from further back, or falls further behind, gets a snapshot.
    pub delta_log_len: usize,
    /// Most bytes the delta log holds. Its records carry block ids and revisions, never
    /// content; the oldest are pruned first.
    pub delta_log_bytes: usize,
    /// Most subscribers of one document; a further `subscribe` is refused.
    pub max_subscribers: usize,
    /// Most blocks a subscriber's window covers (spec §6.5 "Viewport subscriptions"). A
    /// larger window is clamped: see [`Publisher::set_window`](super::Publisher::set_window).
    pub max_window_blocks: u32,
    /// Most rows one `DocumentDelta` carries, over all its `rows` ops.
    pub max_rows_per_delta: u32,
    /// Target size of one `DocumentDelta` in bytes. Row payloads stop at it; block metadata
    /// of one record can exceed it (see [`max_ops_per_delta`](Self::max_ops_per_delta)).
    pub max_delta_bytes: usize,
    /// Most block changes one sequence number announces. A call that reports more is split
    /// over several sequence numbers.
    pub max_ops_per_delta: usize,
    /// Most rows one `BlockRowsResponse` carries, whatever the request asks for.
    pub max_fetch_rows: u32,
    /// Target size of one `BlockRowsResponse` in bytes (STATUS F-39): rows stop at it, but a
    /// response to a request for at least one existing row carries at least one row.
    pub max_fetch_bytes: usize,
    /// Backlog of a subscriber's transport queue above which the subscriber is *slow*: it is
    /// sent no row payloads and no bulk work until the backlog is reported below it again
    /// (spec §6.4).
    pub max_pending_bytes_per_subscriber: usize,
    /// Most row requests of one subscriber that wait for a condition (the subscriber catching
    /// up, a width change taking effect, a synchronized update ending). A further one is
    /// refused.
    pub max_deferred_fetches: usize,
    /// Most blocks on one snapshot page; the most blocks one `tick` examines for one
    /// subscriber's re-layout; and the most blocks one delta announces as re-laid-out.
    pub snapshot_page_blocks: u32,
    /// Target size of one snapshot page in bytes; a page holds at least one block.
    pub snapshot_page_bytes: usize,
    /// How long a subscriber's new width must stand before closed blocks are laid out for it
    /// (STATUS F-39: a new width rebuilds a store index in O(lines)).
    pub width_change_debounce: Duration,
    /// Shortest time between two sequence numbers that are assigned only to carry
    /// subscribers' own work (rows a slow subscriber was not sent, the results of a
    /// re-layout, the rest of an alt screen). Such a number costs every other subscriber an
    /// empty delta and the delta log a record, so this bounds what one subscriber can cost
    /// the others: `1 / private_work_interval` empty deltas and log records per second,
    /// whatever it does.
    pub private_work_interval: Duration,
    /// Most subscribers that hold a copy of the document's block list at a time: a *held*
    /// snapshot, which a subscription gets when two of its snapshots had to start over
    /// because of what the document did (see "Subscribing" in the
    /// [module documentation](super)). It is the one thing the publisher holds whose size
    /// grows with the document, within [`max_held_bytes`](Self::max_held_bytes). With 0
    /// no snapshot is ever held, and a subscriber that cannot keep up with a document that
    /// keeps changing may never finish one.
    pub max_held_snapshots: usize,
    /// Most bytes all held snapshots together may hold: the metadata they have read ahead
    /// of their pages (inline and heap bytes of each `BlockInfo`) and 16 bytes per block for
    /// the ids of what their subscribers were told. A held snapshot starts only while the
    /// copies hold less, and reads ahead only while they do; the rest of it is read from
    /// the document page by page, as any snapshot is. What may pass it (one block, spare
    /// capacity, the ids of blocks paged from the live document) is stated exactly in the
    /// module documentation ("Subscribing").
    pub max_held_bytes: usize,
    /// How long a subscriber may hold such a copy without taking a page or a delta before a
    /// subscriber that waits for a place may have it. A connection that has stopped draining
    /// then waits in turn, and gets a new snapshot when it drains again.
    pub held_snapshot_patience: Duration,
}

impl Default for PublisherLimits {
    fn default() -> Self {
        Self {
            delta_log_len: 4096,
            delta_log_bytes: 1024 * 1024,
            max_subscribers: 64,
            max_window_blocks: 1024,
            max_rows_per_delta: 512,
            max_delta_bytes: STREAM_FRAME_TARGET_LEN,
            max_ops_per_delta: 256,
            max_fetch_rows: 1024,
            max_fetch_bytes: STREAM_FRAME_TARGET_LEN,
            max_pending_bytes_per_subscriber: 1024 * 1024,
            max_deferred_fetches: 16,
            snapshot_page_blocks: 512,
            snapshot_page_bytes: STREAM_FRAME_TARGET_LEN,
            width_change_debounce: Duration::from_millis(100),
            private_work_interval: Duration::from_millis(20),
            max_held_snapshots: 4,
            max_held_bytes: 32 * 1024 * 1024,
            held_snapshot_patience: Duration::from_secs(5),
        }
    }
}

/// One subscription to a document: the daemon assigns one id per connection. A second
/// `subscribe` with the same id replaces the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubscriberId(pub u64);

/// A message for one subscriber. The order of the messages a call appends to its `out` is the
/// order they must be written to that subscriber's connection (contract C-1.2, the ordering
/// rule on `BlockRowsResponse`).
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    /// A frame that answers a request: `ServerFrame.request_id` is `request_id`. A snapshot
    /// is several replies to the subscribe request, and the publisher may start a new
    /// snapshot under that request id for as long as the subscription lasts.
    Reply {
        /// The subscriber the reply is for.
        subscriber: SubscriberId,
        /// The request it answers.
        request_id: u64,
        /// The response.
        body: pb::server_frame::Body,
    },
    /// A stream frame (`request_id` 0): a `DocumentDelta`.
    Stream {
        /// The subscriber the frame is for.
        subscriber: SubscriberId,
        /// The frame.
        body: pb::server_frame::Body,
    },
}

impl Outbound {
    /// The subscriber the message is for.
    #[must_use]
    pub fn subscriber(&self) -> SubscriberId {
        match self {
            Outbound::Reply { subscriber, .. } | Outbound::Stream { subscriber, .. } => *subscriber,
        }
    }

    /// The message body.
    #[must_use]
    pub fn body(&self) -> &pb::server_frame::Body {
        match self {
            Outbound::Reply { body, .. } | Outbound::Stream { body, .. } => body,
        }
    }
}

/// Why a request was refused (spec §13.2 "protocol validation with typed errors"). Nothing
/// was changed and nothing was sent; the caller answers with
/// [`PublishError::reply`]. No variant carries terminal content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PublishError {
    /// The subscriber has no subscription to this document.
    #[error("not subscribed to this document")]
    NotSubscribed,
    /// `document_id` is not an id, or names another document.
    #[error("`document_id` does not name this document")]
    WrongDocument,
    /// A block id field is neither empty (where that is allowed) nor an id.
    #[error("field `{field}` is not a block id")]
    InvalidBlockId {
        /// The field.
        field: &'static str,
    },
    /// `cols` is 0: a subscriber has to state its width.
    #[error("`cols` is 0")]
    InvalidCols,
    /// A row request names a width that is neither the subscription's width nor the one it
    /// is changing to.
    #[error("`cols` is not the width of the subscription")]
    WidthMismatch,
    /// The document already has [`PublisherLimits::max_subscribers`] subscribers.
    #[error("the document already has {limit} subscribers")]
    TooManySubscribers {
        /// The limit.
        limit: usize,
    },
    /// The subscriber already has [`PublisherLimits::max_deferred_fetches`] row requests
    /// waiting.
    #[error("{limit} row requests are already waiting")]
    TooManyFetches {
        /// The limit.
        limit: usize,
    },
    /// The block is not in the document: it never was, or it was removed.
    #[error("the block is not in the document")]
    UnknownBlock,
    /// The request waited for a condition and the subscription was replaced meanwhile.
    #[error("the subscription was replaced")]
    Superseded,
}

impl PublishError {
    /// The wire error for this refusal (spec §6.5 "Errors").
    #[must_use]
    pub fn to_remote(self) -> RemoteError {
        let code = match self {
            PublishError::NotSubscribed
            | PublishError::WrongDocument
            | PublishError::InvalidBlockId { .. }
            | PublishError::InvalidCols => pb::ErrorCode::InvalidRequest,
            PublishError::WidthMismatch | PublishError::Superseded => pb::ErrorCode::StaleRevision,
            PublishError::TooManySubscribers { .. } | PublishError::TooManyFetches { .. } => {
                pb::ErrorCode::QuotaExceeded
            }
            PublishError::UnknownBlock => pb::ErrorCode::NotFound,
        };
        RemoteError::new(code, self.to_string())
    }

    /// The error frame that answers `request_id`.
    #[must_use]
    pub fn reply(self, subscriber: SubscriberId, request_id: u64) -> Outbound {
        Outbound::Reply {
            subscriber,
            request_id,
            body: pb::server_frame::Body::Error(self.to_remote().into()),
        }
    }
}

/// Memory a [`Publisher`](super::Publisher) holds (spec §13.1: nothing here grows without
/// bound). See "Bounds" in the [module documentation](super).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublisherMemory {
    /// Records of the blocks that are open.
    pub open_bytes: usize,
    /// Sequence numbers the delta log holds; at most [`PublisherLimits::delta_log_len`].
    pub log_entries: usize,
    /// Bytes of the delta log; at most [`PublisherLimits::delta_log_bytes`] plus one record.
    pub log_bytes: usize,
    /// Number of subscribers.
    pub subscribers: usize,
    /// Bytes held for all subscribers together.
    pub subscriber_bytes: usize,
    /// Bytes held for the subscriber that holds the most.
    pub largest_subscriber_bytes: usize,
}

/// Counters of what a [`Publisher`](super::Publisher) did since it was created. Tests use
/// them to check costs without measuring time; none of them holds content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublisherStats {
    /// Sequence numbers assigned.
    pub seqs: u64,
    /// Sequence numbers assigned only to carry one subscriber's own work (dirty rows after a
    /// slow period, a re-layout); the other subscribers got an empty delta.
    pub idle_seqs: u64,
    /// `DocumentDelta` frames produced.
    pub deltas: u64,
    /// Ops in those frames.
    pub ops: u64,
    /// Rows in those frames and in row responses.
    pub rows: u64,
    /// Row patches withheld from a slow subscriber (spec §6.4).
    pub coalesced: u64,
    /// Snapshots started: on subscribe, and again whenever one could not be continued.
    pub snapshots: u64,
    /// Snapshots started because a subscriber's stream could not be continued: it fell
    /// behind the delta log, a block it had not been sent yet was removed while it was
    /// paging, or the document had to be read again (a resync).
    pub snapshot_restarts: u64,
    /// Held snapshots started: snapshots that read the document's block list ahead of
    /// their pages.
    pub held_snapshots: u64,
    /// Blocks held snapshots read ahead of their pages.
    pub blocks_copied: u64,
    /// Times a subscriber that held a copy of the block list and took nothing lost its
    /// place to one that waited.
    pub places_taken: u64,
    /// Times the deltas a subscriber had missed were worked out from the document, after a
    /// held snapshot, because the delta log no longer held them.
    pub diffs: u64,
    /// Steps [`Publisher::on_blocks_removed`](super::Publisher::on_blocks_removed) took: one
    /// per id it was given, one per dirty mark it looked at, and one per `block_removed` op
    /// it put into a delta. Linear in the ids given, for a fixed set of subscribers.
    pub removal_steps: u64,
    /// Snapshot pages produced.
    pub pages: u64,
    /// Replays started.
    pub replays: u64,
    /// Width changes that took effect (each starts one re-layout).
    pub relayouts: u64,
    /// Row requests answered with rows or an empty response.
    pub fetches: u64,
    /// Row requests that had to wait.
    pub deferred_fetches: u64,
    /// Times the block index was rebuilt because the document did not match it: the caller
    /// removed blocks without [`Publisher::on_blocks_removed`](super::Publisher::on_blocks_removed).
    pub resyncs: u64,
    /// Reads of block metadata, rows, row counts, the cursor, and the alt screen from the
    /// [`DocumentSource`](super::DocumentSource). (Its O(1) lookups are not counted.)
    pub source_calls: u64,
}
