//! Headless tests of the workbench (spec §3.1, §3.9, §3.10, §10.4; Scenarios L and M) against
//! a scripted daemon.
//!
//! The window is opened through [`open_main_window`] with a scripted connector: the real root
//! view, workbench, connection worker, and notebook panes run against [`Daemon`], which keeps
//! real domain workspaces, views, layouts, surfaces, documents, and kernel sessions and answers
//! the window's requests from them as `consoled` does (layout transactions with revisions,
//! lifecycle operations that end only the kernels named, a listing after every operation but a
//! layout transaction or a rename). What is asserted is what the window's last frame showed,
//! where its elements were painted, and which requests reached the daemon.
//!
//! No daemon, no pipe and no process is started here.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use console_domain::clipboard::{ClipboardRequest, ClipboardWrite};
use console_domain::document::{Document, NewCell, SystemNotice};
use console_domain::env::ExecEnv;
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::{
    KernelExit, KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, Profile, TerminalSize,
};
use console_domain::time::Timestamp;
use console_domain::workspace::{Edge, LayoutNode, Pane, Surface, View, Workspace};
use console_protocol::common::ErrorCode;
use console_ui::daemon::{
    ConnectError, Connected, Connector, DaemonEvent, DaemonIdentity, DaemonRequest, Link,
    LinkFuture, RequestError, WorkbenchOp, WorkbenchReply, WorkbenchState,
};
use console_ui::notebook::{NotebookPane, PaneAction, pane_action_id, pane_id, pane_node_id};
use console_ui::workbench::dialog::{action_button_id, view_button_id};
use console_ui::workbench::{SidebarItem, dialog_id, toast_id};
use console_ui::{
    AppOptions, CACHE_DELAY, RootView, ShellText, a11y_id, divider_id, open_main_window,
    sidebar_button_id, sidebar_item_id,
};
use gpui::{
    Bounds, Entity, Focusable, Modifiers, MouseButton, Pixels, TestAppContext, VisualTestContext,
    WindowHandle, px,
};

const INSTANCE: [u8; 16] = [9; 16];

// --- the scripted daemon ---------------------------------------------------------------------------

struct State {
    workbench: WorkbenchState,
    kernels: BTreeMap<KernelSessionId, KernelSessionInfo>,
    documents: BTreeMap<DocumentId, Document>,
    drafts: BTreeMap<PaneId, String>,
    events: Option<async_channel::Sender<Result<DaemonEvent, String>>>,
    requests: Option<async_channel::Receiver<DaemonRequest>>,
    received: Vec<DaemonRequest>,
    /// Every connection attempt waits until this is true.
    accepting: bool,
}

#[derive(Clone)]
struct Daemon(Arc<Mutex<State>>);

fn launch(program: &str, level: KernelLevel) -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level,
    }
}

impl Daemon {
    /// Profiles for PowerShell 7 and Git Bash; one workspace "Default" whose view "Main" shows
    /// one PowerShell notebook with a live kernel.
    fn new() -> Self {
        let profiles = vec![
            Profile {
                id: ProfileId::new(),
                name: "PowerShell 7".to_owned(),
                launch: launch("C:\\Program Files\\PowerShell\\7\\pwsh.exe", KernelLevel::Full),
            },
            Profile {
                id: ProfileId::new(),
                name: "Git Bash".to_owned(),
                launch: launch("C:\\Program Files\\Git\\bin\\bash.exe", KernelLevel::Prompt),
            },
        ];
        let daemon = Self(Arc::new(Mutex::new(State {
            workbench: WorkbenchState { profiles, ..WorkbenchState::default() },
            kernels: BTreeMap::new(),
            documents: BTreeMap::new(),
            drafts: BTreeMap::new(),
            events: None,
            requests: None,
            received: Vec::new(),
            accepting: true,
        })));
        let workspace = daemon.workspace("Default");
        let surface = daemon.surface(0, true);
        daemon.view(workspace, "Main", &[surface]);
        daemon
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("no test panics while it holds the fake")
    }

    fn connector(&self) -> Box<dyn Connector> {
        Box::new(FakeConnector(self.clone()))
    }

    fn workspace(&self, name: &str) -> WorkspaceId {
        let workspace = Workspace::new(WorkspaceId::new(), name.to_owned(), Vec::new()).unwrap();
        let id = workspace.id;
        self.lock().workbench.workspaces.push(workspace);
        id
    }

    /// A surface of profile `profile` (0: PowerShell, 1: Git Bash), with a live kernel or not.
    fn surface(&self, profile: usize, live: bool) -> SurfaceId {
        let mut state = self.lock();
        let profile = state.workbench.profiles[profile].clone();
        let surface =
            Surface::new(SurfaceId::new(), profile.name.clone(), DocumentId::new(), profile.id)
                .unwrap();
        state.documents.insert(surface.document, Document::new(surface.document, surface.id));
        let id = surface.id;
        state.workbench.surfaces.push(surface);
        if live {
            start_kernel(&mut state, id);
        }
        id
    }

    /// A view showing `surfaces` side by side.
    fn view(&self, workspace: WorkspaceId, name: &str, surfaces: &[SurfaceId]) -> ViewId {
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
        let mut state = self.lock();
        state.workbench.views.push(view);
        state.workbench.workspaces.iter_mut().find(|w| w.id == workspace).unwrap().views.push(id);
        id
    }

    fn view_of(&self, view: ViewId) -> View {
        self.lock().workbench.views.iter().find(|v| v.id == view).unwrap().clone()
    }

    fn live_kernel(&self, surface: SurfaceId) -> Option<KernelSessionInfo> {
        self.lock().kernels.values().find(|k| k.surface == surface && k.state.is_live()).cloned()
    }

    fn say(&self, event: DaemonEvent) {
        let state = self.lock();
        let events = state.events.as_ref().expect("a connection is open");
        events.try_send(Ok(event)).expect("the queue is unbounded");
    }

    fn received(&self) -> Vec<DaemonRequest> {
        self.lock().received.clone()
    }

    fn workbench_ops(&self) -> Vec<WorkbenchOp> {
        self.received()
            .into_iter()
            .filter_map(|request| match request {
                DaemonRequest::Workbench { op, .. } => Some(op),
                _ => None,
            })
            .collect()
    }

    /// Answers every request that is waiting, as the daemon would, and records it. Returns
    /// whether there was one.
    fn serve_once(&self) -> bool {
        let mut answers = Vec::new();
        let mut any = false;
        {
            let mut state = self.lock();
            let Some(requests) = state.requests.clone() else { return false };
            while let Ok(request) = requests.try_recv() {
                any = true;
                match &request {
                    DaemonRequest::Refresh => {
                        answers.push(DaemonEvent::Workbench(Box::new(state.workbench.clone())));
                    }
                    DaemonRequest::Workbench { id, op } => {
                        let (result, kernels) = apply(&mut state, op);
                        let refresh = op.refreshes_after(result.is_ok());
                        answers.extend(kernels.into_iter().map(DaemonEvent::Kernel));
                        answers.push(DaemonEvent::Answered { id: *id, result });
                        if refresh {
                            answers.push(DaemonEvent::Workbench(Box::new(state.workbench.clone())));
                        }
                    }
                    DaemonRequest::SubscribeDocument { document, .. } => {
                        if let Some(document) = state.documents.get(document) {
                            answers.push(DaemonEvent::Snapshot(document.snapshot()));
                        }
                    }
                    DaemonRequest::GetPaneDraft { view, pane } => {
                        let draft = state.drafts.get(pane).cloned().unwrap_or_default();
                        answers.push(DaemonEvent::PaneDraft { view: *view, pane: *pane, draft });
                    }
                    _ => {}
                }
                state.received.push(request);
            }
        }
        for answer in answers {
            self.say(answer);
        }
        any
    }
}

/// Starts a kernel session on `surface`; returns it.
fn start_kernel(state: &mut State, surface: SurfaceId) -> KernelSessionInfo {
    let profile =
        state.workbench.surfaces.iter().find(|s| s.id == surface).map(|s| s.profile).unwrap();
    let launch = state
        .workbench
        .profiles
        .iter()
        .find(|p| p.id == profile)
        .map(|p| p.launch.clone())
        .unwrap();
    let info = KernelSessionInfo {
        id: KernelSessionId::new(),
        surface,
        level: launch.level,
        launch,
        state: KernelState::Idle,
        size: TerminalSize::new(80, 24).unwrap(),
        cwd: None,
        fallback_run: None,
        wsl: None,
    };
    if let Some(s) = state.workbench.surfaces.iter_mut().find(|s| s.id == surface) {
        s.kernel = Some(info.id);
        s.revision += 1;
    }
    state.kernels.insert(info.id, info.clone());
    info
}

fn ended(info: &mut KernelSessionInfo) {
    info.state = KernelState::Ended(KernelExit::Code(0));
}

fn refused(code: ErrorCode) -> RequestError {
    RequestError { code: Some(code), message: format!("{code:?}") }
}

/// Carries out one workbench operation as `consoled` does; the answer and the kernel sessions
/// that changed.
fn apply(
    state: &mut State,
    op: &WorkbenchOp,
) -> (Result<WorkbenchReply, RequestError>, Vec<KernelSessionInfo>) {
    let mut changed = Vec::new();
    let result = match op {
        WorkbenchOp::ApplyLayout { view, revision, layout } => {
            let view = state.workbench.views.iter_mut().find(|v| v.id == *view).unwrap();
            match view.apply_layout(*revision, layout.clone()) {
                Ok(_) => Ok(WorkbenchReply::View(view.clone())),
                Err(_) => Err(refused(ErrorCode::StaleRevision)),
            }
        }
        WorkbenchOp::CreateSurface { profile, title } => {
            let surface =
                Surface::new(SurfaceId::new(), title.clone(), DocumentId::new(), *profile).unwrap();
            state.documents.insert(surface.document, Document::new(surface.document, surface.id));
            state.workbench.surfaces.push(surface.clone());
            Ok(WorkbenchReply::Surface(surface))
        }
        WorkbenchOp::StartKernel { surface, .. } => {
            let info = start_kernel(state, *surface);
            changed.push(info.clone());
            Ok(WorkbenchReply::Kernel(Box::new(info)))
        }
        WorkbenchOp::RestartKernel { surface, .. } => {
            for info in state.kernels.values_mut().filter(|k| k.surface == *surface) {
                if info.state.is_live() {
                    ended(info);
                    changed.push(info.clone());
                }
            }
            let info = start_kernel(state, *surface);
            changed.push(info.clone());
            let document =
                state.workbench.surfaces.iter().find(|s| s.id == *surface).unwrap().document;
            let delta = state
                .documents
                .get_mut(&document)
                .unwrap()
                .append_notice(
                    CellId::new(),
                    SystemNotice::KernelRestarted { kernel_session: info.id },
                )
                .unwrap();
            // The delta follows the answer as the daemon's stream would carry it.
            if let Some(events) = &state.events {
                events.try_send(Ok(DaemonEvent::Delta(delta))).unwrap();
            }
            Ok(WorkbenchReply::Kernel(Box::new(info)))
        }
        WorkbenchOp::EndKernel { kernel } => {
            let info = state.kernels.get_mut(kernel).unwrap();
            ended(info);
            changed.push(info.clone());
            Ok(WorkbenchReply::Done)
        }
        WorkbenchOp::CloseView { view, revision, end_kernels } => {
            for kernel in end_kernels {
                let info = state.kernels.get_mut(kernel).unwrap();
                ended(info);
                changed.push(info.clone());
            }
            let view = state.workbench.views.iter_mut().find(|v| v.id == *view).unwrap();
            match view.archive(*revision, Timestamp(10)) {
                Ok(()) => Ok(WorkbenchReply::View(view.clone())),
                Err(_) => Err(refused(ErrorCode::StaleRevision)),
            }
        }
        WorkbenchOp::ReopenView { view, revision } => {
            let view = state.workbench.views.iter_mut().find(|v| v.id == *view).unwrap();
            match view.reopen(*revision) {
                Ok(()) => Ok(WorkbenchReply::View(view.clone())),
                Err(_) => Err(refused(ErrorCode::StaleRevision)),
            }
        }
        WorkbenchOp::CreateWorkspace { name } => {
            let workspace = Workspace::new(WorkspaceId::new(), name.clone(), Vec::new()).unwrap();
            state.workbench.workspaces.push(workspace.clone());
            Ok(WorkbenchReply::Workspace(workspace))
        }
        WorkbenchOp::CreateView { workspace, name, layout } => {
            let view = View::new(ViewId::new(), *workspace, name.clone(), layout.clone()).unwrap();
            state.workbench.views.push(view.clone());
            let owner = state.workbench.workspaces.iter_mut().find(|w| w.id == *workspace).unwrap();
            owner.views.push(view.id);
            Ok(WorkbenchReply::View(view))
        }
        // As `consoled` imports a runbook: a surface whose command cells are imported, no runs.
        WorkbenchOp::ImportRunbook { title, profile, cells } => {
            let surface =
                Surface::new(SurfaceId::new(), title.clone(), DocumentId::new(), *profile).unwrap();
            let cells = cells.iter().cloned().map(|cell| (CellId::new(), cell)).collect();
            let document = Document::import(surface.document, surface.id, cells).unwrap();
            state.documents.insert(surface.document, document);
            state.workbench.surfaces.push(surface.clone());
            Ok(WorkbenchReply::Surface(surface))
        }
        // Recorded; the runs are the daemon's (tested in `consoled` and `apps/console`).
        WorkbenchOp::RunCells { .. } => Ok(WorkbenchReply::Runs(Vec::new())),
        _ => Err(refused(ErrorCode::Unsupported)),
    };
    (result, changed)
}

struct FakeConnector(Daemon);

impl Connector for FakeConnector {
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let mut state = self.0.lock();
            if !state.accepting {
                return Err(ConnectError::Failed("no daemon is running on this channel".into()));
            }
            let (events, received) = async_channel::unbounded();
            let (requests, incoming) = async_channel::unbounded();
            events.try_send(Ok(DaemonEvent::Workbench(Box::new(state.workbench.clone())))).unwrap();
            for kernel in state.kernels.values() {
                events.try_send(Ok(DaemonEvent::Kernel(kernel.clone()))).unwrap();
            }
            state.events = Some(events);
            state.requests = Some(incoming);
            drop(state);
            let daemon = DaemonIdentity { version: "0.2.0".to_owned(), instance: INSTANCE };
            Ok(Connected { daemon, link: Box::new(FakeLink(received)), requests })
        })
    }
}

struct FakeLink(async_channel::Receiver<Result<DaemonEvent, String>>);

impl Link for FakeLink {
    fn next(&mut self) -> LinkFuture<'_, Result<DaemonEvent, String>> {
        Box::pin(async move {
            self.0.recv().await.unwrap_or_else(|_| Err("the fake dropped the connection".into()))
        })
    }
}

// --- the window ------------------------------------------------------------------------------------

fn open_with(
    cx: &mut TestAppContext,
    daemon: &Daemon,
    cache_dir: Option<PathBuf>,
) -> (WindowHandle<RootView>, VisualTestContext) {
    let options = AppOptions { activate: false, cache_dir, ..AppOptions::default() };
    let window = cx
        .update(|cx| open_main_window(cx, &options, Some(daemon.connector())))
        .expect("the test platform can always open a window");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    settle(&mut cx, daemon);
    (window, cx)
}

fn open(cx: &mut TestAppContext, daemon: &Daemon) -> (WindowHandle<RootView>, VisualTestContext) {
    open_with(cx, daemon, None)
}

/// Lets the window and the daemon talk until neither has anything left to say.
fn settle(cx: &mut VisualTestContext, daemon: &Daemon) {
    cx.run_until_parked();
    while daemon.serve_once() {
        cx.run_until_parked();
    }
}

fn shown(window: WindowHandle<RootView>, cx: &VisualTestContext) -> ShellText {
    window.read_with(cx, |root, _| root.shown().clone()).expect("open")
}

fn pane_entity(
    window: WindowHandle<RootView>,
    cx: &VisualTestContext,
    pane: PaneId,
) -> Entity<NotebookPane> {
    window.read_with(cx, |root, _| root.pane_entity(pane).cloned()).unwrap().expect("a pane")
}

fn header_of(window: WindowHandle<RootView>, cx: &VisualTestContext, pane: PaneId) -> String {
    window
        .read_with(cx, |root, cx| root.pane_entity(pane).map(|e| e.read(cx).shown().header.clone()))
        .unwrap()
        .expect("a pane")
}

/// Whether the editor of `pane` has the keyboard focus.
fn editor_focused(
    window: WindowHandle<RootView>,
    cx: &mut VisualTestContext,
    pane: PaneId,
) -> bool {
    let entity = pane_entity(window, cx, pane);
    cx.update(|window, cx| entity.read(cx).editor().focus_handle(cx).is_focused(window))
}

#[track_caller]
fn painted(cx: &mut VisualTestContext, id: String) -> Bounds<Pixels> {
    let Some(bounds) = cx.debug_bounds(Box::leak(id.clone().into_boxed_str())) else {
        panic!("`{id}` was not painted")
    };
    assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.), "`{id}`: {bounds:?}");
    bounds
}

fn click(cx: &mut VisualTestContext, id: String) {
    let bounds = painted(cx, id);
    cx.simulate_click(bounds.center(), Modifiers::none());
}

fn active_view(window: WindowHandle<RootView>, cx: &VisualTestContext) -> ViewId {
    window.read_with(cx, |root, _| root.workbench().active_view()).unwrap().expect("a view")
}

fn layouts(daemon: &Daemon) -> usize {
    daemon.workbench_ops().iter().filter(|op| matches!(op, WorkbenchOp::ApplyLayout { .. })).count()
}

// --- the tests -------------------------------------------------------------------------------------

/// The default view: the sidebar lists the workspace and its view, the one pane shows its
/// notebook, and a one-pane view shows no split UI (spec §3.1).
#[gpui::test]
fn the_window_shows_the_workbench_and_a_one_pane_view_has_no_split_ui(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let text = shown(window, &cx);
    assert_eq!(text.sidebar, ["Default", "Main, shown", "New workspace", "New notebook"]);
    assert_eq!(text.panes.len(), 1);
    assert_eq!(text.kernels, "1 kernel running");
    let pane = text.panes[0];
    assert_eq!(header_of(window, &cx, pane), "PowerShell 7 · pwsh");
    painted(&mut cx, pane_node_id(pane));
    assert!(editor_focused(window, &mut cx, pane), "the editor has the focus (spec §3.3)");
    // No divider, no maximize, no close button.
    let view = active_view(window, &cx);
    assert_eq!(cx.debug_bounds(Box::leak(divider_id(view, &[], 0).into_boxed_str())), None);
    for action in [PaneAction::ToggleMaximize, PaneAction::Close] {
        assert_eq!(cx.debug_bounds(Box::leak(pane_action_id(pane, action).into_boxed_str())), None);
    }
    painted(&mut cx, pane_action_id(pane, PaneAction::SplitRight));
    // The pane asked for its draft; nothing ended anything.
    assert!(
        daemon
            .received()
            .iter()
            .any(|r| matches!(r, DaemonRequest::GetPaneDraft { pane: p, .. } if *p == pane))
    );
}

/// Spec §18 Scenario I in the window, headless (spec §3.6, §3.7, §12.2): a Markdown file with
/// headings, notes, and three `pwsh` blocks opens, after the profile is chosen, as a notebook in
/// a view of its own; nothing runs and no kernel starts. *Run all* lists the three commands in
/// order before anything runs; Cancel runs nothing; confirmed, the kernel is started and the
/// three cells are sent as one batch, each at the revision the list showed.
#[gpui::test]
fn a_runbook_opens_without_running_and_run_all_lists_its_commands_first(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deploy.md");
    std::fs::write(
        &path,
        "# Deploy\n\nThree steps.\n\n```pwsh\nGet-Date\n```\n\nThen:\n\n```pwsh\ncmd /c exit 3\n```\n\n\
         ```bash\nls\n```\n\n```pwsh\nWrite-Output never\n```\n",
    )
    .unwrap();
    window.update(&mut cx, |root, window, cx| root.open_runbook(path, window, cx)).unwrap();
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("Open runbook \u{201c}Deploy\u{201d}"));
    let pwsh = daemon.lock().workbench.profiles[0].id;
    let dialog = window.read_with(&cx, |root, _| root.dialog().cloned()).unwrap().unwrap();
    assert_eq!(dialog.buttons[0].label, "PowerShell 7 (runs 3 of 4 code blocks)");
    // Nothing is imported before the profile is chosen.
    assert!(
        !daemon.workbench_ops().iter().any(|op| matches!(op, WorkbenchOp::ImportRunbook { .. }))
    );
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);

    let ops = daemon.workbench_ops();
    let Some(WorkbenchOp::ImportRunbook { title, profile, cells }) =
        ops.iter().find(|op| matches!(op, WorkbenchOp::ImportRunbook { .. }))
    else {
        panic!("the runbook was imported: {ops:?}")
    };
    assert_eq!((title.as_str(), *profile), ("Deploy", pwsh));
    assert_eq!(cells.iter().filter(|cell| matches!(cell, NewCell::Command(_))).count(), 3);
    // The bash block is a note, and a notice says so.
    assert!(shown(window, &cx).toast.is_some_and(|toast| toast.contains("1 block for bash")));
    // A view of its own, shown; no kernel was started.
    let view = active_view(window, &cx);
    assert_eq!(daemon.view_of(view).name, "Deploy");
    assert!(!ops.iter().any(|op| matches!(op, WorkbenchOp::StartKernel { .. })), "{ops:?}");
    let pane = shown(window, &cx).panes[0];
    let labels = window
        .read_with(&cx, |root, cx| root.pane_entity(pane).map(|e| e.read(cx).shown().cells.clone()))
        .unwrap()
        .expect("the runbook's pane");
    let commands: Vec<&String> = labels.iter().filter(|label| label.contains("command")).collect();
    assert_eq!(commands.len(), 3, "{labels:?}");
    assert!(
        commands.iter().all(|label| label.starts_with("not run, imported from a runbook")),
        "{commands:?}"
    );

    // Run all: the list first; Cancel runs nothing.
    cx.simulate_keystrokes("alt-shift-r");
    settle(&mut cx, &daemon);
    let dialog = window.read_with(&cx, |root, _| root.dialog().cloned()).unwrap().unwrap();
    assert_eq!(dialog.title, "Run all: 3 commands?");
    assert_eq!(dialog.commands, ["1. Get-Date", "2. cmd /c exit 3", "3. Write-Output never"]);
    painted(&mut cx, console_ui::workbench::command_id(2));
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);
    assert!(!daemon.workbench_ops().iter().any(|op| matches!(op, WorkbenchOp::RunCells { .. })));

    // Confirmed: the kernel starts, then the batch, in that order, at the listed revisions.
    cx.simulate_keystrokes("alt-shift-r");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    let ops = daemon.workbench_ops();
    let start = ops.iter().position(|op| matches!(op, WorkbenchOp::StartKernel { .. }));
    let batch = ops.iter().position(|op| matches!(op, WorkbenchOp::RunCells { .. }));
    assert!(start.is_some() && start < batch, "{ops:?}");
    let Some(WorkbenchOp::RunCells { document, cells }) = batch.map(|at| &ops[at]) else {
        panic!("a batch: {ops:?}")
    };
    let state = daemon.lock();
    let stored = state.documents.get(document).expect("the runbook's document");
    let expected: Vec<(CellId, u64)> = stored
        .cells()
        .iter()
        .filter(|cell| cell.imported())
        .map(|cell| (cell.id, cell.revision))
        .collect();
    assert_eq!(*cells, expected);
}

/// Two notebooks side by side, PowerShell and Git Bash (spec §3.1 "New notebook", §3.9).
#[gpui::test]
fn a_new_notebook_from_another_profile_opens_beside_the_focused_pane(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let first = shown(window, &cx).panes[0];

    cx.simulate_keystrokes("ctrl-shift-n");
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("New notebook"));
    let bash = daemon.lock().workbench.profiles[1].id;
    click(&mut cx, console_ui::workbench::dialog::profile_button_id(bash));
    settle(&mut cx, &daemon);

    let text = shown(window, &cx);
    assert_eq!(text.dialog, None);
    assert_eq!(text.panes.len(), 2);
    assert_eq!(text.panes[0], first);
    let second = text.panes[1];
    // The surface was created, placed in one transaction, and its kernel started.
    let ops = daemon.workbench_ops();
    assert!(
        matches!(&ops[0], WorkbenchOp::CreateSurface { profile, title } if *profile == bash && title == "Git Bash")
    );
    assert!(matches!(ops[1], WorkbenchOp::ApplyLayout { .. }));
    assert!(matches!(ops[2], WorkbenchOp::StartKernel { .. }));
    assert_eq!(header_of(window, &cx, second), "Git Bash · bash (prompt level)");
    assert_eq!(text.kernels, "2 kernels running");

    // Side by side, with a divider between them; the new one has the focus.
    let left = painted(&mut cx, pane_node_id(first));
    let right = painted(&mut cx, pane_node_id(second));
    assert!(right.left() >= left.right(), "{left:?} | {right:?}");
    assert!((f32::from(left.size.width) - f32::from(right.size.width)).abs() <= 2.);
    let view = active_view(window, &cx);
    let divider = painted(&mut cx, divider_id(view, &[], 0));
    assert!(divider.left() >= left.right() - px(1.) && divider.right() <= right.left() + px(1.));
    assert!(editor_focused(window, &mut cx, second));
    painted(&mut cx, pane_action_id(second, PaneAction::Close));

    // Alt+Left moves the focus to the first pane (spec §8.5), Alt+Right back.
    cx.simulate_keystrokes("alt-left");
    settle(&mut cx, &daemon);
    assert!(editor_focused(window, &mut cx, first));
    cx.simulate_keystrokes("alt-right");
    settle(&mut cx, &daemon);
    assert!(editor_focused(window, &mut cx, second));
}

fn two_panes(
    cx: &mut TestAppContext,
) -> (Daemon, WindowHandle<RootView>, VisualTestContext, ViewId) {
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let (a, b) = (daemon.surface(0, true), daemon.surface(1, true));
    let view = daemon.view(workspace, "Two", &[a, b]);
    let (window, mut cx) = open(cx, &daemon);
    click(&mut cx, console_ui::sidebar_item_id(console_ui::workbench::SidebarItem::View(view)));
    settle(&mut cx, &daemon);
    assert_eq!(active_view(window, &cx), view);
    (daemon, window, cx, view)
}

fn first_weight(daemon: &Daemon, view: ViewId) -> f32 {
    match daemon.view_of(view).layout {
        Some(LayoutNode::Split { children, .. }) => children[0].0,
        other => panic!("{other:?}"),
    }
}

/// Resize by keyboard: one transaction per press, on the view's revision (spec §3.9).
#[gpui::test]
fn the_focused_pane_is_resized_by_keyboard(cx: &mut TestAppContext) {
    let (daemon, window, mut cx, view) = two_panes(cx);
    let panes = shown(window, &cx).panes;
    let before = painted(&mut cx, pane_node_id(panes[0])).size.width;
    let revision = daemon.view_of(view).revision;

    cx.simulate_keystrokes("alt-shift-right");
    settle(&mut cx, &daemon);
    assert_eq!(layouts(&daemon), 1);
    assert!((first_weight(&daemon, view) - 0.55).abs() < 1e-3);
    assert_eq!(daemon.view_of(view).revision, revision + 1);
    let after = painted(&mut cx, pane_node_id(panes[0])).size.width;
    assert!(after > before, "{before:?} → {after:?}");

    cx.simulate_keystrokes("alt-shift-left alt-shift-left");
    settle(&mut cx, &daemon);
    assert!((first_weight(&daemon, view) - 0.45).abs() < 1e-3);
}

fn render_count(window: WindowHandle<RootView>, cx: &VisualTestContext) -> u64 {
    window.read_with(cx, |root, _| root.render_count()).expect("the window is open")
}

/// Spec §3.1: a click gives a notebook the keyboard. The window's workbench learns of it from
/// the pane's focus-in listener, after the next frame; when the window syncs its panes before
/// that (a daemon message about the workbench or a kernel, here a key that resizes), the
/// keyboard stays where the user put it, and that pane becomes the focused one.
#[gpui::test]
fn the_pane_that_took_the_keyboard_keeps_it_when_the_window_syncs_before_a_frame(
    cx: &mut TestAppContext,
) {
    let (daemon, window, mut cx, view) = two_panes(cx);
    let panes = shown(window, &cx).panes;
    assert!(editor_focused(window, &mut cx, panes[0]));
    let second = pane_entity(window, &cx, panes[1]);
    // As a click does: the focus moves at once; in the same turn, before any frame, the window
    // syncs its panes.
    cx.update(|window, cx| {
        let editor = second.read(cx).editor().focus_handle(cx);
        window.focus(&editor, cx);
        window.dispatch_action(Box::new(console_ui::workbench::ResizePaneRight), cx);
    });
    settle(&mut cx, &daemon);
    assert!(editor_focused(window, &mut cx, panes[1]), "the keyboard stays in the clicked pane");
    let focused = window.read_with(&cx, |root, _| root.workbench().focused_pane(view)).unwrap();
    assert_eq!(focused, Some(panes[1]), "and its pane is the focused one");
    // A key that moves the keyboard still moves it: the workbench names the pane then.
    cx.simulate_keystrokes("alt-left");
    settle(&mut cx, &daemon);
    assert!(editor_focused(window, &mut cx, panes[0]));
}

/// Spec §1.5 M-08, §3.1: what the daemon says about panes only (here live screens that ended,
/// which no pane watches, as for a flood shown elsewhere) neither redraws the window's root nor
/// looks at the focus; what concerns the root (a kernel session's change) still redraws it.
#[gpui::test]
fn messages_for_panes_only_leave_the_root_alone(cx: &mut TestAppContext) {
    let (daemon, window, mut cx, _view) = two_panes(cx);
    let panes = shown(window, &cx).panes;
    let frames = render_count(window, &cx);
    let events = daemon.lock().events.clone().expect("the window is connected");
    for _ in 0..20 {
        events.try_send(Ok(DaemonEvent::ScreenEnded(RunId::new()))).unwrap();
    }
    settle(&mut cx, &daemon);
    assert_eq!(render_count(window, &cx), frames, "no frame for messages no root state follows");
    assert!(editor_focused(window, &mut cx, panes[0]));

    let kernel = daemon.lock().kernels.values().next().cloned().expect("a kernel session");
    events.try_send(Ok(DaemonEvent::Kernel(kernel))).unwrap();
    settle(&mut cx, &daemon);
    assert!(render_count(window, &cx) > frames, "a kernel session's change is drawn");
}

/// Narrow panes side by side: every header button, the menu among them, stays inside its
/// pane, so that each can be seen and clicked (Scenario L on the desktop clicked a menu
/// button that was cut off).
#[gpui::test]
fn narrow_panes_keep_every_header_button_inside_the_pane(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let surfaces: Vec<SurfaceId> = (0..4).map(|i| daemon.surface(i % 2, true)).collect();
    let view = daemon.view(workspace, "Four", &surfaces);
    let (window, mut cx) = open(cx, &daemon);
    click(&mut cx, console_ui::sidebar_item_id(console_ui::workbench::SidebarItem::View(view)));
    settle(&mut cx, &daemon);
    let panes = shown(window, &cx).panes;
    assert_eq!(panes.len(), 4);
    let actions = [
        PaneAction::SplitRight,
        PaneAction::SplitDown,
        PaneAction::ToggleMaximize,
        PaneAction::Close,
        PaneAction::Menu,
    ];
    for pane in panes {
        let frame = painted(&mut cx, pane_node_id(pane));
        for action in actions {
            let button = painted(&mut cx, pane_action_id(pane, action));
            assert!(
                button.left() >= frame.left() && button.right() <= frame.right() + px(0.5),
                "{action:?} of {pane:?}: {button:?} is outside {frame:?}"
            );
        }
    }
}

/// Resize by mouse: the divider follows the pointer; one transaction when it is let go.
#[gpui::test]
fn a_divider_is_dragged_with_the_mouse(cx: &mut TestAppContext) {
    let (daemon, window, mut cx, view) = two_panes(cx);
    let panes = shown(window, &cx).panes;
    let divider = painted(&mut cx, divider_id(view, &[], 0));
    let left = painted(&mut cx, pane_node_id(panes[0]));
    let start = divider.center();
    let to = gpui::point(left.left() + (left.size.width + divider.size.width) * 0.6, start.y);

    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(layouts(&daemon), 0, "nothing is sent while dragging");
    let dragged = painted(&mut cx, pane_node_id(panes[0])).size.width;
    assert!(dragged < left.size.width, "the pane follows the pointer: {dragged:?}");
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(layouts(&daemon), 1);
    assert!(first_weight(&daemon, view) < 0.45, "{}", first_weight(&daemon, view));
}

/// Close pane (spec §3.10): the surface becomes unplaced and its kernel detached, nothing ends;
/// the toast offers Undo and End kernel.
#[gpui::test]
fn closing_a_pane_detaches_its_kernel_and_undo_brings_it_back(cx: &mut TestAppContext) {
    let (daemon, window, mut cx, _view) = two_panes(cx);
    let panes = shown(window, &cx).panes;
    click(&mut cx, pane_action_id(panes[1], PaneAction::Close));
    settle(&mut cx, &daemon);

    let text = shown(window, &cx);
    assert_eq!(text.panes, [panes[0]]);
    assert!(
        text.toast.as_deref().is_some_and(|t| t.contains("keeps running, detached")),
        "{text:?}"
    );
    assert_eq!(text.kernels, "3 kernels running · 1 detached");
    assert!(!daemon.workbench_ops().iter().any(|op| matches!(op, WorkbenchOp::EndKernel { .. })));
    painted(&mut cx, toast_id::END_KERNEL.to_owned());

    click(&mut cx, toast_id::UNDO.to_owned());
    settle(&mut cx, &daemon);
    let text = shown(window, &cx);
    assert_eq!(text.panes, panes);
    assert_eq!(text.toast, None);
    assert_eq!(text.kernels, "3 kernels running");
    assert_eq!(layouts(&daemon), 2);
}

/// Scenario L: a view with two running kernels, one of which is also shown in another view.
#[gpui::test]
fn closing_a_view_lists_the_exclusive_kernel_and_keeps_it_running(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let (exclusive, shared) = (daemon.surface(0, true), daemon.surface(1, true));
    let closing = daemon.view(workspace, "Closing", &[exclusive, shared]);
    daemon.view(workspace, "Other", &[shared]);
    let (window, mut cx) = open(cx, &daemon);

    let item = console_ui::workbench::SidebarItem::View(closing);
    click(&mut cx, sidebar_button_id(item, "close"));
    settle(&mut cx, &daemon);
    let text = shown(window, &cx);
    assert_eq!(text.dialog.as_deref(), Some("Close view \u{201c}Closing\u{201d}?"));
    let kernel = daemon.live_kernel(exclusive).unwrap().id;
    painted(&mut cx, console_ui::workbench::dialog::kernel_row_id(kernel));
    painted(&mut cx, console_ui::workbench::dialog::kernel_choice_id(kernel, false));
    painted(&mut cx, dialog_id::UNAFFECTED.to_owned());
    let dialog = window.read_with(&cx, |root, _| root.dialog().cloned()).unwrap().unwrap();
    assert_eq!(dialog.choices.len(), 1);
    assert_eq!(dialog.unaffected.len(), 1);
    assert!(dialog.unaffected[0].starts_with("Git Bash"), "{:?}", dialog.unaffected);

    // Keep running (the default): the view closes, the kernel is detached, nothing ends.
    click(&mut cx, dialog_id::CONFIRM.to_owned());
    settle(&mut cx, &daemon);
    let ops = daemon.workbench_ops();
    assert!(
        matches!(&ops[..], [WorkbenchOp::CloseView { view, end_kernels, .. }] if *view == closing && end_kernels.is_empty())
    );
    assert!(daemon.live_kernel(exclusive).is_some(), "Keep running leaves it running");
    let text = shown(window, &cx);
    assert_eq!(text.dialog, None);
    assert_eq!(text.kernels, "3 kernels running · 1 detached");
    assert!(text.sidebar.iter().any(|item| item == "Recently closed (1)"), "{:?}", text.sidebar);

    // The closed view is reopened from the sidebar.
    click(
        &mut cx,
        console_ui::sidebar_item_id(console_ui::workbench::SidebarItem::Closed(workspace)),
    );
    settle(&mut cx, &daemon);
    click(
        &mut cx,
        sidebar_button_id(console_ui::workbench::SidebarItem::ClosedView(closing), "reopen"),
    );
    settle(&mut cx, &daemon);
    assert_eq!(active_view(window, &cx), closing);
    assert_eq!(shown(window, &cx).kernels, "3 kernels running");
}

/// The dialog's End ends exactly the exclusive kernel.
#[gpui::test]
fn ending_the_exclusive_kernel_when_closing_a_view(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let exclusive = daemon.surface(0, true);
    let closing = daemon.view(workspace, "Closing", &[exclusive]);
    let (window, mut cx) = open(cx, &daemon);
    click(&mut cx, sidebar_button_id(console_ui::workbench::SidebarItem::View(closing), "close"));
    settle(&mut cx, &daemon);
    let kernel = daemon.live_kernel(exclusive).unwrap().id;
    click(&mut cx, console_ui::workbench::dialog::kernel_choice_id(kernel, true));
    click(&mut cx, dialog_id::CONFIRM.to_owned());
    settle(&mut cx, &daemon);
    let ops = daemon.workbench_ops();
    assert!(
        matches!(&ops[..], [WorkbenchOp::CloseView { end_kernels, .. }] if end_kernels == &[kernel])
    );
    assert!(daemon.live_kernel(exclusive).is_none());
    assert_eq!(shown(window, &cx).kernels, "1 kernel running");
}

/// Scenario M: the shell exited; Restart kernel brings a new kernel session and the "Kernel
/// restarted" cell, which comes from the daemon.
#[gpui::test]
fn restart_kernel_on_a_surface_whose_shell_exited(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let pane = shown(window, &cx).panes[0];
    let surface = daemon.lock().workbench.surfaces[0].id;
    // `exit`: the kernel ends.
    let mut info = daemon.live_kernel(surface).unwrap();
    ended(&mut info);
    daemon.lock().kernels.insert(info.id, info.clone());
    daemon.say(DaemonEvent::Kernel(info));
    settle(&mut cx, &daemon);
    assert_eq!(header_of(window, &cx, pane), "PowerShell 7 · pwsh · ended");

    // The notebook's menu offers Restart kernel, and no End kernel for a kernel that ended.
    click(&mut cx, pane_action_id(pane, PaneAction::Menu));
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("Notebook \u{201c}PowerShell 7\u{201d}"));
    let end = action_button_id(PaneAction::EndKernel);
    assert_eq!(cx.debug_bounds(Box::leak(end.into_boxed_str())), None);
    click(&mut cx, action_button_id(PaneAction::RestartKernel));
    settle(&mut cx, &daemon);
    assert!(
        daemon
            .workbench_ops()
            .iter()
            .any(|op| matches!(op, WorkbenchOp::RestartKernel { surface: s, .. } if *s == surface))
    );
    assert_eq!(header_of(window, &cx, pane), "PowerShell 7 · pwsh");
    let entity = pane_entity(window, &cx, pane);
    let cells = cx.update(|_, cx| entity.read(cx).shown().cells.clone());
    assert_eq!(cells, ["Kernel restarted"]);
    // The click put the focus on the menu button; the action hands it to the editor, so
    // that what is typed next is a command and Enter does not open the menu again.
    assert!(editor_focused(window, &mut cx, pane));
}

/// Restarting while a run is in progress asks first (spec §3.10).
#[gpui::test]
fn restarting_a_busy_kernel_asks_first(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let pane = shown(window, &cx).panes[0];
    let surface = daemon.lock().workbench.surfaces[0].id;
    let mut info = daemon.live_kernel(surface).unwrap();
    info.state = KernelState::Busy(console_domain::ids::RunId::new());
    daemon.lock().kernels.insert(info.id, info.clone());
    daemon.say(DaemonEvent::Kernel(info));
    settle(&mut cx, &daemon);

    restart_from_menu(&mut cx, &daemon, pane);
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("Restart the kernel?"));
    assert!(daemon.workbench_ops().is_empty(), "nothing before the answer");
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).dialog, None);
    assert!(daemon.workbench_ops().is_empty(), "Cancel does nothing");
    let entity = pane_entity(window, &cx, pane);
    assert!(
        cx.update(|window, cx| entity.read(cx).contains_focus(window, cx)),
        "the focus comes back to where it was"
    );

    restart_from_menu(&mut cx, &daemon, pane);
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    assert_eq!(daemon.workbench_ops().len(), 1);
}

fn restart_from_menu(cx: &mut VisualTestContext, daemon: &Daemon, pane: PaneId) {
    click(cx, pane_action_id(pane, PaneAction::Menu));
    settle(cx, daemon);
    click(cx, action_button_id(PaneAction::RestartKernel));
    settle(cx, daemon);
}

/// A notebook is shown in another view as well (spec §3.9); its kernel is untouched, and it is
/// then shared between the two views (Scenario L's set-up).
#[gpui::test]
fn a_notebook_is_shown_in_another_view(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let other = daemon.view(workspace, "Other", &[]);
    let (window, mut cx) = open(cx, &daemon);
    let pane = shown(window, &cx).panes[0];
    let surface = daemon.lock().workbench.surfaces[0].id;

    click(&mut cx, pane_action_id(pane, PaneAction::Menu));
    settle(&mut cx, &daemon);
    click(&mut cx, action_button_id(PaneAction::ShowInView));
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("Show in another view"));
    click(&mut cx, view_button_id(other));
    settle(&mut cx, &daemon);
    let shown_in = daemon.view_of(other).layout.expect("a pane in the other view");
    assert_eq!(shown_in.panes()[0].surface, surface);
    assert!(shown(window, &cx).toast.is_some_and(|t| t.contains("Other")));
    assert_eq!(shown(window, &cx).panes, [pane], "the shown view is unchanged");
    assert!(!daemon.workbench_ops().iter().any(|op| matches!(op, WorkbenchOp::EndKernel { .. })));
    assert!(editor_focused(window, &mut cx, pane), "the menu's action hands the keyboard back");

    // The other view's pane is made when that view is shown: it knows the kernel session the
    // daemon announced before, and takes commands.
    click(&mut cx, console_ui::sidebar_item_id(console_ui::workbench::SidebarItem::View(other)));
    settle(&mut cx, &daemon);
    let there = shown(window, &cx).panes;
    assert_eq!(there.len(), 1);
    assert_ne!(there[0], pane);
    assert_eq!(header_of(window, &cx, there[0]), "PowerShell 7 · pwsh");
}

/// Spec §10.4, F-015: the window shows the last layout from its own cache before the daemon
/// answers, with the same focused pane, and then reconciles.
#[gpui::test]
fn a_restarted_window_shows_its_cached_layout_before_the_daemon_answers(app: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let (a, b) = (daemon.surface(0, true), daemon.surface(1, true));
    let view = daemon.view(workspace, "Two", &[a, b]);
    let (window, mut cx) = open_with(app, &daemon, Some(dir.path().to_owned()));
    click(&mut cx, console_ui::sidebar_item_id(console_ui::workbench::SidebarItem::View(view)));
    settle(&mut cx, &daemon);
    let panes = shown(window, &cx).panes;
    cx.simulate_keystrokes("alt-right");
    settle(&mut cx, &daemon);
    assert!(editor_focused(window, &mut cx, panes[1]));
    cx.executor().advance_clock(CACHE_DELAY + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    assert!(cache_written(dir.path()));
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();

    // The daemon does not answer yet: the window shows the cached view and pane at once.
    daemon.lock().accepting = false;
    let options = AppOptions {
        activate: false,
        cache_dir: Some(dir.path().to_owned()),
        ..AppOptions::default()
    };
    let window = app.update(|cx| open_main_window(cx, &options, Some(daemon.connector()))).unwrap();
    let mut cx = VisualTestContext::from_window(window.into(), app);
    cx.run_until_parked();
    assert_eq!(active_view(window, &cx), view);
    assert_eq!(shown(window, &cx).panes, panes);
    assert!(editor_focused(window, &mut cx, panes[1]), "the focused pane comes back");
    painted(&mut cx, pane_node_id(panes[0]));
    let cached_first = pane_entity(window, &cx, panes[0]);
    painted(&mut cx, pane_id::HEADER.to_owned());

    // Then the daemon: the same layout, now live.
    daemon.lock().accepting = true;
    cx.executor().advance_clock(console_ui::daemon::RECONNECT_DELAY_CAP * 2);
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).panes, panes);
    assert!(window.read_with(&cx, |root, _| !root.workbench().from_cache()).unwrap());
    // The reconcile keeps the panes' elements, and so their ids for assistive technology.
    assert_eq!(pane_entity(window, &cx, panes[0]), cached_first);
    painted(&mut cx, pane_node_id(panes[0]));
    painted(&mut cx, pane_node_id(panes[1]));
}

/// Spec §10.4: when the daemon answers as soon as the window opens, the cache is still shown
/// first and the daemon's workbench reconciles it; the view and the focused pane come back
/// (Scenario P on the desktop).
#[gpui::test]
fn a_restarted_window_keeps_its_focused_pane_when_the_daemon_answers_at_once(
    app: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let (a, b) = (daemon.surface(0, true), daemon.surface(1, true));
    let view = daemon.view(workspace, "Two", &[a, b]);
    let (window, mut cx) = open_with(app, &daemon, Some(dir.path().to_owned()));
    click(&mut cx, console_ui::sidebar_item_id(console_ui::workbench::SidebarItem::View(view)));
    settle(&mut cx, &daemon);
    let panes = shown(window, &cx).panes;
    cx.simulate_keystrokes("alt-right");
    settle(&mut cx, &daemon);
    assert!(editor_focused(window, &mut cx, panes[1]));
    cx.executor().advance_clock(CACHE_DELAY + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    assert!(cache_written(dir.path()));
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();

    let (window, mut cx) = open_with(app, &daemon, Some(dir.path().to_owned()));
    assert!(window.read_with(&cx, |root, _| !root.workbench().from_cache()).unwrap());
    assert_eq!(active_view(window, &cx), view);
    assert_eq!(shown(window, &cx).panes, panes);
    assert!(editor_focused(window, &mut cx, panes[1]), "the focused pane comes back");
}

fn cache_written(dir: &Path) -> bool {
    dir.join(console_ui::workbench::cache::CACHE_FILE).is_file()
}

/// Spec §12.2: every pane of the shown view whose notebook's kernel session asks shows its own
/// clipboard question. A question whose notebook no shown pane displays shows no bar; the
/// status bar counts it and the sidebar marks the views that show it; showing such a view
/// shows its bar.
#[gpui::test]
fn a_question_is_shown_in_each_pane_of_its_notebook_and_marked_elsewhere(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let workspace = daemon.lock().workbench.workspaces[0].id;
    let main = daemon.lock().workbench.views[0].id;
    let first = daemon.lock().workbench.surfaces[0].id;
    let bash = daemon.surface(1, true);
    let side = daemon.view(workspace, "Side", &[bash, first]);
    let (window, mut cx) = open(cx, &daemon);
    assert_eq!(active_view(window, &cx), main);
    let ask = |surface: SurfaceId, text: &str| {
        let kernel = daemon.live_kernel(surface).expect("a live kernel").id;
        let write =
            ClipboardWrite { run: None, clipboard: true, primary: false, text: text.into() };
        DaemonEvent::Clipboard(ClipboardRequest {
            kernel_session: kernel,
            surface,
            write,
            ask: true,
        })
    };
    let bars = |window: WindowHandle<RootView>, cx: &VisualTestContext| {
        window.read_with(cx, |root, _| root.clipboard_bars().count()).expect("open")
    };

    daemon.say(ask(bash, "from bash"));
    settle(&mut cx, &daemon);
    assert_eq!(bars(window, &cx), 0, "no pane of the shown view displays it");
    let text = shown(window, &cx);
    assert_eq!(text.clipboard, "1 clipboard question waiting");
    painted(&mut cx, a11y_id::CLIPBOARD.to_owned());
    let marked: Vec<&String> = text.sidebar.iter().filter(|l| l.contains("clipboard")).collect();
    assert_eq!(marked.len(), 1, "{:?}", text.sidebar);
    assert!(marked[0].starts_with("Side"), "{marked:?}");

    // Showing the view shows the question in the pane of its notebook.
    click(&mut cx, sidebar_item_id(SidebarItem::View(side)));
    settle(&mut cx, &daemon);
    assert_eq!(active_view(window, &cx), side);
    assert_eq!(bars(window, &cx), 1);
    let text = shown(window, &cx);
    assert_eq!(text.clipboard, "");
    assert!(!text.sidebar.iter().any(|l| l.contains("clipboard")), "{:?}", text.sidebar);

    // A question of the other notebook: each pane shows its own.
    daemon.say(ask(first, "from pwsh"));
    settle(&mut cx, &daemon);
    assert_eq!(bars(window, &cx), 2);
    assert_eq!(shown(window, &cx).clipboard, "");
}

// --- the command palette and the keyboard alone (spec §3.1, §8.3, §8.5, F-018) --------------------

/// The titles and the keys the open palette lists, in order.
fn palette_rows(
    window: WindowHandle<RootView>,
    cx: &VisualTestContext,
) -> Option<Vec<(String, Option<String>)>> {
    window
        .read_with(cx, |root, _| {
            root.palette().map(|palette| {
                palette
                    .rows()
                    .iter()
                    .map(|row| {
                        let entry = palette.entry(row);
                        (entry.title.to_owned(), entry.shortcut.clone())
                    })
                    .collect()
            })
        })
        .expect("open")
}

/// Runs a command from the palette by what is typed: Ctrl+Shift+P, `query`, Enter.
fn run_command(cx: &mut VisualTestContext, daemon: &Daemon, query: &str) {
    cx.simulate_keystrokes("ctrl-shift-p");
    settle(cx, daemon);
    cx.simulate_input(query);
    settle(cx, daemon);
    cx.simulate_keystrokes("enter");
    settle(cx, daemon);
}

/// The palette lists the commands with the keys that run them where the focus is, narrows
/// them as the user types, and runs the chosen one where the focus was (spec §3.1, F-018).
#[gpui::test]
fn the_palette_lists_commands_with_their_keys_and_runs_one(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let first = shown(window, &cx).panes[0];

    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    let rows = palette_rows(window, &cx).expect("Ctrl+Shift+P opens the palette");
    let keys_of = |title: &str| {
        rows.iter()
            .find(|(t, _)| t == title)
            .unwrap_or_else(|| panic!("{title} in {rows:?}"))
            .1
            .clone()
    };
    if !cfg!(target_os = "macos") {
        assert_eq!(keys_of("Split right").as_deref(), Some("Alt+Shift+D"));
        assert_eq!(keys_of("Close pane").as_deref(), Some("Ctrl+Shift+W"));
        assert_eq!(keys_of("Find in notebook").as_deref(), Some("Ctrl+F"));
        assert_eq!(keys_of("Answer the clipboard question").as_deref(), Some("Ctrl+Shift+F6"));
    }
    assert_eq!(keys_of("Close view"), None, "a command without keys is listed all the same");
    for title in ["New workspace…", "New view…", "Rename view…", "Restart kernel"] {
        keys_of(title);
    }
    // Nothing runs and no find is open: their commands are not offered.
    for absent in ["Send Escape to the program", "Find next", "Copy the last output"] {
        assert!(!rows.iter().any(|(t, _)| t == absent), "{absent} in {rows:?}");
    }
    assert!(!editor_focused(window, &mut cx, first), "the palette's field has the keyboard");
    painted(&mut cx, console_ui::palette::palette_id::PALETTE.to_owned());
    painted(&mut cx, console_ui::palette::item_id("workbench::SplitRight"));

    // Typing narrows the list; the keys of the window are the field's meanwhile.
    cx.simulate_input("split right");
    settle(&mut cx, &daemon);
    let rows = palette_rows(window, &cx).unwrap();
    assert_eq!(rows[0].0, "Split right", "{rows:?}");
    cx.simulate_keystrokes("alt-left");
    settle(&mut cx, &daemon);
    assert!(palette_rows(window, &cx).is_some(), "the palette stays open");

    // Enter runs it where the focus was: a new notebook right of the focused pane.
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    let text = shown(window, &cx);
    assert_eq!(text.palette, None);
    assert_eq!(text.panes.len(), 2, "{text:?}");
    assert_eq!(text.panes[0], first);
    assert!(editor_focused(window, &mut cx, text.panes[1]), "the new notebook has the focus");

    // Escape closes it and gives the focus back; so does the same key again.
    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);
    assert_eq!(palette_rows(window, &cx), None);
    assert!(editor_focused(window, &mut cx, text.panes[1]));
    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    assert_eq!(palette_rows(window, &cx), None);
    assert!(editor_focused(window, &mut cx, text.panes[1]));

    // A modal dialog keeps the keyboard: the palette does not open over it.
    cx.simulate_keystrokes("ctrl-shift-n");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    assert_eq!(palette_rows(window, &cx), None);
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("New notebook"));
}

/// The keyboard walk (spec §8.5 "Everything works from the keyboard", F-018): create a
/// workspace and a view, open notebooks with two profiles, split, move the focus, resize, run a
/// command, and close the view through its dialog, without the mouse.
#[gpui::test]
fn the_workbench_is_used_from_the_keyboard_alone(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);

    // A workspace, named in its dialog.
    run_command(&mut cx, &daemon, "new workspace");
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("New workspace"));
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("Keys");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    let text = shown(window, &cx);
    assert!(text.sidebar.iter().any(|item| item == "Keys"), "{:?}", text.sidebar);
    assert_eq!(text.empty.as_deref(), Some("This view has no notebooks."));

    // A second view of it.
    run_command(&mut cx, &daemon, "new view");
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("New view"));
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("Second");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    let second = active_view(window, &cx);
    assert_eq!(daemon.view_of(second).name, "Second");

    // A PowerShell notebook (the first profile, the dialog's default), then Git Bash beside it.
    cx.simulate_keystrokes("ctrl-shift-n");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    let pwsh = shown(window, &cx).panes;
    assert_eq!(pwsh.len(), 1);
    assert!(header_of(window, &cx, pwsh[0]).starts_with("PowerShell 7"));
    cx.simulate_keystrokes("ctrl-shift-n");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("right enter");
    settle(&mut cx, &daemon);
    let panes = shown(window, &cx).panes;
    assert_eq!(panes.len(), 2);
    assert!(header_of(window, &cx, panes[1]).starts_with("Git Bash"));

    // Split: another Git Bash below the focused one.
    cx.simulate_keystrokes("alt-shift-s");
    settle(&mut cx, &daemon);
    let panes = shown(window, &cx).panes;
    assert_eq!(panes.len(), 3);
    let (top, bottom) =
        (painted(&mut cx, pane_node_id(panes[1])), painted(&mut cx, pane_node_id(panes[2])));
    assert!(bottom.top() >= top.bottom() - px(1.), "{top:?} / {bottom:?}");

    // Move the focus, resize, run a command.
    cx.simulate_keystrokes("alt-left");
    settle(&mut cx, &daemon);
    assert!(editor_focused(window, &mut cx, pwsh[0]));
    let before = layouts(&daemon);
    cx.simulate_keystrokes("alt-shift-right");
    settle(&mut cx, &daemon);
    assert_eq!(layouts(&daemon), before + 1);
    cx.simulate_input("Get-Date");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    assert!(
        daemon
            .received()
            .iter()
            .any(|r| matches!(r, DaemonRequest::Submit { text, .. } if text == "Get-Date"))
    );

    // Close the view through its dialog: its three kernels keep running, detached.
    run_command(&mut cx, &daemon, "close view");
    assert_eq!(shown(window, &cx).dialog.as_deref(), Some("Close view \u{201c}Second\u{201d}?"));
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    let closed = daemon.workbench_ops().into_iter().any(|op| {
        matches!(op, WorkbenchOp::CloseView { view, end_kernels, .. } if view == second && end_kernels.is_empty())
    });
    assert!(closed, "{:?}", daemon.workbench_ops());
    let text = shown(window, &cx);
    assert_eq!(text.dialog, None);
    assert!(text.kernels.ends_with("3 detached"), "{}", text.kernels);
    assert_ne!(active_view(window, &cx), second);
}

/// Spec §10.6: the keymap file gives commands other keys in place of their defaults; a file
/// with problems is one notice, and the rest of it applies.
#[gpui::test]
fn a_keymap_file_replaces_default_keys_and_its_problems_are_one_notice(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(console_ui::keymap::FILE_NAME);
    std::fs::write(
        &file,
        "[bindings]\n\"workbench::SplitRight\" = \"ctrl-alt-d\"\n\"workbench::NoSuch\" = \"f9\"\n",
    )
    .unwrap();
    let daemon = Daemon::new();
    let options = AppOptions { activate: false, keymap: Some(file), ..AppOptions::default() };
    let window = cx
        .update(|cx| open_main_window(cx, &options, Some(daemon.connector())))
        .expect("the test platform can always open a window");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    settle(&mut cx, &daemon);

    let toast = shown(window, &cx).toast.unwrap_or_default();
    assert!(toast.contains("\u{201c}workbench::NoSuch\u{201d} is not a command"), "{toast}");
    // The default key no longer splits; the file's key does.
    cx.simulate_keystrokes("alt-shift-d");
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).panes.len(), 1);
    cx.simulate_keystrokes("ctrl-alt-d");
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).panes.len(), 2);
    // The palette shows the key that applies.
    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    let rows = palette_rows(window, &cx).unwrap();
    let split = rows.iter().find(|(title, _)| title == "Split right").unwrap();
    if !cfg!(target_os = "macos") {
        assert_eq!(split.1.as_deref(), Some("Ctrl+Alt+D"));
    }
}

/// A keymap file that is not TOML changes nothing: the window opens with every default key
/// and says why once.
#[gpui::test]
fn a_keymap_file_that_does_not_parse_leaves_the_defaults(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(console_ui::keymap::FILE_NAME);
    std::fs::write(&file, "[bindings\n\"workbench::SplitRight\" = \"ctrl-alt-d\"\n").unwrap();
    let daemon = Daemon::new();
    let options = AppOptions { activate: false, keymap: Some(file), ..AppOptions::default() };
    let window = cx
        .update(|cx| open_main_window(cx, &options, Some(daemon.connector())))
        .expect("the test platform can always open a window");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    settle(&mut cx, &daemon);

    let toast = shown(window, &cx).toast.unwrap_or_default();
    assert!(toast.starts_with("Key bindings: ") && toast.contains("line "), "{toast}");
    cx.simulate_keystrokes("alt-shift-d");
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).panes.len(), 2, "the default key splits");
}
