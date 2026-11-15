//! Tests of the document model, and the helpers they share: message builders and a small
//! reference daemon.

mod apply;
mod bounds;
mod cache;
mod chrome;
mod closing;
mod collapse;
mod fallback;
mod fetching;
mod frames;
mod props;
mod sequence;
mod trust;
mod widths;
mod window;

use std::time::Duration;

use console_domain::{BlockId, BlockKind, DocumentId, Trust};
use console_protocol::pb;
use pb::document_op::Op as Wire;

use super::*;
use crate::LayoutKey;
use crate::testutil::{KEY, bid};

/// Layout units per row in every test, until a test changes the layout.
pub(super) const ROW: u64 = 10;
/// The width every test starts with.
pub(super) const COLS: u32 = 80;
/// Below this width the reference daemon lays a closed block out with two rows per line.
pub(super) const NARROW: u32 = 60;
/// What the test UI adds to a block's rows when it lays the block out.
pub(super) const CHROME: u64 = 7;
/// The time of every frame in tests that do not care about time.
pub(super) const T0: Duration = Duration::ZERO;

/// `n` milliseconds on the tests' clock.
pub(super) fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The document under test.
pub(super) fn doc() -> DocumentId {
    let mut bytes = bid(0xD0C).to_bytes();
    bytes[0] = 0xD0;
    DocumentId::from_bytes(&bytes).expect("a well-formed UUIDv7")
}

/// Small limits, so that a handful of rows exercises chunking, the margin, and the cap.
pub(super) fn limits() -> ViewLimits {
    ViewLimits {
        row_cache_bytes: 1024 * 1024,
        fetch_chunk_rows: 8,
        margin_blocks: 2,
        max_inflight_fetches: 4,
        collapse_limit_rows: 200,
        collapse_head_rows: 5,
        collapse_tail_rows: 5,
        max_blocks: 10_000,
        block_string_bytes: 1024 * 1024,
    }
}

/// A view with a viewport of ten rows.
pub(super) fn view_with(limits: ViewLimits) -> DocumentView {
    let mut view = DocumentView::new(doc(), COLS, ROW, KEY, limits);
    view.set_viewport_height(10 * ROW);
    view
}

pub(super) fn view() -> DocumentView {
    view_with(limits())
}

fn id_bytes(n: u64) -> Vec<u8> {
    bid(n).to_bytes().to_vec()
}

/// A finished, verified terminal-output block `bid(n)` at revision 1 with `rows` rows.
pub(super) fn info(n: u64, rows: u64) -> pb::BlockInfo {
    pb::BlockInfo {
        block_id: id_bytes(n),
        parent_id: Vec::new(),
        kind: BlockKind::TerminalOutput.id().to_owned(),
        schema_version: 1,
        trust: pb::Trust::Verified as i32,
        lifecycle: pb::BlockLifecycle::Finished as i32,
        created_ms: 1_000 + n,
        updated_ms: 2_000 + n,
        revision: 1,
        line_count: rows,
        row_count: rows,
        command: None,
        cursor: None,
        fallback_text: None,
    }
}

/// An active block: [`info`] with the lifecycle changed.
pub(super) fn active(n: u64, rows: u64) -> pb::BlockInfo {
    pb::BlockInfo { lifecycle: pb::BlockLifecycle::Active as i32, ..info(n, rows) }
}

pub(super) fn row(text: &str) -> pb::Row {
    pb::Row {
        text: text.to_owned(),
        runs: vec![pb::StyleRun {
            cells: text.len() as u32,
            fg: Some(pb::Color { color: Some(pb::color::Color::Indexed(2)) }),
            bg: None,
            attrs: 1,
            hyperlink: 0,
        }],
        soft_wrapped: false,
    }
}

/// A wire row as the view holds it.
pub(super) fn data(row: &pb::Row) -> RowData {
    wire::row(row).expect("a row within the size limit")
}

/// Rows `range` of block `n` in their canonical test content.
pub(super) fn rows_of(n: u64, range: std::ops::Range<u64>) -> Vec<pb::Row> {
    range.map(|r| row(&format!("b{n}r{r}"))).collect()
}

pub(super) fn op(op: Wire) -> pb::DocumentOp {
    pb::DocumentOp { op: Some(op) }
}

pub(super) fn opened(block: pb::BlockInfo, after: Option<u64>) -> pb::DocumentOp {
    op(Wire::BlockOpened(pb::BlockOpened {
        block: Some(block),
        after_block: after.map(id_bytes).unwrap_or_default(),
    }))
}

pub(super) fn changed(block: pb::BlockInfo) -> pb::DocumentOp {
    op(Wire::BlockChanged(block))
}

pub(super) fn removed(n: u64) -> pb::DocumentOp {
    op(Wire::BlockRemoved(id_bytes(n)))
}

/// A `rows` op that takes block `n` from `base_revision` to `revision`.
pub(super) fn rows_from(
    n: u64,
    base_revision: u64,
    revision: u64,
    first_row: u64,
    rows: Vec<pb::Row>,
    row_count: u64,
) -> pb::DocumentOp {
    op(Wire::Rows(pb::RowsDelta {
        block_id: id_bytes(n),
        revision,
        first_row,
        rows,
        row_count,
        cursor: None,
        base_revision,
        cols: 0,
    }))
}

/// `op`, a `rows` op, laid out for a width of `cols` columns: what the daemon sends for a
/// closed block (contract C-1.4). The other builders make rows at the PTY's width (`cols`
/// 0), which is the active block's.
pub(super) fn at_cols(cols: u32, mut op: pb::DocumentOp) -> pb::DocumentOp {
    match &mut op.op {
        Some(Wire::Rows(rows)) => rows.cols = cols,
        other => panic!("not a rows op: {other:?}"),
    }
    op
}

/// A `rows` op that takes block `n` from `revision - 1` to `revision`.
pub(super) fn rows_op(
    n: u64,
    revision: u64,
    first_row: u64,
    rows: Vec<pb::Row>,
    row_count: u64,
) -> pb::DocumentOp {
    rows_from(n, revision.saturating_sub(1), revision, first_row, rows, row_count)
}

pub(super) fn scroll_top(n: u64) -> pb::DocumentOp {
    op(Wire::ScrollBlockToTop(id_bytes(n)))
}

/// A `verification_lost` op (contract C-1.3) with the wire value `reason`.
pub(super) fn lost(reason: i32) -> pb::DocumentOp {
    op(Wire::VerificationLost(pb::VerificationLost { reason }))
}

/// `block` with the label `Unverified`.
pub(super) fn unverified(block: pb::BlockInfo) -> pb::BlockInfo {
    pb::BlockInfo { trust: pb::Trust::Unverified as i32, ..block }
}

/// The label of every block, in document order.
pub(super) fn labels(view: &DocumentView) -> Vec<(BlockId, Trust)> {
    order(view)
        .into_iter()
        .map(|id| (id, view.block(id).expect("an indexed block").trust))
        .collect()
}

pub(super) fn delta(seq: u64, ops: Vec<pb::DocumentOp>) -> pb::DocumentDelta {
    pb::DocumentDelta { document_id: doc().to_bytes().to_vec(), seq, ops }
}

/// A snapshot in one page.
pub(super) fn snapshot(
    resume_seq: u64,
    blocks: Vec<pb::BlockInfo>,
) -> pb::DocumentSubscribeResponse {
    pb::DocumentSubscribeResponse {
        snapshot: true,
        resume_seq,
        total_blocks: blocks.len() as u64,
        blocks,
        more: false,
        alt_screen: None,
        page: 0,
    }
}

/// Page `page` of a snapshot of `total_blocks` blocks.
pub(super) fn page(
    resume_seq: u64,
    page: u32,
    total_blocks: u64,
    blocks: Vec<pb::BlockInfo>,
    more: bool,
) -> pb::DocumentSubscribeResponse {
    pb::DocumentSubscribeResponse {
        snapshot: true,
        resume_seq,
        blocks,
        more,
        alt_screen: None,
        page,
        total_blocks,
    }
}

pub(super) fn replay(resume_seq: u64) -> pb::DocumentSubscribeResponse {
    pb::DocumentSubscribeResponse { resume_seq, ..Default::default() }
}

/// A view subscribed by a snapshot of `blocks` at sequence number `seq`.
pub(super) fn subscribed(seq: u64, blocks: Vec<pb::BlockInfo>) -> DocumentView {
    let mut view = view();
    view.apply_subscribe(&snapshot(seq, blocks)).unwrap();
    view
}

/// The window requests among a frame's requests, whole.
pub(super) fn window_requests(requests: &[Request]) -> Vec<pb::DocumentSetWindowRequest> {
    requests
        .iter()
        .filter_map(|request| match request {
            Request::SetWindow(set) => Some(set.clone()),
            _ => None,
        })
        .collect()
}

/// The response of a daemon that gives a window request what it asks for.
pub(super) fn granted(request: &pb::DocumentSetWindowRequest) -> pb::DocumentSetWindowResponse {
    pb::DocumentSetWindowResponse { window: request.window.clone(), cols: request.cols }
}

/// The row requests among a frame's requests.
pub(super) fn fetches(requests: &[Request]) -> Vec<pb::BlockRowsRequest> {
    requests
        .iter()
        .filter_map(|request| match request {
            Request::FetchRows(fetch) => Some(fetch.clone()),
            _ => None,
        })
        .collect()
}

/// `(block number, first row, max rows)` of the row requests among a frame's requests.
pub(super) fn fetch_list(requests: &[Request]) -> Vec<(BlockId, u64, u32)> {
    fetches(requests)
        .iter()
        .map(|f| (BlockId::from_bytes(&f.block_id).unwrap(), f.first_row, f.max_rows))
        .collect()
}

/// The window requests among a frame's requests.
pub(super) fn windows(requests: &[Request]) -> Vec<pb::ViewportWindow> {
    requests
        .iter()
        .filter_map(|request| match request {
            Request::SetWindow(set) => set.window.clone(),
            _ => None,
        })
        .collect()
}

/// The subscribe request of the next frame, which must ask for nothing else.
pub(super) fn subscribe_of(view: &mut DocumentView) -> pb::DocumentSubscribeRequest {
    match view.frame(T0, 0).requests.as_slice() {
        [Request::Subscribe(request)] => request.clone(),
        other => panic!("expected one subscribe request, got {other:?}"),
    }
}

/// The block ids in document order.
pub(super) fn order(view: &DocumentView) -> Vec<BlockId> {
    view.index().iter_from(0).map(|block| block.id).collect()
}

/// The response a correct daemon gives to `request` for block `n` at `revision` with
/// `row_count` rows of canonical content.
pub(super) fn answer(
    n: u64,
    revision: u64,
    row_count: u64,
    request: &pb::BlockRowsRequest,
) -> pb::BlockRowsResponse {
    let end = (request.first_row + u64::from(request.max_rows)).min(row_count);
    pb::BlockRowsResponse {
        revision,
        row_count,
        first_row: request.first_row,
        rows: rows_of(n, request.first_row.min(end)..end),
    }
}

/// Runs frames, answering every row request for canonical blocks at revision 1 from `rows`
/// (`(block number, row count)`), until a frame asks for nothing. Returns the number of row
/// requests answered.
pub(super) fn load_all(view: &mut DocumentView, blocks: &[(u64, u64)]) -> usize {
    let mut answered = 0;
    for _ in 0..64 {
        let requests = fetches(&view.frame(T0, 0).requests);
        if requests.is_empty() {
            return answered;
        }
        for request in requests {
            let id = BlockId::from_bytes(&request.block_id).unwrap();
            let &(n, count) = blocks.iter().find(|(n, _)| bid(*n) == id).expect("a known block");
            view.apply_rows(T0, &request, &answer(n, 1, count, &request)).unwrap();
            answered += 1;
        }
    }
    panic!("the view never stopped asking for rows");
}

/// Runs `frames` frames without any input, and without time passing, and returns the
/// requests they made.
pub(super) fn idle(view: &mut DocumentView, frames: u64) -> Vec<Request> {
    (0..frames).flat_map(|_| view.frame(T0, 0).requests).collect()
}

/// Runs a frame every 16 ms from `from` to just before `until`, without any input, and
/// returns the requests they made.
pub(super) fn frames_between(
    view: &mut DocumentView,
    from: Duration,
    until: Duration,
) -> Vec<Request> {
    let mut requests = Vec::new();
    let mut now = from;
    while now < until {
        requests.extend(view.frame(now, 0).requests);
        now += ms(16);
    }
    requests
}

// ---- the test UI's layout -----------------------------------------------------------------

/// The test UI's estimate of the chrome of a block it has not laid out yet
/// (`set_default_chrome`): `seed` units, more for a command, for a block it shows as an error
/// block, and for a collapsed block. With `seed == 0` a plain output block has none.
pub(super) fn test_chrome(seed: u64) -> impl Fn(&BlockView, bool) -> u64 + Send + Sync + 'static {
    move |block, collapsed| {
        seed + 5 * u64::from(block.command.is_some())
            + 3 * u64::from(block.kind.is_none())
            + 2 * u64::from(collapsed)
    }
}

/// The height the test UI gives a block when it lays it out: the rows the view shows for it
/// (all of them, or the previews and one row for the hidden rows) plus [`CHROME`].
pub(super) fn ui_height(view: &DocumentView, id: BlockId) -> u64 {
    let rows = view.block(id).expect("a known block").row_count;
    let shown = match view.hidden_rows(id) {
        Some(hidden) => rows - (hidden.end - hidden.start) + 1,
        None => rows,
    };
    shown.saturating_mul(view.index().row_height()).saturating_add(CHROME)
}

/// Lays out the blocks a frame showed, as a UI does after `frame`: reports the height of each
/// at its current revision. Blocks that are gone meanwhile are skipped.
pub(super) fn measure(view: &mut DocumentView, shown: &[BlockId]) {
    for &id in shown {
        let Some(revision) = view.block(id).map(|block| block.revision) else { continue };
        let height = ui_height(view, id);
        assert!(view.set_measured(id, revision, height));
    }
}

/// Runs a frame and lays out what it shows.
pub(super) fn measure_visible(view: &mut DocumentView) {
    let shown: Vec<BlockId> =
        view.frame(T0, 0).visible.iter().map(|shown| shown.block.id).collect();
    measure(view, &shown);
}

/// Asserts that no block carries a measured height that the UI would not measure now
/// (spec §5.6: a measurement is void when the revision, the width, or the metrics change).
pub(super) fn assert_heights_fresh(view: &DocumentView) {
    for block in view.index().iter_from(0) {
        if block.measured {
            assert_eq!(
                block.height,
                ui_height(view, block.id),
                "block {} keeps a height measured for another layout",
                block.id
            );
        }
    }
}

// ---- a reference daemon -----------------------------------------------------------------

/// One block as the daemon holds it: metadata and rows at full width.
#[derive(Debug, Clone)]
pub(super) struct RefBlock {
    pub info: pb::BlockInfo,
    pub rows: Vec<pb::Row>,
}

/// True when the daemon lays `info` out with two rows per line for a subscriber of `cols`
/// columns: closed blocks reflow per client (spec §5.5 item 6), active ones do not.
fn doubled(info: &pb::BlockInfo, cols: u32) -> bool {
    cols < NARROW && info.lifecycle != pb::BlockLifecycle::Active as i32
}

/// `info` as a subscriber of `cols` columns gets it: `row_count` at that width.
pub(super) fn at_width(info: &pb::BlockInfo, cols: u32) -> pb::BlockInfo {
    let factor = if doubled(info, cols) { 2 } else { 1 };
    pb::BlockInfo { row_count: info.row_count * factor, ..info.clone() }
}

/// A daemon-side document: the block list, the delta log, and how far back the log reaches,
/// with one subscriber whose width it knows from the subscriber's own requests. It follows
/// contract C-1.2: a `rows` op names the revision it patches, every revision change is in
/// the stream, and a block's row count is the one at the subscriber's width.
#[derive(Debug)]
pub(super) struct Daemon {
    pub blocks: Vec<RefBlock>,
    /// Sequence number of the last delta.
    pub seq: u64,
    /// Every delta ever produced, at full width; `log[i].seq == i + 1`.
    log: Vec<pb::DocumentDelta>,
    /// Deltas at or below this sequence number have been pruned: a subscriber that is
    /// further behind gets a snapshot.
    pub floor: u64,
    pub alt: Option<AltScreenView>,
    /// The subscriber's width, from its last subscribe or window request.
    pub cols: u32,
    /// Ops of the delta being built.
    pending: Vec<pb::DocumentOp>,
    next_block: u64,
    /// Makes the text of every written row unique.
    stamp: u64,
    /// The session lost its verified channel: no block is verified, now or later (C-1.3).
    pub lost: bool,
    /// The most blocks the daemon gives a window; a larger one is clamped (C-1.4).
    pub window_limit: Option<u32>,
    /// How often the daemon starts each snapshot over after its first page (C-1.4).
    pub restarts: u32,
    /// Deltas that announced every closed block again for another width.
    pub announcements: u32,
    /// A width a window request asked for that has not taken effect yet.
    pub pending_cols: Option<u32>,
}

/// The `cols` of a `rows` op in the daemon's log that carries lines of a closed block: the
/// subscriber's width and the rows at that width are filled in when the delta is sent.
const AT_SUBSCRIBER_WIDTH: u32 = u32::MAX;

/// The rows a closed block's `lines` have below [`NARROW`] columns: two per line.
fn doubled_rows(lines: &[pb::Row]) -> Vec<pb::Row> {
    lines
        .iter()
        .flat_map(|line| [row(&format!("{}/a", line.text)), row(&format!("{}/b", line.text))])
        .collect()
}

impl Default for Daemon {
    fn default() -> Self {
        Self {
            blocks: Vec::new(),
            seq: 0,
            log: Vec::new(),
            floor: 0,
            alt: None,
            cols: COLS,
            pending: Vec::new(),
            next_block: 0,
            stamp: 0,
            lost: false,
            window_limit: None,
            restarts: 0,
            announcements: 0,
            pending_cols: None,
        }
    }
}

impl Daemon {
    fn text(&mut self) -> pb::Row {
        self.stamp += 1;
        row(&format!("w{}", self.stamp))
    }

    /// Ends the delta being built, if it has ops.
    pub fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.seq += 1;
        let ops = std::mem::take(&mut self.pending);
        self.log.push(delta(self.seq, ops));
    }

    /// Delta `seq` as the subscriber gets it now: row counts at its width, and the rows of
    /// closed blocks laid out for it and stamped with it (contract C-1.4).
    pub fn delta(&self, seq: u64) -> pb::DocumentDelta {
        let mut delta = self.log[seq as usize - 1].clone();
        for op in &mut delta.ops {
            match &mut op.op {
                Some(Wire::BlockOpened(pb::BlockOpened { block: Some(info), .. }))
                | Some(Wire::BlockChanged(info)) => *info = at_width(info, self.cols),
                Some(Wire::Rows(rows)) if rows.cols == AT_SUBSCRIBER_WIDTH => {
                    // The rows of a block that closed. At a width that lays the closed
                    // block out as the open one was: a patch on the revision the
                    // subscriber's rows are of, with the subscriber's width. At a width
                    // that lays it out anew: a patch that stands alone.
                    rows.cols = self.cols;
                    if self.cols < NARROW {
                        rows.base_revision = rows.revision;
                        rows.first_row *= 2;
                        rows.row_count *= 2;
                        rows.rows = doubled_rows(&rows.rows);
                    }
                }
                _ => {}
            }
        }
        delta
    }

    /// Announces every closed block again: the same revisions, the row counts of the
    /// subscriber's width. What the daemon does when a subscriber's width changes, and on a
    /// replay for a subscriber whose counts are for another width (contract C-1.4).
    fn announce_closed(&mut self) {
        self.flush();
        let closed = self
            .blocks
            .iter()
            .filter(|block| block.info.lifecycle != pb::BlockLifecycle::Active as i32)
            .map(|block| changed(block.info.clone()));
        self.pending.extend(closed);
        self.announcements += 1;
        self.flush();
    }

    fn pick(&self, selector: usize) -> Option<usize> {
        (!self.blocks.is_empty()).then(|| selector % self.blocks.len())
    }

    /// Opens a block at position `at % (len + 1)`.
    pub fn open(&mut self, at: usize, rows: usize, kind: &str, is_active: bool, verified: bool) {
        let at = at % (self.blocks.len() + 1);
        let n = self.next_block;
        self.next_block += 1;
        let mut block = if is_active { active(n, rows as u64) } else { info(n, rows as u64) };
        block.kind = kind.to_owned();
        // After the loss no block of the document is reported as verified.
        let verified = verified && !self.lost;
        block.trust = if verified { pb::Trust::Verified } else { pb::Trust::Unverified } as i32;
        if kind == BlockKind::Command.id() {
            block.command = Some(pb::CommandMeta {
                command: Some(format!("cmd {n}")),
                cwd: None,
                started_ms: Some(n),
                ended_ms: None,
                exit_code: (!is_active).then_some(n as i32 % 3),
                exit_unknown: false,
            });
        }
        let after = at.checked_sub(1).map(|before| self.blocks[before].info.block_id.clone());
        let rows = (0..rows).map(|_| self.text()).collect();
        self.pending.push(op(Wire::BlockOpened(pb::BlockOpened {
            block: Some(block.clone()),
            after_block: after.unwrap_or_default(),
        })));
        self.blocks.insert(at, RefBlock { info: block, rows });
    }

    /// Changes rows of an active block and sends them: `grow` rows are appended, or `-grow`
    /// removed, and `rewrite` rows before the end are rewritten. `announce` adds a
    /// `block_changed` for the same revision before (1) or after (2) the rows. Closed blocks
    /// are immutable (spec §5.3) and are left alone.
    pub fn write(&mut self, block: usize, rewrite: usize, grow: i8, announce: u8, cursor: bool) {
        let Some(at) = self.pick(block) else { return };
        if self.blocks[at].info.lifecycle != pb::BlockLifecycle::Active as i32 {
            return;
        }
        let old = self.blocks[at].rows.len();
        let new = (old as i64 + i64::from(grow)).max(0) as usize;
        let first = old.min(new).saturating_sub(rewrite);
        let written: Vec<pb::Row> = (first..new).map(|_| self.text()).collect();
        let block = &mut self.blocks[at];
        block.rows.truncate(first);
        block.rows.extend(written.iter().cloned());
        let base_revision = block.info.revision;
        block.info.revision += 1;
        block.info.row_count = new as u64;
        let id = block.info.block_id.clone();
        block.info.cursor = cursor.then_some(pb::Cursor {
            col: (new % 7) as u32,
            row: new as u64,
            shape: pb::CursorShape::Bar as i32,
            visible: true,
            screen_first_row: None,
        });
        let rows = op(Wire::Rows(pb::RowsDelta {
            block_id: block.info.block_id.clone(),
            revision: block.info.revision,
            first_row: first as u64,
            rows: written,
            row_count: new as u64,
            cursor: block.info.cursor,
            base_revision,
            cols: 0,
        }));
        let announcement = changed(block.info.clone());
        if cursor {
            // The cursor is in one place: the block that gains it takes it from the others.
            // The view works that out by itself (the newest claim wins).
            for other in self.blocks.iter_mut().filter(|other| other.info.block_id != id) {
                other.info.cursor = None;
            }
        }
        match announce {
            1 => self.pending.extend([announcement, rows]),
            2 => self.pending.extend([rows, announcement]),
            _ => self.pending.push(rows),
        }
    }

    /// Lays a block out anew: every row changes and none is sent.
    pub fn reflow(&mut self, block: usize, rows: usize) {
        let Some(at) = self.pick(block) else { return };
        let rows: Vec<pb::Row> = (0..rows).map(|_| self.text()).collect();
        let block = &mut self.blocks[at];
        block.info.revision += 1;
        block.info.row_count = rows.len() as u64;
        block.rows = rows;
        block.info.cursor = None;
        self.pending.push(changed(block.info.clone()));
    }

    /// Finishes a block: metadata only.
    pub fn finish(&mut self, block: usize) {
        self.finish_pushing(block, 0, false);
    }

    /// Finishes a block as the publisher does (`console_mux::publish`, contract C-1.4).
    ///
    /// One delta says one thing about a block's rows: what this delta already said of them
    /// for the open block (PTY-width patches of [`Daemon::write`]) is taken back, and the
    /// closing says it instead, for the closed block's layout.
    ///
    /// - `push == 0`: the block is outside the subscriber's window. `block_changed` alone.
    /// - `push >= 1`: `block_changed` and one `rows` op, before it (`rows_first`) or after,
    ///   that covers the block from the first row this delta changed, and at least the last
    ///   `push - 1` lines (`push == 1`, nothing else changed: no row at all). What the op
    ///   looks like depends on the subscriber's width when the delta is sent
    ///   ([`Daemon::delta`]): while the closed block is laid out as the open one was, a
    ///   patch on the revision the subscriber's rows are of; otherwise a patch that stands
    ///   alone.
    ///
    /// Finishing a block that is closed already changes its metadata and pushes nothing: its
    /// rows are what they were.
    pub fn finish_pushing(&mut self, block: usize, push: usize, rows_first: bool) {
        let Some(at) = self.pick(block) else { return };
        let id = self.blocks[at].info.block_id.clone();
        let was_active = self.blocks[at].info.lifecycle == pb::BlockLifecycle::Active as i32;
        // What this delta said of the open block's rows: the revision they built on, and
        // the first row they changed.
        let mut earlier: Option<(u64, u64)> = None;
        let mut claimed = false;
        if was_active {
            self.pending.retain(|op| match &op.op {
                Some(Wire::Rows(rows)) if rows.block_id == id => {
                    let (base, first) = earlier.unwrap_or((rows.base_revision, rows.first_row));
                    earlier = Some((base, first.min(rows.first_row)));
                    claimed |= rows.cursor.is_some();
                    false
                }
                _ => true,
            });
        }
        if claimed {
            // An op taken back claimed the cursor for this block, which took it from the
            // block that had it. The publisher tells a block that loses the cursor with an
            // op without it: every other block is announced as it is, without the cursor.
            let others: Vec<pb::DocumentOp> = self
                .blocks
                .iter()
                .filter(|other| other.info.block_id != id)
                .map(|other| changed(other.info.clone()))
                .collect();
            self.pending.extend(others);
        }
        let block = &mut self.blocks[at];
        let held = block.info.revision;
        block.info.lifecycle = pb::BlockLifecycle::Finished as i32;
        block.info.revision += 1;
        block.info.updated_ms += 1;
        block.info.cursor = None;
        let announcement = changed(block.info.clone());
        let lines = block.rows.len();
        let (base, changed_from) = earlier.unwrap_or((held, lines as u64));
        let first = (changed_from as usize).min(lines.saturating_sub(push.saturating_sub(1)));
        let rows = op(Wire::Rows(pb::RowsDelta {
            block_id: id,
            revision: block.info.revision,
            first_row: first as u64,
            rows: block.rows[first..].to_vec(),
            row_count: lines as u64,
            cursor: None,
            base_revision: base,
            cols: AT_SUBSCRIBER_WIDTH,
        }));
        match (was_active && push > 0, rows_first) {
            (false, _) => self.pending.push(announcement),
            (true, true) => self.pending.extend([rows, announcement]),
            (true, false) => self.pending.extend([announcement, rows]),
        }
    }

    pub fn remove(&mut self, block: usize) {
        let Some(at) = self.pick(block) else { return };
        let block = self.blocks.remove(at);
        self.pending.push(op(Wire::BlockRemoved(block.info.block_id)));
    }

    pub fn scroll_to_top(&mut self, block: usize) {
        let Some(at) = self.pick(block) else { return };
        self.pending.push(op(Wire::ScrollBlockToTop(self.blocks[at].info.block_id.clone())));
    }

    /// Enters the alt screen (or redraws it) with `rows` rows, rewriting `changed` rows from
    /// `first % rows`; `rows == 0` leaves it.
    pub fn alt_screen(&mut self, rows: u32, first: u32, changed: u32) {
        if rows == 0 {
            self.alt = None;
            self.pending.push(op(Wire::AltScreen(pb::AltScreenDelta::default())));
            return;
        }
        let first = first % rows;
        let written: Vec<pb::Row> =
            (first..rows.min(first + changed)).map(|_| self.text()).collect();
        let alt = match &mut self.alt {
            Some(alt) if alt.rows == rows => alt,
            slot => slot.insert(AltScreenView {
                cols: COLS,
                rows,
                grid: vec![RowData::default(); rows as usize],
                cursor: None,
                revision: 0,
            }),
        };
        for (slot, row) in alt.grid.iter_mut().skip(first as usize).zip(&written) {
            *slot = data(row);
        }
        let cursor = pb::Cursor {
            col: first,
            row: u64::from(first),
            shape: 0,
            visible: true,
            screen_first_row: None,
        };
        alt.cursor = Some(wire::cursor(&cursor));
        self.pending.push(op(Wire::AltScreen(pb::AltScreenDelta {
            active: true,
            cols: COLS,
            rows,
            first_row: first,
            changed_rows: written,
            cursor: Some(cursor),
        })));
    }

    /// The session's verified channel can no longer be trusted: relabels every block, at
    /// its revision, and says so once in the stream (contract C-1.3). The engine reports the
    /// loss once; a second call does nothing.
    pub fn lose_verification(&mut self, reason: i32) {
        if self.lost {
            return;
        }
        self.lost = true;
        for block in &mut self.blocks {
            block.info.trust = pb::Trust::Unverified as i32;
        }
        self.pending.push(lost(reason));
    }

    /// An op a newer daemon might send: no body this build knows.
    pub fn unknown_op(&mut self) {
        self.pending.push(pb::DocumentOp { op: None });
    }

    /// The alt screen in full, as a snapshot's last page carries it.
    fn alt_screen_in_full(&self) -> Option<pb::AltScreenDelta> {
        let alt = self.alt.as_ref()?;
        let to_wire = |row: &RowData| pb::Row {
            text: row.text.clone(),
            runs: row
                .runs
                .iter()
                .map(|run| pb::StyleRun {
                    cells: u32::from(run.cells),
                    fg: Some(pb::Color { color: Some(pb::color::Color::Indexed(2)) }),
                    bg: None,
                    attrs: run.attrs,
                    hyperlink: run.hyperlink,
                })
                .collect(),
            soft_wrapped: row.soft_wrapped,
        };
        Some(pb::AltScreenDelta {
            active: true,
            cols: alt.cols,
            rows: alt.rows,
            first_row: 0,
            changed_rows: alt.grid.iter().map(to_wire).collect(),
            cursor: alt.cursor.map(|c| pb::Cursor {
                col: c.col,
                row: c.row,
                shape: 0,
                visible: c.visible,
                screen_first_row: None,
            }),
        })
    }

    /// Answers a subscribe request and takes note of the subscriber's width: a replay when
    /// the log reaches back to `last_seq` and no snapshot was asked for, otherwise a snapshot
    /// in pages of `per_page` blocks, started over [`Daemon::restarts`] times after its
    /// first page. Returns the responses and the sequence number after which the delta
    /// stream continues.
    ///
    /// A replay is followed by an announcement of every closed block only when the
    /// subscriber's counts are not for the width it subscribes with (`layout_cols`,
    /// contract C-1.4).
    pub fn subscribe(
        &mut self,
        request: &pb::DocumentSubscribeRequest,
        per_page: usize,
    ) -> (Vec<pb::DocumentSubscribeResponse>, u64) {
        // A new subscription has its width at once; a width change under way is void.
        self.cols = request.cols;
        self.pending_cols = None;
        let reachable = request.last_seq >= self.floor && request.last_seq <= self.seq;
        if reachable && !request.force_snapshot {
            if request.layout_cols != request.cols {
                self.announce_closed();
            }
            return (vec![replay(request.last_seq)], request.last_seq);
        }
        (self.snapshot_pages(per_page), self.seq)
    }

    /// The document as a snapshot for the subscriber's width, in pages of `per_page` blocks,
    /// started over [`Daemon::restarts`] times after its first page. What a subscribe
    /// request is answered with when it is not replayed, and what the publisher sends a live
    /// subscriber after an internal inconsistency (a resync, under the id of the original
    /// request, contract C-1.4); the deltas after [`Daemon::seq`] follow it.
    pub fn snapshot_pages(&self, per_page: usize) -> Vec<pb::DocumentSubscribeResponse> {
        let infos: Vec<pb::BlockInfo> =
            self.blocks.iter().map(|b| at_width(&b.info, self.cols)).collect();
        let total = infos.len() as u64;
        let mut pages: Vec<pb::DocumentSubscribeResponse> = infos
            .chunks(per_page.max(1))
            .enumerate()
            .map(|(number, blocks)| page(self.seq, number as u32, total, blocks.to_vec(), true))
            .collect();
        if pages.is_empty() {
            pages.push(page(self.seq, 0, 0, Vec::new(), true));
        }
        if let Some(last) = pages.last_mut() {
            last.more = false;
            last.alt_screen = self.alt_screen_in_full();
        }
        // Started over: the first page again, with `more` set as on a page that is not the
        // last, then the whole snapshot.
        let first =
            pb::DocumentSubscribeResponse { more: true, alt_screen: None, ..pages[0].clone() };
        let mut responses = vec![first; self.restarts as usize];
        responses.append(&mut pages);
        responses
    }

    /// Answers a window request (contract C-1.4) as the publisher does.
    ///
    /// The window in effect: a tail cut to [`Daemon::window_limit`] blocks; a range cut to
    /// its last `window_limit` blocks; the empty window for a range that names a block the
    /// document does not hold or whose ends are reversed.
    ///
    /// The width: the response confirms it at once, but it takes effect later, with
    /// [`Daemon::settle`] (the daemon debounces width changes). Until then the subscriber's
    /// deltas are for the width it had.
    pub fn set_window(
        &mut self,
        request: &pb::DocumentSetWindowRequest,
    ) -> pb::DocumentSetWindowResponse {
        let mut window = request.window.clone().unwrap_or_default();
        if window.follow_tail {
            window.tail_blocks = window.tail_blocks.min(self.window_limit.unwrap_or(u32::MAX));
        } else {
            let position = |id: &Vec<u8>| self.blocks.iter().position(|b| &b.info.block_id == id);
            window = match (position(&window.first_block), position(&window.last_block)) {
                (Some(first), Some(last)) if first <= last => {
                    let most = self.window_limit.map_or(usize::MAX, |limit| limit.max(1) as usize);
                    let first = first.max((last + 1).saturating_sub(most));
                    pb::ViewportWindow {
                        first_block: self.blocks[first].info.block_id.clone(),
                        ..window
                    }
                }
                _ => pb::ViewportWindow::default(),
            };
        }
        self.pending_cols = (request.cols != self.cols).then_some(request.cols);
        pb::DocumentSetWindowResponse { window: Some(window), cols: request.cols }
    }

    /// The debounce is over: a width a window request asked for takes effect, and every
    /// closed block is announced again with its row count at that width.
    pub fn settle(&mut self) {
        if let Some(cols) = self.pending_cols.take() {
            self.cols = cols;
            self.announce_closed();
        }
    }

    /// The rows of `block` as a subscriber of `cols` columns sees them.
    pub fn rows_at(&self, block: &RefBlock, cols: u32) -> Vec<pb::Row> {
        if !doubled(&block.info, cols) {
            return block.rows.clone();
        }
        doubled_rows(&block.rows)
    }

    /// Answers a row request from the block's current state, at the request's width.
    ///
    /// As the publisher does (`console_mux::publish::Publisher::fetch_rows`), only at the
    /// width the subscriber has, or, for an open block, at a width it asked for that has not
    /// taken effect yet. A closed block's rows at such a width wait for [`Daemon::settle`]
    /// there, and a fetch at a width the subscriber has not asked for is refused: this
    /// daemon answers at once or not at all, so both fail (`None`), and the view asks again.
    pub fn rows(&self, request: &pb::BlockRowsRequest) -> Option<pb::BlockRowsResponse> {
        let block = self.blocks.iter().find(|b| b.info.block_id == request.block_id)?;
        let closed = block.info.lifecycle != pb::BlockLifecycle::Active as i32;
        if request.cols != self.cols && (closed || self.pending_cols != Some(request.cols)) {
            return None;
        }
        let rows = self.rows_at(block, request.cols);
        let count = rows.len() as u64;
        let first = request.first_row.min(count);
        let end = request.first_row.saturating_add(u64::from(request.max_rows)).min(count);
        Some(pb::BlockRowsResponse {
            revision: block.info.revision,
            row_count: count,
            first_row: request.first_row,
            rows: rows[first as usize..end.max(first) as usize].to_vec(),
        })
    }
}

/// Delivers every delta the daemon has produced after `sent`, in order.
pub(super) fn deliver(view: &mut DocumentView, daemon: &Daemon, sent: &mut u64) {
    while *sent < daemon.seq {
        *sent += 1;
        view.apply_delta(&daemon.delta(*sent)).expect("a correct daemon's delta");
    }
}

/// Lets a view and the reference daemon talk until nothing is under way: runs a frame,
/// answers every request of the frame, in order, and delivers the daemon's deltas, until a
/// frame asks for nothing and no delta is left. `sent` is the last delta delivered.
pub(super) fn converse(view: &mut DocumentView, daemon: &mut Daemon, sent: &mut u64) {
    for _ in 0..32 {
        let requests = view.frame(T0, 0).requests;
        if requests.is_empty() && *sent == daemon.seq && daemon.pending_cols.is_none() {
            return;
        }
        // A width asked for in an earlier round takes effect now, after what was sent
        // meanwhile.
        daemon.settle();
        for request in requests {
            match request {
                Request::Subscribe(request) => {
                    let (responses, resume) = daemon.subscribe(&request, 8);
                    for response in &responses {
                        view.apply_subscribe(response).expect("a correct daemon's response");
                    }
                    *sent = resume;
                }
                Request::SetWindow(request) => {
                    let response = daemon.set_window(&request);
                    view.apply_window_response(&request, &response)
                        .expect("a correct daemon's window response");
                }
                Request::FetchRows(request) => match daemon.rows(&request) {
                    Some(response) => {
                        view.apply_rows(T0, &request, &response).expect("a correct daemon's rows");
                    }
                    None => view.fetch_failed(T0, &request),
                },
            }
        }
        deliver(view, daemon, sent);
    }
    panic!("the view and the daemon never came to rest");
}

/// Asserts that `view` shows exactly the daemon's document: the same blocks in the same
/// order with the same metadata, and no row that differs from the daemon's rows at the
/// view's width.
///
/// A width change reaches the daemon with the next request, and the daemon does not send
/// metadata again for it: until the view has fetched a closed block's rows or received a
/// snapshot, the row count it holds for that block is the old width's. `exact_counts` is
/// false while that may be the case.
pub(super) fn assert_matches(view: &DocumentView, daemon: &Daemon, exact_counts: bool) {
    view.validate().unwrap();
    assert_heights_fresh(view);
    assert_eq!(view.last_seq(), daemon.seq, "sequence number");
    let ids: Vec<BlockId> =
        daemon.blocks.iter().map(|b| BlockId::from_bytes(&b.info.block_id).unwrap()).collect();
    assert_eq!(order(view), ids, "block order");
    assert_eq!(view.block_count(), ids.len());
    for (id, reference) in ids.iter().zip(&daemon.blocks) {
        let held = view.block(*id).expect("the block is in the view");
        let mut expected = wire::block_view(&at_width(&reference.info, view.cols())).unwrap();
        if !exact_counts && expected.lifecycle.is_closed() {
            expected.row_count = held.row_count;
        }
        assert_eq!(held, &expected, "metadata of {id}");
        let rows = daemon.rows_at(reference, view.cols());
        let count = rows.len() as u64;
        for (number, row) in rows.iter().enumerate() {
            if let Some(loaded) = view.row(*id, number as u64) {
                assert_eq!(loaded, &data(row), "row {number} of {id}");
            }
        }
        for beyond in count..count + 20 {
            assert_eq!(view.row(*id, beyond), None, "row {beyond} of {id} is past the end");
        }
    }
    // The revision is the view's own count of what changed on its screen.
    let screen = |alt: &AltScreenView| (alt.cols, alt.rows, alt.grid.clone(), alt.cursor);
    assert_eq!(view.alt_screen().map(screen), daemon.alt.as_ref().map(screen), "alt screen");
}

/// The layout key the tests use for a width and a row height.
pub(super) fn key_for(cols: u32, row_height: u64) -> LayoutKey {
    LayoutKey { width_cols: cols, metrics: row_height }
}
