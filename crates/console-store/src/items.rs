//! Typed output items and their assets (schema v8; spec §2.3, §9.1, §9.5, §10.1; client.md
//! "Typed output items and assets").
//!
//! * An item's descriptor is document metadata: [`crate::Txn::apply_delta`] stores the
//!   `ItemAdded` change of a delta (its wire form) and removes an item with `ItemRemoved`; an
//!   item goes with its run, cell, or document by itself. Its content (the payload the daemon
//!   validated and the whole fallback text) is written in the same transaction
//!   ([`crate::Txn::set_item_content`]) and read with [`crate::Store::item_content`].
//! * An asset arrives in parts: [`crate::Store::begin_asset`] opens a temporary file,
//!   [`crate::Store::append_asset`] writes each part while its SHA-256 is computed, and
//!   [`crate::Txn::insert_asset`] publishes the whole as a content-addressed blob file (unless
//!   that content is stored already) and records the asset in the same transaction: file first,
//!   row second (spec §10.2). An `ItemAdded` names its assets, which then go with the item. Bytes
//!   are read in parts ([`crate::Store::read_asset`]).
//! * A blob goes when its last asset does: the transaction that removes the asset (by itself,
//!   or with its item, run, cell, or document) removes the blob's row at its commit and the file
//!   after it, so a crash leaves at worst a file without a row, which the next open removes.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::PathBuf;

use console_domain::ids::{AssetId, DocumentId, ItemId, KernelSessionId};
use console_domain::item::OutputItem;
use console_domain::output::OutputSource;
use console_domain::time::Timestamp;
use console_platform::fs::{RetryPolicy, retry_transient};
use console_protocol::common::pb;
use prost::Message as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use sha2::Sha256;

use crate::codec::{convert, decode, id};
use crate::store::Paths;
use crate::{BlobId, StoreError};

/// An asset as the store records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAsset {
    /// Its ID (the session host's).
    pub id: AssetId,
    /// The kernel session that uploaded it.
    pub kernel_session: KernelSessionId,
    /// The document of that kernel session's surface: whose quota it counts against.
    pub document: DocumentId,
    /// The item that names it, once one does.
    pub item: Option<ItemId>,
    /// Its media type.
    pub media_type: String,
    /// Its size in bytes.
    pub size: u64,
    /// When it was complete.
    pub created_at: Timestamp,
}

/// An asset being received ([`crate::Store::begin_asset`]): a temporary file and the running
/// digest of what was written to it.
pub struct AssetUpload {
    pub(crate) asset: AssetId,
    pub(crate) size: u64,
    pub(crate) written: u64,
    pub(crate) temp: PathBuf,
    pub(crate) file: Option<File>,
    pub(crate) hasher: Sha256,
}

impl std::fmt::Debug for AssetUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssetUpload")
            .field("asset", &self.asset)
            .field("size", &self.size)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

impl AssetUpload {
    /// The asset.
    #[must_use]
    pub fn asset(&self) -> AssetId {
        self.asset
    }

    /// Bytes written so far.
    #[must_use]
    pub fn written(&self) -> u64 {
        self.written
    }

    /// The asset's whole size.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Every byte has been written.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.written == self.size
    }

    /// Gives the upload up: its temporary file is removed (or, if that fails, by the next open).
    pub fn discard(self) {
        let AssetUpload { temp, file, .. } = self;
        drop(file);
        if let Err(error) = console_platform::fs::remove_file_retrying(&temp) {
            tracing::warn!(%error, "an unfinished asset could not be removed; the next open does");
        }
    }
}

/// Bytes of an asset ([`crate::Store::read_asset`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetBytes {
    /// The bytes read.
    pub data: Vec<u8>,
    /// The asset's whole size.
    pub size: u64,
}

/// `blobs/<first byte as 2 hex>/<64 hex>`.
pub(crate) fn blob_path(paths: &Paths, blob: &BlobId) -> PathBuf {
    let hex = blob.to_hex();
    paths.blobs.join(&hex[..2]).join(hex)
}

fn sql_size(what: &'static str, value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::invalid(what, "number out of range"))
}

/// Stores the descriptor of an item added to `document` and gives it the assets it names.
pub(crate) fn insert_item(
    tx: &Connection,
    document: DocumentId,
    item: &OutputItem,
) -> Result<(), StoreError> {
    item.validate().map_err(|err| StoreError::invalid("item", err))?;
    let (run, cell) = match item.target {
        OutputSource::Run(run) => (Some(run.to_bytes()), None),
        OutputSource::Cell(cell) => (None, Some(cell.to_bytes())),
    };
    let descriptor = pb::OutputItem::from(item).encode_to_vec();
    tx.prepare_cached(
        "INSERT INTO items (id, document, run, cell, descriptor) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![item.id.to_bytes(), document.to_bytes(), run, cell, descriptor])?;
    for asset in &item.assets {
        tx.prepare_cached(
            "UPDATE assets SET item = ?2 WHERE id = ?1 AND document = ?3 AND item IS NULL",
        )?
        .execute(params![asset.id.to_bytes(), item.id.to_bytes(), document.to_bytes()])?;
    }
    Ok(())
}

/// Removes an item of `document`, with its assets.
pub(crate) fn remove_item(
    tx: &Connection,
    document: DocumentId,
    item: ItemId,
) -> Result<(), StoreError> {
    let removed = tx
        .prepare_cached("DELETE FROM items WHERE id = ?1 AND document = ?2")?
        .execute(params![item.to_bytes(), document.to_bytes()])?;
    if removed == 0 {
        return Err(StoreError::not_found("item", item));
    }
    Ok(())
}

/// The descriptors of `document`'s items, in ID order (creation order).
pub(crate) fn document_items(
    conn: &Connection,
    document: DocumentId,
) -> Result<Vec<OutputItem>, StoreError> {
    let mut statement =
        conn.prepare_cached("SELECT descriptor FROM items WHERE document = ?1 ORDER BY id")?;
    let rows = statement.query_map([document.to_bytes()], |row| row.get::<_, Vec<u8>>(0))?;
    let mut items = Vec::new();
    for row in rows {
        items.push(convert("item", decode::<pb::OutputItem>("item", &row?)?)?);
    }
    Ok(items)
}

/// An item's payload and whole fallback text.
pub(crate) fn item_content(
    conn: &Connection,
    item: ItemId,
) -> Result<Option<(String, String)>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT payload, fallback FROM items WHERE id = ?1")?
        .query_row([item.to_bytes()], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?)
}

/// Every asset recorded.
pub(crate) fn assets(conn: &Connection) -> Result<Vec<StoredAsset>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, kernel_session, document, item, media_type, size, created_at_ms \
         FROM assets ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, [u8; 16]>(0)?,
            row.get::<_, [u8; 16]>(1)?,
            row.get::<_, [u8; 16]>(2)?,
            row.get::<_, Option<[u8; 16]>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
        ))
    })?;
    let mut assets = Vec::new();
    for row in rows {
        let (asset, kernel_session, document, item, media_type, size, created) = row?;
        assets.push(StoredAsset {
            id: id("asset", &asset)?,
            kernel_session: id("asset", &kernel_session)?,
            document: id("asset", &document)?,
            item: item.map(|item| id("asset", &item)).transpose()?,
            media_type,
            // The schema's CHECK keeps sizes positive.
            size: u64::try_from(size).unwrap_or(0),
            created_at: Timestamp(u64::try_from(created).unwrap_or(0)),
        });
    }
    Ok(assets)
}

/// Records a complete asset whose bytes are the blob `blob` of `size` bytes, whose file is in
/// place.
pub(crate) fn record_asset(
    tx: &Connection,
    asset: &StoredAsset,
    blob: &BlobId,
) -> Result<(), StoreError> {
    let size = sql_size("asset", asset.size)?;
    tx.prepare_cached("INSERT OR IGNORE INTO blobs (id, size, created_at_ms) VALUES (?1, ?2, ?3)")?
        .execute(params![
            blob.as_bytes().as_slice(),
            size,
            sql_size("asset", asset.created_at.0)?
        ])?;
    tx.prepare_cached(
        "INSERT INTO assets (id, kernel_session, document, item, blob, media_type, size, \
         created_at_ms) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        asset.id.to_bytes(),
        asset.kernel_session.to_bytes(),
        asset.document.to_bytes(),
        blob.as_bytes().as_slice(),
        asset.media_type,
        size,
        sql_size("asset", asset.created_at.0)?
    ])?;
    Ok(())
}

/// The recorded size of a blob, if it is recorded.
pub(crate) fn blob_size(tx: &Connection, blob: &BlobId) -> Result<Option<u64>, StoreError> {
    let size: Option<i64> = tx
        .prepare_cached("SELECT size FROM blobs WHERE id = ?1")?
        .query_row([blob.as_bytes().as_slice()], |row| row.get(0))
        .optional()?;
    Ok(size.map(|size| u64::try_from(size).unwrap_or(0)))
}

/// Removes the blobs that lost their last asset in this transaction: their rows now, their
/// files (added to `removals`) after the commit.
pub(crate) fn collect_blob_garbage(
    tx: &Connection,
    paths: &Paths,
    removals: &mut Vec<PathBuf>,
) -> Result<(), StoreError> {
    let garbage: Vec<[u8; 32]> = {
        let mut statement = tx.prepare_cached("SELECT id FROM blob_garbage")?;
        let rows = statement.query_map([], |row| row.get::<_, [u8; 32]>(0))?;
        rows.collect::<Result<_, _>>()?
    };
    for blob in garbage {
        let used: bool = tx
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM assets WHERE blob = ?1)")?
            .query_row([blob.as_slice()], |row| row.get(0))?;
        if !used {
            tx.prepare_cached("DELETE FROM blobs WHERE id = ?1")?.execute([blob.as_slice()])?;
            removals.push(blob_path(paths, &BlobId::from_bytes(blob)));
        }
    }
    tx.execute("DELETE FROM blob_garbage", [])?;
    Ok(())
}

/// Up to `max` bytes of `asset` from `offset`, with its size; `None` for an asset that is not
/// recorded, or whose file is gone or of another size than recorded (it reads as evicted).
pub(crate) fn read_asset(
    conn: &Connection,
    paths: &Paths,
    asset: AssetId,
    offset: u64,
    max: usize,
) -> Result<Option<AssetBytes>, StoreError> {
    let row: Option<([u8; 32], i64)> = conn
        .prepare_cached("SELECT blob, size FROM assets WHERE id = ?1")?
        .query_row([asset.to_bytes()], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((blob, size)) = row else { return Ok(None) };
    let size = u64::try_from(size).unwrap_or(0);
    let path = blob_path(paths, &BlobId::from_bytes(blob));
    let opened = retry_transient(&RetryPolicy::DEFAULT, || {
        let file = File::open(&path)?;
        let len = file.metadata()?.len();
        Ok((file, len))
    });
    let (mut file, len) = match opened {
        Ok(opened) => opened,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(StoreError::io("open", &path, err)),
    };
    if len != size {
        return Ok(None);
    }
    let want = size.saturating_sub(offset).min(u64::try_from(max).unwrap_or(u64::MAX));
    let mut data = Vec::with_capacity(usize::try_from(want).unwrap_or(0));
    file.seek(SeekFrom::Start(offset.min(size)))
        .map_err(|err| StoreError::io("seek", &path, err))?;
    file.take(want).read_to_end(&mut data).map_err(|err| StoreError::io("read", &path, err))?;
    Ok(Some(AssetBytes { data, size }))
}
