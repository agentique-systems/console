//! Where session hosts register so that a restarted daemon finds them (spec §6.3: "registered
//! in the runtime directory so that a restarted daemon can find it"; §6.8, §10.4).
//!
//! Each session host serves one private endpoint named after its kernel session
//! ([`HostEndpoint`]) and publishes one **registration** file, `<kernel session>.host`, in the
//! registry directory of its release channel ([`registry_dir`]): atomically, so a reader sees no
//! file or the whole file, and removed when the host exits. The daemon lists the directory and
//! connects to every host it finds; the host's `status` then proves which kernel session it
//! serves, and the endpoint's peer check proves that it runs as the same user (spec §7.1).
//!
//! The registry directory is private to the user: `<runtime>/hosts/<channel>` on Linux and macOS
//! (the runtime directory is `0700` and checked, and is emptied at logout and reboot, when the
//! hosts end too, spec §6.9), and `<data>\hosts` on Windows, which has no runtime directory
//! (spec §10.1). A registration left by a host that crashed is stale: nothing listens at its
//! endpoint.
//!
//! A registration holds no secret: the kernel session ID, the endpoint name, and the host's
//! process ID, for diagnostics only (nothing acts on a process by its ID).

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use console_domain::ids::KernelSessionId;
use console_protocol::Channel;

use crate::dirs::{Dirs, DirsError};
use crate::fs::{FsError, create_private_dir_all, remove_file_retrying, write_atomic};
use crate::ipc::HostEndpoint;

/// The extension of a registration file.
pub const REGISTRATION_EXTENSION: &str = "host";

/// The first line of a registration file: the format and its version.
const MAGIC: &str = "console-host-registration 1";

/// Largest registration file read, in bytes.
pub const MAX_REGISTRATION_BYTES: u64 = 4096;

/// Why a registration could not be written, read, or removed.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// The platform directories could not be resolved or created.
    #[error(transparent)]
    Dirs(#[from] DirsError),
    /// A file operation failed.
    #[error(transparent)]
    Fs(#[from] FsError),
    /// A directory could not be listed or a file read.
    #[error("{path}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// A file is not a valid registration.
    #[error("{0}")]
    Malformed(&'static str),
}

/// One session host's registration (spec §6.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// The kernel session the host serves; its endpoint is `HostEndpoint::new(kernel_session)`.
    pub kernel_session: KernelSessionId,
    /// The host's process ID, for diagnostics only.
    pub pid: u32,
}

impl Registration {
    /// The registration of this process as the host of `kernel_session`.
    #[must_use]
    pub fn of_this_process(kernel_session: KernelSessionId) -> Registration {
        Registration { kernel_session, pid: std::process::id() }
    }

    /// The host's endpoint.
    #[must_use]
    pub fn endpoint(&self) -> HostEndpoint {
        HostEndpoint::new(self.kernel_session)
    }

    /// The file's text.
    #[must_use]
    pub fn to_text(&self) -> String {
        format!(
            "{MAGIC}\nkernel-session {}\nendpoint {}\npid {}\n",
            self.kernel_session,
            self.endpoint(),
            self.pid
        )
    }

    /// Parses a file's text. Every line must be present exactly once and in order, nothing else
    /// is accepted, and the endpoint must be the one that follows from the kernel session.
    pub fn parse(text: &str) -> Result<Registration, RegistryError> {
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) {
            return Err(RegistryError::Malformed("not a registration of this format"));
        }
        let mut field = |name: &str| {
            lines
                .next()
                .and_then(|line| line.strip_prefix(name))
                .and_then(|rest| rest.strip_prefix(' '))
                .ok_or(RegistryError::Malformed("a field is missing or out of order"))
        };
        let kernel_session: KernelSessionId = field("kernel-session")?
            .parse()
            .map_err(|_| RegistryError::Malformed("the kernel session is not an ID"))?;
        let endpoint = field("endpoint")?;
        let pid = field("pid")?
            .parse()
            .map_err(|_| RegistryError::Malformed("the process ID is not a number"))?;
        if lines.next().is_some() {
            return Err(RegistryError::Malformed("unexpected text after the last field"));
        }
        if endpoint != HostEndpoint::new(kernel_session).as_str() {
            return Err(RegistryError::Malformed("the endpoint does not match the kernel session"));
        }
        Ok(Registration { kernel_session, pid })
    }

    /// Reads and parses the registration file at `path` (at most
    /// [`MAX_REGISTRATION_BYTES`]).
    pub fn read(path: &Path) -> Result<Registration, RegistryError> {
        let io_error = |source| RegistryError::Io { path: path.to_path_buf(), source };
        let mut text = String::new();
        fs::File::open(path)
            .map_err(io_error)?
            .take(MAX_REGISTRATION_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(io_error)?;
        if text.len() as u64 > MAX_REGISTRATION_BYTES {
            return Err(RegistryError::Malformed("the file is too large"));
        }
        Registration::parse(&text)
    }
}

/// The registry directory of `channel` inside `dirs` (see the module documentation).
#[must_use]
pub fn registry_dir(dirs: &Dirs, channel: &Channel) -> PathBuf {
    match &dirs.runtime {
        Some(runtime) => runtime.join("hosts").join(channel.as_str()),
        None => dirs.data.join("hosts"),
    }
}

/// The registry directory of `channel` for the current user, with the channel's directories
/// created and checked first (spec §10.1; a runtime directory that is not private is refused).
pub fn default_registry_dir(channel: &Channel) -> Result<PathBuf, RegistryError> {
    let dirs = Dirs::for_channel(channel)?;
    dirs.create_all()?;
    Ok(registry_dir(&dirs, channel))
}

/// The registration file of `kernel_session` in `dir`.
#[must_use]
pub fn registration_path(dir: &Path, kernel_session: KernelSessionId) -> PathBuf {
    dir.join(format!("{kernel_session}.{REGISTRATION_EXTENSION}"))
}

/// The kernel session a registration file is named after, if `path` names one.
#[must_use]
pub fn kernel_session_of(path: &Path) -> Option<KernelSessionId> {
    path.extension()
        .filter(|extension| *extension == REGISTRATION_EXTENSION)
        .and_then(|_| path.file_stem())
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.parse().ok())
}

/// Publishes `registration` in `dir` (created private to the user when missing), atomically.
pub fn register(dir: &Path, registration: &Registration) -> Result<PathBuf, RegistryError> {
    create_private_dir_all(dir)?;
    let path = registration_path(dir, registration.kernel_session);
    write_atomic(&path, registration.to_text().as_bytes())?;
    Ok(path)
}

/// Removes the registration of `kernel_session` from `dir`; a missing file is no error.
pub fn unregister(dir: &Path, kernel_session: KernelSessionId) -> Result<(), RegistryError> {
    remove_file_retrying(&registration_path(dir, kernel_session))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registrations_round_trip_and_refuse_anything_else() {
        let registration = Registration::of_this_process(KernelSessionId::new());
        let text = registration.to_text();
        assert_eq!(Registration::parse(&text).unwrap(), registration);
        let other = HostEndpoint::new(KernelSessionId::new());
        for bad in [
            String::new(),
            text.replace(MAGIC, "console-host-registration 2"),
            text.replace("pid ", "pid x"),
            text.replace(registration.endpoint().as_str(), other.as_str()),
            format!("{text}extra 1\n"),
            text.replace("endpoint", "endpoint-x"),
        ] {
            assert!(Registration::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_registration_is_published_read_back_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hosts").join("t");
        let registration = Registration::of_this_process(KernelSessionId::new());
        let path = register(&dir, &registration).unwrap();
        assert_eq!(path, registration_path(&dir, registration.kernel_session));
        assert_eq!(kernel_session_of(&path), Some(registration.kernel_session));
        assert_eq!(Registration::read(&path).unwrap(), registration);
        assert!(crate::fs::is_private(&dir).unwrap(), "the directory is private to the user");
        unregister(&dir, registration.kernel_session).unwrap();
        unregister(&dir, registration.kernel_session).unwrap();
        assert!(!path.exists());
        assert_eq!(kernel_session_of(&dir.join("notes.txt")), None);
        // An oversized file is refused before it is parsed.
        let big = dir.join(format!("{}.host", KernelSessionId::new()));
        fs::write(&big, "x".repeat(10_000)).unwrap();
        assert!(matches!(Registration::read(&big), Err(RegistryError::Malformed(_))));
    }

    #[test]
    fn the_registry_directory_is_per_channel_in_the_runtime_or_data_directory() {
        let root = Path::new("/r");
        let dev = Channel::dev();
        let dirs = Dirs::under_root(root, &dev);
        let dir = registry_dir(&dirs, &dev);
        match &dirs.runtime {
            Some(runtime) => assert_eq!(dir, runtime.join("hosts").join("dev")),
            None => assert_eq!(dir, dirs.data.join("hosts")),
        }
        let stable = Dirs::under_root(root, &Channel::stable());
        assert_ne!(registry_dir(&stable, &Channel::stable()), dir);
    }
}
