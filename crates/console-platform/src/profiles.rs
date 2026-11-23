//! Shell and profile detection (spec §10.5 "Profiles", §6.8 "Discovery", F-043).
//!
//! [`detect`] answers "which shells can this user start here, and which one opens by default"
//! (spec §17 Scenario A, F-001). It reads files, the environment, and on Windows the registry.
//! The one process it starts is `wsl.exe --list --verbose` (spec §6.10 "Discovery"), on Windows
//! only, only when the per-user `Lxss` registry key names registrations, and only for
//! [`WSL_LIST_TIMEOUT`]: `wsl.exe` can block for as long as the WSL service does. When it fails,
//! times out, or prints nothing usable, the distributions come from that `Lxss` key (the
//! fallback spec §6.10 names; `wsl_list`).
//!
//! Every rule lives in [`detect_with`], a pure function over a [`SystemView`], so the Windows,
//! Linux, and macOS rules are tested on every host (spec §11.1 rule 3). The real views are the
//! only `cfg`-gated code here.
//!
//! What a profile is and is not:
//!
//! * There is at most one profile per shell kind (`host:pwsh`, `host:git-bash`, …). When a
//!   shell is installed in several places, the first probe location wins; the order is
//!   documented on the rules.
//! * Shells are not tied to platforms (spec §11.1 rule 5): pwsh is detected on Linux and
//!   macOS, bash on Windows through Git for Windows, MSYS2, or WSL2.
//! * A WSL profile names the distribution only. Its shell is read inside the distribution by
//!   the session host (spec §6.8), so its program is empty and its family is
//!   [`ShellFamily::Other`].
//!
//! # Which environment detection reads
//!
//! [`detect`] reads the environment of the calling process. In a long-running daemon that
//! environment is as old as the daemon: a `PATH` changed since then (a shell installed, a
//! directory added) is not seen, and it can differ from the environment sessions are spawned
//! with, which is rebuilt at each spawn (spec §6.7). A caller that has the rebuilt environment
//! should pass it in: `detect_with(&HostSystem::with_env(vars), HostOs::current())`. Only
//! [`SystemView::env`] changes; files and the registry are always read live.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::time::Instant;

use console_domain::{ExecEnv, LaunchSpec};

#[cfg(unix)]
mod host_unix;
#[cfg(windows)]
mod host_win;
mod unix_rules;
mod win_rules;
mod wsl_list;

pub use wsl_list::{MAX_OUTPUT_BYTES as MAX_WSL_LIST_BYTES, WslListing};

/// How long `wsl.exe --list --verbose` may take before detection ends it and reads the
/// registry instead *(tunable)*.
pub const WSL_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(unix)]
use host_unix as host;
#[cfg(windows)]
use host_win as host;

/// The kind of shell a profile starts; selects the integration script (spec §11.1 rule 5:
/// integration is per shell, not per OS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellFamily {
    /// PowerShell 6 or later (`pwsh`), on any platform.
    Pwsh,
    /// Windows PowerShell 5.1 (`powershell.exe`).
    WindowsPowerShell,
    /// The Windows command interpreter (`cmd.exe`).
    Cmd,
    /// GNU Bash, including Git Bash and MSYS2.
    Bash,
    /// Zsh.
    Zsh,
    /// fish.
    Fish,
    /// Any other shell, and every WSL profile until the distribution reports its shell
    /// (spec §6.8).
    Other,
}

/// Where a detected profile comes from (spec §10.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProfileSource {
    /// A shell installed on the host OS.
    HostShell,
    /// The Bash that ships with Git for Windows.
    GitBash,
    /// The Bash of an MSYS2 installation.
    Msys2,
    /// A WSL distribution registered for this user (spec §6.8).
    Wsl,
}

/// One auto-detected profile (spec §10.5, F-043).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedProfile {
    /// Stable across runs and machines: `host:pwsh`, `host:powershell`, `host:cmd`,
    /// `host:git-bash`, `host:msys2`, `host:bash`, `host:zsh`, `host:fish`,
    /// `host:<login shell name>`, `wsl:<distribution>`.
    pub id: String,
    /// Display name, for example `PowerShell`, `Git Bash`, `Ubuntu (WSL)`.
    pub name: String,
    /// The shell kind. For WSL profiles: [`ShellFamily::Other`] (spec §6.8).
    pub family: ShellFamily,
    /// Where the profile comes from.
    pub source: ProfileSource,
    /// How to start it (spec §3.4). `env` is [`ExecEnv::Host`] with an absolute program, or
    /// [`ExecEnv::Wsl`] with an empty program. `cwd` is always `None`.
    pub launch: LaunchSpec,
    /// A display hint read from file or registry metadata; never obtained by running the
    /// shell. For Git Bash this is the Git for Windows version.
    pub version: Option<String>,
    /// True for profiles that exist but are not offered by default: utility distributions,
    /// WSL1 distributions (spec §2.3), distributions that are not fully installed.
    pub hidden: bool,
    /// A short remark for the profile list, for example `WSL1 is not supported`.
    pub note: Option<String>,
}

/// The result of profile detection (spec §10.5).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Detection {
    /// Detected profiles in a deterministic order: the default candidates first.
    pub profiles: Vec<DetectedProfile>,
    /// The profile a new surface uses when the user has not chosen one (spec §10.5). It always
    /// names a visible entry of `profiles`. `None`: no startable shell was found.
    pub default_id: Option<String>,
    /// Things that were skipped or look wrong (a malformed registry value, an unusable login
    /// shell). Detection never fails because of them.
    pub warnings: Vec<String>,
}

/// The host operating system whose detection rules apply (spec §10.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostOs {
    /// Windows 10 or later.
    Windows,
    /// Linux.
    Linux,
    /// macOS.
    MacOs,
}

impl HostOs {
    /// The operating system this binary was built for.
    #[must_use]
    pub fn current() -> HostOs {
        if cfg!(windows) {
            HostOs::Windows
        } else if cfg!(target_os = "macos") {
            HostOs::MacOs
        } else {
            HostOs::Linux
        }
    }
}

/// A registry root that detection reads (Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RegHive {
    /// `HKEY_CURRENT_USER`.
    CurrentUser,
    /// `HKEY_LOCAL_MACHINE`.
    LocalMachine,
}

/// A registry value as detection sees it (Windows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegValue {
    /// `REG_SZ` or `REG_EXPAND_SZ` (not expanded).
    String(String),
    /// `REG_DWORD`.
    Dword(u32),
    /// A value of any other type, or one that could not be decoded.
    Other,
}

/// What detection may ask about the system. Every method but [`SystemView::wsl_list`] is a
/// cheap, read-only query that starts no process and waits on no service (spec §10.5).
///
/// Paths are strings in the syntax of the [`HostOs`] passed to [`detect_with`], so Windows
/// rules can be exercised on a Unix host and the reverse.
pub trait SystemView {
    /// The value of an environment variable. Names are case-insensitive on Windows.
    fn env(&self, name: &str) -> Option<String>;
    /// True when `path` names a file that can be started: an existing file (on Windows this
    /// includes app execution aliases; on Unix it needs an execute bit), never a directory.
    fn file_exists(&self, path: &str) -> bool;
    /// The names of the subdirectories of `path`; empty when it does not exist.
    fn dir_entries(&self, path: &str) -> Vec<String>;
    /// The product version in the file's metadata, when the platform stores one.
    fn file_version(&self, path: &str) -> Option<String>;
    /// One registry value. `None`: the key or the value does not exist (always on Unix).
    fn registry_value(&self, hive: RegHive, key: &str, name: &str) -> Option<RegValue>;
    /// The names of a key's subkeys. `None`: the key does not exist (always on Unix).
    fn registry_subkeys(&self, hive: RegHive, key: &str) -> Option<Vec<String>>;
    /// The current user's shell from the passwd database (Unix). `None` on Windows.
    fn passwd_shell(&self) -> Option<String>;
    /// The text of `/etc/shells` (Unix). `None`: the file does not exist.
    fn etc_shells(&self) -> Option<String>;
    /// True when the drive letter (`'A'..='Z'`) names a fixed local volume (Windows). False
    /// for network, removable, and optical drives, and for letters without a volume: a file
    /// query on those can block for as long as a server or a device does. The Windows rules
    /// ask this before any other query about a path on that drive. Always false on Unix.
    fn is_local_drive(&self, letter: char) -> bool;
    /// Runs `wsl.exe --list --verbose` from the Windows system directory (never a name looked
    /// up on `PATH`), with no window and no input, for at most [`WSL_LIST_TIMEOUT`], reading at
    /// most [`MAX_WSL_LIST_BYTES`] of its output (spec §6.10 "Discovery"). The Windows rules
    /// ask it only when the per-user `Lxss` key names registrations. [`WslListing::NotRun`]
    /// where there is no WSL (by default).
    fn wsl_list(&self) -> WslListing {
        WslListing::NotRun
    }
}

/// The machine this process runs on, as a [`SystemView`]: the real filesystem, registry, and
/// passwd database, with either the process environment or an explicit one (spec §6.7: the
/// environment sessions are spawned with is rebuilt, and can differ from the daemon's own).
#[derive(Debug, Clone, Default)]
pub struct HostSystem {
    /// `None`: the environment of this process. Keys are in the form [`Self::env_key`] gives.
    env: Option<BTreeMap<String, String>>,
}

impl HostSystem {
    /// The real system with the environment of this process.
    #[must_use]
    pub fn new() -> Self {
        Self { env: None }
    }

    /// The real system with an explicit environment, for example the rebuilt login
    /// environment (spec §6.7). The process environment is then not consulted at all. Names
    /// compare without case on Windows; a name given twice keeps its last value.
    #[must_use]
    pub fn with_env<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let env = vars
            .into_iter()
            .map(|(name, value)| {
                let name = Self::env_key(&name.as_ref().to_string_lossy());
                (name, value.as_ref().to_string_lossy().into_owned())
            })
            .collect();
        Self { env: Some(env) }
    }

    /// The form in which variable names are compared: Windows ignores their case.
    fn env_key(name: &str) -> String {
        if cfg!(windows) { name.to_uppercase() } else { name.to_owned() }
    }
}

impl SystemView for HostSystem {
    fn env(&self, name: &str) -> Option<String> {
        match &self.env {
            Some(env) => env.get(&Self::env_key(name)).cloned(),
            // A name that is empty or has `=` or NUL cannot be a variable.
            None if name.is_empty() || name.contains(['=', '\0']) => None,
            None => std::env::var_os(name).map(|value| value.to_string_lossy().into_owned()),
        }
    }

    fn file_exists(&self, path: &str) -> bool {
        host::file_exists(path)
    }

    fn dir_entries(&self, path: &str) -> Vec<String> {
        host::dir_entries(path)
    }

    fn file_version(&self, path: &str) -> Option<String> {
        host::file_version(path)
    }

    fn registry_value(&self, hive: RegHive, key: &str, name: &str) -> Option<RegValue> {
        host::registry_value(hive, key, name)
    }

    fn registry_subkeys(&self, hive: RegHive, key: &str) -> Option<Vec<String>> {
        host::registry_subkeys(hive, key)
    }

    fn passwd_shell(&self) -> Option<String> {
        host::passwd_shell()
    }

    fn etc_shells(&self) -> Option<String> {
        host::etc_shells()
    }

    fn is_local_drive(&self, letter: char) -> bool {
        host::is_local_drive(letter)
    }

    fn wsl_list(&self) -> WslListing {
        host::wsl_list(WSL_LIST_TIMEOUT)
    }
}

/// Detects profiles on this machine (spec §10.5, F-043).
///
/// It reads files, the environment of this process, and on Windows the registry; on a Windows
/// machine with registered WSL distributions it runs `wsl.exe --list --verbose` for at most
/// [`WSL_LIST_TIMEOUT`] (module documentation). Call it off any thread that must stay
/// responsive, on first run and on demand. See the module documentation for when to pass an
/// explicit environment instead.
#[must_use]
pub fn detect() -> Detection {
    let started = Instant::now();
    let detection = detect_with(&HostSystem::new(), HostOs::current());
    for warning in &detection.warnings {
        tracing::warn!(warning = warning.as_str(), "profile detection");
    }
    tracing::debug!(
        profiles = detection.profiles.len(),
        default = detection.default_id.as_deref().unwrap_or(""),
        elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        "profile detection finished"
    );
    detection
}

/// The detection rules over an injected view of the system (spec §10.5).
///
/// Pure and deterministic: the same view gives the same result, ids are unique, and
/// `default_id` names a visible profile. It does not panic on any view.
#[must_use]
pub fn detect_with(system: &dyn SystemView, os: HostOs) -> Detection {
    match os {
        HostOs::Windows => win_rules::detect(system),
        HostOs::Linux | HostOs::MacOs => unix_rules::detect(system, os),
    }
}

/// Collects profiles while keeping the invariants of [`Detection`]: unique ids, and one
/// profile per executable.
struct Collector {
    os: HostOs,
    profiles: Vec<DetectedProfile>,
    warnings: Vec<String>,
}

impl Collector {
    fn new(os: HostOs) -> Self {
        Self { os, profiles: Vec::new(), warnings: Vec::new() }
    }

    fn warn(&mut self, warning: String) {
        self.warnings.push(warning);
    }

    /// Adds a profile unless its id is taken or the same executable is already listed
    /// (duplicates collapse to the first profile found).
    fn push(&mut self, profile: DetectedProfile) {
        if self.profiles.iter().any(|known| known.id == profile.id) {
            self.warn(format!("profile id {:?} was detected twice; kept the first", profile.id));
            return;
        }
        if profile.launch.env == ExecEnv::Host {
            let key = self.program_key(&profile.launch.program);
            let duplicate = self.profiles.iter().any(|known| {
                known.launch.env == ExecEnv::Host && self.program_key(&known.launch.program) == key
            });
            if duplicate {
                return;
            }
        }
        self.profiles.push(profile);
    }

    /// The form in which two host program paths are compared.
    fn program_key(&self, program: &str) -> String {
        match self.os {
            HostOs::Windows => win_rules::path_key(program),
            HostOs::Linux | HostOs::MacOs => program.to_owned(),
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.profiles.iter().any(|profile| profile.id == id)
    }

    /// Finishes with the spec's default when it was found. Otherwise the first visible profile
    /// becomes the default, with a warning, so a new surface can still open a shell.
    fn finish(mut self, preferred: &[&str]) -> Detection {
        let mut default_id =
            preferred.iter().find(|id| self.contains(id)).map(|id| (*id).to_owned());
        if default_id.is_none() {
            default_id = self.profiles.iter().find(|p| !p.hidden).map(|p| p.id.clone());
            if let Some(id) = &default_id {
                self.warn(format!("the usual default shell was not found; defaulting to {id:?}"));
            }
        }
        Detection { profiles: self.profiles, default_id, warnings: self.warnings }
    }
}

/// A profile for a shell on the host OS.
fn host_profile(
    id: &str,
    name: &str,
    family: ShellFamily,
    source: ProfileSource,
    program: String,
    args: &[&str],
) -> DetectedProfile {
    DetectedProfile {
        id: id.to_owned(),
        name: name.to_owned(),
        family,
        source,
        launch: LaunchSpec {
            env: ExecEnv::Host,
            program,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            env_overrides: Vec::new(),
        },
        version: None,
        hidden: false,
        note: None,
    }
}

/// A version string fit for display: trimmed, short, and free of control characters.
fn clean_version(raw: &str) -> Option<String> {
    let version = raw.trim();
    let usable =
        !version.is_empty() && version.len() <= 64 && !version.chars().any(char::is_control);
    usable.then(|| version.to_owned())
}
