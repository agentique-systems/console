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
//!   <build>/                 the programs (console, consoled, console-host), the ConPTY pair
//!     console-build          the marker: "console-build 1" and when the build was installed
//!   .locks/<build>.lock      held, shared, by every Console program that runs from <build>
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
//! # Garbage collection
//!
//! [`collect_older`] removes the builds installed before a given one that no program uses. It
//! takes a build's lock exclusively and keeps it while it renames the directory to a
//! `.removing-` name (from then on nothing can start from it) and deletes it. A program of that
//! build that starts in that moment waits for its shared lock, then finds its directory gone
//! and stops ([`BuildError::Removed`]). A rename or deletion that fails (on Windows, for example,
//! while a file in the directory is open) keeps the build, or leaves the `.removing-` directory
//! for the next collection. Builds installed after the given one are never touched.
//!
//! The root must be writable by the user (a per-user installation): a program that cannot
//! create its lock file runs without one and says so in its log.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::fs::{RetryPolicy, retry_transient};

/// The marker file of a build directory.
pub const MARKER: &str = "console-build";

/// The first line of the marker: the format and its version.
const FORMAT: &str = "console-build 1";

/// The directory of the lock files below the root.
pub const LOCKS_DIR: &str = ".locks";

/// The prefix of a build directory that is being removed.
pub const REMOVING_PREFIX: &str = ".removing-";

/// The prefix of a build directory that is being installed.
const PARTIAL_PREFIX: &str = ".partial-";

/// The longest build name.
pub const MAX_NAME_LEN: usize = 64;

/// The largest marker file read, in bytes.
const MAX_MARKER_BYTES: u64 = 256;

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

/// The text of a build's marker: the format, then when the build was installed (seconds since
/// the Unix epoch).
#[must_use]
pub fn marker_text(installed: u64) -> String {
    format!("{FORMAT}\ninstalled {installed}\n")
}

/// Parses a marker's text (see [`marker_text`]); `None` when it is not one.
fn parse_marker(text: &str) -> Option<u64> {
    let mut lines = text.lines();
    if lines.next() != Some(FORMAT) {
        return None;
    }
    let installed = lines.next()?.strip_prefix("installed ")?;
    if lines.next().is_some() || installed.starts_with('+') {
        return None;
    }
    installed.parse().ok()
}

/// One build directory (see the module documentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    root: PathBuf,
    name: String,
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
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(BuildError::io(&path, error)),
        };
        let mut text = String::new();
        io::Read::read_to_string(&mut io::Read::take(file, MAX_MARKER_BYTES + 1), &mut text)
            .map_err(|error| BuildError::io(&path, error))?;
        let installed = parse_marker(&text)
            .ok_or(BuildError::Malformed { path, why: "not a build marker of this format" })?;
        Ok(Some(Build { root: root.to_path_buf(), name: name.to_owned(), installed }))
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

/// Installs a build: copies `files` (each a source and its path below the build directory)
/// into `<root>/<name>/` with the marker, completely before the directory carries its name.
/// [`BuildError::Exists`] when a build of that name is there: an installed build is never
/// replaced (spec §6.8).
pub fn install(
    root: &Path,
    name: &str,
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
        fs::write(&marker, marker_text(installed))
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

/// Removes every build installed before `current` (in the same root) that no program uses, and
/// what earlier collections left (see the module documentation). Builds installed after
/// `current` and directories that are no builds are never touched.
pub fn collect_older(current: &Build) -> Result<Collected, BuildError> {
    let root = current.root();
    let mut collected = Collected::default();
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
            // Renamed under its lock by an earlier collection: nothing can start from it.
            if let Err(error) = remove_retrying(&path) {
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
        if build.name == current.name || !build.is_older_than(current) {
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
    let mut aside = build.root.join(format!("{REMOVING_PREFIX}{}", build.name));
    let mut n = 0_u32;
    while aside.exists() {
        n += 1;
        aside = build.root.join(format!("{REMOVING_PREFIX}{}-{n}", build.name));
    }
    retry_transient(&RetryPolicy::DEFAULT, || fs::rename(&dir, &aside))
        .map_err(|error| BuildError::io(&dir, error))?;
    remove_retrying(&aside)?;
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

    /// A source file with `text` in `dir`.
    fn source(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        path
    }

    fn install_one(root: &Path, name: &str, installed: u64, sources: &Path) -> Build {
        let program = source(sources, &format!("{name}-program"), name);
        let files = [
            (program.clone(), PathBuf::from("consoled")),
            (program, PathBuf::from("conpty").join("1").join("conpty.dll")),
        ];
        install(root, name, installed, &files).unwrap()
    }

    #[test]
    fn a_marker_round_trips_and_nothing_else_is_one() {
        assert_eq!(marker_text(1_795_000_000), "console-build 1\ninstalled 1795000000\n");
        assert_eq!(parse_marker(&marker_text(7)), Some(7));
        for bad in [
            "",
            "console-build 2\ninstalled 7\n",
            "console-build 1\n",
            "console-build 1\ninstalled x\n",
            "console-build 1\ninstalled +7\n",
            "console-build 1\ninstalled 7\nextra\n",
            "console-build 1\ninstalled  7\n",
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
        assert_eq!(fs::read_to_string(build.dir().join("consoled")).unwrap(), "a");
        assert!(build.dir().join("conpty").join("1").join("conpty.dll").is_file());
        assert_eq!(Build::at(&build.dir()).unwrap(), Some(build.clone()));
        // A second build of the same name is refused, and the first is untouched.
        let other = source(temp.path(), "other", "other");
        let again = install(&root, "a", 11, &[(other.clone(), PathBuf::from("consoled"))]);
        assert!(matches!(again, Err(BuildError::Exists(_))), "{again:?}");
        assert_eq!(fs::read_to_string(build.dir().join("consoled")).unwrap(), "a");
        // Bad names and paths; nothing partial is left behind.
        let file = || vec![(other.clone(), PathBuf::from("consoled"))];
        assert!(matches!(install(&root, ".x", 1, &file()), Err(BuildError::InvalidName(_))));
        for below in ["../x", "", MARKER] {
            let files = [(other.clone(), PathBuf::from(below))];
            assert!(matches!(install(&root, "b", 1, &files), Err(BuildError::InvalidPath(_))));
        }
        let missing = [(temp.path().join("missing"), PathBuf::from("consoled"))];
        assert!(matches!(install(&root, "c", 1, &missing), Err(BuildError::Io { .. })));
        let names: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a"]);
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
        fs::write(hidden.join(MARKER), marker_text(1)).unwrap();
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
    fn a_collection_removes_older_unused_builds_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let oldest = install_one(&root, "1-oldest", 1, temp.path());
        let used = install_one(&root, "2-used", 2, temp.path());
        let current = install_one(&root, "3-current", 3, temp.path());
        let newer = install_one(&root, "4-newer", 4, temp.path());
        // Not builds: a cargo-like directory, a data directory, a file.
        fs::create_dir_all(root.join("debug")).unwrap();
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join("notes.txt"), "x").unwrap();
        // A leftover of an interrupted collection.
        fs::create_dir_all(root.join(".removing-0-old")).unwrap();
        fs::write(root.join(".removing-0-old").join("consoled"), "x").unwrap();

        let holder = InUse::hold(&used).unwrap();
        let _current = InUse::hold(&current).unwrap();
        let collected = collect_older(&current).unwrap();
        assert_eq!(collected.removed, ["1-oldest"]);
        assert_eq!(collected.in_use, ["2-used"]);
        assert!(collected.failed.is_empty(), "{:?}", collected.failed);
        assert!(!oldest.dir().exists() && !oldest.lock_path().exists());
        for kept in [&used, &current, &newer] {
            assert!(kept.dir().join("consoled").is_file(), "{} was touched", kept.name());
        }
        for kept in ["debug", "data", "notes.txt"] {
            assert!(root.join(kept).exists(), "{kept} was touched");
        }
        assert!(!root.join(".removing-0-old").exists(), "the leftover is gone");

        // Once nothing runs from it, the older build goes too; the newer one stays.
        drop(holder);
        let collected = collect_older(&current).unwrap();
        assert_eq!(collected.removed, ["2-used"]);
        assert!(newer.dir().is_dir() && current.dir().is_dir());
    }

    /// A program of a build that a collection removed while it started waits for the lock,
    /// then finds its directory gone.
    #[test]
    fn a_program_of_a_removed_build_cannot_hold_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let old = install_one(&root, "old", 1, temp.path());
        let current = install_one(&root, "new", 2, temp.path());
        assert_eq!(collect_older(&current).unwrap().removed, ["old"]);
        assert!(matches!(InUse::hold(&old), Err(BuildError::Removed(_))));
    }
}
