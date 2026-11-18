//! Per-platform config, data, log, and runtime locations (spec §10.1 "Platform locations").
//!
//! | | Windows | macOS | Linux |
//! |---|---|---|---|
//! | Config | `%APPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_CONFIG_HOME/console/` |
//! | Data | `%LOCALAPPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_DATA_HOME/console/` |
//! | Logs | `%LOCALAPPDATA%\Console\logs\` | `~/Library/Logs/Console/` | `$XDG_STATE_HOME/console/` |
//! | Runtime | named objects | `$TMPDIR/console/` | `$XDG_RUNTIME_DIR/console/` |
//!
//! The stable channel uses the names above for config, data, and logs. Every other channel uses
//! a sibling directory (`Console-<channel>` / `console-<channel>`), so a preview, dev, or test
//! build never touches the data of an installed Console (spec §11.4 "Debugging").
//!
//! The runtime directory follows ADR-019 and is the one `console_platform::ipc` uses: **one**
//! directory for all channels, with the channel in the file name (`<channel>.sock`,
//! `<channel>.lock`). It is never under a world-writable parent, and an existing directory with
//! another owner or mode is refused, never repaired.
//!
//! The three `resolve_*` functions are pure functions of their arguments. They are compiled and
//! tested on every host, and they always build paths with the separator of the platform they
//! describe.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use console_protocol::Channel;

#[cfg(windows)]
pub(crate) mod win;

/// The directories Console uses for one release channel (spec §10.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// User configuration.
    pub config: PathBuf,
    /// Metadata DB, content chunks, and assets.
    pub data: PathBuf,
    /// Bounded diagnostics logs.
    pub logs: PathBuf,
    /// Sockets and lock files. `None` on Windows, where named kernel objects are used instead
    /// (spec §6.5, §6.7).
    pub runtime: Option<PathBuf>,
}

/// Why the directories could not be resolved or created.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DirsError {
    /// A required environment variable is unset, empty, or not an absolute path.
    #[error("cannot locate the Console directories: {0} is not set to an absolute path")]
    MissingEnv(&'static str),
    /// A directory could not be created.
    #[error("cannot create directory {path}: {source}")]
    Create {
        /// The directory.
        path: PathBuf,
        /// The OS error.
        #[source]
        source: io::Error,
    },
    /// A directory exists or was created, but could not be restricted to the current user.
    #[error("cannot restrict {path} to the current user: {source}")]
    Permissions {
        /// The directory.
        path: PathBuf,
        /// The OS error.
        #[source]
        source: io::Error,
    },
    /// The path exists but is not a directory owned by the current user.
    #[error("{path} is not a directory owned by the current user")]
    NotOwned {
        /// The offending path.
        path: PathBuf,
    },
    /// The runtime directory, or its parent, is not private to the current user (ADR-019). It
    /// is refused, not repaired: what was put into it while it was open to others cannot be
    /// trusted afterwards.
    #[error("{path} is not a private directory of the current user; refusing to use it")]
    InsecureRuntimeDir {
        /// The directory that failed the check.
        path: PathBuf,
    },
}

/// An environment lookup: variable name to value, `None` when unset.
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

impl Dirs {
    /// Resolves the directories of `channel` for the current user on this platform
    /// (spec §10.1), from the process environment. Nothing is created.
    pub fn for_channel(channel: &Channel) -> Result<Dirs, DirsError> {
        let env = |name: &str| std::env::var_os(name);
        #[cfg(windows)]
        {
            resolve_windows(&env, channel)
        }
        #[cfg(target_os = "macos")]
        {
            resolve_macos(&env, channel)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            // The directory logind creates, for processes that lost `XDG_RUNTIME_DIR`.
            let logind =
                PathBuf::from(format!("/run/user/{}", rustix::process::geteuid().as_raw()));
            resolve_linux(&env, logind.is_dir().then_some(logind.as_path()), channel)
        }
    }

    /// Places everything under one root: `<root>/console[-<channel>]/{config,data,logs}` and,
    /// for all channels together, `<root>/run`.
    ///
    /// For tests and `--data-dir` style overrides. `runtime` is `None` on Windows, as in
    /// [`Dirs::for_channel`].
    #[must_use]
    pub fn under_root(root: &Path, channel: &Channel) -> Dirs {
        let base = root.join(app_dir_name(channel, "console"));
        Dirs {
            config: base.join("config"),
            data: base.join("data"),
            logs: base.join("logs"),
            runtime: if cfg!(windows) { None } else { Some(root.join("run")) },
        }
    }

    /// The per-user directory below which the shell-integration files of integration version
    /// `version` are written: `<data>/integration/<version>` (spec §5.4 "Injection", ADR-102
    /// decision 5: "written to a versioned per-user directory").
    ///
    /// One directory level per version means that an update never rewrites a script that a
    /// running shell may still read (spec §6.7): a new version writes next to the old one.
    /// The directory is below [`data`](Self::data), so it is private to the user once it is
    /// created, and separate for every release channel.
    ///
    /// `version` becomes exactly one path component and can never leave the directory: every
    /// character other than an ASCII letter, a digit, `.`, `-`, or `_` is replaced by `_`,
    /// and a name without a letter or digit (empty, `.`, `..`) becomes `_`.
    ///
    /// Nothing is created here: whoever writes the files creates the directory, private to
    /// the user (`console_platform::fs::create_private_dir_all`).
    #[must_use]
    pub fn integration_dir(&self, version: &str) -> PathBuf {
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
        let mut component: String =
            version.chars().map(|c| if plain(c) { c } else { '_' }).collect();
        if !component.chars().any(|c| c.is_ascii_alphanumeric()) {
            component = "_".to_owned();
        }
        self.data.join("integration").join(component)
    }

    /// Creates the directories, restricted to the current user (spec §10.1 "User-only
    /// permissions"): mode `0700` on Linux and macOS; on Windows a protected DACL that is owned
    /// by and grants access only to the user.
    ///
    /// Existing config, data, and log directories are kept, and their permissions are
    /// tightened when they are wider; one owned by somebody else is an error.
    ///
    /// The runtime directory is stricter (ADR-019): it is created `0700` when missing, but an
    /// existing one with another owner or mode, or under a parent that others can write, is
    /// refused with [`DirsError::InsecureRuntimeDir`] and left untouched.
    pub fn create_all(&self) -> Result<(), DirsError> {
        for dir in [&self.config, &self.data, &self.logs] {
            create_private_dir(dir)?;
        }
        if let Some(runtime) = &self.runtime {
            ensure_private_runtime_dir(runtime)?;
        }
        Ok(())
    }
}

/// `Console` for the stable channel, `Console-<channel>` for every other one.
fn app_dir_name(channel: &Channel, stable_name: &str) -> String {
    if *channel == Channel::stable() {
        stable_name.to_owned()
    } else {
        format!("{stable_name}-{channel}")
    }
}

/// Appends `parts` to `base` with exactly one `sep` between components, whatever the host is.
fn join(base: &OsStr, sep: char, parts: &[&str]) -> PathBuf {
    let mut path = base.to_os_string();
    for part in parts {
        let ends_with_sep = match path.as_encoded_bytes().last() {
            Some(b'/') => true,
            Some(b'\\') => sep == '\\',
            _ => false,
        };
        if !ends_with_sep {
            path.push(sep.encode_utf8(&mut [0; 4]));
        }
        path.push(part);
    }
    PathBuf::from(path)
}

/// Whether `value` is an absolute path in POSIX syntax.
fn is_absolute_posix(value: &OsStr) -> bool {
    value.as_encoded_bytes().first() == Some(&b'/')
}

/// Whether `value` is an absolute path in Windows syntax: `X:\…` or a UNC / verbatim path.
fn is_absolute_windows(value: &OsStr) -> bool {
    let is_sep = |byte: u8| byte == b'\\' || byte == b'/';
    match value.as_encoded_bytes() {
        [first, second, ..] if is_sep(*first) && is_sep(*second) => true,
        [drive, b':', sep, ..] => drive.is_ascii_alphabetic() && is_sep(*sep),
        _ => false,
    }
}

/// Looks `name` up and keeps the value only when it is an absolute path. An empty or relative
/// value counts as unset (XDG Base Directory Specification: "If an implementation encounters a
/// relative path in any of these variables it should consider the path invalid and ignore it").
fn absolute(env: EnvLookup<'_>, name: &str, is_absolute: fn(&OsStr) -> bool) -> Option<OsString> {
    env(name).filter(|value| is_absolute(value))
}

/// Windows locations (spec §10.1): config in `%APPDATA%\Console`, data in
/// `%LOCALAPPDATA%\Console`, logs in `%LOCALAPPDATA%\Console\logs`, no runtime directory.
///
/// When `APPDATA` / `LOCALAPPDATA` are unset, the standard profile locations under
/// `%USERPROFILE%` are used.
pub fn resolve_windows(env: EnvLookup<'_>, channel: &Channel) -> Result<Dirs, DirsError> {
    let known_folder = |name: &'static str, profile_relative: &[&str]| {
        absolute(env, name, is_absolute_windows)
            .map(PathBuf::from)
            .or_else(|| {
                absolute(env, "USERPROFILE", is_absolute_windows)
                    .map(|profile| join(&profile, '\\', profile_relative))
            })
            .ok_or(DirsError::MissingEnv(name))
    };
    let roaming = known_folder("APPDATA", &["AppData", "Roaming"])?;
    let local = known_folder("LOCALAPPDATA", &["AppData", "Local"])?;
    let app = app_dir_name(channel, "Console");
    let data = join(local.as_os_str(), '\\', &[&app]);
    Ok(Dirs {
        config: join(roaming.as_os_str(), '\\', &[&app]),
        logs: join(data.as_os_str(), '\\', &["logs"]),
        data,
        runtime: None,
    })
}

/// macOS locations (spec §10.1, ADR-019): config and data in
/// `~/Library/Application Support/Console`, logs in `~/Library/Logs/Console`, and the runtime
/// directory `$TMPDIR/console`. `TMPDIR` is the per-user temporary directory that launchd
/// exports; it is shared by all channels.
pub fn resolve_macos(env: EnvLookup<'_>, channel: &Channel) -> Result<Dirs, DirsError> {
    let home = absolute(env, "HOME", is_absolute_posix).ok_or(DirsError::MissingEnv("HOME"))?;
    let tmp = absolute(env, "TMPDIR", is_absolute_posix).ok_or(DirsError::MissingEnv("TMPDIR"))?;
    let app = app_dir_name(channel, "Console");
    let data = join(&home, '/', &["Library", "Application Support", &app]);
    Ok(Dirs {
        config: data.clone(),
        logs: join(&home, '/', &["Library", "Logs", &app]),
        runtime: Some(join(&tmp, '/', &["console"])),
        data,
    })
}

/// Linux (XDG) locations (spec §10.1): `$XDG_CONFIG_HOME/console`, `$XDG_DATA_HOME/console`,
/// and `$XDG_STATE_HOME/console` for logs. Unset, empty, or relative variables fall back to the
/// XDG defaults `~/.config`, `~/.local/share`, and `~/.local/state`.
///
/// The runtime directory (ADR-019) is shared by all channels: `$XDG_RUNTIME_DIR/console`;
/// without that variable `<logind_dir>/console`, where `logind_dir` is `/run/user/<uid>` if
/// that directory exists (the caller checks, which keeps this function pure); otherwise
/// `$XDG_STATE_HOME/console/run`.
pub fn resolve_linux(
    env: EnvLookup<'_>,
    logind_dir: Option<&Path>,
    channel: &Channel,
) -> Result<Dirs, DirsError> {
    let home = absolute(env, "HOME", is_absolute_posix);
    let base = |name: &'static str, home_relative: &[&str]| {
        absolute(env, name, is_absolute_posix)
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| join(home, '/', home_relative)))
            .ok_or(DirsError::MissingEnv("HOME"))
    };
    let app = app_dir_name(channel, "console");
    let state = base("XDG_STATE_HOME", &[".local", "state"])?;
    let runtime = match (absolute(env, "XDG_RUNTIME_DIR", is_absolute_posix), logind_dir) {
        (Some(runtime), _) => join(&runtime, '/', &["console"]),
        (None, Some(logind)) => join(logind.as_os_str(), '/', &["console"]),
        (None, None) => join(state.as_os_str(), '/', &["console", "run"]),
    };
    Ok(Dirs {
        config: join(base("XDG_CONFIG_HOME", &[".config"])?.as_os_str(), '/', &[&app]),
        data: join(base("XDG_DATA_HOME", &[".local", "share"])?.as_os_str(), '/', &[&app]),
        logs: join(state.as_os_str(), '/', &[&app]),
        runtime: Some(runtime),
    })
}

/// Creates the runtime directory `0700` when it is missing, then verifies it as
/// `console_platform::ipc` does (ADR-019): a real directory, not a symlink, owned by the
/// current user, mode exactly `0700`, under a parent that is owned by the user or root and not
/// writable by group or others. Anything else is refused and left as it is.
#[cfg(unix)]
pub(crate) fn ensure_private_runtime_dir(dir: &Path) -> Result<(), DirsError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let insecure = |path: &Path| DirsError::InsecureRuntimeDir { path: path.to_owned() };
    let read = |path: &Path, source| DirsError::Permissions { path: path.to_owned(), source };

    if let Err(source) = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        // Something that is not a directory may be in the way: let the check name it.
        if std::fs::symlink_metadata(dir).is_err() {
            return Err(DirsError::Create { path: dir.to_owned(), source });
        }
    }
    let uid = rustix::process::geteuid().as_raw();
    // `symlink_metadata` does not follow a symlink at `dir`.
    let metadata = std::fs::symlink_metadata(dir).map_err(|source| read(dir, source))?;
    if !metadata.file_type().is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(insecure(dir));
    }
    let parent = dir.parent().ok_or_else(|| insecure(dir))?;
    // The parent may be reached through system symlinks (`/var` on macOS).
    let metadata = std::fs::metadata(parent).map_err(|source| read(parent, source))?;
    let trusted_owner = metadata.uid() == uid || metadata.uid() == 0;
    if !metadata.is_dir() || !trusted_owner || metadata.mode() & 0o022 != 0 {
        return Err(insecure(parent));
    }
    Ok(())
}

/// Windows has no runtime directory (named objects). A caller that sets one anyway gets an
/// ordinary private directory.
#[cfg(windows)]
pub(crate) fn ensure_private_runtime_dir(dir: &Path) -> Result<(), DirsError> {
    win::create_private_dir(dir)
}

/// Creates `path` (and missing parents) so that only the current user can access it.
#[cfg(unix)]
fn create_private_dir(path: &Path) -> Result<(), DirsError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let permissions = |source| DirsError::Permissions { path: path.to_owned(), source };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|source| DirsError::Create { path: path.to_owned(), source })?;
    let metadata = std::fs::metadata(path).map_err(permissions)?;
    if !metadata.is_dir() || metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(DirsError::NotOwned { path: path.to_owned() });
    }
    if metadata.mode() & 0o7777 != 0o700 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(permissions)?;
    }
    Ok(())
}

/// Creates `path` (and missing parents) so that only the current user can access it.
#[cfg(windows)]
fn create_private_dir(path: &Path) -> Result<(), DirsError> {
    win::create_private_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_uses_the_requested_separator_once() {
        let joined = join(OsStr::new("/home/u/"), '/', &["a", "b"]);
        assert_eq!(joined.as_os_str(), "/home/u/a/b");
        let joined = join(OsStr::new(r"C:\Users\u"), '\\', &["a", "b"]);
        assert_eq!(joined.as_os_str(), r"C:\Users\u\a\b");
        let joined = join(OsStr::new(r"C:\"), '\\', &["a"]);
        assert_eq!(joined.as_os_str(), r"C:\a");
    }

    #[test]
    fn absolute_path_syntax() {
        for good in [r"C:\Users\u", "c:/x", r"\\server\share\x", r"\\?\C:\x"] {
            assert!(is_absolute_windows(OsStr::new(good)), "{good}");
        }
        for bad in ["", "x", r"C:", r"C:x", r"\x", "/x", "1:\\x"] {
            assert!(!is_absolute_windows(OsStr::new(bad)), "{bad}");
        }
        assert!(is_absolute_posix(OsStr::new("/x")));
        for bad in ["", "x/y", "./x", "~/x"] {
            assert!(!is_absolute_posix(OsStr::new(bad)), "{bad}");
        }
    }

    #[test]
    fn the_integration_directory_is_versioned_and_stays_below_the_data_directory() {
        let root = std::env::temp_dir().join("console-dirs-test");
        let stable = Dirs::under_root(&root, &Channel::stable());
        let base = stable.data.join("integration");
        assert_eq!(stable.integration_dir("2"), base.join("2"));
        assert_ne!(stable.integration_dir("2"), stable.integration_dir("3"));
        assert_eq!(stable.integration_dir("1.2-rc_3"), base.join("1.2-rc_3"));
        // Another channel never shares the scripts of this one.
        let dev = Dirs::under_root(&root, &Channel::dev());
        assert_ne!(dev.integration_dir("2"), stable.integration_dir("2"));

        // Whatever the version text is, the result is one normal component below
        // `<data>/integration`.
        let up = ["..", ".."].join(std::path::MAIN_SEPARATOR_STR);
        for hostile in ["", ".", "..", up.as_str(), "a/b", "a\\b", "c:x", "2\0", " ", "\u{e9}"] {
            let dir = stable.integration_dir(hostile);
            assert_eq!(dir.parent(), Some(base.as_path()), "{hostile:?} -> {}", dir.display());
            let name = dir.file_name().and_then(OsStr::to_str).expect("one normal component");
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')),
                "{hostile:?} -> {name:?}"
            );
            assert!(name != "." && name != "..", "{hostile:?} -> {name:?}");
        }
    }

    #[test]
    fn stable_channel_has_the_plain_name() {
        assert_eq!(app_dir_name(&Channel::stable(), "Console"), "Console");
        assert_eq!(app_dir_name(&Channel::preview(), "Console"), "Console-preview");
        assert_eq!(app_dir_name(&Channel::dev(), "console"), "console-dev");
    }
}
