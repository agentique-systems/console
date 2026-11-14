//! The store: one SQLite database plus a content-addressed blob directory (spec §10.1).

use std::collections::HashSet;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use console_platform::fs::{
    RetryPolicy, create_private_dir_all, create_private_file, is_wsl_share, long_path_safe,
    publish_atomic, remove_file_retrying, retry_transient,
};
use rusqlite::{Connection, OptionalExtension as _};

use crate::migrate::{MIGRATIONS, MigrationReport, migrate, unix_millis};
use crate::{BlobId, Corruption, StoreError, db};

/// File name of the metadata database under the store root.
const DB_FILE: &str = "console.db";
/// Directory of published blobs, sharded by the first byte of the id.
const BLOBS_DIR: &str = "blobs";
/// Directory under `blobs/` for files that are still being written.
const TEMP_DIR: &str = "tmp";
/// Directory of pre-migration database copies.
const BACKUPS_DIR: &str = "backups";

/// What [`Store::open`] cleaned up (spec §10.1: "orphaned blobs are collected at startup").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Unfinished temporary files removed: a writer stopped before the rename.
    pub temps_removed: usize,
    /// Published blob files without a row removed: a writer stopped between publishing the
    /// file and committing the row, or between deleting the row and removing the file.
    pub orphans_removed: usize,
    /// Files that should have been removed but could not be (for example still held by a
    /// scanner after all retries). They are harmless and are retried at the next open.
    pub leftover: usize,
    /// Rows whose file does not exist. The store never produces this state (spec §10.1); a
    /// non-empty list means files were removed from outside or a backup was restored that
    /// predates a deletion. Reading such a blob returns [`StoreError::BlobMissing`].
    pub missing: Vec<BlobId>,
}

/// Points at which a test can stop an operation, as if the process had died there.
///
/// Not exported from the crate; `pub` only because the test-only `StoreError::Failpoint`
/// variant carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failpoint {
    /// `put_blob`: the temporary file is written, the rename has not happened.
    BeforeRename,
    /// `put_blob`: the file is published, the row is not committed.
    AfterPublish,
    /// `delete_blob`: the row deletion is committed, the file is still there.
    AfterRowDelete,
}

/// The durable store (spec §10.1): metadata in SQLite (WAL), blobs as content-addressed
/// files, and the rule that a row never refers to a file that is not there.
///
/// `Store` is `Send` but not `Sync`: it owns one connection and is used from one thread at a
/// time. Its methods block on file and database I/O, and may sleep briefly while retrying a
/// file that a scanner holds (spec §10.1); async callers run it on a blocking thread.
///
/// A store has one owner. A second [`Store::open`] on the same root, from this or any other
/// process, fails with [`StoreError::Busy`] until the first is dropped.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
    root: PathBuf,
    blobs: PathBuf,
    temp: PathBuf,
    migration: MigrationReport,
    recovery: RecoveryReport,
    temp_counter: u64,
    #[cfg(test)]
    failpoint: Option<Failpoint>,
}

impl Store {
    /// Opens or creates the store under `root`: creates private directories, backs up and
    /// migrates the database, then collects orphaned and temporary blobs (spec §10.1, §10.2).
    ///
    /// Directories and files the store creates are user-only (spec §10.4). If `root` already
    /// exists its own permissions are left as they are; choosing them is up to whoever
    /// created it.
    ///
    /// A root on the `\\wsl.localhost\` share is refused with [`StoreError::WslLocation`]: the
    /// store lives on the host file system (spec §10.1).
    ///
    /// Fails with [`StoreError::Busy`] if another owner has the store open, and with
    /// [`StoreError::SchemaTooNew`] if the database was written by a newer build; in both
    /// cases the database and the blobs are left exactly as they were.
    pub fn open(root: &Path) -> Result<Store, StoreError> {
        // Spec §10.1: never inside a WSL2 distro. Checked on the text, before any file access
        // that could start or wait for WSL.
        if is_wsl_share(root) {
            return Err(StoreError::WslLocation { path: root.to_path_buf() });
        }
        // One absolute, long-path-safe root, so every derived path works beyond MAX_PATH.
        let root = long_path_safe(root)?;
        let blobs = root.join(BLOBS_DIR);
        let temp = blobs.join(TEMP_DIR);
        let backups = root.join(BACKUPS_DIR);
        for dir in [&root, &blobs, &temp, &backups] {
            create_private_dir_all(dir)?;
        }

        let db_path = root.join(DB_FILE);
        if !db_path.exists() {
            // SQLite would create the file with default permissions. An empty file is a valid
            // empty database, and SQLite gives the write-ahead log the same permissions.
            match create_private_file(&db_path) {
                Ok(file) => drop(file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
        let supported = MIGRATIONS.last().map_or(0, |last| last.version);
        let mut conn = db::open_database(&db_path, supported)?;
        let migration = migrate(&mut conn, &backups, MIGRATIONS)?;

        let mut store = Store {
            conn,
            root,
            blobs,
            temp,
            migration,
            recovery: RecoveryReport::default(),
            temp_counter: 0,
            #[cfg(test)]
            failpoint: None,
        };
        store.recovery = store.recover(&backups)?;
        let recovery = &store.recovery;
        if recovery.missing.is_empty() {
            tracing::debug!(
                temps_removed = recovery.temps_removed,
                orphans_removed = recovery.orphans_removed,
                leftover = recovery.leftover,
                "store opened"
            );
        } else {
            tracing::warn!(
                missing = recovery.missing.len(),
                "store opened with blob rows whose files are missing"
            );
        }
        Ok(store)
    }

    /// The schema version of the open database (spec §10.2).
    pub fn schema_version(&self) -> Result<u32, StoreError> {
        db::schema_version(&self.conn)
    }

    /// The store root as an absolute path (`\\?\`-prefixed on Windows).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// What the migration step of [`Store::open`] did.
    pub fn migration(&self) -> &MigrationReport {
        &self.migration
    }

    /// What the cleanup step of [`Store::open`] found and removed.
    pub fn recovery(&self) -> &RecoveryReport {
        &self.recovery
    }

    /// Publishes `bytes` as a content-addressed file, then records it in the same call:
    /// file first, row second (spec §10.1). Idempotent for identical content.
    ///
    /// When this returns `Ok`, both the file and the row are on stable storage. If it fails
    /// or the process dies part-way, the worst outcome is a file without a row, which the
    /// next [`Store::open`] removes.
    pub fn put_blob(&mut self, bytes: &[u8]) -> Result<BlobId, StoreError> {
        let id = BlobId::of(bytes);
        let path = self.blob_path(&id);
        let recorded = self.blob_len(&id)?;
        if let Some(size) = recorded {
            // Identical content is already recorded, so its file is in place, unless something
            // outside the store removed or truncated it. In that case publish it again.
            match std::fs::metadata(&path) {
                Ok(meta) if meta.len() == size => return Ok(id),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::io("stat", &path, err)),
            }
            tracing::warn!(blob = %id, "recorded blob file was missing or truncated; rewriting");
        }

        if let Some(shard) = path.parent() {
            create_private_dir_all(shard)?;
        }
        let temp = self.next_temp_path();
        if let Err(err) = write_new_file(&temp, bytes) {
            // Best effort; the original error is the one worth reporting.
            let _ = remove_file_retrying(&temp);
            return Err(err);
        }
        self.failpoint(Failpoint::BeforeRename)?;
        if let Err(err) = publish_atomic(&temp, &path) {
            let _ = remove_file_retrying(&temp);
            return Err(err.into());
        }
        self.failpoint(Failpoint::AfterPublish)?;

        if recorded.is_none() {
            // `synchronous = FULL`: the row is durable when this returns. The size fits: a
            // slice never exceeds `isize::MAX` bytes.
            self.conn.execute(
                "INSERT INTO blobs (id, size, created_at_ms) VALUES (?1, ?2, ?3)",
                (id.as_bytes().as_slice(), bytes.len() as i64, unix_millis()),
            )?;
        }
        Ok(id)
    }

    /// Reads a blob back. `Ok(None)` means no such blob is recorded.
    ///
    /// The bytes are checked against the recorded length and against the id itself, so the
    /// result is always exactly what was stored. A recorded blob whose file is gone is
    /// [`StoreError::BlobMissing`]; a file that does not match is [`StoreError::BlobCorrupt`].
    pub fn get_blob(&self, id: &BlobId) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(size) = self.blob_len(id)? else {
            return Ok(None);
        };
        let path = self.blob_path(id);
        let bytes = match retry_transient(&RetryPolicy::DEFAULT, || std::fs::read(&path)) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::BlobMissing { id: *id });
            }
            Err(err) => return Err(StoreError::io("read", &path, err)),
        };
        let actual = bytes.len() as u64;
        if actual != size {
            let reason = Corruption::Length { expected: size, actual };
            return Err(StoreError::BlobCorrupt { id: *id, reason });
        }
        if BlobId::of(&bytes) != *id {
            return Err(StoreError::BlobCorrupt { id: *id, reason: Corruption::Hash });
        }
        Ok(Some(bytes))
    }

    /// The recorded size of a blob in bytes, or `None` if it is not recorded. Does not touch
    /// the file.
    pub fn blob_len(&self, id: &BlobId) -> Result<Option<u64>, StoreError> {
        let size: Option<i64> = self
            .conn
            .prepare_cached("SELECT size FROM blobs WHERE id = ?1")?
            .query_row([id.as_bytes().as_slice()], |row| row.get(0))
            .optional()?;
        // The schema's CHECK keeps sizes non-negative.
        Ok(size.map(|size| size.max(0) as u64))
    }

    /// Deletes a blob: row first, file second (spec §10.1). Returns whether a row existed.
    ///
    /// The row deletion is durable before the file is touched, so a crash in between leaves
    /// an unreferenced file for the next [`Store::open`] to remove, never a row without its
    /// file. The file is removed even when no row existed, which makes a failed delete safe
    /// to repeat. An error means the row is gone but the file could not be removed.
    pub fn delete_blob(&mut self, id: &BlobId) -> Result<bool, StoreError> {
        let deleted =
            self.conn.execute("DELETE FROM blobs WHERE id = ?1", [id.as_bytes().as_slice()])?;
        self.failpoint(Failpoint::AfterRowDelete)?;
        remove_file_retrying(&self.blob_path(id))?;
        Ok(deleted > 0)
    }

    /// `blobs/<first byte as 2 hex>/<64 hex>`.
    fn blob_path(&self, id: &BlobId) -> PathBuf {
        let hex = id.to_hex();
        self.blobs.join(&hex[..2]).join(hex)
    }

    fn next_temp_path(&mut self) -> PathBuf {
        self.temp_counter += 1;
        // The store has one owner and empties this directory at open, so the process id and a
        // counter are unique; the clock guards against a file the sweep could not remove.
        self.temp.join(format!(
            "{:x}-{:x}-{:x}.tmp",
            std::process::id(),
            self.temp_counter,
            unix_millis()
        ))
    }

    /// Stops the operation at `at` when a test armed that failpoint; otherwise does nothing.
    fn failpoint(&self, at: Failpoint) -> Result<(), StoreError> {
        #[cfg(test)]
        if self.failpoint == Some(at) {
            return Err(StoreError::Failpoint(at));
        }
        let _ = at;
        Ok(())
    }

    /// Startup cleanup (spec §10.1): removes unfinished temporary files and published files
    /// that no row refers to, and lists rows whose file is missing.
    ///
    /// Safe because the store has a single owner: nothing else can be between "file
    /// published" and "row committed" while this runs.
    fn recover(&self, backups: &Path) -> Result<RecoveryReport, StoreError> {
        let mut report = RecoveryReport::default();

        // Everything in the temp directory belongs to a writer that no longer exists.
        for entry in read_dir(&self.temp)? {
            remove_garbage(&entry, &mut report.temps_removed, &mut report.leftover);
        }
        // So does an unfinished backup, and an unfinished restore. Both are matched by their
        // exact names: the root may hold files that are not the store's.
        for entry in read_dir(backups)? {
            let name = entry.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if name.starts_with("console-v") && name.ends_with(".db.tmp") {
                remove_garbage(&entry, &mut report.temps_removed, &mut report.leftover);
            }
        }
        let unfinished_restore = self.root.join(format!("{DB_FILE}.restore.tmp"));
        if unfinished_restore.exists() {
            remove_garbage(&unfinished_restore, &mut report.temps_removed, &mut report.leftover);
        }

        let mut present: HashSet<BlobId> = HashSet::new();
        let mut is_recorded = self.conn.prepare("SELECT 1 FROM blobs WHERE id = ?1")?;
        for shard in read_dir(&self.blobs)? {
            let Some(shard_name) = shard.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if shard_name.len() != 2 || !shard.is_dir() {
                continue; // `tmp`, or something the store did not create
            }
            for file in read_dir(&shard)? {
                let id = file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| name.starts_with(shard_name))
                    .and_then(|name| name.parse::<BlobId>().ok());
                let Some(id) = id else {
                    tracing::debug!(file = %file.display(), "ignoring unknown file in blob store");
                    continue;
                };
                if is_recorded.exists([id.as_bytes().as_slice()])? {
                    present.insert(id);
                } else {
                    remove_garbage(&file, &mut report.orphans_removed, &mut report.leftover);
                }
            }
        }

        let mut all_ids = self.conn.prepare("SELECT id FROM blobs")?;
        let mut rows = all_ids.query([])?;
        while let Some(row) = rows.next()? {
            let id = BlobId::from_bytes(row.get::<_, [u8; BlobId::LEN]>(0)?);
            if !present.contains(&id) {
                report.missing.push(id);
            }
        }
        Ok(report)
    }
}

/// Creates `path` as a new user-only file containing `bytes`. Flushing is left to
/// `publish_atomic`, which does it once, right before the rename.
fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let mut file = create_private_file(path)?;
    file.write_all(bytes).map_err(|err| StoreError::io("write", path, err))
}

/// Lists the entries of `dir` as full paths.
fn read_dir(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    let list = || -> io::Result<Vec<PathBuf>> {
        std::fs::read_dir(dir)?.map(|entry| entry.map(|entry| entry.path())).collect()
    };
    list().map_err(|err| StoreError::io("list", dir, err))
}

/// Removes a file nobody refers to. Failing to remove garbage is not an error: the file is
/// harmless, is counted in `leftover`, and is tried again at the next open.
fn remove_garbage(path: &Path, removed: &mut usize, leftover: &mut usize) {
    match remove_file_retrying(path) {
        Ok(()) => *removed += 1,
        Err(err) => {
            *leftover += 1;
            tracing::warn!(error = %err, "could not remove unreferenced file; will retry at next open");
        }
    }
}

#[cfg(test)]
mod tests {
    //! Failpoint tests for the decisive invariant (spec §10.1): at no point of `put_blob` or
    //! `delete_blob` does a row exist without its file, and whatever a stopped operation
    //! leaves behind is removed by the next `open`.

    use super::*;
    use tempfile::TempDir;

    fn new_store() -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store")).unwrap();
        (dir, store)
    }

    fn root_of(dir: &TempDir) -> PathBuf {
        dir.path().join("store")
    }

    /// Every regular file below `dir`, as full paths.
    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files_under(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    /// Asserts, with a connection of its own, that every row's file exists and matches its
    /// size and hash. Returns the recorded ids. The store must be closed.
    fn assert_no_dangling_rows(root: &Path) -> Vec<BlobId> {
        let conn = Connection::open(root.join(DB_FILE)).unwrap();
        let mut statement = conn.prepare("SELECT id, size FROM blobs").unwrap();
        let rows: Vec<([u8; 32], i64)> = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows.into_iter()
            .map(|(digest, size)| {
                let id = BlobId::from_bytes(digest);
                let hex = id.to_hex();
                let path = root.join(BLOBS_DIR).join(&hex[..2]).join(&hex);
                let bytes = std::fs::read(&path)
                    .unwrap_or_else(|err| panic!("row {id} has no readable file: {err}"));
                assert_eq!(bytes.len() as i64, size, "row {id} size differs from its file");
                assert_eq!(BlobId::of(&bytes), id, "row {id} content differs from its hash");
                id
            })
            .collect()
    }

    fn stop_at(store: &mut Store, at: Failpoint, op: impl FnOnce(&mut Store) -> StoreError) {
        store.failpoint = Some(at);
        let err = op(store);
        assert!(matches!(err, StoreError::Failpoint(hit) if hit == at), "unexpected: {err}");
    }

    #[test]
    fn store_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Store>();
    }

    #[test]
    fn crash_before_rename_leaves_only_a_temp_file_which_open_removes() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let kept = store.put_blob(b"already stored").unwrap();
        stop_at(&mut store, Failpoint::BeforeRename, |s| s.put_blob(b"never renamed").unwrap_err());
        drop(store);

        let lost = BlobId::of(b"never renamed");
        let temps = files_under(&root.join(BLOBS_DIR).join(TEMP_DIR));
        assert_eq!(temps.len(), 1, "the unfinished write should be in blobs/tmp: {temps:?}");
        assert_eq!(std::fs::read(&temps[0]).unwrap(), b"never renamed");
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().temps_removed, 1);
        assert_eq!(store.recovery().orphans_removed, 0);
        assert!(store.recovery().missing.is_empty());
        assert!(files_under(&root.join(BLOBS_DIR).join(TEMP_DIR)).is_empty());
        assert_eq!(store.get_blob(&lost).unwrap(), None);
        assert_eq!(store.get_blob(&kept).unwrap().unwrap(), b"already stored");
        drop(store);
        assert_eq!(assert_no_dangling_rows(&root), [kept]);
    }

    #[test]
    fn crash_after_publish_before_commit_leaves_an_orphan_which_open_removes() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let kept = store.put_blob(b"already stored").unwrap();
        stop_at(&mut store, Failpoint::AfterPublish, |s| {
            s.put_blob(b"file but no row").unwrap_err()
        });
        let orphan = BlobId::of(b"file but no row");
        let orphan_path = store.blob_path(&orphan);
        drop(store);

        // The file is fully published under its final name, and no row mentions it.
        assert_eq!(std::fs::read(&orphan_path).unwrap(), b"file but no row");
        assert!(files_under(&root.join(BLOBS_DIR).join(TEMP_DIR)).is_empty());
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().orphans_removed, 1);
        assert_eq!(store.recovery().temps_removed, 0);
        assert!(store.recovery().missing.is_empty());
        assert!(!orphan_path.exists(), "the orphan should have been collected");
        assert_eq!(store.get_blob(&orphan).unwrap(), None);
        assert_eq!(store.get_blob(&kept).unwrap().unwrap(), b"already stored");
        drop(store);
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        // A clean reopen has nothing left to do.
        assert_eq!(*Store::open(&root).unwrap().recovery(), RecoveryReport::default());
    }

    #[test]
    fn crash_after_row_delete_leaves_an_orphan_never_a_dangling_row() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let kept = store.put_blob(b"stays").unwrap();
        let doomed = store.put_blob(b"row goes first").unwrap();
        let doomed_path = store.blob_path(&doomed);
        stop_at(&mut store, Failpoint::AfterRowDelete, |s| s.delete_blob(&doomed).unwrap_err());
        drop(store);

        assert!(doomed_path.exists(), "the file outlives its row at this point");
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().orphans_removed, 1);
        assert!(store.recovery().missing.is_empty());
        assert!(!doomed_path.exists());
        drop(store);
        assert_eq!(assert_no_dangling_rows(&root), [kept]);
    }

    #[test]
    fn a_stopped_operation_can_be_repeated_on_the_same_store() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        for at in [Failpoint::BeforeRename, Failpoint::AfterPublish] {
            stop_at(&mut store, at, |s| s.put_blob(b"second time lucky").unwrap_err());
            store.failpoint = None;
            let id = store.put_blob(b"second time lucky").unwrap();
            assert_eq!(store.get_blob(&id).unwrap().unwrap(), b"second time lucky");
            assert!(store.delete_blob(&id).unwrap());
        }
        let id = store.put_blob(b"delete twice").unwrap();
        stop_at(&mut store, Failpoint::AfterRowDelete, |s| s.delete_blob(&id).unwrap_err());
        store.failpoint = None;
        // The row is already gone, so this reports `false`, and still removes the file.
        assert!(!store.delete_blob(&id).unwrap());
        assert!(!store.blob_path(&id).exists());
        drop(store);
        assert!(assert_no_dangling_rows(&root).is_empty());
    }

    #[test]
    fn failpoints_do_nothing_unless_armed() {
        let (_dir, mut store) = new_store();
        let id = store.put_blob(b"plain").unwrap();
        assert!(store.delete_blob(&id).unwrap());
    }

    #[test]
    fn unfinished_backup_and_restore_files_are_removed_at_open() {
        let (dir, store) = new_store();
        let root = root_of(&dir);
        drop(store);
        let stale_backup = root.join(BACKUPS_DIR).join("console-v1-20200101T000000Z.db.tmp");
        let stale_restore = root.join("console.db.restore.tmp");
        std::fs::write(&stale_backup, b"partial").unwrap();
        std::fs::write(&stale_restore, b"partial").unwrap();

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().temps_removed, 2);
        assert!(!stale_backup.exists());
        assert!(!stale_restore.exists());
    }

    #[test]
    fn unknown_files_in_the_blob_directory_are_left_alone() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let id = store.put_blob(b"real blob").unwrap();
        let shard = store.blob_path(&id).parent().unwrap().to_path_buf();
        drop(store);
        let stranger = shard.join("notes.txt");
        let misplaced = root.join(BLOBS_DIR).join("readme");
        std::fs::write(&stranger, b"not ours").unwrap();
        std::fs::write(&misplaced, b"not ours").unwrap();

        let store = Store::open(&root).unwrap();
        assert_eq!(*store.recovery(), RecoveryReport::default());
        assert!(stranger.exists() && misplaced.exists());
        assert_eq!(store.get_blob(&id).unwrap().unwrap(), b"real blob");
    }
}
