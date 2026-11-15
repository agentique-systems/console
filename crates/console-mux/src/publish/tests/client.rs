//! The oracle: a `console_render::document::DocumentView` behind a queue that stands for its
//! connection. Everything the publisher sends is applied in order; the view must take all of
//! it and end up with the source's state.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use console_domain::{BlockId, DocumentId, Timestamp, Trust};
use console_protocol::pb;
use console_protocol::pb::server_frame::Body;
use console_render::LayoutKey;
use console_render::document::{
    ColorData, CursorData, CursorShapeData, DeltaOutcome, DocumentView, Request, RowData, RunData,
    SyncState, ViewLimits,
};
use console_terminal::{Attrs, Color, CursorShape, CursorState, MAX_COLS, Row};
use prost::Message;

use crate::publish::{DocumentSource, Outbound, Publisher, SubscriberId};

/// Height of the viewport in rows (the row height is 1).
pub(super) const VIEWPORT_ROWS: u64 = 12;
const OVERDRAW: u64 = 3;

pub(super) struct Client {
    pub id: SubscriberId,
    pub view: DocumentView,
    /// Its connection: what the publisher sent and the view has not applied.
    pub queue: VecDeque<Outbound>,
    /// Row requests awaiting their response, by request id.
    pub fetches: HashMap<u64, pb::BlockRowsRequest>,
    next_request: u64,
    clock: Duration,
    /// The connection does not drain: nothing is applied.
    pub stalled: bool,
    /// Deltas applied, by sequence number.
    pub applied: Vec<u64>,
    /// Every delta that arrived, applied or not.
    pub deltas: Vec<pb::DocumentDelta>,
    pub pages: u32,
    /// Snapshots it was sent the first page of: one per subscribe request that was answered
    /// with a snapshot, and one more for each time the publisher started one over.
    pub snapshots: u32,
    /// Row responses in the order they arrived, with the block's revision in the view then.
    pub responses: Vec<(pb::BlockRowsRequest, pb::BlockRowsResponse, Option<u64>)>,
    pub errors: u32,
    /// What contract C-1.4 asks of a client and `DocumentView` does not do yet (it sends
    /// `layout_cols: 0` and ignores `RowsDelta.cols`); this wrapper does it for the view.
    ///
    /// The width the view's row counts of closed blocks are for: the width its last snapshot
    /// was asked at, as long as it has not been resized since; 0 when that is not known.
    layout_cols: u32,
    /// The width of the last subscribe request.
    asked_cols: u32,
    /// The view was resized since that request was sent.
    resized: bool,
    /// `rows` ops discarded because they were laid out for another width than the view's.
    pub discarded_rows: u32,
    /// The last `DocumentSetWindowResponse`.
    pub window_in_effect: Option<pb::DocumentSetWindowResponse>,
    /// The blocks that hold the cursor by what the stream said in so many words: an op with
    /// a cursor claims it, an op without one gives it up. Never more than one after a delta
    /// (contract C-1.2): the view would hide a second claim ("newest claim wins").
    cursors: HashSet<Vec<u8>>,
    /// The same for the snapshot that is being received.
    snapshot_cursors: HashSet<Vec<u8>>,
}

fn body_bytes(body: &Body) -> usize {
    8 + match body {
        Body::DocumentDelta(delta) => delta.encoded_len(),
        Body::DocumentSubscribe(page) => page.encoded_len(),
        Body::BlockRows(rows) => rows.encoded_len(),
        Body::Error(error) => error.encoded_len(),
        _ => 0,
    }
}

impl Client {
    pub(super) fn new(id: u64, document: DocumentId, cols: u32) -> Self {
        Self::with_limits(
            id,
            document,
            cols,
            ViewLimits { fetch_chunk_rows: 8, ..ViewLimits::default() },
        )
    }

    pub(super) fn with_limits(
        id: u64,
        document: DocumentId,
        cols: u32,
        limits: ViewLimits,
    ) -> Self {
        let key = LayoutKey { width_cols: cols, metrics: 1 };
        let mut view = DocumentView::new(document, cols, 1, key, limits);
        view.set_viewport_height(VIEWPORT_ROWS);
        Self {
            id: SubscriberId(id),
            view,
            queue: VecDeque::new(),
            fetches: HashMap::new(),
            next_request: id * 1_000_000,
            clock: Duration::ZERO,
            stalled: false,
            applied: Vec::new(),
            deltas: Vec::new(),
            pages: 0,
            snapshots: 0,
            responses: Vec::new(),
            errors: 0,
            layout_cols: 0,
            asked_cols: 0,
            resized: false,
            discarded_rows: 0,
            window_in_effect: None,
            cursors: HashSet::new(),
            snapshot_cursors: HashSet::new(),
        }
    }

    /// A new connection: what was in flight is gone, and the publisher sees a new subscriber.
    pub(super) fn reconnect(&mut self, publisher: &mut Publisher, id: u64) {
        // The connection is gone: nobody reads the answers to what was waiting.
        publisher.unsubscribe(self.id, &mut Vec::new());
        self.id = SubscriberId(id);
        self.queue.clear();
        self.fetches.clear();
        self.view.connection_reset();
        self.stalled = false;
    }

    pub(super) fn set_cols(&mut self, cols: u32) {
        if cols != self.view.cols() {
            // Its row counts are for the old width until the publisher has re-announced
            // them, and it cannot tell when that is done.
            self.layout_cols = 0;
            self.resized = true;
        }
        self.view.set_layout(cols, 1, LayoutKey { width_cols: cols, metrics: 1 });
    }

    pub(super) fn queued_bytes(&self) -> usize {
        self.queue.iter().map(|message| body_bytes(message.body())).sum()
    }

    /// Takes this client's messages out of `out`, in order, and reports its queue.
    pub(super) fn take(&mut self, publisher: &mut Publisher, out: &mut Vec<Outbound>) {
        let mut rest = Vec::with_capacity(out.len());
        for message in out.drain(..) {
            if message.subscriber() == self.id {
                self.queue.push_back(message);
            } else {
                rest.push(message);
            }
        }
        *out = rest;
        publisher.set_backlog(self.id, self.queued_bytes());
    }

    /// Draws a frame and sends its requests. Returns how many it made.
    pub(super) fn frame(
        &mut self,
        publisher: &mut Publisher,
        source: &mut dyn DocumentSource,
        now: Timestamp,
        out: &mut Vec<Outbound>,
    ) -> usize {
        // Far enough apart that a fetch that brought nothing may be repeated.
        self.clock += Duration::from_secs(60);
        let requests = self.view.frame(self.clock, OVERDRAW).requests;
        for request in &requests {
            self.next_request += 1;
            let id = self.next_request;
            match request {
                Request::Subscribe(request) => {
                    let request = pb::DocumentSubscribeRequest {
                        layout_cols: self.layout_cols,
                        ..request.clone()
                    };
                    self.asked_cols = request.cols;
                    self.resized = false;
                    publisher
                        .subscribe(source, self.id, id, &request, now, out)
                        .expect("the view's subscribe request is valid");
                }
                Request::SetWindow(request) => {
                    publisher
                        .set_window(source, self.id, id, request, now, out)
                        .expect("the view's window request is valid");
                }
                Request::FetchRows(request) => {
                    match publisher.fetch_rows(source, self.id, id, request, now, out) {
                        Ok(()) => {
                            self.fetches.insert(id, request.clone());
                        }
                        Err(_) => {
                            self.errors += 1;
                            self.view.fetch_failed(self.clock, request);
                        }
                    }
                }
            }
        }
        self.take(publisher, out);
        requests.len()
    }

    /// What one `BlockInfo` says about the cursor. A block that is not active never holds it.
    fn note_info(cursors: &mut HashSet<Vec<u8>>, info: &pb::BlockInfo) {
        if info.cursor.is_some() {
            assert_eq!(
                info.lifecycle,
                pb::BlockLifecycle::Active as i32,
                "a closed block is published with the cursor"
            );
            cursors.insert(info.block_id.clone());
        } else {
            cursors.remove(&info.block_id);
        }
    }

    /// Follows the cursor through the ops of one delta. When everything has been applied,
    /// exactly the block that holds the cursor has claimed it and not given it up: every
    /// block that lost it got an op that says so (`assert_converged` checks it). The view
    /// alone would not show a claim that was never withdrawn: its newest claim wins.
    fn note_cursors<'a>(&mut self, ops: impl Iterator<Item = &'a pb::document_op::Op>) {
        use pb::document_op::Op;
        for op in ops {
            match op {
                Op::BlockOpened(opened) => {
                    if let Some(info) = &opened.block {
                        Self::note_info(&mut self.cursors, info);
                    }
                }
                Op::BlockChanged(info) => Self::note_info(&mut self.cursors, info),
                Op::Rows(rows) if rows.cursor.is_some() => {
                    self.cursors.insert(rows.block_id.clone());
                }
                Op::Rows(rows) => {
                    self.cursors.remove(&rows.block_id);
                }
                Op::BlockRemoved(block) => {
                    self.cursors.remove(block);
                }
                Op::AltScreen(_) | Op::ScrollBlockToTop(_) | Op::VerificationLost(_) => {}
            }
        }
    }

    /// What the client of contract C-1.4 does with the `rows` ops of a delta, and what a
    /// publisher owes it (the rules are those of `console_render::document` as work package
    /// M1-20 states them; the view on this branch does not apply them itself yet):
    ///
    /// * A block is laid out at one width: the client's own when it is closed, the PTY's
    ///   (`cols` 0 on the wire) while it is active. **The lifecycle that counts is the one the
    ///   block has when the whole delta has been applied**, wherever in the delta the op
    ///   stands. Rows for another width are discarded, and the client fetches.
    /// * So the publisher never sends PTY-width rows for a block that the same delta closes
    ///   (or that is closed), nor width-stamped rows for an active block: the rows of a block
    ///   that closes arrive laid out for the subscriber, with its `block_changed`, and the
    ///   block is never blank for a frame. Asserted here.
    /// * Rows a client may discard carry nothing else it needs: a closed block's rows carry
    ///   no cursor, and they are never the only op that announces a revision. Asserted here.
    /// * An op without rows names `first_row == row_count`: it cannot be read as replacing
    ///   rows. Asserted here.
    ///
    /// Returns the delta without the ops a client discards.
    fn judge_rows(&self, delta: &pb::DocumentDelta) -> pb::DocumentDelta {
        use pb::document_op::Op;
        let active = pb::BlockLifecycle::Active as i32;
        let own = u32::from(effective_cols(self.view.cols()));
        // Closed or not, and at which revision, by what this delta says of a block.
        let mut said: HashMap<&[u8], (bool, u64)> = HashMap::new();
        for op in delta.ops.iter().filter_map(|op| op.op.as_ref()) {
            let info = match op {
                Op::BlockOpened(opened) => opened.block.as_ref(),
                Op::BlockChanged(info) => Some(info),
                _ => None,
            };
            if let Some(info) = info {
                said.insert(&info.block_id, (info.lifecycle != active, info.revision));
            }
        }
        let mut checked = delta.clone();
        checked.ops.retain(|op| {
            let Some(Op::Rows(rows)) = &op.op else { return true };
            assert!(
                !rows.rows.is_empty() || rows.first_row == rows.row_count,
                "an op without rows that names rows {}..{}",
                rows.first_row,
                rows.row_count
            );
            let held = BlockId::from_bytes(&rows.block_id).ok().and_then(|id| self.view.block(id));
            let before = held.map(|block| (block.lifecycle.is_closed(), block.revision));
            let Some((closed, _)) = said.get(rows.block_id.as_slice()).copied().or(before) else {
                // A block the client does not hold: the view counts the op and goes on.
                return true;
            };
            assert_eq!(
                rows.cols != 0,
                closed,
                "rows laid out for width {} for a block that is {} after its delta",
                rows.cols,
                if closed { "closed" } else { "active" }
            );
            if !closed {
                return true;
            }
            assert!(rows.cursor.is_none(), "rows of a closed block with the cursor");
            // A client that discards these rows is still told the block's revision.
            let known = before.is_some_and(|(_, revision)| revision == rows.revision)
                || said.get(rows.block_id.as_slice()).is_some_and(|said| said.1 == rows.revision);
            assert!(known, "rows for one width are the only op that announces a revision");
            rows.cols == own
        });
        checked
    }

    /// Applies up to `most` queued messages in order. Panics on anything the view refuses.
    pub(super) fn deliver(&mut self, publisher: &mut Publisher, most: usize) -> usize {
        let mut applied = 0;
        while applied < most && !self.stalled {
            let Some(message) = self.queue.pop_front() else { break };
            applied += 1;
            self.apply(message);
        }
        publisher.set_backlog(self.id, self.queued_bytes());
        applied
    }

    fn apply(&mut self, message: Outbound) {
        if std::env::var_os("PUBLISH_TRACE").is_some() {
            // For a failing case: what the client is sent, in order.
            eprintln!("{:?} <- {}", self.id, trace(&message));
        }
        match message {
            Outbound::Stream { body: Body::DocumentDelta(delta), .. } => {
                let checked = self.judge_rows(&delta);
                self.discarded_rows += (delta.ops.len() - checked.ops.len()) as u32;
                // Every delta is the next one and is applied: never refused, no gap, no
                // duplicate.
                match self.view.apply_delta(&checked) {
                    Ok(DeltaOutcome::Applied) => self.applied.push(delta.seq),
                    other => panic!("delta {} of {:?}: {other:?}", delta.seq, self.id),
                }
                // Only what was applied counts: nothing may depend on rows that a client
                // discards for their width.
                self.note_cursors(checked.ops.iter().filter_map(|op| op.op.as_ref()));
                self.deltas.push(delta);
            }
            Outbound::Reply { body: Body::DocumentSubscribe(page), .. } => {
                self.pages += 1;
                if page.snapshot && page.page == 0 {
                    self.snapshots += 1;
                }
                if page.snapshot && page.page == 0 {
                    self.snapshot_cursors.clear();
                }
                for info in &page.blocks {
                    Self::note_info(&mut self.snapshot_cursors, info);
                }
                if page.snapshot && !page.more {
                    self.cursors = std::mem::take(&mut self.snapshot_cursors);
                    assert!(
                        self.cursors.len() <= 1,
                        "a snapshot with {} cursors",
                        self.cursors.len()
                    );
                }
                self.view.apply_subscribe(&page).expect("a subscribe response the view accepts");
                if page.snapshot && !page.more {
                    // Every row count it holds is now for the width it asked at, unless it
                    // was resized meanwhile: then it cannot tell.
                    self.layout_cols = if self.resized { 0 } else { self.asked_cols };
                }
            }
            Outbound::Reply { request_id, body: Body::BlockRows(rows), .. } => {
                if let Some(request) = self.fetches.remove(&request_id) {
                    let block = BlockId::from_bytes(&request.block_id).ok();
                    let revision =
                        block.and_then(|block| self.view.block(block)).map(|view| view.revision);
                    if let (Some(revision), true) = (revision, self.view.is_live()) {
                        // The ordering rule of contract C-1.2: the response finds the block
                        // at its revision.
                        assert_eq!(rows.revision, revision, "a row response out of place");
                    }
                    self.view
                        .apply_rows(self.clock, &request, &rows)
                        .expect("a row response the view accepts");
                    self.responses.push((request, rows, revision));
                }
            }
            Outbound::Reply { request_id, body: Body::Error(_), .. } => {
                self.errors += 1;
                if let Some(request) = self.fetches.remove(&request_id) {
                    self.view.fetch_failed(self.clock, &request);
                }
            }
            Outbound::Reply { body: Body::DocumentSetWindow(response), .. } => {
                self.window_in_effect = Some(response);
            }
            other => panic!("unexpected message {other:?}"),
        }
        assert!(
            !matches!(self.view.sync_state(), SyncState::Failed { .. }),
            "the view gave up: {:?}",
            self.view.sync_state()
        );
        let stats = self.view.stats();
        assert_eq!(stats.rejected_messages, 0, "{stats:?}");
        assert_eq!(stats.stale_ops, 0, "an op with an outdated revision");
        assert_eq!((stats.duplicate_deltas, stats.gaps), (0, 0));
        // Once verification was withdrawn, nothing the publisher sends says `Verified`
        // (contract C-1.3): the view never has to correct a label.
        assert_eq!(stats.trust_clamped, 0, "a block was published as verified after the loss");
    }
}

fn color(color: Color) -> ColorData {
    match color {
        Color::Default => ColorData::Default,
        Color::Indexed(index) => ColorData::Indexed(index),
        Color::Rgb(r, g, b) => ColorData::Rgb(r, g, b),
    }
}

/// What the view must hold for a source row; written without the publisher's conversion.
pub(super) fn expected_row(row: &Row) -> RowData {
    let bit = |flags: &[Attrs], bit: u32, attrs: Attrs| {
        if flags.iter().any(|flag| attrs.contains(*flag)) { bit } else { 0 }
    };
    RowData {
        text: row.text.clone(),
        runs: row
            .runs
            .iter()
            .map(|run| {
                let attrs = run.style.attrs;
                let underlines = [
                    Attrs::UNDERLINE,
                    Attrs::DOUBLE_UNDERLINE,
                    Attrs::CURLY_UNDERLINE,
                    Attrs::DOTTED_UNDERLINE,
                    Attrs::DASHED_UNDERLINE,
                ];
                RunData {
                    cells: run.cells,
                    fg: color(run.style.fg),
                    bg: color(run.style.bg),
                    attrs: bit(&[Attrs::BOLD], 1, attrs)
                        | bit(&[Attrs::ITALIC], 2, attrs)
                        | bit(&underlines, 4, attrs)
                        | bit(&[Attrs::STRIKEOUT], 8, attrs)
                        | bit(&[Attrs::INVERSE], 16, attrs)
                        | bit(&[Attrs::DIM], 32, attrs)
                        | bit(&[Attrs::HIDDEN], 64, attrs),
                    hyperlink: 0,
                }
            })
            .collect(),
        soft_wrapped: row.wrapped,
    }
}

fn expected_cursor(row: u64, state: &CursorState) -> CursorData {
    CursorData {
        col: u32::from(state.col),
        row,
        shape: match state.shape {
            CursorShape::Block => CursorShapeData::Block,
            CursorShape::Bar => CursorShapeData::Bar,
            CursorShape::Underline => CursorShapeData::Underline,
        },
        visible: state.visible,
    }
}

/// The width the publisher lays closed blocks out at for a client `cols` wide.
pub(super) fn effective_cols(cols: u32) -> u16 {
    u16::try_from(cols).unwrap_or(u16::MAX).min(MAX_COLS)
}

/// Asserts that the view holds the source's state: the block list with its metadata, row
/// counts in the view's row space, the cursor, the alt screen, and for every row the view
/// has in memory the source's row. `lost`: verification was withdrawn, so every block must be
/// unverified. The source must not be in a synchronized update.
pub(super) fn assert_converged(client: &Client, source: &mut dyn DocumentSource, lost: bool) {
    let view = &client.view;
    let who = client.id;
    assert!(view.is_live(), "{who:?} is {:?}", view.sync_state());
    assert!(!source.synchronized_update(), "compare outside a synchronized update");
    let pty = source.pty_size().0;
    let cols = effective_cols(view.cols());
    assert_eq!(view.block_count(), source.block_count(), "{who:?}: number of blocks");
    let cursor = source.cursor();
    for position in 0..source.block_count() {
        let id = source.block_id_at(position).expect("a block");
        let facts = source.block(id).expect("its metadata");
        let block = view.block_at(position).unwrap_or_else(|| panic!("{who:?}: block {position}"));
        let at = format!("{who:?}, block {position}");
        assert_eq!(block.id, id, "{at}");
        assert_eq!(block.parent, facts.parent, "{at}");
        assert_eq!(block.kind, Some(facts.kind), "{at}");
        assert_eq!(block.lifecycle, facts.lifecycle, "{at}");
        let trust = if lost { Trust::Unverified } else { facts.trust };
        assert_eq!(block.trust, trust, "{at}");
        assert_eq!(block.created_at, facts.created_at, "{at}");
        assert_eq!(block.command.as_deref(), facts.command.as_ref(), "{at}");
        assert!(!block.unreadable && !block.truncated.any(), "{at}");
        let closed = facts.lifecycle.is_closed();
        let space = if closed { cols } else { pty };
        let row_count = source.row_count(id, space).expect("a row count");
        assert_eq!(block.row_count, row_count, "{at}: rows at {space} columns");
        if closed {
            // An open block inside the window is kept up to date with `rows` ops, which
            // carry neither of these.
            assert_eq!(block.revision, facts.revision << 20, "{at}");
            assert_eq!(block.line_count, facts.line_count, "{at}");
            assert_eq!(block.updated_at, facts.updated_at, "{at}");
        }
        let holds = cursor.filter(|(holder, ..)| *holder == id);
        assert_eq!(
            block.cursor,
            holds.map(|(_, row, state)| expected_cursor(row, &state)),
            "{at}: cursor"
        );
        // No row in memory is stale, on screen or not.
        let rows = source.rows(id, space, 0, u32::MAX).expect("rows");
        assert_eq!(rows.len() as u64, row_count, "{at}");
        for (row, expected) in rows.iter().enumerate() {
            if let Some(held) = view.row(id, row as u64) {
                assert_eq!(held, &expected_row(expected), "{at}, row {row} at {space} columns");
            }
        }
        assert_eq!(view.row(id, row_count), None, "{at}: a row past the end");
    }
    assert_eq!(view.cursor_block(), cursor.map(|(holder, ..)| holder), "{who:?}: cursor block");
    // And by what the stream said in so many words: no block that lost the cursor was left
    // claiming it (contract C-1.2), whether or not the view would show that.
    let claimed: Vec<&Vec<u8>> = client.cursors.iter().collect();
    let holder = cursor.map(|(holder, ..)| holder.to_bytes().to_vec());
    assert_eq!(claimed, holder.iter().collect::<Vec<_>>(), "{who:?}: blocks that claim the cursor");
    match (view.alt_screen(), source.alt_screen()) {
        (None, None) => {}
        (Some(held), Some(alt)) => {
            assert_eq!((held.cols, held.rows), (u32::from(alt.cols), alt.rows.len() as u32));
            let expected: Vec<RowData> = alt.rows.iter().map(expected_row).collect();
            assert_eq!(held.grid, expected, "{who:?}: alt screen rows");
            let cursor = alt.cursor.map(|state| expected_cursor(u64::from(state.row), &state));
            assert_eq!(held.cursor, cursor, "{who:?}: alt screen cursor");
        }
        (held, alt) => {
            panic!("{who:?}: alt screen {:?}, source {:?}", held.is_some(), alt.is_some())
        }
    }
}

/// Asserts that the last frame's visible rows are all in memory. Call it after
/// [`assert_converged`], when nothing is in flight.
pub(super) fn assert_visible_rows_loaded(client: &mut Client) {
    let who = client.id;
    client.clock += Duration::from_secs(60);
    let plan = client.view.frame(client.clock, OVERDRAW);
    assert!(plan.requests.is_empty(), "{who:?} still asks for {:?}", plan.requests);
    for block in &plan.visible {
        let wanted =
            (block.rows.end - block.rows.start) + (block.tail_rows.end - block.tail_rows.start);
        assert_eq!(
            block.loaded.len() as u64,
            wanted,
            "{who:?}: block {} shows rows {:?} and {:?}",
            block.index,
            block.rows,
            block.tail_rows
        );
    }
}

/// One line for a message: what it is, which blocks it names (the last two bytes of each
/// id), their revisions, row counts, and whether they carry the cursor. No content.
fn trace(message: &Outbound) -> String {
    use pb::document_op::Op;
    let id = |bytes: &[u8]| {
        bytes.iter().rev().take(2).rev().map(|byte| format!("{byte:02x}")).collect::<String>()
    };
    let info = |info: &pb::BlockInfo| {
        format!(
            "{}(rev {} rows {} life {}{})",
            id(&info.block_id),
            info.revision,
            info.row_count,
            info.lifecycle,
            if info.cursor.is_some() { " CURSOR" } else { "" }
        )
    };
    match message.body() {
        Body::DocumentDelta(delta) => {
            let ops: Vec<String> = delta
                .ops
                .iter()
                .filter_map(|op| op.op.as_ref())
                .map(|op| match op {
                    Op::BlockOpened(opened) => {
                        format!("opened {}", opened.block.as_ref().map(info).unwrap_or_default())
                    }
                    Op::BlockChanged(changed) => format!("changed {}", info(changed)),
                    Op::BlockRemoved(block) => format!("removed {}", id(block)),
                    Op::Rows(rows) => format!(
                        "rows {}(base {} rev {} first {} +{} of {} cols {}{})",
                        id(&rows.block_id),
                        rows.base_revision,
                        rows.revision,
                        rows.first_row,
                        rows.rows.len(),
                        rows.row_count,
                        rows.cols,
                        if rows.cursor.is_some() { " CURSOR" } else { "" }
                    ),
                    Op::AltScreen(alt) => {
                        format!("alt(active {} +{})", alt.active, alt.changed_rows.len())
                    }
                    Op::ScrollBlockToTop(block) => format!("scroll {}", id(block)),
                    Op::VerificationLost(_) => "lost".to_owned(),
                })
                .collect();
            format!("delta {}: {}", delta.seq, ops.join(", "))
        }
        Body::DocumentSubscribe(page) => format!(
            "page {} of snapshot {} resume {} more {}: {}",
            page.page,
            page.snapshot,
            page.resume_seq,
            page.more,
            page.blocks.iter().map(info).collect::<Vec<_>>().join(", ")
        ),
        Body::BlockRows(rows) => {
            format!(
                "rows response rev {} +{} of {}",
                rows.revision,
                rows.rows.len(),
                rows.row_count
            )
        }
        Body::DocumentSetWindow(_) => "window response".to_owned(),
        Body::Error(error) => format!("error {}", error.code),
        _ => "other".to_owned(),
    }
}
