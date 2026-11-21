//! The hub without a transport: requests in, answers out of the client's queue.

use console_protocol::client::{OperationId, SequencedId, StreamId};
use console_protocol::common::pb as common_pb;

use super::*;

fn identity() -> Identity {
    Identity {
        version: "9.9.9".into(),
        channel: Channel::dev(),
        pid: 4242,
        instance: DaemonInstanceId::from_bytes([7; 16]),
    }
}

fn hub_with(limits: Limits, idle_exit: Option<Duration>) -> (Hub, HubSignals) {
    Hub::new(identity(), limits, idle_exit)
}

fn hub() -> (Hub, HubSignals) {
    hub_with(Limits::default(), Some(Duration::from_secs(600)))
}

/// A connected client and the frames queued for it.
struct Peer {
    conn: ConnId,
    link: ClientLink,
    next_request: u64,
}

impl Peer {
    fn join(hub: &mut Hub) -> Peer {
        let conn = hub.connection_opened().expect("below the connection limit");
        Peer::on(hub, conn)
    }

    fn on(hub: &mut Hub, conn: ConnId) -> Peer {
        Peer { conn, link: hub.client_joined(conn, client::CURRENT), next_request: 1 }
    }

    /// Sends a request with an operation ID, if given, and returns what the hub decided plus
    /// the answer.
    fn call_with(
        &mut self,
        hub: &mut Hub,
        operation: Option<OperationId>,
        body: Request,
    ) -> (Next, Answer) {
        let request_id = self.next_request;
        self.next_request += 1;
        let operation_id = operation.map(|id| id.to_bytes().to_vec()).unwrap_or_default();
        let frame = pb::ClientMessage { request_id, operation_id, body: Some(body) };
        let next = hub.handle(self.conn, frame, None);
        let frame = self.link.frames.try_recv().expect("an answer is queued").frame;
        assert_eq!(frame.request_id, request_id, "the answer carries the request ID");
        assert!(self.link.frames.try_recv().is_err(), "exactly one answer");
        (next, frame.body.expect("an answer has a body"))
    }

    /// Sends a request with a fresh operation ID when it is a mutating one.
    fn call(&mut self, hub: &mut Hub, body: Request) -> (Next, Answer) {
        let operation = client::is_mutating(&body).then(OperationId::new);
        self.call_with(hub, operation, body)
    }

    fn err(&mut self, hub: &mut Hub, body: Request) -> ErrorCode {
        match self.call(hub, body).1 {
            Answer::Error(error) => RemoteError::from(error).code,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    fn status(&mut self, hub: &mut Hub) -> pb::DaemonStatusReply {
        match self.call(hub, Request::DaemonStatus(pb::DaemonStatus {})).1 {
            Answer::DaemonStatus(status) => status,
            other => panic!("unexpected answer {other:?}"),
        }
    }
}

fn stop(force: bool) -> Request {
    Request::StopDaemon(pb::StopDaemon { force, hand_over: false })
}

#[test]
fn status_reports_identity_clients_and_no_kernel_sessions() {
    let (mut hub, _signals) = hub();
    let mut a = Peer::join(&mut hub);
    let _b = Peer::join(&mut hub);
    // A connection that has not completed the handshake is not a client.
    let _handshaking = hub.connection_opened().unwrap();

    let status = a.status(&mut hub);
    assert_eq!(status.daemon_version, "9.9.9");
    assert_eq!(status.channel, "dev");
    assert_eq!(status.instance_id, [7; 16]);
    assert_eq!(status.clients, 2);
    assert_eq!(status.kernel_sessions, 0);
}

#[test]
fn every_request_the_daemon_does_not_serve_is_answered_unsupported() {
    let (mut hub, signals) = hub();
    let mut peer = Peer::join(&mut hub);
    let requests = [
        Request::ListWorkspaces(pb::ListWorkspaces::default()),
        Request::ListKernelSessions(pb::ListKernelSessions::default()),
        Request::CreateWorkspace(pb::CreateWorkspace { name: "w".into(), roots: Vec::new() }),
        Request::SubscribeKernelSessions(pb::SubscribeKernelSessions {}),
        Request::EndKernel(pb::EndKernel { kernel_session: vec![1; 16] }),
        Request::FetchOutput(pb::FetchOutput::default()),
    ];
    for request in requests {
        let what = format!("{request:?}");
        let (next, answer) = peer.call(&mut hub, request);
        assert_eq!(next, Next::Continue, "{what}");
        assert!(
            matches!(&answer, Answer::Error(e) if e.code == common_pb::ErrorCode::Unsupported as i32),
            "{what}: {answer:?}"
        );
    }
    assert_eq!(*signals.stop.borrow(), None);
    assert_eq!(hub.client_count(), 1);
}

#[test]
fn stop_answers_the_kernels_it_ends_and_closes_the_requester() {
    for force in [false, true] {
        let (mut hub, signals) = hub();
        let mut peer = Peer::join(&mut hub);
        let (next, answer) = peer.call(&mut hub, stop(force));
        assert_eq!(
            answer,
            Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() })
        );
        assert_eq!(next, Next::Close);
        assert_eq!(*signals.stop.borrow(), Some(StopReason::Requested));
    }
}

#[test]
fn malformed_requests_are_unsupported_and_only_framing_errors_close() {
    let (mut hub, _signals) = hub();
    let mut peer = Peer::join(&mut hub);
    let status = || Some(Request::DaemonStatus(pb::DaemonStatus {}));

    // Request ID 0: the answer could not be told from a stream message.
    let zero = pb::ClientMessage { request_id: 0, operation_id: Vec::new(), body: status() };
    assert_eq!(hub.handle(peer.conn, zero, None), Next::Close);
    let answer = peer.link.frames.try_recv().unwrap().frame;
    assert_eq!(answer.request_id, 0);
    assert!(
        matches!(answer.body, Some(Answer::Error(e)) if e.code == common_pb::ErrorCode::Unsupported as i32)
    );

    // No body this build knows.
    let empty = pb::ClientMessage { request_id: 9, operation_id: Vec::new(), body: None };
    assert_eq!(hub.handle(peer.conn, empty, None), Next::Close);
    let answer = peer.link.frames.try_recv().unwrap().frame;
    assert_eq!(answer.request_id, 9);
    assert!(
        matches!(answer.body, Some(Answer::Error(e)) if e.code == common_pb::ErrorCode::Unsupported as i32)
    );

    // A second hello, an operation ID on a query, none on a mutating request: answered, and
    // the connection goes on.
    let hello = Request::Hello(common_pb::Hello::default());
    assert_eq!(peer.err(&mut hub, hello), ErrorCode::Unsupported);
    let (next, answer) = peer.call_with(
        &mut hub,
        Some(OperationId::new()),
        Request::DaemonStatus(pb::DaemonStatus {}),
    );
    assert_eq!(next, Next::Continue);
    assert!(
        matches!(answer, Answer::Error(e) if e.code == common_pb::ErrorCode::Unsupported as i32)
    );
    let (next, answer) = peer.call_with(&mut hub, None, stop(false));
    assert_eq!(next, Next::Continue, "a stop without an operation ID is not carried out");
    assert!(
        matches!(answer, Answer::Error(e) if e.code == common_pb::ErrorCode::Unsupported as i32)
    );
    assert_eq!(hub.stop_reason(), None);
    peer.status(&mut hub);
}

/// Spec §7.5: a mutating request repeated with its operation ID, also from another
/// connection, is answered with the first answer and not carried out again.
#[test]
fn a_repeated_operation_gets_the_first_answer() {
    let (mut hub, signals) = hub();
    let mut first = Peer::join(&mut hub);
    let id = OperationId::new();
    let create =
        || Request::CreateWorkspace(pb::CreateWorkspace { name: "w".into(), roots: Vec::new() });
    let (_, answer) = first.call_with(&mut hub, Some(id), create());
    assert!(matches!(&answer, Answer::Error(_)));
    // The client lost its connection before the answer and repeats the request.
    hub.connection_closed(first.conn);
    let mut again = Peer::join(&mut hub);
    let (_, repeated) = again.call_with(&mut hub, Some(id), create());
    assert_eq!(repeated, answer);
    // The same ID on another kind of request is malformed, and carries nothing out.
    let (next, answer) = again.call_with(&mut hub, Some(id), stop(true));
    assert_eq!(next, Next::Continue);
    assert!(
        matches!(answer, Answer::Error(e) if e.code == common_pb::ErrorCode::Unsupported as i32)
    );
    assert_eq!(*signals.stop.borrow(), None);
}

/// Contract C-2.1: a connection that negotiated 2.0 gets `UNSUPPORTED` for 2.1 requests and
/// sequenced operation IDs before anything else looks at them; on a 2.1 connection a sequenced
/// ID reaches the operation log, which keeps one stream for any number of requests.
#[test]
fn a_2_0_connection_gets_nothing_of_2_1() {
    let (mut hub, _signals) = hub();
    let old = hub.connection_opened().unwrap();
    let mut old = Peer { conn: old, link: hub.client_joined(old, client::V2_0), next_request: 1 };
    let mut new = Peer::join(&mut hub);
    let stream = StreamId::new();
    let input = || Request::Input(pb::Input::default());
    for counter in 1..=3 {
        let key = OperationKey::Sequenced(SequencedId { stream, counter });
        for peer in [&mut old, &mut new] {
            let request_id = peer.next_request;
            peer.next_request += 1;
            let frame =
                pb::ClientMessage { request_id, operation_id: key.to_wire(), body: Some(input()) };
            assert_eq!(hub.handle(peer.conn, frame, None), Next::Continue);
            let answer = peer.link.frames.try_recv().unwrap().frame.body.unwrap();
            assert!(
                matches!(answer, Answer::Error(e) if e.code == common_pb::ErrorCode::Unsupported as i32)
            );
        }
    }
    assert_eq!((hub.operations.stream_count(), hub.operations.len()), (1, 0));
    let complete = Request::Complete(pb::Complete::default());
    assert_eq!(old.err(&mut hub, complete.clone()), ErrorCode::Unsupported);
    assert_eq!(new.err(&mut hub, complete), ErrorCode::Unsupported, "not served yet");
    old.status(&mut hub);
}

#[test]
fn the_connection_limit_refuses_further_connections() {
    let limits = Limits { max_connections: 2, ..Limits::default() };
    let (mut hub, _signals) = hub_with(limits, None);
    let first = hub.connection_opened().unwrap();
    let _second = hub.connection_opened().unwrap();
    assert_eq!(hub.connection_opened(), None);
    hub.connection_closed(first);
    assert!(hub.connection_opened().is_some());
}

/// Spec §3.10 invariant: a closed connection removes only its own bookkeeping.
#[test]
fn a_closed_connection_removes_only_its_own_bookkeeping() {
    let (mut hub, _signals) = hub();
    let a = Peer::join(&mut hub);
    let mut b = Peer::join(&mut hub);
    hub.connection_closed(a.conn);
    assert_eq!(hub.backlog(a.conn), None);
    assert_eq!(b.status(&mut hub).clients, 1);
    assert_eq!(hub.connection_count(), 1);
}

// --- replies and backpressure (spec §6.5) ----------------------------------------------------

#[test]
fn the_pause_and_resume_marks_leave_room_for_replies() {
    let limits = Limits::default();
    assert_eq!((limits.reply_pause_mark(), limits.reply_resume_mark()), (1024, 256));
    assert!(limits.reply_pause_mark() < limits.outbound_queue_frames);
    let tiny = Limits { outbound_queue_frames: 1, ..Limits::default() };
    assert_eq!((tiny.reply_pause_mark(), tiny.reply_resume_mark()), (1, 0));
    assert!(limits.should_pause(1024, 0, 0) && limits.should_pause(0, limits.reply_pause_bytes, 0));
    assert!(!limits.should_pause(1023, limits.reply_pause_bytes - 1, 0));
    assert!(limits.should_pause(0, 0, limits.reply_reserve_bytes));
    assert!(limits.may_resume(256, limits.reply_pause_bytes / 4, 0));
    assert!(
        !limits.may_resume(257, 0, 0) && !limits.may_resume(0, limits.reply_pause_bytes / 4 + 1, 0)
    );
    assert!(!limits.may_resume(0, 0, limits.reply_reserve_bytes));
}

/// Requests that arrive faster than their answers are taken produce a backlog that the
/// connection task can see and wait on; the hub itself never refuses or drops an answer below
/// the pause mark.
#[test]
fn the_backlog_counts_queued_frames_and_shrinks_as_the_writer_takes_them() {
    let (mut hub, _signals) = hub();
    let conn = hub.connection_opened().unwrap();
    assert_eq!(hub.backlog(conn), None, "not a client before the handshake");
    let mut link = hub.client_joined(conn, client::CURRENT);
    let pause = hub.limits().reply_pause_mark();
    for request_id in 1..=pause as u64 {
        let body = Some(Request::DaemonStatus(pb::DaemonStatus {}));
        let request = pb::ClientMessage { request_id, operation_id: Vec::new(), body };
        assert_eq!(hub.handle(conn, request, None), Next::Continue);
    }
    assert_eq!(hub.backlog(conn), Some(pause));
    for expected in 1..=pause as u64 {
        assert_eq!(link.frames.try_recv().unwrap().frame.request_id, expected, "in order");
    }
    assert_eq!(hub.backlog(conn), Some(0));
    hub.connection_closed(conn);
    assert_eq!(hub.backlog(conn), None);
}

// --- idle exit (spec §6.1, §6.8) -------------------------------------------------------------

/// `--idle-exit-secs 18446744073709551615` must mean "practically never", not a panic.
#[test]
fn an_idle_time_too_long_to_represent_means_never() {
    for idle in [Duration::from_secs(u64::MAX), Duration::MAX] {
        let (mut hub, signals) = hub_with(Limits::default(), Some(idle));
        assert_eq!(*signals.idle_deadline.borrow(), None, "{idle:?}");
        let conn = hub.connection_opened().unwrap();
        hub.connection_closed(conn);
        assert_eq!(*signals.idle_deadline.borrow(), None, "{idle:?}");
        assert!(!hub.try_idle_exit());
    }
}

#[tokio::test(start_paused = true)]
async fn the_idle_deadline_is_armed_only_while_no_connection_is_open() {
    let idle = Duration::from_secs(600);
    let (mut hub, signals) = hub_with(Limits::default(), Some(idle));
    let armed_at_start = signals.idle_deadline.borrow().expect("armed from the start");
    assert_eq!(armed_at_start, Instant::now() + idle);

    // A connection disarms it, even before its handshake, and keeps it disarmed.
    let conn = hub.connection_opened().unwrap();
    assert_eq!(*signals.idle_deadline.borrow(), None);
    tokio::time::advance(idle * 3).await;
    assert!(!hub.try_idle_exit());

    // The connection goes: the deadline is armed afresh, a full period from now.
    hub.connection_closed(conn);
    assert_eq!(*signals.idle_deadline.borrow(), Some(Instant::now() + idle));
    tokio::time::advance(idle - Duration::from_millis(1)).await;
    assert!(!hub.try_idle_exit(), "not before the deadline");
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(hub.try_idle_exit());
    assert_eq!(*signals.stop.borrow(), Some(StopReason::Idle));
}

#[tokio::test(start_paused = true)]
async fn idle_exit_can_be_disabled() {
    let (mut hub, signals) = hub_with(Limits::default(), None);
    assert_eq!(*signals.idle_deadline.borrow(), None);
    tokio::time::advance(Duration::from_secs(86_400)).await;
    assert!(!hub.try_idle_exit());
}

#[test]
fn the_first_stop_reason_wins() {
    let (mut hub, signals) = hub();
    hub.request_stop(StopReason::ControlEvent);
    hub.request_stop(StopReason::Idle);
    assert_eq!(*signals.stop.borrow(), Some(StopReason::ControlEvent));
    assert_eq!(hub.stop_reason(), Some(StopReason::ControlEvent));
}
