//! Document publishing to subscribers (spec §5.6, §6.3, §6.4, §6.5; protocol contracts
//! C-1.2, C-1.3, and C-1.4 in `session.proto`). Work package M1-18.
//!
//! A [`Publisher`] turns what one session's engine knows (its block document, rows per
//! block, change hints, the alt screen, the cursor) into what each subscribed client is
//! told. It is sans-I/O and single-threaded: the session worker calls it with a
//! [`DocumentSource`] and moves the [`Outbound`] messages it appends to the clients'
//! connections. Nothing here logs content.
//!
//! # How the session worker drives it
//!
//! * The source is the engine: [`AccessSource`] over the `&mut dyn EngineAccess` that
//!   `SessionSink::on_engine` and `SessionHandle::with_engine` hand out, or [`EngineSource`]
//!   over a `SessionEngine` itself.
//! * After a `feed`, `resize`, `tick`, or `session_ended` of the engine:
//!   [`Publisher::on_engine_events`] with that call's events, before any other call to the
//!   publisher. A call that produced no event may be left out (the session runtime does):
//!   it has changed nothing the publisher reads (an assumption about the engine: see
//!   "What the publisher assumes of the engine").
//! * After `SessionEngine::evict`: [`Publisher::on_blocks_removed`] with the removed ids.
//! * For a client's `DocumentSubscribe`, `DocumentSetWindow`, `BlockRows`, and
//!   `DocumentUnsubscribe` requests (and when its connection ends):
//!   [`Publisher::subscribe`], [`set_window`](Publisher::set_window),
//!   [`fetch_rows`](Publisher::fetch_rows), [`unsubscribe`](Publisher::unsubscribe). An
//!   `Err` is answered with [`PublishError::reply`]; `DocumentUnsubscribeResponse` is the
//!   caller's to send. Every row request gets exactly one answer: at once, by a later call
//!   when it had to wait, or as an error frame when its subscription ends first.
//! * Every [`Outbound`] goes to its subscriber's connection **in the order of `out`**: a
//!   [`Outbound::Reply`] as a frame with that request id, a [`Outbound::Stream`] with request
//!   id 0. Snapshot pages are replies to the subscribe request, and a snapshot may start
//!   over under that id (see "Subscribing"): the id stays routable for as long as the
//!   subscription lasts.
//! * After queueing the messages of a call, and whenever a connection's queue has drained:
//!   [`Publisher::set_backlog`] with the queue's size in bytes. Without these reports the
//!   publisher counts everything it handed out as still queued and treats the subscriber as
//!   slow. A connection whose queue passes a hard limit of the transport's own is closed by
//!   the transport: a slow subscriber still gets one small delta per sequence number.
//! * Sleep until [`Publisher::next_deadline`] (read it again after every call, `set_backlog`
//!   included), then [`Publisher::tick`]. No call blocks, and no call's work grows with the
//!   number of blocks in the document.
//!
//! # What the publisher assumes of the engine
//!
//! **An engine call that reports no event has changed nothing the publisher reads**: the
//! block list, every block's metadata and row count, the rows of open blocks, the cursor
//! (no event names it; a move or a change of its visibility comes with a row hint for the
//! block that holds it), and the alt screen. The exception is a synchronized update, whose
//! changes the engine reports with the hints at its end, and which the publisher holds back
//! anyway. The session runtime relies on this when it skips the publisher after an event-less
//! call. It holds by the engine's implementation (`console-blocks`, `engine/inner.rs`), not
//! by its documented contract; the real-engine test rig checks it on every engine call of
//! the oracle sessions (a full read of the document before and after each call without an
//! event; about 1,900 such calls per run of the coverage test), and the M1-18 report asks
//! for the sentence in the engine's contract.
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
//! re-layout for its new width, the rest of a large alt screen) rides on the next number, or
//! on one assigned for it by [`Publisher::tick`]; the other subscribers then get a delta
//! without ops, about 26 bytes, and the delta log an empty record.
//!
//! **What one subscriber can cost the others is bounded.** Numbers of that second kind are
//! assigned at most once per [`PublisherLimits::private_work_interval`] (20 ms: 50 a
//! second), for all subscribers together and whatever any of them does: change its width
//! with every request, subscribe again and again, stay slow. A re-layout announces up to a
//! full delta of blocks per number ([`PublisherLimits::snapshot_page_blocks`] blocks or
//! [`PublisherLimits::max_delta_bytes`]) and waits until it has that many or is over, so it
//! takes as few numbers as its size allows; snapshot pages and replays take none.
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
//! Revisions never go back, are the same for every subscriber, and "every revision change of
//! a block reaches every subscriber" (C-1.2) holds because a revision exists only once it has
//! been announced.
//!
//! # What a subscriber is sent
//!
//! * **Blocks** (`block_opened`, `block_changed`, `block_removed`) for the whole document.
//!   `row_count` is in the subscriber's **row space**: its own width for a closed block
//!   (spec §5.5 item 6), the PTY's for an open one (spec §6.3). When a block closes and the
//!   subscriber's width is not the PTY's, its rows are laid out anew.
//! * **Rows** for the blocks inside its window, from the engine's change hints (ADR-022
//!   "Change hints"). A `rows` op patches from the first changed row to the end of the
//!   block, on the revision the client holds, whenever those rows fit what the delta may
//!   still carry ([`PublisherLimits::max_rows_per_delta`] rows, 512 by default, and
//!   [`PublisherLimits::max_delta_bytes`]): at the default limits a command that ends with
//!   a screenful of new rows is one such patch, and the client keeps the block. When they
//!   do not fit, two ops: a patch without rows on the held revision that cuts the block at
//!   the first changed row (the client keeps the rows above it), then the **last** rows
//!   that fit as a patch on the new revision; the client fetches the rows between when it
//!   shows them. A client that holds no rows of the block's current layout is sent the
//!   last rows as a patch that stands alone (`base_revision == revision`, C-1.4). Rows are
//!   never split over several deltas.
//! * **Every `rows` op says which width its rows are laid out for** (`RowsDelta.cols`,
//!   C-1.4): 0 for an open block, whose rows are at the PTY width whatever the client's
//!   width is; the subscriber's width for a closed block. A client can be at another width
//!   than the publisher knows (it has resized; its request is on its way or inside the
//!   debounce interval): it discards rows stamped with another width than its own and
//!   fetches, with its width in the request. So a block that closes arrives with its rows,
//!   wrapped lines included, and is never blank for a frame; and rows of an old layout never
//!   stay with a client, even when the row count is the same at both widths. Rows laid out
//!   for the subscriber's width are never the only op that announces a revision: the
//!   block's `block_changed` is in the same delta, so a client that discards them is still
//!   told.
//! * **`block_changed`** instead, for blocks outside its window: the client drops the rows
//!   of the older revision and fetches again when it needs them.
//! * **The cursor** on exactly one block: every `BlockInfo` and `RowsDelta` of the block that
//!   holds it carries it, and a block that loses it gets an op without it. The cursor is
//!   read with every call, since no event names it.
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
//! before, the screen is sent again in full while it is shown. If the request's
//! `layout_cols` is not its `cols` (C-1.4), the client's row counts of closed blocks are for
//! another width, or it retains none: the blocks are then laid out again as after a width
//! change, and those whose count differs are announced.
//!
//! A **snapshot** describes the document at one sequence number although it is sent in pages
//! over several calls: the few blocks that are open are copied when it starts, closed blocks
//! cannot change, and the deltas assigned meanwhile are sent after the last page. The alt
//! screen on the last page is the one of that moment; it is replaced whole, and later deltas
//! send it again. A block removed after it was sent, and a width that takes effect while the
//! snapshot is paged, do not disturb it: the removal follows as a delta, and the blocks are
//! laid out for the new width after the last page.
//!
//! **A snapshot starts over** under the same request id, from page 0 (C-1.4, in the words of
//! the comment on `DocumentSubscribeResponse`), when it cannot be finished:
//!
//! 1. "the deltas after it left the delta log before its last page was sent or before the
//!    subscriber caught up with them" (a held snapshot works them out from the document
//!    instead, see below);
//! 2. "a block it had not sent yet was removed" (for a held snapshot: one it had not read
//!    yet);
//! 3. "the daemon's resources for holding a snapshot were reclaimed from a subscriber that
//!    took nothing for a while": a held snapshot's subscriber took nothing for
//!    [`PublisherLimits::held_snapshot_patience`] while another one waited for a place, or
//!    it lost its place while it was being sent deltas worked out from the document;
//! 4. "after an internal inconsistency" (a **resync**): every subscriber, live ones
//!    included, gets a new snapshot under the id of its subscribe request when a call finds
//!    that the document does not hold what the publisher was told: its block count differs
//!    from the count the events and [`Publisher::on_blocks_removed`] add up to (blocks were
//!    removed without a report), an event names a block the document does not hold, or a
//!    block is open that no event opened. [`Publisher::on_engine_events`],
//!    [`Publisher::on_blocks_removed`], [`Publisher::subscribe`], [`Publisher::set_window`],
//!    and [`Publisher::tick`] check it. It is the answer to a caller's mistake and never
//!    happens while the session worker keeps its duties ([`PublisherStats::resyncs`] counts
//!    it; the tests require 0).
//!
//! A width that takes effect while a snapshot is paged does not start it over.
//!
//! **Progress guarantee** ("a subscriber that keeps reading sees at most three first pages
//! per request from what the document does"). Reasons 1 and 2 start a subscription's
//! snapshot over at most `LAZY_SNAPSHOTS` (2) times in a row; the next snapshot is
//! **held**: it reads the document ahead of its pages, oldest block first, at most
//! `COPY_PER_CALL` (4,096) blocks per call (the work of one call stays bounded), and keeps
//! the metadata until it is sent and the ids of every block until the subscriber is up to
//! date. Once it has read every block, nothing the document does can make it start over.
//! If the log has lost the deltas after it by then, they are worked out from the document
//! (blocks it was told of and that are gone are removed, blocks after the last one it was
//! told of are new, blocks that were open are announced as they are now) and spread over
//! the sequence numbers up to the current one; no replay starts below that number, since
//! up to it the numbers do not mean the same state to every subscriber. The guarantee
//! holds when the held snapshot reads a block before it is removed: retention removes the
//! oldest blocks, which the copy reads first, so it holds unless more blocks are removed
//! between two calls than the copy has read ahead. **It does not hold** when the held
//! copies' byte budget ([`PublisherLimits::max_held_bytes`], 32 MiB for all subscribers
//! together, measured as the `BlockInfo`s in memory plus 16 bytes per id) is full: the copy
//! then pauses, the rest of the snapshot is read page by page from the document, and a
//! removal of a block it has not read yet starts it over again. At the bounds of command
//! text (64 KiB) and working directory (4 KiB) a block takes about 69 KiB and the budget
//! about 470 blocks; a block without a command about 530 bytes (measured in
//! `tests/progress.rs`), and the budget about 60,000 such blocks. At most
//! [`PublisherLimits::max_held_snapshots`] subscribers hold a copy at a time, and a held
//! snapshot starts only while the budget has room; a further subscriber waits for a place,
//! sent nothing, until a holder is up to date, gone, or out of patience (reason 3). Also
//! not covered: a resync (reason 4).
//!
//! **What the budget covers, exactly.** The read-ahead of all held snapshots stops once
//! their bytes reach [`PublisherLimits::max_held_bytes`], so it passes the budget by at most
//! one block's metadata (69 KiB at the bounds) and the spare capacity of its lists (they
//! grow by doubling: at most as much again as the ids and entries they hold). A held
//! snapshot reads ahead once per call, also when it starts over within that call: at most
//! `COPY_PER_CALL` blocks per call and subscriber. Beyond the budget, each holder keeps,
//! until its subscriber is up to date, the ids of every block it was told of since the
//! snapshot started: 16 bytes per block of the snapshot (also those paged from the live
//! document after the read-ahead paused), 32 per block opened while it catches up (listed,
//! and counted as open), and about 24 per block it was told was removed; each up to twice
//! that with spare capacity. For a snapshot of the client's limit of 262,144 blocks that is
//! at most 8 MiB per holder, and there are at most
//! [`PublisherLimits::max_held_snapshots`] holders.
//!
//! # Windows and widths
//!
//! See [`Publisher::set_window`]. A window is the newest blocks or a range of blocks; whether
//! a block is inside is decided from its position when a delta is built (positions are never
//! kept: they shift when blocks are removed). The response says what is in effect after
//! clamping (C-1.4). A new width takes effect after
//! [`PublisherLimits::width_change_debounce`]; then closed blocks are laid out for it, from
//! the newest to the oldest, and the blocks whose row count changed are announced.
//!
//! # Slow subscribers (spec §6.4)
//!
//! A subscriber whose backlog is over [`PublisherLimits::max_pending_bytes_per_subscriber`]
//! still gets every sequence number, with block metadata and without row payloads: its
//! blocks in the window are marked dirty from the lowest row it was not sent. Snapshot
//! pages, replay, and re-layout wait. When the backlog is reported below the limit, the next
//! delta carries the latest rows of each dirty block, one `rows` op per block, the newest
//! block first. No message is ever queued inside the publisher, so one subscriber cannot
//! delay another.
//!
//! # Bounds (spec §13.1)
//!
//! * **Per subscriber** ([`PublisherMemory::largest_subscriber_bytes`]), exactly: a fixed
//!   part of a few hundred bytes; 24 bytes per dirty mark, with room for
//!   `min(2 × window + 8, max_window_blocks)` marks once the first is made (72 marks, 1,728
//!   bytes, for a client that follows the newest 32 blocks; 24,576 bytes at the limit of
//!   1,024 blocks); at most [`PublisherLimits::max_deferred_fetches`] waiting row requests;
//!   while a re-layout runs, its results for one delta
//!   ([`PublisherLimits::snapshot_page_blocks`] entries, [`PublisherLimits::max_delta_bytes`]
//!   plus one entry); and, during a snapshot, the metadata of the blocks that are open (the
//!   engine's nesting bound, a few dozen). None of it depends on the document or on how
//!   much the session has printed, with one exception: held snapshots (see "Subscribing")
//!   copy block metadata and ids, within [`PublisherLimits::max_held_bytes`] for all
//!   subscribers together and only until each subscriber is up to date; what passes the
//!   budget (one block, spare capacity, and up to 32 bytes per block of ids per holder) is
//!   stated exactly in "Subscribing".
//! * **The delta log**: [`PublisherLimits::delta_log_len`] records and
//!   [`PublisherLimits::delta_log_bytes`] (32 bytes per changed block; one record may exceed
//!   the byte bound alone).
//! * **Per call**: the rows and block metadata read during one call are kept until the next
//!   call starts: at most [`PublisherLimits::max_rows_per_delta`] rows per changed block and
//!   width, one page of blocks, and the alt screen.
//! * **Per document**: nothing. The publisher holds a record per block that is open and a
//!   count of the blocks; positions come from the document.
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
pub use source::{
    AccessSource, AltScreenFacts, BlockFacts, DocumentSource, EngineSource, SourceCursor,
};
pub use types::{
    Outbound, PublishError, PublisherLimits, PublisherMemory, PublisherStats, SubscriberId,
};

#[cfg(test)]
mod tests;
