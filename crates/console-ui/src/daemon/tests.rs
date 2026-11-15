//! Headless tests of the window's terminal session (WP M1-26): the connection worker, the
//! transport and the root view against a scripted daemon that plays the `Connector`/`Link`
//! seam with sessions and a document. No daemon, no pipe, no process, no OS window: GPUI's
//! test platform with a simulated clock.
//!
//! The pure parts ([`Terminal`], [`DaemonTransport`], the status text) are tested directly
//! first; then the whole window.

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use console_client::{Failure, InputReply, NewSession, OperationId, SessionInfo, StreamItem, Wire};
use console_domain::{BlockId, DocumentId, ExecEnv, ExitStatus, LaunchSpec, ResourceId};
use console_input::{MouseMode, TerminalModes};
use console_protocol::{RemoteError, pb};
use console_render::document::Request;
use gpui::{TestAppContext, VisualTestContext, WindowHandle};
use pb::document_op::Op;

use super::connection::UiShared;
use super::terminal::{Command, Terminal, ToView};
use super::*;
use crate::blocks::BlockAction;
use crate::root::a11y_id;
use crate::session::{SessionMessage, SessionRequest, SessionTransport};
use crate::{AppOptions, RootView, open_main_window};

// --- fixtures -----------------------------------------------------------------------------------

fn shell() -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Host,
        program: "C:\\Windows\\System32\\cmd.exe".to_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
    }
}

/// A running session as a daemon describes it right after creating it.
fn session_info(cols: u16, rows: u16) -> SessionInfo {
    SessionInfo {
        session: ResourceId::new(),
        surface: None,
        document: Some(DocumentId::new()),
        state: Wire::Known(pb::SessionState::Running),
        exit: None,
        cols: u32::from(cols),
        rows: u32::from(rows),
        launch: Some(shell()),
        title: String::new(),
        cwd: None,
        integrated: false,
        modes: Some(pb::TerminalModes::default()),
        verification: Wire::Known(pb::SessionVerification::Pending),
        verification_lost_reason: Wire::Known(pb::VerificationLostReason::Unspecified),
        plain_reason: Wire::Known(pb::SessionPlainReason::Unspecified),
        failure_reason: Wire::Known(pb::SessionFailureReason::Unspecified),
        output_incomplete: false,
        terminal_held: false,
        memory_limited: false,
    }
}

fn row(text: &str) -> pb::Row {
    pb::Row {
        text: text.to_owned(),
        runs: vec![pb::StyleRun {
            cells: text.chars().count() as u32,
            fg: None,
            bg: None,
            attrs: 0,
            hyperlink: 0,
        }],
        soft_wrapped: false,
    }
}

fn op(op: Op) -> pb::DocumentOp {
    pb::DocumentOp { op: Some(op) }
}

/// One call the fake received through the seam, in order.
#[derive(Debug, Clone, PartialEq)]
enum Call {
    Connect,
    SessionSubscribe,
    Create { key: OperationId, cols: u16, rows: u16 },
    Resize { cols: u16, rows: u16 },
    Document(Request),
    Unsubscribe(DocumentId),
    Input { key: OperationId, bytes: Vec<u8> },
}

/// The document of a fake session: blocks with rows, and the delta stream.
#[derive(Default)]
struct FakeDocument {
    seq: u64,
    blocks: Vec<pb::BlockInfo>,
    rows: HashMap<Vec<u8>, Vec<pb::Row>>,
}

/// A session of the fake daemon.
struct FakeSession {
    info: SessionInfo,
    document: FakeDocument,
    /// What was typed into it, each input once.
    typed: Vec<u8>,
    /// Input keys it has taken, with their sequence numbers.
    keys: HashMap<OperationId, u64>,
}

struct LiveLink {
    id: u64,
    events: async_channel::Sender<LinkEvent>,
    sessions: bool,
}

struct Inner {
    accept: bool,
    instance: [u8; 16],
    pid: u32,
    sessions: Vec<FakeSession>,
    create_keys: HashMap<OperationId, ResourceId>,
    links: Vec<LiveLink>,
    next_link: u64,
    calls: Vec<Call>,
    /// Input replies wait here instead of being sent, while set.
    hold_inputs: bool,
    held: VecDeque<(u64, InputReply)>,
    /// Session creation is refused with this text, while set.
    refuse_create: Option<String>,
    toy: ResourceId,
    links_dropped: usize,
}

/// The scripted daemon. Clones share one state.
#[derive(Clone)]
struct FakeDaemon(Arc<Mutex<Inner>>);

impl FakeDaemon {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            accept: true,
            instance: [1; 16],
            pid: 4242,
            sessions: Vec::new(),
            create_keys: HashMap::new(),
            links: Vec::new(),
            next_link: 0,
            calls: Vec::new(),
            hold_inputs: false,
            held: VecDeque::new(),
            refuse_create: None,
            toy: ResourceId::new(),
            links_dropped: 0,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().expect("no test panics while it holds the fake")
    }

    fn connector(&self, shell: Option<LaunchSpec>) -> Box<dyn Connector> {
        Box::new(FakeConnector { fake: self.clone(), shell })
    }

    fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    fn connects(&self) -> usize {
        self.calls().iter().filter(|call| **call == Call::Connect).count()
    }

    fn creates(&self) -> Vec<OperationId> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Create { key, .. } => Some(key),
                _ => None,
            })
            .collect()
    }

    fn inputs(&self) -> Vec<(OperationId, Vec<u8>)> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Input { key, bytes } => Some((key, bytes)),
                _ => None,
            })
            .collect()
    }

    fn resizes(&self) -> Vec<(u16, u16)> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Resize { cols, rows } => Some((cols, rows)),
                _ => None,
            })
            .collect()
    }

    fn subscribes(&self) -> Vec<pb::DocumentSubscribeRequest> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Document(Request::Subscribe(request)) => Some(request),
                _ => None,
            })
            .collect()
    }

    fn session(&self) -> SessionInfo {
        self.lock().sessions.last().expect("a session was created").info.clone()
    }

    fn typed(&self) -> Vec<u8> {
        self.lock().sessions.last().expect("a session was created").typed.clone()
    }

    fn live_links(&self) -> usize {
        self.lock().links.len()
    }

    /// Sends `event` to every live connection.
    fn send(&self, event: &LinkEvent) {
        for link in &self.lock().links {
            let _ = link.events.try_send(event.clone());
        }
    }

    /// Changes the session as the daemon would and sends the session event.
    fn change_session(&self, change: impl FnOnce(&mut SessionInfo)) {
        let info = {
            let mut inner = self.lock();
            let session = inner.sessions.last_mut().expect("a session was created");
            change(&mut session.info);
            session.info.clone()
        };
        let event = LinkEvent::Stream(StreamItem::Session(Box::new(info)));
        for link in self.lock().links.iter().filter(|link| link.sessions) {
            let _ = link.events.try_send(event.clone());
        }
    }

    /// The next delta of the session's document, with `ops`; sent to every connection.
    fn delta(&self, ops: Vec<pb::DocumentOp>) {
        let delta = {
            let mut inner = self.lock();
            let session = inner.sessions.last_mut().expect("a session was created");
            let document = &mut session.document;
            document.seq += 1;
            pb::DocumentDelta {
                document_id: session.info.document.unwrap().to_bytes().to_vec(),
                seq: document.seq,
                ops,
            }
        };
        self.send(&LinkEvent::Stream(StreamItem::Delta(delta)));
    }

    /// Opens a finished output block with `rows` at the end of the document.
    fn open_block(&self, rows: &[&str]) -> BlockId {
        let id = BlockId::new();
        let info = pb::BlockInfo {
            block_id: id.to_bytes().to_vec(),
            parent_id: Vec::new(),
            kind: "console.terminal-output".to_owned(),
            schema_version: 1,
            trust: pb::Trust::Unverified as i32,
            lifecycle: pb::BlockLifecycle::Finished as i32,
            created_ms: 1,
            updated_ms: 1,
            revision: 1,
            line_count: rows.len() as u64,
            row_count: rows.len() as u64,
            command: None,
            cursor: None,
            fallback_text: None,
        };
        let rows: Vec<pb::Row> = rows.iter().map(|text| row(text)).collect();
        let after = {
            let mut inner = self.lock();
            let document = &mut inner.sessions.last_mut().expect("a session").document;
            let after = document.blocks.last().map(|b| b.block_id.clone()).unwrap_or_default();
            document.blocks.push(info.clone());
            document.rows.insert(info.block_id.clone(), rows.clone());
            after
        };
        self.delta(vec![
            op(Op::BlockOpened(pb::BlockOpened { block: Some(info.clone()), after_block: after })),
            op(Op::Rows(pb::RowsDelta {
                block_id: info.block_id.clone(),
                revision: 1,
                first_row: 0,
                rows,
                row_count: info.row_count,
                cursor: None,
                base_revision: 1,
                cols: 0,
            })),
        ]);
        id
    }

    /// Ends every live connection. The sessions stay (spec §4.5).
    fn close_links(&self, reason: &str) {
        for link in self.lock().links.drain(..) {
            let _ = link.events.try_send(LinkEvent::Closed(reason.to_owned()));
        }
    }

    /// A new daemon process: another instance, none of the old sessions or keys.
    fn restart(&self) {
        self.close_links("the daemon closed the connection");
        let mut inner = self.lock();
        inner.instance = [2; 16];
        inner.pid = 5151;
        inner.sessions.clear();
        inner.create_keys.clear();
    }

    /// Sends the held input replies, in order.
    fn release_inputs(&self) {
        let mut inner = self.lock();
        inner.hold_inputs = false;
        let held: Vec<_> = inner.held.drain(..).collect();
        for (link, reply) in held {
            if let Some(live) = inner.links.iter().find(|live| live.id == link) {
                let _ = live.events.try_send(LinkEvent::Input(reply));
            }
        }
    }
}

struct FakeConnector {
    fake: FakeDaemon,
    shell: Option<LaunchSpec>,
}

impl Connector for FakeConnector {
    fn shell(&self) -> Option<LaunchSpec> {
        self.shell.clone()
    }

    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>> {
        Box::pin(async move {
            let mut inner = self.fake.lock();
            inner.calls.push(Call::Connect);
            if !inner.accept {
                return Err(ConnectError::Failed("no daemon is running on this channel".into()));
            }
            let (events, receiver) = async_channel::unbounded();
            let id = inner.next_link;
            inner.next_link += 1;
            inner.links.push(LiveLink { id, events, sessions: false });
            let daemon = DaemonIdentity {
                version: "0.1.0".to_owned(),
                pid: inner.pid,
                dies_with_launcher: false,
                instance: Some(inner.instance),
            };
            drop(inner);
            let link = FakeLink { fake: self.fake.clone(), id, daemon };
            Ok(Connected { link: Box::new(link), events: Box::new(FakeEvents(receiver)) })
        })
    }
}

struct FakeEvents(async_channel::Receiver<LinkEvent>);

impl LinkEvents for FakeEvents {
    fn next_event(&mut self) -> LinkFuture<'_, LinkEvent> {
        Box::pin(async move {
            self.0.recv().await.unwrap_or_else(|_| LinkEvent::Closed("fake gone".to_owned()))
        })
    }
}

struct FakeLink {
    fake: FakeDaemon,
    id: u64,
    daemon: DaemonIdentity,
}

impl FakeLink {
    fn push(&self, inner: &Inner, event: LinkEvent) {
        if let Some(link) = inner.links.iter().find(|link| link.id == self.id) {
            let _ = link.events.try_send(event);
        }
    }

    fn live(&self, inner: &Inner) -> Result<(), LinkError> {
        if inner.links.iter().any(|link| link.id == self.id) {
            Ok(())
        } else {
            Err(LinkError::Failed("the connection is closed".to_owned()))
        }
    }
}

impl Drop for FakeLink {
    fn drop(&mut self) {
        let mut inner = self.fake.lock();
        inner.links_dropped += 1;
        let id = self.id;
        inner.links.retain(|link| link.id != id);
    }
}

impl Link for FakeLink {
    fn daemon(&self) -> DaemonIdentity {
        self.daemon.clone()
    }

    fn toy_list(&self) -> LinkFuture<'_, Result<Vec<ToyState>, LinkError>> {
        let toy = self.fake.lock().toy;
        Box::pin(async move { Ok(vec![ToyState { resource: toy, value: 0, seq: 0 }]) })
    }

    fn toy_create(&self, _: u32) -> LinkFuture<'_, Result<ResourceId, LinkError>> {
        Box::pin(async { Err(LinkError::Failed("the fake has its toy".to_owned())) })
    }

    fn toy_subscribe(
        &self,
        _: ResourceId,
        last_seq: u64,
    ) -> LinkFuture<'_, Result<ToyEvent, LinkError>> {
        Box::pin(async move { Ok(ToyEvent::Replay { resume_seq: last_seq }) })
    }

    fn session_create(
        &self,
        key: OperationId,
        request: NewSession,
    ) -> LinkFuture<'static, Result<SessionInfo, LinkError>> {
        let fake = self.fake.clone();
        let id = self.id;
        Box::pin(async move {
            let mut inner = fake.lock();
            inner.calls.push(Call::Create { key, cols: request.cols, rows: request.rows });
            if !inner.links.iter().any(|link| link.id == id) {
                return Err(LinkError::Failed("the connection is closed".to_owned()));
            }
            if let Some(why) = inner.refuse_create.clone() {
                return Err(LinkError::Refused(why));
            }
            if let Some(known) = inner.create_keys.get(&key).copied() {
                let session = inner.sessions.iter().find(|s| s.info.session == known).unwrap();
                return Ok(session.info.clone());
            }
            let info = session_info(request.cols, request.rows);
            inner.create_keys.insert(key, info.session);
            inner.sessions.push(FakeSession {
                info: info.clone(),
                document: FakeDocument::default(),
                typed: Vec::new(),
                keys: HashMap::new(),
            });
            Ok(info)
        })
    }

    fn session_resize(
        &self,
        _: ResourceId,
        cols: u16,
        rows: u16,
    ) -> LinkFuture<'static, Result<(), LinkError>> {
        let fake = self.fake.clone();
        Box::pin(async move {
            fake.lock().calls.push(Call::Resize { cols, rows });
            Ok(())
        })
    }

    fn session_subscribe(&self) -> Result<(), LinkError> {
        let mut inner = self.fake.lock();
        inner.calls.push(Call::SessionSubscribe);
        self.live(&inner)?;
        let list = inner.sessions.iter().map(|session| session.info.clone()).collect();
        if let Some(link) = inner.links.iter_mut().find(|link| link.id == self.id) {
            link.sessions = true;
        }
        self.push(&inner, LinkEvent::Stream(StreamItem::Sessions(list)));
        Ok(())
    }

    fn document(&self, request: &Request) -> Result<(), LinkError> {
        let mut inner = self.fake.lock();
        inner.calls.push(Call::Document(request.clone()));
        self.live(&inner)?;
        let Some(session) = inner.sessions.last() else { return Ok(()) };
        let document = &session.document;
        let item = match request {
            Request::Subscribe(request) => StreamItem::Subscribed {
                request: request.clone(),
                page: pb::DocumentSubscribeResponse {
                    snapshot: true,
                    resume_seq: document.seq,
                    blocks: document.blocks.clone(),
                    more: false,
                    alt_screen: None,
                    page: 0,
                    total_blocks: document.blocks.len() as u64,
                },
            },
            Request::FetchRows(request) => {
                let rows = document.rows.get(&request.block_id).cloned().unwrap_or_default();
                let end = (request.first_row + u64::from(request.max_rows)).min(rows.len() as u64);
                StreamItem::Rows {
                    request: request.clone(),
                    response: pb::BlockRowsResponse {
                        revision: 1,
                        row_count: rows.len() as u64,
                        first_row: request.first_row,
                        rows: rows[request.first_row as usize..end as usize].to_vec(),
                    },
                }
            }
            Request::SetWindow(request) => StreamItem::Window {
                request: request.clone(),
                response: pb::DocumentSetWindowResponse {
                    window: request.window.clone(),
                    cols: request.cols,
                },
            },
        };
        self.push(&inner, LinkEvent::Stream(item));
        Ok(())
    }

    fn document_unsubscribe(&self, document: DocumentId) -> Result<(), LinkError> {
        self.fake.lock().calls.push(Call::Unsubscribe(document));
        Ok(())
    }

    fn send_input(
        &self,
        key: OperationId,
        session: ResourceId,
        bytes: &[u8],
    ) -> Result<(), LinkError> {
        let mut inner = self.fake.lock();
        inner.calls.push(Call::Input { key, bytes: bytes.to_vec() });
        self.live(&inner)?;
        let Some(target) = inner.sessions.iter_mut().find(|s| s.info.session == session) else {
            let reply = InputReply {
                key,
                session,
                result: Err(Failure::Remote(RemoteError::not_found("no such session"))),
            };
            self.push(&inner, LinkEvent::Input(reply));
            return Ok(());
        };
        // A repeated key is typed once (contract C-1.5).
        let next = target.keys.len() as u64 + 1;
        let seq = *target.keys.entry(key).or_insert_with(|| {
            target.typed.extend_from_slice(bytes);
            next
        });
        let reply = InputReply { key, session, result: Ok(seq) };
        if inner.hold_inputs {
            let id = self.id;
            inner.held.push_back((id, reply));
        } else {
            self.push(&inner, LinkEvent::Input(reply));
        }
        Ok(())
    }
}

// --- the window -----------------------------------------------------------------------------------

/// Opens the main window on the test platform with `daemon` in place of the IPC client and a
/// shell, and makes it the active window.
fn open(
    cx: &mut TestAppContext,
    daemon: &FakeDaemon,
) -> (WindowHandle<RootView>, VisualTestContext) {
    let options = AppOptions { activate: false, ..AppOptions::default() };
    let connector = daemon.connector(Some(shell()));
    let window = cx
        .update(|cx| open_main_window(cx, &options, Some(connector)))
        .expect("the test platform can always open a window");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    (window, cx)
}

fn shown(window: WindowHandle<RootView>, cx: &VisualTestContext) -> crate::ShellText {
    window.read_with(cx, |root, _| root.shown().clone()).expect("the window is open")
}

fn session_text(window: WindowHandle<RootView>, cx: &VisualTestContext) -> String {
    shown(window, cx).session.expect("the window has a session line")
}

fn view(
    window: WindowHandle<RootView>,
    cx: &VisualTestContext,
) -> gpui::Entity<crate::session::SessionView> {
    window
        .read_with(cx, |root, _| root.session_view().cloned())
        .expect("the window is open")
        .expect("the window shows a session")
}

fn pass(cx: &VisualTestContext, duration: Duration) {
    cx.executor().advance_clock(duration);
    cx.run_until_parked();
}

/// The text of every row the view's model holds, block by block.
fn rows_of(window: WindowHandle<RootView>, cx: &VisualTestContext) -> Vec<String> {
    let view = view(window, cx);
    view.read_with(cx, |view, _| {
        let document = view.document();
        let mut texts = Vec::new();
        for index in 0..document.block_count() {
            let block = document.block_at(index).expect("a block").clone();
            for row in 0..block.row_count {
                if let Some(data) = document.row(block.id, row) {
                    texts.push(data.text.clone());
                }
            }
        }
        texts
    })
}

// --- the pure parts -------------------------------------------------------------------------------

/// A link that records and answers nothing; for [`Terminal`] alone.
struct Recorder {
    calls: Mutex<Vec<Call>>,
    backlog_after: Option<usize>,
}

impl Recorder {
    fn new() -> Self {
        Self { calls: Mutex::new(Vec::new()), backlog_after: None }
    }
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl Link for Recorder {
    fn daemon(&self) -> DaemonIdentity {
        DaemonIdentity { version: String::new(), pid: 1, dies_with_launcher: false, instance: None }
    }
    fn toy_list(&self) -> LinkFuture<'_, Result<Vec<ToyState>, LinkError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn toy_create(&self, _: u32) -> LinkFuture<'_, Result<ResourceId, LinkError>> {
        Box::pin(async { Ok(ResourceId::new()) })
    }
    fn toy_subscribe(&self, _: ResourceId, s: u64) -> LinkFuture<'_, Result<ToyEvent, LinkError>> {
        Box::pin(async move { Ok(ToyEvent::Replay { resume_seq: s }) })
    }
    fn session_create(
        &self,
        _: OperationId,
        _: NewSession,
    ) -> LinkFuture<'static, Result<SessionInfo, LinkError>> {
        Box::pin(std::future::pending())
    }
    fn session_resize(
        &self,
        _: ResourceId,
        _: u16,
        _: u16,
    ) -> LinkFuture<'static, Result<(), LinkError>> {
        Box::pin(std::future::pending())
    }
    fn session_subscribe(&self) -> Result<(), LinkError> {
        Ok(())
    }
    fn document(&self, request: &Request) -> Result<(), LinkError> {
        self.calls.lock().unwrap().push(Call::Document(request.clone()));
        Ok(())
    }
    fn document_unsubscribe(&self, document: DocumentId) -> Result<(), LinkError> {
        self.calls.lock().unwrap().push(Call::Unsubscribe(document));
        Ok(())
    }
    fn send_input(&self, key: OperationId, _: ResourceId, bytes: &[u8]) -> Result<(), LinkError> {
        let mut calls = self.calls.lock().unwrap();
        let sent = calls.iter().filter(|call| matches!(call, Call::Input { .. })).count();
        if self.backlog_after.is_some_and(|limit| sent >= limit) {
            return Err(LinkError::Backlog);
        }
        calls.push(Call::Input { key, bytes: bytes.to_vec() });
        Ok(())
    }
}

/// A terminal attached to `info` on a connection to `instance`, with its step taken.
fn attached(link: &Recorder, info: &SessionInfo, instance: u8) -> Terminal {
    let mut terminal = Terminal::new(shell());
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 1,
        dies_with_launcher: false,
        instance: Some([instance; 16]),
    });
    terminal.on_stream(StreamItem::Sessions(Vec::new()), link);
    let step = terminal.take_step();
    assert!(step.create.is_some(), "an empty list makes the window create its session");
    terminal.on_created(Ok(info.clone()), link);
    terminal.take_step();
    terminal
}

fn view_command(info: &SessionInfo, epoch: u64, request: SessionRequest) -> Command {
    Command::View { document: info.document.unwrap(), epoch, request }
}

#[test]
fn stream_items_reach_the_view_in_order_and_only_for_its_document() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    let ours = info.document.unwrap().to_bytes().to_vec();
    let other = DocumentId::new().to_bytes().to_vec();
    let delta = |document: &Vec<u8>, seq| pb::DocumentDelta {
        document_id: document.clone(),
        seq,
        ops: Vec::new(),
    };
    let rows_request = pb::BlockRowsRequest { document_id: ours.clone(), ..Default::default() };
    let window_request =
        pb::DocumentSetWindowRequest { document_id: ours.clone(), ..Default::default() };
    let page = pb::DocumentSubscribeResponse { snapshot: true, ..Default::default() };
    let subscribe =
        pb::DocumentSubscribeRequest { document_id: ours.clone(), ..Default::default() };
    let items = vec![
        StreamItem::Subscribed { request: subscribe, page: page.clone() },
        StreamItem::Delta(delta(&ours, 1)),
        StreamItem::Delta(delta(&other, 1)),
        StreamItem::Rows { request: rows_request.clone(), response: Default::default() },
        StreamItem::Window { request: window_request.clone(), response: Default::default() },
        StreamItem::Delta(delta(&ours, 2)),
        StreamItem::RowsFailed { request: rows_request.clone(), failure: Failure::UnexpectedReply },
    ];
    for item in items {
        terminal.on_stream(item, &link);
    }
    let document = info.document.unwrap();
    let message = |message| ToView::Message { document, message };
    assert_eq!(
        terminal.take_step().to_view,
        [
            message(SessionMessage::Subscribed(page)),
            message(SessionMessage::Delta(delta(&ours, 1))),
            message(SessionMessage::Rows {
                request: rows_request.clone(),
                response: Default::default()
            }),
            ToView::Window { document, request: window_request, response: Default::default() },
            message(SessionMessage::Delta(delta(&ours, 2))),
            message(SessionMessage::RowsFailed(rows_request)),
        ]
    );
}

#[test]
fn modes_go_to_the_view_before_every_subscribe_and_with_every_change() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    let document = info.document.unwrap();
    let subscribe = Request::Subscribe(pb::DocumentSubscribeRequest {
        document_id: document.to_bytes().to_vec(),
        ..Default::default()
    });
    terminal.on_command(view_command(&info, 1, SessionRequest::Document(subscribe.clone())), &link);
    let step = terminal.take_step();
    assert_eq!(
        step.to_view,
        [ToView::Message { document, message: SessionMessage::Modes(TerminalModes::default()) }]
    );
    assert_eq!(link.calls(), [Call::Document(subscribe)], "the modes went first, then the request");

    // The program switches to application cursor keys and SGR mouse reports.
    let mut changed = info.clone();
    changed.modes = Some(pb::TerminalModes {
        app_cursor: true,
        mouse: pb::MouseMode::ButtonEvent as i32,
        mouse_sgr: true,
        ..Default::default()
    });
    terminal.on_stream(StreamItem::Session(Box::new(changed.clone())), &link);
    let expected = TerminalModes {
        app_cursor: true,
        mouse: MouseMode::ButtonEvent,
        mouse_sgr: true,
        ..TerminalModes::default()
    };
    assert_eq!(
        terminal.take_step().to_view,
        [ToView::Message { document, message: SessionMessage::Modes(expected) }]
    );
    // An event that changes something else says nothing about the modes.
    changed.title = "vim".to_owned();
    terminal.on_stream(StreamItem::Session(Box::new(changed)), &link);
    assert!(terminal.take_step().to_view.is_empty());
}

#[test]
fn wire_modes_are_read_with_bounds() {
    assert_eq!(input_modes(None), TerminalModes::default());
    let wild = pb::TerminalModes {
        modify_other_keys: 99,
        kitty_flags: 0xffff_ffff,
        mouse: 77,
        win32_input: true,
        bracketed_paste: true,
        focus_events: true,
        app_keypad: true,
        ..Default::default()
    };
    let modes = input_modes(Some(&wild));
    assert_eq!(modes.modify_other_keys, 2);
    assert_eq!(modes.kitty_flags, console_input::kitty_flags::ALL);
    assert_eq!(modes.mouse, MouseMode::Off, "an unknown mouse mode reports nothing");
    assert!(modes.win32_input && modes.bracketed_paste && modes.focus_events && modes.app_keypad);
}

#[test]
fn requests_of_a_connection_that_is_gone_are_not_sent() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    let fetch = Request::FetchRows(pb::BlockRowsRequest {
        document_id: info.document.unwrap().to_bytes().to_vec(),
        ..Default::default()
    });
    // Another document.
    let other = Command::View {
        document: DocumentId::new(),
        epoch: 1,
        request: SessionRequest::Document(fetch.clone()),
    };
    terminal.on_command(other, &link);
    // While the connection is down.
    terminal.on_disconnected();
    terminal.on_command(view_command(&info, 1, SessionRequest::Document(fetch.clone())), &link);
    assert!(link.calls().is_empty(), "{:?}", link.calls());

    // Attached again (epoch 2): requests stamped before the reset are of the old connection.
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 1,
        dies_with_launcher: false,
        instance: Some([1; 16]),
    });
    terminal.on_stream(StreamItem::Sessions(vec![info.clone()]), &link);
    terminal.take_step();
    for stale in [0, 1] {
        terminal
            .on_command(view_command(&info, stale, SessionRequest::Document(fetch.clone())), &link);
    }
    assert!(link.calls().is_empty(), "{:?}", link.calls());
    terminal.on_command(view_command(&info, 2, SessionRequest::Document(fetch.clone())), &link);
    assert_eq!(link.calls(), [Call::Document(fetch)]);
}

/// Review finding 1: the view of a new session may be made before or after the window learns
/// the session's epoch (two queues, either order). Its first subscribe is sent either way.
#[test]
fn the_first_subscribe_of_a_new_view_is_sent_whichever_queue_comes_first() {
    for stamp in [0, 1] {
        let link = Recorder::new();
        let info = session_info(80, 24);
        let mut terminal = attached(&link, &info, 1);
        let subscribe = Request::Subscribe(pb::DocumentSubscribeRequest {
            document_id: info.document.unwrap().to_bytes().to_vec(),
            ..Default::default()
        });
        // `stamp` 0: the view was made before the reset of epoch 1 reached the window.
        terminal.on_command(
            view_command(&info, stamp, SessionRequest::Document(subscribe.clone())),
            &link,
        );
        assert_eq!(link.calls(), [Call::Document(subscribe)], "stamp {stamp}");
    }
    // A second session: its view may still carry the first session's epoch.
    let link = Recorder::new();
    let first = session_info(80, 24);
    let mut terminal = attached(&link, &first, 1);
    terminal.on_stream(
        StreamItem::Session(Box::new(SessionInfo {
            state: Wire::Known(pb::SessionState::Exited),
            ..first.clone()
        })),
        &link,
    );
    terminal.on_command(Command::NewSession, &link);
    assert!(terminal.take_step().create.is_some());
    let second = session_info(80, 24);
    terminal.on_created(Ok(second.clone()), &link);
    terminal.take_step();
    let subscribe = Request::Subscribe(pb::DocumentSubscribeRequest {
        document_id: second.document.unwrap().to_bytes().to_vec(),
        ..Default::default()
    });
    terminal
        .on_command(view_command(&second, 1, SessionRequest::Document(subscribe.clone())), &link);
    assert_eq!(link.calls(), [Call::Document(subscribe)]);
}

/// Review finding 4: control requests are kept when the queue is full, and taken once.
#[test]
fn control_requests_survive_a_full_queue() {
    let mut control = super::terminal::Control::default();
    control.new_session();
    control.resync(3);
    control.new_session();
    let taken = control.take();
    assert!(matches!(taken.as_slice(), [Command::NewSession, Command::Resync { epoch: 3 }]));
    assert!(control.take().is_empty(), "each is taken once");
}

#[test]
fn input_is_sent_in_order_with_keys_and_resent_with_the_same_keys() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    for text in ["a", "b", "c"] {
        terminal.on_command(view_command(&info, 1, SessionRequest::Input(text.into())), &link);
    }
    let first: Vec<_> = link.calls();
    assert_eq!(first.len(), 3);
    let keys: Vec<OperationId> = first
        .iter()
        .map(|call| match call {
            Call::Input { key, .. } => *key,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(keys.iter().collect::<std::collections::HashSet<_>>().len(), 3, "one key each");

    // "a" is answered; the connection ends before "b" and "c" are.
    terminal
        .on_input_reply(InputReply { key: keys[0], session: info.session, result: Ok(1) }, &link);
    terminal.on_disconnected();
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 1,
        dies_with_launcher: false,
        instance: Some([1; 16]),
    });
    terminal.on_stream(StreamItem::Sessions(vec![info.clone()]), &link);
    let step = terminal.take_step();
    assert_eq!(step.to_view.first(), Some(&ToView::Reset { epoch: 2, reset: true }));
    assert_eq!(
        link.calls()[3..],
        [
            Call::Input { key: keys[1], bytes: b"b".to_vec() },
            Call::Input { key: keys[2], bytes: b"c".to_vec() },
        ],
        "the unanswered ones again, in order, with their keys"
    );
}

#[test]
fn a_large_input_is_cut_into_parts_that_fit_a_frame() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    let paste = vec![b'x'; INPUT_CHUNK * 2 + 10];
    terminal.on_command(view_command(&info, 1, SessionRequest::Input(paste.clone())), &link);
    let parts: Vec<Vec<u8>> = link
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Input { bytes, .. } => Some(bytes),
            _ => None,
        })
        .collect();
    assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), [INPUT_CHUNK, INPUT_CHUNK, 10]);
    assert_eq!(parts.concat(), paste);
}

#[test]
fn a_backlog_holds_input_back_in_order_and_the_worker_stops_taking_commands_at_its_bound() {
    let link = Recorder { calls: Mutex::new(Vec::new()), backlog_after: Some(2) };
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    for byte in 0..MAX_PENDING_INPUTS {
        assert!(terminal.takes_commands(), "{byte}");
        let input = SessionRequest::Input(vec![(byte % 251) as u8]);
        terminal.on_command(view_command(&info, 1, input), &link);
    }
    assert!(!terminal.takes_commands(), "at the bound the worker takes no more commands");
    assert_eq!(link.calls().len(), 2, "the client took two; the rest wait, in order");
    assert_eq!(terminal.shown().refused_inputs, 0, "nothing was dropped");
}

#[test]
fn input_the_daemon_refuses_is_counted_and_a_timeout_reconnects() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    for text in ["a", "b"] {
        terminal.on_command(view_command(&info, 1, SessionRequest::Input(text.into())), &link);
    }
    let keys: Vec<OperationId> = link
        .calls()
        .iter()
        .map(|call| match call {
            Call::Input { key, .. } => *key,
            other => panic!("{other:?}"),
        })
        .collect();
    let refused = Failure::Remote(RemoteError::internal("the input queue is full"));
    terminal.on_input_reply(
        InputReply { key: keys[0], session: info.session, result: Err(refused) },
        &link,
    );
    assert_eq!(terminal.shown().refused_inputs, 1);
    assert!(session_label(&terminal.shown()).ends_with("1 input not typed"));
    terminal.on_input_reply(
        InputReply {
            key: keys[1],
            session: info.session,
            result: Err(Failure::Timeout(Duration::from_secs(30))),
        },
        &link,
    );
    assert!(terminal.take_step().end.is_some(), "a timeout is resent in order on a new connection");
}

#[test]
fn the_newest_size_wins_and_is_sent_again_on_every_connection() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    let resize = |cols, rows| SessionRequest::Resize { cols, rows };
    terminal.on_command(view_command(&info, 1, resize(100, 30)), &link);
    assert_eq!(terminal.take_step().resize, Some((info.session, 100, 30)));
    // Two more while the first is under way: only the last one follows.
    terminal.on_command(view_command(&info, 1, resize(110, 31)), &link);
    terminal.on_command(view_command(&info, 1, resize(120, 32)), &link);
    assert_eq!(terminal.take_step().resize, None, "one resize at a time");
    terminal.on_resized(Ok(()));
    assert_eq!(terminal.take_step().resize, Some((info.session, 120, 32)));
    terminal.on_resized(Ok(()));
    assert_eq!(terminal.take_step().resize, None, "the size in effect is the newest");

    // A new connection: the size is not part of the stream, so it is sent again.
    terminal.on_disconnected();
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 1,
        dies_with_launcher: false,
        instance: Some([1; 16]),
    });
    terminal.on_stream(StreamItem::Sessions(vec![info.clone()]), &link);
    assert_eq!(terminal.take_step().resize, Some((info.session, 120, 32)));
}

#[test]
fn another_daemon_instance_loses_the_session_and_its_input() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    terminal.on_disconnected();
    terminal.on_command(view_command(&info, 1, SessionRequest::Input(b"ls".to_vec())), &link);
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 2,
        dies_with_launcher: false,
        instance: Some([9; 16]),
    });
    terminal.on_stream(StreamItem::Sessions(Vec::new()), &link);
    let step = terminal.take_step();
    assert!(step.create.is_none(), "no session is created behind the user's back");
    assert!(step.to_view.is_empty(), "the view is not reset: nothing of it can be resumed");
    let shown = terminal.shown();
    assert_eq!(shown.phase, SessionPhase::Lost);
    assert!(shown.offers_new_session());
    assert_eq!(shown.refused_inputs, 1, "the input for the lost session was not typed");

    // The user starts a new one.
    terminal.on_command(Command::NewSession, &link);
    let step = terminal.take_step();
    let (_, request) = step.create.expect("a new session is created");
    assert_eq!(request.launch, shell());
    assert_eq!(terminal.shown().phase, SessionPhase::Starting);
}

#[test]
fn the_same_instance_without_the_session_is_a_lost_session_too() {
    let link = Recorder::new();
    let info = session_info(80, 24);
    let mut terminal = attached(&link, &info, 1);
    terminal.on_disconnected();
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 1,
        dies_with_launcher: false,
        instance: Some([1; 16]),
    });
    terminal.on_stream(StreamItem::Sessions(vec![session_info(80, 24)]), &link);
    assert_eq!(terminal.shown().phase, SessionPhase::Lost);
}

#[test]
fn a_create_answer_older_than_an_event_gives_way_to_the_event() {
    let link = Recorder::new();
    let mut terminal = Terminal::new(shell());
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 1,
        dies_with_launcher: false,
        instance: None,
    });
    terminal.on_stream(StreamItem::Sessions(Vec::new()), &link);
    assert!(terminal.take_step().create.is_some());
    let info = session_info(80, 24);
    let mut newer = info.clone();
    newer.verification = Wire::Known(pb::SessionVerification::Verified);
    terminal.on_stream(StreamItem::Session(Box::new(newer.clone())), &link);
    terminal.on_created(Ok(info), &link);
    assert_eq!(terminal.shown().info, Some(newer));
}

#[test]
fn a_refused_create_is_shown_and_offers_a_new_attempt() {
    let link = Recorder::new();
    let mut terminal = Terminal::new(shell());
    terminal.on_connected(&DaemonIdentity {
        version: String::new(),
        pid: 1,
        dies_with_launcher: false,
        instance: None,
    });
    terminal.on_stream(StreamItem::Sessions(Vec::new()), &link);
    terminal.take_step();
    terminal.on_created(Err(LinkError::Refused("limit\u{1b}[2J".to_owned())), &link);
    let shown = terminal.shown();
    assert!(shown.offers_new_session());
    let label = session_label(&shown);
    assert!(label.starts_with("Session: could not be started: limit"), "{label}");
    assert!(!label.chars().any(char::is_control), "{label:?}");
}

/// The transport's overflow rule: input may take only part of the queue and is refused,
/// visibly, beyond it; the requests of the document model always find room.
#[test]
fn input_beyond_the_queue_bound_is_refused_visibly_and_never_dropped_silently() {
    let (commands, receiver) = async_channel::bounded(COMMAND_QUEUE);
    let (wake, wakes) = async_channel::bounded(1);
    let ui = Rc::new(UiShared {
        epoch: std::cell::Cell::new(3),
        refused: std::cell::Cell::new(0),
        actions: std::cell::RefCell::new(VecDeque::new()),
        queued_input: Arc::new(AtomicUsize::new(0)),
        wake,
    });
    let document = DocumentId::new();
    let mut transport = DaemonTransport { document, commands, ui: Rc::clone(&ui) };
    for n in 0..INPUT_SLOTS + 10 {
        transport.send(SessionRequest::Input(vec![(n % 200) as u8]));
    }
    assert_eq!(receiver.len(), INPUT_SLOTS);
    assert_eq!(ui.refused.get(), 10, "every refused input is counted");
    assert!(wakes.try_recv().is_ok(), "the window is told");
    // The model's requests still fit.
    for _ in 0..COMMAND_QUEUE - INPUT_SLOTS {
        transport.send(SessionRequest::Resize { cols: 80, rows: 24 });
    }
    assert_eq!(receiver.len(), COMMAND_QUEUE);
    // What was taken is in order, with the epoch of the view's last reset.
    for n in 0..INPUT_SLOTS {
        match receiver.try_recv().unwrap() {
            Command::View { epoch: 3, request: SessionRequest::Input(bytes), .. } => {
                assert_eq!(bytes, [(n % 200) as u8]);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(ui.queued_input.load(Ordering::SeqCst), INPUT_SLOTS, "bytes are accounted");

    // One paste counts with all its parts: larger than the byte budget, it is refused whole,
    // even by an empty queue.
    while receiver.try_recv().is_ok() {}
    ui.queued_input.store(0, Ordering::SeqCst);
    transport.send(SessionRequest::Input(vec![0; QUEUED_INPUT_BYTES + 1]));
    assert_eq!(receiver.len(), 0, "nothing of a paste over the budget is typed");
    assert_eq!(ui.refused.get(), 11);
    // Exactly the budget: taken, in parts of at most `INPUT_CHUNK`, in order.
    let paste: Vec<u8> = (0..QUEUED_INPUT_BYTES).map(|n| (n % 251) as u8).collect();
    transport.send(SessionRequest::Input(paste.clone()));
    assert_eq!(receiver.len(), QUEUED_INPUT_BYTES / INPUT_CHUNK);
    assert_eq!(ui.queued_input.load(Ordering::SeqCst), QUEUED_INPUT_BYTES);
    // The budget is used up: one more byte is refused.
    transport.send(SessionRequest::Input(vec![1]));
    assert_eq!(ui.refused.get(), 12);
    let mut taken = Vec::new();
    while let Ok(Command::View { request: SessionRequest::Input(part), .. }) = receiver.try_recv() {
        assert!(part.len() <= INPUT_CHUNK);
        taken.extend(part);
    }
    assert_eq!(taken, paste);
    // The slots bind too: a paste of nine parts does not fit eight free slots.
    ui.queued_input.store(0, Ordering::SeqCst);
    for _ in 0..INPUT_SLOTS - 8 {
        transport.send(SessionRequest::Input(vec![2]));
    }
    transport.send(SessionRequest::Input(vec![3; INPUT_CHUNK * 8 + 1]));
    assert_eq!(receiver.len(), INPUT_SLOTS - 8);
    assert_eq!(ui.refused.get(), 13);
    transport.send(SessionRequest::Input(vec![3; INPUT_CHUNK * 8]));
    assert_eq!(receiver.len(), INPUT_SLOTS, "eight parts fit eight slots");

    // Actions go to the window, not to the daemon; dropping the transport unsubscribes.
    while receiver.try_recv().is_ok() {}
    transport.send(SessionRequest::Action { block: BlockId::new(), action: BlockAction::Rerun });
    assert_eq!(receiver.len(), 0);
    assert_eq!(ui.actions.borrow().len(), 1);
    drop(transport);
    assert!(
        matches!(receiver.try_recv(), Ok(Command::Unsubscribe { document: d }) if d == document)
    );
}

/// Required: the status line for each verification state and flag (spec §7.5: text).
#[test]
fn the_status_line_names_every_state_integration_and_flag() {
    let attached = |change: fn(&mut SessionInfo)| {
        let mut info = session_info(80, 24);
        change(&mut info);
        session_label(&TerminalShown {
            phase: SessionPhase::Attached,
            info: Some(info),
            refused_inputs: 0,
        })
    };
    use pb::SessionPlainReason as Plain;
    use pb::SessionVerification as V;
    use pb::VerificationLostReason as Lost;
    type Change = fn(&mut SessionInfo);
    let cases: Vec<(Change, &str)> = vec![
        (
            |i| i.verification = Wire::Known(V::Verified),
            "Session: running; shell integration verified",
        ),
        (
            |i| i.verification = Wire::Known(V::Pending),
            "Session: running; shell integration unverified (waiting for the shell)",
        ),
        (
            |i| {
                i.verification = Wire::Known(V::Lost);
                i.verification_lost_reason = Wire::Known(Lost::Revoked);
            },
            "Session: running; shell integration did not start",
        ),
        (
            |i| {
                i.verification = Wire::Known(V::Lost);
                i.verification_lost_reason = Wire::Known(Lost::ConflictingHello);
            },
            "Session: running; shell integration unverified (a second sender announced itself)",
        ),
        (
            |i| {
                i.verification = Wire::Known(V::Unavailable);
                i.plain_reason = Wire::Known(Plain::AccessDenied);
            },
            "Session: running; shell integration was refused by the system (access denied, \
             possibly by security software); the shell runs without it",
        ),
        (
            |i| {
                i.verification = Wire::Known(V::Unavailable);
                i.plain_reason = Wire::Known(Plain::NotAvailable);
            },
            "Session: running; no shell integration for this shell",
        ),
        (
            |i| {
                i.state = Wire::Known(pb::SessionState::Exited);
                i.exit = Some(ExitStatus::Code(3));
                i.verification = Wire::Known(V::Ended);
            },
            "Session: exited with code 3; shell integration ended with the shell",
        ),
        (
            |i| {
                i.state = Wire::Known(pb::SessionState::Failed);
                i.failure_reason = Wire::Known(pb::SessionFailureReason::ProgramNotFound);
                i.verification = Wire::Known(V::Unspecified);
            },
            "Session: failed: the program was not found",
        ),
        (
            |i| {
                i.output_incomplete = true;
                i.memory_limited = true;
                i.terminal_held = true;
            },
            "Session: running; shell integration unverified (waiting for the shell); output \
             incomplete; memory limit reached, output paused; a program still holds the terminal",
        ),
    ];
    let mut seen = std::collections::BTreeSet::new();
    for (change, expected) in cases {
        let label = attached(change);
        assert_eq!(label, expected);
        assert!(seen.insert(label), "every state reads differently");
    }
    let lost = TerminalShown { phase: SessionPhase::Lost, info: None, refused_inputs: 2 };
    assert_eq!(
        session_label(&lost),
        "Session: lost (the daemon no longer has it); start a new one; 2 inputs not typed"
    );
    let reconnecting =
        TerminalShown { phase: SessionPhase::Reconnecting, info: None, refused_inputs: 0 };
    assert_eq!(session_label(&reconnecting), "Session: reconnecting");
    // An access-denied fallback is said even when verification says something else.
    let both = attached(|i| {
        i.verification = Wire::Known(V::Pending);
        i.plain_reason = Wire::Known(Plain::AccessDenied);
    });
    assert!(both.ends_with(ACCESS_DENIED_NOTICE), "{both}");
}

// --- the whole window ------------------------------------------------------------------------------

#[gpui::test]
fn the_window_creates_a_session_shows_it_and_subscribes(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);

    let calls = daemon.calls();
    assert_eq!(calls[..2], [Call::Connect, Call::SessionSubscribe]);
    assert!(matches!(calls[2], Call::Create { cols: 120, rows: 30, .. }), "{calls:?}");
    // The view sized itself and subscribed to the session's document.
    let (cols, rows) = *daemon.resizes().last().expect("the pane's size was sent");
    assert!(cols > 20 && rows > 5, "{cols}x{rows}");
    let subscribes = daemon.subscribes();
    assert_eq!(subscribes.len(), 1, "{subscribes:#?}");
    assert_eq!(subscribes[0].document_id, daemon.session().document.unwrap().to_bytes().to_vec());
    assert_eq!(
        session_text(window, &cx),
        "Session: running; shell integration unverified (waiting for the shell)"
    );
    assert!(!shown(window, &cx).offer_new_session);
    assert!(cx.debug_bounds(a11y_id::SESSION).is_some(), "the pane is painted");
    assert!(cx.debug_bounds(a11y_id::SESSION_STATUS).is_some());
    assert_eq!(cx.debug_bounds(a11y_id::NEW_SESSION), None);
    // Review finding 2: the toy is followed but not drawn above the terminal.
    assert_eq!(cx.debug_bounds(a11y_id::TOY), None);
    assert_eq!(shown(window, &cx).toy, "Toy resource: value 0, sequence 0");
}

/// Required: ordered delivery to the view.
#[gpui::test]
fn deltas_rows_and_window_answers_reach_the_view_in_the_daemons_order(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, cx) = open(cx, &daemon);
    daemon.open_block(&["first"]);
    daemon.open_block(&["second", "third"]);
    cx.run_until_parked();
    let view = view(window, &cx);
    let (seq, rejected) = view.read_with(&cx, |view, _| {
        (view.document().last_seq(), view.document().stats().rejected_messages)
    });
    assert_eq!((seq, rejected), (2, 0), "applied in order, nothing refused");
    let rows = rows_of(window, &cx);
    for text in ["first", "second", "third"] {
        assert!(rows.iter().any(|row| row == text), "{text} in {rows:?}");
    }

    // A window answer goes to the model with its request: one it never asked for is ignored
    // there, which only the model can tell.
    let before = view.read_with(&cx, |view, _| view.document().stats().ignored_window_responses);
    let request = pb::DocumentSetWindowRequest {
        document_id: daemon.session().document.unwrap().to_bytes().to_vec(),
        window: None,
        cols: 7,
    };
    daemon.send(&LinkEvent::Stream(StreamItem::Window { request, response: Default::default() }));
    cx.run_until_parked();
    let after = view.read_with(&cx, |view, _| view.document().stats().ignored_window_responses);
    assert_eq!(after, before + 1);
}

/// Required: input order, keys, and resend after reconnect.
#[gpui::test]
fn typed_input_is_sent_in_order_and_resent_after_a_reconnect_with_the_same_keys(
    cx: &mut TestAppContext,
) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);
    daemon.lock().hold_inputs = true;
    cx.simulate_keystrokes("e c h o");
    cx.run_until_parked();
    let sent = daemon.inputs();
    let typed: Vec<u8> = sent.iter().flat_map(|(_, bytes)| bytes.clone()).collect();
    assert_eq!(typed, b"echo");
    let keys: Vec<OperationId> = sent.iter().map(|(key, _)| *key).collect();

    // The connection is lost before any answer; the same daemon is back at once.
    daemon.close_links("the daemon closed the connection");
    cx.run_until_parked();
    let again: Vec<(OperationId, Vec<u8>)> = daemon.inputs()[sent.len()..].to_vec();
    assert_eq!(again, sent, "every unanswered input again, in order, with its key");
    assert_eq!(session_text(window, &cx).split(';').next(), Some("Session: running"));

    // The daemon answers: each input was typed once.
    daemon.release_inputs();
    cx.run_until_parked();
    assert_eq!(daemon.typed(), b"echo");
    assert_eq!(keys.len(), 4, "one key per keystroke");
    assert_eq!(daemon.creates().len(), 1, "the session was attached again, not created");
}

/// Required: resize replay; and the view resubscribes after the reset.
#[gpui::test]
fn the_same_daemon_resumes_the_session_with_its_size(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, cx) = open(cx, &daemon);
    daemon.open_block(&["before"]);
    cx.run_until_parked();
    cx.simulate_resize(gpui::size(gpui::px(700.), gpui::px(420.)));
    cx.run_until_parked();
    let size = *daemon.resizes().last().unwrap();
    let resizes = daemon.resizes().len();

    daemon.close_links("the daemon closed the connection");
    daemon.open_block(&["while away"]);
    cx.run_until_parked();
    // No new frame of the view was needed for the size: the worker sent it again.
    assert_eq!(daemon.resizes().len(), resizes + 1);
    assert_eq!(*daemon.resizes().last().unwrap(), size);
    let subscribes = daemon.subscribes();
    assert_eq!(subscribes.len(), 2, "the view subscribed again after the reset");
    assert_eq!(subscribes[1].last_seq, 1, "from the last delta it applied");
    let rows = rows_of(window, &cx);
    assert!(rows.iter().any(|row| row == "while away"), "{rows:?}");
    assert_eq!(daemon.creates().len(), 1);
}

/// Required: `Modes` applied before later input.
#[gpui::test]
fn modes_reach_the_view_before_later_input(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (_window, mut cx) = open(cx, &daemon);
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(daemon.inputs().last().unwrap().1, b"\x1b[A");

    daemon.change_session(|info| {
        info.modes = Some(pb::TerminalModes { app_cursor: true, ..Default::default() });
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(daemon.inputs().last().unwrap().1, b"\x1bOA", "encoded with the new modes");
}

/// Required: reconnect with a new daemon instance: the session is lost, a new one is offered.
#[gpui::test]
fn a_new_daemon_shows_the_session_as_lost_and_offers_a_new_one(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let old_document = daemon.session().document.unwrap();

    daemon.restart();
    cx.run_until_parked();
    assert_eq!(daemon.creates().len(), 1, "nothing was created behind the user's back");
    assert!(session_text(window, &cx).starts_with("Session: lost"));
    assert!(shown(window, &cx).offer_new_session);
    assert!(cx.debug_bounds(a11y_id::NEW_SESSION).is_some(), "the offer is a button");
    // Typing into the lost session is refused visibly.
    cx.simulate_keystrokes("x");
    cx.run_until_parked();
    assert!(
        session_text(window, &cx).ends_with("1 input not typed"),
        "{}",
        session_text(window, &cx)
    );

    // The user accepts the offer.
    window.update(&mut cx, |root, _, cx| root.start_new_session(cx)).unwrap();
    cx.run_until_parked();
    assert_eq!(daemon.creates().len(), 2);
    let new_document = daemon.session().document.unwrap();
    assert_ne!(new_document, old_document);
    let shown_document = view(window, &cx).read_with(&cx, |view, _| view.document().document());
    assert_eq!(shown_document, new_document, "the window shows the new session");
    assert!(!shown(window, &cx).offer_new_session);
}

/// Review finding 4: "start a new session" is not lost to a full queue.
#[gpui::test]
fn a_new_session_asked_for_while_the_queue_is_full_is_started(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let document = daemon.session().document.unwrap();
    daemon.restart();
    cx.run_until_parked();
    assert!(shown(window, &cx).offer_new_session);

    // The daemon goes away; while the worker waits to connect, nothing drains the queue.
    daemon.lock().accept = false;
    daemon.close_links("the daemon closed the connection");
    cx.run_until_parked();
    let connection = window.read_with(&cx, |root, _| root.connection().cloned()).unwrap().unwrap();
    let mut transport = connection.read_with(&cx, |connection, _| connection.transport(document));
    for _ in 0..COMMAND_QUEUE {
        transport.send(SessionRequest::Resize { cols: 90, rows: 20 });
    }
    window.update(&mut cx, |root, _, cx| root.start_new_session(cx)).unwrap();
    drop(transport);

    daemon.lock().accept = true;
    pass(&cx, RECONNECT_DELAY_CAP);
    assert_eq!(daemon.creates().len(), 2, "the request was kept and carried out");
    assert!(!shown(window, &cx).offer_new_session);
}

/// Required: closing the window sends no terminate; the session carries on (spec §4.5).
#[gpui::test]
fn closing_the_window_detaches_and_ends_nothing(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (_window, mut cx) = open(cx, &daemon);
    let before = daemon.calls().len();
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    pass(&cx, Duration::from_secs(60));

    assert_eq!(daemon.live_links(), 0, "the connection was closed");
    let after: Vec<Call> = daemon.calls()[before..].to_vec();
    assert!(
        after.iter().all(|call| matches!(call, Call::Unsubscribe(_))),
        "nothing but the end of a subscription was asked for: {after:?}"
    );
    // The seam has no request that ends a session; the session is still running.
    assert_eq!(daemon.session().state, Wire::Known(pb::SessionState::Running));
    assert_eq!(daemon.connects(), 1, "nobody came back");
}

/// The view gives up (two refused deltas): the worker connects again, on the backoff
/// schedule, and the view subscribes again.
#[gpui::test]
fn a_view_that_gives_up_gets_a_new_connection(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (_window, cx) = open(cx, &daemon);
    // Deltas whose block id is not an id are refused whole.
    let broken = || vec![op(Op::BlockRemoved(vec![1, 2, 3]))];
    daemon.delta(broken());
    cx.run_until_parked();
    daemon.delta(broken());
    cx.run_until_parked();
    pass(&cx, Duration::from_secs(1));
    assert_eq!(daemon.connects(), 2, "one new connection");
    let calls = daemon.calls();
    let reconnected = calls.iter().rposition(|call| *call == Call::Connect).unwrap();
    assert!(
        calls[reconnected..]
            .iter()
            .any(|call| matches!(call, Call::Document(Request::Subscribe(_)))),
        "the view subscribed again on the new connection: {calls:?}"
    );
    // Nothing more happens by itself: no loop of reconnects.
    pass(&cx, Duration::from_secs(30));
    assert_eq!(daemon.connects(), 2);
}

/// The status line of a session that changes, rendered: state, integration and flags.
#[gpui::test]
fn the_rendered_status_line_follows_the_session(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, cx) = open(cx, &daemon);
    daemon.change_session(|info| {
        info.verification = Wire::Known(pb::SessionVerification::Verified);
        info.memory_limited = true;
    });
    cx.run_until_parked();
    assert_eq!(
        session_text(window, &cx),
        "Session: running; shell integration verified; memory limit reached, output paused"
    );
    daemon.change_session(|info| {
        info.state = Wire::Known(pb::SessionState::Exited);
        info.exit = Some(ExitStatus::Code(0));
        info.memory_limited = false;
        info.verification = Wire::Known(pb::SessionVerification::Ended);
    });
    cx.run_until_parked();
    assert_eq!(
        session_text(window, &cx),
        "Session: exited with code 0; shell integration ended with the shell"
    );
    assert!(shown(window, &cx).offer_new_session, "an ended session can be replaced");
}

/// A rerun is typed at the prompt and never submitted (spec §4.6).
#[gpui::test]
fn a_rerun_types_the_command_without_submitting_it(cx: &mut TestAppContext) {
    let daemon = FakeDaemon::new();
    let (window, mut cx) = open(cx, &daemon);
    let id = BlockId::new();
    let info = pb::BlockInfo {
        block_id: id.to_bytes().to_vec(),
        kind: "console.command".to_owned(),
        schema_version: 1,
        trust: pb::Trust::Unverified as i32,
        lifecycle: pb::BlockLifecycle::Finished as i32,
        revision: 1,
        command: Some(pb::CommandMeta {
            command: Some("make test".to_owned()),
            exit_code: Some(0),
            ..Default::default()
        }),
        ..Default::default()
    };
    daemon.delta(vec![op(Op::BlockOpened(pb::BlockOpened {
        block: Some(info),
        after_block: Vec::new(),
    }))]);
    cx.run_until_parked();
    let document = daemon.session().document.unwrap();
    let connection = window.read_with(&cx, |root, _| root.connection().cloned()).unwrap().unwrap();
    connection.update(&mut cx, |connection, _| {
        connection.ui.actions.borrow_mut().push_back((document, id, BlockAction::Rerun));
        connection.ui.wake();
    });
    cx.run_until_parked();
    let typed: Vec<u8> = daemon.inputs().into_iter().flat_map(|(_, bytes)| bytes).collect();
    assert_eq!(typed, b"make test", "typed as it is, without a line end");

    // Copying says so, and the notice goes away by itself (review finding 5).
    connection.update(&mut cx, |connection, _| {
        connection.ui.actions.borrow_mut().push_back((document, id, BlockAction::CopyCommand));
        connection.ui.wake();
    });
    cx.run_until_parked();
    assert!(
        session_text(window, &cx).ends_with("; command copied"),
        "{}",
        session_text(window, &cx)
    );
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("make test"));
    pass(&cx, crate::root::NOTICE_TIME);
    assert!(!session_text(window, &cx).contains("copied"), "{}", session_text(window, &cx));
}
