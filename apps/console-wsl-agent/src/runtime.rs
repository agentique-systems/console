//! The agent's private directory inside the distribution (ADR-115 item 5, ADR-116): the
//! integration files of its kernel and its CROP socket, removed when the agent exits.
//!
//! The per-user directory is the first of these that passes its checks:
//!
//! 1. `$XDG_RUNTIME_DIR/console/`, when `XDG_RUNTIME_DIR` is absolute, owned by the agent's
//!    user, and has no group or other permission bits;
//! 2. `$HOME/.cache/console/`, when `$HOME/.cache` (made `0700` if missing) is a directory, not
//!    a symbolic link, owned by the user, and writable by neither its group nor others;
//! 3. `/tmp/console-<uid>/` (`/tmp` is shared, and other users may exist in a distribution).
//!
//! The directory is created with mode `0700`; when it exists, it is opened without following a
//! symbolic link and checked through that descriptor: a directory, owned by the agent's user, no
//! group or other permission bits. Nothing is changed that the agent did not create. Every
//! choice that was passed over is noted for the hello (A-1 `directory_note`), so the host can
//! say why. If all fail the agent has no directory: a kernel that needs files cannot be started
//! at Full level, and the session has no CROP endpoint; nothing falls back to a weaker place.
//!
//! Inside it, each agent makes a session directory with a fresh random name (`s-<pid>-<hex>`),
//! again `0700` and checked, holding `files/` and the socket `crop`; the socket's path must fit
//! a socket address.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use console_wsl::protocol::{CliLink, SpawnFile};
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

/// Checks `path` without following a symbolic link: a directory owned by `uid` that its group
/// and others cannot write.
fn owned_unwritable(path: &Path, uid: u32) -> bool {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::open(path, flags, Mode::empty()).and_then(|fd| rustix::fs::fstat(&fd)) {
        Ok(stat) => {
            FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                && stat.st_uid == uid
                && stat.st_mode & 0o022 == 0
        }
        Err(_) => false,
    }
}

/// The longest per-user directory that still leaves room for `s-<pid>-<16 hex>/crop`.
const MAX_USER_DIR: usize = MAX_SOCKET_PATH - 40;

/// The per-user directory (module documentation), created and checked, or `None`; and what was
/// passed over on the way.
fn user_dir(uid: u32) -> (Option<PathBuf>, Vec<String>) {
    let mut notes = Vec::new();
    let mut candidates = Vec::new();
    match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(runtime) if runtime.is_absolute() => {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            if rustix::fs::open(&runtime, flags, Mode::empty()).is_ok_and(|fd| private(&fd, uid)) {
                candidates.push(runtime.join("console"));
            } else {
                notes.push(format!("{} is not private", runtime.display()));
            }
        }
        _ => {}
    }
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if home.is_absolute() => {
            let cache = home.join(".cache");
            // A missing `.cache` is made private; an existing one is only checked.
            let _ = rustix::fs::mkdir(&cache, Mode::from_raw_mode(0o700));
            if owned_unwritable(&cache, uid) {
                candidates.push(cache.join("console"));
            } else {
                notes.push(format!("{} is not private", cache.display()));
            }
        }
        _ => notes.push("no absolute HOME".to_owned()),
    }
    candidates.push(PathBuf::from(format!("/tmp/console-{uid}")));
    for dir in candidates {
        if dir.as_os_str().len() > MAX_USER_DIR {
            notes.push(format!("{} is too long for a socket address", dir.display()));
        } else if private_dir(&dir, uid) {
            return (Some(dir), notes);
        } else {
            notes.push(format!("{} is not private", dir.display()));
        }
    }
    (None, notes)
}

/// 8 random bytes from the kernel's random source, as 16 hexadecimal digits.
fn random_name() -> io::Result<String> {
    let mut bytes = [0u8; 8];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

impl SessionDir {
    /// Makes this agent's session directory, or `None` (module documentation); and a note of
    /// the places passed over, if any.
    pub fn create(uid: u32) -> (Option<SessionDir>, Option<Vec<u8>>) {
        let (base, mut notes) = user_dir(uid);
        let session = base.and_then(|base| {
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
        });
        if session.is_none() {
            notes.push("no private directory: no integration files, no CROP".to_owned());
        }
        // Printable ASCII of at most `MAX_NOTE` bytes, as A-1 requires (paths may hold more).
        let note = (!notes.is_empty()).then(|| console_wsl::protocol::note_text(&notes.join("; ")));
        (session, note)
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
}

/// Largest `console` command line the agent reads to check it *(tunable)*.
const MAX_CLI_BYTES: u64 = 256 * 1024 * 1024;

impl SessionDir {
    /// Puts the `console` command line the host installed in `install_dir` into this session as
    /// `bin/console` below the files directory, which the host puts on the kernel's `PATH`
    /// (spec §9.2). The installed file is checked as the start checks the agent (ADR-116 §3):
    /// opened without following a symbolic link, a regular file owned by `uid` that neither its
    /// group nor others may write (under a POSIX ACL the group bits are its mask, so no ACL
    /// entry may write it either), and with the SHA-256 the host gave, read through that
    /// descriptor. The bytes that were checked are then written to a new file of the private
    /// session directory (mode 0700, created new, never through a link): what the kernel runs
    /// is what was checked, whatever happens to the installed file later. Puts nothing there
    /// otherwise.
    pub fn copy_cli(&self, install_dir: &Path, cli: &CliLink, uid: u32) -> io::Result<()> {
        let refused = |why: &str| io::Error::new(io::ErrorKind::PermissionDenied, why.to_owned());
        let installed = install_dir.join(std::ffi::OsStr::from_bytes(&cli.name));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc_nofollow())
            .open(&installed)?;
        let stat = rustix::fs::fstat(&file)?;
        let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_uid != uid
            || stat.st_mode & 0o022 != 0
        {
            return Err(refused("not a file of the user that only the user can write"));
        }
        if size > MAX_CLI_BYTES {
            return Err(refused("too large"));
        }
        let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
        file.take(MAX_CLI_BYTES + 1).read_to_end(&mut bytes)?;
        if console_wsl::install::sha256(&bytes) != cli.sha256 {
            return Err(refused("not the command line the host ships"));
        }
        let bin = self.files_dir().join("bin");
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&bin)?;
        let mut copy = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .custom_flags(libc_nofollow())
            .open(bin.join("console"))?;
        copy.write_all(&bytes)?;
        copy.sync_all()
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const CLI: &[u8] = b"\x7fELF the command line";

    /// A session directory and an install directory below a fresh private directory.
    fn dirs() -> (tempfile::TempDir, SessionDir, PathBuf) {
        let root = tempfile::tempdir().expect("a temporary directory");
        let path = root.path().join("session");
        std::fs::DirBuilder::new().mode(0o700).create(&path).expect("the session directory");
        let session = SessionDir { path };
        std::fs::DirBuilder::new().mode(0o700).create(session.files_dir()).expect("files");
        let install = root.path().join("install");
        std::fs::DirBuilder::new().mode(0o700).create(&install).expect("the install directory");
        (root, session, install)
    }

    /// Writes `bytes` as `name` in `dir` with `mode`; the link request names [`CLI`]'s SHA-256.
    fn install(dir: &Path, name: &str, bytes: &[u8], mode: u32) -> CliLink {
        let path = dir.join(name);
        std::fs::write(&path, bytes).expect("the installed file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("its mode");
        CliLink { name: name.as_bytes().to_vec(), sha256: console_wsl::install::sha256(CLI) }
    }

    fn uid() -> u32 {
        rustix::process::getuid().as_raw()
    }

    fn link(session: &SessionDir) -> PathBuf {
        session.files_dir().join("bin").join("console")
    }

    #[test]
    fn the_checked_command_line_is_copied_onto_the_kernels_path() {
        let (_root, session, dir) = dirs();
        let name = "console-cli-1-x86_64-0123456789abcdef";
        let cli = install(&dir, name, CLI, 0o700);
        session.copy_cli(&dir, &cli, uid()).expect("copied");
        let copy = std::fs::symlink_metadata(link(&session)).expect("bin/console");
        assert!(copy.file_type().is_file(), "a file of its own, not a link");
        assert_eq!(copy.permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read(link(&session)).expect("readable"), CLI);
        let bin = std::fs::metadata(session.files_dir().join("bin")).expect("bin");
        assert_eq!(bin.permissions().mode() & 0o777, 0o700);
    }

    /// Security review (M3-14): the installed file replaced after the check changes nothing
    /// for the session; its `console` stays the bytes that were checked.
    #[test]
    fn a_command_line_replaced_after_the_check_leaves_the_sessions_copy_alone() {
        let (_root, session, dir) = dirs();
        let name = "console-cli-1-x86_64-0123456789abcdef";
        let cli = install(&dir, name, CLI, 0o700);
        session.copy_cli(&dir, &cli, uid()).expect("copied");
        std::fs::remove_file(dir.join(name)).expect("removed");
        std::fs::write(dir.join(name), b"#!/bin/sh\necho replaced\n").expect("replaced");
        assert_eq!(std::fs::read(link(&session)).expect("the session's copy"), CLI);
        // A second copy into the same session is refused: the first is never overwritten.
        let again = install(&dir, "console-cli-again", CLI, 0o700);
        assert!(session.copy_cli(&dir, &again, uid()).is_err());
        assert_eq!(std::fs::read(link(&session)).expect("the session's copy"), CLI);
    }

    #[test]
    fn a_command_line_that_is_not_the_shipped_one_or_writable_by_others_is_not_linked() {
        // Other bytes than the host's checksum names.
        let (_root, session, dir) = dirs();
        let cli = install(&dir, "console-cli-other", b"something else", 0o700);
        assert!(session.copy_cli(&dir, &cli, uid()).is_err());
        assert!(std::fs::symlink_metadata(link(&session)).is_err());
        // Writable by the group or by others.
        for mode in [0o720, 0o702, 0o777] {
            let (_root, session, dir) = dirs();
            let cli = install(&dir, "console-cli-writable", CLI, mode);
            assert!(session.copy_cli(&dir, &cli, uid()).is_err(), "mode {mode:o}");
            assert!(std::fs::symlink_metadata(link(&session)).is_err());
        }
        // Another user's file: the owner is not the user the agent runs for.
        let (_root, session, dir) = dirs();
        let cli = install(&dir, "console-cli-theirs", CLI, 0o700);
        assert!(session.copy_cli(&dir, &cli, uid().wrapping_add(1)).is_err());
        assert!(std::fs::symlink_metadata(link(&session)).is_err());
        // A symbolic link at the installed name, even to the right bytes: not followed.
        let (_root, session, dir) = dirs();
        let real = install(&dir, "console-cli-real", CLI, 0o700);
        std::os::unix::fs::symlink(dir.join("console-cli-real"), dir.join("console-cli-link"))
            .expect("a symbolic link");
        let cli = CliLink { name: b"console-cli-link".to_vec(), sha256: real.sha256 };
        assert!(session.copy_cli(&dir, &cli, uid()).is_err());
        assert!(std::fs::symlink_metadata(link(&session)).is_err());
        // A directory at the installed name.
        let (_root, session, dir) = dirs();
        std::fs::create_dir(dir.join("console-cli-dir")).expect("a directory");
        let cli = CliLink { name: b"console-cli-dir".to_vec(), sha256: real.sha256 };
        assert!(session.copy_cli(&dir, &cli, uid()).is_err());
        assert!(std::fs::symlink_metadata(link(&session)).is_err());
    }
}
