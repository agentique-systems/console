//! Crash tests of the write path (module documentation): failpoints at every step, writes
//! that are never committed, writers dropped mid-chunk, removals under a writer, reopen; then
//! no row references a missing chunk, every committed line reads back exactly, line ranges
//! cross chunk boundaries, and the acknowledged sequence matches the lines it covers.

use std::path::{Path, PathBuf};

use console_domain::ids::{CellId, RunId};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use proptest::prelude::*;
use tempfile::TempDir;

use super::*;
use crate::store::Failpoint;
use crate::testing::{
    Notebook, assert_chunk_files_match_rows, assert_no_row_without_its_chunk, db_path, files_under,
    line, notebook, start_run,
};
use crate::{Store, StoreError};

const STREAMS: usize = 3;

/// Chunks of the tests take frames while smaller than this, so that a few lines start new
/// chunks.
const TEST_OPEN_BYTES: u64 = 4096;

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

fn open_store(root: &Path) -> Store {
    let mut store = Store::open(root).unwrap();
    store.set_open_chunk_bytes(TEST_OPEN_BYTES);
    store
}

impl Harness {
    fn new() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let mut store = open_store(&root);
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
        let store = open_store(&self.root);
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

    /// Writes a writer's lines to its chunk file without a transaction, stopping at `fail` if
    /// set; a stop is a crash. Nothing becomes durable or readable.
    fn write(&mut self, stream: usize, fail: Option<Failpoint>) {
        let next = self.writers[stream].next_line();
        let store = self.store.as_mut().unwrap();
        store.arm(fail);
        let written = store.write_output(&mut self.writers[stream]);
        store.arm(None);
        match written {
            Ok(()) => {
                let writer = &self.writers[stream];
                assert_eq!((writer.pending_lines(), writer.next_line()), (0, next));
                assert_eq!(writer.durable().lines, self.model.committed[stream]);
                self.check_all();
            }
            Err(StoreError::Failpoint(_)) => self.crash(),
            Err(err) => panic!("write: {err}"),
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

    /// Publishes the selected writers in the three steps of the write path, with `extra` more
    /// lines taken and written by each after its publication is prepared, and its flush on
    /// another thread (ADR-114, the daemon's flush thread); then acknowledges one more sequence
    /// number in the transaction that records them. Stops at `fail` if set; a stop is a crash.
    fn overlapped(&mut self, mask: u8, extra: u64, fail: Option<Failpoint>) {
        let selected: Vec<usize> = (0..STREAMS).filter(|s| mask & (1 << s) != 0).collect();
        let kernel = self.notebook.kernel.id();
        let store = self.store.as_mut().unwrap();
        store.arm(fail);
        let mut prepared: Vec<Option<(Publication, u64)>> = (0..STREAMS).map(|_| None).collect();
        let mut outcome: Result<(), StoreError> = Ok(());
        for &stream in &selected {
            let next = self.writers[stream].next_line();
            match store.prepare_publish(&mut self.writers[stream]) {
                Ok(publication) => prepared[stream] = publication.map(|p| (p, next)),
                Err(err) => {
                    outcome = Err(err);
                    break;
                }
            }
        }
        // Lines taken and written while the chunk files are flushed.
        if outcome.is_ok() {
            for &stream in &selected {
                let writer = &mut self.writers[stream];
                let start = writer.next_line();
                let lines: Vec<LogicalLine> =
                    (start..start + extra).map(|i| line(stream, i)).collect();
                match writer.append(start, &lines) {
                    Ok(_) | Err(StoreError::WriterFull { .. }) => {}
                    Err(err) => panic!("append: {err}"),
                }
                if let Err(err) = store.write_output(writer) {
                    outcome = Err(err);
                    break;
                }
            }
        }
        let mut durable: Vec<Option<(DurablePublication, u64)>> = std::thread::spawn(move || {
            prepared
                .into_iter()
                .map(|p| p.map(|(p, next)| (p.make_durable().unwrap(), next)))
                .collect()
        })
        .join()
        .unwrap();
        let mut recorded = [None; STREAMS];
        let committed = outcome.and_then(|()| {
            let mut txn = store.begin().unwrap();
            for (stream, writer) in self.writers.iter_mut().enumerate() {
                if let Some((publication, next)) = durable[stream].take() {
                    txn.record(writer, publication)?;
                    recorded[stream] = Some(next);
                }
            }
            txn.set_acked_seq(kernel, self.model.acked + 1)?;
            txn.commit().map(drop)
        });
        store.arm(None);
        let applied = match &committed {
            Ok(()) | Err(StoreError::Failpoint(Failpoint::AfterCommit)) => true,
            Err(StoreError::Failpoint(_)) => false,
            Err(err) => panic!("overlapped publish: {err}"),
        };
        if applied {
            for (stream, next) in recorded.iter().enumerate() {
                if let Some(next) = next {
                    self.model.committed[stream] = *next;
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
            self.check_all();
        }
    }

    /// Publishes the selected writers and an acknowledgement into a transaction that is then
    /// dropped, without a commit and without a crash: the store keeps nothing of it, the
    /// writers keep every line they did not record, and their chunk files now hold frames, or
    /// whole chunks under their final names, that no row records. The same writers publish
    /// again later.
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
            assert_eq!(self.writers[stream].next_line(), *next, "unrecorded lines are kept");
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

    /// The lines of a chunk file as a whole (every frame, recorded or not).
    fn lines_on_disk(&self, stream: usize, seq: u64) -> usize {
        chunk::Chunk::parse(std::fs::read(self.chunk(stream, seq)).unwrap()).unwrap().lines()
    }
}

#[derive(Debug, Clone)]
enum Op {
    Append { stream: usize, count: u64 },
    Write { stream: usize, fail: Option<Failpoint> },
    Publish { mask: u8, fail: Option<Failpoint> },
    Overlapped { mask: u8, extra: u64, fail: Option<Failpoint> },
    Abandon { mask: u8 },
    DropWriter { stream: usize },
    Crash,
    Read { stream: usize, start: u64, len: u64 },
    Remove { stream: usize, first: u64 },
}

fn failpoint() -> impl Strategy<Value = Option<Failpoint>> {
    prop_oneof![
        6 => Just(None),
        1 => Just(Some(Failpoint::ChunkAppended)),
        1 => Just(Some(Failpoint::ChunkBeforeRename)),
        1 => Just(Some(Failpoint::ChunkAfterRename)),
        1 => Just(Some(Failpoint::ChunkReopenFails)),
        1 => Just(Some(Failpoint::ChunkReclaimed)),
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
        4 => (stream.clone(), prop_oneof![5 => Just(None), 1 => Just(Some(Failpoint::ChunkAppended))])
            .prop_map(|(stream, fail)| Op::Write { stream, fail }),
        6 => (1u8..8, failpoint()).prop_map(|(mask, fail)| Op::Publish { mask, fail }),
        2 => (1u8..8, 0u64..60, failpoint())
            .prop_map(|(mask, extra, fail)| Op::Overlapped { mask, extra, fail }),
        2 => (1u8..8).prop_map(|mask| Op::Abandon { mask }),
        1 => stream.clone().prop_map(|stream| Op::DropWriter { stream }),
        1 => Just(Op::Crash),
        3 => (stream.clone(), 0u64..1500, 1u64..400)
            .prop_map(|(stream, start, len)| Op::Read { stream, start, len }),
        2 => (stream, 0u64..1500).prop_map(|(stream, first)| Op::Remove { stream, first }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// Random interleavings of appends, writes without a commit, publishes (some stopped by a
    /// failpoint, some rolled back without a crash, some in three steps with lines written
    /// while their chunk files are flushed on another thread), dropped writers, crashes, reads,
    /// and removals (also of the chunk a writer appends to) never leave a row without its
    /// chunk, and the store always holds exactly the committed lines.
    #[test]
    fn crashes_anywhere_in_the_write_path_keep_the_store_consistent(
        ops in proptest::collection::vec(op(), 1..48)
    ) {
        let mut h = Harness::new();
        for op in ops {
            match op {
                Op::Append { stream, count } => h.append(stream, count),
                Op::Write { stream, fail } => h.write(stream, fail),
                Op::Publish { mask, fail } => h.publish(mask, fail),
                Op::Overlapped { mask, extra, fail } => h.overlapped(mask, extra, fail),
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

/// Spec §10.2 with ADR-114: lines written to a chunk file are neither durable nor readable
/// until a commit records them; a crash before it loses them (they were never acknowledged).
#[test]
fn written_lines_are_recorded_only_by_a_commit() {
    let mut h = harness_with_open_chunk();
    h.append(0, 5);
    h.write(0, None);
    assert!(h.writers[0].unpublished());
    assert_eq!(h.lines_on_disk(0, 0), 15, "appended to the open chunk in place");
    assert_eq!(h.store().output_size(h.source(0)).unwrap().lines, 10);
    // Written lines are written once: a publish records them without writing them again.
    let len = std::fs::metadata(h.chunk(0, 0)).unwrap().len();
    h.publish(1, None);
    assert_eq!(std::fs::metadata(h.chunk(0, 0)).unwrap().len(), len);
    assert_eq!(h.model.committed[0], 15);
    assert!(!h.writers[0].unpublished());
    h.check_all();

    h.append(0, 4);
    h.write(0, None);
    assert_eq!(h.lines_on_disk(0, 0), 19);
    h.crash();
    assert_eq!(h.model.committed[0], 15, "the written lines went with the crash");
    assert_eq!(h.store().recovery().tails_truncated, 1);
    assert_eq!(h.lines_on_disk(0, 0), 15, "the open cut the chunk back to its recorded prefix");
    assert_eq!(h.writers[0].next_line(), 15);
    h.append(0, 3);
    h.publish(1, None);
    assert!(h.chunk(0, 1).is_file(), "a new writer starts a new chunk");
    assert_eq!(h.lines_on_disk(0, 0), 15, "and never appends to an earlier writer's");
    h.check_all();
}

#[test]
fn frames_appended_before_a_crash_are_never_served() {
    for fail in [Failpoint::ChunkAppended, Failpoint::ChunkAfterPublish] {
        let mut h = harness_with_open_chunk();
        let first_version = std::fs::read(h.chunk(0, 0)).unwrap();
        h.append(0, 5);
        // Appended in place (and with the second failpoint flushed); the row still says 10.
        // The crash's open cuts the frames after the recorded prefix off again.
        h.publish(1, Some(fail));
        assert_eq!(std::fs::read(h.chunk(0, 0)).unwrap(), first_version, "{fail:?}");
        assert_eq!(h.store().recovery().tails_truncated, 1, "{fail:?}");
        assert_eq!(h.store().recovery().chunk_orphans_removed, 0, "it has a row: not an orphan");
        assert_eq!(h.model.committed[0], 10);
        // The new writer starts a new chunk at line 10; chunk 0 keeps its extra lines on disk.
        h.append(0, 7);
        h.publish(1, None);
        assert!(h.chunk(0, 1).is_file());
        h.check_all();
        h.check_read(0, 8, 5);
    }
}

/// A publish that fails after its chunk file is durable, in a transaction that goes on: the
/// acknowledgement commits, no chunk row does, the file is an orphan under its final name (new
/// chunk) or holds frames after its recorded prefix (open chunk), and the same writer
/// publishes again without writing the lines again.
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
        assert!(h.writers[0].unpublished(), "the writer kept its lines");
        assert_eq!(h.writers[0].next_line(), lines_before + 4);
        assert_eq!(h.lines_on_disk(0, 0) as u64, lines_before + 4, "open: {open}");

        // The same writer publishes again; everything reads back, also after a crash.
        h.publish(1, None);
        assert_eq!(h.model.committed[0], lines_before + 4);
        assert_eq!(h.lines_on_disk(0, 0) as u64, lines_before + 4, "written once");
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
    assert_eq!(h.lines_on_disk(0, 0), 15);
    assert_eq!(h.store().output_size(h.source(0)).unwrap().lines, 10);
    // The same writer still holds lines 10..15, appends more, and appends them in place.
    h.append(0, 3);
    h.publish(1, None);
    assert_eq!(h.model.committed[0], 18);
    assert!(!h.chunk(0, 1).exists(), "the open chunk took them, no new chunk did");
    h.check_all();
    h.crash();
}

/// Retention or a clear removes the chunk a writer appends to while lines written to it are
/// not recorded yet: the next publish reads them back and records them in a new chunk.
#[test]
fn lines_written_to_a_removed_chunk_are_recorded_in_a_new_one() {
    let mut h = harness_with_open_chunk();
    h.append(0, 5);
    h.write(0, None);
    h.remove(0, 10);
    assert!(!h.chunk(0, 0).exists(), "the open chunk's file was removed after the commit");
    // The writer goes on writing to the file it holds.
    h.append(0, 2);
    h.write(0, None);
    h.append(0, 1);
    h.publish(1, None);
    assert_eq!((h.model.first[0], h.model.committed[0]), (10, 18));
    assert!(!h.chunk(0, 0).exists(), "the removed chunk never comes back");
    assert!(h.chunk(0, 1).is_file());
    h.check_all();
    h.check_read(0, 10, 8);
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
    for fail in [Failpoint::ChunkAfterRename, Failpoint::ChunkAfterPublish] {
        let mut h = Harness::new();
        h.append(1, 3);
        h.publish(2, Some(fail));
        assert_eq!(h.store().recovery().chunk_orphans_removed, 1, "{fail:?}");
        assert_eq!(h.model.committed[1], 0);
        assert!(!h.chunk(1, 0).exists());
    }
}

/// Spec §10.2 "a scanner cannot fail a publish": a chunk that cannot be opened again after its
/// publish is durable all the same; the commit goes through, the chunk is closed, and the next
/// write starts a new one.
#[test]
fn a_chunk_that_cannot_be_opened_again_after_its_publish_is_closed_not_failed() {
    let mut h = Harness::new();
    h.append(0, 3);
    h.publish(1, Some(Failpoint::ChunkReopenFails));
    assert_eq!(h.model.committed[0], 3, "committed");
    assert!(!h.writers[0].unpublished());
    h.check_all();
    h.append(0, 2);
    h.write(0, None);
    assert!(!h.chunk(0, 1).exists(), "written under a temporary name until its publish");
    h.publish(1, None);
    assert!(h.chunk(0, 1).is_file(), "the next write started a new chunk");
    assert_eq!(h.lines_on_disk(0, 0), 3, "the closed chunk was never written again");
    h.check_all();
    h.crash();
}

/// The flush rule in code: a row is never written for bytes that are not durable under their
/// chunk's final name; the publish refuses it before it reaches the database.
#[test]
fn a_row_for_bytes_that_are_not_durable_is_refused() {
    let durable = |h: &Harness, stream: usize| {
        let chunk = &h.writers[stream].chunks[0];
        chunk.check_durable(chunk.written)
    };
    let mut h = harness_with_open_chunk();
    assert!(durable(&h, 0).is_ok(), "published and flushed");
    let flushed = h.writers[0].chunks[0].written;
    h.append(0, 2);
    h.write(0, None);
    let err = durable(&h, 0).unwrap_err();
    assert!(matches!(err, StoreError::Corrupt { .. }), "appended, not flushed: {err:?}");
    assert!(h.writers[0].chunks[0].check_durable(flushed).is_ok(), "the flushed prefix is");
    let mut fresh = Harness::new();
    fresh.append(1, 2);
    fresh.write(1, None);
    let err = durable(&fresh, 1).unwrap_err();
    assert!(matches!(err, StoreError::Corrupt { .. }), "under a temporary name: {err:?}");
    h.publish(1, None);
    assert!(durable(&h, 0).is_ok());
    h.check_all();
}

/// ADR-114, the flush thread: a publication records exactly what was written when it was
/// prepared. Lines taken and written while its frames are flushed (on another thread) are
/// neither recorded nor lost: the next publication records them, and a crash before it cuts
/// them off like any unrecorded frames.
#[test]
fn a_publication_records_what_was_written_when_it_was_prepared() {
    for rollover in [false, true] {
        let mut h = harness_with_open_chunk();
        h.append(0, 5);
        h.write(0, None);
        let publication = h
            .store
            .as_ref()
            .unwrap()
            .prepare_publish(&mut h.writers[0])
            .unwrap()
            .expect("lines to record");
        assert!(!publication.is_durable(), "frames appended in place wait for their flush");
        // Meanwhile: more lines, written as frames after the publication's, or (smaller open
        // chunks) as a new chunk.
        if rollover {
            let open = h.writers[0].open_chunk_bytes;
            h.writers[0].open_chunk_bytes = h.writers[0].chunks[0].written.len.min(open);
        }
        h.append(0, 4);
        h.write(0, None);
        let durable = std::thread::spawn(move || publication.make_durable()).join().unwrap();
        let kernel = h.notebook.kernel.id();
        let store = h.store.as_mut().unwrap();
        let mut txn = store.begin().unwrap();
        let size = txn.record(&mut h.writers[0], durable.unwrap()).unwrap();
        assert_eq!(size.lines, 15, "rollover {rollover}");
        txn.set_acked_seq(kernel, h.model.acked + 1).unwrap();
        txn.commit().unwrap();
        h.model.acked += 1;
        h.model.committed[0] = 15;
        h.check_all();
        assert!(h.writers[0].unpublished(), "the lines written meanwhile wait");
        assert_eq!(h.writers[0].next_line(), 19);
        assert!(!h.chunk(0, 1).is_file(), "a chunk started meanwhile is not published");

        // A crash now loses only the lines written meanwhile, which were never recorded.
        h.crash();
        assert_eq!(h.model.committed[0], 15);
        assert_eq!(h.lines_on_disk(0, 0), 15, "rollover {rollover}: cut back to its row");
        h.append(0, 3);
        h.publish(1, None);
        h.check_all();
    }
}

/// The next publication records what the writer wrote after the last one was prepared.
#[test]
fn the_next_publication_records_what_was_written_meanwhile() {
    let mut h = harness_with_open_chunk();
    h.append(0, 5);
    let publication =
        h.store.as_ref().unwrap().prepare_publish(&mut h.writers[0]).unwrap().unwrap();
    h.append(0, 4);
    h.write(0, None);
    let durable = publication.make_durable().unwrap();
    let mut txn = h.store.as_mut().unwrap().begin().unwrap();
    txn.record(&mut h.writers[0], durable).unwrap();
    txn.commit().unwrap();
    h.model.committed[0] = 15;
    h.check_all();
    h.publish(1, None);
    assert_eq!(h.model.committed[0], 19);
    assert!(!h.writers[0].unpublished());
    h.check_all();
    h.crash();
}

/// Only the last publication prepared for a writer may be recorded: one prepared before it
/// describes an older state of the writer.
#[test]
fn an_earlier_publication_of_the_same_writer_is_refused() {
    let mut h = harness_with_open_chunk();
    h.append(0, 2);
    let earlier = h.store.as_ref().unwrap().prepare_publish(&mut h.writers[0]).unwrap().unwrap();
    h.append(0, 2);
    let later = h.store.as_ref().unwrap().prepare_publish(&mut h.writers[0]).unwrap().unwrap();
    let mut txn = h.store.as_mut().unwrap().begin().unwrap();
    let err = txn.record(&mut h.writers[0], earlier.make_durable().unwrap()).unwrap_err();
    assert!(matches!(err, StoreError::Invalid { .. }), "{err:?}");
    drop(txn);
    let mut txn = h.store.as_mut().unwrap().begin().unwrap();
    txn.record(&mut h.writers[0], later.make_durable().unwrap()).unwrap();
    txn.commit().unwrap();
    h.model.committed[0] = 14;
    h.check_all();
}

/// A publication that appends to a chunk recorded before is refused when that chunk's row was
/// removed after it was prepared: recording it would bring the row of a removed chunk back.
/// Nothing changes, and the next publication moves the lines out of the removed chunk.
#[test]
fn a_publication_whose_chunk_was_removed_meanwhile_is_refused() {
    let mut h = harness_with_open_chunk();
    h.append(0, 2);
    let prepared = h.store.as_ref().unwrap().prepare_publish(&mut h.writers[0]).unwrap().unwrap();
    // Retention removes the chunk the publication appends to, before it is recorded.
    h.remove(0, 10);
    let durable = prepared.make_durable().unwrap();
    let mut txn = h.store.as_mut().unwrap().begin().unwrap();
    let err = txn.record(&mut h.writers[0], durable).unwrap_err();
    assert!(matches!(err, StoreError::StaleWriter { .. }), "{err:?}");
    drop(txn);
    h.check_all();
    assert_eq!(h.store().output_size(h.source(0)).unwrap().lines, 10);
    h.publish(1, None);
    assert_eq!(h.model.committed[0], 12);
    h.check_all();
    h.check_read(0, 10, 2);
}

/// A crash while lines written to a removed chunk move to a new one loses only those lines,
/// which were never acknowledged: the new chunk is a temporary file the open removes.
#[test]
fn a_crash_while_lines_move_out_of_a_removed_chunk_loses_only_unrecorded_lines() {
    let mut h = harness_with_open_chunk();
    h.append(0, 5);
    h.write(0, None);
    h.remove(0, 10);
    h.append(0, 1);
    h.publish(1, Some(Failpoint::ChunkReclaimed));
    assert_eq!(h.store().recovery().temps_removed, 1);
    assert_eq!((h.model.first[0], h.model.committed[0]), (10, 10));
    assert_eq!(h.writers[0].next_line(), 10);
    h.append(0, 3);
    h.publish(1, None);
    h.check_all();
    h.check_read(0, 10, 3);
}

#[test]
fn an_unfinished_chunk_write_is_a_temporary_file_removed_at_open() {
    let mut h = Harness::new();
    h.append(2, 3);
    h.publish(4, Some(Failpoint::ChunkBeforeRename));
    assert_eq!(h.store().recovery().temps_removed, 1);
    assert!(files_under(&h.root.join("output").join("tmp")).is_empty());
    // The same for a new chunk that was only written, never published.
    h.append(2, 3);
    h.write(2, None);
    h.crash();
    assert_eq!(h.store().recovery().temps_removed, 1);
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
    h.write(0, None);
    h.append(0, 5);
    h.writers[0] = h.store().output_writer(h.source(0)).unwrap();
    assert_eq!(h.writers[0].next_line(), 10);
    h.append(0, 3);
    h.publish(1, None);
    h.check_all();
}

#[test]
fn an_open_chunk_removed_by_retention_is_not_written_again() {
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
fn small_publishes_append_to_one_open_chunk_until_it_is_full() {
    let mut h = Harness::new();
    let mut publishes = 0;
    while h.store().output_disk_bytes(None).unwrap() < 3 * TEST_OPEN_BYTES {
        h.append(0, 3);
        h.publish(1, None);
        publishes += 1;
    }
    let chunks = files_under(&h.root.join("output")).len();
    assert!(chunks >= 3 && chunks < publishes / 2, "{chunks} chunks for {publishes} publishes");
    for file in files_under(&h.root.join("output")) {
        let len = std::fs::metadata(&file).unwrap().len();
        assert!(len < 2 * TEST_OPEN_BYTES, "{} has {len} bytes", file.display());
    }
    h.check_all();
}

/// A reader that read an open chunk takes only the frames appended since when the chunk has
/// grown, so following the end of a stream reads each byte once: the prefix it read is not
/// read again (here it is damaged on disk afterwards, and the read still succeeds).
#[test]
fn a_cached_open_chunk_is_extended_by_the_frames_appended_since() {
    let mut h = harness_with_open_chunk();
    h.check_read(0, 0, 10);
    let held = h.store().chunk_cache_held();
    let chunk = h.chunk(0, 0);
    let mut bytes = std::fs::read(&chunk).unwrap();
    bytes[chunk::HEADER_LEN + 9] ^= 1;
    std::fs::write(&chunk, &bytes).unwrap();
    h.append(0, 5);
    h.publish(1, None);
    h.check_read(0, 0, 15);
    assert!(h.store().chunk_cache_held() > held);
    // Read afresh, the damage is found.
    h.kill();
    let store = open_store(&h.root);
    let err = store.read_lines(OutputSource::Run(h.runs[0]), 0..15).unwrap_err();
    assert!(matches!(err, StoreError::ChunkCorrupt { seq: 0, .. }), "{err:?}");
}

/// A store written by a build before chunk format version 2 is still read: a version 1 chunk
/// whole, also one whose row records fewer lines than it holds (a rewrite published before a
/// crash); the stream goes on in version 2 chunks.
#[test]
fn version_1_chunks_of_an_earlier_build_are_still_read() {
    let mut h = harness_with_open_chunk();
    h.kill();
    let mut records = chunk::Records::default();
    for i in 0..12 {
        records.push(&line(0, i));
    }
    let mut file = Vec::new();
    let full_len = chunk::write_v1(&mut file, 0, &[&records]).unwrap();
    std::fs::write(h.chunk(0, 0), &file).unwrap();
    let mut ten = records.clone();
    ten.truncate(10);
    let recorded_len = chunk::write_v1(&mut Vec::new(), 0, &[&ten]).unwrap();
    assert!(recorded_len < full_len);
    let conn = rusqlite::Connection::open(db_path(&h.root)).unwrap();
    conn.execute("UPDATE output_chunks SET file_len = ?1 WHERE seq = 0", [recorded_len]).unwrap();
    drop(conn);
    h.crash();
    assert_eq!(h.store().recovery().tails_truncated, 0, "a version 1 file is never cut");
    assert_eq!(std::fs::read(h.chunk(0, 0)).unwrap(), file);
    h.check_read(0, 0, 12);
    h.append(0, 4);
    h.publish(1, None);
    assert!(h.chunk(0, 1).is_file());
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
    std::fs::write(&chunk, &bytes[..bytes.len() - 1]).unwrap();
    let err = h.store().read_lines(source, 0..3).unwrap_err();
    assert!(matches!(err, StoreError::ChunkCorrupt { seq: 0, .. }), "shorter than its row");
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
    let big = LogicalLine::segment(
        console_domain::output::StyledText::new(text, Vec::new(), links).unwrap(),
        16_384,
        false,
    );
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
    // A whole budget is written as one new chunk within the reader's limit.
    h.write(0, None);
    assert_eq!(h.writers[0].pending_lines(), 0);
    // After the write the writer's memory is empty again, so the largest line fits.
    let next = h.writers[0].next_line();
    assert_eq!(h.writers[0].append(next, std::slice::from_ref(&big)).unwrap(), 1);
    h.publish(1, None);
    for file in files_under(&h.root.join("output")) {
        assert!(std::fs::metadata(&file).unwrap().len() <= MAX_CHUNK_FILE_BYTES);
    }
    // What was appended is what is read back (the harness's model knows other lines than the
    // largest ones, so it is checked here).
    let source = h.source(0);
    let end = h.writers[0].next_line();
    assert_eq!(h.store().output_size(source).unwrap().lines, end);
    let read = h.store().read_lines(source, 0..end).unwrap();
    assert_eq!(read.first, 0);
    assert_eq!(read.lines.len() as u64, end);
    assert_eq!(read.lines[..5], lines[..]);
    assert!(read.lines[5..].iter().all(|line| *line == big), "the largest lines");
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
