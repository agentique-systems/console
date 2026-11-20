//! Chunk files: the fine level of a stream's line index (spec §10.1 "append-only chunk files
//! per run, plus a line index").
//!
//! # Format (version 1)
//!
//! All integers little-endian.
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 8 | magic `CNSLOUT` followed by the format version byte `0x01` |
//! | 8 | 8 | index of the chunk's first line in its stream |
//! | 16 | 4 | number of lines `N` |
//! | 20 | 4 | length `R` of the records area in bytes |
//! | 24 | 4·N | end offset of each record within the records area, non-decreasing; the last is `R` |
//! | 24 + 4·N | R | the records: each line as a `console.common.v1.Line` message (the C-2.0 wire form) |
//! | 24 + 4·N + R | 4 | CRC-32 (IEEE 802.3) of every preceding byte |
//!
//! Record `i` spans `[end[i-1], end[i])` with `end[-1] = 0`; an empty line encodes to zero
//! bytes. The offset table maps a line to its record without decoding the others, and the
//! checksum catches a file that changed after it was published. A chunk file is written whole
//! and published atomically; it is never modified in place.

use std::io::{self, Write};

use console_domain::output::LogicalLine;
use console_protocol::common::pb;
use prost::Message as _;

use super::crc::Crc32;

/// Magic and format version at the start of every chunk file.
pub(crate) const MAGIC: [u8; 8] = *b"CNSLOUT\x01";
const HEADER_LEN: usize = 24;
const TRAILER_LEN: usize = 4;
/// Bytes of a chunk file that do not depend on its lines: header and checksum.
pub(crate) const FIXED_LEN: usize = HEADER_LEN + TRAILER_LEN;
/// Bytes of the offset table per line.
const OFFSET_LEN: usize = 4;

/// Largest chunk file the reader accepts. A chunk file holds at most an open chunk (smaller
/// than `OPEN_CHUNK_BYTES`) and the writer's budget of unflushed lines, both measured as the
/// file bytes they take (spec §10.3: about 1.1 MiB), so anything larger is not a file this
/// store wrote, and reading it would allocate without bound.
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

    /// Bytes of the records alone.
    fn record_bytes(&self) -> usize {
        self.bytes.len()
    }

    /// True when it holds no line.
    pub(crate) fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// `self` followed by `other`.
    pub(crate) fn concat(&self, other: &Records) -> Records {
        let base = u32::try_from(self.bytes.len()).unwrap_or(u32::MAX);
        let mut bytes = Vec::with_capacity(self.bytes.len() + other.bytes.len());
        bytes.extend_from_slice(&self.bytes);
        bytes.extend_from_slice(&other.bytes);
        let mut ends = Vec::with_capacity(self.ends.len() + other.ends.len());
        ends.extend_from_slice(&self.ends);
        ends.extend(other.ends.iter().map(|end| end.saturating_add(base)));
        Records { bytes, ends }
    }
}

/// A writer that keeps a running CRC-32 of everything written through it.
struct Checksummed<W> {
    inner: W,
    crc: Crc32,
    written: u64,
}

impl<W: Write> Checksummed<W> {
    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_all(bytes)?;
        self.crc.update(bytes);
        self.written += bytes.len() as u64;
        Ok(())
    }
}

/// Writes a chunk holding the lines of `parts`, in order, the first of which is line
/// `first_line` of its stream. Returns the file length.
pub(crate) fn write(out: impl Write, first_line: u64, parts: &[&Records]) -> io::Result<u64> {
    let too_large = || io::Error::new(io::ErrorKind::InvalidInput, "chunk too large");
    let lines: usize = parts.iter().map(|p| p.lines()).sum();
    let records: usize = parts.iter().map(|p| p.record_bytes()).sum();
    let mut out = Checksummed { inner: io::BufWriter::new(out), crc: Crc32::new(), written: 0 };
    out.put(&MAGIC)?;
    out.put(&first_line.to_le_bytes())?;
    out.put(&u32::try_from(lines).map_err(|_| too_large())?.to_le_bytes())?;
    out.put(&u32::try_from(records).map_err(|_| too_large())?.to_le_bytes())?;
    let mut base = 0u32;
    for part in parts {
        for end in &part.ends {
            out.put(&end.checked_add(base).ok_or_else(too_large)?.to_le_bytes())?;
        }
        base = base.checked_add(part.ends.last().copied().unwrap_or(0)).ok_or_else(too_large)?;
    }
    for part in parts {
        out.put(&part.bytes)?;
    }
    let crc = out.crc.finish();
    out.put(&crc.to_le_bytes())?;
    out.inner.flush()?;
    Ok(out.written)
}

/// A chunk file whose structure and checksum have been verified.
#[derive(Debug)]
pub(crate) struct Chunk {
    bytes: Vec<u8>,
    first_line: u64,
    lines: usize,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0u8; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(word)
}

impl Chunk {
    /// Verifies a whole chunk file: magic, lengths, offsets, and checksum. The reason names
    /// the first check that failed.
    pub(crate) fn parse(bytes: Vec<u8>) -> Result<Chunk, &'static str> {
        if bytes.len() < HEADER_LEN + TRAILER_LEN || bytes[..8] != MAGIC {
            return Err("not a chunk file of this format");
        }
        let mut word = [0u8; 8];
        word.copy_from_slice(&bytes[8..16]);
        let first_line = u64::from_le_bytes(word);
        let lines = u32_at(&bytes, 16) as usize;
        let records = u32_at(&bytes, 20) as usize;
        let expected = lines
            .checked_mul(4)
            .and_then(|table| table.checked_add(HEADER_LEN + TRAILER_LEN))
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
            let end = u32_at(&bytes, HEADER_LEN + 4 * i);
            if end < previous {
                return Err("record offsets decrease");
            }
            previous = end;
        }
        if previous as usize != records {
            return Err("record offsets do not end at the records length");
        }
        Ok(Chunk { bytes, first_line, lines })
    }

    /// Index of the first line in its stream.
    pub(crate) fn first_line(&self) -> u64 {
        self.first_line
    }

    /// Number of lines in the file.
    pub(crate) fn lines(&self) -> usize {
        self.lines
    }

    /// Length of the file, which is what the parsed chunk holds in memory.
    pub(crate) fn file_len(&self) -> usize {
        self.bytes.len()
    }

    /// Decodes line `i` of the chunk (0-based within the chunk) and checks it as the domain
    /// does for any line from outside (spec §12.1).
    pub(crate) fn line(&self, i: usize) -> Result<LogicalLine, &'static str> {
        if i >= self.lines {
            return Err("line beyond the chunk");
        }
        let start = if i == 0 { 0 } else { u32_at(&self.bytes, HEADER_LEN + 4 * (i - 1)) };
        let end = u32_at(&self.bytes, HEADER_LEN + 4 * i);
        let records = HEADER_LEN + 4 * self.lines;
        let record = &self.bytes[records + start as usize..records + end as usize];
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

    fn encoded(first_line: u64, parts: &[&Records]) -> Vec<u8> {
        let mut out = Vec::new();
        let len = write(&mut out, first_line, parts).unwrap();
        assert_eq!(len, out.len() as u64);
        out
    }

    #[test]
    fn lines_round_trip_with_styles_links_and_empty_records() {
        let a = vec![line("one", false), line("", false), styled()];
        let b = vec![line("x".repeat(100).as_str(), true), line("tail", false)];
        let (ra, rb) = (records(&a), records(&b));
        let chunk = Chunk::parse(encoded(41, &[&ra, &rb])).unwrap();
        assert_eq!((chunk.first_line(), chunk.lines()), (41, 5));
        let all: Vec<_> = a.iter().chain(&b).cloned().collect();
        for (i, expected) in all.iter().enumerate() {
            assert_eq!(&chunk.line(i).unwrap(), expected, "line {i}");
        }
        assert!(chunk.line(5).is_err());
        // Concatenation gives the same file as writing the parts.
        assert_eq!(encoded(41, &[&ra.concat(&rb)]), encoded(41, &[&ra, &rb]));
    }

    #[test]
    fn an_empty_chunk_is_well_formed() {
        let chunk = Chunk::parse(encoded(0, &[])).unwrap();
        assert_eq!(chunk.lines(), 0);
    }

    #[test]
    fn file_bytes_predict_the_file_length_even_for_empty_lines() {
        let blank = records(&vec![line("", false); 1000]);
        assert_eq!(blank.record_bytes(), 0, "an empty line has no record byte");
        assert_eq!(blank.file_bytes(), 4000, "but each takes its offset entry");
        let mixed = records(&[line("a", false), styled(), line("", true)]);
        let file = encoded(3, &[&blank, &mixed]);
        assert_eq!(file.len(), FIXED_LEN + blank.file_bytes() + mixed.file_bytes());
        assert_eq!(Chunk::parse(file).unwrap().line(999).unwrap(), line("", false));
    }

    #[test]
    fn every_damage_is_detected() {
        let file = encoded(7, &[&records(&[line("alpha", false), styled()])]);
        assert!(Chunk::parse(file.clone()).is_ok());
        for at in 0..file.len() {
            let mut damaged = file.clone();
            damaged[at] ^= 0x10;
            assert!(Chunk::parse(damaged).is_err(), "flip at byte {at} went unnoticed");
        }
        for len in 0..file.len() {
            assert!(Chunk::parse(file[..len].to_vec()).is_err(), "truncated to {len}");
        }
        let mut longer = file.clone();
        longer.push(0);
        assert!(Chunk::parse(longer).is_err());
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
