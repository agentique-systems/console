//! Headless tests of several windows of one GUI (spec §2.2 "one process, many windows", §4.6,
//! §7.6, §10.4, F-032, Scenario K) against a scripted daemon that serves several connections.
//!
//! The windows are opened through [`open_windows`] with a factory of scripted connectors: each
//! window is its own client, as in the application. What is asserted is what each window's last
//! frame showed and which requests reached the daemon on which connection.
//!
//! No daemon, no pipe and no process is started here.

use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{
    DocumentId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::{
    KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::StyledText;
use console_domain::run::RunOrigin;
use console_domain::screen::{Cursor, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::time::Timestamp;
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_protocol::client::LastInput;
use console_ui::daemon::{
    ConnectError, Connected, Connector, DaemonEvent, DaemonIdentity, DaemonRequest, Link,
    LinkFuture, RequestError, WorkbenchOp, WorkbenchReply, WorkbenchState,
};
use console_ui::notebook::{NotebookPane, TYPING_TEXT};
use console_ui::workbench::cache;
use console_ui::workbench::windows::{SavedBounds, SavedWindow, WindowState, is_typing};
use console_ui::workbench::{MovePaneToNewWindow, NewWindow, Selection};
use console_ui::{AppOptions, CACHE_DELAY, ConnectorFactory, RootView, open_windows};
use gpui::{
    AnyWindowHandle, Entity, Focusable, Modifiers, TestAppContext, VisualTestContext, WindowHandle,
};

const INSTANCE: [u8; 16] = [5; 16];

// --- the scripted daemon, with one connection per window ---------------------------------------

/// One connection: its queues and what came on it.
struct Conn {
    events: async_channel::Sender<Result<DaemonEvent, String>>,
    requests: async_channel::Receiver<DaemonRequest>,
    received: Vec<DaemonRequest>,
}

struct State {
    workbench: WorkbenchState,
    kernel: KernelSessionInfo,
    document: Document,
    screens: BTreeMap<RunId, ScreenUpdate>,
    conns: Vec<Conn>,
}

#[derive(Clone)]
struct Daemon(Arc<Mutex<State>>);

impl Daemon {
    /// One PowerShell notebook with a live kernel, shown in view "Main" of workspace "Default";
    /// with `views`, more views showing it too.
    fn new(views: &[&str]) -> Self {
        let launch = LaunchSpec {
            env: ExecEnv::Host,
            program: "pwsh.exe".to_owned(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        };
        let profile = Profile { id: ProfileId::new(), name: "PowerShell 7".to_owned(), launch };
        let mut surface =
            Surface::new(SurfaceId::new(), "Notebook".to_owned(), DocumentId::new(), profile.id)
                .unwrap();
        let kernel = KernelSessionInfo {
            id: KernelSessionId::new(),
            surface: surface.id,
            launch: profile.launch.clone(),
            level: KernelLevel::Full,
            state: KernelState::Idle,
            size: TerminalSize::new(80, 24).unwrap(),
            cwd: None,
            fallback_run: None,
            wsl: None,
        };
        surface.kernel = Some(kernel.id);
        let mut workspace =
            Workspace::new(WorkspaceId::new(), "Default".to_owned(), Vec::new()).unwrap();
        let mut all = Vec::new();
        for name in std::iter::once("Main").chain(views.iter().copied()) {
            let layout = Some(LayoutNode::single(Pane::new(surface.id)));
            let view = View::new(ViewId::new(), workspace.id, name.to_owned(), layout).unwrap();
            workspace.views.push(view.id);
            all.push(view);
        }
        let document = Document::new(surface.document, surface.id);
        Self(Arc::new(Mutex::new(State {
            workbench: WorkbenchState {
                workspaces: vec![workspace],
                views: all,
                surfaces: vec![surface],
                profiles: vec![profile],
            },
            kernel,
            document,
            screens: BTreeMap::new(),
            conns: Vec::new(),
        })))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("no test panics while it holds the fake")
    }

    /// Every window gets a connection of its own from this factory.
    fn factory(&self) -> ConnectorFactory {
        let daemon = self.clone();
        Rc::new(move || Some(Box::new(FakeConnector(daemon.clone())) as Box<dyn Connector>))
    }

    fn view(&self, name: &str) -> ViewId {
        self.lock().workbench.views.iter().find(|v| v.name == name).unwrap().id
    }

    fn connections(&self) -> usize {
        self.lock().conns.len()
    }

    /// What came on connection `index`, in order.
    fn received(&self, index: usize) -> Vec<DaemonRequest> {
        self.lock().conns[index].received.clone()
    }

    /// Says `event` on connection `index`.
    fn say(&self, index: usize, event: DaemonEvent) {
        self.lock().conns[index].events.try_send(Ok(event)).expect("the queue is unbounded");
    }

    /// Says `event` on every connection.
    fn say_all(&self, event: &DaemonEvent) {
        for conn in &self.lock().conns {
            conn.events.try_send(Ok(event.clone())).expect("the queue is unbounded");
        }
    }

    /// A command that runs in a live cell: its run starts, and its screen is there.
    fn start_run(&self, text: &str) -> RunId {
        let (cell, run) = (console_domain::ids::CellId::new(), RunId::new());
        let mut state = self.lock();
        let kernel = state.kernel.id;
        let appended =
            state.document.append_command(cell, run, kernel, text.to_owned(), RunOrigin::User);
        let started = state.document.start_run(run, 1, Timestamp(1_000), None, true, 0);
        state.screens.insert(run, screen(run));
        drop(state);
        self.say_all(&DaemonEvent::Delta(appended.unwrap()));
        self.say_all(&DaemonEvent::Delta(started.unwrap()));
        run
    }

    /// Answers every request that is waiting, as the daemon would. Returns whether there was
    /// one.
    fn serve_once(&self) -> bool {
        let mut any = false;
        let mut state = self.lock();
        let count = state.conns.len();
        for index in 0..count {
            let mut answers = Vec::new();
            while let Ok(request) = state.conns[index].requests.try_recv() {
                any = true;
                match &request {
                    DaemonRequest::Refresh => {
                        answers.push(DaemonEvent::Workbench(Box::new(state.workbench.clone())));
                    }
                    DaemonRequest::Workbench { id, op } => {
                        let result = apply(&mut state, op);
                        let refresh = op.refreshes_after(result.is_ok());
                        answers.push(DaemonEvent::Answered { id: *id, result });
                        if refresh {
                            answers.push(DaemonEvent::Workbench(Box::new(state.workbench.clone())));
                        }
                    }
                    DaemonRequest::SubscribeDocument { .. } => {
                        answers.push(DaemonEvent::Snapshot(state.document.snapshot()));
                    }
                    DaemonRequest::SubscribeScreen(run) => {
                        if let Some(screen) = state.screens.get(run) {
                            answers.push(DaemonEvent::Screen(screen.clone()));
                        }
                    }
                    DaemonRequest::GetPaneDraft { view, pane } => {
                        answers.push(DaemonEvent::PaneDraft {
                            view: *view,
                            pane: *pane,
                            draft: String::new(),
                        });
                    }
                    _ => {}
                }
                state.conns[index].received.push(request);
            }
            for answer in answers {
                state.conns[index].events.try_send(Ok(answer)).expect("the queue is unbounded");
            }
        }
        any
    }
}

/// Carries out the workbench operations these tests use, as `consoled` does.
fn apply(state: &mut State, op: &WorkbenchOp) -> Result<WorkbenchReply, RequestError> {
    let refused = || RequestError { code: None, message: "refused".to_owned() };
    match op {
        WorkbenchOp::CreateView { workspace, name, layout } => {
            let view = View::new(ViewId::new(), *workspace, name.clone(), layout.clone()).unwrap();
            state.workbench.views.push(view.clone());
            let owner = state.workbench.workspaces.iter_mut().find(|w| w.id == *workspace);
            owner.ok_or_else(refused)?.views.push(view.id);
            Ok(WorkbenchReply::View(view))
        }
        WorkbenchOp::ApplyLayout { view, revision, layout } => {
            let target = state.workbench.views.iter_mut().find(|v| v.id == *view);
            let target = target.ok_or_else(refused)?;
            target.apply_layout(*revision, layout.clone()).map_err(|_| refused())?;
            Ok(WorkbenchReply::View(target.clone()))
        }
        _ => Err(refused()),
    }
}

fn screen(run: RunId) -> ScreenUpdate {
    ScreenUpdate {
        run,
        reset: true,
        size: TerminalSize::new(80, 24).unwrap(),
        alternate: false,
        cursor: Cursor { col: 4, row: 0, visible: true, ..Cursor::default() },
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: vec![(0, ScreenRow { text: StyledText::plain("in> ").unwrap(), wrapped: false })],
        more: false,
    }
}

struct FakeConnector(Daemon);

impl Connector for FakeConnector {
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let (events, received) = async_channel::unbounded();
            let (requests, incoming) = async_channel::unbounded();
            let mut state = self.0.lock();
            events.try_send(Ok(DaemonEvent::Workbench(Box::new(state.workbench.clone())))).unwrap();
            events.try_send(Ok(DaemonEvent::Kernel(state.kernel.clone()))).unwrap();
            state.conns.push(Conn { events, requests: incoming, received: Vec::new() });
            drop(state);
            let daemon = DaemonIdentity { version: "0.3.0".to_owned(), instance: INSTANCE };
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

// --- the windows ------------------------------------------------------------------------------------

fn options(dir: &Path) -> AppOptions {
    AppOptions { activate: false, cache_dir: Some(dir.to_owned()), ..AppOptions::default() }
}

/// Lets the windows and the daemon talk until neither has anything left to say.
fn settle(cx: &mut VisualTestContext, daemon: &Daemon) {
    cx.run_until_parked();
    while daemon.serve_once() {
        cx.run_until_parked();
    }
}

/// The windows of the application, in the order they opened.
fn windows(cx: &TestAppContext) -> Vec<WindowHandle<RootView>> {
    cx.windows().into_iter().filter_map(|w: AnyWindowHandle| w.downcast::<RootView>()).collect()
}

fn active_view(window: WindowHandle<RootView>, cx: &VisualTestContext) -> Option<ViewId> {
    window.read_with(cx, |root, _| root.workbench().active_view()).expect("open")
}

fn panes(window: WindowHandle<RootView>, cx: &VisualTestContext) -> Vec<PaneId> {
    window.read_with(cx, |root, _| root.shown().panes.clone()).expect("open")
}

fn click(cx: &mut VisualTestContext, id: String) {
    // `debug_bounds` wants a `'static` selector; a test may leak a few short strings.
    let bounds = cx.debug_bounds(Box::leak(id.into_boxed_str())).expect("painted");
    cx.simulate_click(bounds.center(), Modifiers::none());
}

fn pane_of(window: WindowHandle<RootView>, cx: &VisualTestContext) -> Entity<NotebookPane> {
    window.read_with(cx, |root, _| root.pane().cloned().expect("a pane")).expect("open")
}

/// The sizes a connection asked for, with whether each claimed the size authority, and the
/// input it sent, in order.
fn sizes_and_keys(daemon: &Daemon, index: usize) -> Vec<&'static str> {
    daemon
        .received(index)
        .into_iter()
        .filter_map(|request| match request {
            DaemonRequest::Resize { claim: true, .. } => Some("claim"),
            // A window that loses the focus releases the keys still held: no typing.
            DaemonRequest::Input { event, .. } if is_typing(&event) => Some("key"),
            _ => None,
        })
        .collect()
}

// --- the tests --------------------------------------------------------------------------------------

/// F-032: *New window* opens another window with the whole workbench, showing the view this one
/// shows, over a connection of its own; the window cache keeps both windows (spec §10.4).
#[gpui::test]
fn a_new_window_shows_the_same_view_over_a_connection_of_its_own(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(&["Tests"]);
    let opened = cx.update(|cx| open_windows(cx, &options(dir.path()), Some(daemon.factory())));
    let first = opened.expect("the test platform opens windows")[0];
    let mut a = VisualTestContext::from_window(first.into(), cx);
    settle(&mut a, &daemon);
    let tests = daemon.view("Tests");
    click(&mut a, console_ui::sidebar_item_id(console_ui::workbench::SidebarItem::View(tests)));
    settle(&mut a, &daemon);
    assert_eq!(active_view(first, &a), Some(tests));

    a.dispatch_action(NewWindow);
    settle(&mut a, &daemon);
    let all = windows(cx);
    assert_eq!(all.len(), 2, "a second window");
    let second = all[1];
    let mut b = VisualTestContext::from_window(second.into(), cx);
    settle(&mut b, &daemon);
    assert_eq!(daemon.connections(), 2, "each window is a client of its own");
    assert_eq!(active_view(second, &b), Some(tests), "it shows the view of the first");
    assert_eq!(panes(second, &b), panes(first, &a), "the same pane of the same view");
    assert!(second.read_with(&b, |root, _| root.workbench().is_connected()).unwrap());

    // The cache keeps both windows and what each shows.
    a.executor().advance_clock(CACHE_DELAY + Duration::from_millis(50));
    settle(&mut a, &daemon);
    let (_, saved) = cache::load(dir.path()).expect("the cache is written");
    let shows: Vec<Option<ViewId>> = saved.iter().map(|w| w.selection.active).collect();
    assert_eq!(shows, [Some(tests), Some(tests)]);
    assert!(saved.iter().all(|w| w.bounds.is_some()), "with their bounds");
}

/// Spec §10.4: the window set comes back on the next start, each window with the view it
/// showed; a window whose view no longer exists is dropped; a corrupt cache is no cache.
#[gpui::test]
fn the_window_set_comes_back_without_the_views_that_are_gone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(&["Tests"]);
    let (main, tests) = (daemon.view("Main"), daemon.view("Tests"));
    let bounds = |x: f32| {
        Some(SavedBounds { x, y: 40., width: 900., height: 600., state: WindowState::Windowed })
    };
    let window = |view: Option<ViewId>, x: f32| SavedWindow {
        selection: Selection { active: view, ..Selection::default() },
        bounds: bounds(x),
    };
    let state = daemon.lock().workbench.clone();
    let saved =
        [window(Some(tests), 0.), window(Some(ViewId::new()), 300.), window(Some(main), 600.)];
    cache::save(dir.path(), &state, &saved, cache::next_write()).unwrap();

    let opened =
        cx.update(|cx| open_windows(cx, &options(dir.path()), Some(daemon.factory()))).unwrap();
    assert_eq!(opened.len(), 2, "the window of the view that is gone is dropped");
    let mut a = VisualTestContext::from_window(opened[0].into(), cx);
    let mut b = VisualTestContext::from_window(opened[1].into(), cx);
    // Shown at once from the cache, before the daemon answers (spec §10.4).
    a.run_until_parked();
    b.run_until_parked();
    assert_eq!(active_view(opened[0], &a), Some(tests));
    assert_eq!(active_view(opened[1], &b), Some(main));
    settle(&mut a, &daemon);
    settle(&mut b, &daemon);
    assert_eq!(active_view(opened[0], &a), Some(tests), "and after the daemon listed it");
    assert_eq!(active_view(opened[1], &b), Some(main));
    assert_eq!(daemon.connections(), 2);

    // A corrupt cache opens one window, as a first start does.
    for window in windows(cx) {
        window.update(cx, |_, window, _| window.remove_window()).unwrap();
    }
    cx.run_until_parked();
    std::fs::write(cache::cache_path(dir.path()), b"CONSOLE-GUI-CACHE 2\n\xff\xff").unwrap();
    let opened =
        cx.update(|cx| open_windows(cx, &options(dir.path()), Some(daemon.factory()))).unwrap();
    assert_eq!(opened.len(), 1);
}

/// Spec §7.6, Scenario K: a window claims the size authority on its first keystroke into the
/// live cell after the focus came, never on the focus alone; the claim goes before the key on
/// that window's connection. The other window claims when it types.
#[gpui::test]
fn the_size_authority_is_claimed_by_the_first_keystroke_not_the_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(&[]);
    let first =
        cx.update(|cx| open_windows(cx, &options(dir.path()), Some(daemon.factory()))).unwrap()[0];
    let mut a = VisualTestContext::from_window(first.into(), cx);
    settle(&mut a, &daemon);
    a.dispatch_action(NewWindow);
    settle(&mut a, &daemon);
    let second = windows(cx)[1];
    let mut b = VisualTestContext::from_window(second.into(), cx);
    settle(&mut b, &daemon);
    // The first window is the active one (focus events reach an active window only).
    a.update(|window, _| window.activate_window());
    settle(&mut a, &daemon);

    // A program runs; the first window's live cell takes the keyboard: no claim yet.
    let run = daemon.start_run("cat");
    settle(&mut a, &daemon);
    settle(&mut b, &daemon);
    let pane = pane_of(first, &a);
    assert_eq!(a.update(|_, cx| pane.read(cx).attached_run()), Some(run));
    assert!(a.update(|window, cx| pane.read(cx).live_input().focus_handle(cx).is_focused(window)));
    assert_eq!(sizes_and_keys(&daemon, 0), Vec::<&str>::new(), "the focus alone claims nothing");

    // Its first keystroke claims, then goes; the next ones only go.
    a.simulate_input("a");
    settle(&mut a, &daemon);
    a.simulate_input("b");
    settle(&mut a, &daemon);
    assert_eq!(sizes_and_keys(&daemon, 0), ["claim", "key", "key"]);

    // The second window becomes the active one, its live cell has the keyboard; then it types.
    let other = pane_of(second, &b);
    assert_eq!(b.update(|_, cx| other.read(cx).attached_run()), Some(run));
    b.update(|window, cx| {
        window.activate_window();
        let live = other.read(cx).live_input().focus_handle(cx);
        window.focus(&live, cx);
    });
    settle(&mut b, &daemon);
    assert_eq!(sizes_and_keys(&daemon, 1), Vec::<&str>::new());
    b.simulate_input("c");
    settle(&mut b, &daemon);
    assert_eq!(sizes_and_keys(&daemon, 1), ["claim", "key"], "on its own connection");
    assert_eq!(sizes_and_keys(&daemon, 0), ["claim", "key", "key"], "nothing of it on the other");

    // Back in the first window: its first keystroke claims again.
    a.update(|window, _| window.activate_window());
    settle(&mut a, &daemon);
    assert_eq!(sizes_and_keys(&daemon, 0), ["claim", "key", "key"], "the focus alone: nothing");
    a.simulate_input("d");
    settle(&mut a, &daemon);
    assert_eq!(sizes_and_keys(&daemon, 0), ["claim", "key", "key", "claim", "key"]);
}

/// Spec §4.6: while another client typed into the pane's kernel session in the last 10 s, the
/// pane header says "Another window is typing"; it goes when this window types, or after 10 s.
#[gpui::test]
fn another_window_typing_is_shown_for_ten_seconds(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(&[]);
    let first =
        cx.update(|cx| open_windows(cx, &options(dir.path()), Some(daemon.factory()))).unwrap()[0];
    let mut a = VisualTestContext::from_window(first.into(), cx);
    settle(&mut a, &daemon);
    let kernel = daemon.lock().kernel.id;
    let pane = pane_of(first, &a);
    let typing =
        |cx: &mut VisualTestContext| cx.update(|_, cx| pane.read(cx).shown().typing.clone());
    assert_eq!(typing(&mut a), None);

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let at = Timestamp(u64::try_from(now.as_millis()).unwrap());
    daemon.say(0, DaemonEvent::LastInput { kernel, input: LastInput { at, here: false } });
    settle(&mut a, &daemon);
    assert_eq!(typing(&mut a).as_deref(), Some(TYPING_TEXT));

    // This window typed (the daemon says so): gone.
    daemon.say(0, DaemonEvent::LastInput { kernel, input: LastInput { at, here: true } });
    settle(&mut a, &daemon);
    assert_eq!(typing(&mut a), None);

    // Another client long ago: not shown. Another kernel session: not this pane's.
    let old = Timestamp(at.0 - 60_000);
    daemon.say(0, DaemonEvent::LastInput { kernel, input: LastInput { at: old, here: false } });
    let other = KernelSessionId::new();
    daemon.say(0, DaemonEvent::LastInput { kernel: other, input: LastInput { at, here: false } });
    settle(&mut a, &daemon);
    assert_eq!(typing(&mut a), None);
}

/// Spec §3.9 "move a surface to another … window", F-032: the focused notebook gets a view of
/// its own, a new window shows it, and its pane leaves the view it was in; no kernel ends.
#[gpui::test]
fn a_pane_moved_to_a_new_window_gets_a_view_of_its_own(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let daemon = Daemon::new(&[]);
    let first =
        cx.update(|cx| open_windows(cx, &options(dir.path()), Some(daemon.factory()))).unwrap()[0];
    let mut a = VisualTestContext::from_window(first.into(), cx);
    settle(&mut a, &daemon);
    let main = daemon.view("Main");
    assert_eq!(panes(first, &a).len(), 1);

    a.dispatch_action(MovePaneToNewWindow);
    settle(&mut a, &daemon);
    let all = windows(cx);
    assert_eq!(all.len(), 2, "a new window");
    let mut b = VisualTestContext::from_window(all[1].into(), cx);
    settle(&mut b, &daemon);
    let moved = active_view(all[1], &b).expect("it shows a view");
    assert_ne!(moved, main);
    let name = all[1].read_with(&b, |root, _| root.workbench().view(moved).map(|v| v.name.clone()));
    assert_eq!(name.unwrap().as_deref(), Some("Notebook"), "named after the notebook");
    assert_eq!(panes(all[1], &b).len(), 1, "the notebook alone");
    settle(&mut a, &daemon);
    assert!(panes(first, &a).is_empty(), "its pane left the view it was in");
    let ended = daemon.received(0).into_iter().chain(daemon.received(1)).any(|request| {
        matches!(request, DaemonRequest::Workbench { op: WorkbenchOp::EndKernel { .. }, .. })
    });
    assert!(!ended, "nothing ends");
}
