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
//! Every child process is waited for with a deadline and killed when it passes.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use console_wsl::install::{EXIT_NO_HOME, HOST_FILE_PREFIX, INSTALL_DIR};
use console_wsl::{
    CommandSpec, DistroMounts, FallbackReason, HostArch, HostBinary, HostVerifier, InstallPlan,
    PlanNext, PlanStep, ShellQuoting, StdinSpec, VerifyError, WslTarget, install_plan, parse_arch,
    probe_arch_command, quote_for_shell, sha256, system_wsl_exe, windows_to_wsl, wsl_to_windows,
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Finished {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs a command to completion with optional standard input, killing it at the deadline.
fn run(mut command: Command, stdin: Option<&[u8]>) -> Result<Finished> {
    command.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: a test must never open a console window on the user's screen.
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().with_context(|| format!("spawning {command:?}"))?;

    let writer = stdin.map(|bytes| {
        let mut pipe = child.stdin.take().expect("stdin was piped");
        let bytes = bytes.to_vec();
        // A child that exits early closes the pipe; that is its answer, not a test failure.
        std::thread::spawn(move || drop(pipe.write_all(&bytes)))
    });
    let mut out_pipe = child.stdout.take().expect("stdout was piped");
    let mut err_pipe = child.stderr.take().expect("stderr was piped");
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        drop(out_pipe.read_to_end(&mut bytes));
        bytes
    });
    let err = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        drop(err_pipe.read_to_end(&mut bytes));
        bytes
    });

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            drop(child.kill());
            drop(child.wait());
            bail!("{command:?} did not finish within {TIMEOUT:?} and was killed");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if let Some(writer) = writer {
        writer.join().expect("the writer thread does not panic");
    }
    Ok(Finished {
        code: status.code(),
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

/// A sandbox: a temporary directory with a `HOME` in it.
struct Sandbox {
    sh: PathBuf,
    dir: tempfile::TempDir,
    home: PathBuf,
}

impl Sandbox {
    fn new(home_name: &str) -> Option<Self> {
        let sh = local_sh()?;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let home = dir.path().join(home_name);
        std::fs::create_dir_all(&home).expect("the sandbox home");
        Some(Self { sh, dir, home })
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
        if cfg!(windows) {
            // Git's shell finds `cat`, `mkdir`, … next to itself.
            let tools = self.sh.parent().expect("sh.exe is in a directory");
            let mut path = std::ffi::OsString::from(tools);
            path.push(";");
            path.push(std::env::var_os("PATH").unwrap_or_default());
            command.env("PATH", path);
        }
        command
    }

    fn run(&self, spec: &CommandSpec) -> Result<Finished> {
        let stdin = match spec.stdin {
            StdinSpec::Bytes(bytes) => Some(bytes),
            StdinSpec::Null | StdinSpec::Pipe => None,
        };
        run(self.local(spec), stdin)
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
    names
}

const WSL_EXE: &str = "C:\\Windows\\System32\\wsl.exe";

fn target() -> WslTarget<'static> {
    WslTarget { wsl_exe: Path::new(WSL_EXE), distro: "Ubuntu", user: None }
}

fn host_from(bytes: &'static [u8], version: &'static str) -> HostBinary {
    HostBinary { arch: HostArch::X86_64, version, sha256: sha256(bytes), bytes }
}

/// Every byte value, CR LF pairs, and a NUL: nothing an install may alter.
fn binary_pattern() -> &'static [u8] {
    let mut bytes: Vec<u8> = (0..=255).cycle().take(4096).collect();
    bytes.extend_from_slice(b"\r\n\n\r\0\x1a\xff tail");
    Box::leak(bytes.into_boxed_slice())
}

/// A stand-in for the host: says `ready`, then relays standard input to standard output.
const ECHO_HOST: &[u8] = b"#!/bin/sh\nprintf ready\nexec cat\n";

fn verify(
    sandbox: &Sandbox,
    plan: &InstallPlan,
    host: &HostBinary,
) -> Result<(Finished, Result<(), VerifyError>)> {
    let finished = sandbox.run(&plan.verify)?;
    let mut verifier = HostVerifier::new(host);
    let result = verifier.update(&finished.stdout).and_then(|()| verifier.finish());
    Ok((finished, result))
}

#[test]
fn install_writes_the_host_and_verify_reads_it_back() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(binary_pattern(), "0.1.0");
    let plan = install_plan(&target(), &host)?;

    // Nothing installed yet: verification fails, and nothing was created by asking.
    let (missing, result) = verify(&sandbox, &plan, &host)?;
    assert_ne!(missing.code, Some(0));
    assert!(missing.stdout.is_empty());
    assert_eq!(result, Err(VerifyError::TooShort { expected: host.bytes.len() as u64, actual: 0 }));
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

    let (read_back, result) = verify(&sandbox, &plan, &host)?;
    assert_eq!(read_back.code, Some(0));
    assert_eq!(read_back.stdout, host.bytes);
    assert_eq!(result, Ok(()));

    // Installing again is harmless.
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    assert_eq!(sandbox.installed(), [plan.file_name.as_str()]);
    assert_eq!(verify(&sandbox, &plan, &host)?.1, Ok(()));
    Ok(())
}

#[test]
fn verify_rejects_a_copy_that_was_changed_in_the_distribution() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(binary_pattern(), "0.1.0");
    let plan = install_plan(&target(), &host)?;
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    let path = sandbox.install_dir().join(&plan.file_name);
    let len = host.bytes.len() as u64;

    let mut flipped = host.bytes.to_vec();
    flipped[100] ^= 0x20;
    std::fs::write(&path, &flipped)?;
    assert_eq!(verify(&sandbox, &plan, &host)?.1, Err(VerifyError::ChecksumMismatch));

    std::fs::write(&path, &host.bytes[..host.bytes.len() - 1])?;
    assert_eq!(
        verify(&sandbox, &plan, &host)?.1,
        Err(VerifyError::TooShort { expected: len, actual: len - 1 })
    );

    let mut longer = host.bytes.to_vec();
    longer.extend_from_slice(b"#appended");
    std::fs::write(&path, &longer)?;
    assert_eq!(verify(&sandbox, &plan, &host)?.1, Err(VerifyError::TooLong { expected: len }));

    // The plan answers a failed verification by installing again, and then it holds.
    assert_eq!(InstallPlan::next(PlanStep::Verify, false), PlanNext::Run(PlanStep::Install));
    assert_eq!(sandbox.run(&plan.install)?.code, Some(0));
    assert_eq!(verify(&sandbox, &plan, &host)?.1, Ok(()));
    Ok(())
}

/// Walks the plan as the daemon will: every step's command, in the order `InstallPlan::next`
/// gives. Returns the steps taken, the end, and what the launched host wrote.
fn walk_plan(
    plan: &InstallPlan,
    host: &HostBinary,
    first: PlanStep,
    channel_input: &[u8],
    execute: impl Fn(&CommandSpec, Option<&[u8]>) -> Result<Finished>,
) -> Result<(Vec<PlanStep>, PlanNext, Vec<u8>)> {
    let mut steps = Vec::new();
    let mut step = first;
    let mut launched = Vec::new();
    loop {
        steps.push(step);
        let spec = plan.command(step);
        let succeeded = match step {
            PlanStep::ProbeArch => {
                let finished = execute(spec, None)?;
                finished.code == Some(0) && parse_arch(&finished.stdout) == Ok(host.arch)
            }
            PlanStep::Verify | PlanStep::VerifyInstalled => {
                let finished = execute(spec, None)?;
                let mut verifier = HostVerifier::new(host);
                verifier.update(&finished.stdout).and_then(|()| verifier.finish()).is_ok()
            }
            PlanStep::Install => {
                let StdinSpec::Bytes(bytes) = spec.stdin else { bail!("install reads the binary") };
                execute(spec, Some(bytes))?.code == Some(0)
            }
            PlanStep::Launch => {
                ensure!(spec.stdin == StdinSpec::Pipe);
                let finished = execute(spec, Some(channel_input))?;
                launched = finished.stdout;
                launched.starts_with(b"ready")
            }
        };
        match InstallPlan::next(step, succeeded) {
            PlanNext::Run(next) => step = next,
            end => return Ok((steps, end, launched)),
        }
    }
}

#[test]
fn the_plan_installs_verifies_and_launches_a_host_over_stdio() -> Result<()> {
    let Some(sandbox) = Sandbox::new("home") else { return Ok(()) };
    let host = host_from(ECHO_HOST, "0.1.0");
    let plan = install_plan(&target(), &host)?;
    let input = binary_pattern();
    // The architecture probe runs for real; its answer is this machine's, so start after it.
    let probe = sandbox.run(&plan.probe_arch)?;
    assert_eq!(probe.code, Some(0));
    assert!(!probe.stdout.trim_ascii().is_empty());

    let execute = |spec: &CommandSpec, stdin: Option<&[u8]>| run(sandbox.local(spec), stdin);

    // First start: nothing installed, so verify fails, install, verify, launch.
    let (steps, end, output) = walk_plan(&plan, &host, PlanStep::Verify, input, execute)?;
    assert_eq!(
        steps,
        [PlanStep::Verify, PlanStep::Install, PlanStep::VerifyInstalled, PlanStep::Launch]
    );
    assert_eq!(end, PlanNext::Started);
    // The launched program's stdio is the channel: bytes come back unchanged.
    assert_eq!(&output[..5], b"ready");
    assert_eq!(&output[5..], input);

    // Second start: the copy verifies, so it is launched without installing.
    let (steps, end, output) = walk_plan(&plan, &host, InstallPlan::RESTART, b"again", execute)?;
    assert_eq!(steps, [PlanStep::Verify, PlanStep::Launch]);
    assert_eq!(end, PlanNext::Started);
    assert_eq!(output, b"readyagain");

    // A copy replaced in the distribution is never launched as it is.
    let path = sandbox.install_dir().join(&plan.file_name);
    std::fs::write(&path, b"#!/bin/sh\nprintf hijacked\n")?;
    let (steps, end, output) = walk_plan(&plan, &host, InstallPlan::RESTART, b"x", execute)?;
    assert_eq!(
        steps,
        [PlanStep::Verify, PlanStep::Install, PlanStep::VerifyInstalled, PlanStep::Launch]
    );
    assert_eq!(end, PlanNext::Started);
    assert_eq!(output, b"readyx");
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

    let execute = |spec: &CommandSpec, stdin: Option<&[u8]>| run(sandbox.local(spec), stdin);
    let (steps, end, output) = walk_plan(&plan, &host, PlanStep::Verify, b"x", execute)?;
    assert_eq!(steps, [PlanStep::Verify, PlanStep::Install]);
    assert_eq!(end, PlanNext::Fallback(FallbackReason::InstallFailed));
    assert!(output.is_empty());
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
    let execute = |spec: &CommandSpec, stdin: Option<&[u8]>| run(sandbox.local(spec), stdin);
    let (steps, end, output) = walk_plan(&plan, &host, PlanStep::Verify, b"hello", execute)?;
    assert_eq!(steps.last(), Some(&PlanStep::Launch));
    assert_eq!(end, PlanNext::Started);
    assert_eq!(output, b"readyhello");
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
    for spec in [&plan.verify, &plan.install, &plan.launch, &plan.cleanup] {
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
    for spec in [&plan.verify, &plan.install, &plan.launch, &plan.cleanup] {
        let exec = spec.args.iter().position(|arg| arg == "--exec").expect("--exec");
        let script = &spec.args[exec + 3];
        for name in hostile {
            let args = ["-c".to_owned(), script.clone(), "sh".to_owned(), name.to_owned()];
            let finished = run(sandbox.sh_command(&args, &sh_path(&sandbox.home)), Some(b"data"))?;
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
    assert_eq!(verify(&sandbox, &plan, &host)?.1, Ok(()));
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
        let mut command = Command::new(shell);
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]);
        command.arg(&file);
        let finished = match run(command, None) {
            Ok(finished) => finished,
            Err(error) => {
                println!("SKIP: {shell} could not be started: {error:#}");
                continue;
            }
        };
        assert_eq!(
            finished.code,
            Some(0),
            "{shell}: {}",
            String::from_utf8_lossy(&finished.stderr)
        );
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

/// `Some((wsl.exe, distribution))` when live tests were asked for; otherwise prints why not.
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
    let Some(exe) = system_wsl_exe() else {
        println!("SKIP {test}: no wsl.exe in the system directory");
        return None;
    };
    Some((exe, distro))
}

fn run_spec(spec: &CommandSpec, stdin: Option<&[u8]>) -> Result<Finished> {
    run(spec.to_command(), stdin)
}

/// Unverified without a live distribution: `--exec /bin/sh -c 'uname -m'` prints a known
/// architecture name on standard output.
#[test]
fn live_probe_reports_a_supported_architecture() -> Result<()> {
    let Some((exe, distro)) = live_wsl("live_probe_reports_a_supported_architecture") else {
        return Ok(());
    };
    let target = WslTarget { wsl_exe: &exe, distro: &distro, user: None };
    let finished = run_spec(&probe_arch_command(&target)?, None)?;
    assert_eq!(finished.code, Some(0), "{}", String::from_utf8_lossy(&finished.stderr));
    let arch = parse_arch(&finished.stdout)?;
    println!("{distro}: {arch:?}");
    Ok(())
}

/// Unverified without a live distribution: the scripts run under the distribution's `/bin/sh`
/// through `wsl.exe --exec` with their arguments intact; `$HOME` is set and absolute; the
/// upload arrives byte for byte through the stdin pipe; the installed file reads back
/// identical; the launched program's stdio relays every byte value unchanged (no CR LF or
/// encoding conversion); `wsl.exe` passes end of file on stdin through and exits afterwards.
///
/// Leaves one small file (`console-wsl-host-0.0.0-livetest-…`) in the distribution's
/// `~/.local/share/console`. The plan's cleanup is not run here, because on a machine with a
/// real Console installation it would remove that installation's unused hosts.
#[test]
fn live_install_verify_launch_and_relay_raw_bytes() -> Result<()> {
    let Some((exe, distro)) = live_wsl("live_install_verify_launch_and_relay_raw_bytes") else {
        return Ok(());
    };
    let target = WslTarget { wsl_exe: &exe, distro: &distro, user: None };
    let probe = run_spec(&probe_arch_command(&target)?, None)?;
    let host =
        HostBinary { arch: parse_arch(&probe.stdout)?, ..host_from(ECHO_HOST, "0.0.0-livetest") };
    let plan = install_plan(&target, &host)?;
    let input = binary_pattern();

    let (steps, end, output) = walk_plan(&plan, &host, InstallPlan::FIRST, input, run_spec)?;
    assert_eq!(end, PlanNext::Started, "{steps:?}");
    assert_eq!(steps.last(), Some(&PlanStep::Launch));
    assert_eq!(&output[..5], b"ready");
    assert_eq!(&output[5..], input, "the channel changed the bytes");

    // A second start verifies the installed copy and does not install again.
    let (steps, end, _) = walk_plan(&plan, &host, InstallPlan::RESTART, b"x", run_spec)?;
    assert_eq!(steps, [PlanStep::Verify, PlanStep::Launch]);
    assert_eq!(end, PlanNext::Started);
    Ok(())
}

/// Unverified without a live distribution: the pure mapping agrees with `wslpath` inside the
/// distribution for paths that exist. Assumes the default automount root unless
/// `CONSOLE_TEST_WSL_AUTOMOUNT` names another.
#[test]
fn live_paths_agree_with_wslpath() -> Result<()> {
    let Some((exe, distro)) = live_wsl("live_paths_agree_with_wslpath") else { return Ok(()) };
    let mounts = match std::env::var("CONSOLE_TEST_WSL_AUTOMOUNT") {
        Ok(root) => DistroMounts::with_root(root),
        Err(_) => DistroMounts::default(),
    };
    let wslpath = |flag: &str, path: &str| -> Result<String> {
        let mut command = Command::new(&exe);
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
    let system_root = std::env::var("SystemRoot")?;
    for windows in [system_root.clone(), format!("{system_root}\\System32\\drivers\\etc\\hosts")] {
        let ours = windows_to_wsl(Path::new(&windows), &distro, &mounts)?;
        assert_eq!(ours, wslpath("-u", &windows)?.trim_end_matches('/'), "{windows}");
        // And back, compared without case: `SystemRoot` may be spelled `C:\WINDOWS`.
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
