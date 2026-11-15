//! A scripted [`DocumentSource`]: blocks of plain logical lines that wrap at any width, with
//! the change hints of the engine's contract and counters of what was read.

use std::cell::Cell;
use std::collections::HashMap;

use console_blocks::engine::{EngineEvent, EventKind, VerificationLoss};
use console_domain::{BlockId, BlockKind, BlockLifecycle, CommandMeta, ExitInfo, Timestamp, Trust};
use console_terminal::{CursorShape, CursorState, Row, Style, StyleRun};

use crate::publish::{AltScreenFacts, BlockFacts, DocumentSource, SourceCursor};

pub(super) fn plain_row(text: &str, wrapped: bool) -> Row {
    let cells = text.chars().count() as u16;
    let runs = if text.is_empty() {
        Vec::new()
    } else {
        vec![StyleRun {
            start: 0,
            len: text.len() as u32,
            cells,
            wide: false,
            style: Style::default(),
        }]
    };
    Row { text: text.to_owned(), runs, wrapped }
}

/// Lays `lines` out `cols` wide: each line takes at least one row.
pub(super) fn wrap(lines: &[String], cols: u16) -> Vec<Row> {
    let cols = usize::from(cols.max(1));
    let mut rows = Vec::new();
    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            rows.push(plain_row("", false));
            continue;
        }
        let pieces: Vec<String> = chars.chunks(cols).map(|c| c.iter().collect()).collect();
        let last = pieces.len() - 1;
        for (at, piece) in pieces.iter().enumerate() {
            rows.push(plain_row(piece, at < last));
        }
    }
    rows
}

/// Number of rows [`wrap`] produces, without producing them.
pub(super) fn row_count(lines: &[String], cols: u16) -> u64 {
    let cols = usize::from(cols.max(1));
    lines.iter().map(|line| line.chars().count().div_ceil(cols).max(1) as u64).sum()
}

#[derive(Debug, Clone)]
pub(super) struct FakeBlock {
    pub facts: BlockFacts,
    pub lines: Vec<String>,
}

#[derive(Debug)]
pub(super) struct FakeSource {
    pub blocks: Vec<FakeBlock>,
    index: HashMap<BlockId, usize>,
    pub pty: (u16, u16),
    pub cursor: Option<SourceCursor>,
    pub alt: Option<AltScreenFacts>,
    pub sync: bool,
    /// Events since the last [`take`](Self::take).
    pub events: Vec<EngineEvent>,
    revision: u64,
    pub now: Timestamp,
    /// Calls into the source, and rows it handed out.
    pub calls: Cell<u64>,
    pub rows_read: Cell<u64>,
}

impl FakeSource {
    pub(super) fn new(cols: u16, rows: u16) -> Self {
        Self {
            blocks: Vec::new(),
            index: HashMap::new(),
            pty: (cols, rows),
            cursor: None,
            alt: None,
            sync: false,
            events: Vec::new(),
            revision: 0,
            now: Timestamp(1_000),
            calls: Cell::new(0),
            rows_read: Cell::new(0),
        }
    }

    fn emit(&mut self, kind: EventKind) {
        self.revision += 1;
        self.events.push(EngineEvent { revision: self.revision, kind });
    }

    /// The events since the last call, as the worker would pass them on.
    pub(super) fn take(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.events)
    }

    fn at(&self, id: BlockId) -> usize {
        self.index[&id]
    }

    pub(super) fn get(&self, id: BlockId) -> &FakeBlock {
        &self.blocks[self.at(id)]
    }

    fn touch(&mut self, id: BlockId) {
        let at = self.at(id);
        let facts = &mut self.blocks[at].facts;
        facts.revision += 1;
        facts.updated_at = self.now;
    }

    pub(super) fn ids(&self) -> Vec<BlockId> {
        self.blocks.iter().map(|block| block.facts.id).collect()
    }

    /// Adds a block without an event: the document as it was before the publisher looked.
    pub(super) fn seed(&mut self, kind: BlockKind, lines: &[&str], closed: bool) -> BlockId {
        let id = BlockId::new();
        let lifecycle = if closed { BlockLifecycle::Finished } else { BlockLifecycle::Active };
        self.index.insert(id, self.blocks.len());
        self.blocks.push(FakeBlock {
            facts: BlockFacts {
                id,
                parent: None,
                kind,
                schema_version: 1,
                trust: Trust::Unverified,
                lifecycle,
                created_at: self.now,
                updated_at: self.now,
                revision: u64::from(closed),
                line_count: lines.len() as u64,
                command: (kind == BlockKind::Command).then(CommandMeta::default),
            },
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        });
        id
    }

    pub(super) fn open(&mut self, kind: BlockKind, parent: Option<BlockId>) -> BlockId {
        let id = self.seed(kind, &[], false);
        let at = self.at(id);
        self.blocks[at].facts.parent = parent;
        self.emit(EventKind::BlockOpened { id, kind, parent, trust: Trust::Unverified });
        id
    }

    /// Appends lines to an open block.
    pub(super) fn print(&mut self, id: BlockId, lines: &[&str]) {
        let first_row = wrap(&self.get(id).lines, self.pty.0).len() as u64;
        let at = self.at(id);
        self.blocks[at].lines.extend(lines.iter().map(|line| (*line).to_owned()));
        self.blocks[at].facts.line_count = self.blocks[at].lines.len() as u64;
        self.touch(id);
        let total = wrap(&self.get(id).lines, self.pty.0).len() as u64;
        self.emit(EventKind::RowsChanged { block: id, first_row, row_count: total - first_row });
    }

    /// Replaces the lines of an open block from line `from` on.
    pub(super) fn rewrite(&mut self, id: BlockId, from: usize, lines: &[&str]) {
        let at = self.at(id);
        self.blocks[at].lines.truncate(from);
        let first_row = wrap(&self.blocks[at].lines, self.pty.0).len() as u64;
        self.blocks[at].lines.extend(lines.iter().map(|line| (*line).to_owned()));
        self.blocks[at].facts.line_count = self.blocks[at].lines.len() as u64;
        self.touch(id);
        let total = wrap(&self.get(id).lines, self.pty.0).len() as u64;
        self.emit(EventKind::RowsChanged { block: id, first_row, row_count: total - first_row });
    }

    pub(super) fn set_command(&mut self, id: BlockId, text: &str) {
        let at = self.at(id);
        self.blocks[at].facts.command =
            Some(CommandMeta { command: Some(text.to_owned()), ..CommandMeta::default() });
        self.touch(id);
        self.emit(EventKind::BlockMetaChanged { id });
    }

    pub(super) fn close(&mut self, id: BlockId) {
        let at = self.at(id);
        let now = self.now;
        let facts = &mut self.blocks[at].facts;
        facts.lifecycle = BlockLifecycle::Finished;
        if let Some(command) = &mut facts.command {
            command.exit = Some(ExitInfo::Code(0));
            command.ended_at = Some(now);
        }
        self.touch(id);
        if self.cursor.is_some_and(|cursor| cursor.block == id) {
            self.cursor = None;
        }
        self.emit(EventKind::BlockClosed { id, lifecycle: BlockLifecycle::Finished });
    }

    /// The PTY was resized: every open block is laid out anew, without touching it.
    pub(super) fn resize(&mut self, cols: u16, rows: u16) {
        self.pty = (cols, rows);
        let open: Vec<BlockId> = self
            .blocks
            .iter()
            .filter(|block| !block.facts.lifecycle.is_closed())
            .map(|block| block.facts.id)
            .collect();
        for id in open {
            let total = wrap(&self.get(id).lines, cols).len() as u64;
            self.emit(EventKind::RowsChanged { block: id, first_row: 0, row_count: total });
        }
        if let Some(alt) = &mut self.alt {
            alt.cols = cols;
            alt.rows.resize(usize::from(rows), Row::default());
            self.emit(EventKind::AltScreenRowsChanged { first_row: 0, count: rows });
        }
    }

    /// Removes a block, as an eviction does. The caller tells the publisher.
    pub(super) fn remove(&mut self, id: BlockId) {
        self.remove_many(&[id]);
    }

    /// Removes blocks in one pass over the document, whatever their number.
    pub(super) fn remove_many(&mut self, ids: &[BlockId]) {
        let gone: std::collections::HashSet<BlockId> = ids.iter().copied().collect();
        self.blocks.retain(|block| !gone.contains(&block.facts.id));
        self.index = self
            .blocks
            .iter()
            .enumerate()
            .map(|(position, block)| (block.facts.id, position))
            .collect();
    }

    /// Puts the cursor on block row `row` of `id`, at the bottom of a screen as tall as the
    /// PTY (or on the block's row `row` of a screen that begins at the block's first row).
    pub(super) fn cursor_at(&mut self, id: BlockId, row: u64, col: u16) {
        let on_screen = row.min(u64::from(self.pty.1.saturating_sub(1)));
        let state = CursorState {
            // At most the PTY's height, which fits `u16`.
            row: u16::try_from(on_screen).unwrap_or(u16::MAX),
            col,
            visible: true,
            shape: CursorShape::Bar,
            ..Default::default()
        };
        let screen_first_row = Some(row - on_screen);
        self.cursor = Some(SourceCursor { block: id, row, screen_first_row, state });
    }

    pub(super) fn enter_alt(&mut self, lines: &[&str]) {
        self.cursor = None;
        self.alt = Some(AltScreenFacts {
            cols: self.pty.0,
            rows: Vec::new(),
            cursor: Some(CursorState { visible: true, ..Default::default() }),
        });
        self.emit(EventKind::AltScreen { active: true });
        self.draw_alt(lines);
    }

    pub(super) fn draw_alt(&mut self, lines: &[&str]) {
        let height = usize::from(self.pty.1);
        let mut rows: Vec<Row> = lines.iter().map(|line| plain_row(line, false)).collect();
        rows.resize(height, Row::default());
        if let Some(alt) = &mut self.alt {
            alt.rows = rows;
        }
        self.emit(EventKind::AltScreenRowsChanged { first_row: 0, count: self.pty.1 });
    }

    pub(super) fn leave_alt(&mut self) {
        self.alt = None;
        self.emit(EventKind::AltScreen { active: false });
    }

    /// The verifier was revoked: one event, and every label stays.
    pub(super) fn revoke_verification(&mut self) {
        self.emit(EventKind::VerificationLost { reason: VerificationLoss::Revoked });
    }

    /// Verification is withdrawn: every block is relabelled, and one event says so.
    pub(super) fn lose_verification(&mut self) {
        for block in &mut self.blocks {
            block.facts.trust = Trust::Unverified;
        }
        self.emit(EventKind::VerificationLost { reason: VerificationLoss::ConflictingHello });
    }

    pub(super) fn verify(&mut self, id: BlockId) {
        let at = self.at(id);
        self.blocks[at].facts.trust = Trust::Verified;
    }
}

impl DocumentSource for FakeSource {
    fn block_count(&self) -> usize {
        self.blocks.len()
    }

    fn block_id_at(&self, position: usize) -> Option<BlockId> {
        self.calls.set(self.calls.get() + 1);
        self.blocks.get(position).map(|block| block.facts.id)
    }

    fn position_of(&self, id: BlockId) -> Option<usize> {
        self.calls.set(self.calls.get() + 1);
        self.index.get(&id).copied()
    }

    fn block_lifecycle(&self, id: BlockId) -> Option<BlockLifecycle> {
        self.calls.set(self.calls.get() + 1);
        self.index.get(&id).map(|at| self.blocks[*at].facts.lifecycle)
    }

    fn block(&self, id: BlockId) -> Option<BlockFacts> {
        self.calls.set(self.calls.get() + 1);
        self.index.get(&id).map(|at| self.blocks[*at].facts.clone())
    }

    fn rows(&mut self, id: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        self.calls.set(self.calls.get() + 1);
        let block = &self.blocks[*self.index.get(&id)?];
        let cols = if block.facts.lifecycle.is_closed() { cols } else { self.pty.0 };
        let rows: Vec<Row> = wrap(&block.lines, cols)
            .into_iter()
            .skip(usize::try_from(first).unwrap_or(usize::MAX))
            .take(max as usize)
            .collect();
        self.rows_read.set(self.rows_read.get() + rows.len() as u64);
        Some(rows)
    }

    fn row_count(&mut self, id: BlockId, cols: u16) -> Option<u64> {
        self.calls.set(self.calls.get() + 1);
        let block = &self.blocks[*self.index.get(&id)?];
        let cols = if block.facts.lifecycle.is_closed() { cols } else { self.pty.0 };
        Some(row_count(&block.lines, cols))
    }

    fn cursor(&mut self) -> Option<SourceCursor> {
        self.calls.set(self.calls.get() + 1);
        self.cursor
    }

    fn alt_screen(&self) -> Option<AltScreenFacts> {
        self.calls.set(self.calls.get() + 1);
        self.alt.clone()
    }

    fn pty_size(&self) -> (u16, u16) {
        self.pty
    }

    fn synchronized_update(&self) -> bool {
        self.sync
    }
}
