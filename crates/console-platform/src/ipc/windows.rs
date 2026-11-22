//! Windows endpoint: a named pipe (spec §6.5 transport table, §13.2 "IPC").
//!
//! * Name: `\\.\pipe\console-<channel>-<first 16 hex digits of SHA-256(user SID string)>`.
//! * Squat resistance: the first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`,
//!   which fails when the name already exists.
//! * Access control: a protected DACL granting access to the user's SID and SYSTEM only,
//!   and `PIPE_REJECT_REMOTE_CLIENTS`.
//! * Peer check: `GetNamedPipeClientProcessId`, then the user SID of that process's token is
//!   compared with the listener's. Clients make the mirror check on the server process
//!   (`GetNamedPipeServerProcessId`), because the pipe namespace is shared by all users and
//!   a client must not talk to a pipe another user created first.

use std::fmt::Write as _;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    CopySid, EqualSid, GetLengthSid, GetTokenInformation, IsValidSid, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use super::{BUSY_RETRY_MAX, BUSY_RETRY_MIN, BUSY_TIMEOUT, Elevation, IpcError, Label};

/// Longest pipe name Windows accepts, in characters, including the `\\.\pipe\` prefix.
const MAX_PIPE_NAME: usize = 256;

/// Converts a `windows` crate error into an `io::Error` that carries the plain Win32 code.
///
/// The crate's own `From` impl stores the `HRESULT`, which `io::Error::kind` and
/// `raw_os_error` comparisons do not understand.
fn win_err(e: windows::core::Error) -> io::Error {
    let hresult = e.code().0 as u32;
    if hresult & 0xFFFF_0000 == 0x8007_0000 {
        // FACILITY_WIN32: the low 16 bits are the Win32 error code.
        io::Error::from_raw_os_error((hresult & 0xFFFF) as i32)
    } else {
        io::Error::other(e)
    }
}

/// Whether `e` carries the Win32 error `code`.
fn is_win32(e: &io::Error, code: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    e.raw_os_error() == Some(code.0 as i32)
}

// ---------------------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------------------

/// An owned copy of a security identifier.
struct Sid {
    /// The SID's bytes. `u32` storage gives the alignment a `SID` needs; a SID's length is
    /// always a multiple of four bytes (8-byte header plus 32-bit sub-authorities).
    words: Vec<u32>,
}

impl Sid {
    /// Copies the SID at `psid`.
    ///
    /// # Safety
    ///
    /// `psid` must point to readable memory that holds a SID structure.
    unsafe fn copy_from(psid: PSID) -> io::Result<Sid> {
        // SAFETY: the caller guarantees `psid` points to a SID structure.
        if psid.0.is_null() || !unsafe { IsValidSid(psid) }.as_bool() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid SID"));
        }
        // SAFETY: `psid` was validated above.
        let len = unsafe { GetLengthSid(psid) } as usize;
        let mut words = vec![0u32; len.div_ceil(4)];
        let capacity = (words.len() * 4) as u32;
        // SAFETY: the destination is `capacity` writable bytes, at least the SID's length,
        // and the source is a valid SID.
        unsafe { CopySid(capacity, PSID(words.as_mut_ptr().cast()), psid) }.map_err(win_err)?;
        Ok(Sid { words })
    }

    /// A pointer to the SID, valid while `self` is alive. Never written through.
    fn as_psid(&self) -> PSID {
        PSID(self.words.as_ptr().cast_mut().cast())
    }

    /// The user SID of an access token opened with `TOKEN_QUERY`.
    fn of_token(token: HANDLE) -> io::Result<Sid> {
        let mut needed = 0u32;
        // SAFETY: a size query; no buffer is passed and `needed` is a valid out pointer.
        // The call is expected to fail with ERROR_INSUFFICIENT_BUFFER.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        // `u64` storage gives the pointer alignment `TOKEN_USER` needs.
        let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
        let capacity = (buf.len() * 8) as u32;
        // SAFETY: `buf` is `capacity` writable bytes and `needed` is a valid out pointer.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                capacity,
                &mut needed,
            )
        }
        .map_err(win_err)?;
        // SAFETY: on success the system wrote a `TOKEN_USER` at the start of `buf`, which is
        // large enough and suitably aligned for it.
        let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
        // SAFETY: `User.Sid` points to a SID inside `buf`, which is still alive.
        unsafe { Sid::copy_from(user.User.Sid) }
    }

    /// The user SID of the primary token of `process`, a handle with
    /// `PROCESS_QUERY_LIMITED_INFORMATION` access (or the current-process pseudo handle).
    fn of_process_handle(process: HANDLE) -> io::Result<Sid> {
        let mut token = HANDLE::default();
        // SAFETY: `process` is a valid process handle and `token` a valid out pointer.
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.map_err(win_err)?;
        // SAFETY: `OpenProcessToken` succeeded, so `token` is a handle this code owns.
        let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
        Sid::of_token(HANDLE(token.as_raw_handle()))
    }

    /// The string form, e.g. `S-1-5-21-…-1001`.
    fn to_string_sid(&self) -> io::Result<String> {
        let mut out = PWSTR::null();
        // SAFETY: `self` holds a valid SID and `out` is a valid out pointer.
        unsafe { ConvertSidToStringSidW(self.as_psid(), &mut out) }.map_err(win_err)?;
        // SAFETY: on success `out` is a NUL-terminated UTF-16 string.
        let text = unsafe { out.to_string() };
        // SAFETY: the string was allocated by the system with `LocalAlloc` and is not used
        // after this point.
        unsafe { LocalFree(Some(HLOCAL(out.0.cast()))) };
        text.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Parses a string SID such as `S-1-1-0`.
    #[cfg(test)]
    fn parse(text: &str) -> io::Result<Sid> {
        use windows::Win32::Security::Authorization::ConvertStringSidToSidW;

        let mut psid = PSID::default();
        // SAFETY: the string is NUL-terminated by `HSTRING` and `psid` is a valid out pointer.
        unsafe { ConvertStringSidToSidW(&HSTRING::from(text), &mut psid) }.map_err(win_err)?;
        // SAFETY: on success `psid` points to a SID allocated by the system.
        let sid = unsafe { Sid::copy_from(psid) };
        // SAFETY: the SID was allocated with `LocalAlloc` and is not used after this point.
        unsafe { LocalFree(Some(HLOCAL(psid.0))) };
        sid
    }
}

impl std::fmt::Debug for Sid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.to_string_sid() {
            Ok(text) => f.write_str(&text),
            Err(_) => f.write_str("<invalid SID>"),
        }
    }
}

/// The user a process runs as: its token's user SID (spec §13.1 "same-SID peers only").
#[derive(Debug)]
pub(super) struct Identity {
    sid: Sid,
}

impl Identity {
    /// The user of the current process.
    pub(super) fn current() -> io::Result<Identity> {
        // SAFETY: `GetCurrentProcess` has no preconditions; it returns a pseudo handle that
        // needs no closing.
        let process = unsafe { GetCurrentProcess() };
        Ok(Identity { sid: Sid::of_process_handle(process)? })
    }

    /// The user of the process with ID `pid`.
    fn of_process(pid: u32) -> io::Result<Identity> {
        // SAFETY: no pointers are passed; failure is reported through the result.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map_err(win_err)?;
        // SAFETY: `OpenProcess` succeeded, so `process` is a handle this code owns.
        let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
        Ok(Identity { sid: Sid::of_process_handle(HANDLE(process.as_raw_handle()))? })
    }

    /// The SID comparison of the spec's peer check (`EqualSid`).
    pub(super) fn same_user(&self, other: &Identity) -> bool {
        // SAFETY: both pointers refer to valid SIDs owned by `self` and `other`.
        unsafe { EqualSid(self.sid.as_psid(), other.sid.as_psid()) }.is_ok()
    }

    /// An identity no test process runs as: the well-known "Everyone" group SID.
    #[cfg(test)]
    pub(super) fn other_for_tests() -> Identity {
        Identity { sid: Sid::parse("S-1-1-0").expect("S-1-1-0 is a valid SID") }
    }
}

/// Whether the access token `token` (opened with `TOKEN_QUERY`) is elevated.
fn token_elevation(token: HANDLE) -> io::Result<Elevation> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: the destination is a `TOKEN_ELEVATION` of the size passed, and `returned` is a
    // valid out pointer.
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .map_err(win_err)?;
    Ok(if elevation.TokenIsElevated != 0 { Elevation::Elevated } else { Elevation::Standard })
}

/// The elevation of this process; [`Elevation::Standard`] when its token cannot be read.
pub(super) fn process_elevation() -> Elevation {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo handle of the current process is always valid; `token` is a valid out
    // pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return Elevation::Standard;
    }
    // SAFETY: `OpenProcessToken` succeeded, so `token` is a handle this code owns.
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    token_elevation(HANDLE(token.as_raw_handle())).unwrap_or(Elevation::Standard)
}

/// The user and elevation of the process with ID `pid`. A process that opens for a limited
/// query while its token does not is of higher integrity than this one (the token of an
/// elevated process is closed to a non-elevated one): it is reported as elevated, its user not
/// verified. The endpoint's DACL admits only the user and SYSTEM, so no other user is let
/// through by this; the daemon only refuses it (spec §12.4).
fn peer_identity(pid: u32) -> Result<(Option<Identity>, Elevation), PeerCheckError> {
    let no_token = |source| PeerCheckError::NoToken { pid, source };
    // SAFETY: no pointers are passed; failure is reported through the result.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .map_err(|e| no_token(win_err(e)))?;
    // SAFETY: `OpenProcess` succeeded, so `process` is a handle this code owns.
    let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
    let mut token = HANDLE::default();
    // SAFETY: the process handle is valid and `token` a valid out pointer.
    let opened =
        unsafe { OpenProcessToken(HANDLE(process.as_raw_handle()), TOKEN_QUERY, &mut token) };
    if let Err(error) = opened {
        let error = win_err(error);
        return if error.kind() == io::ErrorKind::PermissionDenied {
            Ok((None, Elevation::Elevated))
        } else {
            Err(no_token(error))
        };
    }
    // SAFETY: `OpenProcessToken` succeeded, so `token` is a handle this code owns.
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let token = HANDLE(token.as_raw_handle());
    let sid = Sid::of_token(token).map_err(no_token)?;
    let elevation = token_elevation(token).map_err(no_token)?;
    Ok((Some(Identity { sid }), elevation))
}

/// Why a peer failed the identity check. Logged, never sent to the peer.
#[derive(Debug, thiserror::Error)]
enum PeerCheckError {
    #[error("the peer's process ID is not available: {0}")]
    NoPid(#[source] io::Error),
    #[error("the token of peer process {pid} cannot be read: {source}")]
    NoToken {
        pid: u32,
        #[source]
        source: io::Error,
    },
    #[error("peer process {pid} runs as another user")]
    OtherUser { pid: u32 },
}

/// The spec's peer check (§6.5): the user SID of process `pid`'s token must equal `expected`.
fn check_process(pid: u32, expected: &Identity) -> Result<(), PeerCheckError> {
    let actual =
        Identity::of_process(pid).map_err(|source| PeerCheckError::NoToken { pid, source })?;
    if expected.same_user(&actual) { Ok(()) } else { Err(PeerCheckError::OtherUser { pid }) }
}

/// Checks the client of a connected server pipe instance and returns its process ID and
/// elevation.
fn verify_client(
    pipe: &NamedPipeServer,
    expected: &Identity,
) -> Result<(u32, Elevation), PeerCheckError> {
    let mut pid = 0u32;
    // SAFETY: the handle is a valid pipe handle owned by `pipe`; `pid` is a valid out pointer.
    unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }
        .map_err(|e| PeerCheckError::NoPid(win_err(e)))?;
    match peer_identity(pid)? {
        (Some(actual), elevation) if expected.same_user(&actual) => Ok((pid, elevation)),
        (Some(_), _) => Err(PeerCheckError::OtherUser { pid }),
        (None, elevation) => Ok((pid, elevation)),
    }
}

/// Checks the server process behind the client end `pipe` and returns its process ID.
fn verify_server(pipe: HANDLE, name: &str, me: &Identity) -> Result<u32, IpcError> {
    let mut pid = 0u32;
    // SAFETY: `pipe` is a valid pipe handle owned by the caller; `pid` is a valid out pointer.
    let checked = unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }
        .map_err(|e| PeerCheckError::NoPid(win_err(e)))
        .and_then(|()| check_process(pid, me));
    match checked {
        Ok(()) => Ok(pid),
        Err(reason) => {
            tracing::warn!(
                endpoint = %name,
                %reason,
                "refused an IPC endpoint that is not served by the current user"
            );
            Err(IpcError::PeerRejected)
        }
    }
}

// ---------------------------------------------------------------------------------------
// Naming
// ---------------------------------------------------------------------------------------

/// `\\.\pipe\console-<channel>-<first 16 hex digits of SHA-256(string SID)>` (spec §6.5); a
/// session host's endpoint has its own name where the channel would be.
fn pipe_name<'a>(label: impl Into<Label<'a>>, sid: &str) -> Result<String, IpcError> {
    let label = label.into();
    let digest = Sha256::digest(sid.as_bytes());
    let mut name = format!(r"\\.\pipe\console-{label}-");
    for byte in &digest[..8] {
        // Writing to a `String` cannot fail.
        let _ = write!(name, "{byte:02x}");
    }
    // The name is ASCII, so bytes and characters coincide.
    if name.len() > MAX_PIPE_NAME {
        return Err(IpcError::NameTooLong { len: name.len(), max: MAX_PIPE_NAME });
    }
    Ok(name)
}

/// The pipe name for the endpoint `label` and the user `me`.
fn pipe_name_for<'a>(label: impl Into<Label<'a>>, me: &Identity) -> Result<String, IpcError> {
    pipe_name(label, &me.sid.to_string_sid()?)
}

pub(super) fn endpoint_name<'a>(label: impl Into<Label<'a>>) -> Result<String, IpcError> {
    pipe_name_for(label, &Identity::current()?)
}

// ---------------------------------------------------------------------------------------
// Listener
// ---------------------------------------------------------------------------------------

/// A self-relative security descriptor allocated by the system; freed with `LocalFree`.
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    fn from_sddl(sddl: &str) -> io::Result<SecurityDescriptor> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: the string is NUL-terminated by `HSTRING` and `descriptor` is a valid out
        // pointer.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(win_err)?;
        Ok(SecurityDescriptor(descriptor))
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor was allocated by
        // `ConvertStringSecurityDescriptorToSecurityDescriptorW` with `LocalAlloc`, is owned
        // by `self`, and is not used again.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// Creates one instance of the pipe `name` with the DACL described by `sddl`, rejecting
/// remote clients. With `first`, creation fails if the name already exists (spec §13.2).
///
/// The security descriptor and the pipe type belong to the pipe name: the first instance
/// sets them, and the system does not take them from later instances. Later instances pass
/// the same values anyway, so there is one way to create an instance.
fn create_instance(name: &str, sddl: &str, first: bool) -> io::Result<NamedPipeServer> {
    let descriptor = SecurityDescriptor::from_sddl(sddl)?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    let mut options = ServerOptions::new();
    options.first_pipe_instance(first).reject_remote_clients(true);
    // SAFETY: `attributes` is a valid `SECURITY_ATTRIBUTES` (the `windows` and `windows-sys`
    // definitions are the same `repr(C)` Win32 structure) whose descriptor stays alive until
    // the call returns; the system copies the descriptor into the pipe object.
    unsafe { options.create_with_security_attributes_raw(name, (&raw mut attributes).cast()) }
}

/// The listening side of the pipe.
#[derive(Debug)]
pub(super) struct Listener {
    name: String,
    /// `D:P(A;;GA;;;<user SID>)(A;;GA;;;SY)`: a protected DACL for the user and SYSTEM only.
    sddl: String,
    /// The identity every client must have.
    expected: Identity,
    /// The instance that waits for the next client. It always exists, so the pipe name stays
    /// taken for as long as the listener lives.
    pending: NamedPipeServer,
}

impl Listener {
    pub(super) fn bind<'a>(
        label: impl Into<Label<'a>>,
        expected: Identity,
    ) -> Result<Listener, IpcError> {
        // The name and the DACL always come from the real current user; only the identity
        // expected from clients can differ (in tests).
        let me = Identity::current()?;
        let sid = me.sid.to_string_sid()?;
        let name = pipe_name(label, &sid)?;
        let sddl = format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)");
        let pending = create_instance(&name, &sddl, true).map_err(|e| {
            // FILE_FLAG_FIRST_PIPE_INSTANCE: an existing name fails with ERROR_ACCESS_DENIED.
            if e.kind() == io::ErrorKind::PermissionDenied || is_win32(&e, ERROR_PIPE_BUSY) {
                IpcError::AddrInUse
            } else {
                IpcError::Io(e)
            }
        })?;
        Ok(Listener { name, sddl, expected, pending })
    }

    pub(super) async fn accept(&mut self) -> Result<(Stream, Option<u32>, Elevation), IpcError> {
        loop {
            // Cancel safe: the instance stays in `self.pending`, and a client that connected
            // while nobody was awaiting is reported by the next `connect` call.
            let connected = self.pending.connect().await;
            // Create the replacement before anything else, so the name never has zero
            // instances. If this fails, the connected instance stays pending and the next
            // call picks it up again.
            let next = create_instance(&self.name, &self.sddl, false)?;
            let pipe = std::mem::replace(&mut self.pending, next);
            // A failed connect leaves an unusable instance: it was replaced; report it.
            connected?;
            match verify_client(&pipe, &self.expected) {
                Ok((pid, elevation)) => return Ok((Stream::Server(pipe), Some(pid), elevation)),
                Err(reason) => {
                    tracing::warn!(
                        endpoint = %self.name,
                        %reason,
                        "rejected an IPC peer: identity check failed"
                    );
                    // Dropping the instance closes the connection. The runtime's pipe
                    // implementation (mio) starts a read of up to 4 KiB as soon as a client
                    // connects, so bytes the peer already sent may sit in that internal
                    // buffer; they are discarded with the instance. No byte reaches a
                    // `FrameReader`, because no `Connection` is ever made for this peer.
                    drop(pipe);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------
// Async stream and connect
// ---------------------------------------------------------------------------------------

/// Either end of a connected pipe instance.
#[derive(Debug)]
pub(super) enum Stream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(pipe) => Pin::new(pipe).poll_read(cx, buf),
            Stream::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Server(pipe) => Pin::new(pipe).poll_write(cx, buf),
            Stream::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(pipe) => Pin::new(pipe).poll_flush(cx),
            Stream::Client(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(pipe) => Pin::new(pipe).poll_shutdown(cx),
            Stream::Client(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

/// See [`super::AbortHandle`]: a duplicate of the pipe handle, kept until it is used.
#[derive(Debug)]
pub(super) struct AbortHandle {
    /// `None` once the connection was aborted.
    pipe: Mutex<Option<OwnedHandle>>,
}

impl AbortHandle {
    pub(super) fn of(stream: &Stream) -> io::Result<AbortHandle> {
        let pipe = match stream {
            Stream::Server(pipe) => pipe.as_handle().try_clone_to_owned()?,
            Stream::Client(pipe) => pipe.as_handle().try_clone_to_owned()?,
        };
        Ok(AbortHandle { pipe: Mutex::new(Some(pipe)) })
    }

    pub(super) fn abort(&self) {
        // The slot only ever goes from `Some` to `None`.
        let pipe = self.pipe.lock().unwrap_or_else(PoisonError::into_inner).take();
        let Some(pipe) = pipe else { return };
        // The duplicate names the same pipe instance as the runtime's handle, and
        // cancellation works on the instance: every operation this process has in flight on
        // it ends with `ERROR_OPERATION_ABORTED`, including a write that the runtime would
        // otherwise wait for until the peer reads. `ERROR_NOT_FOUND` (nothing was in flight)
        // is not a failure.
        //
        // SAFETY: `pipe` is a handle this value owns, so it is valid for the call; no
        // `OVERLAPPED` is named, which means "every operation on the file".
        let _ = unsafe { CancelIoEx(HANDLE(pipe.as_raw_handle()), None) };
        // Dropping the duplicate releases this value's reference to the instance.
        drop(pipe);
    }
}

/// Decides what a failed attempt to open the pipe means. `Ok(())` asks the caller to retry:
/// the pipe exists but every instance is taken, which is the short window between one client
/// connecting and the listener creating the next instance.
fn retry_open(e: io::Error, deadline: Instant) -> Result<(), IpcError> {
    if is_win32(&e, ERROR_FILE_NOT_FOUND) {
        Err(IpcError::NotRunning)
    } else if !is_win32(&e, ERROR_PIPE_BUSY) {
        Err(IpcError::Io(e))
    } else if Instant::now() >= deadline {
        Err(IpcError::Busy)
    } else {
        Ok(())
    }
}

/// The next, longer delay between two attempts on a busy pipe.
fn next_delay(delay: Duration) -> Duration {
    (delay * 2).min(BUSY_RETRY_MAX)
}

pub(super) async fn connect<'a>(
    label: impl Into<Label<'a>>,
) -> Result<(Stream, Option<u32>), IpcError> {
    let me = Identity::current()?;
    let name = pipe_name_for(label, &me)?;
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut delay = BUSY_RETRY_MIN;
    let pipe = loop {
        // Tokio's defaults are what the spec needs: overlapped, read + write, and
        // SECURITY_IDENTIFICATION so a server can identify but never impersonate the client.
        match ClientOptions::new().open(&name) {
            Ok(pipe) => break pipe,
            Err(e) => retry_open(e, deadline)?,
        }
        tokio::time::sleep(delay).await;
        delay = next_delay(delay);
    };
    let pid = verify_server(HANDLE(pipe.as_raw_handle()), &name, &me)?;
    Ok((Stream::Client(pipe), Some(pid)))
}

// ---------------------------------------------------------------------------------------
// Blocking stream
// ---------------------------------------------------------------------------------------

/// Creates an unnamed manual-reset event, initially not signalled.
fn new_event() -> io::Result<OwnedHandle> {
    // SAFETY: no pointers are passed besides a null name.
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(win_err)?;
    // SAFETY: `CreateEventW` succeeded, so `event` is a handle this code owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(event.0) })
}

/// The transfer an overlapped operation performs.
enum Transfer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

/// How an overlapped operation ended.
enum Outcome {
    /// It transferred this many bytes.
    Done(usize),
    /// The stream was shut down before or while the operation ran.
    ShutDown,
    Failed(io::Error),
}

/// The client end of a pipe, opened for overlapped I/O.
///
/// A synchronous pipe handle serialises all I/O on it, so a thread blocked in `ReadFile`
/// would block every `WriteFile`. With an overlapped handle each operation is independent;
/// each clone owns the event its operations wait on, so two clones never share an
/// `OVERLAPPED` event.
#[derive(Debug)]
pub(super) struct BlockingStream {
    pipe: OwnedHandle,
    /// Manual-reset event signalled when this clone's current operation completes.
    event: OwnedHandle,
    /// Manual-reset event shared by all clones; signalled once by `shutdown`.
    shutdown: Arc<OwnedHandle>,
}

impl BlockingStream {
    pub(super) fn try_clone(&self) -> io::Result<BlockingStream> {
        Ok(BlockingStream {
            pipe: self.pipe.try_clone()?,
            event: new_event()?,
            shutdown: Arc::clone(&self.shutdown),
        })
    }

    pub(super) fn shutdown(&self) -> io::Result<()> {
        // SAFETY: the handle is a valid event handle owned by `self.shutdown`.
        unsafe { SetEvent(HANDLE(self.shutdown.as_raw_handle())) }.map_err(win_err)
    }

    /// Runs one overlapped read or write to completion.
    fn transfer(&self, transfer: Transfer<'_>) -> Outcome {
        let pipe = HANDLE(self.pipe.as_raw_handle());
        let event = HANDLE(self.event.as_raw_handle());
        let shutdown = HANDLE(self.shutdown.as_raw_handle());

        // SAFETY: `shutdown` is a valid event handle owned by `self`.
        if unsafe { WaitForSingleObject(shutdown, 0) } == WAIT_OBJECT_0 {
            return Outcome::ShutDown;
        }

        let mut overlapped = OVERLAPPED { hEvent: event, ..Default::default() };
        // SAFETY: `pipe` is a valid handle opened with FILE_FLAG_OVERLAPPED. The buffer and
        // `overlapped` must stay valid until the operation has completed: the buffer is
        // borrowed for the whole call, `overlapped` lives on this stack frame, and every path
        // below that follows a started operation ends in `GetOverlappedResult` with
        // `bWait = true`, which returns only after completion. ReadFile and WriteFile reset
        // the event when they start the operation.
        let started = unsafe {
            match transfer {
                Transfer::Read(buf) => ReadFile(pipe, Some(buf), None, Some(&mut overlapped)),
                Transfer::Write(buf) => WriteFile(pipe, Some(buf), None, Some(&mut overlapped)),
            }
        };

        let mut cancelled = false;
        if let Err(e) = started {
            if e.code() != ERROR_IO_PENDING.to_hresult() {
                // The operation was not started; nothing refers to `overlapped`.
                return Outcome::Failed(win_err(e));
            }
            // SAFETY: both handles are valid events owned by `self`.
            let signalled = unsafe { WaitForMultipleObjects(&[event, shutdown], false, INFINITE) };
            if signalled != WAIT_OBJECT_0 {
                // `shutdown` fired (or the wait failed): cancel this one operation. The
                // result is ignored because the operation may have completed just now; either
                // way it is reaped below.
                // SAFETY: `pipe` is valid and `overlapped` is the structure of the pending
                // operation.
                let _ = unsafe { CancelIoEx(pipe, Some(&raw const overlapped)) };
                cancelled = true;
            }
        }

        let mut transferred = 0u32;
        // SAFETY: `overlapped` belongs to the operation started above on `pipe`, and
        // `transferred` is a valid out pointer. `bWait = true` blocks until the operation is
        // complete, after which the system no longer touches the buffer or `overlapped`.
        match unsafe { GetOverlappedResult(pipe, &raw const overlapped, &mut transferred, true) } {
            Ok(()) => Outcome::Done(transferred as usize),
            Err(e) => {
                let e = win_err(e);
                if cancelled && is_win32(&e, ERROR_OPERATION_ABORTED) {
                    Outcome::ShutDown
                } else {
                    Outcome::Failed(e)
                }
            }
        }
    }

    pub(super) fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // One ReadFile transfers at most `u32::MAX` bytes.
        let len = buf.len().min(u32::MAX as usize);
        match self.transfer(Transfer::Read(&mut buf[..len])) {
            Outcome::Done(n) => Ok(n),
            Outcome::ShutDown => Ok(0),
            // The server closed its end: end of stream.
            Outcome::Failed(e) if is_win32(&e, ERROR_BROKEN_PIPE) => Ok(0),
            Outcome::Failed(e) => Err(e),
        }
    }

    pub(super) fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize);
        match self.transfer(Transfer::Write(&buf[..len])) {
            Outcome::Done(n) => Ok(n),
            Outcome::ShutDown => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "the stream was shut down"))
            }
            Outcome::Failed(e) => Err(e),
        }
    }
}

pub(super) fn connect_blocking<'a>(
    label: impl Into<Label<'a>>,
) -> Result<BlockingStream, IpcError> {
    let me = Identity::current()?;
    let name = pipe_name_for(label, &me)?;
    connect_blocking_to(&name, &me)
}

/// Connects to a local named pipe by its full name (a CROP endpoint, `super::CropEndpoint`):
/// only `\\.\pipe\...`, never a pipe of another machine, and only one served by this user.
pub(super) fn connect_blocking_named(name: &str) -> Result<BlockingStream, IpcError> {
    const LOCAL: &str = r"\\.\pipe\";
    let local = name.len() > LOCAL.len()
        && name.is_char_boundary(LOCAL.len())
        && name[..LOCAL.len()].eq_ignore_ascii_case(LOCAL)
        && name.len() <= MAX_PIPE_NAME;
    if !local {
        return Err(IpcError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not the name of a local named pipe",
        )));
    }
    connect_blocking_to(name, &Identity::current()?)
}

/// Opens the pipe `name` and checks that its server runs as `me`.
fn connect_blocking_to(name: &str, me: &Identity) -> Result<BlockingStream, IpcError> {
    let wide = HSTRING::from(name);
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut delay = BUSY_RETRY_MIN;
    let pipe = loop {
        // SECURITY_IDENTIFICATION: a server can identify but never impersonate the client.
        // SAFETY: `wide` is a NUL-terminated string that outlives the call; the other
        // arguments are plain values.
        let opened = unsafe {
            CreateFileW(
                &wide,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match opened {
            // SAFETY: `CreateFileW` succeeded, so the handle is valid and owned by this code.
            Ok(handle) => break unsafe { OwnedHandle::from_raw_handle(handle.0) },
            Err(e) => retry_open(win_err(e), deadline)?,
        }
        std::thread::sleep(delay);
        delay = next_delay(delay);
    };
    verify_server(HANDLE(pipe.as_raw_handle()), name, me)?;
    Ok(BlockingStream { pipe, event: new_event()?, shutdown: Arc::new(new_event()?) })
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::ptr;

    use windows::Wdk::Storage::FileSystem::{
        FILE_PIPE_LOCAL_INFORMATION, FilePipeLocalInformation, NtQueryInformationFile,
    };
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation,
    };
    use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows::Win32::System::IO::IO_STATUS_BLOCK;

    use console_protocol::Channel;

    use super::super::tests::unique_channel;
    use super::*;

    /// `ACCESS_ALLOWED_ACE_TYPE` from `winnt.h`.
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    /// `FILE_PIPE_REJECT_REMOTE_CLIENTS` from `ntifs.h`: the flag `PIPE_REJECT_REMOTE_CLIENTS`
    /// becomes in the pipe's type.
    const FILE_PIPE_REJECT_REMOTE_CLIENTS: u32 = 2;

    /// Reads the pipe's DACL back as `(string SID, access mask, ACE type)` per entry.
    fn dacl_entries(pipe: HANDLE) -> Vec<(String, u32, u8)> {
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `pipe` is a valid handle; the out pointers are valid.
        let status = unsafe {
            GetSecurityInfo(
                pipe,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut dacl),
                None,
                Some(&mut descriptor),
            )
        };
        assert_eq!(status, ERROR_SUCCESS);
        assert!(!dacl.is_null(), "a null DACL would grant access to everyone");

        let mut size = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` points into `descriptor`, which is alive; `size` is a valid buffer
        // of the stated length.
        unsafe {
            GetAclInformation(
                dacl,
                (&raw mut size).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        }
        .unwrap();

        let mut entries = Vec::new();
        for index in 0..size.AceCount {
            let mut ace: *mut c_void = ptr::null_mut();
            // SAFETY: `index` is below the ACE count of the valid ACL `dacl`.
            unsafe { GetAce(dacl, index, &mut ace) }.unwrap();
            // SAFETY: every ACE starts with an ACE_HEADER; the access-allowed layout is only
            // interpreted by the caller when the type says so, and its SID starts at
            // `SidStart`.
            let (kind, mask, sid) = unsafe {
                let allowed = &*ace.cast::<ACCESS_ALLOWED_ACE>();
                let sid = Sid::copy_from(PSID((&raw const allowed.SidStart).cast_mut().cast()));
                (allowed.Header.AceType, allowed.Mask, sid.unwrap())
            };
            entries.push((sid.to_string_sid().unwrap(), mask, kind));
        }
        // SAFETY: the descriptor was allocated by `GetSecurityInfo` with `LocalAlloc` and is
        // not used after this point.
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        entries
    }

    /// The pipe's `NamedPipeType` as the kernel reports it.
    fn pipe_type(pipe: HANDLE) -> u32 {
        let mut status_block = IO_STATUS_BLOCK::default();
        let mut info = FILE_PIPE_LOCAL_INFORMATION::default();
        // SAFETY: `pipe` is a valid pipe handle and both buffers are valid for the stated
        // length.
        let status = unsafe {
            NtQueryInformationFile(
                pipe,
                &mut status_block,
                (&raw mut info).cast(),
                size_of::<FILE_PIPE_LOCAL_INFORMATION>() as u32,
                FilePipeLocalInformation,
            )
        };
        assert!(status.is_ok(), "NtQueryInformationFile failed: {status:?}");
        info.NamedPipeType
    }

    fn assert_user_and_system_only(pipe: HANDLE) {
        let me = Identity::current().unwrap().sid.to_string_sid().unwrap();
        let mut entries = dacl_entries(pipe);
        entries.sort();
        let mut expected = vec![
            (me, FILE_ALL_ACCESS.0, ACCESS_ALLOWED_ACE_TYPE),
            ("S-1-5-18".to_owned(), FILE_ALL_ACCESS.0, ACCESS_ALLOWED_ACE_TYPE),
        ];
        expected.sort();
        assert_eq!(entries, expected);
    }

    /// Spec §6.5 / §13.2: the DACL grants access only to the user's SID and SYSTEM.
    #[tokio::test]
    async fn the_pipe_dacl_holds_exactly_the_user_and_system() {
        // The DACL belongs to the pipe name and is set by its first instance, so reading it
        // from that instance covers the whole pipe: later instances and client handles would
        // report the same descriptor whatever they were created with.
        let channel = unique_channel("dacl");
        let listener = Listener::bind(&channel, Identity::current().unwrap()).unwrap();
        assert_user_and_system_only(HANDLE(listener.pending.as_raw_handle()));

        // The evidence for that: an instance created later with a DACL for Everyone still
        // reports the DACL of the first one.
        let later = create_instance(&listener.name, "D:P(A;;GA;;;WD)", false).unwrap();
        assert_user_and_system_only(HANDLE(later.as_raw_handle()));
    }

    /// Spec §6.5 / §13.2: remote pipe clients are rejected (`PIPE_REJECT_REMOTE_CLIENTS`).
    #[tokio::test]
    async fn the_pipe_rejects_remote_clients() {
        // Like the DACL, the type belongs to the pipe name and is fixed by its first
        // instance, so that is the one to check.
        let channel = unique_channel("remote");
        let listener = Listener::bind(&channel, Identity::current().unwrap()).unwrap();
        let first = pipe_type(HANDLE(listener.pending.as_raw_handle()));
        assert_ne!(first & FILE_PIPE_REJECT_REMOTE_CLIENTS, 0, "pipe type {first:#x}");

        // Control: the query does tell the two kinds of pipe apart.
        let control_name = format!("{}-control", listener.name);
        let control = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(false)
            .create(&control_name)
            .unwrap();
        let open = pipe_type(HANDLE(control.as_raw_handle()));
        assert_eq!(open & FILE_PIPE_REJECT_REMOTE_CLIENTS, 0, "pipe type {open:#x}");
    }

    /// Spec §13.2: first-instance creation, so the name cannot be squatted.
    #[tokio::test]
    async fn a_second_first_instance_is_refused_by_the_system() {
        let channel = unique_channel("first");
        let listener = Listener::bind(&channel, Identity::current().unwrap()).unwrap();
        let err = create_instance(&listener.name, &listener.sddl, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        // Without the flag the same call succeeds, which is what `accept` relies on.
        create_instance(&listener.name, &listener.sddl, false).unwrap();
    }

    #[test]
    fn sids_parse_print_and_compare() {
        let everyone = Sid::parse("S-1-1-0").unwrap();
        assert_eq!(everyone.to_string_sid().unwrap(), "S-1-1-0");
        let system = Identity { sid: Sid::parse("S-1-5-18").unwrap() };
        let me = Identity::current().unwrap();
        assert!(me.sid.to_string_sid().unwrap().starts_with("S-1-5-"));
        assert!(me.same_user(&Identity::current().unwrap()));
        assert!(!me.same_user(&system));
        assert!(!me.same_user(&Identity { sid: everyone }));
        assert!(Sid::parse("not a sid").is_err());
    }

    /// The spec's peer check on a real process: PID → process token → user SID → compare.
    #[test]
    fn the_peer_check_accepts_this_user_and_rejects_others() {
        let me = Identity::current().unwrap();
        let pid = std::process::id();
        assert!(me.same_user(&Identity::of_process(pid).unwrap()));
        assert!(check_process(pid, &me).is_ok());

        let other = Identity::other_for_tests();
        assert!(matches!(
            check_process(pid, &other),
            Err(PeerCheckError::OtherUser { pid: p }) if p == pid
        ));
        // A process that cannot be opened is rejected, not waved through.
        assert!(matches!(check_process(0, &me), Err(PeerCheckError::NoToken { pid: 0, .. })));
    }

    /// The peer query on this very process agrees with the process's own elevation.
    #[test]
    fn the_peer_query_reports_the_elevation_of_a_process() {
        let (identity, elevation) = peer_identity(std::process::id()).unwrap();
        assert!(identity.is_some_and(|i| i.same_user(&Identity::current().unwrap())));
        assert_eq!(elevation, process_elevation());
    }

    #[tokio::test]
    async fn an_accepted_connection_reports_its_peers_elevation() {
        let channel = unique_channel("elev");
        let mut listener = Listener::bind(&channel, Identity::current().unwrap()).unwrap();
        let name = channel.clone();
        let client = tokio::spawn(async move { connect(&name).await });
        let (_stream, pid, elevation) = listener.accept().await.unwrap();
        assert_eq!(pid, Some(std::process::id()));
        assert_eq!(elevation, process_elevation());
        drop(client.await.unwrap().unwrap());
    }

    #[test]
    fn pipe_names_follow_the_spec_format() {
        let stable = pipe_name(&Channel::stable(), "S-1-5-21-1-2-3-1001").unwrap();
        let prefix = r"\\.\pipe\console-stable-";
        assert!(stable.starts_with(prefix), "{stable}");
        let hash = &stable[prefix.len()..];
        assert_eq!(hash.len(), 16);
        assert!(hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        // No backslash after the prefix.
        assert!(!stable[r"\\.\pipe\".len()..].contains('\\'));

        assert_eq!(stable, pipe_name(&Channel::stable(), "S-1-5-21-1-2-3-1001").unwrap());
        assert_ne!(stable, pipe_name(&Channel::preview(), "S-1-5-21-1-2-3-1001").unwrap());
        assert_ne!(stable, pipe_name(&Channel::stable(), "S-1-5-21-1-2-3-1002").unwrap());

        let longest = Channel::new("a".repeat(console_protocol::endpoint::MAX_CHANNEL_LEN));
        assert!(pipe_name(&longest.unwrap(), "S-1-5-21-1-2-3-1001").unwrap().len() <= 256);
    }

    #[test]
    fn hresults_become_plain_win32_codes() {
        let e = win_err(windows::core::Error::from_hresult(ERROR_FILE_NOT_FOUND.to_hresult()));
        assert_eq!(e.raw_os_error(), Some(2));
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
