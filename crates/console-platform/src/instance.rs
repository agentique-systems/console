//! Single daemon instance per user per release channel (spec §6.7 "Single instance").
//!
//! "The lock is a lock file on POSIX and a named mutex in the user's session namespace on
//! Windows."
//!
//! * **Windows:** the mutex is `Local\console-<channel>-<user SID hash>`. The spec's literal
//!   name `Local\console-<channel>` has no user in it, so two users in one logon session
//!   (`runas`) would exclude each other; the lead decided to add the hash (recorded in an ADR).
//!   It is the hash in the pipe name of [`crate::ipc::endpoint_name`], so lock and endpoint
//!   always name the same user and channel.
//!
//!   The lock is held by *existence* of the mutex, not by mutex ownership. Ownership belongs
//!   to a thread and would be abandoned when that thread exits; a handle belongs to the
//!   process. The kernel destroys the object when the last handle is closed, which also
//!   happens when the holder is killed.
//! * **Linux / macOS:** `flock(LOCK_EX | LOCK_NB)` on `<runtime dir>/<channel>.lock`, next to
//!   the channel's socket (ADR-019). The lock belongs to the open file description and is
//!   released by the kernel when the holder dies. The file itself is never deleted: unlinking
//!   a lock file races with the next acquirer.

use std::fmt;
use std::io;

use console_protocol::Channel;

use crate::dirs::Dirs;

/// Proof that this process is the one daemon for a channel. Held for the daemon's lifetime;
/// dropping it (or dying) releases the lock.
pub struct InstanceLock {
    /// The native lock name, for diagnostics.
    name: String,
    #[cfg(windows)]
    _handle: std::os::windows::io::OwnedHandle,
    #[cfg(unix)]
    _file: std::fs::File,
}

/// Why the instance lock could not be checked.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InstanceError {
    /// The lock object exists but this process may not open it: it belongs to another
    /// elevation level of the same user in the same logon session.
    #[error("the instance lock {name} belongs to a different security context")]
    AccessDenied {
        /// The native lock name.
        name: String,
    },
    /// `dirs.runtime` is `None` on a platform whose lock is a file.
    #[error("no runtime directory is configured for the instance lock file")]
    NoRuntimeDir,
    /// The runtime directory could not be created or is not private (ADR-019).
    #[error("instance lock: {0}")]
    RuntimeDir(#[source] crate::dirs::DirsError),
    /// Any other OS failure.
    #[error("instance lock {name}: {source}")]
    Io {
        /// The native lock name.
        name: String,
        /// The OS error.
        #[source]
        source: io::Error,
    },
}

impl InstanceLock {
    /// Tries to become the single instance for `channel`. Never blocks.
    ///
    /// Returns `Ok(None)` when another live holder exists for this channel and user, in this
    /// or in another process. Different channels never conflict.
    ///
    /// On Linux and macOS the lock file lives in `dirs.runtime`, which is created (mode
    /// `0700`) when missing and refused when it is not private. On Windows `dirs` is not used.
    pub fn acquire(channel: &Channel, dirs: &Dirs) -> Result<Option<InstanceLock>, InstanceError> {
        acquire(channel, dirs)
    }

    /// The native name of the lock: the mutex name on Windows, the lock file path elsewhere.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Debug for InstanceLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstanceLock").field("name", &self.name).finish_non_exhaustive()
    }
}

/// `Local\console-<channel>-<user SID hash>`: the last component of the channel's pipe name,
/// in the logon session's namespace.
#[cfg(windows)]
fn mutex_name(channel: &Channel) -> Result<String, InstanceError> {
    let io = |source| InstanceError::Io { name: format!(r"Local\console-{channel}"), source };
    let endpoint =
        crate::ipc::endpoint_name(channel).map_err(|error| io(io::Error::other(error)))?;
    // `\\.\pipe\console-<channel>-<hash>`; pipe names contain no further backslash.
    let object = endpoint.rsplit('\\').next().filter(|name| !name.is_empty());
    let object =
        object.ok_or_else(|| io(io::Error::other("the endpoint name has no object name")))?;
    Ok(format!(r"Local\{object}"))
}

#[cfg(windows)]
fn acquire(channel: &Channel, _dirs: &Dirs) -> Result<Option<InstanceLock>, InstanceError> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};

    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, SetLastError,
    };
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::HSTRING;

    use crate::dirs::win::io_error;

    // Mutex names are case-sensitive; channel names and the hash are lowercase by construction.
    let name = mutex_name(channel)?;
    let wide_name = HSTRING::from(name.as_str());

    // SAFETY: clearing the calling thread's last-error value has no preconditions.
    unsafe { SetLastError(ERROR_SUCCESS) };
    // SAFETY: `wide_name` is a NUL-terminated string that outlives the call; default security
    // attributes are requested.
    let handle = match unsafe { CreateMutexW(None, false, &wide_name) } {
        Ok(handle) => handle,
        Err(error) if error.code() == ERROR_ACCESS_DENIED.to_hresult() => {
            return Err(InstanceError::AccessDenied { name });
        }
        Err(error) => return Err(InstanceError::Io { name, source: io_error(error) }),
    };
    // SAFETY: reads the calling thread's last-error value, which `CreateMutexW` just set and
    // no other call has touched since.
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    // SAFETY: `handle` is a valid mutex handle that this function owns.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    if already_exists {
        // Somebody else holds the object. Closing our handle leaves theirs untouched.
        return Ok(None);
    }
    Ok(Some(InstanceLock { name, _handle: handle }))
}

#[cfg(unix)]
fn acquire(channel: &Channel, dirs: &Dirs) -> Result<Option<InstanceLock>, InstanceError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    use rustix::fs::{FlockOperation, flock};

    let runtime = dirs.runtime.as_ref().ok_or(InstanceError::NoRuntimeDir)?;
    crate::dirs::ensure_private_runtime_dir(runtime).map_err(InstanceError::RuntimeDir)?;
    let path = runtime.join(format!("{channel}.lock"));
    let name = path.display().to_string();
    let io = |source| InstanceError::Io { name: name.clone(), source };

    // std opens with O_CLOEXEC, so the lock is not inherited by the sessions' child processes.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(io)?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {}
        Err(errno) if errno == rustix::io::Errno::WOULDBLOCK => return Ok(None),
        Err(errno) => return Err(io(errno.into())),
    }
    // Best effort, for people inspecting the runtime directory: the holder's process ID.
    if file.set_len(0).is_ok() {
        let _ = writeln!(file, "{}", std::process::id());
    }
    Ok(Some(InstanceLock { name, _file: file }))
}
