//! The daemon as the one clipboard authority (spec §12.2; client.md "Clipboard", host.md
//! "Clipboard (1.2)"): one question per kernel session, asked of the 2.2 clients that show its
//! surface; the first answer counts and every asked client learns it; with nobody to ask the
//! write is dropped and the session stays undecided; the setting decides without asking; a
//! client's queue never holds more than one write of a kernel session; 2.0 and 2.1 clients never
//! see a clipboard message.

use std::collections::HashMap;
use std::path::Path;

use console_domain::clipboard::{
    ClipboardPolicy, ClipboardRequest, ClipboardVerdict, ClipboardWrite,
};
use console_domain::ids::{DocumentId, ProfileId, SurfaceId};
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec, Profile, TerminalSize};
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use console_protocol::client::ClipboardSettled;
use console_protocol::host::{HostEvent, HostStatus};
use console_store::Store;
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::hosts::DaemonIdentity;
use crate::notebook::Tunables;
use crate::storage::{self, Done};

/// A clipboard stream message as a client receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Message {
    Request(ClipboardRequest),
    Settled(ClipboardSettled),
}

/// One client: its connection, its queue, and what it took from the queue so far.
struct Peer {
    conn: ConnId,
    link: ClientLink,
    /// Clipboard messages taken and not yet looked at.
    inbox: Vec<Message>,
    /// Replies taken and not yet looked at.
    replies: Vec<Answer>,
}

impl Peer {
    /// Takes what is in the client's queue now, as its writer takes it: clipboard messages to
    /// the inbox, replies to `replies`; other stream messages are dropped. Nothing is pumped.
    /// Returns how many frames it took.
    fn take(&mut self) -> usize {
        let mut taken = 0;
        while let Ok(queued) = self.link.frames.try_recv() {
            self.link.outlet.taken(&queued);
            taken += 1;
            let reply = queued.frame.request_id != 0;
            let Some(body) = queued.frame.body else { continue };
            match body {
                Answer::ClipboardRequest(request) => {
                    let request = request.try_into().expect("a valid request");
                    self.inbox.push(Message::Request(request));
                }
                Answer::ClipboardSettled(settled) => {
                    let settled = settled.try_into().expect("a valid settlement");
                    self.inbox.push(Message::Settled(settled));
                }
                body if reply => self.replies.push(body),
                _ => {}
            }
        }
        taken
    }

    /// Every clipboard message the client gets while it reads everything: what it took
    /// already, what its queue holds, then, each time its writer made room, what the hub
    /// queues next.
    fn read_all(&mut self, hub: &mut Hub) -> Vec<Message> {
        loop {
            hub.pump(self.conn);
            if self.take() == 0 {
                return std::mem::take(&mut self.inbox);
            }
        }
    }
}

/// The hub with a notebook, a store thread, and one Raw-level kernel session whose host is
/// connected.
struct Fixture {
    _dir: tempfile::TempDir,
    hub: Hub,
    store: StoreHandle,
    reports: UnboundedReceiver<Done>,
    orders: UnboundedReceiver<Order>,
    hosts: HashMap<KernelSessionId, UnboundedReceiver<HostRequest>>,
    kernel: KernelSessionId,
    surface: SurfaceId,
    document: DocumentId,
    next_request: u64,
}

fn context(dir: &Path) -> HostContext {
    HostContext {
        identity: DaemonIdentity::new("clipboard-tests", Channel::dev()),
        program: dir.join("console-host"),
        channel: Channel::dev(),
        registry_dir: dir.join("registry"),
        log_dir: dir.join("logs"),
    }
}

/// A surface of a Raw-level profile, with its document, in the notebook and in the store (a
/// kernel session's row references its surface).
fn surface(notebook: &mut Notebook, store: &mut Store) -> (SurfaceId, DocumentId) {
    let launch = LaunchSpec {
        env: console_domain::env::ExecEnv::Host,
        program: "kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Raw,
    };
    let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
    let surface = Surface::new(SurfaceId::new(), "Shell".into(), DocumentId::new(), profile.id)
        .expect("a valid surface");
    let mut txn = store.begin().expect("a transaction");
    txn.put_profile(&profile).expect("the profile is stored");
    txn.insert_surface(&surface).expect("the surface is stored");
    txn.commit().expect("the transaction commits");
    notebook.profiles.insert(profile.id, profile);
    let (id, document) = (surface.id, surface.document);
    notebook.documents.insert(document, console_domain::document::Document::new(document, id));
    notebook.surfaces.insert(id, surface);
    (id, document)
}

fn write(text: &str) -> ClipboardWrite {
    ClipboardWrite { run: None, clipboard: true, primary: false, text: text.into() }
}

impl Fixture {
    async fn new(policy: ClipboardPolicy) -> Fixture {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
        let mut notebook = Notebook::new(Tunables::default());
        let (surface, document) = surface(&mut notebook, &mut store);
        let (handle, reports, _thread) = storage::start(store).expect("the store thread starts");
        let (orders_to, orders) = mpsc::unbounded_channel();
        let core = Core::new(notebook, handle.clone(), context(dir.path()), orders_to)
            .with_clipboard_policy(policy);
        let identity = Identity {
            version: "9.9.9".into(),
            channel: Channel::dev(),
            pid: 4242,
            instance: DaemonInstanceId::from_bytes([7; 16]),
        };
        let (hub, _signals) = Hub::with_core(identity, Limits::default(), None, core);
        let mut fx = Fixture {
            _dir: dir,
            hub,
            store: handle,
            reports,
            orders,
            hosts: HashMap::new(),
            kernel: KernelSessionId::new(),
            surface,
            document,
            next_request: 1,
        };
        fx.kernel = fx.start_kernel().await;
        fx
    }

    /// Starts a kernel session on the surface and connects its host (host protocol 1.2).
    async fn start_kernel(&mut self) -> KernelSessionId {
        let size = TerminalSize::new(80, 24).expect("a valid size");
        let notebook = &mut self.hub.core.as_mut().expect("a core").notebook;
        let (info, plan) =
            notebook.start_kernel(self.surface, size, None, Now::current()).expect("started");
        let permit = self.permit().await;
        self.hub.submit(plan, Some(permit));
        self.settle().await;
        let status = HostStatus {
            kernel_session: info.id,
            launched: false,
            next_seq: 1,
            size,
            run: None,
            last_input_seq: 0,
        };
        let permit = self.permit().await;
        self.hub.host_connected(info.id, &status, console_protocol::host::V1_2, permit);
        self.settle().await;
        self.told(info.id);
        info.id
    }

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

    /// The clipboard verdicts the host task of `kernel` was told since the last call.
    fn told(&mut self, kernel: KernelSessionId) -> Vec<ClipboardVerdict> {
        let requests = self.hosts.get_mut(&kernel).expect("a host task");
        let mut told = Vec::new();
        while let Ok(request) = requests.try_recv() {
            if let HostRequest::Clipboard(verdict) = request {
                told.push(verdict);
            }
        }
        told
    }

    fn request(&mut self, peer: &Peer, body: Request) {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame = pb::ClientMessage { request_id, operation_id: Vec::new(), body: Some(body) };
        assert_eq!(self.hub.handle(peer.conn, frame, None), Next::Continue);
    }

    /// A client of `version`; subscribed to the surface's document when `subscribed`.
    fn client(&mut self, version: ProtocolVersion, subscribed: bool) -> Peer {
        let conn = self.hub.connection_opened().expect("below the connection limit");
        let link = self.hub.client_joined(conn, version);
        let mut peer = Peer { conn, link, inbox: Vec::new(), replies: Vec::new() };
        if subscribed {
            let subscribe =
                pb::SubscribeDocument { document: self.document.to_wire(), resume_after: None };
            self.request(&peer, Request::SubscribeDocument(subscribe));
            peer.read_all(&mut self.hub);
            peer.replies.clear();
        }
        peer
    }

    /// `decide_clipboard` of `peer` for `kernel`: the reply. Clipboard messages that came with
    /// it stay in the peer's inbox.
    fn decide(&mut self, peer: &mut Peer, kernel: KernelSessionId, allow: bool) -> Answer {
        let decide = pb::DecideClipboard { kernel_session: kernel.to_wire(), allow };
        self.request(peer, Request::DecideClipboard(decide));
        peer.take();
        assert_eq!(peer.replies.len(), 1, "one answer: {:?}", peer.replies);
        peer.replies.remove(0)
    }

    fn write(&mut self, text: &str) {
        self.hub.host_clipboard(self.kernel, write(text));
    }

    fn asking(&self, text: &str) -> Message {
        Message::Request(ClipboardRequest {
            kernel_session: self.kernel,
            surface: self.surface,
            write: write(text),
            ask: true,
        })
    }

    fn allowed(&self, text: &str) -> Message {
        Message::Request(ClipboardRequest { ask: false, ..self.request_of(text) })
    }

    fn request_of(&self, text: &str) -> ClipboardRequest {
        match self.asking(text) {
            Message::Request(request) => request,
            Message::Settled(_) => unreachable!("a request"),
        }
    }

    fn settled(&self, verdict: ClipboardVerdict) -> Message {
        Message::Settled(ClipboardSettled { kernel_session: self.kernel, verdict })
    }
}

fn decided(answer: &Answer) -> ClipboardVerdict {
    match answer {
        Answer::ClipboardDecided(decided) => {
            ClipboardSettled::try_from(decided.clone()).expect("a valid reply").verdict
        }
        other => panic!("expected clipboard_decided, got {other:?}"),
    }
}

fn error_code(answer: &Answer) -> i32 {
    match answer {
        Answer::Error(error) => error.code,
        other => panic!("expected an error, got {other:?}"),
    }
}

/// Spec §12.2 "ask once per kernel session": the first write asks every 2.2 client that shows
/// the surface (a 2.1 client and a client not subscribed get nothing); later writes are held,
/// the newest replacing; the first answer counts. One writer per machine: the client that
/// allowed gets the held write and then every later one; the other asked client only closes
/// its question; the host hears the verdict. A later answer changes nothing.
#[tokio::test]
async fn one_question_per_kernel_session_and_only_the_allowing_client_writes() {
    let mut fx = Fixture::new(ClipboardPolicy::Ask).await;
    let kernel = fx.kernel;
    let mut a = fx.client(client::V2_2, true);
    let mut b = fx.client(client::V2_2, true);
    let mut old = fx.client(client::V2_1, true);
    let mut elsewhere = fx.client(client::V2_2, false);
    assert_eq!(fx.hub.clipboard_host_verdict(kernel), ClipboardVerdict::Undecided);

    fx.write("a");
    assert_eq!(a.read_all(&mut fx.hub), [fx.asking("a")]);
    assert_eq!(b.read_all(&mut fx.hub), [fx.asking("a")]);
    fx.write("b");
    fx.write("c");
    assert!(a.read_all(&mut fx.hub).is_empty(), "held, never asked about");
    assert!(fx.told(kernel).is_empty(), "the host waits for the answer");

    let answer = fx.decide(&mut a, kernel, true);
    assert_eq!(decided(&answer), ClipboardVerdict::Allow);
    let after = [fx.allowed("c"), fx.settled(ClipboardVerdict::Allow)];
    assert_eq!(a.read_all(&mut fx.hub), after, "the newest held write, then the settlement");
    assert_eq!(b.read_all(&mut fx.hub), [fx.settled(ClipboardVerdict::Allow)], "closes only");
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Allow]);
    assert_eq!(fx.hub.clipboard_host_verdict(kernel), ClipboardVerdict::Allow);

    let late = fx.decide(&mut b, kernel, false);
    assert_eq!(decided(&late), ClipboardVerdict::Allow, "the first answer counts");
    assert!(fx.told(kernel).is_empty());
    fx.write("d");
    assert_eq!(a.read_all(&mut fx.hub), [fx.allowed("d")]);
    assert!(b.read_all(&mut fx.hub).is_empty(), "one writer per machine");

    // A 2.1 client and a client that does not show the surface never got anything.
    assert!(old.read_all(&mut fx.hub).is_empty());
    assert!(elsewhere.read_all(&mut fx.hub).is_empty());
    // `decide_clipboard` is a 2.2 request.
    let refused = fx.decide(&mut old, kernel, true);
    assert_eq!(error_code(&refused), common_pb::ErrorCode::Unsupported as i32);
}

/// An allow without a held write gives the writer the question's own write. A settlement
/// never overtakes a request of its kernel session that waits: while the question is still in
/// the client's queue, the allowed write waits behind it, and the settlement behind that.
#[tokio::test]
async fn a_settlement_never_overtakes_a_waiting_request() {
    let mut fx = Fixture::new(ClipboardPolicy::Ask).await;
    let kernel = fx.kernel;
    let mut a = fx.client(client::V2_2, true);
    fx.write("a");
    // The client reads nothing yet: the question stays in its queue while it answers.
    let answer = fx.decide(&mut a, kernel, true);
    assert_eq!(decided(&answer), ClipboardVerdict::Allow);
    assert_eq!(a.inbox, [fx.asking("a")], "nothing overtook the question in the queue");
    let rest = a.read_all(&mut fx.hub);
    let expected = [fx.asking("a"), fx.allowed("a"), fx.settled(ClipboardVerdict::Allow)];
    assert_eq!(rest, expected);
}

/// Two asked clients; one leaves and comes back as a new connection (it was asked, it is not
/// any more); the other answers and is the one writer. When the writer leaves, the kernel
/// session is undecided again: the host hears so and the next write asks again.
#[tokio::test]
async fn the_writer_is_the_client_that_allowed_and_its_leaving_asks_again() {
    let mut fx = Fixture::new(ClipboardPolicy::Ask).await;
    let kernel = fx.kernel;
    let a = fx.client(client::V2_2, true);
    let mut b = fx.client(client::V2_2, true);
    fx.write("a");
    assert_eq!(b.read_all(&mut fx.hub), [fx.asking("a")]);
    fx.hub.connection_closed(a.conn);
    assert!(fx.told(kernel).is_empty(), "b is still asked: the question stays open");
    let mut again = fx.client(client::V2_2, true);
    assert_eq!(decided(&fx.decide(&mut b, kernel, true)), ClipboardVerdict::Allow);
    let after = [fx.allowed("a"), fx.settled(ClipboardVerdict::Allow)];
    assert_eq!(b.read_all(&mut fx.hub), after);
    assert!(again.read_all(&mut fx.hub).is_empty(), "not asked, not the writer");
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Allow]);
    fx.write("x");
    assert_eq!(b.read_all(&mut fx.hub), [fx.allowed("x")]);
    assert!(again.read_all(&mut fx.hub).is_empty());

    fx.hub.connection_closed(b.conn);
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Undecided], "the allow left with b");
    assert_eq!(fx.hub.clipboard_host_verdict(kernel), ClipboardVerdict::Undecided);
    fx.write("y");
    assert_eq!(again.read_all(&mut fx.hub), [fx.asking("y")], "asks again");
}

/// Client.md "Clipboard": with no 2.2 client to ask the write is dropped and the session stays
/// undecided (the host hears undecided, so its next write may ask); when every asked client is
/// gone without answering the question closes the same way; a deny settles the asked clients
/// and nothing is written after it.
#[tokio::test]
async fn with_nobody_to_ask_a_write_is_dropped_and_the_session_stays_undecided() {
    let mut fx = Fixture::new(ClipboardPolicy::Ask).await;
    let kernel = fx.kernel;
    let mut old = fx.client(client::V2_1, true);
    fx.write("a");
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Undecided]);
    assert_eq!(fx.hub.clipboard_host_verdict(kernel), ClipboardVerdict::Undecided);
    assert!(old.read_all(&mut fx.hub).is_empty());

    let gone = fx.client(client::V2_2, true);
    fx.write("b");
    assert!(fx.told(kernel).is_empty(), "asked");
    fx.write("c");
    fx.hub.connection_closed(gone.conn);
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Undecided], "the question closed");
    // A stale answer (after a reconnect) changes nothing.
    let mut stale = fx.client(client::V2_2, true);
    assert_eq!(decided(&fx.decide(&mut stale, kernel, true)), ClipboardVerdict::Undecided);
    assert!(stale.read_all(&mut fx.hub).is_empty(), "never a write from a stale prompt");

    fx.write("d");
    assert_eq!(stale.read_all(&mut fx.hub), [fx.asking("d")], "the next write asks");
    assert_eq!(decided(&fx.decide(&mut stale, kernel, false)), ClipboardVerdict::Deny);
    assert_eq!(stale.read_all(&mut fx.hub), [fx.settled(ClipboardVerdict::Deny)]);
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Deny]);
    fx.write("e");
    assert!(stale.read_all(&mut fx.hub).is_empty(), "denied");
    assert!(fx.told(kernel).is_empty());
    fx.hub.connection_closed(stale.conn);
    assert!(fx.told(kernel).is_empty(), "a deny stays when the client leaves");
}

/// Client.md "Clipboard": after an allow a program that writes in a loop floods no client: of
/// one kernel session at most two writes are on their way to the writer, one in its queue and
/// one waiting in the daemon, the newest replacing it; a client that reads gets the first and
/// the newest. (The setting Allow is set by tests only.)
#[tokio::test]
async fn a_looping_writer_after_an_allow_never_floods_a_client() {
    let mut fx = Fixture::new(ClipboardPolicy::Allow).await;
    let mut slow = fx.client(client::V2_2, true);
    for n in 0..1_000 {
        fx.write(&format!("n{n}"));
    }
    slow.take();
    let queued = std::mem::take(&mut slow.inbox);
    assert_eq!(queued, [fx.allowed("n0")], "one write in the client's queue");
    assert_eq!(slow.read_all(&mut fx.hub), [fx.allowed("n999")], "then only the newest");
    // A client that reads as it comes gets each one.
    fx.write("x");
    assert_eq!(slow.read_all(&mut fx.hub), [fx.allowed("x")]);
    fx.write("y");
    assert_eq!(slow.read_all(&mut fx.hub), [fx.allowed("y")]);
}

/// Spec §12.2: the daemon's setting decides without asking. Allow (tests only): every write
/// goes to one client that shows the surface, the longest connected, and the host hears allow
/// when it connects; deny: nothing goes anywhere, and the host hears deny.
#[tokio::test]
async fn the_setting_allows_or_denies_without_asking() {
    let mut fx = Fixture::new(ClipboardPolicy::Allow).await;
    let kernel = fx.kernel;
    assert_eq!(fx.hub.clipboard_host_verdict(kernel), ClipboardVerdict::Allow);
    let mut a = fx.client(client::V2_2, true);
    let mut b = fx.client(client::V2_2, true);
    fx.write("a");
    assert_eq!(a.read_all(&mut fx.hub), [fx.allowed("a")]);
    assert!(b.read_all(&mut fx.hub).is_empty(), "one writer");
    assert_eq!(decided(&fx.decide(&mut a, kernel, false)), ClipboardVerdict::Allow);

    let mut fx = Fixture::new(ClipboardPolicy::Deny).await;
    let kernel = fx.kernel;
    assert_eq!(fx.hub.clipboard_host_verdict(kernel), ClipboardVerdict::Deny);
    let mut a = fx.client(client::V2_2, true);
    fx.write("a");
    assert!(a.read_all(&mut fx.hub).is_empty());
    assert!(fx.told(kernel).is_empty(), "it heard deny when it connected");
    assert_eq!(decided(&fx.decide(&mut a, kernel, true)), ClipboardVerdict::Deny);
}

/// Spec §12.2 "once per kernel session": a verdict ends with its kernel session (a restarted
/// kernel is a new one, which asks again); `decide_clipboard` for an ended one is `NOT_FOUND`;
/// a write that arrives after the kernel ended is dropped and makes no state again.
#[tokio::test]
async fn a_verdict_ends_with_its_kernel_session() {
    let mut fx = Fixture::new(ClipboardPolicy::Ask).await;
    let first = fx.kernel;
    let mut a = fx.client(client::V2_2, true);
    fx.write("a");
    a.read_all(&mut fx.hub);
    assert_eq!(decided(&fx.decide(&mut a, first, true)), ClipboardVerdict::Allow);
    a.read_all(&mut fx.hub);
    fx.told(first);

    let exited = HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(1) };
    let permit = fx.permit().await;
    fx.hub.host_event(first, 1, exited, 0, permit);
    fx.settle().await;
    let gone = fx.decide(&mut a, first, true);
    assert_eq!(error_code(&gone), common_pb::ErrorCode::NotFound as i32);
    let holds = |fx: &Fixture| fx.hub.core.as_ref().expect("a core").clipboards.holds(first);
    assert!(!holds(&fx), "the verdict ended with the kernel session");
    fx.write("late");
    assert!(!holds(&fx), "a late write makes no state");
    assert!(fx.told(first).is_empty());
    let late: Vec<Message> =
        a.read_all(&mut fx.hub).into_iter().filter(|m| matches!(m, Message::Request(_))).collect();
    assert!(late.is_empty(), "a late write goes nowhere: {late:?}");

    fx.kernel = fx.start_kernel().await;
    assert_ne!(fx.kernel, first);
    assert_eq!(fx.hub.clipboard_host_verdict(fx.kernel), ClipboardVerdict::Undecided);
    fx.write("b");
    let asked: Vec<Message> =
        a.read_all(&mut fx.hub).into_iter().filter(|m| matches!(m, Message::Request(_))).collect();
    assert_eq!(asked, [fx.asking("b")], "the new kernel session asks again");
}

impl Fixture {
    /// A request of `peer` with a place in the store's queue (and an operation ID when it is
    /// mutating): its answer once what it planned is durable. Clipboard messages that came
    /// meanwhile stay in the peer's inbox.
    async fn call(&mut self, peer: &mut Peer, body: Request) -> Answer {
        let request_id = self.next_request;
        self.next_request += 1;
        let operation_id = if client::is_mutating(&body) {
            client::OperationId::new().to_bytes().to_vec()
        } else {
            Vec::new()
        };
        let frame = pb::ClientMessage { request_id, operation_id, body: Some(body) };
        let permit = self.permit().await;
        assert_eq!(self.hub.handle(peer.conn, frame, Some(permit)), Next::Continue);
        self.settle().await;
        peer.take();
        assert_eq!(peer.replies.len(), 1, "one answer: {:?}", peer.replies);
        peer.replies.remove(0)
    }
}

/// A workspace whose one view shows the fixture's surface, created by `peer`: the workspace
/// as `create_view` left it (its revision went up) and the view.
async fn showing_workspace(
    fx: &mut Fixture,
    peer: &mut Peer,
) -> (common_pb::Workspace, common_pb::View) {
    let create = Request::CreateWorkspace(pb::CreateWorkspace { name: "W".into(), roots: vec![] });
    let Answer::Workspace(workspace) = fx.call(peer, create).await else { panic!("a workspace") };
    let layout = console_domain::workspace::LayoutNode::single(
        console_domain::workspace::Pane::new(fx.surface),
    );
    let view = Request::CreateView(pb::CreateView {
        workspace: workspace.id.clone(),
        name: "Main".into(),
        layout: Some((&layout).into()),
    });
    let Answer::View(view) = fx.call(peer, view).await else { panic!("a view") };
    (common_pb::Workspace { revision: workspace.revision + 1, ..workspace }, view)
}

/// `set_workspace_settings` of `workspace` at `expected_revision`.
fn settings(
    workspace: &common_pb::Workspace,
    expected_revision: u64,
    policy: ClipboardPolicy,
) -> Request {
    Request::SetWorkspaceSettings(pb::SetWorkspaceSettings {
        workspace: workspace.id.clone(),
        expected_revision,
        clipboard: console_protocol::common::convert::clipboard_policy_to_wire(policy),
    })
}

/// Client 2.3 "Workspace settings" ("Settle on a setting change"): a setting of the workspace
/// that shows the surface decides an open question as an answer would. After Allow the newest
/// of the question's write and the write held behind it goes to the writer under the setting
/// (the longest-connected client that shows the surface) before the settlement, every asked
/// client closes its prompt, and the host hears allow; Deny is told at once and nothing is
/// written after it. When the view closes the surface is shown in no workspace: the daemon's
/// own setting (Ask) applies, a verdict that came from a setting is undecided again, and the
/// next write asks. Reopened, the workspace's Deny settles that question; when the workspace is
/// deleted, the daemon's own setting applies again.
#[tokio::test]
async fn a_workspace_setting_settles_an_open_question_and_layout_changes_apply_it() {
    let mut fx = Fixture::new(ClipboardPolicy::Ask).await;
    let kernel = fx.kernel;
    let mut a = fx.client(client::V2_3, true);
    let mut b = fx.client(client::V2_3, true);
    let (workspace, view) = showing_workspace(&mut fx, &mut a).await;
    fx.write("one");
    assert_eq!(a.read_all(&mut fx.hub), [fx.asking("one")]);
    assert_eq!(b.read_all(&mut fx.hub), [fx.asking("one")]);
    fx.write("two");
    let answer = fx.call(&mut b, settings(&workspace, 0, ClipboardPolicy::Allow)).await;
    assert!(matches!(answer, Answer::WorkspaceSettings(_)), "{answer:?}");
    assert_eq!(
        a.read_all(&mut fx.hub),
        [fx.allowed("two"), fx.settled(ClipboardVerdict::Allow)],
        "the newest write first, to the writer"
    );
    assert_eq!(b.read_all(&mut fx.hub), [fx.settled(ClipboardVerdict::Allow)]);
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Allow]);

    fx.call(&mut b, settings(&workspace, 1, ClipboardPolicy::Deny)).await;
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Deny]);
    fx.write("three");
    assert!(a.read_all(&mut fx.hub).is_empty(), "denied");

    let close = Request::CloseView(pb::CloseView {
        view: view.id.clone(),
        expected_revision: view.revision,
        end_kernels: Vec::new(),
    });
    let Answer::View(closed) = fx.call(&mut a, close).await else { panic!("the closed view") };
    assert_eq!(closed.revision, view.revision + 1);
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Undecided], "the daemon's own setting");
    fx.write("four");
    assert_eq!(a.read_all(&mut fx.hub), [fx.asking("four")], "the next write asks");
    assert_eq!(b.read_all(&mut fx.hub), [fx.asking("four")]);

    let reopen = Request::ReopenView(pb::ReopenView {
        view: view.id.clone(),
        expected_revision: closed.revision,
    });
    assert!(matches!(fx.call(&mut a, reopen).await, Answer::View(_)));
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Deny], "shown again: the workspace's Deny");
    assert_eq!(a.read_all(&mut fx.hub), [fx.settled(ClipboardVerdict::Deny)]);
    assert_eq!(b.read_all(&mut fx.hub), [fx.settled(ClipboardVerdict::Deny)]);

    let delete = Request::DeleteWorkspace(pb::DeleteWorkspace {
        workspace: workspace.id.clone(),
        expected_revision: workspace.revision,
        end_kernels: Vec::new(),
    });
    assert_eq!(fx.call(&mut a, delete).await, Answer::Done(pb::Done {}));
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Undecided], "shown nowhere again");
}

/// A host told Deny when it connected drops every write, so no write makes a clipboard state
/// for its session; a loosened setting still reaches it (the daemon keeps a state from the
/// connection on).
#[tokio::test]
async fn a_host_told_deny_at_its_connection_hears_a_loosened_setting() {
    let mut fx = Fixture::new(ClipboardPolicy::Ask).await;
    let kernel = fx.kernel;
    let mut a = fx.client(client::V2_3, true);
    let (workspace, _) = showing_workspace(&mut fx, &mut a).await;
    fx.call(&mut a, settings(&workspace, 0, ClipboardPolicy::Deny)).await;
    assert!(fx.told(kernel).is_empty(), "no state yet: nothing to settle");
    // The host (re)connects: it hears Deny.
    assert_eq!(fx.hub.clipboard_host_verdict(kernel), ClipboardVerdict::Deny);
    fx.call(&mut a, settings(&workspace, 1, ClipboardPolicy::Ask)).await;
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Undecided], "the next write may ask");
    fx.call(&mut a, settings(&workspace, 2, ClipboardPolicy::Allow)).await;
    assert_eq!(fx.told(kernel), [ClipboardVerdict::Allow]);
    fx.write("x");
    assert_eq!(a.read_all(&mut fx.hub), [fx.allowed("x")]);
}
