//! The search index of output, and searching output with it (spec §3.8 "Search: within a
//! cell, within a surface ... including output not currently loaded", §10.5, F-019; client.md
//! "Search"; `console_domain::search` defines what matches).
//!
//! # The index (`schema_v6.sql`)
//!
//! Every publish records its batch of lines as a row of `output_search` in the same
//! transaction ([`record`]): the row names the lines and the chunk they are in, and goes with
//! that chunk. Output removed by retention or a clear, and the output of a deleted run, cell, or
//! surface, so leaves the index in the same transaction as its lines (spec §10.5); a removal
//! that keeps some lines of a row ([`removed`]) takes the row's text out of the index at once and
//! indexes the lines kept again later.
//!
//! The text of a row is put into the full-text index later, in bounded steps
//! ([`index_step`]) that the daemon's store thread takes while no other work waits, so that
//! indexing never slows a flood of output down (spec §1.5 M-08). One step indexes the rows of
//! one chunk as one row, and goes on to further chunks while less than its budget of text is
//! indexed. Rows written before schema version 6, and every row after the daemon's Unicode
//! version changed ([`check_unicode`]), wait in the same way.
//!
//! # Searching ([`search`])
//!
//! A search reads the output streams of its scope in the order of
//! [`SearchPosition`](console_domain::search::SearchPosition). In each stream it reads the rows
//! the index names (every trigram of the folded text is in the row's text), every row not
//! indexed yet, and every row whose last line continues into the next row; a query shorter than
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
//! A page ends when it holds its limit of matches, or once it has read
//! [`SearchWork::bytes`] of chunk files or spent [`SearchWork::time`], at a position where the
//! next page resumes ([`OutputSearch::next_position`], or the end of a stream).
//!
//! # Disk
//!
//! The index is not counted against the output budgets (spec §10.3 counts chunk-file bytes). It
//! keeps, per row and trigram, only that the row holds it (`detail = none`), and a row is a
//! chunk's lines once indexed: for plain text output it takes a fraction of the output's own
//! size, and it shrinks with the output it indexes, since its rows go with their chunks.

use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use console_domain::ids::{CellId, RunId};
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::search::{
    OutputSearch, SearchMatch, SearchPage, SearchPosition, SearchQuery, comes_after, fold_case,
    page_limit,
};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};

use crate::StoreError;
use crate::output::{chunk::Chunk, read_chunk};

/// The low bits of a row ID: the row's number within its stream.
const ROW_NUMBER_BITS: u32 = 32;

/// Trigrams of a query looked up in the index at most *(tunable)*: spread over the text, they
/// narrow the rows to read about as well as all of them would.
const MAX_TRIGRAMS: usize = 12;

/// Candidate rows fetched from the database at a time.
const CANDIDATE_BATCH: i64 = 256;

/// Bytes of text one indexing step indexes before it stops, beyond its first chunk
/// *(tunable)*: a few milliseconds of the store thread.
pub const INDEX_STEP_BYTES: usize = 512 * 1024;

/// What one page of a search may cost at most (client.md "Search": the daemon may end a page
/// early to bound the work of one request).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchWork {
    /// Bytes of chunk files read.
    pub bytes: u64,
    /// Time spent.
    pub time: Duration,
}

/// The Unicode version the store folds text at: the one of [`fold_case`] in this build.
fn unicode_version() -> String {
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

// ---------------------------------------------------------------------------------------------
// Writing the index
// ---------------------------------------------------------------------------------------------

/// Records a published batch (module documentation): `lines` of stream `stream`, written into
/// chunk `seq`; `continues` when its last line continues a logical line. Its text is indexed
/// later ([`index_step`]).
pub(crate) fn record(
    tx: &Connection,
    stream: i64,
    seq: u64,
    lines: Range<u64>,
    continues: bool,
) -> Result<(), StoreError> {
    if lines.is_empty() {
        return Ok(());
    }
    let base = row_base(stream)?;
    let last: Option<i64> = tx
        .prepare_cached(
            "SELECT id FROM output_search WHERE id BETWEEN ?1 AND ?2 ORDER BY id DESC LIMIT 1",
        )?
        .query_row(params![base, row_limit(base)], |row| row.get(0))
        .optional()?;
    let id = match last {
        None => base,
        Some(last) if last < row_limit(base) => last + 1,
        Some(_) => {
            return Err(StoreError::invalid("output search", "a stream has too many batches"));
        }
    };
    tx.prepare_cached(
        "INSERT INTO output_search (id, stream, seq, first_line, end_line, continues, indexed) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
    )?
    .execute(params![id, stream, seq, lines.start, lines.end, continues])?;
    Ok(())
}

/// The lines of stream `stream` below `first_line` were removed (spec §3.10 "Clear output",
/// §10.3 retention): the rows below it go with their text; a row that keeps some of its lines
/// loses its text now and is indexed again from the lines it keeps.
pub(crate) fn removed(tx: &Connection, stream: i64, first_line: u64) -> Result<(), StoreError> {
    tx.prepare_cached("DELETE FROM output_search WHERE stream = ?1 AND end_line <= ?2")?
        .execute(params![stream, first_line])?;
    let cut: Option<(i64, i64)> = tx
        .prepare_cached(
            "SELECT id, indexed FROM output_search WHERE stream = ?1 AND end_line > ?2 \
             AND first_line < ?2 ORDER BY end_line LIMIT 1",
        )?
        .query_row(params![stream, first_line], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((id, indexed)) = cut {
        if indexed == 1 {
            tx.prepare_cached("DELETE FROM output_text WHERE rowid = ?1")?.execute([id])?;
        }
        tx.prepare_cached("UPDATE output_search SET first_line = ?2, indexed = 0 WHERE id = ?1")?
            .execute(params![id, first_line])?;
    }
    Ok(())
}

/// At open: an index whose text was folded at another Unicode version than this build's is
/// emptied, and every row waits to be indexed again (client.md "Search": "an index built at
/// another Unicode version is rebuilt"). Writes nothing when the versions agree.
pub(crate) fn check_unicode(conn: &mut Connection) -> Result<(), StoreError> {
    let stored: String =
        conn.query_row("SELECT unicode FROM output_search_meta WHERE one = 1", [], |row| {
            row.get(0)
        })?;
    let current = unicode_version();
    if stored == current {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("INSERT INTO output_text (output_text) VALUES ('delete-all')", [])?;
    tx.execute("UPDATE output_search SET indexed = 0 WHERE indexed <> 0", [])?;
    tx.execute("UPDATE output_search_meta SET unicode = ?1 WHERE one = 1", [&current])?;
    tx.commit()?;
    if !stored.is_empty() {
        tracing::info!(from = %stored, to = %current, "the search index is rebuilt for another Unicode version");
    }
    Ok(())
}

/// The text a row is indexed under: each character folded ([`fold_case`]), the segments of a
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

/// One step of indexing (module documentation): indexes the rows that wait, a chunk at a
/// time, oldest first, until `budget` bytes of text are indexed (at least one chunk's rows), in
/// one transaction. Returns whether rows still wait.
pub(crate) fn index_step(
    conn: &mut Connection,
    output: &Path,
    budget: usize,
) -> Result<bool, StoreError> {
    // The chunk of the oldest row that waits.
    let oldest = |conn: &Connection| -> Result<Option<(i64, u64)>, StoreError> {
        Ok(conn
            .prepare_cached(
                "SELECT stream, seq FROM output_search WHERE indexed = 0 ORDER BY id LIMIT 1",
            )?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?)
    };
    // Nothing to do costs one indexed read and no transaction.
    if oldest(conn)?.is_none() {
        return Ok(false);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut indexed = 0usize;
    let more = loop {
        let Some((stream, seq)) = oldest(&tx)? else { break false };
        if indexed >= budget {
            break true;
        }
        indexed += index_chunk(&tx, output, stream, seq)?.max(1);
    };
    tx.commit()?;
    Ok(more)
}

/// Indexes the rows of chunk `seq` of stream `stream` as one row: the first of them, covering
/// all their lines. Returns the bytes of text indexed. A chunk that cannot be read leaves its
/// rows unindexed for good (`indexed = 2`), so a search reads them and reports the failure.
fn index_chunk(tx: &Connection, output: &Path, stream: i64, seq: u64) -> Result<usize, StoreError> {
    let rows: Vec<(i64, u64, u64, i64)> = tx
        .prepare_cached(
            "SELECT id, first_line, end_line, indexed FROM output_search \
             WHERE stream = ?1 AND seq = ?2 ORDER BY id",
        )?
        .query_map(params![stream, seq], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    let (Some(&(keep, first, _, was_indexed)), Some(&(_, _, end, _))) = (rows.first(), rows.last())
    else {
        return Ok(0);
    };
    let (source, kept_from) = stream_source(tx, stream)?;
    let (chunk_first, chunk_lines): (u64, u64) = tx
        .prepare_cached(
            "SELECT first_line, lines FROM output_chunks WHERE stream = ?1 AND seq = ?2",
        )?
        .query_row(params![stream, seq], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let first = first.max(kept_from).max(chunk_first);
    let end = end.min(chunk_first + chunk_lines);
    let lines = read_chunk(output, source, seq, chunk_first, chunk_lines).and_then(|chunk| {
        (first..end)
            .map(|index| {
                chunk
                    .line(usize::try_from(index - chunk_first).unwrap_or(usize::MAX))
                    .map_err(|reason| StoreError::ChunkCorrupt { stream: source, seq, reason })
            })
            .collect::<Result<Vec<LogicalLine>, StoreError>>()
    });
    let lines = match lines {
        Ok(lines) => lines,
        Err(error @ (StoreError::ChunkMissing { .. } | StoreError::ChunkCorrupt { .. })) => {
            tracing::warn!(%error, "output that cannot be read is not indexed; a search reads it");
            tx.prepare_cached(
                "UPDATE output_search SET indexed = 2 WHERE stream = ?1 AND seq = ?2 AND indexed = 0",
            )?
            .execute(params![stream, seq])?;
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    let text = index_text(&lines);
    let continues = lines.last().is_some_and(|line| line.continues && !line.is_marker());
    tx.prepare_cached("DELETE FROM output_search WHERE stream = ?1 AND seq = ?2 AND id <> ?3")?
        .execute(params![stream, seq, keep])?;
    if was_indexed == 1 {
        tx.prepare_cached("DELETE FROM output_text WHERE rowid = ?1")?.execute([keep])?;
    }
    if first >= end {
        tx.prepare_cached("DELETE FROM output_search WHERE id = ?1")?.execute([keep])?;
        return Ok(0);
    }
    tx.prepare_cached("INSERT INTO output_text (rowid, text) VALUES (?1, ?2)")?
        .execute(params![keep, text])?;
    tx.prepare_cached(
        "UPDATE output_search SET first_line = ?2, end_line = ?3, continues = ?4, indexed = 1 \
         WHERE id = ?1",
    )?
    .execute(params![keep, first, end, continues])?;
    Ok(text.len())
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
}

/// How the search of one stream ended.
enum Flow {
    /// Every row of the stream was read.
    Done,
    /// The page ends here, to go on from this position.
    Stop(Option<SearchPosition>),
}

/// One page of a search (client.md "Search"; module documentation): the matches of `query` in
/// the streams of `sources` (each with the cell its matches are in) after `after`, at most
/// [`page_limit`]`(limit)`, in the order of [`SearchPosition`]. Sources without a stream are
/// passed over. The page ends early, with `next`, once it has cost `work`.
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
    };
    for (cell, source) in ordered {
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
                return Ok(SearchPage { matches: page.matches, next, unsearchable: false });
            }
            Flow::Done => {
                // Every match of the stream is answered: a page that stops here goes on after
                // the stream's end (a line it gains later is a new line to a new search).
                let end = SearchPosition { source, line: stream.lines, offset: 0 };
                if page.spent()
                    && let Some(next) = page.moves_on(Some(end))
                {
                    return Ok(SearchPage {
                        matches: page.matches,
                        next: Some(next),
                        unsearchable: false,
                    });
                }
            }
        }
    }
    Ok(SearchPage { matches: page.matches, next: None, unsearchable: false })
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
            return Ok(Flow::Done);
        }
        let mut candidates = Candidates::new(self.conn, self.fts, stream.id, start)?;
        let mut lines = Lines::new(self.conn, self.output, self.source, stream.id);
        let mut search: Option<OutputSearch<'_>> = None;
        // Lines below it are searched, or are in rows that hold no match.
        let mut searched_to = start;
        while let Some(row) = candidates.next()? {
            let begin = row.start.max(searched_to);
            if row.end <= begin {
                continue;
            }
            if begin > searched_to || search.is_none() {
                // A row after a gap starts a logical line: the line before the gap ended.
                if let Some(earlier) = search.as_mut()
                    && page.take(earlier.finish())
                {
                    return Ok(Flow::Stop(page.last()));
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
                let line = lines.line(index)?;
                page.read = page.read.saturating_add(lines.take_read());
                continues = line.continues && !line.is_marker();
                let found = current.push(index, &line);
                index += 1;
                if page.take(found) {
                    return Ok(Flow::Stop(page.last()));
                }
                if page.spent()
                    && let Some(next) = page.moves_on(current.next_position())
                {
                    return Ok(Flow::Stop(Some(next)));
                }
            }
            searched_to = index;
        }
        if let Some(current) = search.as_mut()
            && page.take(current.finish())
        {
            return Ok(Flow::Stop(page.last()));
        }
        Ok(Flow::Done)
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

/// The lines of one stream as a search reads them: straight from the chunk files, one chunk
/// held at a time, outside the read cache (a search of a long run would otherwise push out
/// what clients fetched; spec §10.3).
struct Lines<'c> {
    conn: &'c Connection,
    output: &'c Path,
    source: OutputSource,
    stream: i64,
    /// The chunk read last: its number, its row's first line and line count, and the file.
    chunk: Option<(u64, u64, u64, Chunk)>,
    /// Bytes of chunk files read and not yet counted.
    read: u64,
}

impl<'c> Lines<'c> {
    fn new(conn: &'c Connection, output: &'c Path, source: OutputSource, stream: i64) -> Self {
        Lines { conn, output, source, stream, chunk: None, read: 0 }
    }

    /// Line `index`, which the stream holds.
    fn line(&mut self, index: u64) -> Result<LogicalLine, StoreError> {
        let held = self
            .chunk
            .as_ref()
            .is_some_and(|(_, first, lines, _)| (*first..first + lines).contains(&index));
        if !held {
            let gap =
                || StoreError::corrupt("line index", "the chunks do not cover the kept lines");
            let (seq, first, lines): (u64, u64, u64) = self
                .conn
                .prepare_cached(
                    "SELECT seq, first_line, lines FROM output_chunks WHERE stream = ?1 \
                     AND first_line <= ?2 ORDER BY first_line DESC LIMIT 1",
                )?
                .query_row(params![self.stream, index], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?
                .ok_or_else(gap)?;
            if index >= first + lines {
                return Err(gap());
            }
            let chunk = read_chunk(self.output, self.source, seq, first, lines)?;
            self.read = self.read.saturating_add(chunk.file_len() as u64);
            self.chunk = Some((seq, first, lines, chunk));
        }
        let Some((seq, first, _, chunk)) = &self.chunk else {
            return Err(StoreError::corrupt("line index", "no chunk holds the line"));
        };
        chunk
            .line(usize::try_from(index - first).unwrap_or(usize::MAX))
            .map_err(|reason| StoreError::ChunkCorrupt { stream: self.source, seq: *seq, reason })
    }

    /// The bytes of chunk files read since the last call.
    fn take_read(&mut self) -> u64 {
        std::mem::take(&mut self.read)
    }
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;
