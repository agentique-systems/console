//! Opening SQLite connections the way the store needs them (spec §10.1 "Metadata": WAL).

use std::path::{Path, PathBuf};
use std::time::Duration;

use console_platform::fs::long_path_safe;
use rusqlite::{Connection, OpenFlags};

use crate::StoreError;

/// How long a connection waits for a lock held by another process before giving up.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// Frames of the write-ahead log at which SQLite checkpoints it inside the commit that reached
/// them (`wal_autocheckpoint`, 1,000 by default) *(tunable)*. See [`open_database`].
pub(crate) const WAL_AUTOCHECKPOINT: u32 = 256;

/// Opens the store's read-write connection and configures it.
///
/// # Pragmas, and why
///
/// * `journal_mode = WAL` — required by spec §10.1. Commits append to the write-ahead log, so
///   a crash at any point leaves either the old or the new state, and SQLite replays the log
///   at the next open.
/// * `synchronous = FULL` — every commit is flushed to disk before `COMMIT` returns. In WAL
///   mode the cheaper `NORMAL` keeps the database consistent but may lose the most recent
///   commits on power loss. That is not acceptable here: [`Store::delete_blob`] commits the
///   row deletion and then removes the file, so a deletion that un-happens after a power cut
///   would leave a row pointing to a missing file, which is exactly what spec §10.2 forbids.
/// * `fullfsync = ON` — makes those flushes `F_FULLFSYNC` on macOS, where a plain `fsync` only
///   hands the data to the drive. No effect elsewhere.
/// * `foreign_keys = ON` — off by default in SQLite and set per connection. The schema's
///   references (a pane to its surface, a run to its cell and kernel session, a chunk to its
///   stream) are invariants the database enforces.
/// * `busy_timeout = 2 s` — the only contention is at open, while a previous owner (an old
///   daemon during upgrade, a killed process) lets go. Two seconds covers that; longer would
///   only delay reporting a real conflict as [`StoreError::Busy`].
/// * `locking_mode = EXCLUSIVE` — the connection takes the database lock at open and keeps it
///   until it closes; the operating system releases it if the process dies. This makes the
///   store single-owner, which the startup orphan sweep depends on: a second process could
///   otherwise delete a file that the first has published but not yet recorded. It also lets
///   SQLite keep the WAL index in memory instead of a shared-memory file.
/// * `wal_autocheckpoint = 256` ([`WAL_AUTOCHECKPOINT`]) — SQLite checkpoints the log inside
///   the commit that takes it to that many frames (by default 1,000). The daemon checkpoints it
///   while idle, as a step of its own, once it holds 32 frames
///   ([`Store::checkpoint_if_due`]), but not while a session prints: then this bounds the log,
///   and with it the first idle checkpoint after the output stops, which a job may wait for. A
///   checkpoint's cost grows with the pages it copies: logs of 730–990 frames took 0.1–0.55 s on
///   the reference builder (`docs/progress/bench.md`). A step of indexing starts below 32 frames
///   and writes fewer than the 224 to this threshold, so it contains no checkpoint
///   (`search_tests` checks it).
///
///
/// A database whose schema version is above `supported` is refused with
/// [`StoreError::SchemaTooNew`] before any setting that is stored in the file is changed, so
/// a database from a newer build is left byte-for-byte as it was (spec §10.2).
///
/// [`Store::delete_blob`]: crate::Store::delete_blob
/// [`Store::checkpoint_if_due`]: crate::Store::checkpoint_if_due
pub(crate) fn open_database(db: &Path, supported: u32) -> Result<Connection, StoreError> {
    let path = sqlite_path(db)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let busy = |err| StoreError::busy_or_sqlite(db, err);

    let conn = Connection::open_with_flags(&path, flags).map_err(busy)?;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(busy)?;
    // Must precede the first access to a WAL database for the in-memory WAL index to be used.
    conn.pragma_update(None, "locking_mode", "EXCLUSIVE").map_err(busy)?;
    // Per-connection settings; nothing is written to the file.
    conn.pragma_update(None, "synchronous", "FULL").map_err(busy)?;
    conn.pragma_update(None, "fullfsync", "ON").map_err(busy)?;
    conn.pragma_update(None, "foreign_keys", "ON").map_err(busy)?;
    conn.pragma_update(None, "wal_autocheckpoint", WAL_AUTOCHECKPOINT).map_err(busy)?;

    // The first read takes the lock: a second owner is refused here.
    let found = match schema_version(&conn) {
        Err(StoreError::Sqlite(err)) => return Err(busy(err)),
        other => other?,
    };
    if found > supported {
        return Err(StoreError::SchemaTooNew { found, supported });
    }

    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
        .map_err(busy)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some(format!("journal_mode is {mode}, not WAL")),
        )));
    }
    // Take the write lock as well, and keep it (exclusive locking mode never gives it back).
    conn.execute_batch("BEGIN IMMEDIATE; COMMIT;").map_err(busy)?;
    Ok(conn)
}

/// Opens an existing database file read-only, for verifying and restoring backups.
pub(crate) fn open_read_only(db: &Path) -> Result<Connection, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Ok(Connection::open_with_flags(sqlite_path(db)?, flags)?)
}

/// The form of `path` handed to SQLite: absolute, and `\\?\`-prefixed on Windows so that
/// roots deeper than `MAX_PATH` work (spec §13.4). SQLite's Windows layer is not long-path
/// aware by itself. SQLite takes file names as UTF-8, so the path must be valid Unicode.
pub(crate) fn sqlite_path(path: &Path) -> Result<PathBuf, StoreError> {
    let safe = long_path_safe(path)?;
    if safe.to_str().is_none() {
        return Err(StoreError::NonUnicodePath { path: path.to_path_buf() });
    }
    Ok(safe)
}

/// [`sqlite_path`] as text, for SQL parameters such as `VACUUM INTO ?1`.
pub(crate) fn sqlite_path_text(path: &Path) -> Result<String, StoreError> {
    sqlite_path(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| StoreError::NonUnicodePath { path: path.to_path_buf() })
}

/// Reads `PRAGMA user_version`, the store's schema version (0 for a new database).
pub(crate) fn schema_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    u32::try_from(raw).map_err(|_| StoreError::InvalidSchemaVersion { found: raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pragma<T: rusqlite::types::FromSql>(conn: &Connection, name: &str) -> T {
        conn.pragma_query_value(None, name, |row| row.get(0)).unwrap()
    }

    #[test]
    fn the_connection_has_the_documented_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_database(&dir.path().join("t.db"), 1).unwrap();
        assert_eq!(pragma::<String>(&conn, "journal_mode"), "wal");
        assert_eq!(pragma::<i64>(&conn, "synchronous"), 2, "2 = FULL");
        assert_eq!(pragma::<i64>(&conn, "fullfsync"), 1);
        assert_eq!(pragma::<i64>(&conn, "foreign_keys"), 1);
        assert_eq!(pragma::<i64>(&conn, "busy_timeout"), BUSY_TIMEOUT.as_millis() as i64);
        assert_eq!(pragma::<String>(&conn, "locking_mode"), "exclusive");
        assert_eq!(pragma::<i64>(&conn, "wal_autocheckpoint"), i64::from(WAL_AUTOCHECKPOINT));
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_database(&dir.path().join("t.db"), 1).unwrap();
        conn.execute_batch(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (parent INTEGER NOT NULL REFERENCES parent(id));",
        )
        .unwrap();
        let err = conn.execute("INSERT INTO child (parent) VALUES (7)", []).unwrap_err();
        assert_eq!(err.sqlite_error_code(), Some(rusqlite::ErrorCode::ConstraintViolation));
    }

    #[test]
    fn exclusive_mode_keeps_the_wal_index_out_of_the_file_system() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let conn = open_database(&db, 1).unwrap();
        conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);").unwrap();
        assert!(dir.path().join("t.db-wal").exists(), "commits go to the write-ahead log");
        assert!(!dir.path().join("t.db-shm").exists(), "no shared-memory file is needed");
        drop(conn);
        // The header of a WAL database has file-format versions 2/2 at bytes 18 and 19.
        assert_eq!(std::fs::read(&db).unwrap()[18..20], [2, 2]);
    }

    #[test]
    fn a_second_connection_is_refused_as_busy_until_the_first_closes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let first = open_database(&db, 1).unwrap();
        let err = open_database(&db, 1).unwrap_err();
        assert!(matches!(&err, StoreError::Busy { path } if *path == db), "{err:?}");
        drop(first);
        open_database(&db, 1).unwrap();
    }

    #[test]
    fn a_newer_database_is_refused_before_its_journal_mode_is_touched() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        {
            // A rollback-journal database, as a restored backup would be.
            let raw = Connection::open(&db).unwrap();
            raw.execute_batch("CREATE TABLE t (x); PRAGMA user_version = 5;").unwrap();
        }
        let before = std::fs::read(&db).unwrap();
        let err = open_database(&db, 4).unwrap_err();
        assert!(matches!(err, StoreError::SchemaTooNew { found: 5, supported: 4 }), "{err:?}");
        assert_eq!(std::fs::read(&db).unwrap(), before, "the file must be untouched");
        assert_eq!(before[18..20], [1, 1], "control: it was not a WAL database");
    }

    #[test]
    fn a_negative_schema_version_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        Connection::open(&db).unwrap().execute_batch("PRAGMA user_version = -3;").unwrap();
        let err = open_database(&db, 1).unwrap_err();
        assert!(matches!(err, StoreError::InvalidSchemaVersion { found: -3 }), "{err:?}");
    }
}
