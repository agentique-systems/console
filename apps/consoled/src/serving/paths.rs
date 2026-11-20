//! Console's own path completions (spec §4.8): the names in the directory of the word before the
//! cursor that continue it, read as the daemon's user from the kernel's last working directory.
//!
//! Only local directories are read (a lead decision, for security): a path on a server (UNC
//! `\\host\share`, `\\?\UNC\…`, a mapped network drive, an NFS, SMB, or automounted directory), a
//! device path (`\\.\…`, `\\?\Volume{…}`, `NUL`, `COM1`, …), or a symbolic link or junction that
//! leads to one is never opened. The working directory is what a program reported, and the
//! word is whatever was typed: opening such a path could authenticate the user to a server a
//! program chose, or wait as long as that server does. Every directory on the way is checked
//! before the next name in it is looked up ([`readable_dir`]). A local directory the user can
//! read leaks nothing: the user can list it anyway.
//!
//! A scan is bounded: at most one runs per surface ([`ScanSlots`]), it looks at no more than
//! [`MAX_SCANNED_ENTRIES`] names, and it stops when its completion's deadline passes
//! ([`Scan::stop`]): what it found by then is what the reply holds. It never holds a place in
//! the store's queue (it runs on a blocking thread of its own).

use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionRequest, CompletionSource,
};
use console_domain::env::EnvPath;
use console_domain::ids::SurfaceId;

/// Directory entries looked at for one path completion at most *(tunable)*.
pub const MAX_SCANNED_ENTRIES: usize = 4096;

/// Path completions offered at most *(tunable)*.
pub const MAX_PATH_ITEMS: usize = 256;

/// Symbolic links and junctions followed for one path at most.
const MAX_LINK_HOPS: usize = 16;

/// The separators of a typed path.
#[cfg(windows)]
const SEPARATORS: &[char] = &['/', '\\'];
/// The separator of a typed path.
#[cfg(unix)]
const SEPARATORS: &[char] = &['/'];

fn u32_len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// The surfaces whose path scan is still running: one at a time per surface, so a surface whose
/// directory is slow never gathers threads.
#[derive(Debug, Default, Clone)]
pub struct ScanSlots(Arc<Mutex<HashSet<SurfaceId>>>);

impl ScanSlots {
    /// The slot of `surface`, unless its last scan still runs.
    #[must_use]
    pub fn take(&self, surface: SurfaceId) -> Option<ScanSlot> {
        let mut running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        running.insert(surface).then(|| ScanSlot { slots: self.clone(), surface })
    }

    /// Scans running now.
    #[must_use]
    pub fn running(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

/// A surface's running scan; the surface may scan again once it is dropped (the scan ended).
#[derive(Debug)]
pub struct ScanSlot {
    slots: ScanSlots,
    surface: SurfaceId,
}

impl Drop for ScanSlot {
    fn drop(&mut self) {
        self.slots.0.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.surface);
    }
}

/// One path scan: the names found so far (and whether each is a directory), and whether to
/// stop.
#[derive(Debug, Default)]
pub struct Scan {
    found: Mutex<Vec<(String, bool)>>,
    stop: AtomicBool,
}

impl Scan {
    /// Asks the scan to stop at its next name (its deadline passed).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// The names found so far.
    #[must_use]
    pub fn found(&self) -> Vec<(String, bool)> {
        self.found.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// The word before the cursor, split into the directory part as typed and the start of the
/// name.
fn split(before: &str) -> (&str, &str, &str) {
    let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
    let cut = word.rfind(SEPARATORS).map_or(0, |at| at + 1);
    let (dir, typed) = word.split_at(cut);
    (word, dir, typed)
}

/// Scans the directory of the word before the cursor into `scan` (blocking). Returns whether it
/// finished: false when it was stopped. Paths of a WSL distribution are not read from the host.
pub fn scan(text: &CompletionRequest, cwd: Option<&EnvPath>, scan: &Scan) -> bool {
    let Some(EnvPath::Host(cwd)) = cwd else { return true };
    let (_, dir, typed) = split(&text.before);
    // An absolute directory replaces the working directory.
    let Some(base) = readable_dir(&cwd.join(dir)) else { return true };
    let Ok(entries) = std::fs::read_dir(&base) else { return true };
    for entry in entries.take(MAX_SCANNED_ENTRIES) {
        if scan.stop.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else { continue };
        let matches = name.get(..typed.len()).is_some_and(|head| head.eq_ignore_ascii_case(typed));
        // Hidden names only when asked for.
        if !matches || (typed.is_empty() && name.starts_with('.')) {
            continue;
        }
        // The type as the directory listing gives it: a link is not followed.
        let directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
        scan.found.lock().unwrap_or_else(PoisonError::into_inner).push((name, directory));
    }
    true
}

/// The completion items of the names a scan found, sorted, at most [`MAX_PATH_ITEMS`]; and
/// whether some were left out.
#[must_use]
pub fn items(
    text: &CompletionRequest,
    mut names: Vec<(String, bool)>,
) -> (Vec<CompletionItem>, bool) {
    let (word, dir, _) = split(&text.before);
    let separator = if dir.contains('\\') {
        '\\'
    } else if dir.contains('/') {
        '/'
    } else {
        std::path::MAIN_SEPARATOR
    };
    names.sort();
    let cut = names.len() > MAX_PATH_ITEMS;
    let items = names
        .into_iter()
        .take(MAX_PATH_ITEMS)
        .map(|(name, directory)| CompletionItem {
            text: if directory {
                format!("{dir}{name}{separator}")
            } else {
                format!("{dir}{name}")
            },
            replace_before: u32_len(word.len()),
            replace_after: 0,
            display: None,
            description: None,
            kind: Some(if directory { CompletionKind::Directory } else { CompletionKind::File }),
            source: CompletionSource::Path,
        })
        .filter(|item| item.validate().is_ok())
        .collect();
    (items, cut)
}

/// One step of a path still to walk.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Name(OsString),
    Parent,
}

/// `path` with every symbolic link and junction on it resolved, when it is local all the way
/// (see the module documentation); `None` otherwise, and when it does not exist. Each directory
/// is checked before a name in it is looked up, and each link's target before it is followed.
fn readable_dir(path: &Path) -> Option<PathBuf> {
    let (mut resolved, mut rest) = local_root(path)?;
    let mut hops = 0;
    while let Some(step) = rest.pop_front() {
        match step {
            // The root stays: `pop` never removes it.
            Step::Parent => {
                resolved.pop();
            }
            Step::Name(name) => {
                if !local_filesystem(&resolved) {
                    return None;
                }
                let next = resolved.join(&name);
                let metadata = std::fs::symlink_metadata(&next).ok()?;
                if !metadata.file_type().is_symlink() {
                    resolved = next;
                    continue;
                }
                hops += 1;
                if hops > MAX_LINK_HOPS {
                    return None;
                }
                // A relative target is relative to the link's directory; on Windows a target
                // with a root but no drive is on the link's drive (`join` keeps it).
                let target = std::fs::read_link(&next).ok()?;
                let (root, steps) = local_root(&resolved.join(target))?;
                resolved = root;
                for step in steps.into_iter().rev() {
                    rest.push_front(step);
                }
            }
        }
    }
    local_filesystem(&resolved).then_some(resolved)
}

/// The steps of `path` after its root, when every one is a plain name or `..`.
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
    Some(steps)
}

/// The root of an absolute path on a local fixed drive (`C:\`, also written `\\?\C:\`), and the
/// steps after it. UNC paths, device paths, volume GUID paths, drive-relative paths (`C:x`),
/// and drives that are not fixed local volumes are refused before anything is opened.
#[cfg(windows)]
fn local_root(path: &Path) -> Option<(PathBuf, VecDeque<Step>)> {
    use std::path::Prefix;

    use console_platform::profiles::{HostSystem, SystemView as _};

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

/// Whether `name` is a plain file name: on Windows not a device name (`NUL`, `COM1`, `CONIN$`,
/// with or without an extension, which Windows opens as the device anywhere in a path), and
/// without the characters that are not allowed in a name (`:` would name a stream).
fn plain_name(name: &std::ffi::OsStr) -> bool {
    if !cfg!(windows) {
        return true;
    }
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

/// Whether the directory `path` is on a local file system. On Windows the drive was checked
/// already ([`local_root`]).
#[cfg(windows)]
fn local_filesystem(_path: &Path) -> bool {
    true
}

/// Whether the directory `path` is on a local file system: not NFS, SMB, an automount point,
/// FUSE (sshfs and the like; which FUSE file system it is cannot be told), or another network
/// file system.
#[cfg(target_os = "linux")]
fn local_filesystem(path: &Path) -> bool {
    // Magic numbers of `statfs(2)`; 32 bits each, so the word is compared in its low 32 bits.
    const NETWORK: &[u32] = &[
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
    match rustix::fs::statfs(path) {
        Ok(stat) => !NETWORK.contains(&(stat.f_type as u32)),
        Err(_) => false,
    }
}

/// Whether the directory `path` is on a local file system: not NFS, SMB, AFP, WebDAV, an
/// automount point, or FUSE.
#[cfg(target_os = "macos")]
fn local_filesystem(path: &Path) -> bool {
    let Ok(stat) = rustix::fs::statfs(path) else { return false };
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

/// Other systems: no file system is known to be local.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn local_filesystem(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(before: &str) -> CompletionRequest {
        CompletionRequest { before: before.into(), after: String::new() }
    }

    fn complete(before: &str, cwd: &EnvPath) -> Vec<CompletionItem> {
        let found = Scan::default();
        assert!(scan(&request(before), Some(cwd), &found));
        items(&request(before), found.found()).0
    }

    #[test]
    fn path_completion_offers_the_names_that_continue_the_word() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::create_dir(dir.path().join("src").join("bin")).unwrap();
        std::fs::write(dir.path().join("Setup.ps1"), "").unwrap();
        std::fs::write(dir.path().join("server.log"), "").unwrap();
        std::fs::write(dir.path().join(".hidden"), "").unwrap();
        let cwd = EnvPath::Host(dir.path().to_path_buf());

        let items = complete("cat se", &cwd);
        let texts: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["Setup.ps1", "server.log"], "ASCII case is ignored");
        assert!(items.iter().all(|i| i.replace_before == 2 && i.source == CompletionSource::Path));

        let items = complete("cd s", &cwd);
        let dir_item = items.iter().find(|i| i.kind == Some(CompletionKind::Directory)).unwrap();
        assert_eq!(dir_item.text, format!("src{}", std::path::MAIN_SEPARATOR));

        let items = complete("ls src/b", &cwd);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "src/bin/");
        assert_eq!(items[0].replace_before, 5);
        let applied = items[0].apply(&request("ls src/b")).unwrap();
        assert_eq!(applied.0, "ls src/bin/");

        // An absolute directory, and `..` on the way.
        let absolute = format!("ls {}/src/../src/b", dir.path().display());
        assert_eq!(complete(&absolute, &cwd).len(), 1);

        let all = complete("ls ", &cwd);
        assert!(all.iter().all(|i| !i.text.starts_with('.')), "hidden names only when asked");
        assert_eq!(complete("ls .", &cwd).len(), 1);
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home".into() };
        let none = Scan::default();
        assert!(scan(&request("ls "), Some(&wsl), &none));
        assert!(scan(&request("ls "), None, &none));
        assert!(none.found().is_empty());
    }

    #[test]
    fn a_stopped_scan_keeps_what_it_found() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..3 {
            std::fs::write(dir.path().join(format!("f{i}")), "").unwrap();
        }
        let cwd = EnvPath::Host(dir.path().to_path_buf());
        let stopped = Scan::default();
        stopped.stop();
        assert!(!scan(&request("ls f"), Some(&cwd), &stopped), "stopped at its first name");
        assert!(stopped.found().is_empty());
    }

    #[test]
    fn one_scan_runs_per_surface() {
        let slots = ScanSlots::default();
        let surface = SurfaceId::new();
        let slot = slots.take(surface).expect("free");
        assert!(slots.take(surface).is_none(), "its scan still runs");
        assert!(slots.take(SurfaceId::new()).is_some(), "another surface's may run");
        drop(slot);
        assert!(slots.take(surface).is_some());
        assert_eq!(slots.running(), 0, "every slot was dropped");
    }

    #[test]
    fn a_relative_or_drive_relative_path_is_never_read() {
        assert!(readable_dir(Path::new("relative")).is_none());
        assert!(readable_dir(Path::new("")).is_none());
        if cfg!(windows) {
            assert!(readable_dir(Path::new("C:relative")).is_none());
            assert!(readable_dir(Path::new(r"\rooted-without-drive")).is_none());
        }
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
            r"C:\Windows\NUL",
            r"C:\Windows\com1.txt",
            r"C:\Windows\CONIN$",
            r"C:\Windows\a:stream",
        ] {
            assert!(local_root(Path::new(path)).is_none(), "{path}");
        }
        let system = std::env::var("SystemDrive").expect("set on Windows");
        let root = format!("{system}\\");
        assert!(readable_dir(Path::new(&root)).is_some(), "the system drive is local");
        let verbatim = format!(r"\\?\{root}");
        assert_eq!(readable_dir(Path::new(&verbatim)), readable_dir(Path::new(&root)));
        assert!(!plain_name("NUL.txt".as_ref()) && plain_name("null".as_ref()));
        // A typed share in the word gets no items, whatever the working directory.
        let cwd = EnvPath::Host(PathBuf::from(&root));
        let found = Scan::default();
        assert!(scan(&request(r"dir \\server\share\"), Some(&cwd), &found));
        assert!(found.found().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_followed_only_while_its_target_is_local() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::fs::write(dir.path().join("real").join("inside"), "").unwrap();
        std::os::unix::fs::symlink("real", dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink("loop", dir.path().join("loop")).unwrap();
        let cwd = EnvPath::Host(dir.path().to_path_buf());
        let items = complete("ls link/in", &cwd);
        assert_eq!(items.len(), 1, "a local link is followed");
        assert!(complete("ls loop/", &cwd).is_empty(), "a loop ends");
        let resolved = readable_dir(&dir.path().join("link")).unwrap();
        assert!(resolved.ends_with("real"), "{resolved:?}");
    }
}
