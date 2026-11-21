//! The search index of output, and searching output with it (spec §3.8 "Search: within a
//! cell, within a surface ... including output not currently loaded", §10.5, F-019; client.md
//! "Search"; `console_domain::search` defines what matches).
//!
//! # The index (`schema_v6.sql`)
//!
//! Every publish records the lines it adds to each chunk as a row of `output_search` in the same
//! transaction ([`record`]): the row names the lines and the chunk they are in, and goes with
//! that chunk. Output removed by retention or a clear, and the output of a deleted run, cell, or
//! surface, so leaves the index in the same transaction as its lines (spec §10.5); a removal
//! that keeps some lines of a row ([`removed`]) takes the row's text out of the index at once and
//! indexes the lines kept again later.
//!
//! The text of a row is put into the full-text index later, in bounded steps ([`index_step`])
//! that the daemon's store thread takes while it is idle, so that indexing never slows output
//! down (spec §1.5 M-08). A step indexes pieces of at most [`INDEX_PIECE_BYTES`] of text, newest
//! output first, and stops after [`IndexLimits`]: a row longer than a piece is split, its rest
//! waiting as a row of its own under the next of the IDs the row reserved. A row is never merged
//! into another: text is indexed again only when a removal kept part of its row, or when the
//! index's share left it out and has room again ("Disk" below). A step commits without waiting
//! for the disk (`synchronous = NORMAL`): a crash may lose it, which leaves its rows waiting.
//! Rows written before schema version 6, every row after the daemon's Unicode version changed,
//! and the rows whose chunk could not be read, at the next open ([`open_index`]), wait in the
//! same way.
//!
//! Each step writes a new segment of the full-text index. FTS5 merges segments itself, by
//! default inside the write that adds one ("automerge": every 64 leaf pages written it merges
//! 64 pages per level of the index) and all at once when a level holds 16 segments
//! ("crisismerge"), which made a few steps take some 140 ms instead of 4. The store turns
//! automerge off ([`open_index`]) and merges in steps of their own instead ([`merge_step`]): at
//! most [`MERGE_PAGES`] pages each, between the steps that index, once a level holds
//! [`MERGE_AFTER_SEGMENTS`] segments (FTS5's `usermerge`) and for as long as there is merge work.
//! FTS5's crisis merge is set to twice as many segments, which the merge steps keep a level
//! from reaching. A deletion (retention, a clear) leaves the merge to these steps too, instead
//! of a publishing commit.
//!
//! # Searching ([`search`])
//!
//! A search reads the output streams of its scope in the order of
//! [`SearchPosition`](console_domain::search::SearchPosition). In each stream it reads the rows
//! the index names (every trigram of the folded text is in the row's text), every row not
//! indexed, and every row whose last line continues into the next row; a query shorter than
//! three characters has no trigram and reads every row. It reads a row's lines from the chunk
//! files and checks them with [`OutputSearch`], reading on past the row to the end of a logical
//! line that runs on. So the index only skips lines that cannot hold a match, and what a search
//! finds is exactly what [`SearchQuery::find`] finds in each whole logical line:
//!
//! * a row that is not read holds no match: no match lies within its text (the index would name
//!   it), and none starts in it and runs on into the next row (its last line would continue);
//! * reading starts at a row whose first line starts a logical line, or reads on from the row
//!   before; so every logical line is searched from its start, or from where a page resumes.
//!
//! A chunk that cannot be read is skipped with a warning (its lines cannot be searched); every
//! search tries it again, and the store tries to index it again at every open. A page ends when
//! it holds its limit of matches, or once it has read [`SearchWork::bytes`] of chunk files or
//! spent [`SearchWork::time`], checked before every chunk file it reads (the lines of a chunk
//! read are searched) and before every source, where the next page resumes: where the search
//! of the last stream read ended ([`OutputSearch::next_position`]), or past the last line of a
//! stream none of whose rows could hold a match.
//!
//! # Disk (spec §10.3)
//!
//! Each indexed row counts an estimate of what its text takes in the index ([`index_estimate`]:
//! per distinct trigram the entry that names the row, `detail = none`, plus the row's own
//! records), and their sum is the index's size against the budgets:
//!
//! * The index has a share of the store's total budget, [`INDEX_SHARE_PERCENT`]. Past it, the
//!   index takes its own oldest rows out (`indexed = 3`), or leaves a waiting row out when every
//!   indexed row is newer. Rows left out are indexed again, newest first, once the index is back
//!   below seven eighths of its share. A search reads them as it reads any row not indexed.
//! * Retention counts the chunk files and the index together against the total budget
//!   (`crate::output::retention`): output is pruned to make room for the index within its
//!   share, so the store as a whole stays within the budget and recent output stays indexed.
//!
//! [`index_disk_bytes`] measures the index page by page. A migration backup carries an empty
//! index ([`empty_index`]); it is rebuilt afterwards like any waiting output.

use std::collections::{HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use console_domain::ids::{CellId, RunId};
use console_domain::limits::MAX_TEXT_BYTES;
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::search::{
    OutputSearch, SearchMatch, SearchPage, SearchPosition, SearchQuery, comes_after, fold_case,
    page_limit,
};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};

use crate::StoreError;
use crate::output::{self, ChunkCache, ChunkRow, chunk::Chunk, chunk_row_from, read_chunk};
use crate::store::{Failpoint, Failpoints};

/// The low bits of a row ID: the row's number within its stream.
const ROW_NUMBER_BITS: u32 = 32;

/// Trigrams of a query looked up in the index at most *(tunable)*: spread over the text, they
/// narrow the rows to read about as well as all of them would.
const MAX_TRIGRAMS: usize = 12;

/// Candidate rows fetched from the database at a time.
const CANDIDATE_BATCH: i64 = 256;

/// Most bytes of text one indexed row holds *(tunable)*: the indexer splits a recorded row into
/// pieces of at most this much (a piece of one line holds the whole line, at most a segment of
/// [`MAX_TEXT_BYTES`]).
pub const INDEX_PIECE_BYTES: usize = 64 * 1024;

/// A piece split off before the end of its row holds more than this: the line after it, at
/// most [`MAX_TEXT_BYTES`], did not fit. So a row of `n` bytes needs at most
/// `1 + n / PIECE_FLOOR_BYTES` IDs ([`ids_for`]).
const PIECE_FLOOR_BYTES: u64 = (INDEX_PIECE_BYTES - MAX_TEXT_BYTES) as u64;

const _: () = assert!(PIECE_FLOOR_BYTES == 49_152, "schema_v6.sql reserves IDs with this number");

/// Lines read at a time while a piece is built.
const LINE_BATCH: u64 = 256;

/// The index bytes an indexed row is counted at: per distinct trigram of its text, the entry that
/// names the row in that trigram's list. With `detail = none` that is, in the segment a step
/// writes, the trigram's key (two length bytes and the bytes that differ from the key before
/// it, at most the trigram's own), the row's ID (five or six bytes) and the key's place in the
/// page's index (one or two bytes): this much plus the trigram's own bytes, 13 for an ASCII
/// trigram, 19 for one of three CJK characters. Segments merged later hold each key once, so
/// the count stays above what the pages take (measured: `search_tests`, "dbstat") ...
const INDEX_BYTES_PER_TRIGRAM: u64 = 10;

/// ... plus the row's own records: its `output_search` row and index entries, and FTS5's size
/// record of it, at the fill of a B-tree page.
const INDEX_BYTES_PER_ROW: u64 = 160;

/// The index's share of the store's total budget for output, in percent *(tunable)*.
pub const INDEX_SHARE_PERCENT: u64 = 20;

/// Pages of the full-text index one merge step writes at most ([`merge_step`]) *(tunable)*:
/// FTS5's own unit of incremental merge work is 64 pages per level, done inside an insert.
pub(crate) const MERGE_PAGES: i64 = 32;

/// Segments of a level that a merge step merges, and new segments after which one is tried
/// *(tunable)*: FTS5's `usermerge`. The level of new segments is merged once it holds this
/// many, as FTS5's own crisis merge did by default; a step tried earlier finds nothing to do.
pub(crate) const MERGE_AFTER_SEGMENTS: u32 = 16;

/// FTS5's settings (module documentation): no merging inside a write (`automerge` 0), merge
/// steps merge a level of [`MERGE_AFTER_SEGMENTS`] segments (`usermerge`), and a write merges a
/// level all at once only at twice as many (`crisismerge`), which the merge steps keep a level
/// from reaching.
const FTS5_MERGING: [(&str, i64); 3] = [
    ("automerge", 0),
    ("usermerge", MERGE_AFTER_SEGMENTS as i64),
    ("crisismerge", 2 * MERGE_AFTER_SEGMENTS as i64),
];

/// Most indexed rows one step takes out of the index to keep its share; then the waiting row is
/// left out instead.
const MAX_EVICTIONS: usize = 16;

/// The bytes the index may take of the store's `total` budget.
pub(crate) fn index_share(total: u64) -> u64 {
    total / 100 * INDEX_SHARE_PERCENT
}

/// What one page of a search may cost at most (client.md "Search": the daemon may end a page
/// early to bound the work of one request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchWork {
    /// Bytes of chunk files read.
    pub bytes: u64,
    /// Time spent.
    pub time: Duration,
}

/// What one step of indexing may cost ([`Store::index_output`](crate::Store::index_output)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexLimits {
    /// Bytes of text: a step indexes no further piece once it has indexed this much.
    pub text_bytes: usize,
    /// Time: a step starts no further piece once it has spent this long. Each step indexes at
    /// least one piece (or leaves one out): a piece is never cut short, so that the IDs its row
    /// reserved suffice.
    pub time: Duration,
}

impl IndexLimits {
    /// One piece of at most [`INDEX_PIECE_BYTES`], in about 3 ms *(tunable)*.
    pub const DEFAULT: IndexLimits =
        IndexLimits { text_bytes: INDEX_PIECE_BYTES, time: Duration::from_millis(3) };
}

/// Why a step of indexing failed ([`Store::index_output`](crate::Store::index_output)).
#[derive(Debug, thiserror::Error)]
pub enum IndexError {
    /// The step failed and was rolled back: the store is as it was. The caller stops indexing;
    /// searches stay exact, reading what is not indexed.
    #[error("indexing output for search failed: {0}")]
    Step(#[source] StoreError),
    /// The store's connection could not be set back to full durability after the step: the
    /// store must not be written further.
    #[error("the store could not return to full durability after indexing: {0}")]
    Durability(#[source] StoreError),
}

/// The Unicode version the store folds text at: the one of [`fold_case`] in this build.
pub(crate) fn unicode_version() -> String {
    let (major, minor, update) = char::UNICODE_VERSION;
    format!("{major}.{minor}.{update}")
}

/// The ID of a stream's first row; its rows are numbered up from it.
fn row_base(stream: i64) -> Result<i64, StoreError> {
    if !(0..=i64::from(i32::MAX)).contains(&stream) {
        return Err(StoreError::invalid("output search", "stream number out of range"));
    }
    Ok(stream << ROW_NUMBER_BITS)
}

/// The ID of a stream's last possible row.
fn row_limit(base: i64) -> i64 {
    base | ((1i64 << ROW_NUMBER_BITS) - 1)
}

/// The IDs a row of `bytes` bytes of chunk file reserves: one per piece the indexer may split
/// it into (its text is at most its bytes).
fn ids_for(bytes: u64) -> i64 {
    1 + i64::try_from(bytes / PIECE_FLOOR_BYTES).unwrap_or(i64::MAX / 2)
}

// ---------------------------------------------------------------------------------------------
// Writing the index
// ---------------------------------------------------------------------------------------------

/// Records lines a publish added to a chunk (module documentation): `lines` of stream `stream`,
/// in chunk `seq`, taking `bytes` of the chunk file; `continues` when the last of them continues
/// a logical line (or may: a search reads such a row whatever the index says). Their text is
/// indexed later ([`index_step`]).
pub(crate) fn record(
    tx: &Connection,
    stream: i64,
    seq: u64,
    lines: Range<u64>,
    bytes: u64,
    continues: bool,
) -> Result<(), StoreError> {
    if lines.is_empty() {
        return Ok(());
    }
    let base = row_base(stream)?;
    let last_end: Option<i64> = tx
        .prepare_cached(
            "SELECT id_end FROM output_search WHERE id BETWEEN ?1 AND ?2 ORDER BY id DESC LIMIT 1",
        )?
        .query_row(params![base, row_limit(base)], |row| row.get(0))
        .optional()?;
    let id = last_end.unwrap_or(base);
    let id_end = id
        .checked_add(ids_for(bytes))
        .filter(|end| end - 1 <= row_limit(base))
        .ok_or_else(|| StoreError::invalid("output search", "a stream has too many rows"))?;
    tx.prepare_cached(
        "INSERT INTO output_search \
         (id, id_end, stream, seq, first_line, end_line, continues, indexed) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
    )?
    .execute(params![id, id_end, stream, seq, lines.start, lines.end, continues])?;
    Ok(())
}

/// The lines of stream `stream` below `first_line` were removed (spec §3.10 "Clear output",
/// §10.3 retention): the rows below it go with their text; an indexed row that keeps some of its
/// lines loses its text now and is indexed again from the lines it keeps.
pub(crate) fn removed(tx: &Connection, stream: i64, first_line: u64) -> Result<(), StoreError> {
    tx.prepare_cached("DELETE FROM output_search WHERE stream = ?1 AND end_line <= ?2")?
        .execute(params![stream, first_line])?;
    tx.prepare_cached(
        "UPDATE output_search SET first_line = ?2, \
         indexed = CASE indexed WHEN 1 THEN 0 ELSE indexed END \
         WHERE stream = ?1 AND end_line > ?2 AND first_line < ?2",
    )?
    .execute(params![stream, first_line])?;
    Ok(())
}

/// Takes every row's text out of the index and sets the rows waiting again, in one
/// transaction.
fn unindex_all(conn: &mut Connection, unicode: Option<&str>) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // The index is emptied at once; the rows' triggers then find no text to take out.
    tx.execute("INSERT INTO output_text (output_text) VALUES ('delete-all')", [])?;
    tx.execute("UPDATE output_search SET indexed = 0 WHERE indexed <> 0", [])?;
    tx.execute("UPDATE output_search_meta SET index_bytes = 0 WHERE one = 1", [])?;
    if let Some(unicode) = unicode {
        tx.execute("UPDATE output_search_meta SET unicode = ?1 WHERE one = 1", [unicode])?;
    }
    tx.commit()?;
    Ok(())
}

/// At open: an index whose text was folded at another Unicode version than this build's is
/// emptied, and every row waits to be indexed again (client.md "Search": "an index built at
/// another Unicode version is rebuilt"); rows whose chunk could not be read wait again
/// (`indexed = 2`: a chunk may be readable again); FTS5 merges only in steps of their own
/// (`FTS5_MERGING`, settings stored with the index; module documentation). Writes nothing when
/// there is nothing to do.
pub(crate) fn open_index(conn: &mut Connection) -> Result<(), StoreError> {
    let mut differ = false;
    for (key, value) in FTS5_MERGING {
        let stored: Option<i64> = conn
            .prepare_cached("SELECT v FROM output_text_config WHERE k = ?1")?
            .query_row([key], |row| row.get(0))
            .optional()?;
        differ |= stored != Some(value);
    }
    if differ {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (key, value) in FTS5_MERGING {
            tx.execute(
                "INSERT INTO output_text (output_text, rank) VALUES (?1, ?2)",
                params![key, value],
            )?;
        }
        tx.commit()?;
    }
    let unreadable: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM output_search WHERE indexed = 2)",
        [],
        |row| row.get(0),
    )?;
    if unreadable {
        conn.execute("UPDATE output_search SET indexed = 0 WHERE indexed = 2", [])?;
    }
    let stored: String =
        conn.query_row("SELECT unicode FROM output_search_meta WHERE one = 1", [], |row| {
            row.get(0)
        })?;
    let current = unicode_version();
    if stored == current {
        return Ok(());
    }
    unindex_all(conn, Some(&current))?;
    if !stored.is_empty() {
        tracing::info!(from = %stored, to = %current, "the search index is rebuilt for another Unicode version");
    }
    Ok(())
}

/// Before a migration backup (`crate::migrate`): the index's text leaves the database, which
/// it can be rebuilt from, so that the backup does not carry it; its rows wait to be indexed
/// again. Nothing for a database without the index (before schema version 6).
pub(crate) fn empty_index(conn: &mut Connection) -> Result<(), StoreError> {
    let has_index: bool = conn.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE name = 'output_search_meta'",
        [],
        |row| row.get(0),
    )?;
    if has_index {
        unindex_all(conn, None)?;
    }
    Ok(())
}

/// The text a piece is indexed under: each character folded ([`fold_case`]), the segments of a
/// logical line joined, every logical line ended by a line feed (no search text holds one, so
/// no trigram across two lines is ever looked for). A marker line ends a logical line.
fn index_text(lines: &[LogicalLine]) -> String {
    let mut text = String::new();
    for line in lines {
        if line.is_marker() {
            text.push('\n');
            continue;
        }
        text.extend(line.text.text().chars().map(fold_case));
        if !line.continues {
            text.push('\n');
        }
    }
    text
}

/// A multiplicative hash of packed trigrams, cheaper than the default for counting them.
#[derive(Default)]
struct TrigramHasher(u64);

impl Hasher for TrigramHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

/// The index bytes a piece of `text` is counted at (module documentation, "Disk"): never less
/// than what its entries take in the index's pages.
fn index_estimate(text: &str) -> u64 {
    let mut seen: HashSet<u64, BuildHasherDefault<TrigramHasher>> = HashSet::default();
    let mut window = [0u64; 3];
    let mut widths = [0u64; 3];
    let mut bytes = INDEX_BYTES_PER_ROW;
    for (n, c) in text.chars().enumerate() {
        window = [window[1], window[2], u64::from(u32::from(c))];
        widths = [widths[1], widths[2], c.len_utf8() as u64];
        if n >= 2 && seen.insert((window[0] << 42) | (window[1] << 21) | window[2]) {
            bytes += INDEX_BYTES_PER_TRIGRAM + widths.iter().sum::<u64>();
        }
    }
    bytes
}

/// A row waiting to be indexed.
#[derive(Debug, Clone, Copy)]
struct Waiting {
    id: i64,
    id_end: i64,
    stream: i64,
    seq: u64,
    first_line: u64,
    end_line: u64,
    continues: bool,
}

/// The newest row waiting to be indexed: newest output is searched most.
fn newest_waiting(conn: &Connection) -> Result<Option<Waiting>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT id, id_end, stream, seq, first_line, end_line, continues FROM output_search \
             WHERE indexed = 0 ORDER BY id DESC LIMIT 1",
        )?
        .query_row([], |row| {
            Ok(Waiting {
                id: row.get(0)?,
                id_end: row.get(1)?,
                stream: row.get(2)?,
                seq: row.get(3)?,
                first_line: row.get(4)?,
                end_line: row.get(5)?,
                continues: row.get(6)?,
            })
        })
        .optional()?)
}

/// One step of indexing (module documentation): pieces of the newest waiting rows, until
/// `limits` are spent, in one transaction, with the index kept within its share of the `total`
/// budget. Returns whether rows still wait, or `None` when none waited and the step did
/// nothing. The caller sets the connection's durability for it.
pub(crate) fn index_step(
    conn: &mut Connection,
    output: &Path,
    cache: &mut ChunkCache,
    limits: IndexLimits,
    total: u64,
    failpoints: Failpoints,
) -> Result<Option<bool>, StoreError> {
    let share = index_share(total);
    // Nothing to do costs two indexed reads and no transaction.
    if newest_waiting(conn)?.is_none() && !readmits(conn, share)? {
        return Ok(None);
    }
    let started = Instant::now();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut indexed = 0usize;
    let mut pieces = 0usize;
    let more = loop {
        if pieces > 0 && (indexed >= limits.text_bytes || started.elapsed() >= limits.time) {
            break newest_waiting(&tx)?.is_some() || readmits(&tx, share)?;
        }
        let row = match newest_waiting(&tx)? {
            Some(row) => row,
            None if readmit(&tx, share)? => continue,
            None => break false,
        };
        pieces += 1;
        if !make_room(&tx, share, &row)? {
            continue;
        }
        indexed += index_piece(&tx, output, cache, &row)?;
        failpoints.check(Failpoint::IndexStep)?;
    };
    tx.commit()?;
    Ok(Some(more))
}

/// One step of merging the full-text index's segments (module documentation): at most
/// [`MERGE_PAGES`] pages written, in one transaction, where a level holds enough segments to
/// merge (FTS5's `usermerge`, 4) or an earlier step left a merge unfinished. Returns whether it
/// merged anything: once it did not, no merge is due until more is indexed. The caller sets
/// the connection's durability for it.
pub(crate) fn merge_step(
    conn: &mut Connection,
    failpoints: Failpoints,
) -> Result<bool, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let before = tx.total_changes();
    tx.prepare_cached("INSERT INTO output_text (output_text, rank) VALUES ('merge', ?1)")?
        .execute([MERGE_PAGES])?;
    // FTS5: the command itself counts one change; a merge writes pages, which count more.
    let merged = tx.total_changes() - before >= 2;
    failpoints.check(Failpoint::IndexStep)?;
    tx.commit()?;
    Ok(merged)
}

/// The index's size as counted ([`index_estimate`]).
fn index_bytes(conn: &Connection) -> Result<u64, StoreError> {
    Ok(conn
        .prepare_cached("SELECT index_bytes FROM output_search_meta WHERE one = 1")?
        .query_row([], |row| row.get(0))?)
}

/// Whether a row left out of the index may be indexed again: the index is below seven eighths
/// of its `share`, and a row waits so (`indexed = 3`).
fn readmits(conn: &Connection, share: u64) -> Result<bool, StoreError> {
    if index_bytes(conn)? > share - share / 8 {
        return Ok(false);
    }
    Ok(conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM output_search WHERE indexed = 3)")?
        .query_row([], |row| row.get(0))?)
}

/// Sets the newest row left out of the index waiting again, when [`readmits`] says it may be.
/// Returns whether it did.
fn readmit(tx: &Connection, share: u64) -> Result<bool, StoreError> {
    if !readmits(tx, share)? {
        return Ok(false);
    }
    tx.prepare_cached(
        "UPDATE output_search SET indexed = 0 WHERE id = \
         (SELECT max(id) FROM output_search WHERE indexed = 3)",
    )?
    .execute([])?;
    Ok(true)
}

/// Keeps the index within its `share` of the total budget (spec §10.3): while it holds more,
/// its oldest rows leave it (`indexed = 3`; at most [`MAX_EVICTIONS`]). Returns whether
/// `waiting` may be indexed: not when the index is still over and every indexed row is newer,
/// then it is left out itself.
fn make_room(tx: &Connection, share: u64, waiting: &Waiting) -> Result<bool, StoreError> {
    for _ in 0..=MAX_EVICTIONS {
        if index_bytes(tx)? <= share {
            return Ok(true);
        }
        let oldest: Option<i64> = tx
            .prepare_cached(
                "SELECT id FROM output_search WHERE indexed = 1 AND id < ?1 ORDER BY id LIMIT 1",
            )?
            .query_row([waiting.id], |row| row.get(0))
            .optional()?;
        let Some(oldest) = oldest else { break };
        tx.prepare_cached("UPDATE output_search SET indexed = 3 WHERE id = ?1")?
            .execute([oldest])?;
    }
    tx.prepare_cached("UPDATE output_search SET indexed = 3 WHERE id = ?1")?
        .execute([waiting.id])?;
    Ok(false)
}

/// Indexes the first piece of waiting row `row`: its lines from the first on while their text
/// is within [`INDEX_PIECE_BYTES`] (at least one line). The rest of the row waits as a row of its
/// own under the next of the row's IDs. A chunk that cannot be read leaves the row unindexed
/// until the store opens again (`indexed = 2`): a search tries to read it, and skips it with a
/// warning when it cannot. Returns the bytes of text indexed.
fn index_piece(
    tx: &Connection,
    output: &Path,
    cache: &mut ChunkCache,
    row: &Waiting,
) -> Result<usize, StoreError> {
    let (source, kept_from) = stream_source(tx, row.stream)?;
    let first = row.first_line.max(kept_from);
    if first >= row.end_line {
        tx.prepare_cached("DELETE FROM output_search WHERE id = ?1")?.execute([row.id])?;
        return Ok(0);
    }
    // With no ID left for a rest, the piece takes the whole row (never with the IDs a row
    // reserves: every piece but the last holds more than PIECE_FLOOR_BYTES).
    let splits = row.id + 1 < row.id_end;
    let mut lines: Vec<LogicalLine> = Vec::new();
    let mut text_bytes = 0usize;
    let mut next = first;
    'read: while next < row.end_line {
        let batch = next..(next + LINE_BATCH).min(row.end_line);
        let read = match output::read_lines(tx, output, cache, source, batch) {
            Ok(read) if read.first == next && !read.lines.is_empty() => read,
            Ok(_) => return Err(StoreError::corrupt("line index", "a row's lines are not kept")),
            Err(error @ (StoreError::ChunkMissing { .. } | StoreError::ChunkCorrupt { .. })) => {
                tracing::warn!(%error, "output that cannot be read is not indexed until the store opens again; searches skip it while it cannot be read");
                tx.prepare_cached("UPDATE output_search SET indexed = 2 WHERE id = ?1")?
                    .execute([row.id])?;
                return Ok(0);
            }
            Err(error) => return Err(error),
        };
        for line in read.lines {
            let len = line.text.text().len();
            if splits && !lines.is_empty() && text_bytes + len > INDEX_PIECE_BYTES {
                break 'read;
            }
            text_bytes += len;
            lines.push(line);
            next += 1;
        }
    }
    let text = index_text(&lines);
    let continues = lines.last().is_some_and(|line| line.continues && !line.is_marker());
    let mut id_end = row.id_end;
    if next < row.end_line {
        id_end = row.id + 1;
        tx.prepare_cached(
            "INSERT INTO output_search \
             (id, id_end, stream, seq, first_line, end_line, continues, indexed) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
        )?
        .execute(params![
            id_end,
            row.id_end,
            row.stream,
            row.seq,
            next,
            row.end_line,
            row.continues
        ])?;
    }
    tx.prepare_cached("INSERT INTO output_text (rowid, text) VALUES (?1, ?2)")?
        .execute(params![row.id, text])?;
    tx.prepare_cached(
        "UPDATE output_search SET first_line = ?2, end_line = ?3, id_end = ?4, continues = ?5, \
         indexed = 1, index_bytes = ?6 WHERE id = ?1",
    )?
    .execute(params![row.id, first, next, id_end, continues, index_estimate(&text)])?;
    Ok(text_bytes)
}

/// The source of stream `stream` and its first kept line.
fn stream_source(conn: &Connection, stream: i64) -> Result<(OutputSource, u64), StoreError> {
    let (run, cell, first): (Option<[u8; 16]>, Option<[u8; 16]>, u64) = conn
        .prepare_cached("SELECT run, cell, first_line FROM output_streams WHERE id = ?1")?
        .query_row([stream], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let corrupt = |err| StoreError::corrupt("output stream", err);
    let source = match (run, cell) {
        (Some(run), _) => OutputSource::Run(RunId::from_bytes(&run).map_err(corrupt)?),
        (None, Some(cell)) => OutputSource::Cell(CellId::from_bytes(&cell).map_err(corrupt)?),
        (None, None) => return Err(StoreError::corrupt("output stream", "no source")),
    };
    Ok((source, first))
}

/// What the search index takes in the database, page by page (`dbstat`): its full-text tables,
/// and its rows with their indexes. It reads every page of them: for reports and tests.
pub(crate) fn index_disk_bytes(conn: &Connection) -> Result<u64, StoreError> {
    Ok(conn.query_row(
        "SELECT coalesce(sum(pgsize), 0) FROM dbstat WHERE name LIKE 'output\\_text%' ESCAPE '\\' \
         OR name LIKE 'output\\_search%' ESCAPE '\\'",
        [],
        |row| row.get(0),
    )?)
}

/// What the index is counted at against the budget (module documentation, "Disk").
pub(crate) fn index_estimate_bytes(conn: &Connection) -> Result<u64, StoreError> {
    Ok(conn.query_row("SELECT index_bytes FROM output_search_meta WHERE one = 1", [], |row| {
        row.get(0)
    })?)
}

// ---------------------------------------------------------------------------------------------
// Searching
// ---------------------------------------------------------------------------------------------

/// The full-text query for `query`: its folded trigrams, at most [`MAX_TRIGRAMS`] of them spread
/// over the text, each a quoted string (a trigram is one token, and `detail = none` answers only
/// single-token phrases). `None` for a text shorter than three characters, which has none.
fn fts_query(query: &SearchQuery) -> Option<String> {
    let folded: Vec<char> = query.text.chars().map(fold_case).collect();
    let count = folded.len().checked_sub(2).filter(|count| *count > 0)?;
    let starts: Vec<usize> = if count <= MAX_TRIGRAMS {
        (0..count).collect()
    } else {
        (0..MAX_TRIGRAMS).map(|i| i * (count - 1) / (MAX_TRIGRAMS - 1)).collect()
    };
    let mut seen = HashSet::new();
    let terms: Vec<String> = starts
        .into_iter()
        .map(|start| folded[start..start + 3].iter().collect::<String>())
        .filter(|trigram| seen.insert(trigram.clone()))
        .map(|trigram| format!("\"{}\"", trigram.replace('"', "\"\"")))
        .collect();
    Some(terms.join(" AND "))
}

/// A stream as a search reads it.
struct Stream {
    id: i64,
    first_line: u64,
    lines: u64,
}

fn stream_of(conn: &Connection, source: OutputSource) -> Result<Option<Stream>, StoreError> {
    let (column, key) = match source {
        OutputSource::Run(run) => ("run", run.to_bytes()),
        OutputSource::Cell(cell) => ("cell", cell.to_bytes()),
    };
    let sql = format!("SELECT id, first_line, lines FROM output_streams WHERE {column} = ?1");
    Ok(conn
        .prepare_cached(&sql)?
        .query_row([key], |row| {
            Ok(Stream { id: row.get(0)?, first_line: row.get(1)?, lines: row.get(2)? })
        })
        .optional()?)
}

/// The matches of a page as they are found, and what the page may still cost.
struct Page {
    matches: Vec<SearchMatch>,
    limit: usize,
    after: Option<SearchPosition>,
    work: SearchWork,
    started: Instant,
    read: u64,
    /// Where the last stream finished so far ends: a page that stops between streams goes on
    /// from there.
    finished: Option<SearchPosition>,
}

impl Page {
    /// Adds the matches after the page's start; `true` once the page is full.
    fn take(&mut self, found: Vec<SearchMatch>) -> bool {
        let after = self.after;
        self.matches.extend(found.into_iter().filter(|m| comes_after(&m.at, after.as_ref())));
        if self.matches.len() >= self.limit {
            self.matches.truncate(self.limit);
            return true;
        }
        false
    }

    /// Whether the page has cost what it may.
    fn spent(&self) -> bool {
        self.read >= self.work.bytes || self.started.elapsed() >= self.work.time
    }

    /// `position` as the page's `next`, if it moves on past the page's start.
    fn moves_on(&self, position: Option<SearchPosition>) -> Option<SearchPosition> {
        position.filter(|next| self.after.is_none_or(|after| *next > after))
    }

    /// The page's `next` when it is full: its last match.
    fn last(&self) -> Option<SearchPosition> {
        self.matches.last().map(|m| m.at)
    }

    /// The page ends here, going on from `next`.
    fn end(self, next: Option<SearchPosition>) -> SearchPage {
        SearchPage { matches: self.matches, next, unsearchable: false }
    }
}

/// How the search of one stream ended.
enum Flow {
    /// Every row of the stream that may hold a match was read: where the search ended
    /// ([`OutputSearch::next_position`]), if anything was read.
    Done(Option<SearchPosition>),
    /// The page ends here, to go on from this position.
    Stop(Option<SearchPosition>),
}

/// One page of a search (client.md "Search"; module documentation): the matches of `query` in
/// the streams of `sources` (each with the cell its matches are in) after `after`, at most
/// [`page_limit`]`(limit)`, in the order of [`SearchPosition`]. Sources without a stream are
/// passed over. The page ends early, with `next`, once it has cost `work`: checked before every
/// chunk file read and before every source.
pub(crate) fn search(
    conn: &Connection,
    output: &Path,
    query: &SearchQuery,
    sources: &[(CellId, OutputSource)],
    after: Option<SearchPosition>,
    limit: u32,
    work: SearchWork,
) -> Result<SearchPage, StoreError> {
    query.validate().map_err(|error| StoreError::invalid("search", error))?;
    let mut ordered = sources.to_vec();
    ordered.sort_by_key(|(_, source)| SearchPosition { source: *source, line: 0, offset: 0 });
    ordered.dedup_by_key(|(_, source)| *source);
    let fts = fts_query(query);
    let mut page = Page {
        matches: Vec::new(),
        limit: page_limit(limit),
        after,
        work,
        started: Instant::now(),
        read: 0,
        finished: None,
    };
    for (cell, source) in ordered {
        // The cost is checked before every source, also before those with nothing to read: a
        // scope of thousands of runs ends its page in time all the same, once a stream of it is
        // finished (a page always moves on).
        if page.spent()
            && let Some(next) = page.moves_on(page.finished)
        {
            return Ok(page.end(Some(next)));
        }
        let last = SearchPosition { source, line: u64::MAX, offset: u32::MAX };
        if after.is_some_and(|after| last <= after) {
            continue;
        }
        let Some(stream) = stream_of(conn, source)? else { continue };
        let resume = after.filter(|after| after.source == source);
        let reading = Reading { conn, output, query, fts: fts.as_deref(), cell, source };
        match reading.stream(&stream, resume, &mut page)? {
            Flow::Stop(next) => {
                let next = page.moves_on(next);
                return Ok(page.end(next));
            }
            // Every match of the stream is answered. A page that stops after it goes on from
            // where its search ended, or, when no row of it could hold a match, from past the
            // end of its last line, which ended (a row whose last line goes on is always read):
            // a line it gains meanwhile is searched from its first character. A stream without
            // lines has no such position; one before it is used.
            Flow::Done(ended) => {
                let past = stream.lines.checked_sub(1).map(|line| SearchPosition {
                    source,
                    line,
                    offset: u32::MAX,
                });
                page.finished = ended.or(past).or(page.finished);
            }
        }
    }
    Ok(page.end(None))
}

/// The search of one stream.
struct Reading<'a> {
    conn: &'a Connection,
    output: &'a Path,
    query: &'a SearchQuery,
    fts: Option<&'a str>,
    cell: CellId,
    source: OutputSource,
}

impl Reading<'_> {
    /// Reads the rows of `stream` that may hold a match after `resume` (module documentation).
    fn stream(
        &self,
        stream: &Stream,
        mut resume: Option<SearchPosition>,
        page: &mut Page,
    ) -> Result<Flow, StoreError> {
        let start = resume.map_or(0, |at| at.line).max(stream.first_line);
        if start >= stream.lines {
            return Ok(Flow::Done(None));
        }
        let mut candidates = Candidates::new(self.conn, self.fts, stream.id, start)?;
        let mut lines = Lines::new(self.conn, self.output, self.source, stream.id);
        let mut search: Option<OutputSearch<'_>> = None;
        // Lines below it are searched, or are in rows that hold no match.
        let mut searched_to = start;
        // Where the searches of this stream ended so far.
        let mut ended: Option<SearchPosition> = None;
        while let Some(row) = candidates.next()? {
            let begin = row.start.max(searched_to);
            if row.end <= begin {
                continue;
            }
            if begin > searched_to || search.is_none() {
                // A row after a gap starts a logical line: the line before the gap ended.
                if let Some(earlier) = search.as_mut() {
                    let found = earlier.finish();
                    ended = earlier.next_position().or(ended);
                    if page.take(found) {
                        return Ok(Flow::Stop(page.last()));
                    }
                }
                search = Some(match resume.take() {
                    Some(at) if begin == at.line => OutputSearch::resume(self.query, self.cell, at),
                    _ => OutputSearch::new(self.query, self.cell, self.source),
                });
            }
            let Some(current) = search.as_mut() else { continue };
            let mut index = begin;
            let mut continues = false;
            // The row's lines, then on to the end of a logical line that runs past it.
            while index < stream.lines && (index < row.end || continues) {
                // The cost is in reading chunk files: it is checked before each one. The lines
                // of a chunk read are searched (a page always gets something for its read).
                if page.spent()
                    && !lines.holds(index)
                    && let Some(next) = page.moves_on(current.next_position().or(ended))
                {
                    return Ok(Flow::Stop(Some(next)));
                }
                let line = match lines.line(index)? {
                    Line::Read(line) => line,
                    Line::Unreadable { end } => {
                        // The chunk's lines cannot be searched: the logical line in progress
                        // ends there, and the search goes on after the chunk.
                        tracing::warn!(stream = ?self.source, "output that cannot be read is not searched");
                        let found = current.finish();
                        ended = current.next_position().or(ended);
                        if page.take(found) {
                            return Ok(Flow::Stop(page.last()));
                        }
                        index = end.max(index + 1);
                        break;
                    }
                };
                page.read = page.read.saturating_add(lines.take_read());
                continues = line.continues && !line.is_marker();
                let found = current.push(index, &line);
                index += 1;
                if page.take(found) {
                    return Ok(Flow::Stop(page.last()));
                }
            }
            searched_to = index;
        }
        if let Some(current) = search.as_mut() {
            let found = current.finish();
            ended = current.next_position().or(ended);
            if page.take(found) {
                return Ok(Flow::Stop(page.last()));
            }
        }
        Ok(Flow::Done(ended))
    }
}

/// A row a search reads: lines `[start, end)`.
#[derive(Debug, Clone, Copy)]
struct Row {
    start: u64,
    end: u64,
}

/// The rows of one stream a search reads, in order: those the index names, and those it reads
/// whatever the index says (module documentation).
struct Candidates<'c> {
    conn: &'c Connection,
    fts: Option<&'c str>,
    limit: i64,
    hits: Cursor,
    always: Cursor,
}

/// One ordered list of row IDs, fetched a batch at a time.
#[derive(Default)]
struct Cursor {
    held: VecDeque<i64>,
    /// The last ID fetched.
    after: i64,
    done: bool,
}

impl<'c> Candidates<'c> {
    /// The candidate rows of stream `stream` from the row holding line `start` on.
    fn new(
        conn: &'c Connection,
        fts: Option<&'c str>,
        stream: i64,
        start: u64,
    ) -> Result<Self, StoreError> {
        let base = row_base(stream)?;
        let first: Option<i64> = conn
            .prepare_cached(
                "SELECT id FROM output_search WHERE stream = ?1 AND end_line > ?2 \
                 ORDER BY end_line LIMIT 1",
            )?
            .query_row(params![stream, start], |row| row.get(0))
            .optional()?;
        let (after, done) = match first {
            Some(first) => (first - 1, false),
            None => (base, true),
        };
        let cursor = || Cursor { held: VecDeque::new(), after, done };
        Ok(Candidates {
            conn,
            fts,
            limit: row_limit(base),
            hits: Cursor { done: done || fts.is_none(), ..cursor() },
            always: cursor(),
        })
    }

    fn next(&mut self) -> Result<Option<Row>, StoreError> {
        if self.hits.held.is_empty() && !self.hits.done {
            let fts = self.fts.unwrap_or_default();
            let ids: Vec<i64> = self
                .conn
                .prepare_cached(
                    "SELECT rowid FROM output_text WHERE output_text MATCH ?1 \
                     AND rowid > ?2 AND rowid <= ?3 ORDER BY rowid LIMIT ?4",
                )?
                .query_map(params![fts, self.hits.after, self.limit, CANDIDATE_BATCH], |row| {
                    row.get(0)
                })?
                .collect::<Result<_, _>>()?;
            fill(&mut self.hits, ids);
        }
        if self.always.held.is_empty() && !self.always.done {
            // Without a trigram every row is read.
            let sql = if self.fts.is_some() {
                "SELECT id FROM output_search WHERE id > ?1 AND id <= ?2 \
                 AND (continues = 1 OR indexed <> 1) ORDER BY id LIMIT ?3"
            } else {
                "SELECT id FROM output_search WHERE id > ?1 AND id <= ?2 ORDER BY id LIMIT ?3"
            };
            let ids: Vec<i64> = self
                .conn
                .prepare_cached(sql)?
                .query_map(params![self.always.after, self.limit, CANDIDATE_BATCH], |row| {
                    row.get(0)
                })?
                .collect::<Result<_, _>>()?;
            fill(&mut self.always, ids);
        }
        let id = match (self.hits.held.front(), self.always.held.front()) {
            (None, None) => return Ok(None),
            (Some(&hit), None) => hit,
            (None, Some(&always)) => always,
            (Some(&hit), Some(&always)) => hit.min(always),
        };
        if self.hits.held.front() == Some(&id) {
            self.hits.held.pop_front();
        }
        if self.always.held.front() == Some(&id) {
            self.always.held.pop_front();
        }
        let row = self
            .conn
            .prepare_cached("SELECT first_line, end_line FROM output_search WHERE id = ?1")?
            .query_row([id], |row| Ok(Row { start: row.get(0)?, end: row.get(1)? }))?;
        Ok(Some(row))
    }
}

/// Holds a batch of IDs fetched after the cursor's last one.
fn fill(cursor: &mut Cursor, ids: Vec<i64>) {
    if (ids.len() as i64) < CANDIDATE_BATCH {
        cursor.done = true;
    }
    if let Some(last) = ids.last() {
        cursor.after = *last;
    }
    cursor.held.extend(ids);
}

/// A line as a search reads it.
enum Line {
    /// The line.
    Read(LogicalLine),
    /// Its chunk cannot be read; it holds the lines before `end`.
    Unreadable {
        /// The line after the chunk.
        end: u64,
    },
}

/// The lines of one stream as a search reads them: straight from the chunk files (their
/// recorded prefix), one chunk held at a time, outside the read cache (a search of a long run
/// would otherwise push out what clients fetched; spec §10.3).
struct Lines<'c> {
    conn: &'c Connection,
    output: &'c Path,
    source: OutputSource,
    stream: i64,
    /// The chunk read last, with its row.
    chunk: Option<(ChunkRow, Chunk)>,
    /// Bytes of chunk files read and not yet counted.
    read: u64,
}

impl<'c> Lines<'c> {
    fn new(conn: &'c Connection, output: &'c Path, source: OutputSource, stream: i64) -> Self {
        Lines { conn, output, source, stream, chunk: None, read: 0 }
    }

    /// Whether line `index` is in the chunk held, so that reading it reads no file.
    fn holds(&self, index: u64) -> bool {
        self.chunk
            .as_ref()
            .is_some_and(|(row, _)| (row.first_line..row.first_line + row.lines).contains(&index))
    }

    /// Line `index`, which the stream holds.
    fn line(&mut self, index: u64) -> Result<Line, StoreError> {
        if !self.holds(index) {
            let gap =
                || StoreError::corrupt("line index", "the chunks do not cover the kept lines");
            let row = self
                .conn
                .prepare_cached(
                    "SELECT seq, first_line, lines, file_len FROM output_chunks WHERE stream = ?1 \
                     AND first_line <= ?2 ORDER BY first_line DESC LIMIT 1",
                )?
                .query_row(params![self.stream, index], chunk_row_from)
                .optional()?
                .ok_or_else(gap)?;
            if index >= row.first_line + row.lines {
                return Err(gap());
            }
            match read_chunk(self.output, self.source, row, None) {
                Ok(chunk) => {
                    self.read = self.read.saturating_add(chunk.bytes_len() as u64);
                    self.chunk = Some((row, chunk));
                }
                Err(StoreError::ChunkMissing { .. } | StoreError::ChunkCorrupt { .. }) => {
                    return Ok(Line::Unreadable { end: row.first_line + row.lines });
                }
                Err(error) => return Err(error),
            }
        }
        let Some((row, chunk)) = &self.chunk else {
            return Err(StoreError::corrupt("line index", "no chunk holds the line"));
        };
        match chunk.line(usize::try_from(index - row.first_line).unwrap_or(usize::MAX)) {
            Ok(line) => Ok(Line::Read(line)),
            Err(_) => Ok(Line::Unreadable { end: row.first_line + row.lines }),
        }
    }

    /// The bytes of chunk files read since the last call.
    fn take_read(&mut self) -> u64 {
        std::mem::take(&mut self.read)
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
