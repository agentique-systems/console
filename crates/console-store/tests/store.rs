//! `Store` behavior through its public interface (spec §10.1, §10.2, §10.5, §13.4).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use common::{
    assert_files_match_rows, assert_no_dangling_rows, assert_no_row_without_its_chunk, blob_file,
    blob_rows, chunk_file, db_path, dirs_under, files_under, line, notebook, publish_lines,
    start_run,
};
use console_domain::output::OutputSource;
use console_platform::fs::is_private;
use console_store::rusqlite::Connection;
use console_store::{BlobId, Corruption, MIGRATIONS, RecoveryReport, Store, StoreError};
use proptest::prelude::*;
use tempfile::TempDir;

fn new_root() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    (dir, root)
}

fn latest() -> u32 {
    MIGRATIONS.last().unwrap().version
}

/// SQLite's write-ahead log, next to the database.
fn wal_path(root: &Path) -> PathBuf {
    db_path(root).with_file_name("console.db-wal")
}

// --- fresh open, reopen ---------------------------------------------------------------------

#[test]
fn fresh_open_creates_the_latest_schema_and_the_documented_layout() -> Result<()> {
    let (_dir, root) = new_root();
    let store = Store::open(&root)?;

    assert_eq!(latest(), 8, "this build's schema is v8");
    assert_eq!(store.schema_version()?, 8);
    assert_eq!((store.migration().from, store.migration().to), (0, 8));
    assert_eq!(store.migration().backup, None, "an empty database has nothing to back up");
    assert_eq!(*store.recovery(), RecoveryReport::default());
    assert!(store.root().is_absolute());
    drop(store);

    assert!(db_path(&root).is_file());
    let dirs: Vec<PathBuf> =
        dirs_under(&root).iter().map(|d| d.strip_prefix(&root).unwrap().to_path_buf()).collect();
    let expected = [
        PathBuf::from("backups"),
        PathBuf::from("blobs"),
        Path::new("blobs").join("tmp"),
        PathBuf::from("db"),
        PathBuf::from("output"),
        Path::new("output").join("tmp"),
    ];
    assert_eq!(dirs, expected);
    assert_eq!(db_path(&root), root.join("db").join("console.db"));
    let files_in_root: Vec<PathBuf> = files_under(&root)
        .into_iter()
        .filter(|file| file.parent() == Some(root.as_path()))
        .collect();
    assert!(files_in_root.is_empty(), "nothing is written directly into the root");

    let conn = Connection::open(db_path(&root))?;
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        tables,
        [
            "asset_uploads",
            "assets",
            "blob_garbage",
            "blobs",
            "cells",
            "default_profile",
            "documents",
            "history",
            "history_size",
            "items",
            "kernel_sessions",
            "operations",
            "output_chunks",
            "output_search",
            "output_search_meta",
            "output_streams",
            // The search index (FTS5) and its shadow tables.
            "output_text",
            "output_text_config",
            "output_text_data",
            "output_text_docsize",
            "output_text_idx",
            "output_usage",
            "pane_drafts",
            "profiles",
            "run_batch_runs",
            "run_batches",
            "runs",
            "schema_meta",
            "surface_deletions",
            "surfaces",
            "view_panes",
            "views",
            "workspace_settings",
            "workspaces",
        ]
    );
    let applied: Vec<(u32, String)> = conn
        .prepare("SELECT version, name FROM schema_meta ORDER BY version")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let expected: Vec<(u32, String)> =
        MIGRATIONS.iter().map(|m| (m.version, m.name.to_owned())).collect();
    assert_eq!(applied, expected);
    Ok(())
}

#[test]
fn reopening_is_a_no_op_and_takes_no_backup() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let id = store.put_blob(b"survives reopening")?;
    drop(store);
    let before = std::fs::read(db_path(&root))?;

    for _ in 0..3 {
        let store = Store::open(&root)?;
        assert_eq!(store.schema_version()?, latest());
        assert_eq!((store.migration().from, store.migration().to), (latest(), latest()));
        assert_eq!(store.migration().backup, None);
        assert_eq!(*store.recovery(), RecoveryReport::default());
        assert_eq!(store.get_blob(&id)?.as_deref(), Some(&b"survives reopening"[..]));
    }

    assert!(files_under(&root.join("backups")).is_empty(), "reopening must not create backups");
    assert_eq!(std::fs::read(db_path(&root))?, before, "reopening must not rewrite the database");
    Ok(())
}

#[test]
fn the_database_is_in_wal_mode() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    store.put_blob(b"x")?;
    assert!(wal_path(&root).is_file(), "an open store writes to the WAL");
    drop(store);
    // File-format versions 2/2 at header bytes 18 and 19 mark a WAL database.
    assert_eq!(std::fs::read(db_path(&root))?[18..20], [2, 2]);
    Ok(())
}

#[test]
fn a_store_has_one_owner_at_a_time() -> Result<()> {
    let (_dir, root) = new_root();
    let first = Store::open(&root)?;
    let err = Store::open(&root).unwrap_err();
    assert!(matches!(err, StoreError::Busy { .. }), "{err:?}");
    drop(first);
    Store::open(&root)?;
    Ok(())
}

/// Spec §13.4: the store "is never accessed over `\\wsl.localhost`".
#[test]
fn a_root_inside_a_wsl_distribution_is_refused_without_touching_it() {
    // The distribution does not exist; a refusal that looked at the disk would fail or hang
    // differently.
    let root = Path::new(r"\\wsl.localhost\NoSuchDistro\home\user\console");
    if !console_platform::fs::is_wsl_share(root) {
        println!("skipped: this platform has no \\\\wsl.localhost share");
        return;
    }
    for spelling in [root, Path::new(r"\\?\UNC\wsl$\NoSuchDistro\home\user\console")] {
        let err = Store::open(spelling).unwrap_err();
        assert!(matches!(&err, StoreError::WslLocation { .. }), "{err:?}");
        assert!(err.to_string().contains("NoSuchDistro"), "{err}");
    }
}

// --- spec §10.5: user-only files ---------------------------------------------------------

#[test]
fn everything_the_store_creates_is_user_only() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    store.put_blob(b"private content")?;
    store.put_blob(&[7u8; 100_000])?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "echo private");
    let source = OutputSource::Run(run);
    publish_lines(&mut store, &mut nb, source, 0, 0..50);
    assert!(chunk_file(&root, source, 0).is_file());

    let everything = || {
        let mut entries = dirs_under(&root);
        entries.extend(files_under(&root));
        entries.push(root.clone());
        entries
    };

    // While the store is open, which includes SQLite's write-ahead log ...
    let while_open = everything();
    assert!(while_open.contains(&wal_path(&root)));
    // root, backups, blobs, blobs/tmp, db, output, output/tmp, two blob shards, one output
    // shard, two blobs, one chunk, database, WAL.
    assert!(while_open.len() >= 15, "expected the full layout, found {while_open:?}");
    assert!(while_open.contains(&chunk_file(&root, source, 0)));
    for entry in &while_open {
        assert!(is_private(entry)?, "open: {} is not user-only", entry.display());
    }
    // ... and after it is closed.
    drop(store);
    for entry in everything() {
        assert!(is_private(&entry)?, "closed: {} is not user-only", entry.display());
    }
    Ok(())
}

/// A directory that is not user-only, made by ordinary means: under the temp directory it
/// inherits entries for other principals on Windows, and gets mode 0755 on unix unless the
/// umask is unusually strict. Returns `None`, after printing why, if it came out private.
fn shared_dir(parent: &Path, name: &str) -> Result<Option<PathBuf>> {
    let dir = parent.join(name);
    std::fs::create_dir_all(&dir)?;
    if is_private(&dir)? {
        println!("skipped: could not make a directory that is not user-only (strict umask?)");
        return Ok(None);
    }
    Ok(Some(dir))
}

/// SQLite creates the write-ahead log itself, and on Windows a file created
/// that way takes its permissions from its directory. With a root that others can read, the
/// log must still be user-only while the store is open.
#[test]
fn the_wal_is_private_while_the_store_is_open_below_a_shared_root() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let Some(root) = shared_dir(dir.path(), "shared-root")? else { return Ok(()) };

    let mut store = Store::open(&root)?;
    let id = store.put_blob(b"inside a shared root")?;

    let check = |when: &str| -> Result<()> {
        let mut entries = dirs_under(&root);
        entries.extend(files_under(&root));
        for entry in &entries {
            assert!(is_private(entry)?, "{when}: {} is not user-only", entry.display());
        }
        let loose: Vec<&PathBuf> =
            entries.iter().filter(|e| e.is_file() && e.parent() == Some(root.as_path())).collect();
        assert!(loose.is_empty(), "{when}: files directly in the shared root: {loose:?}");
        assert!(!is_private(&root)?, "{when}: the root itself is left as it was");
        Ok(())
    };

    // While open: the log exists, holds the committed row, and is user-only.
    let wal = wal_path(&root);
    assert!(std::fs::metadata(&wal)?.len() > 0, "the WAL should exist and hold the commit");
    assert!(is_private(&wal)?, "the WAL must be user-only while the store is open");
    assert!(is_private(&db_path(&root))?);
    assert!(is_private(&blob_file(&root, &id))?);
    check("open")?;

    drop(store);
    check("closed")?;
    Ok(())
}

/// A store directory that already exists and is not user-only is
/// refused with a typed error. It is neither repaired nor used.
#[test]
fn an_existing_store_directory_that_is_not_private_is_refused_untouched() -> Result<()> {
    for sub in ["db", "output", "blobs", "backups"] {
        let dir = tempfile::tempdir()?;
        let Some(root) = shared_dir(dir.path(), "shared-root")? else { return Ok(()) };
        let Some(exposed) = shared_dir(&root, sub)? else { return Ok(()) };

        let err = Store::open(&root).unwrap_err();

        assert!(
            matches!(&err, StoreError::NotPrivate { path } if path.ends_with(sub)),
            "{sub}: {err:?}"
        );
        assert!(err.to_string().contains("not private"), "{sub}: {err}");
        assert!(!is_private(&exposed)?, "{sub}: the directory must not be repaired");
        assert!(files_under(&exposed).is_empty(), "{sub}: the directory must not be used");
        assert!(dirs_under(&exposed).is_empty(), "{sub}: the directory must not be used");
        assert!(!db_path(&root).exists(), "{sub}: no database may be created");
        assert!(files_under(&root).is_empty(), "{sub}: nothing may be written anywhere");
    }
    Ok(())
}

// --- blobs (spec §10.1 "Assets") ------------------------------------------------------------

#[test]
fn put_get_delete_round_trip() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let content = b"hello, blob";

    let id = store.put_blob(content)?;
    assert_eq!(id, BlobId::of(content));
    assert_eq!(store.blob_len(&id)?, Some(content.len() as u64));
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&content[..]));
    assert_eq!(std::fs::read(blob_file(&root, &id))?, content, "blobs/<2 hex>/<sha-256 hex>");

    assert!(store.delete_blob(&id)?);
    assert_eq!(store.get_blob(&id)?, None);
    assert_eq!(store.blob_len(&id)?, None);
    assert!(!blob_file(&root, &id).exists(), "the file goes with the row");
    assert!(!store.delete_blob(&id)?, "deleting twice reports that nothing was recorded");
    Ok(())
}

#[test]
fn unknown_blobs_are_none_not_errors() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let unknown = BlobId::of(b"never stored");
    assert_eq!(store.get_blob(&unknown)?, None);
    assert_eq!(store.blob_len(&unknown)?, None);
    assert!(!store.delete_blob(&unknown)?);
    Ok(())
}

#[test]
fn put_is_idempotent_for_identical_content() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let content = vec![42u8; 10_000];

    let first = store.put_blob(&content)?;
    let modified = std::fs::metadata(blob_file(&root, &first))?.modified()?;
    for _ in 0..5 {
        assert_eq!(store.put_blob(&content)?, first);
    }
    assert_eq!(
        std::fs::metadata(blob_file(&root, &first))?.modified()?,
        modified,
        "an identical put must not rewrite the file"
    );
    drop(store);

    assert_eq!(blob_rows(&root), [(first, 10_000)]);
    assert_eq!(assert_files_match_rows(&root).len(), 1);
    Ok(())
}

#[test]
fn empty_and_large_blobs_round_trip() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;

    let empty = store.put_blob(b"")?;
    assert_eq!(empty.to_hex(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(store.get_blob(&empty)?.as_deref(), Some(&b""[..]));
    assert_eq!(store.blob_len(&empty)?, Some(0));

    let large: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let id = store.put_blob(&large)?;
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&large[..]));
    drop(store);
    assert_eq!(assert_files_match_rows(&root).len(), 2);
    Ok(())
}

#[test]
fn a_missing_file_is_a_typed_error_reported_at_open_and_healed_by_putting_again() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let kept = store.put_blob(b"still here")?;
    let lost = store.put_blob(b"removed behind the store's back")?;
    std::fs::remove_file(blob_file(&root, &lost))?;

    let err = store.get_blob(&lost).unwrap_err();
    assert!(matches!(err, StoreError::BlobMissing { id } if id == lost), "{err:?}");
    assert_eq!(store.get_blob(&kept)?.as_deref(), Some(&b"still here"[..]));
    drop(store);

    let mut store = Store::open(&root)?;
    assert_eq!(store.recovery().missing, 1, "open counts rows without files");
    assert_eq!(store.recovery().missing_sample, [lost]);
    assert!(matches!(store.get_blob(&lost), Err(StoreError::BlobMissing { .. })));

    assert_eq!(store.put_blob(b"removed behind the store's back")?, lost);
    assert_eq!(store.get_blob(&lost)?.as_deref(), Some(&b"removed behind the store's back"[..]));
    drop(store);
    assert_eq!(assert_files_match_rows(&root).len(), 2);
    assert_eq!(*Store::open(&root)?.recovery(), RecoveryReport::default());
    Ok(())
}

#[test]
fn a_truncated_file_is_reported_as_a_length_mismatch() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let content = b"0123456789";
    let id = store.put_blob(content)?;
    std::fs::write(blob_file(&root, &id), &content[..4])?;

    let err = store.get_blob(&id).unwrap_err();
    let expected = Corruption::Length { expected: 10, actual: 4 };
    assert!(
        matches!(&err, StoreError::BlobCorrupt { id: bad, reason } if *bad == id && *reason == expected),
        "{err:?}"
    );
    assert!(err.to_string().contains("expected 10 bytes, found 4"), "{err}");

    // Putting the same content again notices the wrong length and repairs the file.
    assert_eq!(store.put_blob(content)?, id);
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&content[..]));
    Ok(())
}

/// The size is checked before reading, so a file that grew is refused on
/// its length and its extra content is never loaded.
#[test]
fn a_file_larger_than_recorded_is_refused_by_its_size() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let content = b"0123456789";
    let id = store.put_blob(content)?;
    // The right bytes followed by a megabyte that was never stored.
    let mut swollen = content.to_vec();
    swollen.resize(content.len() + (1 << 20), b'!');
    std::fs::write(blob_file(&root, &id), &swollen)?;

    let err = store.get_blob(&id).unwrap_err();
    let expected = Corruption::Length { expected: 10, actual: swollen.len() as u64 };
    assert!(
        matches!(&err, StoreError::BlobCorrupt { id: bad, reason } if *bad == id && *reason == expected),
        "{err:?}"
    );
    Ok(())
}

#[test]
fn altered_content_of_the_right_length_is_reported_as_a_hash_mismatch() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let id = store.put_blob(b"0123456789")?;
    std::fs::write(blob_file(&root, &id), b"0123456780")?;

    let err = store.get_blob(&id).unwrap_err();
    assert!(
        matches!(&err, StoreError::BlobCorrupt { id: bad, reason: Corruption::Hash } if *bad == id),
        "{err:?}"
    );
    Ok(())
}

#[test]
fn a_directory_in_place_of_a_blob_file_is_an_error_not_a_panic() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let id = store.put_blob(b"replaced by a directory")?;
    std::fs::remove_file(blob_file(&root, &id))?;
    std::fs::create_dir(blob_file(&root, &id))?;

    assert!(store.get_blob(&id).is_err());
    Ok(())
}

// --- the startup sweep (spec §10.2) ------------------------------------------------------

/// Content whose SHA-256 starts with `first`, found by trying a counter. Different labels
/// give different content in the same shard.
fn content_in_shard(first: u8, label: &str) -> Vec<u8> {
    (0u32..)
        .map(|n| format!("{label} {n}").into_bytes())
        .find(|bytes| BlobId::of(bytes).as_bytes()[0] == first)
        .unwrap()
}

#[test]
fn the_sweep_handles_the_first_and_last_shards() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let low = store.put_blob(&content_in_shard(0x00, "stored"))?;
    let middle = store.put_blob(&content_in_shard(0x80, "stored"))?;
    let high = store.put_blob(&content_in_shard(0xff, "stored"))?;
    assert!(low.to_hex().starts_with("00") && high.to_hex().starts_with("ff"));
    drop(store);

    // Nothing is mistaken for an orphan or for a missing file at either end of the key range.
    let store = Store::open(&root)?;
    assert_eq!(*store.recovery(), RecoveryReport::default());
    drop(store);
    assert_eq!(assert_files_match_rows(&root).len(), 3);

    // Lose the file in the last shard, and plant unrecorded files in the first and last.
    std::fs::remove_file(blob_file(&root, &high))?;
    let orphans = [0x00u8, 0xff].map(|first| BlobId::of(&content_in_shard(first, "orphan")));
    for orphan in &orphans {
        std::fs::write(blob_file(&root, orphan), b"unrecorded")?;
    }

    let store = Store::open(&root)?;
    assert_eq!(store.recovery().orphans_removed, 2);
    assert_eq!(store.recovery().missing, 1);
    assert_eq!(store.recovery().missing_sample, [high]);
    for orphan in &orphans {
        assert!(!blob_file(&root, orphan).exists());
    }
    assert!(store.get_blob(&low)?.is_some() && store.get_blob(&middle)?.is_some());
    Ok(())
}

#[test]
fn the_sample_of_missing_blobs_is_capped_while_the_count_is_exact() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    let ids: Vec<BlobId> = (0..40u32)
        .map(|n| store.put_blob(format!("blob number {n}").as_bytes()))
        .collect::<Result<_, _>>()?;
    drop(store);
    for id in &ids {
        std::fs::remove_file(blob_file(&root, id))?;
    }

    let store = Store::open(&root)?;
    assert_eq!(store.recovery().missing, 40);
    assert_eq!(store.recovery().missing_sample.len(), 16);
    assert!(store.recovery().missing_sample.iter().all(|id| ids.contains(id)));
    assert_eq!(store.recovery().orphans_removed, 0);
    Ok(())
}

// --- long paths (spec §13.4) -------------------------------------------------------------

#[test]
fn a_root_deeper_than_260_characters_works() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut root = dir.path().to_path_buf();
    while root.as_os_str().len() <= 300 {
        root.push("a-directory-name-of-forty-characters-xx");
    }
    assert!(root.as_os_str().len() > 260);
    let content = vec![9u8; 50_000];

    let mut store = Store::open(&root)?;
    let id = store.put_blob(&content)?;
    let doomed = store.put_blob(b"deleted below a long root")?;
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&content[..]));
    assert!(store.delete_blob(&doomed)?);
    // Output chunks below the long root (spec §13.4: paths in the store are long-path safe).
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "dir");
    let source = OutputSource::Run(run);
    publish_lines(&mut store, &mut nb, source, 0, 0..1_000);
    publish_lines(&mut store, &mut nb, source, 0, 1_000..1_100);
    drop(store);

    let store = Store::open(&root)?;
    assert_eq!(*store.recovery(), RecoveryReport::default());
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&content[..]));
    let read = store.read_lines(source, 990..1_010)?;
    assert_eq!(read.lines, (990..1_010).map(|i| line(0, i)).collect::<Vec<_>>());
    drop(store);
    assert_eq!(assert_files_match_rows(&root).len(), 1);
    assert!(blob_file(&root, &id).as_os_str().len() > 330);
    assert_eq!(assert_no_row_without_its_chunk(&root), 2);
    assert!(chunk_file(&root, source, 1).as_os_str().len() > 330);
    Ok(())
}

// --- model-based property test -----------------------------------------------------------

#[derive(Debug, Clone)]
enum Op {
    Put(Vec<u8>),
    /// Get the n-th content ever generated (stored or not).
    Get(usize),
    /// Delete the n-th content ever generated (stored or not).
    Delete(usize),
    Reopen,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => proptest::collection::vec(any::<u8>(), 0..2_000).prop_map(Op::Put),
        // A small alphabet makes repeated content, and so idempotent puts, likely.
        2 => proptest::collection::vec(0u8..2, 0..3).prop_map(Op::Put),
        3 => any::<usize>().prop_map(Op::Get),
        2 => any::<usize>().prop_map(Op::Delete),
        1 => Just(Op::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// The store behaves like a map from content hash to content, across reopen, and after
    /// every sequence of operations the files on disk are exactly the recorded blobs.
    #[test]
    fn the_store_matches_a_map_model(ops in proptest::collection::vec(op(), 1..25)) {
        let (_dir, root) = new_root();
        let mut store = Store::open(&root).unwrap();
        let mut model: BTreeMap<BlobId, Vec<u8>> = BTreeMap::new();
        let mut seen: Vec<Vec<u8>> = Vec::new();

        for op in ops {
            match op {
                Op::Put(bytes) => {
                    let id = store.put_blob(&bytes).unwrap();
                    prop_assert_eq!(id, BlobId::of(&bytes));
                    model.insert(id, bytes.clone());
                    seen.push(bytes);
                }
                Op::Get(n) if !seen.is_empty() => {
                    let id = BlobId::of(&seen[n % seen.len()]);
                    prop_assert_eq!(store.get_blob(&id).unwrap(), model.get(&id).cloned());
                    let len = model.get(&id).map(|bytes| bytes.len() as u64);
                    prop_assert_eq!(store.blob_len(&id).unwrap(), len);
                }
                Op::Delete(n) if !seen.is_empty() => {
                    let id = BlobId::of(&seen[n % seen.len()]);
                    let existed = model.remove(&id).is_some();
                    prop_assert_eq!(store.delete_blob(&id).unwrap(), existed);
                }
                Op::Get(_) | Op::Delete(_) => {}
                Op::Reopen => {
                    drop(store);
                    store = Store::open(&root).unwrap();
                    prop_assert_eq!(store.recovery(), &RecoveryReport::default());
                }
            }
        }

        for (id, bytes) in &model {
            prop_assert_eq!(store.get_blob(id).unwrap(), Some(bytes.clone()));
        }
        drop(store);
        let recorded = assert_files_match_rows(&root);
        prop_assert_eq!(recorded, model.keys().copied().collect::<BTreeSet<_>>());
        prop_assert!(assert_no_dangling_rows(&root).len() == model.len());
    }
}
