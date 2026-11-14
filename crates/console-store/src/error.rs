//! Errors of the durable store (spec §10).

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use console_platform::fs::FsError;

use crate::BlobId;

/// Everything that can go wrong in the store (spec §10.1, §10.2).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// SQLite reported an error.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// An atomic publish, private create, or retried delete failed (spec §10.1).
    #[error(transparent)]
    Fs(#[from] FsError),

    /// A plain file operation failed.
    #[error("{op} failed for {}: {source}", .path.display())]
    Io {
        /// What was attempted.
        op: &'static str,
        /// The file or directory involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },

    /// SQLite takes file names as UTF-8, so the store root must be valid Unicode.
    #[error("store path is not valid Unicode: {}", .path.display())]
    NonUnicodePath {
        /// The offending path.
        path: PathBuf,
    },

    /// The store root is inside a WSL2 distribution. The store always lives on the host file
    /// system and is never accessed over `\\wsl.localhost` (spec §10.1).
    #[error("the store cannot live inside a WSL distribution: {}", .path.display())]
    WslLocation {
        /// The rejected root.
        path: PathBuf,
    },

    /// One of the store's own directories (`db/`, `blobs/`, `blobs/tmp/`, `backups/`) already
    /// exists and is accessible to someone other than the current user. The store neither
    /// repairs nor uses such a directory (spec §10.4); nothing was created inside it.
    #[error("{} already exists and is not private to the current user", .path.display())]
    NotPrivate {
        /// The directory that was refused.
        path: PathBuf,
    },

    /// Another process (or another `Store` in this one) has the database open. A store has
    /// exactly one owner so that startup orphan collection cannot race a writer.
    #[error("the store database {} is in use by another process", .path.display())]
    Busy {
        /// The database file.
        path: PathBuf,
    },

    /// The database was written by a newer build. Nothing was modified; restore a backup with
    /// [`restore_backup`](crate::restore_backup) or run the newer build (spec §10.2: no
    /// reverse migrations).
    #[error(
        "database schema version {found} is newer than this build supports ({supported}); \
         restore a backup or use a newer Console"
    )]
    SchemaTooNew {
        /// `user_version` found in the database.
        found: u32,
        /// Highest version this build can migrate to.
        supported: u32,
    },

    /// The database carries a schema version no build of Console writes.
    #[error("database schema version {found} is not a Console schema version")]
    InvalidSchemaVersion {
        /// The raw `user_version`.
        found: i64,
    },

    /// The migration list itself is malformed (versions must be 1, 2, 3, … without gaps).
    #[error("invalid migration list: {reason}")]
    InvalidMigrations {
        /// What is wrong with it.
        reason: String,
    },

    /// A migration failed. The transaction was rolled back and the database is unchanged at
    /// its previous version (spec §10.2).
    #[error("migration {version} ({name}) failed and was rolled back: {source}")]
    Migration {
        /// Version of the failing migration.
        version: u32,
        /// Its name.
        name: &'static str,
        /// The SQLite error.
        #[source]
        source: rusqlite::Error,
    },

    /// The migrated schema failed verification. The transaction was rolled back.
    #[error("migration to version {version} failed verification and was rolled back: {reason}")]
    MigrationVerification {
        /// The version being migrated to.
        version: u32,
        /// What the check found.
        reason: String,
    },

    /// A backup file is missing, unreadable, or not the database it should be (spec §10.2).
    #[error("backup {} is not usable: {reason}", .path.display())]
    BadBackup {
        /// The backup file.
        path: PathBuf,
        /// What is wrong with it.
        reason: String,
    },

    /// A row exists but its file does not. The store never produces this state (spec §10.1);
    /// it means something outside the store removed the file, or a backup was restored that
    /// predates a deletion.
    #[error("blob {id} is recorded but its file is missing")]
    BlobMissing {
        /// The affected blob.
        id: BlobId,
    },

    /// The file of a blob does not match its row.
    #[error("blob {id} is corrupt: {reason}")]
    BlobCorrupt {
        /// The affected blob.
        id: BlobId,
        /// How it differs.
        reason: Corruption,
    },

    /// A test-only injected crash.
    #[cfg(test)]
    #[error("failpoint {0:?}")]
    Failpoint(crate::store::Failpoint),
}

/// How a blob file differs from what its row promises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Corruption {
    /// The file has the wrong length.
    Length {
        /// Size recorded in the database.
        expected: u64,
        /// Size found on disk.
        actual: u64,
    },
    /// The length is right but the content does not hash to the blob's id.
    Hash,
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Corruption::Length { expected, actual } => {
                write!(f, "expected {expected} bytes, found {actual}")
            }
            Corruption::Hash => f.write_str("content does not match its SHA-256 id"),
        }
    }
}

impl StoreError {
    pub(crate) fn io(op: &'static str, path: &Path, source: io::Error) -> Self {
        StoreError::Io { op, path: path.to_path_buf(), source }
    }

    /// Maps SQLite's "database is locked" answers to [`StoreError::Busy`] for `db`.
    pub(crate) fn busy_or_sqlite(db: &Path, err: rusqlite::Error) -> Self {
        if is_busy(&err) { StoreError::Busy { path: db.to_path_buf() } } else { err.into() }
    }
}

/// Whether `err` is `SQLITE_BUSY` or `SQLITE_LOCKED`.
pub(crate) fn is_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}
