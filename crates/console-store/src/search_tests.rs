//! The search index against a model of what the store holds: after any interleaving of
//! appends, writes, publishes (some stopped by a crash), indexing steps (some failing),
//! removals, deletions, and a change of Unicode version, a search finds exactly what a search of
//! the kept lines finds (spec §3.8, F-019), never anything removed or deleted (spec §10.5), and
//! the index holds text only for rows that exist. Then the migration of older output, unreadable
//! chunks, a stream that grows between pages, failed steps, bounded steps, and the budget.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use console_domain::ids::{CellId, RunId};
use console_domain::output::{LogicalLine, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::search::{SearchMatch, SearchPosition, SearchQuery};
use console_domain::time::Timestamp;
use proptest::prelude::*;
use rusqlite::Connection;
use tempfile::TempDir;

use super::*;
use crate::output::Budgets;
use crate::store::{CHECKPOINT_FRAMES, Failpoint};
use crate::testing::{Notebook, db_path, notebook, record, start_run};
use crate::{MIGRATIONS, OutputWriter, Store, StoreError};

const STREAMS: usize = 3;

/// No bound: a page ends only at its limit or at the end.
const UNBOUNDED: SearchWork = SearchWork { bytes: u64::MAX, time: Duration::MAX };

/// Every page ends as soon as it has moved on.
const EAGER: SearchWork = SearchWork { bytes: 0, time: Duration::MAX };

/// Line `index` of stream `stream`: a few words of an alphabet most queries do not hit, so that
/// the index skips rows, with matches of the queries here and there, some across segments; one
/// line in four continues, and now and then a marker line.
fn word_line(stream: usize, index: u64) -> LogicalLine {
    let mut h = (stream as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ index.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 31;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 29;
    if h.is_multiple_of(23) {
        return LogicalLine::cleared();
    }
    const WORDS: [&str; 16] = [
        "lorem", "ipsum", "dolor", " ", "0123", "xyz", "qq", "sit", "amet", "ab", "ba", "aab",
        "Ab", "é", "\u{212A}", "abab",
    ];
    // Mostly the first nine words: the query alphabet is rarer.
    let word = |k: u64| {
        let pick = (h >> (16 + 5 * k)) % 32;
        WORDS[if pick < 24 { (pick % 9) as usize } else { 9 + (pick % 7) as usize }]
    };
    let text: String = (0..(h >> 8) % 5).map(word).collect();
    let cells = text.chars().count() as u32;
    LogicalLine::segment(StyledText::plain(text).unwrap(), cells, (h >> 40).is_multiple_of(4))
}

fn queries() -> Vec<SearchQuery> {
    let q = |text: &str, ignore_case| SearchQuery { text: text.into(), ignore_case };
    vec![
        q("a", false),
        q("ab", true),
        q("aba", false),
        q("bab", true),
        q("abab", false),
        q("AB", true),
        q("aab", false),
        q("éa", true),
        q("kab", true),
        q("xyzqq", false),
        q("rem ip", true),
        q("zzz", false),
    ]
}

#[derive(Debug, Default, Clone, Copy)]
struct Kept {
    committed: u64,
    first: u64,
    deleted: bool,
}

struct Harness {
    _dir: TempDir,
    root: PathBuf,
    store: Option<Store>,
    books: Vec<Notebook>,
    runs: Vec<RunId>,
    cells: Vec<CellId>,
    writers: Vec<Option<OutputWriter>>,
    kept: [Kept; STREAMS],
    /// Chunks smaller than this take more frames: small, so that streams span many chunks.
    open_chunk_bytes: u64,
}

impl Harness {
    fn new(open_chunk_bytes: u64) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let mut store = Store::open(&root).unwrap();
        store.set_open_chunk_bytes(open_chunk_bytes);
        let mut books = Vec::new();
        let mut runs = Vec::new();
        let mut cells = Vec::new();
        // One surface per stream: a kernel session runs one run at a time.
        for i in 0..STREAMS {
            let mut book = notebook(&mut store);
            let run = start_run(&mut store, &mut book, &format!("stream {i}"));
            cells.push(book.document.run(run).unwrap().cell);
            runs.push(run);
            books.push(book);
        }
        let writers = runs
            .iter()
            .map(|r| Some(store.output_writer(OutputSource::Run(*r)).unwrap()))
            .collect();
        Harness {
            _dir: dir,
            root,
            store: Some(store),
            books,
            runs,
            cells,
            writers,
            kept: [Kept::default(); STREAMS],
            open_chunk_bytes,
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

    /// The process starts again: the store is opened, writers are created anew.
    fn reopen(&mut self) {
        let mut store = Store::open(&self.root).unwrap();
        store.set_open_chunk_bytes(self.open_chunk_bytes);
        self.writers = (0..STREAMS)
            .map(|s| (!self.kept[s].deleted).then(|| store.output_writer(self.source(s)).unwrap()))
            .collect();
        self.store = Some(store);
    }

    fn crash(&mut self) {
        self.kill();
        self.reopen();
    }

    /// The daemon's Unicode version changed: its index is rebuilt at the next open.
    fn unicode_change(&mut self) {
        self.kill();
        let conn = Connection::open(db_path(&self.root)).unwrap();
        conn.execute("UPDATE output_search_meta SET unicode = '1.1.0'", []).unwrap();
        drop(conn);
        self.reopen();
        let conn = self.store().conn_for_tests();
        assert!(text_ids(conn).is_empty(), "the old index is emptied");
        let indexed: i64 = conn
            .query_row("SELECT count(*) FROM output_search WHERE indexed <> 0", [], |r| r.get(0))
            .unwrap();
        assert_eq!(indexed, 0, "every row waits");
    }

    fn append(&mut self, stream: usize, count: u64) {
        let Some(writer) = self.writers[stream].as_mut() else { return };
        let start = writer.next_line();
        let lines: Vec<LogicalLine> =
            (start..start + count).map(|i| word_line(stream, i)).collect();
        match writer.append(start, &lines) {
            Ok(_) | Err(StoreError::WriterFull { .. }) => {}
            Err(err) => panic!("append: {err}"),
        }
    }

    /// Writes the lines a writer holds to its chunk files, unrecorded (ADR-114).
    fn write(&mut self, stream: usize) {
        let store = self.store.as_ref().unwrap();
        if let Some(writer) = self.writers[stream].as_mut() {
            store.write_output(writer).unwrap();
        }
    }

    fn publish(&mut self, mask: u8, fail: Option<Failpoint>) {
        let pending: Vec<Option<u64>> =
            self.writers.iter().map(|w| w.as_ref().map(OutputWriter::next_line)).collect();
        let store = self.store.as_mut().unwrap();
        store.arm(fail);
        let mut txn = store.begin().unwrap();
        let mut outcome: Result<(), StoreError> = Ok(());
        for (stream, writer) in self.writers.iter_mut().enumerate() {
            if let Some(writer) = writer
                && mask & (1 << stream) != 0
                && outcome.is_ok()
            {
                outcome = txn.publish(writer).map(drop);
            }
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
                if let Some(lines) = lines
                    && mask & (1 << stream) != 0
                {
                    self.kept[stream].committed = *lines;
                }
            }
        }
        if committed.is_err() {
            self.crash();
        }
    }

    fn index(&mut self, limits: IndexLimits) {
        self.store_mut().index_output(limits).unwrap();
    }

    fn index_all(&mut self) {
        while self.store_mut().index_output(IndexLimits::DEFAULT).unwrap() {}
    }

    /// A step that fails after indexing a piece changes nothing.
    fn failed_index_step(&mut self) {
        let before = self.index_state();
        let store = self.store_mut();
        store.arm(Some(Failpoint::IndexStep));
        let result = store.index_output(IndexLimits::DEFAULT);
        store.arm(None);
        match result {
            Err(IndexError::Step(StoreError::Failpoint(Failpoint::IndexStep))) => {}
            // Nothing was waiting.
            Ok(false) => {}
            other => panic!("a failed step: {other:?}"),
        }
        assert_eq!(self.index_state(), before, "a failed step is rolled back");
        let synchronous: i64 = self
            .store()
            .conn_for_tests()
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 2, "the connection is back to FULL");
    }

    /// The rows and the index text, to compare before and after a failed step.
    fn index_state(&self) -> IndexState {
        let conn = self.store().conn_for_tests();
        let rows = conn
            .prepare(
                "SELECT id, id_end, first_line, end_line, indexed FROM output_search ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (rows, text_ids(conn), index_estimate_bytes(conn).unwrap())
    }

    fn remove(&mut self, stream: usize, first: u64) {
        if self.kept[stream].deleted {
            return;
        }
        let first = first.min(self.kept[stream].committed);
        let source = self.source(stream);
        let mut txn = self.store_mut().begin().unwrap();
        txn.remove_output(source, first).unwrap();
        txn.commit().unwrap();
        self.kept[stream].first = self.kept[stream].first.max(first);
    }

    /// Ends a stream's run and deletes its cell, with the run and its output (spec §3.10: a
    /// cell whose run is running is not deleted).
    fn delete(&mut self, stream: usize) {
        if self.kept[stream].deleted {
            return;
        }
        let (cell, run) = (self.cells[stream], self.runs[stream]);
        let book = &mut self.books[stream];
        book.kernel.run_finished(run).unwrap();
        let finished = book
            .document
            .finish_run(run, RunStatus::Succeeded, Timestamp(20), None, false)
            .unwrap();
        let revision = book.document.cell(cell).unwrap().revision;
        let delta = book.document.delete_cell(cell, revision).unwrap();
        let mut txn = self.store.as_mut().unwrap().begin().unwrap();
        txn.apply_delta(&finished).unwrap();
        txn.update_kernel_session(&record(&book.kernel)).unwrap();
        txn.apply_delta(&delta).unwrap();
        txn.commit().unwrap();
        self.kept[stream].deleted = true;
        self.writers[stream] = None;
    }

    /// Every source, deleted ones included: a search passes over what is gone.
    fn sources(&self) -> Vec<(CellId, OutputSource)> {
        (0..STREAMS).map(|s| (self.cells[s], self.source(s))).collect()
    }

    /// What a search of the kept lines finds, in the order of [`SearchPosition`].
    fn expected(&self, query: &SearchQuery) -> Vec<SearchMatch> {
        let mut streams: Vec<usize> = (0..STREAMS).filter(|s| !self.kept[*s].deleted).collect();
        streams.sort_by_key(|s| SearchPosition { source: self.source(*s), line: 0, offset: 0 });
        let mut found = Vec::new();
        for s in streams {
            let Kept { committed, first, .. } = self.kept[s];
            let lines: Vec<LogicalLine> = (first..committed).map(|i| word_line(s, i)).collect();
            found.extend(query.find_in_output(self.cells[s], self.source(s), first, &lines));
        }
        found
    }

    /// Every match of `query`, page after page.
    fn paged(&self, query: &SearchQuery, limit: u32, work: SearchWork) -> Vec<SearchMatch> {
        let sources = self.sources();
        let mut after: Option<SearchPosition> = None;
        let mut found = Vec::new();
        for _ in 0..50_000 {
            let page = self.store().search(query, &sources, after, limit, work).unwrap();
            page.validate(after.as_ref()).unwrap();
            assert!(!page.unsearchable);
            found.extend(page.matches);
            match page.next {
                None => return found,
                Some(next) => after = Some(next),
            }
        }
        panic!("the pages of {query:?} do not end");
    }

    fn check(&self, limit: u32, work: SearchWork) {
        for query in queries() {
            assert_eq!(self.paged(&query, limit, work), self.expected(&query), "{query:?}");
        }
    }

    /// Checked from outside, with the store closed: the rows of every stream cover its kept
    /// lines without gap or overlap, in ID order, each within its chunk and with IDs of its own;
    /// the full-text index holds text for exactly the rows marked indexed, and the sum of their
    /// estimates is the total (spec §10.5: nothing of removed output is left).
    fn check_rows(&mut self) {
        self.kill();
        let conn = Connection::open(db_path(&self.root)).unwrap();
        for s in 0..STREAMS {
            let rows = rows_of(&conn, self.runs[s]);
            let Kept { committed, first, deleted } = self.kept[s];
            if deleted {
                assert!(rows.is_empty(), "stream {s} was deleted: {rows:?}");
                continue;
            }
            let mut next = first;
            let mut ids = None;
            for (id, id_end, start, end) in &rows {
                assert_eq!(*start, next, "stream {s}: {rows:?}");
                assert!(start < end && id < id_end);
                assert!(ids.is_none_or(|previous_end| previous_end <= *id), "{rows:?}");
                ids = Some(*id_end);
                next = *end;
            }
            assert_eq!(next, committed.max(first), "stream {s}: {rows:?}");
        }
        let outside: i64 = conn
            .query_row(
                "SELECT count(*) FROM output_search s LEFT JOIN output_chunks c \
                 ON c.stream = s.stream AND c.seq = s.seq \
                 WHERE c.seq IS NULL OR s.first_line < c.first_line \
                 OR s.end_line > c.first_line + c.lines",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(outside, 0, "a row outside its chunk");
        assert_eq!(text_ids(&conn), indexed_ids(&conn), "index text without its row");
        let (counted, sum): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT index_bytes FROM output_search_meta), \
                 (SELECT coalesce(sum(index_bytes), 0) FROM output_search WHERE indexed = 1)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counted, sum, "the index's estimate is the sum over its rows");
        drop(conn);
        self.reopen();
    }
}

/// The rows of a run's stream, in order: `(id, id_end, first line, end line)`.
fn rows_of(conn: &Connection, run: RunId) -> Vec<(i64, i64, u64, u64)> {
    conn.prepare(
        "SELECT r.id, r.id_end, r.first_line, r.end_line FROM output_search r \
         JOIN output_streams s ON s.id = r.stream WHERE s.run = ?1 ORDER BY r.id",
    )
    .unwrap()
    .query_map([run.to_bytes()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

/// The rows the full-text index holds text for.
fn text_ids(conn: &Connection) -> BTreeSet<i64> {
    conn.prepare("SELECT id FROM output_text_docsize")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn indexed_ids(conn: &Connection) -> BTreeSet<i64> {
    conn.prepare("SELECT id FROM output_search WHERE indexed = 1")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// The rows (ID, IDs' end, lines, indexed), the IDs with index text, and the index's estimate.
type IndexState = (Vec<(i64, i64, u64, u64, i64)>, BTreeSet<i64>, u64);

#[derive(Debug, Clone)]
enum Op {
    Append { stream: usize, count: u64 },
    Write { stream: usize },
    Publish { mask: u8, fail: Option<Failpoint> },
    Index { text_bytes: usize, zero_time: bool },
    FailedIndex,
    Remove { stream: usize, first: u64 },
    Delete { stream: usize },
    Crash,
    UnicodeChange,
    Check { limit: u32, eager: bool },
}

fn failpoint() -> impl Strategy<Value = Option<Failpoint>> {
    prop_oneof![
        8 => Just(None),
        1 => Just(Some(Failpoint::ChunkAfterPublish)),
        1 => Just(Some(Failpoint::BeforeCommit)),
        1 => Just(Some(Failpoint::AfterCommit)),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let stream = 0..STREAMS;
    prop_oneof![
        8 => (stream.clone(), prop_oneof![3 => 1u64..30, 1 => 100u64..300])
            .prop_map(|(stream, count)| Op::Append { stream, count }),
        2 => stream.clone().prop_map(|stream| Op::Write { stream }),
        6 => (1u8..8, failpoint()).prop_map(|(mask, fail)| Op::Publish { mask, fail }),
        4 => (prop_oneof![Just(1usize), Just(2_000), Just(INDEX_PIECE_BYTES)], any::<bool>())
            .prop_map(|(text_bytes, zero_time)| Op::Index { text_bytes, zero_time }),
        1 => Just(Op::FailedIndex),
        2 => (stream.clone(), 0u64..600).prop_map(|(stream, first)| Op::Remove { stream, first }),
        1 => stream.prop_map(|stream| Op::Delete { stream }),
        1 => Just(Op::Crash),
        1 => Just(Op::UnicodeChange),
        2 => (prop_oneof![Just(0u32), Just(1), Just(3)], any::<bool>())
            .prop_map(|(limit, eager)| Op::Check { limit, eager }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Spec §3.8, §10.5, F-019: whatever happened to the output, indexed or not yet, a search,
    /// page by page, finds exactly the matches of the kept lines, and the index holds nothing of
    /// removed or deleted output. Chunks are a few KiB, so streams span many of them, with
    /// logical lines running across chunks.
    #[test]
    fn a_search_finds_exactly_the_kept_lines_matches_whatever_happened(
        open_chunk_bytes in prop_oneof![Just(512u64), Just(2_048), Just(8_192)],
        ops in proptest::collection::vec(op(), 1..32)
    ) {
        let mut h = Harness::new(open_chunk_bytes);
        for op in ops {
            match op {
                Op::Append { stream, count } => h.append(stream, count),
                Op::Write { stream } => h.write(stream),
                Op::Publish { mask, fail } => h.publish(mask, fail),
                Op::Index { text_bytes, zero_time } => {
                    let time = if zero_time { Duration::ZERO } else { Duration::MAX };
                    h.index(IndexLimits { text_bytes, time });
                }
                Op::FailedIndex => h.failed_index_step(),
                Op::Remove { stream, first } => h.remove(stream, first),
                Op::Delete { stream } => h.delete(stream),
                Op::Crash => h.crash(),
                Op::UnicodeChange => h.unicode_change(),
                Op::Check { limit, eager } => {
                    h.check(limit, if eager { EAGER } else { UNBOUNDED });
                }
            }
        }
        h.check_at_the_end();
    }
}

impl Harness {
    /// The checks that end every case: searches before indexing, in one page each, then after
    /// indexing everything, in pages of two that end as soon as they moved on; the rows after
    /// each.
    fn check_at_the_end(&mut self) {
        self.check(0, UNBOUNDED);
        self.check_rows();
        self.index_all();
        self.check(2, EAGER);
        self.check_rows();
    }
}

/// A case the property test found. Stream 1 ends in a logical line cut off after an empty
/// segment ("Ab", then "", both continuing), and a later source follows it. The query `ab`,
/// case ignored, has 43 matches in the lines kept, so the last page of two holds one, the match
/// at "A": that page finished the stream and stopped before the next source, and went on from
/// the end of the line before, ahead of the match it held (`SearchError::OutOfOrder`). It goes
/// on from the cut-off line's last character, after the match.
#[test]
fn a_page_that_ends_after_a_line_cut_off_by_an_empty_segment_goes_on_after_its_matches() {
    let mut h = Harness::new(512);
    let tail: Vec<(String, bool)> = (155..157)
        .map(|i| word_line(1, i))
        .map(|l| (l.text.text().to_owned(), l.continues))
        .collect();
    assert_eq!(tail, [("Ab".to_owned(), true), (String::new(), true)], "the case's last lines");
    let position = |s: usize| SearchPosition { source: h.source(s), line: 0, offset: 0 };
    assert!(position(1) < position(2), "a source follows the stream");
    h.append(1, 157);
    h.publish(0b110, None);
    h.remove(1, 44);
    h.check_at_the_end();
}

/// A harness whose three streams hold `lines` published lines each, indexed or not, published
/// 25 lines at a time: each publish appends a frame, and a chunk takes frames until it holds
/// `open_chunk_bytes`, so a stream spans several chunks and every chunk several rows.
fn published(lines: u64, open_chunk_bytes: u64, indexed: bool) -> Harness {
    let mut h = Harness::new(open_chunk_bytes);
    let mut left = lines;
    while left > 0 {
        let batch = left.min(25);
        for stream in 0..STREAMS {
            h.append(stream, batch);
        }
        h.publish(0b111, None);
        left -= batch;
    }
    if indexed {
        h.index_all();
    }
    h
}

#[test]
fn a_cleared_or_deleted_streams_text_leaves_the_index_in_the_same_transaction() {
    let mut h = published(300, 2_048, true);
    h.check_rows();
    // Clear stream 0 completely, stream 1 into the middle of a row, and delete stream 2.
    let committed = h.kept[0].committed;
    h.remove(0, committed);
    h.remove(1, 7);
    h.delete(2);
    // Before any further indexing: no text of removed lines remains, and searches agree.
    h.check(0, UNBOUNDED);
    h.check_rows();
    h.index_all();
    h.check(0, UNBOUNDED);
    h.check_rows();
}

/// A numbered line of 200 bytes that ends its logical line, as the flood writes them.
fn filler_line(n: u64) -> LogicalLine {
    let text = format!("{n:010} {}", "abcdefghijklmnopqrstuvwxyz0123456789".repeat(5));
    let cells = text.len() as u32;
    LogicalLine::segment(StyledText::plain(text).unwrap(), cells, false)
}

fn append_filler(h: &mut Harness, stream: usize, lines: Range<u64>) {
    let lines_vec: Vec<LogicalLine> = lines.clone().map(filler_line).collect();
    h.writers[stream].as_mut().unwrap().append(lines.start, &lines_vec).unwrap();
}

#[test]
fn a_search_reads_only_the_rows_the_index_names_and_finds_a_line_at_the_end() {
    // 3,000 lines of about 600 KB in many chunks; the needle is only in the last line.
    let mut h = Harness::new(64 * 1024);
    let source = h.source(1);
    for batch in 0..30u64 {
        append_filler(&mut h, 1, batch * 100..batch * 100 + 100);
        h.publish(0b010, None);
    }
    let last = 3_000;
    let needle = LogicalLine::segment(StyledText::plain("the NEEDLE is here").unwrap(), 18, false);
    h.writers[1].as_mut().unwrap().append(last, &[needle]).unwrap();
    h.publish(0b010, None);
    h.index_all();
    let query = SearchQuery { text: "needle".into(), ignore_case: true };
    let page = h.store().search(&query, &h.sources(), None, 0, UNBOUNDED).unwrap();
    let at = SearchPosition { source, line: last, offset: 4 };
    assert_eq!(page.matches, vec![SearchMatch { cell: h.cells[1], at, len: 6 }]);
    assert_eq!(page.next, None);
    // Through the index the search reads only the chunk of the last line: a page bounded to a
    // third of the output's chunk files still finds it at once.
    let small = SearchWork { bytes: 200 * 1024, time: Duration::MAX };
    let page = h.store().search(&query, &h.sources(), None, 0, small).unwrap();
    assert_eq!(page.matches.len(), 1, "{page:?}");
    assert_eq!(page.next, None);
}

/// Lead decision 2: a step indexes pieces of at most `INDEX_PIECE_BYTES` of text, one piece when
/// its time is spent, and never indexes anything twice.
#[test]
fn a_step_indexes_bounded_pieces_and_stops_when_its_time_is_spent() {
    let mut h = Harness::new(4 * 1024 * 1024);
    // One publish of 1,000 lines of 191 bytes: one row of 191,000 bytes of text.
    append_filler(&mut h, 0, 0..1_000);
    h.publish(0b001, None);
    let rows = |h: &Harness| -> (i64, i64) {
        let conn = h.store().conn_for_tests();
        (
            count(conn, "SELECT count(*) FROM output_search WHERE indexed = 1"),
            count(conn, "SELECT count(*) FROM output_search WHERE indexed = 0"),
        )
    };
    assert_eq!(rows(&h), (0, 1));
    let spent = IndexLimits { text_bytes: usize::MAX, time: Duration::ZERO };
    assert!(h.store_mut().index_output(spent).unwrap(), "one piece, the rest waits");
    assert_eq!(rows(&h), (1, 1));
    h.index_all();
    let (indexed, waiting) = rows(&h);
    assert_eq!(waiting, 0);
    assert_eq!(indexed, 3, "pieces of at most 64 KiB hold 343 lines of 191 bytes: 3 pieces");
    let conn = h.store().conn_for_tests();
    let widest: i64 =
        count(conn, "SELECT max(end_line - first_line) FROM output_search WHERE indexed = 1");
    assert_eq!(widest, 343, "{widest} lines of 191 bytes");
    let reserved: i64 = count(conn, "SELECT max(id_end) - min(id) FROM output_search");
    assert!(reserved >= 3, "the row reserved IDs for its pieces");
    assert!(!h.store_mut().index_output(IndexLimits::DEFAULT).unwrap(), "nothing waits");
    // Every line is found once, in whichever piece it is (the harness's model knows other
    // lines than these).
    for n in [0u64, 342, 343, 685, 686, 999] {
        let query = SearchQuery { text: format!("{n:010} "), ignore_case: false };
        let found = h.paged(&query, 0, UNBOUNDED);
        let at: Vec<(u64, u32)> = found.iter().map(|m| (m.at.line, m.at.offset)).collect();
        assert_eq!(at, vec![(n, 0)], "line {n}");
    }
    h.check_rows();
}

/// Lead decision 1: a step that fails is rolled back and leaves the connection durable; the
/// store goes on, and what is not indexed is still found.
#[test]
fn a_failed_step_changes_nothing_and_searches_stay_exact() {
    let mut h = published(400, 2_048, false);
    h.failed_index_step();
    h.check(0, UNBOUNDED);
    h.index(IndexLimits::DEFAULT);
    h.failed_index_step();
    h.check(1, EAGER);
    h.index_all();
    h.check_rows();
}

/// The times of one way of stepping through the same indexing work.
#[derive(Default)]
struct Steps {
    times: Vec<Duration>,
    /// Steps inside which SQLite checkpointed its log: it held fewer frames after them.
    checkpointed: usize,
}

impl Steps {
    fn print(&mut self, name: &str) {
        self.times.sort();
        let at = |share: f64| {
            let last = self.times.len().saturating_sub(1);
            self.times.get((last as f64 * share).round() as usize).copied().unwrap_or_default()
        };
        let slow = self.times.iter().filter(|t| **t > Duration::from_millis(20)).count();
        eprintln!(
            "{name}: {} steps, p50 {:?}, p99 {:?}, slowest {:?}; {slow} over 20 ms, {} with a \
             checkpoint inside",
            self.times.len(),
            at(0.5),
            at(0.99),
            at(1.0),
            self.checkpointed
        );
    }
}

/// A store whose first stream holds 2 MiB of base64-like lines (every piece of it a segment of
/// many leaf pages), none of it indexed yet.
fn waiting_base64() -> Harness {
    let base64: Vec<char> =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".chars().collect();
    let mut h = Harness::new(2 * 1024 * 1024);
    for batch in text_lines(&base64, 76, 1, 2 * 1024 * 1024).chunks(2_000) {
        let writer = h.writers[0].as_mut().unwrap();
        let next = writer.next_line();
        writer.append(next, batch).unwrap();
        h.publish(0b001, None);
    }
    h
}

/// Indexes everything as the store did before merges and checkpoints became steps of their
/// own, with FTS5's `automerge` and SQLite's `wal_autocheckpoint` as given.
fn index_as_before(automerge: i64, autocheckpoint: i64) -> Steps {
    let mut h = waiting_base64();
    let conn = h.store().conn_for_tests();
    // FTS5's defaults for the rest: a level merged all at once at 16 segments.
    for (key, value) in [("automerge", automerge), ("usermerge", 4), ("crisismerge", 16)] {
        conn.execute(
            "INSERT INTO output_text (output_text, rank) VALUES (?1, ?2)",
            params![key, value],
        )
        .unwrap();
    }
    conn.pragma_update(None, "wal_autocheckpoint", autocheckpoint).unwrap();
    let mut steps = Steps::default();
    loop {
        let before = h.store().wal_frames().unwrap();
        let started = Instant::now();
        let more = h.store_mut().index_pieces_only(IndexLimits::DEFAULT).unwrap();
        steps.times.push(started.elapsed());
        if h.store().wal_frames().unwrap() < before {
            steps.checkpointed += 1;
        }
        if !more {
            break;
        }
    }
    steps
}

/// M2-14: some steps of indexing took about 140 ms instead of 4 (the M-08 store stage), because
/// FTS5 merged segments inside the write that added one (`automerge`) and SQLite checkpointed
/// its log inside the commit that took it to 1,000 frames. Now neither happens inside a step of
/// indexing: FTS5 never merges inside a write, merges are steps of their own, and the log is
/// checkpointed as a step of its own before it holds `CHECKPOINT_FRAMES`, as the daemon's idle
/// store thread does (`consoled::storage`), so a step never reaches SQLite's own threshold
/// (`db::WAL_AUTOCHECKPOINT`, 256 frames). Prints the step times of each way (a test build:
/// indicative; the M-08 benchmark measures and bounds them on the reference builder).
#[test]
fn merges_and_checkpoints_are_steps_of_their_own() {
    index_as_before(4, 1_000).print("as before (automerge 4, checkpoints inside commits)");
    index_as_before(4, 0).print("merges inside writes only");
    index_as_before(0, 1_000).print("checkpoints inside commits only");

    let mut h = waiting_base64();
    let automerge: i64 =
        count(h.store().conn_for_tests(), "SELECT v FROM output_text_config WHERE k = 'automerge'");
    assert_eq!(automerge, 0, "FTS5 never merges inside a write");
    let (mut steps, mut checkpoints) = (Steps::default(), Steps::default());
    loop {
        let started = Instant::now();
        if h.store_mut().checkpoint_if_due().unwrap() {
            checkpoints.times.push(started.elapsed());
            continue;
        }
        let before = h.store().wal_frames().unwrap();
        assert!(before < CHECKPOINT_FRAMES, "the log is checkpointed before a step: {before}");
        let started = Instant::now();
        let more = h.store_mut().index_output(IndexLimits::DEFAULT).unwrap();
        steps.times.push(started.elapsed());
        let after = h.store().wal_frames().unwrap();
        assert!(after >= before, "a step of indexing never checkpoints: {before} -> {after}");
        if !more {
            break;
        }
    }
    steps.print("now: steps of indexing or merging");
    checkpoints.print("now: checkpoints");
    assert!(!checkpoints.times.is_empty(), "the work needs checkpoints, so they were tested");
    h.check_rows();
}

#[test]
fn output_stored_before_the_index_is_indexed_after_the_migration_pruned_streams_included() {
    let mut h = published(300, 2_048, false);
    // Stream 0 pruned into the middle of a chunk, stream 1 by whole chunks.
    h.remove(0, 101);
    let conn = h.store().conn_for_tests();
    let second_chunk: u64 = conn
        .query_row(
            "SELECT c.first_line FROM output_chunks c JOIN output_streams s ON s.id = c.stream \
             WHERE s.run = ?1 ORDER BY c.first_line LIMIT 1 OFFSET 1",
            [h.runs[1].to_bytes()],
            |row| row.get(0),
        )
        .unwrap();
    h.remove(1, second_chunk);
    h.kill();
    // Back to version 5, as a store of an earlier build: the index's objects dropped, and those
    // of the versions after it.
    let version = MIGRATIONS.iter().find(|m| m.name == "output_search").unwrap().version;
    {
        let conn = Connection::open(db_path(&h.root)).unwrap();
        conn.execute_batch(
            "DROP TRIGGER kernel_sessions_end_assets;
             DROP TABLE blob_garbage;
             DROP TABLE asset_uploads;
             DROP TABLE assets;
             DROP TABLE items;
             DROP TABLE run_batch_runs;
             DROP TABLE run_batches;
             DROP TABLE workspace_settings;
             DROP TABLE default_profile;
             DROP INDEX profiles_by_detected;
             ALTER TABLE profiles DROP COLUMN detected;
             DROP TRIGGER output_streams_removed;
             ALTER TABLE output_streams DROP COLUMN removed;
             ALTER TABLE runs DROP COLUMN pinned;
             ALTER TABLE runs DROP COLUMN bookmarked;
             DROP TABLE output_text;
             DROP TABLE output_search;
             DROP TABLE output_search_meta;",
        )
        .unwrap();
        conn.execute("DELETE FROM schema_meta WHERE version >= ?1", [version]).unwrap();
        conn.pragma_update(None, "user_version", version - 1).unwrap();
    }
    h.reopen();
    assert_eq!(h.store().migration().from, version - 1);
    // Every chunk waits, from the first kept line; searches read it meanwhile.
    h.check(0, UNBOUNDED);
    h.check_rows();
    h.index_all();
    h.check(1, EAGER);
    h.check_rows();
}

/// Lead decision 4: a migration backup carries no index; the store rebuilds it afterwards.
#[test]
fn a_migration_backup_carries_an_empty_index() {
    let mut h = published(300, 2_048, true);
    h.kill();
    let backups = h.root.join("backups");
    let mut conn = Connection::open(db_path(&h.root)).unwrap();
    let mut list = MIGRATIONS.to_vec();
    list.push(crate::Migration {
        version: MIGRATIONS.len() as u32 + 1,
        name: "test_next",
        sql: "CREATE TABLE test_next (x INTEGER);",
    });
    let report = crate::migrate(&mut conn, &backups, &list).unwrap();
    let backup = Connection::open(report.backup.expect("a backup")).unwrap();
    assert!(text_ids(&backup).is_empty(), "the backup's index is empty");
    assert_eq!(count(&backup, "SELECT count(*) FROM output_search WHERE indexed <> 0"), 0);
    assert!(text_ids(&conn).is_empty(), "and so is the database's, until it is rebuilt");
}

#[test]
fn an_index_folded_at_another_unicode_version_is_built_again() {
    let mut h = published(200, 2_048, true);
    h.unicode_change();
    {
        let conn = h.store().conn_for_tests();
        let unicode: String =
            conn.query_row("SELECT unicode FROM output_search_meta", [], |r| r.get(0)).unwrap();
        assert_eq!(unicode, unicode_version());
        assert_eq!(index_estimate_bytes(conn).unwrap(), 0);
    }
    h.check(0, UNBOUNDED);
    h.index_all();
    h.check(0, UNBOUNDED);
    h.check_rows();
}

/// Lead decision 7: a chunk that cannot be read is skipped with a warning, indexed or not; the
/// rest of the output is still searched. Round 2, decision 5: a search tries it every time, and
/// the store indexes it once it can be read again (at the next open).
#[test]
fn a_chunk_that_cannot_be_read_is_skipped_until_it_can_be_read_again() {
    let mut h = Harness::new(2_048);
    for batch in 0..6u64 {
        append_filler(&mut h, 0, batch * 20..batch * 20 + 20);
        h.publish(0b001, None);
    }
    let needle =
        |n: u64| LogicalLine::segment(StyledText::plain(format!("needle {n}")).unwrap(), 8, false);
    let next = h.writers[0].as_ref().unwrap().next_line();
    h.writers[0].as_mut().unwrap().append(next, &[needle(1), needle(2)]).unwrap();
    h.publish(0b001, None);
    h.kill();
    // The first chunk is overwritten with something that is not a chunk.
    let rows = crate::testing::chunk_rows(&h.root);
    let (first_chunk, ..) = rows.iter().min_by_key(|row| row.1).unwrap().clone();
    let original = std::fs::read(&first_chunk).unwrap();
    std::fs::write(&first_chunk, vec![b'x'; original.len()]).unwrap();
    h.reopen();
    let query = SearchQuery { text: "needle".into(), ignore_case: false };
    let found = |h: &Harness| h.paged(&query, 0, UNBOUNDED).len();
    assert_eq!(found(&h), 2, "not indexed yet: the unreadable chunk is skipped");
    h.index_all();
    let conn = h.store().conn_for_tests();
    assert!(count(conn, "SELECT count(*) FROM output_search WHERE indexed = 2") > 0);
    assert_eq!(found(&h), 2, "indexed: the unreadable rows are skipped");
    let filler = SearchQuery { text: "0000000005".into(), ignore_case: false };
    assert!(h.paged(&filler, 0, UNBOUNDED).is_empty(), "line 5 was in the unreadable chunk");
    // The chunk can be read again: searches find its lines at once, and the next open indexes it.
    std::fs::write(&first_chunk, &original).unwrap();
    assert_eq!(h.paged(&filler, 0, UNBOUNDED).len(), 1, "read although not indexed");
    h.kill();
    h.reopen();
    h.index_all();
    let conn = h.store().conn_for_tests();
    assert_eq!(count(conn, "SELECT count(*) FROM output_search WHERE indexed = 2"), 0);
    assert_eq!(h.paged(&filler, 0, UNBOUNDED).len(), 1, "found through the index");
    assert_eq!(found(&h), 2);
}

/// Lead decision 6: a page that ends at the end of a stream goes on from where its search
/// ended, so that lines the stream gains before the next page are searched from their first
/// character, after a line that ended and after one that goes on.
#[test]
fn a_stream_that_grows_between_pages_is_searched_from_where_the_page_ended() {
    for continues in [false, true] {
        let mut h = Harness::new(64 * 1024);
        let plain = |text: &str, continues| {
            LogicalLine::segment(StyledText::plain(text).unwrap(), text.len() as u32, continues)
        };
        // The stream searched first: a page with no work left stops after it, before the next
        // source.
        let s = (0..STREAMS)
            .min_by_key(|s| SearchPosition { source: h.source(*s), line: 0, offset: 0 })
            .unwrap();
        let writer = h.writers[s].as_mut().unwrap();
        writer.append(0, &[plain("first", false), plain("second", continues)]).unwrap();
        h.publish(1 << s, None);
        let query = SearchQuery { text: "needle".into(), ignore_case: false };
        let sources = h.sources();
        // Every page ends as soon as it moved on: the last ends with the sources.
        let mut after = None;
        loop {
            let page = h.store().search(&query, &sources, after, 0, EAGER).unwrap();
            assert!(page.matches.is_empty());
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        let resume = after.expect("the pages ended with a next");
        assert_eq!(resume.line, 1, "continues {continues}");
        // The stream gains a line that starts with the needle.
        let writer = h.writers[s].as_mut().unwrap();
        writer.append(2, &[plain("needle at the start", false)]).unwrap();
        h.publish(1 << s, None);
        let page = h.store().search(&query, &sources, Some(resume), 0, UNBOUNDED).unwrap();
        let at: Vec<(u64, u32)> = page.matches.iter().map(|m| (m.at.line, m.at.offset)).collect();
        assert_eq!(at, vec![(2, 0)], "continues {continues}");
    }
}

/// Lead decision 4, round 2 decision 2: the index keeps within its share of the total budget;
/// past it, the oldest output leaves the index and is still found by reading it. Once there is
/// room again, what was left out is indexed again.
#[test]
fn the_index_keeps_within_its_share_and_takes_the_oldest_back_when_there_is_room() {
    // What the whole index is counted at; then it is emptied, its rows waiting again.
    let mut h = published(400, 2_048, true);
    let full = h.store().search_index_bytes().unwrap();
    h.unicode_change();
    // A share of about a third of it.
    let share = full / 3 / 20 * 20;
    let total = share * 100 / INDEX_SHARE_PERCENT;
    assert_eq!(index_share(total), share);
    h.store_mut().set_budgets(Budgets { surface: u64::MAX, total });
    h.index_all();
    let conn = h.store().conn_for_tests();
    let index = index_estimate_bytes(conn).unwrap();
    // The share is checked before each piece: it is passed by one piece at most.
    let piece = INDEX_BYTES_PER_ROW + (INDEX_BYTES_PER_TRIGRAM + 12) * INDEX_PIECE_BYTES as u64;
    assert!(index <= share + piece, "{index} bytes of index");
    assert!(count(conn, "SELECT count(*) FROM output_search WHERE indexed = 1") > 0);
    assert!(count(conn, "SELECT count(*) FROM output_search WHERE indexed = 3") > 0);
    let left_out = count(conn, "SELECT max(id) FROM output_search WHERE indexed = 3");
    let kept_in =
        count(conn, "SELECT coalesce(min(id), 1 << 62) FROM output_search WHERE indexed = 1");
    assert!(left_out < kept_in, "the oldest is left out");
    h.check(0, UNBOUNDED);
    h.check(1, EAGER);
    // Room again: everything left out is indexed, with no new output to start it.
    h.store_mut().set_budgets(Budgets::DEFAULT);
    h.index_all();
    let conn = h.store().conn_for_tests();
    assert_eq!(count(conn, "SELECT count(*) FROM output_search WHERE indexed <> 1"), 0);
    h.check(0, UNBOUNDED);
    h.check_rows();
}

/// Round 2, decision 2: retention counts the index, up to its share, with the chunk files
/// against the total budget, so the oldest output is pruned to make room for it and the store
/// as a whole stays within the budget.
#[test]
fn retention_counts_the_index_with_the_chunk_files_up_to_its_share() {
    let mut h = published(400, 2_048, true);
    let chunks = h.store().output_disk_bytes(None).unwrap();
    let index = h.store().search_index_bytes().unwrap();
    // A total that holds the chunk files alone, but not with the index's part of its share.
    let room = index.min(chunks / 5) / 2;
    let total = chunks + room;
    assert!(room > 100 && index_share(total) > room, "{chunks} {index}");
    h.store_mut().set_budgets(Budgets { surface: u64::MAX, total });
    assert!(h.store().over_total_budget().unwrap(), "{chunks} + {index} against {total}");
    let mut txn = h.store_mut().begin().unwrap();
    let pruned = txn.enforce_budgets().unwrap();
    txn.commit().unwrap();
    assert!(!pruned.is_empty(), "the oldest output makes room");
    assert!(pruned.iter().all(|p| p.first_line > 0));
    for p in &pruned {
        let s = (0..STREAMS).find(|s| h.source(*s) == p.source).unwrap();
        h.kept[s].first = h.kept[s].first.max(p.first_line);
    }
    assert!(!h.store().over_total_budget().unwrap());
    let held = h.store().output_disk_bytes(None).unwrap()
        + h.store().search_index_bytes().unwrap().min(index_share(total));
    assert!(held <= total, "{held} bytes held against {total}");
    h.check(0, UNBOUNDED);
    h.check_rows();
}

/// Text of `bytes` bytes in lines of `chars` characters drawn from `alphabet` by a fixed
/// pseudo-random sequence, `cells` cells per character.
fn text_lines(alphabet: &[char], chars: usize, cells: u32, bytes: usize) -> Vec<LogicalLine> {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut lines = Vec::new();
    let mut total = 0;
    while total < bytes {
        let text: String = (0..chars)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                alphabet[(state % alphabet.len() as u64) as usize]
            })
            .collect();
        total += text.len();
        let width = cells * text.chars().count() as u32;
        lines.push(LogicalLine::segment(StyledText::plain(text).unwrap(), width, false));
    }
    lines
}

/// Round 2, decision 2: what a row is counted at is never less than what its text takes in the
/// database's pages, for ASCII words, base64, and CJK text.
#[test]
fn the_estimate_is_at_least_what_the_index_takes_on_disk() {
    let words: Vec<char> = "the quick brown fox jumps over a lazy dog; error: 404 at line \
                            0x7ff3 (retry 3/5) WARN cargo build --release"
        .chars()
        .collect();
    let base64: Vec<char> =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".chars().collect();
    let cjk: Vec<char> = (0x4E00u32..0x4E00 + 2_000).filter_map(char::from_u32).collect();
    let kinds: [(&str, &[char], usize, u32); 3] = [
        ("ascii", words.as_slice(), 100, 1),
        ("base64", base64.as_slice(), 76, 1),
        ("cjk", cjk.as_slice(), 40, 2),
    ];
    for (kind, alphabet, chars, cells) in kinds {
        let mut h = Harness::new(256 * 1024);
        let empty = h.store().search_index_disk_bytes().unwrap();
        let lines = text_lines(alphabet, chars, cells, 640 * 1024);
        for batch in lines.chunks(500) {
            let writer = h.writers[0].as_mut().unwrap();
            let next = writer.next_line();
            writer.append(next, batch).unwrap();
            h.publish(0b001, None);
        }
        h.index_all();
        let estimate = h.store().search_index_bytes().unwrap();
        let disk = h.store().search_index_disk_bytes().unwrap() - empty;
        let rows = count(h.store().conn_for_tests(), "SELECT count(*) FROM output_search");
        eprintln!("{kind}: {rows} rows, estimate {estimate} bytes, pages {disk} bytes");
        assert!(estimate >= disk, "{kind}: estimate {estimate} < {disk} on disk");
    }
}

#[test]
fn the_index_is_measured_page_by_page() {
    let mut h = published(400, 2_048, false);
    let empty = h.store().search_index_disk_bytes().unwrap();
    h.index_all();
    let full = h.store().search_index_disk_bytes().unwrap();
    assert!(full > empty, "{empty} -> {full}");
    assert!(h.store().search_index_bytes().unwrap() > 0);
}

#[test]
fn queries_become_trigram_lookups() {
    let q = |text: &str, ignore_case| SearchQuery { text: text.into(), ignore_case };
    assert_eq!(fts_query(&q("ab", false)), None, "no trigram: every row is read");
    assert_eq!(fts_query(&q("ABC", false)).as_deref(), Some("\"abc\""), "folded");
    assert_eq!(
        fts_query(&q("a\"bcd", true)).as_deref(),
        Some("\"a\"\"b\" AND \"\"\"bc\" AND \"bcd\"")
    );
    assert_eq!(fts_query(&q("aaaaa", true)).as_deref(), Some("\"aaa\""), "each trigram once");
    let long = fts_query(&q(&"abcdefghij".repeat(40), false)).unwrap();
    assert!(long.matches(" AND ").count() < MAX_TRIGRAMS, "{long}");
    assert_eq!(
        index_text(&[word("Ab", true), word("C", false), LogicalLine::cleared()]),
        "abc\n\n"
    );
}

fn word(text: &str, continues: bool) -> LogicalLine {
    LogicalLine::segment(StyledText::plain(text).unwrap(), text.len() as u32, continues)
}

#[test]
fn rows_are_numbered_within_their_stream_and_reserve_ids_for_their_pieces() {
    assert_eq!(row_base(1).unwrap(), 1 << 32);
    assert_eq!(row_limit(row_base(1).unwrap()), (2 << 32) - 1);
    assert!(row_base(-1).is_err());
    assert!(row_base(i64::from(i32::MAX) + 1).is_err());
    assert_eq!(ids_for(0), 1);
    assert_eq!(ids_for(PIECE_FLOOR_BYTES - 1), 1);
    assert_eq!(ids_for(4 * 1024 * 1024), 86);
    // The estimate counts distinct trigrams, each with its own bytes.
    assert_eq!(index_estimate("aaaaaa"), INDEX_BYTES_PER_ROW + INDEX_BYTES_PER_TRIGRAM + 3);
    assert_eq!(index_estimate("abcd"), INDEX_BYTES_PER_ROW + 2 * (INDEX_BYTES_PER_TRIGRAM + 3));
    assert_eq!(index_estimate("一二三"), INDEX_BYTES_PER_ROW + INDEX_BYTES_PER_TRIGRAM + 9);
    assert_eq!(index_share(1_000), 200);
}

/// Round 2, decision 1: a page checks what it has cost before every source, so a rare query
/// over a surface of thousands of runs, where the index names no row of most of them, ends
/// each page within its budget: with no time to spend, a page finishes one stream. The pages
/// still find exactly the one match.
#[test]
fn a_rare_query_over_thousands_of_runs_ends_each_page_within_its_budget() {
    const RUNS: usize = 2_000;
    const NEEDLE_RUN: usize = 1_337;
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("store")).unwrap();
    let mut nb = notebook(&mut store);
    let mut sources = Vec::new();
    // One transaction a run: the previous run's output and end, and this run's start.
    let mut previous: Option<(RunId, OutputWriter)> = None;
    for i in 0..=RUNS {
        // The writer outlives the transaction that publishes it.
        let mut finishing = previous.take();
        let mut txn = store.begin().unwrap();
        if let Some((run, writer)) = finishing.as_mut() {
            let run = *run;
            let source = OutputSource::Run(run);
            let size = txn.publish(writer).unwrap();
            txn.apply_delta(&nb.document.grow_output(source, size).unwrap()).unwrap();
            nb.kernel.run_finished(run).unwrap();
            let at = Timestamp(20);
            let finished =
                nb.document.finish_run(run, RunStatus::Succeeded, at, None, false).unwrap();
            txn.apply_delta(&finished).unwrap();
        }
        let mut started = None;
        if i < RUNS {
            let (cell, run) = (CellId::new(), RunId::new());
            let kernel = nb.kernel.id();
            let text = format!("run {i}");
            let queued =
                nb.document.append_command(cell, run, kernel, text, RunOrigin::User).unwrap();
            nb.kernel.submit(run).unwrap();
            assert_eq!(nb.kernel.dispatch(), Some(run));
            let number = nb.kernel.run_started(run).unwrap();
            let start = nb.document.start_run(run, number, Timestamp(10), None, true, 0).unwrap();
            txn.apply_delta(&queued).unwrap();
            txn.apply_delta(&start).unwrap();
            sources.push((cell, OutputSource::Run(run)));
            started = Some(run);
        }
        txn.update_kernel_session(&record(&nb.kernel)).unwrap();
        txn.commit().unwrap();
        if let Some(run) = started {
            let mut writer = store.output_writer(OutputSource::Run(run)).unwrap();
            let text = if i == NEEDLE_RUN {
                format!("run {i} found the NEEDLE")
            } else {
                format!("run {i} wrote this line")
            };
            let cells = text.len() as u32;
            let line = LogicalLine::segment(StyledText::plain(text).unwrap(), cells, false);
            writer.append(0, &[line]).unwrap();
            previous = Some((run, writer));
        }
    }
    while store.index_output(IndexLimits::DEFAULT).unwrap() {}
    let query = SearchQuery { text: "needle".into(), ignore_case: true };
    let all = store.search(&query, &sources, None, 0, UNBOUNDED).unwrap();
    assert_eq!(all.matches.len(), 1, "{all:?}");
    assert_eq!(all.matches[0].cell, sources[NEEDLE_RUN].0);
    assert_eq!(all.next, None);
    let spent = SearchWork { bytes: u64::MAX, time: Duration::ZERO };
    let mut after: Option<SearchPosition> = None;
    let mut found = Vec::new();
    let mut pages = 0;
    loop {
        let page = store.search(&query, &sources, after, 0, spent).unwrap();
        page.validate(after.as_ref()).unwrap();
        pages += 1;
        assert!(pages <= RUNS, "every page moves on by a stream");
        found.extend(page.matches);
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(found, all.matches);
    assert_eq!(pages, RUNS, "a page with no time to spend finishes one stream");
}

/// Round 2, decision 6: deleting a surface whose output fills its budget (500 MB: 7,629 indexed
/// pieces of 64 KiB) takes its index out in the same transaction. How long that takes, and the
/// part of it that keeps the index's size, is printed (`--no-capture`; bench.md "Search
/// index").
#[test]
fn deleting_a_full_surface_takes_its_index_out_with_it() {
    const ROWS: i64 = (Budgets::DEFAULT.surface / INDEX_PIECE_BYTES as u64) as i64;
    let mut h = Harness::new(64 * 1024);
    append_filler(&mut h, 0, 0..1);
    h.publish(0b001, None);
    // The rows of a full surface, each of them that one line: a deletion costs per row (the
    // row, its index entries, its text's entry, the triggers), not per byte of text.
    let conn = h.store().conn_for_tests();
    conn.execute(
        "WITH RECURSIVE k(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM k WHERE n < ?1) \
         INSERT INTO output_search \
         (id, id_end, stream, seq, first_line, end_line, continues, indexed) \
         SELECT s.id + 16 + k.n, s.id + 17 + k.n, s.stream, s.seq, 0, 1, 0, 0 \
         FROM k, (SELECT id, stream, seq FROM output_search) s",
        [ROWS - 1],
    )
    .unwrap();
    h.index_all();
    let conn = h.store().conn_for_tests();
    assert_eq!(count(conn, "SELECT count(*) FROM output_search WHERE indexed = 1"), ROWS);
    // What keeping the size costs: one update of the size a row, as the triggers do.
    conn.execute_batch("SAVEPOINT sizes").unwrap();
    let started = Instant::now();
    for _ in 0..ROWS {
        conn.prepare_cached(
            "UPDATE output_search_meta SET index_bytes = index_bytes - 0 WHERE one = 1",
        )
        .unwrap()
        .execute([])
        .unwrap();
    }
    let sizes = started.elapsed();
    conn.execute_batch("ROLLBACK TO sizes; RELEASE sizes").unwrap();
    let started = Instant::now();
    h.delete(0);
    let took = started.elapsed();
    eprintln!("deleting a surface of {ROWS} indexed rows: {took:?}, of which sizes {sizes:?}");
    let conn = h.store().conn_for_tests();
    assert!(text_ids(conn).is_empty(), "no text of the surface is left");
    assert_eq!(index_estimate_bytes(conn).unwrap(), 0);
    assert!(took < Duration::from_secs(5), "{took:?}");
    h.check_rows();
}
