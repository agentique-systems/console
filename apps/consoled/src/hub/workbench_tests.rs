//! The hub with a notebook and a store thread, without hosts or transports: a surface deletion
//! that waits for its kernel is answered once it is durable, with its operation ID (spec §3.10,
//! §7.5, ADR-112).

use std::path::PathBuf;
use std::thread::JoinHandle;

use console_domain::env::ExecEnv;
use console_domain::ids::{KernelSessionId, ProfileId, SurfaceId};
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec, Profile, TerminalSize};
use console_domain::time::Timestamp;
use console_domain::workspace::LayoutNode;
use console_protocol::client::{self, OperationId};
use console_protocol::common::handshake::DaemonInstanceId;
use console_protocol::common::{WireId, pb as common_pb};
use console_protocol::host::{self, HostCommand, HostEvent, HostStatus};
use console_protocol::{Channel, ProtocolVersion};
use console_store::Store;
use tokio::sync::mpsc;

use super::super::{ClientLink, Core, Identity, Limits};
use super::*;
use crate::hosts::{DaemonIdentity, HostContext};
use crate::notebook::{HostRequest, Notebook, Tunables};
use crate::storage::{self, Done, StoreHandle};

const HOST: ProtocolVersion = host::CURRENT;

struct Fixture {
    _dir: tempfile::TempDir,
    hub: Hub,
    store: StoreHandle,
    reports: mpsc::UnboundedReceiver<Done>,
    orders: mpsc::UnboundedReceiver<Order>,
    thread: JoinHandle<()>,
    conn: ConnId,
    link: ClientLink,
    next_request: u64,
    profile: ProfileId,
}

impl Fixture {
    /// A hub over a store that holds one Raw-level profile, and one connected client.
    fn new() -> Fixture {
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
        let (notebook, live) = Notebook::load(&store, Tunables::default()).unwrap();
        assert!(live.is_empty());
        let (handle, reports, thread) = storage::start(store).unwrap();
        let (sender, orders) = mpsc::unbounded_channel();
        let context = HostContext {
            identity: DaemonIdentity::new("9.9.9", Channel::dev()),
            program: PathBuf::from("console-host"),
            channel: Channel::dev(),
            registry_dir: dir.path().join("registry"),
            log_dir: dir.path().join("logs"),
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
        Fixture {
            _dir: dir,
            hub,
            store: handle,
            reports,
            orders,
            thread,
            conn,
            link,
            next_request: 1,
            profile: profile.id,
        }
    }

    /// Carries out everything the store thread has done: after a read queued behind it, every
    /// report of what came before is in the channel.
    async fn settle(&mut self) {
        self.store.read(|_| ()).await.unwrap();
        while let Ok(report) = self.reports.try_recv() {
            match report {
                Done::Effects(effects) => self.hub.execute(effects),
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
}

/// The host task the hub ordered for a new kernel session: its request channel.
fn host_task(
    orders: &mut mpsc::UnboundedReceiver<Order>,
) -> (KernelSessionId, mpsc::UnboundedReceiver<HostRequest>) {
    loop {
        match orders.try_recv().expect("a host task was ordered") {
            Order::Host { kernel, requests, .. } => return (kernel, requests),
            Order::Wake(_) | Order::StopAt(_) => {}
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

/// What [`shown_and_running`] made: a surface shown in a view of a workspace, with a running
/// kernel whose host is connected.
struct Running {
    surface: common_pb::Surface,
    workspace: common_pb::Workspace,
    view: common_pb::View,
    kernel: KernelSessionId,
    requests: mpsc::UnboundedReceiver<HostRequest>,
}

async fn shown_and_running(fx: &mut Fixture) -> Running {
    let create = Request::CreateSurface(pb::CreateSurface {
        profile: fx.profile.to_wire(),
        title: "Shell".into(),
    });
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
    Running { surface, workspace, view, kernel, requests }
}

/// Spec §3.10 "Delete surface", §7.5: the deletion of a surface whose kernel is named waits for
/// the kernel's end and its host task; then it is answered `done`, in one transaction with its
/// operation ID, and a repeat of it gets the same answer.
#[tokio::test]
async fn a_deletion_that_waits_for_its_kernel_is_answered_once_it_is_durable() {
    let mut fx = Fixture::new();
    let Running { surface, workspace, view, kernel, mut requests } =
        shown_and_running(&mut fx).await;

    // Named: the kernel is ended; the answer waits.
    let operation = OperationId::new();
    let delete = Request::DeleteSurface(pb::DeleteSurface {
        surface: surface.id.clone(),
        expected_revision: surface.revision + 1,
        end_kernel: kernel.to_wire(),
    });
    let first = fx.send(delete.clone(), Some(operation)).await;
    assert!(fx.link.frames.try_recv().is_err(), "no answer while the kernel lives");
    assert_eq!(commands(&mut requests), [HostCommand::Terminate]);
    // The kernel ends; its host task is not over yet.
    let exit = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(5) };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_event(kernel, 1, exit, 0, permit);
    fx.settle().await;
    assert!(fx.link.frames.try_recv().is_err(), "no answer while the host task runs");
    // A repeat while it waits waits too.
    let repeat = fx.send(delete.clone(), Some(operation)).await;
    assert!(fx.link.frames.try_recv().is_err());

    // The host task ends: the serving tick is asked for at once, and deletes the surface.
    fx.hub.host_closed(kernel);
    fx.hub.host_task_ended(kernel);
    let woken = std::iter::from_fn(|| fx.orders.try_recv().ok())
        .any(|order| matches!(order, Order::Wake(at) if at <= tokio::time::Instant::now()));
    assert!(woken, "the tick is asked for now");
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.serving_tick(Some(permit));
    fx.settle().await;
    let mut answered = Vec::new();
    while let Ok(queued) = fx.link.frames.try_recv() {
        answered.push((queued.frame.request_id, queued.frame.body.unwrap()));
    }
    let done = Answer::Done(pb::Done {});
    assert_eq!(answered, [(first, done.clone()), (repeat, done.clone())]);

    // A repeat afterwards gets the first answer; the surface, its view's pane, and its kernel
    // record are gone from the store, and the operation ID is recorded there.
    let again = fx.send(delete, Some(operation)).await;
    assert_eq!(fx.answer(again), done);
    let list = Request::ListSurfaces(pb::ListSurfaces::default());
    assert!(matches!(fx.call(list).await, Answer::Surfaces(s) if s.surfaces.is_empty()));
    let workspace_id = workspace.id.clone();
    let (surfaces, kernels, views, operations) = fx
        .store
        .read(move |store| {
            let workspace = console_domain::ids::WorkspaceId::from_wire(&workspace_id).unwrap();
            (
                store.surfaces().unwrap(),
                store.kernel_sessions().unwrap(),
                store.views(workspace).unwrap(),
                store.operations(Timestamp(0)).unwrap(),
            )
        })
        .await
        .unwrap();
    assert!(surfaces.is_empty() && kernels.is_empty());
    assert_eq!(views.len(), 1);
    assert!(views[0].layout.is_none(), "the view lost the surface's pane");
    assert_eq!(views[0].revision, view.revision + 1);
    assert!(operations.iter().any(|record| record.id == operation.to_bytes()));

    drop(fx.hub);
    drop(fx.store);
    fx.thread.join().unwrap();
}

/// Spec §7.5 "Every request gets exactly one answer": a deletion whose kernel does not end within
/// `DELETION_WAIT` is answered `BUSY`; the deletion stays pending and is carried out once the
/// kernel has ended, with nobody left to answer.
#[tokio::test]
async fn a_deletion_whose_kernel_does_not_end_is_answered_busy_and_stays_pending() {
    let mut fx = Fixture::new();
    let Running { surface, kernel, .. } = shown_and_running(&mut fx).await;
    let surface_id = SurfaceId::from_wire(&surface.id).unwrap();
    let delete = Request::DeleteSurface(pb::DeleteSurface {
        surface: surface.id.clone(),
        expected_revision: surface.revision + 1,
        end_kernel: kernel.to_wire(),
    });
    let before = Now::current();
    let request_id = fx.send(delete, None).await;
    let after = Now::current();
    assert!(fx.link.frames.try_recv().is_err());

    // Before the limit nothing is due; at it the request is answered BUSY.
    let mut plan = Plan::default();
    let early = Now { mono: before.mono + DELETION_WAIT - Duration::from_millis(1), ..before };
    assert!(!fx.hub.workbench_due(&mut plan, early));
    let late = Now { mono: after.mono + DELETION_WAIT, ..after };
    assert!(fx.hub.workbench_due(&mut plan, late));
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.submit(plan, Some(permit));
    fx.settle().await;
    let Answer::Error(error) = fx.answer(request_id) else { panic!("an error") };
    assert_eq!(console_protocol::common::RemoteError::from(error).code, ErrorCode::Busy);
    assert!(fx.hub.core().unwrap().notebook().is_deleting(surface_id), "still pending");

    // The kernel ends and its host task is over: the surface goes, and nobody is answered.
    let exit = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(5) };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_event(kernel, 1, exit, 0, permit);
    fx.hub.host_closed(kernel);
    fx.hub.host_task_ended(kernel);
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.serving_tick(Some(permit));
    fx.settle().await;
    assert!(fx.link.frames.try_recv().is_err(), "the BUSY was the answer");
    let list = Request::ListSurfaces(pb::ListSurfaces::default());
    assert!(matches!(fx.call(list).await, Answer::Surfaces(s) if s.surfaces.is_empty()));

    drop(fx.hub);
    drop(fx.store);
    fx.thread.join().unwrap();
}
