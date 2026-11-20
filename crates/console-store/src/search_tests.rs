//! The search index against a model of what the store holds: after any interleaving of
//! appends, publishes (some stopped by a crash), indexing steps, removals, and deletions, a
//! search finds exactly what a search of the kept lines finds (spec §3.8, F-019), never anything
//! removed or deleted (spec §10.5), and the index holds text only for rows that exist; plus the
//! migration of older output, the rebuild at another Unicode version, and bounded steps.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use console_domain::ids::{CellId, RunId};
use console_domain::output::{LogicalLine, OutputSource, StyledText};
use console_domain::search::{SearchMatch, SearchPosition, SearchQuery};
use proptest::prelude::*;
use rusqlite::Connection;
use tempfile::TempDir;

use super::*;
use crate::store::Failpoint;
use crate::testing::{Notebook, db_path, notebook, start_run};
use crate::{MIGRATIONS, OutputWriter, Store, StoreError};

const STREAMS: usize = 3;

/// No bound: a page ends only at its limit or at the end.
const UNBOUNDED: SearchWork = SearchWork { bytes: u64::MAX, time: Duration::MAX };

/// Every page ends as soon as it has moved on.
const EAGER: SearchWork = SearchWork { bytes: 0, time: Duration::MAX };

/// Line `index` of stream `stream`: a few short words of a small alphabet, so that searches
/// find many matches, some across segments; now and then a marker line.
fn word_line(stream: usize, index: u64) -> LogicalLine {
    let mut h = (stream as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ index.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 31;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 29;
    if h.is_multiple_of(19) {
        return LogicalLine::cleared();
    }
    const WORDS: [&str; 8] = ["ab", "ba", "aab", "b", " ", "abab", "Ab", "é"];
    let text: String =
        (0..(h >> 8) % 4).map(|k| WORDS[((h >> (16 + 4 * k)) % 8) as usize]).collect();
    let cells = text.chars().count() as u32;
    LogicalLine::segment(StyledText::plain(text).unwrap(), cells, (h >> 40).is_multiple_of(3))
}

fn queries() -> Vec<SearchQuery> {
    let q = |text: &str, ignore_case| SearchQuery { text: text.into(), ignore_case };
    vec![
        q("a", false),
        q("ab", true),
        q("aba", false),
        q("bab", true),
        q("abab", false),
        q("b a", false),
        q("AB", true),
        q("aab", false),
        q("éa", true),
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
}

impl Harness {
    fn new() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let mut store = Store::open(&root).unwrap();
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

    fn crash(&mut self) {
        self.writers.clear();
        self.store = None;
        let store = Store::open(&self.root).unwrap();
        self.writers = (0..STREAMS)
            .map(|s| (!self.kept[s].deleted).then(|| store.output_writer(self.source(s)).unwrap()))
            .collect();
        self.store = Some(store);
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

    fn index(&mut self, budget: usize) {
        self.store_mut().index_output(budget).unwrap();
    }

    fn index_all(&mut self) {
        while self.store_mut().index_output(INDEX_STEP_BYTES).unwrap() {}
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

    /// Deletes the cell of a stream's run, with its run and output (spec §3.10).
    fn delete(&mut self, stream: usize) {
        if self.kept[stream].deleted {
            return;
        }
        let cell = self.cells[stream];
        let book = &mut self.books[stream];
        let revision = book.document.cell(cell).unwrap().revision;
        let delta = book.document.delete_cell(cell, revision).unwrap();
        let mut txn = self.store.as_mut().unwrap().begin().unwrap();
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
        for _ in 0..20_000 {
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
    /// lines without gap or overlap, each within its chunk, and the full-text index holds text
    /// for exactly the rows marked indexed (spec §10.5: nothing of removed output is left).
    fn check_rows(&mut self) {
        self.writers.clear();
        self.store = None;
        let conn = Connection::open(db_path(&self.root)).unwrap();
        for s in 0..STREAMS {
            let rows = rows_of(&conn, self.runs[s]);
            let Kept { committed, first, deleted } = self.kept[s];
            if deleted {
                assert!(rows.is_empty(), "stream {s} was deleted: {rows:?}");
                continue;
            }
            let mut next = first;
            for (start, end) in &rows {
                assert_eq!(*start, next, "stream {s}: {rows:?}");
                assert!(start < end);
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
        drop(conn);
        self.crash();
    }
}

/// The rows of a run's stream, in order: `(first line, end line)`.
fn rows_of(conn: &Connection, run: RunId) -> Vec<(u64, u64)> {
    conn.prepare(
        "SELECT r.first_line, r.end_line FROM output_search r JOIN output_streams s \
         ON s.id = r.stream WHERE s.run = ?1 ORDER BY r.id",
    )
    .unwrap()
    .query_map([run.to_bytes()], |row| Ok((row.get(0)?, row.get(1)?)))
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

#[derive(Debug, Clone)]
enum Op {
    Append { stream: usize, count: u64 },
    Publish { mask: u8, fail: Option<Failpoint> },
    Index { budget: usize },
    Remove { stream: usize, first: u64 },
    Delete { stream: usize },
    Crash,
    Check { limit: u32, eager: bool },
}

fn failpoint() -> impl Strategy<Value = Option<Failpoint>> {
    prop_oneof![
        6 => Just(None),
        1 => Just(Some(Failpoint::ChunkAfterPublish)),
        1 => Just(Some(Failpoint::BeforeCommit)),
        1 => Just(Some(Failpoint::AfterCommit)),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let stream = 0..STREAMS;
    prop_oneof![
        8 => (stream.clone(), prop_oneof![3 => 1u64..20, 1 => 100u64..400])
            .prop_map(|(stream, count)| Op::Append { stream, count }),
        6 => (1u8..8, failpoint()).prop_map(|(mask, fail)| Op::Publish { mask, fail }),
        3 => prop_oneof![Just(1usize), Just(256), Just(INDEX_STEP_BYTES)]
            .prop_map(|budget| Op::Index { budget }),
        2 => (stream.clone(), 0u64..600).prop_map(|(stream, first)| Op::Remove { stream, first }),
        1 => stream.prop_map(|stream| Op::Delete { stream }),
        1 => Just(Op::Crash),
        2 => (prop_oneof![Just(0u32), Just(1), Just(3)], any::<bool>())
            .prop_map(|(limit, eager)| Op::Check { limit, eager }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// Spec §3.8, §10.5, F-019: whatever happened to the output, indexed or not yet, a search,
    /// page by page, finds exactly the matches of the kept lines, and the index holds nothing of
    /// removed or deleted output.
    #[test]
    fn a_search_finds_exactly_the_kept_lines_matches_whatever_happened(
        ops in proptest::collection::vec(op(), 1..36)
    ) {
        let mut h = Harness::new();
        for op in ops {
            match op {
                Op::Append { stream, count } => h.append(stream, count),
                Op::Publish { mask, fail } => h.publish(mask, fail),
                Op::Index { budget } => h.index(budget),
                Op::Remove { stream, first } => h.remove(stream, first),
                Op::Delete { stream } => h.delete(stream),
                Op::Crash => h.crash(),
                Op::Check { limit, eager } => {
                    h.check(limit, if eager { EAGER } else { UNBOUNDED });
                }
            }
        }
        h.check(0, UNBOUNDED);
        h.check_rows();
        h.index_all();
        h.check(2, EAGER);
        h.check_rows();
    }
}

/// A harness whose three streams hold `lines` published lines each, indexed or not.
fn published(lines: u64, indexed: bool) -> Harness {
    let mut h = Harness::new();
    for stream in 0..STREAMS {
        h.append(stream, lines);
    }
    h.publish(0b111, None);
    if indexed {
        h.index_all();
    }
    h
}

#[test]
fn a_cleared_or_deleted_streams_text_leaves_the_index_in_the_same_transaction() {
    let mut h = published(200, true);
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

#[test]
fn a_search_reads_only_the_rows_the_index_names_and_finds_a_line_at_the_end() {
    // 3,000 lines of about 600 KB in many chunks; the needle is only in the last line.
    let mut h = Harness::new();
    let source = h.source(1);
    for batch in 0..30u64 {
        let lines: Vec<LogicalLine> = (batch * 100..batch * 100 + 100).map(filler_line).collect();
        h.writers[1].as_mut().unwrap().append(batch * 100, &lines).unwrap();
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

#[test]
fn an_index_step_is_bounded_and_the_steps_reach_everything() {
    let mut h = Harness::new();
    for _ in 0..20 {
        for stream in 0..STREAMS {
            h.append(stream, 300);
        }
        h.publish(0b111, None);
    }
    let waiting = |h: &Harness| -> i64 {
        let conn = &h.store().conn_for_tests();
        conn.query_row("SELECT count(*) FROM output_search WHERE indexed = 0", [], |r| r.get(0))
            .unwrap()
    };
    let before = waiting(&h);
    assert!(before > 3, "{before} rows wait");
    assert!(h.store_mut().index_output(1).unwrap(), "one small step leaves rows waiting");
    let after_one = waiting(&h);
    assert!(after_one < before && after_one > 0, "{before} -> {after_one}");
    let mut steps = 1;
    while h.store_mut().index_output(INDEX_STEP_BYTES).unwrap() {
        steps += 1;
        assert!(steps < 1_000);
    }
    assert_eq!(waiting(&h), 0);
    h.check(0, UNBOUNDED);
    h.check_rows();
}

#[test]
fn output_stored_before_the_index_is_indexed_after_the_migration() {
    let mut h = published(300, false);
    h.writers.clear();
    h.store = None;
    // Back to version 5: the index's objects dropped, as a store of the previous build.
    let version = MIGRATIONS.iter().find(|m| m.name == "output_search").unwrap().version;
    {
        let conn = Connection::open(db_path(&h.root)).unwrap();
        conn.execute_batch(
            "DROP TABLE output_text;
             DROP TABLE output_search;
             DROP TABLE output_search_meta;",
        )
        .unwrap();
        conn.execute("DELETE FROM schema_meta WHERE version >= ?1", [version]).unwrap();
        conn.pragma_update(None, "user_version", version - 1).unwrap();
    }
    h.crash();
    assert_eq!(h.store().migration().from, version - 1);
    // Every chunk waits; searches read it meanwhile.
    h.check(0, UNBOUNDED);
    h.check_rows();
    h.index_all();
    h.check(1, EAGER);
    h.check_rows();
}

#[test]
fn an_index_folded_at_another_unicode_version_is_built_again() {
    let mut h = published(200, true);
    h.writers.clear();
    h.store = None;
    {
        let conn = Connection::open(db_path(&h.root)).unwrap();
        conn.execute("UPDATE output_search_meta SET unicode = '1.1.0'", []).unwrap();
    }
    h.crash();
    {
        let conn = h.store().conn_for_tests();
        assert!(text_ids(conn).is_empty(), "the old index is emptied");
        let waiting: i64 = conn
            .query_row("SELECT count(*) FROM output_search WHERE indexed <> 0", [], |r| r.get(0))
            .unwrap();
        assert_eq!(waiting, 0, "every row waits");
        let unicode: String =
            conn.query_row("SELECT unicode FROM output_search_meta", [], |r| r.get(0)).unwrap();
        assert_eq!(unicode, unicode_version());
    }
    h.check(0, UNBOUNDED);
    h.index_all();
    h.check(0, UNBOUNDED);
    h.check_rows();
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
fn rows_are_numbered_within_their_stream() {
    assert_eq!(row_base(1).unwrap(), 1 << 32);
    assert_eq!(row_limit(row_base(1).unwrap()), (2 << 32) - 1);
    assert!(row_base(-1).is_err());
    assert!(row_base(i64::from(i32::MAX) + 1).is_err());
}
