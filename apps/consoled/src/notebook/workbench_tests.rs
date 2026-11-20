//! Workspaces, views, layouts, surfaces, and the lifecycle rules without I/O (spec §2.2, §3.9,
//! §3.10; Scenario L).

use std::time::Duration;

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{DocumentId, KernelSessionId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::{
    KernelExit, KernelLevel, KernelState, LaunchSpec, Profile, TerminalSize,
};
use console_domain::time::Timestamp;
use console_domain::workspace::lifecycle::close_impact;
use console_domain::workspace::{Axis, LayoutNode, Pane, ScrollAnchor, Surface, View, placements};
use console_protocol::client::pb;
use console_protocol::common::{ErrorCode, WireId, pb as common_pb};
use console_protocol::host::{HostCommand, HostEvent, HostStatus};

use super::*;
use crate::notebook::{Effect, HostRequest, Tunables};
use crate::storage::Step;

type Request = pb::client_message::Body;

const HOST: console_protocol::ProtocolVersion = console_protocol::host::CURRENT;

fn at(ms: u64) -> Now {
    Now { wall: Timestamp(ms), mono: tokio::time::Instant::now() }
}

fn size() -> TerminalSize {
    TerminalSize::new(80, 24).expect("a valid size")
}

/// A notebook with a Full-level profile and no workspace.
fn notebook() -> (Notebook, ProfileId) {
    let mut notebook = Notebook::new(Tunables::default());
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
    let id = profile.id;
    notebook.profiles.insert(id, profile);
    (notebook, id)
}

/// A surface of `profile` with its document.
fn surface(notebook: &mut Notebook, profile: ProfileId, title: &str) -> SurfaceId {
    let surface = Surface::new(SurfaceId::new(), title.into(), DocumentId::new(), profile)
        .expect("a valid surface");
    let id = surface.id;
    notebook.documents.insert(surface.document, Document::new(surface.document, id));
    notebook.surfaces.insert(id, surface);
    id
}

/// Starts the surface's kernel, connects its fresh host, and says hello: an idle kernel.
fn running(notebook: &mut Notebook, surface: SurfaceId) -> KernelSessionId {
    let (info, _) = notebook.start_kernel(surface, size(), None, at(1)).expect("started");
    let status = HostStatus {
        kernel_session: info.id,
        launched: false,
        next_seq: 1,
        size: size(),
        run: None,
        last_input_seq: 0,
    };
    notebook.host_connected(info.id, &status, HOST, at(2));
    let hello = HostEvent::KernelHello { level: KernelLevel::Full, cwd: None };
    notebook.host_event(info.id, 1, hello, 0, at(3));
    assert_eq!(notebook.live(info.id).session().state(), KernelState::Idle);
    info.id
}

/// The kernel exits and its host task ends: only its record is kept.
fn exited(notebook: &mut Notebook, kernel: KernelSessionId, seq: u64) {
    let exit = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(50) };
    notebook.host_event(kernel, seq, exit, 0, at(50));
    notebook.host_closed(kernel);
    notebook.host_task_ended(kernel);
}

fn serve(notebook: &mut Notebook, request: Request, now: Now) -> Result<(Answer, Plan), ErrorCode> {
    notebook.serve(&request, now).expect("served").map_err(|error| error.code)
}

fn pane(surface: SurfaceId) -> Pane {
    Pane::new(surface)
}

fn row(panes: Vec<Pane>) -> LayoutNode {
    let share = 1.0 / panes.len() as f32;
    let children = panes.into_iter().map(|p| (share, LayoutNode::single(p))).collect();
    LayoutNode::Split { axis: Axis::Horizontal, children }
}

fn create_workspace(notebook: &mut Notebook, name: &str) -> WorkspaceId {
    let request =
        Request::CreateWorkspace(pb::CreateWorkspace { name: name.into(), roots: vec![] });
    let (Answer::Workspace(workspace), _) = serve(notebook, request, at(1)).unwrap() else {
        panic!("a workspace")
    };
    WorkspaceId::from_wire(&workspace.id).unwrap()
}

fn create_view(notebook: &mut Notebook, workspace: WorkspaceId, layout: LayoutNode) -> ViewId {
    let request = Request::CreateView(pb::CreateView {
        workspace: workspace.to_wire(),
        name: "View".into(),
        layout: Some((&layout).into()),
    });
    let (Answer::View(view), _) = serve(notebook, request, at(1)).unwrap() else {
        panic!("a view")
    };
    ViewId::from_wire(&view.id).unwrap()
}

fn close(view: &View, end: &[KernelSessionId]) -> Request {
    Request::CloseView(pb::CloseView {
        view: view.id.to_wire(),
        expected_revision: view.revision,
        end_kernels: end.iter().map(|k| k.to_wire()).collect(),
    })
}

fn commands(plan: &Plan) -> Vec<(KernelSessionId, HostCommand)> {
    plan.steps()
        .iter()
        .flat_map(|step| match step {
            Step::Effects(effects) => effects.iter().collect(),
            _ => Vec::new(),
        })
        .filter_map(|effect| match effect {
            Effect::Host { kernel, request: HostRequest::Command(command) } => {
                Some((*kernel, command.clone()))
            }
            _ => None,
        })
        .collect()
}

fn writes(plan: &Plan) -> Vec<&Write> {
    plan.steps()
        .iter()
        .flat_map(|step| match step {
            Step::Commit(commit) => commit.writes.iter().collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// The writes of the plan's last commit.
fn last_commit(plan: &Plan) -> Vec<&Write> {
    plan.steps()
        .iter()
        .rev()
        .find_map(|step| match step {
            Step::Commit(commit) if !commit.writes.is_empty() => {
                Some(commit.writes.iter().collect())
            }
            _ => None,
        })
        .unwrap_or_default()
}

#[test]
fn workspaces_and_views_are_created_renamed_and_stored_at_their_revisions() {
    let (mut notebook, profile) = notebook();
    let shell = surface(&mut notebook, profile, "Shell");

    let roots = vec![common_pb::EnvPath { wsl_distro: String::new(), path: "/src".into() }];
    let request = Request::CreateWorkspace(pb::CreateWorkspace { name: "Backend".into(), roots });
    let (answer, plan) = serve(&mut notebook, request, at(1)).unwrap();
    let Answer::Workspace(created) = answer else { panic!("a workspace") };
    assert_eq!((created.name.as_str(), created.revision, created.roots.len()), ("Backend", 1, 1));
    assert!(matches!(writes(&plan)[..], [Write::InsertWorkspace(_)]));
    let workspace = WorkspaceId::from_wire(&created.id).unwrap();

    // A name with a control character is malformed; a stale revision changes nothing.
    let bad =
        Request::CreateWorkspace(pb::CreateWorkspace { name: "a\u{1b}b".into(), roots: vec![] });
    assert_eq!(serve(&mut notebook, bad, at(1)).unwrap_err(), ErrorCode::Unsupported);
    let rename = |revision, name: &str| {
        Request::RenameWorkspace(pb::RenameWorkspace {
            workspace: workspace.to_wire(),
            expected_revision: revision,
            name: name.into(),
        })
    };
    assert_eq!(serve(&mut notebook, rename(7, "x"), at(2)).unwrap_err(), ErrorCode::StaleRevision);
    let (answer, plan) = serve(&mut notebook, rename(1, "Back end"), at(2)).unwrap();
    assert!(matches!(answer, Answer::Workspace(w) if w.revision == 2 && w.name == "Back end"));
    assert!(matches!(writes(&plan)[..], [Write::UpdateWorkspace(w, 1)] if w.revision == 2));

    // A view is appended to the sidebar order: the workspace's revision goes up with it.
    let request = Request::CreateView(pb::CreateView {
        workspace: workspace.to_wire(),
        name: "Development".into(),
        layout: Some((&LayoutNode::single(pane(shell))).into()),
    });
    let (answer, plan) = serve(&mut notebook, request, at(3)).unwrap();
    let Answer::View(view) = answer else { panic!("a view") };
    assert_eq!((view.revision, view.archived_at_ms), (1, None));
    let view = ViewId::from_wire(&view.id).unwrap();
    assert!(matches!(
        writes(&plan)[..],
        [Write::InsertView(v), Write::UpdateWorkspace(w, 2)] if v.id == view && w.views == [view]
    ));
    assert_eq!(notebook.workspaces.get(&workspace).unwrap().revision, 3);
    assert!(notebook.kernels.is_empty(), "creating a view starts no kernel (spec §2.1)");

    // Panes must show surfaces that exist; the workspace must exist.
    let unknown = Request::CreateView(pb::CreateView {
        workspace: workspace.to_wire(),
        name: "Other".into(),
        layout: Some((&LayoutNode::single(pane(SurfaceId::new()))).into()),
    });
    assert_eq!(serve(&mut notebook, unknown, at(4)).unwrap_err(), ErrorCode::NotFound);
    let nowhere = Request::CreateView(pb::CreateView {
        workspace: WorkspaceId::new().to_wire(),
        name: "Other".into(),
        layout: None,
    });
    assert_eq!(serve(&mut notebook, nowhere, at(4)).unwrap_err(), ErrorCode::NotFound);
    assert_eq!(notebook.views_of(workspace).len(), 1, "refusals change nothing");
    assert_eq!(notebook.workspaces.get(&workspace).unwrap().revision, 3);

    let rename = Request::RenameView(pb::RenameView {
        view: view.to_wire(),
        expected_revision: 1,
        name: "Dev".into(),
    });
    let (answer, plan) = serve(&mut notebook, rename, at(5)).unwrap();
    assert!(matches!(answer, Answer::View(v) if v.revision == 2 && v.name == "Dev"));
    assert!(matches!(writes(&plan)[..], [Write::UpdateView(v, 1)] if v.revision == 2));
}

/// Spec §3.9: a layout transaction carries the view's revision, is in canonical form, shows
/// existing surfaces, keeps the state of surviving panes, and never starts, suspends, or ends a
/// kernel session (a surface whose last pane goes is unplaced, its kernel detached).
#[test]
fn a_layout_transaction_is_revisioned_and_canonical_and_ends_no_kernel() {
    let (mut notebook, profile) = notebook();
    let (a, b) = (surface(&mut notebook, profile, "A"), surface(&mut notebook, profile, "B"));
    let kernel = running(&mut notebook, a);
    let workspace = create_workspace(&mut notebook, "W");
    let (pa, pb_) = (pane(a), pane(b));
    let view = create_view(&mut notebook, workspace, row(vec![pa.clone(), pb_.clone()]));
    let anchor = Some(ScrollAnchor { cell: console_domain::ids::CellId::new(), line: 3 });
    notebook.views.get_mut(&view).unwrap().set_pane_state(pb_.id, anchor, true).unwrap();

    let apply = |revision, layout: Option<&LayoutNode>| {
        Request::ApplyLayout(pb::ApplyLayout {
            view: view.to_wire(),
            expected_revision: revision,
            layout: layout.map(Into::into),
        })
    };
    // Only B is left: A's kernel keeps running, detached.
    let only_b = LayoutNode::single(Pane { scroll: None, follow: false, ..pb_.clone() });
    let (answer, plan) = serve(&mut notebook, apply(1, Some(&only_b)), at(10)).unwrap();
    let Answer::View(answered) = answer else { panic!("a view") };
    assert_eq!(answered.revision, 2);
    assert!(commands(&plan).is_empty(), "no kernel is touched");
    assert!(matches!(writes(&plan)[..], [Write::UpdateView(_, 1)]));
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Idle);
    assert!(!placements(notebook.views.values()).contains_key(&a), "A is unplaced");
    let kept = notebook.views.get(&view).unwrap().layout.clone().unwrap();
    assert_eq!(kept.pane(pb_.id).unwrap().scroll, anchor, "a surviving pane keeps its state");

    // The revision it was based on is stale now; refused, nothing changes.
    let both = row(vec![pa.clone(), pb_.clone()]);
    assert_eq!(
        serve(&mut notebook, apply(1, Some(&both)), at(11)).unwrap_err(),
        ErrorCode::StaleRevision
    );
    // A split with one child is not canonical; a pane of an unknown surface is not found.
    let lonely = LayoutNode::Split { axis: Axis::Vertical, children: vec![(1.0, only_b.clone())] };
    assert_eq!(
        serve(&mut notebook, apply(2, Some(&lonely)), at(11)).unwrap_err(),
        ErrorCode::Unsupported
    );
    let stranger = row(vec![pb_.clone(), pane(SurfaceId::new())]);
    assert_eq!(
        serve(&mut notebook, apply(2, Some(&stranger)), at(11)).unwrap_err(),
        ErrorCode::NotFound
    );
    assert_eq!(notebook.views.get(&view).unwrap().revision, 2);
    // A view may have no pane at all.
    let (answer, _) = serve(&mut notebook, apply(2, None), at(12)).unwrap();
    assert!(matches!(answer, Answer::View(v) if v.layout.is_none() && v.revision == 3));
    assert_eq!(notebook.live(kernel).session().state(), KernelState::Idle);
}

/// Spec §3.10 "Close view", Scenario L: the action ends exactly the kernels listed, each the
/// live kernel of a surface it leaves shown nowhere; a kernel also shown in another view is
/// never ended by it. A closed view is archived and reopens as it was.
#[test]
fn closing_a_view_ends_only_the_listed_kernels_of_surfaces_it_leaves_unplaced() {
    let (mut notebook, profile) = notebook();
    let (a, b) = (surface(&mut notebook, profile, "A"), surface(&mut notebook, profile, "B"));
    let (ka, kb) = (running(&mut notebook, a), running(&mut notebook, b));
    let workspace = create_workspace(&mut notebook, "W");
    let closing = create_view(&mut notebook, workspace, row(vec![pane(a), pane(b)]));
    let _other = create_view(&mut notebook, workspace, LayoutNode::single(pane(b)));

    // What a client's dialog shows, from the same function over the views it listed.
    let view = notebook.views.get(&closing).unwrap().clone();
    let impact = close_impact(&[&view], notebook.views.values());
    assert_eq!(
        (impact.exclusive.as_slice(), impact.shared.as_slice()),
        ([a].as_slice(), [b].as_slice())
    );

    // The shared kernel, or one of no affected surface, is not this action's to end.
    for end in [vec![kb], vec![ka, kb], vec![KernelSessionId::new()]] {
        assert_eq!(
            serve(&mut notebook, close(&view, &end), at(20)).unwrap_err(),
            ErrorCode::PermissionDenied
        );
    }
    let malformed = Request::CloseView(pb::CloseView {
        view: view.id.to_wire(),
        expected_revision: view.revision,
        end_kernels: vec![vec![1, 2, 3]],
    });
    assert_eq!(serve(&mut notebook, malformed, at(20)).unwrap_err(), ErrorCode::Unsupported);
    assert_eq!(notebook.views.get(&closing).unwrap(), &view, "refusals change nothing");

    // Keep running: the view is archived; both kernels run, A's detached.
    let (answer, plan) = serve(&mut notebook, close(&view, &[]), at(21)).unwrap();
    assert!(matches!(&answer, Answer::View(v) if v.archived_at_ms == Some(21) && v.revision == 2));
    assert!(commands(&plan).is_empty());
    assert!(
        notebook.live_kernel_of_surface(a).is_some()
            && notebook.live_kernel_of_surface(b).is_some()
    );
    assert!(!placements(notebook.views.values()).contains_key(&a));
    let closed = notebook.views.get(&closing).unwrap().clone();
    assert_eq!(serve(&mut notebook, close(&closed, &[]), at(22)).unwrap_err(), ErrorCode::Busy);

    // Reopened (the undo of a close) as it was; then closed with End for A.
    let reopen = |revision| {
        Request::ReopenView(pb::ReopenView { view: closing.to_wire(), expected_revision: revision })
    };
    assert_eq!(serve(&mut notebook, reopen(1), at(23)).unwrap_err(), ErrorCode::StaleRevision);
    let (answer, _) = serve(&mut notebook, reopen(2), at(23)).unwrap();
    assert!(matches!(&answer, Answer::View(v) if v.archived_at_ms.is_none() && v.revision == 3));
    assert_eq!(notebook.views.get(&closing).unwrap().layout, view.layout);
    assert_eq!(serve(&mut notebook, reopen(3), at(23)).unwrap_err(), ErrorCode::Busy, "open");

    let reopened = notebook.views.get(&closing).unwrap().clone();
    let (_, plan) = serve(&mut notebook, close(&reopened, &[ka]), at(24)).unwrap();
    assert_eq!(commands(&plan), vec![(ka, HostCommand::Terminate)]);
    assert!(matches!(notebook.live(ka).session().state(), KernelState::Ending(_)));
    assert_eq!(notebook.live(kb).session().state(), KernelState::Idle);
    // The view's change comes last, in the commit the operation ID goes into.
    assert!(
        matches!(last_commit(&plan)[..], [.., Write::UpdateView(v, 3)] if v.archived_at.is_some())
    );
}

/// Spec §3.10 "Delete workspace": as closing all its views; its views go, its surfaces stay.
#[test]
fn deleting_a_workspace_ends_only_the_listed_kernels_and_keeps_its_surfaces() {
    let (mut notebook, profile) = notebook();
    let (a, b) = (surface(&mut notebook, profile, "A"), surface(&mut notebook, profile, "B"));
    let (ka, kb) = (running(&mut notebook, a), running(&mut notebook, b));
    let doomed = create_workspace(&mut notebook, "Doomed");
    let kept = create_workspace(&mut notebook, "Kept");
    let gone = create_view(&mut notebook, doomed, row(vec![pane(a), pane(b)]));
    create_view(&mut notebook, kept, LayoutNode::single(pane(b)));
    let revision = notebook.workspaces.get(&doomed).unwrap().revision;
    let delete = |revision, end: &[KernelSessionId]| {
        Request::DeleteWorkspace(pb::DeleteWorkspace {
            workspace: doomed.to_wire(),
            expected_revision: revision,
            end_kernels: end.iter().map(|k| k.to_wire()).collect(),
        })
    };
    assert_eq!(
        serve(&mut notebook, delete(revision, &[kb]), at(30)).unwrap_err(),
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        serve(&mut notebook, delete(revision + 1, &[ka]), at(30)).unwrap_err(),
        ErrorCode::StaleRevision
    );

    let (answer, plan) = serve(&mut notebook, delete(revision, &[ka]), at(30)).unwrap();
    assert_eq!(answer, Answer::Done(pb::Done {}));
    assert_eq!(commands(&plan), vec![(ka, HostCommand::Terminate)]);
    assert!(
        matches!(last_commit(&plan)[..], [.., Write::DeleteWorkspace(w, r)] if *w == doomed && *r == revision)
    );
    assert!(!notebook.workspaces.contains_key(&doomed) && !notebook.views.contains_key(&gone));
    assert!(notebook.surfaces.contains_key(&a) && notebook.surfaces.contains_key(&b));
    assert_eq!(notebook.live(kb).session().state(), KernelState::Idle);
    // Deleting every workspace never brings the first run's default workspace back.
    let kept_revision = notebook.workspaces.get(&kept).unwrap().revision;
    let delete_kept = Request::DeleteWorkspace(pb::DeleteWorkspace {
        workspace: kept.to_wire(),
        expected_revision: kept_revision,
        end_kernels: Vec::new(),
    });
    serve(&mut notebook, delete_kept, at(31)).unwrap();
    assert!(notebook.workspaces.is_empty());
    assert!(!notebook.needs_first_run());
}

/// Spec §3.10 "Delete surface": its kernel must have ended or be named; the surface goes once
/// its kernel has ended and its host task is over, with every pane that shows it.
#[test]
fn deleting_a_surface_waits_for_its_kernel_and_takes_its_panes_along() {
    let (mut notebook, profile) = notebook();
    let (a, b) = (surface(&mut notebook, profile, "A"), surface(&mut notebook, profile, "B"));
    let (ka, kb) = (running(&mut notebook, a), running(&mut notebook, b));
    let workspace = create_workspace(&mut notebook, "W");
    let shared = create_view(&mut notebook, workspace, row(vec![pane(a), pane(b)]));
    let alone = create_view(&mut notebook, workspace, LayoutNode::single(pane(a)));
    let alone_view = notebook.views.get(&alone).unwrap().clone();
    serve(&mut notebook, close(&alone_view, &[]), at(40)).unwrap();
    let document = notebook.surfaces.get(&a).unwrap().document;
    let delete = |revision, end: Option<KernelSessionId>| pb::DeleteSurface {
        surface: a.to_wire(),
        expected_revision: revision,
        end_kernel: end.map(|k| k.to_wire()).unwrap_or_default(),
    };
    let revision = notebook.surfaces.get(&a).unwrap().revision;
    let code = |result: Result<SurfaceDeletion, RemoteError>| result.unwrap_err().code;
    assert_eq!(code(notebook.delete_surface(&delete(revision, None), at(41))), ErrorCode::Busy);
    assert_eq!(
        code(notebook.delete_surface(&delete(revision, Some(kb)), at(41))),
        ErrorCode::PermissionDenied
    );
    assert_eq!(
        code(notebook.delete_surface(&delete(revision + 1, Some(ka)), at(41))),
        ErrorCode::StaleRevision
    );
    assert!(!notebook.is_deleting(a));

    let deletion = notebook.delete_surface(&delete(revision, Some(ka)), at(42)).unwrap();
    assert!(!deletion.done, "it waits for the kernel's end");
    assert_eq!(commands(&deletion.plan), vec![(ka, HostCommand::Terminate)]);
    assert!(notebook.is_deleting(a));
    // Meanwhile it takes no kernel, no title, and no pane; a second deletion waits too.
    let start =
        Request::StartKernel(pb::StartKernel { surface: a.to_wire(), size: None, cwd: None });
    assert_eq!(serve(&mut notebook, start, at(43)).unwrap_err(), ErrorCode::Busy);
    let rename = Request::RenameSurface(pb::RenameSurface {
        surface: a.to_wire(),
        expected_revision: revision,
        title: "x".into(),
    });
    assert_eq!(serve(&mut notebook, rename, at(43)).unwrap_err(), ErrorCode::Busy);
    let again = notebook.delete_surface(&delete(revision, Some(ka)), at(43)).unwrap();
    assert!(!again.done && again.plan.is_empty());
    // A layout transaction may keep the panes it has (a resize, say); none gets a new one.
    let current = notebook.views.get(&shared).unwrap().clone();
    let keep = Request::ApplyLayout(pb::ApplyLayout {
        view: shared.to_wire(),
        expected_revision: current.revision,
        layout: current.layout.as_ref().map(Into::into),
    });
    serve(&mut notebook, keep, at(43)).unwrap();
    let elsewhere = create_view(&mut notebook, workspace, LayoutNode::single(pane(b)));
    let add = Request::ApplyLayout(pb::ApplyLayout {
        view: elsewhere.to_wire(),
        expected_revision: 1,
        layout: Some((&row(vec![pane(b), pane(a)])).into()),
    });
    assert_eq!(serve(&mut notebook, add, at(43)).unwrap_err(), ErrorCode::Busy);

    // The kernel ends; its host task is not over yet: nothing can go.
    let exit = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(44) };
    notebook.host_event(ka, 2, exit, 0, at(44));
    assert!(notebook.ready_deletions().is_empty());
    notebook.host_closed(ka);
    notebook.host_task_ended(ka);
    assert_eq!(notebook.ready_deletions(), [a]);

    let _ = notebook.take_changes();
    let mut plan = Plan::default();
    notebook.finish_deletion(a, &mut plan);
    let written = writes(&plan);
    // Both views lose A's pane at a new revision; the empty one has no pane left.
    assert!(
        written.iter().any(
            |w| matches!(w, Write::UpdateView(v, _) if v.id == shared && v.panes().len() == 1)
        )
    );
    assert!(written.iter().any(|w| matches!(w, Write::UpdateView(v, _) if v.id == alone && v.layout.is_none() && v.archived_at.is_some())));
    assert!(
        matches!(written.last(), Some(Write::DeleteSurface(s, r)) if *s == a && *r == revision)
    );
    assert!(!notebook.surfaces.contains_key(&a) && notebook.document(document).is_none());
    assert!(notebook.kernels.values().all(|entry| entry.info().surface != a));
    assert_eq!(notebook.take_changes().deleted_documents, [document]);
    assert!(notebook.ready_deletions().is_empty() && !notebook.is_deleting(a));
    // B and its kernel are untouched.
    assert_eq!(notebook.live(kb).session().state(), KernelState::Idle);

    // A surface whose kernel has ended goes at once.
    exited(&mut notebook, kb, 2);
    let revision = notebook.surfaces.get(&b).unwrap().revision;
    let request = pb::DeleteSurface {
        surface: b.to_wire(),
        expected_revision: revision,
        end_kernel: kb.to_wire(),
    };
    let deletion = notebook.delete_surface(&request, at(60)).unwrap();
    assert!(deletion.done, "an ended kernel named is no obstacle");
    assert!(matches!(writes(&deletion.plan).last(), Some(Write::DeleteSurface(s, _)) if *s == b));
    assert!(notebook.surfaces.is_empty());
}

/// A restart waiting for the kernel the user ends is called off: no kernel starts on a surface
/// that is being deleted.
#[test]
fn a_restart_waiting_for_a_kernel_ended_for_a_deletion_never_starts() {
    let (mut notebook, profile) = notebook();
    let a = surface(&mut notebook, profile, "A");
    let old = running(&mut notebook, a);
    let (successor, _) = notebook.restart_kernel(a, size(), at(70)).unwrap();
    assert!(notebook.is_deferred(successor.id));
    let request = pb::DeleteSurface {
        surface: a.to_wire(),
        expected_revision: notebook.surfaces.get(&a).unwrap().revision,
        end_kernel: old.to_wire(),
    };
    let deletion = notebook.delete_surface(&request, at(71)).unwrap();
    assert!(!deletion.done);
    assert!(notebook.kernel(successor.id).is_none(), "the successor was dropped");
    let exit = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(72) };
    let plan = notebook.host_event(old, 2, exit, 0, at(72));
    assert!(
        !plan.steps().iter().any(|step| matches!(step, Step::Effects(e) if e.iter().any(|e| matches!(e, Effect::StartHost(_))))),
        "nothing starts"
    );
    notebook.host_closed(old);
    notebook.host_task_ended(old);
    assert_eq!(notebook.ready_deletions(), [a]);
}

/// Spec §3.10: a closed view is archived for 7 days *(tunable)*, then deleted with its panes.
#[test]
fn views_archived_for_their_time_are_deleted() {
    let (mut notebook, profile) = notebook();
    notebook.tunables.view_archive = Duration::from_millis(1_000);
    let a = surface(&mut notebook, profile, "A");
    let workspace = create_workspace(&mut notebook, "W");
    let first = create_view(&mut notebook, workspace, LayoutNode::single(pane(a)));
    let second = create_view(&mut notebook, workspace, LayoutNode::single(pane(a)));
    assert_eq!(notebook.archive_due(), None);
    let view = notebook.views.get(&first).unwrap().clone();
    serve(&mut notebook, close(&view, &[]), at(5_000)).unwrap();
    assert_eq!(notebook.archive_due(), Some(Timestamp(6_000)));

    let mut plan = Plan::default();
    assert!(!notebook.prune_archived(&mut plan, at(5_999)), "not before its time");
    assert!(plan.is_empty());
    let revision = notebook.workspaces.get(&workspace).unwrap().revision;
    assert!(notebook.prune_archived(&mut plan, at(6_000)));
    assert!(matches!(
        writes(&plan)[..],
        [Write::DeleteView(v, 2), Write::UpdateWorkspace(w, r)] if *v == first && w.views == [second] && *r == revision
    ));
    assert!(!notebook.views.contains_key(&first));
    assert_eq!(notebook.archive_due(), None);
    let reopen =
        Request::ReopenView(pb::ReopenView { view: first.to_wire(), expected_revision: 2 });
    assert_eq!(serve(&mut notebook, reopen, at(6_001)).unwrap_err(), ErrorCode::NotFound);
}
