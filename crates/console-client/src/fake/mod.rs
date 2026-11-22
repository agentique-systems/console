//! Stand-ins for the daemon, for tests of this crate and of its users (the GUI): feature
//! `fake` (spec §7.2, §7.4, §7.5).
//!
//! Each serves a real endpoint (a named pipe or a Unix socket, under a channel name that is
//! unique per test) inside the test process, on a thread of its own, so a [`Client`] connects to
//! it as to `consoled`. Nothing here starts a process.
//!
//! * [`FakeDaemon`] answers every frame the client sends as its [`Script`] says: for tests of
//!   the protocol's corner cases.
//! * [`NotebookDaemon`] serves notebook surfaces the way `consoled` does: document snapshot
//!   and deltas, output lines, live screens, input, resize, completion, history, kernel
//!   session status, and every request of client protocol 2.3 (run marks and batches, runbook
//!   import, items and assets, workspace settings, the workbench stream, profiles, paths and
//!   links); the test changes its state and sees what the client sent.

mod notebook;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use console_platform::ipc::{Connection, FrameReader, Listener, blocking};
use console_protocol::Channel;
use console_protocol::client::{ACCEPTED_KINDS, DAEMON_SUPPORTED, pb};
use console_protocol::common::handshake::{ClientKind, DaemonInstanceId, accept_hello, hello_ack};
use console_protocol::common::{RemoteError, codec};
use tokio::io::AsyncWriteExt;

use crate::client::{Answer, Request};
use crate::options::ClientOptions;

pub use notebook::NotebookDaemon;

/// How long a test waits for a step of a stand-in: generous, because the machine may be busy
/// building.
pub const STEP: Duration = Duration::from_secs(20);

/// A channel name that no other test of this process or another uses.
#[must_use]
pub fn unique_channel(tag: &str) -> Channel {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("t-cl-{tag}-{}-{n}", std::process::id())).expect("valid channel")
}

/// Options for a CLI client of `channel` that never starts a daemon.
#[must_use]
pub fn options(channel: &Channel) -> ClientOptions {
    ClientOptions::new(channel.clone(), ClientKind::Cli)
}

/// What the scripted daemon does with one request.
pub enum Act {
    /// Write these frames, in order, and go on reading. An empty list answers nothing.
    Send(Vec<pb::ServerMessage>),
    /// Write these bytes as they are.
    Raw(Vec<u8>),
    /// Close the connection.
    Close,
    /// Keep the connection open, never answer, and read nothing further.
    Silence,
}

/// What the scripted daemon does with each request.
pub type Script = Arc<dyn Fn(&pb::ClientMessage) -> Act + Send + Sync>;

/// An in-process stand-in for the daemon that follows a script. It lives on its own thread,
/// because the client under test blocks the test's thread. Dropping it stops it.
pub struct FakeDaemon {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeDaemon {
    /// Serves `channel` with `script`.
    #[must_use]
    pub fn start(channel: &Channel, script: Script) -> FakeDaemon {
        Self::serve(channel, None, script)
    }

    /// A daemon that refuses every connection the way `consoled` does at its connection
    /// limit: it writes `refusal` at once, reads nothing, and closes the connection.
    #[must_use]
    pub fn refusing(channel: &Channel, refusal: &pb::ServerMessage) -> FakeDaemon {
        Self::serve(channel, Some(encode(refusal)), Arc::new(|_| Act::Close))
    }

    fn serve(channel: &Channel, refusal: Option<Vec<u8>>, script: Script) -> FakeDaemon {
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
                    while let Ok(mut connection) = listener.accept().await {
                        match refusal.clone() {
                            Some(bytes) => {
                                tokio::spawn(async move {
                                    let _ = connection.write_all(&bytes).await;
                                    let _ = connection.flush().await;
                                });
                            }
                            None => {
                                tokio::spawn(follow(connection, Arc::clone(&script)));
                            }
                        }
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
#[must_use]
pub fn encode(frame: &pb::ServerMessage) -> Vec<u8> {
    let mut writer = blocking::FrameWriter::new(Vec::new(), codec());
    writer.write(frame).expect("encode");
    writer.get_ref().clone()
}

/// Answers the frames of one connection as `script` says, until the connection ends.
pub(crate) async fn follow(connection: Connection, script: Script) {
    let (read_half, mut write_half) = tokio::io::split(connection);
    let mut reader = FrameReader::new(read_half, codec());
    while let Ok(Some(frame)) = reader.read::<pb::ClientMessage>().await {
        let bytes: Vec<u8> = match script(&frame) {
            Act::Send(frames) => frames.iter().flat_map(encode).collect(),
            Act::Raw(bytes) => bytes,
            Act::Close => return,
            Act::Silence => std::future::pending().await,
        };
        if write_half.write_all(&bytes).await.is_err() {
            return;
        }
    }
}

/// A frame answering request `request_id` (0: a stream message).
#[must_use]
pub fn frame(request_id: u64, body: Answer) -> pb::ServerMessage {
    pb::ServerMessage { request_id, body: Some(body) }
}

/// Answers request `request_id` with `error`.
#[must_use]
pub fn error(request_id: u64, error: RemoteError) -> Act {
    Act::Send(vec![frame(request_id, Answer::Error(error.into()))])
}

/// The acknowledgement a real daemon of instance `instance` for `channel` would send.
#[must_use]
pub fn ack(
    request: &pb::ClientMessage,
    channel: &Channel,
    instance: DaemonInstanceId,
) -> pb::ServerMessage {
    let Some(Request::Hello(hello)) = &request.body else { panic!("expected a Hello") };
    let accepted =
        accept_hello(hello, DAEMON_SUPPORTED, ACCEPTED_KINDS).expect("an acceptable Hello");
    let ack = hello_ack(&accepted, "7.7.7", &["cap.v1"], channel, instance);
    frame(request.request_id, Answer::HelloAck(ack))
}

/// A script that shakes hands like daemon `instance` for `channel` and leaves the rest to
/// `rest`.
pub fn after_handshake_of(
    channel: &Channel,
    instance: DaemonInstanceId,
    rest: impl Fn(&pb::ClientMessage) -> Act + Send + Sync + 'static,
) -> Script {
    let channel = channel.clone();
    Arc::new(move |request| match &request.body {
        Some(Request::Hello(_)) => Act::Send(vec![ack(request, &channel, instance)]),
        _ => rest(request),
    })
}

/// [`after_handshake_of`] for a daemon with a fresh instance ID.
pub fn after_handshake(
    channel: &Channel,
    rest: impl Fn(&pb::ClientMessage) -> Act + Send + Sync + 'static,
) -> Script {
    after_handshake_of(channel, DaemonInstanceId::new(), rest)
}

/// The status a daemon of instance `instance` would answer `request` with.
#[must_use]
pub fn status(request: &pb::ClientMessage, instance: DaemonInstanceId) -> Act {
    let status = pb::DaemonStatusReply {
        daemon_version: "7.7.7".into(),
        channel: String::new(),
        instance_id: instance.to_bytes().to_vec(),
        uptime_ms: 1,
        clients: 1,
        kernel_sessions: 0,
        build: String::new(),
        build_installed_ms: 0,
    };
    Act::Send(vec![frame(request.request_id, Answer::DaemonStatus(status))])
}

/// Connects with short time limits, so the tests of the limits do not take minutes.
#[cfg(test)]
pub(crate) fn connect_with(channel: &Channel, tunables: crate::client::Tunables) -> crate::Client {
    let stream = blocking::connect(channel).expect("connect");
    crate::Client::establish_with(
        stream,
        &options(channel),
        std::time::Instant::now() + STEP,
        None,
        tunables,
    )
    .expect("handshake")
}
