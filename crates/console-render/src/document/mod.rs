//! The client-side document model (spec §5.6, §6.5, §7.2): the GUI's view of one content
//! document, as pure logic.
//!
//! A [`DocumentView`] is the "subscription coordinator → presentation models" stage of the
//! rendering pipeline (spec §7.2). It applies the daemon's subscribe responses and delta
//! stream (`session.proto`, contract C-1.0), keeps the metadata of every block and a bounded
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
//! // from the transport
//! apply_subscribe(&mut self, &pb::DocumentSubscribeResponse) -> Result<(), ViewError>
//! apply_delta(&mut self, &pb::DocumentDelta) -> Result<DeltaOutcome, ViewError>
//! apply_rows(&mut self, &pb::BlockRowsRequest, &pb::BlockRowsResponse) -> Result<(), ViewError>
//! fetch_failed(&mut self, &pb::BlockRowsRequest)
//! connection_reset(&mut self)
//! subscribe_request(&self) -> pb::DocumentSubscribeRequest
//!
//! // from the UI
//! frame(&mut self, overdraw: u64) -> FramePlan<'_>
//! set_layout(&mut self, cols, row_height, key)      set_viewport_height(&mut self, height)
//! set_measured(&mut self, block, revision, height) -> bool
//! set_expanded(&mut self, block, expanded) -> bool
//! scroll_by(&mut self, delta: i64)   scroll_to_offset(&mut self, top)   scroll_to_end(&mut self)
//! restore_viewport(&mut self, anchor: ScrollAnchor, follow_output: bool)
//!
//! // reading
//! block(id) / block_at(index) -> Option<&BlockView>     block_count() -> usize
//! row(block, row) -> Option<&RowData>                   cursor(block) -> Option<CursorData>
//! hidden_rows(block) -> Option<Range<u64>>              alt_screen() -> Option<&AltScreenView>
//! index() -> &HeightIndex    viewport() -> &Viewport    viewport_mut() -> &mut Viewport
//! last_seq() -> u64   is_live() -> bool   stats() -> ViewStats
//! row_cache_bytes() -> usize   inflight_fetches() -> usize
//! ```
//!
//! # One frame, in code
//!
//! ```
//! use console_domain::DocumentId;
//! use console_render::LayoutKey;
//! use console_render::document::{DocumentView, Request, ViewLimits};
//!
//! let key = LayoutKey { width_cols: 120, metrics: 1 };
//! let mut view = DocumentView::new(DocumentId::new(), 120, 20, key, ViewLimits::default());
//! view.set_viewport_height(600);
//!
//! // Apply what arrived since the last frame (nothing yet), then ask for the plan.
//! let plan = view.frame(300);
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
//!
//! # What the transport does
//!
//! - Sends every [`Request`] once, in order. [`Request::Subscribe`] and
//!   [`Request::FetchRows`] have responses; `SetWindow`'s carries nothing.
//! - Hands a `BlockRowsResponse` to `apply_rows` **together with its request**, and calls
//!   `fetch_failed` when a fetch gets an error or no reply: a fetch that is never settled
//!   holds one of the [`ViewLimits::max_inflight_fetches`] slots.
//! - Delivers deltas and responses **in the order the daemon sent them**. A row response is
//!   accepted only when its revision is the block's revision at the moment it is applied.
//! - Delivers only the pages of the latest subscribe request. On a new connection it calls
//!   `connection_reset` before anything else; the next frame then subscribes from
//!   `last_seq`.
//! - On [`DeltaOutcome::Gap`] or an error from `apply_delta` it does nothing special: the
//!   next frame's requests contain the new subscribe request.
//!
//! # Rules the model follows
//!
//! - **Sequence (spec §6.5 "Reliability").** A delta is applied only when its `seq` is
//!   `last_seq + 1`, and then as a whole. After a gap the view converges from the subscribe
//!   response: a replay continues, a snapshot replaces the block list.
//! - **Rows and revisions (spec §7.2 "revision keys").** A `rows` op patches a block: the
//!   rows it lists are replaced, the row count is set, and the rows the view already holds
//!   stay valid. When a `block_changed` raises a block's revision and the same delta carries
//!   no `rows` op for that block at that revision or later, the view drops the block's rows
//!   and fetches them again. A daemon therefore invalidates all rows of a block (reflow,
//!   compaction when the block finishes) by sending `block_changed` alone.
//! - **Memory (spec §5.6).** Block metadata is kept for every block. Rows are kept in chunks
//!   of [`ViewLimits::fetch_chunk_rows`] within [`ViewLimits::row_cache_bytes`]; the chunk
//!   that was least recently on screen (or written) is evicted first.
//! - **Fetching.** A frame asks for the missing rows of the visible blocks, one request per
//!   chunk, never twice for a chunk in flight, never more than the in-flight limit.
//! - **Window (spec §6.5).** Following output, the window is the newest blocks; otherwise the
//!   visible blocks plus [`ViewLimits::margin_blocks`] on each side. It moves only when the
//!   visible blocks come within half the margin of its edge.
//! - **Auto-collapse (spec §4.6).** A closed block with more rows than
//!   [`ViewLimits::collapse_limit_rows`] is shown as a head preview, one row for the hidden
//!   rows, and a tail preview, until it is expanded.
//! - **Clear (spec §5.5 item 4).** `scroll_block_to_top` anchors the viewport at the block
//!   and turns follow-output off when more than a viewport of content follows the block's
//!   top. Otherwise (the usual case: the block is the new prompt) the viewport keeps
//!   following and the frame shows the block at the top edge with blank space below, until
//!   the content fills the viewport.
//! - **Alt screen (spec §5.7).** Kept beside the block list; never in the height index.
//! - **Faulty peers.** No message can make the view panic or allocate more than the message
//!   itself warrants: see [`ViewError`] and [`ViewStats`].

mod rows;
mod types;
mod view;
mod wire;

pub use types::{
    AltScreenView, BlockView, ColorData, CursorData, CursorShapeData, DeltaOutcome, FramePlan,
    Request, RowData, RunData, ViewError, ViewLimits, ViewStats, VisibleRows,
};
pub use view::{DocumentView, MAX_ALT_SCREEN_ROWS};

#[cfg(test)]
mod tests;
