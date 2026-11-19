//! Full-level kernels through the real session host (spec §4.2–§4.5, §5.3, §6.7): the user's
//! shell with Console's integration and its kernel channel, driven by the test daemon.
//!
//! For every shell with a Full-level kernel found on the machine (PowerShell 7 and Windows
//! PowerShell 5.1 on Windows; bash, zsh, and PowerShell 7 elsewhere): start-up output, runs with
//! exit status 0 and other statuses, output in order, the directory after `cd`, an end marker a
//! run's own output forges, an interrupt, background output between runs, and `exit`; and the
//! fallback to Raw level when the kernel does not say hello in time. A shell that is not
//! installed prints `SKIP` and the test passes without testing it.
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
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec};
use console_domain::run::RunStatus;
use console_protocol::host::{HostCommand, OutputStream};
use sha2::{Digest, Sha256};

const TESTS: &[Test] = &[
    (
        "full_level_runs_have_verified_boundaries_statuses_output_and_directories",
        full_level_runs_have_verified_boundaries_statuses_output_and_directories,
    ),
    (
        "an_interrupt_ends_the_runs_program_and_the_kernel_takes_the_next_run",
        an_interrupt_ends_the_runs_program_and_the_kernel_takes_the_next_run,
    ),
    (
        "background_output_between_runs_is_a_burst_of_its_own",
        background_output_between_runs_is_a_burst_of_its_own,
    ),
    (
        "a_kernel_without_hello_in_time_continues_at_raw_level",
        a_kernel_without_hello_in_time_continues_at_raw_level,
    ),
];

fn main() {
    common::main(TESTS, |_| None);
}

/// Bound for a shell to start (a cold PowerShell on a fresh builder takes tens of seconds) and
/// for anything else that waits for a shell.
const SLOW: Duration = Duration::from_secs(120);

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

/// Every shell of this platform with a Full-level kernel, each found or skipped visibly.
fn shells() -> Vec<Shell> {
    let kinds: &[Kind] = if windows() {
        &[Kind::Pwsh, Kind::WindowsPowerShell]
    } else {
        &[Kind::Bash, Kind::Zsh, Kind::Pwsh]
    };
    let mut found = Vec::new();
    for kind in kinds {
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
            continue;
        };
        if windows() && std::env::var_os("CONSOLE_DEV_CACHE").is_some() {
            warm_shell_files(*kind);
        }
        let mut env = Vec::new();
        if *kind == Kind::Pwsh && !windows() && !has_icu() {
            env.push(("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT".to_owned(), "1".to_owned()));
        }
        found.push(Shell { kind: *kind, program, env });
    }
    found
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

/// Reads a Windows PowerShell installation once per builder before the first start, so that
/// starts are not timed against a builder volume that is restored lazily from its image
/// (K.md "Cold start"). Only on a builder (`CONSOLE_DEV_CACHE` set).
fn warm_shell_files(kind: Kind) {
    fn read_tree(dir: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                read_tree(&path);
            } else {
                let _ = std::fs::read(&path);
            }
        }
    }
    let root =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()));
    let (name, trees) = match kind {
        Kind::WindowsPowerShell => (
            "windows-powershell",
            vec![
                root.join("System32\\WindowsPowerShell"),
                root.join("Microsoft.NET\\assembly\\GAC_MSIL\\System.Management.Automation"),
                PathBuf::from("C:\\Program Files\\WindowsPowerShell"),
            ],
        ),
        Kind::Pwsh => ("pwsh", vec![PathBuf::from("C:\\Program Files\\PowerShell")]),
        _ => return,
    };
    let done = std::env::temp_dir().join(format!("console-host-tests-warm-{name}.done"));
    if !done.exists() {
        for tree in &trees {
            read_tree(tree);
        }
        let _ = std::fs::write(&done, b"");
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

/// Submits `text` and waits for the run's end; returns the run.
async fn run(daemon: &mut Daemon, text: &str) -> RunId {
    let run = RunId::new();
    run_as(daemon, run, text).await;
    run
}

async fn run_as(daemon: &mut Daemon, run: RunId, text: &str) {
    daemon.submit(run, text).await.expect("submit");
    daemon
        .until(SLOW, |daemon| daemon.runs.get(&run).is_some_and(|r| r.finished.is_some()))
        .await
        .unwrap_or_else(|error| panic!("{text:?} did not finish: {error:#}"));
}

fn status(daemon: &Daemon, run: RunId) -> RunStatus {
    daemon.runs[&run].finished.as_ref().expect("finished").0
}

fn lines(daemon: &Daemon, run: RunId) -> Vec<String> {
    daemon.stream(OutputStream::Run(run))
}

/// Spec §4.3–§4.5, §4.4 items 6 and 7, §5.3: start-up output before the hello; each run's
/// output exactly between its markers (in order, nothing of the start-up output or of another
/// run), its exit status from its end marker (0, a native program's code, a failing builtin's
/// 1), the directory after `cd`; an end marker that a run's own output forges is no boundary;
/// `exit` ends the session, the run without an end marker ending `Interrupted`.
fn full_level_runs_have_verified_boundaries_statuses_output_and_directories() {
    for shell in shells() {
        let kind = shell.kind;
        let startup = if kind.powershell() {
            "Write-Output 'ck-startup-output'\n"
        } else {
            "echo ck-startup-output\n"
        };
        let session = Session::new(&shell, startup, SLOW);
        runtime().block_on(async {
            let mut daemon = session.daemon().await;
            daemon
                .until(SLOW, |daemon| daemon.hello.is_some())
                .await
                .unwrap_or_else(|error| panic!("{kind:?}: no hello: {error:#}\n{}", session.log()));
            assert_eq!(daemon.hello, Some(KernelLevel::Full), "{kind:?}\n{}", session.log());
            assert!(
                daemon
                    .stream(OutputStream::Startup)
                    .iter()
                    .any(|l| l.contains("ck-startup-output")),
                "{kind:?}: {:?}",
                daemon.streams
            );

            let one = run(&mut daemon, &kind.echo("ck-one")).await;
            assert_eq!(status(&daemon, one), RunStatus::Succeeded, "{kind:?}");
            assert_eq!(lines(&daemon, one), ["ck-one"], "{kind:?}");

            let three = run(&mut daemon, &kind.native_exit(3)).await;
            assert_eq!(status(&daemon, three), RunStatus::Failed(3), "{kind:?}");

            let numbered = run(&mut daemon, &kind.numbered(60)).await;
            let expected: Vec<String> = (1..=60).map(|n| format!("ck-line-{n}")).collect();
            assert_eq!(lines(&daemon, numbered), expected, "{kind:?}: in order, nothing else");

            let target = session.work.join("ck-cd-target");
            std::fs::create_dir_all(&target).expect("a directory");
            let cd = run(&mut daemon, &kind.cd(&target)).await;
            let cwd = daemon.runs[&cd].finished.as_ref().and_then(|f| f.1.clone());
            let Some(EnvPath::Host(cwd)) = cwd else { panic!("{kind:?}: no directory") };
            assert!(cwd.ends_with("ck-cd-target"), "{kind:?}: {}", cwd.display());

            let forged = RunId::new();
            run_as(&mut daemon, forged, &kind.forge_end(forged, "ck-after-forgery")).await;
            assert_eq!(status(&daemon, forged), RunStatus::Succeeded, "{kind:?}");
            assert!(
                lines(&daemon, forged).iter().any(|l| l.contains("ck-after-forgery")),
                "{kind:?}: the run went on after the forged marker: {:?}",
                lines(&daemon, forged)
            );

            let exit = RunId::new();
            daemon.submit(exit, "exit 7").await.expect("submit");
            daemon.until(SLOW, |daemon| daemon.exit.is_some()).await.expect("the kernel exits");
            assert_eq!(daemon.exit, Some(KernelExit::Code(7)), "{kind:?}");
            assert_eq!(status(&daemon, exit), RunStatus::Interrupted, "{kind:?}");
            daemon.until_closed(SLOW).await.expect("the host ends");
        });
        let mut host = session.host;
        assert_eq!(host.wait(SLOW), Some(0), "{kind:?}: the host exits");
    }
}

/// Spec §4.4 item 5, §6.7: an interrupt ends the run's foreground program; the host decides the
/// run was `Interrupted`; the kernel takes the next run.
fn an_interrupt_ends_the_runs_program_and_the_kernel_takes_the_next_run() {
    for shell in shells() {
        let kind = shell.kind;
        let session = Session::new(&shell, "", SLOW);
        runtime().block_on(async {
            let mut daemon = session.daemon().await;
            daemon.until(SLOW, |daemon| daemon.hello.is_some()).await.expect("hello");
            let endless = RunId::new();
            daemon.submit(endless, &kind.endless()).await.expect("submit");
            daemon
                .until(SLOW, |daemon| daemon.runs.get(&endless).is_some_and(|r| r.started))
                .await
                .expect("started");
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let sent = Instant::now();
            daemon.conn.send(&HostCommand::Interrupt(endless)).await.expect("interrupt");
            daemon
                .until(SLOW, |daemon| daemon.runs[&endless].finished.is_some())
                .await
                .unwrap_or_else(|error| panic!("{kind:?}: not interrupted: {error:#}"));
            measure(&format!("interrupt_to_finished_ms_{kind:?}"), sent.elapsed().as_millis());
            assert_eq!(status(&daemon, endless), RunStatus::Interrupted, "{kind:?}");
            let next = run(&mut daemon, &kind.echo("ck-next")).await;
            assert_eq!(lines(&daemon, next), ["ck-next"], "{kind:?}");
            daemon.conn.send(&HostCommand::Kill).await.expect("kill");
            daemon.until(SLOW, |daemon| daemon.exit.is_some()).await.expect("exit");
            daemon.until_closed(SLOW).await.expect("the host ends");
        });
    }
}

/// Spec §4.5 rule 2, §4.7, Scenario G: what a background program prints while no run is in
/// progress is background output, in a burst of its own; no run gets it.
fn background_output_between_runs_is_a_burst_of_its_own() {
    for shell in shells() {
        let kind = shell.kind;
        let session = Session::new(&shell, "", SLOW);
        runtime().block_on(async {
            let mut daemon = session.daemon().await;
            daemon.until(SLOW, |daemon| daemon.hello.is_some()).await.expect("hello");
            let starter = run(&mut daemon, &kind.background_print("ck-background")).await;
            daemon
                .until(Duration::from_secs(30), |daemon| {
                    daemon.background().iter().any(|line| line.contains("ck-background"))
                })
                .await
                .unwrap_or_else(|error| panic!("{kind:?}: no background burst: {error:#}"));
            assert!(!lines(&daemon, starter).iter().any(|l| l.contains("ck-background")));
            let next = run(&mut daemon, &kind.echo("ck-next")).await;
            assert_eq!(lines(&daemon, next), ["ck-next"], "{kind:?}");
            daemon.conn.send(&HostCommand::Kill).await.expect("kill");
            daemon.until(SLOW, |daemon| daemon.exit.is_some()).await.expect("exit");
            daemon.until_closed(SLOW).await.expect("the host ends");
        });
    }
}

/// Spec §4.2: a startup file that waits for input keeps the kernel from saying hello; after
/// the hello timeout the session continues at Raw level (`kernel_hello` says so), the daemon
/// names the one live run, and the user answers in it. PowerShell then gives the terminal back
/// to its own line editor (its kernel finds the channel closed) and works as an ordinary shell
/// in the live run. bash and zsh end instead (known gap: their kernels end the shell when the
/// channel ends).
fn a_kernel_without_hello_in_time_continues_at_raw_level() {
    for shell in shells() {
        let kind = shell.kind;
        let startup = if kind.powershell() {
            "Write-Output 'ck-waiting'\n$null = [Console]::ReadLine()\n"
        } else {
            "echo ck-waiting\nread -r ck_answer\n"
        };
        let session = Session::new(&shell, startup, Duration::from_secs(4));
        runtime().block_on(async {
            let mut daemon = session.daemon().await;
            daemon
                .until(SLOW, |daemon| daemon.hello.is_some())
                .await
                .unwrap_or_else(|error| panic!("{kind:?}: no hello: {error:#}\n{}", session.log()));
            assert_eq!(daemon.hello, Some(KernelLevel::Raw), "{kind:?}\n{}", session.log());
            let live = RunId::new();
            daemon.submit(live, "").await.expect("name the live run");
            daemon
                .until(SLOW, |daemon| daemon.runs.get(&live).is_some_and(|r| r.started))
                .await
                .expect("the live run starts");
            daemon
                .until(SLOW, |daemon| daemon.conn.link().input_credit() > 0)
                .await
                .expect("credit");
            daemon.conn.send(&HostCommand::WatchScreen { run: live, watch: true }).await.unwrap();
            let shown = |daemon: &Daemon, text: &str| {
                daemon
                    .screens
                    .iter()
                    .flat_map(|u| &u.rows)
                    .any(|(_, r)| r.text.text().contains(text))
                    || daemon.stream(OutputStream::Run(live)).iter().any(|l| l.contains(text))
                    || daemon.stream(OutputStream::Startup).iter().any(|l| l.contains(text))
            };
            daemon
                .until(SLOW, |daemon| shown(daemon, "ck-waiting"))
                .await
                .expect("what the shell waits for is shown");
            daemon.conn.input(live, InputEvent::Text("\r".into())).await.expect("answer");
            if kind.powershell() {
                // PowerShell reads the terminal itself now.
                tokio::time::sleep(Duration::from_secs(2)).await;
                let command = format!("{}\r", kind.echo("ck-raw-works"));
                daemon.conn.input(live, InputEvent::Text(command)).await.expect("type");
                daemon
                    .until(SLOW, |daemon| {
                        daemon.screens.iter().flat_map(|u| &u.rows).any(|(_, r)| {
                            let text = r.text.text();
                            text.contains("ck-raw-works") && !text.contains("Write-Output")
                        }) || daemon
                            .stream(OutputStream::Run(live))
                            .iter()
                            .any(|l| l.trim() == "ck-raw-works")
                    })
                    .await
                    .unwrap_or_else(|error| {
                        panic!("{kind:?}: no output: {error:#}\n{}", session.log())
                    });
                daemon.conn.input(live, InputEvent::Text("exit 5\r".into())).await.expect("type");
                daemon.until(SLOW, |daemon| daemon.exit.is_some()).await.expect("exit");
                assert_eq!(daemon.exit, Some(KernelExit::Code(5)), "{kind:?}");
            } else {
                daemon.until(SLOW, |daemon| daemon.exit.is_some()).await.expect("the shell ends");
            }
            assert!(daemon.runs[&live].finished.is_none(), "a Raw run ends with the kernel");
            daemon.until_closed(SLOW).await.expect("the host ends");
        });
    }
}
