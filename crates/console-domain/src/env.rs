//! Execution environments, environment-tagged paths, and launch specs (spec §3.1, §3.4, §11.3).

use std::path::PathBuf;

use crate::limits::{MAX_DISTRO_NAME_BYTES, MAX_PATH_BYTES, has_control_chars};

/// Where a session's processes run (spec §3.1 "Execution Environment").
///
/// It determines path syntax, shell discovery, integration injection, and
/// signal/termination semantics (spec §6.8).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ExecEnv {
    /// The host OS: native Windows, Linux, or macOS.
    Host,
    /// A named WSL2 distribution on a Windows host.
    Wsl {
        /// Distribution name as reported by `wsl.exe --list`.
        distro: String,
    },
}

/// A path tagged with the environment whose syntax it uses (spec §3.4, §11.3).
///
/// Paths crossing component boundaries are always `EnvPath`, never bare strings: a Windows
/// path, a POSIX path, and a path inside a WSL2 distro are different things. Translation
/// between environments is explicit and happens only at user-visible boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EnvPath {
    /// A path in the host's native syntax.
    Host(PathBuf),
    /// A POSIX path inside a WSL2 distribution.
    Wsl {
        /// Distribution the path belongs to.
        distro: String,
        /// POSIX path inside that distribution.
        path: String,
    },
}

impl EnvPath {
    /// The execution environment this path belongs to.
    #[must_use]
    pub fn exec_env(&self) -> ExecEnv {
        match self {
            EnvPath::Host(_) => ExecEnv::Host,
            EnvPath::Wsl { distro, .. } => ExecEnv::Wsl { distro: distro.clone() },
        }
    }

    /// True when the path can be used as-is by a process in `env` (no translation needed).
    #[must_use]
    pub fn is_native_to(&self, env: &ExecEnv) -> bool {
        match (self, env) {
            (EnvPath::Host(_), ExecEnv::Host) => true,
            (EnvPath::Wsl { distro: a, .. }, ExecEnv::Wsl { distro: b }) => a == b,
            _ => false,
        }
    }

    /// Checks a path that crossed a process boundary (spec §12.1: what a kernel or distribution
    /// reports is untrusted): non-empty, valid UTF-8, at most [`MAX_PATH_BYTES`], no control
    /// characters; a WSL path is absolute and names a valid distribution
    /// ([`is_valid_distro_name`]).
    pub fn validate(&self) -> Result<(), PathError> {
        let text = match self {
            EnvPath::Host(path) => path.to_str().ok_or(PathError::NotUtf8)?,
            EnvPath::Wsl { distro, path } => {
                if !is_valid_distro_name(distro) {
                    return Err(PathError::BadDistro);
                }
                if !path.starts_with('/') {
                    return Err(PathError::NotAbsolute);
                }
                path
            }
        };
        if text.is_empty() {
            return Err(PathError::Empty);
        }
        if text.len() > MAX_PATH_BYTES {
            return Err(PathError::TooLong);
        }
        if has_control_chars(text) {
            return Err(PathError::ControlCharacter);
        }
        Ok(())
    }
}

impl ExecEnv {
    /// Checks the environment: a WSL distribution has a valid name ([`is_valid_distro_name`]).
    pub fn validate(&self) -> Result<(), PathError> {
        match self {
            ExecEnv::Wsl { distro } if !is_valid_distro_name(distro) => Err(PathError::BadDistro),
            _ => Ok(()),
        }
    }
}

/// True for a name `wsl.exe` accepts for a distribution: 1 to [`MAX_DISTRO_NAME_BYTES`] ASCII
/// letters, digits, `.`, `_`, and `-`.
#[must_use]
pub fn is_valid_distro_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_DISTRO_NAME_BYTES
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Why an [`EnvPath`] or [`ExecEnv`] was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// The path is empty.
    #[error("path is empty")]
    Empty,
    /// The host path is not valid UTF-8.
    #[error("path is not valid UTF-8")]
    NotUtf8,
    /// The path is longer than [`MAX_PATH_BYTES`].
    #[error("path exceeds {MAX_PATH_BYTES} bytes")]
    TooLong,
    /// The path contains a control character.
    #[error("path contains a control character")]
    ControlCharacter,
    /// A WSL path is not absolute.
    #[error("WSL path is not absolute")]
    NotAbsolute,
    /// The WSL distribution name is not one WSL accepts.
    #[error("invalid WSL distribution name")]
    BadDistro,
}

/// What a terminal session was started with; used for explicit restart (spec §3.1, §3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    /// Execution environment the program runs in.
    pub env: ExecEnv,
    /// Program to run, in the syntax of `env`.
    pub program: String,
    /// Arguments, not including the program name.
    pub args: Vec<String>,
    /// Initial working directory; `None` uses the workspace or profile default.
    pub cwd: Option<EnvPath>,
    /// Environment overrides applied at spawn only (spec §6.6).
    pub env_overrides: Vec<(String, String)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_path_reports_its_environment() {
        let host = EnvPath::Host(PathBuf::from("C:\\src\\app"));
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u/app".into() };
        assert_eq!(host.exec_env(), ExecEnv::Host);
        assert_eq!(wsl.exec_env(), ExecEnv::Wsl { distro: "Ubuntu".into() });
    }

    #[test]
    fn paths_are_native_only_to_their_own_environment() {
        let host = EnvPath::Host(PathBuf::from("/srv/app"));
        let ubuntu = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/srv/app".into() };
        let ubuntu_env = ExecEnv::Wsl { distro: "Ubuntu".into() };
        let debian_env = ExecEnv::Wsl { distro: "Debian".into() };

        assert!(host.is_native_to(&ExecEnv::Host));
        assert!(!host.is_native_to(&ubuntu_env));
        assert!(ubuntu.is_native_to(&ubuntu_env));
        assert!(!ubuntu.is_native_to(&debian_env));
        assert!(!ubuntu.is_native_to(&ExecEnv::Host));
    }

    #[test]
    fn same_text_in_different_environments_is_a_different_path() {
        // Spec §11.3: a host path and a WSL path are never equal, whatever their text.
        let host = EnvPath::Host(PathBuf::from("/srv/app"));
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/srv/app".into() };
        assert_ne!(host, wsl);
    }

    #[test]
    fn untrusted_paths_are_validated() {
        // Spec §12.1: paths a kernel or distribution reports are untrusted.
        let wsl =
            |distro: &str, path: &str| EnvPath::Wsl { distro: distro.into(), path: path.into() };
        assert_eq!(EnvPath::Host(PathBuf::from("C:\\src\\app")).validate(), Ok(()));
        assert_eq!(wsl("Ubuntu-22.04", "/home/u").validate(), Ok(()));
        assert_eq!(wsl("Ubuntu_dev", "/").validate(), Ok(()));
        assert_eq!(EnvPath::Host(PathBuf::new()).validate(), Err(PathError::Empty));
        assert_eq!(
            EnvPath::Host(PathBuf::from("a".repeat(MAX_PATH_BYTES + 1))).validate(),
            Err(PathError::TooLong)
        );
        assert_eq!(
            EnvPath::Host(PathBuf::from("C:\\a\u{1b}]8;;x")).validate(),
            Err(PathError::ControlCharacter)
        );
        assert_eq!(wsl("Ubuntu", "/a\0b").validate(), Err(PathError::ControlCharacter));
        assert_eq!(wsl("Ubuntu", "home/u").validate(), Err(PathError::NotAbsolute));
        for bad in ["", "Ubu ntu", "a/b", "a\\b", "Übuntu", "x\n"] {
            assert_eq!(wsl(bad, "/").validate(), Err(PathError::BadDistro), "{bad:?}");
            assert_eq!(ExecEnv::Wsl { distro: bad.into() }.validate(), Err(PathError::BadDistro));
        }
        assert!(!is_valid_distro_name(&"d".repeat(MAX_DISTRO_NAME_BYTES + 1)));
        assert_eq!(ExecEnv::Host.validate(), Ok(()));
    }
}
