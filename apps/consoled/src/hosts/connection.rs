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

use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_platform::ipc::{self, Connection, FrameReader, FrameWriter, HostEndpoint, IpcError};
use console_platform::registry::{Registration, RegistryError, kernel_session_of};
use console_platform::spawn::{DetachedCommand, SpawnError, Spawned, spawn_detached};
use console_protocol::Channel;
use console_protocol::common::codec;
use console_protocol::host::{HostCommand, HostStatus, pb};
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

    /// Acknowledges everything through `through_seq` as durable.
    pub async fn ack(&mut self, through_seq: u64) -> Result<(), ConnectionError> {
        self.link.ack(through_seq)?;
        self.flush().await
    }

    /// Returns the credit of flushed output.
    pub async fn consumed(&mut self, credit: u64) -> Result<(), ConnectionError> {
        self.link.consumed(credit);
        self.flush().await
    }

    /// The next thing the caller has to handle; `None` when the host closed the connection at a
    /// message boundary (it does after the session ended and everything was acknowledged).
    /// Credit for screens and duplicates is returned by this call or the next one. Cancel
    /// safe: a message is encoded into the writer before any await, and a received message is
    /// returned without one.
    pub async fn next(&mut self) -> Result<Option<FromHost>, ConnectionError> {
        loop {
            self.flush().await?;
            let Some((message, len)) = self.reader.read_counted::<pb::HostMessage>().await? else {
                return Ok(None);
            };
            if let Some(event) = self.link.receive(message, len)? {
                return Ok(Some(event));
            }
        }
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

/// Every session host registered in `dir`, in no particular order (spec §6.3, §10.4: how a
/// restarted daemon finds its hosts). A missing directory holds none. Files that are not
/// registrations, or whose name does not match the kernel session they name, are skipped with a
/// warning. Whether a registered host still runs is for [`connect`] to find out: a stale
/// registration answers [`IpcError::NotRunning`].
pub fn discover(dir: &Path) -> Result<Vec<Registration>, RegistryError> {
    let io_error = |source| RegistryError::Io { path: dir.to_path_buf(), source };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry.map_err(io_error)?.path();
        let Some(named) = kernel_session_of(&path) else { continue };
        match Registration::read(&path) {
            Ok(registration) if registration.kernel_session == named => found.push(registration),
            Ok(_) => tracing::warn!(path = %path.display(), "a registration names another session"),
            Err(error) => tracing::warn!(path = %path.display(), %error, "skipped a registration"),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use console_platform::registry::{register, unregister};

    use super::*;

    #[test]
    fn discovery_finds_what_is_registered_and_skips_everything_else() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hosts").join("t");
        assert!(discover(&dir).unwrap().is_empty(), "a missing directory holds none");
        let first = Registration::of_this_process(KernelSessionId::new());
        let second =
            Registration { pid: 7, ..Registration::of_this_process(KernelSessionId::new()) };
        register(&dir, &first).unwrap();
        register(&dir, &second).unwrap();
        // A foreign file, a registration under another session's name, an oversized file.
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        std::fs::write(dir.join(format!("{}.host", KernelSessionId::new())), first.to_text())
            .unwrap();
        std::fs::write(dir.join(format!("{}.host", KernelSessionId::new())), "x".repeat(9_000))
            .unwrap();
        let mut found = discover(&dir).unwrap();
        found.sort_by_key(|registration| registration.kernel_session);
        let mut expected = vec![first.clone(), second.clone()];
        expected.sort_by_key(|registration| registration.kernel_session);
        assert_eq!(found, expected);
        unregister(&dir, first.kernel_session).unwrap();
        assert_eq!(discover(&dir).unwrap(), vec![second]);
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
