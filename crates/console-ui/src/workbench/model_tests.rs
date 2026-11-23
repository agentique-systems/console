//! The workbench model against a scripted daemon: real domain views and layouts on the daemon's
//! side, the window's requests and the daemon's answers in between (spec §3.9, §3.10, §10.4).

use console_domain::env::ExecEnv;
use console_domain::ids::DocumentId;
use console_domain::kernel::{KernelLevel, LaunchSpec, TerminalSize};
use console_domain::time::Timestamp;

use super::*;

const AREA: (f32, f32) = (1200., 800.);
const MIN: (f32, f32) = (200., 120.);

fn launch() -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Host,
        program: "pwsh.exe".to_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    }
}

/// The daemon's side: workspaces, views, surfaces, profiles, kernels.
struct Daemon {
    state: WorkbenchState,
    kernels: Vec<KernelSessionInfo>,
}

impl Daemon {
    /// One workspace "Default" with view "Main" showing one surface whose kernel is live.
    fn new() -> Self {
        let profile =
            Profile { id: ProfileId::new(), name: "PowerShell 7".to_owned(), launch: launch() };
        let mut daemon = Self {
            state: WorkbenchState {
                workspaces: Vec::new(),
                views: Vec::new(),
                surfaces: Vec::new(),
                profiles: vec![profile],
            },
            kernels: Vec::new(),
        };
        let workspace = daemon.workspace("Default");
        let surface = daemon.surface("API server", true);
        daemon.view(workspace, "Main", &[surface]);
        daemon
    }

    fn workspace(&mut self, name: &str) -> WorkspaceId {
        let workspace = Workspace::new(WorkspaceId::new(), name.to_owned(), Vec::new()).unwrap();
        let id = workspace.id;
        self.state.workspaces.push(workspace);
        id
    }

    fn surface(&mut self, title: &str, live: bool) -> SurfaceId {
        let profile = self.state.profiles[0].id;
        let mut surface =
            Surface::new(SurfaceId::new(), title.to_owned(), DocumentId::new(), profile).unwrap();
        if live {
            let info = KernelSessionInfo {
                id: KernelSessionId::new(),
                surface: surface.id,
                launch: launch(),
                level: KernelLevel::Full,
                state: KernelState::Idle,
                size: TerminalSize::new(80, 24).unwrap(),
                cwd: None,
                fallback_run: None,
                wsl: None,
            };
            surface.kernel = Some(info.id);
            self.kernels.push(info);
        }
        let id = surface.id;
        self.state.surfaces.push(surface);
        id
    }

    /// A view showing `surfaces` side by side.
    fn view(&mut self, workspace: WorkspaceId, name: &str, surfaces: &[SurfaceId]) -> ViewId {
        let mut layout: Option<LayoutNode> = None;
        for surface in surfaces {
            let pane = Pane::new(*surface);
            layout = Some(match layout {
                None => LayoutNode::single(pane),
                Some(mut node) => {
                    let last = node.panes().last().unwrap().id;
                    node.split(last, Edge::Right, pane).unwrap();
                    node
                }
            });
        }
        let view = View::new(ViewId::new(), workspace, name.to_owned(), layout).unwrap();
        let id = view.id;
        self.state.views.push(view);
        self.state.workspaces.iter_mut().find(|w| w.id == workspace).unwrap().views.push(id);
        id
    }

    fn view_mut(&mut self, view: ViewId) -> &mut View {
        self.state.views.iter_mut().find(|v| v.id == view).unwrap()
    }

    fn kernel_of(&self, surface: SurfaceId) -> KernelSessionId {
        self.kernels.iter().find(|k| k.surface == surface).unwrap().id
    }

    /// Carries out the window's layout transaction as the daemon does: the revision must match.
    fn apply_layout(
        &mut self,
        request: &DaemonRequest,
    ) -> (u64, Result<WorkbenchReply, RequestError>) {
        let DaemonRequest::Workbench {
            id,
            op: WorkbenchOp::ApplyLayout { view, revision, layout },
        } = request
        else {
            panic!("expected a layout transaction, got {request:?}")
        };
        let target = self.view_mut(*view);
        let result = match target.apply_layout(*revision, layout.clone()) {
            Ok(_) => Ok(WorkbenchReply::View(target.clone())),
            Err(_) => Err(stale()),
        };
        (*id, result)
    }
}

fn stale() -> RequestError {
    RequestError { code: Some(ErrorCode::StaleRevision), message: "stale revision".to_owned() }
}

/// A connected workbench that has the daemon's listing and kernels.
fn connected(daemon: &Daemon) -> Workbench {
    let mut workbench = Workbench::new();
    workbench.connected();
    assert_eq!(workbench.apply_listing(daemon.state.clone()), Vec::new());
    for kernel in &daemon.kernels {
        workbench.kernel_changed(kernel.clone());
    }
    workbench
}

fn layouts(requests: &[DaemonRequest]) -> Vec<&DaemonRequest> {
    requests
        .iter()
        .filter(|r| {
            matches!(r, DaemonRequest::Workbench { op: WorkbenchOp::ApplyLayout { .. }, .. })
        })
        .collect()
}

#[test]
fn the_first_open_view_is_shown_with_its_first_pane_focused() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let closed = daemon.view(workspace, "Old", &[]);
    daemon.view_mut(closed).archived_at = Some(Timestamp(5));
    let main = daemon.state.workspaces[0].views[0];
    let workbench = connected(&daemon);

    assert_eq!(workbench.active_view(), Some(main));
    let first = workbench.layout(main).unwrap().panes()[0].id;
    assert_eq!(workbench.focused_pane(main), Some(first));
    let placement = workbench.placement(main, first).unwrap();
    assert_eq!(placement.surface.title, "API server");
    // The sidebar: the workspace, its open view, "Recently closed" (collapsed), and the actions.
    assert_eq!(
        workbench.sidebar_items(),
        [
            SidebarItem::Workspace(workspace),
            SidebarItem::View(main),
            SidebarItem::Closed(workspace),
            SidebarItem::NewWorkspace,
            SidebarItem::NewNotebook,
        ]
    );
    assert_eq!(workbench.closed_views(workspace).len(), 1);
}

#[test]
fn a_new_notebook_is_created_placed_beside_the_focused_pane_and_started() {
    let daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let view = workbench.active_view().unwrap();
    let old = workbench.focused_pane(view).unwrap();
    let profile = daemon.state.profiles[0].id;

    // First the surface (spec §3.1 "New notebook"): nothing is placed before it exists.
    let requests = workbench.new_notebook(view, profile, Edge::Right, AREA, MIN);
    let [DaemonRequest::Workbench { id, op: WorkbenchOp::CreateSurface { profile: asked, title } }] =
        requests.as_slice()
    else {
        panic!("{requests:?}")
    };
    assert_eq!((*asked, title.as_str()), (profile, "PowerShell 7"));
    assert_eq!(workbench.layout(view).unwrap().pane_count(), 1);

    // The surface exists: one layout transaction places it to the right, then its kernel starts.
    let surface =
        Surface::new(SurfaceId::new(), title.clone(), DocumentId::new(), profile).unwrap();
    let requests = workbench.answered(*id, Ok(WorkbenchReply::Surface(surface.clone())));
    assert_eq!(layouts(&requests).len(), 1);
    assert!(requests.iter().any(|r| matches!(
        r,
        DaemonRequest::Workbench { op: WorkbenchOp::StartKernel { surface: s, .. }, .. } if *s == surface.id
    )));
    // The window shows it at once and gives it the focus.
    let layout = workbench.layout(view).unwrap();
    let panes: Vec<&Pane> = layout.panes();
    assert_eq!(panes.len(), 2);
    assert_eq!((panes[0].id, panes[1].surface), (old, surface.id));
    assert_eq!(workbench.focused_pane(view), Some(panes[1].id));
}

#[test]
fn a_pane_too_small_to_split_is_not_split() {
    let daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let view = workbench.active_view().unwrap();
    let profile = daemon.state.profiles[0].id;
    // 300 px wide: two panes of at least 200 do not fit.
    assert_eq!(workbench.new_notebook(view, profile, Edge::Right, (300., 800.), MIN), Vec::new());
    assert_eq!(workbench.take_notices().len(), 1);
    // Below fits (800 ≥ 2 × 120).
    assert_eq!(workbench.new_notebook(view, profile, Edge::Bottom, (300., 800.), MIN).len(), 1);
}

#[test]
fn changes_made_while_a_transaction_is_in_flight_go_together_in_the_next_one() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let (a, b) = (daemon.surface("A", true), daemon.surface("B", true));
    let view = daemon.view(workspace, "Two", &[a, b]);
    let mut workbench = connected(&daemon);
    workbench.activate(view);

    let first = workbench.resize_towards(view, Direction::Right, AREA, MIN);
    assert_eq!(layouts(&first).len(), 1);
    // Two more presses while the first is in flight: nothing is sent yet, but shown at once.
    assert_eq!(workbench.resize_towards(view, Direction::Right, AREA, MIN), Vec::new());
    assert_eq!(workbench.resize_towards(view, Direction::Right, AREA, MIN), Vec::new());
    let LayoutNode::Split { children, .. } = workbench.layout(view).unwrap() else { panic!() };
    assert!((children[0].0 - 0.65).abs() < 1e-3, "{children:?}");

    // The first is confirmed: the next carries both waiting changes, on the new revision.
    let (id, result) = daemon.apply_layout(&first[0]);
    let next = workbench.answered(id, result);
    assert_eq!(layouts(&next).len(), 1);
    let DaemonRequest::Workbench { op: WorkbenchOp::ApplyLayout { revision, layout, .. }, .. } =
        &next[0]
    else {
        unreachable!()
    };
    assert_eq!(*revision, daemon.view_mut(view).revision);
    let Some(LayoutNode::Split { children, .. }) = layout else { panic!() };
    assert!((children[0].0 - 0.65).abs() < 1e-3);
    let (id, result) = daemon.apply_layout(&next[0]);
    assert_eq!(workbench.answered(id, result), Vec::new(), "nothing is left to send");
    assert_eq!(workbench.layout(view), daemon.view_mut(view).layout.clone());
}

#[test]
fn a_stale_transaction_is_retried_once_after_a_refresh_then_dropped() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let (a, b) = (daemon.surface("A", true), daemon.surface("B", true));
    let view = daemon.view(workspace, "Two", &[a, b]);
    let mut workbench = connected(&daemon);
    workbench.activate(view);
    let focused = workbench.focused_pane(view).unwrap();

    let sent = workbench.resize_towards(view, Direction::Right, AREA, MIN);
    // Another client changed the view meanwhile: the transaction is stale.
    let other = daemon.view_mut(view);
    let current = other.revision;
    other.rename(current, "Renamed".to_owned()).unwrap();
    let (id, result) = daemon.apply_layout(&sent[0]);
    assert_eq!(result.as_ref().err().and_then(|e| e.code), Some(ErrorCode::StaleRevision));
    assert_eq!(workbench.answered(id, result), Vec::new(), "the retry waits for the listing");

    // The link lists the workbench after the refusal: the change is applied to that layout and
    // sent again, once.
    let retry = workbench.apply_listing(daemon.state.clone());
    assert_eq!(layouts(&retry).len(), 1);
    let (id, result) = daemon.apply_layout(&retry[0]);
    assert!(result.is_ok());
    workbench.answered(id, result);
    let LayoutNode::Split { children, .. } = workbench.layout(view).unwrap() else { panic!() };
    assert!((children[0].0 - 0.55).abs() < 1e-3);
    assert_eq!(workbench.focused_pane(view), Some(focused));

    // Stale twice: dropped, and the daemon's layout is shown with a notice.
    let sent = workbench.resize_towards(view, Direction::Right, AREA, MIN);
    let current = daemon.view_mut(view).revision;
    daemon.view_mut(view).rename(current, "Again".to_owned()).unwrap();
    let (id, result) = daemon.apply_layout(&sent[0]);
    workbench.answered(id, result);
    let retry = workbench.apply_listing(daemon.state.clone());
    let current = daemon.view_mut(view).revision;
    daemon.view_mut(view).rename(current, "Once more".to_owned()).unwrap();
    let (id, result) = daemon.apply_layout(&retry[0]);
    assert_eq!(workbench.answered(id, result), Vec::new());
    assert_eq!(workbench.layout(view), daemon.view_mut(view).layout.clone());
    assert_eq!(workbench.take_notices().len(), 1);
}

#[test]
fn closing_a_pane_detaches_its_kernel_and_undo_brings_it_back() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let (a, b) = (daemon.surface("A", true), daemon.surface("B", true));
    let view = daemon.view(workspace, "Two", &[a, b]);
    let mut workbench = connected(&daemon);
    workbench.activate(view);
    let before = workbench.layout(view);
    let pane_b = before.as_ref().unwrap().panes()[1].id;

    let (requests, closed) = workbench.close_pane(view, pane_b);
    assert_eq!(layouts(&requests).len(), 1);
    // No kernel ends (spec §3.10): the notice offers to end the one now detached.
    let closed = closed.unwrap();
    assert_eq!((closed.surface, closed.detached), (b, Some(daemon.kernel_of(b))));
    assert!(
        requests.iter().all(|r| !matches!(
            r,
            DaemonRequest::Workbench { op: WorkbenchOp::EndKernel { .. }, .. }
        ))
    );
    assert_eq!(workbench.layout(view).unwrap().pane_count(), 1);
    let (id, result) = daemon.apply_layout(&requests[0]);
    workbench.answered(id, result);

    // Undo is a new transaction with the layout before (spec §3.9).
    let undo = workbench.undo(view);
    assert_eq!(layouts(&undo).len(), 1);
    assert_eq!(workbench.layout(view), before);
    let (id, result) = daemon.apply_layout(&undo[0]);
    workbench.answered(id, result);
    let redo = workbench.redo(view);
    assert_eq!(workbench.layout(view).unwrap().pane_count(), 1);
    assert_eq!(layouts(&redo).len(), 1);
}

#[test]
fn a_surface_still_shown_elsewhere_is_not_offered_for_ending() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let shared = daemon.surface("Shared", true);
    let other = daemon.surface("Other", true);
    let view = daemon.view(workspace, "Two", &[shared, other]);
    daemon.view(workspace, "Elsewhere", &[shared]);
    let mut workbench = connected(&daemon);
    let pane = workbench.layout(view).unwrap().panes()[0].id;
    let (_, closed) = workbench.close_pane(view, pane);
    assert_eq!(closed.unwrap().detached, None);
}

/// Scenario L: a view with two running kernels, one of which is also shown in another view.
#[test]
fn closing_a_view_lists_the_exclusive_kernel_apart_from_the_shared_one() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let exclusive = daemon.surface("Exclusive", true);
    let shared = daemon.surface("Shared", true);
    let ended = daemon.surface("No kernel", false);
    let view = daemon.view(workspace, "Closing", &[exclusive, shared, ended]);
    daemon.view(workspace, "Other", &[shared]);
    let mut workbench = connected(&daemon);

    let impact = workbench.close_view_impact(view);
    assert_eq!(impact.exclusive.iter().map(|row| row.surface).collect::<Vec<_>>(), [exclusive]);
    assert_eq!(impact.shared.iter().map(|row| row.surface).collect::<Vec<_>>(), [shared]);
    assert_eq!(impact.exclusive[0].kernel, daemon.kernel_of(exclusive));
    assert!(impact.exclusive[0].label.starts_with("Exclusive · pwsh"), "{:?}", impact.exclusive[0]);

    // *Keep running*: nothing is named; the daemon ends nothing.
    let keep = workbench.close_view(view, Vec::new());
    let [DaemonRequest::Workbench { op: WorkbenchOp::CloseView { end_kernels, .. }, .. }] =
        keep.as_slice()
    else {
        panic!("{keep:?}")
    };
    assert!(end_kernels.is_empty());
    // *End*: exactly the exclusive kernel.
    let end = workbench.close_view(view, vec![impact.exclusive[0].kernel]);
    let [DaemonRequest::Workbench { op: WorkbenchOp::CloseView { end_kernels, .. }, .. }] =
        end.as_slice()
    else {
        panic!("{end:?}")
    };
    assert_eq!(end_kernels, &[daemon.kernel_of(exclusive)]);
}

#[test]
fn deleting_a_workspace_aggregates_its_views() {
    let mut daemon = Daemon::new();
    let first = daemon.state.workspaces[0].id;
    let second = daemon.workspace("Second");
    let (a, b, c) =
        (daemon.surface("A", true), daemon.surface("B", true), daemon.surface("C", true));
    daemon.view(second, "One", &[a, b]);
    daemon.view(second, "Two", &[b, c]);
    daemon.view(first, "Keeps C", &[c]);
    let workbench = connected(&daemon);
    let impact = workbench.delete_workspace_impact(second);
    assert_eq!(impact.exclusive.iter().map(|r| r.surface).collect::<Vec<_>>(), [a, b]);
    assert_eq!(impact.shared.iter().map(|r| r.surface).collect::<Vec<_>>(), [c]);
}

#[test]
fn a_detached_kernel_is_counted_for_the_status_bar() {
    let mut daemon = Daemon::new();
    daemon.surface("Unplaced", true);
    let workbench = connected(&daemon);
    assert_eq!(workbench.kernel_counts(), (2, 1));
}

#[test]
fn a_one_pane_view_has_nothing_to_maximize() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let (a, b) = (daemon.surface("A", true), daemon.surface("B", true));
    let two = daemon.view(workspace, "Two", &[a, b]);
    let mut workbench = connected(&daemon);
    let one = workbench.active_view().unwrap();
    let only = workbench.focused_pane(one).unwrap();
    workbench.toggle_maximize(one, only);
    assert_eq!(workbench.maximized_pane(one), None);

    let second = workbench.layout(two).unwrap().panes()[1].id;
    workbench.toggle_maximize(two, second);
    assert_eq!(workbench.maximized_pane(two), Some(second));
    assert_eq!(workbench.focused_pane(two), Some(second));
    // Focus does not move between panes of a maximized view by direction.
    assert_eq!(workbench.focus_towards(two, Direction::Left), None);
    workbench.toggle_maximize(two, second);
    assert_eq!(workbench.maximized_pane(two), None);
    assert_eq!(
        workbench.focus_towards(two, Direction::Left),
        Some(workbench.layout(two).unwrap().panes()[0].id)
    );
}

#[test]
fn the_cached_workbench_is_shown_until_the_daemon_lists_it_and_the_selection_survives() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let (a, b) = (daemon.surface("A", true), daemon.surface("B", true));
    let view = daemon.view(workspace, "Two", &[a, b]);
    let mut first = connected(&daemon);
    first.activate(view);
    let second_pane = first.layout(view).unwrap().panes()[1].id;
    first.set_focused(view, second_pane);
    let (state, selection) = first.snapshot();

    // The window starts again: the cache first (spec §10.4).
    let mut restarted = Workbench::new();
    restarted.restore_cached(state, selection);
    assert!(restarted.from_cache());
    assert_eq!(restarted.active_view(), Some(view));
    assert_eq!(restarted.focused_pane(view), Some(second_pane));
    // Offline, nothing is changed.
    assert_eq!(restarted.resize_towards(view, Direction::Left, AREA, MIN), Vec::new());
    assert_eq!(restarted.take_notices().len(), 1);

    // Then the daemon: the same view and pane stay selected.
    restarted.connected();
    restarted.apply_listing(daemon.state.clone());
    assert!(!restarted.from_cache());
    assert_eq!(restarted.active_view(), Some(view));
    assert_eq!(restarted.focused_pane(view), Some(second_pane));

    // A selection that no longer fits falls back.
    daemon.view_mut(view).archived_at = Some(Timestamp(9));
    restarted.apply_listing(daemon.state.clone());
    assert_ne!(restarted.active_view(), Some(view));
}

#[test]
fn a_new_workspace_gets_a_first_view_which_is_shown() {
    let daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let create = workbench.create_workspace("Backend".to_owned());
    let [DaemonRequest::Workbench { id, .. }] = create.as_slice() else { panic!("{create:?}") };
    let workspace = Workspace::new(WorkspaceId::new(), "Backend".to_owned(), Vec::new()).unwrap();
    let next = workbench.answered(*id, Ok(WorkbenchReply::Workspace(workspace.clone())));
    let [
        DaemonRequest::Workbench { id, op: WorkbenchOp::CreateView { workspace: w, name, layout } },
    ] = next.as_slice()
    else {
        panic!("{next:?}")
    };
    assert_eq!((*w, name.as_str(), layout), (workspace.id, FIRST_VIEW_NAME, &None));
    let view = View::new(ViewId::new(), workspace.id, name.clone(), None).unwrap();
    workbench.answered(*id, Ok(WorkbenchReply::View(view.clone())));
    assert_eq!(workbench.active_view(), Some(view.id));
    assert_eq!(workbench.open_views(workspace.id).len(), 1);
}

#[test]
fn a_failed_operation_becomes_a_bounded_notice() {
    let daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let view = workbench.active_view().unwrap();
    let close = workbench.close_view(view, Vec::new());
    let [DaemonRequest::Workbench { id, .. }] = close.as_slice() else { panic!("{close:?}") };
    let error = RequestError {
        code: Some(ErrorCode::PermissionDenied),
        message: format!("nein\u{1b}[2J{}", "x".repeat(1000)),
    };
    workbench.answered(*id, Err(error));
    let notices = workbench.take_notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].starts_with("The view could not be closed: nein"), "{}", notices[0]);
    assert!(!notices[0].chars().any(char::is_control));
    assert!(notices[0].chars().count() < 250);
}

#[test]
fn a_kernel_is_restarted_once_at_a_time() {
    let daemon = Daemon::new();
    let surface = daemon.state.surfaces[0].id;
    let mut workbench = connected(&daemon);
    let first = workbench.restart_kernel(surface);
    let [DaemonRequest::Workbench { id, op: WorkbenchOp::RestartKernel { surface: s, .. } }] =
        first.as_slice()
    else {
        panic!("{first:?}")
    };
    assert_eq!(*s, surface);
    assert!(workbench.restart_kernel(surface).is_empty(), "not again while the first is in flight");
    workbench.answered(*id, Err(RequestError { code: None, message: "busy".into() }));
    assert_eq!(workbench.take_notices().len(), 1);
    assert_eq!(workbench.restart_kernel(surface).len(), 1, "once answered, it can be asked again");
}

#[test]
fn a_notebook_shown_in_another_view_is_shared_and_its_kernel_untouched() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let empty = daemon.view(workspace, "Empty", &[]);
    let (a, b) = (daemon.surface("A", true), daemon.surface("B", true));
    let busy = daemon.view(workspace, "Busy", &[a, b]);
    let mut workbench = connected(&daemon);
    let main = workbench.active_view().unwrap();
    let pane = workbench.focused_pane(main).unwrap();
    let surface = workbench.layout(main).unwrap().panes()[0].surface;

    // An empty view gets the notebook alone; one with panes gets it on the right.
    let requests = workbench.show_in_view(main, pane, empty, AREA, MIN);
    assert_eq!(layouts(&requests).len(), 1);
    assert_eq!(workbench.layout(empty).unwrap().panes()[0].surface, surface);
    let (id, result) = daemon.apply_layout(&requests[0]);
    workbench.answered(id, result);
    let requests = workbench.show_in_view(main, pane, busy, AREA, MIN);
    assert_eq!(layouts(&requests).len(), 1);
    let (id, result) = daemon.apply_layout(&requests[0]);
    workbench.answered(id, result);
    let panes = workbench.layout(busy).unwrap();
    assert_eq!(panes.panes().iter().map(|p| p.surface).collect::<Vec<_>>(), [a, b, surface]);
    assert!(
        requests.iter().all(|r| !matches!(
            r,
            DaemonRequest::Workbench { op: WorkbenchOp::EndKernel { .. }, .. }
        ))
    );
    // Now shared: closing the first view would not list it as exclusive.
    assert!(workbench.close_view_impact(main).exclusive.is_empty());
    // Not into the view it is in, nor into a view without room.
    assert_eq!(workbench.show_in_view(main, pane, main, AREA, MIN), Vec::new());
    assert_eq!(workbench.show_in_view(main, pane, busy, (500., 800.), MIN), Vec::new());
    assert_eq!(workbench.take_notices().len(), 1);
}

/// The workbench stream: a new view whose one pane shows a notebook that was new just before
/// (a runbook another program opened) is shown once listed; any other new view only appears.
#[test]
fn a_runbook_opened_elsewhere_is_shown_and_other_new_views_are_not() {
    let mut daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let shown = workbench.active_view();
    let workspace = daemon.state.workspaces[0].id;

    // Another client makes an empty view: listed, not shown.
    let other = daemon.view(workspace, "Elsewhere", &[]);
    let view = daemon.state.views.iter().find(|v| v.id == other).unwrap().clone();
    assert_eq!(workbench.changed(WorkbenchChange::View(view)), [DaemonRequest::Refresh]);
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), shown);

    // A view of an existing notebook: not shown either.
    let existing = daemon.state.surfaces[0].id;
    let again = daemon.view(workspace, "Again", &[existing]);
    let view = daemon.state.views.iter().find(|v| v.id == again).unwrap().clone();
    workbench.changed(WorkbenchChange::View(view));
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), shown);

    // `console runbook open`: a new notebook, then a view of its own: shown once listed.
    let runbook = daemon.surface("Deploy", false);
    let surface = daemon.state.surfaces.iter().find(|s| s.id == runbook).unwrap().clone();
    assert!(workbench.changed(WorkbenchChange::Surface(surface)).is_empty());
    let opened = daemon.view(workspace, "Deploy", &[runbook]);
    let view = daemon.state.views.iter().find(|v| v.id == opened).unwrap().clone();
    assert_eq!(workbench.changed(WorkbenchChange::View(view)), [DaemonRequest::Refresh]);
    assert_eq!(workbench.active_view(), shown, "not before the listing has it");
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), Some(opened));
}

/// A view the window knows is brought up to date in place; one with a layout transaction of
/// the window's own on its way waits for that answer.
#[test]
fn a_known_view_is_updated_in_place_unless_a_transaction_is_on_its_way() {
    let mut daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let view = workbench.active_view().unwrap();
    daemon.view_mut(view).rename(1, "Renamed".to_owned()).unwrap();
    let renamed = daemon.view_mut(view).clone();
    assert!(workbench.changed(WorkbenchChange::View(renamed)).is_empty());
    assert_eq!(workbench.view(view).unwrap().name, "Renamed");
}

/// The view a window was started to show (`--show-view`) is shown once listed.
#[test]
fn the_view_to_show_is_shown_once_listed() {
    let mut daemon = Daemon::new();
    let mut workbench = Workbench::new();
    let workspace = daemon.state.workspaces[0].id;
    let surface = daemon.state.surfaces[0].id;
    let wanted = daemon.view(workspace, "Deploy", &[surface]);
    workbench.follow(wanted);
    assert_eq!(workbench.active_view(), None, "nothing listed yet");
    workbench.connected();
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), Some(wanted));
    // Shown once: the user may go elsewhere afterwards.
    let first = daemon.state.views[0].id;
    workbench.activate(first);
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), Some(first));
}

/// A batch's answer reaches the pane that watches it: its runs, or its refusal with a notice.
#[test]
fn a_batch_is_answered_with_its_runs_or_refused_with_a_notice() {
    let daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let surface = daemon.state.surfaces[0].id;
    let document = daemon.state.surfaces[0].document;
    let cell = CellId::new();
    let requests = workbench.run_cells(surface, document, vec![(cell, 1)]);
    assert_eq!(requests.len(), 1, "the kernel is live: no start");
    let DaemonRequest::Workbench { id, .. } = &requests[0] else { panic!("{requests:?}") };
    let runs = vec![RunId::new()];
    workbench.answered(*id, Ok(WorkbenchReply::Runs(runs.clone())));
    assert_eq!(workbench.take_batch_answers(), [(document, Some(runs))]);

    let requests = workbench.run_cells(surface, document, vec![(cell, 1)]);
    let DaemonRequest::Workbench { id, .. } = &requests[0] else { panic!("{requests:?}") };
    workbench.answered(*id, Err(stale()));
    assert_eq!(workbench.take_batch_answers(), [(document, None)]);
    let notices = workbench.take_notices();
    assert!(notices[0].starts_with("The commands did not run: stale revision"), "{notices:?}");
}

/// F-032, spec §3.9 "move a surface to another … window": the notebook gets a view of its own,
/// named after it, in the same workspace; once that exists, a new window is to show it and the
/// pane leaves the view it was in. Shown in a new window as well, the pane stays.
#[test]
fn a_notebook_moved_or_shown_in_a_new_window_gets_a_view_of_its_own() {
    let daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let main = workbench.active_view().unwrap();
    let pane = workbench.focused_pane(main).unwrap();
    let surface = workbench.layout(main).unwrap().panes()[0].surface;
    let workspace = daemon.state.workspaces[0].id;

    let requests = workbench.move_to_new_window(main, pane);
    let [
        DaemonRequest::Workbench { id, op: WorkbenchOp::CreateView { workspace: w, name, layout } },
    ] = requests.as_slice()
    else {
        panic!("{requests:?}")
    };
    assert_eq!((*w, name.as_str()), (workspace, "API server"));
    let layout = layout.clone().expect("the notebook alone");
    assert_eq!(layout.panes().iter().map(|p| p.surface).collect::<Vec<_>>(), [surface]);
    assert!(workbench.take_windows_to_open().is_empty(), "not before the view exists");

    let view = View::new(ViewId::new(), workspace, name.clone(), Some(layout)).unwrap();
    let next = workbench.answered(*id, Ok(WorkbenchReply::View(view.clone())));
    assert_eq!(workbench.take_windows_to_open(), [view.id]);
    assert_eq!(workbench.active_view(), Some(main), "this window keeps what it shows");
    assert_eq!(layouts(&next).len(), 1, "the pane leaves its view");
    assert!(workbench.layout(main).is_none_or(|l| l.pane(pane).is_none()));
    assert!(
        !next.iter().any(|r| matches!(
            r,
            DaemonRequest::Workbench { op: WorkbenchOp::EndKernel { .. }, .. }
        )),
        "nothing ends"
    );

    // Shown in a new window as well: the pane stays.
    let daemon = Daemon::new();
    let mut workbench = connected(&daemon);
    let main = workbench.active_view().unwrap();
    let pane = workbench.focused_pane(main).unwrap();
    let requests = workbench.show_in_new_window(main, pane);
    let [DaemonRequest::Workbench { id, op: WorkbenchOp::CreateView { workspace, name, layout } }] =
        requests.as_slice()
    else {
        panic!("{requests:?}")
    };
    let view = View::new(ViewId::new(), *workspace, name.clone(), layout.clone()).unwrap();
    let next = workbench.answered(*id, Ok(WorkbenchReply::View(view.clone())));
    assert!(next.is_empty(), "no layout change here");
    assert_eq!(workbench.take_windows_to_open(), [view.id]);
    assert!(workbench.layout(main).is_some_and(|l| l.pane(pane).is_some()));

    // A refusal is a notice, and no window opens.
    let requests = workbench.show_in_new_window(main, pane);
    let [DaemonRequest::Workbench { id, .. }] = requests.as_slice() else { panic!("{requests:?}") };
    workbench.answered(*id, Err(stale()));
    assert!(workbench.take_windows_to_open().is_empty());
    let notices = workbench.take_notices();
    assert!(
        notices[0].starts_with("The notebook could not be shown in a new window"),
        "{notices:?}"
    );
}

/// The M3-10 review's M9 (spec §2.2, F-032): a view made for a notebook another window of this
/// GUI made never switches a window that did not ask for it; one another program made switches
/// only the window that follows new runbooks (the one active last).
#[test]
fn a_new_view_switches_only_a_window_that_asked_or_follows_runbooks() {
    let mut daemon = Daemon::new();
    let workspace = daemon.state.workspaces[0].id;
    let mut workbench = connected(&daemon);
    let shown = workbench.active_view();

    // Another window of this GUI opened a runbook: a new notebook, then its view.
    let runbook = daemon.surface("Deploy", false);
    let surface = daemon.state.surfaces.iter().find(|s| s.id == runbook).unwrap().clone();
    workbench.changed(WorkbenchChange::Surface(surface));
    let opened = daemon.view(workspace, "Deploy", &[runbook]);
    let view = daemon.state.views.iter().find(|v| v.id == opened).unwrap().clone();
    workbench.changed_with(WorkbenchChange::View(view), |surface| surface != runbook);
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), shown, "made by another window of the GUI: not shown");

    // Another program opened one, but this window is not the one that follows: not shown.
    let other = daemon.surface("Release", false);
    let surface = daemon.state.surfaces.iter().find(|s| s.id == other).unwrap().clone();
    workbench.changed(WorkbenchChange::Surface(surface));
    let opened = daemon.view(workspace, "Release", &[other]);
    let view = daemon.state.views.iter().find(|v| v.id == opened).unwrap().clone();
    workbench.changed_with(WorkbenchChange::View(view), |_| false);
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), shown);

    // The window that follows: shown once listed.
    let third = daemon.surface("Rollback", false);
    let surface = daemon.state.surfaces.iter().find(|s| s.id == third).unwrap().clone();
    workbench.changed(WorkbenchChange::Surface(surface));
    let opened = daemon.view(workspace, "Rollback", &[third]);
    let view = daemon.state.views.iter().find(|v| v.id == opened).unwrap().clone();
    workbench.changed_with(WorkbenchChange::View(view), |surface| surface != runbook);
    workbench.apply_listing(daemon.state.clone());
    assert_eq!(workbench.active_view(), Some(opened));
}
