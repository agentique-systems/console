//! Installing, verifying, and starting `console-wsl-agent` in a distribution (spec §6.10, §6.8
//! "versioned paths", §12.1; ADR-116).
//!
//! "The agent is copied into a per-user directory in the distribution under a versioned name
//! and verified against a checksum before every start, because the distribution's filesystem is
//! user-writable. It runs as the distribution's default user (or the profile's user), never as
//! root." (spec §6.10)
//!
//! This module only *describes* the commands (argument lists for `wsl.exe`) and reads their
//! output; nothing here starts a process (`console_pty::wsl_launch` does).
//!
//! # Commands are argument lists, never command lines
//!
//! ```text
//! wsl.exe --distribution <name> [--user <user>] --exec /bin/sh -c <script> sh <file name>   (check, install, cleanup)
//! wsl.exe --distribution <name> [--user <user>] --exec <home>/.local/share/console/<file name>   (start)
//! ```
//!
//! `--exec` runs the program without a shell of the distribution's choosing. Each `<script>` is
//! a **constant** of this module; no value is ever pasted into it. The variable parts are
//! separate arguments: the distribution name, the user name, and the file name, validated
//! ([`PlanError`]) to a character set without whitespace, quotes, or shell metacharacters, none
//! starting with `-`. The file name reaches a script as `$1`. The scripts contain no `"`, `'`,
//! `\`, or line break, so they survive any quoting between here and the distribution, and they
//! start with `set -f; IFS=`, so an unquoted `$HOME` or `$1` is exactly one word.
//!
//! # Never as root
//!
//! 1. `--user root` and numeric users are refused when the arguments are built.
//! 2. Every script first checks `id -u` and exits with [`EXIT_ROOT`] when it is 0 or not a
//!    number, before it reads or writes anything; [`CheckOutcome::Root`] then ends the start.
//! 3. The agent itself refuses to serve as root (A-1 `Refused`).
//!
//! # Where the agent is installed
//!
//! `$HOME/.local/share/console/console-wsl-agent-<version>-<arch>-<first 16 hex digits of the
//! SHA-256>`, directory and file mode 0700. The name carries the checksum, so two builds with
//! the same version never share a file, and an installed file is never overwritten with other
//! content (spec §6.8: an update never replaces a binary a running process uses). Old copies are
//! removed by [`cleanup_args`] when no process executes them.
//!
//! # Verification before every start
//!
//! The check streams the installed file to the session host, which hashes it itself (no tool of
//! the distribution compares anything): `uname -m`, `$HOME`, the file's size, and its bytes,
//! read through one open descriptor ([`CheckReader`]). Only a byte-exact copy of the agent the
//! host ships is started, with `--exec` and the absolute path (spec §6.10).
//!
//! **Between the check and the start** the file is not locked: a process of the same user
//! inside the distribution could replace it in the moment between the two commands. The check
//! protects against corruption, a stale or truncated copy, and a copy changed at rest; it does
//! not protect against code already running as the user, which could equally edit the shell's
//! rc files or attach to the agent. Spec §12.1 places the agent in exactly that zone ("trusted
//! relay in a user-writable environment"), and everything it reports is untrusted. ADR-116.

use std::fmt;

use sha2::{Digest, Sha256};

use crate::distro::{DistroNameError, validate_distro_name};

/// CPU architectures the agent is built for (spec §13.5: x86_64 and aarch64, musl).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentArch {
    /// `x86_64-unknown-linux-musl`.
    X86_64,
    /// `aarch64-unknown-linux-musl`.
    Aarch64,
}

impl AgentArch {
    /// Both, in a fixed order.
    pub const ALL: [AgentArch; 2] = [AgentArch::X86_64, AgentArch::Aarch64];

    /// The name in the installed file name; also what `uname -m` prints.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }

    /// The Rust target the agent is built for.
    #[must_use]
    pub const fn target(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-unknown-linux-musl",
            Self::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }

    /// The architecture of the distributions of this Windows machine: WSL2 runs distributions
    /// of the machine's own architecture.
    #[must_use]
    pub fn of_this_machine() -> Option<AgentArch> {
        AgentArch::parse(std::env::consts::ARCH.as_bytes())
    }

    /// Reads an architecture name as `uname -m` prints it (`arm64` is accepted for aarch64).
    /// The text comes from the distribution: only the known names are accepted.
    #[must_use]
    pub fn parse(text: &[u8]) -> Option<AgentArch> {
        match text.trim_ascii() {
            b"x86_64" => Some(AgentArch::X86_64),
            b"aarch64" | b"arm64" => Some(AgentArch::Aarch64),
            _ => None,
        }
    }
}

/// One build of the agent, as the session host ships it.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentBinary {
    /// The architecture it was built for.
    pub arch: AgentArch,
    /// Its version, part of the installed file name.
    pub version: String,
    /// The SHA-256 of [`bytes`](Self::bytes).
    pub sha256: [u8; 32],
    /// The binary.
    pub bytes: Vec<u8>,
}

impl fmt::Debug for AgentBinary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentBinary")
            .field("arch", &self.arch)
            .field("version", &self.version)
            .field("sha256", &hex(&self.sha256))
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl AgentBinary {
    /// The agent in `bytes`, built for `arch`, of `version` (ASCII letters, digits, `.`, `_`,
    /// `+`, `-`, starting with a letter or digit, at most 64 characters). Its checksum is
    /// computed here, from the bytes the host will install.
    pub fn new(arch: AgentArch, version: &str, bytes: Vec<u8>) -> Result<AgentBinary, PlanError> {
        let valid = !version.is_empty()
            && version.len() <= 64
            && version.chars().all(|ch| is_name_char(ch) || ch == '+')
            && version.starts_with(|ch: char| ch.is_ascii_alphanumeric());
        if !valid {
            return Err(PlanError::InvalidVersion { version: version.to_owned() });
        }
        Ok(AgentBinary { arch, version: version.to_owned(), sha256: sha256(&bytes), bytes })
    }

    /// The versioned, content-addressed name of the installed file.
    #[must_use]
    pub fn file_name(&self) -> String {
        format!(
            "{AGENT_FILE_PREFIX}{}-{}-{}",
            self.version,
            self.arch.as_str(),
            hex(&self.sha256[..8])
        )
    }
}

/// The distribution, and the user the commands run as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WslTarget<'a> {
    /// The distribution (`--distribution <name>`).
    pub distro: &'a str,
    /// The user the profile names; `None` is the distribution's default user. `root` is
    /// refused.
    pub user: Option<&'a str>,
}

/// Why the arguments could not be built, or a value from the distribution was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// The distribution name is not one WSL would register.
    #[error(transparent)]
    Distro(#[from] DistroNameError),
    /// The distribution name starts with `-` and could be read as an option of `wsl.exe`.
    #[error("the distribution name {name:?} starts with `-`")]
    DistroLooksLikeOption {
        /// The refused name.
        name: String,
    },
    /// The user name is empty, too long, starts with `-`, is numeric, or contains a character
    /// outside ASCII letters, digits, `.`, `_`, `-`.
    #[error("the user name {user:?} cannot be passed to wsl.exe safely")]
    InvalidUser {
        /// The refused name.
        user: String,
    },
    /// The agent never runs as root (spec §6.10).
    #[error("the agent never runs as root")]
    RootUser,
    /// The version cannot be part of a file name.
    #[error("the agent version {version:?} cannot be part of a file name")]
    InvalidVersion {
        /// The refused version.
        version: String,
    },
    /// The home directory the distribution reported is not an absolute path of printable
    /// characters of at most [`MAX_HOME`] bytes.
    #[error("the distribution's home directory is not usable")]
    BadHome,
    /// A working directory or program for the fallback that cannot be passed safely.
    #[error("the {0} cannot be passed to wsl.exe")]
    BadArgument(&'static str),
}

/// SHA-256 of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Lower-case hexadecimal.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Directory of the installed agents, relative to `$HOME` inside the distribution.
pub const INSTALL_DIR: &str = ".local/share/console";

/// Prefix of every installed agent file. [`cleanup_args`] only ever touches files with it.
pub const AGENT_FILE_PREFIX: &str = "console-wsl-agent-";

/// Longest home directory accepted from the distribution.
pub const MAX_HOME: usize = 1024;

/// The interpreter of the constant scripts.
const SH: &str = "/bin/sh";

/// Exit status of the check when no agent is installed under the name.
pub const EXIT_NOT_INSTALLED: i32 = 95;

/// Exit status of every script when the effective user is root, or cannot be determined.
pub const EXIT_ROOT: i32 = 96;

/// Exit status of every script when `$HOME` is not an absolute path.
pub const EXIT_NO_HOME: i32 = 97;

/// Exit status of the install script when the file could not be written.
pub const EXIT_WRITE_FAILED: i32 = 98;

// The scripts. Constants: nothing is ever formatted into them. No `"`, `'`, `\`, or line break
// (module documentation). Every script starts with the same guard:
//
// - `set -f; IFS=`: every unquoted expansion is exactly one word;
// - `case x$(id -u) in x0|x|x*[!0-9]*) exit 96`: stop when the effective user is root, and also
//   when `id` prints nothing or something that is not a number (fail closed);
// - `case $HOME in /*)`: stop when `$HOME` is unset or relative.
macro_rules! guarded {
    ($body:literal) => {
        concat!(
            "set -f; IFS=; case x$(id -u) in x0|x|x*[!0-9]*) exit 96;; esac; \
             case $HOME in /*) ;; *) exit 97;; esac; ",
            $body
        )
    };
}

/// Prints the architecture and `$HOME`, one per line; then, if the agent `$1` is installed, its
/// size and its bytes, both read through descriptor 3 (`/proc/self/fd/3` is opened anew for
/// each, so both read the same file from its start, even if the name is replaced meanwhile).
pub const CHECK_SCRIPT: &str = guarded!(
    "uname -m; printf %s $HOME; echo; f=$HOME/.local/share/console/$1; [ -f $f ] || exit 95; \
     exec 3<$f || exit 95; wc -c </proc/self/fd/3 || exit 95; cat /proc/self/fd/3 || exit 95"
);

/// Reads the agent from standard input into a temporary file in the install directory, makes
/// it executable for the user only, and renames it to `$1`. The rename is atomic, so `$1` is
/// never a partly written file, and a running agent of the same name keeps its own file.
pub const INSTALL_SCRIPT: &str = guarded!(
    "umask 077; d=$HOME/.local/share/console; mkdir -p $d || exit 98; t=$d/.$1.$$; \
     cat >$t && chmod 700 $t && mv -f $t $d/$1 || { rm -f $t; exit 98; }"
);

/// Removes every installed agent other than `$1` that no process is executing (spec §6.8 "old
/// versions are garbage-collected when unused"). Pathname expansion is switched on only for the
/// two constant patterns and off again before a file name is used.
pub const CLEANUP_SCRIPT: &str = guarded!(
    "cd $HOME/.local/share/console || exit 0; k=$1; set +f; \
     for f in console-wsl-agent-*; do set -f; \
     [ -f $f ] || continue; [ $f = $k ] && continue; u=0; set +f; \
     for e in /proc/[0-9]*/exe; do set -f; [ $e -ef $f ] && u=1 && break; done; set -f; \
     [ $u = 0 ] && rm -f ./$f; done; exit 0"
);

/// Why the session runs in fallback mode, `wsl.exe` under ConPTY (spec §6.10 "Fallback").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FallbackReason {
    /// The session host has no agent binary for this machine's architecture.
    NotShipped,
    /// The distribution reported another architecture than the agent's.
    ArchUnsupported,
    /// The commands would run as root, and the agent never does (spec §6.10).
    RootUser,
    /// The distribution could not run the check (`wsl.exe` failed, no `/bin/sh`, no `$HOME`).
    CheckFailed,
    /// The agent could not be written into the distribution.
    InstallFailed,
    /// The copy just installed does not match the agent the host ships.
    ChecksumMismatch,
    /// The verified agent did not start or did not complete its hello.
    LaunchFailed,
}

impl FallbackReason {
    /// A short text for the log and the surface.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotShipped => "no agent binary ships for this machine",
            Self::ArchUnsupported => "no agent for the distribution's architecture",
            Self::RootUser => "the distribution's user is root",
            Self::CheckFailed => "the distribution could not check the agent",
            Self::InstallFailed => "the agent could not be installed",
            Self::ChecksumMismatch => "the installed agent does not match its checksum",
            Self::LaunchFailed => "the agent did not start",
        }
    }
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')
}

/// `--distribution <name> [--user <user>]`, validated.
fn base(target: &WslTarget<'_>) -> Result<Vec<String>, PlanError> {
    validate_distro_name(target.distro)?;
    if target.distro.starts_with('-') {
        return Err(PlanError::DistroLooksLikeOption { name: target.distro.to_owned() });
    }
    let mut args = vec!["--distribution".to_owned(), target.distro.to_owned()];
    if let Some(user) = target.user {
        let valid = !user.is_empty()
            && user.len() <= 32
            && user.chars().all(is_name_char)
            && !user.starts_with('-')
            && !user.bytes().all(|byte| byte.is_ascii_digit());
        if !valid {
            return Err(PlanError::InvalidUser { user: user.to_owned() });
        }
        if user == "root" {
            return Err(PlanError::RootUser);
        }
        args.push("--user".to_owned());
        args.push(user.to_owned());
    }
    Ok(args)
}

fn script(target: &WslTarget<'_>, script: &str, file_name: &str) -> Result<Vec<String>, PlanError> {
    let mut args = base(target)?;
    args.extend(["--exec", SH, "-c", script, "sh", file_name].map(str::to_owned));
    Ok(args)
}

/// The arguments of `wsl.exe` that check the installed copy of the agent `file_name`
/// ([`AgentBinary::file_name`]): its output goes to a [`CheckReader`].
pub fn check_args(target: &WslTarget<'_>, file_name: &str) -> Result<Vec<String>, PlanError> {
    script(target, CHECK_SCRIPT, file_name)
}

/// The arguments that install the agent `file_name`; the binary goes to standard input.
pub fn install_args(target: &WslTarget<'_>, file_name: &str) -> Result<Vec<String>, PlanError> {
    script(target, INSTALL_SCRIPT, file_name)
}

/// The arguments that remove installed agents other than `file_name` that nothing executes.
/// Its failure is harmless.
pub fn cleanup_args(target: &WslTarget<'_>, file_name: &str) -> Result<Vec<String>, PlanError> {
    script(target, CLEANUP_SCRIPT, file_name)
}

/// Checks a home directory the distribution reported (untrusted): absolute, printable, at most
/// [`MAX_HOME`] bytes. Returns it without a trailing `/`.
pub fn checked_home(home: &[u8]) -> Result<String, PlanError> {
    let text = std::str::from_utf8(home).map_err(|_| PlanError::BadHome)?;
    if !text.starts_with('/') || text.len() > MAX_HOME || text.chars().any(char::is_control) {
        return Err(PlanError::BadHome);
    }
    let trimmed = text.trim_end_matches('/');
    Ok(if trimmed.is_empty() { String::new() } else { trimmed.to_owned() })
}

/// The absolute path of the installed agent `file_name` below `home` (from a
/// [`CheckOutcome::Verified`]).
#[must_use]
pub fn agent_path(home: &str, file_name: &str) -> String {
    format!("{home}/{INSTALL_DIR}/{file_name}")
}

/// The arguments that start the verified agent: `--exec <agent path>` (spec §6.10), no shell.
pub fn start_args(
    target: &WslTarget<'_>,
    home: &str,
    file_name: &str,
) -> Result<Vec<String>, PlanError> {
    let mut args = base(target)?;
    args.push("--exec".to_owned());
    args.push(agent_path(&checked_home(home.as_bytes())?, file_name));
    Ok(args)
}

/// The arguments of the fallback (spec §6.10): `wsl.exe` itself under ConPTY, at Raw level.
/// Without a program, the user's login shell in `cwd` (a path in the distribution); with one,
/// that program and its arguments through `--exec`.
pub fn fallback_args(
    target: &WslTarget<'_>,
    cwd: Option<&str>,
    program: Option<(&str, &[String])>,
) -> Result<Vec<String>, PlanError> {
    let mut args = base(target)?;
    if let Some(cwd) = cwd {
        if !cwd.starts_with('/') || cwd.chars().any(char::is_control) {
            return Err(PlanError::BadArgument("working directory"));
        }
        args.push("--cd".to_owned());
        args.push(cwd.to_owned());
    }
    if let Some((program, program_args)) = program {
        let printable = |text: &str| !text.chars().any(|ch| ch == '\0');
        if program.is_empty() || program.starts_with('-') || !printable(program) {
            return Err(PlanError::BadArgument("program"));
        }
        if !program_args.iter().all(|arg| printable(arg)) {
            return Err(PlanError::BadArgument("argument"));
        }
        args.push("--exec".to_owned());
        args.push(program.to_owned());
        args.extend(program_args.iter().cloned());
    }
    Ok(args)
}

/// What the check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The installed copy is byte for byte the agent: start it from `home`.
    Verified {
        /// The user's home directory, checked ([`checked_home`]).
        home: String,
    },
    /// No copy, or not the agent: install it, then check again.
    Install {
        /// The user's home directory, checked.
        home: String,
    },
    /// The commands run as root.
    Root,
    /// The distribution is of another architecture than the agent.
    ArchMismatch,
    /// The check did not run as it should (`wsl.exe` failed, no `/bin/sh`, a bad home).
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Arch,
    Home,
    Size,
    Body,
    /// More than the announced size, or a bad header: the copy is not the agent.
    Refused,
}

/// Reads the output of the check for one [`AgentBinary`] and decides ([`CheckReader::finish`]).
/// Hashes exactly the announced bytes; memory use is bounded (header lines at most
/// [`MAX_HOME`] bytes).
#[derive(Clone)]
pub struct CheckReader {
    part: Part,
    line: Vec<u8>,
    arch: Option<AgentArch>,
    arch_ok: bool,
    home: Option<String>,
    expected_arch: AgentArch,
    expected_sha256: [u8; 32],
    expected_len: u64,
    announced: Option<u64>,
    hasher: Sha256,
    seen: u64,
}

impl fmt::Debug for CheckReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckReader")
            .field("part", &self.part)
            .field("arch", &self.arch)
            .field("announced", &self.announced)
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

impl CheckReader {
    /// A reader for the check of `agent`.
    #[must_use]
    pub fn new(agent: &AgentBinary) -> CheckReader {
        CheckReader {
            part: Part::Arch,
            line: Vec::new(),
            arch: None,
            arch_ok: false,
            home: None,
            expected_arch: agent.arch,
            expected_sha256: agent.sha256,
            expected_len: u64::try_from(agent.bytes.len()).unwrap_or(u64::MAX),
            announced: None,
            hasher: Sha256::new(),
            seen: 0,
        }
    }

    /// Feeds the next bytes of the check's standard output.
    pub fn feed(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            match self.part {
                Part::Refused => return,
                Part::Arch | Part::Home | Part::Size => {
                    let limit = if self.part == Part::Home { MAX_HOME } else { 64 };
                    let Some(end) = bytes.iter().position(|byte| *byte == b'\n') else {
                        self.line.extend_from_slice(bytes);
                        if self.line.len() > limit {
                            self.part = Part::Refused;
                        }
                        return;
                    };
                    self.line.extend_from_slice(&bytes[..end]);
                    bytes = &bytes[end + 1..];
                    if self.line.len() > limit {
                        self.part = Part::Refused;
                        return;
                    }
                    let line = std::mem::take(&mut self.line);
                    self.part = match self.part {
                        Part::Arch => {
                            self.arch = AgentArch::parse(&line);
                            self.arch_ok = self.arch == Some(self.expected_arch);
                            Part::Home
                        }
                        Part::Home => {
                            self.home = checked_home(&line).ok();
                            Part::Size
                        }
                        _ => {
                            let size = std::str::from_utf8(line.trim_ascii())
                                .ok()
                                .filter(|text| {
                                    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
                                })
                                .and_then(|text| text.parse::<u64>().ok());
                            match size {
                                Some(size) if size == self.expected_len => {
                                    self.announced = Some(size);
                                    Part::Body
                                }
                                _ => Part::Refused,
                            }
                        }
                    };
                }
                Part::Body => {
                    let missing = self.expected_len - self.seen;
                    let take = usize::try_from(missing).map_or(bytes.len(), |m| m.min(bytes.len()));
                    self.hasher.update(&bytes[..take]);
                    self.seen += take as u64;
                    bytes = &bytes[take..];
                    if !bytes.is_empty() {
                        self.part = Part::Refused;
                        return;
                    }
                }
            }
        }
    }

    /// The decision, from everything fed and the check's exit status.
    #[must_use]
    pub fn finish(self, exit_code: Option<i32>) -> CheckOutcome {
        if exit_code == Some(EXIT_ROOT) {
            return CheckOutcome::Root;
        }
        let Some(home) = self.home.clone() else { return CheckOutcome::Failed };
        if self.arch.is_none() {
            return CheckOutcome::Failed;
        }
        if !self.arch_ok {
            return CheckOutcome::ArchMismatch;
        }
        match (exit_code, self.part) {
            (Some(0), Part::Body) if self.seen == self.expected_len => {
                let digest: [u8; 32] = self.hasher.finalize().into();
                if digest == self.expected_sha256 {
                    CheckOutcome::Verified { home }
                } else {
                    CheckOutcome::Install { home }
                }
            }
            // A copy of another size, or with more bytes than announced, is not the agent,
            // however the check ended (its reader stops reading it: `wants_more`).
            (_, Part::Refused) => CheckOutcome::Install { home },
            // No copy, or one cut short: install it.
            (Some(0 | EXIT_NOT_INSTALLED), _) => CheckOutcome::Install { home },
            _ => CheckOutcome::Failed,
        }
    }

    /// Whether more of the output can change the decision: `false` once the copy was refused
    /// (another size, trailing bytes, a header line too long), so that its reader can stop
    /// reading a large file that is not the agent.
    #[must_use]
    pub fn wants_more(&self) -> bool {
        self.part != Part::Refused
    }
}

/// How an install ended, from its exit status.
pub fn install_result(exit_code: Option<i32>) -> Result<(), FallbackReason> {
    match exit_code {
        Some(0) => Ok(()),
        Some(EXIT_ROOT) => Err(FallbackReason::RootUser),
        _ => Err(FallbackReason::InstallFailed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(bytes: &[u8]) -> AgentBinary {
        AgentBinary::new(AgentArch::X86_64, "0.1.0", bytes.to_vec()).unwrap()
    }

    fn target() -> WslTarget<'static> {
        WslTarget { distro: "Ubuntu-24.04", user: None }
    }

    /// The check's output for `bytes` as a POSIX shell prints it.
    fn output(arch: &str, home: &str, bytes: Option<&[u8]>) -> Vec<u8> {
        let mut out = format!("{arch}\n{home}\n").into_bytes();
        if let Some(bytes) = bytes {
            out.extend_from_slice(format!("{}\n", bytes.len()).as_bytes());
            out.extend_from_slice(bytes);
        }
        out
    }

    fn check(agent: &AgentBinary, out: &[u8], code: Option<i32>, chunk: usize) -> CheckOutcome {
        let mut reader = CheckReader::new(agent);
        for piece in out.chunks(chunk.max(1)) {
            reader.feed(piece);
        }
        reader.finish(code)
    }

    #[test]
    fn the_installed_name_is_versioned_and_content_addressed() {
        let a = agent(b"one");
        let b = agent(b"two");
        assert!(a.file_name().starts_with("console-wsl-agent-0.1.0-x86_64-"));
        assert_eq!(a.file_name().len(), "console-wsl-agent-0.1.0-x86_64-".len() + 16);
        assert_ne!(a.file_name(), b.file_name());
        let long = "9".repeat(65);
        for version in ["", "-1", "1 2", "1/2", "1;rm", long.as_str()] {
            assert!(AgentBinary::new(AgentArch::X86_64, version, Vec::new()).is_err(), "{version}");
        }
        assert!(AgentBinary::new(AgentArch::Aarch64, "1.2.3+g1a2b-dirty_x", Vec::new()).is_ok());
    }

    #[test]
    fn only_known_architectures_are_accepted() {
        assert_eq!(AgentArch::parse(b"x86_64\n"), Some(AgentArch::X86_64));
        assert_eq!(AgentArch::parse(b"aarch64"), Some(AgentArch::Aarch64));
        assert_eq!(AgentArch::parse(b"arm64"), Some(AgentArch::Aarch64));
        let others: [&[u8]; 4] = [b"i686", b"armv7l", b"", b"x86_64 x"];
        for other in others {
            assert_eq!(AgentArch::parse(other), None);
        }
    }

    #[test]
    fn commands_pass_values_as_arguments_and_never_into_a_script() {
        let user = WslTarget { distro: "Ubuntu", user: Some("ada") };
        let args = check_args(&user, "console-wsl-agent-x").unwrap();
        assert_eq!(
            args,
            [
                "--distribution",
                "Ubuntu",
                "--user",
                "ada",
                "--exec",
                "/bin/sh",
                "-c",
                CHECK_SCRIPT,
                "sh",
                "console-wsl-agent-x"
            ]
        );
        for script in [CHECK_SCRIPT, INSTALL_SCRIPT, CLEANUP_SCRIPT] {
            assert!(!script.contains(['"', '\'', '\\', '\n', '\r']), "{script}");
            assert!(script.starts_with("set -f; IFS=; case x$(id -u)"), "{script}");
        }
        let start = start_args(&target(), "/home/ada/", "console-wsl-agent-x").unwrap();
        assert_eq!(
            start,
            [
                "--distribution",
                "Ubuntu-24.04",
                "--exec",
                "/home/ada/.local/share/console/console-wsl-agent-x"
            ]
        );
    }

    #[test]
    fn names_that_could_be_options_or_root_are_refused() {
        for distro in ["", "-d", "a b", "a;b", "..", "x/y"] {
            assert!(check_args(&WslTarget { distro, user: None }, "f").is_err(), "{distro}");
        }
        let long = "u".repeat(33);
        for user in ["", "-u", "0", "1000", "a b", "a$b", long.as_str()] {
            let result = check_args(&WslTarget { distro: "Ubuntu", user: Some(user) }, "f");
            assert!(matches!(result, Err(PlanError::InvalidUser { .. })), "{user}");
        }
        let root = check_args(&WslTarget { distro: "Ubuntu", user: Some("root") }, "f");
        assert_eq!(root, Err(PlanError::RootUser));
    }

    #[test]
    fn a_home_from_the_distribution_is_checked() {
        assert_eq!(checked_home(b"/home/ada").unwrap(), "/home/ada");
        assert_eq!(checked_home(b"/home/ada///").unwrap(), "/home/ada");
        assert_eq!(checked_home(b"/").unwrap(), "");
        assert_eq!(checked_home(b"/home/a b").unwrap(), "/home/a b");
        let bad: [&[u8]; 6] = [b"", b"home", b"~/x", b"/a\nb", b"/a\x1bb", b"/\xff"];
        for bad in bad {
            assert_eq!(checked_home(bad), Err(PlanError::BadHome), "{bad:?}");
        }
        assert!(checked_home(&[b'/'; MAX_HOME + 1]).is_err());
        assert_eq!(agent_path("", "f"), "/.local/share/console/f");
    }

    #[test]
    fn only_a_byte_exact_copy_is_verified() {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(5000).chain(*b"\r\n\0").collect();
        let agent = agent(&bytes);
        for chunk in [1, 7, 4096, usize::MAX] {
            let out = output("x86_64", "/home/ada", Some(&bytes));
            assert_eq!(
                check(&agent, &out, Some(0), chunk),
                CheckOutcome::Verified { home: "/home/ada".into() },
                "chunk {chunk}"
            );
        }
        let install = CheckOutcome::Install { home: "/home/ada".into() };
        // Missing.
        let out = output("x86_64", "/home/ada", None);
        assert_eq!(check(&agent, &out, Some(EXIT_NOT_INSTALLED), 3), install);
        // One byte changed: same size, other checksum.
        let mut changed = bytes.clone();
        changed[100] ^= 1;
        let out = output("x86_64", "/home/ada", Some(&changed));
        assert_eq!(check(&agent, &out, Some(0), 64), install);
        // Shorter, longer, and trailing data after the announced size.
        let out = output("x86_64", "/home/ada", Some(&bytes[..100]));
        assert_eq!(check(&agent, &out, Some(0), 64), install);
        let mut longer = bytes.clone();
        longer.push(0);
        let out = output("x86_64", "/home/ada", Some(&longer));
        assert_eq!(check(&agent, &out, Some(0), 64), install);
        let mut trailing = output("x86_64", "/home/ada", Some(&bytes));
        trailing.extend_from_slice(b"more");
        assert_eq!(check(&agent, &trailing, Some(0), 64), install);
        // Cut short by the end of the stream.
        let out = output("x86_64", "/home/ada", Some(&bytes));
        assert_eq!(check(&agent, &out[..out.len() - 1], Some(0), 64), install);
        // A larger copy is refused from its size line: its reader stops, and the check, ended
        // by the closed pipe, still means "install".
        let mut reader = CheckReader::new(&agent);
        let larger = output("x86_64", "/home/ada", Some(&vec![0u8; bytes.len() * 4]));
        reader.feed(&larger[..64]);
        assert!(!reader.wants_more());
        assert_eq!(reader.finish(None), install);
        let mut reader = CheckReader::new(&agent);
        reader.feed(&output("x86_64", "/home/ada", None));
        assert!(reader.wants_more());
    }

    #[test]
    fn root_another_architecture_and_failures_are_told_apart() {
        let agent = agent(b"agent");
        assert_eq!(check(&agent, b"", Some(EXIT_ROOT), 1), CheckOutcome::Root);
        let out = output("aarch64", "/home/ada", None);
        assert_eq!(check(&agent, &out, Some(EXIT_NOT_INSTALLED), 1), CheckOutcome::ArchMismatch);
        let out = output("riscv64", "/home/ada", None);
        assert_eq!(check(&agent, &out, Some(EXIT_NOT_INSTALLED), 1), CheckOutcome::Failed);
        assert_eq!(check(&agent, b"", Some(EXIT_NO_HOME), 1), CheckOutcome::Failed);
        assert_eq!(check(&agent, b"", Some(1), 1), CheckOutcome::Failed);
        assert_eq!(check(&agent, b"", None, 1), CheckOutcome::Failed);
        // What wsl.exe prints when the distribution does not exist.
        let message = b"There is no distribution with the supplied name.\r\n";
        assert_eq!(check(&agent, message, Some(-1), 5), CheckOutcome::Failed);
        let out = output("x86_64", "relative", None);
        assert_eq!(check(&agent, &out, Some(EXIT_NOT_INSTALLED), 1), CheckOutcome::Failed);
        // A header line without end is bounded.
        let mut reader = CheckReader::new(&agent);
        reader.feed(&vec![b'x'; 10_000]);
        assert_eq!(reader.finish(Some(0)), CheckOutcome::Failed);
    }

    #[test]
    fn install_results() {
        assert_eq!(install_result(Some(0)), Ok(()));
        assert_eq!(install_result(Some(EXIT_ROOT)), Err(FallbackReason::RootUser));
        assert_eq!(install_result(Some(EXIT_WRITE_FAILED)), Err(FallbackReason::InstallFailed));
        assert_eq!(install_result(None), Err(FallbackReason::InstallFailed));
    }

    #[test]
    fn fallback_arguments() {
        let t = target();
        assert_eq!(fallback_args(&t, None, None).unwrap(), ["--distribution", "Ubuntu-24.04"]);
        assert_eq!(
            fallback_args(&t, Some("/home/a b"), None).unwrap(),
            ["--distribution", "Ubuntu-24.04", "--cd", "/home/a b"]
        );
        let args = ["-l".to_owned()];
        assert_eq!(
            fallback_args(&t, None, Some(("/bin/zsh", &args))).unwrap(),
            ["--distribution", "Ubuntu-24.04", "--exec", "/bin/zsh", "-l"]
        );
        assert!(fallback_args(&t, Some("~"), None).is_err());
        assert!(fallback_args(&t, None, Some(("--help", &[]))).is_err());
    }
}
