//! The agent's private directory inside the distribution (ADR-115 item 5, ADR-116): the
//! integration files of its kernel and its CROP socket, removed when the agent exits.
//!
//! The per-user directory is `$XDG_RUNTIME_DIR/console/` when `XDG_RUNTIME_DIR` is absolute,
//! owned by the agent's user, and has no group or other permission bits; otherwise
//! `/tmp/console-<uid>/` (`/tmp` is shared, and other users may exist in a distribution). It is
//! created with mode `0700`; when it exists, it is opened without following a symbolic link and
//! checked through that descriptor: a directory, owned by the agent's user, no group or other
//! permission bits. Nothing is changed that the agent did not create. If any check fails the
//! agent has no directory: a kernel that needs files cannot be started at Full level, and the
//! session has no CROP endpoint; nothing falls back to a weaker place.
//!
//! Inside it, each agent makes a session directory with a fresh random name (`s-<pid>-<hex>`),
//! again `0700` and checked, holding `files/` and the socket `crop`.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use console_wsl::protocol::SpawnFile;
use rustix::fs::{FileType, Mode, OFlags};

/// Longest socket path a `sockaddr_un` holds, with room for its terminating NUL.
const MAX_SOCKET_PATH: usize = 100;

/// The session's private directory; removed on drop.
#[derive(Debug)]
pub struct SessionDir {
    path: PathBuf,
}

/// Checks an open directory: owned by `uid`, no group or other permission bits.
fn private(fd: &impl rustix::fd::AsFd, uid: u32) -> bool {
    match rustix::fs::fstat(fd) {
        Ok(stat) => {
            FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                && stat.st_uid == uid
                && stat.st_mode & 0o077 == 0
        }
        Err(_) => false,
    }
}

/// Creates `path` with mode 0700 if it does not exist, then opens it without following a
/// symbolic link and checks it ([`private`]).
fn private_dir(path: &Path, uid: u32) -> bool {
    match rustix::fs::mkdir(path, Mode::from_raw_mode(0o700)) {
        Ok(()) => {}
        Err(rustix::io::Errno::EXIST) => {}
        Err(_) => return false,
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => private(&fd, uid),
        Err(_) => false,
    }
}

/// The per-user directory: `$XDG_RUNTIME_DIR/console/` or `/tmp/console-<uid>/`, created and
/// checked, or `None`.
fn user_dir(uid: u32) -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .filter(|dir| {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            rustix::fs::open(dir, flags, Mode::empty()).is_ok_and(|fd| private(&fd, uid))
        });
    let dir = match runtime {
        Some(runtime) => runtime.join("console"),
        None => PathBuf::from(format!("/tmp/console-{uid}")),
    };
    private_dir(&dir, uid).then_some(dir)
}

/// 8 random bytes from the kernel's random source, as 16 hexadecimal digits.
fn random_name() -> io::Result<String> {
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

impl SessionDir {
    /// Makes this agent's session directory, or `None` (module documentation).
    pub fn create(uid: u32) -> Option<SessionDir> {
        let base = user_dir(uid)?;
        let name = format!("s-{}-{}", std::process::id(), random_name().ok()?);
        let path = base.join(name);
        // A fresh name: it must not exist yet.
        rustix::fs::mkdir(&path, Mode::from_raw_mode(0o700)).ok()?;
        let session = SessionDir { path };
        if !private_dir(&session.path, uid) {
            return None;
        }
        std::fs::DirBuilder::new().mode(0o700).create(session.files_dir()).ok()?;
        Some(session)
    }

    /// Where the kernel's files go.
    pub fn files_dir(&self) -> PathBuf {
        self.path.join("files")
    }

    /// The files directory as A-1 reports it: absolute, ending in `/`.
    pub fn files_dir_bytes(&self) -> Vec<u8> {
        let mut bytes = self.files_dir().into_os_string().into_vec();
        bytes.push(b'/');
        bytes
    }

    /// The CROP socket's path, if it fits a socket address.
    pub fn socket_path(&self) -> Option<PathBuf> {
        let path = self.path.join("crop");
        (path.as_os_str().len() <= MAX_SOCKET_PATH).then_some(path)
    }

    /// Writes the files of a `Spawn` below the files directory: directories `0700`, files
    /// `0600`, each created new. The paths were checked by the protocol (relative, plain
    /// components).
    pub fn write_files(&self, files: &[SpawnFile]) -> io::Result<()> {
        let root = self.files_dir();
        for file in files {
            let relative = PathBuf::from(OsString::from_vec(file.path.clone()));
            let path = root.join(&relative);
            if let Some(parent) = path.parent() {
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc_nofollow())
                .open(&path)?
                .write_all(&file.contents)?;
        }
        Ok(())
    }

    /// The directory's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// `O_NOFOLLOW` as the standard library's open flags take it.
fn libc_nofollow() -> i32 {
    // The flag's value fits an i32 on every Linux architecture.
    i32::try_from(OFlags::NOFOLLOW.bits()).unwrap_or(0)
}

impl Drop for SessionDir {
    fn drop(&mut self) {
        // Ours, below a directory only the user can write: removed with everything in it.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// `path` as bytes.
pub fn bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}
