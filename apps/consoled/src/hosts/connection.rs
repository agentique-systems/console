//! The daemon's connection to a session host over the local endpoint (spec §6.3, §7.1), and
//! the detached start of a host (spec §6.3, §6.8).
//!
//! [`HostConnection`] drives a [`Link`] over the host's endpoint: [`connect`] makes the
//! connection, answers the host's `hello`, and reads its `status`; the caller then resumes
//! ([`HostConnection::resume`]), sends commands, and reads what the host sends
//! ([`HostConnection::next`]). The endpoint's access control and peer check (spec §7.1) are
//! those of `console_platform::ipc`: the host must run as the daemon's user.
//!
//! [`spawn_host`] starts a session host the way spec §6.3 requires: detached from the daemon,
//! outside any job object or process group the daemon could be killed with
//! (`console_platform::spawn::spawn_detached`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_domain::clipboard::ClipboardVerdict;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_platform::ipc::{self, Connection, FrameReader, FrameWriter, HostEndpoint, IpcError};
use console_platform::registry::{Registration, RegistryError, kernel_session_of, unregister};
use console_platform::spawn::{DetachedCommand, SpawnError, Spawned, spawn_detached};
use console_protocol::Channel;
use console_protocol::common::codec;
use console_protocol::host::{CompletionQuery, HostCommand, HostStatus, pb};
use tokio::io::{ReadHalf, WriteHalf};

use super::link::{DaemonIdentity, FromHost, Link, LinkError};

/// Why a connection to a host failed or ended.
#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    /// The endpoint or the transport failed (`NotRunning` when no host listens).
    #[error(transparent)]
    Ipc(#[from] IpcError),
    /// The host broke the protocol or was refused.
    #[error(transparent)]
    Link(#[from] LinkError),
    /// The host closed the connection.
    #[error("the host closed the connection")]
    Closed,
    /// No host listened in time.
    #[error("no session host listened within {0:?}")]
    Timeout(Duration),
}

/// One daemon connection to one session host (see the module documentation).
#[derive(Debug)]
pub struct HostConnection {
    reader: FrameReader<ReadHalf<Connection>>,
    writer: FrameWriter<WriteHalf<Connection>>,
    link: Link,
    status: HostStatus,
}

/// Connects to the session host of `kernel_session`, answers its `hello`, and reads its
/// `status`. [`IpcError::NotRunning`] when no host listens.
pub async fn connect(
    kernel_session: KernelSessionId,
    identity: &DaemonIdentity,
) -> Result<HostConnection, ConnectionError> {
    let connection = ipc::connect_host(&HostEndpoint::new(kernel_session)).await?;
    let (read, write) = tokio::io::split(connection);
    let mut reader = FrameReader::new(read, codec());
    let mut writer = FrameWriter::new(write, codec());
    let mut link = Link::new(identity.clone(), Some(kernel_session));
    let status = loop {
        let Some((message, len)) = reader.read_counted::<pb::HostMessage>().await? else {
            return Err(ConnectionError::Closed);
        };
        let received = link.receive(message, len);
        // A refusal is sent before the error is returned.
        while let Some(message) = link.poll_message() {
            writer.write(&message).await?;
        }
        if let Some(FromHost::Status(status)) = received? {
            break status;
        }
    };
    Ok(HostConnection { reader, writer, link, status })
}

/// [`connect`], retried while no host listens yet (a host that is starting), until `timeout`.
pub async fn connect_when_listening(
    kernel_session: KernelSessionId,
    identity: &DaemonIdentity,
    timeout: Duration,
) -> Result<HostConnection, ConnectionError> {
    let deadline = Instant::now() + timeout;
    let mut delay = Duration::from_millis(1);
    loop {
        match connect(kernel_session, identity).await {
            Err(ConnectionError::Ipc(IpcError::NotRunning)) if Instant::now() < deadline => {
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_millis(20));
            }
            Err(ConnectionError::Ipc(IpcError::NotRunning)) => {
                return Err(ConnectionError::Timeout(timeout));
            }
            other => return other,
        }
    }
}

impl HostConnection {
    /// The host's status as it was when the connection was made.
    #[must_use]
    pub fn status(&self) -> &HostStatus {
        &self.status
    }

    /// The protocol state.
    #[must_use]
    pub fn link(&self) -> &Link {
        &self.link
    }

    async fn flush(&mut self) -> Result<(), ConnectionError> {
        while let Some(message) = self.link.poll_message() {
            self.writer.write(&message).await?;
        }
        Ok(())
    }

    /// Resumes from what the daemon's store holds ([`Link::resume`]).
    pub async fn resume(&mut self, stored: u64) -> Result<(), ConnectionError> {
        self.link.resume(stored)?;
        self.flush().await
    }

    /// Sends a command other than `input`.
    pub async fn send(&mut self, command: &HostCommand) -> Result<(), ConnectionError> {
        self.link.command(command)?;
        self.flush().await
    }

    /// Sends an input event with the next sequence number ([`Link::input`]).
    pub async fn input(&mut self, run: RunId, event: InputEvent) -> Result<u64, ConnectionError> {
        let seq = self.link.input(run, event)?;
        self.flush().await?;
        Ok(seq)
    }

    /// Sends an input event with the sequence number the serving layer assigned
    /// ([`Link::input_with_seq`]); [`LinkError::NoCredit`] when it does not fit the host's
    /// window yet.
    pub async fn input_with_seq(
        &mut self,
        run: RunId,
        seq: u64,
        event: InputEvent,
    ) -> Result<(), ConnectionError> {
        self.link.input_with_seq(run, seq, event)?;
        self.flush().await
    }

    /// Asks the kernel's completion system ([`Link::complete`]).
    pub async fn complete(&mut self, query: &CompletionQuery) -> Result<(), ConnectionError> {
        self.link.complete(query)?;
        self.flush().await
    }

    /// Asks the host for a path in another environment ([`Link::translate_path`]).
    pub async fn translate_path(
        &mut self,
        query: &console_protocol::host::PathQuery,
    ) -> Result<(), ConnectionError> {
        self.link.translate_path(query)?;
        self.flush().await
    }

    /// Asks the host which file a `file:` URI names ([`Link::resolve_link`]).
    pub async fn resolve_link(
        &mut self,
        query: &console_protocol::host::LinkQuery,
    ) -> Result<(), ConnectionError> {
        self.link.resolve_link(query)?;
        self.flush().await
    }

    /// Tells the host the daemon's verdict on its OSC 52 writes ([`Link::clipboard_verdict`]).
    pub async fn clipboard_verdict(
        &mut self,
        verdict: ClipboardVerdict,
    ) -> Result<(), ConnectionError> {
        self.link.clipboard_verdict(verdict)?;
        self.flush().await
    }

    /// Acknowledges everything through `through_seq` as durable.
    pub async fn ack(&mut self, through_seq: u64) -> Result<(), ConnectionError> {
        self.link.ack(through_seq)?;
        self.flush().await
    }

    /// Returns the credit of output whose lines are written to their chunk files.
    pub async fn consumed(&mut self, credit: u64) -> Result<(), ConnectionError> {
        self.link.consumed(credit);
        self.flush().await
    }

    /// The next thing the caller has to handle; `None` when the host closed the connection at a
    /// message boundary (it does after the session ended and everything was acknowledged), or
    /// anywhere once the end of its session is acknowledged ([`Link::session_acknowledged`]: a
    /// last frame cut off by the host's exit is the normal end then, not an error).
    /// Credit for screens and duplicates is returned by this call or the next one. Cancel
    /// safe: a message is encoded into the writer before any await, and a received message is
    /// returned without one.
    pub async fn next(&mut self) -> Result<Option<FromHost>, ConnectionError> {
        loop {
            let received = match self.receive().await {
                Err(ConnectionError::Ipc(IpcError::Closed)) if self.link.session_acknowledged() => {
                    None
                }
                other => other?,
            };
            let Some((message, len)) = received else { return Ok(None) };
            if let Some(event) = self.link.receive(message, len)? {
                return Ok(Some(event));
            }
        }
    }

    /// Writes what is due, then reads the next message and its length.
    async fn receive(&mut self) -> Result<Option<(pb::HostMessage, u64)>, ConnectionError> {
        self.flush().await?;
        Ok(self.reader.read_counted::<pb::HostMessage>().await?)
    }
}

/// How to start a session host (spec §6.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCommandLine {
    /// The `console-host` executable, an absolute path.
    pub program: PathBuf,
    /// The release channel of the daemon that starts it.
    pub channel: Channel,
    /// The kernel session it is to serve.
    pub kernel_session: KernelSessionId,
    /// Where it registers; `None`: the channel's registry directory
    /// (`console_platform::registry::default_registry_dir`).
    pub registry_dir: Option<PathBuf>,
    /// Its standard output and standard error are appended here (its log).
    pub log_file: PathBuf,
}

impl HostCommandLine {
    /// The arguments of the host's command line. Nothing secret is on it (spec §4.4 item 8):
    /// the launch spec travels in `launch`.
    #[must_use]
    pub fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "--channel".into(),
            self.channel.as_str().into(),
            "--kernel-session".into(),
            self.kernel_session.to_string().into(),
        ];
        if let Some(dir) = &self.registry_dir {
            args.push("--registry-dir".into());
            args.push(dir.as_os_str().to_owned());
        }
        args
    }
}

/// Starts a session host detached from this process (spec §6.3: "outside any job object or
/// process group the daemon could be killed with, and detached from any console or
/// controlling terminal"; §6.8). On Windows a launcher inside a job that forbids breakaway gets
/// [`SpawnError::BreakawayRefused`] and nothing runs.
pub fn spawn_host(command: &HostCommandLine) -> Result<Spawned, SpawnError> {
    spawn_detached(&DetachedCommand {
        program: command.program.clone(),
        args: command.args(),
        env: Vec::new(),
        cwd: None,
        log_file: command.log_file.clone(),
    })
}

/// What [`discover`] found in a registry directory.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Discovered {
    /// The registered hosts whose endpoint is served, in no particular order.
    pub found: Vec<Registration>,
    /// The kernel sessions, named by the file's name, whose registration cannot be read or is
    /// not one of this format (a newer build's, say): whether their host runs is not known, so
    /// they are neither found nor gone.
    pub unknown: Vec<KernelSessionId>,
}

/// The session hosts registered in `dir` (spec §6.3, §10.4: how a restarted daemon finds its
/// hosts). A missing directory holds none, and files that are not named as registrations are
/// no concern. A registration that cannot be read is read again with a growing pause (a
/// scanner may hold a file that was just written); one that still cannot be read, or that is
/// not one of this format, or that names another session, is [`Discovered::unknown`], never
/// taken for a host that is gone. Only a directory that cannot be listed fails the discovery.
///
/// A registration whose endpoint answers [`IpcError::NotRunning`] is stale and is deleted: its
/// host crashed, or the registry outlived a reboot (on Windows it lives in the data directory,
/// spec §10.1). That is safe because a host binds its endpoint before it registers and removes
/// its registration only after it has stopped listening, so no starting or running host has a
/// registration whose endpoint is not served. A registration whose endpoint fails otherwise is
/// returned; [`connect`] reports the failure.
///
/// Finding out connects to each host's endpoint and closes that connection again without
/// answering the host's `hello`. That never disturbs a daemon connected to the host: a host
/// switches to a new connection only once its daemon has answered with a `hello_ack` the host
/// accepts (spec §6.3). Of the connections that have not answered yet a host keeps only the
/// newest, so a daemon calls this before it connects to its hosts, not while it does.
pub async fn discover(dir: &Path) -> Result<Discovered, RegistryError> {
    let io_error = |source| RegistryError::Io { path: dir.to_path_buf(), source };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Discovered::default());
        }
        Err(error) => return Err(io_error(error)),
    };
    let mut registered = Vec::new();
    let mut unknown = Vec::new();
    for entry in entries {
        let path = entry.map_err(io_error)?.path();
        let Some(named) = kernel_session_of(&path) else { continue };
        match read_registration(&path).await {
            Ok(Some(registration)) if registration.kernel_session == named => {
                registered.push(registration);
            }
            // Removed meanwhile: its host unregistered.
            Ok(None) => {}
            Ok(Some(_)) => {
                tracing::warn!(path = %path.display(), "a registration names another session");
                unknown.push(named);
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "a registration cannot be read");
                unknown.push(named);
            }
        }
    }
    let mut found = Vec::with_capacity(registered.len());
    for registration in registered {
        match ipc::connect_host(&registration.endpoint()).await {
            Err(IpcError::NotRunning) => {
                let kernel_session = registration.kernel_session;
                tracing::info!(%kernel_session, "deleting the registration of a host that does not run");
                if let Err(error) = unregister(dir, kernel_session) {
                    tracing::warn!(%kernel_session, %error, "a stale registration stays");
                }
            }
            Ok(probe) => {
                drop(probe);
                found.push(registration);
            }
            Err(error) => {
                tracing::warn!(
                    kernel_session = %registration.kernel_session,
                    %error,
                    "a registered host's endpoint failed"
                );
                found.push(registration);
            }
        }
    }
    Ok(Discovered { found, unknown })
}

/// How often a registration that cannot be read is read again, and the first pause before it
/// is *(tunable)*: pauses of 10, 20, 40, … ms, about 0.6 s in all.
const READ_TRIES: u32 = 6;
const READ_PAUSE: Duration = Duration::from_millis(10);

/// Reads the registration at `path`, again with a growing pause while it cannot be read.
/// `Ok(None)` when it is gone.
async fn read_registration(path: &Path) -> Result<Option<Registration>, RegistryError> {
    let mut pause = READ_PAUSE;
    let mut tries = 0;
    loop {
        match Registration::read(path) {
            Ok(registration) => return Ok(Some(registration)),
            Err(RegistryError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(RegistryError::Io { .. }) if tries < READ_TRIES => {
                tokio::time::sleep(pause).await;
                pause *= 2;
                tries += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use console_platform::ipc::Listener;
    use console_platform::registry::{register, registration_path};
    use console_protocol::host::pb::daemon_message::Body as DaemonBody;

    use super::*;

    #[tokio::test]
    async fn discovery_finds_what_is_registered_and_skips_everything_else() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hosts").join("t");
        assert_eq!(discover(&dir).await.unwrap(), Discovered::default(), "none in a missing one");
        let first = Registration::of_this_process(KernelSessionId::new());
        let second =
            Registration { pid: 7, ..Registration::of_this_process(KernelSessionId::new()) };
        // Hosts that run: their endpoints are served (a host binds before it registers).
        let _endpoints = [&first, &second]
            .map(|registration| Listener::bind_host(&registration.endpoint()).unwrap());
        register(&dir, &first).unwrap();
        register(&dir, &second).unwrap();
        // A foreign file; a registration under another session's name and an oversized file
        // (not of this format), whose sessions are not known to have no host.
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let misnamed_session = KernelSessionId::new();
        let misnamed = dir.join(format!("{misnamed_session}.host"));
        std::fs::write(&misnamed, first.to_text()).unwrap();
        let oversized = KernelSessionId::new();
        std::fs::write(dir.join(format!("{oversized}.host")), "x".repeat(9_000)).unwrap();
        let mut discovered = discover(&dir).await.unwrap();
        discovered.found.sort_by_key(|registration| registration.kernel_session);
        discovered.unknown.sort();
        let mut expected = vec![first.clone(), second.clone()];
        expected.sort_by_key(|registration| registration.kernel_session);
        let mut unknown = vec![misnamed_session, oversized];
        unknown.sort();
        assert_eq!(discovered, Discovered { found: expected, unknown: unknown.clone() });
        assert!(misnamed.exists(), "a file that is no valid registration is left alone");
        unregister(&dir, first.kernel_session).unwrap();
        let mut discovered = discover(&dir).await.unwrap();
        discovered.unknown.sort();
        assert_eq!(discovered, Discovered { found: vec![second], unknown });
    }

    /// A registration whose host does not run (it crashed, or the registry outlived a reboot,
    /// as `<data>\hosts` does on Windows) is deleted; the registration of a running host stays.
    #[tokio::test]
    async fn discovery_deletes_the_registration_of_a_host_that_does_not_run() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hosts").join("t");
        let running = Registration::of_this_process(KernelSessionId::new());
        let _endpoint = Listener::bind_host(&running.endpoint()).unwrap();
        let stale =
            Registration { pid: 7, ..Registration::of_this_process(KernelSessionId::new()) };
        register(&dir, &running).unwrap();
        register(&dir, &stale).unwrap();
        assert_eq!(discover(&dir).await.unwrap().found, vec![running.clone()]);
        assert!(!registration_path(&dir, stale.kernel_session).exists(), "deleted");
        assert!(registration_path(&dir, running.kernel_session).exists(), "kept");
        assert_eq!(discover(&dir).await.unwrap().found, vec![running]);
    }

    /// A registration that cannot be read (here: a directory under its name) is not taken for
    /// a host that is gone: its session is unknown, and the healthy one next to it is found.
    #[tokio::test]
    async fn a_registration_that_cannot_be_read_leaves_its_session_unknown() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hosts").join("t");
        let unreadable = KernelSessionId::new();
        std::fs::create_dir_all(dir.join(format!("{unreadable}.host"))).unwrap();
        let healthy = Registration::of_this_process(KernelSessionId::new());
        let _endpoint = Listener::bind_host(&healthy.endpoint()).unwrap();
        register(&dir, &healthy).unwrap();
        let discovered = discover(&dir).await.unwrap();
        assert_eq!(discovered, Discovered { found: vec![healthy], unknown: vec![unreadable] });
    }

    #[test]
    fn a_host_command_line_carries_no_launch_spec() {
        let command = HostCommandLine {
            program: PathBuf::from("/opt/console/console-host"),
            channel: Channel::dev(),
            kernel_session: KernelSessionId::new(),
            registry_dir: Some(PathBuf::from("/run/hosts")),
            log_file: PathBuf::from("/log/h.log"),
        };
        let args: Vec<String> =
            command.args().iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
        let expected = [
            "--channel".to_owned(),
            "dev".to_owned(),
            "--kernel-session".to_owned(),
            command.kernel_session.to_string(),
            "--registry-dir".to_owned(),
            "/run/hosts".to_owned(),
        ];
        assert_eq!(args, expected);
    }

    fn encoded(message: &pb::HostMessage) -> Vec<u8> {
        let mut buf = bytes::BytesMut::new();
        codec().encode(message, &mut buf).unwrap();
        buf.to_vec()
    }

    /// The next message a test host receives from its daemon.
    async fn daemon_says(reader: &mut FrameReader<ReadHalf<Connection>>) -> DaemonBody {
        let message = reader.read::<pb::DaemonMessage>().await.unwrap();
        message.and_then(|message| message.body).expect("a message from the daemon")
    }

    /// `docs/protocols/host.md` "End of a session": once the daemon has acknowledged the end
    /// of the host's session, the host exits, and a last frame cut off by its exit (Windows
    /// cancels a named-pipe write in flight) ends the connection normally. Before that
    /// acknowledgement the same cut is an error.
    #[tokio::test]
    async fn a_frame_cut_off_after_the_acknowledged_end_is_the_normal_end() {
        use console_domain::kernel::{KernelExit, TerminalSize};
        use console_domain::time::Timestamp;
        use console_protocol::common::handshake::{ClientKind, hello};
        use console_protocol::host::pb::host_message::Body as HostBody;
        use console_protocol::host::{HOST_SUPPORTED, HostEvent};
        use tokio::io::AsyncWriteExt as _;

        for acknowledged in [true, false] {
            let kernel_session = KernelSessionId::new();
            let mut listener = Listener::bind_host(&HostEndpoint::new(kernel_session)).unwrap();
            let host = tokio::spawn(async move {
                let (read, mut write) = tokio::io::split(listener.accept().await.unwrap());
                let mut reader = FrameReader::new(read, codec());
                let message = |seq, body| pb::HostMessage { seq, body: Some(body) };
                let hello = hello(ClientKind::Host, "test-host", HOST_SUPPORTED, &[]);
                write.write_all(&encoded(&message(0, HostBody::Hello(hello)))).await.unwrap();
                assert!(matches!(daemon_says(&mut reader).await, DaemonBody::HelloAck(_)));
                let size = TerminalSize::clamped(80, 24);
                let status = HostStatus {
                    kernel_session,
                    launched: true,
                    next_seq: 2,
                    size,
                    run: None,
                    last_input_seq: 0,
                };
                let status = HostBody::Status(pb::HostStatus::from(&status));
                write.write_all(&encoded(&message(0, status))).await.unwrap();
                // The daemon resumes (`ack` through 0, `credit`); then the session ends.
                let resumed = daemon_says(&mut reader).await;
                assert!(matches!(resumed, DaemonBody::Ack(pb::Ack { through_seq: 0 })));
                assert!(matches!(daemon_says(&mut reader).await, DaemonBody::Credit(_)));
                let exited =
                    HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(1) };
                write.write_all(&encoded(&message(1, HostBody::from(&exited)))).await.unwrap();
                if acknowledged {
                    let acked = daemon_says(&mut reader).await;
                    assert!(matches!(acked, DaemonBody::Ack(pb::Ack { through_seq: 1 })));
                }
                // The last frame, cut off: its header promises more than follows.
                let mut cut = encoded(&message(0, HostBody::Credit(pb::Credit { bytes: 1 })));
                cut.truncate(cut.len() - 1);
                write.write_all(&cut).await.unwrap();
            });
            let identity = DaemonIdentity::new("test", Channel::dev());
            let mut conn = connect(kernel_session, &identity).await.unwrap();
            conn.resume(0).await.unwrap();
            match conn.next().await {
                Ok(Some(FromHost::Event {
                    seq: 1, event: HostEvent::KernelExited { .. }, ..
                })) => {}
                other => panic!("expected the end of the session, got {other:?}"),
            }
            assert!(!conn.link().session_acknowledged());
            if acknowledged {
                conn.ack(1).await.unwrap();
                assert!(conn.link().session_acknowledged());
            }
            host.await.unwrap();
            let end = conn.next().await;
            if acknowledged {
                assert!(matches!(end, Ok(None)), "{end:?}");
            } else {
                assert!(matches!(end, Err(ConnectionError::Ipc(IpcError::Closed))), "{end:?}");
            }
        }
    }

    #[tokio::test]
    async fn connecting_to_a_host_that_does_not_run_says_so() {
        let identity = DaemonIdentity::new("test", Channel::dev());
        match connect(KernelSessionId::new(), &identity).await {
            Err(ConnectionError::Ipc(IpcError::NotRunning)) => {}
            other => panic!("{other:?}"),
        }
        let started = Instant::now();
        let wait = Duration::from_millis(200);
        match connect_when_listening(KernelSessionId::new(), &identity, wait).await {
            Err(ConnectionError::Timeout(_)) => assert!(started.elapsed() >= wait),
            other => panic!("{other:?}"),
        }
    }
}
