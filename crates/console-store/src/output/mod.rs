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
//! # The write path (spec §10.2, ADR-114)
//!
//! [`OutputWriter::append`] adds lines in memory. [`Store::write_output`](crate::Store::write_output)
//! writes them to the stream's chunk file, unflushed: from then on they are out of memory (the
//! daemon returns their output credit, `docs/protocols/host.md` "Flow control"), but neither
//! durable nor recorded. A publish makes everything written durable and records it, in this
//! order:
//!
//! 1. [`Store::prepare_publish`](crate::Store::prepare_publish) writes whatever is still in
//!    memory, and publishes every chunk started since the last commit (written to
//!    `output/tmp/`) atomically under its final name (flush, rename, flush the rename;
//!    `console_platform::fs::publish_atomic`). A shard directory is created with
//!    `create_private_dir_all`, which on POSIX flushes its parent, so its entry is durable
//!    before any chunk inside it is referenced. It returns a [`Publication`]: what the rows will
//!    record, and the frames appended in place to chunks that have a row already, which are not
//!    flushed yet;
//! 2. [`Publication::make_durable`] flushes those frames (one data flush per chunk). It needs
//!    nothing but the chunk files' handles, so it runs on any thread: the daemon's flush thread
//!    does it while its store thread goes on writing (ADR-114);
//! 3. [`Txn::record`](crate::Txn::record) checks that every byte the rows will record is
//!    durable under its chunk's final name, then upserts the chunks' rows and the stream's size
//!    into the caller's transaction; the caller adds whatever else must be atomic with these
//!    lines (the acknowledged `through_seq`, the document change) and commits.
//!
//! [`Txn::publish`](crate::Txn::publish) does the three at once. Between steps 1 and 3 the
//! writer may take more lines and write them, as frames after the ones the publication covers
//! or in a new chunk: a publication records exactly what was written when it was prepared, so a
//! row never records a byte written after its flush.
//!
//! The writer takes the lines as durable only once the transaction commits. A chunk file grows
//! by appending frames ([`chunk`]) while it is smaller than [`OPEN_CHUNK_BYTES`] and the frame
//! fits [`MAX_CHUNK_FILE_BYTES`]; otherwise the writer starts a new chunk. A row records a
//! prefix of whole frames of its file that was flushed before the row was committed, and
//! bytes inside a recorded prefix are never written again, so at every instant every row
//! describes a flushed prefix of its file:
//!
//! | A crash after | leaves | and [`Store::open`](crate::Store::open) |
//! |---|---|---|
//! | a write to a new chunk | a temporary file | removes it |
//! | a write appended in place | frames after the prefix its row records | keeps both; the frames after it are never read |
//! | step 1, new chunk | a chunk file without a row | removes it as an orphan |
//! | step 2, appended chunk | a flushed tail its row does not record | as after a write |
//! | step 3 (not committed) | the same as steps 1 and 2 | the same |
//!
//! A writer never appends to a chunk of an earlier writer: after a restart the stream goes on
//! in a new chunk, and [`Store::open`](crate::Store::open) cuts the last chunk of every stream
//! that may still take lines back to what its row records ([`truncate_tails`]), so the frames a
//! writer wrote after its last commit do not stay on disk uncounted. A row without its file is never produced. Deleting output runs the other way
//! round: rows first, committed, then files ([`Txn::commit`](crate::Txn::commit)). When
//! retention or a clear removes the chunk a writer appends to while lines written to it are not
//! recorded yet, the next publish reads those lines back through the handle the writer holds
//! and records them in a new chunk: they are never lost and never served from a removed file.
//!
//! Chunks are bounded: a writer holds at most [`WRITER_BUDGET`] of unwritten lines, which
//! always fit a new chunk, and appends a frame only while it fits [`MAX_CHUNK_FILE_BYTES`].
//! Every size decision (budget, flush policy, open chunk) counts the bytes a line takes in the
//! file, offset entry included, so blank lines count too.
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
pub(crate) use retention::{disk_bytes, enforce, held, set_kept};

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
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

/// A chunk file smaller than this takes the next write as a frame appended in place; a larger
/// one is closed and the writer starts a new chunk *(tunable)*. Under a flood a chunk ends
/// between this and this plus one write, so it sets how often a new file is published (each
/// costs a rename and a second flush, ADR-114) and how much a read of one line loads.
pub const OPEN_CHUNK_BYTES: usize = 2 * 1024 * 1024;

/// Most lines one writer holds in memory (appended, not written to a chunk file yet), in the
/// bytes they will take in a chunk file (their records and offset entries).
///
/// The daemon's real bound per kernel session is the credit window it grants the session host
/// for output (spec §10.3 "1 MB", `DAEMON_UNFLUSHED_BUDGET`): it holds no more output messages
/// whose lines are not written than that. A line takes at most twice as many bytes in a chunk
/// file as in an output message (a record plus a 4-byte offset entry against the record plus
/// at least a tag and a length byte; the worst case is an empty line, 4 bytes against 2), so a
/// daemon that honours its window never reaches this budget. It is a backstop against a caller
/// that does not.
pub const WRITER_BUDGET: u64 = 2 * DAEMON_UNFLUSHED_BUDGET;

/// Flush when this many bytes are unflushed (spec §10.2 "256 KB", *tunable*). The policy is the
/// caller's: [`OutputWriter::pending_bytes`] gives what it needs.
pub const FLUSH_BYTES: u64 = 256 * 1024;

/// Largest chunk file this store writes or reads: a frame is appended only while it fits, and a
/// writer's whole budget fits a new chunk, so no write can produce a file the reader refuses.
pub const MAX_CHUNK_FILE_BYTES: u64 = MAX_FILE_LEN;

const _: () = assert!(
    (chunk::HEADER_LEN + chunk::FRAME_FIXED_LEN) as u64 + WRITER_BUDGET <= MAX_CHUNK_FILE_BYTES,
    "a writer's whole budget must fit a new chunk"
);
const _: () = assert!(
    (OPEN_CHUNK_BYTES as u64) < MAX_CHUNK_FILE_BYTES,
    "an open chunk must have room for a frame"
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

/// What a chunk file holds, or what its row records of it: lines, bytes, and the checksum
/// chain at the end of those bytes ([`chunk`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Extent {
    lines: u64,
    len: u64,
    chain: u32,
}

/// A chunk file a writer appends to, or wrote to since its last commit.
#[derive(Debug)]
struct ChunkFile {
    seq: u64,
    first_line: u64,
    /// Where the file is: its temporary name until it is published, then its final name.
    path: PathBuf,
    /// Whether it is under its final name.
    published: bool,
    /// The handle frames are appended and read back through. Closed while a new chunk is
    /// published (which opens the file itself) and once the chunk takes no more frames.
    file: Option<File>,
    /// What its row records as of the last commit; `None` before the commit that first
    /// records it.
    stored: Option<Extent>,
    /// What the file holds: everything this writer wrote to it.
    written: Extent,
    /// Bytes of the file on stable storage.
    flushed: u64,
}

impl ChunkFile {
    /// Writes `records` as a new chunk whose first line is `first_line`, under a temporary
    /// name in `output_temp`, unflushed. On error nothing is left but, possibly, a temporary
    /// file, which the next open removes.
    fn start(
        output_temp: &Path,
        seq: u64,
        first_line: u64,
        records: &Records,
    ) -> Result<ChunkFile, StoreError> {
        let path = temp_path(output_temp);
        let mut file = create_private_file(&path)?;
        let (header, chain) = chunk::header(first_line);
        let written =
            file.write_all(&header).and_then(|()| chunk::write_frame(&mut file, chain, records));
        match written {
            Ok((len, chain)) => Ok(ChunkFile {
                seq,
                first_line,
                path,
                published: false,
                file: Some(file),
                stored: None,
                written: Extent {
                    lines: records.lines() as u64,
                    len: chunk::HEADER_LEN as u64 + len,
                    chain,
                },
                flushed: 0,
            }),
            Err(err) => {
                drop(file);
                // Best effort; the next open removes what is left.
                let _ = remove_file_retrying(&path);
                Err(StoreError::io("write", &path, err))
            }
        }
    }

    /// Whether the next write may append a frame of `frame` bytes here, while chunks smaller
    /// than `open_bytes` take frames.
    fn takes(&self, frame: u64, open_bytes: u64) -> bool {
        self.file.is_some()
            && self.written.len < open_bytes
            && self.written.len + frame <= MAX_CHUNK_FILE_BYTES
    }

    /// Whether its row records everything written to it.
    fn is_recorded(&self) -> bool {
        self.stored == Some(self.written)
    }

    /// Whether the chunk is the open one: it takes more frames.
    fn is_open(&self, open_bytes: u64) -> bool {
        self.file.is_some() && self.written.len < open_bytes
    }

    /// A row may record `extent` only once all of it is durable under the chunk's final name
    /// (spec §10.2: the file before the row that references it); anything else is a defect of
    /// the write path, refused before it reaches the database.
    fn check_durable(&self, extent: Extent) -> Result<(), StoreError> {
        if self.published && self.flushed >= extent.len && extent.len <= self.written.len {
            Ok(())
        } else {
            Err(StoreError::corrupt("output chunk", "a row for bytes that are not durable"))
        }
    }

    /// Appends `records` as one frame after everything written, unflushed.
    fn append(&mut self, records: &Records) -> Result<(), StoreError> {
        let Some(file) = self.file.as_mut() else {
            return Err(StoreError::corrupt("output chunk", "an append to a closed chunk"));
        };
        let (len, chain) = file
            .seek(SeekFrom::Start(self.written.len))
            .and_then(|_| chunk::write_frame(file, self.written.chain, records))
            .map_err(|err| StoreError::io("write", &self.path, err))?;
        self.written = Extent {
            lines: self.written.lines + records.lines() as u64,
            len: self.written.len + len,
            chain,
        };
        Ok(())
    }

    /// The lines written after what `stored` records, read back through the handle.
    fn read_back(&mut self, source: OutputSource, stored: Extent) -> Result<Records, StoreError> {
        let Some(file) = self.file.as_mut() else {
            return Err(StoreError::corrupt("output chunk", "lines written to a closed chunk"));
        };
        let len = usize::try_from(self.written.len - stored.len)
            .map_err(|_| StoreError::corrupt("output chunk", "a tail larger than memory"))?;
        let mut bytes = vec![0u8; len];
        file.seek(SeekFrom::Start(stored.len))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(|err| StoreError::io("read", &self.path, err))?;
        Records::from_frames(&bytes, stored.chain).map_err(|reason| StoreError::ChunkCorrupt {
            stream: source,
            seq: self.seq,
            reason,
        })
    }

    /// A chunk started since the last commit is published under its final name, everything
    /// written to it durable, and opened again to take more frames while it is smaller than
    /// `open_bytes` (step 1 of the write path). A published chunk is left as it is: frames
    /// appended to it are flushed by step 2.
    fn publish_if_new(
        &mut self,
        output: &Path,
        source: OutputSource,
        open_bytes: u64,
        failpoints: Failpoints,
    ) -> Result<(), StoreError> {
        if !self.published {
            // The publish opens the file itself, and on Windows only with no other handle that
            // may write it.
            self.file = None;
            failpoints.check(Failpoint::ChunkBeforeRename)?;
            let path = chunk_path(output, source, self.seq);
            if let Some(shard) = path.parent() {
                create_private_dir_all(shard)?;
            }
            publish_atomic(&self.path, &path)?;
            self.path = path;
            self.published = true;
            self.flushed = self.written.len;
            failpoints.check(Failpoint::ChunkAfterRename)?;
            if self.written.len < open_bytes {
                // Opening can meet a scanner that grabbed the file when the publish closed it.
                // The chunk is durable either way, so that never fails the publish (spec §10.2:
                // a scanner cannot fail a publish): a chunk that cannot be opened again stays
                // closed, and the next write starts a new chunk.
                let reopened = failpoints
                    .check(Failpoint::ChunkReopenFails)
                    .map_err(|err| io::Error::other(err.to_string()))
                    .and_then(|()| {
                        retry_transient(&RetryPolicy::DEFAULT, || {
                            OpenOptions::new().read(true).write(true).open(&self.path)
                        })
                    });
                match reopened {
                    Ok(file) => self.file = Some(file),
                    Err(error) => tracing::warn!(
                        path = %self.path.display(),
                        %error,
                        "a published chunk could not be opened again; the next write starts a new chunk"
                    ),
                }
            }
        }
        Ok(())
    }

    /// What step 2 must flush of this chunk before a row records everything written to it:
    /// `None` when that is durable already. The flush goes through a second handle of the file,
    /// so the writer may append through its own meanwhile. A flush covers what any handle of
    /// the file wrote (it flushes the file, not the handle), so the second handle is the file
    /// opened again: on Windows a duplicated handle shares the writer's file object, whose
    /// writes then wait for the flush. If the file cannot be opened again (a scanner holds
    /// it), the handle is duplicated instead.
    fn pending_flush(&self) -> Result<Option<PendingFlush>, StoreError> {
        if self.flushed >= self.written.len {
            return Ok(None);
        }
        let Some(file) = self.file.as_ref() else {
            return Err(StoreError::corrupt("output chunk", "lines written to a closed chunk"));
        };
        let file = retry_transient(&RetryPolicy::DEFAULT, || {
            OpenOptions::new().write(true).open(&self.path)
        })
        .or_else(|_| file.try_clone())
        .map_err(|err| StoreError::io("open", &self.path, err))?;
        Ok(Some(PendingFlush {
            seq: self.seq,
            file,
            len: self.written.len,
            path: self.path.clone(),
        }))
    }
}

/// Frames appended in place to a published chunk, to be flushed before a row records them.
#[derive(Debug)]
struct PendingFlush {
    seq: u64,
    /// A handle of the chunk file of its own.
    file: File,
    /// The bytes of the file, from its start, that are durable once it is flushed.
    len: u64,
    path: PathBuf,
}

/// What a row will record of a chunk.
#[derive(Debug, Clone, Copy)]
struct Planned {
    seq: u64,
    first_line: u64,
    /// What its row recorded when the publication was prepared; `None` before its first.
    stored: Option<Extent>,
    /// What its row will record: everything written to it when the publication was prepared.
    extent: Extent,
}

/// A publish whose chunk files are written but not yet all durable (step 1 of the write path
/// in the module documentation): what its rows will record, and the frames appended in place
/// that must be flushed first. [`make_durable`](Self::make_durable) flushes them, on any thread;
/// [`Txn::record`](crate::Txn::record) records the result.
#[derive(Debug)]
#[must_use = "a publication records nothing until it is made durable and recorded"]
pub struct Publication {
    /// The stream and the preparation of its writer this publication belongs to.
    stream: i64,
    generation: u64,
    /// The stream's size with every line written when it was prepared.
    size: StreamSize,
    /// The writer's next chunk number when it was prepared.
    next_seq: u64,
    /// The chunks whose rows it writes, in line order.
    chunks: Vec<Planned>,
    flushes: Vec<PendingFlush>,
}

impl Publication {
    /// Whether [`make_durable`](Self::make_durable) has nothing to flush: everything the rows
    /// will record is durable already (only new chunks, which step 1 published).
    #[must_use]
    pub fn is_durable(&self) -> bool {
        self.flushes.is_empty()
    }

    /// Flushes the frames appended in place to the publication's chunks, one data flush per
    /// chunk (step 2 of the write path). Blocks on the disk; it needs neither the store nor the
    /// writer, so any thread may do it while the writer goes on taking and writing lines.
    pub fn make_durable(self) -> Result<DurablePublication, StoreError> {
        let mut flushed = Vec::with_capacity(self.flushes.len());
        for flush in self.flushes {
            flush.file.sync_data().map_err(|err| StoreError::io("flush", &flush.path, err))?;
            flushed.push((flush.seq, flush.len));
        }
        Ok(DurablePublication {
            stream: self.stream,
            generation: self.generation,
            size: self.size,
            next_seq: self.next_seq,
            chunks: self.chunks,
            flushed,
        })
    }
}

/// A [`Publication`] whose chunk files are durable: what [`Txn::record`](crate::Txn::record)
/// writes the rows of. Only [`Publication::make_durable`] makes one.
#[derive(Debug)]
#[must_use = "a durable publication records nothing until a transaction records it"]
pub struct DurablePublication {
    stream: i64,
    generation: u64,
    size: StreamSize,
    next_seq: u64,
    chunks: Vec<Planned>,
    /// Per chunk flushed by step 2: its number and the bytes from its start now durable.
    flushed: Vec<(u64, u64)>,
}

/// What a committed publish records; applied to the writer by the commit.
#[derive(Debug)]
pub(crate) struct Staged {
    size: StreamSize,
    next_seq: u64,
    /// What the rows record of each chunk of the writer, by chunk number.
    recorded: Vec<(u64, Extent)>,
}

impl Staged {
    /// The stream's size once the publish is committed.
    pub(crate) fn size(&self) -> OutputSize {
        self.size.size()
    }
}

/// Appends the lines of one output stream, writes them to its chunk files, and makes them
/// durable when a transaction publishes them (spec §10.2; the write path in the module
/// documentation).
///
/// Create one with [`Store::output_writer`](crate::Store::output_writer) once the run or cell
/// is stored, append with [`append`](Self::append), write with
/// [`Store::write_output`](crate::Store::write_output) whenever the lines should leave memory,
/// and publish with [`Txn::publish`](crate::Txn::publish) (or its three steps, the write path in
/// the module documentation) whenever the caller's flush policy says so ([`FLUSH_BYTES`],
/// [`FLUSH_INTERVAL`]). One writer per stream: a second writer that publishes is refused with
/// [`StoreError::StaleWriter`]. Dropping a writer drops its unpublished lines, which were never
/// acknowledged (spec §6.3: the session host resends them).
///
/// It holds at most [`WRITER_BUDGET`] bytes of lines in memory, measured as the bytes they take
/// in a chunk file, and an open handle of each chunk file it may still write or read back: the
/// open chunk, and the chunks started since the last commit.
#[derive(Debug)]
pub struct OutputWriter {
    source: OutputSource,
    stream: i64,
    /// Counts the publications prepared: only the last one may be recorded.
    generation: u64,
    /// What is on disk and recorded as of the last commit.
    durable: StreamSize,
    /// What the stream holds with the lines written and in memory: the size the next publish
    /// makes durable.
    projected: StreamSize,
    /// The stream's next chunk number as recorded by the last commit.
    stored_next_seq: u64,
    /// The number of the next chunk this writer starts.
    next_seq: u64,
    /// Chunks smaller than this take more frames ([`OPEN_CHUNK_BYTES`]).
    open_chunk_bytes: u64,
    /// Index of the line after the last one written to a chunk file.
    written_end: u64,
    /// The chunks that may still change, in line order: the chunk the last commit left open,
    /// then the chunks started since.
    chunks: Vec<ChunkFile>,
    /// Lines appended and not written yet.
    pending: Records,
}

impl OutputWriter {
    /// The stream this writer appends to.
    #[must_use]
    pub fn source(&self) -> OutputSource {
        self.source
    }

    /// Index of the next line to append: lines below it are durable, written, or pending.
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

    /// Bytes the lines held in memory (appended, not written yet) will take in a chunk file
    /// (records and offset entries, so blank lines count too).
    #[must_use]
    pub fn pending_bytes(&self) -> u64 {
        self.pending.file_bytes() as u64
    }

    /// Number of lines held in memory (appended, not written yet).
    #[must_use]
    pub fn pending_lines(&self) -> u64 {
        self.pending.lines() as u64
    }

    /// Whether it holds lines that no row records yet: appended, or written and not committed.
    /// A publish of a writer without such lines changes nothing.
    #[must_use]
    pub fn unpublished(&self) -> bool {
        !self.pending.is_empty() || self.chunks.iter().any(|chunk| !chunk.is_recorded())
    }

    /// Appends `lines`, the first of which is line `first_line` of the stream.
    ///
    /// Lines below [`next_line`](Self::next_line) are already held and are skipped: a session
    /// host resends unacknowledged output after a reconnect, and line indexes make that
    /// idempotent (C-2.0 host protocol). A gap before the lines is
    /// [`StoreError::OutputGap`]. If the lines in memory would exceed [`WRITER_BUDGET`],
    /// nothing is appended and the result is [`StoreError::WriterFull`]: write or publish
    /// first. One line of the largest size the domain allows always fits an empty writer.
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

    /// Writes the lines in memory to the stream's chunk file, unflushed and unrecorded: as a
    /// frame appended to the open chunk when it takes one, else as a new chunk under a
    /// temporary name.
    pub(crate) fn write(
        &mut self,
        output_temp: &Path,
        failpoints: Failpoints,
    ) -> Result<(), StoreError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let lines = self.pending.lines() as u64;
        let frame = self.pending.frame_len() as u64;
        let open = self.open_chunk_bytes;
        let appends = self.chunks.last().is_some_and(|chunk| chunk.takes(frame, open));
        if appends {
            if let Some(chunk) = self.chunks.last_mut() {
                chunk.append(&self.pending)?;
            }
        } else {
            let chunk =
                ChunkFile::start(output_temp, self.next_seq, self.written_end, &self.pending)?;
            self.next_seq += 1;
            self.chunks.push(chunk);
        }
        self.written_end += lines;
        self.pending = Records::default();
        if appends {
            failpoints.check(Failpoint::ChunkAppended)?;
        }
        Ok(())
    }

    /// The chunk the last commit left open may have been removed since (retention or a clear):
    /// then the lines written to it after that commit are recorded nowhere, so they are read
    /// back and written to a new chunk (module documentation).
    fn reclaim(
        &mut self,
        tx: &Connection,
        output_temp: &Path,
        failpoints: Failpoints,
    ) -> Result<(), StoreError> {
        let Some(open) = self.chunks.first() else { return Ok(()) };
        let Some(stored) = open.stored else { return Ok(()) };
        match chunk_row(tx, self.stream, open.seq)? {
            Some(row) if row == (open.first_line, stored.lines, stored.len) => return Ok(()),
            Some(_) => return Err(StoreError::StaleWriter { stream: self.source }),
            None => {}
        }
        if open.written.lines == stored.lines {
            self.chunks.remove(0);
            return Ok(());
        }
        let first_line = open.first_line + stored.lines;
        let tail = self.chunks[0].read_back(self.source, stored)?;
        let chunk = ChunkFile::start(output_temp, self.next_seq, first_line, &tail)?;
        self.next_seq += 1;
        // The removed chunk's handle closes here; its file is gone or goes at the next open.
        self.chunks[0] = chunk;
        failpoints.check(Failpoint::ChunkReclaimed)
    }

    /// Applies a committed publish. The lines it recorded are durable; lines the writer took
    /// or wrote after its publication was prepared are kept for the next one.
    pub(crate) fn commit(&mut self, staged: Staged) {
        let first_line = staged.size.size().first_line;
        self.durable = staged.size;
        self.projected = self.projected.with_first_line(first_line);
        self.stored_next_seq = staged.next_seq;
        for (seq, extent) in staged.recorded {
            if let Some(chunk) = self.chunks.iter_mut().find(|chunk| chunk.seq == seq) {
                chunk.stored = Some(extent);
            }
        }
        // A chunk recorded whole that takes no more frames is done with. What is left is, in
        // line order, the chunk whose row records part of it or takes more frames (only the
        // last chunk a publication recorded can be either), then the chunks started since.
        let open_bytes = self.open_chunk_bytes;
        let last = self.chunks.len().saturating_sub(1);
        let mut index = 0;
        self.chunks.retain(|chunk| {
            let keep = !chunk.is_recorded() || (index == last && chunk.is_open(open_bytes));
            index += 1;
            keep
        });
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
            // The store keeps no reason of a removal: it reads as not recorded.
            removed: None,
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

/// A writer that continues the stream as stored. It starts a new chunk: a writer never appends
/// to a chunk of an earlier writer (module documentation).
/// Its chunks take frames while they are smaller than `open_chunk_bytes`.
pub(crate) fn writer(
    conn: &Connection,
    source: OutputSource,
    open_chunk_bytes: u64,
) -> Result<OutputWriter, StoreError> {
    let row = stream_row(conn, source)?;
    if row.sealed {
        return Err(StoreError::OutputClosed { stream: source });
    }
    let size = StreamSize::new(row.size, row.open_cells);
    Ok(OutputWriter {
        source,
        stream: row.id,
        generation: 0,
        durable: size,
        projected: size,
        stored_next_seq: row.next_seq,
        next_seq: row.next_seq,
        open_chunk_bytes,
        written_end: row.size.lines,
        chunks: Vec::new(),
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

/// What the row of chunk `seq` of `stream` records, if it has one: its first line, its lines,
/// and its length.
fn chunk_row(
    conn: &Connection,
    stream: i64,
    seq: u64,
) -> Result<Option<(u64, u64, u64)>, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT first_line, lines, file_len FROM output_chunks WHERE stream = ?1 AND seq = ?2",
        )?
        .query_row(params![stream, seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?)
}

/// The stream's row for a publish of `writer`, refused unless the writer is the stream's only
/// one ([`StoreError::StaleWriter`]) and the stream takes lines ([`StoreError::OutputClosed`]).
fn publishing_row(conn: &Connection, writer: &OutputWriter) -> Result<StreamRow, StoreError> {
    let source = writer.source;
    let row = conn
        .prepare_cached(&format!(
            "SELECT {STREAM_COLUMNS} FROM output_streams s LEFT JOIN runs r ON r.id = s.run \
             WHERE s.id = ?1"
        ))?
        .query_row([writer.stream], stream_row_from)
        .optional()?
        .ok_or_else(|| StoreError::not_found("output stream", format_args!("{source:?}")))?;
    if row.size.lines != writer.durable.size().lines || row.next_seq != writer.stored_next_seq {
        return Err(StoreError::StaleWriter { stream: source });
    }
    if row.sealed || row.run_status.is_some_and(|status| status != RUNNING) {
        return Err(StoreError::OutputClosed { stream: source });
    }
    Ok(row)
}

/// Step 1 of the write path (module documentation): the lines in memory written, the chunks
/// started since the last commit published under their final names, and the publication of
/// everything written. Returns `None` when the writer holds no line that is not recorded yet.
/// `conn` reads the stream's rows; nothing is written to the database.
pub(crate) fn prepare(
    conn: &Connection,
    output: &Path,
    output_temp: &Path,
    failpoints: Failpoints,
    writer: &mut OutputWriter,
) -> Result<Option<Publication>, StoreError> {
    if !writer.unpublished() {
        return Ok(None);
    }
    let source = writer.source;
    publishing_row(conn, writer)?;
    writer.reclaim(conn, output_temp, failpoints)?;
    writer.write(output_temp, failpoints)?;
    let open_bytes = writer.open_chunk_bytes;
    let mut chunks = Vec::new();
    let mut flushes = Vec::new();
    for chunk in writer.chunks.iter_mut().filter(|chunk| !chunk.is_recorded()) {
        chunk.publish_if_new(output, source, open_bytes, failpoints)?;
        flushes.extend(chunk.pending_flush()?);
        chunks.push(Planned {
            seq: chunk.seq,
            first_line: chunk.first_line,
            stored: chunk.stored,
            extent: chunk.written,
        });
    }
    writer.generation += 1;
    Ok(Some(Publication {
        stream: writer.stream,
        generation: writer.generation,
        size: writer.projected,
        next_seq: writer.next_seq,
        chunks,
        flushes,
    }))
}

/// Step 3 of the write path (module documentation): the rows of a durable publication of
/// `writer`, its last one, in the transaction `tx`. Every byte a row records is checked to be
/// durable first, and a chunk recorded before to have the row it had when the publication was
/// prepared ([`StoreError::StaleWriter`] if it was removed or changed meanwhile).
pub(crate) fn record(
    tx: &Connection,
    failpoints: Failpoints,
    writer: &mut OutputWriter,
    publication: DurablePublication,
) -> Result<Staged, StoreError> {
    failpoints.check(Failpoint::ChunkAfterPublish)?;
    if publication.stream != writer.stream || publication.generation != writer.generation {
        return Err(StoreError::invalid(
            "output publication",
            "not the last publication prepared for this writer",
        ));
    }
    let row = publishing_row(tx, writer)?;
    for (seq, len) in &publication.flushed {
        let Some(chunk) = writer.chunks.iter_mut().find(|chunk| chunk.seq == *seq) else {
            return Err(StoreError::corrupt("output chunk", "a flush of a chunk the writer left"));
        };
        chunk.flushed = chunk.flushed.max(*len);
    }

    let mut upsert = tx.prepare_cached(
        "INSERT INTO output_chunks (stream, seq, first_line, lines, file_len) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (stream, seq) DO UPDATE SET lines = excluded.lines, \
         file_len = excluded.file_len",
    )?;
    let last_seq = publication.chunks.last().map(|chunk| chunk.seq);
    for planned in &publication.chunks {
        let Some(chunk) = writer.chunks.iter().find(|chunk| chunk.seq == planned.seq) else {
            return Err(StoreError::corrupt("output chunk", "a row for a chunk the writer left"));
        };
        // A chunk recorded before must still have the row it had when the publication was
        // prepared (`OutputWriter::reclaim`): the upsert would otherwise bring back the row of a
        // chunk removed meanwhile, whose file is gone.
        if let Some(stored) = planned.stored
            && chunk_row(tx, writer.stream, planned.seq)?
                != Some((planned.first_line, stored.lines, stored.len))
        {
            return Err(StoreError::StaleWriter { stream: writer.source });
        }
        chunk.check_durable(planned.extent)?;
        upsert.execute(params![
            writer.stream,
            planned.seq,
            planned.first_line,
            planned.extent.lines,
            planned.extent.len
        ])?;
        // The chunk's new lines go into the search index with their row (`crate::search`),
        // lines read back from a removed chunk included (`OutputWriter::reclaim`). Whether
        // the last of them continues a logical line is known for the publication's last line;
        // for an earlier chunk it is taken to, which a search reads until it is indexed.
        let (recorded_lines, recorded_len) =
            planned.stored.map_or((0, 0), |stored| (stored.lines, stored.len));
        let continues = if Some(planned.seq) == last_seq {
            publication.size.open_cells().is_some()
        } else {
            true
        };
        crate::search::record(
            tx,
            writer.stream,
            planned.seq,
            planned.first_line + recorded_lines..planned.first_line + planned.extent.lines,
            planned.extent.len - recorded_len,
            continues,
        )?;
    }

    // Retention may have removed lines since the writer was created.
    let stream_size = publication.size.with_first_line(row.size.first_line);
    let size = stream_size.size();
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
        publication.next_seq
    ])?;

    let recorded = publication.chunks.iter().map(|chunk| (chunk.seq, chunk.extent)).collect();
    Ok(Staged { size: stream_size, next_seq: publication.next_seq, recorded })
}

/// Cuts the last chunk of every stream that is not sealed back to the length its row records
/// (part of [`Store::open`](crate::Store::open)'s recovery): the bytes after it are frames a
/// writer of an earlier process wrote and never recorded, which no row references and nothing
/// reads (module documentation). Only version 2 chunks: a version 1 row may record a prefix of
/// its file's lines but not of its bytes. Safe because the store has one owner and no writer
/// exists yet. A chunk that cannot be opened is left as it is (its tail is harmless, and the
/// next open tries again); the cut is not flushed (a tail that comes back after a power loss is
/// as harmless). Returns how many chunks were cut.
pub(crate) fn truncate_tails(conn: &Connection, output: &Path) -> Result<usize, StoreError> {
    let mut statement = conn.prepare(
        "SELECT s.run, s.cell, c.seq, c.file_len FROM output_streams s \
         JOIN output_chunks c ON c.stream = s.id \
         WHERE s.sealed = 0 AND c.first_line = \
         (SELECT max(first_line) FROM output_chunks WHERE stream = s.id)",
    )?;
    let rows = statement.query_map([], |r| {
        Ok((
            r.get::<_, Option<[u8; 16]>>(0)?,
            r.get::<_, Option<[u8; 16]>>(1)?,
            r.get::<_, u64>(2)?,
            r.get::<_, u64>(3)?,
        ))
    })?;
    let mut cut = 0;
    for row in rows {
        let (run, cell, seq, file_len) = row?;
        let source = match (run, cell) {
            (Some(run), _) => OutputSource::Run(
                RunId::from_bytes(&run).map_err(|e| StoreError::corrupt("output stream", e))?,
            ),
            (None, Some(cell)) => OutputSource::Cell(
                CellId::from_bytes(&cell).map_err(|e| StoreError::corrupt("output stream", e))?,
            ),
            (None, None) => return Err(StoreError::corrupt("output stream", "no source")),
        };
        let path = chunk_path(output, source, seq);
        match truncate_tail(&path, file_len) {
            Ok(true) => cut += 1,
            Ok(false) => {}
            // A missing file is counted by the open's recovery (`chunks_missing`).
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                path = %path.display(),
                %error,
                "could not cut the unrecorded end of a chunk; it is harmless and tried again at the next open"
            ),
        }
    }
    Ok(cut)
}

/// Cuts the version 2 chunk at `path` to `len` bytes if it is longer. Returns whether it did.
fn truncate_tail(path: &Path, len: u64) -> io::Result<bool> {
    let mut file = retry_transient(&RetryPolicy::DEFAULT, || {
        OpenOptions::new().read(true).write(true).open(path)
    })?;
    if file.metadata()?.len() <= len {
        return Ok(false);
    }
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if magic != chunk::MAGIC {
        return Ok(false);
    }
    file.set_len(len)?;
    Ok(true)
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

/// A chunk's row in the line index.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChunkRow {
    pub(crate) seq: u64,
    pub(crate) first_line: u64,
    pub(crate) lines: u64,
    pub(crate) file_len: u64,
}

/// A [`ChunkRow`] from the columns `seq, first_line, lines, file_len` of `output_chunks`.
pub(crate) fn chunk_row_from(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChunkRow> {
    Ok(ChunkRow {
        seq: row.get(0)?,
        first_line: row.get(1)?,
        lines: row.get(2)?,
        file_len: row.get(3)?,
    })
}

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
    let mut chunk: Option<ChunkRow> = conn
        .prepare_cached(
            "SELECT seq, first_line, lines, file_len FROM output_chunks WHERE stream = ?1 \
             AND first_line <= ?2 ORDER BY first_line DESC LIMIT 1",
        )?
        .query_row(params![row.id, start], chunk_row_from)
        .optional()?;
    let mut next = start;
    while next < end {
        let found = chunk.ok_or_else(gap)?;
        let (first, count) = (found.first_line, found.lines);
        if first > next || first + count <= next {
            return Err(gap());
        }
        let file = cache.get_or_load(source, found.seq, first, count, |stale| {
            read_chunk(output, source, found, stale)
        })?;
        let stop = end.min(first + count);
        for index in next..stop {
            let line = file.line((index - first) as usize).map_err(|reason| {
                StoreError::ChunkCorrupt { stream: source, seq: found.seq, reason }
            })?;
            lines.push(line);
        }
        next = stop;
        if next < end {
            chunk = conn
                .prepare_cached(
                    "SELECT seq, first_line, lines, file_len FROM output_chunks \
                     WHERE stream = ?1 AND first_line = ?2",
                )?
                .query_row(params![row.id, next], chunk_row_from)
                .optional()?;
        }
    }
    Ok(LineRange { first: start, lines })
}

/// Reads and verifies a chunk file against its row ([`chunk`]): at most [`MAX_FILE_LEN`]
/// bytes, a valid structure and checksums, the row's first line and line count.
///
/// A version 2 chunk is read up to the length its row records (frames after it are not
/// recorded yet, or were cut short by a crash); `stale`, an earlier read of a shorter prefix of
/// it, is extended by the frames appended since instead of reading the file again. A version 1
/// chunk is read whole: its row may record fewer lines than it holds (a rewrite published
/// before a crash).
pub(crate) fn read_chunk(
    output: &Path,
    source: OutputSource,
    row: ChunkRow,
    stale: Option<Chunk>,
) -> Result<Chunk, StoreError> {
    let path = chunk_path(output, source, row.seq);
    let corrupt = |reason| StoreError::ChunkCorrupt { stream: source, seq: row.seq, reason };
    let read_failed = |err| StoreError::io("read", &path, err);
    let opened = retry_transient(&RetryPolicy::DEFAULT, || {
        let file = File::open(&path)?;
        let len = file.metadata()?.len();
        Ok((file, len))
    });
    let (mut file, len) = match opened {
        Ok(opened) => opened,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(StoreError::ChunkMissing { stream: source, seq: row.seq });
        }
        Err(err) => return Err(StoreError::io("open", &path, err)),
    };
    if len > MAX_FILE_LEN {
        return Err(corrupt("larger than any chunk the store writes"));
    }
    if len < row.file_len {
        return Err(corrupt("shorter than its row in the line index"));
    }
    let stale = stale.filter(|chunk| {
        chunk.extendable()
            && chunk.first_line() == row.first_line
            && (chunk.bytes_len() as u64) < row.file_len
    });
    let chunk = match stale {
        Some(mut chunk) => {
            let from = chunk.bytes_len() as u64;
            let mut more = Vec::with_capacity((row.file_len - from) as usize);
            file.seek(SeekFrom::Start(from)).map_err(read_failed)?;
            (&mut file).take(row.file_len - from).read_to_end(&mut more).map_err(read_failed)?;
            chunk.extend(&more).map_err(corrupt)?;
            chunk
        }
        None => {
            let mut bytes = Vec::with_capacity(row.file_len as usize);
            (&mut file).take(row.file_len).read_to_end(&mut bytes).map_err(read_failed)?;
            if bytes.starts_with(&chunk::MAGIC_V1) {
                file.take(len - row.file_len).read_to_end(&mut bytes).map_err(read_failed)?;
                bytes.shrink_to_fit();
            }
            Chunk::parse(bytes).map_err(corrupt)?
        }
    };
    let lines = chunk.lines() as u64;
    let lines_match = if chunk.extendable() { lines == row.lines } else { lines >= row.lines };
    if chunk.first_line() != row.first_line || !lines_match {
        return Err(corrupt("does not match its row in the line index"));
    }
    Ok(chunk)
}

#[cfg(test)]
mod tests;
