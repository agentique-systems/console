//! Pipe ends that a child inherits: the transport of the kernel channel (spec §4.3: "created by
//! the session host before the shell starts and passed to it as an inherited handle (an
//! anonymous pipe pair or socketpair; never a named, discoverable endpoint)").
//!
//! * [`anonymous_pipe`] creates the pipe. Neither end is inheritable when it is created, so no
//!   other process this one starts can pick it up by accident.
//! * [`InheritedPipe`] wraps the end the child is to receive. [`InheritedPipe::child_name`] is
//!   how the child refers to it, the same text on every platform: the decimal number of the
//!   handle (Windows) or file descriptor (POSIX), which is the same in the child as here.
//! * `Pty::spawn_inheriting` passes a list of them to the child, and to nothing else: on
//!   Windows through `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (the child is still created inside the
//!   session's Job Object); on POSIX by clearing close-on-exec on exactly those descriptors in
//!   the child, after every other descriptor above 2 has been marked close-on-exec. The caller's
//!   copies are closed once the child has been created.
//!
//! What the child does with the ends afterwards (whether its own children inherit them) is up
//! to the child: a program started by the shell inherits whatever the shell lets it.

use std::io::{self, PipeReader, PipeWriter};

#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, OwnedHandle};

#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd};

/// Creates an anonymous pipe and returns `(read end, write end)`. Neither end is inheritable.
///
/// * **Windows:** `CreatePipe`, an anonymous pipe: there is no name by which another process
///   could open it.
/// * **POSIX:** `pipe2(O_CLOEXEC)`.
pub fn anonymous_pipe() -> io::Result<(PipeReader, PipeWriter)> {
    #[cfg(windows)]
    {
        let (read, write) = crate::conpty::anonymous_pipe()?;
        Ok((PipeReader::from(read), PipeWriter::from(write)))
    }
    #[cfg(unix)]
    {
        std::io::pipe()
    }
}

/// One end of an anonymous pipe that the child of `Pty::spawn_inheriting` inherits.
///
/// Dropping it without spawning closes it.
#[derive(Debug)]
pub struct InheritedPipe {
    #[cfg(windows)]
    pub(crate) end: OwnedHandle,
    #[cfg(unix)]
    pub(crate) end: OwnedFd,
}

impl InheritedPipe {
    /// The read end of a pipe, for a child that reads from it.
    pub fn reader(end: PipeReader) -> io::Result<InheritedPipe> {
        #[cfg(windows)]
        {
            Ok(InheritedPipe { end: OwnedHandle::from(end) })
        }
        #[cfg(unix)]
        {
            InheritedPipe::from_fd(OwnedFd::from(end))
        }
    }

    /// The write end of a pipe, for a child that writes to it.
    pub fn writer(end: PipeWriter) -> io::Result<InheritedPipe> {
        #[cfg(windows)]
        {
            Ok(InheritedPipe { end: OwnedHandle::from(end) })
        }
        #[cfg(unix)]
        {
            InheritedPipe::from_fd(OwnedFd::from(end))
        }
    }

    /// A descriptor below 3 would be replaced by the terminal in the child (standard input,
    /// output, and error), so such a one is moved to the lowest free number from 3 on.
    #[cfg(unix)]
    fn from_fd(fd: OwnedFd) -> io::Result<InheritedPipe> {
        if fd.as_raw_fd() >= 3 {
            return Ok(InheritedPipe { end: fd });
        }
        let moved = rustix::io::fcntl_dupfd_cloexec(&fd, 3)?;
        Ok(InheritedPipe { end: moved })
    }

    /// In the child: takes ownership of the pipe end its parent passed under `name` (a
    /// [`child_name`](Self::child_name), or a name `Pty::hand_over` returned). Fails unless
    /// `name` is a number that names an open pipe end in this process; nothing else is taken.
    ///
    /// # Safety
    ///
    /// The handle or descriptor `name` must be one this process may own: passed to it for its
    /// own use, not owned by anything else in the process (a `File`, a socket, a runtime), and
    /// claimed once. The returned file closes it when dropped; any other owner would then hold
    /// a closed (and possibly reused) handle or descriptor.
    pub unsafe fn claim(name: &str) -> io::Result<std::fs::File> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "not an open pipe end");
        #[cfg(windows)]
        {
            use std::os::windows::io::FromRawHandle;
            use windows::Win32::Foundation::{GetHandleInformation, HANDLE};
            use windows::Win32::System::Pipes::GetNamedPipeInfo;
            let value: usize = name.parse().map_err(|_| invalid())?;
            let handle = HANDLE(value as *mut core::ffi::c_void);
            let mut flags = 0u32;
            // SAFETY: any value may be asked about: the call fails for one that is not an open
            // handle of this process. `flags` is a valid out-pointer.
            unsafe { GetHandleInformation(handle, &mut flags) }.map_err(|_| invalid())?;
            // Succeeds for both ends of an anonymous pipe and for no other kind of handle.
            // SAFETY: the handle is open (checked above); the out-pointers are omitted.
            unsafe { GetNamedPipeInfo(handle, None, None, None, None) }.map_err(|_| invalid())?;
            // SAFETY: the handle is an open pipe end (checked above), and the caller guarantees
            // that this process may own it (see `# Safety`); the returned file owns it.
            Ok(unsafe { std::fs::File::from_raw_handle(handle.0) })
        }
        #[cfg(unix)]
        {
            use std::os::fd::{BorrowedFd, FromRawFd};
            let fd: std::os::fd::RawFd = name.parse().map_err(|_| invalid())?;
            if fd < 0 {
                return Err(invalid());
            }
            // SAFETY: `fcntl(F_GETFD)` validates the number without side effects; only an open
            // descriptor is borrowed, and only for `fstat`.
            if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
                return Err(invalid());
            }
            // SAFETY: the descriptor is open (checked just above) for the duration of the call.
            let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
            let stat = rustix::fs::fstat(borrowed)?;
            if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Fifo {
                return Err(invalid());
            }
            // SAFETY: an open pipe descriptor (checked above), and the caller guarantees that
            // this process may own it (see `# Safety`); the returned file owns it.
            Ok(unsafe { std::fs::File::from_raw_fd(fd) })
        }
    }

    /// How the child refers to this end: the decimal number of the handle (Windows) or of the
    /// file descriptor (POSIX). The child receives it under the same number. It is not a
    /// secret (spec §4.3: "Its handle number may appear in the environment").
    pub fn child_name(&self) -> String {
        #[cfg(windows)]
        {
            (self.end.as_raw_handle() as usize).to_string()
        }
        #[cfg(unix)]
        {
            self.end.as_raw_fd().to_string()
        }
    }
}
