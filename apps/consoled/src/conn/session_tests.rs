//! Sessions and documents through the hub, over in-memory connections and the scripted
//! pseudoterminal of `sessions::tests` (WP M1-23 required tests: every request's success and
//! errors, ordering, kicks, idempotency, limits; spec §4.5, §6.2–§6.5, contract C-1.5).
//!
//! Real session threads run here, so the clock is not paused; every wait is bounded by
//! [`STEP`].

use std::time::Duration;

use console_domain::TerminalSessionId;

use super::tests::{INSTANCE, Rig, Wire};
use super::*;
use crate::server::spawn_pump;
use crate::sessions::tests::{echo_sessions, program, test_settings};
use crate::sessions::{SessionSettings, Sessions};

/// Generous: the machine may be busy building.
const STEP: Duration = Duration::from_secs(20);

fn launch() -> pb::LaunchSpec {
    pb::LaunchSpec { program: program(), ..Default::default() }
}

fn create_request(cols: u32, rows: u32) -> Request {
    Request::SessionCreate(pb::SessionCreateRequest {
        launch: Some(launch()),
        cols,
        rows,
        disable_shell_integration: false,
    })
}

fn code(reply: &Reply) -> pb::ErrorCode {
    match reply {
        Reply::Error(error) => RemoteError::from(error.clone()).code,
        other => panic!("expected an error, got {other:?}"),
    }
}

/// A rig with session events pumped, and its sessions.
struct SessionRig {
    rig: Rig,
    pump: JoinHandle<()>,
}

impl SessionRig {
    fn new(limits: Limits, settings: SessionSettings) -> SessionRig {
        let (sessions, _pty) = echo_sessions(settings);
        SessionRig::with(limits, sessions)
    }

    fn with(limits: Limits, sessions: Sessions) -> SessionRig {
        let rig = Rig::with_sessions(limits, sessions);
        let pump = spawn_pump(&rig.hub);
        SessionRig { rig, pump }
    }

    fn handle(&self, id: TerminalSessionId) -> console_mux::session::SessionHandle {
        lock(&self.rig.hub).sessions().handle(id).expect("the session exists")
    }

    /// Ends every session and joins every session thread, outside the runtime thread.
    async fn finish(self) {
        self.pump.abort();
        let runtime = lock(&self.rig.hub).sessions().runtime();
        tokio::task::spawn_blocking(move || {
            let now = std::time::Instant::now();
            let joined = crate::sessions::Sessions::finish(
                std::sync::Arc::clone(&runtime),
                now,
                now + Duration::from_secs(20),
            );
            assert!(joined);
            let stats = runtime.stats();
            assert_eq!((stats.sessions, stats.threads), (0, 0), "{stats:?}");
        })
        .await
        .expect("finished");
    }
}

/// What a client has seen of documents and sessions.
#[derive(Default)]
struct Seen {
    /// Every row text that arrived in a `rows` op.
    rows: Vec<String>,
    /// Session events, in order.
    events: Vec<pb::SessionInfo>,
    /// Delta sequence numbers, in order.
    seqs: Vec<u64>,
    /// `block_removed` ops.
    removed: usize,
}

impl Seen {
    fn take(&mut self, frame: &pb::ServerFrame) {
        match &frame.body {
            Some(Reply::SessionEvent(event)) => self.events.extend(event.session.clone()),
            Some(Reply::DocumentDelta(delta)) => {
                self.seqs.push(delta.seq);
                for op in &delta.ops {
                    match &op.op {
                        Some(pb::document_op::Op::Rows(rows)) => {
                            self.rows.extend(rows.rows.iter().map(|row| row.text.clone()));
                        }
                        Some(pb::document_op::Op::BlockRemoved(_)) => self.removed += 1,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn saw_text(&self, text: &str) -> bool {
        self.rows.iter().any(|row| row.contains(text))
    }
}

impl Wire {
    /// The next frame, within [`STEP`].
    async fn next(&mut self) -> pb::ServerFrame {
        tokio::time::timeout(STEP, self.recv()).await.expect("a frame in time").expect("open")
    }

    /// Sends a request and returns its first reply; stream frames on the way go to `seen`.
    async fn ask(&mut self, seen: &mut Seen, body: Request) -> Reply {
        let request_id = self.send(body).await;
        self.answer(seen, request_id).await
    }

    /// Like [`ask`](Self::ask), with an idempotency key.
    async fn ask_keyed(&mut self, seen: &mut Seen, key: &[u8], body: Request) -> Reply {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame = pb::ClientFrame { request_id, operation_id: key.to_vec(), body: Some(body) };
        self.send_frame(&frame).await;
        self.answer(seen, request_id).await
    }

    async fn answer(&mut self, seen: &mut Seen, request_id: u64) -> Reply {
        loop {
            let frame = self.next().await;
            if frame.request_id == request_id {
                return frame.body.expect("a reply has a body");
            }
            assert_eq!(frame.request_id, 0, "an answer to another request: {frame:?}");
            seen.take(&frame);
        }
    }

    /// Reads stream frames until `done` holds.
    async fn until(&mut self, seen: &mut Seen, what: &str, done: impl Fn(&Seen) -> bool) {
        let deadline = tokio::time::Instant::now() + STEP;
        while !done(seen) {
            let frame = tokio::time::timeout_at(deadline, self.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                .expect("open");
            seen.take(&frame);
        }
    }

    async fn create(&mut self, seen: &mut Seen) -> pb::SessionInfo {
        match self.ask(seen, create_request(80, 24)).await {
            Reply::SessionCreate(created) => created.session.expect("a session"),
            other => panic!("unexpected reply {other:?}"),
        }
    }

    async fn watch(&mut self, seen: &mut Seen) -> Vec<pb::SessionInfo> {
        match self.ask(seen, Request::SessionSubscribe(pb::SessionSubscribeRequest {})).await {
            Reply::SessionSubscribe(response) => response.sessions,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    async fn input(&mut self, seen: &mut Seen, session: &[u8], text: &str) -> Reply {
        let input = pb::SessionInputRequest {
            session_id: session.to_vec(),
            data: text.as_bytes().to_vec(),
        };
        self.ask(seen, Request::SessionInput(input)).await
    }

    /// Subscribes to a document and reads the whole snapshot. Returns the resume sequence
    /// number.
    async fn subscribe_document(
        &mut self,
        seen: &mut Seen,
        document: &[u8],
        last_seq: u64,
    ) -> (bool, u64) {
        let request = pb::DocumentSubscribeRequest {
            document_id: document.to_vec(),
            last_seq,
            window: Some(pb::ViewportWindow {
                follow_tail: true,
                tail_blocks: 16,
                ..Default::default()
            }),
            cols: 80,
            force_snapshot: false,
            layout_cols: 80,
        };
        let request_id = self.send(Request::DocumentSubscribe(request)).await;
        loop {
            let frame = self.next().await;
            if frame.request_id == 0 {
                seen.take(&frame);
                continue;
            }
            assert_eq!(frame.request_id, request_id);
            match frame.body {
                Some(Reply::DocumentSubscribe(page)) => {
                    // C-1.2: the pages come before any delta after `resume_seq`.
                    assert!(
                        seen.seqs.iter().all(|seq| *seq <= page.resume_seq),
                        "a delta before the last page"
                    );
                    if !page.more {
                        return (page.snapshot, page.resume_seq);
                    }
                }
                other => panic!("unexpected reply {other:?}"),
            }
        }
    }
}

fn state(info: &pb::SessionInfo) -> pb::SessionState {
    pb::SessionState::try_from(info.state).expect("a known state")
}

/// Create, events, list, input, document, resize, terminate: the whole path of one session.
#[tokio::test]
async fn a_session_is_created_typed_into_resized_and_terminated() {
    let sessions = SessionRig::new(Limits::default(), test_settings());
    let (mut wire, _task) = sessions.rig.client().await;
    let mut seen = Seen::default();
    assert!(wire.watch(&mut seen).await.is_empty());

    let created = wire.create(&mut seen).await;
    assert_eq!(state(&created), pb::SessionState::Creating);
    assert_eq!(created.session_id.len(), 16);
    assert_eq!(created.document_id.len(), 16);
    assert!(created.surface_id.is_empty());
    assert_eq!((created.cols, created.rows), (80, 24));
    assert_eq!(created.launch.as_ref().map(|launch| launch.program.clone()), Some(program()));
    wire.until(&mut seen, "the session to run", |seen| {
        seen.events.iter().any(|event| state(event) == pb::SessionState::Running)
    })
    .await;
    let running =
        seen.events.iter().find(|event| state(event) == pb::SessionState::Running).unwrap();
    // The scripted shell has no integration: it runs plain, and nothing is verified.
    assert_eq!(running.plain_reason, pb::SessionPlainReason::NotAvailable as i32);
    assert_eq!(running.verification, pb::SessionVerification::Unavailable as i32);
    assert!(!running.integrated);

    match wire.ask(&mut seen, Request::SessionList(pb::SessionListRequest {})).await {
        Reply::SessionList(list) => {
            assert_eq!(list.sessions.len(), 1);
            assert_eq!(list.sessions[0].session_id, created.session_id);
        }
        other => panic!("unexpected reply {other:?}"),
    }
    let status = match wire.ask(&mut seen, Request::DaemonStatus(pb::DaemonStatusRequest {})).await
    {
        Reply::DaemonStatus(status) => status,
        other => panic!("unexpected reply {other:?}"),
    };
    assert_eq!(status.live_resource_count, 1);

    // The document: subscribe, type, see the echo arrive as rows.
    wire.subscribe_document(&mut seen, &created.document_id, 0).await;
    let first = wire.input(&mut seen, &created.session_id, "hello there").await;
    let second = wire.input(&mut seen, &created.session_id, "\r").await;
    assert_eq!(first, Reply::SessionInput(pb::SessionInputResponse { input_seq: 1 }));
    assert_eq!(second, Reply::SessionInput(pb::SessionInputResponse { input_seq: 2 }));
    wire.until(&mut seen, "the echo", |seen| seen.saw_text("hello there")).await;
    // Sequence numbers rise without a gap (C-1.2).
    let seqs = seen.seqs.clone();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "{seqs:?}");

    // Resize: clamped to the VT screen's range; the size in effect is the answer.
    let resize = |cols, rows| {
        Request::SessionResize(pb::SessionResizeRequest {
            session_id: created.session_id.clone(),
            cols,
            rows,
        })
    };
    assert_eq!(
        wire.ask(&mut seen, resize(100, 30)).await,
        Reply::SessionResize(pb::SessionResizeResponse { cols: 100, rows: 30 })
    );
    let tiny = wire.ask(&mut seen, resize(0, 0)).await;
    let Reply::SessionResize(tiny) = tiny else { panic!("unexpected reply {tiny:?}") };
    assert!(tiny.cols >= 1 && tiny.rows >= 1);
    wire.until(&mut seen, "the new size", |seen| {
        seen.events.last().is_some_and(|event| (event.cols, event.rows) == (tiny.cols, tiny.rows))
    })
    .await;

    // Terminate: graceful; the session exits, and terminating again is not an error.
    let terminate = || {
        Request::SessionTerminate(pb::SessionTerminateRequest {
            session_id: created.session_id.clone(),
            force: false,
        })
    };
    assert_eq!(
        wire.ask(&mut seen, terminate()).await,
        Reply::SessionTerminate(pb::SessionTerminateResponse {})
    );
    wire.until(&mut seen, "the exit", |seen| {
        seen.events.iter().any(|event| state(event) == pb::SessionState::Exited)
    })
    .await;
    let exited = seen.events.iter().find(|event| state(event) == pb::SessionState::Exited).unwrap();
    assert!(exited.exit.is_some());
    assert_eq!(
        wire.ask(&mut seen, terminate()).await,
        Reply::SessionTerminate(pb::SessionTerminateResponse {})
    );
    // Input to an ended session is refused, typed.
    assert_eq!(
        code(&wire.input(&mut seen, &created.session_id, "x").await),
        pb::ErrorCode::InvalidRequest
    );
    let status = match wire.ask(&mut seen, Request::DaemonStatus(pb::DaemonStatusRequest {})).await
    {
        Reply::DaemonStatus(status) => status,
        other => panic!("unexpected reply {other:?}"),
    };
    assert_eq!(status.live_resource_count, 0);
    sessions.finish().await;
}

/// Every refusal is a typed error, and nothing is created by a refused create.
#[tokio::test]
async fn invalid_requests_are_typed_errors() {
    let mut settings = test_settings();
    settings.max_live = 1;
    let sessions = SessionRig::new(Limits::default(), settings);
    let (mut wire, _task) = sessions.rig.client().await;
    let mut seen = Seen::default();
    let create = |launch: Option<pb::LaunchSpec>| {
        Request::SessionCreate(pb::SessionCreateRequest {
            launch,
            cols: 80,
            rows: 24,
            disable_shell_integration: false,
        })
    };
    let wsl = pb::LaunchSpec {
        env: Some(pb::ExecEnv { wsl_distro: "Ubuntu".into() }),
        program: "/bin/bash".into(),
        ..Default::default()
    };
    let relative = pb::LaunchSpec { program: "cmd.exe".into(), ..Default::default() };
    let relative_cwd = pb::LaunchSpec {
        program: program(),
        cwd: Some(pb::EnvPath { wsl_distro: String::new(), path: "here".into() }),
        ..Default::default()
    };
    assert_eq!(code(&wire.ask(&mut seen, create(None)).await), pb::ErrorCode::InvalidRequest);
    assert_eq!(code(&wire.ask(&mut seen, create(Some(wsl))).await), pb::ErrorCode::Unsupported);
    assert_eq!(
        code(&wire.ask(&mut seen, create(Some(relative))).await),
        pb::ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(&wire.ask(&mut seen, create(Some(relative_cwd))).await),
        pb::ErrorCode::InvalidRequest
    );
    assert_eq!(lock(&sessions.rig.hub).sessions().count(), 0);

    // The limit: one live session.
    let first = wire.create(&mut seen).await;
    assert_eq!(
        code(&wire.ask(&mut seen, create_request(80, 24)).await),
        pb::ErrorCode::QuotaExceeded
    );

    // Unknown and malformed ids.
    let missing = TerminalSessionId::new().to_bytes().to_vec();
    assert_eq!(code(&wire.input(&mut seen, &missing, "x").await), pb::ErrorCode::NotFound);
    assert_eq!(code(&wire.input(&mut seen, &[1, 2, 3], "x").await), pb::ErrorCode::InvalidRequest);
    let resize = pb::SessionResizeRequest { session_id: missing.clone(), cols: 80, rows: 24 };
    assert_eq!(
        code(&wire.ask(&mut seen, Request::SessionResize(resize)).await),
        pb::ErrorCode::NotFound
    );
    let terminate = pb::SessionTerminateRequest { session_id: missing.clone(), force: true };
    assert_eq!(
        code(&wire.ask(&mut seen, Request::SessionTerminate(terminate)).await),
        pb::ErrorCode::NotFound
    );
    let subscribe = pb::DocumentSubscribeRequest {
        document_id: missing.clone(),
        cols: 80,
        ..Default::default()
    };
    assert_eq!(
        code(&wire.ask(&mut seen, Request::DocumentSubscribe(subscribe)).await),
        pb::ErrorCode::NotFound
    );
    // Requests on a document this client did not subscribe to, and invalid widths.
    let window = pb::DocumentSetWindowRequest {
        document_id: first.document_id.clone(),
        window: None,
        cols: 80,
    };
    assert_eq!(
        code(&wire.ask(&mut seen, Request::DocumentSetWindow(window)).await),
        pb::ErrorCode::InvalidRequest
    );
    let zero = pb::DocumentSubscribeRequest {
        document_id: first.document_id.clone(),
        cols: 0,
        ..Default::default()
    };
    assert_eq!(
        code(&wire.ask(&mut seen, Request::DocumentSubscribe(zero)).await),
        pb::ErrorCode::InvalidRequest
    );
    // An input larger than the whole input queue can never be accepted.
    let huge = "y".repeat(test_settings().limits.input_queue_bytes + 1);
    assert_eq!(
        code(&wire.input(&mut seen, &first.session_id, &huge).await),
        pb::ErrorCode::InvalidRequest
    );
    // Unsubscribing is not an error, also without a subscription.
    let unsubscribe = pb::DocumentUnsubscribeRequest { document_id: first.document_id.clone() };
    assert_eq!(
        wire.ask(&mut seen, Request::DocumentUnsubscribe(unsubscribe)).await,
        Reply::DocumentUnsubscribe(pb::DocumentUnsubscribeResponse {})
    );
    // A stop without force is refused while the session runs (spec §4.5).
    let stop = Request::DaemonStop(pb::DaemonStopRequest { force: false });
    assert_eq!(code(&wire.ask(&mut seen, stop).await), pb::ErrorCode::PermissionDenied);
    // The connection is still good.
    assert_eq!(
        wire.call(Request::Ping(pb::PingRequest { nonce: 3 })).await,
        Reply::Ping(pb::PingResponse { nonce: 3 })
    );
    sessions.finish().await;
}

/// C-1.5: a repeated create starts one shell, a repeated input is typed once, a key used for
/// another request is refused, and a key of another length too.
#[tokio::test]
async fn operation_ids_make_retries_harmless() {
    let (pty_sessions, pty) = echo_sessions(test_settings());
    let sessions = SessionRig::with(Limits::default(), pty_sessions);
    let (mut wire, _task) = sessions.rig.client().await;
    let mut seen = Seen::default();
    let create_key = [1u8; 16];
    let first = match wire.ask_keyed(&mut seen, &create_key, create_request(80, 24)).await {
        Reply::SessionCreate(created) => created.session.unwrap(),
        other => panic!("unexpected reply {other:?}"),
    };
    // The retry, as after a lost connection: on a second connection.
    let (mut other, _other_task) = sessions.rig.client().await;
    let again = match other.ask_keyed(&mut seen, &create_key, create_request(80, 24)).await {
        Reply::SessionCreate(created) => created.session.unwrap(),
        other => panic!("unexpected reply {other:?}"),
    };
    assert_eq!(again.session_id, first.session_id);
    assert_eq!(lock(&sessions.rig.hub).sessions().count(), 1);
    let id = TerminalSessionId::from_bytes(&first.session_id).unwrap();
    let handle = sessions.handle(id);
    let deadline = std::time::Instant::now() + STEP;
    while handle.info().state == console_domain::SessionState::Creating {
        assert!(std::time::Instant::now() < deadline, "the session did not start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(pty.spawned(), 1, "one shell");

    // Input: typed once, the same sequence number twice.
    let input_key = [2u8; 16];
    let input = || {
        Request::SessionInput(pb::SessionInputRequest {
            session_id: first.session_id.clone(),
            data: b"abc".to_vec(),
        })
    };
    let seq1 = wire.ask_keyed(&mut seen, &input_key, input()).await;
    let seq2 = other.ask_keyed(&mut seen, &input_key, input()).await;
    assert_eq!(seq1, seq2);
    assert_eq!(seq1, Reply::SessionInput(pb::SessionInputResponse { input_seq: 1 }));
    let next = wire.ask(&mut seen, input()).await;
    assert_eq!(
        next,
        Reply::SessionInput(pb::SessionInputResponse { input_seq: 2 }),
        "the retry took no number"
    );
    assert_eq!(handle.stats().inputs_accepted, 2);

    // A key reused for another kind of request, or another session, or of a wrong length.
    let terminate = Request::SessionTerminate(pb::SessionTerminateRequest {
        session_id: first.session_id.clone(),
        force: false,
    });
    assert_eq!(
        code(&wire.ask_keyed(&mut seen, &input_key, terminate).await),
        pb::ErrorCode::InvalidRequest
    );
    let elsewhere = Request::SessionInput(pb::SessionInputRequest {
        session_id: TerminalSessionId::new().to_bytes().to_vec(),
        data: b"abc".to_vec(),
    });
    assert_eq!(
        code(&wire.ask_keyed(&mut seen, &input_key, elsewhere).await),
        pb::ErrorCode::InvalidRequest
    );
    assert_eq!(
        code(&wire.ask_keyed(&mut seen, &[9; 8], input()).await),
        pb::ErrorCode::InvalidRequest
    );
    // Other requests ignore the key.
    let list = Request::SessionList(pb::SessionListRequest {});
    assert!(matches!(wire.ask_keyed(&mut seen, &input_key, list).await, Reply::SessionList(_)));

    // A refused request is not remembered: its retry tries again.
    let refused_key = [3u8; 16];
    let unknown = Request::SessionInput(pb::SessionInputRequest {
        session_id: TerminalSessionId::new().to_bytes().to_vec(),
        data: b"x".to_vec(),
    });
    assert_eq!(
        code(&wire.ask_keyed(&mut seen, &refused_key, unknown).await),
        pb::ErrorCode::NotFound
    );
    let seq = wire.ask_keyed(&mut seen, &refused_key, input()).await;
    assert_eq!(seq, Reply::SessionInput(pb::SessionInputResponse { input_seq: 3 }));
    sessions.finish().await;
}

/// Spec §4.5: a connection that goes ends no session, and its subscriptions go with it. A
/// client that returns resumes by sequence number.
#[tokio::test]
async fn a_disconnect_detaches_and_a_returning_client_resumes() {
    let sessions = SessionRig::new(Limits::default(), test_settings());
    let (mut wire, task) = sessions.rig.client().await;
    let mut seen = Seen::default();
    let created = wire.create(&mut seen).await;
    let (_, mut last) = wire.subscribe_document(&mut seen, &created.document_id, 0).await;
    wire.input(&mut seen, &created.session_id, "before\r").await;
    wire.until(&mut seen, "the echo", |seen| seen.saw_text("before")).await;
    last = seen.seqs.last().copied().unwrap_or(last);
    drop(wire);
    tokio::time::timeout(STEP, task).await.expect("closed").expect("no panic");

    let id = TerminalSessionId::from_bytes(&created.session_id).unwrap();
    let handle = sessions.handle(id);
    assert_eq!(handle.info().state, console_domain::SessionState::Running);
    // The subscription is gone from the publisher too (checked through a new client).
    let (mut back, _task) = sessions.rig.client().await;
    let mut seen = Seen::default();
    back.input(&mut seen, &created.session_id, "after\r").await;
    let (snapshot, resume) = back.subscribe_document(&mut seen, &created.document_id, last).await;
    assert!(!snapshot, "the log reaches back: a replay");
    assert_eq!(resume, last);
    back.until(&mut seen, "the rows typed while away", |seen| seen.saw_text("after")).await;
    assert!(seen.seqs.first().is_some_and(|seq| *seq == last + 1), "{:?}", seen.seqs);
    sessions.finish().await;
}

/// Spec §6.4, M-06: a client that does not read is disconnected, its subscriptions are
/// removed, and neither the session nor another client is slowed down. What the daemon holds
/// for it stays within the stated bound.
#[tokio::test]
async fn a_client_that_does_not_read_is_kicked_and_bounded() {
    // Fewer frames than by default, so that the kick comes within a few floods.
    let limits = Limits { outbound_queue_frames: 128, ..Limits::default() };
    let sessions = SessionRig::new(limits.clone(), test_settings());
    let (mut good, _task) = sessions.rig.client().await;
    let mut seen = Seen::default();
    let created = good.create(&mut seen).await;
    good.subscribe_document(&mut seen, &created.document_id, 0).await;

    // The slow client: a small pipe, subscribes, and then never reads again.
    let (mut slow, slow_task) = sessions.rig.accept(4 * 1024);
    slow.hello().await;
    let request = pb::DocumentSubscribeRequest {
        document_id: created.document_id.clone(),
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 16,
            ..Default::default()
        }),
        cols: 80,
        ..Default::default()
    };
    slow.send(Request::DocumentSubscribe(request)).await;
    let watch = slow.send(Request::SessionSubscribe(pb::SessionSubscribeRequest {})).await;
    assert!(watch > 0);
    let slow_outlet = {
        let deadline = std::time::Instant::now() + STEP;
        loop {
            if let Some(outlet) = lock(&sessions.rig.hub).outlet(2) {
                break outlet;
            }
            assert!(std::time::Instant::now() < deadline, "the slow client never joined");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    // Floods of output; the good client reads everything.
    let id = TerminalSessionId::from_bytes(&created.session_id).unwrap();
    let handle = sessions.handle(id);
    for round in 0..400 {
        good.input(&mut seen, &created.session_id, "flood 2000\r").await;
        // Many small changes: one sequence number each, and a small delta for the slow one.
        for _ in 0..50 {
            good.input(&mut seen, &created.session_id, "x").await;
        }
        good.input(&mut seen, &created.session_id, "\r").await;
        good.until(&mut seen, "the flood's end", |seen| {
            seen.saw_text(&format!("flood line {:08}", 1999))
        })
        .await;
        seen.rows.clear();
        eprintln!(
            "round {round}: slow client holds {:?} frames, {} bytes; {} seqs so far",
            slow_outlet.backlog(),
            slow_outlet.queued_bytes(),
            seen.seqs.len()
        );
        if slow_outlet.was_kicked() && round >= 2 {
            break;
        }
    }
    assert!(slow_outlet.was_kicked(), "the slow client was not disconnected");
    tokio::time::timeout(STEP, slow_task)
        .await
        .expect("the slow connection ended")
        .expect("no panic");
    // The stream bound, plus the replies that may still be queued behind it.
    let bound = limits.outbound_queue_bytes + limits.reply_pause_bytes;
    let peak = slow_outlet.peak_bytes();
    eprintln!("peak bytes queued for the slow client: {peak} (bound {bound})");
    assert!(peak <= bound, "{peak} > {bound}");
    // Its subscription is gone; the good client still gets everything, and the session runs.
    good.input(&mut seen, &created.session_id, "still here\r").await;
    good.until(&mut seen, "the echo after the kick", |seen| seen.saw_text("still here")).await;
    assert_eq!(handle.info().state, console_domain::SessionState::Running);
    assert_eq!(handle.stats().reader_pauses, 0, "the slow client never held the session back");
    drop(slow);
    sessions.finish().await;
}

/// C-1.5 handshake facts: the instance id, and the capabilities.
#[tokio::test]
async fn the_handshake_says_which_process_this_is_and_that_it_serves_sessions() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.accept(64 * 1024);
    let ack = wire.hello().await;
    assert_eq!(ack.daemon_instance_id, INSTANCE);
    assert_eq!(
        ack.capabilities,
        [console_protocol::capability::TOY, console_protocol::capability::SESSIONS]
    );
}

/// C-1.5: an incompatible `Hello` is refused with what the daemon speaks.
#[tokio::test]
async fn an_incompatible_hello_says_what_the_daemon_speaks() {
    let rig = Rig::new(Limits::default());
    let (mut wire, _task) = rig.accept(64 * 1024);
    let unknown = console_protocol::ProtocolVersion::new(99, 0);
    let hello = console_protocol::handshake::hello(pb::ClientKind::Cli, "x", &[unknown], &[]);
    let reply = wire.call(Request::Hello(hello)).await;
    let Reply::Error(error) = reply else { panic!("unexpected reply {reply:?}") };
    assert_eq!(error.code, pb::ErrorCode::IncompatibleVersion as i32);
    assert_eq!(error.daemon_version, "1.2.3");
    assert_eq!(
        error.daemon_supported,
        DAEMON_SUPPORTED.iter().copied().map(pb::ProtocolVersion::from).collect::<Vec<_>>()
    );
}

// --- review round 1 -------------------------------------------------------------------------

use std::sync::atomic::AtomicBool;

use crate::sessions::tests::EchoPty;

/// A rig over the scripted terminal, with the host at hand.
fn echo_rig(limits: Limits, settings: SessionSettings) -> (SessionRig, Arc<EchoPty>) {
    let (sessions, pty) = echo_sessions(settings);
    (SessionRig::with(limits, sessions), pty)
}

impl Wire {
    async fn create_session(&mut self, seen: &mut Seen) -> pb::SessionInfo {
        let created = self.create(seen).await;
        let id = created.session_id.clone();
        self.until(seen, "the session to run", |seen| {
            seen.events
                .iter()
                .any(|event| event.session_id == id && state(event) == pb::SessionState::Running)
        })
        .await;
        created
    }

    async fn status(&mut self, seen: &mut Seen) -> pb::DaemonStatusResponse {
        match self.ask(seen, Request::DaemonStatus(pb::DaemonStatusRequest {})).await {
            Reply::DaemonStatus(status) => status,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    async fn list(&mut self, seen: &mut Seen) -> Vec<pb::SessionInfo> {
        match self.ask(seen, Request::SessionList(pb::SessionListRequest {})).await {
            Reply::SessionList(list) => list.sessions,
            other => panic!("unexpected reply {other:?}"),
        }
    }

    async fn resize(
        &mut self,
        seen: &mut Seen,
        session: &[u8],
        cols: u32,
        rows: u32,
    ) -> (u32, u32) {
        let request = pb::SessionResizeRequest { session_id: session.to_vec(), cols, rows };
        match self.ask(seen, Request::SessionResize(request)).await {
            Reply::SessionResize(size) => (size.cols, size.rows),
            other => panic!("unexpected reply {other:?}"),
        }
    }
}

fn ended(seen: &Seen, session: &[u8]) -> Option<pb::SessionInfo> {
    seen.events
        .iter()
        .rev()
        .find(|event| event.session_id == session && state(event) == pb::SessionState::Exited)
        .cloned()
}

/// Review finding 2: a sink that panics is replaced; the hub keeps hearing the session (its
/// end, the live count), and a stop without force is not refused for good.
#[tokio::test]
async fn a_sink_that_panics_is_replaced_and_the_hub_keeps_hearing_the_session() {
    let (mut sessions, _pty) = echo_sessions(test_settings());
    let fault = Arc::new(AtomicBool::new(false));
    sessions.sink_fault = Some(Arc::clone(&fault));
    let rig = SessionRig::with(Limits::default(), sessions);
    let (mut watcher, _task) = rig.rig.client().await;
    let mut seen = Seen::default();
    watcher.watch(&mut seen).await;
    let created = watcher.create_session(&mut seen).await;
    let (mut reader, reader_task) = rig.rig.client().await;
    let mut read = Seen::default();
    reader.subscribe_document(&mut read, &created.document_id, 0).await;

    fault.store(true, std::sync::atomic::Ordering::SeqCst);
    watcher.input(&mut seen, &created.session_id, "boom\r").await;
    // The subscriber starts again: its connection ends, it subscribes anew and gets a
    // snapshot.
    tokio::time::timeout(STEP, reader_task)
        .await
        .expect("the subscriber was reset")
        .expect("no panic");
    let id = TerminalSessionId::from_bytes(&created.session_id).unwrap();
    let handle = sessions_handle(&rig, id);
    let deadline = std::time::Instant::now() + STEP;
    while handle.info().sink_failed {
        assert!(std::time::Instant::now() < deadline, "no new sink was attached");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (mut again, _task) = rig.rig.client().await;
    let mut read = Seen::default();
    let (snapshot, _) = again.subscribe_document(&mut read, &created.document_id, 0).await;
    assert!(snapshot);
    watcher.input(&mut seen, &created.session_id, "after the fault\r").await;
    again.until(&mut read, "rows from the new sink", |read| read.saw_text("after the fault")).await;

    // The hub still hears the session: its end, and so the live count.
    watcher.input(&mut seen, &created.session_id, "exit\r").await;
    let session = created.session_id.clone();
    watcher.until(&mut seen, "the exit", |seen| ended(seen, &session).is_some()).await;
    assert_eq!(watcher.status(&mut seen).await.live_resource_count, 0);
    let stop =
        watcher.ask(&mut seen, Request::DaemonStop(pb::DaemonStopRequest { force: false })).await;
    assert_eq!(stop, Reply::DaemonStop(pb::DaemonStopResponse {}));
    rig.finish().await;
}

/// Review round 2, finding 2: a sink whose resynchronisation panics too is replaced at most
/// `MAX_REATTACH` times; then the document is given up (`INTERNAL`), and the session's state
/// is still reported: its end, the live count, a stop without force.
#[tokio::test]
async fn a_sink_that_keeps_failing_is_given_up_and_the_state_still_reported() {
    let (mut sessions, _pty) = echo_sessions(test_settings());
    let fault = Arc::new(AtomicBool::new(false));
    sessions.sink_fault = Some(Arc::clone(&fault));
    sessions.attach_fault = Some(Arc::new(AtomicBool::new(true)));
    let rig = SessionRig::with(Limits::default(), sessions);
    let (mut watcher, _task) = rig.rig.client().await;
    let mut seen = Seen::default();
    watcher.watch(&mut seen).await;
    let created = watcher.create_session(&mut seen).await;

    fault.store(true, std::sync::atomic::Ordering::SeqCst);
    watcher.input(&mut seen, &created.session_id, "boom\r").await;
    let id = TerminalSessionId::from_bytes(&created.session_id).unwrap();
    let handle = sessions_handle(&rig, id);
    // The panics stop: the state-only sink is attached after the last attempt.
    let deadline = std::time::Instant::now() + STEP;
    let subscribe = || {
        Request::DocumentSubscribe(pb::DocumentSubscribeRequest {
            document_id: created.document_id.clone(),
            cols: 80,
            ..Default::default()
        })
    };
    loop {
        let reply = watcher.ask(&mut seen, subscribe()).await;
        if matches!(&reply, Reply::Error(error) if error.code == pb::ErrorCode::Internal as i32) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the document was not given up: {reply:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let deadline = std::time::Instant::now() + STEP;
    while handle.info().sink_failed {
        assert!(std::time::Instant::now() < deadline, "no sink is attached");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!handle.info().sink_failed, "the state-only sink does not fail");

    watcher.input(&mut seen, &created.session_id, "exit\r").await;
    let session = created.session_id.clone();
    watcher.until(&mut seen, "the exit", |seen| ended(seen, &session).is_some()).await;
    assert_eq!(watcher.status(&mut seen).await.live_resource_count, 0);
    let stop =
        watcher.ask(&mut seen, Request::DaemonStop(pb::DaemonStopRequest { force: false })).await;
    assert_eq!(stop, Reply::DaemonStop(pb::DaemonStopResponse {}));
    rig.finish().await;
}

fn sessions_handle(rig: &SessionRig, id: TerminalSessionId) -> console_mux::session::SessionHandle {
    rig.handle(id)
}

/// Review finding 3: the whole shutdown stays inside its budget although a terminal is held
/// by something outside the session.
#[tokio::test]
async fn the_shutdown_is_bounded_when_a_terminal_is_held() {
    // The production settings: the drain grace is what the budget leaves.
    let settings = SessionSettings::new(std::env::temp_dir().join("consoled-test-unused"));
    let (rig, pty) = echo_rig(Limits::default(), settings);
    let (mut wire, _task) = rig.rig.client().await;
    let mut seen = Seen::default();
    wire.watch(&mut seen).await;
    let created = wire.create_session(&mut seen).await;
    wire.subscribe_document(&mut seen, &created.document_id, 0).await;
    wire.input(&mut seen, &created.session_id, "hold\r").await;
    wire.until(&mut seen, "the hold", |seen| seen.saw_text("hold")).await;
    let asked = std::time::Instant::now();
    lock(&rig.rig.hub).request_stop(crate::hub::StopReason::Requested);
    rig.pump.abort();
    let runtime = lock(&rig.rig.hub).sessions().runtime();
    let (joined, took) = tokio::task::spawn_blocking(move || {
        let joined = crate::sessions::Sessions::finish(
            runtime,
            asked + crate::SESSION_STOP_GRACE,
            asked + crate::sessions::SHUTDOWN_BUDGET,
        );
        (joined, asked.elapsed())
    })
    .await
    .expect("finished");
    eprintln!("shutdown with a held terminal: {took:?}, every thread joined: {joined}");
    assert!(took <= crate::sessions::SHUTDOWN_BUDGET + Duration::from_millis(300), "{took:?}");
    assert!(took < Duration::from_secs(5), "inside Windows' CLOSE_GRACE: {took:?}");
    pty.release_all();
}

/// The brief: a full input queue is `QUOTA_EXCEEDED`, never a silent drop.
#[tokio::test]
async fn a_full_input_queue_is_quota_exceeded() {
    let mut settings = test_settings();
    settings.limits.input_queue_bytes = 64;
    let (rig, pty) = echo_rig(Limits::default(), settings);
    let (mut wire, _task) = rig.rig.client().await;
    let mut seen = Seen::default();
    wire.watch(&mut seen).await;
    let created = wire.create_session(&mut seen).await;
    wire.subscribe_document(&mut seen, &created.document_id, 0).await;
    wire.input(&mut seen, &created.session_id, "stall\r").await;
    wire.until(&mut seen, "the stall", |seen| seen.saw_text("stall")).await;
    let forty = "y".repeat(40);
    let first = wire.input(&mut seen, &created.session_id, &forty).await;
    assert_eq!(first, Reply::SessionInput(pb::SessionInputResponse { input_seq: 2 }));
    let full = wire.input(&mut seen, &created.session_id, &forty).await;
    assert_eq!(code(&full), pb::ErrorCode::QuotaExceeded);
    pty.release_all();
    // Nothing was dropped: the next input after the queue drained gets the next number.
    let deadline = std::time::Instant::now() + STEP;
    let next = loop {
        match wire.input(&mut seen, &created.session_id, "z").await {
            Reply::SessionInput(response) => break response.input_seq,
            _ => assert!(std::time::Instant::now() < deadline, "the queue never drained"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(next, 3, "the refused input took no number");
    rig.finish().await;
}

/// The brief: ended sessions are kept up to the limit, the oldest removed first; requests
/// for a removed session are `NOT_FOUND`; a forced terminate ends at once.
#[tokio::test]
async fn ended_sessions_are_retained_up_to_the_limit_and_then_not_found() {
    let mut settings = test_settings();
    settings.max_ended = 1;
    let (rig, _pty) = echo_rig(Limits::default(), settings);
    let (mut wire, _task) = rig.rig.client().await;
    let mut seen = Seen::default();
    wire.watch(&mut seen).await;
    let first = wire.create_session(&mut seen).await;
    let second = wire.create_session(&mut seen).await;
    // Forced: the scripted terminal's kill ends it with code 1.
    let force = |session: &[u8]| {
        Request::SessionTerminate(pb::SessionTerminateRequest {
            session_id: session.to_vec(),
            force: true,
        })
    };
    let terminated = wire.ask(&mut seen, force(&first.session_id)).await;
    assert!(matches!(terminated, Reply::SessionTerminate(_)), "{terminated:?}");
    let id = first.session_id.clone();
    wire.until(&mut seen, "the forced end", |seen| ended(seen, &id).is_some()).await;
    let exit = ended(&seen, &first.session_id).unwrap().exit;
    assert_eq!(exit, Some(pb::ExitStatus { status: Some(pb::exit_status::Status::Code(1)) }));
    assert_eq!(wire.list(&mut seen).await.len(), 2, "one ended session is kept");

    wire.input(&mut seen, &second.session_id, "exit\r").await;
    let id = second.session_id.clone();
    wire.until(&mut seen, "the second exit", |seen| ended(seen, &id).is_some()).await;
    let list = wire.list(&mut seen).await;
    assert_eq!(list.len(), 1, "the oldest ended session was removed");
    assert_eq!(list[0].session_id, second.session_id);

    let rows = pb::BlockRowsRequest {
        document_id: first.document_id.clone(),
        block_id: console_domain::BlockId::new().to_bytes().to_vec(),
        first_row: 0,
        max_rows: 1,
        cols: 80,
    };
    assert_eq!(code(&wire.ask(&mut seen, Request::BlockRows(rows)).await), pb::ErrorCode::NotFound);
    assert_eq!(code(&wire.input(&mut seen, &first.session_id, "x").await), pb::ErrorCode::NotFound);
    rig.finish().await;
}

/// The brief: `SessionEvent` on title, working directory, and mode changes.
#[tokio::test]
async fn title_cwd_and_mode_changes_are_session_events() {
    let (rig, _pty) = echo_rig(Limits::default(), test_settings());
    let (mut wire, _task) = rig.rig.client().await;
    let mut seen = Seen::default();
    wire.watch(&mut seen).await;
    let created = wire.create_session(&mut seen).await;
    wire.input(&mut seen, &created.session_id, "esc\r").await;
    wire.until(&mut seen, "the title", |seen| {
        seen.events.iter().any(|event| event.title == "m123 title")
    })
    .await;
    wire.until(&mut seen, "bracketed paste", |seen| {
        seen.events
            .iter()
            .any(|event| event.modes.as_ref().is_some_and(|modes| modes.bracketed_paste))
    })
    .await;
    wire.until(&mut seen, "the working directory", |seen| {
        seen.events
            .iter()
            .any(|event| event.cwd.as_ref().is_some_and(|cwd| cwd.path.contains("m123")))
    })
    .await;
    rig.finish().await;
}

/// Spec §6.3: only the size authority (the client that typed last) resizes; another client
/// is answered with the size in effect, unchanged.
#[tokio::test]
async fn only_the_size_authority_resizes() {
    let (rig, _pty) = echo_rig(Limits::default(), test_settings());
    let (mut typist, _task) = rig.rig.client().await;
    let (mut other, _other_task) = rig.rig.client().await;
    let mut seen = Seen::default();
    typist.watch(&mut seen).await;
    let created = typist.create_session(&mut seen).await;
    typist.input(&mut seen, &created.session_id, "x").await;
    let mut other_seen = Seen::default();
    assert_eq!(other.resize(&mut other_seen, &created.session_id, 100, 40).await, (80, 24));
    assert_eq!(typist.resize(&mut seen, &created.session_id, 100, 40).await, (100, 40));
    rig.finish().await;
}

/// Review finding 5: one byte budget per client across documents. Three documents send
/// their snapshots to one client that does not read: what the daemon holds for it stays
/// within `Limits::max_client_bytes`.
#[tokio::test]
async fn three_snapshots_to_one_slow_client_stay_within_its_budget() {
    let limits = Limits {
        outbound_queue_bytes: 256 * 1024,
        reply_pause_bytes: 128 * 1024,
        ..Limits::default()
    };
    let (rig, _pty) = echo_rig(limits.clone(), test_settings());
    let (mut good, _task) = rig.rig.client().await;
    let mut seen = Seen::default();
    good.watch(&mut seen).await;
    let mut documents = Vec::new();
    for _ in 0..3 {
        let created = good.create_session(&mut seen).await;
        good.input(&mut seen, &created.session_id, "blocks 3000\r").await;
        let handle = rig.handle(TerminalSessionId::from_bytes(&created.session_id).unwrap());
        let deadline = std::time::Instant::now() + STEP * 3;
        loop {
            let reply = handle.call(|engine| engine.document().len()).unwrap();
            let blocks = reply.wait(STEP).unwrap();
            if blocks >= 6000 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "only {blocks} blocks");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        documents.push(created.document_id);
    }

    let (mut slow, slow_task) = rig.rig.accept(4 * 1024);
    slow.hello().await;
    for document in &documents {
        let request = pb::DocumentSubscribeRequest {
            document_id: document.clone(),
            window: Some(pb::ViewportWindow {
                follow_tail: true,
                tail_blocks: 16,
                ..Default::default()
            }),
            cols: 80,
            ..Default::default()
        };
        slow.send(Request::DocumentSubscribe(request)).await;
    }
    let outlet = {
        let deadline = std::time::Instant::now() + STEP;
        loop {
            if let Some(outlet) = lock(&rig.rig.hub).outlet(2) {
                break outlet;
            }
            assert!(std::time::Instant::now() < deadline, "the slow client never joined");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    // The snapshots page while the client does not read: the daemon holds back or
    // disconnects it, and never holds more than the budget.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !outlet.was_kicked() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let peak = outlet.peak_bytes();
    eprintln!(
        "three snapshots to a slow client: peak {peak} bytes, kicked {}",
        outlet.was_kicked()
    );
    assert!(peak <= limits.max_client_bytes(), "{peak} > {}", limits.max_client_bytes());
    assert!(peak > limits.max_client_bytes() / 4, "the snapshots did fill the queue: {peak}");
    drop(slow);
    let _ = tokio::time::timeout(STEP, slow_task).await;
    rig.finish().await;
}
