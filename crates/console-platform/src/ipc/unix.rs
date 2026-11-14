//! Linux and macOS endpoint: a Unix domain socket (spec §6.5 transport table, §13.2 "IPC").
//!
//! * Location: `$XDG_RUNTIME_DIR/console/<channel>.sock` on Linux, with the fallback
//!   `/tmp/console-<uid>/<channel>.sock` when the variable is unset. macOS has no runtime
//!   directory convention, so it always uses `/tmp/console-<uid>/`: a short, per-user path
//!   that does not depend on the environment, so every process of the user derives the same
//!   name (the scheme tmux uses).
//! * Access control: the directory is a real directory (not a symlink), owned by the user,
//!   with mode `0700`. The listener creates or repairs it; clients only verify it. Because
//!   nobody else can create a file in that directory, a client that finds a socket there
//!   knows it belongs to its own user.
//! * Peer check: the listener compares the peer's UID (`SO_PEERCRED` on Linux, `getpeereid`
//!   on macOS, both through `peer_cred`) with its own and drops other users.
//! * Squat resistance and stale sockets: a listener holds an exclusive `flock` on
//!   `<channel>.sock.lock` for its lifetime. Whoever holds the lock may replace a leftover
//!   socket file; a socket that still accepts connections is never replaced. A listener that
//!   shuts down removes its socket file and then its lock file.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Instant;

use console_protocol::Channel;
use rustix::fs::{FlockOperation, flock};
use tokio::net::{UnixListener, UnixStream};

use super::{BUSY_RETRY_MAX, BUSY_RETRY_MIN, BUSY_TIMEOUT, IpcError};

/// Size of `sockaddr_un.sun_path`, including the terminating NUL.
#[cfg(any(target_os = "linux", target_os = "android"))]
const SUN_PATH_LEN: usize = 108;
/// Size of `sockaddr_un.sun_path`, including the terminating NUL.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SUN_PATH_LEN: usize = 104;

/// Either end of a connected socket.
pub(super) type Stream = UnixStream;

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
/// `xdg_runtime_dir` is the value of `XDG_RUNTIME_DIR`; pass `None` where the platform does
/// not use it. A relative or empty value is ignored, as the XDG specification requires.
fn socket_dir(uid: u32, xdg_runtime_dir: Option<OsString>) -> PathBuf {
    match xdg_runtime_dir.map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir.join("console"),
        _ => PathBuf::from(format!("/tmp/console-{uid}")),
    }
}

/// The socket path for `channel` inside `dir`, or `NameTooLong` when it does not fit
/// `sun_path`. The path is never truncated.
fn socket_path_in(dir: &Path, channel: &Channel) -> Result<PathBuf, IpcError> {
    let path = dir.join(format!("{channel}.sock"));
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

/// The socket directory and socket path for `channel` and the user `me`.
fn locate(channel: &Channel, me: Identity) -> Result<(PathBuf, PathBuf), IpcError> {
    let xdg = if cfg!(target_os = "macos") { None } else { std::env::var_os("XDG_RUNTIME_DIR") };
    let dir = socket_dir(me.uid, xdg);
    let path = socket_path_in(&dir, channel)?;
    Ok((dir, path))
}

pub(super) fn endpoint_name(channel: &Channel) -> Result<String, IpcError> {
    let (_dir, path) = locate(channel, Identity::current()?)?;
    Ok(path.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------------------
// Directory access control
// ---------------------------------------------------------------------------------------

/// Verifies that `dir` is a real directory owned by `uid` with no access for group or others.
///
/// With `repair`, a directory owned by the user but with other permission bits is set to
/// exactly `0700`; without it, such a directory is refused.
fn check_private_dir(dir: &Path, uid: u32, repair: bool) -> Result<(), IpcError> {
    // `symlink_metadata` does not follow a symlink at `dir`: a link planted in a shared
    // parent such as `/tmp` is refused instead of followed.
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() || meta.uid() != uid {
        return Err(IpcError::InsecureDirectory(dir.to_path_buf()));
    }
    if meta.mode() & 0o777 == 0o700 {
        return Ok(());
    }
    if !repair {
        return Err(IpcError::InsecureDirectory(dir.to_path_buf()));
    }
    // The directory is the user's own, so nobody else can swap it between the check above
    // and this call (the shared parent `/tmp` is sticky).
    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_dir() && meta.uid() == uid && meta.mode() & 0o777 == 0o700 {
        Ok(())
    } else {
        Err(IpcError::InsecureDirectory(dir.to_path_buf()))
    }
}

/// Creates `dir` with mode `0700` if it does not exist, then verifies it (repairing the mode
/// of a directory the user already owns). The parent directory must exist.
fn ensure_private_dir(dir: &Path, uid: u32) -> Result<(), IpcError> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(IpcError::Io(e)),
    }
    check_private_dir(dir, uid, true)
}

/// The client's view of the directory: absent means no daemon; anything but a private
/// directory of the user is refused.
fn check_dir_for_connect(dir: &Path, uid: u32) -> Result<(), IpcError> {
    match check_private_dir(dir, uid, false) {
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
    pub(super) fn bind(channel: &Channel, expected: Identity) -> Result<Listener, IpcError> {
        // The location and the directory owner always come from the real current user; only
        // the identity expected from clients can differ (in tests).
        let me = Identity::current()?;
        let (dir, path) = locate(channel, me)?;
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

    pub(super) async fn accept(&mut self) -> Result<(Stream, Option<u32>), IpcError> {
        loop {
            // Cancel safe: tokio's `accept` loses no connection when dropped.
            let (stream, _addr) = self.inner.accept().await?;
            match stream.peer_cred() {
                Ok(cred) if self.expected.same_user(&Identity { uid: cred.uid() }) => {
                    let pid = cred.pid().and_then(|pid| u32::try_from(pid).ok());
                    return Ok((stream, pid));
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

pub(super) async fn connect(channel: &Channel) -> Result<(Stream, Option<u32>), IpcError> {
    let me = Identity::current()?;
    let (dir, path) = locate(channel, me)?;
    check_dir_for_connect(&dir, me.uid)?;
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut delay = BUSY_RETRY_MIN;
    let stream = loop {
        match UnixStream::connect(&path).await {
            Ok(stream) => break stream,
            // A non-blocking connect to a socket with a full backlog fails with EAGAIN on
            // Linux instead of waiting.
            Err(e) => retry_connect(e, deadline)?,
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(BUSY_RETRY_MAX);
    };
    // The private directory already proves who serves the socket; the credentials confirm it
    // and give the daemon's PID.
    let cred = stream.peer_cred()?;
    if !me.same_user(&Identity { uid: cred.uid() }) {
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

pub(super) fn connect_blocking(channel: &Channel) -> Result<BlockingStream, IpcError> {
    let me = Identity::current()?;
    let (dir, path) = locate(channel, me)?;
    // The server's identity is established by the directory: only the user can create a
    // socket inside a `0700` directory the user owns.
    check_dir_for_connect(&dir, me.uid)?;
    // A blocking connect waits for backlog space instead of failing, so no retry loop.
    match StdUnixStream::connect(&path) {
        Ok(socket) => Ok(BlockingStream { socket }),
        Err(e) => match e.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Err(IpcError::NotRunning),
            _ => Err(IpcError::Io(e)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::unique_channel;
    use super::*;

    fn me() -> Identity {
        Identity::current().unwrap()
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o777
    }

    #[test]
    fn the_socket_directory_follows_the_platform_convention() {
        // Spec §6.5: `$XDG_RUNTIME_DIR/console/` on Linux.
        assert_eq!(
            socket_dir(1000, Some("/run/user/1000".into())),
            PathBuf::from("/run/user/1000/console")
        );
        // Unset, empty, or relative (invalid per the XDG specification): per-user fallback.
        assert_eq!(socket_dir(1000, None), PathBuf::from("/tmp/console-1000"));
        assert_eq!(socket_dir(1000, Some("".into())), PathBuf::from("/tmp/console-1000"));
        assert_eq!(socket_dir(501, Some("run".into())), PathBuf::from("/tmp/console-501"));
        // Different users never share a fallback directory.
        assert_ne!(socket_dir(1000, None), socket_dir(1001, None));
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
    fn a_directory_with_wider_permissions_is_repaired_by_the_listener_only() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("console");
        ensure_private_dir(&dir, me().uid).unwrap();
        assert_eq!(mode_of(&dir), 0o700);

        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        // A client refuses it as it is.
        assert!(matches!(
            check_dir_for_connect(&dir, me().uid),
            Err(IpcError::InsecureDirectory(_))
        ));
        // The listener owns the directory and restores the mode.
        ensure_private_dir(&dir, me().uid).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        check_dir_for_connect(&dir, me().uid).unwrap();
    }

    #[test]
    fn a_directory_of_another_user_or_a_symlink_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("console");
        ensure_private_dir(&dir, me().uid).unwrap();

        // Owned by somebody else, as far as the check can tell.
        let other = Identity::other_for_tests().uid;
        assert!(matches!(
            check_private_dir(&dir, other, true),
            Err(IpcError::InsecureDirectory(_))
        ));
        assert!(matches!(check_dir_for_connect(&dir, other), Err(IpcError::InsecureDirectory(_))));

        // A symlink to a perfectly private directory is still not the directory itself.
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(matches!(ensure_private_dir(&link, me().uid), Err(IpcError::InsecureDirectory(_))));

        // A regular file in the directory's place.
        let file = root.path().join("file");
        fs::write(&file, b"").unwrap();
        assert!(matches!(ensure_private_dir(&file, me().uid), Err(IpcError::InsecureDirectory(_))));

        // No directory at all: for a client that simply means no daemon.
        let absent = root.path().join("absent");
        assert!(matches!(check_dir_for_connect(&absent, me().uid), Err(IpcError::NotRunning)));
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
}
