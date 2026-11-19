//! Metadata through the public API (spec §2, §3.6, §3.9, §3.10, §6.6, §7.4 kind 1, §10.2):
//! every entity round-trips across a reopen, revision-checked writes refuse stale revisions,
//! and the database refuses what breaks the invariants it can check.

mod common;

use std::path::PathBuf;

use anyhow::Result;
use common::{Notebook, notebook, profile, publish_lines, record, start_run};
use console_domain::document::{Delta, DocumentChange, NewCell, OutputCell, SystemNotice};
use console_domain::env::EnvPath;
use console_domain::ids::{CellId, KernelSessionId, PaneId, RunId, ViewId, WorkspaceId};
use console_domain::kernel::{KernelEvent, KernelExit, LostReason, TerminalSize};
use console_domain::output::{OutputSize, OutputSource};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use console_domain::workspace::{Edge, LayoutNode, Pane, ScrollAnchor, View, Workspace};
use console_store::{Store, StoreError};
use tempfile::TempDir;

fn open() -> (TempDir, PathBuf, Store) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = Store::open(&root).unwrap();
    (dir, root, store)
}

fn constraint(err: StoreError) -> String {
    match err {
        StoreError::Constraint { reason } => reason,
        other => panic!("expected a refused constraint, got {other:?}"),
    }
}

fn commit_delta(store: &mut Store, delta: &Delta) {
    let mut txn = store.begin().unwrap();
    txn.apply_delta(delta).unwrap();
    txn.commit().unwrap();
}

/// A failed operation leaves nothing behind, even when part of it was valid, and the
/// transaction goes on with the operations that succeeded (`Txn` savepoints).
#[test]
fn a_delta_that_fails_halfway_stores_nothing_and_the_transaction_goes_on() -> Result<()> {
    let (_dir, root, mut store) = open();
    let nb = notebook(&mut store);
    let kernel = nb.kernel.id();
    let mut ahead = nb.document.clone();
    let valid = ahead.insert_cell(CellId::new(), None, NewCell::Markdown("half".into()))?;
    let mut changes = valid.changes.clone();
    changes.push(DocumentChange::CellDeleted(CellId::new()));
    let half_valid = Delta { document: nb.surface.document, seq: valid.seq, changes };

    let mut txn = store.begin()?;
    txn.set_acked_seq(kernel, 3)?;
    let err = txn.apply_delta(&half_valid).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { what: "cell", .. }), "{err:?}");
    txn.set_acked_seq(kernel, 4)?;
    txn.commit()?;
    drop(store);

    let mut store = Store::open(&root)?;
    assert_eq!(store.document(nb.surface.document)?, nb.document, "nothing of the delta");
    assert_eq!(store.acked_seq(kernel)?, 4, "the operations around it are committed");
    // The valid part alone still applies at the same sequence number.
    commit_delta(&mut store, &valid);
    assert_eq!(store.document(nb.surface.document)?, ahead);
    Ok(())
}

/// C-2.0 host protocol: the daemon commits a queued run before it sends `submit_run`, so a
/// daemon that dies right after finds the run, and never loses one the kernel may execute.
#[test]
fn a_queued_run_committed_before_submission_survives_a_crash() -> Result<()> {
    let (_dir, root, mut store) = open();
    let mut nb = notebook(&mut store);
    let (cell, run) = (CellId::new(), RunId::new());
    let queued = nb.document.append_command(
        cell,
        run,
        nb.kernel.id(),
        "make all".into(),
        RunOrigin::User,
    )?;
    let mut txn = store.begin()?;
    txn.apply_delta(&queued)?;
    txn.commit()?;
    drop(store); // the daemon dies after the commit, before or after `submit_run`

    let store = Store::open(&root)?;
    let document = store.document(nb.surface.document)?;
    assert_eq!(document, nb.document);
    let stored = document.run(run).unwrap();
    assert_eq!((stored.status, stored.submitted_text.as_str()), (RunStatus::Queued, "make all"));
    Ok(())
}

// --- profiles ----------------------------------------------------------------------------

#[test]
fn profiles_round_trip_are_replaced_and_are_kept_while_a_surface_uses_them() -> Result<()> {
    let (_dir, root, mut store) = open();
    let mut spare = profile();
    spare.launch.cwd = Some(EnvPath::Host(std::env::temp_dir()));
    let nb = notebook(&mut store);
    let mut txn = store.begin()?;
    txn.put_profile(&spare)?;
    txn.commit()?;

    spare.name = "renamed".into();
    let mut txn = store.begin()?;
    txn.put_profile(&spare)?;
    txn.commit()?;
    drop(store);

    let mut store = Store::open(&root)?;
    let mut expected = vec![nb.profile.clone(), spare.clone()];
    expected.sort_by_key(|p| p.id);
    assert_eq!(store.profiles()?, expected);

    let mut txn = store.begin()?;
    let reason = constraint(txn.delete_profile(nb.profile.id).unwrap_err());
    assert!(reason.contains("FOREIGN KEY"), "{reason}");
    drop(txn);
    let mut txn = store.begin()?;
    assert!(txn.delete_profile(spare.id)?);
    assert!(!txn.delete_profile(spare.id)?);
    txn.commit()?;
    assert_eq!(store.profiles()?, [nb.profile]);
    Ok(())
}

// --- workspaces, views, panes, drafts ----------------------------------------------------

struct Layout {
    workspace: Workspace,
    views: Vec<View>,
    nb: Notebook,
}

/// A workspace with two views; the first shows the surface in two panes.
fn layout(store: &mut Store) -> Layout {
    let nb = notebook(store);
    let mut workspace = Workspace::new(
        WorkspaceId::new(),
        "Backend".into(),
        vec![EnvPath::Host(std::env::temp_dir())],
    )
    .unwrap();
    let mut first = Pane::new(nb.surface.id);
    first.scroll = Some(ScrollAnchor { cell: CellId::new(), line: 12 });
    let second = Pane::new(nb.surface.id);
    let mut tree = LayoutNode::single(first);
    tree.split(tree.panes()[0].id, Edge::Right, second).unwrap();
    let development =
        View::new(ViewId::new(), workspace.id, "Development".into(), Some(tree)).unwrap();
    let monitoring = View::new(ViewId::new(), workspace.id, "Monitoring".into(), None).unwrap();

    let mut txn = store.begin().unwrap();
    txn.insert_workspace(&workspace).unwrap();
    txn.insert_view(&development).unwrap();
    txn.insert_view(&monitoring).unwrap();
    let before = workspace.revision;
    workspace.add_view(development.id).unwrap();
    workspace.add_view(monitoring.id).unwrap();
    txn.update_workspace(&workspace, before).unwrap();
    txn.commit().unwrap();
    Layout { workspace, views: vec![development, monitoring], nb }
}

#[test]
fn workspaces_and_views_round_trip_with_layout_and_pane_state() -> Result<()> {
    let (_dir, root, mut store) = open();
    let Layout { workspace, views, .. } = layout(&mut store);
    drop(store);
    let store = Store::open(&root)?;
    assert_eq!(store.workspaces()?, std::slice::from_ref(&workspace));
    assert_eq!(store.views(workspace.id)?, views);
    assert!(store.views(WorkspaceId::new())?.is_empty());
    Ok(())
}

#[test]
fn a_stale_revision_is_refused_and_nothing_is_written() -> Result<()> {
    let (_dir, _root, mut store) = open();
    let Layout { mut workspace, mut views, nb } = layout(&mut store);

    // Two clients based their change on revision 2; the first one wins.
    let based_on = workspace.revision;
    let mut theirs = workspace.clone();
    theirs.rename(based_on, "Theirs".into())?;
    workspace.rename(based_on, "Ours".into())?;
    let mut txn = store.begin()?;
    txn.update_workspace(&theirs, based_on)?;
    txn.commit()?;
    let mut txn = store.begin()?;
    let err = txn.update_workspace(&workspace, based_on).unwrap_err();
    assert!(
        matches!(err, StoreError::Stale { expected, actual } if expected == based_on && actual == based_on + 1),
        "{err:?}"
    );
    drop(txn);
    assert_eq!(store.workspaces()?[0].name, "Theirs");

    // A layout transaction on a stale view revision (spec §3.9).
    let view = &mut views[0];
    let based_on = view.revision;
    let pane = view.panes()[1].id;
    view.edit_layout(based_on, |layout| layout.as_mut().unwrap().remove(pane).map(drop))?;
    let mut txn = store.begin()?;
    txn.update_view(view, based_on)?;
    txn.commit()?;
    let mut txn = store.begin()?;
    let err = txn.update_view(view, based_on).unwrap_err();
    assert!(matches!(err, StoreError::Stale { .. }), "{err:?}");
    let err = txn.update_view(view, view.revision).unwrap_err();
    assert!(matches!(err, StoreError::Invalid { .. }), "the revision must increase: {err:?}");
    drop(txn);

    // Unknown entities.
    let mut txn = store.begin()?;
    let err = txn.delete_view(ViewId::new(), 1).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { what: "view", .. }), "{err:?}");
    let mut surface = nb.surface.clone();
    surface.rename(surface.revision, "renamed".into())?;
    let err = txn.update_surface(&surface, surface.revision - 2).unwrap_err();
    assert!(matches!(err, StoreError::Stale { .. }), "{err:?}");
    Ok(())
}

#[test]
fn pane_state_is_last_writer_wins_and_never_makes_a_layout_transaction_stale() -> Result<()> {
    let (_dir, root, mut store) = open();
    let Layout { workspace, mut views, .. } = layout(&mut store);
    let view = &mut views[0];
    let pane = view.panes()[1].clone();
    let anchor = Some(ScrollAnchor { cell: CellId::new(), line: 99 });
    view.set_pane_state(pane.id, anchor, false)?;
    let moved = Pane { scroll: anchor, follow: false, ..pane.clone() };
    let mut txn = store.begin()?;
    txn.set_pane_state(view.id, &moved)?;
    let ghost = Pane::new(pane.surface);
    let err = txn.set_pane_state(view.id, &ghost).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { what: "pane", .. }), "{err:?}");
    txn.commit()?;
    assert_eq!(store.views(workspace.id)?[0], *view, "revision unchanged, state stored");

    // A layout transaction based on the same revision still applies.
    let based_on = view.revision;
    view.rename(based_on, "Dev".into())?;
    let mut txn = store.begin()?;
    txn.update_view(view, based_on)?;
    txn.commit()?;
    drop(store);
    assert_eq!(Store::open(&root)?.views(workspace.id)?[0], *view);
    Ok(())
}

#[test]
fn drafts_live_while_any_view_open_or_closed_holds_their_pane() -> Result<()> {
    let (_dir, root, mut store) = open();
    let Layout { mut workspace, mut views, .. } = layout(&mut store);
    let pane = views[0].panes()[0].clone();
    let draft = "git commit -m \"wip\"\n".repeat(1000);
    // Refused operations are undone and leave the transaction usable (`Txn` savepoints).
    let mut txn = store.begin()?;
    txn.set_pane_draft(pane.id, &draft)?;
    let err = txn.set_pane_draft(PaneId::new(), "x").unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }), "{err:?}");
    let err = txn.set_pane_draft(pane.id, "a\0b").unwrap_err();
    assert!(matches!(err, StoreError::Invalid { .. }), "{err:?}");
    txn.commit()?;
    assert_eq!(store.pane_draft(pane.id)?.as_deref(), Some(draft.as_str()));

    // Move the pane to the other view: add it there first, then remove it here.
    let (left, right) = views.split_at_mut(1);
    let (source, target) = (&mut left[0], &mut right[0]);
    let target_rev = target.revision;
    let pane_copy = pane.clone();
    target.edit_layout(target_rev, |layout| {
        *layout = Some(LayoutNode::single(pane_copy));
        Ok(())
    })?;
    let source_rev = source.revision;
    source.edit_layout(source_rev, |layout| layout.as_mut().unwrap().remove(pane.id).map(drop))?;
    let mut txn = store.begin()?;
    txn.update_view(target, target_rev)?;
    txn.update_view(source, source_rev)?;
    txn.commit()?;
    assert_eq!(store.pane_draft(pane.id)?.as_deref(), Some(draft.as_str()), "moved with its pane");

    // Closing the view keeps the pane and its draft; reopening finds them (spec §3.10).
    let rev = target.revision;
    target.archive(rev, Timestamp(5))?;
    let mut txn = store.begin()?;
    txn.update_view(target, rev)?;
    txn.commit()?;
    assert_eq!(store.pane_draft(pane.id)?.as_deref(), Some(draft.as_str()));
    let rev = target.revision;
    target.reopen(rev)?;
    let mut txn = store.begin()?;
    txn.update_view(target, rev)?;
    txn.commit()?;
    assert_eq!(store.views(workspace.id)?[1], *target);

    // Deleting the last view that holds the pane deletes the draft.
    let mut txn = store.begin()?;
    txn.delete_view(target.id, target.revision)?;
    let before = workspace.revision;
    workspace.views.retain(|v| *v != target.id);
    workspace.revision += 1;
    txn.update_workspace(&workspace, before)?;
    txn.commit()?;
    assert_eq!(store.pane_draft(pane.id)?, None);

    // An empty draft deletes the record; deleting the workspace deletes the rest.
    let other = views[0].panes()[0].id;
    let mut txn = store.begin()?;
    txn.set_pane_draft(other, "ls")?;
    txn.set_pane_draft(other, "")?;
    txn.commit()?;
    assert_eq!(store.pane_draft(other)?, None);
    let mut txn = store.begin()?;
    txn.set_pane_draft(other, "ls")?;
    txn.delete_workspace(workspace.id, workspace.revision)?;
    txn.commit()?;
    assert_eq!(store.pane_draft(other)?, None);
    drop(store);
    let store = Store::open(&root)?;
    assert!(store.workspaces()?.is_empty() && store.views(workspace.id)?.is_empty());
    assert_eq!(store.surfaces()?.len(), 1, "surfaces are not part of a workspace (spec §2.2)");
    Ok(())
}

#[test]
fn the_view_order_is_the_workspace_order() -> Result<()> {
    let (_dir, root, mut store) = open();
    let Layout { mut workspace, views, .. } = layout(&mut store);
    let before = workspace.revision;
    workspace.views.reverse();
    workspace.revision += 1;
    let mut txn = store.begin()?;
    txn.update_workspace(&workspace, before)?;
    txn.commit()?;
    drop(store);
    let store = Store::open(&root)?;
    assert_eq!(store.workspaces()?[0].views, [views[1].id, views[0].id]);
    let names: Vec<String> = store.views(workspace.id)?.into_iter().map(|v| v.name).collect();
    assert_eq!(names, ["Monitoring", "Development"]);

    // The list must name exactly the stored views.
    let mut store = store;
    let mut wrong = workspace.clone();
    wrong.views.push(ViewId::new());
    wrong.revision += 1;
    let mut txn = store.begin()?;
    let err = txn.update_workspace(&wrong, workspace.revision).unwrap_err();
    assert!(matches!(err, StoreError::Invalid { .. }), "{err:?}");
    Ok(())
}

#[test]
fn a_pane_always_shows_a_stored_surface() -> Result<()> {
    let (_dir, _root, mut store) = open();
    let Layout { workspace, .. } = layout(&mut store);
    let stray = View::new(
        ViewId::new(),
        workspace.id,
        "Stray".into(),
        Some(LayoutNode::single(Pane::new(console_domain::ids::SurfaceId::new()))),
    )?;
    let mut txn = store.begin()?;
    let reason = constraint(txn.insert_view(&stray).unwrap_err());
    assert!(reason.contains("FOREIGN KEY"), "{reason}");
    Ok(())
}

// --- surfaces and kernel sessions ---------------------------------------------------------

#[test]
fn a_surface_binds_at_most_one_live_kernel_session() -> Result<()> {
    let (_dir, root, mut store) = open();
    let mut nb = notebook(&mut store);
    let size = TerminalSize::new(80, 24)?;
    let second = console_domain::kernel::KernelSession::new(
        KernelSessionId::new(),
        nb.surface.id,
        nb.profile.launch.clone(),
        size,
    )?;
    let mut txn = store.begin()?;
    let reason = constraint(txn.insert_kernel_session(&record(&second)).unwrap_err());
    assert!(reason.contains("UNIQUE"), "{reason}");
    drop(txn);

    // Restart: the old session ends, a new one is bound, a notice is inserted (spec §6.6).
    nb.kernel.set_cwd(EnvPath::Host(std::env::temp_dir()))?;
    nb.kernel.apply(KernelEvent::Lost(LostReason::HostLost))?;
    let restarted = nb.kernel.restart(KernelSessionId::new())?;
    let notice = nb.document.append_notice(
        CellId::new(),
        SystemNotice::KernelRestarted { kernel_session: restarted.id() },
    )?;
    let before = nb.surface.revision;
    nb.surface.bind_kernel(&restarted, Some(&nb.kernel))?;
    let mut txn = store.begin()?;
    txn.update_kernel_session(&record(&nb.kernel))?;
    txn.insert_kernel_session(&record(&restarted))?;
    txn.update_surface(&nb.surface, before)?;
    txn.apply_delta(&notice)?;
    txn.commit()?;
    drop(store);

    let mut store = Store::open(&root)?;
    assert_eq!(store.surfaces()?, [nb.surface.clone()]);
    let records = store.kernel_sessions()?;
    assert_eq!(records, [record(&nb.kernel), record(&restarted)]);
    assert_eq!(records[1].info.cwd, nb.kernel.cwd().cloned(), "restart keeps the last cwd");
    assert_eq!(store.document(nb.surface.document)?, nb.document);

    // A final record never changes (spec §6.6).
    let mut changed = record(&nb.kernel);
    changed.runs_started += 1;
    let mut txn = store.begin()?;
    let reason = constraint(txn.update_kernel_session(&changed).unwrap_err());
    assert!(reason.contains("never may"), "{reason}");
    drop(txn);

    // A bound kernel session must be one of the surface's own.
    let foreign = notebook(&mut store);
    let mut surface = nb.surface.clone();
    let before = surface.revision;
    surface.kernel = Some(foreign.kernel.id());
    surface.revision += 1;
    let mut txn = store.begin()?;
    txn.update_surface(&surface, before)?;
    let reason = constraint(txn.commit().unwrap_err());
    assert!(reason.contains("FOREIGN KEY"), "{reason}");
    Ok(())
}

#[test]
fn the_acknowledged_sequence_never_goes_down() -> Result<()> {
    let (_dir, _root, mut store) = open();
    let nb = notebook(&mut store);
    let kernel = nb.kernel.id();
    assert_eq!(store.acked_seq(kernel)?, 0);
    let mut txn = store.begin()?;
    txn.set_acked_seq(kernel, 41)?;
    txn.commit()?;
    assert_eq!(store.acked_seq(kernel)?, 41);
    let mut txn = store.begin()?;
    constraint(txn.set_acked_seq(kernel, 40).unwrap_err());
    drop(txn);
    assert_eq!(store.acked_seq(kernel)?, 41);
    let mut txn = store.begin()?;
    let err = txn.set_acked_seq(KernelSessionId::new(), 1).unwrap_err();
    assert!(matches!(err, StoreError::NotFound { .. }), "{err:?}");
    drop(txn);
    assert_eq!(store.acked_seq(kernel)?, 41);
    Ok(())
}

#[test]
fn a_surface_still_shown_in_a_pane_is_not_deleted() -> Result<()> {
    let (_dir, _root, mut store) = open();
    let Layout { mut nb, .. } = layout(&mut store);
    nb.kernel.apply(KernelEvent::Exited(KernelExit::Code(0)))?;
    let mut txn = store.begin()?;
    txn.update_kernel_session(&record(&nb.kernel))?;
    let reason = constraint(txn.delete_surface(nb.surface.id, nb.surface.revision).unwrap_err());
    assert!(reason.contains("FOREIGN KEY"), "{reason}");
    Ok(())
}

// --- documents ----------------------------------------------------------------------------

/// Drives a document through every kind of operation, storing each delta as the daemon
/// would, and checks that the stored document is the in-memory one, across a reopen.
#[test]
fn a_document_stored_delta_by_delta_loads_as_the_same_document() -> Result<()> {
    let (_dir, root, mut store) = open();
    let mut nb = notebook(&mut store);
    let kernel = nb.kernel.id();

    // Startup output, collapsed in a System cell (spec §4.4 item 7).
    let startup = CellId::new();
    let output = OutputCell {
        kernel_session: kernel,
        started_at: Timestamp(1),
        output: OutputSize::default(),
        sealed: false,
    };
    let notice = nb.document.append_notice(startup, SystemNotice::StartupOutput(output))?;
    commit_delta(&mut store, &notice);
    publish_lines(&mut store, &mut nb, OutputSource::Cell(startup), 3, 0..4);
    let sealed = nb.document.seal_output(startup)?;
    commit_delta(&mut store, &sealed);

    let first = start_run(&mut store, &mut nb, "cargo build");
    publish_lines(&mut store, &mut nb, OutputSource::Run(first), 1, 0..1_200);
    nb.kernel.run_finished(first)?;
    let done = nb.document.finish_run(first, RunStatus::Failed(101), Timestamp(50), None, false)?;
    commit_delta(&mut store, &done);

    // Background output between runs (spec §4.5 rule 2).
    let background = CellId::new();
    let burst = nb.document.append_output_cell(background, kernel, Timestamp(60))?;
    commit_delta(&mut store, &burst);
    publish_lines(&mut store, &mut nb, OutputSource::Cell(background), 2, 0..3);
    let sealed = nb.document.seal_output(background)?;
    commit_delta(&mut store, &sealed);

    // Markdown inserted at the start, then in the middle; a command cell edited before it ran.
    let heading = CellId::new();
    let d = nb.document.insert_cell(heading, None, NewCell::Markdown("## Deploy".into()))?;
    commit_delta(&mut store, &d);
    let note = CellId::new();
    let d = nb.document.insert_cell(note, Some(startup), NewCell::Markdown("note".into()))?;
    commit_delta(&mut store, &d);
    let draft = CellId::new();
    let d = nb.document.insert_cell(draft, Some(note), NewCell::Command("cargo tset".into()))?;
    commit_delta(&mut store, &d);
    let d = nb.document.edit_cell(draft, 1, "cargo test".into())?;
    commit_delta(&mut store, &d);

    // Moves: to the start, to the end, and back.
    let last = nb.document.cells().last().unwrap().id;
    for (cell, after) in
        [(note, None), (heading, Some(last)), (heading, None), (draft, Some(heading))]
    {
        let d = nb.document.move_cell(cell, after)?;
        commit_delta(&mut store, &d);
    }

    // Run the edited cell twice ("run again", spec §3.6); queue a third and withdraw it.
    for _ in 0..2 {
        let revision = nb.document.cell(draft).unwrap().revision;
        let run = RunId::new();
        let queued = nb.document.run_cell(draft, revision, run, kernel, RunOrigin::Runbook)?;
        commit_delta(&mut store, &queued);
        nb.kernel.submit(run)?;
        nb.kernel.dispatch();
        let number = nb.kernel.run_started(run)?;
        let started = nb.document.start_run(
            run,
            number,
            Timestamp(70),
            Some(EnvPath::Host(std::env::temp_dir())),
            true,
            0,
        )?;
        commit_delta(&mut store, &started);
        nb.kernel.run_finished(run)?;
        let done = nb.document.finish_run(run, RunStatus::Succeeded, Timestamp(80), None, true)?;
        let mut txn = store.begin()?;
        txn.apply_delta(&done)?;
        txn.update_kernel_session(&record(&nb.kernel))?;
        txn.commit()?;
    }
    let revision = nb.document.cell(draft).unwrap().revision;
    let withdrawn = RunId::new();
    let queued = nb.document.run_cell(draft, revision, withdrawn, kernel, RunOrigin::User)?;
    commit_delta(&mut store, &queued);
    let removed = nb.document.remove_run(withdrawn)?;
    commit_delta(&mut store, &removed);

    // Delete the Markdown note; clear the first run's output (spec §3.10).
    let revision = nb.document.cell(note).unwrap().revision;
    let deleted = nb.document.delete_cell(note, revision)?;
    commit_delta(&mut store, &deleted);
    let source = OutputSource::Run(first);
    let lines = store.output_size(source)?.lines;
    let cleared = nb.document.remove_output(source, lines)?;
    let mut txn = store.begin()?;
    txn.remove_output(source, lines)?;
    txn.apply_delta(&cleared)?;
    txn.commit()?;

    assert_eq!(store.document(nb.surface.document)?, nb.document);
    drop(store);
    let store = Store::open(&root)?;
    let loaded = store.document(nb.surface.document)?;
    assert_eq!(loaded, nb.document);
    assert_eq!(loaded.seq(), nb.document.seq());
    assert_eq!(loaded.run(first).unwrap().output.first_line, 1_200, "output removed");
    Ok(())
}

#[test]
fn the_database_refuses_what_breaks_run_invariants() -> Result<()> {
    let (_dir, _root, mut store) = open();
    let mut nb = notebook(&mut store);
    let first = start_run(&mut store, &mut nb, "one");
    let stored = nb.document.run(first).unwrap().clone();

    // A second run of the same kernel session with the same execution number (spec §3.6).
    let cell = CellId::new();
    let twin = RunId::new();
    let mut doc = nb.document.clone();
    let queued = doc.append_command(cell, twin, nb.kernel.id(), "two".into(), RunOrigin::User)?;
    commit_delta(&mut store, &queued);
    let mut duplicate = doc.run(twin).unwrap().clone();
    duplicate.status = RunStatus::Running;
    duplicate.execution_number = stored.execution_number;
    duplicate.started_at = Some(Timestamp(11));
    let forged = Delta {
        document: nb.surface.document,
        seq: doc.seq() + 1,
        changes: vec![DocumentChange::RunUpdated(duplicate)],
    };
    let mut txn = store.begin()?;
    let reason = constraint(txn.apply_delta(&forged).unwrap_err());
    assert!(reason.contains("UNIQUE"), "{reason}");
    drop(txn);

    // A finished run never changes again (spec P-06).
    nb.kernel.run_finished(first)?;
    let done = doc.finish_run(first, RunStatus::Succeeded, Timestamp(20), None, false)?;
    commit_delta(&mut store, &done);
    let mut rewritten = doc.run(first).unwrap().clone();
    rewritten.status = RunStatus::Failed(1);
    let forged = Delta {
        document: nb.surface.document,
        seq: doc.seq() + 1,
        changes: vec![DocumentChange::RunUpdated(rewritten)],
    };
    let mut txn = store.begin()?;
    let reason = constraint(txn.apply_delta(&forged).unwrap_err());
    assert!(reason.contains("never may"), "{reason}");
    Ok(())
}
