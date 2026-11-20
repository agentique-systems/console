//! Output streams: append-only logical lines in chunk files, with a two-level line index
//! (spec §7.4 kind 2, §10.1, §10.2).
//!
//! A stream is the output of one run, or of one cell that holds output itself (background
//! output, kernel startup output), addressed by [`OutputSource`]. Its lines are indexed from 0
//! and count 16 KiB segments (C-2.0). The line index has two levels:
//!
//! * `output_chunks` rows: chunk `seq` holds lines `[first_line, first_line + lines)`; the
//!   rows of a stream are contiguous from its first kept line to its last line;
//! * the chunk file's offset table (see [`chunk`]): line → byte range of its record.
//!
//! [`read_lines`](crate::Store::read_lines) finds the chunk holding the first wanted line with
//! one indexed query and reads only the chunks that overlap the range.
//!
//! # The write path (spec §10.2)
//!
//! [`OutputWriter::append`] adds lines in memory. [`Txn::publish`](crate::Txn::publish) writes
//! them to disk and records them, in this order, inside the caller's transaction:
//!
//! 1. write a complete chunk file to `output/tmp/`;
//! 2. publish it atomically under its final name (flush, rename, flush the rename;
//!    `console_platform::fs::publish_atomic`). A shard directory is created with
//!    `create_private_dir_all`, which on POSIX flushes its parent, so its entry is durable
//!    before any chunk inside it is referenced;
//! 3. upsert the chunk's row and the stream's size;
//! 4. the caller adds whatever else must be atomic with these lines (the acknowledged
//!    `through_seq`, the document change) and commits.
//!
//! The writer takes the published lines as durable only once the transaction commits. The
//! last chunk of a stream stays *open* while its file is smaller than [`OPEN_CHUNK_BYTES`]:
//! the next publish of the same writer rewrites it whole, with the new lines appended, under
//! the same name. A rewrite only ever extends the file, so at every instant every row
//! describes a prefix of its file:
//!
//! | A crash after | leaves | and [`Store::open`](crate::Store::open) |
//! |---|---|---|
//! | step 1 | a temporary file | removes it |
//! | step 2, new chunk | a chunk file without a row | removes it as an orphan |
//! | step 2, rewritten open chunk | a row describing a prefix of its file | keeps both; the extra lines are not served |
//! | step 3 (not committed) | the same as step 2 | the same |
//!
//! A row without its file is never produced. Deleting output runs the other way round: rows
//! first, committed, then files ([`Txn::commit`](crate::Txn::commit)).
//!
//! Chunks are bounded: a writer holds at most [`WRITER_BUDGET`] of unflushed lines, so a
//! publish writes at most that plus an open chunk, which always fits
//! [`MAX_CHUNK_FILE_BYTES`]. Every size decision (budget, flush policy, open chunk) counts the
//! bytes a line takes in the file, offset entry included, so blank lines count too.
//!
//! # Memory and disk (spec §10.3)
//!
//! Reads go through a cache of recently read chunk files bounded in bytes
//! ([`CHUNK_CACHE_BYTES`]); nothing else is held. Disk is bounded by [`Budgets`]: per surface
//! and in total, counted in chunk-file bytes by the database itself (`schema_v5.sql`), and
//! enforced by [`Txn::enforce_budgets`](crate::Txn::enforce_budgets), which removes the oldest
//! output first, kept (pinned or bookmarked) output last, and the oldest lines of a running run
//! while it runs ([`Pruned`]).

mod cache;
pub(crate) mod chunk;
mod crc;
mod retention;

pub use cache::CHUNK_CACHE_BYTES;
pub(crate) use cache::ChunkCache;
pub use retention::{Budgets, MAX_PRUNED_CHUNKS, Pruned};
pub(crate) use retention::{disk_bytes, enforce, set_kept};

use std::fs::File;
use std::io::{self, Read as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use console_domain::ids::{CellId, DocumentId, RunId};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_platform::fs::{
    RetryPolicy, create_private_dir_all, create_private_file, publish_atomic, remove_file_retrying,
    retry_transient,
};
use console_protocol::host::DAEMON_UNFLUSHED_BUDGET;
use rusqlite::{Connection, OptionalExtension as _, params};

use crate::StoreError;
use crate::migrate::unix_millis;
use crate::store::{Failpoint, Failpoints};
use chunk::{Chunk, MAX_FILE_LEN, Records};

/// A chunk file smaller than this stays open: the next publish rewrites it with the new lines
/// appended instead of starting a new file *(tunable)*. It bounds both the number of files of
/// a slowly printing stream and the bytes rewritten per publish.
pub const OPEN_CHUNK_BYTES: usize = 64 * 1024;

/// Most unflushed lines one writer holds, in the bytes they will take in a chunk file (their
/// records and offset entries).
///
/// The daemon's real bound per kernel session is the credit window it grants the session host
/// for output (spec §10.3 "1 MB", `DAEMON_UNFLUSHED_BUDGET`): it holds no more unflushed
/// output messages than that. A line takes at most twice as many bytes in a chunk file as in
/// an output message (a record plus a 4-byte offset entry against the record plus at least a
/// tag and a length byte; the worst case is an empty line, 4 bytes against 2), so a daemon that
/// honours its window never reaches this budget. It is a backstop against a caller that does
/// not.
pub const WRITER_BUDGET: u64 = 2 * DAEMON_UNFLUSHED_BUDGET;

/// Flush when this many bytes are unflushed (spec §10.2 "256 KB", *tunable*). The policy is the
/// caller's: [`OutputWriter::pending_bytes`] gives what it needs.
pub const FLUSH_BYTES: u64 = 256 * 1024;

/// Largest chunk file this store writes or reads: an open chunk plus a writer's whole budget
/// fit in it, so no publish can produce a file the reader refuses.
pub const MAX_CHUNK_FILE_BYTES: u64 = MAX_FILE_LEN;

const _: () = assert!(
    (OPEN_CHUNK_BYTES + chunk::FIXED_LEN) as u64 + WRITER_BUDGET <= MAX_CHUNK_FILE_BYTES,
    "a chunk file must always fit the reader's limit"
);

/// Flush at least this often while lines are unflushed (spec §10.2 "every 1 s", *tunable*).
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// `runs.status` of a running run (the wire value of `RUN_STATUS_RUNNING`).
const RUNNING: i64 = 2;

/// Lines read from a stream: `lines[k]` is line `first + k`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineRange {
    /// Index of the first line returned (the start of the range, raised to the first line
    /// still kept and capped at the stream's end).
    pub first: u64,
    /// The lines, exactly as they were appended.
    pub lines: Vec<LogicalLine>,
}

/// The size of an output stream as appending lines changes it (spec §7.4 kind 1: "line count,
/// byte count, longest line in cells"), with the width so far of its last logical line while
/// that line's last segment continues.
///
/// This is the one place that computes what lines add to an [`OutputSize`]: the writer uses it
/// for the size a publish makes durable, and the daemon uses it to know a stream's size from
/// the lines it hands to the writer, before the publish that makes them durable (the daemon's
/// document deltas carry that size, spec §7.4). Both see the same lines in the same order, so
/// both arrive at the same size; [`Txn::publish`](crate::Txn::publish) returns it to compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamSize {
    size: OutputSize,
    open_cells: Option<u64>,
}

impl StreamSize {
    /// The size of a stream that was stored with `size`, whose last logical line has the width
    /// `open_cells` so far if its last segment continues.
    #[must_use]
    pub fn new(size: OutputSize, open_cells: Option<u64>) -> Self {
        Self { size, open_cells }
    }

    /// The size.
    #[must_use]
    pub fn size(&self) -> OutputSize {
        self.size
    }

    /// The width so far of the last logical line while its last segment continues.
    #[must_use]
    pub fn open_cells(&self) -> Option<u64> {
        self.open_cells
    }

    /// Index of the next line.
    #[must_use]
    pub fn next_line(&self) -> u64 {
        self.size.lines
    }

    /// The lines of `lines` (the first of which is line `first_line`) that this size does not
    /// count yet: lines below [`next_line`](Self::next_line) are skipped, because a session
    /// host resends unacknowledged output after a reconnect (C-2.0 host protocol). A gap before
    /// them is [`StoreError::OutputGap`].
    pub fn new_lines<'a>(
        &self,
        first_line: u64,
        lines: &'a [LogicalLine],
    ) -> Result<&'a [LogicalLine], StoreError> {
        let next = self.next_line();
        if first_line > next {
            return Err(StoreError::OutputGap { expected: next, got: first_line });
        }
        let skip = usize::try_from(next - first_line).unwrap_or(usize::MAX);
        Ok(lines.get(skip..).unwrap_or_default())
    }

    /// Appends `lines` (the first of which is line `first_line`), skipping those already counted
    /// ([`new_lines`](Self::new_lines)). Returns the number of lines appended.
    pub fn append(&mut self, first_line: u64, lines: &[LogicalLine]) -> Result<usize, StoreError> {
        let new = self.new_lines(first_line, lines)?;
        self.extend(new);
        Ok(new.len())
    }

    /// Counts `lines`, which follow the last counted line.
    fn extend(&mut self, lines: &[LogicalLine]) {
        for line in lines {
            self.size.lines += 1;
            self.size.bytes += line.text.text().len() as u64;
            let width = self.open_cells.unwrap_or(0) + u64::from(line.cells);
            self.size.longest_line_cells = self.size.longest_line_cells.max(width);
            self.open_cells = line.continues.then_some(width);
        }
    }

    /// The same size with lines below `first_line` removed (retention or a clear): what a
    /// stream counts once [`Txn::enforce_budgets`](crate::Txn::enforce_budgets) or
    /// [`Txn::remove_output`](crate::Txn::remove_output) raised its first kept line.
    #[must_use]
    pub fn with_first_line(self, first_line: u64) -> Self {
        Self { size: OutputSize { first_line, ..self.size }, ..self }
    }
}

/// The last chunk of a stream, published by this writer, still small enough to be rewritten.
#[derive(Debug, Clone)]
pub(crate) struct OpenChunk {
    seq: u64,
    first_line: u64,
    records: Records,
}

/// What a committed publish makes durable; applied to the writer by the commit.
#[derive(Debug)]
pub(crate) struct Staged {
    size: StreamSize,
    next_seq: u64,
    open: Option<OpenChunk>,
}

impl Staged {
    /// The stream's size once the publish is committed.
    pub(crate) fn size(&self) -> OutputSize {
        self.size.size()
    }
}

/// Appends the lines of one output stream and holds them until a transaction publishes them
/// (spec §10.2).
///
/// Create one with [`Store::output_writer`](crate::Store::output_writer) once the run or cell
/// is stored, append with [`append`](Self::append), and publish with
/// [`Txn::publish`](crate::Txn::publish) whenever the caller's flush policy says so
/// ([`FLUSH_BYTES`], [`FLUSH_INTERVAL`]). One writer per stream: a second writer that publishes
/// is refused with [`StoreError::StaleWriter`]. Dropping a writer drops its unpublished lines,
/// which were never acknowledged (spec §6.3: the session host resends them).
///
/// It holds at most [`WRITER_BUDGET`] bytes of unflushed lines plus the lines of an open chunk
/// file smaller than [`OPEN_CHUNK_BYTES`], both measured as the bytes they take in a chunk
/// file.
#[derive(Debug)]
pub struct OutputWriter {
    source: OutputSource,
    stream: i64,
    /// What is on disk as of the last commit.
    durable: StreamSize,
    /// What the stream holds with the pending lines: the size the next publish makes durable.
    projected: StreamSize,
    next_seq: u64,
    open: Option<OpenChunk>,
    /// Lines appended since the last commit.
    pending: Records,
}

impl OutputWriter {
    /// The stream this writer appends to.
    #[must_use]
    pub fn source(&self) -> OutputSource {
        self.source
    }

    /// Index of the next line to append: lines below it are durable or pending.
    #[must_use]
    pub fn next_line(&self) -> u64 {
        self.projected.next_line()
    }

    /// The stream's size as of the last commit that published through this writer (or as
    /// stored when the writer was created): lines below `durable().lines` are on disk.
    #[must_use]
    pub fn durable(&self) -> OutputSize {
        self.durable.size()
    }

    /// The stream's size with the lines not yet published: what the next publish makes durable
    /// (apart from lines that retention removes meanwhile).
    #[must_use]
    pub fn projected(&self) -> StreamSize {
        self.projected
    }

    /// Bytes the lines not yet published will take in a chunk file (records and offset
    /// entries, so blank lines count too), for the flush policy.
    #[must_use]
    pub fn pending_bytes(&self) -> u64 {
        self.pending.file_bytes() as u64
    }

    /// Number of lines not yet published.
    #[must_use]
    pub fn pending_lines(&self) -> u64 {
        self.pending.lines() as u64
    }

    /// Appends `lines`, the first of which is line `first_line` of the stream.
    ///
    /// Lines below [`next_line`](Self::next_line) are already held and are skipped: a session
    /// host resends unacknowledged output after a reconnect, and line indexes make that
    /// idempotent (C-2.0 host protocol). A gap before the lines is
    /// [`StoreError::OutputGap`]. If the unflushed lines would exceed [`WRITER_BUDGET`],
    /// nothing is appended and the result is [`StoreError::WriterFull`]: publish first. One
    /// line of the largest size the domain allows always fits an empty writer.
    ///
    /// Returns the number of lines appended.
    pub fn append(&mut self, first_line: u64, lines: &[LogicalLine]) -> Result<usize, StoreError> {
        let new = self.projected.new_lines(first_line, lines)?;
        if new.is_empty() {
            return Ok(0);
        }
        let held = self.pending.lines();
        let held_bytes = self.pending.file_bytes();
        for line in new {
            self.pending.push(line);
        }
        if self.pending.file_bytes() as u64 > WRITER_BUDGET {
            self.pending.truncate(held);
            return Err(StoreError::WriterFull {
                pending: held_bytes as u64,
                budget: WRITER_BUDGET,
            });
        }
        self.projected.extend(new);
        Ok(new.len())
    }

    /// Applies a committed publish.
    pub(crate) fn commit(&mut self, staged: Staged) {
        self.durable = staged.size;
        self.projected = staged.size;
        self.next_seq = staged.next_seq;
        self.open = staged.open;
        self.pending = Records::default();
    }
}

// ---------------------------------------------------------------------------------------------
// Names and paths
// ---------------------------------------------------------------------------------------------

/// `output/<shard>/<token>-<seq>.chunk`, where the token is `r` (run) or `c` (cell) followed by
/// the 32 lowercase hex digits of the ID, the shard is the ID's last byte in hex (random bits
/// of a UUIDv7, spec §2.4), and `seq` is at least 8 lowercase hex digits. IDs are never
/// reused and neither are chunk numbers, so a name is never reused.
pub(crate) fn chunk_path(output: &Path, source: OutputSource, seq: u64) -> PathBuf {
    let bytes = source_key(source);
    output.join(format!("{:02x}", bytes[15])).join(file_name(source, seq))
}

fn file_name(source: OutputSource, seq: u64) -> String {
    let (tag, bytes) = match source {
        OutputSource::Run(run) => ('r', run.to_bytes()),
        OutputSource::Cell(cell) => ('c', cell.to_bytes()),
    };
    let mut name = String::with_capacity(48);
    name.push(tag);
    for byte in bytes {
        name.push_str(&format!("{byte:02x}"));
    }
    name.push_str(&format!("-{seq:08x}.chunk"));
    name
}

/// The stream and chunk number of a chunk file name; `None` unless it is exactly a name
/// [`chunk_path`] produces.
pub(crate) fn parse_file_name(name: &str) -> Option<(OutputSource, u64)> {
    let rest = name.strip_suffix(".chunk")?;
    let (token, seq) = rest.split_once('-')?;
    let hex = token.get(1..)?;
    if hex.len() != 32 || seq.len() < 8 || seq.len() > 16 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    let source = match token.as_bytes().first()? {
        b'r' => OutputSource::Run(RunId::from_bytes(&bytes).ok()?),
        b'c' => OutputSource::Cell(CellId::from_bytes(&bytes).ok()?),
        _ => return None,
    };
    let seq = u64::from_str_radix(seq, 16).ok()?;
    // Only the canonical spelling: lowercase, no extra leading zeros.
    (file_name(source, seq) == name).then_some((source, seq))
}

/// The shard directory a chunk file of `source` belongs in.
pub(crate) fn shard_of(source: OutputSource) -> String {
    format!("{:02x}", source_key(source)[15])
}

/// The ID bytes of the run or cell.
pub(crate) fn source_key(source: OutputSource) -> [u8; 16] {
    match source {
        OutputSource::Run(run) => run.to_bytes(),
        OutputSource::Cell(cell) => cell.to_bytes(),
    }
}

/// The `output_streams` column that holds the source's ID.
fn source_column(source: OutputSource) -> &'static str {
    match source {
        OutputSource::Run(_) => "run",
        OutputSource::Cell(_) => "cell",
    }
}

fn temp_path(temp_dir: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    // The store has one owner and empties this directory at open; the clock guards against a
    // leftover the sweep could not remove.
    temp_dir.join(format!(
        "{:x}-{:x}-{:x}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
        unix_millis()
    ))
}

// ---------------------------------------------------------------------------------------------
// Stream rows
// ---------------------------------------------------------------------------------------------

/// A stream's row, with the status of its run.
struct StreamRow {
    id: i64,
    size: OutputSize,
    open_cells: Option<u64>,
    next_seq: u64,
    sealed: bool,
    run_status: Option<i64>,
}

const STREAM_COLUMNS: &str = "s.id, s.lines, s.bytes, s.longest_cells, s.first_line, \
                              s.open_cells, s.next_seq, s.sealed, r.status";

fn stream_row_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<StreamRow> {
    Ok(StreamRow {
        id: row.get(0)?,
        size: OutputSize {
            lines: row.get(1)?,
            bytes: row.get(2)?,
            longest_line_cells: row.get(3)?,
            first_line: row.get(4)?,
        },
        open_cells: row.get(5)?,
        next_seq: row.get(6)?,
        sealed: row.get(7)?,
        run_status: row.get(8)?,
    })
}

fn stream_row(conn: &Connection, source: OutputSource) -> Result<StreamRow, StoreError> {
    let sql = format!(
        "SELECT {STREAM_COLUMNS} FROM output_streams s LEFT JOIN runs r ON r.id = s.run \
         WHERE s.{} = ?1",
        source_column(source)
    );
    conn.prepare_cached(&sql)?
        .query_row([source_key(source)], stream_row_from)
        .optional()?
        .ok_or_else(|| StoreError::not_found("output stream", format_args!("{source:?}")))
}

/// Creates the (empty) stream of a run or an output-holding cell of `document`.
pub(crate) fn create_stream(
    tx: &Connection,
    source: OutputSource,
    document: DocumentId,
    sealed: bool,
) -> Result<(), StoreError> {
    let sql = format!(
        "INSERT INTO output_streams ({}, document, sealed) VALUES (?1, ?2, ?3)",
        source_column(source)
    );
    tx.prepare_cached(&sql)?.execute(params![source_key(source), document.to_bytes(), sealed])?;
    Ok(())
}

/// Marks a stream as taking no more lines (a finished run, a sealed output cell).
pub(crate) fn seal(tx: &Connection, source: OutputSource) -> Result<(), StoreError> {
    let sql = format!(
        "UPDATE output_streams SET sealed = 1 WHERE {} = ?1 AND sealed = 0",
        source_column(source)
    );
    tx.prepare_cached(&sql)?.execute([source_key(source)])?;
    Ok(())
}

/// The size of a stream as stored.
pub(crate) fn size(conn: &Connection, source: OutputSource) -> Result<OutputSize, StoreError> {
    Ok(stream_row(conn, source)?.size)
}

/// A writer that continues the stream as stored. It starts a new chunk: the open chunk of an
/// earlier writer is left as it is.
pub(crate) fn writer(conn: &Connection, source: OutputSource) -> Result<OutputWriter, StoreError> {
    let row = stream_row(conn, source)?;
    if row.sealed {
        return Err(StoreError::OutputClosed { stream: source });
    }
    let size = StreamSize::new(row.size, row.open_cells);
    Ok(OutputWriter {
        source,
        stream: row.id,
        durable: size,
        projected: size,
        next_seq: row.next_seq,
        open: None,
        pending: Records::default(),
    })
}

/// The size of a stream as stored, with the width of its open logical line.
pub(crate) fn stream_size(
    conn: &Connection,
    source: OutputSource,
) -> Result<StreamSize, StoreError> {
    let row = stream_row(conn, source)?;
    Ok(StreamSize::new(row.size, row.open_cells))
}

/// Records the burst number of an output cell's stream (spec §4.5 rule 2). Setting the number
/// it has already changes nothing; another one is refused ([`StoreError::Constraint`]).
pub(crate) fn set_burst(tx: &Connection, cell: CellId, burst: u64) -> Result<(), StoreError> {
    let burst = i64::try_from(burst)
        .map_err(|_| StoreError::invalid("output stream", "burst number out of range"))?;
    let updated = tx
        .prepare_cached("UPDATE output_streams SET burst = ?2 WHERE cell = ?1")?
        .execute(params![cell.to_bytes(), burst])?;
    if updated == 0 {
        return Err(StoreError::not_found(
            "output stream",
            format_args!("{:?}", OutputSource::Cell(cell)),
        ));
    }
    Ok(())
}

/// The burst number of an output cell's stream; `None` when it has none (startup output, or
/// a cell stored before schema version 3).
pub(crate) fn burst(conn: &Connection, cell: CellId) -> Result<Option<u64>, StoreError> {
    let burst: Option<Option<i64>> = conn
        .prepare_cached("SELECT burst FROM output_streams WHERE cell = ?1")?
        .query_row([cell.to_bytes()], |row| row.get(0))
        .optional()?;
    let Some(burst) = burst else {
        return Err(StoreError::not_found(
            "output stream",
            format_args!("{:?}", OutputSource::Cell(cell)),
        ));
    };
    burst
        .map(|b| {
            u64::try_from(b).map_err(|_| StoreError::corrupt("output stream", "a negative burst"))
        })
        .transpose()
}

// ---------------------------------------------------------------------------------------------
// Publish
// ---------------------------------------------------------------------------------------------

/// Steps 1–3 of the write path (module documentation). Returns `None` when the writer holds
/// nothing to publish.
pub(crate) fn publish(
    tx: &Connection,
    output: &Path,
    output_temp: &Path,
    failpoints: Failpoints,
    writer: &OutputWriter,
) -> Result<Option<Staged>, StoreError> {
    let pending = &writer.pending;
    if pending.is_empty() {
        return Ok(None);
    }
    let source = writer.source;
    let row = tx
        .prepare_cached(&format!(
            "SELECT {STREAM_COLUMNS} FROM output_streams s LEFT JOIN runs r ON r.id = s.run \
             WHERE s.id = ?1"
        ))?
        .query_row([writer.stream], stream_row_from)
        .optional()?
        .ok_or_else(|| StoreError::not_found("output stream", format_args!("{source:?}")))?;
    if row.size.lines != writer.durable.size().lines || row.next_seq != writer.next_seq {
        return Err(StoreError::StaleWriter { stream: source });
    }
    if row.sealed || row.run_status.is_some_and(|status| status != RUNNING) {
        return Err(StoreError::OutputClosed { stream: source });
    }

    // Rewrite the open chunk if its row still describes exactly what this writer published
    // (retention may have removed it since); otherwise start a new chunk.
    let open = match &writer.open {
        Some(open) => {
            let stored: Option<(u64, u64)> = tx
                .prepare_cached(
                    "SELECT first_line, lines FROM output_chunks WHERE stream = ?1 AND seq = ?2",
                )?
                .query_row(params![writer.stream, open.seq], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            (stored == Some((open.first_line, open.records.lines() as u64))).then_some(open)
        }
        None => None,
    };
    let (seq, first_line) = match open {
        Some(open) => (open.seq, open.first_line),
        None => (writer.next_seq, writer.durable.size().lines),
    };
    let parts: Vec<&Records> =
        open.map(|o| &o.records).into_iter().chain(std::iter::once(pending)).collect();
    let lines_in_chunk: usize = parts.iter().map(|p| p.lines()).sum();
    // An open chunk file is smaller than OPEN_CHUNK_BYTES and the pending lines are within the
    // budget, so this holds by construction (the constant assertion above).
    let expected_len = chunk::FIXED_LEN + parts.iter().map(|p| p.file_bytes()).sum::<usize>();
    if expected_len as u64 > MAX_CHUNK_FILE_BYTES {
        return Err(StoreError::invalid("output chunk", "larger than a chunk file may be"));
    }

    let path = chunk_path(output, source, seq);
    if let Some(shard) = path.parent() {
        create_private_dir_all(shard)?;
    }
    let file_len = write_published(output_temp, &path, first_line, &parts, failpoints)?;
    failpoints.check(Failpoint::ChunkAfterPublish)?;

    tx.prepare_cached(
        "INSERT INTO output_chunks (stream, seq, first_line, lines, file_len) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (stream, seq) DO UPDATE SET lines = excluded.lines, \
         file_len = excluded.file_len",
    )?
    .execute(params![writer.stream, seq, first_line, lines_in_chunk as u64, file_len])?;
    // The batch goes into the search index with its lines (`crate::search`).
    crate::search::record(
        tx,
        writer.stream,
        seq,
        writer.durable.size().lines..writer.projected.size().lines,
        writer.projected.open_cells().is_some(),
    )?;

    // Retention may have removed lines since the writer was created.
    let stream_size = writer.projected.with_first_line(row.size.first_line);
    let size = stream_size.size();
    let next_seq = if open.is_some() { writer.next_seq } else { writer.next_seq + 1 };
    tx.prepare_cached(
        "UPDATE output_streams SET lines = ?2, bytes = ?3, longest_cells = ?4, \
         open_cells = ?5, next_seq = ?6 WHERE id = ?1",
    )?
    .execute(params![
        writer.stream,
        size.lines,
        size.bytes,
        size.longest_line_cells,
        stream_size.open_cells(),
        next_seq
    ])?;

    // The decision counts the whole file, offset table and fixed bytes included: a stream of
    // blank lines closes its chunks too.
    let still_open = (file_len < OPEN_CHUNK_BYTES as u64).then(|| OpenChunk {
        seq,
        first_line,
        records: match open {
            Some(open) => open.records.concat(pending),
            None => pending.clone(),
        },
    });
    Ok(Some(Staged { size: stream_size, next_seq, open: still_open }))
}

/// Writes the chunk to a temporary file and publishes it at `path` (steps 1 and 2). On error
/// the temporary file is removed; `path` holds the old version or the new one, never a mixture.
fn write_published(
    output_temp: &Path,
    path: &Path,
    first_line: u64,
    parts: &[&Records],
    failpoints: Failpoints,
) -> Result<u64, StoreError> {
    let temp = temp_path(output_temp);
    let written = create_private_file(&temp).map_err(StoreError::from).and_then(|file| {
        chunk::write(file, first_line, parts).map_err(|err| StoreError::io("write", &temp, err))
    });
    let published = match written {
        // A crash here leaves the temporary file for the next open to remove.
        Ok(len) => failpoints
            .check(Failpoint::ChunkBeforeRename)
            .and_then(|()| publish_atomic(&temp, path).map(|()| len).map_err(StoreError::from)),
        Err(err) => Err(err),
    };
    if matches!(&published, Err(err) if !is_failpoint(err)) {
        // Best effort; the original error is the one worth reporting, and the sweep at the
        // next open removes what is left.
        let _ = remove_file_retrying(&temp);
    }
    published
}

/// Whether `err` is a test's simulated crash, after which nothing may be cleaned up.
fn is_failpoint(err: &StoreError) -> bool {
    #[cfg(test)]
    if matches!(err, StoreError::Failpoint(_)) {
        return true;
    }
    let _ = err;
    false
}

// ---------------------------------------------------------------------------------------------
// Removal
// ---------------------------------------------------------------------------------------------

/// Removes the lines below `first_line` (spec §3.10 "Clear output", §10.3 retention): raises
/// the stream's first kept line and deletes the rows of the chunks entirely below it. Returns
/// the new size and the chunk files to remove once the transaction has committed.
pub(crate) fn remove(
    tx: &Connection,
    output: &Path,
    source: OutputSource,
    first_line: u64,
) -> Result<(OutputSize, Vec<PathBuf>), StoreError> {
    let row = stream_row(tx, source)?;
    if first_line > row.size.lines {
        return Err(StoreError::invalid("output removal", "beyond the last line"));
    }
    if first_line <= row.size.first_line {
        return Ok((row.size, Vec::new()));
    }
    let doomed: Vec<u64> = tx
        .prepare_cached(
            "SELECT seq FROM output_chunks WHERE stream = ?1 AND first_line + lines <= ?2",
        )?
        .query_map(params![row.id, first_line], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    tx.prepare_cached("DELETE FROM output_chunks WHERE stream = ?1 AND first_line + lines <= ?2")?
        .execute(params![row.id, first_line])?;
    // Spec §10.5: removed lines leave the search index in the same transaction.
    crate::search::removed(tx, row.id, first_line)?;
    tx.prepare_cached("UPDATE output_streams SET first_line = ?2 WHERE id = ?1")?
        .execute(params![row.id, first_line])?;
    let files = doomed.into_iter().map(|seq| chunk_path(output, source, seq)).collect();
    Ok((OutputSize { first_line, ..row.size }, files))
}

/// The chunk files of the streams selected by `filter`, a condition on `s` (the stream) with
/// one parameter.
pub(crate) fn files_where(
    tx: &Connection,
    output: &Path,
    filter: &str,
    key: [u8; 16],
) -> Result<Vec<PathBuf>, StoreError> {
    let sql = format!(
        "SELECT s.run, s.cell, c.seq FROM output_chunks c JOIN output_streams s ON s.id = c.stream \
         WHERE {filter}"
    );
    let mut statement = tx.prepare_cached(&sql)?;
    let rows = statement.query_map([key], |r| {
        Ok((r.get::<_, Option<[u8; 16]>>(0)?, r.get::<_, Option<[u8; 16]>>(1)?, r.get(2)?))
    })?;
    let mut files = Vec::new();
    for row in rows {
        let (run, cell, seq): (_, _, u64) = row?;
        let source = match (run, cell) {
            (Some(run), _) => OutputSource::Run(
                RunId::from_bytes(&run).map_err(|e| StoreError::corrupt("output stream", e))?,
            ),
            (None, Some(cell)) => OutputSource::Cell(
                CellId::from_bytes(&cell).map_err(|e| StoreError::corrupt("output stream", e))?,
            ),
            (None, None) => return Err(StoreError::corrupt("output stream", "no source")),
        };
        files.push(chunk_path(output, source, seq));
    }
    Ok(files)
}

// ---------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------

/// Reads the lines of `range` that the stream holds: the range is clipped to the lines still
/// kept. Reads only the chunks that overlap it, through `cache`.
pub(crate) fn read_lines(
    conn: &Connection,
    output: &Path,
    cache: &mut ChunkCache,
    source: OutputSource,
    range: Range<u64>,
) -> Result<LineRange, StoreError> {
    let row = stream_row(conn, source)?;
    let start = range.start.max(row.size.first_line);
    let end = range.end.min(row.size.lines);
    let mut lines = Vec::new();
    if start >= end {
        return Ok(LineRange { first: start.min(row.size.lines), lines });
    }
    let gap = || StoreError::corrupt("line index", "the chunks do not cover the kept lines");
    let mut chunk: Option<(u64, u64, u64)> = conn
        .prepare_cached(
            "SELECT seq, first_line, lines FROM output_chunks WHERE stream = ?1 \
             AND first_line <= ?2 ORDER BY first_line DESC LIMIT 1",
        )?
        .query_row(params![row.id, start], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let mut next = start;
    while next < end {
        let (seq, first, count) = chunk.ok_or_else(gap)?;
        if first > next || first + count <= next {
            return Err(gap());
        }
        let file = cache.get_or_load(source, seq, first, count, || {
            read_chunk(output, source, seq, first, count)
        })?;
        let stop = end.min(first + count);
        for index in next..stop {
            let line = file
                .line((index - first) as usize)
                .map_err(|reason| StoreError::ChunkCorrupt { stream: source, seq, reason })?;
            lines.push(line);
        }
        next = stop;
        if next < end {
            chunk = conn
                .prepare_cached(
                    "SELECT seq, first_line, lines FROM output_chunks \
                     WHERE stream = ?1 AND first_line = ?2",
                )?
                .query_row(params![row.id, next], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
        }
    }
    Ok(LineRange { first: start, lines })
}

/// Reads and verifies a whole chunk file against its row: at most [`MAX_FILE_LEN`] bytes, a
/// valid structure and checksum, the row's first line, and at least the row's line count (a
/// file may hold more: a rewrite published before a crash, see the module documentation).
pub(crate) fn read_chunk(
    output: &Path,
    source: OutputSource,
    seq: u64,
    first_line: u64,
    lines: u64,
) -> Result<Chunk, StoreError> {
    let path = chunk_path(output, source, seq);
    let corrupt = |reason| StoreError::ChunkCorrupt { stream: source, seq, reason };
    let opened = retry_transient(&RetryPolicy::DEFAULT, || {
        let file = File::open(&path)?;
        let len = file.metadata()?.len();
        Ok((file, len))
    });
    let (file, len) = match opened {
        Ok(opened) => opened,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(StoreError::ChunkMissing { stream: source, seq });
        }
        Err(err) => return Err(StoreError::io("open", &path, err)),
    };
    if len > MAX_FILE_LEN {
        return Err(corrupt("larger than any chunk the store writes"));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(len).read_to_end(&mut bytes).map_err(|err| StoreError::io("read", &path, err))?;
    let chunk = Chunk::parse(bytes).map_err(corrupt)?;
    if chunk.first_line() != first_line || (chunk.lines() as u64) < lines {
        return Err(corrupt("does not match its row in the line index"));
    }
    Ok(chunk)
}

#[cfg(test)]
mod tests;
