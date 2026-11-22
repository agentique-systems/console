//! Linux and macOS endpoint: a Unix domain socket (spec §6.5 transport table, §13.2 "IPC").
//!
//! * Location: `<runtime dir>/<channel>.sock`, where the runtime directory is never inside a
//!   world-writable directory such as `/tmp`:
//!   * Linux: `$XDG_RUNTIME_DIR/console`; without that variable `/run/user/<uid>/console` when
//!     `/run/user/<uid>` exists; otherwise `$XDG_STATE_HOME/console/run` (default
//!     `~/.local/state/console/run`).
//!   * macOS: `$TMPDIR/console`, the per-user temporary directory
//!     (`_CS_DARWIN_USER_TEMP_DIR`).
//! * Access control: the directory must be a real directory (not a symlink), owned by the
//!   user, with mode exactly `0700`, and its parent must not be writable by group or others.
//!   The listener creates the directory when it is missing; a directory that exists with
//!   anything else is refused, never repaired, because its contents cannot be trusted. Clients
//!   make the same check before they connect.
//! * Peer check: the listener compares the peer's UID (`SO_PEERCRED` on Linux, `getpeereid`
//!   on macOS, both through `peer_cred`) with its own and drops other users. Clients, async
//!   and blocking, make the same check on the server's UID through one shared code path.
//! * Squat resistance and stale sockets: a listener holds an exclusive `flock` on
//!   `<channel>.sock.lock` for its lifetime. Whoever holds the lock may replace a leftover
//!   socket file; a socket that still accepts connections is never replaced. A listener that
//!   shuts down removes its socket file and then its lock file.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustix::fs::{FlockOperation, flock};
use tokio::net::{UnixListener, UnixStream};

use super::{BUSY_RETRY_MAX, BUSY_RETRY_MIN, BUSY_TIMEOUT, Elevation, IpcError, Label};

/// Size of `sockaddr_un.sun_path`, including the terminating NUL.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SUN_PATH_LEN: usize = 108;
/// Size of `sockaddr_un.sun_path`, including the terminating NUL.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SUN_PATH_LEN: usize = 104;

/// Either end of a connected socket.
pub(super) type Stream = UnixStream;

/// See [`super::AbortHandle`]: a duplicate of the socket's descriptor.
#[derive(Debug)]
pub(super) struct AbortHandle {
    socket: StdUnixStream,
}

impl AbortHandle {
    pub(super) fn of(stream: &Stream) -> io::Result<AbortHandle> {
        use std::os::fd::AsFd;

        // The duplicate shares the socket (and its non-blocking flag, which is never changed
        // through it) with the runtime's descriptor.
        let descriptor = stream.as_fd().try_clone_to_owned()?;
        Ok(AbortHandle { socket: StdUnixStream::from(descriptor) })
    }

    pub(super) fn abort(&self) {
        // Shutting the socket down ends reads and writes on every descriptor of it, whatever
        // the peer does. An error means that it is disconnected already.
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

// ---------------------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------------------

/// The user a process runs as (spec §13.1 "same-UID peers only"): its effective UID, which is
/// what peer credentials report and what owns the files the process creates.
#[derive(Debug, Clone, Copy)]
pub(super) struct Identity {
    uid: u32,
}

impl Identity {
    /// The user of the current process.
    pub(super) fn current() -> io::Result<Identity> {
        Ok(Identity { uid: rustix::process::geteuid().as_raw() })
    }

    /// The UID comparison of the spec's peer check.
    pub(super) fn same_user(&self, other: &Identity) -> bool {
        self.uid == other.uid
    }

    /// An identity the test process does not run as.
    #[cfg(test)]
    pub(super) fn other_for_tests() -> Identity {
        let me = rustix::process::geteuid().as_raw();
        Identity { uid: if me == 12_345 { 54_321 } else { 12_345 } }
    }
}

// ---------------------------------------------------------------------------------------
// Naming
// ---------------------------------------------------------------------------------------

/// The directory that holds the user's sockets (spec §6.5, §10.1 "Runtime").
///
/// A pure function of its inputs, so both platform flavours are tested on every Unix host:
/// `env` looks up an environment variable and `is_dir` tells whether a directory exists.
/// Relative or empty variable values are ignored, as the XDG specification requires. No
/// candidate lies in a world-writable directory.
fn socket_dir(
    macos: bool,
    uid: u32,
    env: &dyn Fn(&str) -> Option<OsString>,
    is_dir: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, IpcError> {
    let absolute = |name: &str| env(name).map(PathBuf::from).filter(|path| path.is_absolute());
    if macos {
        // The per-user temporary directory (`_CS_DARWIN_USER_TEMP_DIR`), which launchd exports
        // as `TMPDIR`. A `TMPDIR` that points into a shared directory is caught by the
        // directory check, not here.
        return absolute("TMPDIR").map(|tmp| tmp.join("console")).ok_or(IpcError::NoRuntimeDir);
    }
    if let Some(runtime) = absolute("XDG_RUNTIME_DIR") {
        return Ok(runtime.join("console"));
    }
    // The directory logind creates, for processes that lost the variable (`su`, cron).
    let run_user = PathBuf::from(format!("/run/user/{uid}"));
    if is_dir(&run_user) {
        return Ok(run_user.join("console"));
    }
    absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local").join("state")))
        .map(|state| state.join("console").join("run"))
        .ok_or(IpcError::NoRuntimeDir)
}

/// The socket path for the endpoint `name` (a channel or a session host) inside `dir`, or
/// `NameTooLong` when it does not fit `sun_path`. The path is never truncated.
fn socket_path_in<'a>(dir: &Path, name: impl Into<Label<'a>>) -> Result<PathBuf, IpcError> {
    let name = name.into();
    let path = dir.join(format!("{name}.sock"));
    let len = path.as_os_str().len();
    // One byte of `sun_path` is needed for the terminating NUL.
    let max = SUN_PATH_LEN - 1;
    if len > max {
        return Err(IpcError::NameTooLong { len, max });
    }
    Ok(path)
}

/// The lock file that belongs to the socket at `path`: `<channel>.sock.lock`.
fn lock_path_for(path: &Path) -> PathBuf {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    PathBuf::from(lock_path)
}

/// The socket directory and socket path for the endpoint `name` and the user `me`.
fn locate<'a>(name: impl Into<Label<'a>>, me: Identity) -> Result<(PathBuf, PathBuf), IpcError> {
    let dir =
        socket_dir(cfg!(target_os = "macos"), me.uid, &|name| std::env::var_os(name), &|path| {
            path.is_dir()
        })?;
    let path = socket_path_in(&dir, name)?;
    Ok((dir, path))
}

pub(super) fn endpoint_name<'a>(name: impl Into<Label<'a>>) -> Result<String, IpcError> {
    let (_dir, path) = locate(name, Identity::current()?)?;
    Ok(path.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------------------
// Directory access control
// ---------------------------------------------------------------------------------------

/// Verifies the socket directory (spec §6.5 "Access control"):
///
/// * `dir` is a real directory, not a symlink, owned by `uid`, with mode exactly `0700`;
/// * its parent is owned by `uid` or root and not writable by group or others, so nobody
///   else can rename or replace `dir`. This rules out `/tmp` and every other shared parent.
///
/// A directory that fails is refused and never repaired: whatever was put into it while it
/// was open to others would otherwise be trusted afterwards.
fn check_private_dir(dir: &Path, uid: u32) -> Result<(), IpcError> {
    // `symlink_metadata` does not follow a symlink at `dir`.
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        return Err(IpcError::InsecureDirectory(dir.to_path_buf()));
    }
    let Some(parent) = dir.parent() else {
        return Err(IpcError::InsecureDirectory(dir.to_path_buf()));
    };
    // The parent may be reached through system symlinks (`/var` on macOS); what counts is
    // the directory they lead to.
    let meta = fs::metadata(parent)?;
    let trusted_owner = meta.uid() == uid || meta.uid() == 0;
    if !meta.is_dir() || !trusted_owner || meta.mode() & 0o022 != 0 {
        return Err(IpcError::InsecureDirectory(parent.to_path_buf()));
    }
    Ok(())
}

/// Creates `dir` (and missing parents) with mode `0700` if it does not exist, then verifies
/// it. An existing directory is only verified.
fn ensure_private_dir(dir: &Path, uid: u32) -> Result<(), IpcError> {
    if let Err(e) = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        // Something that is not a directory is in the way: let the check name it.
        if fs::symlink_metadata(dir).is_err() {
            return Err(IpcError::Io(e));
        }
    }
    check_private_dir(dir, uid)
}

/// The client's view of the directory: absent means no daemon; anything but a private
/// directory of the user is refused.
fn check_dir_for_connect(dir: &Path, uid: u32) -> Result<(), IpcError> {
    match check_private_dir(dir, uid) {
        Err(IpcError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Err(IpcError::NotRunning),
        other => other,
    }
}

// ---------------------------------------------------------------------------------------
// Listener
// ---------------------------------------------------------------------------------------

/// How often [`ChannelLock::acquire`] retries when the lock file is replaced under it.
const LOCK_ATTEMPTS: usize = 16;

/// The exclusive `flock` on a channel's lock file, held for a listener's lifetime.
///
/// The lock, not the socket file, says whether a listener is alive: the kernel releases it
/// when the holder exits, however it exits.
#[derive(Debug)]
struct ChannelLock {
    path: PathBuf,
    /// Keeps the lock; closing the file releases it.
    _file: File,
}

impl ChannelLock {
    /// Takes the lock, or returns `AddrInUse` when a live listener holds it.
    fn acquire(path: PathBuf) -> Result<ChannelLock, IpcError> {
        for _ in 0..LOCK_ATTEMPTS {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)?;
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(e) if e == rustix::io::Errno::WOULDBLOCK => return Err(IpcError::AddrInUse),
                Err(e) => return Err(IpcError::Io(e.into())),
            }
            // A holder removes the lock file when it shuts down. A file that was opened just
            // before that removal can still be locked, but it no longer guards the path: the
            // lock counts only if the path still names the locked file. Otherwise try again
            // with the file that is there now.
            let held = file.metadata()?;
            match fs::symlink_metadata(&path) {
                Ok(now) if now.dev() == held.dev() && now.ino() == held.ino() => {
                    return Ok(ChannelLock { path, _file: file });
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(IpcError::Io(e)),
            }
        }
        Err(IpcError::Io(io::Error::other("the endpoint lock file keeps being replaced")))
    }
}

impl Drop for ChannelLock {
    fn drop(&mut self) {
        // Remove the file while the lock is still held (the file closes after this), so no
        // lock files pile up. `acquire` copes with a file removed under a waiting opener.
        let _ = fs::remove_file(&self.path);
    }
}

/// The listening side of the socket.
#[derive(Debug)]
pub(super) struct Listener {
    inner: UnixListener,
    path: PathBuf,
    /// The identity every client must have.
    expected: Identity,
    /// Declared last: fields drop in order, so the lock is released after the listening
    /// socket is closed, and `Drop` has removed the socket file before either.
    _lock: ChannelLock,
}

impl Listener {
    pub(super) fn bind<'a>(
        name: impl Into<Label<'a>>,
        expected: Identity,
    ) -> Result<Listener, IpcError> {
        // The location and the directory owner always come from the real current user; only
        // the identity expected from clients can differ (in tests).
        let me = Identity::current()?;
        let (dir, path) = locate(name, me)?;
        ensure_private_dir(&dir, me.uid)?;
        Listener::bind_at(path, expected)
    }

    /// Binds the socket at `path`, whose directory has already been verified.
    fn bind_at(path: PathBuf, expected: Identity) -> Result<Listener, IpcError> {
        let lock = ChannelLock::acquire(lock_path_for(&path))?;

        // This process now holds the channel's lock, so a socket file found here was left by
        // a listener that died without cleaning up, unless something still answers on it.
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(IpcError::Io(e)),
            Ok(meta) if !meta.file_type().is_socket() => {
                return Err(IpcError::Io(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the socket path exists and is not a socket",
                )));
            }
            Ok(_) => match StdUnixStream::connect(&path) {
                // Never replace a live endpoint.
                Ok(_) => return Err(IpcError::AddrInUse),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(IpcError::Io(e)),
                    }
                }
                Err(e) => return Err(IpcError::Io(e)),
            },
        }

        let inner = UnixListener::bind(&path).map_err(|e| {
            if e.kind() == io::ErrorKind::AddrInUse { IpcError::AddrInUse } else { IpcError::Io(e) }
        })?;
        Ok(Listener { inner, path, expected, _lock: lock })
    }

    pub(super) async fn accept(&mut self) -> Result<(Stream, Option<u32>, Elevation), IpcError> {
        loop {
            // Cancel safe: tokio's `accept` loses no connection when dropped.
            let (stream, _addr) = self.inner.accept().await?;
            match stream.peer_cred() {
                // The user's own processes, and root, which the daemon answers with a refusal
                // unless it is root too (spec §12.4).
                Ok(cred)
                    if self.expected.same_user(&Identity { uid: cred.uid() })
                        || cred.uid() == 0 =>
                {
                    let pid = cred.pid().and_then(|pid| u32::try_from(pid).ok());
                    return Ok((stream, pid, elevation_of(cred.uid())));
                }
                Ok(cred) => tracing::warn!(
                    endpoint = %self.path.display(),
                    peer_uid = cred.uid(),
                    peer_pid = cred.pid(),
                    "rejected an IPC peer: it runs as another user"
                ),
                Err(error) => tracing::warn!(
                    endpoint = %self.path.display(),
                    %error,
                    "rejected an IPC peer: its credentials are not available"
                ),
            }
            // Dropping the stream closes it before any byte is read.
            drop(stream);
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // Remove the socket file while the lock is still held, so the next listener never
        // finds a leftover from a clean shutdown. The lock file goes afterwards, when the
        // `_lock` field drops.
        let _ = fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------------------------------
// Connect
// ---------------------------------------------------------------------------------------

/// Maps a failed `connect(2)`. `Ok(())` asks the caller to retry: the socket exists but its
/// accept backlog is full.
fn retry_connect(e: io::Error, deadline: Instant) -> Result<(), IpcError> {
    match e.kind() {
        // No socket file, or a leftover file nobody listens on: no daemon.
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Err(IpcError::NotRunning),
        io::ErrorKind::WouldBlock if Instant::now() < deadline => Ok(()),
        io::ErrorKind::WouldBlock => Err(IpcError::Busy),
        _ => Err(IpcError::Io(e)),
    }
}

/// What every client does before it connects: find the socket and verify its directory.
fn prepare_connect<'a>(name: impl Into<Label<'a>>) -> Result<(Identity, PathBuf), IpcError> {
    let me = Identity::current()?;
    let (dir, path) = locate(name, me)?;
    check_dir_for_connect(&dir, me.uid)?;
    Ok((me, path))
}

/// Connects to the socket at `path` and verifies that its server runs as `expected`
/// (spec §13.1). The one code path behind both the async and the blocking client.
async fn connect_at(path: &Path, expected: Identity) -> Result<(Stream, Option<u32>), IpcError> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut delay = BUSY_RETRY_MIN;
    let stream = loop {
        match UnixStream::connect(path).await {
            Ok(stream) => break stream,
            // A non-blocking connect to a socket with a full backlog fails with EAGAIN on
            // Linux instead of waiting.
            Err(e) => retry_connect(e, deadline)?,
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(BUSY_RETRY_MAX);
    };
    let cred = stream.peer_cred()?;
    if !expected.same_user(&Identity { uid: cred.uid() }) {
        tracing::warn!(
            endpoint = %path.display(),
            peer_uid = cred.uid(),
            "refused an IPC endpoint that is not served by the current user"
        );
        return Err(IpcError::PeerRejected);
    }
    let pid = cred.pid().and_then(|pid| u32::try_from(pid).ok());
    Ok((stream, pid))
}

pub(super) async fn connect<'a>(
    name: impl Into<Label<'a>>,
) -> Result<(Stream, Option<u32>), IpcError> {
    let (me, path) = prepare_connect(name)?;
    connect_at(&path, me).await
}

/// The elevation of a process whose effective UID is `uid`.
fn elevation_of(uid: u32) -> Elevation {
    if uid == 0 { Elevation::Elevated } else { Elevation::Standard }
}

/// The elevation of this process: root or not.
pub(super) fn process_elevation() -> Elevation {
    elevation_of(rustix::process::geteuid().as_raw())
}

// ---------------------------------------------------------------------------------------
// Blocking stream
// ---------------------------------------------------------------------------------------

/// A blocking socket. Unix sockets allow concurrent reads and writes on duplicated
/// descriptors, so no extra machinery is needed.
#[derive(Debug)]
pub(super) struct BlockingStream {
    socket: StdUnixStream,
}

impl BlockingStream {
    pub(super) fn try_clone(&self) -> io::Result<BlockingStream> {
        Ok(BlockingStream { socket: self.socket.try_clone()? })
    }

    pub(super) fn shutdown(&self) -> io::Result<()> {
        match self.socket.shutdown(Shutdown::Both) {
            // Already disconnected by the peer (macOS reports this as ENOTCONN).
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            other => other,
        }
    }

    pub(super) fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.socket).read(buf)
    }

    pub(super) fn write(&self, buf: &[u8]) -> io::Result<usize> {
        (&self.socket).write(buf)
    }
}

/// The blocking twin of [`connect_at`]: it runs that same function, including the server-UID
/// check, on a private current-thread runtime and then hands the socket over as a plain
/// blocking one.
///
/// Peer credentials of a `std` socket are not available in stable Rust, and `block_on` panics
/// on a thread that already drives a runtime, so the runtime lives on a helper thread of its
/// own. A connect happens once per client session; the extra thread does not matter.
fn connect_blocking_at(path: &Path, expected: Identity) -> Result<BlockingStream, IpcError> {
    let connected = std::thread::scope(|scope| {
        let helper = scope.spawn(|| -> Result<StdUnixStream, IpcError> {
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build()?;
            let (stream, _pid) = runtime.block_on(connect_at(path, expected))?;
            // Deregisters the socket from the private runtime before that is dropped.
            Ok(stream.into_std()?)
        });
        helper.join()
    });
    let socket = match connected {
        Ok(result) => result?,
        Err(_) => return Err(IpcError::Io(io::Error::other("the connect helper thread panicked"))),
    };
    // Tokio's sockets are non-blocking; this stream's reads and writes must block.
    socket.set_nonblocking(false)?;
    Ok(BlockingStream { socket })
}

pub(super) fn connect_blocking<'a>(name: impl Into<Label<'a>>) -> Result<BlockingStream, IpcError> {
    let (me, path) = prepare_connect(name)?;
    connect_blocking_at(&path, me)
}

/// Connects to a Unix socket by its absolute path (a CROP endpoint, `super::CropEndpoint`, or the
/// socket a WSL agent serves inside a distribution), checking that its server runs as this user.
/// The directory is not checked: the server's UID is what keeps the token from another user.
pub(super) fn connect_blocking_named(name: &str) -> Result<BlockingStream, IpcError> {
    let path = Path::new(name);
    if !path.is_absolute() || name.len() >= SUN_PATH_LEN {
        return Err(IpcError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not the absolute path of a socket",
        )));
    }
    connect_blocking_at(path, Identity::current()?)
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use console_protocol::Channel;

    use super::super::tests::unique_channel;
    use super::*;

    fn me() -> Identity {
        Identity::current().unwrap()
    }

    #[test]
    fn only_root_is_elevated() {
        assert_eq!(elevation_of(0), Elevation::Elevated);
        assert_eq!(elevation_of(1000), Elevation::Standard);
        assert_eq!(
            process_elevation() == Elevation::Elevated,
            rustix::process::geteuid().is_root()
        );
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    /// A temporary directory that only this user can use, the kind of parent a socket
    /// directory has in real use (`$XDG_RUNTIME_DIR`, `/run/user/<uid>`). A plain
    /// `tempfile::tempdir()` is created `0777 & !umask`: group-writable under `umask 002`
    /// (Ubuntu's default for a user with a group of its own), and such a parent is refused.
    fn private_root() -> tempfile::TempDir {
        let root =
            tempfile::Builder::new().permissions(Permissions::from_mode(0o700)).tempdir().unwrap();
        assert_eq!(mode_of(root.path()), 0o700, "the umask removed owner bits");
        root
    }

    /// Resolves the socket directory for a made-up environment.
    fn resolve(macos: bool, vars: &[(&str, &str)], existing: &[&str]) -> Result<PathBuf, IpcError> {
        let env = |name: &str| {
            vars.iter().find(|(key, _)| *key == name).map(|(_, value)| OsString::from(value))
        };
        let is_dir = |path: &Path| existing.iter().any(|dir| Path::new(dir) == path);
        socket_dir(macos, 1000, &env, &is_dir)
    }

    #[test]
    fn the_linux_socket_directory_follows_the_documented_order() {
        // Spec §6.5: `$XDG_RUNTIME_DIR/console/`.
        let vars = [("XDG_RUNTIME_DIR", "/run/user/1000"), ("HOME", "/home/u")];
        assert_eq!(resolve(false, &vars, &[]).unwrap(), Path::new("/run/user/1000/console"));
        let vars = [("XDG_RUNTIME_DIR", "/custom/rt"), ("HOME", "/home/u")];
        assert_eq!(
            resolve(false, &vars, &["/run/user/1000"]).unwrap(),
            Path::new("/custom/rt/console")
        );

        // Unset, empty, or relative (invalid per the XDG specification): logind's directory
        // when it exists.
        for runtime in [None, Some(""), Some("run")] {
            let mut vars = vec![("HOME", "/home/u")];
            vars.extend(runtime.map(|value| ("XDG_RUNTIME_DIR", value)));
            assert_eq!(
                resolve(false, &vars, &["/run/user/1000"]).unwrap(),
                Path::new("/run/user/1000/console")
            );
            // Otherwise the state directory.
            assert_eq!(
                resolve(false, &vars, &[]).unwrap(),
                Path::new("/home/u/.local/state/console/run")
            );
        }
        let vars = [("XDG_STATE_HOME", "/data/state"), ("HOME", "/home/u")];
        assert_eq!(resolve(false, &vars, &[]).unwrap(), Path::new("/data/state/console/run"));
        let vars = [("XDG_STATE_HOME", "relative"), ("HOME", "/home/u")];
        assert_eq!(
            resolve(false, &vars, &[]).unwrap(),
            Path::new("/home/u/.local/state/console/run")
        );

        // Nothing to go by: an error, never a guess in a shared directory.
        assert!(matches!(resolve(false, &[], &[]), Err(IpcError::NoRuntimeDir)));
        assert!(matches!(resolve(false, &[("HOME", "home")], &[]), Err(IpcError::NoRuntimeDir)));
    }

    #[test]
    fn the_macos_socket_directory_is_the_per_user_temporary_directory() {
        let tmp = "/var/folders/zz/zyxvpxvq6csfxvn_n0000000000000/T/";
        let vars = [("TMPDIR", tmp), ("XDG_RUNTIME_DIR", "/ignored"), ("HOME", "/Users/u")];
        let dir = resolve(true, &vars, &["/run/user/1000"]).unwrap();
        assert_eq!(dir, Path::new("/var/folders/zz/zyxvpxvq6csfxvn_n0000000000000/T/console"));
        // The longest channel name still fits `sun_path` there (104 bytes on macOS).
        let longest = "a".repeat(console_protocol::endpoint::MAX_CHANNEL_LEN);
        assert!(dir.join(format!("{longest}.sock")).as_os_str().len() < 104);

        assert!(matches!(resolve(true, &[("HOME", "/Users/u")], &[]), Err(IpcError::NoRuntimeDir)));
        assert!(matches!(resolve(true, &[("TMPDIR", "tmp")], &[]), Err(IpcError::NoRuntimeDir)));
    }

    #[test]
    fn a_path_that_does_not_fit_sun_path_is_an_error_not_truncated() {
        let channel = Channel::stable();
        // "/<dir>/stable.sock" is the directory plus 12 bytes.
        let fits = PathBuf::from(format!("/{}", "d".repeat(SUN_PATH_LEN - 1 - 12 - 1)));
        let path = socket_path_in(&fits, &channel).unwrap();
        assert_eq!(path.as_os_str().len(), SUN_PATH_LEN - 1);

        let too_long = PathBuf::from(format!("/{}", "d".repeat(SUN_PATH_LEN - 1 - 12)));
        match socket_path_in(&too_long, &channel) {
            Err(IpcError::NameTooLong { len, max }) => {
                assert_eq!(len, SUN_PATH_LEN);
                assert_eq!(max, SUN_PATH_LEN - 1);
            }
            other => panic!("expected NameTooLong, got {other:?}"),
        }
    }

    /// Spec §6.5 "Access control": directory `0700`, owned by the user.
    #[tokio::test]
    async fn bind_creates_the_socket_directory_private_to_the_user() {
        let channel = unique_channel("dir");
        let _listener = Listener::bind(&channel, me()).unwrap();
        let (dir, path) = locate(&channel, me()).unwrap();
        let meta = fs::symlink_metadata(&dir).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.uid(), me().uid);
        assert_eq!(meta.mode() & 0o777, 0o700);
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());
    }

    #[test]
    fn a_directory_with_wider_permissions_is_refused_and_never_repaired() {
        let root = private_root();
        let dir = root.path().join("console");
        ensure_private_dir(&dir, me().uid).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        check_dir_for_connect(&dir, me().uid).unwrap();

        for mode in [0o755, 0o750, 0o701, 0o777, 0o500] {
            fs::set_permissions(&dir, Permissions::from_mode(mode)).unwrap();
            // Neither the listener nor a client accepts it, and nobody changes it back.
            assert!(matches!(
                ensure_private_dir(&dir, me().uid),
                Err(IpcError::InsecureDirectory(refused)) if refused == dir
            ));
            assert!(matches!(
                check_dir_for_connect(&dir, me().uid),
                Err(IpcError::InsecureDirectory(refused)) if refused == dir
            ));
            assert_eq!(mode_of(&dir), mode, "the directory must be left as it was found");
        }
        fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
    }

    /// Lead decision: the socket directory never lives in a directory others can write to.
    #[test]
    fn a_directory_inside_a_parent_writable_by_others_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("shared");
        fs::create_dir(&parent).unwrap();
        let dir = parent.join("console");

        // Like `/tmp`: world-writable with the sticky bit; and plain group-writable.
        for mode in [0o1777, 0o770, 0o757] {
            fs::set_permissions(&parent, Permissions::from_mode(mode)).unwrap();
            assert!(matches!(
                ensure_private_dir(&dir, me().uid),
                Err(IpcError::InsecureDirectory(refused)) if refused == parent
            ));
            assert!(matches!(
                check_dir_for_connect(&dir, me().uid),
                Err(IpcError::InsecureDirectory(_))
            ));
        }

        fs::set_permissions(&parent, Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&dir, me().uid).unwrap();
        check_dir_for_connect(&dir, me().uid).unwrap();
    }

    #[test]
    fn missing_parents_of_the_state_directory_are_created_private() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state").join("console").join("run");
        ensure_private_dir(&dir, me().uid).unwrap();
        for created in
            [&dir, &root.path().join("state").join("console"), &root.path().join("state")]
        {
            assert_eq!(mode_of(created), 0o700, "{}", created.display());
        }
    }

    #[test]
    fn a_directory_of_another_user_or_a_symlink_is_refused() {
        let root = private_root();
        let dir = root.path().join("console");
        ensure_private_dir(&dir, me().uid).unwrap();

        // Owned by somebody else, as far as the check can tell.
        let other = Identity::other_for_tests().uid;
        assert!(matches!(
            check_private_dir(&dir, other),
            Err(IpcError::InsecureDirectory(path)) if path == dir
        ));
        assert!(matches!(
            check_dir_for_connect(&dir, other),
            Err(IpcError::InsecureDirectory(path)) if path == dir
        ));

        // A symlink to a perfectly private directory is still not the directory itself.
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(matches!(
            ensure_private_dir(&link, me().uid),
            Err(IpcError::InsecureDirectory(path)) if path == link
        ));

        // A regular file in the directory's place.
        let file = root.path().join("file");
        fs::write(&file, b"").unwrap();
        assert!(matches!(
            ensure_private_dir(&file, me().uid),
            Err(IpcError::InsecureDirectory(path)) if path == file
        ));
        assert_eq!(fs::read(&file).unwrap(), b"");

        // No directory at all: for a client that simply means no daemon.
        let absent = root.path().join("absent");
        assert!(matches!(check_dir_for_connect(&absent, me().uid), Err(IpcError::NotRunning)));
    }

    /// Spec §13.1: a client talks only to a server of its own user. The async and the
    /// blocking client share the check; the blocking one is called from inside a runtime
    /// here, which must not panic.
    #[tokio::test]
    async fn a_server_of_another_user_is_refused_by_async_and_blocking_clients() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("c.sock");
        let _live = Listener::bind_at(path.clone(), me()).unwrap();

        let other = Identity::other_for_tests();
        assert!(matches!(connect_at(&path, other).await, Err(IpcError::PeerRejected)));
        assert!(matches!(connect_blocking_at(&path, other), Err(IpcError::PeerRejected)));

        let (_stream, pid) = connect_at(&path, me()).await.unwrap();
        assert_eq!(pid, Some(std::process::id()));
        let blocking = connect_blocking_at(&path, me()).unwrap();
        // The handed-over socket blocks: with nothing to read it waits for the timeout,
        // where a non-blocking socket would fail at once.
        let wait = std::time::Duration::from_millis(200);
        blocking.socket.set_read_timeout(Some(wait)).unwrap();
        let started = Instant::now();
        let mut byte = [0u8; 1];
        let err = blocking.read(&mut byte).unwrap_err();
        assert!(
            matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut),
            "{err:?}"
        );
        assert!(started.elapsed() >= wait / 2, "returned after {:?}", started.elapsed());
    }

    /// A leftover socket file with no listener is replaced; a live one is not.
    #[tokio::test]
    async fn a_stale_socket_is_replaced_and_a_live_one_is_not() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("c.sock");

        // A listener that dies without cleanup: the file stays, nothing listens.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());
        assert!(matches!(
            StdUnixStream::connect(&path),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused
        ));

        let live = Listener::bind_at(path.clone(), me()).unwrap();
        StdUnixStream::connect(&path).unwrap();

        // A second listener cannot take the name while the first lives.
        assert!(matches!(Listener::bind_at(path.clone(), me()), Err(IpcError::AddrInUse)));
        StdUnixStream::connect(&path).expect("the live socket must not have been replaced");

        // A clean drop removes the socket file and the lock file, and frees the name.
        drop(live);
        assert!(fs::symlink_metadata(&path).is_err());
        assert!(fs::symlink_metadata(lock_path_for(&path)).is_err());
        let _again = Listener::bind_at(path.clone(), me()).unwrap();
    }

    /// What a killed listener leaves behind: its socket file and its lock file, unlocked.
    #[tokio::test]
    async fn the_leftovers_of_a_crashed_listener_are_taken_over() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("c.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        fs::write(lock_path_for(&path), b"").unwrap();

        let _live = Listener::bind_at(path.clone(), me()).unwrap();
        StdUnixStream::connect(&path).unwrap();
        assert!(matches!(Listener::bind_at(path.clone(), me()), Err(IpcError::AddrInUse)));
    }

    #[test]
    fn a_lock_on_a_removed_lock_file_does_not_count() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("c.sock.lock");

        let first = ChannelLock::acquire(path.clone()).unwrap();
        assert!(matches!(ChannelLock::acquire(path.clone()), Err(IpcError::AddrInUse)));

        // A file descriptor opened before the holder removed the file: locking it succeeds
        // once the holder is gone, but it guards nothing.
        let orphan = File::open(&path).unwrap();
        drop(first);
        assert!(fs::symlink_metadata(&path).is_err(), "a clean drop removes the lock file");
        flock(&orphan, FlockOperation::NonBlockingLockExclusive).unwrap();

        // The orphan's lock does not keep a new listener out, and the new lock is exclusive.
        let second = ChannelLock::acquire(path.clone()).unwrap();
        assert!(matches!(ChannelLock::acquire(path.clone()), Err(IpcError::AddrInUse)));
        drop(second);
        drop(orphan);
    }

    /// A live socket whose owner does not hold the lock (a foreign program, or a listener
    /// from before the lock existed) is still never replaced.
    #[tokio::test]
    async fn a_live_socket_without_the_lock_is_not_replaced() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("c.sock");
        let foreign = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(matches!(Listener::bind_at(path.clone(), me()), Err(IpcError::AddrInUse)));
        StdUnixStream::connect(&path).unwrap();
        drop(foreign);
    }

    #[tokio::test]
    async fn a_non_socket_file_at_the_socket_path_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("c.sock");
        fs::write(&path, b"keep").unwrap();
        assert!(matches!(
            Listener::bind_at(path.clone(), me()),
            Err(IpcError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(&path).unwrap(), b"keep");
    }

    // --- A real second user ----------------------------------------------------------------

    /// Selects the role of [`peer_helper`].
    const PEER_ROLE_ENV: &str = "CONSOLE_PLATFORM_PEER_ROLE";
    /// The socket the helper connects to or listens on.
    const PEER_PATH_ENV: &str = "CONSOLE_PLATFORM_PEER_PATH";
    /// The user the helper runs as (`nobody` on Linux). A process can run as any UID; no
    /// account is needed.
    const OTHER_UID: u32 = 65_534;
    /// Marks the helper's report among libtest's own output.
    const PEER_MARK: &str = "@@ ";

    /// This test binary, running [`peer_helper`] as [`OTHER_UID`]. Killed and reaped on drop,
    /// so nothing outlives a failed test.
    struct Helper(std::process::Child);

    impl Helper {
        fn start(role: &str, path: &Path) -> Helper {
            use std::os::unix::process::CommandExt;

            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "ipc::sys::tests::peer_helper", "--nocapture"])
                .env(PEER_ROLE_ENV, role)
                .env(PEER_PATH_ENV, path)
                // With `uid` set, the standard library also drops the supplementary groups.
                .gid(OTHER_UID)
                .uid(OTHER_UID)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            Helper(child)
        }

        /// The helper's marked line, without the mark.
        fn report(&mut self) -> String {
            use std::io::BufRead;

            let stdout = self.0.stdout.take().expect("the report is read once");
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
                    if let Some(report) = line.strip_prefix(PEER_MARK) {
                        let _ = sender.send(report.to_owned());
                    }
                }
            });
            receiver.recv_timeout(std::time::Duration::from_secs(60)).expect("the helper reports")
        }
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The other user's side of [`peers_of_another_user_are_refused_on_both_sides`]. A normal
    /// test run passes straight through.
    #[test]
    fn peer_helper() {
        let Ok(role) = std::env::var(PEER_ROLE_ENV) else { return };
        let path = PathBuf::from(std::env::var_os(PEER_PATH_ENV).expect("socket path"));
        let uid = me().uid;
        let report = match role.as_str() {
            // Connects and says what happened: refused by the file system, or closed by the
            // listener before a single byte.
            "client" => match StdUnixStream::connect(&path) {
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => "denied".to_owned(),
                Err(e) => format!("error {e}"),
                Ok(mut stream) => {
                    stream.set_read_timeout(Some(std::time::Duration::from_secs(20))).unwrap();
                    match stream.read(&mut [0u8; 1]) {
                        Ok(0) => "closed".to_owned(),
                        Ok(_) => "data".to_owned(),
                        Err(e) => format!("error {e}"),
                    }
                }
            },
            // Listens until the parent closes standard input or kills it.
            "server" => {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_io().build().unwrap();
                let _entered = runtime.enter();
                let _listener = Listener::bind_at(path, me()).unwrap();
                println!("{PEER_MARK}uid={uid} listening");
                io::stdout().flush().unwrap();
                let _ = io::copy(&mut io::stdin(), &mut io::sink());
                std::process::exit(0);
            }
            other => format!("error: unknown role {other}"),
        };
        println!("{PEER_MARK}uid={uid} {report}");
        io::stdout().flush().unwrap();
        std::process::exit(0);
    }

    /// Spec §7.1 "`SO_PEERCRED`; other UIDs rejected", §12.2 "IPC: peer identity check,
    /// user-only access control", with a second user for real (§15.1 "peer rejection"):
    ///
    /// * a client of another user is kept away from the socket by its private directory, and
    ///   where it does reach the socket, the listener closes the connection before a
    ///   `Connection` exists for it, and keeps accepting;
    /// * a server of another user is refused by the async and the blocking client.
    ///
    /// Starting a process as another user needs root, so the test does its work only when it
    /// runs as root, on a disposable machine (`cargo xtask remote run --as-system`); run by
    /// anyone else it prints `SKIP:` and passes.
    #[tokio::test]
    async fn peers_of_another_user_are_refused_on_both_sides() {
        if !rustix::process::geteuid().is_root() {
            println!(
                "SKIP: peers_of_another_user_are_refused_on_both_sides: starting a peer as \
                 another user needs root"
            );
            return;
        }
        let other = format!("uid={OTHER_UID}");
        // The other user may enter the root, as everybody may enter `/run/user`.
        let root =
            tempfile::Builder::new().permissions(Permissions::from_mode(0o755)).tempdir().unwrap();

        // Listener side, in a socket directory as `Listener::bind` makes it.
        let dir = root.path().join("console");
        ensure_private_dir(&dir, me().uid).unwrap();
        let path = dir.join("c.sock");
        let mut listener = Listener::bind_at(path.clone(), me()).unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.map(|(_, pid, _)| pid) });
        let client = |path: PathBuf| {
            tokio::task::spawn_blocking(move || Helper::start("client", &path).report())
        };

        assert_eq!(client(path.clone()).await.unwrap(), format!("{other} denied"));
        // Past a directory and a socket that are open to everybody, the peer check is what
        // stops the other user.
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o777)).unwrap();
        for _ in 0..2 {
            assert_eq!(client(path.clone()).await.unwrap(), format!("{other} closed"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!accept.is_finished(), "accept returned a peer of another user");
        // A peer of the listener's own user is still accepted.
        let _same = connect_at(&path, me()).await.unwrap();
        let wait = std::time::Duration::from_secs(20);
        let pid = tokio::time::timeout(wait, accept).await.unwrap().unwrap().unwrap();
        assert_eq!(pid, Some(std::process::id()));

        // Client side: the other user serves a socket that this user can reach.
        let dir = root.path().join("other");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::chown(&dir, Some(OTHER_UID), Some(OTHER_UID)).unwrap();
        let path = dir.join("c.sock");
        let mut server = Helper::start("server", &path);
        assert_eq!(server.report(), format!("{other} listening"));
        let peer = UnixStream::connect(&path).await.unwrap().peer_cred().unwrap();
        assert_eq!(peer.uid(), OTHER_UID, "the server runs as the other user");
        assert!(matches!(connect_at(&path, me()).await, Err(IpcError::PeerRejected)));
        assert!(matches!(connect_blocking_at(&path, me()), Err(IpcError::PeerRejected)));
    }
}
