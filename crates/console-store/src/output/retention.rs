//! Retention by size: the disk budgets of spec §10.3.
//!
//! | Where | Budget |
//! |---|---|
//! | Disk, per surface | 500 MB of output; oldest runs' output pruned first |
//! | Disk, total | 4 GB; oldest surfaces' output pruned first |
//!
//! * "Pinned and bookmarked runs are kept within the quota and pruned last": a stream marked
//!   *kept* ([`set_kept`]) is removed only once no other output of the scope is left.
//! * "A pruned run keeps its metadata": retention removes lines, never a run or a cell; it
//!   raises the stream's first kept line, as a clear does ([`super::remove`]).
//! * "No single run can exhaust memory ... its oldest lines are pruned while it runs": a running
//!   run's chunks are removed like any other, oldest first; its writer goes on in a new chunk
//!   (see the write path in [`super`]).
//!
//! Output is removed a whole chunk at a time, oldest first: streams in the order they were
//! created (a stream is created with its run or cell), and within a stream by line. "Oldest
//! surfaces" are the surfaces created first: documents are ordered by their UUIDv7, which is
//! time-ordered (spec §2.4). The budgets count the bytes of chunk files that rows reference,
//! as the database counts them (`schema_v5.sql`); the total budget also counts the search index
//! up to its share of that budget (`crate::search`, "Disk"), so that output is pruned to make
//! room for the index of recent output. A budget that is exceeded is brought down to
//! 15/16 of itself ([`low_water`]), so that a run that keeps printing at the budget is pruned
//! in steps of a sixteenth of the budget rather than at every flush.
//!
//! One call removes at most [`MAX_PRUNED_CHUNKS`] chunk files, so that the files a commit
//! deletes after it (`Txn::commit`) never hold the store's thread for long: an excess larger
//! than that (a budget lowered, a surface that grew without a publish) goes down over the next
//! publishing commits, each of which removes up to as many chunks again and adds at most one.

use std::path::{Path, PathBuf};

use console_domain::ids::{CellId, DocumentId, RunId};
use console_domain::output::OutputSource;
use rusqlite::{Connection, OptionalExtension as _, params};

use super::{remove, source_column, source_key};
use crate::StoreError;

/// Disk budgets for output, in chunk-file bytes (spec §10.3, *tunable*).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
    /// Output of one surface (spec: 500 MB).
    pub surface: u64,
    /// Output of all surfaces together (spec: 4 GB).
    pub total: u64,
}

impl Budgets {
    /// The spec's budgets: 500 MB per surface, 4 GB in total.
    pub const DEFAULT: Budgets = Budgets { surface: 500_000_000, total: 4_000_000_000 };
}

impl Default for Budgets {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Output that retention removed (spec §10.3 "earlier output removed"; "output removed by
/// retention" once every line is gone): the lines of `source` below `first_line` are no longer
/// kept. Its run or cell and their metadata stay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pruned {
    /// The document whose run or cell holds the output.
    pub document: DocumentId,
    /// The stream.
    pub source: OutputSource,
    /// The stream's first kept line now; it equals the line count when nothing is left.
    pub first_line: u64,
}

/// Most chunk files one call of [`enforce`] removes *(tunable)*: with chunks of up to a few MB,
/// the deletions after its commit stay at tens of milliseconds.
pub const MAX_PRUNED_CHUNKS: usize = 64;

/// What an exceeded budget is brought down to: 15/16 of it.
pub(crate) fn low_water(budget: u64) -> u64 {
    budget - budget / 16
}

/// Marks the output of `source` as kept (pinned or bookmarked) or not.
pub(crate) fn set_kept(
    tx: &Connection,
    source: OutputSource,
    kept: bool,
) -> Result<(), StoreError> {
    let sql = format!("UPDATE output_streams SET kept = ?2 WHERE {} = ?1", source_column(source));
    let updated = tx.prepare_cached(&sql)?.execute(params![source_key(source), kept])?;
    if updated == 0 {
        return Err(StoreError::not_found("output stream", format_args!("{source:?}")));
    }
    Ok(())
}

/// The chunk-file bytes of output that `document` holds, or the whole store when `None`.
pub(crate) fn disk_bytes(
    conn: &Connection,
    document: Option<DocumentId>,
) -> Result<u64, StoreError> {
    match document {
        Some(document) => conn
            .prepare_cached("SELECT output_bytes FROM documents WHERE id = ?1")?
            .query_row([document.to_bytes()], |row| row.get(0))
            .optional()?
            .ok_or_else(|| StoreError::not_found("document", document)),
        None => Ok(conn
            .prepare_cached("SELECT bytes FROM output_usage WHERE one = 1")?
            .query_row([], |row| row.get(0))?),
    }
}

/// One stream's oldest chunks, chosen for removal: every line below `end` goes.
struct Cut {
    stream: i64,
    document: DocumentId,
    source: OutputSource,
    end: u64,
}

/// Brings every document within `budgets.surface` and the store within `budgets.total`
/// (module documentation). Returns what was removed, one entry per stream, and the chunk files
/// to remove once the transaction has committed.
pub(crate) fn enforce(
    tx: &Connection,
    output: &Path,
    budgets: Budgets,
) -> Result<(Vec<Pruned>, Vec<PathBuf>), StoreError> {
    let mut pruned: Vec<Pruned> = Vec::new();
    let mut files = Vec::new();
    let mut allowed = MAX_PRUNED_CHUNKS;
    let over: Vec<([u8; 16], u64)> = tx
        .prepare_cached("SELECT id, output_bytes FROM documents WHERE output_bytes > ?1")?
        // SQLite integers are signed: a budget above `i64::MAX` is no budget at all.
        .query_map([budgets.surface.min(i64::MAX as u64)], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (document, held) in over {
        let excess = held - low_water(budgets.surface);
        let (cuts, chunks) = oldest(tx, Some(document), excess, allowed)?;
        allowed -= chunks;
        apply(tx, output, cuts, &mut pruned, &mut files)?;
    }
    let total = held(tx, budgets.total)?;
    if total > budgets.total {
        // Counted in chunk files only: the index of the output removed goes with it too, which
        // the next call counts.
        let (cuts, _) = oldest(tx, None, total - low_water(budgets.total), allowed)?;
        apply(tx, output, cuts, &mut pruned, &mut files)?;
    }
    Ok((pruned, files))
}

/// What the store holds against its `total` budget: the chunk files, and the search index up
/// to its share of the budget (module documentation).
pub(crate) fn held(tx: &Connection, total: u64) -> Result<u64, StoreError> {
    let index = crate::search::index_estimate_bytes(tx)?.min(crate::search::index_share(total));
    Ok(disk_bytes(tx, None)?.saturating_add(index))
}

/// The oldest chunks of `document` (or of the whole store) that together hold at least
/// `excess` bytes, but no more than `allowed` chunks, as one cut per stream, oldest stream
/// first; kept streams come last. Also returns how many chunks the cuts hold.
fn oldest(
    tx: &Connection,
    document: Option<[u8; 16]>,
    excess: u64,
    allowed: usize,
) -> Result<(Vec<Cut>, usize), StoreError> {
    const COLUMNS: &str = "SELECT s.id, s.document, s.run, s.cell, c.first_line + c.lines, \
                           c.file_len FROM output_streams s JOIN output_chunks c ON c.stream = s.id";
    let mut statement = match document {
        Some(_) => tx.prepare_cached(&format!(
            "{COLUMNS} WHERE s.document = ?1 ORDER BY s.kept, s.id, c.first_line"
        ))?,
        None => tx.prepare_cached(&format!(
            "{COLUMNS} ORDER BY s.kept, s.document, s.id, c.first_line"
        ))?,
    };
    let mut rows = match document {
        Some(document) => statement.query([document])?,
        None => statement.query([])?,
    };
    let mut cuts: Vec<Cut> = Vec::new();
    let mut freed = 0u64;
    let mut chunks = 0usize;
    while freed < excess && chunks < allowed {
        let Some(row) = rows.next()? else { break };
        let stream: i64 = row.get(0)?;
        let end: u64 = row.get(4)?;
        let file_len: u64 = row.get(5)?;
        freed += file_len;
        chunks += 1;
        match cuts.last_mut() {
            Some(cut) if cut.stream == stream => cut.end = end,
            _ => {
                let document: [u8; 16] = row.get(1)?;
                let document = DocumentId::from_bytes(&document)
                    .map_err(|err| StoreError::corrupt("output stream", err))?;
                let run: Option<[u8; 16]> = row.get(2)?;
                let cell: Option<[u8; 16]> = row.get(3)?;
                let source = match (run, cell) {
                    (Some(run), _) => OutputSource::Run(
                        RunId::from_bytes(&run)
                            .map_err(|err| StoreError::corrupt("output stream", err))?,
                    ),
                    (None, Some(cell)) => OutputSource::Cell(
                        CellId::from_bytes(&cell)
                            .map_err(|err| StoreError::corrupt("output stream", err))?,
                    ),
                    (None, None) => return Err(StoreError::corrupt("output stream", "no source")),
                };
                cuts.push(Cut { stream, document, source, end });
            }
        }
    }
    Ok((cuts, chunks))
}

/// Removes the lines of each cut and records what it removed.
fn apply(
    tx: &Connection,
    output: &Path,
    cuts: Vec<Cut>,
    pruned: &mut Vec<Pruned>,
    files: &mut Vec<PathBuf>,
) -> Result<(), StoreError> {
    for cut in cuts {
        let (size, removed) = remove(tx, output, cut.source, cut.end)?;
        files.extend(removed);
        match pruned.iter_mut().find(|p| p.source == cut.source) {
            Some(earlier) => earlier.first_line = earlier.first_line.max(size.first_line),
            None => pruned.push(Pruned {
                document: cut.document,
                source: cut.source,
                first_line: size.first_line,
            }),
        }
    }
    Ok(())
}
