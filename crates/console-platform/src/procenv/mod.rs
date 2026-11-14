//! Process environment for spawned sessions (spec §6.6 "Process environment and terminal
//! identity").
//!
//! A session starts with the user's *current* login environment, not with the copy the
//! long-running daemon was started with:
//!
//! * **Windows:** rebuilt from the registry at every [`LoginEnv::current`] call, so a `PATH`
//!   entry an installer added after the daemon started is visible to the next spawn. Nothing is
//!   inherited from the calling process.
//! * **macOS:** captured from a login shell once per [`LoginEnv`], because GUI applications do
//!   not inherit the shell environment.
//! * **Linux:** the process environment (the session / systemd user environment), or a
//!   login-shell capture when [`LoginEnvOptions::capture_login_shell`] is set.
//!
//! [`session_environment`] then removes Console-internal variables, sets the terminal identity,
//! and applies the Launch Spec's overrides (spec §3.4). [`EnvBlock::to_windows_block`] produces
//! the block `CreateProcessW` takes.
//!
//! WSL2 environments and `WSLENV`, the CROP variables, and the console code page are handled by
//! other crates.

mod block;
#[cfg(any(not(windows), test))]
mod capture;
#[cfg(any(windows, test))]
mod regenv;
#[cfg(windows)]
mod windows;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

pub use block::{EnvBlock, NameCase};

/// `TERM` of every session (spec §6.6 "Why `xterm-256color`").
pub const TERM: &str = "xterm-256color";
/// `COLORTERM` of every session (spec §6.6).
pub const COLORTERM: &str = "truecolor";
/// `TERM_PROGRAM` of every session (spec §6.6).
pub const TERM_PROGRAM: &str = "Console";

/// Variables with this prefix belong to Console's own processes and never reach a session
/// (spec §6.6: "Console-internal secrets are never exported").
pub const INTERNAL_PREFIX: &str = "CONSOLE_INTERNAL_";

/// Further variables the daemon and the GUI read for themselves and that are removed from
/// every session environment: the log filter and the log level of Console's own processes.
///
/// Anything new that is private to Console should use [`INTERNAL_PREFIX`] instead of growing
/// this list. `CONSOLE_SESSION_ID` and the CROP endpoint variables are public and are not
/// removed.
pub const INTERNAL_VARIABLES: &[&str] = &["CONSOLE_LOG", "CONSOLE_LOG_LEVEL"];

/// Default upper bound for a login-shell capture *(tunable)*.
pub const DEFAULT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// Errors of this module (spec §6.6).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EnvError {
    /// Captured output does not contain a marker (see [`parse_env0`]).
    #[error("environment capture output has no {0} marker")]
    MissingMarker(Marker),
    /// A Launch Spec override that no operating system can represent (see [`check_override`]).
    #[error("invalid environment override {name:?}: {reason}")]
    InvalidOverride {
        /// The rejected variable name.
        name: String,
        /// What is wrong with the name or its value.
        reason: &'static str,
    },
    /// The login shell could not be started.
    #[error("cannot start login shell {}: {source}", .shell.display())]
    ShellSpawn {
        /// The shell that was to run the capture.
        shell: PathBuf,
        /// The operating-system error.
        #[source]
        source: std::io::Error,
    },
    /// The login shell did not print its environment in time; it has been killed.
    #[error("login shell {} did not report its environment within {timeout:?}", .shell.display())]
    Timeout {
        /// The shell that ran the capture.
        shell: PathBuf,
        /// The limit that expired.
        timeout: Duration,
    },
    /// Reading the login shell's output failed.
    #[error("reading the login shell's output failed: {0}")]
    ShellIo(#[source] std::io::Error),
    /// The login shell printed more than the capture accepts.
    #[error("login shell printed more than {limit} bytes before its environment ended")]
    OutputTooLarge {
        /// The limit in bytes.
        limit: usize,
    },
    /// The login shell printed both markers but no variable (for example its `env` has no `-0`).
    #[error("login shell {} reported an empty environment", .shell.display())]
    EmptyCapture {
        /// The shell that ran the capture.
        shell: PathBuf,
    },
    /// A registry key that defines the Windows environment could not be read.
    #[error("registry key {key} could not be read (Win32 error {code})")]
    Registry {
        /// The key, relative to its hive.
        key: &'static str,
        /// The Win32 error code.
        code: u32,
    },
}

/// Which marker of a capture is missing ([`EnvError::MissingMarker`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// The marker printed before the environment.
    Begin,
    /// The marker printed after the environment.
    End,
}

impl fmt::Display for Marker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Marker::Begin => "begin",
            Marker::End => "end",
        })
    }
}

/// Options of a [`LoginEnv`] (spec §6.6 "Environment").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginEnvOptions {
    /// The shell a capture runs (macOS; Linux with
    /// [`capture_login_shell`](Self::capture_login_shell)). `None`: `$SHELL`, else `/bin/zsh` on
    /// macOS and `/bin/sh` elsewhere. A shell that cannot run the capture script (csh, nushell,
    /// PowerShell) is replaced by `/bin/sh -l`. Unused on Windows.
    pub shell: Option<PathBuf>,
    /// Upper bound for one capture; the shell is killed when it expires. Unused on Windows.
    pub timeout: Duration,
    /// Linux: capture from a login shell instead of using the process environment (spec §6.6:
    /// "optionally captured from a login shell (setting)"). macOS always captures; Windows
    /// never does.
    pub capture_login_shell: bool,
}

impl Default for LoginEnvOptions {
    fn default() -> Self {
        LoginEnvOptions {
            shell: None,
            timeout: DEFAULT_CAPTURE_TIMEOUT,
            capture_login_shell: false,
        }
    }
}

/// The user's login environment as of now (spec §6.6 "Environment").
///
/// * Windows: [`current`](LoginEnv::current) rebuilds the block from the registry at every
///   call; it does not inherit from the calling process.
/// * macOS: captured from a login shell once per `LoginEnv`, at the first successful call.
/// * Linux: the process environment, or one login-shell capture when asked.
///
/// The daemon creates one `LoginEnv` at start and calls `current` for every spawn.
#[derive(Debug)]
pub struct LoginEnv {
    options: LoginEnvOptions,
    /// The capture, once it has succeeded.
    #[cfg(not(windows))]
    captured: std::sync::Mutex<Option<EnvBlock>>,
}

impl LoginEnv {
    /// Creates the source. Nothing is read or started until [`current`](LoginEnv::current).
    pub fn new(options: LoginEnvOptions) -> LoginEnv {
        LoginEnv {
            options,
            #[cfg(not(windows))]
            captured: std::sync::Mutex::new(None),
        }
    }

    /// The options this source was created with.
    pub fn options(&self) -> &LoginEnvOptions {
        &self.options
    }

    /// The login environment (spec §6.6).
    ///
    /// On Windows this reads the registry (well under a millisecond) and fails only if the
    /// machine or user `Environment` key cannot be read. Where a login shell is captured, the
    /// first call blocks for up to [`LoginEnvOptions::timeout`]; a failed capture is not
    /// remembered, so the next call tries again. A caller that cannot wait for a retry can fall
    /// back to [`EnvBlock::from_process`].
    pub fn current(&self) -> Result<EnvBlock, EnvError> {
        #[cfg(windows)]
        {
            windows::rebuild()
        }
        #[cfg(not(windows))]
        {
            if cfg!(target_os = "macos") || self.options.capture_login_shell {
                self.captured()
            } else {
                Ok(EnvBlock::from_process())
            }
        }
    }

    /// The login-shell capture, made at most once successfully.
    #[cfg(not(windows))]
    fn captured(&self) -> Result<EnvBlock, EnvError> {
        // The guarded value is a plain cache: a panic while it was held cannot have left it
        // half-written, so a poisoned lock is still usable.
        let mut captured = self.captured.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(block) = captured.as_ref() {
            return Ok(block.clone());
        }
        let shell = self.options.shell.clone().unwrap_or_else(default_shell);
        let mut block = EnvBlock::new(NameCase::NATIVE);
        for (name, value) in capture::login_environment(&shell, self.options.timeout)? {
            block.set(name, value);
        }
        *captured = Some(block.clone());
        Ok(block)
    }
}

/// The user's shell: `$SHELL` when it is an absolute path, else the platform's default.
#[cfg(not(windows))]
fn default_shell() -> PathBuf {
    let fallback = if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" };
    match std::env::var_os("SHELL").map(PathBuf::from) {
        Some(shell) if shell.is_absolute() => shell,
        _ => PathBuf::from(fallback),
    }
}

/// What identifies a session and the Console build to the programs running in it (spec §6.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionIdentity<'a> {
    /// Value of `CONSOLE_SESSION_ID`.
    pub session_id: &'a str,
    /// Value of `TERM_PROGRAM_VERSION`.
    pub console_version: &'a str,
}

/// The final environment of a session (spec §6.6, §3.4 `LaunchSpec.env_overrides`):
///
/// 1. start from the `login` environment;
/// 2. remove Console-internal variables ([`INTERNAL_PREFIX`], [`INTERNAL_VARIABLES`]);
/// 3. set `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=Console`,
///    `TERM_PROGRAM_VERSION` and `CONSOLE_SESSION_ID`;
/// 4. apply `overrides` in order; they win over everything above.
///
/// An override that [`check_override`] rejects is skipped with a warning and the others still
/// apply; callers that want to refuse such a Launch Spec validate it with [`check_override`]
/// first. Override values are never logged.
pub fn session_environment(
    mut login: EnvBlock,
    identity: &SessionIdentity<'_>,
    overrides: &[(String, String)],
) -> EnvBlock {
    let case = login.case();
    login.remove_where(|name| is_internal(name, case));

    login.set("TERM", TERM);
    login.set("COLORTERM", COLORTERM);
    login.set("TERM_PROGRAM", TERM_PROGRAM);
    login.set("TERM_PROGRAM_VERSION", identity.console_version);
    login.set("CONSOLE_SESSION_ID", identity.session_id);

    for (name, value) in overrides {
        match check_override(name, value) {
            Ok(()) => login.set(name, value),
            Err(error) => tracing::warn!(%error, "environment override skipped"),
        }
    }
    login
}

/// Checks one Launch Spec override (spec §3.4). A name must not be empty and must not contain
/// `=` or NUL; a value must not contain NUL. No operating system can represent anything else.
pub fn check_override(name: &str, value: &str) -> Result<(), EnvError> {
    let reason = if name.is_empty() {
        "the name is empty"
    } else if name.contains('=') {
        "the name contains '='"
    } else if name.contains('\0') {
        "the name contains NUL"
    } else if value.contains('\0') {
        "the value contains NUL"
    } else {
        return Ok(());
    };
    Err(EnvError::InvalidOverride { name: name.to_owned(), reason })
}

/// Whether `name` is private to Console's own processes, under the block's comparison rule.
fn is_internal(name: &OsStr, case: NameCase) -> bool {
    // Both lists are ASCII, so comparing encoded bytes is exact for any name.
    let name = name.as_encoded_bytes();
    let same = |a: &[u8], b: &[u8]| match case {
        NameCase::Sensitive => a == b,
        NameCase::Insensitive => a.eq_ignore_ascii_case(b),
    };
    let prefix = INTERNAL_PREFIX.as_bytes();
    name.get(..prefix.len()).is_some_and(|start| same(start, prefix))
        || INTERNAL_VARIABLES.iter().any(|internal| same(name, internal.as_bytes()))
}

/// Parses the NUL-separated `NAME=value` records found between two markers in the output of a
/// login-shell capture (spec §6.6; for example `printf BEGIN; env -0; printf END`).
///
/// Everything before the first `begin` and after the first `end` that follows it is ignored, so
/// text a profile prints does no harm. Values may contain newlines and `=`. On POSIX systems
/// names and values are kept byte for byte; on Windows, where this only serves tests, bytes
/// that are not UTF-8 are replaced. Records without `=` or with an empty name are not variables
/// and are skipped, as `std::env::vars_os` does.
///
/// Fails with [`EnvError::MissingMarker`] if a marker is absent or empty.
pub fn parse_env0(
    output: &[u8],
    begin: &[u8],
    end: &[u8],
) -> Result<Vec<(OsString, OsString)>, EnvError> {
    let start = find(output, begin).ok_or(EnvError::MissingMarker(Marker::Begin))? + begin.len();
    let length = find(&output[start..], end).ok_or(EnvError::MissingMarker(Marker::End))?;
    let records = output[start..start + length].split(|byte| *byte == 0);
    Ok(records
        .filter_map(|record| {
            let equals = record.iter().position(|byte| *byte == b'=')?;
            (equals > 0).then(|| (os_string(&record[..equals]), os_string(&record[equals + 1..])))
        })
        .collect())
}

/// Position of the first occurrence of a non-empty `needle`.
pub(crate) fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

#[cfg(unix)]
fn os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes.to_vec())
}

#[cfg(not(unix))]
fn os_string(bytes: &[u8]) -> OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_names_follow_the_comparison_rule() {
        let internal = |name: &str, case| is_internal(OsStr::new(name), case);
        assert!(internal("CONSOLE_INTERNAL_TOKEN", NameCase::Sensitive));
        assert!(internal("CONSOLE_INTERNAL_", NameCase::Sensitive));
        assert!(internal("CONSOLE_LOG", NameCase::Sensitive));
        assert!(!internal("console_internal_token", NameCase::Sensitive));
        assert!(internal("console_internal_token", NameCase::Insensitive));
        assert!(internal("Console_Log_Level", NameCase::Insensitive));
        for public in ["CONSOLE_SESSION_ID", "CONSOLE_CROP_SOCKET", "CONSOLE_INTERNAL", "PATH"] {
            assert!(!internal(public, NameCase::Insensitive), "{public}");
        }
    }

    #[test]
    fn find_handles_edges() {
        assert_eq!(find(b"abcabc", b"bc"), Some(1));
        assert_eq!(find(b"abc", b"abcd"), None);
        assert_eq!(find(b"abc", b""), None);
        assert_eq!(find(b"", b"a"), None);
    }
}
