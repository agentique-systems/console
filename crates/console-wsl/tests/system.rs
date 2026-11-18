//! Tests that run real programs.
//!
//! **Local shell tests** run the constant scripts of the install plan under a POSIX `sh` of the
//! machine (`/bin/sh`, or Git for Windows' `sh.exe`) with `HOME` pointing into a temporary
//! directory. They show what the scripts do, without WSL. They skip with a visible reason when
//! no such shell exists.
//!
//! **Live tests** (`live_*`) talk to a real distribution through `wsl.exe`. They run only when
//! `CONSOLE_TEST_WSL=1` and `CONSOLE_TEST_WSL_DISTRO=<name>` are set, and print a visible skip
//! reason otherwise: `wsl.exe` hangs on the development machine, so nothing here may call it by
//! default.
//!
//! Every child process is waited for with a deadline and killed when it passes, and none opens
//! a window.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use console_wsl::install::{
    EXIT_NO_GO, EXIT_NO_HOME, EXIT_NOT_INSTALLED, EXIT_ROOT, HOST_FILE_PREFIX, INSTALL_DIR,
};
use console_wsl::{
    CommandSpec, DistroMounts, FallbackReason, HostBinary, HostGate, InstallPlan, PlanNext,
    PlanStep, ShellQuoting, StdinSpec, StepResult, VerifyError, WslTarget, check_install,
    check_probe, check_refused_start, install_plan, parse_probe, probe_command, quote_for_shell,
    sha256, windows_to_wsl, wsl_to_windows,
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

/// What the test answers once the gate has decided.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// What the daemon does: `go` with the gate's token, `no` without.
    FollowGate,
    /// `no`, even for a verified copy.
    Decline,
    /// Close standard input without a word.
    Close,
}

struct Started {
    /// The gate's decision.
    verdict: Result<(), VerifyError>,
    code: Option<i32>,
    /// Everything the command wrote after the gate decided: the channel.
    channel: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs a `start` command the way the daemon will: feeds its output to a [`HostGate`], answers,
/// then uses the pipes as the channel. `before_answer` runs between the decision and the
/// answer, while the command waits.
fn run_start(
    mut command: Command,
    host: &HostBinary,
    answer: Answer,
    channel_input: &[u8],
    before_answer: &dyn Fn(),
) -> Result<Started> {
    command.stdin(Stdio::piped());
    let mut child = spawn(&mut command)?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let err = drain(child.stderr.take().expect("stderr was piped"));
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
    let next_chunk = |child: &mut Child| -> Result<Option<Vec<u8>>> {
        match chunks.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(chunk) => Ok(Some(chunk)),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                drop(child.kill());
                drop(child.wait());
                bail!("the start command produced nothing for {TIMEOUT:?} and was killed");
            }
        }
    };

    let mut gate = HostGate::new(host);
    let decision = loop {
        match next_chunk(&mut child)? {
            Some(chunk) => match gate.feed(&chunk) {
                Ok(None) => {}
                Ok(Some(token)) => break Ok(token),
                Err(error) => break Err(error),
            },
            None => break Err(gate.end_of_stream().expect_err("the gate has not decided")),
        }
    };
    before_answer();
    // Write errors mean the command has already exited; its exit status tells the rest.
    let verdict = match (decision, answer) {
        (Ok(token), Answer::FollowGate) => {
            drop(stdin.write_all(token.go()));
            drop(stdin.write_all(channel_input));
            Ok(())
        }
        (Ok(_unused_token), Answer::Decline) => {
            drop(stdin.write_all(HostGate::NO_GO));
            Ok(())
        }
        (Ok(_unused_token), Answer::Close) => Ok(()),
        (Err(error), Answer::Close) => Err(error),
        (Err(error), _) => {
            drop(stdin.write_all(HostGate::NO_GO));
            Err(error)
        }
    };
    drop(stdin);

    let mut channel = Vec::new();
    while let Some(chunk) = next_chunk(&mut child)? {
        channel.extend_from_slice(&chunk);
    }
    let code = wait(&mut child, deadline, "the start command")?;
    Ok(Started { verdict, code, channel, stderr: err.join().expect("the reader does not panic") })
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

    /// The local equivalent of a plan command: the same script and arguments, run by the local
    /// shell instead of `wsl.exe --exec /bin/sh`.
    fn local(&self, spec: &CommandSpec) -> Command {
        let exec = spec.args.iter().position(|arg| arg == "--exec").expect("--exec");
        let tail = &spec.args[exec + 1..];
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

    fn run(&self, spec: &CommandSpec) -> Result<Finished> {
        let stdin = match spec.stdin {
            StdinSpec::Bytes(bytes) => Some(bytes),
            StdinSpec::Null | StdinSpec::Pipe => None,
        };
        run(self.local(spec), stdin)
    }

    fn start(&self, plan: &InstallPlan, host: &HostBinary, answer: Answer) -> Result<Started> {
        run_start(self.local(&plan.start), host, answer, b"", &|| ())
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

    /// The architecture of this machine as the probe reports it, with a host built "for" it.
    fn host(&self, bytes: &'static [u8], version: &'static str) -> Option<HostBinary> {
        let probe = probe_command(&target()).expect("a valid target");
        let finished = run(self.local(&probe), None).expect("the probe runs");
        match parse_probe(&finished.stdout) {
            Ok(probe) => Some(HostBinary { arch: probe.arch, ..host_from(bytes, version) }),
            Err(error) => {
                println!("SKIP: this machine's probe output is not usable here: {error}");
                None
            }
        }
    }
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
    WslTarget { system_dir: Path::new("C:\\Windows\\System32"), distro: "Ubuntu", user: None }
}

fn host_from(bytes: &'static [u8], version: &'static str) -> HostBinary {
    HostBinary { arch: console_wsl::HostArch::X86_64, version, sha256: sha256(bytes), bytes }
}

/// Every byte value, CR LF pairs, and a NUL: nothing an install may alter.
fn binary_pattern() -> &'static [u8] {
    let mut bytes: Vec<u8> = (0..=255).cycle().take(4096).collect();
    bytes.extend_from_slice(b"\r\n\n\r\0\x1a\xff tail");
    Box::leak(bytes.into_boxed_slice())
}

/// A stand-in for the host: says `ready`, then relays standard input to standard output.
const ECHO_HOST: &[u8] = b"#!/bin/sh\nprintf ready\nexec cat\n";

/// What an attacker puts in the host's place.
const HIJACK: &[u8] = b"#!/bin/sh\nprintf hijacked\n";

#[test]
fn install_writes_the_host_and_start_streams_it_back_for_verification() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(binary_pattern(), "0.1.0");
    let plan = install_plan(&target(), &host)?;

    // Nothing installed yet: the start command says so and creates nothing.
    let missing = sandbox.start(&plan, &host, Answer::FollowGate)?;
    assert_eq!(missing.verdict, Err(VerifyError::Incomplete { received: 0 }));
    assert_eq!(missing.code, Some(EXIT_NOT_INSTALLED));
    assert!(missing.channel.is_empty());
    assert_eq!(check_refused_start(missing.code), StepResult::NotVerified);
    assert!(sandbox.installed().is_empty());

    let installed = sandbox.run(&plan.install)?;
    assert_eq!(installed.code, Some(0), "{}", String::from_utf8_lossy(&installed.stderr));
    assert!(installed.stdout.is_empty());
    // Exactly one file, under the versioned name, with exactly the bytes; no temporary left.
    assert_eq!(sandbox.installed(), [plan.file_name.as_str()]);
    let path = sandbox.install_dir().join(&plan.file_name);
    assert_eq!(std::fs::read(&path)?, host.bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o777, 0o700);
        // The per-user directory is private (spec §6.8).
        assert_eq!(std::fs::metadata(sandbox.install_dir())?.permissions().mode() & 0o777, 0o700);
    }

    // The start command streams the size and every byte unchanged; the gate verifies them.
    // Declined, it exits without executing anything.
    let declined = sandbox.start(&plan, &host, Answer::Decline)?;
    assert_eq!(declined.verdict, Ok(()), "{}", String::from_utf8_lossy(&declined.stderr));
    assert_eq!(declined.code, Some(EXIT_NO_GO));
    assert!(declined.channel.is_empty());
    // The same when the daemon goes away without answering.
    let closed = sandbox.start(&plan, &host, Answer::Close)?;
    assert_eq!((closed.verdict, closed.code), (Ok(()), Some(EXIT_NO_GO)));
    assert!(closed.channel.is_empty());

    // Installing again is harmless.
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    assert_eq!(sandbox.installed(), [plan.file_name.as_str()]);
    assert_eq!(sandbox.start(&plan, &host, Answer::Decline)?.verdict, Ok(()));
    Ok(())
}

#[test]
fn a_copy_changed_in_the_distribution_is_refused_and_never_executed() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.1.0");
    let plan = install_plan(&target(), &host)?;
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    let path = sandbox.install_dir().join(&plan.file_name);
    let len = ECHO_HOST.len() as u64;

    // Same length, other content: caught by the checksum.
    let mut same_len = ECHO_HOST.to_vec();
    let at = same_len.len() - 4;
    same_len[at..at + 3].copy_from_slice(b"pwd");
    // Another length: caught from the size line, before the content is read.
    let mut longer = ECHO_HOST.to_vec();
    longer.extend_from_slice(b"printf appended\n");
    let cases: [(&[u8], VerifyError); 4] = [
        (&same_len, VerifyError::ChecksumMismatch),
        (&longer, VerifyError::SizeMismatch { expected: len, actual: longer.len() as u64 }),
        (HIJACK, VerifyError::SizeMismatch { expected: len, actual: HIJACK.len() as u64 }),
        (b"", VerifyError::SizeMismatch { expected: len, actual: 0 }),
    ];
    for (content, expected) in cases {
        std::fs::write(&path, content)?;
        let refused = sandbox.start(&plan, &host, Answer::FollowGate)?;
        assert_eq!(refused.verdict, Err(expected));
        // Not executed: the command ended with "no go". What arrived after the gate decided is
        // at most the rest of the file's own bytes; output of a program would follow them.
        assert_eq!(refused.code, Some(EXIT_NO_GO));
        assert_eq!(check_refused_start(refused.code), StepResult::NotVerified);
        assert!(
            content.ends_with(&refused.channel),
            "{:?}",
            String::from_utf8_lossy(&refused.channel)
        );
    }

    // The plan answers by installing again, and then the copy verifies and runs.
    assert_eq!(
        InstallPlan::next(PlanStep::Start, StepResult::NotVerified),
        PlanNext::Run(PlanStep::Install)
    );
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    let started = run_start(sandbox.local(&plan.start), &host, Answer::FollowGate, b"x", &|| ())?;
    assert_eq!(started.verdict, Ok(()));
    assert_eq!(started.channel, b"readyx");
    Ok(())
}

/// The steps taken with their results, the end, and what the host wrote on the channel.
type Walk = (Vec<(PlanStep, StepResult)>, PlanNext, Vec<u8>);

/// Walks the plan as the daemon will: every step's command, in the order `InstallPlan::next`
/// gives, with the results the `check_*` functions and the gate produce. Returns the steps
/// taken, the end, and what the started host wrote on the channel.
fn walk_plan(
    plan: &InstallPlan,
    host: &HostBinary,
    first: PlanStep,
    channel_input: &[u8],
    to_command: impl Fn(&CommandSpec) -> Command,
) -> Result<Walk> {
    let mut steps = Vec::new();
    let mut step = first;
    let mut channel = Vec::new();
    loop {
        let spec = plan.command(step);
        let result = match step {
            PlanStep::Probe => {
                let finished = run(to_command(spec), None)?;
                check_probe(host, finished.code, &finished.stdout)
            }
            PlanStep::Install => {
                let StdinSpec::Bytes(bytes) = spec.stdin else { bail!("install reads the binary") };
                check_install(run(to_command(spec), Some(bytes))?.code)
            }
            PlanStep::Start | PlanStep::StartInstalled => {
                ensure!(spec.stdin == StdinSpec::Pipe);
                let started =
                    run_start(to_command(spec), host, Answer::FollowGate, channel_input, &|| ())?;
                match started.verdict {
                    Err(_) => check_refused_start(started.code),
                    // The stand-in host's "Ready".
                    Ok(()) if started.channel.starts_with(b"ready") => {
                        channel = started.channel;
                        StepResult::Done
                    }
                    Ok(()) => StepResult::Failed,
                }
            }
        };
        steps.push((step, result));
        match InstallPlan::next(step, result) {
            PlanNext::Run(next) => step = next,
            end => return Ok((steps, end, channel)),
        }
    }
}

#[test]
fn the_plan_installs_verifies_and_starts_a_host_over_stdio() -> Result<()> {
    use PlanStep::{Install, Probe, Start, StartInstalled};
    use StepResult::{Done, NotVerified};

    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(host) = sandbox.host(ECHO_HOST, "0.1.0") else { return Ok(()) };
    let plan = install_plan(&target(), &host)?;
    let input = binary_pattern();
    let local = |spec: &CommandSpec| sandbox.local(spec);

    // First start: probe, nothing installed, install, verify and start.
    let (steps, end, channel) = walk_plan(&plan, &host, InstallPlan::FIRST, input, local)?;
    assert_eq!(
        steps,
        [(Probe, Done), (Start, NotVerified), (Install, Done), (StartInstalled, Done)]
    );
    assert_eq!(end, PlanNext::Started);
    // The started program's stdio is the channel: bytes come back unchanged.
    assert_eq!(&channel[..5], b"ready");
    assert_eq!(&channel[5..], input);

    // Second start: the copy verifies, so it is started without installing.
    let (steps, end, channel) = walk_plan(&plan, &host, InstallPlan::RESTART, b"again", local)?;
    assert_eq!(steps, [(Start, Done)]);
    assert_eq!(end, PlanNext::Started);
    assert_eq!(channel, b"readyagain");

    // A copy replaced in the distribution is never started as it is.
    let path = sandbox.install_dir().join(&plan.file_name);
    std::fs::write(&path, HIJACK)?;
    let (steps, end, channel) = walk_plan(&plan, &host, InstallPlan::RESTART, b"x", local)?;
    assert_eq!(steps, [(Start, NotVerified), (Install, Done), (StartInstalled, Done)]);
    assert_eq!(end, PlanNext::Started);
    assert_eq!(channel, b"readyx");

    // Another architecture than the host was built for: fallback before anything else.
    let other_arch = match host.arch {
        console_wsl::HostArch::X86_64 => console_wsl::HostArch::Aarch64,
        console_wsl::HostArch::Aarch64 => console_wsl::HostArch::X86_64,
    };
    let foreign = HostBinary { arch: other_arch, ..host };
    let foreign_plan = install_plan(&target(), &foreign)?;
    let (steps, end, _) = walk_plan(&foreign_plan, &foreign, InstallPlan::FIRST, b"", local)?;
    assert_eq!(steps, [(Probe, StepResult::Failed)]);
    assert_eq!(end, PlanNext::Fallback(FallbackReason::ArchUnsupported));
    Ok(())
}

/// Spec §6.8 "never as root": with a root user the probe ends the plan, and each script refuses
/// on its own. The user ID is injected through a stand-in `id` command, because these tests
/// cannot run as root.
#[test]
fn nothing_is_installed_or_started_as_root() -> Result<()> {
    let Some(mut sandbox) = Sandbox::new("home") else { return Ok(()) };
    let Some(host) = sandbox.host(ECHO_HOST, "0.1.0") else { return Ok(()) };
    let plan = install_plan(&target(), &host)?;
    // A host installed earlier by an ordinary user, and an older version next to it.
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    let old = sandbox.install_dir().join(format!("{HOST_FILE_PREFIX}0.0.1-old"));
    std::fs::write(&old, b"old")?;
    let before = names_below(&sandbox.home);

    // `0`: root. Empty and not a number: the user cannot be determined, which is refused too.
    for id_output in ["0", "", "root", "0 0", "-1"] {
        sandbox.fake_id(id_output);
        let local = |spec: &CommandSpec| sandbox.local(spec);

        // The scripts themselves, whatever the caller does with the plan.
        let install = sandbox.run(&plan.install)?;
        assert_eq!(install.code, Some(EXIT_ROOT), "install with id {id_output:?}");
        assert_eq!(check_install(install.code), StepResult::Root);

        let start = sandbox.start(&plan, &host, Answer::FollowGate)?;
        assert_eq!(start.code, Some(EXIT_ROOT), "start with id {id_output:?}");
        // Not even streamed, let alone executed.
        assert_eq!(start.verdict, Err(VerifyError::Incomplete { received: 0 }));
        assert!(start.channel.is_empty());
        assert_eq!(check_refused_start(start.code), StepResult::Root);

        assert_eq!(sandbox.run(&plan.cleanup)?.code, Some(EXIT_ROOT));
        assert!(old.exists(), "cleanup ran as root");
        assert_eq!(names_below(&sandbox.home), before, "id {id_output:?} changed the home");

        // Walking the plan from a later step ends in the root fallback as well.
        let (steps, end, channel) = walk_plan(&plan, &host, InstallPlan::RESTART, b"x", local)?;
        assert_eq!(steps, [(PlanStep::Start, StepResult::Root)]);
        assert_eq!(end, PlanNext::Fallback(FallbackReason::RootUser));
        assert!(channel.is_empty());
    }

    // The probe: user ID 0 ends the plan before anything else runs.
    sandbox.fake_id("0");
    let probe = sandbox.run(&plan.probe)?;
    assert_eq!(parse_probe(&probe.stdout)?.uid, 0);
    assert_eq!(check_probe(&host, probe.code, &probe.stdout), StepResult::Root);
    let fresh = Sandbox { home: sandbox.dir.path().join("fresh"), ..sandbox };
    std::fs::create_dir_all(&fresh.home)?;
    let local = |spec: &CommandSpec| fresh.local(spec);
    let (steps, end, channel) = walk_plan(&plan, &host, InstallPlan::FIRST, b"x", local)?;
    assert_eq!(steps, [(PlanStep::Probe, StepResult::Root)]);
    assert_eq!(end, PlanNext::Fallback(FallbackReason::RootUser));
    assert!(channel.is_empty());
    assert!(names_below(&fresh.home).is_empty(), "something was written for root");
    Ok(())
}

#[test]
fn a_host_that_cannot_be_installed_ends_in_fallback() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.1.0");
    let plan = install_plan(&target(), &host)?;
    // A locked-down distribution: the place of the install directory is taken by a file.
    let share = sandbox.home.join(".local").join("share");
    std::fs::create_dir_all(&share)?;
    std::fs::write(share.join("console"), b"not a directory")?;

    let local = |spec: &CommandSpec| sandbox.local(spec);
    let (steps, end, channel) = walk_plan(&plan, &host, PlanStep::Start, b"x", local)?;
    assert_eq!(
        steps,
        [(PlanStep::Start, StepResult::NotVerified), (PlanStep::Install, StepResult::Failed)]
    );
    assert_eq!(end, PlanNext::Fallback(FallbackReason::InstallFailed));
    assert!(channel.is_empty());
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
    let host = host_from(ECHO_HOST, "0.1.0");
    let plan = install_plan(&target(), &host)?;
    let local = |spec: &CommandSpec| sandbox.local(spec);
    let (steps, end, channel) = walk_plan(&plan, &host, PlanStep::Start, b"hello", local)?;
    assert_eq!(steps.last(), Some(&(PlanStep::StartInstalled, StepResult::Done)));
    assert_eq!(end, PlanNext::Started);
    assert_eq!(channel, b"readyhello");
    assert_eq!(sandbox.installed(), [plan.file_name.as_str()]);
    assert_eq!(sandbox.run(&plan.cleanup)?.code, Some(0));
    assert_eq!(sandbox.installed(), [plan.file_name.as_str()]);
    // Nothing landed outside the home.
    for decoy in ["my", "home", "a", "b"] {
        assert_eq!(std::fs::read_dir(sandbox.dir.path().join(decoy))?.count(), 0, "{decoy}");
    }
    Ok(())
}

#[test]
fn the_scripts_refuse_a_home_that_is_not_absolute() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.1.0");
    let plan = install_plan(&target(), &host)?;
    for spec in [&plan.install, &plan.start, &plan.cleanup] {
        let exec = spec.args.iter().position(|arg| arg == "--exec").expect("--exec");
        // `HOME` is set by `env` inside the POSIX world. Set from here, Git's runtime would
        // rewrite a relative `HOME` into an absolute path before the script sees it.
        let env = if cfg!(windows) {
            sandbox.sh.with_file_name("env.exe")
        } else {
            PathBuf::from("/usr/bin/env")
        };
        let mut command = sandbox.tool(&env);
        command.arg("HOME=relative/home").args(&spec.args[exec + 1..]);
        let finished = run(command, Some(b"data"))?;
        assert_eq!(finished.code, Some(EXIT_NO_HOME), "{:?}", spec.args);
        assert!(finished.stdout.is_empty());
    }
    // Nothing was written anywhere.
    assert_eq!(names_below(sandbox.dir.path()), ["home"]);
    Ok(())
}

#[test]
fn text_in_the_file_name_argument_is_never_executed() -> Result<()> {
    // `install_plan` refuses such names. This shows the second line of defence: even if one
    // reached a script, it would be data. The marker file must never appear.
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.1.0");
    let plan = install_plan(&target(), &host)?;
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
    for spec in [&plan.install, &plan.start, &plan.cleanup] {
        let exec = spec.args.iter().position(|arg| arg == "--exec").expect("--exec");
        let script = &spec.args[exec + 3];
        for name in hostile {
            let args = ["-c".to_owned(), script.clone(), "sh".to_owned(), name.to_owned()];
            // `no`: the start script must not go on to execute what the install script wrote.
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
    // The install script did treat each name as a file name, inside the install directory.
    assert!(sandbox.installed().iter().any(|found| found == "x y"), "{:?}", sandbox.installed());
    Ok(())
}

#[test]
fn cleanup_removes_other_versions_and_nothing_else() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.2.0");
    let plan = install_plan(&target(), &host)?;

    // Without an install directory there is nothing to do.
    assert_eq!(sandbox.run(&plan.cleanup)?.code, Some(0));

    let old = install_plan(&target(), &host_from(ECHO_HOST, "0.1.0"))?;
    assert_eq!(sandbox.run(&old.install)?.code, Some(0));
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    let dir = sandbox.install_dir();
    std::fs::write(dir.join(format!("{HOST_FILE_PREFIX}0.0.9-aarch64-0123456789abcdef")), b"old")?;
    std::fs::write(dir.join("notes.txt"), b"not ours")?;
    std::fs::write(dir.join("integration.bash"), b"not ours either")?;
    std::fs::create_dir(dir.join(format!("{HOST_FILE_PREFIX}directory")))?;
    assert_eq!(sandbox.installed().len(), 6);

    let finished = sandbox.run(&plan.cleanup)?;
    assert_eq!(finished.code, Some(0), "{}", String::from_utf8_lossy(&finished.stderr));
    let mut expected = vec![
        plan.file_name.clone(),
        format!("{HOST_FILE_PREFIX}directory"),
        "integration.bash".to_owned(),
        "notes.txt".to_owned(),
    ];
    expected.sort();
    assert_eq!(sandbox.installed(), expected);
    // The current host is intact.
    assert_eq!(sandbox.start(&plan, &host, Answer::Decline)?.verdict, Ok(()));
    Ok(())
}

/// The file that was hashed is the file that runs: the start command executes the descriptor
/// it streamed, so a copy swapped in under the same name between the check and the start is
/// not what runs. Linux only: Git's `/proc/self/fd` is a path, not a descriptor.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_swapped_in_after_the_check_is_not_what_runs() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.1.0");
    let plan = install_plan(&target(), &host)?;
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    let path = sandbox.install_dir().join(&plan.file_name);

    // While the command waits for the answer, replace the file: a new file, renamed over it.
    let swap = || {
        use std::os::unix::fs::PermissionsExt;
        let replacement = path.with_extension("swap");
        std::fs::write(&replacement, HIJACK).expect("the replacement");
        std::fs::set_permissions(&replacement, std::fs::Permissions::from_mode(0o700))
            .expect("an executable replacement");
        std::fs::rename(&replacement, &path).expect("the swap");
    };
    let started = run_start(sandbox.local(&plan.start), &host, Answer::FollowGate, b"x", &swap)?;
    assert_eq!(started.verdict, Ok(()));
    assert_eq!(std::fs::read(&path)?, HIJACK, "the swap did happen");
    assert_eq!(started.channel, b"readyx", "the swapped-in file ran");

    // The next start sees the swapped-in copy and refuses it.
    let next = sandbox.start(&plan, &host, Answer::FollowGate)?;
    assert_eq!(
        next.verdict,
        Err(VerifyError::SizeMismatch {
            expected: ECHO_HOST.len() as u64,
            actual: HIJACK.len() as u64
        })
    );
    // Not executed: the command ended with "no go". What arrived after the gate decided is at
    // most the rest of the file's own bytes (how many arrive before the gate answers depends on
    // how the pipe chunks the script's output); the output of the program would not be a
    // suffix of the file.
    assert_eq!(next.code, Some(EXIT_NO_GO));
    assert!(HIJACK.ends_with(&next.channel), "{:?}", String::from_utf8_lossy(&next.channel));
    Ok(())
}

/// Spec §6.7: "the old copy is removed when unused" — and kept while a process runs it.
#[cfg(target_os = "linux")]
#[test]
fn cleanup_keeps_a_copy_that_a_process_is_executing() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.2.0");
    let plan = install_plan(&target(), &host)?;
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    let running = sandbox.install_dir().join(format!("{HOST_FILE_PREFIX}0.1.0-running"));
    let idle = sandbox.install_dir().join(format!("{HOST_FILE_PREFIX}0.1.0-idle"));
    std::fs::copy("/bin/sleep", &running)?;
    std::fs::copy("/bin/sleep", &idle)?;
    let mut child = Command::new(&running).arg("30").spawn()?;

    let finished = sandbox.run(&plan.cleanup);
    drop(child.kill());
    drop(child.wait());
    assert_eq!(finished?.code, Some(0));
    assert!(running.exists(), "a host that is running was removed");
    assert!(!idle.exists(), "an unused host was kept");

    // Once it has ended, the next cleanup removes it.
    assert_eq!(sandbox.run(&plan.cleanup)?.code, Some(0));
    assert_eq!(sandbox.installed(), [plan.file_name.as_str()]);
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

// --- live tests against a real distribution -----------------------------------------------------

/// `Some((system directory, distribution))` when live tests were asked for; otherwise prints
/// why not.
fn live_wsl(test: &str) -> Option<(PathBuf, String)> {
    if std::env::var("CONSOLE_TEST_WSL").as_deref() != Ok("1") {
        println!(
            "SKIP {test}: live WSL tests run only with CONSOLE_TEST_WSL=1 and \
             CONSOLE_TEST_WSL_DISTRO=<name> (wsl.exe hangs on the development machine)"
        );
        return None;
    }
    let Ok(distro) = std::env::var("CONSOLE_TEST_WSL_DISTRO") else {
        println!("SKIP {test}: CONSOLE_TEST_WSL_DISTRO is not set");
        return None;
    };
    // A test may take the system directory from the environment; the daemon asks the operating
    // system (`GetSystemDirectoryW`) and passes the answer in.
    let system_dir =
        std::env::var_os("SystemRoot").map(|root| PathBuf::from(root).join("System32"));
    match system_dir {
        Some(dir) if dir.join("wsl.exe").is_file() => Some((dir, distro)),
        _ => {
            println!("SKIP {test}: no wsl.exe in the system directory");
            None
        }
    }
}

/// Unverified without a live distribution: `--exec /bin/sh -c 'uname -m; id -u'` prints a known
/// architecture name and a user ID on standard output.
#[test]
fn live_probe_reports_architecture_and_user() -> Result<()> {
    let Some((system_dir, distro)) = live_wsl("live_probe_reports_architecture_and_user") else {
        return Ok(());
    };
    let target = WslTarget { system_dir: &system_dir, distro: &distro, user: None };
    let finished = run(probe_command(&target)?.to_command(), None)?;
    assert_eq!(finished.code, Some(0), "{}", String::from_utf8_lossy(&finished.stderr));
    let probe = parse_probe(&finished.stdout)?;
    println!("{distro}: {probe:?}");
    Ok(())
}

/// Unverified without a live distribution: the scripts run under the distribution's `/bin/sh`
/// through `wsl.exe --exec` with their arguments intact; `$HOME` is set and absolute; the
/// upload arrives byte for byte through the stdin pipe; the start command streams the installed
/// file back identical, waits, and executes the descriptor on `go`; the started program's stdio
/// relays every byte value unchanged (no CR LF or encoding conversion); `wsl.exe` passes end of
/// file on stdin through and exits afterwards. With a root default user the plan must end in
/// `FallbackReason::RootUser` and write nothing.
///
/// Leaves one small file (`console-wsl-host-0.0.0-livetest-…`) in the distribution's
/// `~/.local/share/console`. The plan's cleanup is not run here, because on a machine with a
/// real Console installation it would remove that installation's unused hosts.
#[test]
fn live_install_verify_start_and_relay_raw_bytes() -> Result<()> {
    let Some((system_dir, distro)) = live_wsl("live_install_verify_start_and_relay_raw_bytes")
    else {
        return Ok(());
    };
    let target = WslTarget { system_dir: &system_dir, distro: &distro, user: None };
    let probe = run(probe_command(&target)?.to_command(), None)?;
    let probe = parse_probe(&probe.stdout)?;
    let host = HostBinary { arch: probe.arch, ..host_from(ECHO_HOST, "0.0.0-livetest") };
    let plan = install_plan(&target, &host)?;
    let input = binary_pattern();

    let (steps, end, channel) =
        walk_plan(&plan, &host, InstallPlan::FIRST, input, CommandSpec::to_command)?;
    if probe.uid == 0 {
        assert_eq!(steps, [(PlanStep::Probe, StepResult::Root)]);
        assert_eq!(end, PlanNext::Fallback(FallbackReason::RootUser));
        return Ok(());
    }
    assert_eq!(end, PlanNext::Started, "{steps:?}");
    assert_eq!(&channel[..5], b"ready");
    assert_eq!(&channel[5..], input, "the channel changed the bytes");

    // A second start verifies the installed copy and does not install again.
    let (steps, end, _) =
        walk_plan(&plan, &host, InstallPlan::RESTART, b"x", CommandSpec::to_command)?;
    assert_eq!(steps, [(PlanStep::Start, StepResult::Done)]);
    assert_eq!(end, PlanNext::Started);
    Ok(())
}

/// Unverified without a live distribution: the pure mapping agrees with `wslpath` inside the
/// distribution for paths that exist. Assumes the default automount root unless
/// `CONSOLE_TEST_WSL_AUTOMOUNT` names another.
#[test]
fn live_paths_agree_with_wslpath() -> Result<()> {
    let Some((system_dir, distro)) = live_wsl("live_paths_agree_with_wslpath") else {
        return Ok(());
    };
    let mounts = match std::env::var("CONSOLE_TEST_WSL_AUTOMOUNT") {
        Ok(root) => DistroMounts::with_root(root),
        Err(_) => DistroMounts::default(),
    };
    let wslpath = |flag: &str, path: &str| -> Result<String> {
        let mut command = Command::new(system_dir.join("wsl.exe"));
        command.args(["--distribution", &distro, "--exec", "wslpath", flag, path]);
        command.env("WSL_UTF8", "1");
        let finished = run(command, None)?;
        ensure!(
            finished.code == Some(0),
            "wslpath {flag} {path}: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
        Ok(String::from_utf8(finished.stdout)?.trim_end().to_owned())
    };
    let windows_dir = system_dir.parent().context("the Windows directory")?;
    let windows_dir = windows_dir.to_str().context("a Unicode path")?.to_owned();
    for windows in [windows_dir.clone(), format!("{windows_dir}\\System32\\drivers\\etc\\hosts")] {
        let ours = windows_to_wsl(Path::new(&windows), &distro, &mounts)?;
        assert_eq!(ours, wslpath("-u", &windows)?.trim_end_matches('/'), "{windows}");
        // And back, compared without case: the directory may be spelled `C:\WINDOWS`.
        let back = wsl_to_windows(&ours, &distro, &mounts)?;
        assert!(back.to_str().expect("Unicode").eq_ignore_ascii_case(&windows), "{back:?}");
    }
    for posix in ["/", "/etc", "/etc/passwd", "/usr/bin"] {
        let ours = wsl_to_windows(posix, &distro, &mounts)?;
        let theirs = wslpath("-w", posix)?;
        assert!(
            ours.to_str()
                .expect("Unicode")
                .trim_end_matches('\\')
                .eq_ignore_ascii_case(theirs.trim_end_matches('\\')),
            "{posix}: ours {ours:?}, wslpath {theirs:?}"
        );
    }
    Ok(())
}
