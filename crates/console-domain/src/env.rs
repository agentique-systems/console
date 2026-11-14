//! Execution environments, environment-tagged paths, and launch specs (spec §3.1, §3.4, §11.3).

use std::path::PathBuf;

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
}
