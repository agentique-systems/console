//! Tests that run real programs.
//!
//! The constant scripts of the agent install (`console_wsl::install`) run under a POSIX `sh` of
//! the machine (`/bin/sh`, or Git for Windows' `sh.exe`) with `HOME` pointing into a temporary
//! directory. They show what the scripts do, without WSL, and skip with a visible reason when no
//! such shell exists. Nothing here calls `wsl.exe`.
//!
//! Every child process is waited for with a deadline and killed when it passes, and none opens
//! a window.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use console_wsl::install::{
    AGENT_FILE_PREFIX, EXIT_NO_GO, EXIT_NO_HOME, EXIT_NOT_INSTALLED, EXIT_NOT_PRIVATE, EXIT_ROOT,
    GO, INSTALL_DIR, INSTALL_SCRIPT, NO_GO, cleanup_args, install_args, install_result, start_args,
};
use console_wsl::{
    AgentArch, AgentBinary, CheckOutcome, CheckReader, FallbackReason, ShellQuoting, WslTarget,
    quote_for_shell,
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Finished {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn spawn(command: &mut Command) -> Result<Child> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: a test must never open a console window on the user's screen.
        command.creation_flags(0x0800_0000);
    }
    command.spawn().with_context(|| format!("spawning {command:?}"))
}

fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        drop(pipe.read_to_end(&mut bytes));
        bytes
    })
}

/// Waits for the child until the deadline; kills it when the deadline passes.
fn wait(child: &mut Child, deadline: Instant, what: &str) -> Result<Option<i32>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code());
        }
        if Instant::now() >= deadline {
            drop(child.kill());
            drop(child.wait());
            bail!("{what} did not finish within {TIMEOUT:?} and was killed");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs a command to completion with optional standard input, killing it at the deadline.
fn run(mut command: Command, stdin: Option<&[u8]>) -> Result<Finished> {
    command.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = spawn(&mut command)?;
    let writer = stdin.map(|bytes| {
        let mut pipe = child.stdin.take().expect("stdin was piped");
        let bytes = bytes.to_vec();
        // A child that exits early closes the pipe; that is its answer, not a test failure.
        std::thread::spawn(move || drop(pipe.write_all(&bytes)))
    });
    let out = drain(child.stdout.take().expect("stdout was piped"));
    let err = drain(child.stderr.take().expect("stderr was piped"));
    let code = wait(&mut child, Instant::now() + TIMEOUT, &format!("{command:?}"))?;
    if let Some(writer) = writer {
        writer.join().expect("the writer thread does not panic");
    }
    Ok(Finished {
        code,
        stdout: out.join().expect("the reader thread does not panic"),
        stderr: err.join().expect("the reader thread does not panic"),
    })
}

// --- a local POSIX shell ----------------------------------------------------------------------

/// A POSIX `sh` of this machine. On Windows only Git's `sh.exe` at its fixed install location
/// is used, never a `PATH` search: `bash.exe` in System32 is the WSL launcher.
fn local_sh() -> Option<PathBuf> {
    let candidates: Vec<PathBuf> = if cfg!(windows) {
        ["ProgramFiles", "ProgramW6432"]
            .iter()
            .filter_map(std::env::var_os)
            .map(|root| PathBuf::from(root).join("Git").join("usr").join("bin").join("sh.exe"))
            .collect()
    } else {
        vec![PathBuf::from("/bin/sh")]
    };
    let found = candidates.iter().find(|path| path.is_file()).cloned();
    if found.is_none() {
        println!("SKIP: no local POSIX shell found in {candidates:?}");
    }
    found
}

/// `path` as the local shell sees it. Git's shell wants `/c/Users/x` for `C:\Users\x`.
fn sh_path(path: &Path) -> String {
    let text = path.to_str().expect("temporary paths are Unicode");
    if !cfg!(windows) {
        return text.to_owned();
    }
    let text = text.strip_prefix("\\\\?\\").unwrap_or(text);
    let (drive, rest) = text.split_once(':').expect("a drive path");
    format!("/{}{}", drive.to_ascii_lowercase(), rest.replace('\\', "/"))
}

/// A sandbox: a temporary directory with a `HOME` in it, and optionally an `id` command of the
/// test's choosing in front of the real one.
struct Sandbox {
    sh: PathBuf,
    dir: tempfile::TempDir,
    home: PathBuf,
    fake_bin: Option<PathBuf>,
}

impl Sandbox {
    fn new(home_name: &str) -> Option<Self> {
        let sh = local_sh()?;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let home = dir.path().join(home_name);
        std::fs::create_dir_all(&home).expect("the sandbox home");
        // A home as `useradd` makes it, whatever this machine's umask: the install refuses a
        // group-writable one.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o750))
                .expect("the sandbox home's mode");
        }
        Some(Self { sh, dir, home, fake_bin: None })
    }

    /// From now on `id` prints `output`, whatever its arguments: the scripts cannot be run as
    /// root here, so the user ID they see is injected.
    fn fake_id(&mut self, output: &str) {
        let bin = self.dir.path().join("fakebin");
        std::fs::create_dir_all(&bin).expect("the fake bin directory");
        let id = bin.join("id");
        std::fs::write(&id, format!("#!/bin/sh\necho {output}\n")).expect("the fake id");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&id, std::fs::Permissions::from_mode(0o755))
                .expect("an executable fake id");
        }
        self.fake_bin = Some(bin);
    }

    fn install_dir(&self) -> PathBuf {
        INSTALL_DIR.split('/').fold(self.home.clone(), |path, part| path.join(part))
    }

    /// The local equivalent of a `wsl.exe` command: the same script and arguments, run by the
    /// local shell instead of `wsl.exe --exec /bin/sh`.
    fn local(&self, args: &[String]) -> Command {
        let exec = args.iter().position(|arg| arg == "--exec").expect("--exec");
        let tail = &args[exec + 1..];
        assert_eq!(tail[0], "/bin/sh");
        self.sh_command(&tail[1..], &sh_path(&self.home))
    }

    fn sh_command(&self, args: &[String], home: &str) -> Command {
        let mut command = self.tool(&self.sh);
        command.args(args).env("HOME", home);
        command
    }

    /// A program of the local POSIX environment, started in the sandbox directory.
    fn tool(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command.current_dir(self.dir.path());
        let mut dirs: Vec<PathBuf> = self.fake_bin.iter().cloned().collect();
        if cfg!(windows) {
            // Git's shell finds `cat`, `mkdir`, … next to itself.
            dirs.push(self.sh.parent().expect("sh.exe is in a directory").to_path_buf());
        }
        dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
        command.env("PATH", std::env::join_paths(dirs).expect("a PATH"));
        command
    }

    fn install(&self, agent: &AgentBinary) -> Result<Finished> {
        run(self.local(&install_args(&target(), &agent.file_name())?), Some(&agent.bytes))
    }

    /// Installs `agent`; `false` (with a visible skip) where the local shell cannot see the
    /// sandbox as private: Git for Windows maps NTFS permissions onto POSIX modes its own way.
    fn installed_ok(&self, agent: &AgentBinary) -> Result<bool> {
        let installed = self.install(agent)?;
        match installed.code {
            Some(0) => Ok(true),
            Some(EXIT_NOT_PRIVATE) if cfg!(windows) => {
                println!(
                    "SKIP: Git's shell does not see the temporary home as private (mode or owner \
                     mapped from NTFS); the install refuses it, as it should"
                );
                Ok(false)
            }
            code => {
                bail!("install ended with {code:?}: {}", String::from_utf8_lossy(&installed.stderr))
            }
        }
    }

    fn cleanup(&self, agent: &AgentBinary) -> Result<Finished> {
        run(self.local(&cleanup_args(&target(), &agent.file_name())?), None)
    }

    /// Runs the start as the session host does: answers [`GO`] only for a verified copy, and
    /// only when `go` is set.
    fn start(&self, agent: &AgentBinary, go: bool) -> Result<Started> {
        run_start(self.local(&start_args(&target(), &agent.file_name())?), agent, go, &|| ())
    }

    fn installed(&self) -> Vec<String> {
        let mut names: Vec<String> = match std::fs::read_dir(self.install_dir()) {
            Ok(entries) => entries
                .map(|entry| {
                    entry.expect("a directory entry").file_name().into_string().expect("Unicode")
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        names.sort();
        names
    }

    /// The local shell's `uname -m` and `id -u`.
    fn machine(&self) -> (Vec<u8>, u32) {
        let mut command = self.tool(&self.sh);
        command.args(["-c", "uname -m; id -u"]);
        let finished = run(command, None).expect("uname and id run");
        let text = String::from_utf8_lossy(&finished.stdout).into_owned();
        let mut lines = text.lines();
        let arch = lines.next().unwrap_or_default().as_bytes().to_vec();
        let uid = lines.next().and_then(|line| line.trim().parse().ok()).unwrap_or(u32::MAX);
        (arch, uid)
    }

    /// An agent "built for" the architecture this machine's `uname -m` reports.
    fn agent(&self, bytes: &[u8], version: &str) -> Option<AgentBinary> {
        let (arch, _) = self.machine();
        match AgentArch::parse(&arch) {
            Some(arch) => Some(AgentBinary::new(arch, version, bytes.to_vec()).expect("valid")),
            None => {
                println!(
                    "SKIP: this machine's architecture is not one the agent is built for: {:?}",
                    String::from_utf8_lossy(&arch)
                );
                None
            }
        }
    }

    fn verified(&self) -> CheckOutcome {
        CheckOutcome::Verified { home: sh_path(&self.home), uid: self.machine().1 }
    }
}

/// What a start did.
struct Started {
    /// The decision, as the session host makes it.
    outcome: CheckOutcome,
    code: Option<i32>,
    /// What arrived after the decision: the output of the program that ran, if any.
    after: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs a start the way the session host does: feeds its output to a [`CheckReader`] until it
/// decides, runs `before_answer` while the start waits, answers [`GO`] for a verified copy when
/// `go` is set and [`NO_GO`] otherwise, and collects the rest.
fn run_start(
    mut command: Command,
    agent: &AgentBinary,
    go: bool,
    before_answer: &dyn Fn(),
) -> Result<Started> {
    command.stdin(Stdio::piped());
    let mut child = spawn(&mut command)?;
    let mut stdin = child.stdin.take().context("stdin")?;
    let mut stdout = child.stdout.take().context("stdout")?;
    let err = drain(child.stderr.take().context("stderr")?);
    let (sender, chunks) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        while let Ok(len @ 1..) = stdout.read(&mut buffer) {
            if sender.send(buffer[..len].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + TIMEOUT;
    let next = |child: &mut Child| -> Result<Option<Vec<u8>>> {
        match chunks.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(chunk) => Ok(Some(chunk)),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                drop(child.kill());
                drop(child.wait());
                bail!("the start produced nothing for {TIMEOUT:?} and was killed");
            }
        }
    };
    let mut reader = CheckReader::new(agent);
    let mut ended = false;
    while !reader.decided() {
        match next(&mut child)? {
            Some(chunk) => reader.feed(&chunk),
            None => {
                ended = true;
                break;
            }
        }
    }
    let outcome = if ended {
        let code = wait(&mut child, deadline, "the start")?;
        return Ok(Started {
            outcome: reader.finish(code),
            code,
            after: Vec::new(),
            stderr: err.join().expect("the reader does not panic"),
        });
    } else {
        reader.verdict()
    };
    before_answer();
    let answer = if go && matches!(outcome, CheckOutcome::Verified { .. }) { GO } else { NO_GO };
    // A write error means the start has already exited; its exit status tells the rest.
    drop(stdin.write_all(answer));
    drop(stdin);
    let mut after = Vec::new();
    while let Some(chunk) = next(&mut child)? {
        after.extend_from_slice(&chunk);
    }
    let code = wait(&mut child, deadline, "the start")?;
    Ok(Started { outcome, code, after, stderr: err.join().expect("the reader does not panic") })
}

/// Every file and directory name below `root`.
fn names_below(root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("a readable directory") {
            let entry = entry.expect("a directory entry");
            names.push(entry.file_name().to_string_lossy().into_owned());
            if entry.file_type().expect("a file type").is_dir() {
                pending.push(entry.path());
            }
        }
    }
    names.sort();
    names
}

fn target() -> WslTarget<'static> {
    WslTarget { distro: "Ubuntu", user: None }
}

/// Every byte value, CR LF pairs, and a NUL: nothing an install may alter.
fn binary_pattern() -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..=255).cycle().take(4096).collect();
    bytes.extend_from_slice(b"\r\n\n\r\0\x1a\xff tail");
    bytes
}

/// A stand-in for the agent: a script that says `ready`.
const STAND_IN: &[u8] = b"#!/bin/sh\nprintf ready\n";

/// What an attacker puts in the agent's place.
const HIJACK: &[u8] = b"#!/bin/sh\nprintf hijacked\n";

#[test]
fn install_writes_the_agent_and_the_start_streams_it_back_for_verification() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(&binary_pattern(), "0.1.0") else { return Ok(()) };
    let home = sh_path(&sandbox.home);

    // Nothing installed yet: the start says so and creates nothing.
    let missing = sandbox.start(&agent, true)?;
    assert_eq!(
        missing.code,
        Some(EXIT_NOT_INSTALLED),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert_eq!(missing.outcome, CheckOutcome::Install { home: home.clone() });
    assert!(sandbox.installed().is_empty());

    if !sandbox.installed_ok(&agent)? {
        return Ok(());
    }
    assert_eq!(install_result(Some(0)), Ok(()));
    // Exactly one file, under the versioned name, with exactly the bytes; no temporary left.
    assert_eq!(sandbox.installed(), [agent.file_name()]);
    let path = sandbox.install_dir().join(agent.file_name());
    assert_eq!(std::fs::read(&path)?, agent.bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        // The per-user directory is private (spec §6.10).
        assert_eq!(std::fs::metadata(sandbox.install_dir())?.permissions().mode() & 0o777, 0o700);
    }

    // The start streams every byte unchanged and the host's own hash verifies them; without
    // `go` it exits and executes nothing.
    let declined = sandbox.start(&agent, false)?;
    assert_eq!(
        declined.outcome,
        sandbox.verified(),
        "{}",
        String::from_utf8_lossy(&declined.stderr)
    );
    assert_eq!(declined.code, Some(EXIT_NO_GO));
    assert!(declined.after.is_empty());

    // Installing again is harmless.
    assert!(sandbox.installed_ok(&agent)?);
    assert_eq!(sandbox.installed(), [agent.file_name()]);
    assert_eq!(sandbox.start(&agent, false)?.outcome, sandbox.verified());
    Ok(())
}

#[test]
fn a_verified_copy_runs_through_the_descriptor_it_was_read_from() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    if !sandbox.installed_ok(&agent)? {
        return Ok(());
    }
    let started = sandbox.start(&agent, true)?;
    assert_eq!(started.outcome, sandbox.verified());
    assert_eq!(started.after, b"ready", "{}", String::from_utf8_lossy(&started.stderr));
    assert_eq!(started.code, Some(0));
    Ok(())
}

#[test]
fn a_copy_changed_in_the_distribution_is_installed_again_never_started() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    let home = sh_path(&sandbox.home);
    if !sandbox.installed_ok(&agent)? {
        return Ok(());
    }
    let path = sandbox.install_dir().join(agent.file_name());

    // Same length, other content; longer; shorter; empty; another program.
    let mut same_len = STAND_IN.to_vec();
    let at = same_len.len() - 4;
    same_len[at..at + 3].copy_from_slice(b"pwd");
    let mut longer = STAND_IN.to_vec();
    longer.extend_from_slice(b"printf appended\n");
    for content in [&same_len[..], &longer, &STAND_IN[..10], b"", HIJACK] {
        std::fs::write(&path, content)?;
        let refused = sandbox.start(&agent, true)?;
        assert_eq!(refused.outcome, CheckOutcome::Install { home: home.clone() }, "{content:?}");
        // Not executed: what arrived after the decision is at most the rest of the file.
        assert!(content.ends_with(&refused.after), "{:?}", String::from_utf8_lossy(&refused.after));
        assert_eq!(refused.code, Some(EXIT_NO_GO));
    }
    // Installed again, the copy verifies and runs.
    assert!(sandbox.installed_ok(&agent)?);
    assert_eq!(sandbox.start(&agent, true)?.after, b"ready");
    Ok(())
}

#[test]
fn an_agent_of_another_architecture_is_not_started() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    let other = match agent.arch {
        AgentArch::X86_64 => AgentArch::Aarch64,
        AgentArch::Aarch64 => AgentArch::X86_64,
    };
    let foreign = AgentBinary::new(other, "0.1.0", STAND_IN.to_vec())?;
    if !sandbox.installed_ok(&foreign)? {
        return Ok(());
    }
    let started = sandbox.start(&foreign, true)?;
    assert_eq!(started.outcome, CheckOutcome::ArchMismatch);
    assert!(started.after.is_empty());
    Ok(())
}

/// Spec §6.10 "never as root": each script refuses on its own. The user ID is injected through
/// a stand-in `id` command, because these tests cannot run as root.
#[test]
fn nothing_is_installed_started_or_removed_as_root() -> Result<()> {
    let Some(mut sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    // An agent installed earlier by an ordinary user, and an older version next to it.
    if !sandbox.installed_ok(&agent)? {
        return Ok(());
    }
    let old = sandbox.install_dir().join(format!("{AGENT_FILE_PREFIX}0.0.1-old"));
    std::fs::write(&old, b"old")?;
    let before = names_below(&sandbox.home);

    // `0`: root. Empty and not a number: the user cannot be determined, which is refused too.
    for id_output in ["0", "", "root", "0 0", "-1"] {
        sandbox.fake_id(id_output);
        let install = sandbox.install(&agent)?;
        assert_eq!(install.code, Some(EXIT_ROOT), "install with id {id_output:?}");
        assert_eq!(install_result(install.code), Err(FallbackReason::RootUser));

        let started = sandbox.start(&agent, true)?;
        assert_eq!(started.code, Some(EXIT_ROOT), "start with id {id_output:?}");
        // Not even streamed, let alone executed.
        assert_eq!(started.outcome, CheckOutcome::Root);
        assert!(started.after.is_empty());

        assert_eq!(sandbox.cleanup(&agent)?.code, Some(EXIT_ROOT));
        assert!(old.exists(), "cleanup ran as root");
        assert_eq!(names_below(&sandbox.home), before, "id {id_output:?} changed the home");
    }
    Ok(())
}

/// ADR-116 §3: the install refuses an install directory, or one above it from `$HOME` down,
/// that is a symbolic link, not the user's, or writable by others; and an install directory
/// writable by its group; it writes nothing. (A group-writable directory above it:
/// `a_parent_writable_only_by_the_users_private_group_is_accepted`.)
#[cfg(unix)]
#[test]
fn the_install_refuses_a_directory_that_is_not_private() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    let local = sandbox.home.join(".local");
    let share = local.join("share");
    let mode = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod")
    };
    std::fs::create_dir_all(&share)?;
    mode(&sandbox.home, 0o700);
    mode(&local, 0o700);
    mode(&share, 0o700);

    // Other-writable: refused, nothing written.
    for bad in [0o707, 0o777, 0o702] {
        mode(&local, bad);
        let install = sandbox.install(&agent)?;
        assert_eq!(install.code, Some(EXIT_NOT_PRIVATE), "mode {bad:o}");
        assert_eq!(install_result(install.code), Err(FallbackReason::InstallDirNotPrivate));
        assert!(!sandbox.install_dir().exists(), "mode {bad:o}");
    }
    mode(&local, 0o700);

    // The install directory itself writable by its group or others: refused, nothing written.
    let console = sandbox.install_dir();
    std::fs::create_dir(&console)?;
    for bad in [0o770, 0o720, 0o702] {
        mode(&console, bad);
        let install = sandbox.install(&agent)?;
        assert_eq!(install.code, Some(EXIT_NOT_PRIVATE), "mode {bad:o}");
        assert!(sandbox.installed().is_empty(), "mode {bad:o}");
    }
    std::fs::remove_dir(&console)?;

    // A symbolic link on the way, to a private directory elsewhere: refused.
    let elsewhere = sandbox.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere)?;
    mode(&elsewhere, 0o700);
    std::fs::remove_dir(&share)?;
    std::os::unix::fs::symlink(&elsewhere, &share)?;
    assert_eq!(sandbox.install(&agent)?.code, Some(EXIT_NOT_PRIVATE));
    assert!(names_below(&elsewhere).is_empty(), "written through the link");
    std::fs::remove_file(&share)?;

    // A home that is not the user's (the root directory): refused before anything is made.
    let mut foreign = sandbox.tool(&sandbox.sh);
    foreign.args(&install_args(&target(), &agent.file_name())?[4..]).env("HOME", "/");
    let finished = run(foreign, Some(&agent.bytes))?;
    if finished.code == Some(EXIT_ROOT) {
        println!("SKIP (one case): these tests run as root here");
    } else {
        assert_eq!(
            finished.code,
            Some(EXIT_NOT_PRIVATE),
            "{}",
            String::from_utf8_lossy(&finished.stderr)
        );
    }

    // Private again: installed, and the directory it made is 0700.
    assert!(sandbox.installed_ok(&agent)?);
    assert_eq!(std::fs::metadata(&share)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(sandbox.start(&agent, true)?.after, b"ready");
    Ok(())
}

#[test]
fn an_agent_that_cannot_be_installed_ends_in_fallback() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    // A locked-down distribution: the place of the install directory is taken by a file.
    let share = sandbox.home.join(".local").join("share");
    std::fs::create_dir_all(&share)?;
    std::fs::write(share.join("console"), b"not a directory")?;
    assert!(matches!(sandbox.start(&agent, true)?.outcome, CheckOutcome::Install { .. }));
    let install = sandbox.install(&agent)?;
    assert!(install_result(install.code).is_err(), "{:?}", install.code);
    assert_eq!(std::fs::read(share.join("console"))?, b"not a directory");
    Ok(())
}

#[test]
fn a_home_with_spaces_and_pattern_characters_is_one_word() -> Result<()> {
    // `*` and `?` cannot be in a Windows directory name; the rest can.
    let name = if cfg!(windows) { "my home [ab] $x ;&" } else { "my home [ab] $x ;& * ?" };
    let Some(sandbox) = Sandbox::new(name) else { return Ok(()) };
    // Decoys that a split or expanded `$HOME` would hit.
    for decoy in ["my", "home", "a", "b"] {
        std::fs::create_dir_all(sandbox.dir.path().join(decoy))?;
    }
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    if !sandbox.installed_ok(&agent)? {
        return Ok(());
    }
    assert_eq!(sandbox.start(&agent, true)?.after, b"ready");
    assert_eq!(sandbox.installed(), [agent.file_name()]);
    assert_eq!(sandbox.cleanup(&agent)?.code, Some(0));
    assert_eq!(sandbox.installed(), [agent.file_name()]);
    // Nothing landed outside the home.
    for decoy in ["my", "home", "a", "b"] {
        assert_eq!(std::fs::read_dir(sandbox.dir.path().join(decoy))?.count(), 0, "{decoy}");
    }
    Ok(())
}

/// Review round 3: the install's private-group check reads `/etc/group` and `/etc/passwd` to
/// their last line, with or without its line break, and any doubt (another member, another
/// user with the group, a group ID it cannot read as the system does, an NIS line) takes the
/// relaxation away. The check is the install script's own text, run against sample files.
#[test]
fn the_private_group_check_reads_every_line_and_refuses_on_doubt() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let start = INSTALL_SCRIPT.find("k=0;").context("the group check")?;
    let end = INSTALL_SCRIPT.find(" for d in").context("the directory loop")?;
    let (group, passwd) = (sandbox.dir.path().join("group"), sandbox.dir.path().join("passwd"));
    let check = INSTALL_SCRIPT[start..end]
        .replace("/etc/group", &sh_path(&group))
        .replace("/etc/passwd", &sh_path(&passwd));
    let ada = "ada:x:1000:1000::/home/ada:/bin/sh";
    let cases: [(&str, String, String, &str); 8] = [
        ("clean", "root:x:0:\nada:x:1000:\n".into(), format!("{ada}\n"), "1"),
        ("no final line breaks", "root:x:0:\nada:x:1000:".into(), ada.into(), "1"),
        ("empty lines", "ada:x:1000:\n\n".into(), format!("{ada}\n\n"), "1"),
        (
            "another user with the group on an unterminated last line",
            "ada:x:1000:\n".into(),
            format!("{ada}\nbob:x:1001:1000::/home/bob:/bin/sh"),
            "0",
        ),
        ("a member on an unterminated last line", "ada:x:1000:bob".into(), ada.into(), "0"),
        (
            "a group ID with a leading zero",
            "ada:x:1000:\n".into(),
            format!("{ada}\nbob:x:1001:01000::/home/bob:/bin/sh\n"),
            "0",
        ),
        ("an NIS line", "ada:x:1000:\n+:::\n".into(), format!("{ada}\n"), "0"),
        ("the group is not listed", "root:x:0:".into(), ada.into(), "0"),
    ];
    for (name, groups, users, expected) in cases {
        std::fs::write(&group, groups)?;
        std::fs::write(&passwd, users)?;
        let mut command = sandbox.tool(&sandbox.sh);
        command.args(["-c", &format!("set -f; IFS=; g=1000; n=ada; p=1; {check} echo p=$p")]);
        let finished = run(command, None)?;
        let said = String::from_utf8_lossy(&finished.stdout).trim().to_owned();
        assert_eq!(
            said,
            format!("p={expected}"),
            "{name}: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
    }
    Ok(())
}

#[test]
fn the_scripts_refuse_a_home_that_is_not_absolute() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let name = "console-wsl-agent-x";
    for args in [
        start_args(&target(), name)?,
        install_args(&target(), name)?,
        cleanup_args(&target(), name)?,
    ] {
        let exec = args.iter().position(|arg| arg == "--exec").expect("--exec");
        // `HOME` is set by `env` inside the POSIX world. Set from here, Git's runtime would
        // rewrite a relative `HOME` into an absolute path before the script sees it.
        let env = if cfg!(windows) {
            sandbox.sh.with_file_name("env.exe")
        } else {
            PathBuf::from("/usr/bin/env")
        };
        let mut command = sandbox.tool(&env);
        command.arg("HOME=relative/home").args(&args[exec + 1..]);
        let finished = run(command, Some(b"go\ndata"))?;
        assert_eq!(finished.code, Some(EXIT_NO_HOME), "{args:?}");
        assert!(finished.stdout.is_empty());
    }
    // Nothing was written anywhere.
    assert_eq!(names_below(sandbox.dir.path()), ["home"]);
    Ok(())
}

#[test]
fn text_in_the_file_name_argument_is_never_executed() -> Result<()> {
    // `AgentBinary::file_name` only makes safe names. This shows the second line of defence:
    // even if one reached a script, it would be data. The marker file must never appear.
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let hostile = [
        "x; touch MARKER",
        "x && touch MARKER",
        "x | touch MARKER",
        "$(touch MARKER)",
        "`touch MARKER`",
        "x\ntouch MARKER",
        "x' ; touch MARKER ; '",
        "x\" ; touch MARKER ; \"",
        "-rf",
        "x y",
        "$HOME",
    ];
    for args in
        [start_args(&target(), "f")?, install_args(&target(), "f")?, cleanup_args(&target(), "f")?]
    {
        let exec = args.iter().position(|arg| arg == "--exec").expect("--exec");
        let script = &args[exec + 3];
        for name in hostile {
            let args = ["-c".to_owned(), script.clone(), "sh".to_owned(), name.to_owned()];
            // `no`: the start must not go on to execute what the install wrote.
            let finished =
                run(sandbox.sh_command(&args, &sh_path(&sandbox.home)), Some(b"no\ndata"))?;
            let names = names_below(sandbox.dir.path());
            assert!(
                !names.iter().any(|found| found == "MARKER"),
                "{name:?} ran a command: {names:?}\n{}",
                String::from_utf8_lossy(&finished.stderr)
            );
        }
    }
    Ok(())
}

#[test]
fn cleanup_removes_other_versions_and_nothing_else() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.2.0") else { return Ok(()) };
    // Without an install directory there is nothing to do.
    assert_eq!(sandbox.cleanup(&agent)?.code, Some(0));

    let old = AgentBinary::new(agent.arch, "0.1.0", STAND_IN.to_vec())?;
    if !sandbox.installed_ok(&old)? {
        return Ok(());
    }
    assert!(sandbox.installed_ok(&agent)?);
    let dir = sandbox.install_dir();
    std::fs::write(dir.join(format!("{AGENT_FILE_PREFIX}0.0.9-aarch64-0123456789abcdef")), b"old")?;
    std::fs::write(dir.join("notes.txt"), b"not ours")?;
    std::fs::write(dir.join("console-wsl-host-0.1.0"), b"not this cleanup's either")?;
    std::fs::create_dir(dir.join(format!("{AGENT_FILE_PREFIX}directory")))?;
    assert_eq!(sandbox.installed().len(), 6);

    let finished = sandbox.cleanup(&agent)?;
    assert_eq!(finished.code, Some(0), "{}", String::from_utf8_lossy(&finished.stderr));
    let mut expected = vec![
        agent.file_name(),
        format!("{AGENT_FILE_PREFIX}directory"),
        "console-wsl-host-0.1.0".to_owned(),
        "notes.txt".to_owned(),
    ];
    expected.sort();
    assert_eq!(sandbox.installed(), expected);
    // The current agent is intact.
    assert_eq!(sandbox.start(&agent, false)?.outcome, sandbox.verified());
    Ok(())
}

/// Spec §6.8: old copies are removed when unused — and kept while a process runs one.
#[cfg(target_os = "linux")]
#[test]
fn cleanup_keeps_a_copy_that_a_process_is_executing() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.2.0") else { return Ok(()) };
    assert!(sandbox.installed_ok(&agent)?);
    let running = sandbox.install_dir().join(format!("{AGENT_FILE_PREFIX}0.1.0-running"));
    let idle = sandbox.install_dir().join(format!("{AGENT_FILE_PREFIX}0.1.0-idle"));
    std::fs::copy("/bin/sleep", &running)?;
    std::fs::copy("/bin/sleep", &idle)?;
    let mut child = Command::new(&running).arg("30").spawn()?;

    let finished = sandbox.cleanup(&agent);
    drop(child.kill());
    drop(child.wait());
    assert_eq!(finished?.code, Some(0));
    assert!(running.exists(), "an agent that is running was removed");
    assert!(!idle.exists(), "an unused agent was kept");

    // Once it has ended, the next cleanup removes it.
    assert_eq!(sandbox.cleanup(&agent)?.code, Some(0));
    assert_eq!(sandbox.installed(), [agent.file_name()]);
    Ok(())
}

/// Review F3: the start checks the file it opened before it streams a byte of it: a copy the
/// group or others could write, a file of another owner (here: the installed name links to
/// `/etc/passwd`, root's), or one with an ACL is refused ([`EXIT_FILE_NOT_PRIVATE`]); nothing
/// is read or run. Linux: `/proc/self/fd/3` is the opened file.
#[cfg(target_os = "linux")]
#[test]
fn the_start_refuses_a_copy_that_another_user_could_write() -> Result<()> {
    use console_wsl::install::EXIT_FILE_NOT_PRIVATE;
    use std::os::unix::fs::PermissionsExt;
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    assert!(sandbox.installed_ok(&agent)?);
    let path = sandbox.install_dir().join(agent.file_name());
    let refused = |what: &str| -> Result<()> {
        let started = sandbox.start(&agent, true)?;
        assert_eq!(
            started.code,
            Some(EXIT_FILE_NOT_PRIVATE),
            "{what}: {}",
            String::from_utf8_lossy(&started.stderr)
        );
        assert_eq!(started.outcome, CheckOutcome::NotPrivate, "{what}");
        assert!(started.after.is_empty(), "{what}: something ran");
        Ok(())
    };

    // A genuine copy, writable by its group, then by others.
    for bad in [0o720, 0o702, 0o766] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(bad))?;
        refused(&format!("mode {bad:o}"))?;
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    assert_eq!(sandbox.start(&agent, true)?.after, b"ready");

    // A file of another owner under the agent's name.
    if sandbox.machine().1 == 0 {
        println!("SKIP (one case): these tests run as root here");
    } else {
        let own = path.with_extension("own");
        std::fs::rename(&path, &own)?;
        std::os::unix::fs::symlink("/etc/passwd", &path)?;
        refused("a file of another owner")?;
        std::fs::remove_file(&path)?;
        std::fs::rename(&own, &path)?;
    }

    // An ACL that grants nothing writable (its mask stays read-only): still refused.
    match add_acl(&path, 0o4, 0o700) {
        Some(()) => refused("an ACL")?,
        None => println!("SKIP (one case): no ACLs can be set here"),
    }
    Ok(())
}

/// Gives `path` (of `mode`) an ACL entry for user 65534 with `perm` (`rwx` bits), and the mask
/// that needs: with `setfacl -m`, or where that tool is missing, the same ACL written as the
/// `system.posix_acl_access` attribute through Python. `None` where neither can.
#[cfg(target_os = "linux")]
fn add_acl(path: &Path, perm: u16, mode: u32) -> Option<()> {
    let quiet = |command: &mut Command| {
        command.stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    };
    let rwx: String = [(4, 'r'), (2, 'w'), (1, 'x')]
        .iter()
        .map(|&(bit, letter)| if perm & bit == 0 { '-' } else { letter })
        .collect();
    let entry = format!("u:65534:{rwx}");
    if quiet(Command::new("setfacl").args(["-m", &entry]).arg(path)) {
        return Some(());
    }
    // `posix_acl_xattr`: version 2, then (tag, perm, id) entries in tag order.
    let bits = |shift: u32| u16::try_from((mode >> shift) & 0o7).expect("three bits");
    let (owner, group, other) = (bits(6), bits(3), bits(0));
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (0x01u16, owner, u32::MAX),
        (0x02, perm, 65534),
        (0x04, group, u32::MAX),
        (0x10, perm | group, u32::MAX),
        (0x20, other, u32::MAX),
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    let hex: String = acl.iter().map(|byte| format!("{byte:02x}")).collect();
    let script = "import os, sys; \
                  os.setxattr(sys.argv[1], 'system.posix_acl_access', bytes.fromhex(sys.argv[2]))";
    quiet(Command::new("python3").args(["-c", script]).arg(path).arg(hex)).then_some(())
}

/// Whether the install may accept a directory above the install directory that the user's
/// primary group can write, here: the conditions of `console_wsl::install`, read from the
/// system independently of the script. The text says why not.
#[cfg(target_os = "linux")]
fn private_group(sandbox: &Sandbox) -> Result<Result<u32, String>> {
    let mut command = sandbox.tool(&sandbox.sh);
    command.args(["-c", "id -g; id -un; id -gn; ls --version | head -n 1"]);
    let text = String::from_utf8_lossy(&run(command, None)?.stdout).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    let [gid, user, group, ls] = lines[..] else {
        return Ok(Err(format!("`id` and `ls` printed {text:?}")));
    };
    if group != user {
        return Ok(Err(format!("the primary group {group:?} is not named {user:?}")));
    }
    if !(ls.contains("GNU") && ls.contains("coreutils")) {
        return Ok(Err(format!("`ls` is not GNU's: {ls:?}")));
    }
    let fields = |line: &str| -> Vec<String> { line.split(':').map(str::to_owned).collect() };
    let groups: Vec<Vec<String>> = std::fs::read_to_string("/etc/group")?
        .lines()
        .map(fields)
        .filter(|entry| entry.get(2).map(String::as_str) == Some(gid))
        .collect();
    let alone = |entry: &Vec<String>| {
        entry[0] == user && entry.get(3).is_none_or(|members| members.is_empty())
    };
    if groups.is_empty() || !groups.iter().all(alone) {
        return Ok(Err(format!("group {gid} in /etc/group: {groups:?}")));
    }
    let shared = std::fs::read_to_string("/etc/passwd")?
        .lines()
        .map(fields)
        .any(|entry| entry.get(3).map(String::as_str) == Some(gid) && entry[0] != user);
    if shared {
        return Ok(Err(format!("another user has group {gid} as its primary group")));
    }
    Ok(gid.parse().map_err(|_| format!("a group ID {gid:?}")))
}

/// Review F3: a directory above the install directory may be writable by the user's own private
/// group (its only member, by `/etc/group` and `/etc/passwd`), and by no other group, and not
/// with an ACL. Where the user's group is not private here, it is refused, as it must be.
#[cfg(target_os = "linux")]
#[test]
fn a_parent_writable_only_by_the_users_private_group_is_accepted() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    if sandbox.machine().1 == 0 {
        println!("SKIP: these tests run as root here");
        return Ok(());
    }
    let local = sandbox.home.join(".local");
    std::fs::create_dir(&local)?;
    std::fs::set_permissions(&sandbox.home, std::fs::Permissions::from_mode(0o770))?;
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o770))?;
    let gid = match private_group(&sandbox)? {
        Ok(gid) => gid,
        Err(why) => {
            println!("SKIP (acceptance): the user's group is not private here: {why}");
            assert_eq!(sandbox.install(&agent)?.code, Some(EXIT_NOT_PRIVATE));
            assert!(!sandbox.install_dir().exists());
            return Ok(());
        }
    };

    // Writable by the private group: accepted; the install directory itself is still 0700.
    assert!(sandbox.installed_ok(&agent)?, "a private-group parent was refused");
    assert_eq!(std::fs::metadata(sandbox.install_dir())?.permissions().mode() & 0o777, 0o700);
    assert_eq!(sandbox.start(&agent, true)?.after, b"ready");
    std::fs::remove_dir_all(&local)?;
    std::fs::create_dir(&local)?;
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o770))?;

    // Writable by another group of the user: refused.
    let mut command = sandbox.tool(&sandbox.sh);
    command.args(["-c", "id -G"]);
    let groups = String::from_utf8_lossy(&run(command, None)?.stdout).into_owned();
    let other =
        groups.split_whitespace().filter_map(|id| id.parse::<u32>().ok()).find(|id| *id != gid);
    match other {
        Some(other) => {
            std::os::unix::fs::chown(&local, None, Some(other))?;
            assert_eq!(sandbox.install(&agent)?.code, Some(EXIT_NOT_PRIVATE), "group {other}");
            assert!(!sandbox.install_dir().exists());
            std::os::unix::fs::chown(&local, None, Some(gid))?;
        }
        None => println!("SKIP (one case): the user is in no other group"),
    }

    // Writable by the private group, with an ACL: refused.
    match add_acl(&local, 0o7, 0o770) {
        Some(()) => {
            assert_eq!(sandbox.install(&agent)?.code, Some(EXIT_NOT_PRIVATE), "an ACL");
            assert!(!sandbox.install_dir().exists());
        }
        None => println!("SKIP (one case): no ACLs can be set here"),
    }
    Ok(())
}

/// The file that was hashed is the file that runs: the start executes the descriptor it
/// streamed, so a copy swapped in under the same name between the check and the start is not
/// what runs (ADR-116 §3). Linux only: Git's `/proc/self/fd` is a path, not a descriptor.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_swapped_in_after_the_check_is_not_what_runs() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(agent) = sandbox.agent(STAND_IN, "0.1.0") else { return Ok(()) };
    assert!(sandbox.installed_ok(&agent)?);
    let path = sandbox.install_dir().join(agent.file_name());

    // While the start waits for the answer, replace the file: a new file, renamed over it.
    let swap = || {
        use std::os::unix::fs::PermissionsExt;
        let replacement = path.with_extension("swap");
        std::fs::write(&replacement, HIJACK).expect("the replacement");
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700))
            .expect("an executable replacement");
        std::fs::rename(&replacement, &path).expect("the swap");
    };
    let command = sandbox.local(&start_args(&target(), &agent.file_name())?);
    let started = run_start(command, &agent, true, &swap)?;
    assert_eq!(started.outcome, sandbox.verified());
    assert_eq!(std::fs::read(&path)?, HIJACK, "the swap did happen");
    assert_eq!(started.after, b"ready", "the swapped-in file ran");

    // The next start sees the swapped-in copy and refuses it.
    let next = sandbox.start(&agent, true)?;
    assert!(matches!(next.outcome, CheckOutcome::Install { .. }));
    assert!(HIJACK.ends_with(&next.after), "{:?}", String::from_utf8_lossy(&next.after));
    Ok(())
}

// --- quoting, read back by real shells ----------------------------------------------------------

/// Paths with everything a shell could take for syntax.
const HOSTILE_PATHS: [&str; 14] = [
    "/mnt/c/src/app/file.txt",
    "C:\\src\\app\\file.txt",
    "/home/u/it's a 'quoted' name",
    "/home/u/$HOME/${x}/$(id)/`id`",
    "/home/u/line1\nline2\n",
    "/home/u/tab\there",
    "/home/u/back\\slash\\",
    "/home/u/\"double\" & ; | < > ( ) { } [ ] * ? ! # ~ %PATH% ^",
    "-rf",
    "",
    "'",
    "/home/Zoë/文档/😀",
    "C:\\a\u{2018}b\u{2019}c\u{201A}d\u{201B}e",
    "C:\\$env:TEMP\\@x\\`n",
];

#[test]
fn posix_quoting_is_read_back_by_a_real_shell() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    // The script is passed as a file, so no command-line convention sits between the quoted
    // text and the shell.
    let mut script = Vec::new();
    for path in HOSTILE_PATHS {
        let quoted = quote_for_shell(path, ShellQuoting::Posix)?;
        script.extend_from_slice(format!("printf '%s\\0' {quoted}\n").as_bytes());
    }
    let file = sandbox.dir.path().join("quote.sh");
    std::fs::write(&file, &script)?;
    let finished = run(sandbox.sh_command(&[sh_path(&file)], &sh_path(&sandbox.home)), None)?;
    assert_eq!(finished.code, Some(0), "{}", String::from_utf8_lossy(&finished.stderr));
    let mut expected = Vec::new();
    for path in HOSTILE_PATHS {
        expected.extend_from_slice(path.as_bytes());
        expected.push(0);
    }
    assert_eq!(
        String::from_utf8_lossy(&finished.stdout),
        String::from_utf8_lossy(&expected),
        "the shell read back something other than the paths"
    );
    Ok(())
}

/// Where a PowerShell that was started with a policy switch keeps that policy for its children
/// (the process scope). The tool that runs the tests is often such a PowerShell; a test that
/// inherited the variable would run its script under that tool's policy, not the machine's.
const PROCESS_SCOPE_POLICY: &str = "PSExecutionPolicyPreference";

/// The reason, when PowerShell did not run a script file because the execution policy of the
/// machine refused it: what PowerShell wrote, on one line.
///
/// A refusal is known by the help topic and the link that PowerShell names in each of its
/// policy messages ("running scripts is disabled on this system", "is not digitally signed"),
/// translated or not, wherever the console width breaks the text. Anything else that makes
/// PowerShell fail is not a refusal and stays a test failure.
fn policy_refusal(code: Option<i32>, said: &str) -> Option<String> {
    if code == Some(0) {
        return None;
    }
    let unbroken: String = said.chars().filter(|c| !c.is_whitespace()).collect();
    if !(unbroken.contains("about_Execution_Policies") || unbroken.contains("LinkID=135170")) {
        return None;
    }
    let message = said.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(message.chars().take(400).collect())
}

/// The reason, when a program could not be started because the machine refused it (security
/// software answers a refused start with "Access is denied"). A program that is not installed
/// is not a refusal.
fn start_refusal(error: &anyhow::Error) -> Option<String> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .filter(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
        .map(ToString::to_string)
}

/// The skip path of the test below, without a machine that refuses (STATUS F-53).
#[test]
fn a_policy_refusal_is_told_from_a_script_that_fails() {
    // Windows PowerShell 5.1 under `Restricted`, as it breaks the text at the console width.
    let restricted = "File C:\\Users\\u\\AppData\\Local\\Temp\\.tmpX\\quote.ps1 cannot be loaded because running \
                      scripts is disabled on this\r\nsystem. For more information, see \
                      about_Execution_Policies at https:/go.microsoft.com/fwlink/?LinkID=135170.\r\n    \
                      + CategoryInfo          : SecurityError: (:) [], ParentContainsErrorRecordException\r\n    \
                      + FullyQualifiedErrorId : UnauthorizedAccess\r\n";
    let reason = policy_refusal(Some(1), restricted).expect("a refusal");
    assert!(
        reason.starts_with(
            "File C:\\Users\\u\\AppData\\Local\\Temp\\.tmpX\\quote.ps1 cannot be loaded because \
             running scripts is disabled on this system. For more information"
        ),
        "{reason}"
    );
    assert!(!reason.contains('\n') && reason.chars().count() <= 400);

    // PowerShell 7 under `AllSigned`.
    let unsigned = "File C:\\t\\quote.ps1 cannot be loaded. The file C:\\t\\quote.ps1 is not digitally \
                    signed. You cannot run this script on the current system. For more information \
                    about running scripts and setting execution policy, see about_Execution_Policies \
                    at https://go.microsoft.com/fwlink/?LinkID=135170.";
    assert!(policy_refusal(Some(1), unsigned).is_some());

    // A translated message, with the topic and the link broken by the console width.
    let translated = "Die Datei \"C:\\t\\quote.ps1\" kann nicht geladen werden, da die Ausf\u{fc}hrung von \
                      Skripts auf diesem System deaktiviert ist. Weitere Informationen finden Sie unter \
                      \"about_Execution_Pol\r\nicies\" (https:/go.microsoft.com/fwlink/?LinkID=135\r\n170).";
    assert!(policy_refusal(Some(1), translated).is_some());
    assert!(policy_refusal(None, translated).is_some());

    // Not refusals: the script ran and failed, or ran and passed.
    let parse_error = "At C:\\t\\quote.ps1:3 char:22\r\n+ [Console]::Out.Write('abc)\r\n\
                       The string is missing the terminator: '.\r\n    \
                       + FullyQualifiedErrorId : TerminatorExpectedAtEndOfString\r\n";
    assert_eq!(policy_refusal(Some(1), parse_error), None);
    assert_eq!(policy_refusal(Some(1), ""), None);
    assert_eq!(policy_refusal(Some(1), "Access is denied."), None);
    assert_eq!(policy_refusal(Some(0), restricted), None);
}

#[test]
fn a_refused_start_is_told_from_a_missing_program() {
    let with_kind = |kind: std::io::ErrorKind| {
        anyhow::Error::new(std::io::Error::from(kind)).context("spawning \"pwsh\"")
    };
    assert!(start_refusal(&with_kind(std::io::ErrorKind::PermissionDenied)).is_some());
    assert_eq!(start_refusal(&with_kind(std::io::ErrorKind::NotFound)), None);
    assert_eq!(start_refusal(&anyhow::anyhow!("did not finish and was killed")), None);

    // A program that is not installed, asked for through the helper the tests use.
    let missing = run(Command::new("console-wsl-no-such-shell"), None)
        .err()
        .expect("a program that does not exist cannot be started");
    assert_eq!(start_refusal(&missing), None, "{missing:#}");
}

#[test]
fn powershell_quoting_is_read_back_by_powershell() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // UTF-8 with a byte-order mark, which both PowerShell 7 and Windows PowerShell 5.1 read.
    let mut script =
        "\u{feff}[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n".to_owned();
    for path in HOSTILE_PATHS {
        let quoted = quote_for_shell(path, ShellQuoting::PowerShell)?;
        script
            .push_str(&format!("[Console]::Out.Write({quoted})\n[Console]::Out.Write([char]0)\n"));
    }
    let file = dir.path().join("quote.ps1");
    // Line feeds only: a quoted path that spans lines must reach PowerShell as it is.
    std::fs::write(&file, &script)?;

    let mut ran = 0;
    for shell in ["pwsh", "powershell"] {
        // No policy switch, and no policy inherited from the tool that runs the tests: the
        // script file runs under the execution policy of the machine (STATUS F-53).
        let mut command = Command::new(shell);
        command.env_remove(PROCESS_SCOPE_POLICY);
        command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-File"]);
        command.arg(&file);
        let finished = match run(command, None) {
            Ok(finished) => finished,
            Err(error) => {
                if let Some(reason) = start_refusal(&error) {
                    println!(
                        "SKIP: the machine refused to start {shell}: {reason}; PowerShell \
                         quoting was read back by {ran} shell(s)"
                    );
                    return Ok(());
                }
                println!("SKIP: {shell} could not be started: {error:#}");
                continue;
            }
        };
        let stderr = String::from_utf8_lossy(&finished.stderr);
        // A script that was refused printed nothing of its own: whatever is on either stream
        // is PowerShell's.
        let said = format!("{stderr}\n{}", String::from_utf8_lossy(&finished.stdout));
        if let Some(reason) = policy_refusal(finished.code, &said) {
            // The machine owner's policy is the answer. Nothing else is tried: no other
            // switch, no other shell, no other way to hand the script over.
            println!(
                "SKIP: the execution policy of this machine refused the script under {shell}: \
                 {reason}; PowerShell quoting was read back by {ran} shell(s)"
            );
            return Ok(());
        }
        assert_eq!(finished.code, Some(0), "{shell}: {stderr}");
        let read_back: Vec<String> =
            String::from_utf8(finished.stdout)?.split_terminator('\0').map(str::to_owned).collect();
        assert_eq!(read_back, HOSTILE_PATHS, "{shell}");
        ran += 1;
    }
    if ran == 0 {
        println!("SKIP: no PowerShell on this machine; PowerShell quoting was not read back");
    }
    Ok(())
}
