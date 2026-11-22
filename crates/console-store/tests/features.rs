//! The state of client protocol 2.3 the store keeps (schema v7; spec §3.4, §3.6, §3.7, §10.3,
//! §10.6): run marks on finished runs, why output was removed, run batches, workspace settings,
//! the default profile, and a surface created with its imported document.

mod common;

use anyhow::Result;
use common::{connection, notebook, publish_lines, record, start_run};
use console_domain::clipboard::ClipboardPolicy;
use console_domain::document::{Document, NewCell};
use console_domain::ids::{CellId, DocumentId, RunId, SurfaceId, WorkspaceId};
use console_domain::output::{OutputRemoval, OutputSource};
use console_domain::run::{RunMarks, RunStatus};
use console_domain::time::Timestamp;
use console_domain::workspace::{Surface, Workspace, WorkspaceSettings};
use console_store::{Store, StoreError, StoredBatch};

/// A finished run's marks change, and nothing else of it does; a clear records its reason; both
/// survive a reopen.
#[test]
fn a_finished_run_takes_marks_and_a_clear_records_its_reason() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "make");
    let source = OutputSource::Run(run);
    publish_lines(&mut store, &mut nb, source, 0, 0..20);
    nb.kernel.run_finished(run)?;
    let done = nb.document.finish_run(run, RunStatus::Failed(2), Timestamp(30), None, false)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&done)?;
    txn.update_kernel_session(&record(&nb.kernel))?;
    txn.commit()?;

    let pinned = RunMarks { pinned: true, bookmarked: false };
    let marked = nb.document.set_run_marks(run, pinned)?.expect("a change");
    let mut txn = store.begin()?;
    txn.apply_delta(&marked)?;
    txn.commit()?;
    assert_eq!(store.document(nb.surface.document)?, nb.document);

    // The user's clear: the lines go with the reason recorded.
    let cleared = nb.document.clear_output(source, 20)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&cleared)?;
    let size = txn.clear_output(source, 20)?;
    txn.commit()?;
    assert_eq!((size.first_line, size.removed), (20, Some(OutputRemoval::Cleared)));
    drop(store);

    // Anything but the marks of a finished run is refused by the database itself.
    let conn = connection(&root);
    let body = conn.execute("UPDATE runs SET body = x'00' WHERE id = ?1", [run.to_bytes()]);
    assert!(body.is_err(), "a finished run's body never changes");
    let other = RunId::new().to_bytes();
    let id = conn.execute("UPDATE runs SET id = ?2 WHERE id = ?1", [run.to_bytes(), other]);
    assert!(id.is_err(), "nor its ID");
    conn.execute("UPDATE runs SET bookmarked = 1 WHERE id = ?1", [run.to_bytes()])?;
    conn.execute("UPDATE runs SET bookmarked = 0 WHERE id = ?1", [run.to_bytes()])?;
    drop(conn);

    let store = Store::open(&root)?;
    let stored = store.document(nb.surface.document)?;
    assert_eq!(stored, nb.document, "marks and the clear survive a reopen");
    let stored = stored.run(run).expect("the run");
    assert_eq!(stored.marks, pinned);
    assert_eq!(stored.output.removed, Some(OutputRemoval::Cleared));
    Ok(())
}

/// A batch is stored with its runs in order, read back, and deleted by name; a run deleted with
/// its cell leaves it, and the batch goes with its last run.
#[test]
fn run_batches_are_kept_until_deleted_or_their_runs_are_gone() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let mut nb = notebook(&mut store);
    let kernel = nb.kernel.id();
    let mut cells = Vec::new();
    let mut txn = store.begin()?;
    for text in ["one", "two", "three"] {
        let cell = CellId::new();
        let after = nb.document.cells().last().map(|c| c.id);
        txn.apply_delta(&nb.document.insert_cell(cell, after, NewCell::Command(text.into()))?)?;
        cells.push(cell);
    }
    txn.commit()?;
    let runs: Vec<RunId> = cells.iter().map(|_| RunId::new()).collect();
    let mut txn = store.begin()?;
    for (cell, run) in cells.iter().zip(&runs) {
        let revision = nb.document.cell(*cell).unwrap().revision;
        let queued = nb.document.run_cell(
            *cell,
            revision,
            *run,
            kernel,
            console_domain::run::RunOrigin::User,
        )?;
        txn.apply_delta(&queued)?;
    }
    txn.insert_batch(&runs, true)?;
    txn.commit()?;
    let batch = StoredBatch { first: runs[0], runs: runs.clone(), continue_on_failure: true };
    assert_eq!(store.run_batches()?, [batch]);

    // A run in two batches is refused, and the transaction stays usable.
    let mut txn = store.begin()?;
    assert!(txn.insert_batch(&runs[1..], false).is_err(), "a run is in one batch");
    txn.delete_batch(runs[0])?;
    txn.commit()?;
    assert!(store.run_batches()?.is_empty());

    // Withdrawn runs leave their batch; the batch goes with its last one.
    let mut txn = store.begin()?;
    txn.insert_batch(&runs, false)?;
    for run in &runs[1..] {
        txn.apply_delta(&nb.document.remove_run(*run)?)?;
    }
    txn.commit()?;
    let left = StoredBatch { first: runs[0], runs: vec![runs[0]], continue_on_failure: false };
    assert_eq!(store.run_batches()?, [left]);
    let mut txn = store.begin()?;
    txn.apply_delta(&nb.document.remove_run(runs[0])?)?;
    txn.commit()?;
    assert!(store.run_batches()?.is_empty(), "a batch goes with its last run");
    assert_eq!(store.document(nb.surface.document)?, nb.document);
    Ok(())
}

/// Workspace settings are stored once they differ from the defaults, each change at the next
/// revision, and go with their workspace; the default profile is one, stored, profile.
#[test]
fn workspace_settings_and_the_default_profile_are_kept() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let nb = notebook(&mut store);
    let workspace = Workspace::new(WorkspaceId::new(), "work".into(), Vec::new())?;
    let mut settings = WorkspaceSettings::defaults(workspace.id);
    // A profile no surface was created from: only being the default keeps it.
    let spare = common::profile();
    let mut txn = store.begin()?;
    txn.insert_workspace(&workspace)?;
    settings.set(0, ClipboardPolicy::Deny)?;
    txn.put_workspace_settings(&settings)?;
    txn.put_profile(&spare)?;
    txn.set_default_profile(Some(nb.profile.id))?;
    txn.set_default_profile(Some(spare.id))?;
    txn.commit()?;
    assert_eq!(store.workspace_settings()?, [settings]);
    assert_eq!(store.default_profile()?, Some(spare.id), "the last one set");

    // A detected profile keeps the ID detection gave its shell, one profile per ID.
    let mut txn = store.begin()?;
    txn.set_profile_detected(spare.id, "host:pwsh")?;
    assert!(txn.set_profile_detected(nb.profile.id, "host:pwsh").is_err(), "one per ID");
    assert!(txn.set_profile_detected(nb.profile.id, "").is_err());
    txn.put_profile(&spare)?;
    txn.commit()?;
    assert_eq!(store.profile_detections()?, [(spare.id, "host:pwsh".to_owned())], "kept");

    // A stale revision is refused; the next one is taken.
    let mut txn = store.begin()?;
    let stale = WorkspaceSettings { clipboard: ClipboardPolicy::Allow, ..settings };
    assert!(matches!(txn.put_workspace_settings(&stale), Err(StoreError::Stale { .. })));
    settings.set(1, ClipboardPolicy::Allow)?;
    txn.put_workspace_settings(&settings)?;
    // An unknown workspace or profile is refused.
    let orphan =
        WorkspaceSettings { revision: 1, ..WorkspaceSettings::defaults(WorkspaceId::new()) };
    assert!(txn.put_workspace_settings(&orphan).is_err());
    assert!(txn.set_default_profile(Some(console_domain::ids::ProfileId::new())).is_err());
    txn.commit()?;
    drop(store);
    let mut store = Store::open(&root)?;
    assert_eq!(store.workspace_settings()?, [settings], "kept across a reopen");
    assert_eq!(settings.revision, 2);

    // The default profile cannot be deleted while it is the default; settings go with their
    // workspace.
    let mut txn = store.begin()?;
    assert!(txn.delete_profile(spare.id).is_err(), "the default profile stays");
    txn.set_default_profile(None)?;
    assert!(txn.delete_profile(spare.id)?, "no longer the default");
    txn.delete_workspace(workspace.id, workspace.revision)?;
    txn.commit()?;
    assert_eq!(store.default_profile()?, None);
    assert!(store.workspace_settings()?.is_empty());
    Ok(())
}

/// Spec §3.7: an imported runbook's surface is stored with its document at sequence 0, its
/// cells in order and imported, atomically: a document that is not the surface's stores nothing.
#[test]
fn an_imported_document_is_stored_with_its_surface_at_once() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("store");
    let mut store = Store::open(&root)?;
    let nb = notebook(&mut store);
    let surface =
        Surface::new(SurfaceId::new(), "runbook".into(), DocumentId::new(), nb.profile.id)?;
    let cells = vec![
        (CellId::new(), NewCell::Markdown("# Deploy".into())),
        (CellId::new(), NewCell::Command("cargo build".into())),
        (CellId::new(), NewCell::Command("cargo test".into())),
    ];
    let document = Document::import(surface.document, surface.id, cells)?;

    let mut txn = store.begin()?;
    let wrong = Document::import(DocumentId::new(), surface.id, Vec::new())?;
    assert!(txn.insert_surface_with(&surface, &wrong).is_err());
    txn.insert_surface_with(&surface, &document)?;
    txn.commit()?;
    drop(store);
    let store = Store::open(&root)?;
    let stored = store.document(surface.document)?;
    assert_eq!(stored, document);
    assert_eq!(stored.seq(), 0);
    assert!(stored.cells()[1].imported() && stored.cells()[2].imported());
    assert!(store.surfaces()?.iter().any(|s| s.id == surface.id));
    Ok(())
}
