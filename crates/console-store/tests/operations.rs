//! Durable operation IDs (spec §7.5, ADR-112): recorded with the change they answer, loaded by
//! the next daemon within the window, pruned by time.

mod common;

use anyhow::Result;
use common::notebook;
use console_domain::ids::RunId;
use console_domain::time::Timestamp;
use console_store::{HistoryQuery, NewHistoryEntry, OperationRecord, Store, StoreError};

fn record(byte: u8, at: u64) -> OperationRecord {
    OperationRecord { id: [byte; 16], kind: 7, answer: vec![byte, 1, 2], at: Timestamp(at) }
}

#[test]
fn an_operation_is_durable_exactly_when_its_change_is() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let nb = notebook(&mut store);
    let entry = |text: &str| NewHistoryEntry {
        run: RunId::new(),
        surface: nb.surface.id,
        workspace: None,
        text: text.into(),
        cwd: None,
        submitted_at: Timestamp(1),
    };

    let mut txn = store.begin()?;
    txn.add_history(&entry("committed"))?;
    txn.remember_operation(&record(1, 1_000))?;
    txn.commit()?;

    // A daemon that dies before the commit: neither the change nor the operation is kept.
    let mut txn = store.begin()?;
    txn.add_history(&entry("lost"))?;
    txn.remember_operation(&record(2, 1_001))?;
    drop(txn);
    drop(store);

    let store = Store::open(&root)?;
    assert_eq!(store.operations(Timestamp(0))?, [record(1, 1_000)]);
    let history = store.history(&HistoryQuery::default())?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].text, "committed");
    Ok(())
}

#[test]
fn operations_are_loaded_from_a_time_on_pruned_before_one_and_replaced_when_reused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::open(&dir.path().join("store"))?;
    let mut txn = store.begin()?;
    for (byte, at) in [(3, 3_000), (1, 1_000), (2, 2_000)] {
        txn.remember_operation(&record(byte, at))?;
    }
    // An ID reused after the daemon forgot it replaces the record: never a failure.
    txn.remember_operation(&record(1, 4_000))?;
    let no_kind = txn.remember_operation(&OperationRecord { kind: 0, ..record(9, 1) });
    assert!(matches!(no_kind, Err(StoreError::Invalid { .. })), "{no_kind:?}");
    txn.commit()?;

    assert_eq!(
        store.operations(Timestamp(2_000))?,
        [record(2, 2_000), record(3, 3_000), record(1, 4_000)]
    );
    let mut txn = store.begin()?;
    assert_eq!(txn.prune_operations(Timestamp(2_500))?, 1);
    txn.commit()?;
    assert_eq!(store.operations(Timestamp(0))?, [record(3, 3_000), record(1, 4_000)]);
    Ok(())
}
