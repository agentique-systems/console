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
//! <System32>\wsl.exe --distribution <name> [--user <user>] --exec /bin/sh -c <script> sh <file>
//! ```
//!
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
//! # Where the host is installed
//!
//! `$HOME/.local/share/console/console-wsl-host-<version>-<arch>-<first 16 hex digits of the
//! SHA-256>`. The directory is created with mode 0700 and the file with mode 0700. The name
//! carries the checksum, so two builds with the same version number never share a file, and an
//! installed file is never overwritten with different content (spec §6.7: "the updater never
//! replaces a binary that a running daemon uses"). `$HOME` is expanded inside the distribution;
//! nothing the distribution reports is used to build a later command.
//!
//! # Verification before every start
//!
//! The daemon does not ask the distribution whether the file is intact. The `verify` command
//! writes the installed file to its standard output, and the daemon hashes those bytes itself
//! ([`HostVerifier`]) and compares them with the pinned SHA-256. [`InstallPlan::next`] is the
//! only way to reach [`PlanStep::Launch`], and it gets there only from a verification that
//! succeeded.
//!
//! What this does not protect against: a process running as the same user inside the
//! distribution can replace the file between the verification and the start, or interfere with
//! the running host directly. The check catches corruption, a stale or truncated copy, and
//! tampering at rest; spec §13.1 treats the host as a trusted relay and everything it reports
//! as untrusted for exactly this reason.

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
    /// Absolute path of `wsl.exe` ([`system_wsl_exe`]). The commands never rely on a search
    /// through `PATH` or the current directory.
    pub wsl_exe: &'a Path,
    /// The distribution (spec §6.8 `--distribution <name>`).
    pub distro: &'a str,
    /// The user named in the profile; `None` is the distribution's default user. `root` is
    /// refused (spec §6.8 "never as root").
    pub user: Option<&'a str>,
}

/// What a command reads from its standard input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StdinSpec {
    /// Nothing: the null device.
    Null,
    /// Exactly these bytes, then end of file.
    Bytes(&'static [u8]),
    /// A pipe that stays open: the host channel.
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
    /// Absolute path of the program.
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
    /// [`WslTarget::wsl_exe`] is not an absolute Windows drive path.
    #[error("the path of wsl.exe is not an absolute drive path")]
    WslExeNotAbsolute,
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
}

/// Why the installed copy was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    /// The installed file is longer than the host binary. Reported as soon as the extra byte
    /// arrives, so the daemon stops reading.
    #[error("the installed host is longer than the expected {expected} bytes")]
    TooLong {
        /// Length of the pinned binary.
        expected: u64,
    },
    /// The installed file is shorter than the host binary (or missing: zero bytes).
    #[error("the installed host has {actual} bytes; expected {expected}")]
    TooShort {
        /// Length of the pinned binary.
        expected: u64,
        /// Bytes read.
        actual: u64,
    },
    /// The length is right and the SHA-256 is not.
    #[error("the installed host does not match the pinned checksum")]
    ChecksumMismatch,
}

/// SHA-256 of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Checks the bytes of the installed copy, as the `verify` command streams them back, against
/// the pinned checksum (spec §6.8 "verified against a checksum before every start").
///
/// The comparison happens in the daemon; no tool of the distribution is trusted to do it.
/// Memory use is constant, and input beyond the expected length is an immediate error, so a
/// file swapped for something endless cannot keep the daemon reading.
#[derive(Clone)]
pub struct HostVerifier {
    hasher: Sha256,
    expected_sha256: [u8; 32],
    expected_len: u64,
    seen: u64,
}

impl fmt::Debug for HostVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostVerifier")
            .field("expected_len", &self.expected_len)
            .field("seen", &self.seen)
            .finish_non_exhaustive()
    }
}

impl HostVerifier {
    /// A verifier for the installed copy of `host`.
    #[must_use]
    pub fn new(host: &HostBinary) -> Self {
        Self {
            hasher: Sha256::new(),
            expected_sha256: host.sha256,
            // A slice is never longer than `u64::MAX` bytes on a supported platform.
            expected_len: u64::try_from(host.bytes.len()).unwrap_or(u64::MAX),
            seen: 0,
        }
    }

    /// Feeds the next bytes read from the `verify` command's standard output.
    pub fn update(&mut self, chunk: &[u8]) -> Result<(), VerifyError> {
        let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        self.seen = self.seen.saturating_add(len);
        if self.seen > self.expected_len {
            return Err(VerifyError::TooLong { expected: self.expected_len });
        }
        self.hasher.update(chunk);
        Ok(())
    }

    /// Call at end of stream. `Ok` means the installed copy is byte-for-byte the pinned
    /// binary.
    pub fn finish(self) -> Result<(), VerifyError> {
        if self.seen > self.expected_len {
            return Err(VerifyError::TooLong { expected: self.expected_len });
        }
        if self.seen < self.expected_len {
            return Err(VerifyError::TooShort { expected: self.expected_len, actual: self.seen });
        }
        let actual: [u8; 32] = self.hasher.finalize().into();
        if actual == self.expected_sha256 { Ok(()) } else { Err(VerifyError::ChecksumMismatch) }
    }
}

/// Directory of the installed hosts, relative to `$HOME` inside the distribution.
pub const INSTALL_DIR: &str = ".local/share/console";

/// Prefix of every installed host file. `cleanup` only ever touches files with this prefix.
pub const HOST_FILE_PREFIX: &str = "console-wsl-host-";

/// The interpreter of the constant scripts.
const SH: &str = "/bin/sh";

/// Exit status of the scripts when `$HOME` is not an absolute path.
pub const EXIT_NO_HOME: i32 = 97;

/// Exit status of the install script when the upload could not be written.
pub const EXIT_WRITE_FAILED: i32 = 98;

// The scripts. Constants: nothing is ever formatted into them. No `"`, `'`, `\`, or line break
// (module documentation). `set -f` and `IFS=` make every unquoted expansion exactly one word.
// The `case` refuses an unset or relative `$HOME` instead of writing somewhere unexpected.

/// Prints the machine architecture.
const PROBE_SCRIPT: &str = "uname -m";

/// Writes the installed file `$1` to standard output. A missing file is a non-zero exit with
/// no output.
const VERIFY_SCRIPT: &str = "set -f; IFS=; case $HOME in /*) ;; *) exit 97;; esac; \
     exec cat $HOME/.local/share/console/$1";

/// Reads the host from standard input into a temporary file in the install directory, makes it
/// executable for the user only, and renames it to `$1`. The rename is atomic, so `$1` is never
/// a partly written file, and a running host with the same name keeps its own (unlinked) file.
const INSTALL_SCRIPT: &str = "set -f; IFS=; umask 077; case $HOME in /*) ;; *) exit 97;; esac; \
     d=$HOME/.local/share/console; mkdir -p $d || exit 98; t=$d/.$1.$$; \
     cat >$t && chmod 700 $t && mv -f $t $d/$1 || { rm -f $t; exit 98; }";

/// Replaces the shell with the installed host `$1`; standard input and output become the
/// channel.
const LAUNCH_SCRIPT: &str = "set -f; IFS=; case $HOME in /*) ;; *) exit 97;; esac; \
     exec $HOME/.local/share/console/$1";

/// Removes every installed host other than `$1` that no process is executing (spec §6.7 "the
/// old copy is removed when unused"). Pathname expansion is switched on only for the two
/// constant patterns and off again before a file name is used.
const CLEANUP_SCRIPT: &str = "set -f; IFS=; case $HOME in /*) ;; *) exit 97;; esac; \
     cd $HOME/.local/share/console || exit 0; k=$1; set +f; \
     for f in console-wsl-host-*; do set -f; \
     [ -f $f ] || continue; [ $f = $k ] && continue; u=0; set +f; \
     for e in /proc/[0-9]*/exe; do set -f; [ $e -ef $f ] && u=1 && break; done; set -f; \
     [ $u = 0 ] && rm -f ./$f; done; exit 0";

/// The steps of the plan, in the order [`InstallPlan::next`] walks them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanStep {
    /// Run [`InstallPlan::probe_arch`] and compare [`parse_arch`] of its output with
    /// [`HostBinary::arch`].
    ProbeArch,
    /// Run [`InstallPlan::verify`] and feed its output to a [`HostVerifier`]. Also the first
    /// step of every later start ([`InstallPlan::RESTART`]).
    Verify,
    /// Run [`InstallPlan::install`], writing the host binary to its standard input.
    Install,
    /// Run [`InstallPlan::verify`] again, on the copy that was just installed.
    VerifyInstalled,
    /// Run [`InstallPlan::launch`]; its standard input and output are the host channel.
    Launch,
}

/// Why the session runs in fallback mode, `wsl.exe` under ConPTY (spec §6.8 "Fallback").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FallbackReason {
    /// The architecture could not be determined or no host is built for it.
    ArchUnsupported,
    /// The host could not be written into the distribution (a locked-down distribution).
    InstallFailed,
    /// The copy that was just installed does not match the pinned checksum.
    ChecksumMismatch,
    /// The host did not start or did not complete the handshake.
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
    /// Prints the distribution's architecture ([`parse_arch`]).
    pub probe_arch: CommandSpec,
    /// Writes the installed file to standard output for [`HostVerifier`].
    pub verify: CommandSpec,
    /// Installs the host from standard input.
    pub install: CommandSpec,
    /// Starts the host with standard input and output as the channel.
    pub launch: CommandSpec,
    /// Removes other versions that no process uses. Run it after [`PlanNext::Started`]; its
    /// failure is harmless.
    pub cleanup: CommandSpec,
}

impl InstallPlan {
    /// The first step for a distribution the daemon has not used since it started.
    pub const FIRST: PlanStep = PlanStep::ProbeArch;

    /// The first step of every later start of the host in the same distribution: the copy is
    /// verified again (spec §6.8 "before every start").
    pub const RESTART: PlanStep = PlanStep::Verify;

    /// The command of a step.
    #[must_use]
    pub fn command(&self, step: PlanStep) -> &CommandSpec {
        match step {
            PlanStep::ProbeArch => &self.probe_arch,
            PlanStep::Verify | PlanStep::VerifyInstalled => &self.verify,
            PlanStep::Install => &self.install,
            PlanStep::Launch => &self.launch,
        }
    }

    /// What follows `step`, given whether it succeeded.
    ///
    /// Success means: for `ProbeArch`, the architecture equals the host's; for `Verify` and
    /// `VerifyInstalled`, [`HostVerifier::finish`] returned `Ok`; for `Install`, exit status 0;
    /// for `Launch`, the host sent `Ready`.
    ///
    /// `Launch` is reachable only from a successful verification, and a copy that fails
    /// verification right after it was installed is never started.
    #[must_use]
    pub const fn next(step: PlanStep, succeeded: bool) -> PlanNext {
        match (step, succeeded) {
            (PlanStep::ProbeArch, true) => PlanNext::Run(PlanStep::Verify),
            (PlanStep::ProbeArch, false) => PlanNext::Fallback(FallbackReason::ArchUnsupported),
            (PlanStep::Verify | PlanStep::VerifyInstalled, true) => PlanNext::Run(PlanStep::Launch),
            (PlanStep::Verify, false) => PlanNext::Run(PlanStep::Install),
            (PlanStep::Install, true) => PlanNext::Run(PlanStep::VerifyInstalled),
            (PlanStep::Install, false) => PlanNext::Fallback(FallbackReason::InstallFailed),
            (PlanStep::VerifyInstalled, false) => {
                PlanNext::Fallback(FallbackReason::ChecksumMismatch)
            }
            (PlanStep::Launch, true) => PlanNext::Started,
            (PlanStep::Launch, false) => PlanNext::Fallback(FallbackReason::LaunchFailed),
        }
    }
}

fn is_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')
}

/// Validates the target and returns the arguments every command starts with:
/// `--distribution <name> [--user <user>] --exec`.
fn base_args(target: &WslTarget<'_>) -> Result<Vec<String>, PlanError> {
    let exe = target.wsl_exe.to_str().ok_or(PlanError::WslExeNotAbsolute)?;
    if !matches!(parse_windows(exe), Ok(WindowsPath::Drive { .. })) {
        return Err(PlanError::WslExeNotAbsolute);
    }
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
    Ok(args)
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

fn command(
    target: &WslTarget<'_>,
    base: &[String],
    tail: &[&str],
    stdin: StdinSpec,
) -> CommandSpec {
    let mut args = base.to_vec();
    args.extend(tail.iter().map(|arg| (*arg).to_owned()));
    CommandSpec {
        program: target.wsl_exe.to_path_buf(),
        args,
        // Makes `wsl.exe` print its own messages as UTF-8 instead of UTF-16.
        env: vec![("WSL_UTF8".to_owned(), "1".to_owned())],
        stdin,
    }
}

/// The command that prints the distribution's architecture (`uname -m`). It needs no host
/// binary, so the caller can pick the right [`HostBinary`] before building the plan.
pub fn probe_arch_command(target: &WslTarget<'_>) -> Result<CommandSpec, PlanError> {
    let base = base_args(target)?;
    Ok(command(target, &base, &[SH, "-c", PROBE_SCRIPT], StdinSpec::Null))
}

/// Reads the output of [`probe_arch_command`]. The output comes from the distribution and is
/// untrusted: only the two known names are accepted.
pub fn parse_arch(stdout: &[u8]) -> Result<HostArch, PlanError> {
    match stdout.trim_ascii() {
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

/// Builds the plan that gets `host` running in the target distribution: the exact commands to
/// probe the architecture, verify the installed copy, install it, verify it again, and start
/// it with stdio pipes (spec §6.8, §13.1). Walk it with [`InstallPlan::next`], starting at
/// [`InstallPlan::FIRST`].
///
/// Refuses a target or a host whose names cannot be passed safely, and a host whose bytes do
/// not match its own pinned checksum.
pub fn install_plan(target: &WslTarget<'_>, host: &HostBinary) -> Result<InstallPlan, PlanError> {
    let base = base_args(target)?;
    let file_name = host_file_name(host)?;
    if sha256(host.bytes) != host.sha256 {
        return Err(PlanError::EmbeddedChecksumMismatch);
    }
    let script = |script: &'static str, stdin| {
        command(target, &base, &[SH, "-c", script, "sh", &file_name], stdin)
    };
    Ok(InstallPlan {
        probe_arch: command(target, &base, &[SH, "-c", PROBE_SCRIPT], StdinSpec::Null),
        verify: script(VERIFY_SCRIPT, StdinSpec::Null),
        install: script(INSTALL_SCRIPT, StdinSpec::Bytes(host.bytes)),
        launch: script(LAUNCH_SCRIPT, StdinSpec::Pipe),
        cleanup: script(CLEANUP_SCRIPT, StdinSpec::Null),
        file_name,
    })
}

/// The command that starts the installed host with its standard input and output as the
/// channel: [`InstallPlan::launch`] on its own.
///
/// **Run it only after a successful [`PlanStep::Verify`]** (spec §6.8 "before every start").
/// [`InstallPlan::next`] enforces that order; this function exists for callers that keep the
/// plan's steps apart.
pub fn launch_command(target: &WslTarget<'_>, host: &HostBinary) -> Result<CommandSpec, PlanError> {
    install_plan(target, host).map(|plan| plan.launch)
}

/// The absolute path of `wsl.exe` in the Windows system directory, or `None` when this is not
/// Windows or WSL is not installed. This is the thin edge that reads the real system; it does
/// not run anything.
#[must_use]
pub fn system_wsl_exe() -> Option<PathBuf> {
    system_wsl_exe_impl()
}

#[cfg(windows)]
fn system_wsl_exe_impl() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("SystemRoot")?);
    let exe = root.join("System32").join("wsl.exe");
    (root.is_absolute() && exe.is_file()).then_some(exe)
}

#[cfg(not(windows))]
fn system_wsl_exe_impl() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const WSL_EXE: &str = "C:\\Windows\\System32\\wsl.exe";
    const FAKE_HOST: &[u8] = b"\x7fELF not really a host binary\0\r\n\xff";

    fn target(distro: &str) -> WslTarget<'_> {
        WslTarget { wsl_exe: Path::new(WSL_EXE), distro, user: None }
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
            plan.probe_arch.args,
            strings(&["--distribution", "Ubuntu", "--exec", "/bin/sh", "-c", "uname -m"])
        );
        let with = |script: &str| {
            strings(&["--distribution", "Ubuntu", "--exec", "/bin/sh", "-c", script, "sh", name])
        };
        assert_eq!(plan.verify.args, with(VERIFY_SCRIPT));
        assert_eq!(plan.install.args, with(INSTALL_SCRIPT));
        assert_eq!(plan.launch.args, with(LAUNCH_SCRIPT));
        assert_eq!(plan.cleanup.args, with(CLEANUP_SCRIPT));

        for step in [&plan.probe_arch, &plan.verify, &plan.install, &plan.launch, &plan.cleanup] {
            assert_eq!(step.program, Path::new(WSL_EXE));
            assert_eq!(step.env, [("WSL_UTF8".to_owned(), "1".to_owned())]);
        }
        // Stdio: the install reads the binary, the launch keeps a pipe open for the channel.
        assert_eq!(plan.probe_arch.stdin, StdinSpec::Null);
        assert_eq!(plan.verify.stdin, StdinSpec::Null);
        assert_eq!(plan.install.stdin, StdinSpec::Bytes(FAKE_HOST));
        assert_eq!(plan.launch.stdin, StdinSpec::Pipe);
        assert_eq!(plan.cleanup.stdin, StdinSpec::Null);

        assert_eq!(launch_command(&target("Ubuntu"), &host()), Ok(plan.launch.clone()));
        assert_eq!(probe_arch_command(&target("Ubuntu")), Ok(plan.probe_arch.clone()));
        assert_eq!(plan.command(PlanStep::ProbeArch), &plan.probe_arch);
        assert_eq!(plan.command(PlanStep::Verify), &plan.verify);
        assert_eq!(plan.command(PlanStep::VerifyInstalled), &plan.verify);
        assert_eq!(plan.command(PlanStep::Install), &plan.install);
        assert_eq!(plan.command(PlanStep::Launch), &plan.launch);
    }

    #[test]
    fn the_user_of_the_profile_is_a_separate_argument() {
        let target = WslTarget { user: Some("zoe.dev_1"), ..target("Ubuntu-24.04") };
        let plan = install_plan(&target, &host()).unwrap();
        assert_eq!(
            plan.launch.args,
            strings(&[
                "--distribution",
                "Ubuntu-24.04",
                "--user",
                "zoe.dev_1",
                "--exec",
                "/bin/sh",
                "-c",
                LAUNCH_SCRIPT,
                "sh",
                &plan.file_name,
            ])
        );
    }

    #[test]
    fn the_host_never_runs_as_root() {
        let as_root = WslTarget { user: Some("root"), ..target("Ubuntu") };
        assert_eq!(install_plan(&as_root, &host()), Err(PlanError::RootUser));
        assert_eq!(probe_arch_command(&as_root), Err(PlanError::RootUser));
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
    fn the_scripts_are_constants_that_survive_any_quoting() {
        // The same text whatever the distribution, the user, or the host build.
        let other_host = HostBinary { arch: HostArch::Aarch64, version: "9.9.9-rc1+x", ..host() };
        let other_target = WslTarget { user: Some("someone"), ..target("my_distro.2") };
        let a = plan();
        let b = install_plan(&other_target, &other_host).unwrap();
        for (one, two) in [
            (&a.verify, &b.verify),
            (&a.install, &b.install),
            (&a.launch, &b.launch),
            (&a.cleanup, &b.cleanup),
        ] {
            let script = |spec: &CommandSpec| spec.args[spec.args.len() - 3].clone();
            assert_eq!(script(one), script(two));
            assert_eq!(one.args[one.args.len() - 4], "-c");
        }
        for script in [PROBE_SCRIPT, VERIFY_SCRIPT, INSTALL_SCRIPT, LAUNCH_SCRIPT, CLEANUP_SCRIPT] {
            assert!(!script.contains(['"', '\'', '\\', '\n', '\r', '`']), "{script}");
            assert!(script.is_ascii());
        }
        // Every script that expands a variable switches off globbing and splitting first, and
        // refuses a `$HOME` that is not absolute.
        for script in [VERIFY_SCRIPT, INSTALL_SCRIPT, LAUNCH_SCRIPT, CLEANUP_SCRIPT] {
            assert!(script.starts_with("set -f; IFS=; "), "{script}");
            assert!(script.contains("case $HOME in /*) ;; *) exit 97;; esac;"), "{script}");
            assert!(script.contains("$HOME/.local/share/console"), "{script}");
        }
        assert!(INSTALL_SCRIPT.contains(&format!("exit {EXIT_WRITE_FAILED}")));
        assert!(LAUNCH_SCRIPT.contains(&format!("exit {EXIT_NO_HOME}")));
        assert!(CLEANUP_SCRIPT.contains(&format!("{HOST_FILE_PREFIX}*")));
        assert!(LAUNCH_SCRIPT.contains(&format!("$HOME/{INSTALL_DIR}/$1")));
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
            assert!(
                matches!(probe_arch_command(&target(name)), Err(PlanError::Distro(_))),
                "{name:?}"
            );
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
                [(&plan.install, &reference.install), (&plan.launch, &reference.launch)]
            {
                assert_eq!(spec.args[0], "--distribution");
                assert_eq!(spec.args[1], name);
                assert_eq!(spec.args[2..], base.args[2..]);
                assert_eq!(spec.args.iter().filter(|arg| arg.contains(name)).count(), 1);
            }
        }
    }

    #[test]
    fn a_hostile_user_version_or_program_path_cannot_change_the_command() {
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
        // `wsl.exe` is never looked up by name.
        for exe in [
            "wsl.exe",
            "wsl",
            ".\\wsl.exe",
            "System32\\wsl.exe",
            "\\\\server\\share\\wsl.exe",
            "/usr/bin/wsl",
            "",
        ] {
            let target = WslTarget { wsl_exe: Path::new(exe), distro: "Ubuntu", user: None };
            assert_eq!(
                install_plan(&target, &host()),
                Err(PlanError::WslExeNotAbsolute),
                "{exe:?}"
            );
            assert_eq!(probe_arch_command(&target), Err(PlanError::WslExeNotAbsolute), "{exe:?}");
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

    /// Walks the plan with every possible sequence of outcomes.
    fn walk(first: PlanStep, outcomes: &[bool]) -> (Vec<(PlanStep, bool)>, PlanNext) {
        let mut trace = Vec::new();
        let mut step = first;
        let mut outcomes = outcomes.iter().copied();
        loop {
            let succeeded = outcomes.next().expect("the plan ends within five steps");
            trace.push((step, succeeded));
            match InstallPlan::next(step, succeeded) {
                PlanNext::Run(next) => step = next,
                end => return (trace, end),
            }
        }
    }

    #[test]
    fn the_checksum_is_verified_before_every_launch() {
        assert_eq!(InstallPlan::FIRST, PlanStep::ProbeArch);
        assert_eq!(InstallPlan::RESTART, PlanStep::Verify);
        let mut launches = 0;
        for first in [InstallPlan::FIRST, InstallPlan::RESTART] {
            for bits in 0u32..32 {
                let outcomes: Vec<bool> = (0..5).map(|bit| (bits >> bit) & 1 == 1).collect();
                let (trace, end) = walk(first, &outcomes);
                assert!(trace.len() <= 5);
                for (index, (step, _)) in trace.iter().enumerate() {
                    if *step == PlanStep::Launch {
                        launches += 1;
                        // The step right before a launch is a verification that succeeded.
                        let before = trace[index - 1];
                        assert!(
                            matches!(before, (PlanStep::Verify | PlanStep::VerifyInstalled, true)),
                            "{trace:?}"
                        );
                    }
                    if *step == PlanStep::Install {
                        // Installing happens only after the existing copy failed verification.
                        assert_eq!(trace[index - 1], (PlanStep::Verify, false), "{trace:?}");
                    }
                }
                // The host counts as started only after a launch that succeeded.
                assert_eq!(
                    end == PlanNext::Started,
                    trace.last() == Some(&(PlanStep::Launch, true))
                );
                // A failed verification of a fresh copy never leads to a launch.
                if trace.contains(&(PlanStep::VerifyInstalled, false)) {
                    assert_eq!(end, PlanNext::Fallback(FallbackReason::ChecksumMismatch));
                    assert!(!trace.iter().any(|(step, _)| *step == PlanStep::Launch));
                }
            }
        }
        assert!(launches > 0);

        // The paths, spelled out.
        use PlanStep::{Install, Launch, ProbeArch, Verify, VerifyInstalled};
        assert_eq!(
            walk(ProbeArch, &[true, true, true]),
            (vec![(ProbeArch, true), (Verify, true), (Launch, true)], PlanNext::Started)
        );
        assert_eq!(
            walk(ProbeArch, &[true, false, true, true, true]),
            (
                vec![
                    (ProbeArch, true),
                    (Verify, false),
                    (Install, true),
                    (VerifyInstalled, true),
                    (Launch, true)
                ],
                PlanNext::Started
            )
        );
        assert_eq!(walk(Verify, &[true, true]).1, PlanNext::Started);
        assert_eq!(
            walk(ProbeArch, &[false]).1,
            PlanNext::Fallback(FallbackReason::ArchUnsupported)
        );
        assert_eq!(
            walk(Verify, &[false, false]).1,
            PlanNext::Fallback(FallbackReason::InstallFailed)
        );
        assert_eq!(
            walk(Verify, &[false, true, false]).1,
            PlanNext::Fallback(FallbackReason::ChecksumMismatch)
        );
        assert_eq!(
            walk(Verify, &[true, false]).1,
            PlanNext::Fallback(FallbackReason::LaunchFailed)
        );
    }

    #[test]
    fn the_verifier_accepts_only_the_pinned_bytes() {
        let host = host();
        let verify = |chunks: &[&[u8]]| {
            let mut verifier = HostVerifier::new(&host);
            for chunk in chunks {
                verifier.update(chunk)?;
            }
            verifier.finish()
        };
        let len = FAKE_HOST.len() as u64;
        assert_eq!(verify(&[FAKE_HOST]), Ok(()));
        // Any chunking gives the same answer.
        for cut in 0..=FAKE_HOST.len() {
            assert_eq!(verify(&[&FAKE_HOST[..cut], &[], &FAKE_HOST[cut..]]), Ok(()), "cut {cut}");
        }
        // Missing or truncated.
        assert_eq!(verify(&[]), Err(VerifyError::TooShort { expected: len, actual: 0 }));
        assert_eq!(
            verify(&[&FAKE_HOST[..10]]),
            Err(VerifyError::TooShort { expected: len, actual: 10 })
        );
        // One bit flipped anywhere.
        for index in 0..FAKE_HOST.len() {
            let mut tampered = FAKE_HOST.to_vec();
            tampered[index] ^= 0x01;
            assert_eq!(verify(&[&tampered]), Err(VerifyError::ChecksumMismatch), "byte {index}");
        }
        // Longer: refused when the extra byte arrives, without waiting for the end.
        let mut verifier = HostVerifier::new(&host);
        verifier.update(FAKE_HOST).unwrap();
        assert_eq!(verifier.update(b"x"), Err(VerifyError::TooLong { expected: len }));
        assert_eq!(verifier.finish(), Err(VerifyError::TooLong { expected: len }));
        let mut long = FAKE_HOST.to_vec();
        long.extend_from_slice(b"appended payload");
        assert_eq!(verify(&[&long]), Err(VerifyError::TooLong { expected: len }));
    }

    #[test]
    fn the_architecture_is_read_from_untrusted_output() {
        assert_eq!(parse_arch(b"x86_64\n"), Ok(HostArch::X86_64));
        assert_eq!(parse_arch(b"x86_64"), Ok(HostArch::X86_64));
        assert_eq!(parse_arch(b"  aarch64\r\n"), Ok(HostArch::Aarch64));
        assert_eq!(parse_arch(b"arm64\n"), Ok(HostArch::Aarch64));
        let unsupported: [(&[u8], &str); 7] = [
            (b"armv7l\n", "armv7l"),
            (b"i686\n", "i686"),
            (b"", ""),
            (b"x86_64\nx86_64\n", "x86_64x86_64"),
            (b"X86_64\n", "X86_64"),
            (b"\x1b]0;evil\x07riscv64", "]0;evilriscv64"),
            (b"\xff\xfe", "\u{fffd}\u{fffd}"),
        ];
        for (output, reported) in unsupported {
            assert_eq!(
                parse_arch(output),
                Err(PlanError::UnsupportedArch { reported: reported.into() }),
                "{output:?}"
            );
        }
        // A long answer is cut for the log.
        let Err(PlanError::UnsupportedArch { reported }) = parse_arch(&[b'a'; 10_000]) else {
            panic!("an unknown architecture");
        };
        assert_eq!(reported.len(), 32);
        assert_eq!(HostArch::X86_64.as_str(), "x86_64");
        assert_eq!(HostArch::Aarch64.as_str(), "aarch64");
    }

    #[test]
    fn debug_output_does_not_dump_the_binary() {
        let text = format!("{:?} {:?}", host(), plan());
        assert!(text.contains(&format!("len: {}", FAKE_HOST.len())), "{text}");
        assert!(text.contains(&format!("Bytes({} bytes)", FAKE_HOST.len())), "{text}");
        assert!(!text.contains("127, 69, 76, 70"), "{text}");
    }

    #[test]
    fn to_command_passes_the_arguments_one_by_one_and_starts_nothing() {
        let plan = plan();
        let command = plan.launch.to_command();
        assert_eq!(command.get_program(), Path::new(WSL_EXE).as_os_str());
        let args: Vec<String> =
            command.get_args().map(|arg| arg.to_str().unwrap().to_owned()).collect();
        assert_eq!(args, plan.launch.args);
        let env: Vec<_> = command.get_envs().collect();
        assert_eq!(env, [(std::ffi::OsStr::new("WSL_UTF8"), Some(std::ffi::OsStr::new("1")))]);
    }

    #[test]
    fn the_system_wsl_exe_is_an_absolute_path_or_absent() {
        // Reads the environment and the file system only; nothing is started.
        match system_wsl_exe() {
            Some(exe) => {
                assert_eq!(std::env::consts::OS, "windows");
                assert!(exe.is_absolute());
                assert_eq!(exe.file_name().and_then(|name| name.to_str()), Some("wsl.exe"));
                let target = WslTarget { wsl_exe: &exe, distro: "Ubuntu", user: None };
                assert!(probe_arch_command(&target).is_ok());
            }
            None => println!(
                "no wsl.exe in the system directory (not Windows, or WSL is not installed)"
            ),
        }
    }
}
