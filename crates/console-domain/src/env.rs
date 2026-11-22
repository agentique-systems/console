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

    /// Checks that a valid path ([`EnvPath::validate`]) is absolute, as every path a
    /// translation takes must be (spec §13.4; client.md "Paths and links"): on the host
    /// drive-absolute (`C:\…`, `C:/…`), a UNC or device path (`\\server\…`), or POSIX-absolute
    /// (`/…`); in a WSL2 distribution `/…`. A relative path (`notes.md`, `..\x`, `C:x`, `\x`) or
    /// an option-like one (`-u`) is [`PathError::NotAbsolute`], so the agent is never handed one.
    pub fn check_absolute(&self) -> Result<(), PathError> {
        self.validate()?;
        match self {
            EnvPath::Host(path) => match host_form(path.to_str().unwrap_or_default()) {
                HostForm::Relative => Err(PathError::NotAbsolute),
                HostForm::Drive | HostForm::Posix | HostForm::Network => Ok(()),
            },
            // `validate` checks that a WSL path starts with `/`.
            EnvPath::Wsl { .. } => Ok(()),
        }
    }

    /// Checks that this is a file of this machine that the host opens on the user's click, after
    /// percent-decoding (spec §12.2 "Links": `file` links of local kernels open without
    /// confirmation; §13.4). It must be a valid absolute host path ([`EnvPath::check_absolute`])
    /// that is drive-absolute (`C:\…`, `C:/…`) or POSIX-absolute (`/…`), never a network or device
    /// path: none that starts with two separators, of either kind or mixed (`\\server\…`,
    /// `//server/…`, `\/server`, `/\server`, `\\?\UNC\…`, `\\.\…`, `\\?\…`), which Windows would
    /// open over the network (an SMB connection, NTLM credentials) or as a device. The one
    /// exception is `\\wsl.localhost\<distro>\…` and `\\wsl$\<distro>\…` for `own_distro`, the WSL2
    /// distribution of the kernel that printed the link, with no `..` component.
    /// [`PathError::NotLocal`] otherwise; a WSL path is never one the host opens.
    pub fn check_local_file(&self, own_distro: Option<&str>) -> Result<(), PathError> {
        self.check_absolute()?;
        let EnvPath::Host(path) = self else { return Err(PathError::NotLocal) };
        let text = path.to_str().unwrap_or_default();
        match host_form(text) {
            HostForm::Drive | HostForm::Posix => Ok(()),
            HostForm::Network if own_distro.is_some_and(|own| is_own_distro_path(text, own)) => {
                Ok(())
            }
            HostForm::Network => Err(PathError::NotLocal),
            HostForm::Relative => Err(PathError::NotAbsolute),
        }
    }
}

/// How a host path is anchored ([`EnvPath::check_absolute`], [`EnvPath::check_local_file`]). The
/// rules hold for every host, so the daemon, a client, and a session host of any platform agree.
enum HostForm {
    /// `X:\…` or `X:/…`.
    Drive,
    /// Two separators first, of either kind: a UNC or device path (`\\server\…`, `//server/…`,
    /// `\\?\…`, `\\.\…`, mixed `\/…`).
    Network,
    /// One `/` first: POSIX-absolute (on Windows, the current drive's root).
    Posix,
    /// Anything else: relative to something (`a`, `..\a`, `C:a`, `\a`, `-u`).
    Relative,
}

fn host_form(text: &str) -> HostForm {
    let separator = |b: u8| b == b'/' || b == b'\\';
    match text.as_bytes() {
        [a, b, ..] if separator(*a) && separator(*b) => HostForm::Network,
        [b'/', ..] => HostForm::Posix,
        [drive, b':', slash, ..] if drive.is_ascii_alphabetic() && separator(*slash) => {
            HostForm::Drive
        }
        _ => HostForm::Relative,
    }
}

/// Whether `text` is `\\wsl.localhost\<own>` or `\\wsl$\<own>`, alone or followed by `\` and a
/// path without a `..` component: a file of the kernel's own WSL2 distribution as the host
/// opens it (spec §13.4). Names compare without regard to ASCII case, as Windows compares them.
fn is_own_distro_path(text: &str, own: &str) -> bool {
    let Some(rest) = text.strip_prefix("\\\\") else { return false };
    let mut parts = rest.split('\\');
    let server = parts.next().unwrap_or_default();
    let distro = parts.next().unwrap_or_default();
    let wsl = server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$");
    wsl && is_valid_distro_name(own)
        && distro.eq_ignore_ascii_case(own)
        && !rest.split(['\\', '/']).any(|part| part == "..")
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
    /// The path is not absolute where it must be ([`EnvPath::check_absolute`]); a WSL path
    /// always must.
    #[error("path is not absolute")]
    NotAbsolute,
    /// The path is not a file of this machine that the host may open: a network or device path,
    /// or a path of a distribution ([`EnvPath::check_local_file`]).
    #[error("not a local file: a network, device, or foreign path")]
    NotLocal,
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

    fn host(text: &str) -> EnvPath {
        EnvPath::Host(PathBuf::from(text))
    }

    #[test]
    fn a_translation_takes_only_absolute_paths() {
        // Client.md "Paths and links": the agent is never handed a relative or option-like path.
        for absolute in [r"C:\src\app", "C:/src", r"\\server\share\x", "/home/u", "/"] {
            assert_eq!(host(absolute).check_absolute(), Ok(()), "{absolute:?}");
        }
        for relative in ["notes.md", r"..\x", "C:x", r"\x", "-u", "--", "C:"] {
            assert_eq!(
                host(relative).check_absolute(),
                Err(PathError::NotAbsolute),
                "{relative:?}"
            );
        }
        assert_eq!(host("").check_absolute(), Err(PathError::Empty));
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c".into() };
        assert_eq!(wsl.check_absolute(), Ok(()));
        let option = EnvPath::Wsl { distro: "Ubuntu".into(), path: "-u".into() };
        assert_eq!(option.check_absolute(), Err(PathError::NotAbsolute));
    }

    #[test]
    fn a_link_never_opens_a_network_or_device_path() {
        // Spec §12.2 "Links": a click on `file:////evil/share/doc.pdf` or
        // `file:///%5C%5Cevil%5Cshare%5Cdoc.pdf` must not connect to `\\evil` (the paths below are
        // what those URIs decode to, with and without the leading slash of a drive path).
        for local in [r"C:\Users\dev\notes.md", "C:/Users/dev/notes.md", "/home/dev/notes.md", "/"]
        {
            assert_eq!(host(local).check_local_file(None), Ok(()), "{local:?}");
            assert_eq!(host(local).check_local_file(Some("Ubuntu")), Ok(()), "{local:?}");
        }
        for network in [
            r"\\evil\share\doc.pdf",
            "//evil/share/doc.pdf",
            r"/\\evil\share\doc.pdf",
            r"\/evil/share",
            r"/\evil\share",
            r"\\?\UNC\evil\share\doc.pdf",
            r"//?/UNC/evil/share",
            r"\\.\pipe\x",
            r"\\.\C:\x",
            r"\\?\C:\x",
            r"\\localhost\C$\x",
            "///evil/share",
        ] {
            assert_eq!(
                host(network).check_local_file(None),
                Err(PathError::NotLocal),
                "{network:?}"
            );
            assert_eq!(
                host(network).check_local_file(Some("Ubuntu")),
                Err(PathError::NotLocal),
                "{network:?}"
            );
        }
        for relative in [r"\??\UNC\evil\share", "evil", r"C:evil"] {
            assert_eq!(host(relative).check_local_file(None), Err(PathError::NotAbsolute));
        }
        // The kernel's own distribution, and only it.
        let own = r"\\wsl.localhost\Ubuntu\home\dev\notes.md";
        assert_eq!(host(own).check_local_file(Some("Ubuntu")), Ok(()));
        assert_eq!(host(r"\\WSL$\ubuntu\home").check_local_file(Some("Ubuntu")), Ok(()));
        assert_eq!(host(r"\\wsl.localhost\Ubuntu").check_local_file(Some("Ubuntu")), Ok(()));
        for foreign in [
            (own, None),
            (own, Some("Debian")),
            (r"\\wsl.localhost\Ubuntu-2\x", Some("Ubuntu")),
            (r"\\wsl.localhost\Ubuntu\..\..\evil\share", Some("Ubuntu")),
            (r"\\wsl.localhost\Ubuntu/../../evil/share", Some("Ubuntu")),
            ("//wsl.localhost/Ubuntu/home", Some("Ubuntu")),
            (r"\\wsl.localhost.evil\Ubuntu\x", Some("Ubuntu")),
        ] {
            assert_eq!(host(foreign.0).check_local_file(foreign.1), Err(PathError::NotLocal));
        }
        let inside = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home".into() };
        assert_eq!(inside.check_local_file(Some("Ubuntu")), Err(PathError::NotLocal));
    }
}
