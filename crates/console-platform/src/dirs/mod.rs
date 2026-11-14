//! Per-platform config, data, log, and runtime locations (spec §10.1 "Platform locations").
//!
//! | | Windows | macOS | Linux |
//! |---|---|---|---|
//! | Config | `%APPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_CONFIG_HOME/console/` |
//! | Data | `%LOCALAPPDATA%\Console\` | `~/Library/Application Support/Console/` | `$XDG_DATA_HOME/console/` |
//! | Logs | `%LOCALAPPDATA%\Console\logs\` | `~/Library/Logs/Console/` | `$XDG_STATE_HOME/console/` |
//! | Runtime | named objects | per-user `0700` directory | `$XDG_RUNTIME_DIR/console/` |
//!
//! The stable channel uses the names above. Every other channel uses a sibling directory
//! (`Console-<channel>` / `console-<channel>`), so a preview, dev, or test build never touches
//! the data of an installed Console (spec §11.4 "Debugging").
//!
//! The three `resolve_*` functions are pure functions of an environment lookup. They are compiled
//! and tested on every host, and they always build paths with the separator of the platform they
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
            resolve_linux(&env, channel)
        }
    }

    /// Places everything under one root: `<root>/console[-<channel>]/{config,data,logs,run}`.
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
            runtime: if cfg!(windows) { None } else { Some(base.join("run")) },
        }
    }

    /// Creates the directories, restricted to the current user (spec §10.1 "User-only
    /// permissions"): mode `0700` on Linux and macOS; on Windows a protected DACL that is owned
    /// by and grants access only to the user.
    ///
    /// Existing directories are kept, and their permissions are tightened when they are wider.
    /// A directory owned by somebody else is an error.
    pub fn create_all(&self) -> Result<(), DirsError> {
        for dir in [&self.config, &self.data, &self.logs].into_iter().chain(&self.runtime) {
            create_private_dir(dir)?;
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

/// macOS locations (spec §10.1): config and data in `~/Library/Application Support/Console`,
/// logs in `~/Library/Logs/Console`, and the per-user runtime directory `run` inside the data
/// directory (created `0700` by [`Dirs::create_all`]).
///
/// The runtime directory is deliberately not under `$TMPDIR`: macOS removes files there that
/// were not accessed for a few days, which would silently drop the instance lock file.
pub fn resolve_macos(env: EnvLookup<'_>, channel: &Channel) -> Result<Dirs, DirsError> {
    let home = absolute(env, "HOME", is_absolute_posix).ok_or(DirsError::MissingEnv("HOME"))?;
    let app = app_dir_name(channel, "Console");
    let data = join(&home, '/', &["Library", "Application Support", &app]);
    Ok(Dirs {
        config: data.clone(),
        logs: join(&home, '/', &["Library", "Logs", &app]),
        runtime: Some(join(data.as_os_str(), '/', &["run"])),
        data,
    })
}

/// Linux (XDG) locations (spec §10.1): `$XDG_CONFIG_HOME/console`, `$XDG_DATA_HOME/console`,
/// `$XDG_STATE_HOME/console` for logs, and `$XDG_RUNTIME_DIR/console` for sockets and locks.
///
/// Unset, empty, or relative variables fall back to the XDG defaults `~/.config`,
/// `~/.local/share`, and `~/.local/state`. Without `XDG_RUNTIME_DIR` the runtime directory is
/// `run` inside the state directory: it is on the user's own file system, so no other user can
/// create it first.
pub fn resolve_linux(env: EnvLookup<'_>, channel: &Channel) -> Result<Dirs, DirsError> {
    let home = absolute(env, "HOME", is_absolute_posix);
    let base = |name: &'static str, home_relative: &[&str]| {
        absolute(env, name, is_absolute_posix)
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| join(home, '/', home_relative)))
            .ok_or(DirsError::MissingEnv("HOME"))
    };
    let app = app_dir_name(channel, "console");
    let logs = join(base("XDG_STATE_HOME", &[".local", "state"])?.as_os_str(), '/', &[&app]);
    let runtime = match absolute(env, "XDG_RUNTIME_DIR", is_absolute_posix) {
        Some(runtime) => join(&runtime, '/', &[&app]),
        None => join(logs.as_os_str(), '/', &["run"]),
    };
    Ok(Dirs {
        config: join(base("XDG_CONFIG_HOME", &[".config"])?.as_os_str(), '/', &[&app]),
        data: join(base("XDG_DATA_HOME", &[".local", "share"])?.as_os_str(), '/', &[&app]),
        logs,
        runtime: Some(runtime),
    })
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
    if !metadata.is_dir() || metadata.uid() != rustix::process::getuid().as_raw() {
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
    fn stable_channel_has_the_plain_name() {
        assert_eq!(app_dir_name(&Channel::stable(), "Console"), "Console");
        assert_eq!(app_dir_name(&Channel::preview(), "Console"), "Console-preview");
        assert_eq!(app_dir_name(&Channel::dev(), "console"), "console-dev");
    }
}
