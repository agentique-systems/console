//! The burst number of an output cell (spec §4.5 rule 2, schema v3): kept with the cell's
//! output stream across a reopen, set once.

mod common;

use anyhow::Result;
use common::notebook;
use console_domain::ids::CellId;
use console_domain::output::OutputSource;
use console_domain::time::Timestamp;
use console_store::{Store, StoreError};

#[test]
fn an_output_cell_keeps_its_burst_number_and_never_changes_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let (burst, startup) = (CellId::new(), CellId::new());
    let first = nb.document.append_output_cell(burst, nb.kernel.id(), Timestamp(5))?;
    let second = nb.document.append_output_cell(startup, nb.kernel.id(), Timestamp(6))?;

    let mut txn = store.begin()?;
    txn.apply_delta(&first)?;
    txn.apply_delta(&second)?;
    txn.set_output_burst(burst, 7)?;
    // The number it has: nothing changes. Another one: refused, and the transaction goes on.
    txn.set_output_burst(burst, 7)?;
    let changed = txn.set_output_burst(burst, 8);
    assert!(matches!(changed, Err(StoreError::Constraint { .. })), "{changed:?}");
    let unknown = txn.set_output_burst(CellId::new(), 1);
    assert!(matches!(unknown, Err(StoreError::NotFound { .. })), "{unknown:?}");
    txn.commit()?;
    drop(store);

    let store = Store::open(&root)?;
    assert_eq!(store.output_burst(burst)?, Some(7));
    assert_eq!(store.output_burst(startup)?, None, "a cell without a burst number");
    assert!(store.stream_size(OutputSource::Cell(burst)).is_ok());
    assert!(matches!(store.output_burst(CellId::new()), Err(StoreError::NotFound { .. })));
    Ok(())
}
