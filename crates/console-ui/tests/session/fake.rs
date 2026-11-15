//! A scripted daemon and transport for the session view's tests: it keeps a block list with
//! rows, emits the deltas a session would, and answers the view's requests the way contract
//! C-1.2 says (`crates/console-protocol/proto/console/v1/session.proto`).

use std::cell::RefCell;
use std::rc::Rc;

use console_domain::{BlockId, BlockKind, DocumentId};
use console_protocol::pb;
use console_render::document::Request;
use console_ui::session::{SessionMessage, SessionRequest, SessionTransport};
use pb::document_op::Op;

/// When the commands of the scripted sessions started, in milliseconds since the epoch.
pub const STARTED_MS: u64 = 1_700_000_000_000;

/// A deterministic, distinct block id for every `n`.
pub fn bid(n: u64) -> BlockId {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70; // UUID version 7
    bytes[8..].copy_from_slice(&n.to_be_bytes());
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    BlockId::from_bytes(&bytes).expect("a well-formed UUIDv7")
}

/// The document every scripted session shows.
pub fn document() -> DocumentId {
    let mut bytes = bid(0xD0C).to_bytes();
    bytes[0] = 0xD0;
    DocumentId::from_bytes(&bytes).expect("a well-formed UUIDv7")
}

/// The transport of the tests: it records every request, in order.
#[derive(Clone, Default)]
pub struct Outbox(Rc<RefCell<Vec<SessionRequest>>>);

impl SessionTransport for Outbox {
    fn send(&mut self, request: SessionRequest) {
        self.0.borrow_mut().push(request);
    }
}

impl Outbox {
    /// Every request sent so far.
    pub fn all(&self) -> Vec<SessionRequest> {
        self.0.borrow().clone()
    }

    /// The requests from position `from` on.
    pub fn since(&self, from: usize) -> Vec<SessionRequest> {
        self.0.borrow()[from..].to_vec()
    }
}

/// A row of plain text in the default style.
pub fn row(text: &str) -> pb::Row {
    pb::Row {
        text: text.to_owned(),
        runs: vec![pb::StyleRun {
            cells: text.chars().count() as u32,
            fg: None,
            bg: None,
            attrs: 0,
            hyperlink: 0,
        }],
        soft_wrapped: false,
    }
}

/// One block of the scripted daemon.
#[derive(Debug, Clone)]
pub struct Block {
    pub info: pb::BlockInfo,
    /// The rows of the block. When this is shorter than `info.row_count`, the missing rows
    /// are generated: row `r` of block `n` reads `b{n} r{r}`.
    pub rows: Vec<pb::Row>,
    /// The `n` of [`bid`].
    pub n: u64,
}

impl Block {
    /// A finished, verified block `bid(n)` of `kind` at revision 1 with these rows.
    pub fn new(n: u64, kind: BlockKind, rows: &[&str]) -> Self {
        Self::of_kind(n, kind.id(), rows)
    }

    /// The same, for any kind id.
    pub fn of_kind(n: u64, kind: &str, rows: &[&str]) -> Self {
        Self {
            info: pb::BlockInfo {
                block_id: bid(n).to_bytes().to_vec(),
                parent_id: Vec::new(),
                kind: kind.to_owned(),
                schema_version: 1,
                trust: pb::Trust::Verified as i32,
                lifecycle: pb::BlockLifecycle::Finished as i32,
                created_ms: STARTED_MS + n,
                updated_ms: STARTED_MS + n,
                revision: 1,
                line_count: rows.len() as u64,
                row_count: rows.len() as u64,
                command: None,
                cursor: None,
                fallback_text: None,
            },
            rows: rows.iter().map(|text| row(text)).collect(),
            n,
        }
    }

    /// A prompt line.
    pub fn prompt(n: u64, text: &str) -> Self {
        Self::new(n, BlockKind::Prompt, &[text])
    }

    /// The output region of a command, or output on its own.
    pub fn output(n: u64, rows: &[&str]) -> Self {
        Self::new(n, BlockKind::TerminalOutput, rows)
    }

    /// A terminal-output block of `rows` generated rows.
    pub fn generated(n: u64, rows: u64) -> Self {
        let mut block = Self::new(n, BlockKind::TerminalOutput, &[]);
        block.info.line_count = rows;
        block.info.row_count = rows;
        block
    }

    /// A verified command that ran for two seconds and exited with 0.
    pub fn command(n: u64, command: &str, rows: &[&str]) -> Self {
        let mut block = Self::new(n, BlockKind::Command, rows);
        block.info.command = Some(pb::CommandMeta {
            command: Some(command.to_owned()),
            cwd: None,
            started_ms: Some(STARTED_MS),
            ended_ms: Some(STARTED_MS + 2_000),
            exit_code: Some(0),
            exit_unknown: false,
        });
        block
    }

    /// A command that is still running; it started at [`STARTED_MS`].
    pub fn running(n: u64, command: &str, rows: &[&str]) -> Self {
        let mut block = Self::command(n, command, rows);
        block.info.lifecycle = pb::BlockLifecycle::Active as i32;
        if let Some(meta) = &mut block.info.command {
            meta.ended_ms = None;
            meta.exit_code = None;
        }
        block
    }

    pub fn with(mut self, change: impl FnOnce(&mut pb::BlockInfo)) -> Self {
        change(&mut self.info);
        self
    }

    pub fn id(&self) -> BlockId {
        bid(self.n)
    }

    /// Row `index` of the block: stored, or generated.
    fn row(&self, index: u64) -> pb::Row {
        self.rows
            .get(index as usize)
            .cloned()
            .unwrap_or_else(|| row(&format!("b{} r{index}", self.n)))
    }
}

fn op(op: Op) -> pb::DocumentOp {
    pb::DocumentOp { op: Some(op) }
}

/// The scripted daemon: the truth the view is a projection of.
#[derive(Debug, Clone)]
pub struct Daemon {
    pub document: DocumentId,
    /// Sequence number of the last delta emitted.
    pub seq: u64,
    pub blocks: Vec<Block>,
    /// The alt screen in full, while one is active.
    pub alt: Option<pb::AltScreenDelta>,
}

impl Daemon {
    pub fn new() -> Self {
        Self { document: document(), seq: 0, blocks: Vec::new(), alt: None }
    }

    /// A daemon whose document holds `blocks` already.
    pub fn with(blocks: Vec<Block>) -> Self {
        Self { blocks, ..Self::new() }
    }

    fn document_bytes(&self) -> Vec<u8> {
        self.document.to_bytes().to_vec()
    }

    pub fn block(&self, id: BlockId) -> &Block {
        self.blocks.iter().find(|block| block.id() == id).expect("the block is in the document")
    }

    fn block_mut(&mut self, id: BlockId) -> &mut Block {
        self.blocks.iter_mut().find(|block| block.id() == id).expect("the block is in the document")
    }

    /// The complete block list in one page, with the alt screen.
    pub fn snapshot(&self) -> SessionMessage {
        SessionMessage::Subscribed(pb::DocumentSubscribeResponse {
            snapshot: true,
            resume_seq: self.seq,
            blocks: self.blocks.iter().map(|block| block.info.clone()).collect(),
            more: false,
            alt_screen: self.alt.clone(),
            page: 0,
            total_blocks: self.blocks.len() as u64,
        })
    }

    /// "Nothing was missed": the deltas after `seq` follow.
    pub fn replay(&self) -> SessionMessage {
        SessionMessage::Subscribed(pb::DocumentSubscribeResponse {
            snapshot: false,
            resume_seq: self.seq,
            blocks: Vec::new(),
            more: false,
            alt_screen: None,
            page: 0,
            total_blocks: 0,
        })
    }

    /// The next delta of the stream, holding `ops`.
    pub fn delta(&mut self, ops: Vec<pb::DocumentOp>) -> SessionMessage {
        self.seq += 1;
        SessionMessage::Delta(pb::DocumentDelta {
            document_id: self.document_bytes(),
            seq: self.seq,
            ops,
        })
    }

    /// Opens `block` at the end of the document and sends its rows with it.
    pub fn open(&mut self, block: Block) -> SessionMessage {
        let after = self.blocks.last().map(|last| last.info.block_id.clone()).unwrap_or_default();
        let mut ops = vec![op(Op::BlockOpened(pb::BlockOpened {
            block: Some(block.info.clone()),
            after_block: after,
        }))];
        if !block.rows.is_empty() {
            ops.push(op(Op::Rows(pb::RowsDelta {
                block_id: block.info.block_id.clone(),
                revision: block.info.revision,
                first_row: 0,
                rows: block.rows.clone(),
                row_count: block.info.row_count,
                cursor: block.info.cursor,
                base_revision: block.info.revision,
                cols: 0,
            })));
        }
        self.blocks.push(block);
        self.delta(ops)
    }

    /// Appends rows to a block, as output does: one revision later, with the cursor after
    /// the last row when `cursor` says so.
    pub fn append(
        &mut self,
        id: BlockId,
        texts: &[&str],
        cursor: Option<pb::Cursor>,
    ) -> SessionMessage {
        let block = self.block_mut(id);
        let first_row = block.info.row_count;
        let base_revision = block.info.revision;
        let rows: Vec<pb::Row> = texts.iter().map(|text| row(text)).collect();
        block.rows.extend(rows.iter().cloned());
        block.info.revision += 1;
        block.info.row_count += rows.len() as u64;
        block.info.line_count = block.info.row_count;
        block.info.cursor = cursor;
        let rows_op = op(Op::Rows(pb::RowsDelta {
            block_id: block.info.block_id.clone(),
            revision: block.info.revision,
            first_row,
            rows,
            row_count: block.info.row_count,
            cursor,
            base_revision,
            cols: 0,
        }));
        self.delta(vec![rows_op])
    }

    /// Changes a block's metadata, one revision later (`block_changed`).
    pub fn change(
        &mut self,
        id: BlockId,
        change: impl FnOnce(&mut pb::BlockInfo),
    ) -> SessionMessage {
        let block = self.block_mut(id);
        change(&mut block.info);
        block.info.revision += 1;
        let info = block.info.clone();
        self.delta(vec![op(Op::BlockChanged(info))])
    }

    /// Ends a running command with `exit_code`, `seconds` after it started.
    pub fn finish(&mut self, id: BlockId, exit_code: i32, seconds: u64) -> SessionMessage {
        self.change(id, |info| {
            info.lifecycle = pb::BlockLifecycle::Finished as i32;
            info.cursor = None;
            if let Some(meta) = &mut info.command {
                meta.ended_ms = Some(STARTED_MS + seconds * 1000);
                meta.exit_code = Some(exit_code);
            }
        })
    }

    /// Removes a block, as a clear-history action does.
    pub fn remove(&mut self, id: BlockId) -> SessionMessage {
        self.blocks.retain(|block| block.id() != id);
        self.delta(vec![op(Op::BlockRemoved(id.to_bytes().to_vec()))])
    }

    /// The session's verified channel is lost (contract C-1.3): every block is unverified
    /// from this delta on, closed ones included, **at its revision**. A snapshot taken
    /// later carries the downgraded trust.
    pub fn lose_verification(&mut self) -> SessionMessage {
        for block in &mut self.blocks {
            block.info.trust = pb::Trust::Unverified as i32;
        }
        self.delta(vec![op(Op::VerificationLost(pb::VerificationLost {
            reason: pb::VerificationLostReason::ConflictingHello as i32,
        }))])
    }

    /// `clear` at the prompt: the view scrolls so that the block is at the top.
    pub fn scroll_to_top(&mut self, id: BlockId) -> SessionMessage {
        self.delta(vec![op(Op::ScrollBlockToTop(id.to_bytes().to_vec()))])
    }

    /// Enters the alt screen, or redraws it: `texts` are its rows from the top.
    pub fn alt_screen(
        &mut self,
        cols: u32,
        rows: u32,
        texts: &[&str],
        cursor: Option<pb::Cursor>,
    ) -> SessionMessage {
        let screen = pb::AltScreenDelta {
            active: true,
            cols,
            rows,
            first_row: 0,
            changed_rows: texts.iter().map(|text| row(text)).collect(),
            cursor,
        };
        self.alt = Some(screen.clone());
        self.delta(vec![op(Op::AltScreen(screen))])
    }

    /// Leaves the alt screen.
    pub fn alt_screen_off(&mut self) -> SessionMessage {
        self.alt = None;
        let off = pb::AltScreenDelta {
            active: false,
            cols: 0,
            rows: 0,
            first_row: 0,
            changed_rows: Vec::new(),
            cursor: None,
        };
        self.delta(vec![op(Op::AltScreen(off))])
    }

    /// The rows a `BlockRowsRequest` asks for, as the daemon would answer now.
    pub fn rows(&self, request: &pb::BlockRowsRequest) -> SessionMessage {
        let id = BlockId::from_bytes(&request.block_id).expect("the view asks with a valid id");
        let block = self.block(id);
        let end =
            request.first_row.saturating_add(u64::from(request.max_rows)).min(block.info.row_count);
        SessionMessage::Rows {
            request: request.clone(),
            response: pb::BlockRowsResponse {
                revision: block.info.revision,
                row_count: block.info.row_count,
                first_row: request.first_row,
                rows: (request.first_row..end).map(|index| block.row(index)).collect(),
            },
        }
    }

    /// The answer to a window request (contract C-1.4): this daemon grants the window and
    /// the width asked for.
    pub fn window(&self, request: &pb::DocumentSetWindowRequest) -> pb::DocumentSetWindowResponse {
        pb::DocumentSetWindowResponse { window: request.window.clone(), cols: request.cols }
    }

    /// The answer to a request, if it has one: a snapshot (or "nothing missed") for a
    /// subscribe request, rows for a row request. A window request is answered by
    /// [`Daemon::window`].
    pub fn answer(&self, request: &SessionRequest) -> Option<SessionMessage> {
        match request {
            SessionRequest::Document(Request::Subscribe(subscribe)) => {
                let in_step = subscribe.last_seq == self.seq && self.seq > 0;
                Some(if in_step && !subscribe.force_snapshot {
                    self.replay()
                } else {
                    self.snapshot()
                })
            }
            SessionRequest::Document(Request::FetchRows(fetch)) => Some(self.rows(fetch)),
            SessionRequest::Document(Request::SetWindow(_))
            | SessionRequest::Input(_)
            | SessionRequest::Resize { .. }
            | SessionRequest::Action { .. } => None,
        }
    }
}

/// A cursor at `(col, row)` of a block's row space: a visible block cursor.
pub fn cursor(col: u32, row: u64) -> pb::Cursor {
    pb::Cursor {
        col,
        row,
        shape: pb::CursorShape::Block as i32,
        visible: true,
        screen_first_row: None,
    }
}
