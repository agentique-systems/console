//! Helpers for the tests that run the real `consoled` binary.
//!
//! Every test uses its own channel and its own temporary `--data-dir`, so tests never share an
//! endpoint, a lock, or a log with each other or with an installed Console. Every daemon a
//! test starts is owned by a guard that ends it on every exit path, also when an assertion
//! fails.
//!
//! The tests are platform-neutral like the daemon itself (spec §11.1 rule 4): processes are
//! started and killed through `std::process` only.

#![allow(dead_code)] // each test binary uses a different subset

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use console_client::{Client, ClientError, ClientEvent, ClientOptions};
use console_platform::dirs::Dirs;
use console_platform::ipc::blocking::{self, FrameReader, FrameWriter, Stream};
use console_protocol::handshake::hello;
use console_protocol::version::CLIENT_SUPPORTED;
use console_protocol::{Channel, FrameCodec, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;

/// Upper bound for any single step of a test. Generous: the machine may be busy building.
pub const STEP: Duration = Duration::from_secs(20);

/// The daemon binary under test.
pub fn daemon_program() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_consoled"))
}

/// A channel no other test or process uses. `tag` must be short: a channel name is at most 32
/// characters.
pub fn unique_channel(tag: &str) -> Channel {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    Channel::new(format!("t-{tag}-{}-{n}", std::process::id())).expect("valid channel name")
}

/// Polls `condition` until it holds or `timeout` passes.
pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Options for a client that never starts a daemon.
pub fn options(channel: &Channel) -> ClientOptions {
    ClientOptions::new(channel.clone(), pb::ClientKind::Cli)
}

/// The daemon's own log file for a channel under a `--data-dir` root.
pub fn log_path(root: &Path, channel: &Channel) -> PathBuf {
    Dirs::under_root(root, channel).logs.join(consoled::logging::LOG_FILE_NAME)
}

/// Starts `consoled` as a child process of the test, without waiting for it to serve.
///
/// The child shares the test's (windowless) console and gets no standard I/O. Tests that need
/// the launcher's detached start use `console_client`'s autostart instead.
pub fn spawn_daemon(channel: &Channel, root: &Path, idle_exit_secs: u64) -> Child {
    daemon_command(channel, root, idle_exit_secs).spawn().expect("start consoled")
}

/// The command [`spawn_daemon`] runs, for tests that add to it.
pub fn daemon_command(channel: &Channel, root: &Path, idle_exit_secs: u64) -> Command {
    let mut command = Command::new(daemon_program());
    command
        .arg("--channel")
        .arg(channel.as_str())
        .arg("--data-dir")
        .arg(root)
        .arg("--idle-exit-secs")
        .arg(idle_exit_secs.to_string())
        .args(["--log-level", "debug"])
        // The agent harness runs with a process-scope PowerShell execution policy; a daemon
        // under test must not hand it to anything it starts (COMMON.md, 2026-11-15).
        .env_remove("PSExecutionPolicyPreference")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Where [`TestDaemon::start_foreground`] sends the daemon's standard error.
pub fn stderr_path(root: &Path) -> PathBuf {
    root.join("stderr.txt")
}

/// Waits for a child to exit by itself. `None` on timeout.
pub fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let mut status = None;
    wait_until(timeout, || {
        status = child.try_wait().expect("try_wait");
        status.is_some()
    });
    status
}

/// A running `consoled` that the test owns. Dropping it kills the process.
pub struct TestDaemon {
    child: Child,
    /// The channel it serves.
    pub channel: Channel,
    /// Its `--data-dir`.
    pub dir: tempfile::TempDir,
}

impl TestDaemon {
    /// Starts a daemon on a fresh channel that never exits idle within a test's lifetime.
    pub fn start(tag: &str) -> TestDaemon {
        Self::start_with(tag, 600)
    }

    /// Starts a daemon on a fresh channel with the given idle exit time and waits until it
    /// serves.
    pub fn start_with(tag: &str, idle_exit_secs: u64) -> TestDaemon {
        Self::start_connected(tag, idle_exit_secs).0
    }

    /// Like [`TestDaemon::start_with`], and also returns the connection that found the daemon
    /// serving. While the caller holds it the daemon has a client, so a short idle exit time
    /// cannot end the daemon between its start and the test's first connection.
    pub fn start_connected(tag: &str, idle_exit_secs: u64) -> (TestDaemon, Client) {
        let channel = unique_channel(tag);
        let dir = tempfile::tempdir().expect("temporary data directory");
        let child = spawn_daemon(&channel, dir.path(), idle_exit_secs);
        let mut daemon = TestDaemon { child, channel, dir };
        let client = daemon.wait_ready();
        (daemon, client)
    }

    /// Like [`TestDaemon::start`], with these variables added to the daemon's own environment.
    pub fn start_with_env(tag: &str, vars: &[(&str, &str)]) -> TestDaemon {
        let channel = unique_channel(tag);
        let dir = tempfile::tempdir().expect("temporary data directory");
        let mut command = daemon_command(&channel, dir.path(), 600);
        for (name, value) in vars {
            command.env(name, value);
        }
        let child = command.spawn().expect("start consoled");
        let mut daemon = TestDaemon { child, channel, dir };
        daemon.wait_ready();
        daemon
    }

    /// Starts a daemon with `--foreground`, its standard error going to [`stderr_path`], and
    /// waits until it serves.
    pub fn start_foreground(tag: &str) -> TestDaemon {
        let channel = unique_channel(tag);
        let dir = tempfile::tempdir().expect("temporary data directory");
        let stderr = std::fs::File::create(stderr_path(dir.path())).expect("stderr file");
        let child = daemon_command(&channel, dir.path(), 600)
            .arg("--foreground")
            .stderr(stderr)
            .spawn()
            .expect("start consoled");
        let mut daemon = TestDaemon { child, channel, dir };
        daemon.wait_ready();
        daemon
    }

    /// Starts the daemon again on the same channel and directory after it has exited.
    pub fn restart(&mut self, idle_exit_secs: u64) {
        assert!(!self.is_running(), "the previous daemon process is still running");
        self.child = spawn_daemon(&self.channel, self.dir.path(), idle_exit_secs);
        self.wait_ready();
    }

    /// Waits until the daemon serves, and returns the connection that proved it.
    fn wait_ready(&mut self) -> Client {
        let deadline = Instant::now() + STEP;
        loop {
            match Client::connect(&options(&self.channel)) {
                Ok(client) => return client,
                Err(ClientError::NotRunning) => {}
                Err(error) => panic!("the daemon is not reachable: {error}\n{}", self.log()),
            }
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                panic!("the daemon exited at startup with {status}\n{}", self.log());
            }
            assert!(Instant::now() < deadline, "the daemon did not start serving\n{}", self.log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The daemon's process ID.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// A new client connection.
    pub fn client(&self) -> Client {
        Client::connect(&options(&self.channel)).expect("connect to the test daemon")
    }

    /// Whether the daemon process is still running.
    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().expect("try_wait").is_none()
    }

    /// Waits for the daemon to exit by itself and returns its exit code.
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        wait_exit(&mut self.child, timeout).map(|status| status.code().expect("an exit code"))
    }

    /// The daemon's log so far.
    pub fn log(&self) -> String {
        let path = log_path(self.dir.path(), &self.channel);
        match std::fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => format!("<no log at {}: {error}>", path.display()),
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            let log = self.log();
            let tail: Vec<&str> = log.lines().rev().take(40).collect();
            eprintln!("--- last lines of the daemon log ({}) ---", self.channel);
            for line in tail.into_iter().rev() {
                eprintln!("{line}");
            }
        }
    }
}

/// The wire form of client frames, for tests that write many of them at once.
pub fn encode_frames(frames: impl IntoIterator<Item = pb::ClientFrame>) -> Vec<u8> {
    let mut writer = FrameWriter::new(Vec::new(), FrameCodec::new());
    for frame in frames {
        writer.write(&frame).expect("encode");
    }
    writer.get_ref().clone()
}

/// The next toy event on a client's event stream, as `(seq, value)`.
pub fn toy_event(events: &Receiver<ClientEvent>) -> (u64, u64) {
    match events.recv_timeout(STEP) {
        Ok(ClientEvent::Stream(body)) => match *body {
            Reply::ToyEvent(event) => (event.seq, event.value),
            other => panic!("expected a toy event, got {other:?}"),
        },
        other => panic!("expected a toy event, got {other:?}"),
    }
}

/// Asserts that no further event arrives for a short while.
pub fn expect_no_event(events: &Receiver<ClientEvent>) {
    match events.recv_timeout(Duration::from_millis(300)) {
        Err(RecvTimeoutError::Timeout) => {}
        other => panic!("expected no further event, got {other:?}"),
    }
}

/// What a raw connection yielded.
// One short-lived value at a time, and the tests match on the frame in place.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq)]
pub enum Received {
    /// One frame from the daemon.
    Frame(pb::ServerFrame),
    /// The daemon closed the connection.
    Closed,
    /// Nothing arrived in time.
    Timeout,
}

/// A connection below `console_client`: the test writes whatever bytes it likes and sees
/// exactly what the daemon sends, including the close.
pub struct Raw {
    stream: Stream,
    writer: FrameWriter<Stream>,
    /// `Some(frame)` per frame, `None` when the connection ended.
    frames: Option<Receiver<Option<pb::ServerFrame>>>,
    next_request: u64,
}

impl Raw {
    /// Connects and starts reading. No handshake is done.
    pub fn connect(channel: &Channel) -> Raw {
        let mut raw = Self::connect_unread(channel);
        raw.start_reading();
        raw
    }

    /// Connects without reading anything the daemon sends: a client that does not keep up.
    pub fn connect_unread(channel: &Channel) -> Raw {
        let stream = blocking::connect(channel).expect("raw connect");
        let writer = FrameWriter::new(stream.try_clone().expect("clone"), FrameCodec::new());
        Raw { stream, writer, frames: None, next_request: 1 }
    }

    /// Starts reading what the daemon has sent and sends from now on.
    pub fn start_reading(&mut self) {
        let mut reader =
            FrameReader::new(self.stream.try_clone().expect("clone"), FrameCodec::new());
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            loop {
                // A close inside a frame is a close too.
                let frame = reader.read::<pb::ServerFrame>().ok().flatten();
                let ended = frame.is_none();
                if sender.send(frame).is_err() || ended {
                    break;
                }
            }
        });
        self.frames = Some(receiver);
    }

    /// A second handle to the connection, for writing from another thread.
    pub fn clone_stream(&self) -> Stream {
        self.stream.try_clone().expect("clone")
    }

    /// Writes arbitrary bytes.
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).expect("raw write");
    }

    /// Sends a frame as it is.
    pub fn send_frame(&mut self, frame: &pb::ClientFrame) {
        self.writer.write(frame).expect("raw frame write");
    }

    /// Sends a request with the next request ID and returns that ID.
    pub fn send(&mut self, body: Request) -> u64 {
        let request_id = self.next_request;
        self.next_request += 1;
        self.send_frame(&pb::ClientFrame {
            request_id,
            operation_id: Vec::new(),
            body: Some(body),
        });
        request_id
    }

    /// Sends a `Hello` that offers `supported`.
    pub fn send_hello(&mut self, supported: &[console_protocol::ProtocolVersion]) -> u64 {
        self.send(Request::Hello(hello(pb::ClientKind::Cli, "0.0.1-test", supported, &[])))
    }

    /// Completes the handshake and returns the daemon's acknowledgement.
    pub fn handshake(&mut self) -> pb::HelloAck {
        let request_id = self.send_hello(CLIENT_SUPPORTED);
        match self.recv(STEP) {
            Received::Frame(pb::ServerFrame {
                request_id: id,
                body: Some(Reply::HelloAck(ack)),
            }) if id == request_id => ack,
            other => panic!("expected HelloAck, got {other:?}"),
        }
    }

    /// The next thing the daemon sent, waiting up to `timeout`.
    pub fn recv(&self, timeout: Duration) -> Received {
        let frames = self.frames.as_ref().expect("the connection is not being read");
        match frames.recv_timeout(timeout) {
            Ok(Some(frame)) => Received::Frame(frame),
            Ok(None) | Err(RecvTimeoutError::Disconnected) => Received::Closed,
            Err(RecvTimeoutError::Timeout) => Received::Timeout,
        }
    }

    /// Expects a typed error that answers `request_id`, then the close.
    pub fn expect_error_then_close(&self, request_id: u64, code: pb::ErrorCode) {
        match self.recv(STEP) {
            Received::Frame(pb::ServerFrame {
                request_id: id,
                body: Some(Reply::Error(error)),
            }) => {
                assert_eq!(id, request_id, "the error must answer the offending request");
                assert_eq!(error.code, code as i32, "unexpected error: {error:?}");
            }
            other => panic!("expected a typed error, got {other:?}"),
        }
        assert_eq!(
            self.recv(STEP),
            Received::Closed,
            "the connection must be closed after the error"
        );
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // Ends the reader thread.
        let _ = self.stream.shutdown();
    }
}
