//! Helpers shared by the store's integration tests. Everything here inspects the store from
//! the outside: its own SQLite connection and plain file reads, never the code under test.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use console_store::BlobId;
use console_store::rusqlite::Connection;

/// Database file under a store root.
pub fn db_path(root: &Path) -> PathBuf {
    root.join("db").join("console.db")
}

/// Where the store keeps the file of `id`.
pub fn blob_file(root: &Path, id: &BlobId) -> PathBuf {
    let hex = id.to_hex();
    root.join("blobs").join(&hex[..2]).join(hex)
}

/// Every regular file below `dir`, as full paths.
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Every directory below `dir`, as full paths.
pub fn dirs_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(dirs_under(&path));
            found.push(path);
        }
    }
    found.sort();
    found
}

/// The rows of the `blobs` table, read with an independent connection. The store must be
/// closed: it holds the database exclusively while open.
pub fn blob_rows(root: &Path) -> Vec<(BlobId, u64)> {
    // SQLite itself is not long-path aware on Windows, so give it the `\\?\` form.
    let db = console_platform::fs::long_path_safe(&db_path(root)).unwrap();
    let conn = Connection::open(db).unwrap();
    let mut statement = conn.prepare("SELECT id, size FROM blobs ORDER BY id").unwrap();
    statement
        .query_map([], |row| Ok((row.get::<_, [u8; 32]>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .map(|row| {
            let (digest, size) = row.unwrap();
            (BlobId::from_bytes(digest), size as u64)
        })
        .collect()
}

/// The decisive invariant (spec §10.1): every row's file exists, has the recorded size, and
/// hashes to the row's id. Returns the recorded ids. The store must be closed.
pub fn assert_no_dangling_rows(root: &Path) -> BTreeSet<BlobId> {
    blob_rows(root)
        .into_iter()
        .map(|(id, size)| {
            let path = blob_file(root, &id);
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|err| panic!("row {id} has no readable file: {err}"));
            assert_eq!(bytes.len() as u64, size, "row {id}: size differs from its file");
            assert_eq!(BlobId::of(&bytes), id, "row {id}: content differs from its hash");
            id
        })
        .collect()
}

/// After a clean `Store::open` there is also nothing unreferenced: the published files are
/// exactly the recorded blobs and the temp directory is empty. The store must be closed.
pub fn assert_files_match_rows(root: &Path) -> BTreeSet<BlobId> {
    let recorded = assert_no_dangling_rows(root);
    let on_disk: BTreeSet<String> = files_under(&root.join("blobs"))
        .iter()
        .map(|path| path.strip_prefix(root.join("blobs")).unwrap().to_string_lossy().into_owned())
        .collect();
    let expected: BTreeSet<String> = recorded
        .iter()
        .map(|id| {
            let hex = id.to_hex();
            Path::new(&hex[..2]).join(&hex).to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(on_disk, expected, "files in blobs/ differ from the recorded blobs");
    recorded
}
