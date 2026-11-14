//! Document publishing to subscribers (spec §5.6, §6.3, §6.4, §6.5; protocol contracts C-1.2
//! and C-1.3 in `session.proto`). Work package M1-18.
//!
//! A [`Publisher`] turns what one session's engine knows (its block document, rows per
//! block, change hints, the alt screen, the cursor) into what each subscribed client is
//! told. It is sans-I/O and single-threaded: the session worker calls it with a
//! [`DocumentSource`] (the engine, through [`EngineSource`]) and moves the [`Outbound`]
//! messages it appends to the clients' connections. Nothing here logs content.
//!
//! # How the session worker drives it
//!
//! * After **every** `feed`, `resize`, `tick`, and `session_ended` of the engine:
//!   [`Publisher::on_engine_events`] with that call's events, before anything else.
//! * After `SessionEngine::evict`: [`Publisher::on_blocks_removed`] with the removed ids.
//! * For a client's `DocumentSubscribe`, `DocumentSetWindow`, `BlockRows`, and
//!   `DocumentUnsubscribe` requests (and when its connection ends):
//!   [`Publisher::subscribe`], [`set_window`](Publisher::set_window),
//!   [`fetch_rows`](Publisher::fetch_rows), [`unsubscribe`](Publisher::unsubscribe). An
//!   `Err` is answered with [`PublishError::reply`]; `DocumentUnsubscribeResponse` is the
//!   caller's to send.
//! * Every [`Outbound`] goes to its subscriber's connection **in the order of `out`**: a
//!   [`Outbound::Reply`] as a frame with that request id, a [`Outbound::Stream`] with request
//!   id 0. Snapshot pages are replies to the subscribe request, and the publisher may start a
//!   new snapshot under that id at any time (see "Snapshots"): the id stays routable for as
//!   long as the subscription lasts.
//! * After queueing the messages of a call, and whenever a connection's queue has drained:
//!   [`Publisher::set_backlog`] with the queue's size in bytes. Without these reports the
//!   publisher counts everything it handed out as still queued and treats the subscriber as
//!   slow. A connection whose queue passes a hard limit of the transport's own is closed by
//!   the transport: a slow subscriber still gets one small delta per sequence number.
//! * Sleep until [`Publisher::next_deadline`] (read it again after every call, `set_backlog`
//!   included), then [`Publisher::tick`]. No call blocks, and no call's work grows with the
//!   number of blocks in the document.
//!
//! # Sequence numbers (spec §6.5 "Streams carry per-document sequence numbers")
//!
//! `seq` counts the changes of the **document**, from 1, and every subscriber is sent every
//! number after its `resume_seq`, as contract C-1.2 requires ("no gaps per subscriber").
//! A number means the same document state to every subscriber, on every connection, which is
//! what lets a client that reconnects say where it stopped. Numbering each subscriber's
//! frames separately would make `last_seq` meaningless to the next connection.
//!
//! The price is that a delta can be empty for a subscriber: one call of the engine gets one
//! number (more when it changes more than [`PublisherLimits::max_ops_per_delta`] blocks),
//! and work that concerns one subscriber only (the rows it was not sent while it was slow, a
//! re-layout for its new width) rides on the next number, or on one assigned for it by
//! [`Publisher::tick`]; the other subscribers then get a delta without ops, about 26 bytes.
//!
//! # Revisions
//!
//! `BlockInfo.revision` is what clients key their rows by. The engine's own block revision
//! does not change when a resize lays an open block out anew, and it changes during a
//! synchronized update before the rows are reported. The publisher therefore announces:
//!
//! * for a **closed** block, the engine's revision shifted left by 20 bits: a function of
//!   the block alone, so nothing is stored per closed block;
//! * for an **open** block, a number between that of its current engine revision and the
//!   next, raised with every change that is announced.
//!
//! Revisions never go back, and "every revision change of a block reaches every subscriber"
//! (C-1.2) holds because a revision exists only once it has been announced.
//!
//! # What a subscriber is sent
//!
//! * **Blocks** (`block_opened`, `block_changed`, `block_removed`) for the whole document.
//!   `row_count` is in the subscriber's **row space**: its own width for a closed block
//!   (spec §5.5 item 6), the PTY's for an open one (spec §6.3). When a block closes and the
//!   subscriber's width is not the PTY's, its rows are laid out anew.
//! * **Rows** for the blocks inside its window, from the engine's change hints (ADR-022
//!   "Change hints"). A `rows` op patches from the first changed row to the end of the
//!   block. When that is more than a delta may carry
//!   ([`PublisherLimits::max_rows_per_delta`], [`PublisherLimits::max_delta_bytes`]), the
//!   **last** rows that fit are sent with `base_revision == revision`: a patch that stands
//!   alone, so the client drops the rows it held (they are of another revision) and fetches
//!   the others when it shows them. Rows are never split over several deltas.
//! * **Rows of closed blocks only when no line wraps.** An open block's rows are at the PTY
//!   width whatever the client's width is, so they can always be sent. A closed block is
//!   laid out for the subscriber's width, and the client may be at another width than the
//!   publisher knows (it has resized; its request is on its way or inside the debounce
//!   interval). `RowsDelta` does not say which width its rows are for, so the client would
//!   keep rows of the old layout, and nothing corrects them when the row count happens to be
//!   the same at both widths. Rows of a closed block are therefore sent unasked, or left
//!   with the client when the block closes, only if the block has as many rows as lines:
//!   then another width gives the same rows or a different row count, which the client is
//!   told. A closed block with wrapped lines gets `block_changed`, and the client fetches its
//!   rows, with its width in the request.
//! * **`block_changed`** instead, for blocks outside its window: the client drops the rows
//!   of the older revision and fetches again when it needs them.
//! * **The cursor** on exactly one block: every `BlockInfo` and `RowsDelta` of the block that
//!   holds it carries it, and a block that loses it gets an op without it. The cursor is
//!   read after every engine call, since it can move without an event.
//! * **The alt screen** (spec §5.7): in full when it starts or changes, `active = false` when
//!   it ends, at PTY size. A screen larger than a delta may carry is sent in parts, in turn.
//! * **`scroll_block_to_top`** as the engine reports it.
//! * **`verification_lost`** (C-1.3): one op for the whole document, once, when the engine
//!   reports that verification was lost for a reason that withdraws the labels given so far
//!   (a conflicting or an invalid hello). The engine has then relabelled its document
//!   without a new revision for any block; no `block_changed` is sent for it. From that
//!   delta on nothing is published as verified: labels are read from the document when a
//!   message is built, block metadata that was waiting to be sent is relabelled, and the
//!   publisher overrides a `Verified` label should a source still report one. For the
//!   reason `Revoked` no label changed and no op is sent.
//! * During a **synchronized update** (spec §5.5 item 7) the engine holds back its hints,
//!   and the publisher holds back what would show the half-done change: the announced row
//!   count and cursor of open blocks stand, and row requests for open blocks wait.
//!
//! # Subscribing
//!
//! See [`Publisher::subscribe`]. A **replay** is rendered from the delta log, whose records
//! say what changed, never how: each replayed delta carries the changed blocks as they are
//! *now* (only the record that announced a block's current revision carries it), and rows
//! follow for the blocks in the window. A replay conveys the alt screen too: its records say
//! when it started or ended, and since they do not say which of its rows the client was sent
//! before, the screen is sent again in full while it is shown. After a replay every closed
//! block with rows gets a `block_changed` with its row count at the subscriber's width (a
//! bounded number per `tick`): the request does not say which width the client's row counts
//! are for. A **snapshot** describes the document at one
//! sequence number although it is sent in pages over several calls: the few blocks that are
//! open are copied when it starts, closed blocks cannot change, and the deltas assigned
//! meanwhile are sent after the last page. The alt screen on the last page is the one of that
//! moment; it is replaced whole, and later deltas send it again.
//!
//! **Snapshots are also the way out** when a subscriber's stream cannot be continued: it
//! fell behind the delta log, a block was removed or its width changed while it was paging,
//! or the document did not match the publisher's index. The publisher then sends a new
//! snapshot, from page 0, as further replies to the subscribe request.
//!
//! # Slow subscribers (spec §6.4)
//!
//! A subscriber whose backlog is over [`PublisherLimits::max_pending_bytes_per_subscriber`]
//! still gets every sequence number, with block metadata and without row payloads: its
//! blocks in the window are marked dirty from the lowest row it was not sent. Snapshot
//! pages, replay, and re-layout wait. When the backlog is reported below the limit, the next
//! delta carries the latest rows of each dirty block, one `rows` op per block. No message
//! is ever queued inside the publisher, so one subscriber cannot delay another.
//!
//! # Bounds (spec §13.1)
//!
//! * **Per subscriber** ([`PublisherMemory::largest_subscriber_bytes`]): a fixed part; one
//!   dirty mark per block in the window (at most
//!   [`PublisherLimits::max_window_blocks`]); at most
//!   [`PublisherLimits::max_deferred_fetches`] waiting row requests; one page of re-layout
//!   results ([`PublisherLimits::snapshot_page_blocks`] entries,
//!   [`PublisherLimits::snapshot_page_bytes`] plus one entry); and, during a snapshot, the
//!   metadata of the blocks that are open (the engine's nesting bound, a few dozen).
//! * **The delta log**: [`PublisherLimits::delta_log_len`] records and
//!   [`PublisherLimits::delta_log_bytes`] (32 bytes per changed block; one record may exceed
//!   the byte bound alone).
//! * **Per call**: the rows and block metadata read during one call are kept until the next
//!   call starts: at most [`PublisherLimits::max_rows_per_delta`] rows per changed block and
//!   width, one page of blocks, and the alt screen.
//! * **Per document**: the block order, one entry of about 32 bytes per block, shared by
//!   all subscribers ([`PublisherMemory::index_bytes`]). It is there because the document
//!   does not say where a block is; see the work package report.
//! * **Every message**: a row holds at most [`wire::MAX_ROW_BYTES`]; a row response at most
//!   [`PublisherLimits::max_fetch_rows`] rows; a page at most
//!   [`PublisherLimits::snapshot_page_blocks`] blocks.

mod log;
mod publisher;
mod render;
mod source;
mod sub;
mod types;
pub mod wire;

pub use publisher::Publisher;
pub use source::{AltScreenFacts, BlockFacts, DocumentSource, EngineSource};
pub use types::{
    Outbound, PublishError, PublisherLimits, PublisherMemory, PublisherStats, SubscriberId,
};

#[cfg(test)]
mod tests;
