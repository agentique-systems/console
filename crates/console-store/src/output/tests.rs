//! Crash tests of the write path (module documentation): failpoints at every step, writers
//! dropped mid-chunk, reopen; then no row references a missing chunk, every committed line
//! reads back exactly, line ranges cross chunk boundaries, and the acknowledged sequence
//! matches the lines it covers.

use std::path::{Path, PathBuf};

use console_domain::ids::{CellId, RunId};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use proptest::prelude::*;
use tempfile::TempDir;

use super::*;
use crate::store::Failpoint;
use crate::testing::{
    Notebook, assert_chunk_files_match_rows, assert_no_row_without_its_chunk, files_under, line,
    notebook, start_run,
};
use crate::{Store, StoreError};

const STREAMS: usize = 3;

/// What the store must hold: per stream, the committed lines and the first kept line, and the
/// acknowledged sequence.
#[derive(Debug, Default, Clone)]
struct Model {
    committed: [u64; STREAMS],
    first: [u64; STREAMS],
    acked: u64,
}

impl Model {
    fn size(&self, stream: usize) -> OutputSize {
        let mut size = OutputSize {
            lines: self.committed[stream],
            first_line: self.first[stream],
            ..OutputSize::default()
        };
        let mut open: Option<u64> = None;
        for l in (0..self.committed[stream]).map(|i| line(stream, i)) {
            size.bytes += l.text.text().len() as u64;
            let width = open.unwrap_or(0) + u64::from(l.cells);
            size.longest_line_cells = size.longest_line_cells.max(width);
            open = l.continues.then_some(width);
        }
        size
    }
}

struct Harness {
    _dir: TempDir,
    root: PathBuf,
    /// `None` only while the process is "dead".
    store: Option<Store>,
    notebook: Notebook,
    runs: Vec<RunId>,
    writers: Vec<OutputWriter>,
    model: Model,
}

impl Harness {
    fn new() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let mut store = Store::open(&root).unwrap();
        let mut first = notebook(&mut store);
        // Only one run of a kernel session runs at a time, so each stream gets a kernel
        // session of its own: one surface per stream.
        let mut runs = vec![start_run(&mut store, &mut first, "first")];
        for i in 1..STREAMS {
            let mut other = notebook(&mut store);
            runs.push(start_run(&mut store, &mut other, &format!("stream {i}")));
        }
        let writers =
            runs.iter().map(|r| store.output_writer(OutputSource::Run(*r)).unwrap()).collect();
        Harness {
            _dir: dir,
            root,
            store: Some(store),
            notebook: first,
            runs,
            writers,
            model: Model::default(),
        }
    }

    fn store(&self) -> &Store {
        self.store.as_ref().unwrap()
    }

    fn store_mut(&mut self) -> &mut Store {
        self.store.as_mut().unwrap()
    }

    fn source(&self, stream: usize) -> OutputSource {
        OutputSource::Run(self.runs[stream])
    }

    /// The process dies: everything in memory is gone.
    fn kill(&mut self) {
        self.writers.clear();
        self.store = None;
    }

    /// The process dies and starts again: the store is opened, writers are created anew.
    fn crash(&mut self) {
        self.kill();
        // The state exactly as the crash left it, before the store's own recovery.
        assert_no_row_without_its_chunk(&self.root);
        let store = Store::open(&self.root).unwrap();
        let recovery = store.recovery();
        assert_eq!(recovery.chunks_missing, 0, "{recovery:?}");
        assert_eq!(recovery.leftover, 0, "{recovery:?}");
        self.writers = (0..STREAMS).map(|s| store.output_writer(self.source(s)).unwrap()).collect();
        self.store = Some(store);
        self.check_all();
    }

    fn append(&mut self, stream: usize, count: u64) {
        let writer = &mut self.writers[stream];
        let start = writer.next_line();
        let lines: Vec<LogicalLine> = (start..start + count).map(|i| line(stream, i)).collect();
        match writer.append(start, &lines) {
            Ok(n) => assert_eq!(n as u64, count),
            Err(StoreError::WriterFull { .. }) => assert_eq!(writer.next_line(), start),
            Err(err) => panic!("append: {err}"),
        }
    }

    /// Publishes the selected writers and acknowledges one more sequence number, all in one
    /// transaction, stopping at `fail` if set; a stop is a crash.
    fn publish(&mut self, mask: u8, fail: Option<Failpoint>) {
        let pending: Vec<u64> = self.writers.iter().map(OutputWriter::next_line).collect();
        let kernel = self.notebook.kernel.id();
        let store = self.store.as_mut().unwrap();
        store.arm(fail);
        let mut txn = store.begin().unwrap();
        let mut outcome: Result<(), StoreError> = Ok(());
        for (stream, writer) in self.writers.iter_mut().enumerate() {
            if mask & (1 << stream) != 0 && outcome.is_ok() {
                outcome = txn.publish(writer).map(drop);
            }
        }
        if outcome.is_ok() {
            outcome = txn.set_acked_seq(kernel, self.model.acked + 1);
        }
        let committed = match outcome {
            Ok(()) => txn.commit().map(drop),
            Err(err) => {
                drop(txn);
                Err(err)
            }
        };
        store.arm(None);
        let applied = match &committed {
            Ok(()) | Err(StoreError::Failpoint(Failpoint::AfterCommit)) => true,
            Err(StoreError::Failpoint(_)) => false,
            Err(err) => panic!("publish: {err}"),
        };
        if applied {
            for (stream, lines) in pending.iter().enumerate() {
                if mask & (1 << stream) != 0 {
                    self.model.committed[stream] = *lines;
                }
            }
            self.model.acked += 1;
        }
        if committed.is_err() {
            self.crash();
        } else {
            for stream in 0..STREAMS {
                assert_eq!(self.writers[stream].durable().lines, self.model.committed[stream]);
            }
        }
    }

    /// Publishes the selected writers and an acknowledgement into a transaction that is then
    /// dropped, without a commit and without a crash: the store keeps nothing of it, the
    /// writers keep their pending lines, and a rewritten open chunk on disk now holds lines
    /// its row does not describe. The same writers publish again later.
    fn abandon(&mut self, mask: u8) {
        let before: Vec<u64> = self.writers.iter().map(OutputWriter::next_line).collect();
        let kernel = self.notebook.kernel.id();
        let store = self.store.as_mut().unwrap();
        let mut txn = store.begin().unwrap();
        for (stream, writer) in self.writers.iter_mut().enumerate() {
            if mask & (1 << stream) != 0 {
                txn.publish(writer).unwrap();
            }
        }
        txn.set_acked_seq(kernel, self.model.acked + 1).unwrap();
        drop(txn);
        for (stream, next) in before.iter().enumerate() {
            assert_eq!(self.writers[stream].next_line(), *next, "pending lines are kept");
            assert_eq!(self.writers[stream].durable().lines, self.model.committed[stream]);
        }
        self.check_all();
    }

    fn remove(&mut self, stream: usize, first: u64) {
        let first = first.min(self.model.committed[stream]);
        let source = self.source(stream);
        let mut txn = self.store_mut().begin().unwrap();
        let size = txn.remove_output(source, first).unwrap();
        let committed = txn.commit().unwrap();
        assert_eq!(committed.leftover, 0);
        self.model.first[stream] = self.model.first[stream].max(first);
        assert_eq!(size.first_line, self.model.first[stream]);
    }

    fn check_read(&self, stream: usize, start: u64, len: u64) {
        let got = self.store().read_lines(self.source(stream), start..start + len).unwrap();
        let committed = self.model.committed[stream];
        let first = start.max(self.model.first[stream]).min(committed);
        let end = (start + len).min(committed).max(first);
        let expected: Vec<LogicalLine> = (first..end).map(|i| line(stream, i)).collect();
        assert_eq!(got.first, first, "stream {stream} range {start}+{len}");
        assert_eq!(got.lines, expected, "stream {stream} range {start}+{len}");
    }

    fn check_all(&self) {
        for stream in 0..STREAMS {
            let size = self.store().output_size(self.source(stream)).unwrap();
            assert_eq!(size, self.model.size(stream), "stream {stream}");
            self.check_read(stream, 0, self.model.committed[stream] + 5);
        }
        assert_eq!(self.store().acked_seq(self.notebook.kernel.id()).unwrap(), self.model.acked);
    }

    fn chunk(&self, stream: usize, seq: u64) -> PathBuf {
        chunk_path(&self.root.join("output"), self.source(stream), seq)
    }
}

#[derive(Debug, Clone)]
enum Op {
    Append { stream: usize, count: u64 },
    Publish { mask: u8, fail: Option<Failpoint> },
    Abandon { mask: u8 },
    DropWriter { stream: usize },
    Crash,
    Read { stream: usize, start: u64, len: u64 },
    Remove { stream: usize, first: u64 },
}

fn failpoint() -> impl Strategy<Value = Option<Failpoint>> {
    prop_oneof![
        6 => Just(None),
        1 => Just(Some(Failpoint::ChunkBeforeRename)),
        1 => Just(Some(Failpoint::ChunkAfterPublish)),
        1 => Just(Some(Failpoint::BeforeCommit)),
        1 => Just(Some(Failpoint::AfterCommit)),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let stream = 0..STREAMS;
    prop_oneof![
        8 => (stream.clone(), prop_oneof![3 => 1u64..30, 1 => 200u64..900])
            .prop_map(|(stream, count)| Op::Append { stream, count }),
        6 => (1u8..8, failpoint()).prop_map(|(mask, fail)| Op::Publish { mask, fail }),
        2 => (1u8..8).prop_map(|mask| Op::Abandon { mask }),
        1 => stream.clone().prop_map(|stream| Op::DropWriter { stream }),
        1 => Just(Op::Crash),
        3 => (stream.clone(), 0u64..1500, 1u64..400)
            .prop_map(|(stream, start, len)| Op::Read { stream, start, len }),
        1 => (stream, 0u64..1500).prop_map(|(stream, first)| Op::Remove { stream, first }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// Random interleavings of appends, publishes (some stopped by a failpoint, some rolled
    /// back without a crash), dropped writers, crashes, reads, and removals never leave a row
    /// without its chunk, and the store always holds exactly the committed lines.
    #[test]
    fn crashes_anywhere_in_the_write_path_keep_the_store_consistent(
        ops in proptest::collection::vec(op(), 1..40)
    ) {
        let mut h = Harness::new();
        for op in ops {
            match op {
                Op::Append { stream, count } => h.append(stream, count),
                Op::Publish { mask, fail } => h.publish(mask, fail),
                Op::Abandon { mask } => h.abandon(mask),
                Op::DropWriter { stream } => {
                    let source = h.source(stream);
                    h.writers[stream] = h.store().output_writer(source).unwrap();
                }
                Op::Crash => h.crash(),
                Op::Read { stream, start, len } => h.check_read(stream, start, len),
                Op::Remove { stream, first } => h.remove(stream, first),
            }
        }
        h.check_all();
        h.crash();
        h.kill();
        assert_chunk_files_match_rows(&h.root);
    }
}

fn harness_with_open_chunk() -> Harness {
    let mut h = Harness::new();
    h.append(0, 10);
    h.publish(1, None);
    h
}

#[test]
fn a_rewritten_open_chunk_published_before_a_crash_keeps_its_row_valid() {
    let mut h = harness_with_open_chunk();
    let first_version = std::fs::read(h.chunk(0, 0)).unwrap();
    h.append(0, 5);
    // The rewrite is published under the same name; the rows still say 10 lines.
    h.publish(1, Some(Failpoint::ChunkAfterPublish));
    assert_ne!(std::fs::read(h.chunk(0, 0)).unwrap(), first_version, "rewritten in place");
    assert_eq!(h.store().recovery().chunk_orphans_removed, 0, "it has a row: not an orphan");
    assert_eq!(h.model.committed[0], 10);
    // The new writer starts a new chunk at line 10; chunk 0 keeps its extra lines on disk.
    h.append(0, 7);
    h.publish(1, None);
    assert!(h.chunk(0, 1).is_file());
    h.check_all();
    h.check_read(0, 8, 5);
}

/// A publish that fails after its chunk file is in place, in a transaction that goes on: the
/// acknowledgement commits, no chunk row does, the file is an orphan (new chunk) or an
/// extended open chunk, and the same writer publishes again.
#[test]
fn a_failed_publish_lets_the_transaction_commit_and_the_same_writer_retry() {
    for open in [false, true] {
        let mut h = if open { harness_with_open_chunk() } else { Harness::new() };
        let lines_before = h.model.committed[0];
        h.append(0, 4);
        let kernel = h.notebook.kernel.id();
        let store = h.store.as_mut().unwrap();
        store.arm(Some(Failpoint::ChunkAfterPublish));
        let mut txn = store.begin().unwrap();
        let err = txn.publish(&mut h.writers[0]).unwrap_err();
        assert!(matches!(err, StoreError::Failpoint(Failpoint::ChunkAfterPublish)), "{err:?}");
        txn.set_acked_seq(kernel, h.model.acked + 1).unwrap();
        txn.commit().unwrap();
        store.arm(None);
        h.model.acked += 1;

        // The acknowledgement is stored; no line or chunk row of the failed publish is.
        h.check_all();
        assert_eq!(h.writers[0].durable().lines, lines_before);
        assert_eq!(h.writers[0].pending_lines(), 4, "the writer kept its lines");
        let on_disk = chunk::Chunk::parse(std::fs::read(h.chunk(0, 0)).unwrap()).unwrap();
        assert_eq!(on_disk.lines() as u64, lines_before + 4, "open: {open}");

        // The same writer publishes again; everything reads back, also after a crash.
        h.publish(1, None);
        assert_eq!(h.model.committed[0], lines_before + 4);
        h.check_all();
        h.crash();
        assert_eq!(h.store().recovery().chunk_orphans_removed, 0, "the retry gave the file a row");
    }
}

#[test]
fn a_rolled_back_publish_is_published_again_by_the_same_writer() {
    let mut h = harness_with_open_chunk();
    h.append(0, 5);
    h.abandon(1);
    // The open chunk on disk holds 15 lines; its row still says 10.
    let on_disk = chunk::Chunk::parse(std::fs::read(h.chunk(0, 0)).unwrap()).unwrap();
    assert_eq!(on_disk.lines(), 15);
    assert_eq!(h.store().output_size(h.source(0)).unwrap().lines, 10);
    // The same writer still holds lines 10..15, appends more, and rewrites the chunk again.
    h.append(0, 3);
    h.publish(1, None);
    assert_eq!(h.model.committed[0], 18);
    assert!(!h.chunk(0, 1).exists(), "the open chunk was rewritten, not replaced");
    h.check_all();
    h.crash();
}

/// The bound behind `WRITER_BUDGET`: a line takes at most twice as many bytes in a chunk
/// file as in the output message that carried it (a length-delimited `Line` field).
#[test]
fn a_line_takes_at_most_twice_its_message_bytes_in_a_chunk_file() {
    use prost::Message as _;
    let message_bytes = |l: &LogicalLine| {
        let len = console_protocol::common::pb::Line::from(l).encoded_len();
        1 + prost::length_delimiter_len(len) + len
    };
    let mut lines: Vec<LogicalLine> = (0..300).map(|i| line(1, i)).collect();
    lines.push(LogicalLine::default());
    lines.push(LogicalLine { continues: true, ..LogicalLine::default() });
    for l in &lines {
        let mut records = chunk::Records::default();
        records.push(l);
        assert!(records.file_bytes() <= 2 * message_bytes(l), "{l:?}");
    }
    let blank = LogicalLine::default();
    let mut records = chunk::Records::default();
    records.push(&blank);
    assert_eq!((records.file_bytes(), message_bytes(&blank)), (4, 2), "the worst case");
}

#[test]
fn a_new_chunk_published_before_a_crash_is_an_orphan_collected_at_open() {
    let mut h = Harness::new();
    h.append(1, 3);
    h.publish(2, Some(Failpoint::ChunkAfterPublish));
    assert_eq!(h.store().recovery().chunk_orphans_removed, 1);
    assert_eq!(h.model.committed[1], 0);
    assert!(!h.chunk(1, 0).exists());
}

#[test]
fn an_unfinished_chunk_write_is_a_temporary_file_removed_at_open() {
    let mut h = Harness::new();
    h.append(2, 3);
    h.publish(4, Some(Failpoint::ChunkBeforeRename));
    assert_eq!(h.store().recovery().temps_removed, 1);
    assert!(files_under(&h.root.join("output").join("tmp")).is_empty());
}

#[test]
fn the_acknowledged_sequence_commits_with_the_lines_it_covers() {
    let mut h = Harness::new();
    h.append(0, 4);
    h.publish(1, Some(Failpoint::BeforeCommit));
    assert_eq!((h.model.acked, h.model.committed[0]), (0, 0), "neither lines nor ack");
    h.append(0, 4);
    h.publish(1, None);
    assert_eq!((h.model.acked, h.model.committed[0]), (1, 4), "both");
    h.crash();
}

#[test]
fn a_dropped_writer_loses_only_unpublished_lines() {
    let mut h = harness_with_open_chunk();
    h.append(0, 20);
    h.writers[0] = h.store().output_writer(h.source(0)).unwrap();
    assert_eq!(h.writers[0].next_line(), 10);
    h.append(0, 3);
    h.publish(1, None);
    h.check_all();
}

#[test]
fn an_open_chunk_removed_by_retention_is_not_rewritten() {
    let mut h = harness_with_open_chunk();
    h.remove(0, 10);
    assert!(!h.chunk(0, 0).exists(), "removed after the commit");
    h.append(0, 3);
    h.publish(1, None);
    assert!(!h.chunk(0, 0).exists(), "the removed open chunk must not come back");
    assert!(h.chunk(0, 1).is_file());
    h.check_all();
    h.check_read(0, 0, 100);
}

#[test]
fn removed_output_files_left_by_a_crash_after_the_commit_are_collected() {
    let mut h = harness_with_open_chunk();
    let source = h.source(0);
    let store = h.store_mut();
    store.arm(Some(Failpoint::AfterCommit));
    let mut txn = store.begin().unwrap();
    txn.remove_output(source, 10).unwrap();
    assert!(matches!(txn.commit(), Err(StoreError::Failpoint(Failpoint::AfterCommit))));
    h.model.first[0] = 10;
    assert!(h.chunk(0, 0).exists(), "rows go first, files after");
    h.crash();
    assert_eq!(h.store().recovery().chunk_orphans_removed, 1);
    assert!(!h.chunk(0, 0).exists());
}

#[test]
fn small_publishes_rewrite_one_open_chunk_until_it_is_full() {
    let mut h = Harness::new();
    let mut publishes = 0;
    while h.store().output_size(h.source(0)).unwrap().bytes < 3 * OPEN_CHUNK_BYTES as u64 {
        h.append(0, 20);
        h.publish(1, None);
        publishes += 1;
    }
    let chunks = files_under(&h.root.join("output")).len();
    assert!(chunks >= 3 && chunks < publishes / 2, "{chunks} chunks for {publishes} publishes");
    h.check_all();
}

#[test]
fn reading_a_missing_or_damaged_chunk_is_a_typed_error() {
    let mut h = harness_with_open_chunk();
    let source = h.source(0);
    let chunk = h.chunk(0, 0);
    let mut bytes = std::fs::read(&chunk).unwrap();
    let inside_last_record = bytes.len() - 6;
    bytes[inside_last_record] ^= 1;
    std::fs::write(&chunk, &bytes).unwrap();
    let err = h.store().read_lines(source, 0..3).unwrap_err();
    assert!(matches!(err, StoreError::ChunkCorrupt { seq: 0, .. }), "{err:?}");
    std::fs::remove_file(&chunk).unwrap();
    let err = h.store().read_lines(source, 0..3).unwrap_err();
    assert!(matches!(err, StoreError::ChunkMissing { seq: 0, .. }), "{err:?}");

    h.kill();
    let reopened = Store::open(&h.root).unwrap();
    assert_eq!(reopened.recovery().chunks_missing, 1, "reported, never produced");
}

#[test]
fn appends_skip_resent_lines_refuse_gaps_and_respect_the_budget() {
    let mut h = Harness::new();
    let lines: Vec<LogicalLine> = (0..5).map(|i| line(0, i)).collect();
    let writer = &mut h.writers[0];
    assert_eq!(writer.append(0, &lines[..3]).unwrap(), 3);
    assert_eq!(writer.append(1, &lines[1..5]).unwrap(), 2, "lines 1 and 2 were held already");
    assert_eq!(writer.append(0, &lines[..2]).unwrap(), 0);
    let err = writer.append(7, &lines[..1]).unwrap_err();
    assert!(matches!(err, StoreError::OutputGap { expected: 5, got: 7 }), "{err:?}");

    // The largest line the domain allows: 16 KiB of text and 32 links of 8 KiB each.
    let text = "x".repeat(console_domain::limits::MAX_TEXT_BYTES);
    let links = (0..console_domain::limits::MAX_LINKS_PER_LINE as u32)
        .map(|i| console_domain::output::Link {
            start: i,
            len: 1,
            uri: "u".repeat(console_domain::limits::MAX_LINK_URI_BYTES),
        })
        .collect();
    let big = LogicalLine {
        text: console_domain::output::StyledText::new(text, Vec::new(), links).unwrap(),
        cells: 16_384,
        continues: false,
    };
    let mut appended = 0u64;
    loop {
        let next = writer.next_line();
        match writer.append(next, std::slice::from_ref(&big)) {
            Ok(1) => appended += 1,
            Err(StoreError::WriterFull { pending, budget }) => {
                assert_eq!(budget, WRITER_BUDGET);
                assert!(pending <= WRITER_BUDGET);
                assert_eq!(writer.next_line(), next, "nothing appended on refusal");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(appended >= 3, "a few of the largest lines fit the budget");
    assert!(writer.pending_bytes() <= WRITER_BUDGET);
    h.publish(1, None);
    assert_eq!(h.writers[0].pending_lines(), 0);
    // After the publish the writer is empty again, so the largest line fits.
    let next = h.writers[0].next_line();
    assert_eq!(h.writers[0].append(next, std::slice::from_ref(&big)).unwrap(), 1);
}

#[test]
fn a_second_writer_that_publishes_is_refused() {
    let mut h = Harness::new();
    let mut second = h.store().output_writer(h.source(0)).unwrap();
    h.append(0, 3);
    h.publish(1, None);
    second.append(0, &[line(0, 0)]).unwrap();
    let mut txn = h.store_mut().begin().unwrap();
    let err = txn.publish(&mut second).unwrap_err();
    assert!(matches!(err, StoreError::StaleWriter { .. }), "{err:?}");
}

#[test]
fn file_names_round_trip_and_only_canonical_names_parse() {
    let run = OutputSource::Run(RunId::new());
    let cell = OutputSource::Cell(CellId::new());
    for (source, seq) in [(run, 0), (cell, 7), (run, u64::from(u32::MAX) + 1), (cell, u64::MAX)] {
        let path = chunk_path(Path::new("out"), source, seq);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(parse_file_name(name), Some((source, seq)), "{name}");
        assert_eq!(path.parent().unwrap().file_name().unwrap().to_str().unwrap(), shard_of(source));
        for bad in [name.to_uppercase(), name.replace(".chunk", ".tmp"), format!("{name}x")] {
            assert_eq!(parse_file_name(&bad), None, "{bad}");
        }
    }
    let padded = file_name(run, 5).replace("-00000005", "-000000005");
    assert_eq!(parse_file_name(&padded), None, "extra leading zero");
    assert_eq!(parse_file_name("r00-00000000.chunk"), None);
}
