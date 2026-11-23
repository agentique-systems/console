//! The order of input against the work queued on the store thread (spec §4.6, §6.5, §1.5 M-08):
//! input to a kernel session waits behind the commands and input still queued for that session
//! (a `submit_run` waiting for its run's commit), and never behind work of other sessions; such
//! input needs no place in the store's queue at all.

use std::collections::HashMap;
use std::path::Path;

use console_domain::ids::{DocumentId, ProfileId, RunId, SurfaceId};
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelLevel, KernelState, LaunchSpec, Profile, TerminalSize};
use console_domain::workspace::Surface;
use console_protocol::client::{SequencedId, StreamId};
use console_protocol::common::pb as common_pb;
use console_protocol::host::{HostCommand, HostEvent, HostStatus};
use console_store::Store;
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::hosts::DaemonIdentity;
use crate::notebook::Tunables;
use crate::storage::{self, Done, Job};

fn identity() -> Identity {
    Identity {
        version: "9.9.9".into(),
        channel: Channel::dev(),
        pid: 4242,
        instance: DaemonInstanceId::from_bytes([7; 16]),
    }
}

fn context(dir: &Path) -> HostContext {
    HostContext {
        identity: DaemonIdentity::new("order-tests", Channel::dev()),
        program: dir.join("console-host"),
        channel: Channel::dev(),
        registry_dir: dir.join("registry"),
        log_dir: dir.join("logs"),
    }
}

/// A surface of a profile at `level`, with its document, in the notebook and in the store (the
/// daemon loads both from the store).
fn surface(
    notebook: &mut Notebook,
    store: &mut Store,
    level: KernelLevel,
) -> (SurfaceId, DocumentId) {
    let launch = LaunchSpec {
        env: console_domain::env::ExecEnv::Host,
        program: "kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level,
    };
    let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
    let surface = Surface::new(SurfaceId::new(), "Shell".into(), DocumentId::new(), profile.id)
        .expect("a valid surface");
    let mut txn = store.begin().expect("a transaction");
    txn.put_profile(&profile).expect("the profile is stored");
    txn.insert_surface(&surface).expect("the surface is stored");
    txn.commit().expect("committed");
    notebook.profiles.insert(profile.id, profile);
    let (id, document) = (surface.id, surface.document);
    notebook.documents.insert(document, console_domain::document::Document::new(document, id));
    notebook.surfaces.insert(id, surface);
    (id, document)
}

/// The hub with a notebook and a store thread, and what the test watches of it.
struct Fixture {
    _dir: tempfile::TempDir,
    hub: Hub,
    store: StoreHandle,
    reports: UnboundedReceiver<Done>,
    orders: UnboundedReceiver<Order>,
    /// The request channel of every host task the hub started.
    hosts: HashMap<KernelSessionId, UnboundedReceiver<HostRequest>>,
}

impl Fixture {
    /// Carries out what the store thread hands back, until a read queued behind its work finds
    /// nothing new: the condition is "the store is idle", not a quiet period, so a slow builder
    /// only makes it wait longer (bounded by a generous deadline). It keeps the request channels
    /// of the host tasks the hub starts meanwhile.
    async fn settle(&mut self) {
        loop {
            let barrier = self.store.read(|_| ());
            tokio::time::timeout(Duration::from_secs(30), barrier)
                .await
                .expect("the store answers within the deadline")
                .expect("the store thread runs");
            let mut any = false;
            while let Ok(done) = self.reports.try_recv() {
                any = true;
                match done {
                    Done::Effects(effects) => self.hub.execute(effects),
                    Done::Pruned(_) | Done::AssetsLost(_) => {}
                    Done::Failed(why) => panic!("the store failed: {why}"),
                }
            }
            if !any {
                break;
            }
        }
        while let Ok(order) = self.orders.try_recv() {
            if let Order::Host { kernel, requests, .. } = order {
                self.hosts.insert(kernel, requests);
            }
        }
    }

    async fn permit(&self) -> Permit {
        self.store.reserve().await.expect("the store thread runs")
    }

    /// Every request the host task of `kernel` got so far.
    fn sent(&mut self, kernel: KernelSessionId) -> Vec<HostRequest> {
        let requests = self.hosts.get_mut(&kernel).expect("a host task");
        let mut sent = Vec::new();
        while let Ok(request) = requests.try_recv() {
            sent.push(request);
        }
        sent
    }

    fn notebook(&mut self) -> &mut Notebook {
        &mut self.hub.core.as_mut().expect("a core").notebook
    }

    fn queued(&self, kernel: KernelSessionId) -> bool {
        self.hub.core.as_ref().expect("a core").host_order.contains_key(&kernel)
    }
}

/// A keystroke `x` for `run`, the `counter`-th request of `stream`, as a client sends it.
fn keystroke(request_id: u64, stream: StreamId, counter: u64, run: RunId) -> pb::ClientMessage {
    let key = OperationKey::Sequenced(SequencedId { stream, counter });
    let event = common_pb::InputEvent::from(&InputEvent::Text("x".into()));
    let input = pb::Input { run: run.to_wire(), event: Some(event) };
    pb::ClientMessage { request_id, operation_id: key.to_wire(), body: Some(Request::Input(input)) }
}

#[tokio::test]
async fn input_waits_only_behind_its_own_sessions_queued_requests() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
    let mut notebook = Notebook::new(Tunables::default());
    let (full, document) = surface(&mut notebook, &mut store, KernelLevel::Full);
    let (raw, _) = surface(&mut notebook, &mut store, KernelLevel::Raw);
    let (handle, reports, _thread) = storage::start(store).expect("the store thread starts");
    let (orders_to, orders) = mpsc::unbounded_channel();
    let core = Core::new(notebook, handle.clone(), context(dir.path()), orders_to);
    let (hub, _signals) = Hub::with_core(identity(), Limits::default(), None, core);
    let mut fx = Fixture { _dir: dir, hub, store: handle, reports, orders, hosts: HashMap::new() };
    let size = TerminalSize::new(80, 24).expect("a valid size");

    // A Full-level kernel K and a Raw-level kernel, started; their hosts connect, and K says
    // hello. The Raw-level kernel runs its one run.
    let mut kernels = Vec::new();
    for surface in [full, raw] {
        let (info, plan) =
            fx.notebook().start_kernel(surface, size, None, Now::current()).expect("started");
        let permit = fx.permit().await;
        fx.hub.submit(plan, Some(permit));
        kernels.push(info.id);
    }
    fx.settle().await;
    for kernel in kernels.clone() {
        let status = HostStatus {
            kernel_session: kernel,
            launched: false,
            next_seq: 1,
            size,
            run: None,
            last_input_seq: 0,
        };
        let permit = fx.permit().await;
        fx.hub.host_connected(kernel, &status, console_protocol::host::V1_2, permit);
    }
    fx.settle().await;
    let (k, other) = (kernels[0], kernels[1]);
    let hello = HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None };
    let permit = fx.permit().await;
    fx.hub.host_event(k, 1, hello, 0, permit);
    fx.settle().await;
    for kernel in [k, other] {
        fx.sent(kernel);
        assert!(!fx.queued(kernel), "nothing of {kernel} is queued");
    }
    let other_run = match fx.notebook().kernel(other).expect("live").session().state() {
        KernelState::Busy(run) => run,
        state => panic!("the Raw-level kernel is {state:?}"),
    };

    // The store thread is held by a read; a command for K is submitted behind it: its
    // `submit_run` waits for the commit of its run.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let permit = fx.permit().await;
    permit.send(Job {
        steps: vec![Step::Read(Box::new(move |_| {
            let _ = held.recv();
        }))],
    });
    let submit = Request::SubmitCommand(pb::SubmitCommand {
        document: document.to_bytes().to_vec(),
        text: "echo".into(),
    });
    let (answer, plan) =
        fx.notebook().serve(&submit, Now::current()).expect("served").expect("submitted");
    let pb::server_message::Body::Run(run) = answer else { panic!("expected a run: {answer:?}") };
    let run = RunId::from_bytes(&run.id).expect("a run ID");
    let permit = fx.permit().await;
    fx.hub.submit(plan, Some(permit));
    assert!(fx.queued(k), "K's submit_run is queued");
    assert!(!fx.queued(other));

    let conn = fx.hub.connection_opened().expect("below the connection limit");
    let mut link = fx.hub.client_joined(conn, client::CURRENT);
    let stream = StreamId::new();

    // Input to the other kernel needs no place in the store's queue, goes to its host at once,
    // and is answered at once.
    let frame = keystroke(1, stream, 1, other_run);
    assert!(!fx.hub.needs_store_slot(&frame));
    assert_eq!(fx.hub.handle(conn, frame, None), Next::Continue);
    let sent = fx.sent(other);
    assert!(matches!(&sent[..], [HostRequest::Input { run, .. }] if *run == other_run), "{sent:?}");
    let answer = link.frames.try_recv().expect("answered at once").frame;
    assert_eq!(answer.request_id, 1);

    // Input to K needs a place, and waits behind K's submit_run.
    let frame = keystroke(2, stream, 2, run);
    assert!(fx.hub.needs_store_slot(&frame));
    let permit = fx.permit().await;
    assert_eq!(fx.hub.handle(conn, frame, Some(permit)), Next::Continue);
    assert!(fx.sent(k).is_empty(), "nothing goes to K before its submit_run");
    assert!(link.frames.try_recv().is_err(), "answered after the work queued before it");

    // Released: the submit_run, then the input, then the answer.
    release.send(()).expect("the read waits");
    fx.settle().await;
    let order: Vec<&str> = fx
        .sent(k)
        .iter()
        .filter_map(|request| match request {
            HostRequest::Command(HostCommand::SubmitRun { run: submitted, .. })
                if *submitted == run =>
            {
                Some("submit_run")
            }
            HostRequest::Input { .. } => Some("input"),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["submit_run", "input"]);
    assert_eq!(link.frames.try_recv().expect("answered").frame.request_id, 2);
    assert!(!fx.queued(k), "nothing of K is queued any more");
    // The next keystroke for K goes at once.
    assert!(!fx.hub.needs_store_slot(&keystroke(3, stream, 3, run)));
}
