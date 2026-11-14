//! `Store` behavior through its public interface (spec §10.1, §10.2, §10.4).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use common::{
    assert_files_match_rows, assert_no_dangling_rows, blob_file, blob_rows, db_path, dirs_under,
    files_under,
};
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

// --- required test 4: fresh open, reopen ---------------------------------------------------

#[test]
fn fresh_open_creates_the_latest_schema_and_the_documented_layout() -> Result<()> {
    let (_dir, root) = new_root();
    let store = Store::open(&root)?;

    assert_eq!(latest(), 1, "this build's schema is v1");
    assert_eq!(store.schema_version()?, 1);
    assert_eq!((store.migration().from, store.migration().to), (0, 1));
    assert_eq!(store.migration().backup, None, "an empty database has nothing to back up");
    assert_eq!(*store.recovery(), RecoveryReport::default());
    assert!(store.root().is_absolute());
    drop(store);

    assert!(db_path(&root).is_file());
    let dirs: Vec<PathBuf> =
        dirs_under(&root).iter().map(|d| d.strip_prefix(&root).unwrap().to_path_buf()).collect();
    let expected =
        [PathBuf::from("backups"), PathBuf::from("blobs"), Path::new("blobs").join("tmp")];
    assert_eq!(dirs, expected);

    let conn = Connection::open(db_path(&root))?;
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(tables, ["blobs", "schema_meta"]);
    let applied: Vec<(u32, String)> = conn
        .prepare("SELECT version, name FROM schema_meta ORDER BY version")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(applied, [(1, MIGRATIONS[0].name.to_owned())]);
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
    assert!(root.join("console.db-wal").is_file(), "an open store writes to the WAL");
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

/// Spec §10.1: the store "is never accessed over `\\wsl.localhost`".
#[test]
fn a_root_inside_a_wsl_distribution_is_refused_without_touching_it() {
    // The distribution does not exist; a refusal that looked at the disk would fail or hang
    // differently.
    let root = Path::new(r"\\wsl.localhost\NoSuchDistro\home\user\console");
    if !console_platform::fs::is_wsl_share(root) {
        println!("skipped: this platform has no \\\\wsl.localhost share");
        return;
    }
    let err = Store::open(root).unwrap_err();
    assert!(matches!(&err, StoreError::WslLocation { path } if path == root), "{err:?}");
    assert!(err.to_string().contains("WSL"), "{err}");
}

// --- spec §10.4: user-only files ---------------------------------------------------------

#[test]
fn everything_the_store_creates_is_user_only() -> Result<()> {
    let (_dir, root) = new_root();
    let mut store = Store::open(&root)?;
    store.put_blob(b"private content")?;
    store.put_blob(&[7u8; 100_000])?;

    let everything = || {
        let mut entries = dirs_under(&root);
        entries.extend(files_under(&root));
        entries.push(root.clone());
        entries
    };

    // While the store is open, which includes SQLite's write-ahead log ...
    let while_open = everything();
    assert!(while_open.contains(&root.join("console.db-wal")));
    // root, backups, blobs, blobs/tmp, two shard directories, two blobs, database, WAL.
    assert!(while_open.len() >= 10, "expected the full layout, found {while_open:?}");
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

#[test]
fn an_existing_root_keeps_its_own_permissions_but_its_contents_are_private() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // The temp directory was not created by the store.
    let root = dir.path().to_path_buf();
    let mut store = Store::open(&root)?;
    let id = store.put_blob(b"inside a shared root")?;
    drop(store);

    assert!(is_private(&db_path(&root))?);
    assert!(is_private(&root.join("blobs"))?);
    assert!(is_private(&root.join("backups"))?);
    assert!(is_private(&blob_file(&root, &id))?);
    Ok(())
}

// --- blobs: required test 10 -------------------------------------------------------------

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
    assert_eq!(store.recovery().missing, [lost], "open reports rows without files");
    assert!(matches!(store.get_blob(&lost), Err(StoreError::BlobMissing { .. })));

    assert_eq!(store.put_blob(b"removed behind the store's back")?, lost);
    assert_eq!(store.get_blob(&lost)?.as_deref(), Some(&b"removed behind the store's back"[..]));
    drop(store);
    assert_eq!(assert_files_match_rows(&root).len(), 2);
    assert!(Store::open(&root)?.recovery().missing.is_empty());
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

// --- required test 11: long paths --------------------------------------------------------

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
    drop(store);

    let store = Store::open(&root)?;
    assert_eq!(*store.recovery(), RecoveryReport::default());
    assert_eq!(store.get_blob(&id)?.as_deref(), Some(&content[..]));
    drop(store);
    assert_eq!(assert_files_match_rows(&root).len(), 1);
    assert!(blob_file(&root, &id).as_os_str().len() > 330);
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
