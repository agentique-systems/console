//! Directories that can be read without reaching beyond this machine (spec §4.8: Console's own
//! path completions; a lead decision for security).
//!
//! [`local_directory`] refuses a path on a server (UNC `\\host\share`, `\\?\UNC\…`, a mapped
//! network drive, an NFS, SMB, or automounted directory), a device path (`\\.\…`,
//! `\\?\Volume{…}`, `NUL`, `COM1`, …), and a symbolic link or junction that leads to one, before
//! anything there is opened: such a path can come from a program (a working directory it
//! reported) or from typed text, and opening it could authenticate the user to a server the
//! program chose, or wait as long as that server does. Every directory on the way is checked
//! before the next name in it is looked up, and every link's target before it is followed.
//!
//! | | Windows | Linux | macOS |
//! |---|---|---|---|
//! | Root | a drive letter (`C:\`, `\\?\C:\`) whose `GetDriveTypeW` is fixed or a RAM disk | `/` | `/` |
//! | Names | no device names (`CON`, `NUL`, `COM1`, `CONIN$`, … with any extension), no `<>:"\|?*` | any | any |
//! | File system | (the drive's type) | `statfs` type not NFS, SMB/CIFS, autofs, FUSE, 9P, AFS, Ceph, … | `statfs` type name not `nfs`, `smbfs`, `afpfs`, `webdav`, `autofs`, FUSE, … |
//!
//! A FUSE file system is refused whatever it is (sshfs cannot be told from a local one).
//! Other Unix systems: no file system is known to be local.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

/// Symbolic links and junctions followed for one path at most.
pub const MAX_LINK_HOPS: usize = 16;

/// One step of a path still to walk.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Name(OsString),
    Parent,
}

/// `path` with every symbolic link and junction on it resolved, when it is local all the way
/// (see the module documentation); `None` otherwise, and when it does not exist or is not
/// absolute. Only metadata of local directories is read on the way; nothing is opened.
#[must_use]
pub fn local_directory(path: &Path) -> Option<PathBuf> {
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
    Some(steps)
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

/// On Windows the drive was checked already ([`local_root`]).
#[cfg(windows)]
fn local_filesystem(_path: &Path) -> bool {
    true
}

/// Whether the directory `path` is on a local file system (see the module documentation).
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

/// Whether the directory `path` is on a local file system (see the module documentation).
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

    #[test]
    fn a_relative_path_is_never_read() {
        assert!(local_directory(Path::new("relative")).is_none());
        assert!(local_directory(Path::new("")).is_none());
        let here = std::env::temp_dir();
        assert!(local_directory(&here).is_some(), "the temporary directory is local");
        let up = here.join("..");
        assert!(local_directory(&up).is_some());
        assert!(local_directory(&here.join("no such directory")).is_none());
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
        assert!(local_directory(Path::new(&root)).is_some(), "the system drive is local");
        let verbatim = format!(r"\\?\{root}");
        assert_eq!(local_directory(Path::new(&verbatim)), local_directory(Path::new(&root)));
        assert!(!plain_name(OsStr::new("NUL.txt")) && !plain_name(OsStr::new("lpt1")));
        assert!(plain_name(OsStr::new("null")) && plain_name(OsStr::new("com10")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_followed_only_while_its_target_is_local() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink("real", dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink("loop", dir.path().join("loop")).unwrap();
        std::os::unix::fs::symlink("/no-such-directory-of-console", dir.path().join("gone"))
            .unwrap();
        let resolved = local_directory(&dir.path().join("link")).unwrap();
        assert!(resolved.ends_with("real"), "{resolved:?}");
        assert!(local_directory(&dir.path().join("loop")).is_none(), "a loop ends");
        assert!(local_directory(&dir.path().join("gone")).is_none());
    }
}
