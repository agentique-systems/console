//! The delta log (spec §6.5 "Reliability"): what changed at each sequence number, without
//! any content. A delta is rendered from a record and the document's current state.

use std::collections::VecDeque;
use std::mem::size_of;

use console_domain::BlockId;

/// One change of the document, as the log remembers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LogOp {
    /// The block was added at the end of the document.
    Opened(BlockId),
    /// The block changed and was announced with `revision`. `forced` is set when its rows
    /// changed although the revision could not be raised: a subscriber that reads the record
    /// later must be told to drop the rows it holds.
    Changed { block: BlockId, revision: u64, forced: bool },
    /// The block was removed from the document.
    Removed(BlockId),
    /// The alt screen started, changed, or ended.
    Alt,
    /// The view should start at this block.
    ScrollTop(BlockId),
    /// Verification was withdrawn from the whole document (contract C-1.3); the wire value of
    /// the reason.
    VerificationLost(i32),
}

/// A bounded log of [`LogOp`]s per sequence number. Sequence numbers start at 1 and have no
/// gaps; the log holds the records of `(floor, head]`.
#[derive(Debug, Default)]
pub(super) struct DeltaLog {
    records: VecDeque<Vec<LogOp>>,
    /// The last sequence number assigned.
    head: u64,
    /// A subscriber whose state is that of sequence number `floor` or later can be brought
    /// up to date from the log.
    floor: u64,
    bytes: usize,
}

fn record_bytes(ops: &[LogOp]) -> usize {
    size_of::<Vec<LogOp>>() + ops.len() * size_of::<LogOp>()
}

impl DeltaLog {
    /// The last sequence number assigned; 0 before the first.
    pub(super) fn head(&self) -> u64 {
        self.head
    }

    /// The oldest state the log can continue from.
    pub(super) fn floor(&self) -> u64 {
        self.floor
    }

    /// Number of records held.
    pub(super) fn len(&self) -> usize {
        self.records.len()
    }

    /// Bytes held.
    pub(super) fn bytes(&self) -> usize {
        self.bytes + self.records.capacity() * size_of::<Vec<LogOp>>()
    }

    /// Appends the record of the next sequence number and returns that number. Older records
    /// are pruned to keep the log within `max_len` records and `max_bytes` bytes.
    pub(super) fn push(&mut self, ops: Vec<LogOp>, max_len: usize, max_bytes: usize) -> u64 {
        let mut ops = ops;
        ops.shrink_to_fit();
        self.head += 1;
        self.bytes += record_bytes(&ops);
        self.records.push_back(ops);
        while self.records.len() > max_len.max(1)
            || (self.bytes > max_bytes && self.records.len() > 1)
        {
            if let Some(old) = self.records.pop_front() {
                self.bytes -= record_bytes(&old);
                self.floor += 1;
            }
        }
        self.head
    }

    /// The record of `seq`, when the log still holds it.
    pub(super) fn get(&self, seq: u64) -> Option<&[LogOp]> {
        if seq <= self.floor || seq > self.head {
            return None;
        }
        let index = usize::try_from(seq - self.floor - 1).ok()?;
        self.records.get(index).map(Vec::as_slice)
    }

    /// Forgets every record and skips one sequence number, so that no state a subscriber
    /// holds can be continued: every `last_seq` is now before the floor.
    pub(super) fn reset(&mut self) {
        self.records.clear();
        self.bytes = 0;
        self.head += 1;
        self.floor = self.head;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_found_by_sequence_number_until_they_are_pruned() {
        let mut log = DeltaLog::default();
        assert_eq!((log.head(), log.floor()), (0, 0));
        for n in 1..=5u64 {
            assert_eq!(log.push(vec![LogOp::Alt; n as usize], 3, usize::MAX), n);
        }
        assert_eq!((log.head(), log.floor(), log.len()), (5, 2, 3));
        assert_eq!(log.get(2), None);
        assert_eq!(log.get(3).map(<[LogOp]>::len), Some(3));
        assert_eq!(log.get(5).map(<[LogOp]>::len), Some(5));
        assert_eq!(log.get(6), None);
        assert_eq!(log.get(0), None);
    }

    #[test]
    fn the_byte_bound_prunes_but_keeps_the_newest_record() {
        let mut log = DeltaLog::default();
        for _ in 0..10 {
            log.push(vec![LogOp::Alt; 100], 1000, 4 * 100 * size_of::<LogOp>());
        }
        assert!(log.len() <= 4, "{} records", log.len());
        assert_eq!(log.floor() + log.len() as u64, log.head());
        // One record larger than the whole bound is still held: the live subscribers are
        // rendered from it.
        log.push(vec![LogOp::Alt; 10_000], 1000, 64);
        assert_eq!(log.len(), 1);
        assert!(log.get(log.head()).is_some());
    }

    #[test]
    fn reset_leaves_no_state_to_continue_from() {
        let mut log = DeltaLog::default();
        log.push(vec![LogOp::Alt], 8, usize::MAX);
        log.reset();
        assert_eq!((log.head(), log.floor(), log.len()), (2, 2, 0));
        assert_eq!(log.get(1), None);
        assert_eq!(log.push(Vec::new(), 8, usize::MAX), 3);
    }
}
