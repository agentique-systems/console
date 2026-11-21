//! Output line fetches (spec §7.4 kind 2): which lines a `fetch_output` reads, and the reply
//! that carries them within one frame.
//!
//! Lines are never pushed: a client fetches the ranges it shows, searches, or copies, and caches
//! them forever under `(source, index)`. The reply starts at the first line still kept (lines
//! below it were removed by retention or a clear, spec §10.3), holds at least one line whenever
//! one is available from there, and is cut so that it fits one frame (spec §7.2). Line indexes
//! count segments of at most 16 KiB (ADR-106), so every line fits.
//!
//! The daemon reads lines in batches of at most [`READ_BATCH`] and pushes them into an
//! [`OutputPage`] until it is full or the range is exhausted, so what it holds for one fetch is
//! bounded by one batch and one frame.

use std::ops::Range;

use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_protocol::client::pb;
use console_protocol::common::{MAX_FRAME_LEN, pb as common_pb};
use prost::Message;

/// Lines a fetch reads when its `max_lines` is 0 (the daemon's choice) *(tunable)*.
pub const DEFAULT_FETCH_LINES: u32 = 1024;

/// Most lines one fetch reads, whatever it asks for *(tunable)*; the reply is cut to a frame
/// in any case.
pub const MAX_FETCH_LINES: u32 = 16 * 1024;

/// Lines the daemon reads from the store at a time while it fills one reply *(tunable)*.
pub const READ_BATCH: u64 = 256;

/// Encoded bytes of the lines of one reply: a frame less room for the reply's envelope.
pub const REPLY_LINE_BYTES: usize = MAX_FRAME_LEN - 4 * 1024;

/// The lines a fetch of `max_lines` lines from `first_line` reads from a stream of `size`:
/// from `first_line`, raised to the first line still kept, at most `max_lines` (0:
/// [`DEFAULT_FETCH_LINES`]; never more than [`MAX_FETCH_LINES`]), never past the last line.
#[must_use]
pub fn fetch_range(first_line: u64, max_lines: u32, size: &OutputSize) -> Range<u64> {
    let count = match max_lines {
        0 => DEFAULT_FETCH_LINES,
        n => n.min(MAX_FETCH_LINES),
    };
    let start = first_line.max(size.first_line).min(size.lines);
    let end = start.saturating_add(u64::from(count)).min(size.lines);
    start..end
}

/// One `output_lines` reply being filled.
#[derive(Debug)]
pub struct OutputPage {
    reply: pb::OutputLines,
    bytes: usize,
    budget: usize,
}

impl OutputPage {
    /// An empty reply for lines of `source` from `first_line` (the start of the range
    /// [`fetch_range`] returned), whose stream has `size` now, holding at most `budget` encoded
    /// bytes of lines ([`REPLY_LINE_BYTES`] for a reply that fits a frame).
    #[must_use]
    pub fn new(source: OutputSource, first_line: u64, size: OutputSize, budget: usize) -> Self {
        let reply = pb::OutputLines {
            source: Some(source.into()),
            first_line,
            lines: Vec::new(),
            size: Some(size.into()),
        };
        Self { reply, bytes: 0, budget }
    }

    /// The index of the next line to push.
    #[must_use]
    pub fn next_line(&self) -> u64 {
        self.reply.first_line + self.reply.lines.len() as u64
    }

    /// Lines pushed so far.
    #[must_use]
    pub fn len(&self) -> usize {
        self.reply.lines.len()
    }

    /// True when no line was pushed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reply.lines.is_empty()
    }

    /// Adds the line at [`OutputPage::next_line`]. Returns false, and adds nothing, when the
    /// reply is full: the line would take it past its budget and it holds a line already.
    pub fn push(&mut self, line: &LogicalLine) -> bool {
        let line = common_pb::Line::from(line);
        let len = line.encoded_len();
        // The field's tag and the line's length prefix.
        let len = len + 1 + prost::length_delimiter_len(len);
        if !self.reply.lines.is_empty() && self.bytes + len > self.budget {
            return false;
        }
        self.bytes += len;
        self.reply.lines.push(line);
        true
    }

    /// The reply.
    #[must_use]
    pub fn into_reply(self) -> pb::OutputLines {
        self.reply
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::RunId;
    use console_domain::output::StyledText;

    use super::*;

    fn size(lines: u64, first_line: u64) -> OutputSize {
        OutputSize {
            lines,
            bytes: lines * 10,
            longest_line_cells: 10,
            first_line,
            ..OutputSize::default()
        }
    }

    fn line(text: &str) -> LogicalLine {
        LogicalLine::segment(StyledText::plain(text).unwrap(), 10, false)
    }

    #[test]
    fn the_range_starts_at_the_first_kept_line_and_ends_at_the_last() {
        assert_eq!(fetch_range(0, 10, &size(100, 0)), 0..10);
        assert_eq!(fetch_range(0, 10, &size(100, 40)), 40..50, "removed lines are skipped");
        assert_eq!(fetch_range(95, 10, &size(100, 0)), 95..100);
        assert_eq!(fetch_range(500, 10, &size(100, 0)), 100..100, "past the end: nothing");
        assert_eq!(fetch_range(0, 0, &size(1 << 20, 0)), 0..u64::from(DEFAULT_FETCH_LINES));
        assert_eq!(fetch_range(0, u32::MAX, &size(1 << 20, 0)), 0..u64::from(MAX_FETCH_LINES));
        let huge = OutputSize { lines: u64::MAX, ..OutputSize::default() };
        assert_eq!(fetch_range(u64::MAX - 1, u32::MAX, &huge), u64::MAX - 1..u64::MAX);
    }

    #[test]
    fn a_page_is_cut_to_its_budget_but_never_empty() {
        let source = OutputSource::Run(RunId::new());
        let one = line(&"x".repeat(1000));
        let mut page = OutputPage::new(source, 7, size(100, 0), 2_500);
        assert!(page.push(&one));
        assert!(page.push(&one));
        assert!(!page.push(&one), "a third line would pass the budget");
        assert_eq!((page.len(), page.next_line()), (2, 9));
        let reply = page.into_reply();
        assert_eq!(reply.first_line, 7);
        assert!(reply.encoded_len() <= 2_500 + 100);

        let mut tiny = OutputPage::new(source, 0, size(1, 0), 10);
        assert!(tiny.push(&one), "the first line always fits");
        assert!(!tiny.push(&line("y")));
    }

    #[test]
    fn a_full_reply_of_the_largest_lines_fits_a_frame() {
        let source = OutputSource::Run(RunId::new());
        let largest = line(&"é".repeat(console_domain::limits::MAX_TEXT_BYTES / 2));
        let mut page = OutputPage::new(source, 0, size(1 << 20, 0), REPLY_LINE_BYTES);
        while page.push(&largest) {}
        let frame = pb::ServerMessage {
            request_id: u64::MAX,
            body: Some(pb::server_message::Body::OutputLines(page.into_reply())),
        };
        assert!(frame.encoded_len() <= MAX_FRAME_LEN);
    }
}
