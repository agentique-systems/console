//! Typed output items and their assets in the store (schema v8; spec §2.3, §9.1, §10.1, §10.2):
//! an item's descriptor with its document and its content beside it, assets recorded whole as
//! content-addressed blobs, read in parts, and gone with their item (or their session's end)
//! together with their blob once no asset needs it; and the migration from schema v7.

mod common;

use anyhow::Result;
use common::{blob_file, blob_rows, connection, notebook, record, start_run};
use console_domain::ids::{AssetId, ItemId};
use console_domain::item::{AssetRef, ItemState, OutputItem, Provenance};
use console_domain::kernel::KernelExit;
use console_domain::output::OutputSource;
use console_domain::time::Timestamp;
use console_store::{BlobId, MIGRATIONS, Store, StoredAsset, migrate};

fn descriptor(
    target: OutputSource,
    kernel: console_domain::ids::KernelSessionId,
    run: Option<console_domain::ids::RunId>,
    text: &str,
    assets: Vec<AssetRef>,
) -> OutputItem {
    OutputItem {
        id: ItemId::new(),
        target,
        kind: "console.table".into(),
        schema_version: 1,
        fallback_preview: text.into(),
        fallback_bytes: text.len() as u64,
        state: ItemState::Ok,
        payload_bytes: 2,
        assets,
        provenance: Provenance { kernel_session: kernel, run, producer_pid: Some(9) },
        created_at: Timestamp(20),
    }
}

/// Receives `bytes` as asset `asset` of the session in two parts and records it.
fn upload(store: &mut Store, nb: &common::Notebook, asset: AssetId, bytes: &[u8]) -> Result<()> {
    let mut upload = store.begin_asset(asset, bytes.len() as u64)?;
    let (first, second) = bytes.split_at(bytes.len() / 2);
    store.append_asset(&mut upload, first)?;
    assert!(!upload.is_complete());
    store.append_asset(&mut upload, second)?;
    assert!(store.append_asset(&mut upload, b"x").is_err(), "nothing past its size");
    let stored = StoredAsset {
        id: asset,
        kernel_session: nb.kernel.id(),
        document: nb.surface.document,
        item: None,
        media_type: "image/png".into(),
        size: bytes.len() as u64,
        created_at: Timestamp(15),
    };
    let mut txn = store.begin()?;
    txn.insert_asset(upload, &stored)?;
    txn.commit()?;
    Ok(())
}

/// An item and its content are stored with the delta that adds it and read back with the
/// document; its asset is a blob read in parts; the item's removal takes its asset and, once no
/// asset needs it, the blob, row and file.
#[test]
fn items_and_their_assets_are_stored_read_and_removed_together() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "make");
    let bytes: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
    let (asset, twin) = (AssetId::new(), AssetId::new());
    upload(&mut store, &nb, asset, &bytes)?;
    upload(&mut store, &nb, twin, &bytes)?;
    let blob = BlobId::of(&bytes);
    assert_eq!(blob_rows(&root), [(blob, 5000)], "the same bytes share one blob");
    assert!(blob_file(&root, &blob).is_file());

    let item = descriptor(
        OutputSource::Run(run),
        nb.kernel.id(),
        Some(run),
        "name\tms",
        vec![AssetRef { id: asset, media_type: "image/png".into(), size: 5000 }],
    );
    let deltas = nb.document.add_item(item.clone())?;
    let mut txn = store.begin()?;
    for delta in &deltas {
        txn.apply_delta(delta)?;
    }
    txn.set_item_content(item.id, "{}", "name\tms")?;
    txn.commit()?;
    assert_eq!(store.document(nb.surface.document)?, nb.document, "the descriptor reads back");
    assert_eq!(store.item_content(item.id)?, Some(("{}".into(), "name\tms".into())));
    assert_eq!(store.item_content(ItemId::new())?, None);

    let part = store.read_asset(asset, 4000, 768 * 1024)?.expect("the asset");
    assert_eq!((part.data.as_slice(), part.size), (&bytes[4000..], 5000));
    assert_eq!(store.read_asset(asset, 0, 10)?.expect("the asset").data, &bytes[..10]);
    assert!(store.read_asset(asset, 5000, 10)?.expect("the asset").data.is_empty());
    assert_eq!(store.read_asset(AssetId::new(), 0, 10)?, None);
    let held: Vec<(AssetId, Option<ItemId>)> =
        store.assets()?.into_iter().map(|a| (a.id, a.item)).collect();
    assert!(held.contains(&(asset, Some(item.id))) && held.contains(&(twin, None)));

    // The item goes with a clear of its run's output, and its asset with it; the blob stays
    // while the twin needs it.
    let cleared = nb.document.clear_output(OutputSource::Run(run), 0)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&cleared)?;
    txn.commit()?;
    assert_eq!(store.item_content(item.id)?, None);
    assert_eq!(store.read_asset(asset, 0, 1)?, None, "gone with its item");
    assert!(blob_file(&root, &blob).is_file(), "the twin still needs the blob");
    let mut txn = store.begin()?;
    assert!(txn.delete_asset(twin)?);
    txn.commit()?;
    assert!(blob_rows(&root).is_empty(), "the last asset took its blob's row");
    assert!(!blob_file(&root, &blob).exists(), "and its file");
    Ok(())
}

/// An asset no item names goes when its kernel session ends (`schema_v8.sql`), whatever ends it.
#[test]
fn a_sessions_unclaimed_assets_go_with_its_end() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let asset = AssetId::new();
    upload(&mut store, &nb, asset, b"pending bytes")?;
    nb.kernel.apply(console_domain::kernel::KernelEvent::Exited(KernelExit::Code(0)))?;
    let mut txn = store.begin()?;
    txn.update_kernel_session(&record(&nb.kernel))?;
    txn.commit()?;
    assert!(store.assets()?.is_empty());
    assert!(blob_rows(&root).is_empty());
    drop(store);
    // Nothing is left over for the next open either.
    let store = Store::open(&root)?;
    assert_eq!(store.recovery().orphans_removed, 0);
    Ok(())
}

/// Spec §10.2: a database of schema v7 with a document migrates to v8 with its data, and takes
/// items afterwards.
#[test]
fn a_v7_store_migrates_to_v8_with_its_documents() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "make");
    drop(store);
    // Back to v7: drop what v8 added, as a database of the previous build holds it.
    let conn = connection(&root);
    conn.execute_batch(
        "DROP TRIGGER kernel_sessions_end_assets; DROP TRIGGER assets_gone; \
         DROP TABLE blob_garbage; DROP TABLE assets; DROP TABLE items; \
         DELETE FROM schema_meta WHERE version = 8; PRAGMA user_version = 7;",
    )?;
    drop(conn);
    let mut conn = connection(&root);
    let report = migrate(&mut conn, &root.join("backups"), MIGRATIONS)?;
    assert_eq!((report.from, report.to), (7, 8));
    assert!(report.backup.is_some(), "the v7 database is backed up first");
    drop(conn);
    let mut store = Store::open(&root)?;
    assert_eq!(store.schema_version()?, 8);
    assert_eq!(store.document(nb.surface.document)?, nb.document, "the document survives");
    let item = descriptor(OutputSource::Run(run), nb.kernel.id(), Some(run), "after", Vec::new());
    let deltas = nb.document.add_item(item.clone())?;
    let mut txn = store.begin()?;
    for delta in &deltas {
        txn.apply_delta(delta)?;
    }
    txn.set_item_content(item.id, "{}", "after")?;
    txn.commit()?;
    assert_eq!(store.document(nb.surface.document)?, nb.document);
    Ok(())
}
