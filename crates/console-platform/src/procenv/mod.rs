//! Process environment for spawned sessions (spec §6.7 "Process environment and terminal
//! identity").
//!
//! A session starts with the user's *current* login environment, not with the copy the
//! long-running daemon was started with:
//!
//! * **Windows:** rebuilt from the registry at every [`LoginEnv::current`] call, so a `PATH`
//!   entry an installer added after the daemon started is visible to the next spawn (spec
//!   §6.7). The identity variables (`USERPROFILE`, `APPDATA`, `USERNAME`, …) come from the
//!   process token's user, so they are right for every logon type, interactive or not. Nothing
//!   is inherited from the calling process.
//! * **macOS:** captured from a login shell once per [`LoginEnv`], because GUI applications do
//!   not inherit the shell environment.
//! * **Linux:** the session and systemd user environment, read at every
//!   [`LoginEnv::current`] call: the environment the daemon was started with (the session's),
//!   updated with the systemd user manager's environment as of now (`systemctl --user
//!   show-environment`; a variable the manager holds wins), so that what the desktop session
//!   or `systemctl --user set-environment` put there after the daemon started reaches the next
//!   spawn. Without a user manager, the session's alone. With
//!   [`LoginEnvOptions::capture_login_shell`], a login shell started with that environment is
//!   captured instead, once per [`LoginEnv`]: its profile's changes on top of it.
//!
//! [`session_environment`] then removes Console-internal variables and inherited CROP
//! variables, sets the terminal identity, and applies the Launch Spec's overrides (spec §3.4).
//! [`EnvBlock::to_windows_block`] produces the block `CreateProcessW` takes.
//!
//! Values of environment variables can be secrets. Nothing here logs a value, and the `Debug`
//! output of [`EnvBlock`] and [`LoginEnv`] shows names and counts only.
//!
//! WSL2 environments and `WSLENV`, setting the CROP variables of a session (its session host
//! does), and the console code page are handled by other crates.

mod block;
#[cfg(any(not(windows), test))]
mod capture;
#[cfg(any(windows, test))]
mod regenv;
#[cfg(any(target_os = "linux", test))]
pub(crate) mod systemd;
#[cfg(windows)]
mod windows;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

pub use block::{EnvBlock, NameCase};

/// `TERM` of every session (spec §6.7 "Why `xterm-256color`").
pub const TERM: &str = "xterm-256color";
/// `COLORTERM` of every session (spec §6.7).
pub const COLORTERM: &str = "truecolor";
/// `TERM_PROGRAM` of every session (spec §6.7).
pub const TERM_PROGRAM: &str = "Console";

/// Variables with this prefix belong to Console's own processes and never reach a session
/// (spec §6.7: "Console-internal secrets are never exported").
pub const INTERNAL_PREFIX: &str = "CONSOLE_INTERNAL_";

/// Further variables the daemon and the GUI read for themselves and that are removed from
/// every session environment: the log filter and the log level of Console's own processes.
///
/// Anything new that is private to Console should use [`INTERNAL_PREFIX`] instead of growing
/// this list.
pub const INTERNAL_VARIABLES: &[&str] = &["CONSOLE_LOG", "CONSOLE_LOG_LEVEL"];

/// Prefix of the CROP endpoint variables (spec §9.1: `CONSOLE_CROP_ENDPOINT`,
/// `CONSOLE_CROP_TOKEN`). They are public, but each kernel session gets its own from its session
/// host, which serves the endpoint and holds the token (ADR-115): a value found in the login
/// environment belongs to whatever session the daemon was started from, so
/// [`session_environment`] removes it, and the host sets the session's own afterwards.
pub const CROP_PREFIX: &str = "CONSOLE_CROP_";

/// Default upper bound for a login-shell capture *(tunable)*.
pub const DEFAULT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

/// Default time a failed login-shell capture is remembered before the next attempt
/// *(tunable)*.
pub const DEFAULT_CAPTURE_RETRY: Duration = Duration::from_secs(30);

/// Longest variable name shown in an error or a log line, in characters.
const LOGGED_NAME_CHARS: usize = 64;

/// Errors of this module (spec §6.7).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EnvError {
    /// Captured output does not contain a marker (see [`parse_env0`]).
    #[error("environment capture output has no {0} marker")]
    MissingMarker(Marker),
    /// A Launch Spec override that no operating system can represent (see [`check_override`]).
    #[error("invalid environment override {name:?}: {reason}")]
    InvalidOverride {
        /// The rejected variable name, cut at its first `=` or NUL and at 64 characters: a
        /// caller that passes `KEY=secret` as the name must not find the secret in a log.
        name: String,
        /// What is wrong with the name or its value.
        reason: &'static str,
    },
    /// A login-shell capture failed a moment ago and is not attempted again yet (see
    /// [`LoginEnvOptions::retry_after`]).
    #[error("login-shell capture failed recently ({reason}); next attempt in {retry_in:?}")]
    CaptureBackoff {
        /// The failure, as text.
        reason: String,
        /// Time until a call captures again.
        retry_in: Duration,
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

/// Options of a [`LoginEnv`] (spec §6.7 "Environment").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginEnvOptions {
    /// The shell a capture runs (macOS; Linux with
    /// [`capture_login_shell`](Self::capture_login_shell)). `None`: `$SHELL`, else `/bin/zsh` on
    /// macOS and `/bin/sh` elsewhere. A shell that cannot run the capture script (csh, nushell,
    /// PowerShell) is replaced by `/bin/sh -l`. Unused on Windows.
    pub shell: Option<PathBuf>,
    /// Upper bound for one capture; the shell is killed when it expires. Unused on Windows.
    pub timeout: Duration,
    /// Linux: capture from a login shell, started with the session and systemd user
    /// environment, instead of taking that environment as it is (spec §6.7: "optionally
    /// captured from a login shell (setting)"). macOS always captures; Windows never does.
    pub capture_login_shell: bool,
    /// How long a failed capture is remembered. Until it has passed, calls fail at once with
    /// [`EnvError::CaptureBackoff`] instead of starting another shell, so a profile that hangs
    /// costs waiting spawns one [`timeout`](Self::timeout) in total, not one each. Zero: every
    /// call after a failure tries again. Unused on Windows.
    pub retry_after: Duration,
}

impl Default for LoginEnvOptions {
    fn default() -> Self {
        LoginEnvOptions {
            shell: None,
            timeout: DEFAULT_CAPTURE_TIMEOUT,
            capture_login_shell: false,
            retry_after: DEFAULT_CAPTURE_RETRY,
        }
    }
}

/// The user's login environment as of now (spec §6.7 "Environment").
///
/// * Windows: [`current`](LoginEnv::current) rebuilds the block from the registry at every
///   call; it does not inherit from the calling process.
/// * macOS: captured from a login shell once per `LoginEnv`, at the first successful call.
/// * Linux: the session's environment updated with the systemd user manager's, read at every
///   call, or one login-shell capture started from it when asked.
///
/// The daemon creates one `LoginEnv` at start and calls `current` for every spawn.
///
/// `Debug` shows the options and how many variables were captured, never a value.
pub struct LoginEnv {
    options: LoginEnvOptions,
    /// The capture, or its last failure.
    #[cfg(not(windows))]
    capture: capture::CaptureCache,
}

impl fmt::Debug for LoginEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("LoginEnv");
        debug.field("options", &self.options);
        #[cfg(not(windows))]
        debug.field("capture", &self.capture);
        debug.finish()
    }
}

impl LoginEnv {
    /// Creates the source. Nothing is read or started until [`current`](LoginEnv::current).
    pub fn new(options: LoginEnvOptions) -> LoginEnv {
        LoginEnv {
            options,
            #[cfg(not(windows))]
            capture: capture::CaptureCache::new(),
        }
    }

    /// The options this source was created with.
    pub fn options(&self) -> &LoginEnvOptions {
        &self.options
    }

    /// The login environment (spec §6.7).
    ///
    /// On Windows this reads the registry and the process token's user (about a millisecond)
    /// and fails only if the machine or user `Environment` key cannot be read.
    ///
    /// On Linux without a capture it never fails: a user manager that cannot be asked (within
    /// 2 s; logged) leaves the session's environment as it is.
    ///
    /// Where a login shell is captured, the first call blocks for up to
    /// [`LoginEnvOptions::timeout`]. Calls that arrive meanwhile wait for that one capture and
    /// share its result. A failure is remembered for [`LoginEnvOptions::retry_after`]: until
    /// then every call, including the ones that were waiting, fails at once with
    /// [`EnvError::CaptureBackoff`], so spawns never queue up behind one timeout each. A caller
    /// that gets an error can start the session from [`EnvBlock::from_process`].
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
                Ok(session_and_user_manager())
            }
        }
    }

    /// The login-shell capture, made at most once successfully. On Linux the shell starts with
    /// the session and systemd user environment (spec §6.7's order: the login shell's profile
    /// on top of it); on macOS with this process's environment.
    #[cfg(not(windows))]
    fn captured(&self) -> Result<EnvBlock, EnvError> {
        self.capture.get(self.options.retry_after, || {
            let shell = self.options.shell.clone().unwrap_or_else(default_shell);
            let base = (!cfg!(target_os = "macos")).then(session_and_user_manager);
            capture::login_environment(&shell, self.options.timeout, base.as_ref())
        })
    }
}

/// Linux (spec §6.7 "the session/systemd user environment"): this process's environment (the
/// session's, which the daemon was started with), updated with the systemd user manager's
/// environment as of now. A variable the manager holds wins; one it does not hold stays as the
/// session gave it. Without a user manager, or when it cannot be asked (logged; no value is),
/// the session's alone. Elsewhere this process's environment.
#[cfg(target_os = "linux")]
fn session_and_user_manager() -> EnvBlock {
    let mut block = EnvBlock::from_process();
    match systemd::manager_environment(systemd::SHOW_ENVIRONMENT_TIMEOUT) {
        Ok(Some(vars)) => {
            for (name, value) in vars {
                block.set(name, value);
            }
        }
        Ok(None) => tracing::debug!("no systemd user manager: the session's environment alone"),
        Err(reason) => tracing::warn!(
            %reason,
            "the systemd user manager's environment cannot be read: the session's alone"
        ),
    }
    block
}

/// Other POSIX systems: this process's environment.
#[cfg(all(not(windows), not(target_os = "linux")))]
fn session_and_user_manager() -> EnvBlock {
    EnvBlock::from_process()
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

/// The variable that names the kernel session to the programs running in it (spec §6.7).
pub const KERNEL_SESSION_VARIABLE: &str = "CONSOLE_KERNEL_SESSION_ID";

/// The variable that names the release channel of the daemon a kernel session belongs to (spec
/// §6.8: one daemon per user per channel), so that `console` run inside the kernel reaches that
/// daemon without `--channel`.
pub const CHANNEL_VARIABLE: &str = "CONSOLE_CHANNEL";

/// What identifies a kernel session and the Console build to the programs running in it (spec
/// §6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionIdentity<'a> {
    /// Value of [`KERNEL_SESSION_VARIABLE`]: the kernel session's ID.
    pub kernel_session_id: &'a str,
    /// Value of `TERM_PROGRAM_VERSION`.
    pub console_version: &'a str,
    /// Value of [`CHANNEL_VARIABLE`]: the release channel of the session's daemon.
    pub channel: &'a str,
}

/// The final environment of a session (spec §6.7, §3.4 `LaunchSpec.env_overrides`):
///
/// 1. start from the `login` environment;
/// 2. remove Console-internal variables ([`INTERNAL_PREFIX`], [`INTERNAL_VARIABLES`]) and
///    inherited CROP variables ([`CROP_PREFIX`]; the daemon gives each session fresh ones);
/// 3. set `TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=Console`,
///    `TERM_PROGRAM_VERSION`, [`KERNEL_SESSION_VARIABLE`] (spec §6.7), and
///    [`CHANNEL_VARIABLE`];
/// 4. apply `overrides` in order; they win over everything above.
///
/// Fails with [`EnvError::InvalidOverride`] at the first override [`check_override`] rejects:
/// a Launch Spec that cannot be honoured must not start a session that silently lacks part of
/// it. Neither the error nor any log line contains an override's value.
pub fn session_environment(
    mut login: EnvBlock,
    identity: &SessionIdentity<'_>,
    overrides: &[(String, String)],
) -> Result<EnvBlock, EnvError> {
    for (name, value) in overrides {
        check_override(name, value)?;
    }

    let case = login.case();
    login.remove_where(|name| is_removed(name, case));

    login.set("TERM", TERM);
    login.set("COLORTERM", COLORTERM);
    login.set("TERM_PROGRAM", TERM_PROGRAM);
    login.set("TERM_PROGRAM_VERSION", identity.console_version);
    login.set(KERNEL_SESSION_VARIABLE, identity.kernel_session_id);
    login.set(CHANNEL_VARIABLE, identity.channel);

    for (name, value) in overrides {
        login.set(name, value);
    }
    Ok(login)
}

/// Checks one Launch Spec override (spec §3.4). A name must not be empty and must not contain
/// `=` or NUL; a value must not contain NUL. No operating system can represent anything else.
///
/// The error carries the name only up to its first `=` or NUL and at most 64 characters of it,
/// and never the value.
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
    Err(EnvError::InvalidOverride { name: loggable_name(name), reason })
}

/// The part of a variable name that may appear in an error or a log line: up to its first `=`
/// or NUL (whatever follows may be a value someone passed by mistake) and at most 64
/// characters.
pub(crate) fn loggable_name(name: &str) -> String {
    name.chars().take_while(|ch| *ch != '=' && *ch != '\0').take(LOGGED_NAME_CHARS).collect()
}

/// Whether [`session_environment`] removes `name` from the login environment, under the
/// block's comparison rule: Console-internal variables and inherited CROP variables.
fn is_removed(name: &OsStr, case: NameCase) -> bool {
    // Every name compared with is ASCII, so comparing encoded bytes is exact for any name.
    let name = name.as_encoded_bytes();
    let same = |a: &[u8], b: &[u8]| match case {
        NameCase::Sensitive => a == b,
        NameCase::Insensitive => a.eq_ignore_ascii_case(b),
    };
    let starts_with =
        |prefix: &str| name.get(..prefix.len()).is_some_and(|start| same(start, prefix.as_bytes()));
    starts_with(INTERNAL_PREFIX)
        || starts_with(CROP_PREFIX)
        || INTERNAL_VARIABLES.iter().any(|internal| same(name, internal.as_bytes()))
}

/// Parses the NUL-separated `NAME=value` records found between two markers in the output of a
/// login-shell capture (spec §6.7; for example `printf BEGIN; env -0; printf END`).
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
    fn removed_names_follow_the_comparison_rule() {
        let removed = |name: &str, case| is_removed(OsStr::new(name), case);
        assert!(removed("CONSOLE_INTERNAL_TOKEN", NameCase::Sensitive));
        assert!(removed("CONSOLE_INTERNAL_", NameCase::Sensitive));
        assert!(removed("CONSOLE_LOG", NameCase::Sensitive));
        assert!(removed("CONSOLE_CROP_SOCKET", NameCase::Sensitive));
        assert!(removed("CONSOLE_CROP_TOKEN", NameCase::Sensitive));
        assert!(!removed("console_internal_token", NameCase::Sensitive));
        assert!(!removed("console_crop_token", NameCase::Sensitive));
        assert!(removed("console_internal_token", NameCase::Insensitive));
        assert!(removed("Console_Crop_Token", NameCase::Insensitive));
        assert!(removed("Console_Log_Level", NameCase::Insensitive));
        for kept in [
            "CONSOLE_KERNEL_SESSION_ID",
            "CONSOLE_CROP",
            "CONSOLE_INTERNAL",
            "CONSOLE_LOGS",
            "PATH",
        ] {
            assert!(!removed(kept, NameCase::Insensitive), "{kept}");
        }
    }

    #[test]
    fn loggable_names_stop_at_a_value_and_at_64_characters() {
        assert_eq!(loggable_name("PATH"), "PATH");
        assert_eq!(loggable_name("KEY=secret"), "KEY");
        assert_eq!(loggable_name("KEY\0secret"), "KEY");
        assert_eq!(loggable_name("=secret"), "");
        assert_eq!(loggable_name(""), "");
        assert_eq!(loggable_name(&"ü".repeat(500)), "ü".repeat(64));
    }

    #[test]
    fn find_handles_edges() {
        assert_eq!(find(b"abcabc", b"bc"), Some(1));
        assert_eq!(find(b"abc", b"abcd"), None);
        assert_eq!(find(b"abc", b""), None);
        assert_eq!(find(b"", b"a"), None);
    }
}
