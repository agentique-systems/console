//! A scripted stand-in for the daemon, for this crate's tests (spec §6.5).
//!
//! It serves a real endpoint (a named pipe or a Unix socket, under a channel name that is
//! unique per test) inside the test process, on a thread of its own, and answers every frame
//! the client sends as its script says. Nothing here starts a process.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use console_domain::{DocumentId, ResourceId, SurfaceId};
use console_platform::ipc::{Connection, FrameReader, Listener, blocking};
use console_protocol::handshake::{accept_hello, hello_ack};
use console_protocol::version::DAEMON_SUPPORTED;
use console_protocol::{Channel, FrameCodec, RemoteError, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;
use tokio::io::AsyncWriteExt;

use crate::client::{Client, Tunables};
use crate::options::ClientOptions;

/// Generous: the machine may be busy building.
pub(crate) const STEP: Duration = Duration::from_secs(20);

pub(crate) fn unique_channel(tag: &str) -> Channel {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("t-cl-{tag}-{}-{n}", std::process::id())).expect("valid channel")
}

pub(crate) fn options(channel: &Channel) -> ClientOptions {
    ClientOptions::new(channel.clone(), pb::ClientKind::Cli)
}

/// What the scripted daemon does with one request.
pub(crate) enum Act {
    /// Write these frames, in order, and go on reading. An empty list answers nothing.
    Send(Vec<pb::ServerFrame>),
    /// Write these frames, in order, then close the connection.
    SendThenClose(Vec<pb::ServerFrame>),
    /// Write these bytes as they are.
    Raw(Vec<u8>),
    /// Close the connection.
    Close,
    /// Keep the connection open, never answer, and read nothing further.
    Silence,
    /// Write these frames, each after its pause (reading nothing in the meantime), then go on
    /// reading: a daemon that sends something on its own later.
    Paced(Vec<(Duration, pb::ServerFrame)>),
}

pub(crate) type Script = Arc<dyn Fn(&pb::ClientFrame) -> Act + Send + Sync>;

/// An in-process stand-in for the daemon that follows a script. It lives on its own
/// thread, because the client under test blocks the test's thread.
pub(crate) struct FakeDaemon {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeDaemon {
    pub(crate) fn start(channel: &Channel, script: Script) -> FakeDaemon {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (ready, bound) = std::sync::mpsc::channel();
        let channel = channel.clone();
        let thread = std::thread::spawn(move || {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let mut listener = Listener::bind(&channel).expect("bind");
                ready.send(()).unwrap();
                tokio::spawn(async move {
                    while let Ok(connection) = listener.accept().await {
                        tokio::spawn(follow(connection, Arc::clone(&script)));
                    }
                });
                let _ = stopped.await;
            });
        });
        bound.recv_timeout(STEP).expect("the fake daemon did not bind");
        FakeDaemon { stop: Some(stop), thread: Some(thread) }
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The wire form of one frame.
pub(crate) fn encode(frame: &pb::ServerFrame) -> Vec<u8> {
    let mut writer = blocking::FrameWriter::new(Vec::new(), FrameCodec::new());
    writer.write(frame).expect("encode");
    writer.get_ref().clone()
}

pub(crate) async fn follow(connection: Connection, script: Script) {
    let (read_half, mut write_half) = tokio::io::split(connection);
    let mut reader = FrameReader::new(read_half, FrameCodec::new());
    while let Ok(Some(frame)) = reader.read::<pb::ClientFrame>().await {
        let (bytes, close): (Vec<u8>, bool) = match script(&frame) {
            Act::Send(frames) => (frames.iter().flat_map(encode).collect(), false),
            Act::SendThenClose(frames) => (frames.iter().flat_map(encode).collect(), true),
            Act::Raw(bytes) => (bytes, false),
            Act::Close => return,
            Act::Silence => std::future::pending().await,
            Act::Paced(frames) => {
                for (pause, frame) in frames {
                    tokio::time::sleep(pause).await;
                    if write_half.write_all(&encode(&frame)).await.is_err() {
                        return;
                    }
                }
                continue;
            }
        };
        if write_half.write_all(&bytes).await.is_err() || close {
            return;
        }
    }
}

pub(crate) fn frame(request_id: u64, body: Reply) -> pb::ServerFrame {
    pb::ServerFrame { request_id, body: Some(body) }
}

pub(crate) fn error(request_id: u64, error: RemoteError) -> Act {
    Act::Send(vec![frame(request_id, Reply::Error(error.into()))])
}

/// The acknowledgement a real daemon for `channel` would send, without an instance id.
pub(crate) fn ack(request: &pb::ClientFrame, channel: &Channel) -> pb::ServerFrame {
    let Some(Request::Hello(hello)) = &request.body else { panic!("expected a Hello") };
    let accepted = accept_hello(hello, DAEMON_SUPPORTED).expect("an acceptable Hello");
    let ack = hello_ack(&accepted, "7.7.7", &["toy.v1"], channel, 4321);
    frame(request.request_id, Reply::HelloAck(ack))
}

/// A script that shakes hands like a daemon for `channel` and leaves the rest to `rest`.
pub(crate) fn after_handshake(
    channel: &Channel,
    rest: impl Fn(&pb::ClientFrame) -> Act + Send + Sync + 'static,
) -> Script {
    let channel = channel.clone();
    Arc::new(move |request| match &request.body {
        Some(Request::Hello(_)) => Act::Send(vec![ack(request, &channel)]),
        _ => rest(request),
    })
}

/// Connects with short time limits, so the tests of the limits do not take minutes.
pub(crate) fn connect_with(channel: &Channel, tunables: Tunables) -> Client {
    let stream = blocking::connect(channel).expect("connect");
    Client::establish_with(stream, &options(channel), Instant::now() + STEP, None, tunables)
        .expect("handshake")
}

// --- session and document frames ---------------------------------------------------------------

/// A session description with every field set, for a new session.
pub(crate) fn wire_session() -> pb::SessionInfo {
    pb::SessionInfo {
        session_id: ResourceId::new().to_bytes().to_vec(),
        surface_id: SurfaceId::new().to_bytes().to_vec(),
        document_id: DocumentId::new().to_bytes().to_vec(),
        state: pb::SessionState::Exited as i32,
        exit: Some(pb::ExitStatus { status: Some(pb::exit_status::Status::Code(3)) }),
        cols: 120,
        rows: 40,
        launch: Some(pb::LaunchSpec {
            env: Some(pb::ExecEnv { wsl_distro: "Ubuntu".into() }),
            program: "/bin/bash".into(),
            args: vec!["-l".into()],
            cwd: Some(pb::EnvPath { wsl_distro: "Ubuntu".into(), path: "/srv".into() }),
            env_overrides: vec![pb::EnvVar { name: "A".into(), value: "b".into() }],
        }),
        title: "a title".into(),
        cwd: Some(pb::EnvPath { wsl_distro: String::new(), path: "C:\\src".into() }),
        integrated: true,
        modes: Some(pb::TerminalModes { bracketed_paste: true, mouse: 77, ..Default::default() }),
        verification: pb::SessionVerification::Lost as i32,
        verification_lost_reason: pb::VerificationLostReason::Revoked as i32,
        plain_reason: pb::SessionPlainReason::AccessDenied as i32,
        failure_reason: pb::SessionFailureReason::LimitReached as i32,
        output_incomplete: true,
        terminal_held: true,
        memory_limited: true,
    }
}

/// A running session with this id; `cols` tells descriptions apart.
pub(crate) fn running_session(session: ResourceId, cols: u32) -> pb::SessionInfo {
    pb::SessionInfo {
        session_id: session.to_bytes().to_vec(),
        state: pb::SessionState::Running as i32,
        cols,
        rows: 24,
        ..Default::default()
    }
}

/// The stream frame for a session event; `cols` tells events apart.
pub(crate) fn session_event(session: ResourceId, cols: u32) -> pb::ServerFrame {
    let event = pb::SessionEvent { session: Some(running_session(session, cols)) };
    frame(0, Reply::SessionEvent(event))
}

/// The stream frame for a delta of `document` with sequence number `seq` and no ops.
pub(crate) fn delta(document: DocumentId, seq: u64) -> pb::ServerFrame {
    let delta =
        pb::DocumentDelta { document_id: document.to_bytes().to_vec(), seq, ops: Vec::new() };
    frame(0, Reply::DocumentDelta(delta))
}

/// A block description with a fresh id.
pub(crate) fn block() -> pb::BlockInfo {
    pb::BlockInfo {
        block_id: console_domain::BlockId::new().to_bytes().to_vec(),
        kind: "console.command".into(),
        revision: 1,
        ..Default::default()
    }
}

/// Page `page` of a snapshot of `total` blocks that resumes at `resume_seq`, holding `blocks`
/// blocks.
pub(crate) fn snapshot_page(
    request_id: u64,
    page: u32,
    more: bool,
    blocks: usize,
    total: u64,
    resume_seq: u64,
) -> pb::ServerFrame {
    let response = pb::DocumentSubscribeResponse {
        snapshot: true,
        resume_seq,
        blocks: (0..blocks).map(|_| block()).collect(),
        more,
        alt_screen: None,
        page,
        total_blocks: total,
    };
    frame(request_id, Reply::DocumentSubscribe(response))
}

/// A subscribe reply that is a replay: no snapshot, the deltas after `resume_seq` follow.
pub(crate) fn replay(request_id: u64, resume_seq: u64) -> pb::ServerFrame {
    let response =
        pb::DocumentSubscribeResponse { snapshot: false, resume_seq, ..Default::default() };
    frame(request_id, Reply::DocumentSubscribe(response))
}

/// A subscribe request for `document` at width `cols`.
pub(crate) fn subscribe_request(document: DocumentId, cols: u32) -> pb::DocumentSubscribeRequest {
    pb::DocumentSubscribeRequest {
        document_id: document.to_bytes().to_vec(),
        last_seq: 0,
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 50,
            ..Default::default()
        }),
        cols,
        force_snapshot: false,
        layout_cols: 0,
    }
}

/// A row request for `max_rows` rows of a block of `document` from `first_row`.
pub(crate) fn rows_request(
    document: DocumentId,
    first_row: u64,
    max_rows: u32,
) -> pb::BlockRowsRequest {
    pb::BlockRowsRequest {
        document_id: document.to_bytes().to_vec(),
        block_id: console_domain::BlockId::new().to_bytes().to_vec(),
        first_row,
        max_rows,
        cols: 80,
    }
}

/// The answer to `request` with `rows` rows at `revision`.
pub(crate) fn rows_response(
    request_id: u64,
    request: &pb::BlockRowsRequest,
    rows: usize,
    revision: u64,
) -> pb::ServerFrame {
    let response = pb::BlockRowsResponse {
        revision,
        row_count: 1_000,
        first_row: request.first_row,
        rows: (0..rows)
            .map(|n| pb::Row { text: format!("row {n}"), ..Default::default() })
            .collect(),
    };
    frame(request_id, Reply::BlockRows(response))
}

/// A window request for `document` at width `cols`.
pub(crate) fn window_request(document: DocumentId, cols: u32) -> pb::DocumentSetWindowRequest {
    pb::DocumentSetWindowRequest {
        document_id: document.to_bytes().to_vec(),
        window: Some(pb::ViewportWindow {
            follow_tail: true,
            tail_blocks: 20,
            ..Default::default()
        }),
        cols,
    }
}

/// The answer to a window request: the window as asked, at width `cols`.
pub(crate) fn window_response(
    request_id: u64,
    request: &pb::DocumentSetWindowRequest,
    cols: u32,
) -> pb::ServerFrame {
    let response = pb::DocumentSetWindowResponse { window: request.window.clone(), cols };
    frame(request_id, Reply::DocumentSetWindow(response))
}
