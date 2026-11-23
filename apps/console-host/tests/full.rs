//! Full-level kernels through the real session host (spec §4.2–§4.5, §5.3, §6.7): the user's
//! shell with Console's integration and its kernel channel, driven by the test daemon.
//!
//! For every shell with a Full-level kernel found on the machine (PowerShell 7 and Windows
//! PowerShell 5.1 on Windows; bash, zsh, and PowerShell 7 elsewhere): start-up output, runs with
//! exit status 0 and other statuses, output in order, the directory after `cd`, an end marker a
//! run's own output forges, an interrupt, background output between runs, and `exit`; the
//! fallback to Raw level when the kernel does not say hello in time and the shell shows no
//! prompt either, and, for PowerShell, to Prompt level when its kernel starts too late. A shell
//! that is not installed prints `SKIP` and the test passes without testing it.
//!
//! Sessions are hermetic: the home directory (and on Windows the profile and application data
//! directories) is a temporary one with the test's own startup file, given in the launch
//! spec's environment overrides (spec §6.7: they win over the login environment). No file of
//! the machine's user is read or written. Every host is a child of the test, killed on drop.
//!
//! The binary has its own `main` (`harness = false`, see `common`).

mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers, NamedKey, PastePart};
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec};
use console_domain::run::RunStatus;
use console_protocol::host::{HostCommand, OutputStream};
use sha2::{Digest, Sha256};

/// One test per scenario and shell, so that each runs within the test runner's time limit and
/// the shells run side by side. A shell of another platform, or one that is not installed,
/// prints `SKIP`.
macro_rules! tests {
    ($($scenario:ident),* $(,)?) => {
        mod pwsh { $(pub fn $scenario() { super::$scenario(super::Kind::Pwsh) })* }
        mod powershell { $(pub fn $scenario() { super::$scenario(super::Kind::WindowsPowerShell) })* }
        mod bash { $(pub fn $scenario() { super::$scenario(super::Kind::Bash) })* }
        mod zsh { $(pub fn $scenario() { super::$scenario(super::Kind::Zsh) })* }
        const TESTS: &[Test] = &[
            $(
                (concat!("pwsh::", stringify!($scenario)), pwsh::$scenario),
                (concat!("powershell::", stringify!($scenario)), powershell::$scenario),
                (concat!("bash::", stringify!($scenario)), bash::$scenario),
                (concat!("zsh::", stringify!($scenario)), zsh::$scenario),
            )*
        ];
    };
}

tests!(
    runs_have_verified_boundaries_statuses_output_and_directories,
    an_interrupt_ends_the_runs_program_and_the_kernel_takes_the_next_run,
    background_output_between_runs_is_a_burst_of_its_own,
    a_kernel_without_hello_in_time_continues_at_raw_level,
    a_kernel_that_starts_late_continues_at_prompt_level,
    ssh_stays_live_and_untrusted_output_injects_nothing,
);

fn main() {
    let mut tests = TESTS.to_vec();
    tests.push(("defender_reported_no_detection", defender_reported_no_detection));
    tests.push((
        "a_variable_set_in_the_user_manager_reaches_a_new_kernel",
        a_variable_set_in_the_user_manager_reaches_a_new_kernel,
    ));
    common::main(&tests, |role| (role == REMOTE_ROLE).then(remote_role));
}

/// Spec §6.7 (Linux: "the session/systemd user environment"): a variable set in the systemd
/// user manager after the test (the daemon's stand-in) started reaches a kernel started after
/// that, and the programs it runs, without a restart of anything. Needs a user manager (`remote
/// run --user-manager`); elsewhere `SKIP`.
fn a_variable_set_in_the_user_manager_reaches_a_new_kernel() {
    let has_manager = std::env::var_os("XDG_RUNTIME_DIR")
        .is_some_and(|dir| Path::new(&dir).join("systemd/private").exists());
    if std::env::consts::OS != "linux" || !has_manager {
        println!("SKIP: no systemd user manager for this user (remote run --user-manager)");
        return;
    }
    let Some(shell) = shell(Kind::Bash) else { return };
    let name = format!("CK_USER_MANAGER_{}", std::process::id());
    let value = "set after the daemon started";
    assert!(std::env::var_os(&name).is_none(), "not in this process's environment");
    let systemctl = |args: &[&str]| {
        let out = std::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("systemctl runs");
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    systemctl(&["set-environment", &format!("{name}={value}")]);
    let session = Session::new(&shell, "", SLOW);
    let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime().block_on(async {
            let mut daemon = session.daemon().await;
            wait(&session, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
            let text = format!("echo \"ck-kernel=${name}\"; sh -c 'echo \"ck-child=${name}\"'");
            let run = run_text(&session, &mut daemon, &text).await;
            lines(&daemon, run)
        })
    }));
    systemctl(&["unset-environment", &name]);
    let seen = seen.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert_eq!(seen, [format!("ck-kernel={value}"), format!("ck-child={value}")]);
    note(Kind::Bash, "a variable of the user manager reached the kernel");
}

/// COMMON "security software": on a Windows builder (`CONSOLE_DEV_CACHE` set), Microsoft
/// Defender's log has no detection (events 1006, 1015, 1116, 1117) since the builder started.
/// Run it after the other tests (`-E 'test(defender)'` in a run of its own); it reads the log
/// with `wevtutil`, not the Defender module. Elsewhere, or if the log cannot be read, it prints
/// `SKIP`.
fn defender_reported_no_detection() {
    if !windows() || std::env::var_os("CONSOLE_DEV_CACHE").is_none() {
        println!("SKIP: Defender's log is read on Windows builders only");
        return;
    }
    let query = "*[System[(EventID=1006 or EventID=1015 or EventID=1116 or EventID=1117)]]";
    let out = std::process::Command::new("wevtutil.exe")
        .args(["qe", "Microsoft-Windows-Windows Defender/Operational", &format!("/q:{query}")])
        .args(["/c:20", "/rd:true", "/f:text"])
        .output()
        .expect("wevtutil runs");
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        println!(
            "SKIP: Defender's log cannot be read here: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return;
    }
    println!("Defender detections since the builder started: {}", text.trim().len());
    assert!(text.trim().is_empty(), "Defender reported:\n{text}");
}

/// Bound for a shell to start (a cold PowerShell on a fresh builder takes tens of seconds) and
/// for anything else that waits for a shell.
const SLOW: Duration = Duration::from_secs(100);

/// Bound for the warm-up start of a shell ([`warm_up`]).
const WARM_UP: Duration = Duration::from_secs(120);

/// The shells with a Full-level kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pwsh,
    WindowsPowerShell,
    Bash,
    Zsh,
}

/// A shell found on this machine.
#[derive(Debug, Clone)]
struct Shell {
    kind: Kind,
    program: PathBuf,
    /// Variables it needs (a PowerShell without ICU).
    env: Vec<(String, String)>,
}

fn windows() -> bool {
    std::env::consts::OS == "windows"
}

fn on_path(name: &str) -> Option<PathBuf> {
    let file = if windows() { format!("{name}.exe") } else { name.to_owned() };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&file))
        .find(|candidate| candidate.is_file())
}

/// A progress line with the time since the test started: what a test that the runner stops
/// shows of how far it came.
fn note(kind: Kind, what: &str) {
    use std::io::Write as _;
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let since = START.get_or_init(Instant::now).elapsed();
    println!("[{:7.2}s] {kind:?}: {what}", since.as_secs_f64());
    let _ = std::io::stdout().flush();
}

/// `kind` on this machine, or `None` with a visible skip.
fn shell(kind: Kind) -> Option<Shell> {
    let ours = match kind {
        Kind::Pwsh => true,
        Kind::WindowsPowerShell => windows(),
        // Git Bash and other MSYS2 shells run at Prompt level (ADR-102).
        Kind::Bash | Kind::Zsh => !windows(),
    };
    if !ours {
        println!("SKIP: {kind:?} has no Full-level kernel on this platform");
        return None;
    }
    let program = match kind {
        Kind::WindowsPowerShell => {
            let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
            Some(Path::new(&root).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe"))
                .filter(|path| path.is_file())
        }
        Kind::Pwsh if windows() => {
            Some(PathBuf::from("C:\\Program Files\\PowerShell\\7\\pwsh.exe"))
                .filter(|path| path.is_file())
                .or_else(|| on_path("pwsh"))
        }
        Kind::Pwsh => on_path("pwsh").or_else(pinned_pwsh),
        Kind::Bash => on_path("bash"),
        Kind::Zsh => on_path("zsh"),
    };
    let Some(program) = program else {
        println!("SKIP: {kind:?} is not installed on this machine");
        return None;
    };
    let mut env = Vec::new();
    if kind == Kind::Pwsh && !windows() && !has_icu() {
        env.push(("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT".to_owned(), "1".to_owned()));
    }
    Some(Shell { kind, program, env })
}

/// Starts `shell` once to completion, once per test process, so that the timed sessions find it
/// in the disk cache: a first start of PowerShell from a cold disk takes longer than the short
/// hello timeouts the tests use to provoke the fallbacks of spec §4.2.
fn warm_up(shell: &Shell) {
    static DONE: [std::sync::OnceLock<()>; 4] = [const { std::sync::OnceLock::new() }; 4];
    DONE[shell.kind as usize].get_or_init(|| {
        let mut command = std::process::Command::new(&shell.program);
        match shell.kind {
            Kind::Pwsh | Kind::WindowsPowerShell => {
                command.args(["-NoLogo", "-NonInteractive", "-Command", "exit"])
            }
            Kind::Bash | Kind::Zsh => command.args(["-c", "exit"]),
        };
        command
            .envs(shell.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let start = Instant::now();
        let mut child = command.spawn().expect("the shell starts");
        while child.try_wait().expect("wait").is_none() {
            if start.elapsed() > WARM_UP {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{:?}: the warm-up start took longer than {WARM_UP:?}", shell.kind);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        note(shell.kind, &format!("warm-up start took {:.2}s", start.elapsed().as_secs_f64()));
    });
}

/// Whether ICU is installed (Linux), which .NET needs unless told to run without it.
fn has_icu() -> bool {
    ["/usr/lib/aarch64-linux-gnu", "/usr/lib/x86_64-linux-gnu", "/usr/lib64", "/usr/lib"]
        .iter()
        .any(|dir| {
            std::fs::read_dir(dir).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with("libicuuc.so"))
            })
        })
}

/// PowerShell 7.6.9 for Linux, the release's own SHA-256 digests (as the kernel contract
/// suite pins it), fetched only on a disposable builder that says so with
/// `CK_REMOTE_BUILDER=1`; nothing is downloaded on a developer's machine.
fn pinned_pwsh() -> Option<PathBuf> {
    if std::env::var_os("CK_REMOTE_BUILDER").is_none_or(|value| value != "1") {
        println!("SKIP: PowerShell for Linux is fetched only on a builder (CK_REMOTE_BUILDER=1)");
        return None;
    }
    let (name, sha256) = if std::env::consts::ARCH == "aarch64" {
        ("linux-arm64", "02eb9991af447c7e7fe881acde195961afd397c40b8eb1c2b3856b84ec2d85f2")
    } else {
        ("linux-x64", "1da6d6d6035d651f20e70ddee7c4c15ac6ab8b9fb40ee92240d91263f28a884b")
    };
    let url = format!(
        "https://github.com/PowerShell/PowerShell/releases/download/v7.6.9/powershell-7.6.9-{name}.tar.gz"
    );
    // The kernel contract suite's cache: whichever test fetches first, the other uses it.
    let root = std::env::temp_dir().join("ck-tools");
    let dest = root.join(format!("pwsh-7.6.9-{name}"));
    if dest.join(".ck-complete").is_file() {
        return Some(dest.join("pwsh"));
    }
    let unique = format!("{}-{}", std::process::id(), KernelSessionId::new());
    let stage = root.join(format!("stage-{unique}"));
    let download = root.join(format!("download-{unique}"));
    let fetched = (|| -> Result<(), String> {
        std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
        let file = download.display().to_string();
        run_tool("curl", &["-fsSL", "--retry", "3", "-o", &file, &url])?;
        let bytes = std::fs::read(&download).map_err(|e| e.to_string())?;
        let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
        if digest != sha256 {
            return Err(format!("SHA-256 {digest}, pinned {sha256}"));
        }
        run_tool("tar", &["-xzf", &file, "-C", &stage.display().to_string()])?;
        std::fs::write(stage.join(".ck-complete"), &url).map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_file(&download);
    if let Err(why) = fetched {
        let _ = std::fs::remove_dir_all(&stage);
        println!("SKIP: PowerShell for Linux could not be fetched: {why}");
        return None;
    }
    if std::fs::rename(&stage, &dest).is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    dest.join(".ck-complete").is_file().then(|| dest.join("pwsh"))
}

fn run_tool(program: &str, args: &[&str]) -> Result<(), String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{program}: {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

impl Kind {
    fn powershell(self) -> bool {
        matches!(self, Kind::Pwsh | Kind::WindowsPowerShell)
    }

    /// Prints `text` and a line feed.
    fn echo(self, text: &str) -> String {
        if self.powershell() { format!("Write-Output '{text}'") } else { format!("echo '{text}'") }
    }

    /// A program (not a builtin) that exits with `code`.
    fn native_exit(self, code: i32) -> String {
        if windows() {
            format!("cmd.exe /d /c exit {code}")
        } else {
            format!("sh -c 'exit {code}'")
        }
    }

    /// Prints `ck-line-1` … `ck-line-<count>`.
    fn numbered(self, count: u32) -> String {
        if self.powershell() {
            format!("1..{count} | ForEach-Object {{ 'ck-line-' + $_ }}")
        } else {
            format!("for i in $(seq 1 {count}); do echo ck-line-$i; done")
        }
    }

    fn cd(self, dir: &Path) -> String {
        let dir = dir.display();
        if self.powershell() {
            format!("Set-Location -LiteralPath '{dir}'")
        } else {
            format!("cd '{dir}'")
        }
    }

    /// Writes the end marker of `run` with a token that is not the run's, then prints `after`.
    fn forge_end(self, run: RunId, after: &str) -> String {
        let payload = format!("E;{run};{};0", "0".repeat(32));
        if self.powershell() {
            format!(
                "[Console]::Write([char]27 + ']7711;{payload}' + [char]27 + '\\'); Write-Output '{after}'"
            )
        } else {
            format!("printf '\\033]7711;{payload}\\033\\\\'; echo '{after}'")
        }
    }

    /// A program that runs until it is interrupted, printing as it goes.
    fn endless(self) -> String {
        if windows() { "ping -t 127.0.0.1".into() } else { "sleep 600".into() }
    }

    /// Starts a program in the background that prints `text` after about a second, and
    /// returns at once.
    fn background_print(self, text: &str) -> String {
        match self {
            Kind::Pwsh | Kind::WindowsPowerShell if windows() => format!(
                "Start-Process -NoNewWindow -FilePath cmd.exe -ArgumentList '/d','/c','ping -n 2 127.0.0.1 >nul & echo {text}'"
            ),
            Kind::Pwsh => format!(
                "Start-Process -NoNewWindow -FilePath sh -ArgumentList '-c \"sleep 1; echo {text}\"'"
            ),
            _ => format!("(sleep 1; echo '{text}') &"),
        }
    }

    /// The startup file in `home`, and its text.
    fn startup_file(self, home: &Path) -> PathBuf {
        match self {
            Kind::WindowsPowerShell => {
                home.join("Documents\\WindowsPowerShell\\Microsoft.PowerShell_profile.ps1")
            }
            Kind::Pwsh if windows() => {
                home.join("Documents\\PowerShell\\Microsoft.PowerShell_profile.ps1")
            }
            Kind::Pwsh => home.join(".config/powershell/Microsoft.PowerShell_profile.ps1"),
            Kind::Bash => home.join(".bashrc"),
            Kind::Zsh => home.join(".zshrc"),
        }
    }
}

/// One hermetic session: its directories, its host, and the test daemon.
struct Session {
    shell: Shell,
    dir: tempfile::TempDir,
    work: PathBuf,
    channel: console_protocol::Channel,
    kernel_session: KernelSessionId,
    host: ChildGuard,
}

impl Session {
    /// A host for a new kernel session of `shell`, whose startup file says `startup`; the
    /// kernel must say hello within `hello` or the session runs at Raw level.
    fn new(shell: &Shell, startup: &str, hello: Duration) -> Session {
        warm_up(shell);
        let dir = private_dir();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        for sub in ["AppData\\Roaming", "AppData\\Local", "Documents"] {
            let path = if windows() { home.join(sub) } else { home.clone() };
            std::fs::create_dir_all(path).expect("home layout");
        }
        std::fs::create_dir_all(&work).expect("work directory");
        let file = shell.kind.startup_file(&home);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("startup directory");
        std::fs::write(&file, startup).expect("startup file");
        let channel = unique_channel("full");
        let kernel_session = KernelSessionId::new();
        let more: Vec<OsString> = vec![
            "--integration-dir".into(),
            dir.path().join("integration").into_os_string(),
            "--hello-timeout-ms".into(),
            hello.as_millis().to_string().into(),
        ];
        let host = start_host_child_with(
            &dir.path().join("hosts"),
            &channel,
            kernel_session,
            &dir.path().join("host.log"),
            &more,
        );
        Session { shell: shell.clone(), dir, work, channel, kernel_session, host }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// The launch spec: the shell at Full level, its home the session's own.
    fn launch(&self) -> LaunchSpec {
        let home = self.home().display().to_string();
        let mut overrides: Vec<(String, String)> = vec![
            ("HOME".into(), home.clone()),
            ("HISTFILE".into(), format!("{home}/.ck_history")),
            ("ZDOTDIR".into(), home.clone()),
            ("XDG_CONFIG_HOME".into(), format!("{home}/.config")),
            ("XDG_DATA_HOME".into(), format!("{home}/.local/share")),
            ("XDG_CACHE_HOME".into(), format!("{home}/.cache")),
            ("XDG_STATE_HOME".into(), format!("{home}/.local/state")),
            ("POWERSHELL_UPDATECHECK".into(), "Off".into()),
            ("POWERSHELL_TELEMETRY_OPTOUT".into(), "1".into()),
        ];
        if windows() {
            overrides.push(("USERPROFILE".into(), home.clone()));
            overrides.push(("APPDATA".into(), format!("{home}\\AppData\\Roaming")));
            overrides.push(("LOCALAPPDATA".into(), format!("{home}\\AppData\\Local")));
        }
        overrides.extend(self.shell.env.iter().cloned());
        LaunchSpec {
            env: ExecEnv::Host,
            program: self.shell.program.display().to_string(),
            args: Vec::new(),
            cwd: Some(EnvPath::Host(self.work.clone())),
            env_overrides: overrides,
            level: KernelLevel::Full,
        }
    }

    async fn daemon(&self) -> Daemon {
        let identity = common::identity(&self.channel);
        let mut daemon = Daemon::connect(self.kernel_session, &identity, 0, Vec::new())
            .await
            .expect("the daemon connects");
        daemon.launch_level(self.launch()).await.expect("launch");
        daemon
    }

    /// The host's log, for failure messages.
    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("host.log")).unwrap_or_default()
    }
}

fn status(daemon: &Daemon, run: RunId) -> RunStatus {
    daemon.runs[&run].finished.as_ref().expect("finished").0
}

fn lines(daemon: &Daemon, run: RunId) -> Vec<String> {
    daemon.stream(OutputStream::Run(run))
}

/// `text` and a line break, typed into a live run as a paste, whose line break the host sends as
/// CR (spec §4.6).
fn line(text: &str) -> InputEvent {
    InputEvent::Paste(PastePart { text: format!("{text}\n"), first: true, last: true })
}

/// Ctrl+C typed on a client's keyboard.
fn ctrl_c() -> InputEvent {
    InputEvent::Key(KeyEvent {
        key: Key::Char('c'),
        action: KeyAction::Press,
        modifiers: Modifiers::CTRL_LEFT,
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    })
}

/// `text` typed into a live run, then Enter, as keys: a line editor with bracketed paste on
/// (readline, ZLE) would only insert a pasted line break.
async fn type_line(daemon: &mut Daemon, run: RunId, text: &str) {
    daemon.conn.input(run, InputEvent::Text(text.to_owned())).await.expect("type");
    let enter = KeyEvent {
        key: Key::Named(NamedKey::Enter),
        action: KeyAction::Press,
        modifiers: Modifiers::empty(),
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    };
    daemon.conn.input(run, InputEvent::Key(enter)).await.expect("Enter");
}

/// Waits until `done` holds, or fails the test with what the host logged.
async fn wait(session: &Session, daemon: &mut Daemon, what: &str, done: impl Fn(&Daemon) -> bool) {
    note(session.shell.kind, &format!("waiting: {what}"));
    if let Err(error) = daemon.until(SLOW, done).await {
        panic!("{:?}: {what}: {error:#}\nhost log:\n{}", session.shell.kind, session.log());
    }
}

/// Submits `text` and waits for the run's end; returns the run.
async fn run_text(session: &Session, daemon: &mut Daemon, text: &str) -> RunId {
    let run = RunId::new();
    run_as(session, daemon, run, text).await;
    run
}

async fn run_as(session: &Session, daemon: &mut Daemon, run: RunId, text: &str) {
    daemon.submit(run, text).await.expect("submit");
    wait(session, daemon, &format!("the run {text:?} finishes"), |daemon| {
        daemon.runs.get(&run).is_some_and(|r| r.finished.is_some())
    })
    .await;
}

/// Spec §4.3–§4.5, §4.4 items 6 and 7, §5.3: start-up output before the hello; each run's
/// output exactly between its markers (in order, nothing of the start-up output or of another
/// run), its exit status from its end marker (0, a native program's code), the directory after
/// `cd`; an end marker that a run's own output forges is no boundary; `exit` ends the session,
/// the run without an end marker ending `Interrupted`.
fn runs_have_verified_boundaries_statuses_output_and_directories(kind: Kind) {
    let Some(shell) = shell(kind) else { return };
    let startup = if kind.powershell() {
        "Write-Output 'ck-startup-output'\n"
    } else {
        "echo ck-startup-output\n"
    };
    let session = Session::new(&shell, startup, SLOW);
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        wait(&session, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        assert_eq!(daemon.hello, Some(KernelLevel::Full), "{kind:?}\n{}", session.log());
        assert!(
            daemon.stream(OutputStream::Startup).iter().any(|l| l.contains("ck-startup-output")),
            "{kind:?}: {:?}",
            daemon.streams
        );

        let one = run_text(&session, &mut daemon, &kind.echo("ck-one")).await;
        assert_eq!(status(&daemon, one), RunStatus::Succeeded, "{kind:?}");
        assert_eq!(lines(&daemon, one), ["ck-one"], "{kind:?}");

        let three = run_text(&session, &mut daemon, &kind.native_exit(3)).await;
        assert_eq!(status(&daemon, three), RunStatus::Failed(3), "{kind:?}");

        let numbered = run_text(&session, &mut daemon, &kind.numbered(60)).await;
        let expected: Vec<String> = (1..=60).map(|n| format!("ck-line-{n}")).collect();
        assert_eq!(lines(&daemon, numbered), expected, "{kind:?}: in order, nothing else");

        let target = session.work.join("ck-cd-target");
        std::fs::create_dir_all(&target).expect("a directory");
        let cd = run_text(&session, &mut daemon, &kind.cd(&target)).await;
        let cwd = daemon.runs[&cd].finished.as_ref().and_then(|f| f.1.clone());
        let Some(EnvPath::Host(cwd)) = cwd else { panic!("{kind:?}: no directory") };
        assert!(cwd.ends_with("ck-cd-target"), "{kind:?}: {}", cwd.display());

        let forged = RunId::new();
        run_as(&session, &mut daemon, forged, &kind.forge_end(forged, "ck-after-forgery")).await;
        assert_eq!(status(&daemon, forged), RunStatus::Succeeded, "{kind:?}");
        assert!(
            lines(&daemon, forged).iter().any(|l| l.contains("ck-after-forgery")),
            "{kind:?}: the run went on after the forged marker: {:?}",
            lines(&daemon, forged)
        );

        let exit = RunId::new();
        daemon.submit(exit, "exit 7").await.expect("submit");
        wait(&session, &mut daemon, "the kernel exits", |daemon| daemon.exit.is_some()).await;
        assert_eq!(daemon.exit, Some(KernelExit::Code(7)), "{kind:?}");
        assert_eq!(status(&daemon, exit), RunStatus::Interrupted, "{kind:?}");
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    let mut host = session.host;
    assert_eq!(host.wait(SLOW), Some(0), "{kind:?}: the host exits");
    note(kind, "done");
}

/// Spec §4.4 item 5, §6.7: an interrupt ends the run's foreground program; the host decides the
/// run was `Interrupted`; the kernel takes the next run. Spec §3.5 (review rounds 3 to 5): so
/// does Ctrl+C typed into the run as a key when a Ctrl-C ends the program (Windows: no
/// STATUS_CONTROL_C_EXIT failure; POSIX: no 130; a program that catches it and exits at once
/// with a status of its own); a program that takes Ctrl+C and goes on (the Python REPL, on
/// Linux) keeps the status it ends with.
fn an_interrupt_ends_the_runs_program_and_the_kernel_takes_the_next_run(kind: Kind) {
    let Some(shell) = shell(kind) else { return };
    let session = Session::new(&shell, "", SLOW);
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        wait(&session, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        let endless = RunId::new();
        daemon.submit(endless, &kind.endless()).await.expect("submit");
        wait(&session, &mut daemon, "the endless run starts", |daemon| {
            daemon.runs.get(&endless).is_some_and(|r| r.started)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let sent = Instant::now();
        daemon.conn.send(&HostCommand::Interrupt(endless)).await.expect("interrupt");
        wait(&session, &mut daemon, "the interrupted run ends", |daemon| {
            daemon.runs[&endless].finished.is_some()
        })
        .await;
        measure(&format!("interrupt_to_finished_ms_{kind:?}"), sent.elapsed().as_millis());
        assert_eq!(status(&daemon, endless), RunStatus::Interrupted, "{kind:?}");
        let next = run_text(&session, &mut daemon, &kind.echo("ck-next")).await;
        assert_eq!(lines(&daemon, next), ["ck-next"], "{kind:?}");

        let keyed = RunId::new();
        daemon.submit(keyed, &kind.endless()).await.expect("submit");
        wait(&session, &mut daemon, "the second endless run starts", |daemon| {
            daemon.runs.get(&keyed).is_some_and(|r| r.started)
        })
        .await;
        wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
        let _ = daemon.until(Duration::from_millis(1500), |_| false).await;
        daemon.conn.input(keyed, ctrl_c()).await.expect("Ctrl+C");
        wait(&session, &mut daemon, "the run ends after Ctrl+C", |daemon| {
            daemon.runs[&keyed].finished.is_some()
        })
        .await;
        assert_eq!(status(&daemon, keyed), RunStatus::Interrupted, "{kind:?}: Ctrl+C typed");
        let after = run_text(&session, &mut daemon, &kind.echo("ck-after-key")).await;
        assert_eq!(lines(&daemon, after), ["ck-after-key"], "{kind:?}");

        // A program that catches the interrupt and exits with a status of its own (Linux
        // `ping` prints its summary and exits 0; PowerShell's `Start-Sleep` fails, `$?` false):
        // it ended within a second of the key, so it was interrupted (review round 5).
        let catcher = if kind.powershell() { "Start-Sleep -Seconds 30" } else { "ping localhost" };
        let caught = RunId::new();
        daemon.submit(caught, catcher).await.expect("submit");
        wait(&session, &mut daemon, "the catching program starts", |daemon| {
            daemon.runs.get(&caught).is_some_and(|r| r.started)
        })
        .await;
        wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
        let _ = daemon.until(Duration::from_millis(1500), |_| false).await;
        daemon.conn.input(caught, ctrl_c()).await.expect("Ctrl+C");
        wait(&session, &mut daemon, "the catching program ends", |daemon| {
            daemon.runs[&caught].finished.is_some()
        })
        .await;
        assert_eq!(status(&daemon, caught), RunStatus::Interrupted, "{kind:?}: {catcher}");

        // Only where the REPL is the Linux one (Windows has a store alias by that name).
        let python = || {
            let probe = std::process::Command::new("python3").args(["-c", "pass"]).status();
            probe.is_ok_and(|status| status.success())
        };
        if !windows() && matches!(kind, Kind::Bash | Kind::Zsh) && python() {
            let repl = RunId::new();
            daemon.submit(repl, "python3 -q").await.expect("submit");
            wait(&session, &mut daemon, "the REPL starts", |daemon| {
                daemon.runs.get(&repl).is_some_and(|r| r.started)
            })
            .await;
            wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
            let _ = daemon.until(Duration::from_millis(1500), |_| false).await;
            daemon.conn.input(repl, ctrl_c()).await.expect("Ctrl+C");
            let _ = daemon.until(Duration::from_millis(1000), |_| false).await;
            type_line(&mut daemon, repl, "exit()").await;
            wait(&session, &mut daemon, "the REPL ends", |daemon| {
                daemon.runs[&repl].finished.is_some()
            })
            .await;
            assert_eq!(status(&daemon, repl), RunStatus::Succeeded, "{kind:?}: it took Ctrl+C");
        } else {
            println!("SKIP: the Python REPL case runs with bash and zsh on Linux, with python3");
        }
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}

/// Spec §4.5 rule 2, §4.7, Scenario G: what a background program prints while no run is in
/// progress is background output, in a burst of its own; no run gets it.
fn background_output_between_runs_is_a_burst_of_its_own(kind: Kind) {
    let Some(shell) = shell(kind) else { return };
    let session = Session::new(&shell, "", SLOW);
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        wait(&session, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        let starter =
            run_text(&session, &mut daemon, &kind.background_print("ck-background")).await;
        wait(&session, &mut daemon, "a background burst", |daemon| {
            daemon.background().iter().any(|line| line.contains("ck-background"))
        })
        .await;
        assert!(!lines(&daemon, starter).iter().any(|l| l.contains("ck-background")));
        // The kernel has been idle for more than a second: the warm-up went out (spec §4.8),
        // and a run submitted now starts after it.
        let submitted = std::time::Instant::now();
        let next = run_text(&session, &mut daemon, &kind.echo("ck-next")).await;
        measure(&format!("run_after_idle_ms_{kind:?}"), submitted.elapsed().as_millis());
        assert_eq!(lines(&daemon, next), ["ck-next"], "{kind:?}");
        if let Some(line) = session.log().lines().find(|l| l.contains("completion system is warm"))
        {
            let ms = line.split("ms=").nth(1).and_then(|rest| rest.split_whitespace().next());
            measure(&format!("completion_warm_up_ms_{kind:?}"), ms.unwrap_or("?"));
        }
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}

/// Spec §4.2: a startup file that waits for input keeps the kernel from saying hello; after
/// the hello timeout (for PowerShell, whose kernel marks the prompt when it cannot run, after a
/// second wait for a prompt) the session continues at Raw level: `kernel_hello` says so and the
/// host starts the launch's fallback run itself (host.md "Fallback to Raw level"), in which the
/// user answers. The rows on the screen at the fallback (the question, and the last of many
/// lines before it) are the fallback run's; the lines that had scrolled off before stay
/// start-up output, each line in exactly one of them. The kernel then finds its channel closed
/// (the host has closed both ends: its late hello goes nowhere, and what it writes after that
/// fails) and gives the terminal back to the shell's own line editor: the shell works as an
/// ordinary shell in the live run, and its exit status is the session's.
fn a_kernel_without_hello_in_time_continues_at_raw_level(kind: Kind) {
    let Some(shell) = shell(kind) else { return };
    // More lines than the screen has rows, so that the first ones scroll off before the
    // fallback.
    let startup = if kind.powershell() {
        "1..80 | ForEach-Object { Write-Output \"ck-early-$_\" }\nWrite-Output 'ck-waiting'\n$null = [Console]::ReadLine()\n"
    } else {
        "i=1; while [ $i -le 80 ]; do echo \"ck-early-$i\"; i=$((i+1)); done\necho ck-waiting\nread -r ck_answer\n"
    };
    // Long enough for a warmed shell to print its lines and the question before the fallback.
    let session = Session::new(&shell, startup, Duration::from_secs(10));
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        wait(&session, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        assert_eq!(daemon.hello, Some(KernelLevel::Raw), "{kind:?}\n{}", session.log());
        // The host starts the launch's fallback run by itself.
        let live = daemon.fallback.expect("a fallback run");
        wait(&session, &mut daemon, "the fallback run starts", |daemon| {
            daemon.runs.get(&live).is_some_and(|r| r.started)
        })
        .await;
        wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
        daemon.conn.send(&HostCommand::WatchScreen { run: live, watch: true }).await.unwrap();
        let shown = |daemon: &Daemon, text: &str| {
            daemon.screens.iter().flat_map(|u| &u.rows).any(|(_, r)| r.text.text().contains(text))
                || daemon.stream(OutputStream::Run(live)).iter().any(|l| l.contains(text))
        };
        wait(&session, &mut daemon, "the question is shown", |d| shown(d, "ck-waiting")).await;
        // host.md "Fallback to Raw level": the rows on the screen at the fallback belong to
        // the fallback run; only lines that had scrolled off stay start-up output.
        let startup = daemon.stream(OutputStream::Startup);
        assert!(!startup.iter().any(|l| l.contains("ck-waiting")), "{kind:?}: {startup:?}");
        daemon.conn.input(live, line("")).await.expect("answer");
        // The shell reads the terminal itself now.
        tokio::time::sleep(Duration::from_secs(2)).await;
        type_line(&mut daemon, live, &kind.echo("ck-raw-works")).await;
        wait(&session, &mut daemon, "the typed command's output", |daemon| {
            let output = |text: &str| text.trim() == "ck-raw-works";
            daemon.screens.iter().flat_map(|u| &u.rows).any(|(_, r)| output(r.text.text()))
                || daemon.stream(OutputStream::Run(live)).iter().any(|l| output(l))
        })
        .await;
        type_line(&mut daemon, live, "exit 5").await;
        wait(&session, &mut daemon, "the shell exits", |daemon| daemon.exit.is_some()).await;
        assert_eq!(daemon.exit, Some(KernelExit::Code(5)), "{kind:?}");
        assert!(daemon.runs[&live].finished.is_none(), "a Raw run ends with the kernel");
        daemon.until_closed(SLOW).await.expect("the host ends");
        // Each early line is start-up output or the fallback run's, exactly once; the first
        // scrolled off before the fallback, the last was on the screen.
        let startup = daemon.stream(OutputStream::Startup);
        let run = daemon.stream(OutputStream::Run(live));
        for n in 1..=80 {
            let line = format!("ck-early-{n}");
            let count = startup.iter().chain(&run).filter(|l| l.trim() == line).count();
            assert_eq!(count, 1, "{kind:?}: {line}\nstartup {startup:?}\nrun {run:?}");
        }
        assert!(startup.iter().any(|l| l.trim() == "ck-early-1"), "{kind:?}: {startup:?}");
        assert!(run.iter().any(|l| l.trim() == "ck-early-80"), "{kind:?}: {run:?}");
        assert!(run.iter().any(|l| l.trim() == "ck-waiting"), "{kind:?}: {run:?}");
    });
    note(kind, "done");
}

/// Spec §4.2 (fallback to Prompt where the shell supports it): a PowerShell kernel that starts
/// after the hello timeout finds its channel closed and marks the user's prompt instead; the
/// session continues at Prompt level (`kernel_hello` says so) with runs typed at that prompt,
/// their output, and the status from `$?` and `$LASTEXITCODE`. bash and zsh fall back to Raw
/// level (the test above).
fn a_kernel_that_starts_late_continues_at_prompt_level(kind: Kind) {
    if !kind.powershell() {
        println!("SKIP: {kind:?} continues at Raw level when its kernel does not start");
        return;
    }
    let Some(shell) = shell(kind) else { return };
    // The prompt window that follows the hello timeout is as long as the timeout, which covers
    // the profile's exit once it is released.
    let session = Session::new(&shell, "", Duration::from_secs(10));
    // The profile (which marks that it has started) goes on only once the host has given up
    // waiting for the kernel.
    let go = session.dir.path().join("ck-go");
    let started = session.dir.path().join("ck-started");
    let profile = format!(
        "Write-Output 'ck-slow-profile'\nSet-Content -LiteralPath '{}' -Value started\nwhile (-not (Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 100 }}\n",
        started.display(),
        go.display()
    );
    std::fs::write(kind.startup_file(&session.home()), profile).expect("startup file");
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        let deadline = Instant::now() + SLOW;
        while !(session.log().contains("waits for the shell's prompt") && started.exists()) {
            assert!(Instant::now() < deadline, "{kind:?}: no fallback\n{}", session.log());
            let _ = daemon.until(Duration::from_millis(200), |_| false).await;
        }
        std::fs::write(&go, "go").expect("go");
        wait(&session, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        assert_eq!(daemon.hello, Some(KernelLevel::Prompt), "{kind:?}\n{}", session.log());
        let startup = daemon.stream(OutputStream::Startup);
        assert!(startup.iter().any(|l| l.contains("ck-slow-profile")), "{kind:?}: {startup:?}");
        let one = run_text(&session, &mut daemon, &kind.echo("ck-prompt-level")).await;
        assert_eq!(status(&daemon, one), RunStatus::Succeeded, "{kind:?}");
        let output: Vec<String> =
            lines(&daemon, one).into_iter().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(output, ["ck-prompt-level"], "{kind:?}");
        let three = run_text(&session, &mut daemon, &kind.native_exit(3)).await;
        assert_eq!(status(&daemon, three), RunStatus::Failed(3), "{kind:?}");
        let exit = RunId::new();
        daemon.submit(exit, "exit 5").await.expect("submit");
        wait(&session, &mut daemon, "the kernel exits", |daemon| daemon.exit.is_some()).await;
        assert_eq!(daemon.exit, Some(KernelExit::Code(5)), "{kind:?}");
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}

// --- Scenario O: SSH and untrusted output ----------------------------------------------------

/// The helper role that plays the remote side of an SSH session ([`remote_role`]).
const REMOTE_ROLE: &str = "remote";

/// The file a remote kitty graphics command names (`t=t`, `t=f`).
const KITTY_FILE: &str = "CK_KITTY_FILE";

/// The title the remote side sets: a shell command, should it ever be typed into a shell.
const REMOTE_TITLE: &str = "$(touch ck-injected)";

/// The remote side of [`ssh_stays_live_and_untrusted_output_injects_nothing`], started by the
/// SSH server: prints its `TERM` (spec §15.2), then what a hostile remote host would (a title
/// that is a shell command and a title report request, an icon name and its report, clipboard
/// reads and a write, a colour query, DECRQSS, kitty graphics from a temporary file and a file
/// and a graphics query), then a cursor position query whose answer shows that answers do
/// reach it, and `ck-remote-ready`. Then it reads its input up to the line the test types and
/// prints every byte it received, hex-encoded, as `ck-remote-got <hex>`.
fn remote_role() -> i32 {
    use std::io::{Read as _, Write as _};
    let kitty = base64(std::env::var(KITTY_FILE).unwrap_or_default().as_bytes());
    let term = std::env::var("TERM").unwrap_or_default();
    let hostile = format!(
        "ck-remote-term [{term}]\r\n\
         \x1b]2;{REMOTE_TITLE}\x07\x1b[21t\x1b]1;`id`\x1b\\\x1b[20t\
         \x1b]52;c;?\x07\x1b]52;;?\x1b\\\x1b]52;c;Y2stY2xpcGJvYXJk\x07\x1b]10;?\x07\x1bP$qm\x1b\\\
         \x1b_Gi=31,a=T,t=t,f=24,s=1,v=1;{kitty}\x1b\\\x1b_Gi=32,a=T,t=f,f=24,s=1,v=1;{kitty}\x1b\\\
         \x1b_Gi=33,a=q,s=1,v=1,f=24;AAAA\x1b\\\x1b[6nck-remote-ready\r\n"
    );
    let mut out = std::io::stdout().lock();
    if out.write_all(hostile.as_bytes()).and_then(|()| out.flush()).is_err() {
        return 1;
    }
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    let mut stdin = std::io::stdin().lock();
    let started = Instant::now();
    let seen = |got: &[u8]| got.windows(3).any(|w| w == b"bye") && got.ends_with(b"\n");
    while !seen(&got) && started.elapsed() < Duration::from_secs(120) {
        match stdin.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
        }
    }
    let hex: String = got.iter().map(|byte| format!("{byte:02x}")).collect();
    if writeln!(out, "ck-remote-got {hex}\r").and_then(|()| out.flush()).is_err() {
        return 1;
    }
    0
}

/// Standard base64 with padding (RFC 4648).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let word = chunk.iter().fold(0u32, |word, &byte| word << 8 | u32::from(byte))
            << (8 * (3 - chunk.len()));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(ALPHABET[(word >> (18 - 6 * index) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// OpenSSH on this machine: the server, the client, and the key generator.
struct OpenSsh {
    sshd: PathBuf,
    ssh: PathBuf,
    keygen: PathBuf,
}

impl OpenSsh {
    /// The OpenSSH programs, if this machine has all three: on Windows the optional OpenSSH
    /// server feature next to the client in System32, elsewhere `/usr/sbin/sshd` and the client
    /// on the path.
    fn find() -> Option<OpenSsh> {
        let (sshd, ssh, keygen) = if windows() {
            let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
            let dir = Path::new(&root).join("System32\\OpenSSH");
            (dir.join("sshd.exe"), dir.join("ssh.exe"), dir.join("ssh-keygen.exe"))
        } else {
            (PathBuf::from("/usr/sbin/sshd"), on_path("ssh")?, on_path("ssh-keygen")?)
        };
        [&sshd, &ssh, &keygen].iter().all(|path| path.is_file()).then_some(OpenSsh {
            sshd,
            ssh,
            keygen,
        })
    }
}

/// An SSH server on 127.0.0.1 that the test started as its own user: its own host key, key
/// authentication only with a key made here, no other way in, listening on loopback only (no
/// port of the machine's network is opened). The client's configuration names everything, so
/// no file of the user's (`~/.ssh`) is read or written. The server is a child of the test,
/// killed on drop; it can only start sessions of the user it runs as.
struct SshServer {
    /// The client configuration with the host alias `ck-host`.
    config: PathBuf,
    log: PathBuf,
    _server: ChildGuard,
}

/// Forward slashes: OpenSSH's configuration files take them on every platform.
fn slashes(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

impl SshServer {
    /// Starts the server in `dir`; `Err` says why it could not be started or reached.
    fn start(openssh: &OpenSsh, dir: &Path) -> Result<SshServer, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        for key in ["host_key", "client_key"] {
            let out = std::process::Command::new(&openssh.keygen)
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "ck", "-f"])
                .arg(dir.join(key))
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| format!("ssh-keygen: {e}"))?;
            if !out.status.success() {
                return Err(format!("ssh-keygen: {}", String::from_utf8_lossy(&out.stderr)));
            }
        }
        let public = std::fs::read(dir.join("client_key.pub")).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("authorized_keys"), public).map_err(|e| e.to_string())?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .map_err(|e| format!("a free port: {e}"))?
            .port();
        let mut server_config = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nPidFile {}\n\
             AuthorizedKeysFile {}\nPubkeyAuthentication yes\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nStrictModes no\nPermitUserEnvironment no\n\
             LogLevel VERBOSE\n",
            slashes(&dir.join("host_key")),
            slashes(&dir.join("sshd.pid")),
            slashes(&dir.join("authorized_keys")),
        );
        if !windows() {
            server_config.push_str("UsePAM no\n");
        }
        std::fs::write(dir.join("sshd_config"), server_config).map_err(|e| e.to_string())?;
        let log = dir.join("sshd.log");
        let mut command = std::process::Command::new(&openssh.sshd);
        command
            .args(["-D", "-e", "-f"])
            .arg(dir.join("sshd_config"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::fs::File::create(&log).map_err(|e| e.to_string())?);
        console_integration_tests::os::quiet(&mut command);
        let mut server = ChildGuard(command.spawn().map_err(|e| format!("sshd: {e}"))?);
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let deadline = Instant::now() + Duration::from_secs(20);
        while std::net::TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
            if Instant::now() > deadline || server.wait(Duration::from_millis(100)).is_some() {
                let log = std::fs::read_to_string(&log).unwrap_or_default();
                return Err(format!("sshd did not listen on {address}: {log}"));
            }
        }
        let config = dir.join("ssh_config");
        let client_config = format!(
            "Host ck-host\n  HostName 127.0.0.1\n  Port {port}\n  IdentityFile {}\n  \
             IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile {}\n  \
             StrictHostKeyChecking no\n  BatchMode yes\n  LogLevel ERROR\n  RequestTTY {}\n",
            slashes(&dir.join("client_key")),
            slashes(&dir.join("known_hosts")),
            slashes(&dir.join("global_known_hosts")),
            // Linux: as an interactive `ssh host`, with a terminal on the remote side. Windows:
            // without one, so that the remote bytes reach the local terminal untouched by a
            // remote console host.
            if windows() { "no" } else { "force" },
        );
        std::fs::write(&config, client_config).map_err(|e| e.to_string())?;
        // The server lets the user in before the scenario relies on it.
        let mut probe = std::process::Command::new(&openssh.ssh);
        probe
            .args(["-T", "-F"])
            .arg(&config)
            .args(["ck-host", "echo", "ck-ssh-ok"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        console_integration_tests::os::quiet(&mut probe);
        let mut probe = probe.spawn().map_err(|e| format!("ssh: {e}"))?;
        let started = Instant::now();
        let status = loop {
            match probe.try_wait() {
                Ok(Some(status)) => break Some(status),
                _ if started.elapsed() > Duration::from_secs(30) => break None,
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        if status.is_none() {
            let _ = probe.kill();
        }
        let out = probe.wait_with_output().map_err(|e| e.to_string())?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !status.is_some_and(|status| status.success()) || !stdout.contains("ck-ssh-ok") {
            let log = std::fs::read_to_string(&log).unwrap_or_default();
            return Err(format!(
                "ssh to the server failed ({status:?}): {stdout} {}\nsshd log:\n{log}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(SshServer { config, log, _server: server })
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

/// The command a shell of `kind` runs: `ssh` to the server, whose remote command is this test
/// binary in [`REMOTE_ROLE`].
fn ssh_command(kind: Kind, openssh: &OpenSsh, server: &SshServer, kitty: &Path) -> String {
    let binary = this_binary().display().to_string();
    let kitty = kitty.display();
    let remote = if windows() {
        // The server's shell is cmd.exe.
        format!("set {ROLE}={REMOTE_ROLE}&& set {KITTY_FILE}={kitty}&& {binary}")
    } else {
        format!("{ROLE}={REMOTE_ROLE} {KITTY_FILE}={kitty} {binary}")
    };
    let (ssh, config) = (openssh.ssh.display(), server.config.display());
    if kind.powershell() {
        format!("& '{ssh}' -F '{config}' ck-host '{remote}'")
    } else {
        format!("'{ssh}' -F '{config}' ck-host '{remote}'")
    }
}

/// Spec §4.10, §12.2, Scenario O, F-022: `ssh` to a host runs in a cell at Full level and the
/// cell stays live until the connection ends. The remote side prints a title-setting sequence
/// followed by a title report request, and the other hostile requests of [`remote_role`]
/// (clipboard, colour, state, and file-based kitty graphics). On Linux the proof that nothing
/// is injected is what the remote side read from its terminal: only the answer to its cursor
/// position query (which shows that answers do travel) and the typed line; and the remote
/// terminal has the session's `TERM`. On Windows the remote side has no terminal (input
/// sequences would be swallowed by a console host), so it shows only the typed line. On both
/// the title is the cell's display title. That the hostile requests get no answer from the
/// emulator, and that the clipboard write becomes a held request, is shown by the unit tests
/// of `console-terminal` (`replies.rs`, `graphics.rs`) and `console-session` (engine). The
/// remote host is this machine through an SSH server on 127.0.0.1 that the test starts (on
/// Windows only where the image has the OpenSSH server and it runs as a standard user;
/// otherwise `SKIP`).
fn ssh_stays_live_and_untrusted_output_injects_nothing(kind: Kind) {
    let Some(shell) = shell(kind) else { return };
    let Some(openssh) = OpenSsh::find() else {
        assert!(windows(), "Linux builders have OpenSSH (/usr/sbin/sshd, ssh, ssh-keygen)");
        println!("SKIP: {kind:?}: this machine has no OpenSSH server");
        return;
    };
    let session = Session::new(&shell, "", SLOW);
    let server = match SshServer::start(&openssh, &session.dir.path().join("ssh")) {
        Ok(server) => server,
        Err(why) if windows() => {
            println!("SKIP: {kind:?}: OpenSSH's server cannot serve this user here: {why}");
            return;
        }
        Err(why) => panic!("{kind:?}: the SSH server: {why}"),
    };
    let kitty = session.dir.path().join("tty-graphics-protocol-ck.rgb");
    let command = ssh_command(kind, &openssh, &server, &kitty);
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        wait(&session, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        assert_eq!(daemon.hello, Some(KernelLevel::Full), "{kind:?}\n{}", session.log());
        let run = RunId::new();
        daemon.submit(run, &command).await.expect("submit");
        wait(&session, &mut daemon, "the ssh run starts", |daemon| {
            daemon.runs.get(&run).is_some_and(|r| r.started)
        })
        .await;
        daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.expect("watch");
        let shown = |daemon: &Daemon, text: &str| {
            daemon.screens.iter().flat_map(|u| &u.rows).any(|(_, r)| r.text.text().contains(text))
                || lines(daemon, run).iter().any(|l| l.contains(text))
        };
        let ready = |daemon: &Daemon| shown(daemon, "ck-remote-ready");
        if let Err(error) =
            daemon.until(SLOW, |daemon| ready(daemon) || daemon.runs[&run].finished.is_some()).await
        {
            panic!(
                "{kind:?}: the remote side: {error:#}\nhost log:\n{}\nsshd log:\n{}",
                session.log(),
                server.log()
            );
        }
        assert!(
            daemon.runs[&run].finished.is_none(),
            "{kind:?}: ssh ended early: {:?}\nsshd log:\n{}",
            lines(&daemon, run),
            server.log()
        );
        // The cell stays live while the connection lasts.
        let _ = daemon.until(Duration::from_secs(2), |_| false).await;
        assert!(daemon.runs[&run].finished.is_none(), "{kind:?}: the cell stays live");
        wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
        type_line(&mut daemon, run, "bye").await;
        wait(&session, &mut daemon, "the connection ends", |daemon| {
            daemon.runs[&run].finished.is_some()
        })
        .await;
        assert_eq!(
            status(&daemon, run),
            RunStatus::Succeeded,
            "{kind:?}: {:?}",
            lines(&daemon, run)
        );
        let output = lines(&daemon, run);
        let got = output
            .iter()
            .find_map(|line| line.trim().strip_prefix("ck-remote-got ").map(str::to_owned))
            .unwrap_or_else(|| panic!("{kind:?}: no report from the remote side: {output:?}"));
        let bytes: Vec<u8> = (0..got.len() / 2)
            .map(|at| u8::from_str_radix(&got[2 * at..2 * at + 2], 16).expect("hex"))
            .collect();
        note(kind, &format!("the remote side received {}", bytes.escape_ascii()));
        // Only the answer to the cursor position query, then the typed line: no title, no
        // icon name, no clipboard, colour, state, or graphics answer.
        let typed = bytes.windows(3).position(|w| w == b"bye").expect("the typed line arrived");
        let (before, after) = bytes.split_at(typed);
        assert!(matches!(after, b"bye\n" | b"bye\r\n"), "{kind:?}: {}", bytes.escape_ascii());
        let cpr = before.strip_prefix(b"\x1b[").and_then(|rest| rest.strip_suffix(b"R"));
        let cpr_shaped = cpr.is_some_and(|cpr| {
            let mut numbers = cpr.split(|&byte| byte == b';');
            numbers.clone().count() == 2
                && numbers.all(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
        });
        // The title is display text of the live cell (spec §5.6), sanitized, never typed.
        assert!(
            daemon.screens.iter().any(|u| u.title.as_deref() == Some(REMOTE_TITLE)),
            "{kind:?}: the remote title is the cell's title"
        );
        if windows() {
            // Without a remote terminal, input sequences do not travel back; only the line.
            assert!(
                before.is_empty() || cpr_shaped,
                "{kind:?}: injected {}",
                before.escape_ascii()
            );
        } else {
            assert!(
                cpr_shaped,
                "{kind:?}: only the cursor position answer: {}",
                before.escape_ascii()
            );
            // Spec §15.2: the remote terminal has the session's TERM (spec §6.7).
            assert!(
                output.iter().any(|line| line.contains("ck-remote-term [xterm-256color]")),
                "{kind:?}: {output:?}"
            );
        }
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}
