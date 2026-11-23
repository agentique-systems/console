//! The hub with a notebook and a store thread, without hosts or transports: a surface deletion
//! is answered once it is durably pending, goes once its kernel has ended, also after a daemon
//! restart, and a `BUSY` answer is not remembered under its operation ID (spec §3.10, §7.5,
//! ADR-112).

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use console_domain::env::ExecEnv;
use console_domain::ids::{KernelSessionId, ProfileId, SurfaceId, WorkspaceId};
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec, Profile, TerminalSize};
use console_domain::time::Timestamp;
use console_domain::workspace::LayoutNode;
use console_protocol::client::{self, OperationId, OperationKey, SequencedId, StreamId, pb};
use console_protocol::common::handshake::DaemonInstanceId;
use console_protocol::common::{ErrorCode, RemoteError, WireId, pb as common_pb};
use console_protocol::host::{self, HostCommand, HostEvent, HostStatus};
use console_protocol::{Channel, ProtocolVersion};
use console_store::{KernelSessionRecord, Store};
use tokio::sync::mpsc;

use super::super::{ClientLink, ConnId, Core, Identity, Limits, Next};
use super::*;
use crate::hosts::{DaemonIdentity, HostContext};
use crate::notebook::{HostRequest, Notebook, Tunables};
use crate::ops::{Answer, Request};
use crate::storage::{self, Done, StoreHandle};

// The newest host protocol a daemon of this build negotiates (`host::DAEMON_SUPPORTED`).
const HOST: ProtocolVersion = host::V1_2;

struct Fixture {
    hub: Hub,
    store: StoreHandle,
    reports: mpsc::UnboundedReceiver<Done>,
    orders: mpsc::UnboundedReceiver<Order>,
    thread: JoinHandle<()>,
    conn: ConnId,
    link: ClientLink,
    next_request: u64,
    /// Kernel sessions the store records as live when the hub started.
    live: Vec<KernelSessionRecord>,
}

/// A store that holds one Raw-level profile.
fn seeded() -> (tempfile::TempDir, ProfileId) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Raw,
    };
    let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
    let mut txn = store.begin().unwrap();
    txn.put_profile(&profile).unwrap();
    txn.commit().unwrap();
    (dir, profile.id)
}

impl Fixture {
    /// A hub over the store in `dir`, as a daemon starts (spec §10.4), and one connected client.
    fn open(dir: &Path) -> Fixture {
        let store = Store::open(&dir.join("store")).expect("the store opens");
        let (notebook, live) = Notebook::load(&store, Tunables::default()).unwrap();
        let (handle, reports, thread) = storage::start(store).unwrap();
        let (sender, orders) = mpsc::unbounded_channel();
        let context = HostContext {
            identity: DaemonIdentity::new("9.9.9", Channel::dev()),
            program: PathBuf::from("console-host"),
            channel: Channel::dev(),
            registry_dir: dir.join("registry"),
            log_dir: dir.join("logs"),
        };
        let core = Core::new(notebook, handle.clone(), context, sender);
        let identity = Identity {
            version: "9.9.9".into(),
            channel: Channel::dev(),
            pid: 1,
            instance: DaemonInstanceId::from_bytes([3; 16]),
        };
        let (mut hub, _signals) = Hub::with_core(identity, Limits::default(), None, core);
        let conn = hub.connection_opened().unwrap();
        let link = hub.client_joined(conn, client::CURRENT);
        Fixture { hub, store: handle, reports, orders, thread, conn, link, next_request: 1, live }
    }

    /// Carries out everything the store thread has done: after a read queued behind it, every
    /// report of what came before is in the channel.
    async fn settle(&mut self) {
        self.store.read(|_| ()).await.unwrap();
        while let Ok(report) = self.reports.try_recv() {
            match report {
                Done::Effects(effects) => self.hub.execute(effects),
                // No budget is reached by these tests' output.
                Done::Pruned(_) | Done::AssetsLost(_) => {}
                Done::Failed(why) => panic!("the store failed: {why}"),
            }
        }
    }

    /// Sends a request with `operation` (a fresh one for a mutating request when `None`) and
    /// returns its request ID once the store has done what it planned.
    async fn send(&mut self, body: Request, operation: Option<OperationId>) -> u64 {
        let request_id = self.next_request;
        self.next_request += 1;
        let operation = operation.or_else(|| client::is_mutating(&body).then(OperationId::new));
        let operation_id = operation.map(|id| id.to_bytes().to_vec()).unwrap_or_default();
        let frame = pb::ClientMessage { request_id, operation_id, body: Some(body) };
        let permit = self.store.reserve().await.unwrap();
        assert_eq!(self.hub.handle(self.conn, frame, Some(permit)), Next::Continue);
        self.settle().await;
        request_id
    }

    /// The answer to `request_id`, which must have come, and must be the only frame queued.
    fn answer(&mut self, request_id: u64) -> Answer {
        let frame = self.link.frames.try_recv().expect("an answer is queued").frame;
        assert_eq!(frame.request_id, request_id);
        assert!(self.link.frames.try_recv().is_err(), "exactly one answer");
        frame.body.expect("an answer has a body")
    }

    async fn call(&mut self, body: Request) -> Answer {
        let request_id = self.send(body, None).await;
        self.answer(request_id)
    }

    async fn call_with(&mut self, body: Request, operation: OperationId) -> Answer {
        let request_id = self.send(body, Some(operation)).await;
        self.answer(request_id)
    }

    /// Sends a request under a sequenced ID (client 2.1) and returns its answer.
    async fn call_sequenced(&mut self, body: Request, id: SequencedId) -> Answer {
        let request_id = self.next_request;
        self.next_request += 1;
        let operation_id = OperationKey::Sequenced(id).to_wire();
        let frame = pb::ClientMessage { request_id, operation_id, body: Some(body) };
        let permit = self.store.reserve().await.unwrap();
        assert_eq!(self.hub.handle(self.conn, frame, Some(permit)), Next::Continue);
        self.settle().await;
        self.answer(request_id)
    }

    /// The tick the workbench asked for, now (`Hub::serving_tick`, as the executor runs it).
    async fn tick(&mut self) {
        let permit = self.store.reserve().await.unwrap();
        self.hub.serving_tick(Some(permit));
        self.settle().await;
    }

    /// Whether a tick was asked for by now.
    fn woken(&mut self) -> bool {
        let now = tokio::time::Instant::now();
        std::iter::from_fn(|| self.orders.try_recv().ok())
            .any(|order| matches!(order, Order::Wake(at) if at <= now))
    }

    /// Stops the store thread, as a daemon that ends.
    fn close(self) {
        drop(self.hub);
        drop(self.store);
        self.thread.join().unwrap();
    }
}

/// The host task the hub ordered for a new kernel session: its request channel.
fn host_task(
    orders: &mut mpsc::UnboundedReceiver<Order>,
) -> (KernelSessionId, mpsc::UnboundedReceiver<HostRequest>) {
    loop {
        match orders.try_recv().expect("a host task was ordered") {
            Order::Host { kernel, requests, .. } => return (kernel, requests),
            Order::Wake(_) | Order::StopAt(_) | Order::DetectProfiles(_) => {}
        }
    }
}

fn commands(requests: &mut mpsc::UnboundedReceiver<HostRequest>) -> Vec<HostCommand> {
    let mut commands = Vec::new();
    while let Ok(request) = requests.try_recv() {
        if let HostRequest::Command(command) = request {
            commands.push(command);
        }
    }
    commands
}

/// A surface shown in a view of a workspace, with a running kernel whose host is connected.
struct Running {
    surface: common_pb::Surface,
    workspace: common_pb::Workspace,
    view: common_pb::View,
    kernel: KernelSessionId,
    requests: mpsc::UnboundedReceiver<HostRequest>,
}

async fn shown_and_running(fx: &mut Fixture, profile: ProfileId) -> Running {
    let create =
        Request::CreateSurface(pb::CreateSurface { profile: profile.to_wire(), title: "S".into() });
    let Answer::Surface(surface) = fx.call(create).await else { panic!("a surface") };
    let surface_id = SurfaceId::from_wire(&surface.id).unwrap();
    let workspace =
        Request::CreateWorkspace(pb::CreateWorkspace { name: "W".into(), roots: vec![] });
    let Answer::Workspace(workspace) = fx.call(workspace).await else { panic!("a workspace") };
    let layout = LayoutNode::single(console_domain::workspace::Pane::new(surface_id));
    let view = Request::CreateView(pb::CreateView {
        workspace: workspace.id.clone(),
        name: "Main".into(),
        layout: Some((&layout).into()),
    });
    let Answer::View(view) = fx.call(view).await else { panic!("a view") };

    let start = Request::StartKernel(pb::StartKernel {
        surface: surface.id.clone(),
        size: Some(common_pb::TerminalSize { cols: 80, rows: 24 }),
        cwd: None,
    });
    let Answer::KernelSession(_) = fx.call(start).await else { panic!("a kernel session") };
    let (kernel, mut requests) = host_task(&mut fx.orders);
    let status = HostStatus {
        kernel_session: kernel,
        launched: false,
        next_seq: 1,
        size: TerminalSize::new(80, 24).unwrap(),
        run: None,
        last_input_seq: 0,
    };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_connected(kernel, &status, HOST, permit);
    fx.settle().await;
    assert!(matches!(commands(&mut requests)[..], [HostCommand::Launch { .. }]));
    // Started and bound: the surface is at its next revision.
    let surface = common_pb::Surface { revision: surface.revision + 1, ..surface };
    Running { surface, workspace, view, kernel, requests }
}

fn delete(running: &Running, end: Option<KernelSessionId>) -> Request {
    Request::DeleteSurface(pb::DeleteSurface {
        surface: running.surface.id.clone(),
        expected_revision: running.surface.revision,
        end_kernel: end.map(|kernel| kernel.to_wire()).unwrap_or_default(),
    })
}

/// What the store holds of the surfaces, the marks, the views of `workspace`, and the operation
/// IDs.
type Stored = (Vec<SurfaceId>, Vec<SurfaceId>, Vec<console_domain::workspace::View>, Vec<[u8; 16]>);

async fn stored(fx: &Fixture, workspace: &[u8]) -> Stored {
    let workspace = WorkspaceId::from_wire(workspace).unwrap();
    fx.store
        .read(move |store| {
            (
                store.surfaces().unwrap().into_iter().map(|s| s.id).collect(),
                store.deleting_surfaces().unwrap(),
                store.views(workspace).unwrap(),
                store.operations(Timestamp(0)).unwrap().into_iter().map(|r| r.id).collect(),
            )
        })
        .await
        .unwrap()
}

/// The kernel exits; its host closes the connection and its task ends.
async fn exits(fx: &mut Fixture, kernel: KernelSessionId) {
    let exit = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(5) };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_event(kernel, 1, exit, 0, permit);
    fx.settle().await;
    fx.hub.host_closed(kernel);
    fx.hub.host_task_ended(kernel);
}

/// Spec §3.10 "Delete surface", §7.5: with its live kernel named, the deletion is answered
/// `done` once it is durably pending (the kernel's end, the surface's panes gone, its mark, and
/// the operation ID in one commit); the surface goes at the tick after its kernel has ended and
/// its host task is over; a repeat gets the first answer.
#[tokio::test]
async fn a_deletion_is_answered_once_durably_pending_and_carried_out_after_the_kernel() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let mut running = shown_and_running(&mut fx, profile).await;
    let surface = SurfaceId::from_wire(&running.surface.id).unwrap();
    let operation = OperationId::new();
    let request = delete(&running, Some(running.kernel));
    assert_eq!(fx.call_with(request.clone(), operation).await, Answer::Done(pb::Done {}));
    assert_eq!(commands(&mut running.requests), [HostCommand::Terminate]);
    let (surfaces, marks, views, operations) = stored(&fx, &running.workspace.id).await;
    assert_eq!((surfaces, marks), (vec![surface], vec![surface]), "durably pending");
    assert!(views[0].layout.is_none() && views[0].revision == running.view.revision + 1);
    assert!(operations.contains(&operation.to_bytes()));
    // Repeated: the first answer.
    assert_eq!(fx.call_with(request, operation).await, Answer::Done(pb::Done {}));

    exits(&mut fx, running.kernel).await;
    assert!(fx.woken(), "the tick is asked for now");
    fx.tick().await;
    let (surfaces, marks, ..) = stored(&fx, &running.workspace.id).await;
    assert!(surfaces.is_empty() && marks.is_empty());
    assert!(fx.link.frames.try_recv().is_err(), "nobody waits for an answer");
    fx.close();
}

/// A deletion pending when the daemon stops (its kernel still ending) is carried out by the next
/// daemon once that kernel is over: here its host is gone, so it is lost at the start.
#[tokio::test]
async fn a_pending_deletion_survives_a_daemon_restart() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let surface = SurfaceId::from_wire(&running.surface.id).unwrap();
    let request = delete(&running, Some(running.kernel));
    assert_eq!(fx.call(request).await, Answer::Done(pb::Done {}));
    fx.close();

    let mut fx = Fixture::open(dir.path());
    assert!(fx.hub.core().unwrap().notebook().is_deleting(surface), "resumed from the store");
    let record = fx.live.pop().expect("the kernel is recorded as ending");
    assert_eq!(record.info.id, running.kernel);
    assert!(fx.hub.core().unwrap().notebook().ready_deletions().is_empty(), "it waits");
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.lost_at_start(record, None, permit);
    fx.settle().await;
    assert!(fx.woken());
    fx.tick().await;
    let (surfaces, marks, ..) = stored(&fx, &running.workspace.id).await;
    assert!(surfaces.is_empty() && marks.is_empty(), "{surfaces:?} {marks:?}");
    fx.close();
}

/// Spec §7.5: a `BUSY` answer says only that the state did not allow the request then; a repeat
/// with the same operation ID is carried out once it does (here, with the kernel named).
#[tokio::test]
async fn a_busy_answer_is_not_remembered_under_its_operation_id() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let operation = OperationId::new();
    let Answer::Error(error) = fx.call_with(delete(&running, None), operation).await else {
        panic!("refused while its kernel is live")
    };
    assert_eq!(RemoteError::from(error).code, ErrorCode::Busy);
    let named = delete(&running, Some(running.kernel));
    assert_eq!(fx.call_with(named, operation).await, Answer::Done(pb::Done {}));
    fx.close();
}

/// Spec §7.5 (client 2.1): a sequenced ID is remembered whatever its answer, `BUSY` too, so the
/// next counter of its stream is carried out instead of being refused as a skip (input after
/// input refused because its run had ended is never lost).
#[tokio::test]
async fn a_busy_answer_under_a_sequenced_id_moves_its_stream_on() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let views = fx.call(Request::ListViews(pb::ListViews {
        workspace: running.workspace.id.clone(),
        after: Vec::new(),
        limit: 0,
    }));
    let Answer::Views(views) = views.await else { panic!("views") };
    let layout = views.views[0].layout.clone().expect("a pane");
    let Some(common_pb::layout_node::Node::Pane(pane)) = layout.node else { panic!("one pane") };
    let state = || {
        Request::SetPaneState(pb::SetPaneState {
            view: running.view.id.clone(),
            pane: pane.id.clone(),
            scroll: None,
            follow: true,
            draft: None,
        })
    };
    let stream = StreamId::new();
    // Counter 1 is carried out, so the stream is known and a skip after it would be refused.
    let first = fx.call_sequenced(state(), SequencedId { stream, counter: 1 }).await;
    assert_eq!(first, Answer::Done(pb::Done {}), "the stream's first request is carried out");
    let input = Request::Input(pb::Input {
        run: console_domain::ids::RunId::new().to_wire(),
        event: Some(common_pb::InputEvent {
            event: Some(common_pb::input_event::Event::Text("x".into())),
        }),
    });
    let Answer::Error(error) = fx.call_sequenced(input, SequencedId { stream, counter: 2 }).await
    else {
        panic!("input for a run that is not running is refused")
    };
    assert_eq!(RemoteError::from(error).code, ErrorCode::Busy);
    let next = fx.call_sequenced(state(), SequencedId { stream, counter: 3 }).await;
    assert_eq!(next, Answer::Done(pb::Done {}), "the counter after the BUSY one is carried out");
    fx.close();
}

fn restart(running: &Running) -> Request {
    Request::RestartKernel(pb::RestartKernel {
        surface: running.surface.id.clone(),
        size: Some(common_pb::TerminalSize { cols: 80, rows: 24 }),
    })
}

/// The kernel sessions the store holds, with their sizes.
async fn stored_kernels(fx: &Fixture) -> Vec<(KernelSessionId, TerminalSize)> {
    fx.store
        .read(|store| {
            store.kernel_sessions().unwrap().into_iter().map(|r| (r.info.id, r.info.size)).collect()
        })
        .await
        .unwrap()
}

/// Whether a host task was ordered for `kernel` by now.
fn host_ordered(orders: &mut mpsc::UnboundedReceiver<Order>, kernel: KernelSessionId) -> bool {
    std::iter::from_fn(|| orders.try_recv().ok())
        .any(|order| matches!(order, Order::Host { kernel: k, .. } if k == kernel))
}

/// Spec §3.10 "Restart kernel": a second restart while the first waits for the old kernel's
/// end is `BUSY`; the new session can be resized meanwhile, in memory only (it is not stored
/// yet), and is stored and started with that size once the old kernel has ended. The daemon
/// keeps serving throughout (a write for a session the store does not hold would stop it).
#[tokio::test]
async fn two_restarts_back_to_back_and_a_resize_of_the_waiting_session_keep_the_daemon_serving() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let mut running = shown_and_running(&mut fx, profile).await;
    let Answer::KernelSession(successor) = fx.call(restart(&running)).await else {
        panic!("the new kernel session")
    };
    let successor = KernelSessionId::from_wire(&successor.id).unwrap();
    assert_eq!(commands(&mut running.requests), [HostCommand::Terminate]);
    let Answer::Error(error) = fx.call(restart(&running)).await else { panic!("refused") };
    assert_eq!(RemoteError::from(error).code, ErrorCode::Busy);

    let resize = Request::Resize(pb::Resize {
        kernel_session: successor.to_wire(),
        size: Some(common_pb::TerminalSize { cols: 100, rows: 30 }),
        claim_authority: true,
    });
    assert!(matches!(fx.call(resize).await, Answer::Size(_)));
    tokio::time::sleep(crate::serving::RESIZE_DEBOUNCE * 2).await;
    fx.tick().await;
    assert_eq!(stored_kernels(&fx).await.len(), 1, "the new session is not stored yet");

    exits(&mut fx, running.kernel).await;
    assert!(host_ordered(&mut fx.orders, successor), "the new session starts");
    let stored = stored_kernels(&fx).await;
    let size = TerminalSize::new(100, 30).unwrap();
    assert!(stored.contains(&(successor, size)), "stored with its size: {stored:?}");
    let list = Request::ListSurfaces(pb::ListSurfaces::default());
    assert!(matches!(fx.call(list).await, Answer::Surfaces(s) if s.surfaces.len() == 1));
    fx.close();
}

/// Spec §3.10: ending the new session of a restart that waits drops it and calls the restart
/// off; the old kernel ends and nothing starts.
#[tokio::test]
async fn ending_a_restart_that_waits_calls_it_off() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let Answer::KernelSession(successor) = fx.call(restart(&running)).await else {
        panic!("the new kernel session")
    };
    let successor = KernelSessionId::from_wire(&successor.id).unwrap();
    let end = Request::EndKernel(pb::EndKernel { kernel_session: successor.to_wire() });
    assert_eq!(fx.call(end).await, Answer::Done(pb::Done {}));
    exits(&mut fx, running.kernel).await;
    assert!(!host_ordered(&mut fx.orders, successor), "nothing starts");
    let stored: Vec<KernelSessionId> = stored_kernels(&fx).await.into_iter().map(|k| k.0).collect();
    assert_eq!(stored, [running.kernel]);
    let list = Request::ListKernelSessions(pb::ListKernelSessions::default());
    assert!(
        matches!(fx.call(list).await, Answer::KernelSessions(k) if k.kernel_sessions.len() == 1)
    );
    fx.close();
}

/// Spec §3.10: deleting a surface while its restart waits, naming the new session: it stands
/// for the surface's kernel; the restart is called off and the surface goes once the old
/// kernel is over.
#[tokio::test]
async fn deleting_a_surface_while_its_restart_waits_goes_through() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let Answer::KernelSession(successor) = fx.call(restart(&running)).await else {
        panic!("the new kernel session")
    };
    let successor = KernelSessionId::from_wire(&successor.id).unwrap();
    let delete = Request::DeleteSurface(pb::DeleteSurface {
        surface: running.surface.id.clone(),
        expected_revision: running.surface.revision,
        end_kernel: successor.to_wire(),
    });
    assert_eq!(fx.call(delete).await, Answer::Done(pb::Done {}));
    exits(&mut fx, running.kernel).await;
    assert!(!host_ordered(&mut fx.orders, successor), "nothing starts");
    fx.tick().await;
    let (surfaces, marks, ..) = stored(&fx, &running.workspace.id).await;
    assert!(surfaces.is_empty() && marks.is_empty(), "{surfaces:?} {marks:?}");
    assert!(stored_kernels(&fx).await.is_empty());
    fx.close();
}

/// Spec §3.10: closing a view while its surface's restart waits, ending the new session: the
/// old kernel ends and the restart is called off, in one commit.
#[tokio::test]
async fn closing_a_view_while_a_restart_waits_ends_the_kernel_and_calls_the_restart_off() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let Answer::KernelSession(successor) = fx.call(restart(&running)).await else {
        panic!("the new kernel session")
    };
    let successor = KernelSessionId::from_wire(&successor.id).unwrap();
    let close = Request::CloseView(pb::CloseView {
        view: running.view.id.clone(),
        expected_revision: running.view.revision,
        end_kernels: vec![successor.to_wire()],
    });
    assert!(matches!(fx.call(close).await, Answer::View(v) if v.archived_at_ms.is_some()));
    exits(&mut fx, running.kernel).await;
    assert!(!host_ordered(&mut fx.orders, successor), "nothing starts");
    let stored: Vec<KernelSessionId> = stored_kernels(&fx).await.into_iter().map(|k| k.0).collect();
    assert_eq!(stored, [running.kernel]);
    fx.close();
}

/// Client protocol 2.3 through the hub.
#[path = "features_tests.rs"]
mod features;
