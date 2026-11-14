//! The client-side document model (spec §5.6, §6.5, §7.2): the GUI's view of one content
//! document, as pure logic.
//!
//! A [`DocumentView`] is the "subscription coordinator → presentation models" stage of the
//! rendering pipeline (spec §7.2). It applies the daemon's subscribe responses and delta
//! stream (`session.proto`, contract C-1.2), keeps the metadata of every block and a bounded
//! cache of rows near the viewport, drives the [`HeightIndex`](crate::HeightIndex) and the
//! [`Viewport`](crate::Viewport), and says what to ask the daemon for. It performs no I/O and
//! knows nothing about GPUI: the UI paints the [`FramePlan`] it is handed, and the transport
//! sends the [`Request`]s in it.
//!
//! One view serves one pane: it has one viewport and one width.
//!
//! # Signatures
//!
//! ```text
//! DocumentView::new(document, cols, row_height, key: LayoutKey, limits: ViewLimits) -> Self
//!
//! // `now: Duration` is the caller's monotonic clock (time since any fixed origin).
//!
//! // from the transport
//! apply_subscribe(&mut self, &pb::DocumentSubscribeResponse) -> Result<(), ViewError>
//! apply_delta(&mut self, &pb::DocumentDelta) -> Result<DeltaOutcome, ViewError>
//! apply_rows(&mut self, now, &pb::BlockRowsRequest, &pb::BlockRowsResponse) -> Result<(), ViewError>
//! fetch_failed(&mut self, now, &pb::BlockRowsRequest)
//! connection_reset(&mut self)
//!
//! // from the UI
//! frame(&mut self, now, overdraw: u64) -> FramePlan<'_>
//! next_wakeup(&self) -> Option<Duration>            // when to draw a frame without input
//! sync_state(&self) -> SyncState    // Live | Subscribing | AwaitingSnapshot | Failed
//! set_layout(&mut self, cols, row_height, key)      set_viewport_height(&mut self, height)
//! set_measured(&mut self, block, revision, height) -> bool
//! set_expanded(&mut self, block, expanded) -> bool
//! scroll_by(&mut self, delta: i64)   scroll_to_offset(&mut self, top)   scroll_to_end(&mut self)
//! restore_viewport(&mut self, anchor: ScrollAnchor, follow_output: bool)
//!
//! // reading
//! block(id) / block_at(index) -> Option<&BlockView>     block_count() -> usize
//! row(block, row) -> Option<&RowData>                   cursor(block) -> Option<CursorData>
//! cursor_block() -> Option<BlockId>
//! hidden_rows(block) -> Option<Range<u64>>              alt_screen() -> Option<&AltScreenView>
//! index() -> &HeightIndex    viewport() -> &Viewport    viewport_mut() -> &mut Viewport
//! last_seq() -> u64   is_live() -> bool   subscribe_request() -> pb::DocumentSubscribeRequest
//! stats() -> ViewStats   memory() -> MemoryReport   block_visits() -> u64
//! row_cache_bytes() -> usize   inflight_fetches() -> usize
//! ```
//!
//! # One frame, in code
//!
//! ```
//! use std::time::Duration;
//!
//! use console_domain::DocumentId;
//! use console_render::LayoutKey;
//! use console_render::document::{DocumentView, Request, SyncState, ViewLimits};
//!
//! let key = LayoutKey { width_cols: 120, metrics: 1 };
//! let mut view = DocumentView::new(DocumentId::new(), 120, 20, key, ViewLimits::default());
//! view.set_viewport_height(600);
//!
//! // Apply what arrived since the last frame (nothing yet), then ask for the plan. `now` is
//! // the UI's monotonic clock, for example the time since the application started.
//! let now = Duration::from_millis(16);
//! let plan = view.frame(now, 300);
//! for request in &plan.requests {
//!     match request {
//!         Request::Subscribe(_message) => { /* send; response → apply_subscribe */ }
//!         Request::SetWindow(_message) => { /* send */ }
//!         Request::FetchRows(_message) => { /* send; response → apply_rows */ }
//!     }
//! }
//! // A new view asks to subscribe and has nothing to paint.
//! assert!(matches!(plan.requests.as_slice(), [Request::Subscribe(_)]));
//! assert!(plan.visible.is_empty() && plan.alt_screen.is_none());
//! assert_eq!(view.sync_state(), SyncState::Subscribing);
//! // Nothing to wait for but the daemon: no timer is needed.
//! assert_eq!(view.next_wakeup(), None);
//! ```
//!
//! # What the UI does each frame
//!
//! 1. Apply everything that arrived since the last frame: `apply_subscribe`, `apply_delta`,
//!    `apply_rows`, in the order it arrived.
//! 2. Apply the user's input: `scroll_by`, `set_layout`, `set_viewport_height`,
//!    `set_expanded`.
//! 3. Call [`DocumentView::frame`] once. Hand [`FramePlan::requests`] to the transport. Paint
//!    [`FramePlan::alt_screen`] when it is `Some`, otherwise the blocks of
//!    [`FramePlan::visible`] at `top - top_offset`, with the rows in `loaded`.
//! 4. Report the height of every block it laid out whose `measured` is false with
//!    [`DocumentView::set_measured`].
//! 5. Arm **one** timer for [`DocumentView::next_wakeup`] (cancel it when that is `None`).
//!    An idle pane draws no frames, so without the timer rows whose fetch failed would stay
//!    blank until something else happens. When the timer fires, draw a frame.
//! 6. Show [`DocumentView::sync_state`] when it is not `Live`: `Subscribing` and
//!    `AwaitingSnapshot` are "loading" or "reconnecting", `Failed { reason }` is an error the
//!    view does not leave by itself.
//!
//! # What the transport does
//!
//! - Sends every [`Request`] once, in order. [`Request::Subscribe`] and
//!   [`Request::FetchRows`] have responses; `SetWindow`'s carries nothing.
//! - Hands a `BlockRowsResponse` to `apply_rows` **together with its request**, and calls
//!   `fetch_failed` when a fetch gets an error or no reply: a fetch that is never settled
//!   holds one of the [`ViewLimits::max_inflight_fetches`] slots. Each request is settled
//!   once, and never after `connection_reset`: the view tells requests apart by what they
//!   ask for, so a response delivered late can settle a newer request for the same rows
//!   (its rows are then discarded for their revision, and asked for again after a wait).
//! - Delivers deltas and responses **in the order the daemon sent them**. A row response is
//!   stored only when its revision is the block's revision at the moment it is applied,
//!   which contract C-1.2 guarantees for messages applied in wire order.
//! - Should deliver only the pages of the latest subscribe request. The view does not
//!   depend on it for correctness: pages that do not form one complete, consistent snapshot
//!   are refused whole.
//! - On a new connection it calls `connection_reset` before anything else; the next frame
//!   then subscribes from `last_seq`. The same call makes a view that gave up
//!   ([`SyncState::Failed`]) try again.
//! - Owns every timeout. The view has no clock of its own: a subscribe response that never
//!   comes leaves it in `Subscribing` or [`SyncState::AwaitingSnapshot`] until the transport
//!   gives up on the request and calls `connection_reset`.
//! - On [`DeltaOutcome::Gap`] or an error from `apply_delta` it does nothing special: the
//!   next frame's requests contain the new subscribe request.
//!
//! # Rules the model follows
//!
//! - **Sequence (spec §6.5 "Reliability").** A delta is applied only when its `seq` is
//!   `last_seq + 1`, and then as a whole. After a gap the view converges from the subscribe
//!   response: a replay continues, a snapshot replaces the block list.
//! - **Refusals.** A malformed delta or subscribe response is refused whole. The view then
//!   subscribes with `force_snapshot`, so the refused delta is not replayed. A second
//!   refusal before 64 further deltas were applied ends in [`SyncState::Failed`]: no request
//!   is made and no subscribe response is taken until `connection_reset`. A peer whose
//!   messages the view cannot read therefore costs one snapshot, not one per message.
//! - **Unreadable blocks (spec §8.2).** A block with a lifecycle this build does not know, or
//!   with command metadata that contradicts itself, is kept and marked
//!   [`BlockView::unreadable`]; the UI shows it as an Error block. Only an id that is not an
//!   id makes a message malformed.
//! - **Rows and revisions (spec §7.2 "revision keys").** The rows the view holds for a block
//!   are always of the block's current revision. A `rows` op patches them when they are of
//!   its `base_revision` and drops them first when they are not. A delta that raises a
//!   block's revision without bringing its rows there (a `block_changed` alone: reflow,
//!   compaction when the block finishes) drops the block's rows; they are fetched again.
//! - **Memory (spec §5.6).** Block metadata is kept for every block, up to
//!   [`ViewLimits::max_blocks`] (334 bytes per block as measured, index entry included). Its
//!   strings are capped per block ([`MAX_KIND_ID_BYTES`], [`MAX_COMMAND_BYTES`],
//!   [`MAX_PATH_BYTES`]) and together ([`ViewLimits::block_string_bytes`]); what is cut or
//!   dropped is flagged in [`BlockView::truncated`]. A row holds at most [`MAX_ROW_BYTES`].
//!   Rows are kept in chunks of [`ViewLimits::fetch_chunk_rows`] within
//!   [`ViewLimits::row_cache_bytes`]; the chunk used longest ago is evicted first, and of
//!   chunks used in the same frame the one farthest from the viewport. Rows the current
//!   frame shows are never evicted. The alt screen is capped by [`MAX_ALT_SCREEN_ROWS`]. A
//!   snapshot being received is capped by its announced size, by `max_blocks`, and by the
//!   strings budget. [`DocumentView::memory`] reports every part.
//! - **Fetching.** A frame asks for the missing rows of the visible blocks, one request per
//!   chunk, never twice for a chunk in flight, never more than the in-flight limit. A chunk
//!   whose fetch brought no row (it failed, was refused, was for another revision, or was
//!   empty) is asked for again only when the block's revision or row count, the width, or
//!   the connection has changed, or after [`FETCH_RETRY_BASE`], doubling up to
//!   [`FETCH_RETRY_MAX`]; [`DocumentView::next_wakeup`] says when. Chunks that left the
//!   screen are forgotten. A view with nothing new to show asks for nothing.
//! - **Window (spec §6.5).** Following output, the window is the newest blocks; otherwise the
//!   visible blocks plus [`ViewLimits::margin_blocks`] on each side. It moves only when the
//!   visible blocks come within half the margin of its edge.
//! - **Heights (spec §5.6).** A measured height is dropped when the block's revision, its row
//!   count, the way it is shown, the width, or the layout key changes. What the layout added
//!   to the rows (header, padding) is remembered per block and is part of every later
//!   estimate, so a block that grows keeps its place between a delta and the next layout.
//! - **Cursor.** At most one block holds the cursor: the newest claim wins.
//! - **Auto-collapse (spec §4.6).** A closed block with more rows than
//!   [`ViewLimits::collapse_limit_rows`] is shown as a head preview, one row for the hidden
//!   rows, and a tail preview, until it is expanded.
//! - **Clear (spec §5.5 item 4).** `scroll_block_to_top` goes to
//!   [`Viewport::scroll_block_to_top`](crate::Viewport::scroll_block_to_top): the block is at
//!   the top edge; when less than a viewport of content follows it, the viewport keeps
//!   following and the space below is blank.
//! - **Alt screen (spec §5.7).** Kept beside the block list; never in the height index. A
//!   snapshot carries it in full.
//! - **Faulty peers.** No message can make the view panic or hold more than the limits
//!   above: see [`ViewError`], [`ViewStats`], and [`MemoryReport`].

mod blocks;
mod rows;
mod types;
mod view;
mod wire;

pub use types::{
    AltScreenView, BlockView, ColorData, CursorData, CursorShapeData, DeltaOutcome,
    FETCH_RETRY_BASE, FETCH_RETRY_MAX, FramePlan, MAX_ALT_SCREEN_ROWS, MAX_COMMAND_BYTES,
    MAX_KIND_ID_BYTES, MAX_PATH_BYTES, MAX_ROW_BYTES, MemoryReport, Request, RowData, RunData,
    SyncState, Truncated, ViewError, ViewLimits, ViewStats, VisibleRows,
};
pub use view::DocumentView;

#[cfg(test)]
mod tests;
