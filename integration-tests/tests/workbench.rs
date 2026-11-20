//! The workbench through the daemon and real session hosts (spec §2.2, §3.9, §3.10, §10.4;
//! Scenarios L and M): several surfaces with kernels in two views, layout transactions, the
//! lifecycle rules of closing a view and deleting a surface, a kernel restarted after `exit`,
//! and a daemon restart that keeps every workspace, view, layout, and pane state.
//!
//! Every scenario seeds the store of a daemon on a channel of its own, starts that daemon as a
//! child of the test, and drives it through `console-client`. Kernels are Raw-level runs of the
//! helper executable (`it-client kernel wait`), except for Scenario M, which needs a shell that
//! reports its working directory: the machine's default shell at Full level (PowerShell on
//! Windows, bash elsewhere). Afterwards no session host may be left registered.
//!
//! **What a dialog lists.** C-2.1 has no query for "the kernels this action would end or
//! detach": a client computes it from `list_workspaces`, `list_views`, `list_surfaces`, and
//! `list_kernel_sessions` with `console_domain::workspace::lifecycle::close_impact`, the
//! function the daemon applies too ([`dialog`]).
//!
//! On Windows a test inside cargo's job cannot start hosts detached: the scenarios then print a
//! visible `SKIP` (run them with `remote run --direct-nextest`).

use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::Client;
use console_domain::document::{CellKind, SystemNotice};
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::{KernelExit, KernelLevel, KernelSessionInfo, KernelState, LaunchSpec};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_domain::workspace::lifecycle::close_impact;
use console_domain::workspace::{Axis, LayoutNode, Pane, Surface, View, Workspace};
use console_integration_tests::harness::{DaemonHarness, STEP, wait_until};
use console_integration_tests::notebook::{
    Answer, HostsGuard, Request, Seeded, call, host_refused, kernel_sessions, raw_kernel, refused,
    seed, start_kernel, store_root, stored_document, stored_lines, wait_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::pb;
use console_protocol::common::{ErrorCode, WireId, pb as common_pb};

fn main() {
    let scenarios: &[Scenario] = &[
        ("surfaces_with_kernels_in_two_views_survive_a_daemon_restart", two_views),
        ("closing_a_view_ends_only_the_kernels_the_user_chose", close_view),
        ("a_deleted_surface_goes_with_its_kernel_and_its_panes", delete_surface),
        ("deleting_a_workspace_ends_only_the_kernels_the_user_chose", delete_workspace),
        ("a_view_archived_for_its_time_is_deleted", archive_expiry),
        ("a_kernel_restarted_after_exit_starts_in_the_last_directory", restart_after_exit),
    ];
    runner::main(scenarios)
}

// --- helpers ------------------------------------------------------------------------------------

/// Runs `body` against a daemon whose store holds a surface of a profile with `launch`.
/// Afterwards no session host may be left registered; one that is (a failed scenario) is ended.
fn with_notebook(
    tag: &str,
    launch: LaunchSpec,
    body: impl FnOnce(&mut DaemonHarness, &Seeded) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut harness = DaemonHarness::without_daemon(tag)?;
    let seeded = seed(&harness, launch)?;
    let hosts = HostsGuard::new(&harness);
    let result = body(&mut harness, &seeded);
    let log = harness.log_tail();
    if harness.daemon_running() {
        // A scenario that failed before it stopped its daemon.
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

fn create_surface(client: &Client, profile: ProfileId, title: &str) -> anyhow::Result<Surface> {
    let body = Request::CreateSurface(pb::CreateSurface {
        profile: profile.to_wire(),
        title: title.into(),
    });
    let Answer::Surface(surface) = call(client, body)? else { bail!("expected a surface") };
    Ok(Surface::try_from(surface)?)
}

fn create_view(
    client: &Client,
    workspace: WorkspaceId,
    name: &str,
    layout: &LayoutNode,
) -> anyhow::Result<View> {
    let body = Request::CreateView(pb::CreateView {
        workspace: workspace.to_wire(),
        name: name.into(),
        layout: Some(layout.into()),
    });
    let Answer::View(view) = call(client, body)? else { bail!("expected a view") };
    Ok(View::try_from(view)?)
}

fn apply_layout(view: ViewId, revision: u64, layout: Option<&LayoutNode>) -> Request {
    Request::ApplyLayout(pb::ApplyLayout {
        view: view.to_wire(),
        expected_revision: revision,
        layout: layout.map(Into::into),
    })
}

fn close_request(view: &View, end: &[KernelSessionId]) -> Request {
    Request::CloseView(pb::CloseView {
        view: view.id.to_wire(),
        expected_revision: view.revision,
        end_kernels: end.iter().map(|kernel| kernel.to_wire()).collect(),
    })
}

/// A split of `surfaces` side by side (or one above the other), each in a pane of its own.
fn split(axis: Axis, surfaces: &[SurfaceId]) -> LayoutNode {
    let share = 1.0 / surfaces.len() as f32;
    let children =
        surfaces.iter().map(|surface| (share, LayoutNode::single(Pane::new(*surface)))).collect();
    LayoutNode::Split { axis, children }
}

fn workspaces(client: &Client) -> anyhow::Result<Vec<Workspace>> {
    let mut all = Vec::new();
    let mut after = Vec::new();
    loop {
        let body = Request::ListWorkspaces(pb::ListWorkspaces { after, limit: 0 });
        let Answer::Workspaces(page) = call(client, body)? else { bail!("expected workspaces") };
        for workspace in page.workspaces {
            all.push(Workspace::try_from(workspace)?);
        }
        if !page.more {
            return Ok(all);
        }
        after = all.last().map(|w: &Workspace| w.id.to_wire()).unwrap_or_default();
    }
}

/// Every view of every workspace, open and closed.
fn all_views(client: &Client) -> anyhow::Result<Vec<View>> {
    let mut all = Vec::new();
    for workspace in workspaces(client)? {
        let mut after = Vec::new();
        loop {
            let body = Request::ListViews(pb::ListViews {
                workspace: workspace.id.to_wire(),
                after,
                limit: 0,
            });
            let Answer::Views(page) = call(client, body)? else { bail!("expected views") };
            for view in page.views {
                all.push(View::try_from(view)?);
            }
            if !page.more {
                break;
            }
            after = all.last().map(|v: &View| v.id.to_wire()).unwrap_or_default();
        }
    }
    Ok(all)
}

fn view(client: &Client, id: ViewId) -> anyhow::Result<View> {
    all_views(client)?.into_iter().find(|view| view.id == id).context("the view is listed")
}

fn surfaces(client: &Client) -> anyhow::Result<Vec<Surface>> {
    let mut all = Vec::new();
    let mut after = Vec::new();
    loop {
        let body = Request::ListSurfaces(pb::ListSurfaces { after, limit: 0 });
        let Answer::Surfaces(page) = call(client, body)? else { bail!("expected surfaces") };
        for surface in page.surfaces {
            all.push(Surface::try_from(surface)?);
        }
        if !page.more {
            return Ok(all);
        }
        after = all.last().map(|s: &Surface| s.id.to_wire()).unwrap_or_default();
    }
}

/// What the dialog of closing `closing` lists (spec §3.10, Scenario L): the live kernels it
/// would detach, which the user may end, and the live kernels shown in other views too, which
/// it never ends. Computed from the daemon's lists with the function the daemon applies.
fn dialog(
    client: &Client,
    closing: &[ViewId],
) -> anyhow::Result<(Vec<KernelSessionId>, Vec<KernelSessionId>)> {
    let views = all_views(client)?;
    let surfaces = surfaces(client)?;
    let kernels = kernel_sessions(client)?;
    let closing: Vec<&View> = views.iter().filter(|view| closing.contains(&view.id)).collect();
    let impact = close_impact(&closing, views.iter());
    let live = |surface: &SurfaceId| {
        let kernel = surfaces.iter().find(|s| s.id == *surface)?.kernel?;
        kernels.iter().any(|k| k.id == kernel && k.state.is_live()).then_some(kernel)
    };
    Ok((
        impact.exclusive.iter().filter_map(live).collect(),
        impact.shared.iter().filter_map(live).collect(),
    ))
}

/// Starts the surface's Raw kernel and waits until it runs. `Ok(None)`: its host cannot be
/// started detached here (printed as `SKIP`).
fn running(
    harness: &DaemonHarness,
    client: &Client,
    surface: SurfaceId,
    scenario: &str,
) -> anyhow::Result<Option<KernelSessionInfo>> {
    let info = start_kernel(client, surface)?;
    let running = wait_kernel(client, info.id, "busy", |s| {
        matches!(s, KernelState::Busy(_)) || s.is_final()
    })?;
    if host_refused(harness, &running, scenario)? {
        return Ok(None);
    }
    ensure!(matches!(running.state, KernelState::Busy(_)), "{:?}", running.state);
    Ok(Some(running))
}

fn state_of(client: &Client, kernel: KernelSessionId) -> anyhow::Result<Option<KernelState>> {
    Ok(kernel_sessions(client)?.into_iter().find(|k| k.id == kernel).map(|k| k.state))
}

// --- several surfaces, two views, a daemon restart ------------------------------------------------

/// Spec §2.2, §3.9, §10.4, F-015: three surfaces, each with a kernel of its own, shown in two
/// views (one surface in both); a layout transaction based on a stale revision is refused; and
/// after the daemon is killed and started again every workspace, view, layout, pane state, and
/// draft is as it was, and every kernel still runs.
fn two_views() -> anyhow::Result<()> {
    let scenario = "surfaces_with_kernels_in_two_views_survive_a_daemon_restart";
    with_notebook("wbviews", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let mut kernels = Vec::new();
        let mut shown = Vec::new();
        for title in ["API server", "Tests", "Notes"] {
            let surface = create_surface(&client, seeded.profile, title)?;
            let Some(kernel) = running(harness, &client, surface.id, scenario)? else {
                drop(client);
                return harness.stop();
            };
            ensure!(kernel.surface == surface.id);
            kernels.push(kernel.id);
            shown.push(surface.id);
        }
        let development = create_view(
            &client,
            seeded.workspace,
            "Development",
            &split(Axis::Horizontal, &shown[..2]),
        )?;
        let monitoring = create_view(
            &client,
            seeded.workspace,
            "Monitoring",
            &split(Axis::Vertical, &[shown[2], shown[0]]),
        )?;
        ensure!(development.revision == 1 && monitoring.revision == 1);
        let workspace = workspaces(&client)?
            .into_iter()
            .find(|w| w.id == seeded.workspace)
            .context("the workspace is listed")?;
        ensure!(
            workspace.views == [seeded.view, development.id, monitoring.id],
            "the sidebar order: {:?}",
            workspace.views
        );
        // Each surface binds its own live kernel.
        for (surface, kernel) in
            surfaces(&client)?.iter().filter(|s| shown.contains(&s.id)).map(|s| (s.id, s.kernel))
        {
            let index = shown.iter().position(|s| *s == surface).context("shown")?;
            ensure!(kernel == Some(kernels[index]), "{surface}: {kernel:?}");
        }

        // A layout transaction at the current revision, then one at the old revision.
        let swapped = split(Axis::Horizontal, &[shown[1], shown[0]]);
        let Answer::View(applied) = call(&client, apply_layout(development.id, 1, Some(&swapped)))?
        else {
            bail!("expected a view")
        };
        ensure!(applied.revision == 2);
        let stale = apply_layout(development.id, 1, Some(&split(Axis::Vertical, &shown[..2])));
        ensure!(refused(&client, stale)? == ErrorCode::StaleRevision);
        for kernel in &kernels {
            let state = state_of(&client, *kernel)?;
            ensure!(
                matches!(state, Some(KernelState::Busy(_))),
                "no layout ends a kernel: {state:?}"
            );
        }

        // Pane state: a scroll anchor, follow mode, and a draft.
        let pane = monitoring.panes()[0].id;
        let anchor = common_pb::ScrollAnchor { cell: CellId::new().to_wire(), line: 7 };
        let state = Request::SetPaneState(pb::SetPaneState {
            view: monitoring.id.to_wire(),
            pane: pane.to_wire(),
            scroll: Some(anchor),
            follow: true,
            draft: Some("git status".into()),
        });
        ensure!(matches!(call(&client, state)?, Answer::Done(_)));
        let before = (workspaces(&client)?, all_views(&client)?, surfaces(&client)?);
        let draft = |client: &Client| -> anyhow::Result<String> {
            let body = Request::GetPaneDraft(pb::GetPaneDraft {
                view: monitoring.id.to_wire(),
                pane: pane.to_wire(),
            });
            let Answer::PaneDraft(draft) = call(client, body)? else { bail!("expected a draft") };
            Ok(draft.draft)
        };
        ensure!(draft(&client)? == "git status");

        // The daemon crashes and starts again: everything is as it was, and the kernels run.
        drop(client);
        harness.kill_daemon()?;
        let client = harness.restart()?;
        for kernel in &kernels {
            let back =
                wait_kernel(&client, *kernel, "busy", |s| matches!(s, KernelState::Busy(_)))?;
            ensure!(matches!(back.state, KernelState::Busy(_)));
        }
        let after = (workspaces(&client)?, all_views(&client)?, surfaces(&client)?);
        ensure!(after.0 == before.0, "workspaces:\n{:?}\n{:?}", before.0, after.0);
        ensure!(after.1 == before.1, "views:\n{:?}\n{:?}", before.1, after.1);
        ensure!(after.2 == before.2, "surfaces:\n{:?}\n{:?}", before.2, after.2);
        let kept = after.1.iter().find(|v| v.id == monitoring.id).context("monitoring")?;
        let kept_pane = kept.layout.as_ref().and_then(|l| l.pane(pane)).context("the pane")?;
        ensure!(kept_pane.follow && kept_pane.scroll.map(|s| s.line) == Some(7), "{kept_pane:?}");
        ensure!(draft(&client)? == "git status");
        drop(client);
        harness.stop()
    })
}

// --- Scenario L -------------------------------------------------------------------------------------

/// Scenario L, spec §3.10 "Close view": a view with two running kernels, one also shown in
/// another view. The dialog lists the exclusive kernel and the shared one as unaffected; the
/// shared one cannot be ended by the close; *Keep running* leaves the exclusive kernel detached
/// and listed; after the undo (reopen), *End* ends it and nothing else.
fn close_view() -> anyhow::Result<()> {
    let scenario = "closing_a_view_ends_only_the_kernels_the_user_chose";
    with_notebook("wbclose", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let exclusive = create_surface(&client, seeded.profile, "API server")?;
        let shared = create_surface(&client, seeded.profile, "Tests")?;
        let Some(ka) = running(harness, &client, exclusive.id, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let Some(kb) = running(harness, &client, shared.id, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let closing = create_view(
            &client,
            seeded.workspace,
            "Development",
            &split(Axis::Horizontal, &[exclusive.id, shared.id]),
        )?;
        create_view(
            &client,
            seeded.workspace,
            "Monitoring",
            &LayoutNode::single(Pane::new(shared.id)),
        )?;

        let (detached, unaffected) = dialog(&client, &[closing.id])?;
        ensure!(detached == [ka.id] && unaffected == [kb.id], "{detached:?} {unaffected:?}");
        // The shared kernel is never ended by this action.
        let code = refused(&client, close_request(&closing, &[kb.id]))?;
        ensure!(code == ErrorCode::PermissionDenied, "{code:?}");
        ensure!(view(&client, closing.id)?.archived_at.is_none(), "a refusal changes nothing");

        // Keep running: the view is archived, the kernel detached and still listed.
        let Answer::View(closed) = call(&client, close_request(&closing, &[]))? else {
            bail!("expected a view")
        };
        ensure!(closed.archived_at_ms.is_some());
        let placed: Vec<SurfaceId> = all_views(&client)?
            .iter()
            .filter(|v| v.archived_at.is_none())
            .flat_map(|v| v.panes().into_iter().map(|p| p.surface).collect::<Vec<_>>())
            .collect();
        ensure!(!placed.contains(&exclusive.id), "the surface is unplaced");
        for kernel in [ka.id, kb.id] {
            let state = state_of(&client, kernel)?;
            ensure!(matches!(state, Some(KernelState::Busy(_))), "{kernel}: {state:?}");
        }

        // Undo: the view is back as it was; then closed again with End for the exclusive one.
        let reopen = Request::ReopenView(pb::ReopenView {
            view: closing.id.to_wire(),
            expected_revision: closed.revision,
        });
        let Answer::View(reopened) = call(&client, reopen)? else { bail!("expected a view") };
        let reopened = View::try_from(reopened)?;
        ensure!(reopened.archived_at.is_none() && reopened.layout == closing.layout);
        call(&client, close_request(&reopened, &[ka.id]))?;
        let ended = wait_kernel(&client, ka.id, "ended", KernelState::is_final)?;
        ensure!(matches!(ended.state, KernelState::Ended(_)), "{:?}", ended.state);
        let state = state_of(&client, kb.id)?;
        ensure!(matches!(state, Some(KernelState::Busy(_))), "the shared kernel runs: {state:?}");
        drop(client);
        harness.stop()
    })
}

// --- Delete surface ---------------------------------------------------------------------------------

/// Spec §3.10 "Delete surface": refused while its kernel is live and not named; with its kernel
/// named, the answer comes once the deletion is durable: every pane that showed the surface has
/// left its view, open or closed, and its kernel ends; then the surface goes with its document
/// and kernel records. Another surface's kernel runs on.
fn delete_surface() -> anyhow::Result<()> {
    let scenario = "a_deleted_surface_goes_with_its_kernel_and_its_panes";
    with_notebook("wbdelete", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let doomed = create_surface(&client, seeded.profile, "Scratch")?;
        let other = create_surface(&client, seeded.profile, "Shell")?;
        let Some(ka) = running(harness, &client, doomed.id, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let Some(kb) = running(harness, &client, other.id, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let both = create_view(
            &client,
            seeded.workspace,
            "Both",
            &split(Axis::Horizontal, &[doomed.id, other.id]),
        )?;
        let alone = create_view(
            &client,
            seeded.workspace,
            "Alone",
            &LayoutNode::single(Pane::new(doomed.id)),
        )?;
        call(&client, close_request(&alone, &[]))?;
        let revision =
            surfaces(&client)?.into_iter().find(|s| s.id == doomed.id).context("listed")?.revision;
        let delete = |end: Option<KernelSessionId>| {
            Request::DeleteSurface(pb::DeleteSurface {
                surface: doomed.id.to_wire(),
                expected_revision: revision,
                end_kernel: end.map(|k| k.to_wire()).unwrap_or_default(),
            })
        };
        ensure!(refused(&client, delete(None))? == ErrorCode::Busy, "its kernel is live");
        ensure!(refused(&client, delete(Some(kb.id)))? == ErrorCode::PermissionDenied);

        // Answered once the deletion is durable: its panes are gone at once.
        ensure!(matches!(call(&client, delete(Some(ka.id)))?, Answer::Done(_)));
        let started = Instant::now();
        let views = all_views(&client)?;
        let both_now = views.iter().find(|v| v.id == both.id).context("both")?;
        ensure!(
            both_now.panes().iter().map(|p| p.surface).collect::<Vec<_>>() == [other.id]
                && both_now.revision == both.revision + 1,
            "{both_now:?}"
        );
        let alone_now = views.iter().find(|v| v.id == alone.id).context("alone")?;
        ensure!(alone_now.layout.is_none() && alone_now.archived_at.is_some(), "{alone_now:?}");
        // Once its kernel has ended, the surface goes with its kernel records.
        let gone = wait_until(STEP, || {
            surfaces(&client).is_ok_and(|all| all.iter().all(|s| s.id != doomed.id))
        });
        ensure!(gone, "the surface is gone");
        println!("the surface went {:?} after the answer", started.elapsed());
        ensure!(state_of(&client, ka.id)?.is_none(), "its kernel records went with it");
        let state = state_of(&client, kb.id)?;
        ensure!(matches!(state, Some(KernelState::Busy(_))), "the other kernel runs: {state:?}");
        drop(client);
        harness.stop()?;

        let store = console_store::Store::open(&store_root(harness))?;
        ensure!(store.document(doomed.document).is_err(), "its document is gone");
        ensure!(store.kernel_sessions()?.iter().all(|k| k.info.surface != doomed.id));
        Ok(())
    })
}

// --- Delete workspace, archived views ---------------------------------------------------------------

/// Spec §3.10 "Delete workspace": as closing all its views. The dialog lists the kernel of a
/// surface shown only there and, as unaffected, one also shown in another workspace; the latter
/// cannot be ended by the deletion. The workspace and its views go for good (a daemon restart
/// keeps them gone), its surfaces stay, and only the chosen kernel ends.
fn delete_workspace() -> anyhow::Result<()> {
    let scenario = "deleting_a_workspace_ends_only_the_kernels_the_user_chose";
    with_notebook("wbdelws", raw_kernel(&["wait"])?, |harness, seeded| {
        let client = harness.restart()?;
        let body = Request::CreateWorkspace(pb::CreateWorkspace {
            name: "Backend".into(),
            roots: Vec::new(),
        });
        let Answer::Workspace(doomed) = call(&client, body)? else { bail!("expected a workspace") };
        let doomed = Workspace::try_from(doomed)?;
        let exclusive = create_surface(&client, seeded.profile, "API server")?;
        let shared = create_surface(&client, seeded.profile, "Tests")?;
        let Some(ka) = running(harness, &client, exclusive.id, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let Some(kb) = running(harness, &client, shared.id, scenario)? else {
            drop(client);
            return harness.stop();
        };
        let both = split(Axis::Horizontal, &[exclusive.id, shared.id]);
        let development = create_view(&client, doomed.id, "Development", &both)?;
        let monitoring = create_view(
            &client,
            doomed.id,
            "Monitoring",
            &LayoutNode::single(Pane::new(exclusive.id)),
        )?;
        create_view(&client, seeded.workspace, "Tests", &LayoutNode::single(Pane::new(shared.id)))?;
        let doomed = workspaces(&client)?
            .into_iter()
            .find(|w| w.id == doomed.id)
            .context("the workspace is listed")?;

        let (detached, unaffected) = dialog(&client, &doomed.views)?;
        ensure!(detached == [ka.id] && unaffected == [kb.id], "{detached:?} {unaffected:?}");
        let delete = |end: &[KernelSessionId]| {
            Request::DeleteWorkspace(pb::DeleteWorkspace {
                workspace: doomed.id.to_wire(),
                expected_revision: doomed.revision,
                end_kernels: end.iter().map(|k| k.to_wire()).collect(),
            })
        };
        ensure!(refused(&client, delete(&[ka.id, kb.id]))? == ErrorCode::PermissionDenied);
        ensure!(workspaces(&client)?.iter().any(|w| w.id == doomed.id), "nothing changed");
        ensure!(matches!(call(&client, delete(&[ka.id]))?, Answer::Done(_)));
        let ended = wait_kernel(&client, ka.id, "ended", KernelState::is_final)?;
        ensure!(matches!(ended.state, KernelState::Ended(_)), "{:?}", ended.state);
        let state = state_of(&client, kb.id)?;
        ensure!(matches!(state, Some(KernelState::Busy(_))), "the shared kernel runs: {state:?}");

        // Gone for good: also for the next daemon.
        drop(client);
        harness.kill_daemon()?;
        let client = harness.restart()?;
        ensure!(!workspaces(&client)?.iter().any(|w| w.id == doomed.id));
        let views = all_views(&client)?;
        ensure!(!views.iter().any(|v| v.id == development.id || v.id == monitoring.id));
        let listed: Vec<SurfaceId> = surfaces(&client)?.iter().map(|s| s.id).collect();
        ensure!(listed.contains(&exclusive.id) && listed.contains(&shared.id), "surfaces stay");
        let back = wait_kernel(&client, kb.id, "busy", |s| matches!(s, KernelState::Busy(_)))?;
        ensure!(matches!(back.state, KernelState::Busy(_)));
        drop(client);
        harness.stop()
    })
}

/// Spec §3.10 "Close view": a closed view is archived for 7 days *(tunable)* and reopenable
/// until then. A daemon that starts deletes the views closed longer ago than that, with their
/// panes, and keeps the others.
fn archive_expiry() -> anyhow::Result<()> {
    with_notebook("wbarchiv", raw_kernel(&["wait"])?, |harness, seeded| {
        const DAY_MS: u64 = 24 * 60 * 60 * 1000;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let now = u64::try_from(now.as_millis())?;
        let archived = |name: &str, days: u64| -> anyhow::Result<View> {
            let layout = LayoutNode::single(Pane::new(seeded.surface));
            let mut view = View::new(ViewId::new(), seeded.workspace, name.into(), Some(layout))?;
            view.archive(1, console_domain::time::Timestamp(now - days * DAY_MS))?;
            Ok(view)
        };
        let (old, recent) = (archived("Old", 8)?, archived("Recent", 1)?);
        {
            let mut store = console_store::Store::open(&store_root(harness))?;
            let mut txn = store.begin()?;
            txn.insert_view(&old)?;
            txn.insert_view(&recent)?;
            txn.commit()?;
        }

        let client = harness.restart()?;
        let pruned = wait_until(STEP, || {
            all_views(&client).is_ok_and(|views| views.iter().all(|v| v.id != old.id))
        });
        ensure!(pruned, "the view archived 8 days ago is deleted");
        let kept = view(&client, recent.id)?;
        ensure!(kept.archived_at == recent.archived_at, "{kept:?}");
        let workspace = workspaces(&client)?
            .into_iter()
            .find(|w| w.id == seeded.workspace)
            .context("the workspace is listed")?;
        ensure!(workspace.views == [seeded.view, recent.id], "{:?}", workspace.views);
        // The one archived a day ago reopens.
        let reopen = Request::ReopenView(pb::ReopenView {
            view: recent.id.to_wire(),
            expected_revision: kept.revision,
        });
        ensure!(matches!(call(&client, reopen)?, Answer::View(_)));
        drop(client);
        harness.kill_daemon()?;
        let client = harness.restart()?;
        let views = all_views(&client)?;
        ensure!(views.iter().all(|v| v.id != old.id), "deleted for good");
        ensure!(views.iter().any(|v| v.id == recent.id && v.archived_at.is_none()));
        drop(client);
        harness.stop()
    })
}

// --- Scenario M -------------------------------------------------------------------------------------

/// How long a Full kernel may take to say `Hello` (a cold PowerShell on a busy builder).
const HELLO: Duration = Duration::from_secs(60);

/// The commands of the default shell.
struct Shell {
    powershell: bool,
}

impl Shell {
    fn of(launch: &LaunchSpec) -> Shell {
        let program = launch.program.to_ascii_lowercase();
        Shell { powershell: program.contains("pwsh") || program.contains("powershell") }
    }
    fn cd(&self, dir: &str) -> String {
        if self.powershell {
            format!("Set-Location -LiteralPath '{dir}'")
        } else {
            format!("cd '{dir}'")
        }
    }
    fn pwd(&self) -> String {
        if self.powershell { "(Get-Location).Path".into() } else { "pwd".into() }
    }
}

/// The default profile's launch at the level the first run gives it; `None` when it is not
/// Full here.
fn full_launch() -> Option<LaunchSpec> {
    let detection = console_platform::profiles::detect();
    let default = detection.default_id.as_deref()?;
    let detected = detection.profiles.iter().find(|p| p.id == default)?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    (profile.launch.level == KernelLevel::Full).then_some(profile.launch)
}

fn wait_state(
    client: &Client,
    id: KernelSessionId,
    timeout: Duration,
    done: impl Fn(KernelState) -> bool,
) -> anyhow::Result<KernelSessionInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(info) = kernel_sessions(client)?.into_iter().find(|info| info.id == id)
            && (done(info.state) || Instant::now() >= deadline)
        {
            return Ok(info);
        }
        ensure!(Instant::now() < deadline, "kernel session {id} is not listed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn submit(client: &Client, document: DocumentId, text: String) -> anyhow::Result<RunId> {
    let request = Request::SubmitCommand(pb::SubmitCommand { document: document.to_wire(), text });
    let Answer::Run(run) = call(client, request)? else { bail!("expected a run") };
    Ok(RunId::from_bytes(&run.id)?)
}

/// Whether a path names `dir` (compared by its last component, ignoring ASCII case: a shell
/// may report a long or a resolved form of the same directory).
fn names(path: &str, dir: &str) -> bool {
    path.trim_end_matches(['/', '\\']).to_ascii_lowercase().ends_with(&dir.to_ascii_lowercase())
}

/// Scenario M, spec §3.10 "Restart kernel", §10.4: a surface whose shell exited (`exit`) gets a
/// new kernel session from *Restart kernel*, in the last working directory, with a "Kernel
/// restarted" cell; execution numbers start again at 1, and every earlier cell and run remains.
fn restart_after_exit() -> anyhow::Result<()> {
    let scenario = "a_kernel_restarted_after_exit_starts_in_the_last_directory";
    let Some(launch) = full_launch() else {
        println!("SKIP: {scenario}: the default profile is not Full-level on this machine");
        return Ok(());
    };
    let shell = Shell::of(&launch);
    let dir = tempfile::Builder::new().prefix("scenario-m-").tempdir()?;
    let dir_path = dir.path().to_string_lossy().into_owned();
    let dir_name = dir.path().file_name().context("a name")?.to_string_lossy().into_owned();
    with_notebook("wbrstart", launch, |harness, seeded| {
        let client = harness.restart()?;
        let first = start_kernel(&client, seeded.surface)?;
        let ready =
            wait_state(&client, first.id, HELLO, |s| s == KernelState::Idle || s.is_final())?;
        if host_refused(harness, &ready, scenario)? {
            drop(client);
            return harness.stop();
        }
        ensure!(ready.state == KernelState::Idle && ready.level == KernelLevel::Full, "{ready:?}");
        let cd = submit(&client, seeded.document, shell.cd(&dir_path))?;
        let idle = wait_state(&client, first.id, STEP, |s| s == KernelState::Idle)?;
        ensure!(idle.state == KernelState::Idle, "{:?}", idle.state);
        let reported = match &idle.cwd {
            Some(console_domain::env::EnvPath::Host(path)) => path.to_string_lossy().into_owned(),
            other => bail!("the kernel reports no host directory: {other:?}"),
        };
        ensure!(names(&reported, &dir_name), "{reported} after cd {dir_path}");
        let exit = submit(&client, seeded.document, "exit 0".into())?;
        let ended = wait_kernel(&client, first.id, "ended", KernelState::is_final)?;
        ensure!(ended.state == KernelState::Ended(KernelExit::Code(0)), "{:?}", ended.state);

        let restart = Request::RestartKernel(pb::RestartKernel {
            surface: seeded.surface.to_wire(),
            size: Some(common_pb::TerminalSize { cols: 100, rows: 30 }),
        });
        let Answer::KernelSession(second) = call(&client, restart)? else {
            bail!("expected a kernel session")
        };
        let second = KernelSessionInfo::try_from(second)?;
        ensure!(second.id != first.id, "a new kernel session");
        let launched_in = match &second.launch.cwd {
            Some(console_domain::env::EnvPath::Host(path)) => path.to_string_lossy().into_owned(),
            other => bail!("the restart has no host directory: {other:?}"),
        };
        ensure!(names(&launched_in, &dir_name), "restarted in {launched_in}");
        let up = wait_state(&client, second.id, HELLO, |s| s == KernelState::Idle || s.is_final())?;
        ensure!(up.state == KernelState::Idle, "{:?}", up.state);
        let pwd = submit(&client, seeded.document, shell.pwd())?;
        wait_state(&client, second.id, STEP, |s| s == KernelState::Idle)?;
        let end = Request::EndKernel(pb::EndKernel { kernel_session: second.id.to_wire() });
        call(&client, end)?;
        wait_kernel(&client, second.id, "final", KernelState::is_final)?;
        drop(client);
        harness.stop()?;

        let doc = stored_document(harness, seeded.document)?;
        let number = |run: RunId| doc.run(run).and_then(|r| r.execution_number);
        ensure!(number(cd) == Some(1) && number(exit) == Some(2), "earlier runs remain");
        ensure!(number(pwd) == Some(1), "numbers start again: {:?}", number(pwd));
        ensure!(doc.run(pwd).map(|r| r.status) == Some(RunStatus::Succeeded));
        let printed = stored_lines(harness, OutputSource::Run(pwd))?.join("\n");
        ensure!(names(printed.trim(), &dir_name), "pwd printed {printed:?}");
        ensure!(doc.cells().iter().any(|c| matches!(
            c.kind,
            CellKind::System(SystemNotice::KernelRestarted { kernel_session }) if kernel_session == second.id
        )));
        Ok(())
    })?;
    drop(dir);
    Ok(())
}
