//! Versioned build directories (spec §6.8 "Version skew and updates": "Binaries are installed
//! at versioned paths. An update never replaces or deletes a binary a running process uses;
//! old versions are garbage-collected when unused").
//!
//! # Layout
//!
//! An install root holds one directory per build, named by its version (a release's version, a
//! trial build's run ID):
//!
//! ```text
//! <root>/
//!   <build>/                 the programs (consoled, console-host, ...), the ConPTY pair
//!     console-build          the marker: its format, the release channel, when installed
//!   .locks/<build>.lock      held, shared, by every Console program that runs from <build>
//!   .locks/.removing-<build> a collection's record of a build it renamed to be removed
//! ```
//!
//! A build directory is complete before it carries its name ([`install`] copies under a
//! `.partial-` name, then renames), and nothing writes into it afterwards: a newer build is a
//! new directory, so a binary a running process uses is never replaced. The daemon starts its
//! session hosts from its own build directory, so the hosts of an older build keep running
//! their own binaries after a newer daemon has adopted them. A directory without the marker (a
//! cargo target directory) is no build: its programs hold no lock, and nothing here ever
//! deletes anything in it.
//!
//! # In use
//!
//! Every Console program that runs from a build directory holds a shared lock on the build's
//! lock file for as long as it runs ([`hold_current`]). The lock is the operating system's
//! (`flock` on Linux and macOS, `LockFileEx` on Windows, through `std::fs::File`) and goes with
//! the process however it ends. A build whose lock file can be locked exclusively is used by no
//! Console program ([`in_use`]).
//!
//! So a build is marked only when every program in it holds the lock. The GUI does not hold it
//! yet ([`UNHELD_PROGRAMS`]): on Linux and macOS a build that includes it is not marked
//! ([`install`] refuses it), because its files could be removed while it runs. On Windows a
//! running program keeps the directory it was started from from being renamed, so a collection
//! cannot remove such a build while the GUI runs from it.
//!
//! # Garbage collection
//!
//! [`collect_older`] removes the builds of one release channel installed before a given one
//! that no program uses. It takes a build's lock exclusively and keeps it while it records the
//! removal in `.locks/`, renames the directory to a `.removing-` name (from then on nothing can
//! start from it), and deletes it. A program of that build that starts in that moment waits for
//! its shared lock, then finds its directory gone and stops ([`BuildError::Removed`]). A rename
//! or deletion that fails (on Windows, for example, while a file in the directory is open)
//! keeps the build, or leaves the `.removing-` directory, which a later collection of the same
//! channel deletes because its record says so; a `.removing-` directory without a record is
//! never touched. Builds of other channels and builds installed after the given one are never
//! touched.
//!
//! The root must be writable by the user (a per-user installation): a program that cannot
//! create its lock file runs without one and says so in its log.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};

use console_protocol::Channel;

use crate::fs::{RetryPolicy, retry_transient};

/// The marker file of a build directory.
pub const MARKER: &str = "console-build";

/// The first line of the marker: the format and its version. Version 2 names the release
/// channel the build is installed for.
const FORMAT: &str = "console-build 2";

/// The directory of the lock files below the root.
pub const LOCKS_DIR: &str = ".locks";

/// The prefix of a build directory that is being removed, and of its record in [`LOCKS_DIR`].
pub const REMOVING_PREFIX: &str = ".removing-";

/// The prefix of a build directory that is being installed.
const PARTIAL_PREFIX: &str = ".partial-";

/// The longest build name.
pub const MAX_NAME_LEN: usize = 64;

/// The largest marker or record file read, in bytes.
const MAX_MARKER_BYTES: u64 = 256;

/// The programs that do not hold their build in use yet: the window, `console-gui` (the command
/// line, `console`, holds it; ADR-117). On Linux and macOS a build with one of them is not
/// marked (see the module documentation).
pub const UNHELD_PROGRAMS: &[&str] = &["console-gui"];

/// Why a build could not be read, installed, held, or collected.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuildError {
    /// A file operation failed.
    #[error("{}: {source}", .path.display())]
    Io {
        /// The path.
        path: PathBuf,
        /// The error.
        #[source]
        source: io::Error,
    },
    /// A marker is not one of this format.
    #[error("{}: {why}", .path.display())]
    Malformed {
        /// The marker.
        path: PathBuf,
        /// What is wrong.
        why: &'static str,
    },
    /// A name is not a build name: 1 to [`MAX_NAME_LEN`] ASCII letters, digits, `.`, `_`, and
    /// `-`, not starting with `.`.
    #[error("{0:?} is not a build name")]
    InvalidName(String),
    /// A file to install is not a plain relative path below the build directory.
    #[error("{} is not a relative path below the build directory", .0.display())]
    InvalidPath(PathBuf),
    /// A program that does not hold its build in use would be part of a marked build on a
    /// platform where that is not safe ([`UNHELD_PROGRAMS`]).
    #[error("{0} does not hold its build in use; a build with it is not marked here")]
    Unheld(String),
    /// [`install`] found a build of that name: an installed build is never replaced.
    #[error("the build {0} exists already")]
    Exists(String),
    /// The build directory of this program was removed by a collection while it started.
    #[error("the build directory {} was removed", .0.display())]
    Removed(PathBuf),
}

impl BuildError {
    fn io(path: &Path, source: io::Error) -> Self {
        BuildError::Io { path: path.to_path_buf(), source }
    }
}

/// Whether `name` is a build name (see [`BuildError::InvalidName`]).
#[must_use]
pub fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The text of a build's marker: the format, the release channel the build is installed for,
/// and when it was installed (seconds since the Unix epoch).
#[must_use]
pub fn marker_text(channel: &Channel, installed: u64) -> String {
    format!("{FORMAT}\nchannel {channel}\ninstalled {installed}\n")
}

/// Parses a marker's text (see [`marker_text`]); `None` when it is not one of this format.
fn parse_marker(text: &str) -> Option<(Channel, u64)> {
    let mut lines = text.lines();
    if lines.next() != Some(FORMAT) {
        return None;
    }
    let channel = Channel::new(lines.next()?.strip_prefix("channel ")?.to_owned()).ok()?;
    let installed = lines.next()?.strip_prefix("installed ")?;
    if lines.next().is_some() || installed.starts_with('+') {
        return None;
    }
    Some((channel, installed.parse().ok()?))
}

/// Reads a small text file (a marker or a record): `Ok(None)` when it does not exist.
fn read_small(path: &Path) -> Result<Option<String>, BuildError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(BuildError::io(path, error)),
    };
    let mut text = String::new();
    io::Read::read_to_string(&mut io::Read::take(file, MAX_MARKER_BYTES + 1), &mut text)
        .map_err(|error| BuildError::io(path, error))?;
    Ok(Some(text))
}

/// One build directory (see the module documentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    root: PathBuf,
    name: String,
    channel: Channel,
    installed: u64,
}

impl Build {
    /// The build in `dir`: `Ok(None)` when `dir` holds no marker or its name is no build name
    /// (a cargo target directory, the root's own `.locks` and `.removing-` directories).
    pub fn at(dir: &Path) -> Result<Option<Build>, BuildError> {
        let (Some(root), Some(name)) = (dir.parent(), dir.file_name().and_then(|n| n.to_str()))
        else {
            return Ok(None);
        };
        if !valid_name(name) {
            return Ok(None);
        }
        let path = dir.join(MARKER);
        let Some(text) = read_small(&path)? else { return Ok(None) };
        let (channel, installed) = parse_marker(&text)
            .ok_or(BuildError::Malformed { path, why: "not a build marker of this format" })?;
        Ok(Some(Build { root: root.to_path_buf(), name: name.to_owned(), channel, installed }))
    }

    /// The build the running program was started from: `Ok(None)` when it runs from a
    /// directory that is no build, and [`BuildError::Removed`] when its directory is one that a
    /// collection renamed (Linux and macOS report a renamed directory as the program's path).
    pub fn of_current_exe() -> Result<Option<Build>, BuildError> {
        let exe = std::env::current_exe().map_err(|error| BuildError::io(Path::new(""), error))?;
        let Some(dir) = exe.parent() else { return Ok(None) };
        let renamed = dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(REMOVING_PREFIX));
        if renamed {
            return Err(BuildError::Removed(dir.to_path_buf()));
        }
        Build::at(dir)
    }

    /// The build's directory.
    #[must_use]
    pub fn dir(&self) -> PathBuf {
        self.root.join(&self.name)
    }

    /// The install root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The build's name (its version).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The release channel the build is installed for.
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// When the build was installed, in seconds since the Unix epoch.
    #[must_use]
    pub fn installed(&self) -> u64 {
        self.installed
    }

    /// Whether this build was installed before `other` (by installation time, then by name).
    #[must_use]
    pub fn is_older_than(&self, other: &Build) -> bool {
        (self.installed, &self.name) < (other.installed, &other.name)
    }

    /// The build's lock file.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.root.join(LOCKS_DIR).join(format!("{}.lock", self.name))
    }

    fn open_lock(&self) -> Result<File, BuildError> {
        let dir = self.root.join(LOCKS_DIR);
        fs::create_dir_all(&dir).map_err(|error| BuildError::io(&dir, error))?;
        let path = self.lock_path();
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| BuildError::io(&path, error))
    }
}

/// Whether a program at `below` in a build is one that does not hold its build in use.
fn unheld(below: &Path) -> bool {
    let stem = below.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
    let at_top = below.components().count() == 1;
    at_top && UNHELD_PROGRAMS.contains(&stem)
}

/// Installs a build for `channel`: copies `files` (each a source and its path below the build
/// directory) into `<root>/<name>/` with the marker, completely before the directory carries
/// its name. [`BuildError::Exists`] when a build of that name is there: an installed build is
/// never replaced (spec §6.8). [`BuildError::Unheld`] for a program that does not hold its
/// build, on Linux and macOS (see the module documentation).
pub fn install(
    root: &Path,
    name: &str,
    channel: &Channel,
    installed: u64,
    files: &[(PathBuf, PathBuf)],
) -> Result<Build, BuildError> {
    if !valid_name(name) {
        return Err(BuildError::InvalidName(name.to_owned()));
    }
    for (_, below) in files {
        let plain = below.components().all(|part| matches!(part, Component::Normal(_)));
        if !plain || below.as_os_str().is_empty() || below == Path::new(MARKER) {
            return Err(BuildError::InvalidPath(below.clone()));
        }
        if cfg!(not(windows)) && unheld(below) {
            return Err(BuildError::Unheld(below.display().to_string()));
        }
    }
    fs::create_dir_all(root).map_err(|error| BuildError::io(root, error))?;
    let target = root.join(name);
    if target.exists() {
        return Err(BuildError::Exists(name.to_owned()));
    }
    let partial = root.join(format!("{PARTIAL_PREFIX}{name}-{}", std::process::id()));
    let filled = (|| -> Result<(), BuildError> {
        if partial.exists() {
            fs::remove_dir_all(&partial).map_err(|error| BuildError::io(&partial, error))?;
        }
        fs::create_dir(&partial).map_err(|error| BuildError::io(&partial, error))?;
        for (source, below) in files {
            let dest = partial.join(below);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|error| BuildError::io(parent, error))?;
            }
            fs::copy(source, &dest).map_err(|error| BuildError::io(source, error))?;
        }
        let marker = partial.join(MARKER);
        fs::write(&marker, marker_text(channel, installed))
            .map_err(|error| BuildError::io(&marker, error))?;
        if target.exists() {
            return Err(BuildError::Exists(name.to_owned()));
        }
        retry_transient(&RetryPolicy::DEFAULT, || fs::rename(&partial, &target))
            .map_err(|error| BuildError::io(&target, error))
    })();
    if let Err(error) = filled {
        let _ = fs::remove_dir_all(&partial);
        return Err(error);
    }
    Build::at(&target)?.ok_or(BuildError::Malformed {
        path: target.join(MARKER),
        why: "the installed marker is not readable",
    })
}

/// A build held in use by this process: its shared lock, released when this is dropped or the
/// process ends.
#[derive(Debug)]
pub struct InUse {
    build: Build,
    _lock: File,
}

impl InUse {
    /// Holds `build` in use. Waits while a collection holds the build's lock (for as long as it
    /// takes to rename and delete one directory), and fails with [`BuildError::Removed`] when
    /// that collection removed it.
    pub fn hold(build: &Build) -> Result<InUse, BuildError> {
        let lock = build.open_lock()?;
        lock.lock_shared().map_err(|error| BuildError::io(&build.lock_path(), error))?;
        if !build.dir().join(MARKER).is_file() {
            return Err(BuildError::Removed(build.dir()));
        }
        Ok(InUse { build: build.clone(), _lock: lock })
    }

    /// The build held.
    #[must_use]
    pub fn build(&self) -> &Build {
        &self.build
    }
}

/// Holds the build of the running program in use for as long as the result is kept (see the
/// module documentation). `Ok(None)` when the program does not run from a build directory, or
/// when its build cannot be held (a root it may not write to); the latter is logged.
/// [`BuildError::Removed`] when a collection removed the program's build directory while it
/// started: the program must stop, its siblings are gone.
pub fn hold_current() -> Result<Option<InUse>, BuildError> {
    let held = Build::of_current_exe().and_then(|build| build.map(|b| InUse::hold(&b)).transpose());
    match held {
        Ok(held) => Ok(held),
        Err(removed @ BuildError::Removed(_)) => Err(removed),
        Err(error) => {
            tracing::warn!(%error, "this program's build cannot be held in use");
            Ok(None)
        }
    }
}

/// Whether the builds in `root` can be trusted as much as the program that looks at them, so
/// that it may start another build's program from there (the newest daemon, spec §6.8).
///
/// On Linux and macOS: `root` is owned by this user, and no other user may write to it (not
/// writable by others; writable by its group only when that is this user's own group, as a
/// umask of 002 makes it). Who can write the root could also replace this program's own
/// build, but this check keeps a shared or carelessly opened directory from becoming a way in.
///
/// On Windows: always true. The root is in the user's profile (`%LOCALAPPDATA%`), whose
/// access list lets only the user, SYSTEM, and the Administrators write; each of them can
/// already replace the user's own programs there, so a sibling build adds no one who could
/// not.
#[must_use]
pub fn is_trusted_root(root: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(root).is_ok_and(|meta| {
            let others_write = meta.mode() & 0o002 != 0;
            let group_write = meta.mode() & 0o020 != 0;
            meta.uid() == rustix::process::geteuid().as_raw()
                && !others_write
                && (!group_write || meta.gid() == rustix::process::getegid().as_raw())
        })
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        true
    }
}

/// Whether a Console program runs from `build` (holds its lock).
pub fn in_use(build: &Build) -> Result<bool, BuildError> {
    let lock = build.open_lock()?;
    match lock.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(BuildError::io(&build.lock_path(), error)),
    }
}

/// What [`collect_older`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Collected {
    /// Builds removed.
    pub removed: Vec<String>,
    /// Older builds kept because a program runs from them.
    pub in_use: Vec<String>,
    /// Older builds, or leftovers of earlier collections, that could not be removed, with why.
    pub failed: Vec<(String, String)>,
}

/// Removes every build of `channel` installed before `current` (in the same root) that no
/// program uses, and what earlier collections of `channel` left (see the module
/// documentation). Nothing is collected when `current` is installed for another channel (a
/// build started on a channel it was not installed for). Builds of other channels, builds
/// installed after `current`, and directories that are no builds are never touched.
pub fn collect_older(current: &Build, channel: &Channel) -> Result<Collected, BuildError> {
    let mut collected = Collected::default();
    if current.channel != *channel {
        return Ok(collected);
    }
    let root = current.root();
    let entries = fs::read_dir(root).map_err(|error| BuildError::io(root, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| BuildError::io(root, error))?;
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_dir {
            continue;
        }
        if name.starts_with(REMOVING_PREFIX) {
            if let Err(error) = remove_recorded(root, &name, channel) {
                collected.failed.push((name, error.to_string()));
            }
            continue;
        }
        let build = match Build::at(&path) {
            Ok(Some(build)) => build,
            Ok(None) => continue,
            Err(error) => {
                collected.failed.push((name, error.to_string()));
                continue;
            }
        };
        if build.channel != *channel || build.name == current.name || !build.is_older_than(current)
        {
            continue;
        }
        match remove_unused(&build) {
            Ok(true) => collected.removed.push(build.name),
            Ok(false) => collected.in_use.push(build.name),
            Err(error) => collected.failed.push((build.name, error.to_string())),
        }
    }
    Ok(collected)
}

/// The record of a removal: `.locks/<aside name>`, holding the channel.
fn record_path(root: &Path, aside: &str) -> PathBuf {
    root.join(LOCKS_DIR).join(aside)
}

/// Deletes the `.removing-` directory `aside` that an earlier collection of `channel` renamed
/// under its lock and recorded; one without such a record is left alone.
fn remove_recorded(root: &Path, aside: &str, channel: &Channel) -> Result<(), BuildError> {
    let record = record_path(root, aside);
    let recorded = read_small(&record)?;
    if recorded.as_deref().map(str::trim) != Some(channel.as_str()) {
        return Ok(());
    }
    remove_retrying(&root.join(aside))?;
    let _ = fs::remove_file(&record);
    Ok(())
}

/// Removes `build` if no program uses it, holding its lock exclusively throughout. `Ok(false)`:
/// in use, kept.
fn remove_unused(build: &Build) -> Result<bool, BuildError> {
    let lock = build.open_lock()?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(error)) => {
            return Err(BuildError::io(&build.lock_path(), error));
        }
    }
    let dir = build.dir();
    let mut aside = format!("{REMOVING_PREFIX}{}", build.name);
    let mut n = 0_u32;
    while build.root.join(&aside).exists() || record_path(&build.root, &aside).exists() {
        n += 1;
        aside = format!("{REMOVING_PREFIX}{}-{n}", build.name);
    }
    // Recorded before the rename: a collection that dies after it leaves a directory that the
    // next one of the channel knows it may delete.
    let record = record_path(&build.root, &aside);
    fs::write(&record, build.channel.as_str()).map_err(|error| BuildError::io(&record, error))?;
    let renamed =
        retry_transient(&RetryPolicy::DEFAULT, || fs::rename(&dir, build.root.join(&aside)));
    if let Err(error) = renamed {
        let _ = fs::remove_file(&record);
        return Err(BuildError::io(&dir, error));
    }
    remove_retrying(&build.root.join(&aside))?;
    let _ = fs::remove_file(&record);
    // Still locked: a program that waits for it finds its directory gone.
    let _ = fs::remove_file(build.lock_path());
    drop(lock);
    Ok(true)
}

fn remove_retrying(dir: &Path) -> Result<(), BuildError> {
    match retry_transient(&RetryPolicy::DEFAULT, || fs::remove_dir_all(dir)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(BuildError::io(dir, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root others may write to is not trusted; the user's own is.
    #[cfg(unix)]
    #[test]
    fn a_root_others_may_write_is_not_trusted() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_trusted_root(root.path()));
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!is_trusted_root(root.path()));
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(is_trusted_root(root.path()));
        assert!(!is_trusted_root(&root.path().join("missing")));
    }

    /// A source file with `text` in `dir`.
    fn source(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        path
    }

    fn channel() -> Channel {
        Channel::new("t-builds".to_owned()).unwrap()
    }

    fn install_for(
        root: &Path,
        name: &str,
        channel: &Channel,
        installed: u64,
        sources: &Path,
    ) -> Build {
        let program = source(sources, &format!("{name}-program"), name);
        let files = [
            (program.clone(), PathBuf::from("consoled")),
            (program, PathBuf::from("conpty").join("1").join("conpty.dll")),
        ];
        install(root, name, channel, installed, &files).unwrap()
    }

    fn install_one(root: &Path, name: &str, installed: u64, sources: &Path) -> Build {
        install_for(root, name, &channel(), installed, sources)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_marker_round_trips_and_nothing_else_is_one() {
        let dev = Channel::dev();
        assert_eq!(
            marker_text(&dev, 1_795_000_000),
            "console-build 2\nchannel dev\ninstalled 1795000000\n"
        );
        assert_eq!(parse_marker(&marker_text(&dev, 7)), Some((dev, 7)));
        for bad in [
            "",
            "console-build 1\ninstalled 7\n",
            "console-build 2\ninstalled 7\n",
            "console-build 2\nchannel dev\n",
            "console-build 2\nchannel Dev!\ninstalled 7\n",
            "console-build 2\nchannel dev\ninstalled x\n",
            "console-build 2\nchannel dev\ninstalled +7\n",
            "console-build 2\nchannel dev\ninstalled 7\nextra\n",
            "console-build 2\nchannel dev\ninstalled  7\n",
        ] {
            assert_eq!(parse_marker(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn build_names_are_plain_and_never_hidden() {
        for name in ["0.2.0", "20261120-101500-ab12", "a", "x_y-z.1"] {
            assert!(valid_name(name), "{name}");
        }
        let long = "a".repeat(MAX_NAME_LEN + 1);
        for name in ["", ".locks", ".removing-a", ".partial-a", "a/b", "a\\b", "a b", &long] {
            assert!(!valid_name(name), "{name:?}");
        }
    }

    #[test]
    fn an_installed_build_is_complete_and_never_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let build = install_one(&root, "a", 10, temp.path());
        assert_eq!((build.name(), build.installed(), build.root()), ("a", 10, root.as_path()));
        assert_eq!(build.channel(), &channel());
        assert_eq!(fs::read_to_string(build.dir().join("consoled")).unwrap(), "a");
        assert!(build.dir().join("conpty").join("1").join("conpty.dll").is_file());
        assert_eq!(Build::at(&build.dir()).unwrap(), Some(build.clone()));
        // A second build of the same name is refused, and the first is untouched.
        let other = source(temp.path(), "other", "other");
        let again =
            install(&root, "a", &channel(), 11, &[(other.clone(), PathBuf::from("consoled"))]);
        assert!(matches!(again, Err(BuildError::Exists(_))), "{again:?}");
        assert_eq!(fs::read_to_string(build.dir().join("consoled")).unwrap(), "a");
        // Bad names and paths; nothing partial is left behind.
        let file = || vec![(other.clone(), PathBuf::from("consoled"))];
        let bad_name = install(&root, ".x", &channel(), 1, &file());
        assert!(matches!(bad_name, Err(BuildError::InvalidName(_))));
        for below in ["../x", "", MARKER] {
            let files = [(other.clone(), PathBuf::from(below))];
            let bad = install(&root, "b", &channel(), 1, &files);
            assert!(matches!(bad, Err(BuildError::InvalidPath(_))));
        }
        let missing = [(temp.path().join("missing"), PathBuf::from("consoled"))];
        let missing = install(&root, "c", &channel(), 1, &missing);
        assert!(matches!(missing, Err(BuildError::Io { .. })));
        assert_eq!(names(&root), ["a"]);
    }

    /// The GUI does not hold its build yet: on Linux and macOS a build with it is not marked;
    /// on Windows a running program keeps its directory from being renamed.
    #[test]
    fn a_build_with_a_program_that_does_not_hold_it_is_marked_only_on_windows() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let gui = source(temp.path(), "gui", "gui");
        let gui_name = format!("console-gui{}", std::env::consts::EXE_SUFFIX);
        let files = [(gui.clone(), PathBuf::from(&gui_name))];
        let installed = install(&root, "g", &channel(), 1, &files);
        if cfg!(windows) {
            assert!(installed.is_ok(), "{installed:?}");
        } else {
            assert!(matches!(installed, Err(BuildError::Unheld(_))), "{installed:?}");
        }
        // Only the program itself counts, not a file of that name below it.
        let nested = [(gui, PathBuf::from("docs").join(&gui_name))];
        assert!(install(&root, "n", &channel(), 1, &nested).is_ok());
    }

    #[test]
    fn a_directory_without_a_marker_is_no_build() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("debug");
        fs::create_dir(&dir).unwrap();
        assert_eq!(Build::at(&dir).unwrap(), None);
        fs::write(dir.join(MARKER), "not a marker").unwrap();
        assert!(matches!(Build::at(&dir), Err(BuildError::Malformed { .. })));
        // A hidden directory is never a build, marker or not.
        let hidden = temp.path().join(".removing-a");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join(MARKER), marker_text(&channel(), 1)).unwrap();
        assert_eq!(Build::at(&hidden).unwrap(), None);
    }

    /// The lock belongs to the open file: a second handle in this process stands for another
    /// process (`flock` per open file description, `LockFileEx` per handle).
    #[test]
    fn a_held_build_is_in_use_until_it_is_released() {
        let temp = tempfile::tempdir().unwrap();
        let build = install_one(&temp.path().join("builds"), "a", 1, temp.path());
        assert!(!in_use(&build).unwrap());
        let held = InUse::hold(&build).unwrap();
        assert_eq!(held.build(), &build);
        assert!(in_use(&build).unwrap());
        // Another holder at the same time.
        let second = InUse::hold(&build).unwrap();
        drop(held);
        assert!(in_use(&build).unwrap());
        drop(second);
        assert!(!in_use(&build).unwrap());
    }

    #[test]
    fn a_collection_removes_older_unused_builds_of_its_channel_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let ours = channel();
        let theirs = Channel::new("t-other".to_owned()).unwrap();
        let oldest = install_one(&root, "1-oldest", 1, temp.path());
        let used = install_one(&root, "2-used", 2, temp.path());
        let other = install_for(&root, "2-other-channel", &theirs, 2, temp.path());
        let current = install_one(&root, "3-current", 3, temp.path());
        let newer = install_one(&root, "4-newer", 4, temp.path());
        // Not builds: a cargo-like directory, a data directory, a file.
        fs::create_dir_all(root.join("debug")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("notes.txt"), "x").unwrap();
        // Leftovers of interrupted collections: one this channel recorded, one another
        // channel recorded, one nobody recorded.
        fs::create_dir_all(root.join(LOCKS_DIR)).unwrap();
        for (aside, recorded) in [
            (".removing-0-ours", Some(ours.as_str())),
            (".removing-0-theirs", Some(theirs.as_str())),
            (".removing-0-unknown", None),
        ] {
            fs::create_dir_all(root.join(aside)).unwrap();
            fs::write(root.join(aside).join("consoled"), "x").unwrap();
            if let Some(channel) = recorded {
                fs::write(record_path(&root, aside), channel).unwrap();
            }
        }

        let holder = InUse::hold(&used).unwrap();
        let _current = InUse::hold(&current).unwrap();
        // A daemon on a channel its build is not installed for collects nothing.
        assert_eq!(collect_older(&current, &theirs).unwrap(), Collected::default());
        assert!(oldest.dir().is_dir());

        let collected = collect_older(&current, &ours).unwrap();
        assert_eq!(collected.removed, ["1-oldest"]);
        assert_eq!(collected.in_use, ["2-used"]);
        assert!(collected.failed.is_empty(), "{:?}", collected.failed);
        assert!(!oldest.dir().exists() && !oldest.lock_path().exists());
        for kept in [&used, &other, &current, &newer] {
            assert!(kept.dir().join("consoled").is_file(), "{} was touched", kept.name());
        }
        for kept in ["debug", "data", "notes.txt", ".removing-0-theirs", ".removing-0-unknown"] {
            assert!(root.join(kept).exists(), "{kept} was touched");
        }
        assert!(!root.join(".removing-0-ours").exists(), "the recorded leftover is gone");
        assert!(!record_path(&root, ".removing-0-ours").exists());
        assert!(!record_path(&root, ".removing-1-oldest").exists(), "no record is left");

        // Once nothing runs from it, the older build goes too; the newer one stays.
        drop(holder);
        let collected = collect_older(&current, &ours).unwrap();
        assert_eq!(collected.removed, ["2-used"]);
        assert!(newer.dir().is_dir() && current.dir().is_dir() && other.dir().is_dir());
    }

    /// A program of a build that a collection removed while it started waits for the lock,
    /// then finds its directory gone.
    #[test]
    fn a_program_of_a_removed_build_cannot_hold_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let old = install_one(&root, "old", 1, temp.path());
        let current = install_one(&root, "new", 2, temp.path());
        assert_eq!(collect_older(&current, &channel()).unwrap().removed, ["old"]);
        assert!(matches!(InUse::hold(&old), Err(BuildError::Removed(_))));
    }
}
