//! Client protocol 2.3 in the notebook: run batches and the property of their rule, run marks,
//! runbook import, workspace settings and the clipboard setting of a surface, the default
//! profile and profiles detected on demand, paths and links, and the reason of a clear.

use console_domain::batch::stops_batch;
use console_domain::clipboard::ClipboardPolicy;
use console_domain::ids::{ViewId, WorkspaceId};
use console_domain::run::RunOrigin;
use console_domain::workspace::{LayoutNode, Pane, View, Workspace};
use console_protocol::common::{RemoteError, WireId, pb as common_pb};
use console_wsl::HostPathStyle;
use proptest::prelude::*;

use super::*;

type Answer = pb::server_message::Body;

/// A Full-level kernel on `surface`, connected and ready (its hello handled).
fn ready(notebook: &mut Notebook, surface: SurfaceId) -> KernelSessionId {
    let kernel = started(notebook, surface);
    let hello = HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None };
    notebook.host_event(kernel, 1, hello, 0, at(4));
    kernel
}

fn serve(notebook: &mut Notebook, request: Request) -> Result<(Answer, Plan), RemoteError> {
    notebook.serve(&request, at(10)).expect("the notebook serves it")
}

/// `n` command cells appended to `document`, each at its revision.
fn command_cells(notebook: &mut Notebook, document: DocumentId, n: usize) -> Vec<(CellId, u64)> {
    let mut cells = Vec::new();
    for i in 0..n {
        let after = notebook.document(document).unwrap().cells().last().map(|c| c.id.to_wire());
        let insert = pb::InsertCell {
            document: document.to_wire(),
            after: after.unwrap_or_default(),
            content: Some(pb::insert_cell::Content::Command(format!("step {i}"))),
        };
        let (answer, _) = serve(notebook, Request::InsertCell(insert)).expect("inserted");
        let Answer::Cell(cell) = answer else { panic!("a cell: {answer:?}") };
        cells.push((CellId::from_bytes(&cell.id).unwrap(), cell.revision));
    }
    cells
}

fn run_cells(
    notebook: &mut Notebook,
    document: DocumentId,
    cells: &[(CellId, u64)],
    continue_on_failure: bool,
) -> Result<(Vec<RunId>, Plan), RemoteError> {
    let request = pb::RunCells {
        document: document.to_wire(),
        cells: cells
            .iter()
            .map(|(cell, revision)| pb::CellAtRevision {
                cell: cell.to_wire(),
                expected_revision: *revision,
            })
            .collect(),
        continue_on_failure,
    };
    let (answer, plan) = serve(notebook, Request::RunCells(request))?;
    let Answer::RunsQueued(queued) = answer else { panic!("runs queued: {answer:?}") };
    Ok((console_protocol::client::runs_queued(&queued).unwrap(), plan))
}

fn submitted(plan: &Plan) -> Vec<RunId> {
    commands(plan)
        .into_iter()
        .filter_map(|command| match command {
            HostCommand::SubmitRun { run, .. } => Some(run),
            _ => None,
        })
        .collect()
}

fn removed(plan: &Plan) -> Vec<RunId> {
    deltas(plan)
        .into_iter()
        .flat_map(|delta| delta.changes.iter())
        .filter_map(|change| match change {
            console_domain::document::DocumentChange::RunRemoved(run) => Some(*run),
            _ => None,
        })
        .collect()
}

fn writes(plan: &Plan) -> Vec<&Write> {
    commits(plan).into_iter().flat_map(|commit| commit.writes.iter()).collect()
}

fn status() -> impl Strategy<Value = RunStatus> {
    prop_oneof![
        Just(RunStatus::Succeeded),
        (1i32..300).prop_map(RunStatus::Failed),
        Just(RunStatus::Interrupted),
        Just(RunStatus::Unknown),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Spec §3.6, client.md "Run batches": the runs of a batch run one at a time, in order; the
    /// first run that ends `INTERRUPTED` (whatever `continue_on_failure` says) or `FAILED`
    /// (unless the batch continues on failure) withdraws every later run in the plan of its
    /// end, and none of them is ever handed to the kernel. The batch is stored with its runs and
    /// deleted from the store once none of them is queued or running.
    #[test]
    fn a_batch_stops_at_its_first_failure_or_interrupt(
        statuses in proptest::collection::vec(status(), 1..10),
        continue_on_failure in any::<bool>(),
    ) {
        let (mut notebook, surface, document) = notebook(KernelLevel::Full);
        let kernel = ready(&mut notebook, surface);
        let cells = command_cells(&mut notebook, document, statuses.len());
        let (runs, plan) = run_cells(&mut notebook, document, &cells, continue_on_failure).unwrap();
        prop_assert_eq!(runs.len(), statuses.len());
        let stored = writes(&plan).into_iter().any(|w| {
            matches!(w, Write::InsertBatch(r, c) if *r == runs && *c == continue_on_failure)
        });
        prop_assert!(stored, "the batch is stored with its runs");
        let mut handed = submitted(&plan);
        prop_assert_eq!(&handed, &vec![runs[0]], "one run at a time, the first at once");
        let first_stop = statuses.iter().position(|s| stops_batch(*s, continue_on_failure));
        let mut seq = 2;
        let mut deleted = false;
        for (at_run, (run, status)) in runs.iter().zip(&statuses).enumerate() {
            prop_assert!(handed.contains(run), "run {} was handed before it starts", at_run);
            let started = HostEvent::RunStarted {
                run: *run,
                at: Timestamp(20),
                cwd: None,
                type_ahead_discarded: 0,
            };
            notebook.host_event(kernel, seq, started, 0, at(20));
            let finished = HostEvent::RunFinished {
                run: *run,
                at: Timestamp(21),
                status: *status,
                cwd: None,
                interactive: false,
            };
            let plan = notebook.host_event(kernel, seq + 1, finished, 0, at(21));
            seq += 2;
            handed.extend(submitted(&plan));
            deleted |= writes(&plan)
                .into_iter()
                .any(|w| matches!(w, Write::DeleteBatch(first) if *first == runs[0]));
            if first_stop == Some(at_run) {
                // Withdrawn in the plan of this end, before any of them could be handed.
                let later = runs[at_run + 1..].to_vec();
                prop_assert_eq!(removed(&plan), later.clone());
                let doc = notebook.document(document).unwrap();
                prop_assert!(later.iter().all(|r| doc.run(*r).is_none()));
                prop_assert_eq!(notebook.live(kernel).session().queued().count(), 0);
                break;
            }
        }
        let ran = first_stop.map_or(runs.len(), |at| at + 1);
        prop_assert_eq!(&handed, &runs[..ran].to_vec(), "no withdrawn run is ever handed over");
        prop_assert!(deleted, "the batch is deleted from the store once done");
        prop_assert!(notebook.batches.is_empty());
    }
}

/// A batch is all or nothing: a stale revision, a cell that is not a command cell, a cell
/// listed twice, or no kernel that takes runs refuse the whole batch and change nothing.
#[test]
fn a_refused_batch_changes_nothing() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let cells = command_cells(&mut notebook, document, 3);
    let error = run_cells(&mut notebook, document, &cells, false).unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy, "no live kernel");
    let kernel = ready(&mut notebook, surface);
    let seq = notebook.document(document).unwrap().seq();

    let mut stale = cells.clone();
    stale[2].1 += 1;
    let error = run_cells(&mut notebook, document, &stale, false).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    let twice = [cells[0], cells[1], cells[0]];
    let error = run_cells(&mut notebook, document, &twice, false).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    let insert = pb::InsertCell {
        document: document.to_wire(),
        after: Vec::new(),
        content: Some(pb::insert_cell::Content::Markdown("# notes".into())),
    };
    let (Answer::Cell(markdown), _) = serve(&mut notebook, Request::InsertCell(insert)).unwrap()
    else {
        panic!("a cell")
    };
    let markdown = (CellId::from_bytes(&markdown.id).unwrap(), markdown.revision);
    let error = run_cells(&mut notebook, document, &[cells[0], markdown], false).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported, "a Markdown cell does not run");

    let doc = notebook.document(document).unwrap();
    assert_eq!(doc.seq(), seq + 1, "only the Markdown cell was inserted");
    assert_eq!(doc.runs().count(), 0);
    assert_eq!(notebook.live(kernel).session().queued().count(), 0);
    assert!(notebook.batches.is_empty());

    // A Raw-level kernel takes no batch.
    let (mut raw, surface, document) = super::notebook(KernelLevel::Raw);
    let cells = command_cells(&mut raw, document, 1);
    started(&mut raw, surface);
    assert_eq!(run_cells(&mut raw, document, &cells, false).unwrap_err().code, ErrorCode::Busy);
}

/// The first run of an imported cell has origin `Runbook`, also in a batch; a cancelled run of
/// a batch does not stop it.
#[test]
fn a_batch_of_an_imported_runbook_marks_its_first_runs() {
    let (mut notebook, surface, _) = notebook(KernelLevel::Full);
    let profile = notebook.surfaces[&surface].profile;
    let import = pb::ImportRunbook {
        title: "deploy".into(),
        profile: profile.to_wire(),
        cells: ["build", "test", "ship"]
            .iter()
            .map(|text| pb::RunbookCell {
                content: Some(pb::runbook_cell::Content::Command((*text).into())),
            })
            .collect(),
    };
    let (Answer::Surface(imported), plan) =
        serve(&mut notebook, Request::ImportRunbook(import)).unwrap()
    else {
        panic!("a surface")
    };
    assert!(effects(&plan).is_empty(), "nothing runs and no kernel starts");
    let imported = SurfaceId::from_bytes(&imported.id).unwrap();
    let doc_id = notebook.surfaces[&imported].document;
    let cells: Vec<(CellId, u64)> = notebook.documents[&doc_id]
        .cells()
        .iter()
        .map(|cell| {
            assert!(cell.imported());
            (cell.id, cell.revision)
        })
        .collect();
    let kernel = ready(&mut notebook, imported);
    let (runs, _) = run_cells(&mut notebook, doc_id, &cells, false).unwrap();
    let doc = &notebook.documents[&doc_id];
    assert!(runs.iter().all(|run| doc.run(*run).unwrap().origin == RunOrigin::Runbook));
    assert!(doc.cells().iter().all(|cell| !cell.imported()), "a run clears the marker");
    // Cancelling a queued run does not stop the batch.
    let cancel = pb::CancelRun { document: doc_id.to_wire(), run: runs[1].to_wire() };
    serve(&mut notebook, Request::CancelRun(cancel)).unwrap();
    assert_eq!(notebook.live(kernel).session().queued().collect::<Vec<_>>(), [runs[2]]);
    assert_eq!(notebook.batches.len(), 1);
}

/// Spec §3.7: an import creates the surface and its document at once, bounded; nothing runs.
#[test]
fn a_runbook_import_is_atomic_bounded_and_runs_nothing() {
    let (mut notebook, surface, _) = notebook(KernelLevel::Full);
    let profile = notebook.surfaces[&surface].profile;
    let cells = |n: usize| {
        (0..n)
            .map(|i| pb::RunbookCell {
                content: Some(if i % 2 == 0 {
                    pb::runbook_cell::Content::Markdown(format!("## step {i}"))
                } else {
                    pb::runbook_cell::Content::Command(format!("echo {i}"))
                }),
            })
            .collect::<Vec<_>>()
    };
    let surfaces = notebook.surfaces.len();
    let too_many = pb::ImportRunbook {
        title: "big".into(),
        profile: profile.to_wire(),
        cells: cells(console_domain::limits::MAX_RUNBOOK_CELLS + 1),
    };
    let error = serve(&mut notebook, Request::ImportRunbook(too_many)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    let unknown = pb::ImportRunbook {
        title: "x".into(),
        profile: ProfileId::new().to_wire(),
        cells: cells(2),
    };
    let error = serve(&mut notebook, Request::ImportRunbook(unknown)).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(notebook.surfaces.len(), surfaces, "a refused import changes nothing");

    let import =
        pb::ImportRunbook { title: "ok".into(), profile: profile.to_wire(), cells: cells(5) };
    let (answer, plan) = serve(&mut notebook, Request::ImportRunbook(import)).unwrap();
    let Answer::Surface(created) = answer else { panic!("a surface") };
    let created = SurfaceId::from_bytes(&created.id).unwrap();
    let all = writes(&plan);
    assert_eq!(all.len(), 1, "one write: the surface with its document");
    let Write::InsertSurfaceWith(stored, document) = all[0] else { panic!("{all:?}") };
    assert_eq!(stored.id, created);
    assert_eq!((document.seq(), document.cells().len(), document.runs().count()), (0, 5, 0));
    assert_eq!(notebook.surfaces[&created].kernel, None, "no kernel starts");
    assert!(effects(&plan).is_empty());
}

/// Run marks on a finished run are stored as a delta; a repeat changes nothing.
#[test]
fn run_marks_change_a_finished_run_once() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = ready(&mut notebook, surface);
    let (run, _) = submit(&mut notebook, document, "make");
    let started =
        HostEvent::RunStarted { run, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 };
    notebook.host_event(kernel, 2, started, 0, at(5));
    let finished = HostEvent::RunFinished {
        run,
        at: Timestamp(6),
        status: RunStatus::Failed(2),
        cwd: None,
        interactive: false,
    };
    notebook.host_event(kernel, 3, finished, 0, at(6));
    let marks = |pinned| pb::SetRunMarks {
        document: document.to_wire(),
        run: run.to_wire(),
        pinned,
        bookmarked: true,
    };
    let (answer, plan) = serve(&mut notebook, Request::SetRunMarks(marks(true))).unwrap();
    let Answer::Run(wire) = answer else { panic!("a run") };
    assert!(wire.pinned && wire.bookmarked);
    assert_eq!(deltas(&plan).len(), 1);
    let (_, plan) = serve(&mut notebook, Request::SetRunMarks(marks(true))).unwrap();
    assert!(plan.is_empty(), "a repeat changes nothing");
    let unknown = pb::SetRunMarks { run: RunId::new().to_wire(), ..marks(false) };
    assert_eq!(
        serve(&mut notebook, Request::SetRunMarks(unknown)).unwrap_err().code,
        ErrorCode::NotFound
    );
}

/// The user's clear records its reason (client 2.3 `OutputSize.removed`).
#[test]
fn a_clear_records_its_reason() {
    let (mut notebook, surface, document) = notebook(KernelLevel::Full);
    let kernel = ready(&mut notebook, surface);
    let (run, _) = submit(&mut notebook, document, "ls");
    let started =
        HostEvent::RunStarted { run, at: Timestamp(5), cwd: None, type_ahead_discarded: 0 };
    notebook.host_event(kernel, 2, started, 0, at(5));
    let output = HostEvent::Output {
        stream: OutputStream::Run(run),
        first_line: 0,
        lines: vec![line("a"), line("b")],
        at: Timestamp(5),
    };
    notebook.host_event(kernel, 3, output, 10, at(5));
    let finished = HostEvent::RunFinished {
        run,
        at: Timestamp(6),
        status: RunStatus::Succeeded,
        cwd: None,
        interactive: false,
    };
    notebook.host_event(kernel, 4, finished, 0, at(6));
    let clear = pb::ClearOutput { scope: Some(pb::clear_output::Scope::Run(run.to_wire())) };
    let (_, plan) = serve(&mut notebook, Request::ClearOutput(clear)).unwrap();
    assert!(
        writes(&plan)
            .iter()
            .any(|w| matches!(w, Write::ClearOutput(OutputSource::Run(r), 2) if *r == run))
    );
    let size = notebook.document(document).unwrap().run(run).unwrap().output;
    assert_eq!(
        (size.first_line, size.removed),
        (2, Some(console_domain::output::OutputRemoval::Cleared))
    );
}

/// A workspace that shows `surface` in an open view, in the notebook.
fn workspace_showing(notebook: &mut Notebook, surface: SurfaceId) -> (WorkspaceId, ViewId) {
    let mut workspace = Workspace::new(WorkspaceId::new(), "w".into(), Vec::new()).unwrap();
    let layout = Some(LayoutNode::single(Pane::new(surface)));
    let view = View::new(ViewId::new(), workspace.id, "v".into(), layout).unwrap();
    workspace.views.push(view.id);
    let ids = (workspace.id, view.id);
    notebook.views.insert(view.id, view);
    notebook.workspaces.insert(workspace.id, workspace);
    ids
}

/// Spec §10.6, §12.2: settings at revision 0 are the defaults (with the daemon's clipboard
/// setting), each change at the next revision; a surface's clipboard setting is the strictest
/// of the workspaces whose open views show it.
#[test]
fn workspace_settings_change_at_their_revision_and_the_strictest_applies() {
    let (mut notebook, surface, _) = notebook(KernelLevel::Full);
    notebook.clipboard_default = ClipboardPolicy::Ask;
    let (first, _) = workspace_showing(&mut notebook, surface);
    let (second, _) = workspace_showing(&mut notebook, surface);
    let get = |workspace: WorkspaceId| {
        Request::GetWorkspaceSettings(pb::GetWorkspaceSettings { workspace: workspace.to_wire() })
    };
    let set = |workspace: WorkspaceId, expected_revision, policy| {
        Request::SetWorkspaceSettings(pb::SetWorkspaceSettings {
            workspace: workspace.to_wire(),
            expected_revision,
            clipboard: console_protocol::common::convert::clipboard_policy_to_wire(policy),
        })
    };
    let (Answer::WorkspaceSettings(defaults), plan) = serve(&mut notebook, get(first)).unwrap()
    else {
        panic!("settings")
    };
    assert!(plan.is_empty());
    assert_eq!(
        (defaults.revision, defaults.clipboard),
        (0, common_pb::ClipboardPolicy::Ask as i32)
    );

    let (answer, plan) = serve(&mut notebook, set(first, 0, ClipboardPolicy::Allow)).unwrap();
    let Answer::WorkspaceSettings(changed) = answer else { panic!("settings") };
    assert_eq!(changed.revision, 1);
    assert!(
        writes(&plan).iter().any(|w| matches!(w, Write::WorkspaceSettings(s) if s.revision == 1))
    );
    assert_eq!(notebook.clipboard_policy(surface), ClipboardPolicy::Ask, "the other is Ask");
    serve(&mut notebook, set(second, 0, ClipboardPolicy::Allow)).unwrap();
    assert_eq!(notebook.clipboard_policy(surface), ClipboardPolicy::Allow);
    serve(&mut notebook, set(first, 1, ClipboardPolicy::Deny)).unwrap();
    assert_eq!(notebook.clipboard_policy(surface), ClipboardPolicy::Deny, "the strictest");

    let stale = serve(&mut notebook, set(first, 1, ClipboardPolicy::Ask)).unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRevision);
    let unspecified = Request::SetWorkspaceSettings(pb::SetWorkspaceSettings {
        workspace: first.to_wire(),
        expected_revision: 2,
        clipboard: 0,
    });
    assert_eq!(serve(&mut notebook, unspecified).unwrap_err().code, ErrorCode::Unsupported);
    assert_eq!(
        serve(&mut notebook, get(WorkspaceId::new())).unwrap_err().code,
        ErrorCode::NotFound
    );

    // Shown nowhere: the daemon's own setting.
    notebook.clipboard_default = ClipboardPolicy::Deny;
    assert_eq!(notebook.clipboard_policy(SurfaceId::new()), ClipboardPolicy::Deny);
    // The daemon's Deny is a floor: workspaces set to Allow do not loosen it.
    serve(&mut notebook, set(first, 2, ClipboardPolicy::Allow)).unwrap();
    assert_eq!(notebook.clipboard_policy(surface), ClipboardPolicy::Deny, "--clipboard deny");
    notebook.clipboard_default = ClipboardPolicy::Ask;
    assert_eq!(notebook.clipboard_policy(surface), ClipboardPolicy::Allow);
}

/// Spec §10.6: any profile can be made the default; detection on demand adds and updates
/// profiles by their detection ID (a profile stored without one by its name, once) and deletes
/// none; with no default yet, the detected default becomes it.
#[test]
fn the_default_profile_and_profiles_detected_on_demand() {
    use console_platform::profiles::{DetectedProfile, Detection, ProfileSource, ShellFamily};
    let (mut notebook, _, _) = notebook(KernelLevel::Full);
    let known = notebook.profiles.values().next().unwrap().clone();
    let detected = |name: &str, program: &str| DetectedProfile {
        id: format!("host:{name}"),
        name: name.into(),
        family: ShellFamily::Other,
        source: ProfileSource::HostShell,
        launch: console_domain::LaunchSpec {
            env: ExecEnv::Host,
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
        },
        version: None,
        hidden: false,
        note: None,
    };
    let detection = Detection {
        profiles: vec![detected("Shell", "/bin/other"), detected("New", "/bin/new")],
        default_id: Some("host:New".into()),
        warnings: Vec::new(),
    };
    let (found, plan) = notebook.profiles_detected(&detection);
    assert_eq!(found.changed, [known.id], "the same name: its launch changed");
    assert_eq!(found.added.len(), 1);
    let added = found.added[0];
    assert_eq!(notebook.profiles[&known.id].launch.program, "/bin/other");
    assert_eq!(notebook.default_profile(), Some(added));
    assert!(
        writes(&plan).iter().any(|w| matches!(w, Write::DefaultProfile(Some(p)) if *p == added))
    );
    let (again, plan) = notebook.profiles_detected(&detection);
    assert!(again.added.is_empty() && again.changed.is_empty() && plan.is_empty());
    assert_eq!(notebook.detected.get(&known.id).map(String::as_str), Some("host:Shell"));

    // Found again by its detection ID, not by its name: a shell whose display name changed keeps
    // its profile, and another shell with that old name is a profile of its own.
    let renamed = Detection {
        profiles: vec![
            DetectedProfile { id: "host:Shell".into(), ..detected("Shell 2", "/bin/other") },
            DetectedProfile { id: "host:other".into(), ..detected("Shell", "/bin/third") },
        ],
        default_id: None,
        warnings: Vec::new(),
    };
    let (found, _) = notebook.profiles_detected(&renamed);
    assert!(found.changed.is_empty(), "same launch: {found:?}");
    assert_eq!(found.added.len(), 1);
    assert_ne!(found.added[0], known.id);
    assert_eq!(notebook.profiles[&known.id].launch.program, "/bin/other");

    let set = |profile: ProfileId| {
        Request::SetDefaultProfile(pb::SetDefaultProfile { profile: profile.to_wire() })
    };
    let (_, plan) = serve(&mut notebook, set(known.id)).unwrap();
    assert!(
        writes(&plan).iter().any(|w| matches!(w, Write::DefaultProfile(Some(p)) if *p == known.id))
    );
    assert_eq!(serve(&mut notebook, set(ProfileId::new())).unwrap_err().code, ErrorCode::NotFound);
    let list = Request::ListProfiles(pb::ListProfiles { after: Vec::new(), limit: 0 });
    let (Answer::Profiles(profiles), _) = serve(&mut notebook, list).unwrap() else {
        panic!("profiles")
    };
    assert_eq!(profiles.default_profile, known.id.to_wire());
    assert_eq!(profiles.profiles.len(), 3, "nothing is deleted");
}

/// Spec §13.4, §12.2 "Links": host to host is the path itself; a WSL2 distribution has no
/// session that can translate here; a link printed by a host kernel resolves to a local file
/// of this machine, never to a network or device path.
#[test]
fn paths_and_links_of_native_kernels() {
    let (mut notebook, surface, _) = notebook(KernelLevel::Full);
    let kernel = ready(&mut notebook, surface);
    let windows = HostPathStyle::NATIVE == HostPathStyle::Windows;
    let local = if windows { "C:\\work\\a.txt" } else { "/work/a.txt" };
    let host = console_domain::env::EnvPath::Host(local.into());
    let translate = |path: &console_domain::env::EnvPath, to: &ExecEnv| {
        Request::TranslatePath(pb::TranslatePath {
            path: Some(path.try_into().unwrap()),
            to: Some(to.into()),
        })
    };
    let (Answer::TranslatedPath(same), _) =
        serve(&mut notebook, translate(&host, &ExecEnv::Host)).unwrap()
    else {
        panic!("a path")
    };
    assert_eq!(console_domain::env::EnvPath::try_from(same.path.unwrap()).unwrap(), host);
    let wsl = ExecEnv::Wsl { distro: "Ubuntu".into() };
    assert_eq!(serve(&mut notebook, translate(&host, &wsl)).unwrap_err().code, ErrorCode::NotFound);
    let relative = console_domain::env::EnvPath::Host("-u".into());
    let error = serve(&mut notebook, translate(&relative, &ExecEnv::Host)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported, "never an option-like path");

    let resolve = |uri: &str| {
        Request::ResolveLink(pb::ResolveLink { kernel_session: kernel.to_wire(), uri: uri.into() })
    };
    let uri = if windows { "file:///C:/work/a%20b.txt" } else { "file://localhost/work/a%20b.txt" };
    let (Answer::ResolvedLink(link), _) = serve(&mut notebook, resolve(uri)).unwrap() else {
        panic!("a link")
    };
    let link = console_protocol::client::ResolvedLink::try_from(link).unwrap();
    let expected = if windows { "C:\\work\\a b.txt" } else { "/work/a b.txt" };
    assert_eq!(link.host_path, console_domain::env::EnvPath::Host(expected.into()));
    assert_eq!(link.path, link.host_path);
    for remote in [
        "file://server/share/doc.pdf",
        "file:////server/share/doc.pdf",
        "file:///%5C%5Cserver%5Cshare%5Cdoc.pdf",
        "file:///%2F%2Fserver/share",
    ] {
        let error = serve(&mut notebook, resolve(remote)).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported, "{remote}");
    }
    let unknown = Request::ResolveLink(pb::ResolveLink {
        kernel_session: KernelSessionId::new().to_wire(),
        uri: uri.into(),
    });
    assert_eq!(serve(&mut notebook, unknown).unwrap_err().code, ErrorCode::NotFound);
}
