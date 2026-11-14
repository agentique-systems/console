//! The install-and-launch plan for `console-wsl-host` (spec §6.8, §13.1, §6.7).
//!
//! "The host binary is copied into the distro under a versioned name in a per-user directory.
//! That copy is verified against a checksum before every start, because the distro filesystem
//! is user-writable. It runs as the distro's default user (or the user named in the profile)
//! and never as root." (spec §6.8)
//!
//! This module only *describes* the commands ([`CommandSpec`]); nothing here starts a process.
//!
//! # Commands are argument lists, never command lines
//!
//! Every command is `wsl.exe` with an explicit argument list:
//!
//! ```text
//! <system directory>\wsl.exe --distribution <name> [--user <user>] --exec /bin/sh -c <script> sh <file>
//! ```
//!
//! The program is always exactly `wsl.exe` in the Windows system directory that the caller
//! obtained from the operating system ([`WslTarget::system_dir`]); no other path can be given.
//! `--exec` runs the program without a shell of the distribution's choosing. `<script>` is one
//! of four **constants** of this module; no value is ever pasted into it. The only variable
//! parts are separate arguments: the distribution name, the user name, and the file name of the
//! host. All three are validated ([`PlanError`]) to a character set without whitespace, quotes,
//! or shell metacharacters, and none may start with `-`. The file name reaches the script as
//! the positional parameter `$1`.
//!
//! The scripts are written so that they survive any quoting convention between here and the
//! distribution: they contain no `"`, no `'`, no `\`, and no line break. They start with
//! `set -f; IFS=`, which turns off pathname expansion and field splitting, so an unquoted
//! `$HOME` or `$1` expands to exactly one word whatever it contains.
//!
//! # Never as root
//!
//! Three independent checks, because a distribution's default user may be root (Docker
//! Desktop's, or any distribution created with `wsl --import`):
//!
//! 1. `--user root` and numeric users are refused when the plan is built.
//! 2. The probe prints the effective user ID next to the architecture. [`check_probe`] answers
//!    [`StepResult::Root`] for 0, and the plan ends in [`FallbackReason::RootUser`] before
//!    anything is written.
//! 3. The install, start, and cleanup scripts themselves begin by checking `id -u` and exit
//!    with [`EXIT_ROOT`] when it is 0 or not a number. So no command of this module installs
//!    or starts the host as root, whatever the caller does with the plan.
//!
//! # Where the host is installed
//!
//! `$HOME/.local/share/console/console-wsl-host-<version>-<arch>-<first 16 hex digits of the
//! SHA-256>`. The directory is created with mode 0700 and the file with mode 0700. The name
//! carries the checksum, so two builds with the same version number never share a file, and an
//! installed file is never overwritten with different content (spec §6.7: "the updater never
//! replaces a binary that a running daemon uses"). `$HOME` is expanded inside the distribution;
//! nothing the distribution reports is used to build a later command.
//!
//! # Verification is part of the start
//!
//! There is no command that starts the host without verifying it. The `start` command, in one
//! invocation:
//!
//! 1. opens the installed file on descriptor 3;
//! 2. writes its size and then its bytes to standard output;
//! 3. waits for one line on standard input;
//! 4. on `go`, executes the file **through the descriptor** (`/proc/self/fd/3`); on anything
//!    else, or end of input, exits with [`EXIT_NO_GO`].
//!
//! The daemon feeds what arrives to a [`HostGate`], which hashes the bytes itself (no tool of
//! the distribution is trusted to compare) and yields a [`Verified`] token only when they are
//! byte for byte the pinned binary. [`Verified::go`] is the only source of the `go` line in
//! this crate's API. After it, the same pipes carry the host channel.
//!
//! Because the file is executed through the descriptor that was read, replacing the installed
//! file (rename, delete and recreate) between the check and the start has no effect: the
//! descriptor still names the file that was hashed.
//!
//! **What remains open:** a process running as the same user inside the distribution can write
//! into that same file in place after it was read and before it is executed (the kernel refuses
//! such writes only once the file is running), or attach to the running host. A shell cannot
//! close this window, and the same user could interfere with the host in other ways anyway.
//! Spec §13.1 treats the host as a trusted relay in a user-writable environment and everything
//! it reports as untrusted for exactly this reason. The check catches corruption, a stale,
//! truncated or replaced copy, and tampering at rest.

use std::fmt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::distro::{DistroNameError, validate_distro_name};
use crate::path::{WindowsPath, parse_windows};

/// CPU architectures the host is built for (spec §12: x86_64 and aarch64, musl).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostArch {
    /// `x86_64-unknown-linux-musl`.
    X86_64,
    /// `aarch64-unknown-linux-musl`.
    Aarch64,
}

impl HostArch {
    /// The name used in the installed file name; also what `uname -m` prints.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

/// One build of `console-wsl-host`, embedded in or shipped next to the daemon.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HostBinary {
    /// Architecture the binary was built for.
    pub arch: HostArch,
    /// Version of the binary; part of the installed file name (spec §6.7 "versioned file
    /// names"). ASCII letters, digits, `.`, `_`, `+`, `-`.
    pub version: &'static str,
    /// The pinned SHA-256 of [`bytes`](Self::bytes), fixed at build time.
    pub sha256: [u8; 32],
    /// The binary.
    pub bytes: &'static [u8],
}

impl fmt::Debug for HostBinary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBinary")
            .field("arch", &self.arch)
            .field("version", &self.version)
            .field("sha256", &hex(&self.sha256))
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// Where and as whom the commands run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WslTarget<'a> {
    /// The Windows system directory, as the operating system reports it
    /// (`GetSystemDirectoryW`; the caller asks, this crate stays free of system calls). It must
    /// be an absolute drive path. The program of every command is exactly `wsl.exe` in this
    /// directory: never a name searched in `PATH` or the current directory, and never a path
    /// taken from an environment variable.
    pub system_dir: &'a Path,
    /// The distribution (spec §6.8 `--distribution <name>`).
    pub distro: &'a str,
    /// The user named in the profile; `None` is the distribution's default user. `root` is
    /// refused here, and a default user that is root is refused by the probe and by the scripts
    /// (spec §6.8 "never as root").
    pub user: Option<&'a str>,
}

/// What a command reads from its standard input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StdinSpec {
    /// Nothing: the null device.
    Null,
    /// Exactly these bytes, then end of file.
    Bytes(&'static [u8]),
    /// A pipe that stays open: first the gate's answer, then the host channel.
    Pipe,
}

impl fmt::Debug for StdinSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("Null"),
            Self::Bytes(bytes) => write!(f, "Bytes({} bytes)", bytes.len()),
            Self::Pipe => f.write_str("Pipe"),
        }
    }
}

/// One process to start: a program and its arguments as separate strings. There is no command
/// line; whoever runs it passes `args` one by one (as `std::process::Command::args` does).
///
/// Standard output and standard error are always pipes, never a console (spec §6.8 "connected
/// to the daemon by that process's stdio pipes (not by a console)"). Standard error carries
/// diagnostics of `wsl.exe` and the distribution; it is untrusted text for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Absolute path of the program: `wsl.exe` in the Windows system directory.
    pub program: PathBuf,
    /// Arguments, not including the program name.
    pub args: Vec<String>,
    /// Environment variables added to the inherited environment. They configure `wsl.exe`
    /// itself, not the Linux process.
    pub env: Vec<(String, String)>,
    /// What the process reads from standard input.
    pub stdin: StdinSpec,
}

impl CommandSpec {
    /// Builds the `std::process::Command` for this spec: arguments one by one, standard output
    /// and error piped, and no console window on Windows. For [`StdinSpec::Bytes`] the caller
    /// writes the bytes to the child's standard input and closes it.
    ///
    /// This only builds the command. Spawning it is the caller's decision.
    #[must_use]
    pub fn to_command(&self) -> std::process::Command {
        use std::process::Stdio;

        let mut command = std::process::Command::new(&self.program);
        command.args(&self.args);
        command.envs(self.env.iter().map(|(name, value)| (name, value)));
        command.stdin(match self.stdin {
            StdinSpec::Null => Stdio::null(),
            StdinSpec::Bytes(_) | StdinSpec::Pipe => Stdio::piped(),
        });
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: the daemon has no console (spec §6.7), and `wsl.exe` is a
            // console program; without the flag Windows would open a console window for it.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command
    }
}

/// Why a plan could not be built, or why the distribution cannot run this host.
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
    /// The host never runs as root (spec §6.8).
    #[error("the session host never runs as root")]
    RootUser,
    /// [`HostBinary::version`] is empty, too long, or contains a character outside ASCII
    /// letters, digits, `.`, `_`, `+`, `-`, or does not start with a letter or digit.
    #[error("the host version {version:?} cannot be part of a file name")]
    InvalidVersion {
        /// The refused version.
        version: String,
    },
    /// [`WslTarget::system_dir`] is not an absolute Windows drive path.
    #[error("the Windows system directory is not an absolute drive path")]
    SystemDirNotAbsolute,
    /// [`HostBinary::bytes`] do not hash to [`HostBinary::sha256`]: the build is inconsistent.
    #[error("the embedded host binary does not match its pinned checksum")]
    EmbeddedChecksumMismatch,
    /// The distribution reported an architecture no host is built for (spec §6.8 fallback:
    /// "an unsupported architecture").
    #[error("unsupported architecture {reported:?}")]
    UnsupportedArch {
        /// What `uname -m` printed, shortened and with control characters removed.
        reported: String,
    },
    /// The probe did not print an architecture line and a numeric user ID line.
    #[error("the probe output is not an architecture and a user ID")]
    BadProbe,
}

/// Why the installed copy was not accepted by the [`HostGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    /// The stream did not start with a decimal size line.
    #[error("the start command did not announce the size of the installed host")]
    BadHeader,
    /// The installed file does not have the length of the pinned binary. Decided from the size
    /// line alone, before any of the file is read.
    #[error("the installed host has {actual} bytes; expected {expected}")]
    SizeMismatch {
        /// Length of the pinned binary.
        expected: u64,
        /// Length the distribution announced.
        actual: u64,
    },
    /// The length is right and the SHA-256 is not.
    #[error("the installed host does not match the pinned checksum")]
    ChecksumMismatch,
    /// Bytes arrived after the announced size and before the daemon answered. The script is
    /// waiting at that point, so this is not the script.
    #[error("unexpected data after the installed host")]
    TrailingData,
    /// The stream ended before the whole file arrived: no copy is installed, or the command
    /// stopped (see its exit status).
    #[error("the start command ended after {received} bytes, before the host was verified")]
    Incomplete {
        /// Bytes received in total, including the size line.
        received: u64,
    },
}

/// SHA-256 of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Proof that a [`HostGate`] saw exactly the pinned host binary. It cannot be built any other
/// way, and it is consumed by [`go`](Self::go).
#[derive(Debug, PartialEq, Eq)]
pub struct Verified {
    _only_from_the_gate: (),
}

impl Verified {
    /// The line that lets the waiting `start` command execute the file it just streamed. Write
    /// it to the command's standard input; from then on the pipes carry the host channel.
    #[must_use]
    pub fn go(self) -> &'static [u8] {
        b"go\n"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateState {
    /// Collecting the decimal size line.
    Header,
    /// Hashing the announced bytes.
    Body,
    /// The verdict was given; nothing more is accepted.
    Decided(Result<(), VerifyError>),
}

/// The daemon's side of the `start` command, up to the decision (spec §6.8 "verified against a
/// checksum before every start").
///
/// Feed it what the command writes to standard output. It reads the size line, refuses a wrong
/// size at once, hashes exactly the announced bytes, and then either returns a [`Verified`]
/// token or an error. On an error, write [`HostGate::NO_GO`] (or just close the pipe): the
/// command exits without executing anything. Memory use is constant.
#[derive(Clone)]
pub struct HostGate {
    state: GateState,
    hasher: Sha256,
    expected_sha256: [u8; 32],
    expected_len: u64,
    header: Vec<u8>,
    body_seen: u64,
    received: u64,
}

impl fmt::Debug for HostGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostGate")
            .field("state", &self.state)
            .field("expected_len", &self.expected_len)
            .field("body_seen", &self.body_seen)
            .finish_non_exhaustive()
    }
}

impl HostGate {
    /// The answer that makes the waiting `start` command exit with [`EXIT_NO_GO`]. Closing its
    /// standard input has the same effect.
    pub const NO_GO: &'static [u8] = b"no\n";

    /// Longest size line accepted: 20 digits, some padding, and the line feed.
    const MAX_HEADER: usize = 32;

    /// A gate for the installed copy of `host`.
    #[must_use]
    pub fn new(host: &HostBinary) -> Self {
        Self {
            state: GateState::Header,
            hasher: Sha256::new(),
            expected_sha256: host.sha256,
            // A slice is never longer than `u64::MAX` bytes on a supported platform.
            expected_len: u64::try_from(host.bytes.len()).unwrap_or(u64::MAX),
            header: Vec::new(),
            body_seen: 0,
            received: 0,
        }
    }

    /// Feeds the next bytes read from the command's standard output.
    ///
    /// `Ok(None)`: more is needed. `Ok(Some(token))`: the installed copy is the pinned binary;
    /// this is returned exactly once. `Err`: it is not; every later call returns the same
    /// error. Calling again after the token was returned is [`VerifyError::TrailingData`]:
    /// from then on the output belongs to the host channel, not to the gate.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Option<Verified>, VerifyError> {
        self.received =
            self.received.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        match self.advance(bytes) {
            Ok(verified) => Ok(verified),
            Err(error) => {
                self.state = GateState::Decided(Err(error));
                Err(error)
            }
        }
    }

    /// What the end of the stream means now: an error unless the token was already returned.
    pub fn end_of_stream(&self) -> Result<(), VerifyError> {
        match self.state {
            GateState::Decided(verdict) => verdict,
            GateState::Header | GateState::Body => {
                Err(VerifyError::Incomplete { received: self.received })
            }
        }
    }

    fn advance(&mut self, mut bytes: &[u8]) -> Result<Option<Verified>, VerifyError> {
        loop {
            match self.state {
                GateState::Decided(Err(error)) => return Err(error),
                GateState::Decided(Ok(())) => {
                    return if bytes.is_empty() {
                        Ok(None)
                    } else {
                        Err(VerifyError::TrailingData)
                    };
                }
                GateState::Header => {
                    let Some(end) = bytes.iter().position(|byte| *byte == b'\n') else {
                        self.header.extend_from_slice(bytes);
                        if self.header.len() >= Self::MAX_HEADER {
                            return Err(VerifyError::BadHeader);
                        }
                        return Ok(None);
                    };
                    self.header.extend_from_slice(&bytes[..end]);
                    bytes = &bytes[end + 1..];
                    if self.header.len() >= Self::MAX_HEADER {
                        return Err(VerifyError::BadHeader);
                    }
                    let digits = self.header.trim_ascii();
                    let actual = std::str::from_utf8(digits)
                        .ok()
                        .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|text| text.parse::<u64>().ok())
                        .ok_or(VerifyError::BadHeader)?;
                    if actual != self.expected_len {
                        return Err(VerifyError::SizeMismatch {
                            expected: self.expected_len,
                            actual,
                        });
                    }
                    self.state = GateState::Body;
                }
                GateState::Body => {
                    let missing = self.expected_len - self.body_seen;
                    let take = usize::try_from(missing).map_or(bytes.len(), |m| m.min(bytes.len()));
                    self.hasher.update(&bytes[..take]);
                    self.body_seen += u64::try_from(take).unwrap_or(u64::MAX);
                    bytes = &bytes[take..];
                    if self.body_seen < self.expected_len {
                        return Ok(None);
                    }
                    let actual: [u8; 32] = self.hasher.clone().finalize().into();
                    if actual != self.expected_sha256 {
                        return Err(VerifyError::ChecksumMismatch);
                    }
                    if !bytes.is_empty() {
                        return Err(VerifyError::TrailingData);
                    }
                    self.state = GateState::Decided(Ok(()));
                    return Ok(Some(Verified { _only_from_the_gate: () }));
                }
            }
        }
    }
}

/// Directory of the installed hosts, relative to `$HOME` inside the distribution.
pub const INSTALL_DIR: &str = ".local/share/console";

/// Prefix of every installed host file. `cleanup` only ever touches files with this prefix.
pub const HOST_FILE_PREFIX: &str = "console-wsl-host-";

/// The interpreter of the constant scripts.
const SH: &str = "/bin/sh";

/// Exit status of the `start` script when it was not told to go.
pub const EXIT_NO_GO: i32 = 94;

/// Exit status of the `start` script when no host is installed under the expected name.
pub const EXIT_NOT_INSTALLED: i32 = 95;

/// Exit status of every script when the effective user is root, or cannot be determined.
pub const EXIT_ROOT: i32 = 96;

/// Exit status of every script when `$HOME` is not an absolute path.
pub const EXIT_NO_HOME: i32 = 97;

/// Exit status of the install script when the upload could not be written.
pub const EXIT_WRITE_FAILED: i32 = 98;

// The scripts. Constants: nothing is ever formatted into them. No `"`, `'`, `\`, or line break
// (module documentation). Every script that touches the file system starts with the same guard:
//
// - `set -f; IFS=`: every unquoted expansion is exactly one word;
// - `case x$(id -u) in x0|x|x*[!0-9]*) exit 96`: stop when the effective user is root, and also
//   when `id` prints nothing or something that is not a number (fail closed);
// - `case $HOME in /*)`: stop when `$HOME` is unset or relative instead of writing somewhere
//   unexpected.
macro_rules! guarded {
    ($body:literal) => {
        concat!(
            "set -f; IFS=; case x$(id -u) in x0|x|x*[!0-9]*) exit 96;; esac; \
             case $HOME in /*) ;; *) exit 97;; esac; ",
            $body
        )
    };
}

/// Prints the machine architecture and the effective user ID, one per line.
const PROBE_SCRIPT: &str = "uname -m; id -u";

/// Reads the host from standard input into a temporary file in the install directory, makes it
/// executable for the user only, and renames it to `$1`. The rename is atomic, so `$1` is never
/// a partly written file, and a running host with the same name keeps its own (unlinked) file.
const INSTALL_SCRIPT: &str = guarded!(
    "umask 077; d=$HOME/.local/share/console; mkdir -p $d || exit 98; t=$d/.$1.$$; \
     cat >$t && chmod 700 $t && mv -f $t $d/$1 || { rm -f $t; exit 98; }"
);

/// Verification and start in one invocation (module documentation): opens `$1` on descriptor
/// 3, prints its size and its bytes, waits for a line, and on `go` executes the file through
/// the descriptor. `/proc/self/fd/3` is opened anew for the size and for the bytes, so each is
/// read from the start of the same file.
const START_SCRIPT: &str = guarded!(
    "f=$HOME/.local/share/console/$1; [ -f $f ] || exit 95; exec 3<$f || exit 95; \
     wc -c </proc/self/fd/3 || exit 95; cat /proc/self/fd/3 || exit 95; \
     read -r g || exit 94; case $g in go) exec /proc/self/fd/3;; esac; exit 94"
);

/// Removes every installed host other than `$1` that no process is executing (spec §6.7 "the
/// old copy is removed when unused"). Pathname expansion is switched on only for the two
/// constant patterns and off again before a file name is used.
const CLEANUP_SCRIPT: &str = guarded!(
    "cd $HOME/.local/share/console || exit 0; k=$1; set +f; \
     for f in console-wsl-host-*; do set -f; \
     [ -f $f ] || continue; [ $f = $k ] && continue; u=0; set +f; \
     for e in /proc/[0-9]*/exe; do set -f; [ $e -ef $f ] && u=1 && break; done; set -f; \
     [ $u = 0 ] && rm -f ./$f; done; exit 0"
);

/// The steps of the plan, in the order [`InstallPlan::next`] walks them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanStep {
    /// Run [`InstallPlan::probe`]; [`check_probe`] turns its output into the result.
    Probe,
    /// Run [`InstallPlan::start`] with a [`HostGate`]: verify the installed copy and, with the
    /// gate's token, let it start. Also the first step of every later start
    /// ([`InstallPlan::RESTART`]).
    Start,
    /// Run [`InstallPlan::install`], writing the host binary to its standard input.
    Install,
    /// Run [`InstallPlan::start`] again, on the copy that was just installed.
    StartInstalled,
}

/// How a step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StepResult {
    /// `Probe`: the architecture is the host's and the user is not root. `Install`: exit status
    /// 0. `Start`, `StartInstalled`: the gate returned its token, `go` was sent, and the host
    /// answered with `Ready`.
    Done,
    /// `Start`, `StartInstalled`: the gate refused the installed copy (missing, wrong size,
    /// wrong checksum), so nothing was executed.
    NotVerified,
    /// The distribution's user is root: the probe printed user ID 0, or a script exited with
    /// [`EXIT_ROOT`].
    Root,
    /// Anything else: the command could not be run, exited with another status, or the host
    /// did not complete the handshake.
    Failed,
}

/// Why the session runs in fallback mode, `wsl.exe` under ConPTY (spec §6.8 "Fallback").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FallbackReason {
    /// The architecture could not be determined or no host is built for it.
    ArchUnsupported,
    /// The commands would run as root, and the host never does (spec §6.8).
    RootUser,
    /// The host could not be written into the distribution (a locked-down distribution).
    InstallFailed,
    /// The copy that was just installed does not match the pinned checksum.
    ChecksumMismatch,
    /// The verified host did not start or did not complete the handshake.
    LaunchFailed,
}

/// What follows a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanNext {
    /// Run this step next.
    Run(PlanStep),
    /// The host is running.
    Started,
    /// The host cannot be used; the surface shows that it is in fallback mode.
    Fallback(FallbackReason),
}

/// Everything needed to get a verified host running in one distribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlan {
    /// Name of the installed file inside [`INSTALL_DIR`]: versioned and content-addressed.
    pub file_name: String,
    /// Prints the distribution's architecture and user ID ([`check_probe`]).
    pub probe: CommandSpec,
    /// Installs the host from standard input.
    pub install: CommandSpec,
    /// Streams the installed copy to a [`HostGate`] and, on `go`, becomes the host. Starting
    /// this command executes nothing of the installed file by itself.
    pub start: CommandSpec,
    /// Removes other versions that no process uses. Run it after [`PlanNext::Started`]; its
    /// failure is harmless.
    pub cleanup: CommandSpec,
}

impl InstallPlan {
    /// The first step for a distribution the daemon has not used since it started.
    pub const FIRST: PlanStep = PlanStep::Probe;

    /// The first step of every later start of the host in the same distribution: the copy is
    /// verified again (spec §6.8 "before every start").
    pub const RESTART: PlanStep = PlanStep::Start;

    /// The command of a step.
    #[must_use]
    pub fn command(&self, step: PlanStep) -> &CommandSpec {
        match step {
            PlanStep::Probe => &self.probe,
            PlanStep::Start | PlanStep::StartInstalled => &self.start,
            PlanStep::Install => &self.install,
        }
    }

    /// What follows `step`, given how it ended.
    ///
    /// Root ends the plan from every step. A copy that is not verified is installed once; a
    /// copy that fails verification right after it was installed ends the plan.
    #[must_use]
    pub const fn next(step: PlanStep, result: StepResult) -> PlanNext {
        use FallbackReason::{
            ArchUnsupported, ChecksumMismatch, InstallFailed, LaunchFailed, RootUser,
        };
        match (step, result) {
            (_, StepResult::Root) => PlanNext::Fallback(RootUser),
            (PlanStep::Probe, StepResult::Done) => PlanNext::Run(PlanStep::Start),
            (PlanStep::Probe, _) => PlanNext::Fallback(ArchUnsupported),
            (PlanStep::Start | PlanStep::StartInstalled, StepResult::Done) => PlanNext::Started,
            (PlanStep::Start, StepResult::NotVerified) => PlanNext::Run(PlanStep::Install),
            (PlanStep::StartInstalled, StepResult::NotVerified) => {
                PlanNext::Fallback(ChecksumMismatch)
            }
            (PlanStep::Start | PlanStep::StartInstalled, StepResult::Failed) => {
                PlanNext::Fallback(LaunchFailed)
            }
            (PlanStep::Install, StepResult::Done) => PlanNext::Run(PlanStep::StartInstalled),
            (PlanStep::Install, _) => PlanNext::Fallback(InstallFailed),
        }
    }
}

/// What the probe reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Probe {
    /// The distribution's architecture.
    pub arch: HostArch,
    /// The effective user ID the commands run as.
    pub uid: u32,
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')
}

/// `wsl.exe` in the given Windows system directory. The directory must be an absolute drive
/// path; the result is its normal form with `\wsl.exe` appended.
fn wsl_exe(system_dir: &Path) -> Result<PathBuf, PlanError> {
    let text = system_dir.to_str().ok_or(PlanError::SystemDirNotAbsolute)?;
    match parse_windows(text) {
        Ok(WindowsPath::Drive { letter, components }) if !components.is_empty() => {
            let mut all = components;
            all.push("wsl.exe");
            Ok(PathBuf::from(WindowsPath::drive_text(letter, &all)))
        }
        _ => Err(PlanError::SystemDirNotAbsolute),
    }
}

/// Validates the target and returns the program and the arguments every command starts with:
/// `--distribution <name> [--user <user>] --exec`.
fn base(target: &WslTarget<'_>) -> Result<(PathBuf, Vec<String>), PlanError> {
    let program = wsl_exe(target.system_dir)?;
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
    args.push("--exec".to_owned());
    Ok((program, args))
}

/// The versioned, content-addressed file name of `host` (module documentation).
fn host_file_name(host: &HostBinary) -> Result<String, PlanError> {
    let version = host.version;
    let valid = !version.is_empty()
        && version.len() <= 64
        && version.chars().all(|ch| is_name_char(ch) || ch == '+')
        && version.starts_with(|ch: char| ch.is_ascii_alphanumeric());
    if !valid {
        return Err(PlanError::InvalidVersion { version: version.to_owned() });
    }
    Ok(format!("{HOST_FILE_PREFIX}{version}-{}-{}", host.arch.as_str(), hex(&host.sha256[..8])))
}

fn command(base: &(PathBuf, Vec<String>), tail: &[&str], stdin: StdinSpec) -> CommandSpec {
    let mut args = base.1.clone();
    args.extend(tail.iter().map(|arg| (*arg).to_owned()));
    CommandSpec {
        program: base.0.clone(),
        args,
        // Makes `wsl.exe` print its own messages as UTF-8 instead of UTF-16.
        env: vec![("WSL_UTF8".to_owned(), "1".to_owned())],
        stdin,
    }
}

/// The command that prints the distribution's architecture and effective user ID
/// (`uname -m; id -u`). It needs no host binary, so the caller can pick the right
/// [`HostBinary`] before building the plan.
pub fn probe_command(target: &WslTarget<'_>) -> Result<CommandSpec, PlanError> {
    Ok(command(&base(target)?, &[SH, "-c", PROBE_SCRIPT], StdinSpec::Null))
}

/// Reads an architecture name as `uname -m` prints it. The text comes from the distribution
/// and is untrusted: only the known names are accepted.
pub fn parse_arch(text: &[u8]) -> Result<HostArch, PlanError> {
    match text.trim_ascii() {
        b"x86_64" => Ok(HostArch::X86_64),
        b"aarch64" | b"arm64" => Ok(HostArch::Aarch64),
        other => {
            let reported: String = String::from_utf8_lossy(other)
                .chars()
                .filter(|ch| !ch.is_control())
                .take(32)
                .collect();
            Err(PlanError::UnsupportedArch { reported })
        }
    }
}

/// Reads the output of [`probe_command`]: exactly two lines, an architecture and a decimal
/// user ID. Untrusted text; anything else is an error.
pub fn parse_probe(stdout: &[u8]) -> Result<Probe, PlanError> {
    let mut lines = stdout.trim_ascii().split(|byte| *byte == b'\n');
    let (Some(arch), Some(uid), None) = (lines.next(), lines.next(), lines.next()) else {
        // One line is what a distribution without `id` prints; report the architecture
        // problem if there is one, otherwise the missing user ID.
        parse_arch(stdout.trim_ascii().split(|byte| *byte == b'\n').next().unwrap_or(b""))?;
        return Err(PlanError::BadProbe);
    };
    let arch = parse_arch(arch)?;
    let uid = std::str::from_utf8(uid.trim_ascii())
        .ok()
        .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse::<u32>().ok())
        .ok_or(PlanError::BadProbe)?;
    Ok(Probe { arch, uid })
}

/// The result of [`PlanStep::Probe`] for `host`, from the probe's exit status and output:
/// [`StepResult::Root`] when the commands would run as root, [`StepResult::Done`] when the
/// architecture is the host's, [`StepResult::Failed`] otherwise.
#[must_use]
pub fn check_probe(host: &HostBinary, exit_code: Option<i32>, stdout: &[u8]) -> StepResult {
    match parse_probe(stdout) {
        Ok(Probe { uid: 0, .. }) => StepResult::Root,
        Ok(Probe { arch, .. }) if exit_code == Some(0) && arch == host.arch => StepResult::Done,
        _ => StepResult::Failed,
    }
}

/// The result of [`PlanStep::Install`] from its exit status.
#[must_use]
pub fn check_install(exit_code: Option<i32>) -> StepResult {
    match exit_code {
        Some(0) => StepResult::Done,
        Some(EXIT_ROOT) => StepResult::Root,
        _ => StepResult::Failed,
    }
}

/// The result of a start that the gate did not let through, from the command's exit status:
/// [`StepResult::Root`] when the script stopped because the user is root, otherwise
/// [`StepResult::NotVerified`].
#[must_use]
pub fn check_refused_start(exit_code: Option<i32>) -> StepResult {
    match exit_code {
        Some(EXIT_ROOT) => StepResult::Root,
        _ => StepResult::NotVerified,
    }
}

/// Builds the plan that gets `host` running in the target distribution: the exact commands to
/// probe the architecture and the user, install the versioned host file, and verify-and-start
/// it with stdio pipes (spec §6.8, §13.1). Walk it with [`InstallPlan::next`], starting at
/// [`InstallPlan::FIRST`].
///
/// Refuses a target or a host whose names cannot be passed safely, and a host whose bytes do
/// not match its own pinned checksum.
pub fn install_plan(target: &WslTarget<'_>, host: &HostBinary) -> Result<InstallPlan, PlanError> {
    let base = base(target)?;
    let file_name = host_file_name(host)?;
    if sha256(host.bytes) != host.sha256 {
        return Err(PlanError::EmbeddedChecksumMismatch);
    }
    let script =
        |script: &'static str, stdin| command(&base, &[SH, "-c", script, "sh", &file_name], stdin);
    Ok(InstallPlan {
        probe: command(&base, &[SH, "-c", PROBE_SCRIPT], StdinSpec::Null),
        install: script(INSTALL_SCRIPT, StdinSpec::Bytes(host.bytes)),
        start: script(START_SCRIPT, StdinSpec::Pipe),
        cleanup: script(CLEANUP_SCRIPT, StdinSpec::Null),
        file_name,
    })
}

/// The command that verifies and starts the installed host: [`InstallPlan::start`] on its own.
///
/// Spawning it executes nothing of the installed file. The command streams the file to the
/// caller's [`HostGate`] and waits; only the `go` line from the gate's [`Verified`] token lets
/// it execute what it streamed (spec §6.8 "verified before every start"). So there is no way
/// to launch through this crate's API without a successful verification.
pub fn launch_command(target: &WslTarget<'_>, host: &HostBinary) -> Result<CommandSpec, PlanError> {
    install_plan(target, host).map(|plan| plan.start)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEM_DIR: &str = "C:\\Windows\\System32";
    const WSL_EXE: &str = "C:\\Windows\\System32\\wsl.exe";
    const FAKE_HOST: &[u8] = b"\x7fELF not really a host binary\0\r\n\xff";

    fn target(distro: &str) -> WslTarget<'_> {
        WslTarget { system_dir: Path::new(SYSTEM_DIR), distro, user: None }
    }

    fn host() -> HostBinary {
        HostBinary {
            arch: HostArch::X86_64,
            version: "0.1.0",
            sha256: sha256(FAKE_HOST),
            bytes: FAKE_HOST,
        }
    }

    fn plan() -> InstallPlan {
        install_plan(&target("Ubuntu"), &host()).unwrap()
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// What the start command writes for an installed file with these bytes.
    fn stream(bytes: &[u8]) -> Vec<u8> {
        let mut out = format!("{}\n", bytes.len()).into_bytes();
        out.extend_from_slice(bytes);
        out
    }

    #[test]
    fn sha256_matches_the_standard_test_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_commands_are_exact_argument_lists() {
        let plan = plan();
        let name = plan.file_name.as_str();
        assert_eq!(
            plan.probe.args,
            strings(&["--distribution", "Ubuntu", "--exec", "/bin/sh", "-c", "uname -m; id -u"])
        );
        let with = |script: &str| {
            strings(&["--distribution", "Ubuntu", "--exec", "/bin/sh", "-c", script, "sh", name])
        };
        assert_eq!(plan.install.args, with(INSTALL_SCRIPT));
        assert_eq!(plan.start.args, with(START_SCRIPT));
        assert_eq!(plan.cleanup.args, with(CLEANUP_SCRIPT));

        for step in [&plan.probe, &plan.install, &plan.start, &plan.cleanup] {
            assert_eq!(step.program, Path::new(WSL_EXE));
            assert_eq!(step.env, [("WSL_UTF8".to_owned(), "1".to_owned())]);
        }
        // Stdio: the install reads the binary, the start keeps a pipe open for the gate's
        // answer and then the channel.
        assert_eq!(plan.probe.stdin, StdinSpec::Null);
        assert_eq!(plan.install.stdin, StdinSpec::Bytes(FAKE_HOST));
        assert_eq!(plan.start.stdin, StdinSpec::Pipe);
        assert_eq!(plan.cleanup.stdin, StdinSpec::Null);

        assert_eq!(launch_command(&target("Ubuntu"), &host()), Ok(plan.start.clone()));
        assert_eq!(probe_command(&target("Ubuntu")), Ok(plan.probe.clone()));
        assert_eq!(plan.command(PlanStep::Probe), &plan.probe);
        assert_eq!(plan.command(PlanStep::Start), &plan.start);
        assert_eq!(plan.command(PlanStep::StartInstalled), &plan.start);
        assert_eq!(plan.command(PlanStep::Install), &plan.install);
    }

    #[test]
    fn the_program_is_exactly_wsl_exe_in_the_system_directory() {
        // The caller passes the directory the operating system reported; the file name is
        // fixed here, so no other program can be named.
        for (dir, exe) in [
            ("C:\\Windows\\System32", "C:\\Windows\\System32\\wsl.exe"),
            ("C:\\Windows\\System32\\", "C:\\Windows\\System32\\wsl.exe"),
            ("c:/WINDOWS/system32", "C:\\WINDOWS\\system32\\wsl.exe"),
            ("D:\\WinNT\\System32", "D:\\WinNT\\System32\\wsl.exe"),
            ("C:\\Windows\\System32\\..\\Sysnative", "C:\\Windows\\Sysnative\\wsl.exe"),
        ] {
            let target = WslTarget { system_dir: Path::new(dir), distro: "Ubuntu", user: None };
            let plan = install_plan(&target, &host()).unwrap();
            for spec in [&plan.probe, &plan.install, &plan.start, &plan.cleanup] {
                assert_eq!(spec.program, Path::new(exe), "{dir}");
            }
            assert_eq!(probe_command(&target).unwrap().program, Path::new(exe));
        }
        for dir in [
            "",
            "System32",
            ".",
            "wsl.exe",
            "\\Windows\\System32",
            "C:",
            "C:\\",
            "C:System32",
            "\\\\server\\share\\System32",
            "\\\\?\\C:\\Windows\\System32",
            "/usr/bin",
            "%SystemRoot%\\System32",
            "C:\\Windows\\System32\\wsl.exe\0",
        ] {
            let target = WslTarget { system_dir: Path::new(dir), distro: "Ubuntu", user: None };
            assert_eq!(
                install_plan(&target, &host()),
                Err(PlanError::SystemDirNotAbsolute),
                "{dir:?}"
            );
            assert_eq!(probe_command(&target), Err(PlanError::SystemDirNotAbsolute), "{dir:?}");
        }
    }

    #[test]
    fn the_user_of_the_profile_is_a_separate_argument() {
        let target = WslTarget { user: Some("zoe.dev_1"), ..target("Ubuntu-24.04") };
        let plan = install_plan(&target, &host()).unwrap();
        assert_eq!(
            plan.start.args,
            strings(&[
                "--distribution",
                "Ubuntu-24.04",
                "--user",
                "zoe.dev_1",
                "--exec",
                "/bin/sh",
                "-c",
                START_SCRIPT,
                "sh",
                &plan.file_name,
            ])
        );
    }

    #[test]
    fn an_explicit_root_user_is_refused_when_the_plan_is_built() {
        let as_root = WslTarget { user: Some("root"), ..target("Ubuntu") };
        assert_eq!(install_plan(&as_root, &host()), Err(PlanError::RootUser));
        assert_eq!(probe_command(&as_root), Err(PlanError::RootUser));
        assert_eq!(launch_command(&as_root, &host()), Err(PlanError::RootUser));
        // A numeric name could be read as a user ID.
        for user in ["0", "1000"] {
            let numeric = WslTarget { user: Some(user), ..target("Ubuntu") };
            assert_eq!(
                install_plan(&numeric, &host()),
                Err(PlanError::InvalidUser { user: user.into() })
            );
        }
    }

    #[test]
    fn a_root_default_user_is_refused_by_the_probe_before_anything_is_written() {
        // Docker Desktop's distribution, or one created with `wsl --import`: no `--user`, and
        // the default user is root.
        let host = host();
        assert_eq!(check_probe(&host, Some(0), b"x86_64\n0\n"), StepResult::Root);
        // Root wins over every other finding.
        assert_eq!(check_probe(&host, Some(0), b"aarch64\n0\n"), StepResult::Root);
        assert_eq!(check_probe(&host, Some(1), b"x86_64\n0\n"), StepResult::Root);
        assert_eq!(
            InstallPlan::next(PlanStep::Probe, StepResult::Root),
            PlanNext::Fallback(FallbackReason::RootUser)
        );
        // A script that found itself running as root ends the plan from every step.
        assert_eq!(check_install(Some(EXIT_ROOT)), StepResult::Root);
        assert_eq!(check_refused_start(Some(EXIT_ROOT)), StepResult::Root);
        for step in [PlanStep::Probe, PlanStep::Start, PlanStep::Install, PlanStep::StartInstalled]
        {
            assert_eq!(
                InstallPlan::next(step, StepResult::Root),
                PlanNext::Fallback(FallbackReason::RootUser),
                "{step:?}"
            );
        }

        assert_eq!(check_probe(&host, Some(0), b"x86_64\n1000\n"), StepResult::Done);
        assert_eq!(check_probe(&host, Some(0), b"x86_64\r\n1000\r\n"), StepResult::Done);
        assert_eq!(check_probe(&host, Some(0), b"aarch64\n1000\n"), StepResult::Failed);
        assert_eq!(check_probe(&host, Some(3), b"x86_64\n1000\n"), StepResult::Failed);
        assert_eq!(check_probe(&host, None, b"x86_64\n1000\n"), StepResult::Failed);
        // A probe that does not say who it runs as is never accepted.
        let silent: [&[u8]; 6] =
            [b"x86_64\n", b"x86_64", b"", b"x86_64\n\n", b"x86_64\nroot\n", b"x86_64\n-1\n"];
        for output in silent {
            assert_eq!(check_probe(&host, Some(0), output), StepResult::Failed, "{output:?}");
        }
    }

    #[test]
    fn every_script_that_touches_files_refuses_to_run_as_root() {
        let guard = "set -f; IFS=; case x$(id -u) in x0|x|x*[!0-9]*) exit 96;; esac; \
                     case $HOME in /*) ;; *) exit 97;; esac; ";
        assert!(guard.contains(&format!("exit {EXIT_ROOT}")));
        assert!(guard.contains(&format!("exit {EXIT_NO_HOME}")));
        for script in [INSTALL_SCRIPT, START_SCRIPT, CLEANUP_SCRIPT] {
            // The guard is the very beginning: nothing runs before the user is known not to be
            // root, and `$HOME` is absolute.
            assert!(script.starts_with(guard), "{script}");
            let body = &script[guard.len()..];
            assert!(!body.contains("id -u"), "{script}");
        }
        // The guard runs before the first use of any file name.
        for script in [INSTALL_SCRIPT, START_SCRIPT, CLEANUP_SCRIPT] {
            let first_use = script.find("$HOME/").expect("the script uses $HOME");
            assert!(script.find("exit 96").expect("the guard") < first_use);
        }
    }

    #[test]
    fn the_scripts_are_constants_that_survive_any_quoting() {
        // The same text whatever the distribution, the user, or the host build.
        let other_host = HostBinary { arch: HostArch::Aarch64, version: "9.9.9-rc1+x", ..host() };
        let other_target = WslTarget { user: Some("someone"), ..target("my_distro.2") };
        let a = plan();
        let b = install_plan(&other_target, &other_host).unwrap();
        for (one, two) in [(&a.install, &b.install), (&a.start, &b.start), (&a.cleanup, &b.cleanup)]
        {
            let script = |spec: &CommandSpec| spec.args[spec.args.len() - 3].clone();
            assert_eq!(script(one), script(two));
            assert_eq!(one.args[one.args.len() - 4], "-c");
        }
        for script in [PROBE_SCRIPT, INSTALL_SCRIPT, START_SCRIPT, CLEANUP_SCRIPT] {
            assert!(!script.contains(['"', '\'', '\\', '\n', '\r', '`']), "{script}");
            assert!(script.is_ascii());
            assert!(!script.contains("  "), "a line continuation left spaces: {script}");
        }
        assert!(INSTALL_SCRIPT.contains(&format!("exit {EXIT_WRITE_FAILED}")));
        assert!(START_SCRIPT.contains(&format!("exit {EXIT_NOT_INSTALLED}")));
        assert!(START_SCRIPT.contains(&format!("exit {EXIT_NO_GO}")));
        assert!(CLEANUP_SCRIPT.contains(&format!("{HOST_FILE_PREFIX}*")));
        assert!(START_SCRIPT.contains(&format!("f=$HOME/{INSTALL_DIR}/$1")));
        assert!(INSTALL_SCRIPT.contains(&format!("d=$HOME/{INSTALL_DIR};")));
    }

    #[test]
    fn the_start_script_executes_only_the_descriptor_it_streamed_and_only_on_go() {
        // The file is opened once, on descriptor 3; size, bytes, and execution all go through
        // that descriptor, never through the path again.
        let script = START_SCRIPT;
        let open = script.find("exec 3<$f").expect("opens the file on descriptor 3");
        let size = script.find("wc -c </proc/self/fd/3").expect("prints the size");
        let bytes = script.find("cat /proc/self/fd/3").expect("prints the bytes");
        let wait = script.find("read -r g").expect("waits for the answer");
        let exec = script.find("exec /proc/self/fd/3").expect("executes the descriptor");
        assert!(open < size && size < bytes && bytes < wait && wait < exec, "{script}");
        assert_eq!(script.matches("$f").count(), 2, "the path is used to test and open only");
        assert_eq!(script.matches("exec /proc/self/fd/3").count(), 1);
        // The only execution is inside the `go` branch; everything else ends in exit 94.
        assert!(script.contains("case $g in go) exec /proc/self/fd/3;; esac; exit 94"));
        assert!(script.ends_with("exit 94"));
        // The answer of this API to a verified copy is that line, and nothing else is.
        let mut gate = HostGate::new(&host());
        let token = gate.feed(&stream(FAKE_HOST)).unwrap().expect("verified");
        assert_eq!(token.go(), b"go\n");
        assert_ne!(HostGate::NO_GO, b"go\n");
    }

    #[test]
    fn a_hostile_distribution_name_cannot_change_the_command() {
        let hostile = [
            "Ubuntu; rm -rf ~",
            "Ubuntu && calc",
            "Ubuntu\" --exec \"/bin/rm",
            "Ubuntu' -u 'root",
            "Ubuntu\n--user\nroot",
            "Ubuntu --user root",
            "Ubuntu\t-u\troot",
            "$(id)",
            "`id`",
            "%COMSPEC%",
            "a|b",
            "a>b",
            "..\\..\\x",
            "",
            "Übuntu",
        ];
        for name in hostile {
            assert!(
                matches!(install_plan(&target(name), &host()), Err(PlanError::Distro(_))),
                "{name:?}"
            );
            assert!(matches!(probe_command(&target(name)), Err(PlanError::Distro(_))), "{name:?}");
            assert!(matches!(launch_command(&target(name), &host()), Err(PlanError::Distro(_))));
        }
        // Names WSL accepts but `wsl.exe` could read as options.
        for name in ["--exec", "-u", "--user", "-"] {
            assert_eq!(
                install_plan(&target(name), &host()),
                Err(PlanError::DistroLooksLikeOption { name: name.into() }),
                "{name:?}"
            );
        }
        // Every accepted name is exactly one argument, right after `--distribution`, and the
        // rest of the command is the same as for any other distribution.
        let reference = plan();
        for name in ["Ubuntu-24.04", "docker-desktop", "a.b_c-d", "Z9"] {
            let plan = install_plan(&target(name), &host()).unwrap();
            for (spec, base) in
                [(&plan.install, &reference.install), (&plan.start, &reference.start)]
            {
                assert_eq!(spec.args[0], "--distribution");
                assert_eq!(spec.args[1], name);
                assert_eq!(spec.args[2..], base.args[2..]);
                assert_eq!(spec.args.iter().filter(|arg| arg.contains(name)).count(), 1);
            }
        }
    }

    #[test]
    fn a_hostile_user_or_version_cannot_change_the_command() {
        let long_user = "u".repeat(33);
        let users: [&str; 11] =
            ["", "-u", "a b", "a;b", "a\"b", "a'b", "a\nb", "$(id)", "a/b", "a\\b", &long_user];
        for user in users {
            let target = WslTarget { user: Some(user), ..target("Ubuntu") };
            assert_eq!(
                install_plan(&target, &host()),
                Err(PlanError::InvalidUser { user: user.to_owned() }),
                "{user:?}"
            );
        }
        // The version becomes part of a path inside the distribution.
        let long_version = "1".repeat(65);
        let versions: [&str; 12] = [
            "",
            "../../etc/passwd",
            "1.0/x",
            "1.0; rm -rf ~",
            "1.0 x",
            "-rf",
            ".hidden",
            "1.0\n",
            "1.0'",
            "$(id)",
            "1.0*",
            &long_version,
        ];
        for version in versions {
            let host =
                HostBinary { version: Box::leak(version.to_owned().into_boxed_str()), ..host() };
            assert_eq!(
                install_plan(&target("Ubuntu"), &host),
                Err(PlanError::InvalidVersion { version: version.to_owned() }),
                "{version:?}"
            );
        }
    }

    #[test]
    fn file_names_are_versioned_and_content_addressed() {
        let plan = plan();
        let digest = hex(&sha256(FAKE_HOST));
        assert_eq!(plan.file_name, format!("console-wsl-host-0.1.0-x86_64-{}", &digest[..16]));
        assert!(plan.file_name.starts_with(HOST_FILE_PREFIX));
        // A valid name is one path component with no character a shell or `wsl.exe` cares about.
        assert!(plan.file_name.chars().all(|ch| is_name_char(ch) || ch == '+'));

        // Another version, another architecture, or other bytes: another file.
        let newer = HostBinary { version: "0.2.0", ..host() };
        let arm = HostBinary { arch: HostArch::Aarch64, ..host() };
        const OTHER: &[u8] = b"another build with the same version number";
        let rebuilt = HostBinary { bytes: OTHER, sha256: sha256(OTHER), ..host() };
        let names: Vec<String> = [host(), newer, arm, rebuilt]
            .iter()
            .map(|host| install_plan(&target("Ubuntu"), host).unwrap().file_name)
            .collect();
        for (index, name) in names.iter().enumerate() {
            assert!(!names[..index].contains(name), "{names:?}");
        }
        assert_eq!(names[1], format!("console-wsl-host-0.2.0-x86_64-{}", &digest[..16]));
        assert_eq!(names[2], format!("console-wsl-host-0.1.0-aarch64-{}", &digest[..16]));
    }

    #[test]
    fn a_host_that_does_not_match_its_own_checksum_is_refused() {
        let mut wrong = sha256(FAKE_HOST);
        wrong[31] ^= 1;
        let inconsistent = HostBinary { sha256: wrong, ..host() };
        assert_eq!(
            install_plan(&target("Ubuntu"), &inconsistent),
            Err(PlanError::EmbeddedChecksumMismatch)
        );
        assert_eq!(
            launch_command(&target("Ubuntu"), &inconsistent),
            Err(PlanError::EmbeddedChecksumMismatch)
        );
    }

    const RESULTS: [StepResult; 4] =
        [StepResult::Done, StepResult::NotVerified, StepResult::Root, StepResult::Failed];

    /// Walks the plan with the given results, one per step.
    fn walk(first: PlanStep, results: &[StepResult]) -> (Vec<(PlanStep, StepResult)>, PlanNext) {
        let mut trace = Vec::new();
        let mut step = first;
        let mut results = results.iter().copied();
        loop {
            let result = results.next().expect("the plan ends within four steps");
            trace.push((step, result));
            match InstallPlan::next(step, result) {
                PlanNext::Run(next) => step = next,
                end => return (trace, end),
            }
        }
    }

    #[test]
    fn the_host_starts_only_through_a_verifying_start_step() {
        assert_eq!(InstallPlan::FIRST, PlanStep::Probe);
        assert_eq!(InstallPlan::RESTART, PlanStep::Start);
        let mut started = 0;
        for first in [InstallPlan::FIRST, InstallPlan::RESTART] {
            // Every sequence of four results.
            for code in 0..RESULTS.len().pow(4) {
                let results: Vec<StepResult> =
                    (0..4).map(|i| RESULTS[code / RESULTS.len().pow(i) % RESULTS.len()]).collect();
                let (trace, end) = walk(first, &results);
                assert!(trace.len() <= 4, "{trace:?}");
                let last = *trace.last().expect("at least one step");
                // The host counts as started only after a start step that verified the copy.
                assert_eq!(
                    end == PlanNext::Started,
                    matches!(last, (PlanStep::Start | PlanStep::StartInstalled, StepResult::Done)),
                    "{trace:?}"
                );
                started += usize::from(end == PlanNext::Started);
                for (index, (step, _)) in trace.iter().enumerate() {
                    match step {
                        // Installing happens only after the existing copy failed verification.
                        PlanStep::Install => {
                            assert_eq!(
                                trace[index - 1],
                                (PlanStep::Start, StepResult::NotVerified)
                            );
                        }
                        PlanStep::StartInstalled => {
                            assert_eq!(trace[index - 1], (PlanStep::Install, StepResult::Done));
                        }
                        PlanStep::Probe => assert_eq!(index, 0),
                        PlanStep::Start => {}
                    }
                }
                // Root anywhere ends the plan there.
                if let Some(index) = trace.iter().position(|(_, r)| *r == StepResult::Root) {
                    assert_eq!(index, trace.len() - 1);
                    assert_eq!(end, PlanNext::Fallback(FallbackReason::RootUser));
                }
                // A fresh copy that does not verify is never installed a second time.
                if last == (PlanStep::StartInstalled, StepResult::NotVerified) {
                    assert_eq!(end, PlanNext::Fallback(FallbackReason::ChecksumMismatch));
                }
            }
        }
        assert!(started > 0);

        // The paths, spelled out.
        use PlanStep::{Install, Probe, Start, StartInstalled};
        use StepResult::{Done, Failed, NotVerified};
        assert_eq!(
            walk(Probe, &[Done, Done]),
            (vec![(Probe, Done), (Start, Done)], PlanNext::Started)
        );
        assert_eq!(
            walk(Probe, &[Done, NotVerified, Done, Done]),
            (
                vec![(Probe, Done), (Start, NotVerified), (Install, Done), (StartInstalled, Done)],
                PlanNext::Started
            )
        );
        assert_eq!(walk(Start, &[Done]).1, PlanNext::Started);
        assert_eq!(walk(Probe, &[Failed]).1, PlanNext::Fallback(FallbackReason::ArchUnsupported));
        assert_eq!(
            walk(Probe, &[NotVerified]).1,
            PlanNext::Fallback(FallbackReason::ArchUnsupported)
        );
        assert_eq!(
            walk(Start, &[NotVerified, Failed]).1,
            PlanNext::Fallback(FallbackReason::InstallFailed)
        );
        assert_eq!(
            walk(Start, &[NotVerified, NotVerified]).1,
            PlanNext::Fallback(FallbackReason::InstallFailed)
        );
        assert_eq!(
            walk(Start, &[NotVerified, Done, NotVerified]).1,
            PlanNext::Fallback(FallbackReason::ChecksumMismatch)
        );
        assert_eq!(walk(Start, &[Failed]).1, PlanNext::Fallback(FallbackReason::LaunchFailed));
        assert_eq!(
            walk(Start, &[NotVerified, Done, Failed]).1,
            PlanNext::Fallback(FallbackReason::LaunchFailed)
        );
        assert_eq!(check_install(Some(0)), Done);
        assert_eq!(check_install(Some(EXIT_WRITE_FAILED)), Failed);
        assert_eq!(check_install(None), Failed);
        assert_eq!(check_refused_start(Some(EXIT_NOT_INSTALLED)), NotVerified);
        assert_eq!(check_refused_start(Some(EXIT_NO_GO)), NotVerified);
        assert_eq!(check_refused_start(None), NotVerified);
    }

    /// Feeds `data` in the given pieces; the token, if any, must come with the last piece.
    fn gate(pieces: &[&[u8]]) -> Result<bool, VerifyError> {
        let mut gate = HostGate::new(&host());
        let mut verified = false;
        for piece in pieces {
            if gate.feed(piece)?.is_some() {
                assert!(!verified, "the gate gave a second token");
                verified = true;
            }
        }
        if !verified {
            gate.end_of_stream()?;
        }
        Ok(verified)
    }

    #[test]
    fn the_gate_gives_its_token_only_for_the_pinned_bytes() {
        let len = FAKE_HOST.len() as u64;
        let good = stream(FAKE_HOST);
        assert_eq!(gate(&[&good]), Ok(true));
        // Any split gives the same answer, and the token comes with the last byte, not before.
        for cut in 0..=good.len() {
            assert_eq!(gate(&[&good[..cut], &[], &good[cut..]]), Ok(true), "cut {cut}");
            if cut < good.len() {
                let mut partial = HostGate::new(&host());
                assert_eq!(partial.feed(&good[..cut]), Ok(None), "cut {cut}");
                let received = cut as u64;
                assert_eq!(partial.end_of_stream(), Err(VerifyError::Incomplete { received }));
            }
        }
        let bytewise: Vec<&[u8]> = good.chunks(1).collect();
        assert_eq!(gate(&bytewise), Ok(true));
        // `wc` implementations that pad the number.
        let mut padded = format!("  {len} \r\n").into_bytes();
        padded.extend_from_slice(FAKE_HOST);
        assert_eq!(gate(&[&padded]), Ok(true));

        // One bit flipped anywhere in the file.
        for index in 0..FAKE_HOST.len() {
            let mut tampered = FAKE_HOST.to_vec();
            tampered[index] ^= 0x01;
            assert_eq!(gate(&[&stream(&tampered)]), Err(VerifyError::ChecksumMismatch), "{index}");
        }
        // Another size is refused from the size line alone, before the file arrives.
        for actual in [0, len - 1, len + 1, u64::MAX] {
            let mut gate = HostGate::new(&host());
            assert_eq!(
                gate.feed(format!("{actual}\n").as_bytes()),
                Err(VerifyError::SizeMismatch { expected: len, actual }),
            );
        }
        // Not installed: the command exits without output.
        assert_eq!(gate(&[]), Err(VerifyError::Incomplete { received: 0 }));
        // Truncated on the way.
        assert_eq!(
            gate(&[&good[..good.len() - 1]]),
            Err(VerifyError::Incomplete { received: good.len() as u64 - 1 })
        );
        // Anything that is not a size line.
        let headers: [&[u8]; 7] = [
            b"\n",
            b"abc\n",
            b"-1\n",
            b"1 2\n",
            b"0x10\n",
            b"99999999999999999999999\n",
            b"\x7fELF\n",
        ];
        for header in headers {
            assert_eq!(gate(&[header]), Err(VerifyError::BadHeader), "{header:?}");
        }
        assert_eq!(gate(&[&[b'1'; 100]]), Err(VerifyError::BadHeader));
        assert_eq!(gate(&[&[b' '; 31], &[b' '; 1]]), Err(VerifyError::BadHeader));
    }

    #[test]
    fn the_gate_stays_decided() {
        let good = stream(FAKE_HOST);
        // Bytes after the file, before the daemon answered: the script is waiting then.
        let mut with_extra = good.clone();
        with_extra.push(b'x');
        assert_eq!(gate(&[&with_extra]), Err(VerifyError::TrailingData));

        // After the token, the output belongs to the channel; the gate takes no more.
        let mut gate = HostGate::new(&host());
        assert!(gate.feed(&good).unwrap().is_some());
        assert_eq!(gate.end_of_stream(), Ok(()));
        assert_eq!(gate.feed(&[]), Ok(None));
        assert_eq!(gate.feed(b"x"), Err(VerifyError::TrailingData));
        // The token is given once: no later call returns another.
        assert_eq!(gate.feed(&[]), Err(VerifyError::TrailingData));
        assert_eq!(gate.end_of_stream(), Err(VerifyError::TrailingData));

        // An error is final, whatever arrives afterwards.
        let mut gate = HostGate::new(&host());
        assert_eq!(gate.feed(b"nonsense\n"), Err(VerifyError::BadHeader));
        assert_eq!(gate.feed(&good), Err(VerifyError::BadHeader));
        assert_eq!(gate.end_of_stream(), Err(VerifyError::BadHeader));
    }

    #[test]
    fn the_probe_is_read_from_untrusted_output() {
        assert_eq!(parse_probe(b"x86_64\n1000\n"), Ok(Probe { arch: HostArch::X86_64, uid: 1000 }));
        assert_eq!(parse_probe(b"aarch64\n0\n"), Ok(Probe { arch: HostArch::Aarch64, uid: 0 }));
        assert_eq!(
            parse_probe(b"  arm64\r\n 501 \r\n"),
            Ok(Probe { arch: HostArch::Aarch64, uid: 501 })
        );
        assert_eq!(
            parse_probe(b"x86_64\n4294967295\n"),
            Ok(Probe { arch: HostArch::X86_64, uid: u32::MAX })
        );
        let bad: [&[u8]; 8] = [
            b"x86_64\n",
            b"x86_64\n\n",
            b"x86_64\nroot\n",
            b"x86_64\n-1\n",
            b"x86_64\n+1\n",
            b"x86_64\n4294967296\n",
            b"x86_64\n1000\nextra\n",
            b"x86_64\n10 00\n",
        ];
        for output in bad {
            assert_eq!(parse_probe(output), Err(PlanError::BadProbe), "{output:?}");
        }
        let unsupported: [(&[u8], &str); 7] = [
            (b"armv7l\n1000\n", "armv7l"),
            (b"i686\n1000\n", "i686"),
            (b"", ""),
            (b"X86_64\n1000\n", "X86_64"),
            (b"riscv64\n", "riscv64"),
            (b"\x1b]0;evil\x07riscv64\n1000\n", "]0;evilriscv64"),
            (b"\xff\xfe\n1\n", "\u{fffd}\u{fffd}"),
        ];
        for (output, reported) in unsupported {
            assert_eq!(
                parse_probe(output),
                Err(PlanError::UnsupportedArch { reported: reported.into() }),
                "{output:?}"
            );
        }
        // A long answer is cut for the log.
        let Err(PlanError::UnsupportedArch { reported }) = parse_arch(&[b'a'; 10_000]) else {
            panic!("an unknown architecture");
        };
        assert_eq!(reported.len(), 32);
        assert_eq!(parse_arch(b" x86_64\n"), Ok(HostArch::X86_64));
        assert_eq!(HostArch::X86_64.as_str(), "x86_64");
        assert_eq!(HostArch::Aarch64.as_str(), "aarch64");
    }

    #[test]
    fn debug_output_does_not_dump_the_binary() {
        let text = format!("{:?} {:?} {:?}", host(), plan(), HostGate::new(&host()));
        assert!(text.contains(&format!("len: {}", FAKE_HOST.len())), "{text}");
        assert!(text.contains(&format!("Bytes({} bytes)", FAKE_HOST.len())), "{text}");
        assert!(!text.contains("127, 69, 76, 70"), "{text}");
    }

    #[test]
    fn to_command_passes_the_arguments_one_by_one_and_starts_nothing() {
        let plan = plan();
        let command = plan.start.to_command();
        assert_eq!(command.get_program(), Path::new(WSL_EXE).as_os_str());
        let args: Vec<String> =
            command.get_args().map(|arg| arg.to_str().unwrap().to_owned()).collect();
        assert_eq!(args, plan.start.args);
        let env: Vec<_> = command.get_envs().collect();
        assert_eq!(env, [(std::ffi::OsStr::new("WSL_UTF8"), Some(std::ffi::OsStr::new("1")))]);
    }
}
