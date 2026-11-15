//! Building one subscriber's `DocumentDelta` for one sequence number: from the log's record,
//! the document as it is now, and what the subscriber's window, width, and backlog allow.

use console_domain::BlockId;
use console_protocol::pb;
use console_protocol::pb::document_op::Op;

use super::log::LogOp;
use super::publisher::{Batch, Change, Publisher, Tail};
use super::source::DocumentSource;
use super::sub::Subscriber;
use super::types::{Outbound, SubscriberId};
use super::wire::{self, SizedRow};

/// The delta being built, and what it may still take.
struct Draft {
    ops: Vec<pb::DocumentOp>,
    rows_left: u32,
    bytes_left: usize,
    /// The subscriber is slow: no row payloads (spec §6.4).
    slow: bool,
    /// Positions of the subscriber's window, both included.
    window: Option<(usize, usize)>,
}

impl Draft {
    fn push(&mut self, op: Op, bytes: usize) {
        self.bytes_left = self.bytes_left.saturating_sub(bytes);
        self.ops.push(pb::DocumentOp { op: Some(op) });
    }

    /// Whether `block` is inside the subscriber's window.
    fn holds(&self, source: &dyn DocumentSource, block: BlockId) -> bool {
        match (self.window, source.position_of(block)) {
            (Some((first, last)), Some(position)) => (first..=last).contains(&position),
            _ => false,
        }
    }
}

/// A block's rows as one subscriber is sent them.
#[derive(Debug, Clone, Copy)]
struct Layout {
    block: BlockId,
    /// The width the rows are read at: the PTY's for an open block, the subscriber's for a
    /// closed one.
    cols: u16,
    /// What `RowsDelta.cols` says (contract C-1.4): 0 for the PTY width, else `cols`. A
    /// client whose width for the block is another one discards the rows.
    stamp: u32,
    row_count: u64,
    revision: u64,
    open: bool,
}

impl Publisher {
    fn layout(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &Subscriber,
        block: BlockId,
    ) -> Option<Layout> {
        let (cols, row_count, revision, open) = self.space(source, sub.cols, block)?;
        let stamp = if open { 0 } else { u32::from(cols) };
        Some(Layout { block, cols, stamp, row_count, revision, open })
    }

    /// Builds and sends the delta of `seq` for one subscriber. `fresh` holds the changes of
    /// the call that produced `seq`, when this is that call: only then can rows be patched,
    /// because only then are the change hints about the rows the subscriber holds. A record
    /// read later says what changed, not how.
    pub(super) fn send_delta(
        &mut self,
        source: &mut dyn DocumentSource,
        id: SubscriberId,
        sub: &mut Subscriber,
        seq: u64,
        fresh: Option<&Batch>,
        out: &mut Vec<Outbound>,
    ) {
        let record = self.log.get(seq).map(<[LogOp]>::to_vec).unwrap_or_default();
        if let Some(listed) = &mut sub.listed {
            // What it is told from here on, for deltas that may have to be worked out from
            // the document later.
            listed.follow(&record);
        }
        self.send_record(source, id, sub, seq, record, fresh, out);
    }

    /// Builds and sends the delta of `seq` for one subscriber from `record`: the log's
    /// record of `seq`, or the part of a subscriber's plan that stands in for it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_record(
        &mut self,
        source: &mut dyn DocumentSource,
        id: SubscriberId,
        sub: &mut Subscriber,
        seq: u64,
        record: Vec<LogOp>,
        fresh: Option<&Batch>,
        out: &mut Vec<Outbound>,
    ) {
        let mut draft = Draft {
            ops: Vec::with_capacity(record.len()),
            rows_left: self.limits.max_rows_per_delta,
            bytes_left: self.limits.max_delta_bytes,
            slow: sub.slow(self.limits.max_pending_bytes_per_subscriber),
            window: self.window_bounds(source, sub.window),
        };
        for op in record {
            match op {
                LogOp::Opened(block) => {
                    self.opened(source, sub, &mut draft, block, fresh.is_some())
                }
                LogOp::Changed { block, revision, forced } => {
                    let change =
                        fresh.and_then(|batch| Some(batch.changes[*batch.index.get(&block)?]));
                    match change {
                        Some(change) => self.changed(source, sub, &mut draft, &change),
                        None => {
                            self.changed_earlier(source, sub, &mut draft, block, revision, forced)
                        }
                    }
                }
                LogOp::Removed(block) => {
                    // The subscriber's mark for the block, if it had one, went when the
                    // block was removed (`on_blocks_removed`, one pass for all of them).
                    draft.push(Op::BlockRemoved(block.to_bytes().to_vec()), 24);
                }
                LogOp::Alt => {
                    let rows_changed = fresh.is_none_or(|batch| batch.alt == Some(true));
                    self.alt_screen(source, sub, &mut draft, true, rows_changed);
                }
                LogOp::ScrollTop(block) => {
                    if source.position_of(block).is_some() {
                        draft.push(Op::ScrollBlockToTop(block.to_bytes().to_vec()), 24);
                    }
                }
                LogOp::VerificationLost(reason) => {
                    // Document-wide, and never held back for a slow subscriber (C-1.3).
                    draft.push(Op::VerificationLost(pb::VerificationLost { reason }), 8);
                }
            }
        }
        if seq == self.log.head() && !draft.slow {
            self.private(source, sub, &mut draft);
        }
        sub.sent_seq = seq;
        let delta = pb::DocumentDelta { document_id: self.document.clone(), seq, ops: draft.ops };
        self.send_stream(id, sub, delta, out);
    }

    fn push_changed(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &Subscriber,
        draft: &mut Draft,
        block: BlockId,
    ) {
        if let Some(info) = self.info(source, sub.cols, block) {
            let bytes = wire::op_bytes(&info);
            draft.push(Op::BlockChanged(info), bytes);
        }
    }

    fn rows_op(
        &self,
        layout: &Layout,
        (base_revision, revision): (u64, u64),
        first_row: u64,
        rows: Vec<pb::Row>,
        row_count: u64,
    ) -> Op {
        let holder = self.cursor.as_ref().filter(|(holder, _)| *holder == layout.block);
        Op::Rows(pb::RowsDelta {
            block_id: layout.block.to_bytes().to_vec(),
            revision,
            first_row,
            rows,
            row_count,
            cursor: holder.map(|(_, cursor)| *cursor),
            base_revision,
            cols: layout.stamp,
        })
    }

    /// Rows `[start, row_count)` of a block, or as many of its last rows as the draft's row
    /// and byte budgets allow. Returns the index of the first row taken.
    fn take_rows(
        &mut self,
        source: &mut dyn DocumentSource,
        draft: &mut Draft,
        layout: &Layout,
        start: u64,
    ) -> (u64, Vec<pb::Row>) {
        let (block, cols, row_count) = (layout.block, layout.cols, layout.row_count);
        let most = u64::from(self.limits.max_rows_per_delta);
        // The rows wanted: from `start`, but no more than the delta may still carry.
        let start = start.max(row_count.saturating_sub(u64::from(draft.rows_left).min(most)));
        let key = (block, cols);
        let held = self.scratch.tails.get(&key).map(|tail| tail.first);
        if held.is_none_or(|first| first > start) {
            // Rows are read once per call for all subscribers: first what a patch needs, and
            // if a subscriber needs more, as many of the last rows as a delta can carry.
            let first = if held.is_some() { row_count.saturating_sub(most) } else { start };
            self.stats.source_calls += 1;
            // At most `max_rows_per_delta`, a `u32`.
            let rows = source.rows(block, cols, first, (row_count - first) as u32);
            let rows: Vec<SizedRow> = rows.unwrap_or_default().iter().map(SizedRow::new).collect();
            let tail = if rows.len() as u64 == row_count - first {
                Tail { first, rows }
            } else {
                // The source does not show the rows that were announced (it is in the middle
                // of a change): nothing is sent, and the client fetches.
                Tail { first: 0, rows: Vec::new() }
            };
            self.scratch.tails.insert(key, tail);
        }
        let rows = self.scratch.tails.get(&key).map_or(&[][..], |tail| {
            usize::try_from(start.saturating_sub(tail.first))
                .ok()
                .and_then(|skip| tail.rows.get(skip..))
                .unwrap_or_default()
        });
        if rows.len() as u64 != row_count - start {
            return (row_count, Vec::new());
        }
        // Over the byte budget, the first rows go: the last ones are the ones on screen.
        let mut bytes: usize = rows.iter().map(|row| row.bytes).sum();
        let mut skip = 0;
        while skip < rows.len() && bytes > draft.bytes_left {
            bytes -= rows[skip].bytes;
            skip += 1;
        }
        if skip == rows.len() && skip > 0 && draft.rows_left == self.limits.max_rows_per_delta {
            // A delta that has no rows yet takes one row whatever its size.
            skip -= 1;
            bytes = rows[skip].bytes;
        }
        let rows = &rows[skip..];
        // At most `rows_left` rows.
        draft.rows_left -= rows.len() as u32;
        draft.bytes_left = draft.bytes_left.saturating_sub(bytes);
        self.stats.rows += rows.len() as u64;
        (start + skip as u64, rows.iter().map(|row| row.row.clone()).collect())
    }

    /// The `rows` ops that bring a subscriber's rows of a block to its revision.
    ///
    /// * `base` is the revision the rows it holds are of, when they are laid out as the block
    ///   is now; `from` is the first row that changed. If every row from `from` on fits what
    ///   the delta may still carry ([`PublisherLimits::max_rows_per_delta`],
    ///   [`PublisherLimits::max_delta_bytes`]), they are one patch on `base`.
    /// * Otherwise two ops: a patch on `base` without rows that cuts the block at `from` (the
    ///   client keeps the rows above it, at the new revision), then the last rows that fit as
    ///   a patch on the new revision; the client fetches the rows between when it shows them.
    ///   With `base == revision` (the revision could not be raised) the same two ops say it.
    /// * Without a `base` (the client holds no rows of this layout) the last rows that fit
    ///   stand alone (`base_revision == revision`, contract C-1.4): the client drops what it
    ///   held.
    ///
    /// [`PublisherLimits::max_rows_per_delta`]: super::PublisherLimits::max_rows_per_delta
    /// [`PublisherLimits::max_delta_bytes`]: super::PublisherLimits::max_delta_bytes
    fn push_rows(
        &mut self,
        source: &mut dyn DocumentSource,
        draft: &mut Draft,
        layout: &Layout,
        base: Option<u64>,
        from: u64,
    ) {
        let (row_count, revision) = (layout.row_count, layout.revision);
        let from = from.min(row_count);
        let wanted = if base.is_some() { from } else { 0 };
        let (start, rows) = self.take_rows(source, draft, layout, wanted);
        let bytes = rows.len() * 8 + 48;
        let alone = (revision, revision);
        match base {
            Some(base) if start == from => {
                draft.push(self.rows_op(layout, (base, revision), start, rows, row_count), bytes);
            }
            Some(base) => {
                draft.push(self.rows_op(layout, (base, revision), from, Vec::new(), from), 48);
                draft.push(self.rows_op(layout, alone, start, rows, row_count), bytes);
            }
            None => {
                draft.push(self.rows_op(layout, alone, start, rows, row_count), bytes);
            }
        }
    }

    /// Notes that the subscriber was not sent rows of a block in its window, from row `from`
    /// on. When the list is full, the marks of blocks that have left the window go first.
    fn mark_dirty(
        &self,
        source: &dyn DocumentSource,
        sub: &mut Subscriber,
        draft: &Draft,
        block: BlockId,
        from: u64,
    ) {
        let most = sub.dirty_capacity(self.limits.max_window_blocks as usize);
        if sub.dirty.len() >= most {
            sub.dirty.prune(most, |marked| draft.holds(source, marked));
        }
        sub.dirty.mark(block, from, most);
    }

    /// A block that is new to the subscriber.
    fn opened(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &mut Subscriber,
        draft: &mut Draft,
        block: BlockId,
        fresh: bool,
    ) {
        // A block that was removed since is not announced; its removal follows in the log.
        let Some(info) = self.info(source, sub.cols, block) else { return };
        let Some(layout) = self.layout(source, sub, block) else { return };
        let after = self.before(source, block);
        let bytes = wire::op_bytes(&info) + 24;
        draft.push(
            Op::BlockOpened(pb::BlockOpened {
                block: Some(info),
                after_block: after.map(|after| after.to_bytes().to_vec()).unwrap_or_default(),
            }),
            bytes,
        );
        if layout.row_count == 0 || !draft.holds(source, block) {
            return;
        }
        if fresh && !draft.slow {
            self.push_rows(source, draft, &layout, None, 0);
        } else {
            self.mark_dirty(source, sub, draft, block, 0);
        }
    }

    /// A change of the call that is being published.
    fn changed(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &mut Subscriber,
        draft: &mut Draft,
        change: &Change,
    ) {
        let block = change.block;
        let Some(layout) = self.layout(source, sub, block) else { return };
        let (row_count, revision) = (layout.row_count, layout.revision);
        let pty = self.pty_cols();
        let raised = change.base != Some(revision);
        let rows_changed = change.rows_from.is_some();
        // The block closed and the subscriber's width is not the PTY's: its rows are laid
        // out anew (spec §5.5 item 6).
        let relaid = change.was_open && !layout.open && sub.cols != pty;
        if !(raised || rows_changed || relaid) {
            // The cursor came or went.
            self.push_changed(source, sub, draft, block);
            return;
        }
        let from = if relaid { 0 } else { change.rows_from.unwrap_or(row_count).min(row_count) };
        let base = if relaid && raised { None } else { change.base };
        // A block that closes always comes with a `rows` op in the same delta, even one
        // without rows: the op's width speaks for the whole block as the patch leaves it
        // (contract C-1.4, `RowsDelta.cols`), and a block that closes without one keeps no
        // rows on the client. The op and the block's `block_changed` come from one record,
        // so no limit puts them into different deltas.
        let closing = change.was_open && !layout.open;
        let has_rows = row_count > 0 || rows_changed || relaid || closing;
        let in_window = draft.holds(source, block);
        if in_window && !draft.slow {
            if has_rows {
                self.push_rows(source, draft, &layout, base, from);
            }
            // Rows laid out for the subscriber's width can be discarded by a client that is
            // at another width by now (contract C-1.4, `RowsDelta.cols`): they are never the
            // only op that announces a revision.
            if change.meta || !has_rows || (!layout.open && raised) {
                self.push_changed(source, sub, draft, block);
            }
            return;
        }
        if !raised {
            // Nothing in a `block_changed` of the same revision makes a client drop rows.
            let alone = (revision, revision);
            draft.push(self.rows_op(&layout, alone, from, Vec::new(), from), 48);
        }
        self.push_changed(source, sub, draft, block);
        if in_window {
            // Slow: the rows follow when its queue has drained (spec §6.4).
            self.stats.coalesced += 1;
            self.mark_dirty(source, sub, draft, block, from);
        }
    }

    /// A change recorded by an earlier call. Only the record that announced the block's
    /// current revision says something: the block's metadata as it is now. The client drops
    /// the rows of an older revision; the rows inside its window follow.
    fn changed_earlier(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &mut Subscriber,
        draft: &mut Draft,
        block: BlockId,
        revision: u64,
        forced: bool,
    ) {
        let Some(layout) = self.layout(source, sub, block) else { return };
        if layout.revision != revision {
            return;
        }
        if forced {
            let alone = (revision, revision);
            draft.push(self.rows_op(&layout, alone, 0, Vec::new(), 0), 48);
        }
        self.push_changed(source, sub, draft, block);
        if layout.row_count > 0 && draft.holds(source, block) {
            self.mark_dirty(source, sub, draft, block, 0);
        }
    }

    /// The alt screen for one subscriber (spec §5.7): `active = false` when it ended; its
    /// size and cursor, and the rows the subscriber has not been sent, as far as the budget
    /// allows. `announce` sends the op even when it carries no row.
    fn alt_screen(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &mut Subscriber,
        draft: &mut Draft,
        announce: bool,
        rows_changed: bool,
    ) {
        let (rows_left, bytes_left, slow) = (draft.rows_left, draft.bytes_left, draft.slow);
        if rows_changed {
            // Every row is sent (again) from here on.
            sub.alt_resend = false;
        }
        let Some(alt) = self.alt(source) else {
            if announce || sub.alt_known.is_some() {
                draft.push(Op::AltScreen(pb::AltScreenDelta::default()), 8);
            }
            sub.alt_known = None;
            sub.alt_remaining = 0;
            return;
        };
        // At most `MAX_ALT_SCREEN_ROWS` rows.
        let height = alt.rows.len() as u32;
        let size = (alt.cols, height as u16);
        if sub.alt_known != Some(size) {
            // New to the client, or resized: it starts from a blank grid.
            sub.alt_known = Some(size);
            sub.alt_next = 0;
            sub.alt_remaining = if rows_changed { height } else { 0 };
        } else if rows_changed {
            sub.alt_remaining = height;
        }
        let mut delta = pb::AltScreenDelta {
            active: true,
            cols: u32::from(alt.cols),
            rows: height,
            first_row: 0,
            changed_rows: Vec::new(),
            cursor: alt.cursor,
        };
        let mut bytes = 32;
        if !slow && sub.alt_remaining > 0 {
            if sub.alt_next >= height {
                sub.alt_next = 0;
            }
            delta.first_row = sub.alt_next;
            let most = sub.alt_remaining.min(rows_left).min(height - sub.alt_next) as usize;
            for row in alt.rows.iter().skip(sub.alt_next as usize).take(most) {
                if !delta.changed_rows.is_empty() && bytes + row.bytes > bytes_left {
                    break;
                }
                bytes += row.bytes;
                delta.changed_rows.push(row.row.clone());
            }
            // At most `rows_left` rows.
            let sent = delta.changed_rows.len() as u32;
            sub.alt_next += sent;
            sub.alt_remaining -= sent;
            draft.rows_left -= sent;
            self.stats.rows += u64::from(sent);
        }
        if announce || !delta.changed_rows.is_empty() {
            draft.push(Op::AltScreen(delta), bytes);
        }
    }

    /// The subscriber's own work, as far as the draft's budget allows: results of a
    /// re-layout, the rows it was not sent while it was slow or behind, and the rest of the
    /// alt screen.
    fn private(
        &mut self,
        source: &mut dyn DocumentSource,
        sub: &mut Subscriber,
        draft: &mut Draft,
    ) {
        if sub.sweep.is_none() || sub.page_full(&self.limits) {
            for info in sub.sweep_ready.drain(..) {
                let bytes = wire::op_bytes(&info);
                draft.push(Op::BlockChanged(info), bytes);
            }
            sub.sweep_ready_bytes = 0;
            if sub.sweep.is_none() {
                sub.sweep_ready = Vec::new();
            }
        }

        // During a synchronized update rows are in the middle of a change (spec §5.5 item 7).
        if self.in_sync() {
            return;
        }
        if !sub.dirty.is_empty() {
            let mut dirty: Vec<(usize, BlockId, u64)> = sub
                .dirty
                .iter()
                .map(|(block, from)| (source.position_of(block).unwrap_or(0), block, from))
                .collect();
            // The newest blocks first: they are the ones a client that follows output shows.
            dirty.sort_unstable_by(|a, b| b.cmp(a));
            for (_, block, from) in dirty {
                if draft.rows_left == 0 || draft.bytes_left == 0 {
                    break;
                }
                let layout = self.layout(source, sub, block);
                let Some(layout) = layout.filter(|_| draft.holds(source, block)) else {
                    // Gone, or no longer in the window.
                    sub.dirty.remove(block);
                    continue;
                };
                let row_count = layout.row_count;
                let (start, rows) = self.take_rows(source, draft, &layout, from.min(row_count));
                if !rows.is_empty() {
                    // The client's rows are of this revision or it holds none: a plain
                    // patch of the latest state (spec §6.4).
                    let bytes = rows.len() * 8 + 48;
                    let alone = (layout.revision, layout.revision);
                    draft.push(self.rows_op(&layout, alone, start, rows, row_count), bytes);
                }
                sub.dirty.remove(block);
            }
        }

        if sub.alt_resend {
            sub.alt_resend = false;
            // If it ended meanwhile, a record said so.
            if self.alt(source).is_some() {
                self.alt_screen(source, sub, draft, true, true);
            }
        } else if sub.alt_remaining > 0 {
            self.alt_screen(source, sub, draft, false, false);
        }
    }
}
