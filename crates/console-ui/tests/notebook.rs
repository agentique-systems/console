//! Headless tests of the notebook pane against a scripted daemon (spec §3.1, §3.2, §3.4, §3.5,
//! §5.4, §7.4, §7.6, §12.2, §1.5 M-09).
//!
//! The window is opened through [`open_main_window`] with a scripted connector in place of the
//! IPC client: the real root view, connection worker and notebook pane run against
//! [`Daemon`], which keeps a real `Document` on its side and answers the pane's requests from
//! it (snapshot, output lines, live screens). What is asserted is what the pane's last frame
//! showed ([`PaneText`]: the strings a screen reader is given), where its elements were
//! painted, and which requests reached the daemon.
//!
//! No daemon, no pipe and no process is started here.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use console_domain::clipboard::{ClipboardRequest, ClipboardVerdict, ClipboardWrite};
use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionRequest, CompletionSource, Completions,
    KernelCompletion,
};
use console_domain::document::{CellKind, Delta, Document, OutputCell, SystemNotice};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::HistoryEntry;
use console_domain::ids::{
    CellId, DocumentId, ItemId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId, ViewId,
    WorkspaceId,
};
use console_domain::input::{InputEvent, Key, KeyAction, NamedKey};
use console_domain::item::{ItemState, OutputItem, Provenance};
use console_domain::kernel::{
    KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSize, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::screen::{Cursor, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::search::{SearchPage, SearchPosition, SearchRequest, comes_after};
use console_domain::time::Timestamp;
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_protocol::client::{ClipboardSettled, ItemContent};
use console_ui::cell::{CellAction, action_id};
use console_ui::clipboard::KEY_GRACE;
use console_ui::clipboard::bar::{ClipboardBar, bar_id};
use console_ui::daemon::{
    ConnectError, Connected, Connector, DaemonEvent, DaemonIdentity, DaemonRequest, Link,
    LinkFuture, OutputLines, STABLE_CONNECTION, WorkbenchState,
};
use console_ui::keys::ESCAPE_DOUBLE_PRESS;
use console_ui::notebook::{
    DRAFT_SAVE_DELAY, FIELD_MIN_WIDTH, FIND_DEBOUNCE, FIND_RETRY, NotebookPane, PaneText,
    cell_editor_id, find_id, history_row_id, live_screen_id, local_time, markdown_id,
    markdown_row_id, output_id, pane_id,
};
use console_ui::rich::{TableKey, item_id, item_part_id};
use console_ui::terminal::{CellMetrics, default_terminal_font};
use console_ui::workbench::AnswerClipboardQuestion;
use console_ui::{AppOptions, RootView, open_main_window};
use gpui::{
    Bounds, ClipboardItem, Entity, Focusable, Modifiers, Pixels, TestAppContext, VisualTestContext,
    WindowHandle, px, size,
};

const INSTANCE: [u8; 16] = [7; 16];

// --- the scripted daemon ---------------------------------------------------------------------------

/// The daemon's side of one surface: the document, its kernel, output lines and live screens.
struct State {
    document: Document,
    surface: Surface,
    kernel: KernelSessionInfo,
    lines: BTreeMap<OutputSource, Vec<LogicalLine>>,
    screens: BTreeMap<RunId, ScreenUpdate>,
    /// The open connection's event queue.
    events: Option<async_channel::Sender<Result<DaemonEvent, String>>>,
    /// The open connection's request queue.
    requests: Option<async_channel::Receiver<DaemonRequest>>,
    /// Every request the pane sent, in order.
    received: Vec<DaemonRequest>,
    connects: usize,
    /// Where the surface is placed.
    view: ViewId,
    pane: PaneId,
    /// The pane's draft, as `get_pane_draft` would return it.
    draft: String,
    /// Commands submitted earlier, newest first.
    history: Vec<String>,
    /// How many of the next fetches are answered with no lines (the daemon has not flushed
    /// them yet).
    empty_fetches: usize,
    /// How many of the next searches are answered with `BUSY` (a newer search of the same
    /// scope on the connection replaced them).
    busy_searches: usize,
    /// The contents of typed output items, as `fetch_item` would return them.
    items: BTreeMap<ItemId, ItemContent>,
}

#[derive(Clone)]
struct Daemon(Arc<Mutex<State>>);

impl Daemon {
    fn new() -> Self {
        let (surface_id, document_id) = (SurfaceId::new(), DocumentId::new());
        let kernel_id = KernelSessionId::new();
        let surface = Surface {
            id: surface_id,
            title: "Notebook".to_owned(),
            document: document_id,
            profile: ProfileId::new(),
            kernel: Some(kernel_id),
            revision: 1,
        };
        let kernel = KernelSessionInfo {
            id: kernel_id,
            surface: surface_id,
            launch: LaunchSpec {
                env: ExecEnv::Host,
                program: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".to_owned(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Full,
            },
            level: KernelLevel::Full,
            state: KernelState::Idle,
            size: TerminalSize::new(40, 10).unwrap(),
            cwd: Some(EnvPath::Host(PathBuf::from("C:\\src"))),
            fallback_run: None,
            wsl: None,
        };
        Self(Arc::new(Mutex::new(State {
            document: Document::new(document_id, surface_id),
            surface,
            kernel,
            lines: BTreeMap::new(),
            screens: BTreeMap::new(),
            events: None,
            requests: None,
            received: Vec::new(),
            connects: 0,
            view: ViewId::new(),
            pane: PaneId::new(),
            draft: String::new(),
            history: Vec::new(),
            empty_fetches: 0,
            busy_searches: 0,
            items: BTreeMap::new(),
        })))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("no test panics while it holds the fake")
    }

    fn connector(&self) -> Box<dyn Connector> {
        Box::new(FakeConnector(self.clone()))
    }

    /// Says `event` on the open connection.
    fn say(&self, event: DaemonEvent) {
        let state = self.lock();
        let events = state.events.as_ref().expect("a connection is open");
        events.try_send(Ok(event)).expect("the queue is unbounded");
    }

    /// Applies a document operation on the daemon's side and says its delta.
    fn change(&self, operation: impl FnOnce(&mut Document) -> Delta) {
        let delta = operation(&mut self.lock().document);
        self.say(DaemonEvent::Delta(delta));
    }

    /// Ends the open connection with `reason`.
    fn drop_connection(&self, reason: &str) {
        if let Some(events) = self.lock().events.take() {
            events.try_send(Err(reason.to_owned())).expect("the queue is unbounded");
        }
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
                    DaemonRequest::SubscribeDocument { .. } => {
                        answers.push(DaemonEvent::Snapshot(state.document.snapshot()));
                    }
                    DaemonRequest::GetPaneDraft { view, pane } => {
                        answers.push(DaemonEvent::PaneDraft {
                            view: *view,
                            pane: *pane,
                            draft: state.draft.clone(),
                        });
                    }
                    DaemonRequest::Fetch { source, first_line, max_lines } => {
                        let mut lines = state.lines.get(source).cloned().unwrap_or_default();
                        if state.empty_fetches > 0 {
                            state.empty_fetches -= 1;
                            lines.clear();
                        }
                        let start = (*first_line as usize).min(lines.len());
                        let end = (start + *max_lines as usize).min(lines.len());
                        answers.push(DaemonEvent::Lines(OutputLines {
                            source: *source,
                            first_line: *first_line,
                            lines: lines[start..end].to_vec(),
                            size: OutputSize::default(),
                        }));
                    }
                    DaemonRequest::SubscribeScreen(run) => {
                        if let Some(screen) = state.screens.get(run) {
                            answers.push(DaemonEvent::Screen(screen.clone()));
                        }
                    }
                    DaemonRequest::FetchItem(item) => {
                        if let Some(content) = state.items.get(item) {
                            answers.push(DaemonEvent::ItemContent(content.clone()));
                        }
                    }
                    // One command completes `Get-Ch`.
                    DaemonRequest::Complete { id, request, .. } => {
                        let replace = request.before.len() as u32;
                        let items = vec![CompletionItem {
                            text: "Get-ChildItem".to_owned(),
                            replace_before: replace,
                            replace_after: 0,
                            display: None,
                            description: None,
                            kind: Some(CompletionKind::Command),
                            source: CompletionSource::Kernel,
                        }];
                        let completions = Completions {
                            items,
                            truncated: false,
                            kernel: KernelCompletion::Answered,
                        };
                        answers.push(DaemonEvent::Completions { id: *id, completions });
                    }
                    DaemonRequest::QueryHistory { id, .. } => {
                        let entries = state
                            .history
                            .iter()
                            .map(|text| HistoryEntry {
                                run: RunId::new(),
                                text: text.clone(),
                                surface: state.surface.id,
                                workspace: None,
                                cwd: None,
                                started_at: Some(Timestamp(1)),
                                status: RunStatus::Succeeded,
                            })
                            .collect();
                        answers.push(DaemonEvent::History { id: *id, entries, more: false });
                    }
                    // The cell operations of spec §3.6 and §3.7, on the daemon's document.
                    DaemonRequest::InsertCell { after, content, .. } => {
                        let delta = state
                            .document
                            .insert_cell(CellId::new(), *after, content.clone())
                            .expect("insert");
                        answers.push(DaemonEvent::Delta(delta));
                    }
                    DaemonRequest::EditCell { cell, revision, text, .. } => {
                        if let Ok(delta) = state.document.edit_cell(*cell, *revision, text.clone())
                        {
                            answers.push(DaemonEvent::Delta(delta));
                        }
                    }
                    DaemonRequest::EditAndRun { cell, revision, text, .. } => {
                        let kernel = state.kernel.id;
                        let edited =
                            state.document.edit_cell(*cell, *revision, text.clone()).expect("edit");
                        let ran = state
                            .document
                            .run_cell(*cell, revision + 1, RunId::new(), kernel, RunOrigin::User)
                            .expect("run");
                        answers.push(DaemonEvent::Delta(edited));
                        answers.push(DaemonEvent::Delta(ran));
                    }
                    DaemonRequest::MoveCell { cell, after, .. } => {
                        let delta = state.document.move_cell(*cell, *after).expect("move");
                        answers.push(DaemonEvent::Delta(delta));
                    }
                    DaemonRequest::DeleteCell { cell, revision, .. } => {
                        if let Ok(delta) = state.document.delete_cell(*cell, *revision) {
                            answers.push(DaemonEvent::Delta(delta));
                        }
                    }
                    DaemonRequest::Search { id, .. } if state.busy_searches > 0 => {
                        state.busy_searches -= 1;
                        answers.push(DaemonEvent::SearchBusy { id: *id });
                    }
                    // Every match in the lines held, in one page.
                    DaemonRequest::Search { id, request } => {
                        let mut matches = Vec::new();
                        for run in state.document.runs() {
                            let source = OutputSource::Run(run.id);
                            let lines = state.lines.get(&source).cloned().unwrap_or_default();
                            matches
                                .extend(request.query.find_in_output(run.cell, source, 0, &lines));
                        }
                        matches.sort_by_key(|found| found.at);
                        matches.retain(|found| comes_after(&found.at, request.after.as_ref()));
                        let page = SearchPage { matches, next: None, unsearchable: false };
                        answers.push(DaemonEvent::SearchResults { id: *id, page });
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

    fn received(&self) -> Vec<DaemonRequest> {
        self.lock().received.clone()
    }

    /// Adds a command cell whose run started, with `lines` of output on the daemon's side.
    fn command(&self, text: &str, lines: &[&str]) -> (CellId, RunId) {
        let mut state = self.lock();
        let (cell, run) = (CellId::new(), RunId::new());
        let kernel = state.kernel.id;
        state
            .document
            .append_command(cell, run, kernel, text.to_owned(), RunOrigin::User)
            .expect("append");
        let number =
            state.document.runs().filter(|r| r.execution_number.is_some()).count() as u64 + 1;
        state.document.start_run(run, number, Timestamp(1_000), None, true, 0).expect("start");
        if !lines.is_empty() {
            let size = OutputSize {
                lines: lines.len() as u64,
                bytes: 10,
                longest_line_cells: lines.iter().map(|l| l.len() as u64).max().unwrap_or(0),
                ..OutputSize::default()
            };
            state.document.grow_output(OutputSource::Run(run), size).expect("grow");
            state.lines.insert(OutputSource::Run(run), lines.iter().map(|l| line(l)).collect());
        }
        (cell, run)
    }
}

struct FakeConnector(Daemon);

impl Connector for FakeConnector {
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let (events, received) = async_channel::unbounded();
            let (requests, incoming) = async_channel::unbounded();
            let mut state = self.0.lock();
            state.connects += 1;
            // One workspace whose view shows the surface in one pane (spec §2.2).
            let pane =
                Pane { id: state.pane, surface: state.surface.id, scroll: None, follow: true };
            let mut workspace =
                Workspace::new(WorkspaceId::new(), "Default".to_owned(), Vec::new()).unwrap();
            let view = View::new(
                state.view,
                workspace.id,
                "Main".to_owned(),
                Some(LayoutNode::single(pane)),
            )
            .unwrap();
            workspace.views.push(view.id);
            let workbench = WorkbenchState {
                workspaces: vec![workspace],
                views: vec![view],
                surfaces: vec![state.surface.clone()],
                profiles: Vec::new(),
            };
            events.try_send(Ok(DaemonEvent::Workbench(Box::new(workbench)))).expect("unbounded");
            events.try_send(Ok(DaemonEvent::Kernel(state.kernel.clone()))).expect("unbounded");
            state.events = Some(events);
            state.requests = Some(incoming);
            drop(state);
            let daemon = DaemonIdentity { version: "0.1.0".to_owned(), instance: INSTANCE };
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

fn line(text: &str) -> LogicalLine {
    LogicalLine::segment(StyledText::plain(text).unwrap(), text.len() as u32, false)
}

fn screen(run: RunId, cols: u16, rows: u16, alternate: bool, text: &[(u16, &str)]) -> ScreenUpdate {
    ScreenUpdate {
        run,
        reset: true,
        size: TerminalSize::new(cols, rows).unwrap(),
        alternate,
        cursor: Cursor { col: 0, row: 0, visible: false, ..Cursor::default() },
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: text
            .iter()
            .map(|(i, t)| (*i, ScreenRow { text: StyledText::plain(*t).unwrap(), wrapped: false }))
            .collect(),
        more: false,
    }
}

// --- the window ------------------------------------------------------------------------------------

fn open(cx: &mut TestAppContext, daemon: &Daemon) -> (WindowHandle<RootView>, VisualTestContext) {
    let options = AppOptions { activate: false, ..AppOptions::default() };
    let window = cx
        .update(|cx| open_main_window(cx, &options, Some(daemon.connector())))
        .expect("the test platform can always open a window");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    settle(&mut cx, daemon);
    (window, cx)
}

/// Lets the pane and the daemon talk until neither has anything left to say.
fn settle(cx: &mut VisualTestContext, daemon: &Daemon) {
    cx.run_until_parked();
    while daemon.serve_once() {
        cx.run_until_parked();
    }
}

fn shown(window: WindowHandle<RootView>, cx: &VisualTestContext) -> PaneText {
    window
        .read_with(cx, |root, cx| root.pane().expect("a pane").read(cx).shown().clone())
        .expect("open")
}

fn bounds_of(cx: &mut VisualTestContext, id: String) -> Option<Bounds<Pixels>> {
    // `debug_bounds` wants a `'static` selector; a test may leak a few short strings.
    cx.debug_bounds(Box::leak(id.into_boxed_str()))
}

#[track_caller]
fn painted(cx: &mut VisualTestContext, id: String) -> Bounds<Pixels> {
    let Some(bounds) = bounds_of(cx, id.clone()) else { panic!("`{id}` was not painted") };
    assert!(bounds.size.width > px(0.) && bounds.size.height > px(0.), "`{id}`: {bounds:?}");
    bounds
}

/// Two lengths that are equal up to the rounding of layout to whole pixels.
#[track_caller]
fn assert_close(actual: Pixels, expected: Pixels) {
    assert!((f32::from(actual) - f32::from(expected)).abs() <= 1., "{actual:?} vs {expected:?}");
}

/// The cell metrics of the terminal font in this window, as the pane measures them.
fn metrics(cx: &mut VisualTestContext) -> CellMetrics {
    cx.update(|window, cx| CellMetrics::measure(&default_terminal_font(cx), px(13.), window))
}

// --- the tests -------------------------------------------------------------------------------------

/// Spec §9.1, §18 Scenario J: a table `console show` attached to a run is fetched once it is in
/// view, read off the window's thread, and drawn below the run's cell as a grid (column names,
/// then rows); a click on a column's name sorts by it.
#[gpui::test]
fn a_table_item_is_drawn_in_its_run_and_sorts_on_a_click(cx: &mut TestAppContext) {
    const PAYLOAD: &str = r#"{"columns":[{"name":"name","type":"string"},{"name":"duration_ms","type":"number"}],"rows":[["parse",12.4],["render",8.1]]}"#;
    const TEXT: &str = "name\tduration_ms\nparse\t12.4\nrender\t8.1";
    let daemon = Daemon::new();
    let (cell, run) = daemon.command("console show results.csv", &[]);
    let item = {
        let mut state = daemon.lock();
        let item = OutputItem {
            id: ItemId::new(),
            target: OutputSource::Run(run),
            kind: "console.table".into(),
            schema_version: 1,
            fallback_preview: TEXT.into(),
            fallback_bytes: TEXT.len() as u64,
            state: ItemState::Ok,
            payload_bytes: PAYLOAD.len() as u64,
            assets: Vec::new(),
            provenance: Provenance {
                kernel_session: state.kernel.id,
                run: Some(run),
                producer_pid: None,
            },
            created_at: Timestamp(1_200),
        };
        state.document.add_item(item.clone()).expect("attach");
        state
            .document
            .finish_run(run, RunStatus::Succeeded, Timestamp(1_500), None, false)
            .unwrap();
        let content =
            ItemContent { item: item.id, payload: PAYLOAD.into(), fallback_text: TEXT.into() };
        state.items.insert(item.id, content);
        item.id
    };
    let (window, mut cx) = open(cx, &daemon);
    settle(&mut cx, &daemon);
    assert_eq!(
        daemon.received().iter().filter(|r| **r == DaemonRequest::FetchItem(item)).count(),
        1,
        "fetched once"
    );

    let header = painted(&mut cx, console_ui::cell::header_id(cell));
    let grid = painted(&mut cx, format!("{}.grid", item_id(item)));
    assert!(grid.top() >= header.bottom(), "below its run's cell header");
    let duration = painted(&mut cx, item_part_id(item, "col.1"));
    let first = painted(&mut cx, item_part_id(item, "row.0.col.0"));
    painted(&mut cx, item_part_id(item, "row.1.col.1"));
    assert!(first.top() >= duration.bottom(), "the rows below the column names");

    cx.simulate_click(duration.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    let pane = pane_of(window, &cx);
    let order = cx.update(|_, cx| pane.read(cx).model().rich().order_of(TableKey::Item(item)));
    assert_eq!(order.as_deref(), Some(&vec![1, 0]), "sorted by duration, ascending");
}

#[gpui::test]
fn the_pane_shows_the_surface_its_kernel_and_finished_output(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (cell, run) = daemon.command("git status", &["On branch main", "nothing to commit"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(1_500), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);

    let text = shown(window, &cx);
    assert_eq!(text.header, "Notebook · pwsh · C:\\src");
    assert_eq!(text.cells, ["run 1, succeeded, 0.5 seconds, command: \"git status\""]);
    assert_eq!(text.full_screen, None);
    assert_eq!(text.empty, None);

    // Spec §7.4: the document is subscribed, then the lines the pane shows are fetched; the
    // pane also tells the kernel its terminal size (spec §7.6).
    let document = daemon.lock().surface.document;
    let (resizes, others): (Vec<DaemonRequest>, Vec<DaemonRequest>) = daemon
        .received()
        .into_iter()
        .filter(|request| !matches!(request, DaemonRequest::GetPaneDraft { .. }))
        .partition(|request| matches!(request, DaemonRequest::Resize { claim: false, .. }));
    assert_eq!(resizes.len(), 1, "{resizes:?}");
    // The pane's draft is asked for once (spec §3.3).
    let drafts = daemon
        .received()
        .into_iter()
        .filter(|request| matches!(request, DaemonRequest::GetPaneDraft { .. }))
        .count();
    assert_eq!(drafts, 1);
    assert_eq!(
        others,
        [
            DaemonRequest::SubscribeDocument { document, resume_after: None },
            DaemonRequest::Fetch { source: OutputSource::Run(run), first_line: 0, max_lines: 2 },
        ]
    );

    // The output is painted below the cell's header, two rows of the terminal font.
    let header = painted(&mut cx, console_ui::cell::header_id(cell));
    let output = painted(&mut cx, output_id(cell, 0));
    assert!(output.top() >= header.bottom());
    assert_close(output.size.height, metrics(&mut cx).line_height * 2);
    painted(&mut cx, pane_id::HEADER.to_owned());
    painted(&mut cx, pane_id::CELLS.to_owned());
}

#[gpui::test]
fn a_running_command_shows_its_live_screen_at_the_terminal_size(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (cell, run) = daemon.command("python", &[]);
    daemon.lock().screens.insert(run, screen(run, 40, 10, false, &[(0, ">>> 1 + 1"), (1, "2")]));
    let (window, mut cx) = open(cx, &daemon);

    assert!(shown(window, &cx).cells[0].starts_with("run 1, running, "));
    assert!(daemon.received().contains(&DaemonRequest::SubscribeScreen(run)));

    // The screen is drawn at its own size: 40 columns, and the two rows in use (spec §3.5).
    let metrics = metrics(&mut cx);
    let live = painted(&mut cx, live_screen_id(run));
    assert_close(live.size.width, metrics.cell_width * 40);
    assert_close(live.size.height, metrics.line_height * 2);
    // A wider pane letterboxes it (spec §7.6).
    let cells = painted(&mut cx, pane_id::CELLS.to_owned());
    assert!(live.size.width < cells.size.width);
    assert!(live.top() >= painted(&mut cx, console_ui::cell::header_id(cell)).bottom());

    // A narrower pane clips it: the screen keeps its size.
    cx.simulate_resize(size(px(480.), px(400.)));
    settle(&mut cx, &daemon);
    let live = painted(&mut cx, live_screen_id(run));
    let cells = painted(&mut cx, pane_id::CELLS.to_owned());
    assert_close(live.size.width, metrics.cell_width * 40);
    assert!(live.size.width > cells.size.width, "{live:?} in {cells:?}");

    // The running cell offers to interrupt it; the click becomes a request (spec §3.10).
    cx.simulate_resize(size(px(1100.), px(700.)));
    settle(&mut cx, &daemon);
    let interrupt = painted(&mut cx, action_id(cell, CellAction::Interrupt));
    cx.simulate_click(interrupt.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    let document = daemon.lock().surface.document;
    assert!(daemon.received().contains(&DaemonRequest::Interrupt { document, run }));
}

#[gpui::test]
fn a_full_screen_program_fills_the_pane_and_the_document_returns_after(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (cell, run) = daemon.command("nvim notes.txt", &[]);
    daemon.lock().screens.insert(run, screen(run, 40, 10, true, &[(0, "~"), (9, "notes.txt")]));
    let (window, mut cx) = open(cx, &daemon);

    // Spec §5.4: the alternate screen fills the pane, and the cells are not drawn.
    assert_eq!(shown(window, &cx).full_screen, Some(run));
    let full = painted(&mut cx, pane_id::FULL_SCREEN.to_owned());
    assert_eq!(bounds_of(&mut cx, pane_id::CELLS.to_owned()), None);
    let live = painted(&mut cx, live_screen_id(run));
    assert!(live.top() >= full.top() && live.left() >= full.left());
    assert_close(live.size.height, metrics(&mut cx).line_height * 10);

    // The program leaves the alternate screen: the cell returns to the document.
    daemon.say(DaemonEvent::Screen(screen(run, 40, 10, false, &[(0, "$")])));
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).full_screen, None);
    assert_eq!(bounds_of(&mut cx, pane_id::FULL_SCREEN.to_owned()), None);
    painted(&mut cx, pane_id::CELLS.to_owned());
    painted(&mut cx, live_screen_id(run));

    // The run ends: one cell, finished, and no live screen (spec §3.5 "On finish").
    daemon.change(|document| {
        document.finish_run(run, RunStatus::Succeeded, Timestamp(2_000), None, true).unwrap()
    });
    settle(&mut cx, &daemon);
    let text = shown(window, &cx);
    assert_eq!(text.cells, ["run 1, succeeded, 1 second, command: \"nvim notes.txt\""]);
    assert_eq!(bounds_of(&mut cx, live_screen_id(run)), None);
    painted(&mut cx, console_ui::cell::header_id(cell));
}

#[gpui::test]
fn output_and_system_cells_are_shown_with_their_headings(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (startup, restarted, background) = (CellId::new(), CellId::new(), CellId::new());
    {
        let mut state = daemon.lock();
        let kernel = state.kernel.id;
        let output = |lines: u64| OutputCell {
            kernel_session: kernel,
            started_at: Timestamp(1_700_000_000_000),
            output: OutputSize {
                lines,
                bytes: 10,
                longest_line_cells: 10,
                ..OutputSize::default()
            },
            sealed: true,
        };
        state.document.append_notice(startup, SystemNotice::StartupOutput(output(3))).unwrap();
        let notice = SystemNotice::KernelRestarted { kernel_session: kernel };
        state.document.append_notice(restarted, notice).unwrap();
        state
            .document
            .append_output_cell(background, kernel, Timestamp(1_700_000_000_000))
            .unwrap();
        let grown =
            OutputSize { lines: 1, bytes: 4, longest_line_cells: 4, ..OutputSize::default() };
        state.document.grow_output(OutputSource::Cell(background), grown).unwrap();
        state.lines.insert(OutputSource::Cell(startup), vec![line("a"), line("b"), line("c")]);
        state.lines.insert(OutputSource::Cell(background), vec![line("done")]);
    }
    let (window, mut cx) = open(cx, &daemon);

    let at = local_time(Timestamp(1_700_000_000_000));
    assert_eq!(
        shown(window, &cx).cells,
        [
            "Kernel startup output, 3 lines, collapsed".to_owned(),
            "Kernel restarted".to_owned(),
            format!("background output · {at}, 1 line"),
        ]
    );
    // Startup output is collapsed (spec §4.4 item 7): not fetched, not drawn.
    assert_eq!(bounds_of(&mut cx, output_id(startup, 0)), None);
    painted(&mut cx, output_id(background, 0));
    assert!(!daemon.received().contains(&DaemonRequest::Fetch {
        source: OutputSource::Cell(startup),
        first_line: 0,
        max_lines: 3
    }));

    // Expanding it fetches and draws its lines.
    let toggle = painted(&mut cx, action_id(startup, CellAction::ToggleCollapse));
    cx.simulate_click(toggle.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(shown(window, &cx).cells[0], "Kernel startup output, 3 lines");
    let lines = painted(&mut cx, output_id(startup, 0));
    assert_close(lines.size.height, metrics(&mut cx).line_height * 3);
}

#[gpui::test]
fn run_again_asks_the_daemon_and_changes_nothing_by_itself(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (cell, run) = daemon.command("cargo test", &["ok"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Failed(101), Timestamp(4_000), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    assert!(shown(window, &cx).cells[0].starts_with("run 1, failed, exit code 101"));

    let again = painted(&mut cx, action_id(cell, CellAction::RunAgain));
    cx.simulate_click(again.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    let document = daemon.lock().surface.document;
    let revision = daemon.lock().document.cell(cell).map(|c| c.revision).unwrap();
    assert!(daemon.received().contains(&DaemonRequest::RunAgain { document, cell, revision }));
    // The document changes only when the daemon says so.
    assert!(shown(window, &cx).cells[0].starts_with("run 1, failed"));
}

#[gpui::test]
fn the_terminal_size_follows_the_pane(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let size_now = |cx: &VisualTestContext| {
        window
            .read_with(cx, |root, cx| root.pane().expect("a pane").read(cx).terminal_size())
            .unwrap()
    };
    let wide = size_now(&cx).expect("measured once the pane was painted");

    cx.simulate_resize(size(px(640.), px(400.)));
    settle(&mut cx, &daemon);
    let narrow = size_now(&cx).expect("measured again");
    assert!(narrow.cols() < wide.cols(), "{narrow:?} vs {wide:?}");
    assert!(narrow.rows() < wide.rows(), "{narrow:?} vs {wide:?}");
    // What fits the pane's body, in the terminal font.
    let metrics = metrics(&mut cx);
    let body = painted(&mut cx, pane_id::CELLS.to_owned());
    let fits = f32::from(body.size.width - px(16.)) / f32::from(metrics.cell_width);
    assert!((f32::from(narrow.cols()) - fits.floor()).abs() <= 1., "{narrow:?}, {fits}");
}

#[gpui::test]
fn a_new_connection_resumes_the_document(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_cell, run) = daemon.command("ls", &["a"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(2_000), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    let seq = daemon.lock().document.seq();
    cx.executor().advance_clock(STABLE_CONNECTION);
    settle(&mut cx, &daemon);

    daemon.drop_connection("the daemon closed the connection");
    settle(&mut cx, &daemon);
    assert_eq!(daemon.lock().connects, 2, "a connection that worked is retried at once");
    let document = daemon.lock().surface.document;
    let subscriptions: Vec<DaemonRequest> = daemon
        .received()
        .into_iter()
        .filter(|request| matches!(request, DaemonRequest::SubscribeDocument { .. }))
        .collect();
    assert_eq!(
        subscriptions,
        [
            DaemonRequest::SubscribeDocument { document, resume_after: None },
            DaemonRequest::SubscribeDocument { document, resume_after: Some(seq) },
        ]
    );
    // The lines that were fetched are not fetched again: a line never changes (spec §7.4).
    let fetches =
        daemon.received().iter().filter(|r| matches!(r, DaemonRequest::Fetch { .. })).count();
    assert_eq!(fetches, 1);
    assert_eq!(shown(window, &cx).cells.len(), 1);
}

/// Spec §1.5 M-09: a pane whose cells are finished renders nothing while nothing changes.
#[gpui::test]
fn an_idle_pane_renders_no_frame(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_cell, run) = daemon.command("git status", &["clean"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(2_000), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    let renders = |cx: &VisualTestContext| {
        window
            .read_with(cx, |root, cx| root.pane().expect("a pane").read(cx).render_count())
            .unwrap()
    };
    let before = renders(&cx);
    for _ in 0..100 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 0);
    }
    assert_eq!(renders(&cx), before);
}

/// Spec §3.10: closing the window ends nothing in the daemon; the connection is dropped.
#[gpui::test]
fn closing_the_window_drops_the_connection_and_nothing_else(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    daemon.command("cargo run", &[]);
    let (_window, mut cx) = open(cx, &daemon);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    // The pane sent nothing but subscriptions and fetches: no request ends anything.
    for request in daemon.received() {
        assert!(
            matches!(
                request,
                DaemonRequest::SubscribeDocument { .. }
                    | DaemonRequest::SubscribeScreen(_)
                    | DaemonRequest::Fetch { .. }
                    | DaemonRequest::Resize { .. }
                    | DaemonRequest::GetPaneDraft { .. }
            ),
            "{request:?}"
        );
    }
    let events = daemon.lock().events.clone().expect("the daemon's side is still there");
    assert!(events.is_closed(), "the link was dropped");
}

// --- the input editor and the keyboard focus (spec §3.3, §3.5, §8.3) ------------------------------

fn pane_of(window: WindowHandle<RootView>, cx: &VisualTestContext) -> Entity<NotebookPane> {
    window.read_with(cx, |root, _| root.pane().cloned().expect("a pane")).expect("open")
}

/// Which of the editor and the live cell has the keyboard focus.
fn focus(pane: &Entity<NotebookPane>, cx: &mut VisualTestContext) -> (bool, bool) {
    cx.update(|window, cx| {
        let pane = pane.read(cx);
        (
            pane.editor().focus_handle(cx).is_focused(window),
            pane.live_input().focus_handle(cx).is_focused(window),
        )
    })
}

fn editor_text(pane: &Entity<NotebookPane>, cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| pane.read(cx).editor().read(cx).text().to_owned())
}

#[gpui::test]
fn a_submitted_command_runs_and_a_starting_run_takes_the_keyboard(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    assert_eq!(focus(&pane, &mut cx), (true, false), "the editor has the focus at first");

    // Enter submits the text as a command cell (spec §3.3).
    cx.simulate_input("python");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    let document = daemon.lock().surface.document;
    assert!(
        daemon.received().contains(&DaemonRequest::Submit { document, text: "python".to_owned() })
    );
    assert_eq!(editor_text(&pane, &mut cx), "");

    // The daemon runs it: its live cell takes the keyboard (spec §3.5).
    let (cell, run) = (CellId::new(), RunId::new());
    let kernel = daemon.lock().kernel.id;
    daemon.lock().screens.insert(run, screen(run, 40, 10, false, &[(0, ">>> ")]));
    daemon
        .change(|d| d.append_command(cell, run, kernel, "python".into(), RunOrigin::User).unwrap());
    daemon.change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0).unwrap());
    settle(&mut cx, &daemon);
    assert_eq!(cx.update(|_, cx| pane.read(cx).attached_run()), Some(run));
    assert_eq!(focus(&pane, &mut cx), (false, true));
    painted(&mut cx, live_screen_id(run));

    // What is typed there goes to the program, Ctrl+C included.
    cx.simulate_input("1");
    cx.simulate_keystrokes("ctrl-c");
    settle(&mut cx, &daemon);
    let sent: Vec<InputEvent> = daemon
        .received()
        .into_iter()
        .filter_map(|request| match request {
            DaemonRequest::Input { run: to, event } if to == run => Some(event),
            _ => None,
        })
        .collect();
    let typed = |e: &InputEvent| match e {
        InputEvent::Text(text) => text == "1",
        InputEvent::Key(key) => key.text == "1",
        _ => false,
    };
    assert!(sent.iter().any(typed), "{sent:?}");
    assert!(
        sent.iter().any(|e| matches!(
            e,
            InputEvent::Key(key) if key.key == Key::Char('c') && key.action == KeyAction::Press
        )),
        "{sent:?}"
    );
    assert!(!daemon.received().iter().any(|r| matches!(r, DaemonRequest::Interrupt { .. })));

    // Escape gives the keyboard back to the editor once no second Escape follows.
    cx.simulate_keystrokes("escape");
    cx.executor().advance_clock(ESCAPE_DOUBLE_PRESS + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (true, false));

    // Ctrl+C in the empty editor interrupts the running cell (spec §3.5).
    cx.simulate_keystrokes("ctrl-c");
    settle(&mut cx, &daemon);
    assert!(daemon.received().contains(&DaemonRequest::Interrupt { document, run }));

    // A click on the live cell moves the focus there; when the run ends, the editor has it.
    let live = painted(&mut cx, live_screen_id(run));
    cx.simulate_click(live.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (false, true));
    daemon
        .change(|d| d.finish_run(run, RunStatus::Succeeded, Timestamp(2_000), None, true).unwrap());
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (true, false));
    assert_eq!(cx.update(|_, cx| pane.read(cx).attached_run()), None);
}

#[gpui::test]
fn the_draft_is_restored_and_saved_after_a_pause(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    daemon.lock().draft = "echo half".to_owned();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    assert_eq!(editor_text(&pane, &mut cx), "echo half", "the pane's draft (spec §3.3)");

    cx.simulate_input(" done");
    settle(&mut cx, &daemon);
    let saved = |daemon: &Daemon| {
        daemon
            .received()
            .into_iter()
            .filter(|r| matches!(r, DaemonRequest::SetPaneState { .. }))
            .count()
    };
    assert_eq!(saved(&daemon), 0, "not before the pause");
    cx.executor().advance_clock(DRAFT_SAVE_DELAY + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    // One lock: a second one in the same statement would wait for the first.
    let (view, pane_id) = {
        let state = daemon.lock();
        (state.view, state.pane)
    };
    assert!(daemon.received().contains(&DaemonRequest::SetPaneState {
        view,
        pane: pane_id,
        scroll: None,
        follow: true,
        draft: Some("echo half done".to_owned())
    }));
    assert_eq!(saved(&daemon), 1, "one save for the burst of typing");
}

#[gpui::test]
fn completion_and_history_come_from_the_daemon(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    daemon.lock().history = vec!["cargo build".to_owned()];
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);

    cx.simulate_input("Get-Ch");
    cx.simulate_keystrokes("tab");
    settle(&mut cx, &daemon);
    let surface = daemon.lock().surface.id;
    assert!(daemon.received().iter().any(|r| matches!(
        r,
        DaemonRequest::Complete { surface: s, request, .. }
            if *s == surface
                && *request == CompletionRequest { before: "Get-Ch".into(), after: String::new() }
    )));
    assert_eq!(editor_text(&pane, &mut cx), "Get-ChildItem", "one answer is applied");

    // Up in an empty editor walks Console's history (spec §3.3).
    cx.simulate_keystrokes("ctrl-a backspace up");
    settle(&mut cx, &daemon);
    assert!(daemon.received().iter().any(|r| matches!(r, DaemonRequest::QueryHistory { .. })));
    assert_eq!(editor_text(&pane, &mut cx), "cargo build");
}

/// Spec §3.8, F-019: Ctrl+F finds in the surface, through output no client has loaded. The
/// pane goes to the first match, in the hidden middle of a collapsed output, and fetches the
/// lines there; the bar says where it stands; Escape closes it and gives the keyboard back to
/// the input editor.
#[gpui::test]
fn find_goes_to_a_match_in_output_not_loaded(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let lines: Vec<String> = (0..3_000)
        .map(|n| if n == 2_500 { format!("{n} the NEEDLE") } else { format!("{n} hay") })
        .collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (_cell, run) = daemon.command("cat big.log", &lines);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(1_500), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    let source = OutputSource::Run(run);
    let fetched = |daemon: &Daemon, line: u64| {
        daemon.received().iter().any(|request| {
            matches!(request, DaemonRequest::Fetch { source: s, first_line, max_lines }
                if *s == source && (*first_line..first_line + u64::from(*max_lines)).contains(&line))
        })
    };
    assert!(!fetched(&daemon, 2_500), "collapsed (spec §3.4): the middle is not loaded");

    cx.simulate_keystrokes("ctrl-f");
    cx.simulate_input("needle");
    settle(&mut cx, &daemon);
    assert!(
        !daemon.received().iter().any(|request| matches!(request, DaemonRequest::Search { .. })),
        "nothing is asked before the text has rested"
    );
    cx.executor().advance_clock(FIND_DEBOUNCE + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    let searches: Vec<(u64, Option<SearchPosition>)> = daemon
        .received()
        .iter()
        .filter_map(|request| match request {
            DaemonRequest::Search { id, request } => Some((*id, request.after)),
            _ => None,
        })
        .collect();
    // One find (one request id): the pane follows the end, so it searches back from the end
    // first (here the whole output, from its start), then ahead of the end (spec §3.8).
    assert!(searches.iter().all(|(id, _)| *id == searches[0].0), "typing a word asks once");
    assert_eq!(searches.first().map(|(_, after)| *after), Some(None), "{searches:?}");
    assert!(daemon.received().iter().any(|request| matches!(
        request,
        DaemonRequest::Search { request, .. }
            if request.query.text == "needle" && request.query.ignore_case
    )));
    assert!(fetched(&daemon, 2_500), "the pane went to the match and fetched its line");
    let status = cx.update(|_, cx| pane.read(cx).find_status(cx)).expect("the bar is open");
    assert_eq!(status, "1 of 1: 2500 the NEEDLE", "where it is, and its line");
    painted(&mut cx, find_id::BAR.to_owned());

    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);
    assert_eq!(cx.update(|_, cx| pane.read(cx).find_status(cx)), None);
    assert_eq!(focus(&pane, &mut cx), (true, false), "the editor has the keyboard again");
}

/// Whether two painted boxes share any area (touching edges do not).
fn overlap(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
    a.left() < b.right() && b.left() < a.right() && a.top() < b.bottom() && b.top() < a.bottom()
}

/// A find in a narrow pane (Scenario H on a desktop: a pane about 290 px wide). The text to
/// find stays one row however long it is, nothing covers it, and the bar stays short; the line
/// of the match the pane goes to is inside the pane, below the bar, although the lines above it
/// wrap into several rows each once they are fetched (spec §3.8). With the caret at the start
/// of a text longer than the field, the text is painted inside the field only; a new text to
/// find lets the earlier match go.
#[gpui::test]
fn a_find_in_a_narrow_pane_keeps_one_row_and_shows_its_match(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let needle = "needle-near-the-end-of-a-flood-of-output";
    let filler = "x".repeat(150);
    let lines: Vec<String> = (0..3_000)
        .map(|n| match n {
            2_900 => format!("{n:05} {needle} {filler}"),
            _ => format!("{n:05} {filler}"),
        })
        .collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (_cell, run) = daemon.command("python flood.py", &lines);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(1_500), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    cx.simulate_resize(size(px(520.), px(600.)));
    settle(&mut cx, &daemon);
    let pane = pane_of(window, &cx);
    let width = painted(&mut cx, pane_id::CELLS.to_owned()).size.width;
    assert!(width < px(330.), "a narrow pane: {width:?}");

    cx.simulate_keystrokes("ctrl-f");
    settle(&mut cx, &daemon);
    let empty = painted(&mut cx, find_id::FIELD.to_owned());
    cx.simulate_input(needle);
    cx.executor().advance_clock(FIND_DEBOUNCE + Duration::from_millis(50));
    settle(&mut cx, &daemon);

    let status = cx.update(|_, cx| pane.read(cx).find_status(cx)).expect("the bar is open");
    assert!(status.starts_with("1 of 1"), "{status}");
    let field = painted(&mut cx, find_id::FIELD.to_owned());
    assert_close(field.size.height, empty.size.height);
    assert!(field.size.width >= px(FIELD_MIN_WIDTH - 1.), "{field:?}");
    let case = painted(&mut cx, find_id::CASE.to_owned());
    let said = painted(&mut cx, find_id::STATUS.to_owned());
    assert!(!overlap(field, case), "the case toggle {case:?} covers the field {field:?}");
    assert!(!overlap(field, said), "the status {said:?} covers the field {field:?}");
    assert!(!overlap(case, said), "{case:?} and {said:?}");
    let bar = painted(&mut cx, find_id::BAR.to_owned());
    assert!(bar.size.height < field.size.height * 2.5, "{bar:?}, the field {field:?}");
    let body = painted(&mut cx, pane_id::CELLS.to_owned());
    assert!(body.top() >= bar.bottom() - px(0.5), "the output {body:?} is below the bar {bar:?}");
    let shown = cx.update(|_, cx| pane.read(cx).current_match_in_view());
    assert_eq!(shown, Some(true), "the line of the match is in the pane");

    cx.simulate_keystrokes("home");
    settle(&mut cx, &daemon);
    let text = cx
        .update(|_, cx| {
            let field = pane.read(cx).find_field()?;
            field.read(cx).painted_text_bounds()
        })
        .expect("the field was painted");
    let field = painted(&mut cx, find_id::FIELD.to_owned());
    let inside = text.left() >= field.left() - px(0.5) && text.right() <= field.right() + px(0.5);
    assert!(inside, "the text {text:?} reaches out of the field {field:?}");
    assert!(!overlap(text, case), "the text {text:?} is painted over the case toggle {case:?}");

    assert!(cx.update(|_, cx| pane.read(cx).model().keeps_revealed()), "the match is kept");
    cx.simulate_input("zzz");
    cx.executor().advance_clock(FIND_DEBOUNCE + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    let status = cx.update(|_, cx| pane.read(cx).find_status(cx)).expect("the bar is open");
    assert_eq!(status, "No matches");
    assert!(!cx.update(|_, cx| pane.read(cx).model().keeps_revealed()), "the match is let go");
}

/// M2-05 round 2, decision 3: a find whose page the daemon answers with `BUSY` (a newer search
/// of the same scope on the connection, from another pane) is not a failure: the bar keeps
/// searching and asks for the page again after a moment.
#[gpui::test]
fn a_find_answered_busy_asks_again_and_never_fails(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_cell, run) = daemon.command("cat small.log", &["one", "the NEEDLE", "three"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(1_500), None, false)
        .unwrap();
    daemon.lock().busy_searches = 2;
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    let searches = |daemon: &Daemon| {
        daemon.received().iter().filter(|r| matches!(r, DaemonRequest::Search { .. })).count()
    };
    let pages = |daemon: &Daemon| -> Vec<SearchRequest> {
        daemon
            .received()
            .iter()
            .filter_map(|r| match r {
                DaemonRequest::Search { request, .. } => Some(request.clone()),
                _ => None,
            })
            .collect()
    };
    cx.simulate_keystrokes("ctrl-f");
    cx.simulate_input("needle");
    cx.executor().advance_clock(FIND_DEBOUNCE + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    assert_eq!(searches(&daemon), 1);
    let status = cx.update(|_, cx| pane.read(cx).find_status(cx)).expect("the bar is open");
    assert_eq!(status, "Searching…", "BUSY is not a failure");
    for asked in 2..=3 {
        cx.executor().advance_clock(FIND_RETRY + Duration::from_millis(20));
        settle(&mut cx, &daemon);
        assert!(searches(&daemon) >= asked, "asked again after a moment");
        assert_eq!(pages(&daemon)[asked - 1], pages(&daemon)[0], "the same page again");
    }
    let status = cx.update(|_, cx| pane.read(cx).find_status(cx)).expect("the bar is open");
    assert_eq!(status, "1 of 1: the NEEDLE");
}

/// Spec §8.5, Scenario A: the daemon announced the lines of a finished run a moment before it
/// could serve them. The pane asks again after its retry delay, so the cell's output is not left
/// with blank rows (on screen and for UI Automation).
#[gpui::test]
fn lines_that_were_not_there_yet_are_asked_for_again(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (cell, run) = daemon.command("git status", &["On branch master", "", "No commits yet"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(1_500), None, false)
        .unwrap();
    daemon.lock().empty_fetches = 1;
    let (_window, mut cx) = open(cx, &daemon);
    let fetches = |daemon: &Daemon| {
        daemon.received().iter().filter(|r| matches!(r, DaemonRequest::Fetch { .. })).count()
    };
    assert_eq!(fetches(&daemon), 1, "the first answer came back empty");

    cx.executor()
        .advance_clock(console_ui::notebook::FETCH_RETRY_DELAY + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    assert_eq!(fetches(&daemon), 2, "asked again once the retry is due");
    assert!(daemon.received().contains(&DaemonRequest::Fetch {
        source: OutputSource::Run(run),
        first_line: 0,
        max_lines: 3
    }));
    painted(&mut cx, output_id(cell, 0));
    // Nothing more is asked: the lines are cached.
    cx.executor().advance_clock(console_ui::notebook::FETCH_RETRY_DELAY * 4);
    settle(&mut cx, &daemon);
    assert_eq!(fetches(&daemon), 2);
}

// --- a program's clipboard write (spec §12.2; client.md "Clipboard") --------------------------------

fn clip_request(daemon: &Daemon, run: Option<RunId>, text: &str, ask: bool) -> ClipboardRequest {
    let state = daemon.lock();
    ClipboardRequest {
        kernel_session: state.kernel.id,
        surface: state.surface.id,
        write: ClipboardWrite { run, clipboard: true, primary: false, text: text.into() },
        ask,
    }
}

fn clip_settled(daemon: &Daemon, verdict: ClipboardVerdict) -> ClipboardSettled {
    ClipboardSettled { kernel_session: daemon.lock().kernel.id, verdict }
}

/// The answers the window sent: `allow` of each `decide_clipboard`.
fn clip_answers(daemon: &Daemon) -> Vec<bool> {
    daemon
        .received()
        .into_iter()
        .filter_map(|request| match request {
            DaemonRequest::DecideClipboard { allow, .. } => Some(allow),
            _ => None,
        })
        .collect()
}

fn clipboard_text(cx: &VisualTestContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|item| item.text())
}

fn clipboard_bar(
    window: WindowHandle<RootView>,
    cx: &VisualTestContext,
) -> Option<Entity<ClipboardBar>> {
    window
        .read_with(cx, |root, _| root.clipboard_bars().next().map(|(_, bar)| bar.clone()))
        .expect("open")
}

/// Spec §12.2: the question is a bar in the notebook's pane that never takes the keyboard
/// focus. Keys typed into the live cell while it appears go to the program, and none of them,
/// Tab, Enter, or Alt+A, answers it. It names the notebook and the command that was running,
/// not as the one that asked, and shows the program's text framed and plain.
#[gpui::test]
fn a_clipboard_question_never_takes_the_focus_and_type_ahead_never_answers(
    cx: &mut TestAppContext,
) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    let (cell, run) = (CellId::new(), RunId::new());
    let kernel = daemon.lock().kernel.id;
    daemon.lock().screens.insert(run, screen(run, 40, 10, false, &[(0, ">>> ")]));
    daemon
        .change(|d| d.append_command(cell, run, kernel, "python".into(), RunOrigin::User).unwrap());
    daemon.change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0).unwrap());
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (false, true), "the live cell has the keyboard");
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));

    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, Some(run), "secret\u{1b}[2J", true)));
    settle(&mut cx, &daemon);
    painted(&mut cx, bar_id::BAR.to_owned());
    painted(&mut cx, bar_id::TEXT.to_owned());
    painted(&mut cx, bar_id::ALLOW.to_owned());
    assert_eq!(focus(&pane, &mut cx), (false, true), "the question takes no focus");
    let bar = clipboard_bar(window, &cx).expect("a bar");
    let (headline, preview) =
        cx.update(|_, cx| (bar.read(cx).headline().to_owned(), bar.read(cx).preview().to_owned()));
    assert!(headline.contains("(while \u{201c}python\u{201d} was running)"), "{headline}");
    assert!(headline.starts_with("A program in"), "{headline}");
    assert_eq!(preview, "secret⟨U+001B⟩[2J");

    // Typed ahead: everything goes to the program; nothing answers.
    cx.simulate_keystrokes("tab enter alt-a enter a");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.simulate_keystrokes("alt-a enter");
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "no answer from type-ahead");
    assert_eq!(clipboard_text(&cx).as_deref(), Some("before"));
    let enter_to_program = daemon.received().iter().any(|request| {
        matches!(
            request,
            DaemonRequest::Input { run: to, event: InputEvent::Key(key) }
                if *to == run && key.key == Key::Named(NamedKey::Enter)
        ) || matches!(
            request,
            DaemonRequest::Input { run: to, event: InputEvent::Text(text) }
                if *to == run && text.contains('\r')
        )
    });
    assert!(enter_to_program, "the keys went to the program");
    assert!(clipboard_bar(window, &cx).is_some(), "the question waits");
    assert_eq!(focus(&pane, &mut cx), (false, true));
}

/// Spec §12.2: a keyboard user reaches the question on purpose (Shift+F6). Then nothing
/// answers within the grace time; Tab answers nothing and keeps the focus; Enter denies; only
/// Alt+A (or a click) allows. The window writes the clipboard only when the daemon sends the
/// allowed write, never on its own answer; another window's answer closes the question.
#[gpui::test]
fn the_focused_question_answers_only_deliberate_keys(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    assert_eq!(focus(&pane, &mut cx), (true, false));
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, None, "one", true)));
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (true, false), "no focus taken");
    let bar_focused = |cx: &mut VisualTestContext| {
        let bar = clipboard_bar(window, cx).expect("a bar");
        cx.update(|window, cx| bar.read(cx).focus_handle(cx).is_focused(window))
    };

    cx.simulate_keystrokes("shift-f6");
    settle(&mut cx, &daemon);
    assert!(bar_focused(&mut cx), "Shift+F6 from the pane reaches the question");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "too soon after the focus");
    cx.executor().advance_clock(KEY_GRACE + Duration::from_millis(50));
    cx.simulate_keystrokes("tab");
    settle(&mut cx, &daemon);
    assert!(bar_focused(&mut cx), "Tab answers nothing and keeps the focus");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), [false], "Tab, Enter: Deny");
    assert!(clipboard_bar(window, &cx).is_none());
    assert_eq!(focus(&pane, &mut cx), (true, false), "the focus goes back to the pane");

    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, None, "two", true)));
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("shift-f6");
    settle(&mut cx, &daemon);
    cx.executor().advance_clock(KEY_GRACE + Duration::from_millis(50));
    cx.simulate_keystrokes("alt-a");
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), [false, true], "Alt+A allows");
    assert_eq!(clipboard_text(&cx).as_deref(), Some("before"), "nothing on its own answer");
    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, None, "two", false)));
    daemon.say(DaemonEvent::ClipboardSettled(clip_settled(&daemon, ClipboardVerdict::Allow)));
    settle(&mut cx, &daemon);
    assert_eq!(clipboard_text(&cx).as_deref(), Some("two"), "the allowed write, as it came");

    // The action *Answer clipboard question* reaches it too. Another window answered: the bar
    // closes, nothing is written, and the focus goes back to the pane.
    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, None, "three", true)));
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (true, false));
    cx.dispatch_action(AnswerClipboardQuestion);
    settle(&mut cx, &daemon);
    assert!(bar_focused(&mut cx), "the action reaches the question");
    daemon.say(DaemonEvent::ClipboardSettled(clip_settled(&daemon, ClipboardVerdict::Deny)));
    settle(&mut cx, &daemon);
    assert!(clipboard_bar(window, &cx).is_none());
    assert_eq!(focus(&pane, &mut cx), (true, false));
    // A click on Deny answers too.
    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, None, "four", true)));
    settle(&mut cx, &daemon);
    let deny = painted(&mut cx, bar_id::DENY.to_owned());
    cx.simulate_click(deny.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), [false, true, false]);
    assert_eq!(clipboard_text(&cx).as_deref(), Some("two"));
}

/// Spec §12.2: a click on *Allow* answers only when the bar stood still for the grace time:
/// not right after it appeared, not right after its text changed. A click on the bar never
/// moves the keyboard focus, and Alt+A without a deliberate focus goes to the program.
#[gpui::test]
fn a_click_allows_only_after_the_bar_stood_still(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    // A press on an inactive window never counts (see the next test).
    cx.update(|window, _| window.activate_window());
    settle(&mut cx, &daemon);
    let pane = pane_of(window, &cx);
    let (cell, run) = (CellId::new(), RunId::new());
    let kernel = daemon.lock().kernel.id;
    daemon.lock().screens.insert(run, screen(run, 40, 10, false, &[(0, ">>> ")]));
    daemon
        .change(|d| d.append_command(cell, run, kernel, "python".into(), RunOrigin::User).unwrap());
    daemon.change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0).unwrap());
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (false, true));
    cx.write_to_clipboard(ClipboardItem::new_string("before".into()));

    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, Some(run), "one", true)));
    settle(&mut cx, &daemon);
    let allow = painted(&mut cx, bar_id::ALLOW.to_owned());
    cx.simulate_click(allow.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "right after it appeared");
    assert_eq!(focus(&pane, &mut cx), (false, true), "a click moves no focus");
    let headline = painted(&mut cx, bar_id::HEADLINE.to_owned());
    cx.simulate_click(headline.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (false, true), "not even to the bar");

    // New text starts the grace time again.
    cx.executor().advance_clock(KEY_GRACE + Duration::from_millis(50));
    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, Some(run), "two", true)));
    settle(&mut cx, &daemon);
    let allow = painted(&mut cx, bar_id::ALLOW.to_owned());
    cx.simulate_click(allow.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "right after the text changed");

    // Alt+A without a deliberate focus is the program's.
    cx.executor().advance_clock(KEY_GRACE + Duration::from_millis(50));
    cx.simulate_keystrokes("alt-a");
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new());

    // The bar stood still: a click on Allow allows.
    cx.simulate_click(allow.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), [true]);
    assert_eq!(clipboard_text(&cx).as_deref(), Some("before"), "nothing on its own answer");
    assert!(clipboard_bar(window, &cx).is_none());
}

/// Spec §12.2, §3.1: Ctrl+Shift+F6 from a running program moves the focus to the question and
/// answers nothing; Alt+A after the grace time allows. With no question it is the program's.
#[gpui::test]
fn ctrl_shift_f6_reaches_the_question_from_a_running_program(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    let (cell, run) = (CellId::new(), RunId::new());
    let kernel = daemon.lock().kernel.id;
    daemon.lock().screens.insert(run, screen(run, 40, 10, false, &[(0, ">>> ")]));
    daemon
        .change(|d| d.append_command(cell, run, kernel, "python".into(), RunOrigin::User).unwrap());
    daemon.change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0).unwrap());
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (false, true));
    // Presses of F6 the program got.
    let inputs = |daemon: &Daemon| {
        daemon
            .received()
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    DaemonRequest::Input { run: to, event: InputEvent::Key(key) }
                        if *to == run
                            && key.key == Key::Function(6)
                            && key.action == KeyAction::Press
                )
            })
            .count()
    };
    let before = inputs(&daemon);
    cx.simulate_keystrokes("ctrl-shift-f6");
    settle(&mut cx, &daemon);
    assert!(inputs(&daemon) > before, "no question: the key is the program's");
    assert_eq!(focus(&pane, &mut cx), (false, true));

    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, Some(run), "live", true)));
    settle(&mut cx, &daemon);
    let before = inputs(&daemon);
    cx.simulate_keystrokes("ctrl-shift-f6");
    settle(&mut cx, &daemon);
    let bar = clipboard_bar(window, &cx).expect("a bar");
    assert!(cx.update(|window, cx| bar.read(cx).focus_handle(cx).is_focused(window)));
    assert_eq!(inputs(&daemon), before, "the program got nothing");
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "moving the focus answers nothing");
    cx.simulate_keystrokes("alt-a");
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "within the grace time");
    cx.executor().advance_clock(KEY_GRACE + Duration::from_millis(50));
    cx.simulate_keystrokes("alt-a");
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), [true]);
    assert_eq!(focus(&pane, &mut cx), (false, true), "the focus goes back to the program");
}

/// Spec §12.2: the window becoming active starts the grace time again. A press while another
/// window is active, or the press that activates this one, never allows.
#[gpui::test]
fn a_press_that_activates_the_window_never_allows(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_, mut cx) = open(cx, &daemon);
    cx.update(|window, _| window.activate_window());
    settle(&mut cx, &daemon);
    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, None, "one", true)));
    settle(&mut cx, &daemon);
    let allow = painted(&mut cx, bar_id::ALLOW.to_owned());

    // Another window is active: a press on Allow, long after the bar appeared, counts not.
    cx.deactivate_window();
    cx.executor().advance_clock(KEY_GRACE + Duration::from_millis(50));
    cx.simulate_click(allow.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "an inactive window");

    // The press that activates the window: the activation comes first and starts the grace
    // time again.
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    cx.simulate_click(allow.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), Vec::<bool>::new(), "the activating press");

    cx.executor().advance_clock(KEY_GRACE + Duration::from_millis(50));
    cx.simulate_click(allow.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(clip_answers(&daemon), [true]);
}

/// Spec §12.2, §5.4: while a bar is shown, the output keeps clear of it. The terminal is made
/// to fit above the bar, so a full-screen program's last row, with its cursor, stays in
/// sight; the bar itself does not move.
#[gpui::test]
fn the_live_cursor_row_stays_above_the_bar(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_, run) = daemon.command("nvim notes.txt", &[]);
    daemon.lock().screens.insert(run, screen(run, 40, 10, true, &[(0, "~")]));
    let (window, mut cx) = open(cx, &daemon);
    let size_now = |cx: &VisualTestContext| {
        window
            .read_with(cx, |root, cx| root.pane().expect("a pane").read(cx).terminal_size())
            .unwrap()
            .expect("measured once the pane was painted")
    };
    // The program fills the terminal it is given; its cursor is on the last row.
    let fill = |size: TerminalSize| {
        let last = size.rows() - 1;
        let mut update = screen(run, size.cols(), size.rows(), true, &[(last, "last row")]);
        update.cursor.row = last;
        update.cursor.visible = true;
        DaemonEvent::Screen(update)
    };
    let before = size_now(&cx);
    daemon.say(fill(before));
    settle(&mut cx, &daemon);

    daemon.say(DaemonEvent::Clipboard(clip_request(&daemon, Some(run), "x", true)));
    settle(&mut cx, &daemon);
    let bar = painted(&mut cx, bar_id::BAR.to_owned());
    let after = size_now(&cx);
    assert!(after.rows() < before.rows(), "{after:?} vs {before:?}");
    daemon.say(fill(after));
    settle(&mut cx, &daemon);
    let live = painted(&mut cx, live_screen_id(run));
    assert!(live.bottom() <= bar.top(), "the last row {live:?} is under the bar {bar:?}");
    assert_eq!(painted(&mut cx, bar_id::BAR.to_owned()), bar, "the bar does not move");
}

// --- the command palette (spec §3.1, §3.4, §3.5, §8.3, F-018) --------------------------------------

fn palette_titles(window: WindowHandle<RootView>, cx: &VisualTestContext) -> Option<Vec<String>> {
    window.read_with(cx, |root, _| root.palette().map(|palette| palette.titles())).expect("open")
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

/// The Escape keys the program of `run` got.
fn escapes(daemon: &Daemon, run: RunId) -> usize {
    daemon
        .received()
        .into_iter()
        .filter(|request| match request {
            DaemonRequest::Input { run: to, event: InputEvent::Key(key) } => {
                *to == run
                    && key.key == Key::Named(NamedKey::Escape)
                    && key.action == KeyAction::Press
            }
            _ => false,
        })
        .count()
}

/// Spec §3.1, §8.3: the palette opens over a running program (Ctrl+Shift+P is reserved there),
/// offers the program's commands, and runs them in its live cell: *Send Escape to the program*,
/// *Send the next key to the program* (Escape, reserved otherwise, then goes to it), and
/// *Interrupt*. Ctrl+Shift+Up goes back into the live cell from the editor.
#[gpui::test]
fn the_palette_opens_over_a_running_program_and_reaches_it(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);

    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    let titles = palette_titles(window, &cx).expect("the palette is open");
    assert!(!titles.iter().any(|t| t == "Send Escape to the program"), "nothing runs: {titles:?}");
    assert_eq!(focus(&pane, &mut cx), (false, false), "the palette's field has the keyboard");
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);
    assert_eq!(palette_titles(window, &cx), None);
    assert_eq!(focus(&pane, &mut cx), (true, false), "the focus is back in the editor");

    let (cell, run) = (CellId::new(), RunId::new());
    let kernel = daemon.lock().kernel.id;
    daemon.lock().screens.insert(run, screen(run, 40, 10, false, &[(0, ">>> ")]));
    daemon
        .change(|d| d.append_command(cell, run, kernel, "python".into(), RunOrigin::User).unwrap());
    daemon.change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0).unwrap());
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (false, true));

    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    let titles = palette_titles(window, &cx).expect("the palette opens over the live cell");
    for title in [
        "Send Escape to the program",
        "Send the next key to the program",
        "Interrupt the running command",
        "Paste into the program",
        "Go to the input editor",
    ] {
        assert!(titles.iter().any(|t| t == title), "{title} in {titles:?}");
    }
    let typed_p = daemon.received().into_iter().any(|request| {
        matches!(request, DaemonRequest::Input { event: InputEvent::Key(key), .. } if key.key == Key::Char('p'))
    });
    assert!(!typed_p, "Ctrl+Shift+P did not reach the program");

    // Send Escape: the live cell has the keyboard again and the program got one Escape.
    cx.simulate_input("send escape");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    assert_eq!(palette_titles(window, &cx), None);
    assert_eq!(focus(&pane, &mut cx), (false, true));
    assert_eq!(escapes(&daemon, run), 1);

    // Send the next key: Escape goes to the program, and the live cell keeps the keyboard.
    run_command(&mut cx, &daemon, "send the next key");
    assert_eq!(focus(&pane, &mut cx), (false, true));
    cx.simulate_keystrokes("escape");
    cx.executor().advance_clock(ESCAPE_DOUBLE_PRESS + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    assert_eq!(escapes(&daemon, run), 2);
    assert_eq!(focus(&pane, &mut cx), (false, true));

    // Escape alone goes to the editor; Ctrl+Shift+Up back into the live cell.
    cx.simulate_keystrokes("escape");
    cx.executor().advance_clock(ESCAPE_DOUBLE_PRESS + Duration::from_millis(50));
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (true, false));
    assert_eq!(escapes(&daemon, run), 2);
    cx.simulate_keystrokes("ctrl-shift-up");
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (false, true));

    // Interrupt from the palette.
    run_command(&mut cx, &daemon, "interrupt");
    let document = daemon.lock().surface.document;
    assert!(daemon.received().contains(&DaemonRequest::Interrupt { document, run }));
}

/// Spec §3.4: the last command's actions are offered once it finished. *Copy the last output*
/// copies every line, lines no client loaded included, a page at a time.
#[gpui::test]
fn the_last_commands_actions_copy_its_whole_output(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let lines: Vec<String> = (0..5_000).map(|i| format!("line {i}")).collect();
    let texts: Vec<&str> = lines.iter().map(String::as_str).collect();
    let (cell, run) = daemon.command("Get-Content big.txt", &texts);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(1_500), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);

    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    let titles = palette_titles(window, &cx).unwrap();
    for title in [
        "Run the last command again",
        "Copy the last command",
        "Copy the last output",
        "Collapse or expand the last output",
    ] {
        assert!(titles.iter().any(|t| t == title), "{title} in {titles:?}");
    }
    assert!(!titles.iter().any(|t| t == "Interrupt the running command"), "{titles:?}");
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);

    run_command(&mut cx, &daemon, "copy the last output");
    assert_eq!(clipboard_text(&cx).as_deref(), Some(lines.join("\n").as_str()));
    let source = OutputSource::Run(run);
    for first_line in [0, u64::from(console_ui::notebook::COPY_PAGE_LINES)] {
        let asked = daemon.received().into_iter().any(|request| {
            matches!(request, DaemonRequest::Fetch { source: s, first_line: f, .. } if s == source && f == first_line)
        });
        assert!(asked, "a fetch from line {first_line}");
    }
    let toast = window.read_with(&cx, |root, _| root.shown().toast.clone()).unwrap();
    assert_eq!(toast.as_deref(), Some("Output copied (5000 lines)."));

    run_command(&mut cx, &daemon, "copy the last command");
    assert_eq!(clipboard_text(&cx).as_deref(), Some("Get-Content big.txt"));

    run_command(&mut cx, &daemon, "run the last command again");
    let document = daemon.lock().surface.document;
    let revision = daemon.lock().document.cell(cell).map(|c| c.revision).unwrap();
    assert!(daemon.received().contains(&DaemonRequest::RunAgain { document, cell, revision }));
}

// --- the current cell: run again, edit and run, run history, compare, Markdown -------------------
// (spec §3.6, §3.7, §12.2, F-024, F-025, F-027; Scenario B)

fn current_cell(pane: &Entity<NotebookPane>, cx: &mut VisualTestContext) -> Option<CellId> {
    cx.update(|_, cx| pane.read(cx).current_cell())
}

fn editing_cell(pane: &Entity<NotebookPane>, cx: &mut VisualTestContext) -> Option<CellId> {
    cx.update(|_, cx| pane.read(cx).editing_cell())
}

/// The runs of command cell `cell` on the daemon's side, oldest first.
fn runs_of(daemon: &Daemon, cell: CellId) -> Vec<RunId> {
    match &daemon.lock().document.cell(cell).expect("the cell").kind {
        CellKind::Command(command) => command.runs.clone(),
        _ => panic!("a command cell"),
    }
}

/// Spec §3.6, §8.5: Ctrl+Up and Ctrl+Down move the keyboard from cell to cell, and the cell
/// commands act on the cell that has it, never on the last one.
#[gpui::test]
fn cell_commands_act_on_the_focused_cell_not_the_last(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (first, run) = daemon.command("cargo test", &["running 3 tests"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Failed(101), Timestamp(3_000), None, false)
        .unwrap();
    let (second, run) = daemon.command("git status", &["clean"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(3_500), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    assert_eq!(current_cell(&pane, &mut cx), None);

    // From the input editor: the last cell, then the one before it.
    cx.simulate_keystrokes("ctrl-up");
    settle(&mut cx, &daemon);
    assert_eq!(current_cell(&pane, &mut cx), Some(second));
    cx.simulate_keystrokes("ctrl-up");
    settle(&mut cx, &daemon);
    assert_eq!(current_cell(&pane, &mut cx), Some(first));
    assert_eq!(focus(&pane, &mut cx), (false, false), "the cell's header has the keyboard");

    // The palette offers the commands of that cell.
    cx.simulate_keystrokes("ctrl-shift-p");
    settle(&mut cx, &daemon);
    let titles = palette_titles(window, &cx).expect("the palette is open");
    for title in
        ["Run the cell again", "Edit the cell", "Move the cell down", "Insert a note below"]
    {
        assert!(titles.iter().any(|t| t == title), "{title} in {titles:?}");
    }
    assert!(!titles.iter().any(|t| t == "Move the cell up"), "the first cell cannot move up");
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);

    // Ctrl+Enter runs the focused cell again, not the last one.
    cx.simulate_keystrokes("ctrl-enter");
    settle(&mut cx, &daemon);
    let document = daemon.lock().surface.document;
    let revision = daemon.lock().document.cell(first).map(|c| c.revision).unwrap();
    assert!(daemon.received().contains(&DaemonRequest::RunAgain {
        document,
        cell: first,
        revision
    }));
    assert!(
        !daemon.received().iter().any(
            |request| matches!(request, DaemonRequest::RunAgain { cell, .. } if *cell == second)
        )
    );

    // Down: the last cell, then the input editor; the current cell ends there.
    cx.simulate_keystrokes("ctrl-down");
    settle(&mut cx, &daemon);
    assert_eq!(current_cell(&pane, &mut cx), Some(second));
    cx.simulate_keystrokes("ctrl-down");
    settle(&mut cx, &daemon);
    assert_eq!(focus(&pane, &mut cx), (true, false));
    assert_eq!(current_cell(&pane, &mut cx), None);
}

/// Scenario B in the window: `cargo test` failed; edited to `cargo test parser` and run in
/// place, the cell shows the new run with a higher execution number; the earlier run with its
/// own output is one click away in the run history; the two runs compare side by side and as
/// a diff.
#[gpui::test]
fn edit_and_run_in_place_then_browse_and_compare_the_runs(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let old = ["running 3 tests", "test tests::adds ... FAILED", "test tests::parser ... ok"];
    let (cell, first) = daemon.command("cargo test", &old);
    daemon
        .lock()
        .document
        .finish_run(first, RunStatus::Failed(101), Timestamp(3_000), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    let revision = daemon.lock().document.cell(cell).map(|c| c.revision).unwrap();

    // F2 edits the command in place; Enter runs the edited text in the same cell.
    cx.simulate_keystrokes("ctrl-up");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("f2");
    settle(&mut cx, &daemon);
    assert_eq!(editing_cell(&pane, &mut cx), Some(cell));
    painted(&mut cx, cell_editor_id(cell));
    cx.simulate_input(" parser");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    assert_eq!(editing_cell(&pane, &mut cx), None);
    let document = daemon.lock().surface.document;
    let text = "cargo test parser".to_owned();
    assert!(daemon.received().contains(&DaemonRequest::EditAndRun {
        document,
        cell,
        revision,
        text
    }));
    let runs = runs_of(&daemon, cell);
    assert_eq!(runs.len(), 2, "a new run of the same cell");
    let second = runs[1];
    let new = ["running 1 test", "test tests::parser ... ok"];
    daemon.lock().lines.insert(OutputSource::Run(second), new.iter().map(|l| line(l)).collect());
    daemon.change(|d| d.start_run(second, 2, Timestamp(5_000), None, true, 0).unwrap());
    let size =
        OutputSize { lines: 2, bytes: 40, longest_line_cells: 26, first_line: 0, removed: None };
    daemon.change(|d| d.grow_output(OutputSource::Run(second), size).unwrap());
    daemon.change(|d| {
        d.finish_run(second, RunStatus::Succeeded, Timestamp(6_000), None, false).unwrap()
    });
    settle(&mut cx, &daemon);
    let label = shown(window, &cx).cells[0].clone();
    assert!(label.starts_with("run 2, succeeded"), "{label}");
    assert!(
        label.contains("1 earlier run") && label.contains("command: \"cargo test parser\""),
        "{label}"
    );

    // The run history: a row per run; one click shows the earlier run with its output.
    cx.simulate_keystrokes("ctrl-up");
    settle(&mut cx, &daemon);
    cx.simulate_keystrokes("ctrl-shift-h");
    settle(&mut cx, &daemon);
    assert_eq!(cx.update(|_, cx| pane.read(cx).history_cell()), Some(cell));
    painted(&mut cx, history_row_id(cell, second));
    let row = painted(&mut cx, history_row_id(cell, first));
    cx.simulate_click(row.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    assert_eq!(cx.update(|_, cx| pane.read(cx).model().shown_run(cell)), Some(first));
    let label = shown(window, &cx).cells[0].clone();
    assert!(label.starts_with("run 1, failed, exit code 101"), "{label}");
    assert!(label.contains("showing run 1 of 2"), "{label}");
    assert!(label.ends_with("command: \"cargo test\""), "the text that run ran: {label}");
    let output = painted(&mut cx, output_id(cell, 0));
    assert_close(output.size.height, metrics(&mut cx).line_height * 3);

    // Compare: both outputs fetched whole, compared, side by side and as a diff.
    cx.simulate_keystrokes("alt-shift-c");
    settle(&mut cx, &daemon);
    cx.run_until_parked();
    settle(&mut cx, &daemon);
    let result = cx.update(|_, cx| pane.read(cx).comparison().and_then(|c| c.result.clone()));
    let result = result.expect("the two runs are compared");
    assert_eq!((result.diff.removed, result.diff.added), (2, 1));
    assert_eq!(bounds_of(&mut cx, pane_id::CELLS.to_owned()), None, "in place of the cells");
    painted(&mut cx, pane_id::COMPARE_OLD.to_owned());
    painted(&mut cx, pane_id::COMPARE_NEW.to_owned());
    painted(&mut cx, pane_id::COMPARE_SUMMARY.to_owned());
    let diff = painted(&mut cx, pane_id::COMPARE_UNIFIED.to_owned());
    cx.simulate_click(diff.center(), Modifiers::none());
    settle(&mut cx, &daemon);
    painted(&mut cx, pane_id::COMPARE_DIFF.to_owned());
    assert_eq!(bounds_of(&mut cx, pane_id::COMPARE_OLD.to_owned()), None);
    // Escape closes it; the cells are back.
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);
    assert!(cx.update(|_, cx| pane.read(cx).comparison().is_none()));
    painted(&mut cx, pane_id::CELLS.to_owned());
    assert_eq!(current_cell(&pane, &mut cx), Some(cell));
}

/// Spec §3.7, §12.2, F-025: a note is inserted from the keyboard and edited at once,
/// rendered (no raw HTML, a link named by its target), edited again, moved, and another
/// inserted above it.
#[gpui::test]
fn markdown_cells_are_rendered_edited_inserted_and_moved(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (command, run) = daemon.command("ls", &["a"]);
    daemon
        .lock()
        .document
        .finish_run(run, RunStatus::Succeeded, Timestamp(2_000), None, false)
        .unwrap();
    let (window, mut cx) = open(cx, &daemon);
    let pane = pane_of(window, &cx);
    let order = |daemon: &Daemon| -> Vec<CellId> {
        daemon.lock().document.cells().iter().map(|cell| cell.id).collect()
    };

    // From the input editor: a note at the end, edited at once.
    cx.simulate_keystrokes("alt-shift-b");
    settle(&mut cx, &daemon);
    let cells = order(&daemon);
    assert_eq!(cells.len(), 2);
    let note = cells[1];
    assert_eq!(editing_cell(&pane, &mut cx), Some(note));
    cx.simulate_input("# Deploy");
    cx.simulate_keystrokes("shift-enter");
    cx.simulate_input("Run **after** the [docs](https://example.com) <script>x</script>");
    cx.simulate_keystrokes("enter");
    settle(&mut cx, &daemon);
    assert_eq!(editing_cell(&pane, &mut cx), None);
    let source = match &daemon.lock().document.cell(note).unwrap().kind {
        CellKind::Markdown { source } => source.clone(),
        _ => panic!("a Markdown cell"),
    };
    assert_eq!(
        source,
        "# Deploy\nRun **after** the [docs](https://example.com) <script>x</script>"
    );
    assert!(shown(window, &cx).cells.contains(&"note: Deploy".to_owned()));
    painted(&mut cx, markdown_id(note));
    painted(&mut cx, markdown_row_id(note, 0));
    let rendered = cx.update(|_, cx| pane.read(cx).model().markdown(note)).expect("rendered");
    assert_eq!(rendered.links, ["https://example.com"]);
    let rows: Vec<String> = rendered.rows.iter().map(|row| row.text()).collect();
    assert!(rows.iter().any(|row| row.contains("<script>x</script>")), "HTML is text: {rows:?}");
    assert_eq!(current_cell(&pane, &mut cx), Some(note));

    // F2 edits it again; Escape leaves it as it was, asking nothing of the daemon.
    cx.simulate_keystrokes("f2");
    settle(&mut cx, &daemon);
    assert_eq!(editing_cell(&pane, &mut cx), Some(note));
    cx.simulate_keystrokes("escape");
    settle(&mut cx, &daemon);
    assert_eq!(editing_cell(&pane, &mut cx), None);
    let edits =
        daemon.received().iter().filter(|r| matches!(r, DaemonRequest::EditCell { .. })).count();
    assert_eq!(edits, 1);

    // It moves above the command; a note goes in above it.
    cx.simulate_keystrokes("ctrl-shift-pageup");
    settle(&mut cx, &daemon);
    assert_eq!(order(&daemon), [note, command]);
    cx.simulate_keystrokes("alt-shift-a");
    settle(&mut cx, &daemon);
    let cells = order(&daemon);
    assert_eq!(cells.len(), 3);
    assert_eq!(&cells[1..], [note, command]);
    assert_eq!(editing_cell(&pane, &mut cx), Some(cells[0]));
}
