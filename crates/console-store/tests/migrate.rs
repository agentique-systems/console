//! Schema migration, backup, and restore (spec §10.2, §15.1 "Storage: ... migration from
//! every released schema").
//!
//! The forward tests extend the released list with two test-only versions after the newest
//! released one ([`NEXT`], [`AFTER_NEXT`]); `every_released_version_migrates_to_the_same_schema`
//! runs over the released list itself, so it covers every real upgrade.

mod common;

use std::path::PathBuf;

use anyhow::Result;
use common::{assert_files_match_rows, db_path, files_under};
use console_platform::fs::is_private;
use console_store::rusqlite::{Connection, params};
use console_store::{
    BlobId, MIGRATIONS, Migration, RecoveryReport, Store, StoreError, migrate, restore_backup,
};

/// The newest released schema version: what [`Store::open`] migrates to.
const RELEASED: u32 = MIGRATIONS.len() as u32;

/// The version of the test-only migration that adds the `notes` table.
const NOTES_VERSION: u32 = RELEASED + 1;

/// Test-only migration after the newest released one: a new table that references `blobs`,
/// and a new column on `blobs`.
const NEXT: Migration = Migration {
    version: NOTES_VERSION,
    name: "test_notes",
    sql: "CREATE TABLE notes (
              id      INTEGER PRIMARY KEY,
              blob_id BLOB REFERENCES blobs(id),
              body    TEXT NOT NULL
          ) STRICT;
          ALTER TABLE blobs ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;",
};

/// Test-only migration after [`NEXT`]: an index, and a data change.
const AFTER_NEXT: Migration = Migration {
    version: NOTES_VERSION + 1,
    name: "test_notes_index",
    sql: "CREATE INDEX notes_by_blob ON notes(blob_id);
          UPDATE blobs SET pinned = 1;",
};

/// The released list and [`NEXT`]: what a newer build would migrate to.
fn newer() -> Vec<Migration> {
    let mut list = MIGRATIONS.to_vec();
    list.push(NEXT);
    list
}

/// The released list, [`NEXT`], and [`AFTER_NEXT`].
fn extended() -> Vec<Migration> {
    let mut list = newer();
    list.push(AFTER_NEXT);
    list
}

struct Fixture {
    _dir: tempfile::TempDir,
    db: PathBuf,
    backups: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("console.db");
    let backups = dir.path().join("backups");
    Fixture { _dir: dir, db, backups }
}

fn user_version(conn: &Connection) -> u32 {
    conn.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap()
}

/// Names and SQL of every schema object, for comparing two databases' schemas.
fn schema_of(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn applied(conn: &Connection) -> Vec<(u32, String)> {
    conn.prepare("SELECT version, name FROM schema_meta ORDER BY version")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row("SELECT count(*) FROM sqlite_master WHERE name = ?1", [name], |row| {
        row.get::<_, i64>(0)
    })
    .unwrap()
        > 0
}

const BLOB_A: [u8; 32] = [0xAA; 32];

/// Inserts rows that only exist at `version`, to check they survive later migrations.
fn insert_fixture_rows(conn: &Connection, version: u32) {
    if version >= 1 {
        conn.execute("INSERT INTO blobs (id, size, created_at_ms) VALUES (?1, 123, 456)", [BLOB_A])
            .unwrap();
    }
    if version >= NOTES_VERSION {
        conn.execute(
            "INSERT INTO notes (blob_id, body) VALUES (?1, 'written with notes')",
            [BLOB_A],
        )
        .unwrap();
    }
}

fn assert_fixture_rows(conn: &Connection, version: u32) {
    if version >= 1 {
        let (size, created): (i64, i64) = conn
            .query_row("SELECT size, created_at_ms FROM blobs WHERE id = ?1", [BLOB_A], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!((size, created), (123, 456), "the v1 row must survive");
    }
    if version >= NOTES_VERSION {
        let body: String = conn
            .query_row("SELECT body FROM notes WHERE blob_id = ?1", [BLOB_A], |row| row.get(0))
            .unwrap();
        assert_eq!(body, "written with notes", "the notes row must survive");
    }
}

// --- forward from every prior version (spec §10.2) -----------------------------------------

#[test]
fn every_prior_version_migrates_forward_with_its_data_and_a_backup() -> Result<()> {
    let all = extended();
    let latest = all.len() as u32;

    let fresh = fixture();
    let mut fresh_conn = Connection::open(&fresh.db)?;
    migrate(&mut fresh_conn, &fresh.backups, &all)?;
    let fresh_schema = schema_of(&fresh_conn);

    for start in 0..latest {
        let fx = fixture();
        let mut conn = Connection::open(&fx.db)?;
        let built = migrate(&mut conn, &fx.backups, &all[..start as usize])?;
        assert_eq!((built.from, built.to), (0, start));
        assert_eq!(user_version(&conn), start);
        insert_fixture_rows(&conn, start);

        let report = migrate(&mut conn, &fx.backups, &all)?;

        assert_eq!((report.from, report.to), (start, latest), "from v{start}");
        assert_eq!(user_version(&conn), latest);
        assert_eq!(schema_of(&conn), fresh_schema, "from v{start}: schema differs from fresh");
        assert_fixture_rows(&conn, start);
        let names: Vec<(u32, String)> =
            all.iter().map(|m| (m.version, m.name.to_owned())).collect();
        assert_eq!(applied(&conn), names, "from v{start}: schema_meta lists every migration");
        if start >= 1 {
            let pinned: i64 =
                conn.query_row("SELECT pinned FROM blobs WHERE id = ?1", [BLOB_A], |r| r.get(0))?;
            assert_eq!(pinned, 1, "from v{start}: AFTER_NEXT's data change was applied");
        }

        // The backup is the database as it was before: same version, same rows, old schema.
        if start == 0 {
            assert_eq!(report.backup, None, "an empty database is not backed up");
            assert!(!fx.backups.exists() || files_under(&fx.backups).is_empty());
        } else {
            let backup = report.backup.clone().expect("a backup is taken before migrating");
            assert_eq!(
                files_under(&fx.backups),
                std::slice::from_ref(&backup),
                "exactly one backup"
            );
            let name = backup.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with(&format!("console-v{start}-")), "{name}");
            assert!(name.ends_with("Z.db"), "{name}");
            assert!(is_private(&backup)?, "backups are user-only (spec §10.5)");

            let old = Connection::open(&backup)?;
            assert_eq!(user_version(&old), start);
            assert_fixture_rows(&old, start);
            assert_eq!(table_exists(&old, "notes"), start >= NOTES_VERSION);
            assert_eq!(applied(&old).len() as u32, start);
        }
    }
    Ok(())
}

/// Schema v8 (`schema_v8.sql`, spec §10.2): a database of schema v7, made by the migrations up
/// to v7, with a surface, its document, and a live kernel session, migrates to v8 with a backup.
/// Its rows survive, the new tables start empty and take rows that refer to the old ones, and the
/// new trigger acts on an old row: the session's end takes its unclaimed asset and its upload.
#[test]
fn a_v7_database_migrates_to_v8_and_its_rows_work_with_the_new_tables() -> Result<()> {
    let up_to_v7 = MIGRATIONS.iter().position(|m| m.version == 8).expect("v8 is released");
    let fx = fixture();
    let mut conn = Connection::open(&fx.db)?;
    migrate(&mut conn, &fx.backups, &MIGRATIONS[..up_to_v7])?;
    assert_eq!(user_version(&conn), 7);
    let (profile, surface, document, kernel) = ([1u8; 16], [2u8; 16], [3u8; 16], [4u8; 16]);
    conn.execute("INSERT INTO profiles (id, body) VALUES (?1, x'00')", [profile])?;
    conn.execute(
        "INSERT INTO surfaces (id, document, profile, kernel, revision, body) \
         VALUES (?1, ?2, ?3, NULL, 1, x'00')",
        [surface, document, profile],
    )?;
    conn.execute(
        "INSERT INTO documents (id, surface, seq) VALUES (?1, ?2, 0)",
        [document, surface],
    )?;
    conn.execute(
        "INSERT INTO kernel_sessions (id, surface, live, runs_started, started_at_ms, body) \
         VALUES (?1, ?2, 1, 0, 5, x'00')",
        [kernel, surface],
    )?;

    let report = migrate(&mut conn, &fx.backups, MIGRATIONS)?;
    assert_eq!((report.from, report.to), (7, 8));
    assert!(report.backup.is_some(), "the v7 database is backed up first");
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0)).unwrap()
    };
    for table in ["items", "assets", "asset_uploads", "blob_garbage"] {
        assert!(table_exists(&conn, table), "{table}");
        assert_eq!(count(table), 0, "{table} starts empty");
    }
    assert_eq!((count("documents"), count("kernel_sessions")), (1, 1), "the v7 rows survive");

    conn.execute("INSERT INTO blobs (id, size, created_at_ms) VALUES (?1, 3, 1)", [BLOB_A])?;
    conn.execute(
        "INSERT INTO assets (id, kernel_session, document, item, blob, media_type, size, \
         created_at_ms) VALUES (?1, ?2, ?3, NULL, ?4, 'image/png', 3, 1)",
        params![[5u8; 16], kernel, document, BLOB_A],
    )?;
    conn.execute(
        "INSERT INTO asset_uploads (id, kernel_session, document, media_type, size, received) \
         VALUES (?1, ?2, ?3, 'image/png', 10, 4)",
        params![[6u8; 16], kernel, document],
    )?;
    conn.execute("UPDATE kernel_sessions SET live = 0, ended_at_ms = 9 WHERE id = ?1", [kernel])?;
    assert_eq!((count("assets"), count("asset_uploads")), (0, 0), "gone with the session's end");
    assert_eq!(count("blob_garbage"), 1, "its blob is collected at the store's next commit");
    Ok(())
}

#[test]
fn every_released_version_migrates_to_the_same_schema_as_a_fresh_database() -> Result<()> {
    let latest = MIGRATIONS.len() as u32;
    let fresh = fixture();
    let mut fresh_conn = Connection::open(&fresh.db)?;
    migrate(&mut fresh_conn, &fresh.backups, MIGRATIONS)?;
    let fresh_schema = schema_of(&fresh_conn);
    assert!(!fresh_schema.is_empty());

    for start in 0..latest {
        let fx = fixture();
        let mut conn = Connection::open(&fx.db)?;
        migrate(&mut conn, &fx.backups, &MIGRATIONS[..start as usize])?;
        let report = migrate(&mut conn, &fx.backups, MIGRATIONS)?;
        assert_eq!((report.from, report.to), (start, latest));
        assert_eq!(schema_of(&conn), fresh_schema, "from v{start}");
    }
    Ok(())
}

/// Forward migration and restore through the real store: a store written by this build is migrated
/// by a "newer build", this build then refuses it untouched, and restoring the backup brings
/// back a store this build opens, with its blobs.
#[test]
fn a_newer_database_is_refused_untouched_and_the_backup_reopens_at_the_released_version()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let kept = store.put_blob(b"written before the upgrade")?;
    drop(store);

    // The newer build upgrades and stores another blob.
    let backup = {
        let mut conn = Connection::open(db_path(&root))?;
        let report = migrate(&mut conn, &root.join("backups"), &newer())?;
        assert_eq!((report.from, report.to), (RELEASED, NOTES_VERSION));
        conn.execute("INSERT INTO notes (body) VALUES ('only the newer build knows notes')", [])?;
        report.backup.expect("upgrading a non-empty database takes a backup")
    };
    assert_eq!(files_under(&root.join("backups")), std::slice::from_ref(&backup));

    // This build refuses it, with a typed error, without changing a byte or adding a backup.
    let before = std::fs::read(db_path(&root))?;
    for _ in 0..2 {
        let err = Store::open(&root).unwrap_err();
        assert!(
            matches!(err, StoreError::SchemaTooNew { found: NOTES_VERSION, supported: RELEASED }),
            "{err:?}"
        );
        assert!(err.to_string().contains("restore a backup"), "{err}");
    }
    assert_eq!(std::fs::read(db_path(&root))?, before, "a refused database must not be modified");
    assert_eq!(files_under(&root.join("backups")), std::slice::from_ref(&backup));
    assert_eq!(std::fs::read(common::blob_file(&root, &kept))?, b"written before the upgrade");

    // The downgrade path.
    let backup_bytes = std::fs::read(&backup)?;
    restore_backup(&db_path(&root), &backup)?;
    assert_eq!(std::fs::read(&backup)?, backup_bytes, "restoring must not alter the backup");
    assert!(is_private(&db_path(&root))?);

    let store = Store::open(&root)?;
    assert_eq!(store.schema_version()?, RELEASED);
    assert_eq!(*store.recovery(), RecoveryReport::default());
    assert_eq!(store.get_blob(&kept)?.as_deref(), Some(&b"written before the upgrade"[..]));
    drop(store);
    assert!(!table_exists(&Connection::open(db_path(&root))?, "notes"));
    assert_eq!(assert_files_match_rows(&root).len(), 1);
    Ok(())
}

#[test]
fn migrate_refuses_a_newer_database_without_writing_anything() -> Result<()> {
    let fx = fixture();
    let all = extended();
    let mut conn = Connection::open(&fx.db)?;
    migrate(&mut conn, &fx.backups, &all)?;
    let latest = all.len() as u32;
    insert_fixture_rows(&conn, latest);
    drop(conn);
    let before = std::fs::read(&fx.db)?;

    let mut conn = Connection::open(&fx.db)?;
    let err = migrate(&mut conn, &fx.backups, MIGRATIONS).unwrap_err();
    assert!(
        matches!(err, StoreError::SchemaTooNew { found, supported: RELEASED } if found == latest),
        "{err:?}"
    );
    assert_eq!(user_version(&conn), latest);
    drop(conn);

    assert_eq!(std::fs::read(&fx.db)?, before);
    assert!(!fx.backups.exists(), "refusing must not even create the backup directory");
    Ok(())
}

// --- a failing migration rolls back completely (spec §10.2) ------------------------------

#[test]
fn a_failing_migration_rolls_back_everything_and_the_store_still_opens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let kept = store.put_blob(b"must survive a failed upgrade")?;
    drop(store);

    // NEXT succeeds, the one after it fails half-way: after creating a table and changing data.
    let broken = Migration {
        version: NOTES_VERSION + 1,
        name: "test_broken",
        sql: "CREATE TABLE half_done (x INTEGER);
              UPDATE blobs SET size = size + 1;
              INSERT INTO no_such_table VALUES (1);",
    };
    let mut list = newer();
    list.push(broken);
    let mut conn = Connection::open(db_path(&root))?;
    let schema_before = schema_of(&conn);

    let err = migrate(&mut conn, &root.join("backups"), &list).unwrap_err();

    assert!(
        matches!(&err, StoreError::Migration { version, name: "test_broken", .. }
            if *version == NOTES_VERSION + 1),
        "{err:?}"
    );
    assert!(err.to_string().contains("no_such_table"), "{err}");
    assert!(conn.is_autocommit(), "no transaction is left open");
    assert_eq!(user_version(&conn), RELEASED, "the database stays at the old version");
    assert_eq!(schema_of(&conn), schema_before, "NEXT's tables must be rolled back as well");
    assert!(!table_exists(&conn, "notes") && !table_exists(&conn, "half_done"));
    assert_eq!(applied(&conn).len() as u32, RELEASED);
    let size: i64 = conn.query_row("SELECT size FROM blobs", [], |row| row.get(0))?;
    assert_eq!(size, b"must survive a failed upgrade".len() as i64, "the data change is undone");
    drop(conn);

    // A backup of the old state exists even though the migration failed.
    let backups = files_under(&root.join("backups"));
    assert_eq!(backups.len(), 1);
    assert_eq!(user_version(&Connection::open(&backups[0])?), RELEASED);

    let store = Store::open(&root)?;
    assert_eq!(store.schema_version()?, RELEASED);
    assert_eq!(store.get_blob(&kept)?.as_deref(), Some(&b"must survive a failed upgrade"[..]));
    Ok(())
}

#[test]
fn a_migration_that_breaks_a_foreign_key_fails_verification_and_rolls_back() -> Result<()> {
    let fx = fixture();
    let mut conn = Connection::open(&fx.db)?;
    migrate(&mut conn, &fx.backups, MIGRATIONS)?;
    // With enforcement switched off on this connection (as a migration that rebuilds tables
    // has to do), the bad row is only caught by the check `migrate` runs before committing.
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let dangling = Migration {
        version: NOTES_VERSION,
        name: "test_dangling_reference",
        sql: "CREATE TABLE refs (blob_id BLOB NOT NULL REFERENCES blobs(id));
              INSERT INTO refs VALUES (x'00');",
    };
    let mut list = MIGRATIONS.to_vec();
    list.push(dangling);

    let err = migrate(&mut conn, &fx.backups, &list).unwrap_err();

    assert!(
        matches!(&err, StoreError::MigrationVerification { version: NOTES_VERSION, .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("refs"), "{err}");
    assert_eq!(user_version(&conn), RELEASED);
    assert!(!table_exists(&conn, "refs"));
    Ok(())
}

// --- migrate: no-ops, validation, backups ------------------------------------------------

#[test]
fn migrating_an_up_to_date_database_changes_nothing() -> Result<()> {
    let fx = fixture();
    let all = extended();
    let mut conn = Connection::open(&fx.db)?;
    migrate(&mut conn, &fx.backups, &all[..1])?;
    insert_fixture_rows(&conn, 1);
    migrate(&mut conn, &fx.backups, &all)?;
    let backups = files_under(&fx.backups);
    assert_eq!(backups.len(), 1);

    let latest = all.len() as u32;
    for _ in 0..3 {
        let report = migrate(&mut conn, &fx.backups, &all)?;
        assert_eq!((report.from, report.to, report.backup), (latest, latest, None));
    }
    assert_eq!(files_under(&fx.backups), backups, "no further backups");
    assert_eq!(applied(&conn).len() as u32, latest);
    Ok(())
}

#[test]
fn a_malformed_migration_list_is_rejected_before_touching_the_database() -> Result<()> {
    let fx = fixture();
    let mut conn = Connection::open(&fx.db)?;
    let mut gap = MIGRATIONS.to_vec();
    gap.push(AFTER_NEXT);
    let err = migrate(&mut conn, &fx.backups, &gap).unwrap_err();
    assert!(matches!(err, StoreError::InvalidMigrations { .. }), "{err:?}");
    let reordered = [NEXT, MIGRATIONS[0]];
    let err = migrate(&mut conn, &fx.backups, &reordered).unwrap_err();
    assert!(matches!(err, StoreError::InvalidMigrations { .. }), "{err:?}");
    assert_eq!(user_version(&conn), 0);
    assert!(schema_of(&conn).is_empty());
    Ok(())
}

#[test]
fn backups_taken_in_the_same_second_get_distinct_names_and_leave_no_temp_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let backups = dir.path().join("backups");
    let all = extended();
    let mut taken = Vec::new();
    for n in 0..3 {
        let mut conn = Connection::open(dir.path().join(format!("db{n}.db")))?;
        migrate(&mut conn, &backups, &all[..1])?;
        insert_fixture_rows(&conn, 1);
        taken.push(migrate(&mut conn, &backups, &all)?.backup.unwrap());
    }
    let mut on_disk = files_under(&backups);
    on_disk.sort();
    taken.sort();
    assert_eq!(on_disk, taken, "three distinct backups and nothing else");
    for backup in &taken {
        assert_eq!(user_version(&Connection::open(backup)?), 1);
    }
    Ok(())
}

#[test]
fn a_backup_includes_content_that_is_still_only_in_the_write_ahead_log() -> Result<()> {
    let fx = fixture();
    let all = extended();
    let mut conn = Connection::open(&fx.db)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    migrate(&mut conn, &fx.backups, &all[..1])?;
    insert_fixture_rows(&conn, 1);
    // Nothing has been checkpointed: the main file alone does not contain the row. A raw
    // copy of it would be an empty or stale backup.
    let wal = fx.db.with_file_name("console.db-wal");
    assert!(std::fs::metadata(&wal)?.len() > 0);
    let raw_copy = fx.db.with_file_name("raw-copy.db");
    std::fs::copy(&fx.db, &raw_copy)?;
    let raw = Connection::open(&raw_copy)?;
    assert!(!table_exists(&raw, "blobs"), "control: the raw copy misses the WAL content");

    let report = migrate(&mut conn, &fx.backups, &all)?;

    let backup = Connection::open(report.backup.unwrap())?;
    assert_eq!(user_version(&backup), 1);
    assert_fixture_rows(&backup, 1);
    Ok(())
}

// --- restore_backup ----------------------------------------------------------------------

/// Builds a v1 database with one row and returns a backup of it, taken while upgrading to the
/// last test-only version.
fn database_with_backup(fx: &Fixture) -> PathBuf {
    let all = extended();
    let mut conn = Connection::open(&fx.db).unwrap();
    migrate(&mut conn, &fx.backups, &all[..1]).unwrap();
    insert_fixture_rows(&conn, 1);
    migrate(&mut conn, &fx.backups, &all).unwrap().backup.unwrap()
}

#[test]
fn restore_replaces_the_database_with_the_backup() -> Result<()> {
    let fx = fixture();
    let backup = database_with_backup(&fx);
    assert_eq!(user_version(&Connection::open(&fx.db)?), extended().len() as u32);

    restore_backup(&fx.db, &backup)?;

    let conn = Connection::open(&fx.db)?;
    assert_eq!(user_version(&conn), 1);
    assert_fixture_rows(&conn, 1);
    assert!(!table_exists(&conn, "notes"));
    drop(conn);
    let leftovers: Vec<PathBuf> = files_under(fx.db.parent().unwrap())
        .into_iter()
        .filter(|path| *path != fx.db && *path != backup)
        .collect();
    assert!(leftovers.is_empty(), "restore left files behind: {leftovers:?}");
    Ok(())
}

#[test]
fn restore_creates_the_database_when_it_is_missing() -> Result<()> {
    let fx = fixture();
    let backup = database_with_backup(&fx);
    std::fs::remove_file(&fx.db)?;

    restore_backup(&fx.db, &backup)?;

    assert_eq!(user_version(&Connection::open(&fx.db)?), 1);
    Ok(())
}

#[test]
fn restore_discards_the_write_ahead_log_of_the_database_it_replaces() -> Result<()> {
    let fx = fixture();
    let backup = database_with_backup(&fx);

    // A crash image of the newer database: its main file plus a WAL holding a committed row
    // that was never checkpointed. Copying both while a connection is open is exactly what a
    // crash leaves behind. Replaying that WAL into the restored file would corrupt it.
    let image_dir = fx.db.with_file_name("image");
    let control_dir = fx.db.with_file_name("control");
    std::fs::create_dir(&image_dir)?;
    std::fs::create_dir(&control_dir)?;
    let image = image_dir.join("console.db");
    let wal = image_dir.join("console.db-wal");
    {
        let conn = Connection::open(&fx.db)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "wal_autocheckpoint", 0)?;
        conn.execute("INSERT INTO notes (body) VALUES ('only in the WAL')", [])?;
        for dir in [&image_dir, &control_dir] {
            std::fs::copy(&fx.db, dir.join("console.db"))?;
            std::fs::copy(fx.db.with_file_name("console.db-wal"), dir.join("console.db-wal"))?;
        }
    }
    assert!(std::fs::metadata(&wal)?.len() > 0);
    {
        // Control, on the second copy: SQLite does replay this WAL when it finds it.
        let conn = Connection::open(control_dir.join("console.db"))?;
        let notes: i64 = conn.query_row("SELECT count(*) FROM notes", [], |row| row.get(0))?;
        assert_eq!(notes, 1, "control: the image's WAL is live and holds the row");
    }

    restore_backup(&image, &backup)?;

    assert!(!wal.exists(), "the stale WAL must be gone before the restored file is published");
    let conn = Connection::open(&image)?;
    assert_eq!(user_version(&conn), 1);
    assert_fixture_rows(&conn, 1);
    assert!(!table_exists(&conn, "notes"));
    let verdict: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(verdict, "ok");
    Ok(())
}

#[test]
fn restore_refuses_a_missing_or_damaged_backup_and_leaves_the_database_alone() -> Result<()> {
    let fx = fixture();
    database_with_backup(&fx);
    let before = std::fs::read(&fx.db)?;

    let missing = fx.backups.join("console-v1-19990101T000000Z.db");
    let err = restore_backup(&fx.db, &missing).unwrap_err();
    assert!(matches!(&err, StoreError::BadBackup { path, .. } if *path == missing), "{err:?}");

    let garbage = fx.backups.join("console-v1-garbage.db");
    std::fs::write(&garbage, vec![0x5Au8; 8192])?;
    let err = restore_backup(&fx.db, &garbage).unwrap_err();
    assert!(matches!(&err, StoreError::BadBackup { path, .. } if *path == garbage), "{err:?}");

    assert_eq!(std::fs::read(&fx.db)?, before);
    assert!(!fx.db.with_file_name("console.db.restore.tmp").exists());
    Ok(())
}

#[test]
fn restore_refuses_while_a_store_has_the_database_open() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let id: BlobId = store.put_blob(b"in use")?;
    drop(store);
    // Make a backup to restore from, with a test-only upgrade and a restore back.
    let backup = {
        let mut conn = Connection::open(db_path(&root))?;
        migrate(&mut conn, &root.join("backups"), &newer())?.backup.unwrap()
    };
    restore_backup(&db_path(&root), &backup)?;

    let store = Store::open(&root)?;
    let err = restore_backup(&db_path(&root), &backup).unwrap_err();
    assert!(matches!(err, StoreError::Busy { .. }), "{err:?}");
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&b"in use"[..]), "the open store is intact");
    drop(store);

    restore_backup(&db_path(&root), &backup)?;
    assert_eq!(Store::open(&root)?.get_blob(&id)?.as_deref(), Some(&b"in use"[..]));
    Ok(())
}

#[test]
fn after_a_restore_open_reports_blobs_deleted_since_the_backup_and_removes_newer_ones() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let stays = store.put_blob(b"present before and after")?;
    let deleted_later = store.put_blob(b"deleted after the backup")?;
    drop(store);

    // Take a backup the only way there is: by upgrading. Then go back straight away.
    let backup = {
        let mut conn = Connection::open(db_path(&root))?;
        migrate(&mut conn, &root.join("backups"), &newer())?.backup.unwrap()
    };
    restore_backup(&db_path(&root), &backup)?;

    // Life goes on after the backup: one blob is deleted, one is added.
    let mut store = Store::open(&root)?;
    assert!(store.delete_blob(&deleted_later)?);
    let added_later = store.put_blob(b"added after the backup")?;
    drop(store);

    restore_backup(&db_path(&root), &backup)?;
    let store = Store::open(&root)?;

    // The newer blob has no row any more: an orphan, removed. The deleted blob's row is back
    // without its file: reported, and a typed error on read.
    assert_eq!(store.recovery().orphans_removed, 1);
    assert_eq!(store.recovery().missing, 1);
    assert_eq!(store.recovery().missing_sample, [deleted_later]);
    assert_eq!(store.get_blob(&added_later)?, None);
    assert!(!common::blob_file(&root, &added_later).exists());
    assert!(matches!(store.get_blob(&deleted_later), Err(StoreError::BlobMissing { .. })));
    assert_eq!(store.get_blob(&stays)?.as_deref(), Some(&b"present before and after"[..]));
    Ok(())
}

#[test]
fn restore_works_for_a_database_below_a_long_path() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut deep = dir.path().to_path_buf();
    while deep.as_os_str().len() <= 300 {
        deep.push("a-directory-name-of-forty-characters-xx");
    }
    let root = deep.join("store");
    let mut store = Store::open(&root)?;
    let id = store.put_blob(b"below a long path")?;
    drop(store);

    let safe_db = console_platform::fs::long_path_safe(&db_path(&root))?;
    let backup = {
        let mut conn = Connection::open(&safe_db)?;
        migrate(&mut conn, &root.join("backups"), &newer())?.backup.unwrap()
    };
    assert!(backup.as_os_str().len() > 300);
    assert!(matches!(Store::open(&root), Err(StoreError::SchemaTooNew { .. })));

    restore_backup(&db_path(&root), &backup)?;

    let store = Store::open(&root)?;
    assert_eq!(store.schema_version()?, RELEASED);
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&b"below a long path"[..]));
    Ok(())
}
