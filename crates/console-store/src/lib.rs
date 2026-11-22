//! Durable storage for Console (spec §10: `console-store`).
//!
//! Everything the daemon persists, in the shapes of the domain model (C-2.0 `console-domain`):
//!
//! * [`Store`] — one SQLite database in WAL mode (spec §10.1 "Metadata"), the output chunk files
//!   (§10.1 "Output"), and content-addressed blobs (§10.1 "Assets").
//! * [`Txn`] — one metadata transaction: revision-checked writes of workspaces, views, panes,
//!   surfaces, kernel session records, profiles, document deltas, published output, and the
//!   host protocol's acknowledged sequence, committed together (§6.4, §10.2); and (schema v7)
//!   run marks, run batches, workspace settings, and the default profile.
//! * [`OutputWriter`] — appends the lines of one output stream for [`Txn::publish`]; lines are
//!   read back by range with [`Store::read_lines`] (§7.4 kind 2). [`StreamSize`] is the size
//!   arithmetic it shares with the daemon.
//! * [`Budgets`] / [`Txn::enforce_budgets`] — the disk budgets of output (§10.3): the oldest
//!   output is removed first, kept output last, and a running run's oldest lines while it runs
//!   ([`Pruned`]). Reads go through a byte-bounded cache of chunk files ([`CHUNK_CACHE_BYTES`]).
//! * [`history`] — Console's own command history (§3.3), bounded, queried with
//!   [`Store::history`].
//! * [`Store::search`] — search within output, including output no client has loaded (§3.8,
//!   F-019), through a full-text index of the output lines that leaves with the output it
//!   indexes (§10.5); [`Store::index_output`] fills it in bounded steps.
//! * [`migrate`] / [`MIGRATIONS`] / [`restore_backup`] — schema migrations that back the
//!   database up first, run in one transaction, and are undone by restoring the backup (§10.2).
//!
//! The API is synchronous; the daemon calls it off its I/O threads (§6.4). The daemon is the
//! only writer of the store (§2.2), and a store has one owner at a time.
//!
//! # The invariant
//!
//! Spec §10.2: a file "is published atomically ... **before** the metadata row that references
//! it is committed. Metadata never points to a missing chunk; orphaned chunks are collected at
//! startup." The store keeps that promise through ordering alone, with no cross-resource
//! transaction:
//!
//! | Operation | First | Second | A crash in between leaves |
//! |---|---|---|---|
//! | [`Txn::publish`] + [`Txn::commit`] | make the chunk files durable (publish a new one, flush frames appended in place) | commit their rows | a chunk without a row, or a row recording a prefix of its file |
//! | delete output, a cell, a surface ([`Txn`]) | commit the row deletions | remove the files | files without rows |
//! | [`Store::put_blob`] | publish the file durably | commit the row | a file without a row |
//! | [`Store::delete_blob`] | commit the row deletion | remove the file | a file without a row |
//!
//! Either way the leftover is a file nobody references, which [`Store::open`] removes. The
//! reverse state, a row without its file, is never produced; if something outside the store
//! causes it, `open` reports it ([`RecoveryReport`]).
//!
//! The database checks what it can itself (`schema_v1.sql`): foreign keys (a pane shows a
//! stored surface, a run belongs to a stored cell and kernel session, a surface's bound kernel
//! session is one of its own), unique execution numbers per kernel session, at most one live
//! kernel session per surface, increasing revisions, finished runs and final kernel sessions
//! that never change, output that only grows and is only removed from the front, and no
//! surface deleted while its kernel session is live.
//!
//! # Using the store from the daemon
//!
//! * **Queued runs first.** Commit the delta that queues a run before sending `submit_run`
//!   for it (C-2.0 host protocol), so a daemon that dies never loses a run the kernel may
//!   execute.
//! * **Lines before the finish.** Publish a run's pending lines before (or in the same
//!   transaction ahead of) the delta that finishes the run: [`Txn::publish`] refuses a stream
//!   whose run is no longer running ([`StoreError::OutputClosed`]), and lines still in the
//!   writer then are lost. The same holds for an output cell and the delta that seals it.
//! * **Every writer before the acknowledgement.** Before [`Txn::set_acked_seq`] acknowledges
//!   `through_seq`, publish, in the same transaction, every writer of that kernel session that
//!   holds lines carried by messages up to `through_seq`: the run's stream and any background
//!   or startup output cell. Add the document's `grow_output` deltas there too.
//! * **One writer per stream**, created once the run or cell is stored; after a restart,
//!   create new writers and acknowledge what [`Store::acked_seq`] says is stored.
//! * **Memory.** The real bound per kernel session is the credit window the daemon grants the
//!   session host for output (`DAEMON_UNFLUSHED_BUDGET`, spec §10.3 "1 MB"): the daemon holds
//!   no more output in memory (not yet written to a chunk file) than that, so a writer holds
//!   at most twice that in the bytes its lines take in a chunk file
//!   ([`output::WRITER_BUDGET`] is that bound, as a backstop). Lines written with
//!   [`Store::write_output`] are in their chunk file, not in memory; a writer keeps only the
//!   handles of the chunk files it may still append to.
//! * **Budgets.** Call [`Txn::enforce_budgets`] in the transactions that publish, after the
//!   publishes, and tell clients what it removed (a `Document::remove_output` delta per
//!   [`Pruned`]); a writer whose oldest chunks were removed goes on in a new chunk.
//! * **Flush policy.** Publish when [`output::FLUSH_BYTES`] of lines wait or
//!   [`output::FLUSH_INTERVAL`] has passed with lines waiting (spec §10.2). Lines may be
//!   written to their chunk file before that ([`Store::write_output`]); return their output
//!   credit once they are written, and acknowledge them only once the transaction that
//!   publishes them has committed (ADR-114).
//! * **Errors.** A failed operation of a [`Txn`] is undone and the transaction stays usable;
//!   see [`Txn`] for the one case in which it must be dropped instead. After a failed
//!   [`Txn::publish`] its writer still holds every line it did not record (in memory or
//!   written), so the daemon may retry it with the same writer, in the same or a new
//!   transaction, before it treats the store as failed (C-2.0 host protocol: report and
//!   exit, never hold the host waiting).
//!
//! # Layout under the store root
//!
//! ```text
//! db/console.db (+ console.db-wal)    metadata, and the files SQLite creates beside it
//! output/<2 hex>/<stream>-<seq>.chunk  output chunk files (see `output::chunk` for the format)
//! output/tmp/                          new chunks not published yet; emptied at every open
//! blobs/<2 hex>/<64 hex sha-256>       published blobs
//! blobs/tmp/                           blobs being written; emptied at every open
//! backups/console-v<N>-<UTC time>.db   database copies taken before each migration
//! ```
//!
//! `db/`, `output/`, `blobs/`, and `backups/` are created user-only (spec §10.5), and nothing
//! is ever written directly into the root. The database has a directory of its own because
//! SQLite creates its write-ahead log and journal itself, and on Windows such files take their
//! permissions from the directory they are in. If one of the directories already exists and is
//! not user-only, the store refuses to open. Paths are long-path safe on Windows, and a root
//! inside a WSL distribution is refused (spec §13.4).
//!
//! This crate contains no `cfg(windows)`/`cfg(unix)` code (spec §13.1 rule 3); file semantics
//! come from `console_platform::fs`.

mod blob;
mod codec;
mod db;
mod error;
pub mod history;
mod items;
mod migrate;
pub mod operations;
pub mod output;
mod read;
mod search;
mod store;
#[cfg(test)]
mod testing;
mod txn;

pub use blob::{BlobId, ParseBlobIdError};
pub use error::{Corruption, StoreError};
pub use history::{HistoryEntry, HistoryQuery, NewHistoryEntry, TextMatch};
pub use items::{AssetBytes, AssetUpload, PendingAsset, StoredAsset};
pub use migrate::{MIGRATIONS, Migration, MigrationReport, migrate, restore_backup};
pub use operations::OperationRecord;
pub use output::{Budgets, CHUNK_CACHE_BYTES, LineRange, OutputWriter, Pruned, StreamSize};
pub use read::{KernelSessionRecord, StoredBatch};
pub use search::{INDEX_PIECE_BYTES, INDEX_SHARE_PERCENT, IndexError, IndexLimits, SearchWork};
pub use store::{RecoveryReport, Store};
pub use txn::{Committed, Txn};

/// The SQLite binding this crate is built against, re-exported so callers of [`migrate`] use
/// the same `Connection` type.
pub use rusqlite;
