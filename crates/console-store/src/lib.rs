//! Durable storage for Console (spec §10: `console-store`).
//!
//! Everything the daemon persists, in the shapes of the domain model (C-2.0 `console-domain`):
//!
//! * [`Store`] — one SQLite database in WAL mode (spec §10.1 "Metadata"), the output chunk files
//!   (§10.1 "Output"), and content-addressed blobs (§10.1 "Assets").
//! * [`Txn`] — one metadata transaction: revision-checked writes of workspaces, views, panes,
//!   surfaces, kernel session records, profiles, document deltas, published output, and the
//!   host protocol's acknowledged sequence, committed together (§6.4, §10.2).
//! * [`OutputWriter`] — appends the lines of one output stream for [`Txn::publish`]; lines are
//!   read back by range with [`Store::read_lines`] (§7.4 kind 2).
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
//! | [`Txn::publish`] + [`Txn::commit`] | publish the chunk file durably | commit its rows | a chunk without a row, or a row describing a prefix of its rewritten file |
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
//! # Layout under the store root
//!
//! ```text
//! db/console.db (+ console.db-wal)    metadata, and the files SQLite creates beside it
//! output/<2 hex>/<stream>-<seq>.chunk  output chunk files (see `output::chunk` for the format)
//! output/tmp/                          chunks being written; emptied at every open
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
mod migrate;
pub mod output;
mod read;
mod store;
#[cfg(test)]
mod testing;
mod txn;

pub use blob::{BlobId, ParseBlobIdError};
pub use error::{Corruption, StoreError};
pub use migrate::{MIGRATIONS, Migration, MigrationReport, migrate, restore_backup};
pub use output::{LineRange, OutputWriter};
pub use read::KernelSessionRecord;
pub use store::{RecoveryReport, Store};
pub use txn::{Committed, Txn};

/// The SQLite binding this crate is built against, re-exported so callers of [`migrate`] use
/// the same `Connection` type.
pub use rusqlite;
