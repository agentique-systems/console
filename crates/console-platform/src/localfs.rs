//! Directories that can be read without reaching beyond this machine (spec §4.8: Console's own
//! path completions; a lead decision for security).
//!
//! [`open_local_directory`] refuses a path on a server (UNC `\\host\share`, `\\?\UNC\…`, a
//! mapped network drive, an NFS, SMB, or automounted directory), a device path (`\\.\…`,
//! `\\?\Volume{…}`, `NUL`, `COM1`, …), and a symbolic link or junction that leads to one, before
//! anything there is opened: such a path can come from a program (a working directory it
//! reported) or from typed text, and opening it could authenticate the user to a server the
//! program chose, or wait as long as that server does.
//!
//! The path is walked one directory at a time, from handles: each name is looked at in the
//! directory already open, without following a link and without triggering an automount; a
//! link's target is checked like a typed path and walked in turn; a directory is opened only
//! once it is known to be local, without following a link, and checked again on its handle.
//! The entries are read from the last handle ([`LocalDirectory`]), so nothing can be swapped in
//! between the check and the listing. A walk is bounded: at most [`MAX_COMPONENTS`] names in
//! the path and in what links add to it, at most [`MAX_WALK_STEPS`] steps, a few handles at a
//! time, and the caller's `stopped` is asked before every step (its deadline).
//!
//! | | Windows | Linux | macOS |
//! |---|---|---|---|
//! | Root | a drive letter (`C:\`, `\\?\C:\`) whose `GetDriveTypeW` is fixed or a RAM disk | `/` | `/` |
//! | Names | no device names (`CON`, `NUL`, `COM1`, `CONIN$`, … with any extension), no `<>:"\|?*` | any | any |
//! | A name is looked at | opened as itself (`FILE_FLAG_OPEN_REPARSE_POINT`), its attributes and reparse tag: a directory, a link (a name surrogate: `read_link`), or a cloud files placeholder (`IO_REPARSE_TAG_CLOUD*`, see below); any other reparse point is refused | `statx` with `AT_SYMLINK_NOFOLLOW`, `AT_NO_AUTOMOUNT`, `AT_STATX_DONT_SYNC` (cached attributes, so a hung server does not block) | `fstatat` with `AT_SYMLINK_NOFOLLOW` |
//! | File system | the drive's type | a directory on another device must be a mount (by its `statx` mount ID in `/proc/self/mountinfo`) of a type that is not NFS, SMB/CIFS, autofs, FUSE, 9P, AFS, Ceph, …; an automount point is refused | `fstatfs` type name of each opened directory not `nfs`, `smbfs`, `afpfs`, `webdav`, `autofs`, FUSE, … |
//! | Walked | each directory on the way opened with traverse rights only (`FILE_TRAVERSE`), and held without `FILE_SHARE_DELETE` until the walk ends (the share check counts traverse as read), so none can be renamed or replaced by a link meanwhile | `openat(O_PATH \| O_DIRECTORY \| O_NOFOLLOW)` relative to the directory before (traverse rights only), the same device and inode as looked at; only that handle is kept, with the device and inode of the directories before (`..` is opened from the handle and checked against them) | as on Linux, with `O_RDONLY` (no `O_PATH`) |
//! | Listed | the last directory opened again for listing, with `FILE_SHARE_DELETE` (the user may rename or delete it meanwhile), and `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)` | `.` opened from the last handle with `O_RDONLY`, then `getdents64` | the same, `readdir` |
//!
//! **Cloud files** (a lead decision): a OneDrive (or other cloud files provider) placeholder
//! directory is walked and listed like any directory. Listing it may make the provider fetch
//! its entries, but only from the user's own provider account: never from a server that a
//! program or a typed path chose. Every other reparse point that is not a link (a volume mount
//! point is a link to a volume path, and refused as such) is refused. Listing a placeholder whose
//! entries are not yet on the disk blocks inside `GetFileInformationByHandleEx` until the
//! provider answers (its own timeout); `stopped` cannot interrupt that call, so it holds at most
//! the surface's one scan thread and never delays a completion reply.
//!
//! A FUSE file system is refused whatever it is (sshfs cannot be told from a local one). On
//! macOS the type of a mount is known only once its root is open. Other Unix systems: no file
//! system is known to be local.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

/// Symbolic links and junctions followed for one path at most.
pub const MAX_LINK_HOPS: usize = 16;

/// Names in a path, and still to walk once links added theirs, at most.
pub const MAX_COMPONENTS: usize = 256;

/// Steps of one walk at most: names looked at and directories opened.
pub const MAX_WALK_STEPS: usize = 1024;

/// What a walk may still do: its steps left, and whether its caller stopped it.
struct Budget<'a> {
    left: usize,
    stopped: &'a dyn Fn() -> bool,
}

impl Budget<'_> {
    /// One more step, unless the budget is spent or the caller stopped the walk.
    fn step(&mut self) -> Option<()> {
        if self.left == 0 || (self.stopped)() {
            return None;
        }
        self.left -= 1;
        Some(())
    }
}

/// One step of a path still to walk.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Name(OsString),
    Parent,
}

/// One entry of a [`LocalDirectory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    /// Its name.
    pub name: OsString,
    /// Whether it is a directory (a link to one is not).
    pub directory: bool,
}

/// A local directory opened by [`open_local_directory`]: its entries, read from its handle
/// (without `.` and `..`; entries that cannot be read are skipped).
#[derive(Debug)]
pub struct LocalDirectory(sys::Listing);

impl Iterator for LocalDirectory {
    type Item = LocalEntry;

    fn next(&mut self) -> Option<LocalEntry> {
        self.0.next()
    }
}

/// Opens `path` for listing when it is a local directory all the way (see the module
/// documentation); `None` otherwise, when it does not exist or is not absolute, and when the
/// walk is too long or `stopped` says so (asked before every step).
#[must_use]
pub fn open_local_directory(path: &Path, stopped: &dyn Fn() -> bool) -> Option<LocalDirectory> {
    let mut budget = Budget { left: MAX_WALK_STEPS, stopped };
    sys::open(path, &mut budget).map(LocalDirectory)
}

/// The steps of a path after its root, when every one is a plain name or `..`.
fn steps<'path>(components: impl Iterator<Item = Component<'path>>) -> Option<VecDeque<Step>> {
    let mut steps = VecDeque::new();
    for component in components {
        match component {
            Component::Normal(name) if plain_name(name) => steps.push_back(Step::Name(name.into())),
            Component::ParentDir => steps.push_back(Step::Parent),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (steps.len() <= MAX_COMPONENTS).then_some(steps)
}

/// The root of an absolute path on a local fixed drive (`C:\`, also written `\\?\C:\`), and the
/// steps after it. UNC paths, device paths, volume GUID paths, drive-relative paths (`C:x`),
/// rooted paths without a drive, and drives that are not fixed local volumes are refused before
/// anything is opened.
#[cfg(windows)]
fn local_root(path: &Path) -> Option<(PathBuf, VecDeque<Step>)> {
    use std::path::Prefix;

    use crate::profiles::{HostSystem, SystemView as _};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else { return None };
    let letter = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => char::from(letter),
        _ => return None,
    };
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    let steps = steps(components)?;
    // A mapped network drive looks like any other drive: its type says what it is. Asking
    // opens nothing on the drive.
    if !HostSystem::new().is_local_drive(letter) {
        return None;
    }
    Some((PathBuf::from(format!("{}:\\", letter.to_ascii_uppercase())), steps))
}

/// The root of an absolute path, and the steps after it.
#[cfg(unix)]
fn local_root(path: &Path) -> Option<(PathBuf, VecDeque<Step>)> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    Some((PathBuf::from("/"), steps(components)?))
}

/// Whether `name` is a plain file name: not a device name (`NUL`, `COM1`, `CONIN$`, with or
/// without an extension, which Windows opens as the device anywhere in a path), and without
/// the characters Windows does not allow in a name (`:` would name a stream).
#[cfg(windows)]
fn plain_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else { return false };
    if name.contains(['<', '>', ':', '"', '|', '?', '*']) || name.chars().any(char::is_control) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    let numbered = |prefix: &str| {
        upper.strip_prefix(prefix).is_some_and(|rest| {
            matches!(
                rest,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    };
    !(matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || numbered("COM")
        || numbered("LPT"))
}

/// Every name is a plain name on Unix.
#[cfg(unix)]
fn plain_name(_name: &OsStr) -> bool {
    true
}

#[cfg(windows)]
mod sys {
    //! The walk on Windows: each directory on the way is opened as itself
    //! (`FILE_FLAG_OPEN_REPARSE_POINT`) with traverse rights, and held without
    //! `FILE_SHARE_DELETE` until the walk ends, so that none can be renamed or replaced by a link
    //! meanwhile; the last one is opened again for listing.

    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::fs::File;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::{Path, PathBuf};

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FILE_ID_BOTH_DIR_INFO, FileAttributeTagInfo,
        FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, GetFileInformationByHandleEx,
    };

    use super::{Budget, LocalEntry, MAX_COMPONENTS, MAX_LINK_HOPS, Step, local_root};

    /// `FILE_TRAVERSE | FILE_READ_ATTRIBUTES`: what walking through a directory needs.
    /// `FILE_TRAVERSE` is asked for explicitly although bypass-traverse checking would let the
    /// walk pass without it: a handle with attribute access only takes no part in the share
    /// check, so only with it does holding the handle without `FILE_SHARE_DELETE` keep the
    /// directory from being renamed or replaced during the walk. A directory that grants read
    /// but not traverse therefore gets no path completion.
    const TRAVERSE: u32 = 0x0020 | 0x0080;
    /// `FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES`.
    const LIST: u32 = 0x0001 | 0x0080;
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE`: not `FILE_SHARE_DELETE`.
    const SHARE_PINNED: u32 = 0x0001 | 0x0002;
    /// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`.
    const SHARE_ALL: u32 = 0x0001 | 0x0002 | 0x0004;
    /// `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`.
    const FLAGS: u32 = 0x0200_0000 | 0x0020_0000;
    /// `FILE_ATTRIBUTE_DIRECTORY`, `FILE_ATTRIBUTE_REPARSE_POINT`.
    const DIRECTORY: u32 = 0x10;
    const REPARSE_POINT: u32 = 0x400;
    /// The name-surrogate bit of a reparse tag: a symbolic link, a junction, a mount point.
    const NAME_SURROGATE: u32 = 0x2000_0000;
    /// Bytes of directory entries read at a time (8-byte aligned, as the entries are).
    const BUFFER_WORDS: usize = 8 * 1024;

    /// `IO_REPARSE_TAG_CLOUD` and its sixteen variants `IO_REPARSE_TAG_CLOUD_1` … `_F`
    /// (`0x9000x01A`): cloud files placeholders (see the module documentation).
    fn cloud(tag: u32) -> bool {
        tag & 0xFFFF_0FFF == 0x9000_001A
    }

    /// Whether a directory with these attributes (and reparse tag) is walked and listed.
    fn plain_directory(attributes: u32, tag: u32) -> bool {
        attributes & DIRECTORY != 0 && (attributes & REPARSE_POINT == 0 || cloud(tag))
    }

    /// What an opened name is.
    enum Opened {
        Directory(File),
        Link,
    }

    fn look(path: &Path, access: u32, share: u32) -> Option<Opened> {
        let file = std::fs::OpenOptions::new()
            .access_mode(access)
            .share_mode(share)
            .custom_flags(FLAGS)
            .open(path)
            .ok()?;
        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: `file` is open for the duration of the call, and `info` is writable storage
        // of exactly the size passed, of the type this information class fills in.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileAttributeTagInfo,
                (&raw mut info).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        }
        .ok()?;
        let reparse = info.FileAttributes & REPARSE_POINT != 0;
        if reparse && info.ReparseTag & NAME_SURROGATE != 0 {
            return Some(Opened::Link);
        }
        plain_directory(info.FileAttributes, info.ReparseTag).then_some(Opened::Directory(file))
    }

    fn open_root(root: &Path, budget: &mut Budget<'_>) -> Option<Vec<(PathBuf, File)>> {
        budget.step()?;
        match look(root, TRAVERSE, SHARE_PINNED)? {
            Opened::Directory(file) => Some(vec![(root.to_path_buf(), file)]),
            Opened::Link => None,
        }
    }

    pub(super) fn open(path: &Path, budget: &mut Budget<'_>) -> Option<Listing> {
        let (root, mut rest): (PathBuf, VecDeque<Step>) = local_root(path)?;
        // Every directory of the path walked so far, held (at most `MAX_COMPONENTS` + 1).
        let mut held = open_root(&root, budget)?;
        let mut hops = 0;
        while let Some(step) = rest.pop_front() {
            budget.step()?;
            match step {
                Step::Parent => {
                    if held.len() > 1 {
                        held.pop();
                    }
                }
                Step::Name(name) => {
                    let next = held.last()?.0.join(&name);
                    match look(&next, TRAVERSE, SHARE_PINNED)? {
                        Opened::Directory(file) => {
                            if held.len() > MAX_COMPONENTS {
                                return None;
                            }
                            held.push((next, file));
                        }
                        Opened::Link => {
                            hops += 1;
                            if hops > MAX_LINK_HOPS {
                                return None;
                            }
                            // Read from the link itself; a relative target is relative to the
                            // link's directory, and one with a root but no drive is on its drive.
                            let target = std::fs::read_link(&next).ok()?;
                            let (root, steps) = local_root(&held.last()?.0.join(target))?;
                            held = open_root(&root, budget)?;
                            for step in steps.into_iter().rev() {
                                rest.push_front(step);
                            }
                            if rest.len() > MAX_COMPONENTS {
                                return None;
                            }
                        }
                    }
                }
            }
        }
        // The last directory again, for listing, while every directory on the way is still
        // held; then they are let go.
        budget.step()?;
        let (last, _) = held.last()?;
        let Opened::Directory(file) = look(last, LIST, SHARE_ALL)? else { return None };
        drop(held);
        Some(Listing { file, buffer: vec![0; BUFFER_WORDS], at: None, restart: true, done: false })
    }

    /// The entries of an open directory, a buffer at a time.
    #[derive(Debug)]
    pub(super) struct Listing {
        file: File,
        buffer: Vec<u64>,
        /// The byte offset of the next entry in the buffer; `None`: read the next buffer.
        at: Option<usize>,
        restart: bool,
        done: bool,
    }

    impl Listing {
        fn bytes(&self) -> &[u8] {
            // SAFETY: the buffer is initialized `u64`s, which are valid as bytes, and the slice
            // covers exactly their memory and lives as long as the borrow of `self`.
            unsafe {
                std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), self.buffer.len() * 8)
            }
        }

        fn fill(&mut self) -> bool {
            let class =
                if self.restart { FileIdBothDirectoryRestartInfo } else { FileIdBothDirectoryInfo };
            self.restart = false;
            let len = u32::try_from(self.buffer.len() * 8).unwrap_or(u32::MAX);
            // SAFETY: the handle is open for the duration of the call, and the buffer is
            // writable, 8-byte aligned (as the entries need), and `len` bytes long.
            let read = unsafe {
                GetFileInformationByHandleEx(
                    HANDLE(self.file.as_raw_handle()),
                    class,
                    self.buffer.as_mut_ptr().cast(),
                    len,
                )
            };
            read.is_ok()
        }

        pub(super) fn next(&mut self) -> Option<LocalEntry> {
            loop {
                let at = match self.at {
                    Some(at) => at,
                    None if self.done => return None,
                    None => {
                        if !self.fill() {
                            // No more entries (or an error): the listing ends.
                            self.done = true;
                            return None;
                        }
                        0
                    }
                };
                let bytes = self.bytes();
                let header = size_of::<FILE_ID_BOTH_DIR_INFO>();
                if at.checked_add(header).is_none_or(|end| end > bytes.len()) {
                    self.at = None;
                    continue;
                }
                // SAFETY: `at + header` is within the buffer (checked above); the read is
                // unaligned-safe, and the type is plain integers, valid for any bits.
                let info = unsafe {
                    bytes.as_ptr().add(at).cast::<FILE_ID_BOTH_DIR_INFO>().read_unaligned()
                };
                let start = at + std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
                let end = start + info.FileNameLength as usize;
                let Some(raw) = bytes.get(start..end) else {
                    self.at = None;
                    continue;
                };
                let units: Vec<u16> = raw
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect();
                self.at = match info.NextEntryOffset {
                    0 => None,
                    next => Some(at + next as usize),
                };
                let name = OsString::from_wide(&units);
                if name == "." || name == ".." {
                    continue;
                }
                // For a reparse point the entry's EA size field holds its reparse tag.
                let directory = plain_directory(info.FileAttributes, info.EaSize);
                return Some(LocalEntry { name, directory });
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn cloud_placeholders_are_directories_and_other_reparse_points_are_not() {
        for tag in [0x9000_001A, 0x9000_101A, 0x9000_F01A] {
            assert!(plain_directory(DIRECTORY | REPARSE_POINT, tag), "{tag:#x}");
        }
        for tag in [0xA000_0003, 0xA000_000C, 0x8000_0013, 0x9000_001B] {
            assert!(!plain_directory(DIRECTORY | REPARSE_POINT, tag), "{tag:#x}");
        }
        assert!(plain_directory(DIRECTORY, 0) && !plain_directory(0, 0));
    }
}

#[cfg(unix)]
mod sys {
    //! The walk on Unix: from `/`, each name is looked at in the directory already open and
    //! opened relative to it, never through a link. Only the current directory's handle is
    //! kept, with the device and inode of every directory before it.

    use std::collections::VecDeque;
    use std::ffi::{OsStr, OsString};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
    use std::path::{Path, PathBuf};

    use rustix::fs::{CWD, Dir, FileType, Mode, OFlags};

    use super::fs::Checks;
    use super::{Budget, LocalEntry, MAX_COMPONENTS, MAX_LINK_HOPS, Step, local_root, steps};

    /// What a name in a directory is, as looked at without following or mounting anything.
    #[derive(Debug, Clone, Copy)]
    pub(super) struct Probe {
        pub(super) kind: FileType,
        pub(super) dev: u64,
        pub(super) ino: u64,
        /// Linux: the mount it is on, when the kernel says.
        pub(super) mount: Option<u64>,
        /// Linux: an automount point.
        pub(super) automount: bool,
    }

    /// How a directory on the way is opened: traverse rights only (`O_PATH`), where there is
    /// such a thing.
    #[cfg(target_os = "linux")]
    const WALK: OFlags =
        OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);
    #[cfg(not(target_os = "linux"))]
    const WALK: OFlags =
        OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

    /// How the last directory is opened for listing (as `.` of its walked handle).
    const LIST: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

    fn same(a: &Probe, b: &Probe) -> bool {
        (a.dev, a.ino) == (b.dev, b.ino)
    }

    pub(super) fn open(path: &Path, budget: &mut Budget<'_>) -> Option<Listing> {
        let (_, mut rest): (PathBuf, VecDeque<Step>) = local_root(path)?;
        let mut fs = Checks::default();
        let (mut current, root) = open_root(&mut fs, budget)?;
        // The directories from the root to the current one (at most `MAX_COMPONENTS` + 1).
        let mut chain = vec![root];
        let mut hops = 0;
        while let Some(step) = rest.pop_front() {
            budget.step()?;
            match step {
                Step::Parent => {
                    if chain.len() > 1 {
                        // The directory before, from the current handle, checked against it.
                        budget.step()?;
                        let parent =
                            rustix::fs::openat(&current, "..", WALK, Mode::empty()).ok()?;
                        let opened = fs.probe_open(parent.as_fd())?;
                        if !same(&opened, &chain[chain.len() - 2]) {
                            return None;
                        }
                        chain.pop();
                        current = parent;
                    }
                }
                Step::Name(name) => {
                    let probe = fs.probe_name(current.as_fd(), &name)?;
                    if probe.kind == FileType::Symlink {
                        hops += 1;
                        if hops > MAX_LINK_HOPS {
                            return None;
                        }
                        let target = rustix::fs::readlinkat(&current, name.as_os_str(), Vec::new())
                            .ok()?
                            .into_bytes();
                        let target = PathBuf::from(OsString::from_vec(target));
                        let steps = if target.has_root() {
                            let (_, steps) = local_root(&target)?;
                            let (fd, root) = open_root(&mut fs, budget)?;
                            (current, chain) = (fd, vec![root]);
                            steps
                        } else {
                            steps(target.components())?
                        };
                        for step in steps.into_iter().rev() {
                            rest.push_front(step);
                        }
                        if rest.len() > MAX_COMPONENTS {
                            return None;
                        }
                        continue;
                    }
                    let parent = chain.last()?;
                    if probe.kind != FileType::Directory
                        || !fs.may_enter(parent, &probe)
                        || chain.len() > MAX_COMPONENTS
                    {
                        return None;
                    }
                    budget.step()?;
                    let fd =
                        rustix::fs::openat(&current, name.as_os_str(), WALK, Mode::empty()).ok()?;
                    let opened = fs.probe_open(fd.as_fd())?;
                    // The directory looked at is the one opened, and it is local.
                    if !same(&opened, &probe) || !fs.opened_is_local(fd.as_fd()) {
                        return None;
                    }
                    chain.push(opened);
                    current = fd;
                }
            }
        }
        budget.step()?;
        let listed = rustix::fs::openat(&current, ".", LIST, Mode::empty()).ok()?;
        let opened = fs.probe_open(listed.as_fd())?;
        if !same(&opened, chain.last()?) {
            return None;
        }
        let dir = Dir::read_from(&listed).ok()?;
        Some(Listing { dir, fd: listed })
    }

    fn open_root(fs: &mut Checks, budget: &mut Budget<'_>) -> Option<(OwnedFd, Probe)> {
        budget.step()?;
        let fd = rustix::fs::openat(CWD, "/", WALK, Mode::empty()).ok()?;
        let probe = fs.probe_open(fd.as_fd())?;
        fs.root_is_local(fd.as_fd(), &probe).then_some((fd, probe))
    }

    /// The entries of an open directory.
    pub(super) struct Listing {
        dir: Dir,
        fd: OwnedFd,
    }

    impl std::fmt::Debug for Listing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Listing").finish_non_exhaustive()
        }
    }

    impl Listing {
        pub(super) fn next(&mut self) -> Option<LocalEntry> {
            loop {
                let entry = match self.dir.next()? {
                    Ok(entry) => entry,
                    Err(_) => continue,
                };
                let bytes = entry.file_name().to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                let name = OsStr::from_bytes(bytes).to_owned();
                let directory = match entry.file_type() {
                    // Looked at as the walk looks at a name (on Linux without mounting anything
                    // or asking a server).
                    FileType::Unknown => Checks::default()
                        .probe_name(self.fd.as_fd(), &name)
                        .is_some_and(|probe| probe.kind == FileType::Directory),
                    kind => kind == FileType::Directory,
                };
                return Some(LocalEntry { name, directory });
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod fs {
    //! What Linux says about a name and a mount, without triggering an automount or waiting on
    //! a server (`AT_NO_AUTOMOUNT`, `AT_STATX_DONT_SYNC`).

    use std::ffi::OsStr;
    use std::os::fd::BorrowedFd;

    use rustix::fs::{AtFlags, FileType, StatxAttributes, StatxFlags};

    use super::sys::Probe;

    /// `statfs(2)` magic numbers of network and FUSE file systems (32 bits each).
    const NETWORK_MAGIC: &[u32] = &[
        0x6969,      // NFS
        0x517B,      // SMB
        0xFF53_4D42, // CIFS
        0xFE53_4D42, // SMB2
        0x0187,      // autofs
        0x6573_5546, // FUSE
        0x7375_7245, // Coda
        0x5346_414F, // AFS
        0x6B41_4653, // kAFS
        0x00C3_6400, // Ceph
        0x0102_1997, // 9P
        0x564C,      // NCP
        0x7461_636F, // OCFS2
        0x0116_1970, // GFS2
        0x0BD0_0BD0, // Lustre
    ];

    /// File system types (`/proc/self/mountinfo`) whose files are on a server, or behind a
    /// FUSE process; every `fuse*` type is one too.
    const NETWORK_TYPES: &[&str] = &[
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "smbfs",
        "ncpfs",
        "ncp",
        "afs",
        "ceph",
        "glusterfs",
        "9p",
        "autofs",
        "davfs",
        "lustre",
        "gfs2",
        "ocfs2",
        "coda",
        "beegfs",
        "gpfs",
        "orangefs",
        "sshfs",
    ];

    fn network_type(fstype: &str) -> bool {
        fstype.starts_with("fuse") || NETWORK_TYPES.contains(&fstype)
    }

    /// The checks of one walk; the mount table is read at most once.
    #[derive(Debug, Default)]
    pub(super) struct Checks {
        mounts: Option<String>,
    }

    impl Checks {
        fn probe(dir: BorrowedFd<'_>, name: &OsStr, flags: AtFlags) -> Option<Probe> {
            let flags = flags | AtFlags::NO_AUTOMOUNT | AtFlags::STATX_DONT_SYNC;
            let mask = StatxFlags::TYPE | StatxFlags::INO | StatxFlags::MNT_ID;
            let stat = rustix::fs::statx(dir, name, flags, mask).ok()?;
            let known = |attribute| stat.stx_attributes_mask.contains(attribute);
            Some(Probe {
                kind: FileType::from_raw_mode(u32::from(stat.stx_mode)),
                dev: (u64::from(stat.stx_dev_major) << 32) | u64::from(stat.stx_dev_minor),
                ino: stat.stx_ino,
                mount: (stat.stx_mask & StatxFlags::MNT_ID.bits() != 0).then_some(stat.stx_mnt_id),
                automount: known(StatxAttributes::AUTOMOUNT)
                    && stat.stx_attributes.contains(StatxAttributes::AUTOMOUNT),
            })
        }

        /// `name` in `dir`, not followed.
        pub(super) fn probe_name(&mut self, dir: BorrowedFd<'_>, name: &OsStr) -> Option<Probe> {
            Self::probe(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        }

        /// An open directory.
        pub(super) fn probe_open(&mut self, fd: BorrowedFd<'_>) -> Option<Probe> {
            Self::probe(fd, OsStr::new(""), AtFlags::EMPTY_PATH)
        }

        /// The type of mount `id`, from the mount table.
        fn mount_type(&mut self, id: u64) -> Option<String> {
            if self.mounts.is_none() {
                self.mounts = std::fs::read_to_string("/proc/self/mountinfo").ok();
            }
            let wanted = id.to_string();
            self.mounts.as_deref()?.lines().find_map(|line| {
                let mut fields = line.split(' ');
                if fields.next()? != wanted {
                    return None;
                }
                let mut rest = fields.skip_while(|field| *field != "-");
                rest.next()?;
                rest.next().map(str::to_owned)
            })
        }

        fn mount_is_local(&mut self, id: Option<u64>) -> bool {
            id.and_then(|id| self.mount_type(id)).is_some_and(|fstype| !network_type(&fstype))
        }

        /// Whether `/` is local.
        pub(super) fn root_is_local(&mut self, fd: BorrowedFd<'_>, probe: &Probe) -> bool {
            if probe.mount.is_some() {
                return self.mount_is_local(probe.mount);
            }
            // A kernel without mount IDs (before 5.8): the root is mounted, so asking its file
            // system's type triggers nothing.
            rustix::fs::fstatfs(fd).is_ok_and(|stat| !NETWORK_MAGIC.contains(&(stat.f_type as u32)))
        }

        /// Whether the directory `probe`, in the directory `parent`, may be opened: not an
        /// automount point, and on the parent's device or on a local mount.
        pub(super) fn may_enter(&mut self, parent: &Probe, probe: &Probe) -> bool {
            if probe.automount {
                return false;
            }
            probe.dev == parent.dev || self.mount_is_local(probe.mount)
        }

        /// Whether an opened directory is local: [`Checks::may_enter`] said so before.
        pub(super) fn opened_is_local(&mut self, _fd: BorrowedFd<'_>) -> bool {
            true
        }
    }

    #[cfg(test)]
    #[test]
    fn network_types_are_told_from_local_ones() {
        for fstype in ["nfs4", "cifs", "fuse.sshfs", "fuseblk", "autofs", "9p"] {
            assert!(network_type(fstype), "{fstype}");
        }
        for fstype in ["ext4", "xfs", "btrfs", "tmpfs", "overlay", "proc"] {
            assert!(!network_type(fstype), "{fstype}");
        }
        let mut checks = Checks::default();
        let root = rustix::fs::openat(
            rustix::fs::CWD,
            "/",
            rustix::fs::OFlags::RDONLY,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let probe = checks.probe_open(std::os::fd::AsFd::as_fd(&root)).unwrap();
        assert!(probe.mount.is_some(), "this kernel reports mount IDs");
        assert!(
            checks.mount_type(probe.mount.unwrap()).is_some(),
            "the root is in the mount table"
        );
    }
}

#[cfg(target_os = "macos")]
mod fs {
    //! What macOS says about a name (`fstatat`) and an opened directory's file system
    //! (`fstatfs`).

    use std::ffi::OsStr;
    use std::os::fd::BorrowedFd;

    use rustix::fs::{AtFlags, FileType};

    use super::sys::Probe;

    fn local(fd: BorrowedFd<'_>) -> bool {
        let Ok(stat) = rustix::fs::fstatfs(fd) else { return false };
        let name: Vec<u8> =
            stat.f_fstypename.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        !matches!(
            name.as_slice(),
            b"nfs"
                | b"smbfs"
                | b"afpfs"
                | b"webdav"
                | b"autofs"
                | b"ftp"
                | b"cifs"
                | b"osxfuse"
                | b"macfuse"
                | b"fusefs"
        )
    }

    fn probe(stat: &rustix::fs::Stat) -> Probe {
        Probe {
            kind: FileType::from_raw_mode(stat.st_mode),
            dev: stat.st_dev as u64,
            ino: u64::from(stat.st_ino),
            mount: None,
            automount: false,
        }
    }

    /// The checks of one walk.
    #[derive(Debug, Default)]
    pub(super) struct Checks;

    impl Checks {
        pub(super) fn probe_name(&mut self, dir: BorrowedFd<'_>, name: &OsStr) -> Option<Probe> {
            rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).ok().map(|stat| probe(&stat))
        }

        pub(super) fn probe_open(&mut self, fd: BorrowedFd<'_>) -> Option<Probe> {
            rustix::fs::fstat(fd).ok().map(|stat| probe(&stat))
        }

        pub(super) fn root_is_local(&mut self, fd: BorrowedFd<'_>, _probe: &Probe) -> bool {
            local(fd)
        }

        /// The parent was opened and found local; the type of a mount is known only once its
        /// root is open ([`Checks::opened_is_local`]).
        pub(super) fn may_enter(&mut self, _parent: &Probe, _probe: &Probe) -> bool {
            true
        }

        pub(super) fn opened_is_local(&mut self, fd: BorrowedFd<'_>) -> bool {
            local(fd)
        }
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
mod fs {
    //! Other systems: no file system is known to be local.

    use std::ffi::OsStr;
    use std::os::fd::BorrowedFd;

    use super::sys::Probe;

    /// The checks of one walk: every one refuses.
    #[derive(Debug, Default)]
    pub(super) struct Checks;

    impl Checks {
        pub(super) fn probe_name(&mut self, _dir: BorrowedFd<'_>, _name: &OsStr) -> Option<Probe> {
            None
        }

        pub(super) fn probe_open(&mut self, _fd: BorrowedFd<'_>) -> Option<Probe> {
            None
        }

        pub(super) fn root_is_local(&mut self, _fd: BorrowedFd<'_>, _probe: &Probe) -> bool {
            false
        }

        pub(super) fn may_enter(&mut self, _parent: &Probe, _probe: &Probe) -> bool {
            false
        }

        pub(super) fn opened_is_local(&mut self, _fd: BorrowedFd<'_>) -> bool {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(path: &Path) -> Option<LocalDirectory> {
        open_local_directory(path, &|| false)
    }

    fn names(path: &Path) -> Option<Vec<(String, bool)>> {
        let mut found: Vec<(String, bool)> = open(path)?
            .map(|entry| (entry.name.to_string_lossy().into_owned(), entry.directory))
            .collect();
        found.sort();
        Some(found)
    }

    #[test]
    fn a_local_directory_is_listed_from_its_handle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("file.txt"), "").unwrap();
        let listed = names(dir.path()).expect("the temporary directory is local");
        assert_eq!(listed, [("file.txt".to_owned(), false), ("sub".to_owned(), true)]);
        let up = dir.path().join("sub").join("..");
        assert_eq!(names(&up).unwrap().len(), 2);
        assert!(names(&dir.path().join("file.txt")).is_none(), "not a directory");
        assert!(names(&dir.path().join("no such directory")).is_none());
        assert!(open(Path::new("relative")).is_none());
        assert!(open(Path::new("")).is_none());
    }

    #[test]
    fn a_walk_is_bounded_and_stops_when_told() {
        let dir = tempfile::tempdir().unwrap();
        assert!(open_local_directory(dir.path(), &|| true).is_none(), "stopped before it began");
        let asked = std::cell::Cell::new(0);
        let listed = open_local_directory(dir.path(), &|| {
            asked.set(asked.get() + 1);
            false
        });
        assert!(listed.is_some());
        let names = dir.path().components().filter(|c| matches!(c, Component::Normal(_))).count();
        assert!(asked.get() >= names + 2, "asked before every step: the root, each name, the end");
        // Too many names, even when `..` would bring the walk back.
        let mut long = dir.path().to_path_buf();
        for _ in 0..MAX_COMPONENTS {
            long.push("..");
        }
        assert!(open(&long).is_none());
        let mut fine = dir.path().to_path_buf();
        for _ in 0..8 {
            fine.push("..");
        }
        assert!(open(&fine).is_some(), "`..` stops at the root");
    }

    #[test]
    fn a_large_directory_is_listed_whole() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..1500 {
            std::fs::write(dir.path().join(format!("a-rather-long-file-name-{n:05}")), "").unwrap();
        }
        assert_eq!(names(dir.path()).unwrap().len(), 1500, "more than one buffer of entries");
    }

    #[cfg(windows)]
    #[test]
    fn servers_and_devices_are_never_read_on_windows() {
        // Each of these is refused by its form, before anything is opened (no name resolution,
        // no connection, no device).
        for path in [
            r"\\server\share",
            r"\\server\share\dir",
            r"\\?\UNC\server\share\dir",
            r"\\.\PhysicalDrive0",
            r"\\.\C:\",
            r"\\?\Volume{00000000-0000-0000-0000-000000000000}\",
            r"\\?\GLOBALROOT\Device\Mup\server\share",
            r"C:relative",
            r"\rooted-without-drive",
            r"C:\Windows\NUL",
            r"C:\Windows\com1.txt",
            r"C:\Windows\CONIN$",
            r"C:\Windows\a:stream",
        ] {
            assert!(local_root(Path::new(path)).is_none(), "{path}");
        }
        let system = std::env::var("SystemDrive").expect("set on Windows");
        let root = format!("{system}\\");
        assert!(open(Path::new(&root)).is_some(), "the system drive is local");
        let verbatim = format!(r"\\?\{root}");
        assert!(open(Path::new(&verbatim)).is_some());
        assert!(!plain_name(OsStr::new("NUL.txt")) && !plain_name(OsStr::new("lpt1")));
        assert!(plain_name(OsStr::new("null")) && plain_name(OsStr::new("com10")));
    }

    /// On a Windows builder (`CONSOLE_DEV_CACHE`): a `subst` drive of a local folder is local,
    /// and the administrative share mapped with `net use` is not. Both mappings are removed
    /// again. Elsewhere `SKIP`: the drive mappings of a person's machine are not changed.
    #[cfg(windows)]
    #[test]
    fn mapped_drives_are_judged_by_their_type_on_a_builder() {
        use windows::Win32::Storage::FileSystem::GetLogicalDrives;

        if std::env::var_os("CONSOLE_DEV_CACHE").is_none() {
            println!("SKIP: drive mappings are changed on Windows builders only");
            return;
        }
        let system32 =
            PathBuf::from(std::env::var_os("SystemRoot").expect("set on Windows")).join("System32");
        let run = |program: &str, args: &[&str]| {
            std::process::Command::new(system32.join(program))
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        // SAFETY: `GetLogicalDrives` takes no arguments and has no preconditions.
        let present = unsafe { GetLogicalDrives() };
        let mut free = ('M'..='Y')
            .rev()
            .filter(|letter| present & (1 << (*letter as u32 - 'A' as u32)) == 0)
            .map(|letter| format!("{letter}:"));
        let (subst, net) = (free.next().expect("a free letter"), free.next().expect("another"));

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("here.txt"), "").unwrap();
        let folder = dir.path().to_string_lossy().into_owned();
        if run("subst.exe", &[&subst, &folder]) {
            let listed = names(Path::new(&format!("{subst}\\")));
            run("subst.exe", &[&subst, "/d"]);
            assert_eq!(listed, Some(vec![("here.txt".to_owned(), false)]), "a local folder");
        } else {
            println!("SKIP: subst failed");
        }
        if run("net.exe", &["use", &net, r"\\localhost\C$", "/persistent:no"]) {
            let refused = local_root(Path::new(&format!("{net}\\Windows"))).is_none();
            run("net.exe", &["use", &net, "/delete", "/y"]);
            assert!(refused, "a network drive");
        } else {
            println!("SKIP: net use of the administrative share failed (not an administrator?)");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_followed_only_while_its_target_is_local() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::fs::write(dir.path().join("real").join("inside"), "").unwrap();
        std::os::unix::fs::symlink("real", dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("absolute")).unwrap();
        std::os::unix::fs::symlink("loop", dir.path().join("loop")).unwrap();
        std::os::unix::fs::symlink("/no-such-directory-of-console", dir.path().join("gone"))
            .unwrap();
        let inside = Some(vec![("inside".to_owned(), false)]);
        assert_eq!(names(&dir.path().join("link")), inside, "a relative link is followed");
        assert_eq!(names(&dir.path().join("absolute")), inside, "an absolute one too");
        assert_eq!(names(&dir.path().join("link").join("..").join("real")), inside);
        assert!(names(&dir.path().join("loop")).is_none(), "a loop ends");
        assert!(names(&dir.path().join("gone")).is_none());
        let listed = names(dir.path()).unwrap();
        assert!(listed.contains(&("link".to_owned(), false)), "a link is listed as no directory");
    }
}
