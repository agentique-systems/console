//! Deletion is crash-safe (spec §10.2, §10.5): rows are committed first, files removed
//! after; a crash at either failpoint leaves no row without its file, and the next open
//! collects the files whose rows are gone.

use console_domain::document::{Delta, DocumentChange};
use console_domain::ids::CellId;
use console_domain::kernel::{KernelEvent, KernelExit};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use tempfile::TempDir;

use crate::store::Failpoint;
use crate::testing::{
    Notebook, assert_chunk_files_match_rows, assert_no_row_without_its_chunk, files_under, line,
    notebook, record, start_run,
};
use crate::{Store, StoreError};

/// A store with one finished run that has two chunks of output, and a sealed background
/// output cell with one chunk.
fn with_output() -> (TempDir, std::path::PathBuf, Store, Notebook, CellId, CellId) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let mut store = Store::open(&root).unwrap();
    // Every publish closes its chunk, so the fixture has a chunk per publish (chunk format v2
    // keeps a chunk open for more frames until it reaches the open-chunk size).
    store.set_open_chunk_bytes(1);
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "build");
    let source = OutputSource::Run(run);
    let mut writer = store.output_writer(source).unwrap();
    for batch in 0..2u64 {
        let lines: Vec<_> = (batch * 1000..(batch + 1) * 1000).map(|i| line(0, i)).collect();
        writer.append(batch * 1000, &lines).unwrap();
        let mut txn = store.begin().unwrap();
        let size = txn.publish(&mut writer).unwrap();
        txn.commit().unwrap();
        let grown = nb.document.grow_output(source, size).unwrap();
        let mut txn = store.begin().unwrap();
        txn.apply_delta(&grown).unwrap();
        txn.commit().unwrap();
    }
    nb.kernel.run_finished(run).unwrap();
    let finished =
        nb.document.finish_run(run, RunStatus::Succeeded, Timestamp(20), None, false).unwrap();

    let background = CellId::new();
    let appended =
        nb.document.append_output_cell(background, nb.kernel.id(), Timestamp(30)).unwrap();
    let mut txn = store.begin().unwrap();
    txn.apply_delta(&finished).unwrap();
    txn.update_kernel_session(&record(&nb.kernel)).unwrap();
    txn.apply_delta(&appended).unwrap();
    txn.commit().unwrap();
    let bg = OutputSource::Cell(background);
    let mut writer = store.output_writer(bg).unwrap();
    writer.append(0, &[line(9, 0), line(9, 1)]).unwrap();
    let mut txn = store.begin().unwrap();
    let size = txn.publish(&mut writer).unwrap();
    txn.commit().unwrap();
    let grown = nb.document.grow_output(bg, size).unwrap();
    let sealed = nb.document.seal_output(background).unwrap();
    let mut txn = store.begin().unwrap();
    txn.apply_delta(&grown).unwrap();
    txn.apply_delta(&sealed).unwrap();
    txn.commit().unwrap();

    assert_eq!(store.document(nb.surface.document).unwrap(), nb.document);
    let command = nb.document.run(run).unwrap().cell;
    (dir, root, store, nb, command, background)
}

fn chunk_files(root: &std::path::Path) -> usize {
    files_under(&root.join("output")).len()
}

#[test]
fn the_fixture_has_output_in_three_chunks() {
    let (_dir, root, store, _nb, _command, _background) = with_output();
    drop(store);
    assert_eq!(assert_no_row_without_its_chunk(&root), 3);
    assert_chunk_files_match_rows(&root);
}

#[test]
fn a_sealed_or_finished_stream_takes_no_lines() {
    let (_dir, _root, store, nb, command, background) = with_output();
    let run = nb.document.runs().find(|r| r.cell == command).unwrap().id;
    for source in [OutputSource::Run(run), OutputSource::Cell(background)] {
        let err = store.output_writer(source).unwrap_err();
        assert!(matches!(err, StoreError::OutputClosed { .. }), "{err:?}");
    }
}

#[test]
fn deleting_a_cell_commits_rows_before_removing_files() {
    for fail in [Failpoint::BeforeCommit, Failpoint::AfterCommit] {
        let (_dir, root, mut store, mut nb, command, _background) = with_output();
        let revision = nb.document.cell(command).unwrap().revision;
        let deleted = nb.document.delete_cell(command, revision).unwrap();
        store.arm(Some(fail));
        let mut txn = store.begin().unwrap();
        txn.apply_delta(&deleted).unwrap();
        let err = txn.commit().unwrap_err();
        assert!(matches!(err, StoreError::Failpoint(hit) if hit == fail), "{err:?}");
        drop(store);

        // Never a row without its file, whichever side of the commit the crash fell on.
        let rows = assert_no_row_without_its_chunk(&root);
        assert_eq!(chunk_files(&root), 3, "{fail:?}: no file is removed before the commit");
        let store = Store::open(&root).unwrap();
        let recovery = store.recovery();
        assert_eq!(recovery.chunks_missing, 0);
        match fail {
            Failpoint::BeforeCommit => {
                assert_eq!(rows, 3);
                assert_eq!(recovery.chunk_orphans_removed, 0);
                assert!(store.document(nb.surface.document).unwrap().cell(command).is_some());
            }
            _ => {
                assert_eq!(rows, 1, "only the background chunk keeps its row");
                assert_eq!(recovery.chunk_orphans_removed, 2);
                assert_eq!(store.document(nb.surface.document).unwrap(), nb.document);
            }
        }
        drop(store);
        assert_chunk_files_match_rows(&root);
    }
}

#[test]
fn deleting_a_surface_removes_its_document_output_and_kernel_records() {
    let (_dir, root, mut store, mut nb, _command, _background) = with_output();

    // Refused while its kernel session is live (spec §3.10 "Delete surface").
    let mut txn = store.begin().unwrap();
    let err = txn.delete_surface(nb.surface.id, nb.surface.revision).unwrap_err();
    assert!(matches!(err, StoreError::Constraint { .. }), "{err:?}");
    drop(txn);

    nb.kernel.apply(KernelEvent::EndRequested).unwrap();
    nb.kernel.apply(KernelEvent::Exited(KernelExit::Code(0))).unwrap();
    store.arm(Some(Failpoint::AfterCommit));
    let mut txn = store.begin().unwrap();
    txn.update_kernel_session(&record(&nb.kernel)).unwrap();
    txn.delete_surface(nb.surface.id, nb.surface.revision).unwrap();
    assert!(matches!(txn.commit(), Err(StoreError::Failpoint(Failpoint::AfterCommit))));
    drop(store);

    assert_eq!(assert_no_row_without_its_chunk(&root), 0);
    let store = Store::open(&root).unwrap();
    assert_eq!(store.recovery().chunk_orphans_removed, 3);
    assert!(store.surfaces().unwrap().is_empty());
    assert!(store.kernel_sessions().unwrap().is_empty());
    let err = store.document(nb.surface.document).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }), "{err:?}");
    drop(store);
    assert_chunk_files_match_rows(&root);
}

#[test]
fn deleting_without_a_crash_removes_the_files_in_the_same_operation() {
    let (_dir, root, mut store, mut nb, command, background) = with_output();
    let revision = nb.document.cell(command).unwrap().revision;
    let deleted = nb.document.delete_cell(command, revision).unwrap();
    let mut txn = store.begin().unwrap();
    txn.apply_delta(&deleted).unwrap();
    let committed = txn.commit().unwrap();
    assert_eq!((committed.files_removed, committed.leftover), (2, 0));
    assert_eq!(chunk_files(&root), 1);

    // Clearing the background output (spec §3.10 "Clear output") removes its last file.
    let source = OutputSource::Cell(background);
    let lines = store.output_size(source).unwrap().lines;
    let cleared = nb.document.remove_output(source, lines).unwrap();
    let mut txn = store.begin().unwrap();
    let size = txn.remove_output(source, lines).unwrap();
    txn.apply_delta(&cleared).unwrap();
    assert_eq!(txn.commit().unwrap().files_removed, 1);
    assert_eq!((size.first_line, size.lines), (2, 2));
    assert_eq!(chunk_files(&root), 0);
    assert!(store.read_lines(source, 0..10).unwrap().lines.is_empty());
    assert_eq!(store.document(nb.surface.document).unwrap(), nb.document);
}

#[test]
fn a_failed_delta_forgets_the_files_it_scheduled_for_removal() {
    let (_dir, root, mut store, nb, command, _background) = with_output();
    let revision = nb.document.cell(command).unwrap().revision;
    let mut deleted = nb.document.clone().delete_cell(command, revision).unwrap();
    // The deletion schedules the run's two chunk files; the next change fails.
    deleted.changes.push(DocumentChange::CellDeleted(CellId::new()));
    let mut txn = store.begin().unwrap();
    let err = txn.apply_delta(&deleted).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }), "{err:?}");
    let committed = txn.commit().unwrap();
    assert_eq!((committed.files_removed, committed.leftover), (0, 0));
    assert_eq!(chunk_files(&root), 3, "no file of rows that still exist is removed");
    assert_eq!(store.document(nb.surface.document).unwrap(), nb.document);
    drop(store);
    assert_chunk_files_match_rows(&root);
}

#[test]
fn a_failure_that_cannot_be_undone_makes_the_transaction_refuse_to_commit() {
    let (_dir, _root, mut store, nb, _command, _background) = with_output();
    let kernel = nb.kernel.id();
    store.arm(Some(Failpoint::UndoFails));
    let mut txn = store.begin().unwrap();
    txn.set_acked_seq(kernel, 5).unwrap();
    let err = txn.set_acked_seq(console_domain::ids::KernelSessionId::new(), 1).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }), "{err:?}");
    assert!(matches!(txn.set_acked_seq(kernel, 6), Err(StoreError::TxnFailed)));
    assert!(matches!(txn.commit(), Err(StoreError::TxnFailed)));
    store.arm(None);
    assert_eq!(store.acked_seq(kernel).unwrap(), 0, "nothing was committed");
}

#[test]
fn a_stale_delta_is_refused_before_anything_is_written() {
    let (_dir, _root, mut store, nb, command, _background) = with_output();
    let stale = Delta {
        document: nb.surface.document,
        seq: nb.document.seq(),
        changes: vec![DocumentChange::CellDeleted(command)],
    };
    let mut txn = store.begin().unwrap();
    let err = txn.apply_delta(&stale).unwrap_err();
    assert!(
        matches!(err, StoreError::Stale { expected, actual } if actual == nb.document.seq() && expected + 1 == nb.document.seq()),
        "{err:?}"
    );
}
