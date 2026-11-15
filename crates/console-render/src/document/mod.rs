//! The client-side document model (spec §5.6, §6.5, §7.2): the GUI's view of one content
//! document, as pure logic.
//!
//! A [`DocumentView`] is the "subscription coordinator → presentation models" stage of the
//! rendering pipeline (spec §7.2). It applies the daemon's subscribe responses and delta
//! stream (`session.proto`, contract C-1.4), keeps the metadata of every block and a bounded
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
//! apply_window_response(&mut self, &pb::DocumentSetWindowRequest, &pb::DocumentSetWindowResponse)
//!     -> Result<(), ViewError>
//! connection_reset(&mut self)
//!
//! // from the UI
//! frame(&mut self, now, overdraw: u64) -> FramePlan<'_>
//! next_wakeup(&self) -> Option<Duration>            // when to draw a frame without input
//! sync_state(&self) -> SyncState    // Live | Subscribing | AwaitingSnapshot | Failed
//! failure(&self) -> Option<&ViewError>              // Some while Failed: resubscribe
//! set_layout(&mut self, cols, row_height, key)      set_viewport_height(&mut self, height)
//! set_default_chrome(&mut self, estimate: impl Fn(&BlockView, collapsed: bool) -> u64)
//! set_measured(&mut self, block, revision, height) -> bool
//! set_collapsed(&mut self, block, Option<bool>) -> bool   set_expanded(&mut self, block, bool) -> bool
//! scroll_by(&mut self, delta: i64)   scroll_to_offset(&mut self, top)   scroll_to_end(&mut self)
//! restore_viewport(&mut self, anchor: ScrollAnchor, follow_output: bool)
//!
//! // reading
//! block(id) / block_at(index) -> Option<&BlockView>     block_count() -> usize
//! row(block, row) -> Option<&RowData>                   cursor(block) -> Option<CursorData>
//! cursor_block() -> Option<BlockId>                     fallback_text(block) -> Option<&str>
//! hidden_rows(block) -> Option<Range<u64>>              alt_screen() -> Option<&AltScreenView>
//! collapsible(block) -> bool                            collapse_choice(block) -> Option<bool>
//! index() -> &HeightIndex    viewport() -> &Viewport    viewport_mut() -> &mut Viewport
//! last_seq() -> u64   is_live() -> bool   subscribe_request() -> pb::DocumentSubscribeRequest
//! cols() -> u32       layout_cols() -> u32
//! verification_lost() -> Option<VerificationLostReason>    trust_epoch() -> u64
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
//!         Request::SetWindow(_message) => { /* send; response → apply_window_response */ }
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
//! 0. Once, and again whenever the font or the theme changes: give the view an estimate for
//!    the chrome of blocks it has not laid out yet, with
//!    [`DocumentView::set_default_chrome`]. A header is then on screen in the same frame as
//!    its block, and a block that is a header and nothing else has a height at all.
//! 1. Apply everything that arrived since the last frame: `apply_subscribe`, `apply_delta`,
//!    `apply_rows`, `apply_window_response`, in the order it arrived.
//! 2. Apply the user's input: `scroll_by`, `set_layout`, `set_viewport_height`,
//!    `set_collapsed`.
//! 3. Call [`DocumentView::frame`] once. Hand [`FramePlan::requests`] to the transport. Paint
//!    [`FramePlan::alt_screen`] when it is `Some` (what was derived from it is current while
//!    [`AltScreenView::revision`] stands), otherwise the blocks of [`FramePlan::visible`] at
//!    `top - top_offset`, with the rows in `loaded`. Offer the collapse action where
//!    [`VisibleRows::collapsible`] is true.
//! 4. Report the height of every block it laid out whose `measured` is false with
//!    [`DocumentView::set_measured`].
//! 5. Arm **one** timer for [`DocumentView::next_wakeup`] (cancel it when that is `None`).
//!    An idle pane draws no frames, so without the timer rows whose fetch failed would stay
//!    blank until something else happens. When the timer fires, draw a frame.
//! 6. Show [`DocumentView::sync_state`] when it is not `Live`: `Subscribing` and
//!    `AwaitingSnapshot` are "loading" or "reconnecting", `Failed { reason }` is an error the
//!    view does not leave by itself.
//! 7. Compare [`DocumentView::trust_epoch`] with the value of the previous frame. When it
//!    differs, drop everything kept per block revision that depends on a block's label
//!    (header content, error content, accessible labels) and build it again: a trust label
//!    changed and no revision did. Or make `trust_epoch` part of the key of every such
//!    cache: `(block, revision, trust_epoch)`.
//! 8. Take a block's label as current only while [`DocumentView::sync_state`] is `Live`.
//!    In every other state the view may be behind the daemon, and the delta it lacks may be
//!    the one that withdraws the labels: show the labels as they are, and let nothing that
//!    acts on `Verified` act until the view is live again.
//! 9. Show [`DocumentView::verification_lost`] while it is `Some`, and never read `None` as
//!    "this session is trusted": after a reconnect that was answered with a snapshot the
//!    reason is gone from the view although the session may still be unverified. Whether a
//!    session lost its verified channel is part of the session's info, which the daemon
//!    keeps; this view only knows what its conversation was told. See
//!    [Trust labels](self#trust-labels).
//!
//! # What the transport does
//!
//! - Sends every [`Request`] once, in order. Each has a response.
//! - Hands a `DocumentSetWindowResponse` to `apply_window_response` **together with its
//!   request**, in its place among the deltas: the row counts that follow it are for the
//!   width it names. Never after `connection_reset`: what a response of the old connection
//!   says of the daemon's width and limits is not true of the new one.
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
//!   then subscribes from `last_seq`.
//! - **When the view gives up** ([`SyncState::Failed`]: a second refused message within 64
//!   deltas, or more than [`MAX_SNAPSHOT_RESTARTS`] restarts of one snapshot), it asks for
//!   nothing and takes no subscribe response, for good: the view does not leave that state
//!   by itself. The transport sees it in [`DocumentView::failure`] (O(1); `Some` with the
//!   refusal) after any `apply_*` call, and makes the view resubscribe: it calls
//!   `connection_reset` (best on a new connection, since the daemon it has sent what the
//!   view could not take), and the next frame sends a subscribe request with
//!   `force_snapshot`. It should not do that in a tight loop: a daemon that keeps sending
//!   what the view refuses costs a snapshot per reset, so back off between attempts, and
//!   show the failure meanwhile (see `sync_state`).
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
//!   its `base_revision` and drops them first when they are not. A patch that **stands
//!   alone** (`base_revision == revision`, contract C-1.4) applies whatever revision the
//!   view holds and replaces the block's rows from its `first_row` to the end: the rows it
//!   lists are stored, the rows after them are dropped, the rows before it stay when they
//!   are of that revision. (So an op that stands alone and only moves the cursor names
//!   `first_row == row_count`.) A delta that raises a block's revision without bringing its
//!   rows there (a `block_changed` alone) drops the block's rows; they are fetched again.
//! - **Rows and widths (spec §5.5 item 6, §6.3; contract C-1.4).** A block is laid out at
//!   one width: a **closed** block (finished or interrupted) at the view's,
//!   [`DocumentView::cols`]; the **active** block at the PTY's, which the wire calls 0. The
//!   rows the view holds for a block are always for that width:
//!   - A `rows` op is stored only when its `cols` is the block's layout width. Otherwise its
//!     rows are discarded and counted ([`ViewStats::discarded_row_deltas`]): no error, no
//!     snapshot. The op's revision and row count are taken (when the revision is new; the
//!     count is then the other width's, an estimate), the block's rows are dropped, and the
//!     frame asks for them at the view's width like any missing row. An op for another
//!     width at the revision the view holds is no news about the rows and leaves them.
//!   - **The cursor** of a `rows` op is taken whether or not its rows are kept: at the
//!     revision the view holds and at a new one alike.
//!   - **The width speaks for the whole block** (the comment on `RowsDelta.cols`, clarified
//!     2026-11-15). A patch on the revision the view holds (`base_revision` is that
//!     revision) keeps the rows below its `first_row`, and from then on they are rows at
//!     the patch's width. This is how a block that closes while the view's width is the
//!     PTY's keeps its rows: the delta that closes it carries `block_changed` and one such
//!     patch at the view's width, from the first changed row on and often with no row at
//!     all (`first_row == row_count`); the rows held at the PTY's width become the closed
//!     block's rows. When the widths differ, the closing delta carries a patch that stands
//!     alone at the view's width, which replaces the rows as any patch that stands alone
//!     does. A patch on a revision the view does not hold drops what it holds first; the
//!     rest is fetched.
//!   - **Which lifecycle counts.** A `rows` op is judged against the lifecycle its block has
//!     **when the whole delta has been applied**, wherever in the delta the op stands
//!     (deltas are atomic: no other state of the block is ever shown). So in the delta that
//!     closes a block, the block is a closed block for all of that delta's `rows` ops,
//!     before and after the `block_changed`: PTY-width rows (`cols` 0) are not stored, and
//!     rows for the view's width are. A closing delta in either order leaves no frame in
//!     which the block is blank.
//!   - A block that changes between active and closed keeps the rows the view holds only
//!     when a `rows` op of the same delta was stored for it. With no `rows` op (the block
//!     is outside the daemon's window), or only ones for another width, or by a snapshot,
//!     it keeps nothing: nothing says the PTY had the view's width.
//!   - A new width drops every row ([`DocumentView::set_layout`]); a row response is stored
//!     only when its request was made at the view's width. So rows laid out for the width
//!     before a resize are never shown, whichever way they arrive.
//! - **Row counts and widths (contract C-1.4, `layout_cols`).** [`DocumentView::layout_cols`]
//!   is the view's width when every closed block's count is known to be for it, and 0
//!   otherwise; a subscribe request carries it, so that a daemon answering with a replay
//!   announces closed blocks again only when it must. The claim is conservative. A count is
//!   known to be for a width when it came with rows for that width, or when it arrived
//!   while the view knew the daemon's width for this subscriber: the width of a subscribe
//!   request, from the daemon's first answer to it (the daemon takes a subscription's
//!   width at once) until the view sends a window request with another width. The daemon
//!   confirms a new width at once and applies it after a debounce, and nothing on the wire
//!   says when; so a window response is not that point, and counts that arrive after such
//!   a request are for no known width until the view subscribes again. After a width
//!   change `layout_cols` is therefore 0 until every closed block's rows were fetched at
//!   the new width, or a subscribe request at it was answered and the daemon announced the
//!   closed blocks (a reconnect sends `layout_cols` 0, so it does).
//! - **Limits of the daemon (contract C-1.4).** The view asks for at most [`MAX_COLS`]
//!   columns. A window response names the window and the width in effect; when they are
//!   not what was asked for they become the view's own and the refused window is not asked
//!   for again ([`DocumentView::apply_window_response`]). A width or a tail that was cut is
//!   the daemon's limit, and no more is asked for on that connection. A block range that
//!   comes back shorter may be the daemon's limit or blocks it no longer holds: the view
//!   asks for what fits it only while it still wants that range, and for a range it moves
//!   to in full. An absent or empty
//!   window in effect is a valid answer (the request named no block the daemon holds): the
//!   width is taken, the request is settled, no block's rows are pushed until the next
//!   window request, and the view fetches what it shows and asks again when it wants a
//!   window of other blocks.
//! - **Fallback text (contract C-1.5, spec §8.2).** [`DocumentView::fallback_text`] and
//!   [`VisibleRows::fallback_text`], beside [`BlockView`] (not in it: `console-ui` builds
//!   `BlockView` literals). Every `block_opened`, `block_changed`, and snapshot replaces it;
//!   absent means none. At most [`MAX_FALLBACK_TEXT_BYTES`], cut on a character boundary,
//!   without control characters except newline and tab, within the strings budget;
//!   [`Truncated::fallback_text`] says when it is not what was sent.
//! - **Snapshot restarts (contract C-1.4).** Page 0 while pages are pending starts the
//!   snapshot over: the pages held are dropped. More than [`MAX_SNAPSHOT_RESTARTS`] for one
//!   snapshot are refused ([`ViewError::SnapshotRestarts`]). A page 0 that reaches a live
//!   view (a **resync** the daemon sends after an internal inconsistency, under the original
//!   request id) begins a new snapshot, taken as any snapshot on the same connection; it is
//!   not a restart, and its own restarts count from zero.
//! - **Memory (spec §5.6).** Block metadata is kept for every block, up to
//!   [`ViewLimits::max_blocks`] (355 bytes per block as measured, index entry included). Its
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
//!   Until a block is measured for the first time that part is the UI's estimate
//!   ([`DocumentView::set_default_chrome`]), or nothing when the UI gave none. Whatever
//!   height replaces another, the content at the viewport's top edge and above it stays
//!   where it is.
//! - **Cursor.** At most one block holds the cursor: the newest claim wins.
//! - **Collapse (spec §4.6).** A closed block with more rows than
//!   [`ViewLimits::collapse_limit_rows`] is shown as a head preview, one row for the hidden
//!   rows, and a tail preview. The user's choice overrides the rule in both directions and
//!   stays with the block through deltas and snapshots ([`DocumentView::set_collapsed`]):
//!   any closed block with more rows than the previews show can be collapsed
//!   ([`DocumentView::collapsible`], [`VisibleRows::collapsible`]). Rows are requested for
//!   what is shown.
//! - **Clear (spec §5.5 item 4).** `scroll_block_to_top` goes to
//!   [`Viewport::scroll_block_to_top`](crate::Viewport::scroll_block_to_top): the block is at
//!   the top edge; when less than a viewport of content follows it, the viewport keeps
//!   following and the space below is blank.
//! - **Alt screen (spec §5.7).** Kept beside the block list; never in the height index. A
//!   snapshot carries it in full. [`AltScreenView::revision`] rises exactly when its size,
//!   a row, or the cursor changes.
//! - **Faulty peers.** No message can make the view panic or hold more than the limits
//!   above: see [`ViewError`], [`ViewStats`], and [`MemoryReport`]. And none can show a block
//!   as verified in a document whose session lost its verified channel: see below.
//!
//! # Trust labels
//!
//! [`BlockView::trust`] is the label the UI shows (spec §5.2 "Provenance is visible", §5.4
//! rule 2, §13.1). It is the daemon's attestation, and the daemon can withdraw it from a
//! whole session at once (ADR-008 Amendment B, ADR-021 "losing verification withdraws it
//! from the whole session"): the op `verification_lost` (contract C-1.3).
//!
//! - **Applying the op.** With the rest of its delta or not at all, every block the view
//!   holds becomes `Unverified`: closed and active ones, inside and outside the window.
//!   Nothing else changes: no revision, row, measured height, or scroll position, no
//!   request is made, and the view stays `Live`. The op is never refused and never counted
//!   as unknown; a reason this build does not know reads as
//!   [`VerificationLostReason::Unspecified`]. Applying it again changes nothing.
//! - **Where the label lives.** In the block, not in a flag to be consulted: the first op
//!   walks the block table once, O(blocks), and every reader of a [`BlockView`] sees the
//!   withdrawn label without knowing of the op. [`DocumentView::frame`] reads nothing new,
//!   so a frame costs what it cost before. Further ops are O(1), so a daemon that repeats
//!   the op buys no work with it: the table is walked again only after a snapshot was
//!   installed, which is a pass over the blocks by itself.
//! - **Sticky-unverified.** From the op's place in its delta on,
//!   [`DocumentView::verification_lost`] is `Some` and the view stores no `Verified`: a
//!   `block_opened`, a `block_changed`, or a snapshot that claims it gets `Unverified`, and
//!   the claim is counted in [`ViewStats::trust_clamped`]. (Row responses carry no label.)
//!   After the op a correct daemon reports no block of the document as verified, so such a
//!   claim comes from a daemon that is faulty (a snapshot or a change assembled before the
//!   relabel and sent after it) or hostile. Both are answered the same way, fail closed: the
//!   view clamps and does not trust.
//! - **When it ends.** Only with a snapshot that is the daemon's **first answer** after
//!   [`DocumentView::connection_reset`]: installed before any replay response and before
//!   the op arrived again. That snapshot's labels are taken as sent and
//!   `verification_lost` is `None` again. The reasons for exactly this rule:
//!   - *A snapshot on the same connection keeps it.* The conversation that said "nothing
//!     here is verified any more" cannot unsay it: the daemon has no message for that, and
//!     losing verification lasts for the session's remaining life (ADR-008 Amendment B
//!     rule 3). A `Verified` in such a snapshot contradicts the conversation it is part of.
//!   - *A replay after a reset keeps it, for the whole conversation.* A replay continues
//!     the state the view has; the op lies before `last_seq` and is not sent again. The
//!     new conversation has thereby taken over the old one's labels and their loss, so a
//!     snapshot later in it (after a gap, or the one the view asks for after it refused a
//!     message) is clamped like a snapshot on the old connection. A replay response counts
//!     for this even when the view ignores or refuses it.
//!   - *A snapshot as the first answer after a reset ends it.* The view is a copy of the
//!     daemon's document and knows nothing the daemon did not tell it. A new connection
//!     may reach another state of the session (a restarted daemon, a restored or replaced
//!     session), a snapshot is that state in full, and it carries every label (C-1.3: "a
//!     snapshot taken later carries the downgraded trust"). Holding on to an older
//!     conversation's verdict against it would leave the view unable ever to show a
//!     legitimately verified document again, and would protect nothing: a daemon that lies
//!     consistently is not something a client can detect. The clamp guards one
//!     conversation against contradicting itself; it does not make the client the
//!     authority on trust.
//!   - *The op again after a reset* makes the new conversation bound like the old one.
//!
//!   `connection_reset` is all the view knows of a new conversation. A transport that calls
//!   it to make a view that gave up try again on the **same** connection gives the snapshot
//!   that follows the same standing; it should call it for that only when it means to.
//! - **`None` is not "trusted".** `verification_lost` says what this view was told on its
//!   conversation. After a reset and a snapshot it is `None` whatever the session's state:
//!   the daemon does not repeat the op, it sends the labels already withdrawn. The lasting
//!   fact and its reason belong to the session's info.
//! - **Telling the UI.** A label can change while the block's revision stands (the op
//!   changes no revision; neither need a snapshot). [`DocumentView::trust_epoch`] moves by
//!   one with every applied delta or installed snapshot after which a block that the view
//!   held before has another label or is gone, or `verification_lost` changed between
//!   `None` and `Some`. While it stands, every block held when it was read is still held
//!   with the label it had. The view remembers nothing about blocks it no longer has, so a
//!   block that leaves moves the epoch: if a faulty daemon brings the id back at the same
//!   revision with another label, nothing kept for it can be mistaken for current. It does
//!   not move for blocks that are opened or for clamped claims. `console_ui::blocks` keeps
//!   header and error content per block revision: the session view must key that by
//!   `(block, revision, trust_epoch)` or drop it when the epoch differs from the previous
//!   frame's. Labels are current only while the view is `Live`. Whatever acts on
//!   `Verified` (automation, agent permissions) reads the label at the time it acts
//!   (ADR-021).
//! - **Per-field trust.** The view exposes one label per block and none per field, so there
//!   is nothing else to withdraw.

mod blocks;
mod rows;
mod types;
mod view;
mod wire;

pub use types::{
    AltScreenView, BlockView, ColorData, CursorData, CursorShapeData, DeltaOutcome,
    FETCH_RETRY_BASE, FETCH_RETRY_MAX, FramePlan, MAX_ALT_SCREEN_ROWS, MAX_COLS, MAX_COMMAND_BYTES,
    MAX_FALLBACK_TEXT_BYTES, MAX_KIND_ID_BYTES, MAX_PATH_BYTES, MAX_ROW_BYTES,
    MAX_SNAPSHOT_RESTARTS, MemoryReport, Request, RowData, RunData, SyncState, Truncated,
    VerificationLostReason, ViewError, ViewLimits, ViewStats, VisibleRows,
};
pub use view::DocumentView;

#[cfg(test)]
mod tests;
