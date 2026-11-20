//! Surfaces being deleted (spec §3.10 "Delete surface", schema v4): the mark is kept across a
//! reopen, written once, and goes with the surface.

mod common;

use anyhow::Result;
use common::{notebook, record};
use console_domain::ids::SurfaceId;
use console_domain::kernel::{KernelEvent, KernelExit};
use console_store::{Store, StoreError};

#[test]
fn a_surface_marked_as_being_deleted_stays_marked_until_it_is_deleted() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let other = notebook(&mut store);
    assert!(store.deleting_surfaces()?.is_empty());

    // Marked while its kernel is live, twice: one mark. An unknown surface is refused, and the
    // transaction goes on.
    let mut txn = store.begin()?;
    txn.mark_surface_deleting(nb.surface.id)?;
    txn.mark_surface_deleting(nb.surface.id)?;
    let unknown = txn.mark_surface_deleting(SurfaceId::new());
    assert!(matches!(unknown, Err(StoreError::NotFound { .. })), "{unknown:?}");
    txn.commit()?;
    drop(store);

    let mut store = Store::open(&root)?;
    assert_eq!(store.deleting_surfaces()?, [nb.surface.id], "kept across a reopen");

    // Its kernel ends; the surface goes, and its mark with it.
    nb.kernel.apply(KernelEvent::EndRequested)?;
    nb.kernel.apply(KernelEvent::Exited(KernelExit::Code(0)))?;
    let mut txn = store.begin()?;
    txn.update_kernel_session(&record(&nb.kernel))?;
    txn.delete_surface(nb.surface.id, nb.surface.revision)?;
    txn.commit()?;
    assert!(store.deleting_surfaces()?.is_empty());
    assert_eq!(store.surfaces()?, [other.surface]);
    Ok(())
}
