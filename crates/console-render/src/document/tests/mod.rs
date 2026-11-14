//! Tests of the document model, and the helpers they share: message builders and a small
//! reference daemon.

mod apply;
mod cache;
mod frames;
mod props;
mod sequence;

use console_domain::{BlockId, BlockKind, DocumentId};
use console_protocol::pb;
use pb::document_op::Op as Wire;

use super::*;
use crate::testutil::{KEY, bid};

/// Layout units per row in every test.
pub(super) const ROW: u64 = 10;
/// The width every test starts with.
pub(super) const COLS: u32 = 80;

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

pub(super) fn rows_op(
    n: u64,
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
    }))
}

pub(super) fn scroll_top(n: u64) -> pb::DocumentOp {
    op(Wire::ScrollBlockToTop(id_bytes(n)))
}

pub(super) fn delta(seq: u64, ops: Vec<pb::DocumentOp>) -> pb::DocumentDelta {
    pb::DocumentDelta { document_id: doc().to_bytes().to_vec(), seq, ops }
}

pub(super) fn snapshot(
    resume_seq: u64,
    blocks: Vec<pb::BlockInfo>,
) -> pb::DocumentSubscribeResponse {
    pb::DocumentSubscribeResponse { snapshot: true, resume_seq, blocks, more: false }
}

pub(super) fn replay(resume_seq: u64) -> pb::DocumentSubscribeResponse {
    pb::DocumentSubscribeResponse { snapshot: false, resume_seq, blocks: Vec::new(), more: false }
}

/// A view subscribed by a snapshot of `blocks` at sequence number `seq`.
pub(super) fn subscribed(seq: u64, blocks: Vec<pb::BlockInfo>) -> DocumentView {
    let mut view = view();
    view.apply_subscribe(&snapshot(seq, blocks)).unwrap();
    view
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
        let requests = fetches(&view.frame(0).requests);
        if requests.is_empty() {
            return answered;
        }
        for request in requests {
            let id = BlockId::from_bytes(&request.block_id).unwrap();
            let &(n, count) = blocks.iter().find(|(n, _)| bid(*n) == id).expect("a known block");
            view.apply_rows(&request, &answer(n, 1, count, &request)).unwrap();
            answered += 1;
        }
    }
    panic!("the view never stopped asking for rows");
}

// ---- a reference daemon -----------------------------------------------------------------

/// One block as the daemon holds it.
#[derive(Debug, Clone)]
pub(super) struct RefBlock {
    pub info: pb::BlockInfo,
    pub rows: Vec<pb::Row>,
    pub cursor: Option<pb::Cursor>,
}

/// A daemon-side document: the block list, the delta log, and how far back the log reaches.
/// It follows the row rule of the module documentation: a `rows` op lists every row that
/// changed since the previous one, and a change it does not list (a reflow) is announced by
/// a `block_changed` in a delta that carries no rows for that block.
#[derive(Debug, Default)]
pub(super) struct Daemon {
    pub blocks: Vec<RefBlock>,
    /// Sequence number of the last delta.
    pub seq: u64,
    /// Every delta ever produced; `log[i].seq == i + 1`.
    pub log: Vec<pb::DocumentDelta>,
    /// Deltas at or below this sequence number have been pruned: a subscriber that is
    /// further behind gets a snapshot.
    pub floor: u64,
    pub alt: Option<AltScreenView>,
    /// Ops of the delta being built.
    pending: Vec<pb::DocumentOp>,
    /// Blocks whose rows the delta being built invalidates.
    invalidated: Vec<Vec<u8>>,
    next_block: u64,
    /// Makes the text of every written row unique.
    stamp: u64,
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
        self.invalidated.clear();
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
        self.blocks.insert(at, RefBlock { info: block, rows, cursor: None });
    }

    /// Changes rows of a block and sends them: `grow` rows are appended, or `-grow` removed,
    /// and `rewrite` rows before the end are rewritten. `announce` adds a `block_changed`
    /// for the same revision before (1) or after (2) the rows.
    pub fn write(&mut self, block: usize, rewrite: usize, grow: i8, announce: u8, cursor: bool) {
        let Some(at) = self.pick(block) else { return };
        if self.invalidated.contains(&self.blocks[at].info.block_id) {
            // Rows for a block must not share a delta with its invalidation.
            self.flush();
        }
        let old = self.blocks[at].rows.len();
        let new = (old as i64 + i64::from(grow)).max(0) as usize;
        let first = old.min(new).saturating_sub(rewrite);
        let written: Vec<pb::Row> = (first..new).map(|_| self.text()).collect();
        let block = &mut self.blocks[at];
        block.rows.truncate(first);
        block.rows.extend(written.iter().cloned());
        block.info.revision += 1;
        block.info.row_count = new as u64;
        block.cursor = cursor.then_some(pb::Cursor {
            col: (new % 7) as u32,
            row: new as u64,
            shape: pb::CursorShape::Bar as i32,
            visible: true,
        });
        let rows = op(Wire::Rows(pb::RowsDelta {
            block_id: block.info.block_id.clone(),
            revision: block.info.revision,
            first_row: first as u64,
            rows: written,
            row_count: new as u64,
            cursor: block.cursor,
        }));
        let announcement = changed(block.info.clone());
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
        block.cursor = None;
        self.invalidated.push(block.info.block_id.clone());
        self.pending.push(changed(block.info.clone()));
    }

    /// Finishes a block: metadata only.
    pub fn finish(&mut self, block: usize) {
        let Some(at) = self.pick(block) else { return };
        let block = &mut self.blocks[at];
        block.info.lifecycle = pb::BlockLifecycle::Finished as i32;
        block.info.revision += 1;
        block.info.updated_ms += 1;
        block.cursor = None;
        self.invalidated.push(block.info.block_id.clone());
        self.pending.push(changed(block.info.clone()));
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
            }),
        };
        for (slot, row) in alt.grid.iter_mut().skip(first as usize).zip(&written) {
            *slot = wire::row(row);
        }
        let cursor = pb::Cursor { col: first, row: u64::from(first), shape: 0, visible: true };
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

    /// An op a newer daemon might send: no body this build knows.
    pub fn unknown_op(&mut self) {
        self.pending.push(pb::DocumentOp { op: None });
    }

    /// Answers a subscribe request: a replay when the log reaches back to `last_seq`,
    /// otherwise a snapshot in pages of `page` blocks. Returns the responses and the sequence
    /// number after which the delta stream continues.
    pub fn subscribe(
        &self,
        request: &pb::DocumentSubscribeRequest,
        page: usize,
    ) -> (Vec<pb::DocumentSubscribeResponse>, u64) {
        if request.last_seq >= self.floor && request.last_seq <= self.seq {
            return (vec![replay(request.last_seq)], request.last_seq);
        }
        let infos: Vec<pb::BlockInfo> = self.blocks.iter().map(|b| b.info.clone()).collect();
        let mut pages: Vec<pb::DocumentSubscribeResponse> = infos
            .chunks(page.max(1))
            .map(|blocks| pb::DocumentSubscribeResponse {
                snapshot: true,
                resume_seq: self.seq,
                blocks: blocks.to_vec(),
                more: true,
            })
            .collect();
        match pages.last_mut() {
            Some(last) => last.more = false,
            None => pages.push(snapshot(self.seq, Vec::new())),
        }
        (pages, self.seq)
    }

    /// Answers a row request from the block's current state.
    pub fn rows(&self, request: &pb::BlockRowsRequest) -> Option<pb::BlockRowsResponse> {
        let block = self.blocks.iter().find(|b| b.info.block_id == request.block_id)?;
        let count = block.rows.len() as u64;
        let first = request.first_row.min(count);
        let end = (first + u64::from(request.max_rows)).min(count);
        Some(pb::BlockRowsResponse {
            revision: block.info.revision,
            row_count: count,
            first_row: first,
            rows: block.rows[first as usize..end as usize].to_vec(),
        })
    }
}

/// Asserts that `view` shows exactly the daemon's document: the same blocks in the same
/// order with the same metadata, and no row that differs from the daemon's.
pub(super) fn assert_matches(view: &DocumentView, daemon: &Daemon) {
    view.validate().unwrap();
    assert_eq!(view.last_seq(), daemon.seq, "sequence number");
    let ids: Vec<BlockId> =
        daemon.blocks.iter().map(|b| BlockId::from_bytes(&b.info.block_id).unwrap()).collect();
    assert_eq!(order(view), ids, "block order");
    assert_eq!(view.block_count(), ids.len());
    for (id, reference) in ids.iter().zip(&daemon.blocks) {
        let expected = wire::block_view(&reference.info).unwrap();
        assert_eq!(view.block(*id), Some(&expected), "metadata of {id}");
        let count = reference.rows.len() as u64;
        for (number, row) in reference.rows.iter().enumerate() {
            if let Some(loaded) = view.row(*id, number as u64) {
                assert_eq!(loaded, &wire::row(row), "row {number} of {id}");
            }
        }
        for beyond in count..count + 20 {
            assert_eq!(view.row(*id, beyond), None, "row {beyond} of {id} is past the end");
        }
        if let Some(cursor) = view.cursor(*id) {
            assert_eq!(Some(cursor), reference.cursor.as_ref().map(wire::cursor), "cursor of {id}");
        }
    }
}
