//! Schema migrations with backup, and restore as the downgrade path (spec §10.2).
//!
//! > Schema migrations take a backup copy of the DB first, run in a transaction, and are
//! > tested forward from every released schema version. Downgrade is supported by restoring
//! > the backup, not by reverse migrations.
//!
//! The schema version is SQLite's `PRAGMA user_version`. It lives in the database header, so
//! it changes atomically with the migration's transaction and can be read from a database
//! whose tables this build does not understand.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use console_platform::fs::{
    create_private_dir_all, create_private_file, publish_atomic, remove_file_retrying,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::StoreError;
use crate::db::{self, open_read_only, schema_version, sqlite_path_text};
use crate::error::is_busy;

/// One forward step of the schema (spec §10.2).
///
/// `sql` runs inside the migration transaction, so it must not contain `BEGIN`, `COMMIT`, or
/// `ROLLBACK`. A released migration is never edited; changes go into a new version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    /// Schema version after this step. Versions are 1, 2, 3, … without gaps.
    pub version: u32,
    /// Short name, recorded in `schema_meta` and used in logs and errors.
    pub name: &'static str,
    /// The statements that perform the step.
    pub sql: &'static str,
}

/// Every schema version this build knows, oldest first (spec §10.2).
///
/// * v1 — the notebook store (`schema_v1.sql`): `schema_meta` (one row per applied migration),
///   `blobs` (content-addressed assets), profiles, workspaces, views and their panes, pane
///   drafts, surfaces, documents, cells, runs, kernel session records, and the output streams
///   and chunk index of spec §10.1.
/// * v2 — Console's own command history (`schema_v2.sql`, spec §3.3): every submitted command
///   with its surface, workspace, working directory, times, and outcome, bounded in size.
/// * v3 — the burst number of a background-output cell (`schema_v3.sql`, spec §4.5 rule 2).
/// * v4 — surfaces being deleted, waiting for their kernels' end (`schema_v4.sql`, spec §3.10).
/// * v5 — output budgets (`schema_v5.sql`, spec §10.3): the chunk-file bytes each stream,
///   document, and the whole store hold, kept by triggers, and the kept mark of pinned and
///   bookmarked output.
/// * v6 — the search index of output (`schema_v6.sql`, spec §3.8, §10.5, F-019): one row per
///   published batch of lines, removed with its chunk, and a full-text index of their folded
///   text; output stored before it is indexed afterwards, a few chunks at a time.
/// * v7 — client protocol 2.3 state (`schema_v7.sql`): run marks outside the run's body (a
///   finished run's one change), why output was removed, run batches, workspace settings, and
///   the default profile.
/// * v8 — typed output items and their assets (`schema_v8.sql`, spec §9.1, §10.1): items with
///   their descriptor and content, assets recorded once complete with their content-addressed
///   blob, and the blobs an asset's removal may leave unreferenced.
pub const MIGRATIONS: &[Migration] = &[
    Migration { version: 1, name: "notebook_store", sql: include_str!("schema_v1.sql") },
    Migration { version: 2, name: "history_and_operations", sql: include_str!("schema_v2.sql") },
    Migration { version: 3, name: "output_bursts", sql: include_str!("schema_v3.sql") },
    Migration { version: 4, name: "surface_deletions", sql: include_str!("schema_v4.sql") },
    Migration { version: 5, name: "output_budgets", sql: include_str!("schema_v5.sql") },
    Migration { version: 6, name: "output_search", sql: include_str!("schema_v6.sql") },
    Migration { version: 7, name: "client_2_3", sql: include_str!("schema_v7.sql") },
    Migration { version: 8, name: "output_items", sql: include_str!("schema_v8.sql") },
];

/// What [`migrate`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// Schema version before the call.
    pub from: u32,
    /// Schema version after the call.
    pub to: u32,
    /// The backup taken before migrating. `None` when nothing was pending, or when the
    /// database was new and empty and so had nothing to back up.
    pub backup: Option<PathBuf>,
}

/// Brings the database to the newest version in `migrations` (spec §10.2).
///
/// 1. Reads the current version. A version newer than this build knows is refused with
///    [`StoreError::SchemaTooNew`] before anything is written: there are no reverse
///    migrations, the way back is [`restore_backup`].
/// 2. If migrations are pending and the database is not empty, empties its search index (which
///    is rebuilt from the chunk files afterwards), then writes a consistent copy to
///    `backups/console-v<current>-<UTC time>.db` with `VACUUM INTO`, checks that the copy
///    opens and passes `PRAGMA quick_check`, and publishes it atomically. A raw file copy is
///    never used: the live database has part of its content in the write-ahead log.
/// 3. Applies all pending migrations in a single transaction, records each in `schema_meta`,
///    sets the version, and checks foreign keys. Any failure rolls the whole transaction
///    back, leaving the database at its previous version.
///
/// Calling it again when nothing is pending changes nothing and creates no backup.
pub fn migrate(
    conn: &mut Connection,
    backups: &Path,
    migrations: &[Migration],
) -> Result<MigrationReport, StoreError> {
    validate(migrations)?;
    let supported = migrations.last().map_or(0, |last| last.version);
    let from = schema_version(conn)?;
    if from > supported {
        return Err(StoreError::SchemaTooNew { found: from, supported });
    }
    if from == supported {
        return Ok(MigrationReport { from, to: from, backup: None });
    }

    let backup = if from == 0 && is_empty(conn)? {
        None
    } else {
        // The search index is rebuilt from the chunk files: the backup does not carry it, and
        // the store indexes its output again afterwards, while it is idle (`crate::search`).
        crate::search::empty_index(conn)?;
        Some(backup_database(conn, backups, from)?)
    };

    // `validate` guarantees that `migrations[n].version == n + 1`.
    let pending = &migrations[from as usize..];
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for migration in pending {
        apply(&tx, migration).map_err(|source| StoreError::Migration {
            version: migration.version,
            name: migration.name,
            source,
        })?;
    }
    tx.pragma_update(None, "user_version", supported)?;
    verify_foreign_keys(&tx, supported)?;
    tx.commit()?;

    let to = schema_version(conn)?;
    if to != supported {
        return Err(StoreError::MigrationVerification {
            version: supported,
            reason: format!("schema version reads back as {to}"),
        });
    }
    tracing::info!(from, to, backup = ?backup, "database schema migrated");
    Ok(MigrationReport { from, to, backup })
}

/// Replaces the database at `db` with the backup at `backup` (spec §10.2: "Downgrade is
/// supported by restoring the backup").
///
/// No connection may be open on `db`; an open [`Store`](crate::Store) is detected and refused
/// with [`StoreError::Busy`]. The backup is checked first and is left untouched. The
/// replacement is published atomically, so a crash leaves either the old database or the
/// restored one.
///
/// Blobs written after the backup was taken have no row in the restored database and are
/// removed as orphans by the next [`Store::open`](crate::Store::open). Blobs deleted after
/// the backup was taken cannot come back: their rows are restored without their files, which
/// `Store::open` reports in [`RecoveryReport::missing`](crate::RecoveryReport::missing).
pub fn restore_backup(db: &Path, backup: &Path) -> Result<(), StoreError> {
    // Reject paths SQLite cannot take before anything is created or removed.
    db::sqlite_path(db)?;
    let source = open_backup(backup)?;
    ensure_unused(db)?;

    let mut temp_name = db.file_name().unwrap_or_default().to_os_string();
    temp_name.push(".restore.tmp");
    let temp = db.with_file_name(temp_name);
    let result = write_restored(&source, backup, &temp, db);
    if result.is_err() {
        // Best effort; the original error is the one worth reporting.
        let _ = remove_file_retrying(&temp);
    } else {
        tracing::info!(backup = %backup.display(), "database restored from backup");
    }
    result
}

fn write_restored(
    source: &Connection,
    backup: &Path,
    temp: &Path,
    db: &Path,
) -> Result<(), StoreError> {
    let target = sqlite_path_text(temp)?;
    remove_file_retrying(temp)?;
    // An empty user-only file: `VACUUM INTO` accepts an existing file if it is empty.
    drop(create_private_file(temp)?);
    source.execute("VACUUM INTO ?1", [target]).map_err(|err| bad_backup(backup, &err))?;
    // The write-ahead log of the database being replaced must not survive: SQLite would
    // replay it into the restored file.
    remove_file_retrying(&sidecar(db, "-wal"))?;
    remove_file_retrying(&sidecar(db, "-shm"))?;
    publish_atomic(temp, db)?;
    Ok(())
}

/// Checks that versions are exactly 1, 2, 3, ….
fn validate(migrations: &[Migration]) -> Result<(), StoreError> {
    for (index, migration) in migrations.iter().enumerate() {
        let expected = index as u32 + 1;
        if migration.version != expected {
            return Err(StoreError::InvalidMigrations {
                reason: format!(
                    "migration {:?} at position {index} has version {}, expected {expected}",
                    migration.name, migration.version
                ),
            });
        }
    }
    Ok(())
}

/// Whether the database has no schema objects at all.
fn is_empty(conn: &Connection) -> Result<bool, StoreError> {
    let objects: i64 =
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
    Ok(objects == 0)
}

fn apply(tx: &Connection, migration: &Migration) -> rusqlite::Result<()> {
    tx.execute_batch(migration.sql)?;
    tx.execute(
        "INSERT INTO schema_meta (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
        (migration.version, migration.name, unix_millis()),
    )?;
    Ok(())
}

fn verify_foreign_keys(tx: &Connection, version: u32) -> Result<(), StoreError> {
    let mut statement = tx.prepare("PRAGMA foreign_key_check")?;
    let mut rows = statement.query([])?;
    if let Some(row) = rows.next()? {
        let table: String = row.get(0)?;
        return Err(StoreError::MigrationVerification {
            version,
            reason: format!("foreign key violation in table {table}"),
        });
    }
    Ok(())
}

/// Writes a verified copy of the database to `backups/console-v<version>-<UTC time>.db`.
fn backup_database(conn: &Connection, backups: &Path, version: u32) -> Result<PathBuf, StoreError> {
    // Reject a path SQLite cannot take before the directory is created.
    db::sqlite_path(backups)?;
    create_private_dir_all(backups)?;
    let stamp = utc_stamp(SystemTime::now());
    let mut attempt = 0u32;
    let dest = loop {
        // Two backups of the same version in the same second get a numeric suffix.
        let suffix = if attempt == 0 { String::new() } else { format!("-{attempt}") };
        let candidate = backups.join(format!("console-v{version}-{stamp}{suffix}.db"));
        if !candidate.exists() {
            break candidate;
        }
        attempt += 1;
    };
    let mut temp_name = dest.file_name().unwrap_or_default().to_os_string();
    temp_name.push(".tmp");
    let temp = dest.with_file_name(temp_name);

    match write_backup(conn, &temp, &dest, version) {
        Ok(()) => Ok(dest),
        Err(err) => {
            // Best effort; the original error is the one worth reporting.
            let _ = remove_file_retrying(&temp);
            Err(err)
        }
    }
}

fn write_backup(
    conn: &Connection,
    temp: &Path,
    dest: &Path,
    version: u32,
) -> Result<(), StoreError> {
    let target = sqlite_path_text(temp)?;
    remove_file_retrying(temp)?;
    // An empty user-only file (spec §10.5); `VACUUM INTO` fills it.
    drop(create_private_file(temp)?);
    conn.execute("VACUUM INTO ?1", [target])?;
    verify_backup(temp, version)?;
    publish_atomic(temp, dest)?;
    Ok(())
}

/// Checks that the copy at `path` is a healthy database at `version`.
fn verify_backup(path: &Path, version: u32) -> Result<(), StoreError> {
    let copy = open_backup(path)?;
    let found = schema_version(&copy)?;
    if found != version {
        return Err(StoreError::BadBackup {
            path: path.to_path_buf(),
            reason: format!("schema version is {found}, expected {version}"),
        });
    }
    Ok(())
}

/// Opens a backup read-only and runs `PRAGMA quick_check` on it.
fn open_backup(path: &Path) -> Result<Connection, StoreError> {
    if !path.is_file() {
        return Err(StoreError::BadBackup {
            path: path.to_path_buf(),
            reason: "file not found".to_owned(),
        });
    }
    let conn = open_read_only(path)?;
    let verdict: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|err| bad_backup(path, &err))?;
    if verdict != "ok" {
        return Err(StoreError::BadBackup { path: path.to_path_buf(), reason: verdict });
    }
    Ok(conn)
}

fn bad_backup(path: &Path, err: &rusqlite::Error) -> StoreError {
    StoreError::BadBackup { path: path.to_path_buf(), reason: err.to_string() }
}

/// Refuses to continue while another connection holds the database at `db`.
fn ensure_unused(db: &Path) -> Result<(), StoreError> {
    if !db.exists() {
        return Ok(());
    }
    let path = db::sqlite_path(db)?;
    let probe = || -> rusqlite::Result<()> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        // Answer at once: rusqlite's default is to wait five seconds for a lock.
        conn.busy_timeout(Duration::ZERO)?;
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        conn.execute_batch("BEGIN EXCLUSIVE; ROLLBACK;")
    };
    match probe() {
        Err(err) if is_busy(&err) => Err(StoreError::Busy { path: db.to_path_buf() }),
        // Any other failure (a corrupt database, for instance) is a reason to restore, not
        // a reason to refuse.
        Ok(()) | Err(_) => Ok(()),
    }
}

/// `<db><suffix>`, for SQLite's `-wal` and `-shm` companions.
fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    db.with_file_name(name)
}

pub(crate) fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
}

/// `YYYYMMDDTHHMMSSZ` in UTC, for backup file names.
fn utc_stamp(time: SystemTime) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Converts days since 1970-01-01 to a proleptic Gregorian (year, month, day).
///
/// Howard Hinnant's `civil_from_days`, restricted to dates on or after the epoch.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let shifted = days + 719_468; // days since 0000-03-01
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153; // 0 = March
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(seconds: u64) -> String {
        utc_stamp(UNIX_EPOCH + Duration::from_secs(seconds))
    }

    #[test]
    fn utc_stamp_matches_known_instants() {
        assert_eq!(stamp(0), "19700101T000000Z");
        assert_eq!(stamp(951_782_400), "20000229T000000Z"); // leap day in a century year
        assert_eq!(stamp(951_868_799), "20000229T235959Z");
        assert_eq!(stamp(951_868_800), "20000301T000000Z");
        assert_eq!(stamp(1_700_000_000), "20231114T221320Z");
        assert_eq!(stamp(1_709_164_800), "20240229T000000Z");
        assert_eq!(stamp(4_102_444_799), "20991231T235959Z");
        assert_eq!(stamp(4_107_542_400), "21000301T000000Z"); // 2100 is not a leap year
    }

    #[test]
    fn utc_stamps_sort_chronologically() {
        let mut previous = stamp(0);
        for step in 1..2_000u64 {
            let next = stamp(step * 1_234_567);
            assert!(next > previous, "{next} should sort after {previous}");
            previous = next;
        }
    }

    #[test]
    fn migration_list_is_contiguous_from_one() {
        validate(MIGRATIONS).unwrap();
        assert_eq!(MIGRATIONS[0].version, 1);
        let gap = [MIGRATIONS[0], Migration { version: 3, name: "gap", sql: "" }];
        assert!(matches!(validate(&gap), Err(StoreError::InvalidMigrations { .. })));
        let zero = [Migration { version: 0, name: "zero", sql: "" }];
        assert!(matches!(validate(&zero), Err(StoreError::InvalidMigrations { .. })));
        validate(&[]).unwrap();
    }

    #[test]
    fn sidecar_appends_to_the_file_name() {
        assert_eq!(
            sidecar(Path::new("root").join("console.db").as_path(), "-wal"),
            Path::new("root").join("console.db-wal")
        );
    }
}
