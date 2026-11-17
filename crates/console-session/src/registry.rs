//! How a restarted daemon finds its session hosts (spec §6.3: "registered in the runtime
//! directory so that a restarted daemon can find it"; §6.8, §10.4).
//!
//! Each session host serves one private endpoint whose name follows from its kernel session
//! ([`host_endpoint`]) and writes one **registration** file, `<kernel session>.host`, into the
//! registry directory of its release channel ([`registry_dir`]). The file is published
//! atomically and removed when the host exits. A daemon lists the directory ([`discover`]) and
//! connects to every host it finds; the host's `status` then proves which kernel session it
//! serves, and the endpoint's peer check proves that it runs as the same user (spec §7.1).
//!
//! The registry directory is user-private: `<runtime>/hosts/<channel>` on Linux and macOS (the
//! runtime directory is `0700` and checked, spec §7.1, and is emptied at logout and reboot, when
//! the hosts end too, spec §6.9), and `<data>\hosts` on Windows, which has no runtime directory
//! (spec §10.1); a registration left by a host that crashed is found to be stale when nothing
//! listens at its endpoint.
//!
//! A registration holds no secret: the kernel session ID, the endpoint name, and the host's
//! process ID (for diagnostics only; nothing acts on a process by its ID).

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use console_domain::ids::KernelSessionId;
use console_platform::dirs::{Dirs, DirsError};
use console_platform::fs::{FsError, create_private_dir_all, remove_file_retrying, write_atomic};
use console_protocol::Channel;

/// The extension of a registration file.
pub const REGISTRATION_EXTENSION: &str = "host";

/// The first line of a registration file: the format and its version.
const MAGIC: &str = "console-host-registration 1";

/// Largest registration file read, in bytes.
const MAX_REGISTRATION_BYTES: u64 = 4096;

/// RFC 4648 base32 alphabet in lower case: letters and digits that a channel name accepts.
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// The name of the private endpoint of the session host that serves `kernel_session` (spec
/// §6.3): `h` followed by the RFC 4648 base32 form (lower case, no padding) of the session's 16
/// bytes, 27 characters in all. It is a valid [`Channel`] name, so the endpoint is a named pipe
/// `\\.\pipe\console-<name>-<user SID hash>` on Windows and a socket `<name>.sock` in the
/// user's runtime directory elsewhere, with the access control and peer check of spec §7.1.
/// Kernel session IDs are never reused (spec §2.4), so neither is the name.
#[must_use]
pub fn host_endpoint(kernel_session: KernelSessionId) -> Channel {
    let bytes = kernel_session.to_bytes();
    let mut name = String::with_capacity(27);
    name.push('h');
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            name.push(char::from(BASE32[((buffer >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        name.push(char::from(BASE32[((buffer << (5 - bits)) & 31) as usize]));
    }
    // Proven invariant: 27 characters from `a-z2-7`, starting with a letter, are a valid
    // channel name (at most 32 characters of `a-z0-9-`).
    Channel::new(name).expect("a base32 host endpoint name is a valid channel name")
}

/// Why a registration could not be written, read, or removed.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// The platform directories could not be resolved or created.
    #[error(transparent)]
    Dirs(#[from] DirsError),
    /// A file operation failed.
    #[error(transparent)]
    Fs(#[from] FsError),
    /// The directory could not be listed or a file read.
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
    /// The kernel session the host serves.
    pub kernel_session: KernelSessionId,
    /// The name of its endpoint ([`host_endpoint`]).
    pub endpoint: Channel,
    /// Its process ID, for diagnostics only.
    pub pid: u32,
}

impl Registration {
    /// The registration of this process as the host of `kernel_session`.
    #[must_use]
    pub fn of_this_process(kernel_session: KernelSessionId) -> Registration {
        Registration {
            kernel_session,
            endpoint: host_endpoint(kernel_session),
            pid: std::process::id(),
        }
    }

    /// The file's text.
    #[must_use]
    pub fn to_text(&self) -> String {
        format!(
            "{MAGIC}\nkernel-session {}\nendpoint {}\npid {}\n",
            self.kernel_session, self.endpoint, self.pid
        )
    }

    /// Parses a file's text. Every line must be present exactly once and nothing else is
    /// accepted; the endpoint must be the one that follows from the kernel session.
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
        let endpoint = Channel::new(field("endpoint")?)
            .map_err(|_| RegistryError::Malformed("the endpoint is not a valid name"))?;
        let pid = field("pid")?
            .parse()
            .map_err(|_| RegistryError::Malformed("the process ID is not a number"))?;
        if lines.next().is_some() {
            return Err(RegistryError::Malformed("unexpected text after the last field"));
        }
        if endpoint != host_endpoint(kernel_session) {
            return Err(RegistryError::Malformed("the endpoint does not match the kernel session"));
        }
        Ok(Registration { kernel_session, endpoint, pid })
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
/// created and checked first (spec §10.1; the runtime directory is refused unless private).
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

/// Publishes `registration` in `dir` (created user-private when missing), atomically: a reader
/// sees no file or the whole file.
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

/// Every valid registration in `dir`, in no particular order. A missing directory holds none.
/// Files that are not registrations (temporary files, foreign files, files whose name does not
/// match their kernel session) are skipped with a warning.
pub fn discover(dir: &Path) -> Result<Vec<Registration>, RegistryError> {
    let io_error = |source| RegistryError::Io { path: dir.to_path_buf(), source };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_error)?;
        let path = entry.path();
        let Some(stem) = path
            .extension()
            .filter(|ext| *ext == REGISTRATION_EXTENSION)
            .and_then(|_| path.file_stem())
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse::<KernelSessionId>().ok())
        else {
            continue;
        };
        match read_registration(&path) {
            Ok(registration) if registration.kernel_session == stem => found.push(registration),
            Ok(_) => {
                tracing::warn!(path = %path.display(), "registration names another kernel session")
            }
            Err(error) => tracing::warn!(path = %path.display(), %error, "skipping a registration"),
        }
    }
    Ok(found)
}

fn read_registration(path: &Path) -> Result<Registration, RegistryError> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_names_are_distinct_valid_channels() {
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..1000 {
            let name = host_endpoint(KernelSessionId::new());
            assert_eq!(name.as_str().len(), 27);
            assert!(name.as_str().starts_with('h'));
            assert!(seen.insert(name), "two kernel sessions share an endpoint name");
        }
        let id: KernelSessionId = "01936f6e-0f0e-7c3a-8b2d-1f2e3d4c5b6a".parse().unwrap();
        assert_eq!(host_endpoint(id), host_endpoint(id), "the name follows from the session");
    }

    #[test]
    fn registrations_round_trip_and_reject_anything_else() {
        let registration = Registration::of_this_process(KernelSessionId::new());
        let text = registration.to_text();
        assert_eq!(Registration::parse(&text).unwrap(), registration);
        let other = host_endpoint(KernelSessionId::new());
        for bad in [
            String::new(),
            text.replace(MAGIC, "console-host-registration 2"),
            text.replace("pid ", "pid x"),
            text.replace(registration.endpoint.as_str(), other.as_str()),
            format!("{text}extra 1\n"),
            text.replace("endpoint", "endpoint-x"),
        ] {
            assert!(Registration::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn discovery_finds_what_was_registered_and_forgets_what_was_removed() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("hosts").join("t");
        assert!(discover(&dir).unwrap().is_empty(), "a missing directory holds none");
        let first = Registration::of_this_process(KernelSessionId::new());
        let second =
            Registration { pid: 7, ..Registration::of_this_process(KernelSessionId::new()) };
        register(&dir, &first).unwrap();
        register(&dir, &second).unwrap();
        // Foreign files, a renamed registration, and an oversized one are skipped.
        fs::write(dir.join("notes.txt"), "x").unwrap();
        fs::write(dir.join(format!("{}.host", KernelSessionId::new())), first.to_text()).unwrap();
        fs::write(dir.join(format!("{}.host", KernelSessionId::new())), "x".repeat(10_000))
            .unwrap();
        let mut found = discover(&dir).unwrap();
        found.sort_by_key(|registration| registration.kernel_session);
        let mut expected = vec![first.clone(), second.clone()];
        expected.sort_by_key(|registration| registration.kernel_session);
        assert_eq!(found, expected);
        unregister(&dir, first.kernel_session).unwrap();
        unregister(&dir, first.kernel_session).unwrap();
        assert_eq!(discover(&dir).unwrap(), vec![second]);
    }

    #[test]
    fn the_registry_directory_is_per_channel_and_private_to_the_runtime_or_data_directory() {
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
