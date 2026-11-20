//! Chunk files: the fine level of a stream's line index (spec §10.1 "append-only chunk files
//! per run, plus a line index").
//!
//! # Format, version 2 (written)
//!
//! A chunk file grows by appending: a header, then frames, each holding the lines of one write
//! (ADR-114). All integers little-endian.
//!
//! | Size | Field |
//! |---|---|
//! | 8 | magic `CNSLOUT` followed by the format version byte `0x02` |
//! | 8 | index of the chunk's first line in its stream |
//!
//! then, for each frame:
//!
//! | Size | Field |
//! |---|---|
//! | 4 | number of lines `n`, at least 1 |
//! | 4 | length `r` of the frame's records in bytes |
//! | 4·n | end offset of each record within the frame's records, non-decreasing; the last is `r` |
//! | r | the records: each line as a `console.common.v1.Line` message (the C-2.0 wire form) |
//! | 4 | CRC-32 (IEEE 802.3) of the checksum before it (4 bytes) followed by the frame from `n` through the records |
//!
//! Record `i` of a frame spans `[end[i-1], end[i])` with `end[-1] = 0`; an empty line encodes
//! to zero bytes. The checksum before the first frame is the CRC-32 of the header, so the
//! checksums form a chain: a frame read at another place, or after a change to any byte before
//! it, fails its check. A row of the line index records a prefix of whole frames (its
//! `file_len` and line count); bytes after that prefix (a frame written but not yet committed,
//! or one a crash cut short) are never read. Bytes inside a recorded prefix never change.
//!
//! # Format, version 1 (read only)
//!
//! Written whole and rewritten under the same name by builds before version 2; still read.
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 8 | magic `CNSLOUT` followed by the format version byte `0x01` |
//! | 8 | 8 | index of the chunk's first line in its stream |
//! | 16 | 4 | number of lines `N` |
//! | 20 | 4 | length `R` of the records area in bytes |
//! | 24 | 4·N | end offset of each record within the records area, non-decreasing; the last is `R` |
//! | 24 + 4·N | R | the records |
//! | 24 + 4·N + R | 4 | CRC-32 of every preceding byte |
//!
//! A version 1 row may describe fewer lines than its file holds (a rewrite published before a
//! crash), so a version 1 file is always read whole.

use std::io::{self, Write};

use console_domain::output::LogicalLine;
use console_protocol::common::pb;
use prost::Message as _;

use super::crc::Crc32;

/// Magic and format version at the start of every chunk file this build writes.
pub(crate) const MAGIC: [u8; 8] = *b"CNSLOUT\x02";
/// Magic and format version of the chunk files of builds before version 2.
pub(crate) const MAGIC_V1: [u8; 8] = *b"CNSLOUT\x01";
/// Bytes of a version 2 header.
pub(crate) const HEADER_LEN: usize = 16;
/// Bytes of a frame that do not depend on its lines: line count, records length, checksum.
pub(crate) const FRAME_FIXED_LEN: usize = 12;
const V1_HEADER_LEN: usize = 24;
const TRAILER_LEN: usize = 4;
/// Bytes of the offset table per line.
const OFFSET_LEN: usize = 4;

/// Largest chunk file the reader accepts. A writer appends a frame only while it fits, and one
/// writer's whole budget of unwritten lines fits a new chunk, so anything larger is not a file
/// this store wrote, and reading it would allocate without bound.
pub(crate) const MAX_FILE_LEN: u64 = 4 * 1024 * 1024;

/// Encoded lines, back to back, with the end offset of each.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Records {
    bytes: Vec<u8>,
    ends: Vec<u32>,
}

impl Records {
    /// Appends one line in its wire form. The caller keeps the total below `u32::MAX` bytes
    /// (the writer's budget does).
    pub(crate) fn push(&mut self, line: &LogicalLine) {
        // Encoding into a `Vec` cannot run out of space, so it cannot fail.
        let _ = pb::Line::from(line).encode(&mut self.bytes);
        self.ends.push(u32::try_from(self.bytes.len()).unwrap_or(u32::MAX));
    }

    /// Drops every line after the first `lines`.
    pub(crate) fn truncate(&mut self, lines: usize) {
        self.ends.truncate(lines);
        self.bytes.truncate(self.ends.last().map_or(0, |end| *end as usize));
    }

    /// Number of lines.
    pub(crate) fn lines(&self) -> usize {
        self.ends.len()
    }

    /// Bytes these lines take in a chunk file: their records and their entries in the offset
    /// table. An empty line encodes to no record byte but still takes its offset entry, so
    /// every size decision uses this, never the records alone.
    pub(crate) fn file_bytes(&self) -> usize {
        self.bytes.len() + OFFSET_LEN * self.ends.len()
    }

    /// Bytes these lines take written as one frame.
    pub(crate) fn frame_len(&self) -> usize {
        FRAME_FIXED_LEN + self.file_bytes()
    }

    /// True when it holds no line.
    pub(crate) fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// Appends the lines of one frame: its records and their end offsets within them.
    fn extend_from_frame(&mut self, ends: impl Iterator<Item = u32>, records: &[u8]) {
        let base = u32::try_from(self.bytes.len()).unwrap_or(u32::MAX);
        self.bytes.extend_from_slice(records);
        self.ends.extend(ends.map(|end| end.saturating_add(base)));
    }

    /// The lines of the whole frames in `bytes`, whose checksum chain continues from `chain`
    /// (lines written to a chunk and taken back, see `OutputWriter`). The reason names the
    /// first check that failed.
    pub(crate) fn from_frames(bytes: &[u8], chain: u32) -> Result<Records, &'static str> {
        let (frames, _) = parse_frames(bytes, 0, chain)?;
        let mut records = Records::default();
        for frame in frames {
            let table = &bytes[frame.table..frame.records];
            let ends = table.chunks_exact(OFFSET_LEN).map(|end| u32_at(end, 0));
            records.extend_from_frame(ends, &bytes[frame.records..frame.end]);
        }
        Ok(records)
    }
}

/// The header of a new chunk whose first line is `first_line`, and the checksum its first
/// frame continues.
pub(crate) fn header(first_line: u64) -> ([u8; HEADER_LEN], u32) {
    let mut header = [0u8; HEADER_LEN];
    header[..8].copy_from_slice(&MAGIC);
    header[8..].copy_from_slice(&first_line.to_le_bytes());
    let mut crc = Crc32::new();
    crc.update(&header);
    (header, crc.finish())
}

/// Writes `records` (at least one line) as one frame after a chunk whose checksum chain ends
/// at `chain`. Returns the frame's length and the chain after it.
pub(crate) fn write_frame(
    out: &mut impl Write,
    chain: u32,
    records: &Records,
) -> io::Result<(u64, u32)> {
    let too_large = || io::Error::new(io::ErrorKind::InvalidInput, "frame too large");
    if records.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a frame holds at least one line"));
    }
    let lines = u32::try_from(records.lines()).map_err(|_| too_large())?;
    let len = u32::try_from(records.bytes.len()).map_err(|_| too_large())?;
    let mut head = Vec::with_capacity(8 + OFFSET_LEN * records.ends.len());
    head.extend_from_slice(&lines.to_le_bytes());
    head.extend_from_slice(&len.to_le_bytes());
    for end in &records.ends {
        head.extend_from_slice(&end.to_le_bytes());
    }
    let mut crc = Crc32::new();
    crc.update(&chain.to_le_bytes());
    crc.update(&head);
    crc.update(&records.bytes);
    let sum = crc.finish();
    out.write_all(&head)?;
    out.write_all(&records.bytes)?;
    out.write_all(&sum.to_le_bytes())?;
    Ok((records.frame_len() as u64, sum))
}

/// Where one frame's parts are in the bytes it was parsed from.
#[derive(Debug, Clone, Copy)]
struct FrameAt {
    /// Number of lines.
    lines: usize,
    /// Start of its offset table.
    table: usize,
    /// Start of its records.
    records: usize,
    /// End of its records (its checksum follows).
    end: usize,
}

/// Parses the whole frames of `bytes` from offset `at` to the end, the first of which
/// continues the checksum chain `chain`. Returns them and the chain after the last.
fn parse_frames(
    bytes: &[u8],
    mut at: usize,
    mut chain: u32,
) -> Result<(Vec<FrameAt>, u32), &'static str> {
    let mut frames = Vec::new();
    while at < bytes.len() {
        if bytes.len() - at < FRAME_FIXED_LEN {
            return Err("a frame is cut off");
        }
        let lines = u32_at(bytes, at) as usize;
        let len = u32_at(bytes, at + 4) as usize;
        if lines == 0 {
            return Err("a frame without lines");
        }
        let table = at + 8;
        let records = lines
            .checked_mul(OFFSET_LEN)
            .and_then(|table_len| table.checked_add(table_len))
            .ok_or("a frame is cut off")?;
        let end = records.checked_add(len).ok_or("a frame is cut off")?;
        if end.checked_add(TRAILER_LEN).is_none_or(|stop| stop > bytes.len()) {
            return Err("a frame is cut off");
        }
        let mut crc = Crc32::new();
        crc.update(&chain.to_le_bytes());
        crc.update(&bytes[at..end]);
        let sum = crc.finish();
        if sum != u32_at(bytes, end) {
            return Err("checksum mismatch");
        }
        let mut previous = 0u32;
        for i in 0..lines {
            let offset = u32_at(bytes, table + OFFSET_LEN * i);
            if offset < previous {
                return Err("record offsets decrease");
            }
            previous = offset;
        }
        if previous as usize != len {
            return Err("record offsets do not end at the records length");
        }
        frames.push(FrameAt { lines, table, records, end });
        chain = sum;
        at = end + TRAILER_LEN;
    }
    Ok((frames, chain))
}

/// Writes a version 1 chunk holding the lines of `parts`, as builds before version 2 did; for
/// the tests that read old files.
#[cfg(test)]
pub(crate) fn write_v1(out: impl Write, first_line: u64, parts: &[&Records]) -> io::Result<u64> {
    let lines: usize = parts.iter().map(|p| p.lines()).sum();
    let records: usize = parts.iter().map(|p| p.bytes.len()).sum();
    let mut file = Vec::new();
    file.extend_from_slice(&MAGIC_V1);
    file.extend_from_slice(&first_line.to_le_bytes());
    file.extend_from_slice(&(lines as u32).to_le_bytes());
    file.extend_from_slice(&(records as u32).to_le_bytes());
    let mut base = 0u32;
    for part in parts {
        for end in &part.ends {
            file.extend_from_slice(&(end + base).to_le_bytes());
        }
        base += part.ends.last().copied().unwrap_or(0);
    }
    for part in parts {
        file.extend_from_slice(&part.bytes);
    }
    let mut crc = Crc32::new();
    crc.update(&file);
    file.extend_from_slice(&crc.finish().to_le_bytes());
    let mut out = out;
    out.write_all(&file)?;
    Ok(file.len() as u64)
}

/// One frame of a parsed chunk: the index (within the chunk) of its first line, how many
/// lines it holds, and where its offset table starts.
#[derive(Debug, Clone, Copy)]
struct Frame {
    first: usize,
    lines: usize,
    table: usize,
}

/// A chunk file (or the prefix of one that its row records) whose structure and checksums
/// have been verified.
#[derive(Debug)]
pub(crate) struct Chunk {
    bytes: Vec<u8>,
    first_line: u64,
    lines: usize,
    frames: Vec<Frame>,
    /// Version 2: the checksum after the last frame, which frames appended later continue.
    /// `None` for version 1, which never grows by appending.
    chain: Option<u32>,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0u8; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(word)
}

impl Chunk {
    /// Verifies a chunk: magic, lengths, offsets, and checksums. A version 2 chunk must be
    /// header and whole frames (the caller passes the prefix its row records); a version 1
    /// chunk must be a whole file. The reason names the first check that failed.
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Chunk, &'static str> {
        if bytes.len() >= HEADER_LEN && bytes[..8] == MAGIC {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[8..16]);
            let first_line = u64::from_le_bytes(word);
            let mut crc = Crc32::new();
            crc.update(&bytes[..HEADER_LEN]);
            let mut chunk =
                Chunk { bytes: Vec::new(), first_line, lines: 0, frames: Vec::new(), chain: None };
            let (frames, chain) = parse_frames(&bytes, HEADER_LEN, crc.finish())?;
            chunk.bytes = bytes;
            chunk.add_frames(&frames, chain);
            return Ok(chunk);
        }
        Self::parse_v1(bytes)
    }

    fn parse_v1(bytes: Vec<u8>) -> Result<Chunk, &'static str> {
        if bytes.len() < V1_HEADER_LEN + TRAILER_LEN || bytes[..8] != MAGIC_V1 {
            return Err("not a chunk file of a known format");
        }
        let mut word = [0u8; 8];
        word.copy_from_slice(&bytes[8..16]);
        let first_line = u64::from_le_bytes(word);
        let lines = u32_at(&bytes, 16) as usize;
        let records = u32_at(&bytes, 20) as usize;
        let expected = lines
            .checked_mul(OFFSET_LEN)
            .and_then(|table| table.checked_add(V1_HEADER_LEN + TRAILER_LEN))
            .and_then(|fixed| fixed.checked_add(records));
        if expected != Some(bytes.len()) {
            return Err("length does not match the header");
        }
        let body = bytes.len() - TRAILER_LEN;
        let mut crc = Crc32::new();
        crc.update(&bytes[..body]);
        if crc.finish() != u32_at(&bytes, body) {
            return Err("checksum mismatch");
        }
        let mut previous = 0u32;
        for i in 0..lines {
            let end = u32_at(&bytes, V1_HEADER_LEN + OFFSET_LEN * i);
            if end < previous {
                return Err("record offsets decrease");
            }
            previous = end;
        }
        if previous as usize != records {
            return Err("record offsets do not end at the records length");
        }
        let frames = if lines == 0 {
            Vec::new()
        } else {
            vec![Frame { first: 0, lines, table: V1_HEADER_LEN }]
        };
        Ok(Chunk { bytes, first_line, lines, frames, chain: None })
    }

    fn add_frames(&mut self, frames: &[FrameAt], chain: u32) {
        self.frames.reserve_exact(frames.len());
        for frame in frames {
            self.frames.push(Frame { first: self.lines, lines: frame.lines, table: frame.table });
            self.lines += frame.lines;
        }
        self.chain = Some(chain);
    }

    /// Whether frames appended to its file since it was read can be added
    /// ([`Chunk::extend`]): a version 2 chunk.
    pub(crate) fn extendable(&self) -> bool {
        self.chain.is_some()
    }

    /// Adds the whole frames of `more`, the bytes that follow this chunk in its file (frames
    /// appended since it was read). On error the chunk is unchanged.
    pub(crate) fn extend(&mut self, more: &[u8]) -> Result<(), &'static str> {
        let chain = self.chain.ok_or("a chunk of version 1 never grows")?;
        let old = self.bytes.len();
        // Exactly what is added: a growing chunk must not hold twice its bytes (the cache
        // counts what it holds, `held_bytes`).
        self.bytes.reserve_exact(more.len());
        self.bytes.extend_from_slice(more);
        match parse_frames(&self.bytes, old, chain) {
            Ok((frames, chain)) => {
                self.add_frames(&frames, chain);
                Ok(())
            }
            Err(reason) => {
                self.bytes.truncate(old);
                Err(reason)
            }
        }
    }

    /// Index of the first line in its stream.
    pub(crate) fn first_line(&self) -> u64 {
        self.first_line
    }

    /// Number of lines in the chunk.
    pub(crate) fn lines(&self) -> usize {
        self.lines
    }

    /// Bytes of the file the chunk holds: where frames appended later start.
    pub(crate) fn bytes_len(&self) -> usize {
        self.bytes.len()
    }

    /// Memory the parsed chunk takes: the capacity of its bytes and of its frame table.
    pub(crate) fn held_bytes(&self) -> usize {
        self.bytes.capacity() + self.frames.capacity() * std::mem::size_of::<Frame>()
    }

    /// Decodes line `i` of the chunk (0-based within the chunk) and checks it as the domain
    /// does for any line from outside (spec §12.1).
    pub(crate) fn line(&self, i: usize) -> Result<LogicalLine, &'static str> {
        if i >= self.lines {
            return Err("line beyond the chunk");
        }
        // Frames are in line order and the first starts at 0, so one holds `i`.
        let frame = self.frames[self.frames.partition_point(|frame| frame.first <= i) - 1];
        let j = i - frame.first;
        let start =
            if j == 0 { 0 } else { u32_at(&self.bytes, frame.table + OFFSET_LEN * (j - 1)) };
        let end = u32_at(&self.bytes, frame.table + OFFSET_LEN * j);
        let records = frame.table + OFFSET_LEN * frame.lines;
        let record = self
            .bytes
            .get(records + start as usize..records + end as usize)
            .ok_or("a record beyond the chunk")?;
        let wire = pb::Line::decode(record).map_err(|_| "a line does not decode")?;
        LogicalLine::try_from(wire).map_err(|_| "a line breaks the domain rules")
    }
}

#[cfg(test)]
mod tests {
    use console_domain::output::{Color, Link, Style, StyleFlags, StyleRun, StyledText};

    use super::*;

    fn line(text: &str, continues: bool) -> LogicalLine {
        LogicalLine::segment(
            StyledText::plain(text).unwrap(),
            text.chars().count() as u32,
            continues,
        )
    }

    fn styled() -> LogicalLine {
        let style = Style {
            fg: Color::Rgb(1, 2, 3),
            bg: Color::Indexed(200),
            flags: StyleFlags::BOLD | StyleFlags::ITALIC,
            ..Style::default()
        };
        let text = StyledText::new(
            "héllo wörld".to_owned(),
            vec![StyleRun { len: 6, style }],
            vec![Link { start: 0, len: 6, uri: "https://example.com/".into() }],
        )
        .unwrap();
        LogicalLine::segment(text, 11, false)
    }

    fn records(lines: &[LogicalLine]) -> Records {
        let mut records = Records::default();
        for l in lines {
            records.push(l);
        }
        records
    }

    /// A version 2 chunk with one frame per part.
    fn encoded(first_line: u64, frames: &[&Records]) -> Vec<u8> {
        let (head, mut chain) = header(first_line);
        let mut out = head.to_vec();
        for frame in frames {
            let before = out.len();
            let (len, next) = write_frame(&mut out, chain, frame).unwrap();
            assert_eq!(len, (out.len() - before) as u64);
            assert_eq!(len, frame.frame_len() as u64);
            chain = next;
        }
        out
    }

    #[test]
    fn lines_round_trip_across_frames_with_styles_links_and_empty_records() {
        let a = vec![line("one", false), line("", false), styled()];
        let b = vec![line("x".repeat(100).as_str(), true), line("tail", false)];
        let c = vec![line("", false)];
        let (ra, rb, rc) = (records(&a), records(&b), records(&c));
        let chunk = Chunk::parse(encoded(41, &[&ra, &rb, &rc])).unwrap();
        assert_eq!((chunk.first_line(), chunk.lines()), (41, 6));
        let all: Vec<_> = a.iter().chain(&b).chain(&c).cloned().collect();
        for (i, expected) in all.iter().enumerate() {
            assert_eq!(&chunk.line(i).unwrap(), expected, "line {i}");
        }
        assert!(chunk.line(6).is_err());
    }

    #[test]
    fn a_chunk_read_early_takes_the_frames_appended_since() {
        let a = records(&[line("first", false), styled()]);
        let b = records(&[line("second", false)]);
        let whole = encoded(7, &[&a, &b]);
        let one_frame = HEADER_LEN + a.frame_len();
        let mut chunk = Chunk::parse(whole[..one_frame].to_vec()).unwrap();
        assert_eq!(chunk.lines(), 2);
        assert!(chunk.extendable());
        // A frame cut short is refused and changes nothing.
        assert!(chunk.extend(&whole[one_frame..whole.len() - 1]).is_err());
        assert_eq!((chunk.lines(), chunk.bytes_len()), (2, one_frame));
        chunk.extend(&whole[one_frame..]).unwrap();
        assert_eq!((chunk.lines(), chunk.bytes_len()), (3, whole.len()));
        assert_eq!(chunk.line(2).unwrap(), line("second", false));
        assert_eq!(chunk.line(1).unwrap(), styled());
        // A frame of another chunk does not continue this one's checksums.
        let other = encoded(8, &[&b]);
        assert_eq!(chunk.extend(&other[HEADER_LEN..]), Err("checksum mismatch"));
    }

    #[test]
    fn a_header_alone_is_an_empty_chunk() {
        let chunk = Chunk::parse(encoded(0, &[])).unwrap();
        assert_eq!(chunk.lines(), 0);
        assert!(write_frame(&mut Vec::new(), 0, &Records::default()).is_err());
    }

    #[test]
    fn file_bytes_predict_the_frame_length_even_for_empty_lines() {
        let blank = records(&vec![line("", false); 1000]);
        assert_eq!(blank.bytes.len(), 0, "an empty line has no record byte");
        assert_eq!(blank.file_bytes(), 4000, "but each takes its offset entry");
        let mixed = records(&[line("a", false), styled(), line("", true)]);
        let file = encoded(3, &[&blank, &mixed]);
        assert_eq!(file.len(), HEADER_LEN + blank.frame_len() + mixed.frame_len());
        assert_eq!(Chunk::parse(file).unwrap().line(999).unwrap(), line("", false));
    }

    #[test]
    fn every_damage_is_detected() {
        let a = records(&[line("alpha", false), styled()]);
        let b = records(&[line("beta", false)]);
        let file = encoded(7, &[&a, &b]);
        let boundaries = [HEADER_LEN, HEADER_LEN + a.frame_len(), file.len()];
        assert!(Chunk::parse(file.clone()).is_ok());
        for at in 0..file.len() {
            let mut damaged = file.clone();
            damaged[at] ^= 0x10;
            assert!(Chunk::parse(damaged).is_err(), "flip at byte {at} went unnoticed");
        }
        // A prefix that ends inside a frame is refused; one that ends between frames is a
        // valid chunk of fewer lines, which the reader compares with the row's line count.
        for len in 0..file.len() {
            match Chunk::parse(file[..len].to_vec()) {
                Ok(chunk) => {
                    assert!(boundaries.contains(&len), "a cut at {len} went unnoticed");
                    assert!(chunk.lines() < 3);
                }
                Err(_) => assert!(!boundaries.contains(&len) || len < HEADER_LEN, "{len}"),
            }
        }
        let mut longer = file.clone();
        longer.push(0);
        assert!(Chunk::parse(longer).is_err());
    }

    #[test]
    fn version_1_files_are_still_read_and_checked() {
        let a = records(&[line("one", false), line("", false), styled()]);
        let b = records(&[line("tail", false)]);
        let mut file = Vec::new();
        let len = write_v1(&mut file, 41, &[&a, &b]).unwrap();
        assert_eq!(len, file.len() as u64);
        let chunk = Chunk::parse(file.clone()).unwrap();
        assert_eq!((chunk.first_line(), chunk.lines()), (41, 4));
        assert!(!chunk.extendable());
        assert_eq!(chunk.line(2).unwrap(), styled());
        assert_eq!(chunk.line(3).unwrap(), line("tail", false));
        for at in 0..file.len() {
            let mut damaged = file.clone();
            damaged[at] ^= 0x10;
            assert!(Chunk::parse(damaged).is_err(), "flip at byte {at} went unnoticed");
        }
        for len in 0..file.len() {
            assert!(Chunk::parse(file[..len].to_vec()).is_err(), "truncated to {len}");
        }
    }

    #[test]
    fn frames_taken_back_give_their_records() {
        let a = records(&[line("one", false), line("", false)]);
        let b = records(&[styled()]);
        let file = encoded(5, &[&a, &b]);
        let (_, chain) = header(5);
        let back = Records::from_frames(&file[HEADER_LEN..], chain).unwrap();
        let mut both = a.clone();
        both.extend_from_frame(b.ends.iter().copied(), &b.bytes);
        assert_eq!(back, both);
        assert_eq!(back.lines(), 3);
        assert!(Records::from_frames(&file[HEADER_LEN..], chain ^ 1).is_err());
    }

    #[test]
    fn a_record_that_is_not_a_valid_line_is_an_error_not_a_panic() {
        // A control character in the text: valid protobuf, invalid domain line.
        let mut bad = Records::default();
        pb::Line { text: "a\u{1b}[2J".into(), ..pb::Line::default() }
            .encode(&mut bad.bytes)
            .unwrap();
        bad.ends.push(bad.bytes.len() as u32);
        let chunk = Chunk::parse(encoded(0, &[&bad])).unwrap();
        assert_eq!(chunk.line(0), Err("a line breaks the domain rules"));
        // Garbage bytes.
        let garbage = Records { bytes: vec![0xff; 9], ends: vec![9] };
        let chunk = Chunk::parse(encoded(0, &[&garbage])).unwrap();
        assert_eq!(chunk.line(0), Err("a line does not decode"));
    }

    #[test]
    fn truncate_drops_trailing_lines() {
        let mut r = records(&[line("a", false), line("bb", false), line("ccc", false)]);
        let before = r.file_bytes();
        r.truncate(1);
        assert_eq!(r, records(&[line("a", false)]));
        assert!(r.file_bytes() < before);
        r.truncate(0);
        assert!(r.is_empty() && r.file_bytes() == 0);
    }
}
