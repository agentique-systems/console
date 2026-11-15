//! Deterministic benchmark data for the document-delta stream (spec §6.5 "Streams").
//!
//! The messages are the real ones of contract C-1.0 (`session.proto`), in their real
//! envelope: `ServerFrame { document_delta: DocumentDelta { ops: [DocumentOp { rows:
//! RowsDelta { rows: [Row { text, runs: [StyleRun { fg: Color, bg: Color, .. }] }] } }] } }`.
//! The hot message is a terminal row update: a block ID, a revision, and N rows of
//! 80–200 bytes of UTF-8 text with 0–8 style runs each.
//!
//! Only the *content* is synthetic. It comes from a fixed-seed generator, so every run on
//! every machine encodes and decodes byte-identical messages (spec §2.4: results record the
//! dataset).

use console_protocol::pb;
use prost::Message;

/// Name of the dataset produced by this module; recorded in every result's conditions.
/// Change it whenever the generator changes, and whenever a schema change alters the
/// encoded bytes, because the numbers stop being comparable with stored baselines.
pub const DATASET: &str = "rows-delta-c1.0-v1";

/// Seed used by the codec benchmarks.
pub const DATASET_SEED: u64 = 0x00C0_FFEE_2026_1114;

/// Shortest row text in bytes.
pub const MIN_TEXT_BYTES: usize = 80;
/// Longest row text in bytes.
pub const MAX_TEXT_BYTES: usize = 200;
/// Largest number of style runs on a row.
pub const MAX_STYLE_RUNS: usize = 8;
/// Rows per `RowsDelta` in the large batch frame.
pub const BATCH_DELTA_ROWS: usize = 24;

/// SplitMix64: a tiny, well-distributed generator. Bench data must be reproducible and must
/// not pull in a dependency.
#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..bound` (`bound > 0`). The modulo bias is irrelevant for bench data.
    fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }

    /// A 16-byte entity ID (UUIDv7 in production, spec §3.3; random bytes here).
    fn id(&mut self) -> Vec<u8> {
        let mut id = Vec::with_capacity(16);
        id.extend_from_slice(&self.next_u64().to_be_bytes());
        id.extend_from_slice(&self.next_u64().to_be_bytes());
        id
    }
}

/// Non-ASCII characters found in real terminal output: accented Latin (2 bytes), box
/// drawing, arrows, and CJK (3 bytes), emoji (4 bytes).
const NON_ASCII: [char; 12] = ['é', 'ü', 'ß', '─', '│', '┌', '✓', '→', '漢', '字', '🚀', '🦀'];

/// One row's text: `MIN_TEXT_BYTES..=MAX_TEXT_BYTES` bytes, about 92 % printable ASCII
/// characters and 8 % multi-byte characters.
fn row_text(rng: &mut SplitMix64) -> String {
    let span = (MAX_TEXT_BYTES - MIN_TEXT_BYTES + 1) as u64;
    let target = MIN_TEXT_BYTES + rng.below(span) as usize;
    let mut text = String::with_capacity(MAX_TEXT_BYTES);
    while text.len() < target {
        let ch = if rng.below(100) < 8 {
            NON_ASCII[rng.below(NON_ASCII.len() as u64) as usize]
        } else {
            // Printable ASCII, 0x20..=0x7E.
            char::from(0x20 + rng.below(0x5F) as u8)
        };
        // Never exceed the upper bound: pad with a space when the character does not fit.
        if text.len() + ch.len_utf8() > MAX_TEXT_BYTES { text.push(' ') } else { text.push(ch) }
    }
    text
}

/// A cell colour: a third each theme default (absent), palette index, and 24-bit RGB.
fn color(rng: &mut SplitMix64) -> Option<pb::Color> {
    let color = match rng.below(3) {
        0 => return None,
        1 => pb::color::Color::Indexed(rng.below(256) as u32),
        _ => pb::color::Color::Rgb(rng.next_u64() as u32 & 0x00FF_FFFF),
    };
    Some(pb::Color { color: Some(color) })
}

/// 0–8 style runs of 1–16 cells each.
fn style_runs(rng: &mut SplitMix64) -> Vec<pb::StyleRun> {
    let count = rng.below(MAX_STYLE_RUNS as u64 + 1) as usize;
    (0..count)
        .map(|_| pb::StyleRun {
            cells: 1 + rng.below(16) as u32,
            fg: color(rng),
            bg: color(rng),
            // The seven attribute bits of `StyleRun.attrs`.
            attrs: rng.below(1 << 7) as u32,
            // One run in eight is a hyperlink.
            hyperlink: if rng.below(8) == 0 { 1 + rng.below(4) as u32 } else { 0 },
        })
        .collect()
}

fn rows_delta_from(rng: &mut SplitMix64, rows: usize) -> pb::RowsDelta {
    let first_row = rng.below(10_000);
    pb::RowsDelta {
        block_id: rng.id(),
        // A session that has been running for a while: a 3-byte varint.
        revision: 100_000 + rng.below(1_000_000),
        first_row,
        rows: (0..rows)
            .map(|_| pb::Row {
                text: row_text(rng),
                runs: style_runs(rng),
                soft_wrapped: rng.below(10) == 0,
            })
            .collect(),
        row_count: first_row + rows as u64,
        cursor: Some(pb::Cursor {
            col: rng.below(200) as u32,
            row: first_row + rows as u64,
            shape: pb::CursorShape::Bar as i32,
            visible: true,
            screen_first_row: None,
        }),
        // `base_revision` (contract C-1.2) is left at its default, which is not encoded, so
        // the payloads stay byte-identical to the stored baselines. Set it when baselines are
        // next taken (STATUS F-38): a real delta carries it (about 4 bytes).
        ..pb::RowsDelta::default()
    }
}

fn frame(document_id: Vec<u8>, seq: u64, deltas: Vec<pb::RowsDelta>) -> pb::ServerFrame {
    let ops = deltas
        .into_iter()
        .map(|rows| pb::DocumentOp { op: Some(pb::document_op::Op::Rows(rows)) })
        .collect();
    pb::ServerFrame {
        // 0: a stream frame.
        request_id: 0,
        body: Some(pb::server_frame::Body::DocumentDelta(pb::DocumentDelta {
            document_id,
            seq,
            ops,
        })),
    }
}

/// A `RowsDelta` replacing `rows` rows of one block, generated deterministically from `seed`.
#[must_use]
pub fn rows_delta(rows: usize, seed: u64) -> pb::RowsDelta {
    rows_delta_from(&mut SplitMix64(seed), rows)
}

/// A stream frame carrying one `DocumentDelta` with one `RowsDelta` of `rows` rows.
#[must_use]
pub fn delta_frame(rows: usize, seed: u64) -> pb::ServerFrame {
    let mut rng = SplitMix64(seed);
    let document_id = rng.id();
    let seq = 1 + rng.below(1_000_000);
    frame(document_id, seq, vec![rows_delta_from(&mut rng, rows)])
}

/// A stream frame carrying one `DocumentDelta` with the smallest number of distinct
/// [`BATCH_DELTA_ROWS`]-row `RowsDelta` ops whose encoded payload is at least
/// `min_payload_bytes` long (the "1 MiB frame of concatenated deltas" of the M0 benchmark).
#[must_use]
pub fn batch_frame(min_payload_bytes: usize, seed: u64) -> pb::ServerFrame {
    let mut rng = SplitMix64(seed);
    let document_id = rng.id();
    let seq = 1 + rng.below(1_000_000);
    let mut batch = frame(document_id, seq, Vec::new());
    while batch.encoded_len() < min_payload_bytes {
        let rows = rows_delta_from(&mut rng, BATCH_DELTA_ROWS);
        if let Some(pb::server_frame::Body::DocumentDelta(delta)) = &mut batch.body {
            delta.ops.push(pb::DocumentOp { op: Some(pb::document_op::Op::Rows(rows)) });
        }
    }
    batch
}

/// Sequence number of a [`sized_frame`]. A stream of such frames can be numbered
/// `STREAM_SEQ_BASE + i` for `i < 2^27` without changing the encoded size of a frame: every
/// value in that range is a 4-byte varint.
pub const STREAM_SEQ_BASE: u64 = 1 << 21;

/// A stream frame carrying one `DocumentDelta` whose encoded payload is as large as whole
/// rows allow without exceeding `max_payload_bytes`: distinct [`BATCH_DELTA_ROWS`]-row
/// `RowsDelta` ops, then one op with fewer rows to fill the remainder.
///
/// This is the frame a sender produces when it splits content at a size limit such as
/// `console_protocol::STREAM_FRAME_TARGET_LEN` (spec §6.5 "Streams"). The sequence number is
/// [`STREAM_SEQ_BASE`]. A limit too small for a single row gives a frame without ops.
#[must_use]
pub fn sized_frame(max_payload_bytes: usize, seed: u64) -> pb::ServerFrame {
    let mut rng = SplitMix64(seed);
    let document_id = rng.id();
    let mut sized = frame(document_id, STREAM_SEQ_BASE, Vec::new());
    loop {
        let mut rows = rows_delta_from(&mut rng, BATCH_DELTA_ROWS);
        let Some(pb::server_frame::Body::DocumentDelta(delta)) = &mut sized.body else {
            // `frame` always builds a document delta.
            return sized;
        };
        delta.ops.push(pb::DocumentOp { op: Some(pb::document_op::Op::Rows(rows.clone())) });
        if sized.encoded_len() <= max_payload_bytes {
            continue;
        }
        // The whole op does not fit: shorten it row by row until it does, or drop it.
        loop {
            rows.rows.pop();
            rows.row_count = rows.first_row + rows.rows.len() as u64;
            if let Some(cursor) = &mut rows.cursor {
                cursor.row = rows.row_count;
            }
            let Some(pb::server_frame::Body::DocumentDelta(delta)) = &mut sized.body else {
                return sized;
            };
            delta.ops.pop();
            if rows.rows.is_empty() {
                return sized;
            }
            delta.ops.push(pb::DocumentOp { op: Some(pb::document_op::Op::Rows(rows.clone())) });
            if sized.encoded_len() <= max_payload_bytes {
                return sized;
            }
        }
    }
}

/// Sets the sequence number of a `DocumentDelta` stream frame. Returns false, changing
/// nothing, for any other frame.
pub fn set_seq(frame: &mut pb::ServerFrame, seq: u64) -> bool {
    match &mut frame.body {
        Some(pb::server_frame::Body::DocumentDelta(delta)) => {
            delta.seq = seq;
            true
        }
        _ => false,
    }
}

/// The sequence number of a `DocumentDelta` stream frame; `None` for any other frame.
#[must_use]
pub fn seq_of(frame: &pb::ServerFrame) -> Option<u64> {
    match &frame.body {
        Some(pb::server_frame::Body::DocumentDelta(delta)) => Some(delta.seq),
        _ => None,
    }
}

/// Every `RowsDelta` op in `frame`, in order. Empty for any other frame.
#[must_use]
pub fn rows_ops(frame: &pb::ServerFrame) -> Vec<&pb::RowsDelta> {
    let Some(pb::server_frame::Body::DocumentDelta(delta)) = &frame.body else {
        return Vec::new();
    };
    delta
        .ops
        .iter()
        .filter_map(|op| match &op.op {
            Some(pb::document_op::Op::Rows(rows)) => Some(rows),
            _ => None,
        })
        .collect()
}

/// A keypress on its way to the daemon: `ClientFrame { session_input }` with a 16-byte
/// session ID and one byte of input. Decoding it is the daemon's first step on the M-03
/// path ("input received → delta sent", spec §2.4).
#[must_use]
pub fn input_frame() -> pb::ClientFrame {
    pb::ClientFrame {
        request_id: 4_242,
        operation_id: Vec::new(),
        body: Some(pb::client_frame::Body::SessionInput(pb::SessionInputRequest {
            session_id: (0x30..0x40).collect(),
            data: b"a".to_vec(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use console_protocol::{DEFAULT_MAX_FRAME_LEN, FrameCodec};

    use super::*;

    const MIB: usize = 1024 * 1024;

    #[test]
    fn rows_stay_inside_the_ranges_the_brief_specifies() {
        for seed in [0, 1, DATASET_SEED, u64::MAX] {
            let delta = rows_delta(200, seed);
            assert_eq!(delta.block_id.len(), 16);
            assert_eq!(delta.rows.len(), 200);
            assert_eq!(delta.row_count, delta.first_row + 200);
            for (i, row) in delta.rows.iter().enumerate() {
                assert!(
                    (MIN_TEXT_BYTES..=MAX_TEXT_BYTES).contains(&row.text.len()),
                    "seed {seed} row {i}: {} bytes",
                    row.text.len()
                );
                assert!(row.runs.len() <= MAX_STYLE_RUNS);
                for run in &row.runs {
                    assert!((1..=16).contains(&run.cells));
                    assert!(run.attrs < 128);
                }
            }
        }
    }

    #[test]
    fn the_benchmark_dataset_covers_the_whole_range() {
        // The numbers are only meaningful if the data really has short and long rows, rows
        // without and with the maximum number of runs, every colour form, and multi-byte
        // text.
        let delta = rows_delta(200, DATASET_SEED);
        let lens: Vec<usize> = delta.rows.iter().map(|r| r.text.len()).collect();
        assert!(*lens.iter().min().unwrap() < 90, "min {:?}", lens.iter().min());
        assert!(*lens.iter().max().unwrap() > 190, "max {:?}", lens.iter().max());
        assert!(delta.rows.iter().any(|r| r.runs.is_empty()));
        assert!(delta.rows.iter().any(|r| r.runs.len() == MAX_STYLE_RUNS));
        assert!(delta.rows.iter().any(|r| r.soft_wrapped));
        assert!(delta.rows.iter().any(|r| !r.soft_wrapped));
        for width in 2..=4 {
            assert!(
                delta.rows.iter().any(|r| r.text.chars().any(|c| c.len_utf8() == width)),
                "no {width}-byte characters"
            );
        }
        let total: usize = lens.iter().sum();
        let non_ascii: usize =
            delta.rows.iter().map(|r| r.text.bytes().filter(|b| !b.is_ascii()).count()).sum();
        let share = non_ascii as f64 / total as f64;
        assert!((0.05..0.35).contains(&share), "non-ASCII byte share {share}");

        let runs: Vec<&pb::StyleRun> = delta.rows.iter().flat_map(|r| &r.runs).collect();
        let colors: Vec<Option<pb::color::Color>> =
            runs.iter().flat_map(|run| [run.fg, run.bg]).map(|c| c.and_then(|c| c.color)).collect();
        assert!(colors.iter().any(Option::is_none));
        assert!(colors.iter().any(|c| matches!(c, Some(pb::color::Color::Indexed(_)))));
        assert!(colors.iter().any(|c| matches!(c, Some(pb::color::Color::Rgb(_)))));
        assert!(runs.iter().any(|run| run.hyperlink != 0));
        assert!(runs.iter().any(|run| run.hyperlink == 0));
    }

    #[test]
    fn generation_is_deterministic_and_seed_dependent() {
        assert_eq!(delta_frame(24, DATASET_SEED), delta_frame(24, DATASET_SEED));
        assert_ne!(delta_frame(24, DATASET_SEED), delta_frame(24, DATASET_SEED + 1));
        assert_eq!(batch_frame(64 * 1024, 7), batch_frame(64 * 1024, 7));
    }

    #[test]
    fn a_delta_frame_is_one_rows_op_in_a_document_delta_stream_frame() {
        let frame = delta_frame(24, DATASET_SEED);
        assert_eq!(frame.request_id, 0);
        let Some(pb::server_frame::Body::DocumentDelta(delta)) = &frame.body else {
            panic!("not a document delta: {frame:?}");
        };
        assert_eq!(delta.document_id.len(), 16);
        assert!(delta.seq > 0);
        assert_eq!(delta.ops.len(), 1);
        let ops = rows_ops(&frame);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].rows.len(), 24);
        assert!(ops[0].cursor.is_some());
        assert!(rows_ops(&pb::ServerFrame::default()).is_empty());
    }

    #[test]
    fn frames_round_trip_through_the_frame_codec() {
        let codec = FrameCodec::new();
        for rows in [0, 1, 24, 200] {
            let frame = delta_frame(rows, DATASET_SEED);
            let mut buf = BytesMut::new();
            codec.encode(&frame, &mut buf).unwrap();
            assert_eq!(buf.len(), 4 + frame.encoded_len());
            assert_eq!(codec.decode::<pb::ServerFrame>(&mut buf).unwrap(), Some(frame));
            assert!(buf.is_empty());
        }
        let input = input_frame();
        let mut buf = BytesMut::new();
        codec.encode(&input, &mut buf).unwrap();
        assert_eq!(codec.decode::<pb::ClientFrame>(&mut buf).unwrap(), Some(input));
    }

    #[test]
    fn the_batch_frame_is_the_smallest_batch_reaching_the_requested_size() {
        let frame = batch_frame(MIB, DATASET_SEED);
        let len = frame.encoded_len();
        assert!(len >= MIB, "{len}");
        assert!(len <= DEFAULT_MAX_FRAME_LEN);
        let ops = rows_ops(&frame);
        assert!(ops.len() > 100, "{}", ops.len());
        assert!(ops.iter().all(|d| d.rows.len() == BATCH_DELTA_ROWS));
        // Deltas are distinct, not one delta repeated.
        assert_ne!(ops[0], ops[1]);
        // Removing the last delta drops below the requested size.
        let mut smaller = frame.clone();
        if let Some(pb::server_frame::Body::DocumentDelta(delta)) = &mut smaller.body {
            delta.ops.pop();
        }
        assert!(smaller.encoded_len() < MIB, "{}", smaller.encoded_len());

        let codec = FrameCodec::new();
        let mut buf = BytesMut::new();
        codec.encode(&frame, &mut buf).unwrap();
        assert_eq!(codec.decode::<pb::ServerFrame>(&mut buf).unwrap(), Some(frame));
    }

    #[test]
    fn a_sized_frame_fills_its_limit_without_exceeding_it() {
        let codec = FrameCodec::new();
        for max in [16 * 1024, 64 * 1024, 256 * 1024, MIB] {
            let frame = sized_frame(max, DATASET_SEED);
            let len = frame.encoded_len();
            assert!(len <= max, "{len} > {max}");
            // One more row would not fit: a row with its runs is at most about 330 bytes.
            assert!(max - len < 400, "{max}: {} bytes unused", max - len);
            assert_eq!(seq_of(&frame), Some(STREAM_SEQ_BASE));

            let ops = rows_ops(&frame);
            let (last, full) = ops.split_last().unwrap();
            assert!(full.iter().all(|d| d.rows.len() == BATCH_DELTA_ROWS));
            assert!((1..=BATCH_DELTA_ROWS).contains(&last.rows.len()), "{}", last.rows.len());
            assert_eq!(last.row_count, last.first_row + last.rows.len() as u64);
            if full.len() > 1 {
                assert_ne!(full[0], full[1], "ops must be distinct");
            }

            assert_eq!(frame, sized_frame(max, DATASET_SEED));
            let mut buf = BytesMut::new();
            codec.encode(&frame, &mut buf).unwrap();
            assert_eq!(buf.len(), 4 + len);
            assert_eq!(codec.decode::<pb::ServerFrame>(&mut buf).unwrap(), Some(frame));
        }
    }

    #[test]
    fn numbering_a_stream_does_not_change_the_size_of_its_frames() {
        let mut frame = sized_frame(16 * 1024, DATASET_SEED);
        let len = frame.encoded_len();
        for seq in
            [STREAM_SEQ_BASE + 1, STREAM_SEQ_BASE + 1_000_000, STREAM_SEQ_BASE + (1 << 27) - 1]
        {
            assert!(set_seq(&mut frame, seq));
            assert_eq!(seq_of(&frame), Some(seq));
            assert_eq!(frame.encoded_len(), len, "seq {seq}");
        }
        let mut other = pb::ServerFrame::default();
        assert!(!set_seq(&mut other, 7));
        assert_eq!(seq_of(&other), None);
    }

    #[test]
    fn a_limit_too_small_for_one_row_gives_a_frame_without_ops() {
        for max in [0, 10, 60] {
            let frame = sized_frame(max, DATASET_SEED);
            assert!(rows_ops(&frame).is_empty(), "{max}");
            assert!(matches!(frame.body, Some(pb::server_frame::Body::DocumentDelta(_))));
        }
    }

    #[test]
    fn a_zero_size_batch_has_no_ops() {
        let frame = batch_frame(0, 1);
        assert!(rows_ops(&frame).is_empty());
        assert!(matches!(frame.body, Some(pb::server_frame::Body::DocumentDelta(_))));
    }
}
