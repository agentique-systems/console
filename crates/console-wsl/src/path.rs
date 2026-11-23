//! Explicit path translation between Windows and a WSL2 distribution (spec §11.3, F-044).
//!
//! The functions here are pure text transformations: they work the same on every host and never
//! touch a filesystem. They implement the *conventional* mapping that `wslpath` prints:
//!
//! - Windows → WSL2: `C:\src\app` → `<automount root>/c/src/app`; a `\\wsl.localhost\<distro>\…`
//!   or `\\wsl$\<distro>\…` path of the **same** distribution → its POSIX path.
//! - WSL2 → Windows: `<automount root>/<drive letter>/…` → the drive path; every other path →
//!   `\\wsl.localhost\<distro>\…`.
//!
//! **Translation never guesses** (spec §19 "path confusion causes wrong-file actions"). A path
//! with no exact form on the other side is an error:
//!
//! | Input | Result |
//! |---|---|
//! | relative, drive-relative (`C:foo`), or rooted without a drive (`\foo`) | [`PathError::Relative`] |
//! | `\\?\…`, `\\.\…`, `\??\…`, or a DOS device name (`NUL`, `COM1`, …) in a drive path | [`PathError::DevicePath`] |
//! | a UNC share that is not a WSL share | [`PathError::UncShare`] |
//! | a WSL share of another distribution | [`PathError::OtherDistro`] |
//! | a name with a character the other side cannot hold (`: * ? " < > \|`, `\`, controls) | [`PathError::InvalidCharacter`] |
//! | a name ending in `.` or a space (Win32 strips them, so it would name another file) | [`PathError::TrailingDotOrSpace`] |
//! | `..` in a POSIX path | [`PathError::ParentComponent`] |
//!
//! **`.` and `..`:** in a Windows path they are *normalised* the way Win32 does it, lexically
//! (`C:\a\..\b` is `C:\b`; `..` at the root stays at the root). In a POSIX path `.` is dropped,
//! but `..` is *refused*: `/a/link/..` depends on where the symlink points, which only the
//! distribution knows. The session host resolves such paths (`HostMessage::Translate`).
//!
//! **Trailing separators** are dropped from the result; the root of a drive is `/mnt/c` in one
//! direction and `C:\` in the other.
//!
//! The mapping does not know whether a drive is actually mounted in the distribution, or
//! whether the distribution's `fstab` mounts something else below the automount root. For a
//! path that must exist, the daemon asks the session host (spec §11.3: "the translation runs in
//! the session host"); these functions serve the cases with no host (fallback mode, a stopped
//! distribution) and check what an untrusted host reports.

use std::path::{Path, PathBuf};

use console_domain::{EnvPath, ExecEnv};

use crate::distro::{DistroNameError, same_distro, validate_distro_name};

/// Where a distribution mounts the Windows drives (spec §11.3 "the distro's configured
/// automount root").
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DistroMounts {
    /// Directory below which drive `C:` appears as `c`. `/mnt` unless `/etc/wsl.conf` sets
    /// `[automount] root`. `None` when the distribution does not mount Windows drives
    /// (`[automount] enabled = false`): then no drive path has a WSL2 form, and no POSIX path
    /// maps to a drive.
    pub automount_root: Option<String>,
}

impl DistroMounts {
    /// Mounts with a custom automount root, for example `/x` or `/x/` for
    /// `[automount] root = /x/`.
    #[must_use]
    pub fn with_root(root: impl Into<String>) -> Self {
        Self { automount_root: Some(root.into()) }
    }

    /// A distribution that does not mount Windows drives.
    #[must_use]
    pub const fn disabled() -> Self {
        Self { automount_root: None }
    }

    /// The components of the automount root, or `None` when drives are not mounted.
    fn root_components(&self) -> Result<Option<Vec<&str>>, PathError> {
        let Some(root) = self.automount_root.as_deref() else { return Ok(None) };
        match posix_components(root) {
            Ok(components) => Ok(Some(components)),
            Err(_) => Err(PathError::InvalidAutomountRoot { root: root.to_owned() }),
        }
    }
}

impl Default for DistroMounts {
    /// WSL's default: drives are mounted below `/mnt`.
    fn default() -> Self {
        Self::with_root("/mnt")
    }
}

/// Why a path could not be translated or resolved. Every variant means "there is no exact
/// answer", never "the best effort failed" (spec §11.3).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// The path is empty.
    #[error("the path is empty")]
    Empty,
    /// The path is not valid Unicode, so it has no text form in the other environment.
    #[error("the path is not valid Unicode")]
    NotUnicode,
    /// The path is not absolute: relative, drive-relative (`C:foo`), rooted without a drive
    /// (`\foo`), or a POSIX path that does not start with `/`.
    #[error("the path {path:?} is not absolute")]
    Relative {
        /// The refused path.
        path: String,
    },
    /// A Windows device path (`\\?\…`, `\\.\…`, `\??\…`) or a DOS device name in a drive path.
    #[error("the path {path:?} names a device, not a file")]
    DevicePath {
        /// The refused path.
        path: String,
    },
    /// A UNC path that does not point into a WSL distribution (a file share, or
    /// `\\wsl.localhost` without a distribution).
    #[error("the UNC path {path:?} does not point into a WSL distribution")]
    UncShare {
        /// The refused path.
        path: String,
    },
    /// A `\\wsl.localhost\<distro>\…` path of a different distribution.
    #[error("the path belongs to distribution {found:?}, not {expected:?}")]
    OtherDistro {
        /// The distribution the translation was asked for.
        expected: String,
        /// The distribution named in the path.
        found: String,
    },
    /// The distribution name is not one WSL would register.
    #[error(transparent)]
    Distro(#[from] DistroNameError),
    /// A name contains a character that the other environment cannot hold in a file name, or
    /// a NUL.
    #[error("the path contains {ch:?}, which has no form in the target environment")]
    InvalidCharacter {
        /// The offending character.
        ch: char,
    },
    /// A name ends in `.` or a space. Win32 strips those, so the Windows form would name a
    /// different file.
    #[error("the name {name:?} ends in a dot or a space, which Windows strips")]
    TrailingDotOrSpace {
        /// The offending path component.
        name: String,
    },
    /// A POSIX path contains `..`, which cannot be resolved without the distribution's
    /// filesystem (symbolic links).
    #[error("the POSIX path contains `..`, which only the distribution can resolve")]
    ParentComponent,
    /// The distribution does not mount Windows drives, so a drive path has no WSL2 form.
    #[error("the distribution does not mount Windows drives")]
    AutomountDisabled,
    /// [`DistroMounts::automount_root`] is not an absolute POSIX path.
    #[error("the automount root {root:?} is not an absolute POSIX path")]
    InvalidAutomountRoot {
        /// The refused root.
        root: String,
    },
    /// A path of one distribution was asked for in another. There is no direct form;
    /// translate through the host explicitly if that is what the user wants.
    #[error("a path of distribution {from:?} has no form in distribution {to:?}")]
    CrossDistro {
        /// Distribution the path belongs to.
        from: String,
        /// Distribution it was asked for.
        to: String,
    },
    /// The text is not a `file:` URI with an absolute path.
    #[error("not a file URI with an absolute path")]
    NotFileUri,
    /// The URI contains a `%` that is not followed by two hexadecimal digits.
    #[error("the URI contains an invalid percent escape")]
    BadPercentEncoding,
    /// The URI has a query (`?…`) or a fragment (`#…`). The caller decides what they mean and
    /// passes the URI without them.
    #[error("the URI has a query or a fragment")]
    UriQueryOrFragment,
    /// The URI names a host that is not known to be the session's own machine. Its path is a
    /// path on that other machine and is never resolved locally.
    #[error("the URI names another host: {host:?}")]
    ForeignHost {
        /// The host named in the URI.
        host: String,
    },
}

/// A parsed absolute Windows path, normalised the way Win32 normalises it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WindowsPath<'a> {
    /// `X:\a\b`.
    Drive {
        /// Upper-case drive letter.
        letter: char,
        /// Path components below the drive root.
        components: Vec<&'a str>,
    },
    /// `\\wsl.localhost\<distro>\a\b` or `\\wsl$\<distro>\a\b`.
    WslShare {
        /// Distribution name as written in the path (not yet validated).
        distro: &'a str,
        /// Path components below the distribution's root.
        components: Vec<&'a str>,
    },
}

impl WindowsPath<'_> {
    /// The canonical text of a drive path: `C:\` or `C:\a\b`.
    pub(crate) fn drive_text(letter: char, components: &[&str]) -> String {
        format!("{letter}:\\{}", components.join("\\"))
    }
}

fn is_windows_separator(ch: char) -> bool {
    ch == '\\' || ch == '/'
}

/// Characters that Win32 refuses in a file name (besides the separators and controls).
const WINDOWS_RESERVED: [char; 7] = ['<', '>', ':', '"', '|', '?', '*'];

/// Checks one path component against the rules both environments share for a name that can be
/// reached from Windows: none of `< > : " | ? *`, no `\`, no control character, and no
/// trailing dot or space.
fn check_shared_name(name: &str) -> Result<(), PathError> {
    if let Some(ch) =
        name.chars().find(|ch| ch.is_control() || *ch == '\\' || WINDOWS_RESERVED.contains(ch))
    {
        return Err(PathError::InvalidCharacter { ch });
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(PathError::TrailingDotOrSpace { name: name.to_owned() });
    }
    Ok(())
}

/// True for a name Win32 resolves to a device in a drive path, whatever its extension:
/// `NUL`, `con.txt`, `COM1`, ….
fn is_dos_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    const FIXED: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    if FIXED.iter().any(|device| stem.eq_ignore_ascii_case(device)) {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
        && bytes[3].is_ascii_digit()
        && bytes[3] != b'0'
}

/// Splits the part of a Windows path below its root into components, applying Win32's lexical
/// normalisation: empty components and `.` vanish, `..` removes the component before it and
/// stays at the root.
fn windows_components(rest: &str) -> Result<Vec<&str>, PathError> {
    let mut components = Vec::new();
    for part in rest.split(is_windows_separator) {
        match part {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            name => {
                check_shared_name(name)?;
                components.push(name);
            }
        }
    }
    Ok(components)
}

/// Parses an absolute Windows path. See the module documentation for what is refused.
pub(crate) fn parse_windows(text: &str) -> Result<WindowsPath<'_>, PathError> {
    if text.is_empty() {
        return Err(PathError::Empty);
    }
    if text.contains('\0') {
        return Err(PathError::InvalidCharacter { ch: '\0' });
    }
    let owned = || text.to_owned();
    let mut chars = text.chars();
    let first = chars.next();
    let second = chars.next();
    let third = chars.next();

    // `\??\C:\…`: the NT object-manager prefix.
    if text.starts_with("\\??\\") {
        return Err(PathError::DevicePath { path: owned() });
    }

    if let (Some(a), Some(b)) = (first, second)
        && is_windows_separator(a)
        && is_windows_separator(b)
    {
        // UNC: `\\server\share\…`. Both separators are one byte long.
        let mut parts = text[2..].splitn(3, is_windows_separator);
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        if server == "?" || server == "." {
            return Err(PathError::DevicePath { path: owned() });
        }
        let wsl_server =
            server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$");
        if !wsl_server || share.is_empty() {
            return Err(PathError::UncShare { path: owned() });
        }
        return Ok(WindowsPath::WslShare { distro: share, components: windows_components(rest)? });
    }

    if let (Some(letter), Some(':')) = (first, second)
        && letter.is_ascii_alphabetic()
    {
        return match third {
            Some(sep) if is_windows_separator(sep) => {
                // The letter, the colon, and the separator are one byte each.
                let components = windows_components(&text[3..])?;
                if components.iter().any(|name| is_dos_device_name(name)) {
                    return Err(PathError::DevicePath { path: owned() });
                }
                Ok(WindowsPath::Drive { letter: letter.to_ascii_uppercase(), components })
            }
            // `C:` and `C:foo` mean "the current directory of drive C".
            _ => Err(PathError::Relative { path: owned() }),
        };
    }

    Err(PathError::Relative { path: owned() })
}

/// Splits an absolute POSIX path into components. Repeated slashes and `.` vanish; `..` is
/// refused (module documentation).
fn posix_components(path: &str) -> Result<Vec<&str>, PathError> {
    if path.is_empty() {
        return Err(PathError::Empty);
    }
    if path.contains('\0') {
        return Err(PathError::InvalidCharacter { ch: '\0' });
    }
    if !path.starts_with('/') {
        return Err(PathError::Relative { path: path.to_owned() });
    }
    let mut components = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(PathError::ParentComponent),
            name => components.push(name),
        }
    }
    Ok(components)
}

/// True for the directory name of a mounted drive below the automount root: one lower-case
/// ASCII letter (`/mnt/c`). Linux names are case-sensitive, so `/mnt/C` is not a drive.
fn is_drive_component(name: &str) -> bool {
    matches!(name.as_bytes(), [letter] if letter.is_ascii_lowercase())
}

fn posix_text(components: &[&str]) -> String {
    if components.is_empty() { "/".to_owned() } else { format!("/{}", components.join("/")) }
}

/// Translates an absolute Windows path into the POSIX path that names the same file inside
/// `distro` (spec §11.3 "Windows → WSL2 uses the `/mnt/<drive>/…` mapping (or the distro's
/// configured automount root)").
///
/// `C:\src\app\f.txt` → `/mnt/c/src/app/f.txt`. A `\\wsl.localhost\<distro>\…` or
/// `\\wsl$\<distro>\…` path of the same distribution → its POSIX path. The Windows path is
/// parsed as text, so the function gives the same answer on every host. Everything without an
/// exact WSL2 form is an error; the module documentation lists the cases.
pub fn windows_to_wsl(
    path: &Path,
    distro: &str,
    mounts: &DistroMounts,
) -> Result<String, PathError> {
    validate_distro_name(distro)?;
    let text = path.to_str().ok_or(PathError::NotUnicode)?;
    match parse_windows(text)? {
        WindowsPath::Drive { letter, components } => {
            let root = mounts.root_components()?.ok_or(PathError::AutomountDisabled)?;
            let drive = letter.to_ascii_lowercase().to_string();
            let mut all = root;
            all.push(&drive);
            all.extend(components);
            Ok(posix_text(&all))
        }
        WindowsPath::WslShare { distro: found, components } => {
            validate_distro_name(found)?;
            if !same_distro(found, distro) {
                return Err(PathError::OtherDistro {
                    expected: distro.to_owned(),
                    found: found.to_owned(),
                });
            }
            Ok(posix_text(&components))
        }
    }
}

/// Translates an absolute POSIX path inside `distro` into the Windows path that names the same
/// file (spec §11.3 "WSL2 → Windows uses `\\wsl.localhost\<distro>\…`").
///
/// A path below a drive's automount directory (`/mnt/c/src`) becomes the drive path
/// (`C:\src`), as `wslpath -w` prints it. Every other path becomes
/// `\\wsl.localhost\<distro>\…`. Names that Windows cannot hold, and `..`, are errors; the
/// module documentation lists the cases.
pub fn wsl_to_windows(
    path: &str,
    distro: &str,
    mounts: &DistroMounts,
) -> Result<PathBuf, PathError> {
    validate_distro_name(distro)?;
    let components = posix_components(path)?;
    for name in &components {
        check_shared_name(name)?;
    }
    if let Some(root) = mounts.root_components()?
        && components.len() > root.len()
        && components[..root.len()] == root[..]
        && is_drive_component(components[root.len()])
    {
        let rest = &components[root.len() + 1..];
        if rest.iter().any(|name| is_dos_device_name(name)) {
            return Err(PathError::DevicePath { path: path.to_owned() });
        }
        let letter = components[root.len()].to_ascii_uppercase();
        return Ok(PathBuf::from(format!("{letter}:\\{}", rest.join("\\"))));
    }
    Ok(PathBuf::from(format!("\\\\wsl.localhost\\{distro}\\{}", components.join("\\"))))
}

/// Translates a path for use in `target` (spec §11.3: translation is explicit and happens at
/// user-visible boundaries only — opening a link, dropping a file, "open in new surface here",
/// applying a workspace root to a session in another environment).
///
/// The result is the path itself when it is already native to `target`. `mounts` describes the
/// one distribution involved. A path of one distribution has no form in another
/// ([`PathError::CrossDistro`]).
pub fn translate(
    path: &EnvPath,
    target: &ExecEnv,
    mounts: &DistroMounts,
) -> Result<EnvPath, PathError> {
    match (path, target) {
        (EnvPath::Host(_), ExecEnv::Host) => Ok(path.clone()),
        (EnvPath::Host(host), ExecEnv::Wsl { distro }) => {
            let path = windows_to_wsl(host, distro, mounts)?;
            Ok(EnvPath::Wsl { distro: distro.clone(), path })
        }
        (EnvPath::Wsl { distro, path }, ExecEnv::Host) => {
            wsl_to_windows(path, distro, mounts).map(EnvPath::Host)
        }
        (EnvPath::Wsl { distro: from, path }, ExecEnv::Wsl { distro: to }) => {
            if same_distro(from, to) {
                Ok(EnvPath::Wsl { distro: to.clone(), path: path.clone() })
            } else {
                Err(PathError::CrossDistro { from: from.clone(), to: to.clone() })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn to_wsl(path: &str) -> Result<String, PathError> {
        windows_to_wsl(Path::new(path), "Ubuntu", &DistroMounts::default())
    }

    fn to_windows(path: &str) -> Result<String, PathError> {
        wsl_to_windows(path, "Ubuntu", &DistroMounts::default())
            .map(|path| path.to_str().expect("built from a String").to_owned())
    }

    #[test]
    fn windows_to_wsl_table() {
        let table = [
            // Scenario O.
            ("C:\\src\\app\\file.txt", "/mnt/c/src/app/file.txt"),
            // Drive letters are lower-cased; the rest keeps its case.
            ("c:\\Src\\App", "/mnt/c/Src/App"),
            ("D:\\Data", "/mnt/d/Data"),
            ("z:\\x", "/mnt/z/x"),
            // The root of a drive.
            ("C:\\", "/mnt/c"),
            ("C:/", "/mnt/c"),
            // Forward slashes and mixed separators.
            ("C:/src/app", "/mnt/c/src/app"),
            ("C:\\src/app\\x", "/mnt/c/src/app/x"),
            // Spaces and Unicode.
            ("C:\\Program Files\\My App\\a b.txt", "/mnt/c/Program Files/My App/a b.txt"),
            ("C:\\Users\\Zoë\\文档\\résumé.txt", "/mnt/c/Users/Zoë/文档/résumé.txt"),
            // Characters that only a shell cares about are ordinary here.
            ("C:\\a'b\\$HOME\\`x`\\100%\\a;b&c", "/mnt/c/a'b/$HOME/`x`/100%/a;b&c"),
            // Trailing and repeated separators are dropped.
            ("C:\\src\\app\\", "/mnt/c/src/app"),
            ("C:\\src\\\\app\\\\", "/mnt/c/src/app"),
            // `.` and `..` are normalised lexically, as Win32 does.
            ("C:\\src\\.\\app", "/mnt/c/src/app"),
            ("C:\\src\\app\\..\\lib", "/mnt/c/src/lib"),
            ("C:\\..\\..\\src", "/mnt/c/src"),
            ("C:\\src\\..", "/mnt/c"),
            // WSL shares of the same distribution, both spellings, any case.
            ("\\\\wsl.localhost\\Ubuntu\\home\\u\\app", "/home/u/app"),
            ("\\\\wsl$\\Ubuntu\\home\\u\\app", "/home/u/app"),
            ("\\\\WSL.LOCALHOST\\ubuntu\\home\\u", "/home/u"),
            ("//wsl.localhost/Ubuntu/home/u", "/home/u"),
            ("\\\\wsl.localhost\\Ubuntu", "/"),
            ("\\\\wsl.localhost\\Ubuntu\\", "/"),
            ("\\\\wsl$\\Ubuntu\\mnt\\c\\src", "/mnt/c/src"),
            ("\\\\wsl.localhost\\Ubuntu\\home\\u\\..\\v", "/home/v"),
            // `..` is relative to the share and stops at its root, as in Win32: it never
            // reaches the server or another distribution's share.
            ("\\\\wsl.localhost\\Ubuntu\\..\\Debian\\x", "/Debian/x"),
            ("\\\\wsl$\\Ubuntu\\..\\..\\Debian\\x", "/Debian/x"),
            ("\\\\wsl.localhost\\Ubuntu\\home\\..\\..\\..\\etc\\passwd", "/etc/passwd"),
            ("\\\\wsl.localhost\\Ubuntu\\..", "/"),
            ("\\\\wsl.localhost\\Ubuntu\\.\\home\\.\\u", "/home/u"),
        ];
        for (windows, wsl) in table {
            assert_eq!(to_wsl(windows).as_deref(), Ok(wsl), "{windows}");
        }
    }

    #[test]
    fn windows_paths_without_a_wsl_form_are_errors() {
        let relative = ["src\\app", "file.txt", ".\\x", "..\\x", "C:", "C:file.txt", "\\src\\app"];
        for path in relative {
            assert_eq!(to_wsl(path), Err(PathError::Relative { path: path.into() }), "{path}");
        }
        // A POSIX path is not a Windows path.
        assert_eq!(to_wsl("/mnt/c/src"), Err(PathError::Relative { path: "/mnt/c/src".into() }));

        let devices = [
            "\\\\?\\C:\\src",
            "\\\\.\\COM1",
            "\\\\.\\pipe\\console",
            "\\\\?\\UNC\\wsl.localhost\\Ubuntu\\home",
            "\\??\\C:\\src",
            "//?/C:/src",
            "C:\\src\\NUL",
            "C:\\src\\con.txt",
            "C:\\COM1\\x",
            "c:\\lpt9",
            "C:\\aux",
        ];
        for path in devices {
            assert_eq!(to_wsl(path), Err(PathError::DevicePath { path: path.into() }), "{path}");
        }
        // Names that merely resemble device names are files.
        assert_eq!(
            to_wsl("C:\\console\\COM10\\nullable").as_deref(),
            Ok("/mnt/c/console/COM10/nullable")
        );

        let shares = [
            "\\\\server\\share\\file.txt",
            "\\\\server\\share",
            "\\\\server",
            "\\\\192.168.1.10\\c$\\x",
            "\\\\wsl.localhost",
            "\\\\wsl.localhost\\",
            "\\\\wsl$",
            "\\\\\\x",
        ];
        for path in shares {
            assert_eq!(to_wsl(path), Err(PathError::UncShare { path: path.into() }), "{path}");
        }

        // The share name decides the distribution; `..` after it cannot change it.
        for path in [
            "\\\\wsl.localhost\\Debian\\home\\u",
            "\\\\wsl$\\Debian\\home\\u",
            "\\\\wsl.localhost\\Debian\\..\\Ubuntu\\home\\u",
            "\\\\wsl$\\Debian\\..\\..\\wsl$\\Ubuntu\\x",
        ] {
            assert_eq!(
                to_wsl(path),
                Err(PathError::OtherDistro { expected: "Ubuntu".into(), found: "Debian".into() }),
                "{path}"
            );
        }
        assert_eq!(
            to_wsl("\\\\wsl.localhost\\Deb ian\\home"),
            Err(PathError::Distro(DistroNameError::InvalidCharacter { ch: ' ' }))
        );

        assert_eq!(to_wsl(""), Err(PathError::Empty));
        let bad_characters = [
            ("C:\\src\\a:b", ':'),
            ("C:\\src\\file.txt:stream", ':'),
            ("C:\\src\\a*b", '*'),
            ("C:\\src\\a?b", '?'),
            ("C:\\src\\a\"b", '"'),
            ("C:\\src\\a<b", '<'),
            ("C:\\src\\a>b", '>'),
            ("C:\\src\\a|b", '|'),
            ("C:\\src\\a\nb", '\n'),
            ("C:\\src\\a\u{1b}b", '\u{1b}'),
            ("C:\\src\\a\0b", '\0'),
        ];
        for (path, ch) in bad_characters {
            assert_eq!(to_wsl(path), Err(PathError::InvalidCharacter { ch }), "{path:?}");
        }
        for (path, name) in [("C:\\src\\app.\\x", "app."), ("C:\\src\\app \\x", "app ")] {
            assert_eq!(
                to_wsl(path),
                Err(PathError::TrailingDotOrSpace { name: name.into() }),
                "{path:?}"
            );
        }
    }

    #[test]
    fn wsl_to_windows_table() {
        let table = [
            // Below the automount root: the drive path.
            ("/mnt/c/src/app/file.txt", "C:\\src\\app\\file.txt"),
            ("/mnt/c", "C:\\"),
            ("/mnt/c/", "C:\\"),
            ("/mnt/d/Data/x", "D:\\Data\\x"),
            ("/mnt/c/Program Files/a b.txt", "C:\\Program Files\\a b.txt"),
            ("/mnt/c/Users/Zoë/文档", "C:\\Users\\Zoë\\文档"),
            // Outside the automount root: the distribution's share. Scenario O, last sentence.
            ("/home/u/app/file.txt", "\\\\wsl.localhost\\Ubuntu\\home\\u\\app\\file.txt"),
            ("/", "\\\\wsl.localhost\\Ubuntu\\"),
            ("/home/u/", "\\\\wsl.localhost\\Ubuntu\\home\\u"),
            ("/home/Zoë/résumé.txt", "\\\\wsl.localhost\\Ubuntu\\home\\Zoë\\résumé.txt"),
            ("/home/u/a b/$x/it's", "\\\\wsl.localhost\\Ubuntu\\home\\u\\a b\\$x\\it's"),
            // The automount root itself, and names below it that are not drives.
            ("/mnt", "\\\\wsl.localhost\\Ubuntu\\mnt"),
            ("/mnt/wsl/x", "\\\\wsl.localhost\\Ubuntu\\mnt\\wsl\\x"),
            ("/mnt/wslg", "\\\\wsl.localhost\\Ubuntu\\mnt\\wslg"),
            ("/mnt/C/src", "\\\\wsl.localhost\\Ubuntu\\mnt\\C\\src"),
            ("/mnt/cc/src", "\\\\wsl.localhost\\Ubuntu\\mnt\\cc\\src"),
            ("/mnt/1/src", "\\\\wsl.localhost\\Ubuntu\\mnt\\1\\src"),
            ("/home/mnt/c/x", "\\\\wsl.localhost\\Ubuntu\\home\\mnt\\c\\x"),
            // Repeated slashes and `.` are dropped.
            ("//home//u/./app/.", "\\\\wsl.localhost\\Ubuntu\\home\\u\\app"),
            ("/mnt//c/./src", "C:\\src"),
            // A device name is only special in a drive path.
            ("/home/u/nul", "\\\\wsl.localhost\\Ubuntu\\home\\u\\nul"),
        ];
        for (wsl, windows) in table {
            assert_eq!(to_windows(wsl).as_deref(), Ok(windows), "{wsl}");
        }
    }

    #[test]
    fn posix_paths_without_a_windows_form_are_errors() {
        for path in ["home/u", "./x", "~", "~/src", "C:\\src"] {
            assert_eq!(to_windows(path), Err(PathError::Relative { path: path.into() }), "{path}");
        }
        assert_eq!(to_windows(""), Err(PathError::Empty));
        for path in ["/home/u/../v", "/..", "/mnt/c/..", "/home/link/../x"] {
            assert_eq!(to_windows(path), Err(PathError::ParentComponent), "{path}");
        }
        let bad_characters = [
            ("/home/u/a\\b", '\\'),
            ("/home/u/a:b", ':'),
            ("/home/u/a*b", '*'),
            ("/home/u/a?b", '?'),
            ("/home/u/a\"b", '"'),
            ("/home/u/a<b", '<'),
            ("/home/u/a>b", '>'),
            ("/home/u/a|b", '|'),
            ("/home/u/a\nb", '\n'),
            ("/home/u/a\tb", '\t'),
            ("/home/u/a\0b", '\0'),
            ("/mnt/c/a:b", ':'),
        ];
        for (path, ch) in bad_characters {
            assert_eq!(to_windows(path), Err(PathError::InvalidCharacter { ch }), "{path:?}");
        }
        for (path, name) in [("/home/u/app./x", "app."), ("/mnt/c/x ", "x "), ("/home/...", "...")]
        {
            assert_eq!(
                to_windows(path),
                Err(PathError::TrailingDotOrSpace { name: name.into() }),
                "{path:?}"
            );
        }
        for path in ["/mnt/c/src/NUL", "/mnt/c/con.txt", "/mnt/d/COM3/x"] {
            assert_eq!(
                to_windows(path),
                Err(PathError::DevicePath { path: path.into() }),
                "{path}"
            );
        }
    }

    #[test]
    fn a_custom_automount_root_is_honoured() {
        for root in ["/x", "/x/", "//x//"] {
            let mounts = DistroMounts::with_root(root);
            assert_eq!(
                windows_to_wsl(Path::new("C:\\src\\app"), "Ubuntu", &mounts).as_deref(),
                Ok("/x/c/src/app"),
                "{root}"
            );
            assert_eq!(
                wsl_to_windows("/x/c/src/app", "Ubuntu", &mounts),
                Ok(PathBuf::from("C:\\src\\app")),
                "{root}"
            );
            // `/mnt/c` is an ordinary directory of this distribution.
            assert_eq!(
                wsl_to_windows("/mnt/c/src", "Ubuntu", &mounts),
                Ok(PathBuf::from("\\\\wsl.localhost\\Ubuntu\\mnt\\c\\src")),
                "{root}"
            );
        }

        let nested = DistroMounts::with_root("/windows/drives");
        assert_eq!(
            windows_to_wsl(Path::new("D:\\"), "Ubuntu", &nested).as_deref(),
            Ok("/windows/drives/d")
        );
        assert_eq!(wsl_to_windows("/windows/drives/d/x", "Ubuntu", &nested), Ok("D:\\x".into()));

        // `[automount] root = /` puts the drives at `/c`, `/d`, ….
        let at_root = DistroMounts::with_root("/");
        assert_eq!(
            windows_to_wsl(Path::new("C:\\src"), "Ubuntu", &at_root).as_deref(),
            Ok("/c/src")
        );
        assert_eq!(wsl_to_windows("/c/src", "Ubuntu", &at_root), Ok("C:\\src".into()));
        assert_eq!(
            wsl_to_windows("/home/u", "Ubuntu", &at_root),
            Ok("\\\\wsl.localhost\\Ubuntu\\home\\u".into())
        );
    }

    #[test]
    fn a_distribution_without_automount_has_no_drive_paths() {
        let mounts = DistroMounts::disabled();
        assert_eq!(
            windows_to_wsl(Path::new("C:\\src"), "Ubuntu", &mounts),
            Err(PathError::AutomountDisabled)
        );
        assert_eq!(
            wsl_to_windows("/mnt/c/src", "Ubuntu", &mounts),
            Ok("\\\\wsl.localhost\\Ubuntu\\mnt\\c\\src".into())
        );
        // Its own share still translates.
        assert_eq!(
            windows_to_wsl(Path::new("\\\\wsl$\\Ubuntu\\home"), "Ubuntu", &mounts).as_deref(),
            Ok("/home")
        );
    }

    #[test]
    fn an_invalid_automount_root_is_an_error_not_a_guess() {
        for root in ["mnt", "", "/mnt/../x"] {
            let mounts = DistroMounts::with_root(root);
            let expected = Err(PathError::InvalidAutomountRoot { root: root.into() });
            assert_eq!(windows_to_wsl(Path::new("C:\\src"), "Ubuntu", &mounts), expected, "{root}");
            assert_eq!(
                wsl_to_windows("/mnt/c", "Ubuntu", &mounts).map(|_| String::new()),
                expected,
                "{root}"
            );
        }
    }

    #[test]
    fn the_distribution_name_is_validated_in_both_directions() {
        let mounts = DistroMounts::default();
        for name in ["", "Ubuntu\\..\\..\\C$", "a b", "..", "x\ny"] {
            assert!(
                matches!(
                    windows_to_wsl(Path::new("C:\\src"), name, &mounts),
                    Err(PathError::Distro(_))
                ),
                "{name:?}"
            );
            assert!(
                matches!(wsl_to_windows("/home", name, &mounts), Err(PathError::Distro(_))),
                "{name:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_unicode_is_refused() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(OsStr::from_bytes(b"C:\\src\\\xff"));
        assert_eq!(
            windows_to_wsl(path, "Ubuntu", &DistroMounts::default()),
            Err(PathError::NotUnicode)
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_path_that_is_not_unicode_is_refused() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        // An unpaired surrogate.
        let wide: Vec<u16> = "C:\\src\\".encode_utf16().chain([0xD800]).collect();
        let path = PathBuf::from(OsString::from_wide(&wide));
        assert_eq!(
            windows_to_wsl(&path, "Ubuntu", &DistroMounts::default()),
            Err(PathError::NotUnicode)
        );
    }

    #[test]
    fn translate_is_the_identity_for_native_paths() {
        let mounts = DistroMounts::default();
        let host = EnvPath::Host(PathBuf::from("C:\\src\\app"));
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u/../x y".into() };
        let ubuntu = ExecEnv::Wsl { distro: "Ubuntu".into() };
        assert_eq!(translate(&host, &ExecEnv::Host, &mounts), Ok(host.clone()));
        // Native paths are returned untouched, even ones translation would refuse.
        assert_eq!(translate(&wsl, &ubuntu, &mounts), Ok(wsl.clone()));
        let relative = EnvPath::Host(PathBuf::from("relative"));
        assert_eq!(translate(&relative, &ExecEnv::Host, &mounts), Ok(relative.clone()));
    }

    #[test]
    fn translate_crosses_between_host_and_distribution() {
        let mounts = DistroMounts::default();
        let ubuntu = ExecEnv::Wsl { distro: "Ubuntu".into() };
        // Scenario O: a file dragged from Explorer onto a WSL2 surface.
        let dropped = EnvPath::Host(PathBuf::from("C:\\src\\app\\file.txt"));
        assert_eq!(
            translate(&dropped, &ubuntu, &mounts),
            Ok(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c/src/app/file.txt".into() })
        );
        // Scenario O: a `file://` link printed in the WSL2 surface opens at `\\wsl.localhost\…`.
        let link = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u/notes.md".into() };
        assert_eq!(
            translate(&link, &ExecEnv::Host, &mounts),
            Ok(EnvPath::Host(PathBuf::from("\\\\wsl.localhost\\Ubuntu\\home\\u\\notes.md")))
        );
        // Errors pass through: nothing is guessed.
        let share = EnvPath::Host(PathBuf::from("\\\\server\\share\\x"));
        assert_eq!(
            translate(&share, &ubuntu, &mounts),
            Err(PathError::UncShare { path: "\\\\server\\share\\x".into() })
        );
    }

    #[test]
    fn translate_refuses_to_move_a_path_between_distributions() {
        let mounts = DistroMounts::default();
        let path = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c/src".into() };
        assert_eq!(
            translate(&path, &ExecEnv::Wsl { distro: "Debian".into() }, &mounts),
            Err(PathError::CrossDistro { from: "Ubuntu".into(), to: "Debian".into() })
        );
        // The same distribution under another spelling is still the same distribution.
        assert_eq!(
            translate(&path, &ExecEnv::Wsl { distro: "ubuntu".into() }, &mounts),
            Ok(EnvPath::Wsl { distro: "ubuntu".into(), path: "/mnt/c/src".into() })
        );
    }

    /// A file name valid on both sides: no reserved character, no trailing dot or space, not
    /// `.`/`..`, and not a DOS device name.
    fn shared_name() -> impl Strategy<Value = String> {
        "[a-zA-Z0-9 _.$'`%&;()\\[\\]{}+=,~!@#^\u{e9}\u{6587}\u{1F600}-]{1,12}"
            .prop_filter("a name both environments can hold", |name| {
                check_shared_name(name).is_ok() && !is_dos_device_name(name)
            })
    }

    /// A Windows path as a user or a program may write it, plus its normal form.
    fn windows_drive_path() -> impl Strategy<Value = (String, String)> {
        (
            proptest::char::range('a', 'z'),
            any::<bool>(),
            proptest::collection::vec((shared_name(), "[\\\\/]{1,2}"), 0..6),
            any::<bool>(),
        )
            .prop_map(|(letter, upper, parts, trailing)| {
                let written_letter = if upper { letter.to_ascii_uppercase() } else { letter };
                let mut written = format!("{written_letter}:\\");
                let mut names = Vec::new();
                for (index, (name, separator)) in parts.iter().enumerate() {
                    written.push_str(name);
                    if index + 1 < parts.len() || trailing {
                        written.push_str(separator);
                    }
                    names.push(name.as_str());
                }
                let normal = WindowsPath::drive_text(letter.to_ascii_uppercase(), &names);
                (written, normal)
            })
    }

    /// An absolute POSIX path in normal form, as a list of names.
    fn posix_names() -> impl Strategy<Value = Vec<String>> {
        proptest::collection::vec(shared_name(), 0..6)
    }

    proptest! {
        /// Required test 2: Windows drive path → WSL2 → Windows gives the normal form back.
        #[test]
        fn windows_drive_paths_round_trip((written, normal) in windows_drive_path()) {
            let mounts = DistroMounts::default();
            let wsl = windows_to_wsl(Path::new(&written), "Ubuntu", &mounts).unwrap();
            prop_assert!(wsl.starts_with("/mnt/"));
            let back = wsl_to_windows(&wsl, "Ubuntu", &mounts).unwrap();
            prop_assert_eq!(back.to_str().unwrap(), normal.as_str());
            // The normal form is a fixed point.
            let again = windows_to_wsl(Path::new(&normal), "Ubuntu", &mounts).unwrap();
            prop_assert_eq!(again, wsl);
        }

        /// Required test 2, inverse: distribution path → Windows → distribution.
        #[test]
        fn distro_paths_round_trip(names in posix_names(), root in "(/mnt|/x|/|/a/b)") {
            let mounts = DistroMounts::with_root(root);
            let path = format!("/{}", names.join("/"));
            let windows = wsl_to_windows(&path, "Ubuntu", &mounts).unwrap();
            let back = windows_to_wsl(&windows, "Ubuntu", &mounts).unwrap();
            prop_assert_eq!(back, path);
        }

        /// Paths below the automount root go through the drive form and come back.
        #[test]
        fn automount_paths_round_trip(letter in proptest::char::range('a', 'z'), names in posix_names()) {
            let mounts = DistroMounts::default();
            let mut path = format!("/mnt/{letter}");
            for name in &names {
                path.push('/');
                path.push_str(name);
            }
            let windows = wsl_to_windows(&path, "Ubuntu", &mounts).unwrap();
            let text = windows.to_str().unwrap();
            let drive = format!("{}:\\", letter.to_ascii_uppercase());
            prop_assert!(text.starts_with(&drive));
            prop_assert_eq!(windows_to_wsl(&windows, "Ubuntu", &mounts).unwrap(), path);
        }

        /// Arbitrary text never panics, and a success is always an absolute path of the
        /// right kind.
        #[test]
        fn arbitrary_text_is_translated_or_refused(text in "\\PC{0,40}", distro in "[a-zA-Z0-9._-]{1,8}") {
            let mounts = DistroMounts::default();
            if let Ok(wsl) = windows_to_wsl(Path::new(&text), &distro, &mounts) {
                prop_assert!(wsl.starts_with('/'));
                prop_assert!(!wsl.contains('\\'));
            }
            if let Ok(windows) = wsl_to_windows(&text, &distro, &mounts) {
                let windows = windows.to_str().unwrap().to_owned();
                prop_assert!(!windows.contains('/'));
                let share = format!("\\\\wsl.localhost\\{distro}\\");
                let drive = windows.as_bytes().get(1) == Some(&b':');
                prop_assert!(drive || windows.starts_with(&share), "{}", windows);
            }
        }
    }

    /// Spec §11.3, §13.4 Scenario O: a dropped Windows path, translated for the surface and
    /// quoted for its shell.
    #[test]
    fn scenario_o_end_to_end_from_one_dropped_file() {
        use std::path::PathBuf;

        use console_domain::quote::{ShellQuoting, quote_for_shell};
        use console_domain::{EnvPath, ExecEnv};

        let quote = |path: &str, shell| quote_for_shell(path, shell).unwrap();

        // The workspace root is `C:\src\app`; Explorer hands over a Windows path.
        let dropped = EnvPath::Host(PathBuf::from("C:\\src\\app\\file.txt"));
        let mounts = DistroMounts::default();

        let EnvPath::Host(for_powershell) = translate(&dropped, &ExecEnv::Host, &mounts).unwrap()
        else {
            panic!("a host path stays a host path");
        };
        assert_eq!(
            quote(for_powershell.to_str().unwrap(), ShellQuoting::PowerShell),
            "'C:\\src\\app\\file.txt'"
        );

        let bash = ExecEnv::Wsl { distro: "Ubuntu".into() };
        let EnvPath::Wsl { path: for_bash, .. } = translate(&dropped, &bash, &mounts).unwrap()
        else {
            panic!("a WSL2 surface receives a WSL2 path");
        };
        assert_eq!(quote(&for_bash, ShellQuoting::Posix), "'/mnt/c/src/app/file.txt'");
    }
}
