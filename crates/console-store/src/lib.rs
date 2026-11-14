//! Durable storage for Console (spec §10, §12: `console-store`).
//!
//! This crate is the foundation the later storage work builds on:
//!
//! * [`Store`] — one SQLite database in WAL mode plus a content-addressed blob directory
//!   (spec §10.1 "Metadata DB" and "Assets").
//! * [`migrate`] / [`MIGRATIONS`] / [`restore_backup`] — schema migrations that back the
//!   database up first, run in one transaction, and are undone by restoring the backup
//!   (spec §10.2).
//!
//! # The invariant
//!
//! Spec §10.1: large content lives in files "written by atomic publish (write to temp file,
//! fsync, rename) **before** the metadata row that references them is committed. Metadata
//! therefore never points to a missing blob; orphaned blobs are collected at startup."
//!
//! The store keeps that promise through ordering alone, with no cross-resource transaction:
//!
//! | Operation | First | Second | A crash in between leaves |
//! |---|---|---|---|
//! | [`Store::put_blob`] | publish the file durably | commit the row | a file without a row: an orphan |
//! | [`Store::delete_blob`] | commit the row deletion durably | remove the file | a file without a row: an orphan |
//!
//! Either way the leftover is a file nobody references, which [`Store::open`] removes. The
//! reverse state, a row without its file, is never produced.
//!
//! # Layout under the store root
//!
//! ```text
//! db/console.db (+ console.db-wal)   metadata, and the files SQLite creates beside it
//! blobs/<2 hex>/<64 hex sha-256>     published blobs
//! blobs/tmp/                         files being written; emptied at every open
//! backups/console-v<N>-<UTC time>.db database copies taken before each migration
//! ```
//!
//! `db/`, `blobs/`, and `backups/` are created user-only (spec §10.4), and nothing is ever
//! written directly into the root. The database has a directory of its own because SQLite
//! creates its write-ahead log and journal itself, and on Windows such files take their
//! permissions from the directory they are in. If one of the three directories already exists
//! and is not user-only, the store refuses to open. A store is owned by one process at a time.
//!
//! This crate contains no `cfg(windows)`/`cfg(unix)` code (spec §11.1 rule 4); file semantics
//! come from `console_platform::fs`.

mod blob;
mod db;
mod error;
mod migrate;
mod store;

pub use blob::{BlobId, ParseBlobIdError};
pub use error::{Corruption, StoreError};
pub use migrate::{MIGRATIONS, Migration, MigrationReport, migrate, restore_backup};
pub use store::{RecoveryReport, Store};

/// The SQLite binding this crate is built against, re-exported so callers of [`migrate`] use
/// the same `Connection` type.
pub use rusqlite;
