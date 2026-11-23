//! Installing, verifying, and starting `console-wsl-agent` in a distribution (spec §6.10, §6.8
//! "versioned paths", §12.1; ADR-116).
//!
//! "The agent is copied into a per-user directory in the distribution under a versioned name
//! and verified against a checksum before every start, because the distribution's filesystem is
//! user-writable. It runs as the distribution's default user (or the profile's user), never as
//! root." (spec §6.10)
//!
//! This module only *describes* the commands (argument lists for `wsl.exe`) and reads their
//! output; nothing here starts a process (`console_pty::wsl::launch` does).
//!
//! # Commands are argument lists, never command lines
//!
//! ```text
//! wsl.exe --distribution <name> [--user <user>] --exec /bin/sh -c <script> sh <file name>
//! ```
//!
//! for the start, the install, and the cleanup. `--exec` runs the program without a shell of
//! the distribution's choosing. Each `<script>` is a **constant** of this module; no value is
//! ever pasted into it. The variable parts are separate arguments: the distribution name, the
//! user name, and the file name, validated ([`PlanError`]) to a character set without
//! whitespace, quotes, or shell metacharacters, none starting with `-`. The file name reaches a
//! script as `$1`. The scripts contain no `"`, `'`, `\`, or line break, so they survive any
//! quoting between here and the distribution, and they start with `set -f; IFS=`, so an
//! unquoted `$HOME` or `$1` is exactly one word.
//!
//! # Never as root
//!
//! 1. `--user root` and numeric users are refused when the arguments are built.
//! 2. Every script first checks `id -u` and exits with [`EXIT_ROOT`] when it is 0 or not a
//!    number, before it reads or writes anything; [`CheckOutcome::Root`] then ends the start.
//! 3. The agent itself refuses to serve as root (A-1 `Refused`), and the session host refuses a
//!    hello whose user ID is 0 or not the one the start reported.
//!
//! # Where the agent is installed
//!
//! `$HOME/.local/share/console/console-wsl-agent-<version>-<arch>-<first 16 hex digits of the
//! SHA-256>`, file mode 0700. The name carries the checksum, so two builds with the same version
//! never share a file, and an installed file is never overwritten with other content (spec
//! §6.8: an update never replaces a binary a running process uses). Old copies are removed by
//! [`cleanup_args`] when no process executes them.
//!
//! The install writes through paths, so it refuses a directory that is not private
//! ([`EXIT_NOT_PRIVATE`]). Each of `$HOME`, `.local`, `.local/share`, and
//! `.local/share/console` must be a directory, not a symbolic link, owned by the user, and
//! never writable by others. `.local/share/console` must be writable by nobody else at all (no
//! group or other write bit, no ACL). The three above it may be group-writable only when that
//! group is the user's own private group: the directory's group is the user's primary group,
//! the group's name is the user's name, `/etc/group` lists no members for it, no other
//! `/etc/passwd` entry has it as its primary group, the directory has no ACL, and `ls` is GNU's
//! (which shows an ACL as `+`). A missing directory is created with mode 0700 (and checked the
//! same way); an existing one is never changed.
//!
//! # Verification is part of the start
//!
//! There is no command that starts the agent without verifying it. The start ([`START_SCRIPT`]),
//! in one invocation:
//!
//! 1. prints `uname -m`, `id -u`, and `$HOME`;
//! 2. opens the installed file on descriptor 3 and checks **the opened file** through
//!    `/proc/self/fd/3`: a regular file, owned by the user, no group or other write bit, no
//!    ACL; otherwise it exits with [`EXIT_FILE_NOT_PRIVATE`] and nothing is streamed;
//! 3. writes its size and its bytes, each read through that descriptor (`/proc/self/fd/3`,
//!    opened anew from its start);
//! 4. waits for one line on standard input;
//! 5. on [`GO`] executes the file **through the descriptor** (`exec /proc/self/fd/3`); on
//!    anything else, or the end of input, exits with [`EXIT_NO_GO`].
//!
//! The session host feeds the output to a [`CheckReader`], which hashes the bytes itself (no
//! tool of the distribution compares anything), and answers [`GO`] only for a byte-exact copy
//! of the agent it ships. From then on the same pipes carry protocol A-1.
//!
//! Because the file runs through the descriptor that was read, replacing the installed file
//! (rename, delete and recreate, a symbolic link) between the check and the execution changes
//! nothing: the descriptor still names the file that was hashed. What remains is a write into
//! that same file in place, after it was read and before it runs. The check of the opened file
//! (step 2) makes sure only the user can write it, whatever became of the directory since the
//! install: another user who can write there can put in a genuine copy of their own, but it is
//! refused before it is read. A process of the same user already controls the kernel (it can
//! edit the shell's rc files the kernel runs). Spec §12.1 puts the agent in exactly that zone:
//! "trusted relay in a user-writable environment", whose reports are untrusted. ADR-116 §3.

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
    /// The `console` command line that ships with it, if any ([`AgentBinary::with_cli`]).
    cli: Option<CliBinary>,
}

/// The Linux `console` command line that ships with the agent (spec §9.2: "Inside WSL2 it is
/// available as a Linux binary"): installed next to the agent, by the same install, under its
/// own versioned, content-addressed name ([`CLI_FILE_PREFIX`]), and checked by the agent, which
/// copies the checked bytes into each kernel session's own directory, on the kernel's `PATH`
/// (`protocol::CliLink`; ADR-116 amendment).
#[derive(Clone, PartialEq, Eq)]
pub struct CliBinary {
    /// The SHA-256 of [`bytes`](Self::bytes).
    pub sha256: [u8; 32],
    /// The binary.
    pub bytes: Vec<u8>,
    name: String,
}

impl CliBinary {
    /// The name of the installed file.
    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.name
    }
}

impl fmt::Debug for AgentBinary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentBinary")
            .field("arch", &self.arch)
            .field("version", &self.version)
            .field("sha256", &hex(&self.sha256))
            .field("len", &self.bytes.len())
            .field("cli", &self.cli.as_ref().map(|cli| cli.name.as_str()))
            .finish()
    }
}

impl fmt::Debug for CliBinary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliBinary")
            .field("name", &self.name)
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
        let sha256 = sha256(&bytes);
        Ok(AgentBinary { arch, version: version.to_owned(), sha256, bytes, cli: None })
    }

    /// The same agent shipping the `console` command line in `bytes`, built for the same
    /// architecture.
    #[must_use]
    pub fn with_cli(mut self, bytes: Vec<u8>) -> AgentBinary {
        let digest = sha256(&bytes);
        let name = format!(
            "{CLI_FILE_PREFIX}{}-{}-{}",
            self.version,
            self.arch.as_str(),
            hex(&digest[..8])
        );
        self.cli = Some(CliBinary { sha256: digest, bytes, name });
        self
    }

    /// The `console` command line that ships with it.
    #[must_use]
    pub fn cli(&self) -> Option<&CliBinary> {
        self.cli.as_ref()
    }

    /// The versioned, content-addressed name of the installed file: the first 16 hex digits of
    /// the agent's SHA-256, or, when a command line ships with it, of the SHA-256 of both
    /// checksums, so that a new command line is installed with the agent.
    #[must_use]
    pub fn file_name(&self) -> String {
        let content = match &self.cli {
            None => self.sha256,
            Some(cli) => sha256(&[self.sha256, cli.sha256].concat()),
        };
        format!("{AGENT_FILE_PREFIX}{}-{}-{}", self.version, self.arch.as_str(), hex(&content[..8]))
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

/// Prefix of every installed `console` command line ([`AgentBinary::with_cli`]).
/// [`cli_cleanup_args`] only ever touches files with it.
pub const CLI_FILE_PREFIX: &str = "console-cli-";

/// Longest home directory accepted from the distribution.
pub const MAX_HOME: usize = 1024;

/// The interpreter of the constant scripts.
const SH: &str = "/bin/sh";

/// The line that lets the waiting start execute the file it streamed.
pub const GO: &[u8] = b"go\n";

/// The line that makes the waiting start exit with [`EXIT_NO_GO`]; closing its standard input
/// does the same.
pub const NO_GO: &[u8] = b"no\n";

/// Exit status of the start when the installed file it opened is not a regular file of the
/// user that nobody else can write, or has an ACL.
pub const EXIT_FILE_NOT_PRIVATE: i32 = 93;

/// Exit status of the start when it was not told to go.
pub const EXIT_NO_GO: i32 = 94;

/// Exit status of the start when no agent is installed under the name.
pub const EXIT_NOT_INSTALLED: i32 = 95;

/// Exit status of every script when the effective user is root, or cannot be determined.
pub const EXIT_ROOT: i32 = 96;

/// Exit status of every script when `$HOME` is not an absolute path.
pub const EXIT_NO_HOME: i32 = 97;

/// Exit status of the install script when the file could not be written.
pub const EXIT_WRITE_FAILED: i32 = 98;

/// Exit status of the install script when the install directory or one above it (from `$HOME`
/// down) is not private (module documentation).
pub const EXIT_NOT_PRIVATE: i32 = 99;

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

/// Verification and start in one invocation (module documentation): prints the architecture,
/// the user ID, and `$HOME`, one per line; opens `$1` on descriptor 3 and checks the opened
/// file (`find -H` and `ls -L` follow `/proc/self/fd/3` to it; both checks must pass
/// positively); prints its size and its bytes, each read through the descriptor; waits for a
/// line; on `go` executes the file through the descriptor.
pub const START_SCRIPT: &str = guarded!(
    "uname -m; id -u; printf %s $HOME; echo; f=$HOME/.local/share/console/$1; \
     [ -f $f ] || exit 95; exec 3<$f || exit 95; u=$(id -u); \
     [ x$(find -H /proc/self/fd/3 -prune -type f -user $u ! -perm -020 ! -perm -002) \
     = x/proc/self/fd/3 ] || exit 93; \
     case $(ls -lLd /proc/self/fd/3) in -?????????[!+]*) ;; *) exit 93;; esac; \
     wc -c </proc/self/fd/3 || exit 95; cat /proc/self/fd/3 || exit 95; read -r g || exit 94; \
     case $g in go) exec /proc/self/fd/3;; esac; exit 94"
);

/// Checks that `$HOME` and every directory down to the install directory is private (module
/// documentation), creating a missing one with mode 0700; then reads the agent from standard
/// input into a temporary file there, makes it executable for the user only, and renames it to
/// `$1`. The rename is atomic, so `$1` is never a partly written file, and a running agent of
/// the same name keeps its own file.
///
/// `p=1` means the user's primary group is private (no one else is in it, by both files) and
/// `ls` shows ACLs; only then may a directory above the install directory be group-writable,
/// and only by that group, without an ACL. Every check passes only on a positive answer: a
/// tool that fails or prints something else refuses. Both files are read to their last line,
/// with or without its line break (each read starts from empty fields, so the loop ends), and
/// a line whose group ID is empty, not decimal, or written with a leading zero (an NIS `+`
/// line, or a number the system reads differently) takes the relaxation away; empty lines
/// carry nothing and are skipped.
pub const INSTALL_SCRIPT: &str = guarded!(
    "umask 077; u=$(id -u); g=$(id -g); n=$(id -un); p=0; \
     [ x$(id -gn 2>/dev/null) = x$n ] && case $(ls --version 2>/dev/null) in \
     *GNU*coreutils*) p=1;; esac; k=0; \
     [ -r /etc/group ] && while a=; b=; c=; m=; IFS=: read -r a b c m || [ x$a$b$c$m != x ]; \
     do [ x$a$b$c$m = x ] && continue; case x$c in x|x*[!0-9]*|x0?*) p=0;; esac; \
     [ x$c = x$g ] && { k=1; [ x$a = x$n ] && [ x$m = x ] || p=0; }; done </etc/group; \
     [ $k = 1 ] || p=0; [ -r /etc/passwd ] || p=0; \
     [ -r /etc/passwd ] && while a=; b=; c=; e=; r=; IFS=: read -r a b c e r || \
     [ x$a$b$c$e$r != x ]; do [ x$a$b$c$e$r = x ] && continue; \
     case x$e in x|x*[!0-9]*|x0?*) p=0;; esac; [ x$e = x$g ] && [ x$a != x$n ] && p=0; \
     done </etc/passwd; \
     for d in $HOME $HOME/.local $HOME/.local/share; do \
     [ -e $d ] || [ -L $d ] || mkdir $d || exit 98; [ -L $d ] && exit 99; \
     [ x$(find $d -prune -type d -user $u ! -perm -002) = x$d ] || exit 99; \
     [ x$(find $d -prune ! -perm -020) = x$d ] || { [ $p = 1 ] && \
     [ x$(find $d -prune -group $g) = x$d ] && \
     case $(ls -ld $d) in d?????????[!+]*) true;; *) false;; esac; } || exit 99; done; \
     d=$HOME/.local/share/console; [ -e $d ] || [ -L $d ] || mkdir $d || exit 98; \
     [ -L $d ] && exit 99; \
     [ x$(find $d -prune -type d -user $u ! -perm -020 ! -perm -002) = x$d ] || exit 99; \
     case $(ls -ld $d) in d?????????[!+]*) ;; *) exit 99;; esac; t=$d/.$1.$$; \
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

/// [`CLEANUP_SCRIPT`] for the installed command lines: removes every one other than `$1` that
/// no process is executing. A kernel session never runs the installed file: its agent copies
/// the checked bytes into the session's own directory at its start (ADR-116 amendment), so a
/// removal never takes away what a live session uses.
pub const CLI_CLEANUP_SCRIPT: &str = guarded!(
    "cd $HOME/.local/share/console || exit 0; k=$1; set +f; \
     for f in console-cli-*; do set -f; \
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
    /// The distribution could not run the start (`wsl.exe` failed, no `/bin/sh`, no `$HOME`).
    CheckFailed,
    /// The agent could not be written into the distribution.
    InstallFailed,
    /// The install directory, or one above it from `$HOME` down, is not private: a symbolic
    /// link, another user's, writable by others, or writable by a group that is not the user's
    /// private group ([`EXIT_NOT_PRIVATE`]; module documentation).
    InstallDirNotPrivate,
    /// The installed copy is not a regular file of the user that nobody else can write, or it
    /// has an ACL ([`EXIT_FILE_NOT_PRIVATE`]): it is never read, let alone started.
    AgentFileNotPrivate,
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
            Self::InstallDirNotPrivate => "the agent's install directory is not private",
            Self::AgentFileNotPrivate => "the installed agent can be written by another user",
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

/// The arguments of `wsl.exe` that verify and start the installed agent `file_name`
/// ([`AgentBinary::file_name`]): its output goes to a [`CheckReader`], and only a verified
/// copy is told [`GO`].
pub fn start_args(target: &WslTarget<'_>, file_name: &str) -> Result<Vec<String>, PlanError> {
    script(target, START_SCRIPT, file_name)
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

/// The arguments that remove installed command lines other than `file_name` that nothing
/// executes. Its failure is harmless.
pub fn cli_cleanup_args(target: &WslTarget<'_>, file_name: &str) -> Result<Vec<String>, PlanError> {
    script(target, CLI_CLEANUP_SCRIPT, file_name)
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

/// What the start's verification found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The installed copy is byte for byte the agent: answer [`GO`]; the agent then runs as
    /// `uid`.
    Verified {
        /// The user's home directory, checked ([`checked_home`]).
        home: String,
        /// The effective user ID the start runs as (never 0).
        uid: u32,
    },
    /// No copy, or not the agent: install it, then start again.
    Install {
        /// The user's home directory, checked.
        home: String,
    },
    /// The commands run as root.
    Root,
    /// The distribution is of another architecture than the agent.
    ArchMismatch,
    /// The installed copy is not a regular file of the user that nobody else can write, or has
    /// an ACL; it was not read.
    NotPrivate,
    /// The start did not run as it should (`wsl.exe` failed, no `/bin/sh`, a bad home).
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Arch,
    Uid,
    Home,
    Size,
    Body,
    /// More than the announced size, or a bad header: the copy is not the agent.
    Refused,
}

/// Reads the output of the start for one [`AgentBinary`] and decides. Hashes exactly the
/// announced bytes; memory use is bounded (header lines at most [`MAX_HOME`] bytes).
///
/// While the start waits for its answer, [`decided`](Self::decided) says when to stop reading
/// and [`verdict`](Self::verdict) gives the decision; when the start ended by itself,
/// [`finish`](Self::finish) decides from its exit status.
#[derive(Clone)]
pub struct CheckReader {
    part: Part,
    line: Vec<u8>,
    arch: Option<AgentArch>,
    uid: Option<u32>,
    home: Option<String>,
    expected_arch: AgentArch,
    expected_sha256: [u8; 32],
    expected_len: u64,
    hasher: Sha256,
    seen: u64,
}

impl fmt::Debug for CheckReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckReader")
            .field("part", &self.part)
            .field("arch", &self.arch)
            .field("uid", &self.uid)
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

impl CheckReader {
    /// A reader for the start of `agent`.
    #[must_use]
    pub fn new(agent: &AgentBinary) -> CheckReader {
        CheckReader {
            part: Part::Arch,
            line: Vec::new(),
            arch: None,
            uid: None,
            home: None,
            expected_arch: agent.arch,
            expected_sha256: agent.sha256,
            expected_len: u64::try_from(agent.bytes.len()).unwrap_or(u64::MAX),
            hasher: Sha256::new(),
            seen: 0,
        }
    }

    /// Feeds the next bytes of the start's standard output.
    pub fn feed(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            match self.part {
                Part::Refused => return,
                Part::Arch | Part::Uid | Part::Home | Part::Size => {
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
                            Part::Uid
                        }
                        Part::Uid => {
                            self.uid = decimal(&line).and_then(|uid| u32::try_from(uid).ok());
                            Part::Home
                        }
                        Part::Home => {
                            self.home = checked_home(&line).ok();
                            Part::Size
                        }
                        _ => match decimal(&line) {
                            Some(size) if size == self.expected_len => Part::Body,
                            _ => Part::Refused,
                        },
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

    /// Whether the output so far decides the start: the whole file arrived, or the copy was
    /// refused (another size, a header line too long). The start then waits for its answer,
    /// and its reader stops reading.
    #[must_use]
    pub fn decided(&self) -> bool {
        match self.part {
            Part::Refused => true,
            Part::Body => self.seen == self.expected_len,
            Part::Arch | Part::Uid | Part::Home | Part::Size => false,
        }
    }

    /// The decision while the start waits for its answer ([`decided`](Self::decided)):
    /// [`CheckOutcome::Verified`] only for a byte-exact copy, from a known user who is not
    /// root, on the agent's architecture.
    #[must_use]
    pub fn verdict(self) -> CheckOutcome {
        let Some(home) = self.home.clone() else { return CheckOutcome::Failed };
        match (self.arch, self.uid) {
            (None, _) | (_, None) => return CheckOutcome::Failed,
            (_, Some(0)) => return CheckOutcome::Root,
            (Some(arch), _) if arch != self.expected_arch => return CheckOutcome::ArchMismatch,
            _ => {}
        }
        let uid = self.uid.unwrap_or_default();
        if self.part == Part::Body && self.seen == self.expected_len {
            let digest: [u8; 32] = self.hasher.finalize().into();
            if digest == self.expected_sha256 {
                return CheckOutcome::Verified { home, uid };
            }
        }
        CheckOutcome::Install { home }
    }

    /// The decision once the start ended by itself with `exit_code` (no answer was given): a
    /// start that ends never runs the agent.
    #[must_use]
    pub fn finish(self, exit_code: Option<i32>) -> CheckOutcome {
        if exit_code == Some(EXIT_ROOT) {
            return CheckOutcome::Root;
        }
        let Some(home) = self.home.clone() else { return CheckOutcome::Failed };
        match (self.arch, self.uid) {
            (None, _) | (_, None) => return CheckOutcome::Failed,
            (_, Some(0)) => return CheckOutcome::Root,
            (Some(arch), _) if arch != self.expected_arch => return CheckOutcome::ArchMismatch,
            _ => {}
        }
        match (exit_code, self.part) {
            // A copy of another size, or one cut short or replaced while it was read.
            (Some(EXIT_FILE_NOT_PRIVATE), _) => CheckOutcome::NotPrivate,
            (_, Part::Refused) | (Some(EXIT_NOT_INSTALLED | EXIT_NO_GO), _) => {
                CheckOutcome::Install { home }
            }
            _ => CheckOutcome::Failed,
        }
    }
}

/// A line of decimal digits, possibly padded with blanks (`wc -c` pads on some systems).
fn decimal(line: &[u8]) -> Option<u64> {
    std::str::from_utf8(line.trim_ascii())
        .ok()
        .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse().ok())
}

/// How an install ended, from its exit status.
pub fn install_result(exit_code: Option<i32>) -> Result<(), FallbackReason> {
    match exit_code {
        Some(0) => Ok(()),
        Some(EXIT_ROOT) => Err(FallbackReason::RootUser),
        Some(EXIT_NOT_PRIVATE) => Err(FallbackReason::InstallDirNotPrivate),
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

    /// The start's output for `bytes` as a POSIX shell prints it, up to its wait.
    fn output(arch: &str, uid: &str, home: &str, bytes: Option<&[u8]>) -> Vec<u8> {
        let mut out = format!("{arch}\n{uid}\n{home}\n").into_bytes();
        if let Some(bytes) = bytes {
            out.extend_from_slice(format!("{}\n", bytes.len()).as_bytes());
            out.extend_from_slice(bytes);
        }
        out
    }

    fn reader(agent: &AgentBinary, out: &[u8], chunk: usize) -> CheckReader {
        let mut reader = CheckReader::new(agent);
        for piece in out.chunks(chunk.max(1)) {
            reader.feed(piece);
        }
        reader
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

    /// Spec §9.2: the command line ships with the agent; a new command line gives the agent a
    /// new installed name, so the two are always installed together.
    #[test]
    fn a_command_line_ships_with_the_agent_under_its_own_name() {
        let plain = agent(b"one");
        assert_eq!(plain.cli(), None);
        let with = agent(b"one").with_cli(b"cli-1".to_vec());
        let cli = with.cli().expect("a command line");
        assert!(cli.file_name().starts_with("console-cli-0.1.0-x86_64-"), "{}", cli.file_name());
        assert_eq!(cli.file_name().len(), "console-cli-0.1.0-x86_64-".len() + 16);
        assert_eq!(cli.sha256, sha256(b"cli-1"));
        assert_eq!(with.sha256, plain.sha256, "the agent is verified by its own bytes");
        assert_ne!(with.file_name(), plain.file_name());
        let other = agent(b"one").with_cli(b"cli-2".to_vec());
        assert_ne!(with.file_name(), other.file_name());
        assert_ne!(cli.file_name(), other.cli().unwrap().file_name());
        assert!(cli_cleanup_args(&target(), cli.file_name()).is_ok());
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
        let args = start_args(&user, "console-wsl-agent-x").unwrap();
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
                START_SCRIPT,
                "sh",
                "console-wsl-agent-x"
            ]
        );
        for script in [START_SCRIPT, INSTALL_SCRIPT, CLEANUP_SCRIPT, CLI_CLEANUP_SCRIPT] {
            assert!(!script.contains(['"', '\'', '\\', '\n', '\r']), "{script}");
            assert!(script.starts_with("set -f; IFS=; case x$(id -u)"), "{script}");
        }
        // The start executes the descriptor it streamed, never the name again.
        assert!(START_SCRIPT.ends_with("case $g in go) exec /proc/self/fd/3;; esac; exit 94"));
    }

    #[test]
    fn names_that_could_be_options_or_root_are_refused() {
        for distro in ["", "-d", "a b", "a;b", "..", "x/y"] {
            assert!(start_args(&WslTarget { distro, user: None }, "f").is_err(), "{distro}");
        }
        let long = "u".repeat(33);
        for user in ["", "-u", "0", "1000", "a b", "a$b", long.as_str()] {
            let result = start_args(&WslTarget { distro: "Ubuntu", user: Some(user) }, "f");
            assert!(matches!(result, Err(PlanError::InvalidUser { .. })), "{user}");
        }
        let root = start_args(&WslTarget { distro: "Ubuntu", user: Some("root") }, "f");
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
    }

    #[test]
    fn only_a_byte_exact_copy_is_verified() {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(5000).chain(*b"\r\n\0").collect();
        let agent = agent(&bytes);
        for chunk in [1, 7, 4096, usize::MAX] {
            let out = output("x86_64", "1000", "/home/ada", Some(&bytes));
            let reader = reader(&agent, &out, chunk);
            assert!(reader.decided(), "chunk {chunk}");
            let verified = CheckOutcome::Verified { home: "/home/ada".into(), uid: 1000 };
            assert_eq!(reader.verdict(), verified, "chunk {chunk}");
        }
        let install = CheckOutcome::Install { home: "/home/ada".into() };
        // Not decided before the last byte; then one byte changed: same size, other checksum.
        let out = output("x86_64", "1000", "/home/ada", Some(&bytes));
        assert!(!reader(&agent, &out[..out.len() - 1], 64).decided());
        let mut changed = bytes.clone();
        changed[100] ^= 1;
        let out = output("x86_64", "1000", "/home/ada", Some(&changed));
        assert_eq!(reader(&agent, &out, 64).verdict(), install);
        // Another size is refused from its size line, before the file is read.
        let larger = output("x86_64", "1000", "/home/ada", Some(&vec![0u8; bytes.len() * 4]));
        let early = reader(&agent, &larger[..64], 64);
        assert!(early.decided());
        assert_eq!(early.verdict(), install);
        // Trailing data after the announced size.
        let mut trailing = output("x86_64", "1000", "/home/ada", Some(&bytes));
        trailing.extend_from_slice(b"more");
        assert_eq!(reader(&agent, &trailing, 64).verdict(), install);
    }

    #[test]
    fn a_start_that_ends_by_itself_never_verifies() {
        let agent = agent(b"agent");
        let install = CheckOutcome::Install { home: "/home/ada".into() };
        let missing = output("x86_64", "1000", "/home/ada", None);
        assert_eq!(reader(&agent, &missing, 3).finish(Some(EXIT_NOT_INSTALLED)), install);
        let whole = output("x86_64", "1000", "/home/ada", Some(b"agent"));
        assert_eq!(reader(&agent, &whole, 3).finish(Some(EXIT_NO_GO)), install);
        assert_eq!(reader(&agent, &whole, 3).finish(Some(0)), CheckOutcome::Failed);
        assert_eq!(reader(&agent, b"", 1).finish(Some(EXIT_ROOT)), CheckOutcome::Root);
        let arm = output("aarch64", "1000", "/home/ada", None);
        assert_eq!(
            reader(&agent, &arm, 1).finish(Some(EXIT_NOT_INSTALLED)),
            CheckOutcome::ArchMismatch
        );
        let riscv = output("riscv64", "1000", "/home/ada", None);
        assert_eq!(
            reader(&agent, &riscv, 1).finish(Some(EXIT_NOT_INSTALLED)),
            CheckOutcome::Failed
        );
        assert_eq!(reader(&agent, b"", 1).finish(Some(EXIT_NO_HOME)), CheckOutcome::Failed);
        assert_eq!(reader(&agent, b"", 1).finish(None), CheckOutcome::Failed);
        // A copy someone else could write: refused after the header, before any byte.
        let header = output("x86_64", "1000", "/home/u", None);
        assert_eq!(
            reader(&agent, &header, 2).finish(Some(EXIT_FILE_NOT_PRIVATE)),
            CheckOutcome::NotPrivate
        );
        // What wsl.exe prints when the distribution does not exist.
        let message = b"There is no distribution with the supplied name.\r\n";
        assert_eq!(reader(&agent, message, 5).finish(Some(-1)), CheckOutcome::Failed);
        let relative = output("x86_64", "1000", "relative", None);
        assert_eq!(
            reader(&agent, &relative, 1).finish(Some(EXIT_NOT_INSTALLED)),
            CheckOutcome::Failed
        );
        // A header line without end is bounded.
        let mut long = CheckReader::new(&agent);
        long.feed(&vec![b'x'; 10_000]);
        assert!(long.decided());
        assert_eq!(long.verdict(), CheckOutcome::Failed);
    }

    #[test]
    fn the_user_id_is_read_and_root_or_none_is_never_verified() {
        let agent = agent(b"agent");
        let as_root = output("x86_64", "0", "/home/ada", Some(b"agent"));
        assert_eq!(reader(&agent, &as_root, 2).verdict(), CheckOutcome::Root);
        let no_uid = output("x86_64", "ada", "/home/ada", Some(b"agent"));
        assert_eq!(reader(&agent, &no_uid, 2).verdict(), CheckOutcome::Failed);
        let padded = output("x86_64", " 1001 ", "/home/ada", Some(b"agent"));
        let verified = CheckOutcome::Verified { home: "/home/ada".into(), uid: 1001 };
        assert_eq!(reader(&agent, &padded, 2).verdict(), verified);
    }

    #[test]
    fn install_results() {
        assert_eq!(install_result(Some(0)), Ok(()));
        assert_eq!(install_result(Some(EXIT_ROOT)), Err(FallbackReason::RootUser));
        assert_eq!(
            install_result(Some(EXIT_NOT_PRIVATE)),
            Err(FallbackReason::InstallDirNotPrivate)
        );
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
