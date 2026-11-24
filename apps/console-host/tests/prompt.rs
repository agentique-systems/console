//! Prompt-level kernels through the real session host (spec §4.2, §4.5, §4.9, §3.4; ADR-102):
//! cmd.exe, Git Bash, and PowerShell 7 from its Prompt-level plan on Windows, driven by the
//! test daemon. The host types each run at the shell's prompt and finds its boundaries from the
//! prompt markers.
//!
//! For each shell: start-up output, `kernel_hello` at Prompt level, runs with their output and
//! nothing of the prompts and echoes, the exit status (Git Bash, PowerShell) or `Unknown`
//! (cmd), `cd` that persists and the directory after it, multi-line text (a block the shell
//! continues, too), UTF-8, a file with prompt markers in it (no boundary), a program that reads
//! after a forged prompt (it gets nothing typed), an interrupt of `ping -t localhost` with the
//! shell's state intact, background output (Scenario G in Git Bash), and what becomes of text
//! typed into a program that reads none. Windows only; a shell that is not installed prints
//! `SKIP`.
//!
//! Sessions are hermetic (a temporary home in the launch spec's environment overrides). Every
//! host is a child of the test, killed on drop. The binary has its own `main` (`harness =
//! false`, see `common`).

mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers, NamedKey};
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec};
use console_domain::run::RunStatus;
use console_protocol::host::{HostCommand, HostEvent, OutputStream};

macro_rules! tests {
    ($($scenario:ident),* $(,)?) => {
        mod cmd { $(pub fn $scenario() { super::$scenario(super::Kind::Cmd) })* }
        mod git_bash { $(pub fn $scenario() { super::$scenario(super::Kind::GitBash) })* }
        mod pwsh { $(pub fn $scenario() { super::$scenario(super::Kind::Pwsh) })* }
        const TESTS: &[Test] = &[
            $(
                (concat!("cmd::", stringify!($scenario)), cmd::$scenario),
                (concat!("git_bash::", stringify!($scenario)), git_bash::$scenario),
                (concat!("pwsh::", stringify!($scenario)), pwsh::$scenario),
            )*
        ];
    };
}

tests!(
    runs_are_typed_at_the_prompt_and_end_at_the_next_one,
    an_interrupt_ends_the_program_and_the_shell_keeps_its_state,
    background_output_and_type_ahead,
    a_program_that_reads_after_a_forged_prompt_gets_nothing_typed,
    forged_start_up_prompts_teach_nothing,
);

fn main() {
    let mut tests = TESTS.to_vec();
    tests.push((
        "fish_runs_at_prompt_level_through_the_host",
        fish_runs_at_prompt_level_through_the_host,
    ));
    tests.push((
        "a_fish_run_ends_promptly_with_fish_s_own_prompt",
        a_fish_run_ends_promptly_with_fish_s_own_prompt,
    ));
    tests.push((
        "fish_shows_its_prompt_after_a_fallback_to_raw_level",
        fish_shows_its_prompt_after_a_fallback_to_raw_level,
    ));
    common::main(&tests, |_| None);
}

/// fish from its Prompt-level plan through the real host (spec §4.2, K.md "M3-05"): the first
/// prompt counts (`kernel_hello` at Prompt level with the directory), runs are typed at the
/// prompt and end at the next one with exactly their output (no prompt, no echo of the typed
/// line), the status of `$status` (0, 1, a program's 3), `cd` reported, two lines as one paste,
/// and `exit` ends the session. The prompt fish draws is the markers alone: a visible prompt
/// makes fish move its cursor back over the line after the input marker (a carriage return),
/// which the host would take for text after the prompt. POSIX, where fish is installed; else
/// `SKIP`.
fn fish_runs_at_prompt_level_through_the_host() {
    if std::env::consts::OS == "windows" {
        println!("SKIP: fish runs at Prompt level on POSIX hosts");
        return;
    }
    let Some(fish) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("fish"))
        .find(|path| path.is_file())
    else {
        println!("SKIP: fish is not installed on this machine");
        return;
    };
    let dir = private_dir();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(home.join(".config/fish/functions")).expect("home");
    std::fs::create_dir_all(work.join("ck-cd-target")).expect("work directory");
    std::fs::write(home.join(".config/fish/config.fish"), "echo ck-startup-output\n")
        .expect("config");
    std::fs::write(
        home.join(".config/fish/functions/fish_prompt.fish"),
        "function fish_prompt\n    echo -n 'ck-prompt> '\nend\n",
    )
    .expect("prompt");
    let channel = unique_channel("fish");
    let kernel_session = KernelSessionId::new();
    let more: Vec<OsString> = vec![
        "--integration-dir".into(),
        dir.path().join("integration").into_os_string(),
        "--hello-timeout-ms".into(),
        "10000".into(),
    ];
    let log = dir.path().join("host.log");
    let _host =
        start_host_child_with(&dir.path().join("hosts"), &channel, kernel_session, &log, &more);
    let home_text = home.display().to_string();
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: fish.display().to_string(),
        args: Vec::new(),
        cwd: Some(EnvPath::Host(work.clone())),
        env_overrides: vec![
            ("HOME".into(), home_text.clone()),
            ("XDG_CONFIG_HOME".into(), format!("{home_text}/.config")),
            ("XDG_DATA_HOME".into(), format!("{home_text}/.local/share")),
        ],
        level: KernelLevel::Prompt,
    };
    let host_log = || std::fs::read_to_string(&log).unwrap_or_default();
    runtime().block_on(async {
        let identity = common::identity(&channel);
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new())
            .await
            .expect("the daemon connects");
        daemon.launch_level(launch).await.expect("launch");
        if let Err(error) = daemon.until(SLOW, |daemon| daemon.hello.is_some()).await {
            panic!("no kernel_hello: {error:#}\nhost log:\n{}", host_log());
        }
        assert_eq!(daemon.hello, Some(KernelLevel::Prompt), "host log:\n{}", host_log());
        let startup = daemon.stream(OutputStream::Startup);
        assert!(startup.iter().any(|l| l.contains("ck-startup-output")), "{startup:?}");
        let one = fish_run(&mut daemon, "echo ck-one", &log).await;
        assert_eq!(status(&daemon, one), RunStatus::Succeeded);
        assert_eq!(lines(&daemon, one), ["ck-one"]);
        let failed = fish_run(&mut daemon, "false", &log).await;
        assert_eq!(status(&daemon, failed), RunStatus::Failed(1));
        let three = fish_run(&mut daemon, "sh -c 'exit 3'", &log).await;
        assert_eq!(status(&daemon, three), RunStatus::Failed(3));
        let cd = fish_run(&mut daemon, "cd ck-cd-target", &log).await;
        let cwd = directory(&daemon, cd).expect("a directory");
        assert!(cwd.ends_with("ck-cd-target"), "{}", cwd.display());
        let two = fish_run(&mut daemon, "echo ck-a\necho ck-b", &log).await;
        assert_eq!(lines(&daemon, two), ["ck-a", "ck-b"]);
        assert_eq!(status(&daemon, two), RunStatus::Succeeded);
        for line in everywhere(&daemon) {
            assert!(
                !line.contains("echo ck-one") && !line.contains("ck-prompt>"),
                "no echo and no prompt: {line:?}"
            );
        }
        let exit = RunId::new();
        daemon.submit(exit, "exit 7").await.expect("submit");
        if let Err(error) = daemon.until(SLOW, |daemon| daemon.exit.is_some()).await {
            panic!("fish did not exit: {error:#}\nhost log:\n{}", host_log());
        }
        assert_eq!(daemon.exit, Some(KernelExit::Code(7)));
    });
}

/// fish with nothing configured (its own default prompt, as a new user has it), each run
/// submitted at a prompt that has been quiet for a while, as a person types (and as M-05 end to
/// end measures, `benchmarks/tests/m05e2e.rs`), to a daemon that acknowledges nothing and
/// returns no credit meanwhile (as `consoled` until its next flush, up to a second): the run
/// ends promptly after its output, not when the daemon next writes. POSIX, where fish is
/// installed; else `SKIP`.
fn a_fish_run_ends_promptly_with_fish_s_own_prompt() {
    if std::env::consts::OS == "windows" {
        println!("SKIP: fish runs at Prompt level on POSIX hosts");
        return;
    }
    let Some(fish) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("fish"))
        .find(|path| path.is_file())
    else {
        println!("SKIP: fish is not installed on this machine");
        return;
    };
    let dir = private_dir();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&work).expect("work directory");
    let channel = unique_channel("fishend");
    let kernel_session = KernelSessionId::new();
    let more: Vec<OsString> = vec![
        "--integration-dir".into(),
        dir.path().join("integration").into_os_string(),
        "--hello-timeout-ms".into(),
        "10000".into(),
    ];
    let log = dir.path().join("host.log");
    let _host =
        start_host_child_with(&dir.path().join("hosts"), &channel, kernel_session, &log, &more);
    let home_text = home.display().to_string();
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: fish.display().to_string(),
        args: Vec::new(),
        cwd: Some(EnvPath::Host(work.clone())),
        env_overrides: vec![
            ("HOME".into(), home_text.clone()),
            ("XDG_CONFIG_HOME".into(), format!("{home_text}/.config")),
            ("XDG_DATA_HOME".into(), format!("{home_text}/.local/share")),
        ],
        level: KernelLevel::Prompt,
    };
    let host_log = || std::fs::read_to_string(&log).unwrap_or_default();
    runtime().block_on(async {
        let identity = common::identity(&channel);
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new())
            .await
            .expect("the daemon connects");
        daemon.launch_level(launch).await.expect("launch");
        if let Err(error) = daemon.until(SLOW, |daemon| daemon.hello.is_some()).await {
            panic!("no kernel_hello: {error:#}\nhost log:\n{}", host_log());
        }
        daemon.hold_acks = true;
        daemon.hold_credit = true;
        let mut took = Vec::new();
        for n in 0..6 {
            // Quiet at its prompt for longer than the host waits before it types.
            tokio::time::sleep(Duration::from_millis(400)).await;
            let started = Instant::now();
            let run = fish_run(&mut daemon, &format!("echo ck-{n}"), &log).await;
            took.push(started.elapsed());
            assert_eq!(status(&daemon, run), RunStatus::Succeeded, "host log:\n{}", host_log());
            assert_eq!(lines(&daemon, run), [format!("ck-{n}")]);
        }
        println!("fish with its own prompt: submit to the run's end {took:?}");
        took.sort();
        let median = took[took.len() / 2];
        // The timers it waited for before: the daemon's flush (1 s), the prompt's draw limit (2 s).
        assert!(
            median < Duration::from_millis(200),
            "a fish run took {median:?} from submit to its end (median); host log:\n{}",
            host_log()
        );
    });
}

/// fish's prompt shows once its session fell back to Raw level (spec §4.2, host.md "Fallback to
/// Raw level"): the first prompt does not come in time (the user's configuration asks a question
/// first), the session continues at Raw level as the launch's fallback run, and from then on the
/// terminal shows fish's own prompt where the user types, with what the typed commands print.
/// POSIX, where fish is installed; else `SKIP`.
fn fish_shows_its_prompt_after_a_fallback_to_raw_level() {
    if std::env::consts::OS == "windows" {
        println!("SKIP: fish runs at Prompt level on POSIX hosts");
        return;
    }
    let Some(fish) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("fish"))
        .find(|path| path.is_file())
    else {
        println!("SKIP: fish is not installed on this machine");
        return;
    };
    let dir = private_dir();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(home.join(".config/fish/functions")).expect("home");
    std::fs::create_dir_all(&work).expect("work directory");
    std::fs::write(home.join(".config/fish/config.fish"), "read -P 'ck-waiting ' ck_answer\n")
        .expect("config");
    std::fs::write(
        home.join(".config/fish/functions/fish_prompt.fish"),
        "function fish_prompt\n    echo -n 'ck-prompt> '\nend\n",
    )
    .expect("prompt");
    let channel = unique_channel("fishraw");
    let kernel_session = KernelSessionId::new();
    let more: Vec<OsString> = vec![
        "--integration-dir".into(),
        dir.path().join("integration").into_os_string(),
        "--hello-timeout-ms".into(),
        "3000".into(),
    ];
    let log = dir.path().join("host.log");
    let _host =
        start_host_child_with(&dir.path().join("hosts"), &channel, kernel_session, &log, &more);
    let home_text = home.display().to_string();
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: fish.display().to_string(),
        args: Vec::new(),
        cwd: Some(EnvPath::Host(work)),
        env_overrides: vec![
            ("HOME".into(), home_text.clone()),
            ("XDG_CONFIG_HOME".into(), format!("{home_text}/.config")),
            ("XDG_DATA_HOME".into(), format!("{home_text}/.local/share")),
        ],
        level: KernelLevel::Prompt,
    };
    let host_log = || std::fs::read_to_string(&log).unwrap_or_default();
    let shown = |daemon: &Daemon, run: RunId, text: &str| {
        daemon.screens.iter().flat_map(|u| &u.rows).any(|(_, r)| r.text.text().contains(text))
            || daemon.stream(OutputStream::Run(run)).iter().any(|l| l.contains(text))
    };
    runtime().block_on(async {
        let identity = common::identity(&channel);
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new())
            .await
            .expect("the daemon connects");
        daemon.launch_level(launch).await.expect("launch");
        if let Err(error) = daemon.until(SLOW, |daemon| daemon.hello.is_some()).await {
            panic!("no kernel_hello: {error:#}\nhost log:\n{}", host_log());
        }
        assert_eq!(daemon.hello, Some(KernelLevel::Raw), "host log:\n{}", host_log());
        let live = daemon.fallback.expect("a fallback run");
        let ready = |d: &Daemon| {
            d.runs.get(&live).is_some_and(|r| r.started) && d.conn.link().input_credit() > 0
        };
        daemon.until(SLOW, ready).await.expect("the fallback run starts");
        daemon.conn.send(&HostCommand::WatchScreen { run: live, watch: true }).await.unwrap();
        daemon.until(SLOW, |d| shown(d, live, "ck-waiting")).await.expect("the question");
        // Enter answers: fish's `read` takes a pasted line break as part of the line.
        let enter = KeyEvent {
            key: Key::Named(NamedKey::Enter),
            action: KeyAction::Press,
            modifiers: Modifiers::empty(),
            text: String::new(),
            physical: None,
            shifted: None,
            windows_vk: None,
        };
        daemon.conn.input(live, InputEvent::Key(enter)).await.expect("answer");
        if let Err(error) = daemon.until(SLOW, |d| shown(d, live, "ck-prompt>")).await {
            panic!("fish's prompt is not shown: {error:#}\nhost log:\n{}", host_log());
        }
        // One line, so that nothing is typed before fish has drawn its next prompt.
        type_line(&mut daemon, live, "echo ck-raw-works; exit 5").await;
        // The prompt with the typed command on its row, the command's output on a row of its
        // own, and fish's end.
        let ran = |d: &Daemon| {
            let rows = d.screens.iter().flat_map(|u| &u.rows).map(|(_, r)| r.text.text());
            let lines = d.stream(OutputStream::Run(live));
            let output =
                rows.chain(lines.iter().map(String::as_str)).any(|t| t.trim() == "ck-raw-works");
            output && shown(d, live, "ck-prompt> echo ck-raw-works")
        };
        if let Err(error) = daemon.until(SLOW, ran).await {
            panic!("the typed command at the prompt: {error:#}\nhost log:\n{}", host_log());
        }
        if let Err(error) = daemon.until(SLOW, |daemon| daemon.exit.is_some()).await {
            panic!("fish exits: {error:#}\nhost log:\n{}", host_log());
        }
        assert_eq!(daemon.exit, Some(KernelExit::Code(5)));
    });
}

/// Submits `text` and waits for the run's end, failing with the host's log (`log`).
async fn fish_run(daemon: &mut Daemon, text: &str, log: &Path) -> RunId {
    let run = RunId::new();
    daemon.submit(run, text).await.expect("submit");
    if let Err(error) =
        daemon.until(SLOW, |d| d.runs.get(&run).is_some_and(|r| r.finished.is_some())).await
    {
        let log = std::fs::read_to_string(log).unwrap_or_default();
        panic!("the run {text:?} did not finish: {error:#}\nhost log:\n{log}");
    }
    run
}
/// Bound for a shell to start and for anything that waits for one.
const SLOW: Duration = Duration::from_secs(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cmd,
    GitBash,
    /// PowerShell 7 launched at Prompt level (its kernel marks the prompt without a channel).
    Pwsh,
}

impl Kind {
    /// The program and the arguments its profile starts it with (`console_platform::profiles`):
    /// cmd without AutoRun, Git Bash as a login shell, PowerShell as it is.
    fn program(self) -> Option<(PathBuf, Vec<String>)> {
        if std::env::consts::OS != "windows" {
            println!("SKIP: {self:?} is a Windows shell");
            return None;
        }
        let (program, args) = match self {
            Kind::Cmd => {
                let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
                (Path::new(&root).join("System32\\cmd.exe"), vec!["/d".to_owned()])
            }
            Kind::GitBash => (
                PathBuf::from("C:\\Program Files\\Git\\bin\\bash.exe"),
                vec!["--login".to_owned(), "-i".to_owned()],
            ),
            Kind::Pwsh => (PathBuf::from("C:\\Program Files\\PowerShell\\7\\pwsh.exe"), Vec::new()),
        };
        if !program.is_file() {
            println!("SKIP: {self:?} is not installed on this machine");
            return None;
        }
        Some((program, args))
    }

    fn echo(self, text: &str) -> String {
        match self {
            Kind::Cmd => format!("echo {text}"),
            Kind::GitBash => format!("echo '{text}'"),
            Kind::Pwsh => format!("Write-Output '{text}'"),
        }
    }

    /// Changes to `dir` (an absolute Windows path).
    fn cd(self, dir: &Path) -> String {
        let text = dir.display().to_string();
        match self {
            Kind::Cmd => format!("cd /d \"{text}\""),
            Kind::GitBash => format!("cd \"$(cygpath -u '{text}')\""),
            Kind::Pwsh => format!("Set-Location -LiteralPath '{text}'"),
        }
    }

    /// Prints the working directory.
    fn pwd(self) -> &'static str {
        match self {
            Kind::Cmd => "cd",
            Kind::GitBash => "pwd -W",
            Kind::Pwsh => "(Get-Location).Path",
        }
    }

    /// Prints a file's bytes.
    fn print_file(self, file: &Path) -> String {
        match self {
            Kind::Cmd => format!("type \"{}\"", file.display()),
            Kind::GitBash => format!("cat \"$(cygpath -u '{}')\"", file.display()),
            Kind::Pwsh => format!("cmd.exe /d /c type \"{}\"", file.display()),
        }
    }

    /// Prints a file's bytes, then reads a line from the terminal and prints it (cmd: a batch
    /// file in `dir` that does so, as one line would expand `%ckans%` before it is set).
    fn print_then_read(self, file: &Path, dir: &Path) -> String {
        let print = self.print_file(file);
        match self {
            Kind::Cmd => {
                let batch = dir.join("ck-read.cmd");
                let text = format!(
                    "@echo off\r\n{print}\r\nset /p ckans=ck-question \r\necho ck-answer=%ckans%\r\n"
                );
                std::fs::write(&batch, text).expect("batch file");
                format!("\"{}\"", batch.display())
            }
            Kind::GitBash => format!("{print}; read -r ckans; echo \"ck-answer=$ckans\""),
            Kind::Pwsh => {
                format!(
                    "{print}; $ckans = [Console]::ReadLine(); Write-Output \"ck-answer=$ckans\""
                )
            }
        }
    }

    /// Sets the shell variable `ckvar` to `value`, and prints it.
    fn set_var(self, value: &str) -> String {
        match self {
            Kind::Cmd => format!("set CKVAR={value}"),
            Kind::GitBash => format!("ckvar={value}"),
            Kind::Pwsh => format!("$ckvar = '{value}'"),
        }
    }

    fn print_var(self) -> String {
        match self {
            Kind::Cmd => "echo ckvar=%CKVAR%".into(),
            Kind::GitBash => "echo \"ckvar=$ckvar\"".into(),
            Kind::Pwsh => "Write-Output \"ckvar=$ckvar\"".into(),
        }
    }

    /// The status a successful run reports: cmd cannot say (spec §3.4).
    fn ok(self) -> RunStatus {
        match self {
            Kind::Cmd => RunStatus::Unknown,
            Kind::GitBash | Kind::Pwsh => RunStatus::Succeeded,
        }
    }

    /// A program that waits about `seconds` and reads no input.
    fn wait(self, seconds: u32) -> String {
        let null = match self {
            Kind::Cmd => "nul",
            Kind::GitBash => "/dev/null",
            Kind::Pwsh => "$null",
        };
        format!("ping -n {} 127.0.0.1 > {null}", seconds + 1)
    }

    /// A block the shell continues over three lines, printing `ck-y`, or `None` (Git Bash
    /// takes the text as one paste).
    fn block(self, dir: &Path) -> Option<String> {
        match self {
            Kind::Cmd => Some(format!("if exist \"{}\" (\necho ck-y\n)", dir.display())),
            Kind::Pwsh => Some("if ($true) {\nWrite-Output 'ck-y'\n}".into()),
            Kind::GitBash => None,
        }
    }
}

/// A progress line with the time since the test started.
fn note(kind: Kind, what: &str) {
    use std::io::Write as _;
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let since = START.get_or_init(Instant::now).elapsed();
    println!("[{:7.2}s] {kind:?}: {what}", since.as_secs_f64());
    let _ = std::io::stdout().flush();
}

/// One hermetic session: its directories, its host, and the test daemon's connection.
struct Session {
    kind: Kind,
    program: PathBuf,
    args: Vec<String>,
    dir: tempfile::TempDir,
    work: PathBuf,
    channel: console_protocol::Channel,
    kernel_session: KernelSessionId,
    _host: ChildGuard,
}

impl Session {
    fn new(kind: Kind) -> Option<Session> {
        Session::with(kind, SLOW, "echo ck-startup-output\n")
    }

    /// A session whose shell's start-up file (Git Bash: `.bash_profile`; PowerShell: its
    /// profile) holds `startup`, and whose host waits `hello_timeout` for the first prompt.
    fn with(kind: Kind, hello_timeout: Duration, startup: &str) -> Option<Session> {
        let (program, args) = kind.program()?;
        let dir = private_dir();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        for sub in ["AppData\\Roaming", "AppData\\Local", "Documents\\PowerShell"] {
            std::fs::create_dir_all(home.join(sub)).expect("home layout");
        }
        std::fs::create_dir_all(&work).expect("work directory");
        let file = match kind {
            Kind::Pwsh => home.join("Documents\\PowerShell\\Microsoft.PowerShell_profile.ps1"),
            Kind::Cmd | Kind::GitBash => home.join(".bash_profile"),
        };
        std::fs::write(file, startup).expect("start-up file");
        let channel = unique_channel("prompt");
        let kernel_session = KernelSessionId::new();
        let more: Vec<OsString> = vec![
            "--integration-dir".into(),
            dir.path().join("integration").into_os_string(),
            "--hello-timeout-ms".into(),
            hello_timeout.as_millis().to_string().into(),
        ];
        let host = start_host_child_with(
            &dir.path().join("hosts"),
            &channel,
            kernel_session,
            &dir.path().join("host.log"),
            &more,
        );
        Some(Session { kind, program, args, dir, work, channel, kernel_session, _host: host })
    }

    fn launch(&self) -> LaunchSpec {
        let home = self.dir.path().join("home").display().to_string();
        let overrides: Vec<(String, String)> = vec![
            ("HOME".into(), home.clone()),
            ("USERPROFILE".into(), home.clone()),
            ("APPDATA".into(), format!("{home}\\AppData\\Roaming")),
            ("LOCALAPPDATA".into(), format!("{home}\\AppData\\Local")),
            ("HISTFILE".into(), format!("{home}\\.ck_history")),
            // Git Bash's login profile stays in the directory it was started in.
            ("CHERE_INVOKING".into(), "1".into()),
        ];
        LaunchSpec {
            env: ExecEnv::Host,
            program: self.program.display().to_string(),
            args: self.args.clone(),
            cwd: Some(EnvPath::Host(self.work.clone())),
            env_overrides: overrides,
            level: KernelLevel::Prompt,
        }
    }

    /// Connects, launches, and waits for `kernel_hello` at Prompt level.
    async fn daemon(&self) -> Daemon {
        let daemon = self.launched().await;
        assert_eq!(daemon.hello, Some(KernelLevel::Prompt), "{:?}\n{}", self.kind, self.log());
        daemon
    }

    /// Connects, launches, and waits for `kernel_hello`, at any level.
    async fn launched(&self) -> Daemon {
        let identity = common::identity(&self.channel);
        let mut daemon = Daemon::connect(self.kernel_session, &identity, 0, Vec::new())
            .await
            .expect("the daemon connects");
        daemon.launch_level(self.launch()).await.expect("launch");
        wait(self, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        daemon
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("host.log")).unwrap_or_default()
    }
}

async fn wait(session: &Session, daemon: &mut Daemon, what: &str, done: impl Fn(&Daemon) -> bool) {
    note(session.kind, &format!("waiting: {what}"));
    if let Err(error) = daemon.until(SLOW, done).await {
        panic!("{:?}: {what}: {error:#}\nhost log:\n{}", session.kind, session.log());
    }
}

async fn run_text(session: &Session, daemon: &mut Daemon, text: &str) -> RunId {
    let run = RunId::new();
    daemon.submit(run, text).await.expect("submit");
    wait(session, daemon, &format!("the run {text:?} finishes"), |daemon| {
        daemon.runs.get(&run).is_some_and(|r| r.finished.is_some())
    })
    .await;
    run
}

fn status(daemon: &Daemon, run: RunId) -> RunStatus {
    daemon.runs[&run].finished.as_ref().expect("finished").0
}

fn lines(daemon: &Daemon, run: RunId) -> Vec<String> {
    daemon
        .stream(OutputStream::Run(run))
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn directory(daemon: &Daemon, run: RunId) -> Option<PathBuf> {
    match daemon.runs[&run].finished.as_ref().and_then(|f| f.1.clone()) {
        Some(EnvPath::Host(path)) => Some(path),
        _ => None,
    }
}

/// Every line of every stream.
fn everywhere(daemon: &Daemon) -> Vec<String> {
    daemon.streams.values().flatten().cloned().chain(daemon.lines.iter().cloned()).collect()
}

/// Spec §4.2, §4.4 item 7, §4.5, §3.4, §5.8 item 4: start-up output before the first prompt;
/// runs typed at the prompt with exactly their output (no prompt, no echo of the typed line);
/// the status (`Unknown` for cmd); `cd` persists and the run reports the directory; multi-line
/// text runs as typed, a block the shell continues (`More?`, `>>`) too; a line bash cannot
/// parse ends `Unknown` with its error as output; UTF-8 in and out; a file with prompt markers
/// in it is output like any other, and its directory is not the session's (spec §4.9: only the
/// shell's own prompt is a boundary).
fn runs_are_typed_at_the_prompt_and_end_at_the_next_one(kind: Kind) {
    let Some(session) = Session::new(kind) else { return };
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        if kind == Kind::GitBash {
            let startup = daemon.stream(OutputStream::Startup);
            assert!(startup.iter().any(|l| l.contains("ck-startup-output")), "{startup:?}");
        }

        let one = run_text(&session, &mut daemon, &kind.echo("ck-one")).await;
        assert_eq!(status(&daemon, one), kind.ok());
        expect_lines(&session, &daemon, one, &["ck-one"]);
        match kind {
            Kind::GitBash => {
                let failed = run_text(&session, &mut daemon, "false").await;
                assert_eq!(status(&daemon, failed), RunStatus::Failed(1));
                let three = run_text(&session, &mut daemon, "cmd //d //c exit 3").await;
                assert_eq!(status(&daemon, three), RunStatus::Failed(3));
                // No execute marker: the line never ran.
                let parse = run_text(&session, &mut daemon, "if then").await;
                assert_eq!(status(&daemon, parse), RunStatus::Unknown);
                let error = lines(&daemon, parse);
                assert!(error.iter().any(|l| l.contains("syntax error")), "{error:?}");
                assert!(!error.iter().any(|l| l.trim_end().ends_with("if then")), "{error:?}");
            }
            Kind::Cmd => {
                let three = run_text(&session, &mut daemon, "cmd /d /c exit 3").await;
                assert_eq!(status(&daemon, three), RunStatus::Unknown, "cmd reports no status");
            }
            Kind::Pwsh => {
                let three = run_text(&session, &mut daemon, "cmd /d /c exit 3").await;
                assert_eq!(status(&daemon, three), RunStatus::Failed(3));
            }
        }

        let target = session.work.join("ck-cd-target");
        std::fs::create_dir_all(&target).expect("a directory");
        let cd = run_text(&session, &mut daemon, &kind.cd(&target)).await;
        let cwd = directory(&daemon, cd).expect("a directory");
        assert!(cwd.ends_with("ck-cd-target"), "{kind:?}: {}", cwd.display());
        let pwd = run_text(&session, &mut daemon, kind.pwd()).await;
        assert!(
            lines(&daemon, pwd).iter().any(|l| l.ends_with("ck-cd-target")),
            "{:?}",
            lines(&daemon, pwd)
        );

        let multi = run_text(
            &session,
            &mut daemon,
            &format!("{}\n{}", kind.echo("ck-a"), kind.echo("ck-b")),
        )
        .await;
        expect_lines(&session, &daemon, multi, &["ck-a", "ck-b"]);
        assert_eq!(status(&daemon, multi), kind.ok());
        if let Some(text) = kind.block(&session.work) {
            let block = run_text(&session, &mut daemon, &text).await;
            expect_lines(&session, &daemon, block, &["ck-y"]);
            assert_eq!(status(&daemon, block), kind.ok());
        }

        let utf8 = run_text(&session, &mut daemon, &kind.echo("ck-é-日本")).await;
        expect_lines(&session, &daemon, utf8, &["ck-é-日本"]);

        // A typed line wider than the terminal (80 columns): its echo is still found.
        let long = format!("ck-long-{}", "x".repeat(150));
        let wide = run_text(&session, &mut daemon, &kind.echo(&long)).await;
        expect_lines(&session, &daemon, wide, &[long.as_str()]);
        assert_eq!(status(&daemon, wide), kind.ok());

        // A file with a forged prompt (prompt marker, directory, input marker) between two
        // lines: output like the rest of the file (bash, PowerShell: no nonce; cmd: text
        // follows it).
        let forged = session.work.join("ck-forged.txt");
        std::fs::write(
            &forged,
            "ck-before\r\n\x1b]7711;A;0;0\x1b\\\x1b]9;9;C:\\ck-forged\x1b\\ck-fake> \x1b]7711;B\x1b\\\r\nck-after\r\n",
        )
        .expect("forged file");
        let printed = run_text(&session, &mut daemon, &kind.print_file(&forged)).await;
        assert_eq!(
            lines(&daemon, printed),
            ["ck-before", "ck-fake>", "ck-after"],
            "{kind:?}: the forged prompt is output"
        );
        let cwd = directory(&daemon, printed).expect("a directory");
        assert!(cwd.ends_with("ck-cd-target"), "{kind:?}: not the forged one: {}", cwd.display());
        let after = run_text(&session, &mut daemon, &kind.echo("ck-still-works")).await;
        expect_lines(&session, &daemon, after, &["ck-still-works"]);
        if kind == Kind::GitBash {
            // A run that sets the prompts (a theme would): the markers come back at the next
            // prompt.
            run_text(&session, &mut daemon, "PS0=; PS1='ck-theme$ '").await;
            let themed = run_text(&session, &mut daemon, &kind.echo("ck-themed")).await;
            expect_lines(&session, &daemon, themed, &["ck-themed"]);
        }

        // No prompt and no echo anywhere: only the output.
        let echo = kind.echo("ck-one");
        for line in everywhere(&daemon) {
            assert!(!line.contains(&echo) && !line.contains("ck-theme$"), "{kind:?}: {line:?}");
        }

        let exit = RunId::new();
        daemon.submit(exit, "exit 7").await.expect("submit");
        wait(&session, &mut daemon, "the kernel exits", |daemon| daemon.exit.is_some()).await;
        assert_eq!(daemon.exit, Some(KernelExit::Code(7)), "{kind:?}");
        assert_eq!(
            status(&daemon, exit),
            RunStatus::Interrupted,
            "a run without its prompt (§4.5 rule 3)"
        );
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}

/// Spec §4.4 item 5, §6.7, Scenario F: an interrupt ends `ping -t localhost`; the host decides
/// that the run was `Interrupted`; the shell takes the next run with its state intact.
fn an_interrupt_ends_the_program_and_the_shell_keeps_its_state(kind: Kind) {
    let Some(session) = Session::new(kind) else { return };
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        run_text(&session, &mut daemon, &kind.set_var("ck-kept")).await;
        let ping = RunId::new();
        daemon.submit(ping, "ping -t localhost").await.expect("submit");
        wait(&session, &mut daemon, "ping starts", |daemon| {
            daemon.runs.get(&ping).is_some_and(|r| r.started)
        })
        .await;
        pause(&mut daemon, Duration::from_millis(2000)).await;
        let sent = Instant::now();
        daemon.conn.send(&HostCommand::Interrupt(ping)).await.expect("interrupt");
        wait(&session, &mut daemon, "the interrupted run ends", |daemon| {
            daemon.runs[&ping].finished.is_some()
        })
        .await;
        measure(&format!("interrupt_to_finished_ms_{kind:?}"), sent.elapsed().as_millis());
        assert_eq!(status(&daemon, ping), RunStatus::Interrupted, "{kind:?}");
        let var = run_text(&session, &mut daemon, &kind.print_var()).await;
        assert_eq!(lines(&daemon, var), ["ckvar=ck-kept"], "{kind:?}: state intact");

        // Review round 3: Ctrl+C typed into the run as a key ends it `Interrupted` too.
        let keyed = RunId::new();
        daemon.submit(keyed, "ping -t localhost").await.expect("submit");
        wait(&session, &mut daemon, "ping starts again", |daemon| {
            daemon.runs.get(&keyed).is_some_and(|r| r.started)
        })
        .await;
        wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
        pause(&mut daemon, Duration::from_millis(2000)).await;
        let ctrl_c = KeyEvent {
            key: Key::Char('c'),
            action: KeyAction::Press,
            modifiers: Modifiers::CTRL_LEFT,
            text: String::new(),
            physical: None,
            shifted: None,
            windows_vk: None,
        };
        daemon.conn.input(keyed, InputEvent::Key(ctrl_c)).await.expect("Ctrl+C");
        wait(&session, &mut daemon, "the run ends after Ctrl+C", |daemon| {
            daemon.runs[&keyed].finished.is_some()
        })
        .await;
        assert_eq!(status(&daemon, keyed), RunStatus::Interrupted, "{kind:?}: Ctrl+C typed");
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}

/// The run's output lines are `expected`; otherwise the evidence and the host log.
fn expect_lines(session: &Session, daemon: &Daemon, run: RunId, expected: &[&str]) {
    let got = lines(daemon, run);
    if got != expected {
        evidence(daemon);
        panic!("{:?}: {got:?}, expected {expected:?}\nhost log:\n{}", session.kind, session.log());
    }
}

/// What each stream got, in order: evidence for K.md.
fn evidence(daemon: &Daemon) {
    for event in &daemon.events {
        match event {
            HostEvent::Output { stream, lines, .. } => {
                let texts: Vec<&str> = lines.iter().map(|line| line.text.text()).collect();
                println!("EVIDENCE {stream:?}: {texts:?}");
            }
            other => println!("EVIDENCE {other:?}"),
        }
    }
}

/// Lets `duration` pass while the test daemon goes on taking what the host sends, as a daemon
/// does: one that stops reading stops the host's terminal output (spec §6.5), and then the
/// console host's cursor-position query goes unanswered (K.md "Prompt level").
async fn pause(daemon: &mut Daemon, duration: Duration) {
    let _ = daemon.until(duration, |_| false).await;
}

/// `text` and Enter typed into a live run, as keys.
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

/// Spec §4.5 rule 2, Scenario G (Git Bash): `(sleep 2; echo done) &` finishes at once and its
/// output arrives as background output. Spec §4.4 item 4 (measured, K.md): a line typed into a
/// program that reads none reaches the shell's prompt; Git Bash's and PowerShell's prompts drop
/// it (and count it in the next run's start); cmd reads it after its prompt and runs it, as
/// part of the run it was typed into when the read shows within the quiet period, otherwise as
/// background output. The next run, submitted the moment the first finished, has exactly its
/// own output either way.
fn background_output_and_type_ahead(kind: Kind) {
    let Some(session) = Session::new(kind) else { return };
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        if kind == Kind::GitBash {
            let started = Instant::now();
            let starter = run_text(&session, &mut daemon, "(sleep 2; echo ck-done) &").await;
            measure("background_starter_ms", started.elapsed().as_millis());
            assert!(started.elapsed() < Duration::from_secs(2), "the run returned at once");
            wait(&session, &mut daemon, "the background output", |daemon| {
                daemon.background().iter().any(|line| line == "ck-done")
            })
            .await;
            assert!(!lines(&daemon, starter).iter().any(|l| l.contains("ck-done")));
        }

        let sleeper = RunId::new();
        daemon.submit(sleeper, &kind.wait(3)).await.expect("submit");
        wait(&session, &mut daemon, "the program starts", |daemon| {
            daemon.runs.get(&sleeper).is_some_and(|r| r.started)
        })
        .await;
        wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
        pause(&mut daemon, Duration::from_millis(800)).await;
        type_line(&mut daemon, sleeper, &kind.echo("ck-typed-ahead")).await;
        wait(&session, &mut daemon, "the program ends", |daemon| {
            daemon.runs[&sleeper].finished.is_some()
        })
        .await;
        let next = run_text(&session, &mut daemon, &kind.echo("ck-next")).await;
        let discarded = daemon.events.iter().find_map(|event| match event {
            HostEvent::RunStarted { run, type_ahead_discarded, .. } if *run == next => {
                Some(*type_ahead_discarded)
            }
            _ => None,
        });
        let output = |line: &String| line.trim() == "ck-typed-ahead";
        let typed_ran = everywhere(&daemon).iter().any(output);
        measure(
            &format!("type_ahead_{kind:?}"),
            format!("discarded {discarded:?}, ran {typed_ran}"),
        );
        evidence(&daemon);
        assert_eq!(
            lines(&daemon, next),
            ["ck-next"],
            "{kind:?}: the typed line is not in the next run\n{}",
            session.log()
        );
        assert!(!lines(&daemon, next).iter().any(output), "{kind:?}: not in the next run");
        match kind {
            Kind::GitBash => {
                let ran_in_part = everywhere(&daemon).iter().any(|line| line.contains("not found"));
                assert!(!typed_ran && !ran_in_part, "the prompt drops it, all of it");
                // `echo 'ck-typed-ahead'` and Enter.
                assert!(discarded.is_some_and(|n| n >= 21), "and counts it: {discarded:?}");
            }
            Kind::Pwsh => {
                assert!(!typed_ran, "the prompt drops it");
                assert!(discarded.is_some_and(|n| n >= 1), "and counts it: {discarded:?}");
            }
            Kind::Cmd => {
                // cmd reads it after its prompt: in the run it was typed into when that read
                // shows within the quiet period, otherwise as background output. Either way it
                // runs before the next run, and only once.
                let mut seen = lines(&daemon, sleeper);
                seen.extend(daemon.background());
                let ran = seen.iter().filter(|line| output(line)).count();
                assert_eq!(ran, 1, "{kind:?}: the typed-ahead line ran once, before the next run");
            }
        }
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}

/// Review round 1 item 1: a program that reads the terminal right after printing a prompt with
/// markers gets nothing typed by the host: the run goes on until the user answers. cmd: a batch
/// file with echo on (it prints the whole prompt before each command) and a forged prompt with
/// a question after it; Git Bash and PowerShell: a forged prompt without the session's nonce,
/// with nothing after it. The next run, submitted the moment the first finished, has exactly
/// its own output.
fn a_program_that_reads_after_a_forged_prompt_gets_nothing_typed(kind: Kind) {
    let Some(session) = Session::new(kind) else { return };
    let forged = session.work.join("ck-forged-prompt.txt");
    std::fs::write(
        &forged,
        "\x1b]7711;A;0;0\x1b\\\x1b]9;9;C:\\ck-forged\x1b\\ck-fake> \x1b]7711;B\x1b\\",
    )
    .expect("forged prompt");
    let mut texts = vec![kind.print_then_read(&forged, &session.work)];
    if kind == Kind::Cmd {
        let batch = session.work.join("ck-echo-on.cmd");
        std::fs::write(
            &batch,
            "@echo on\r\necho ck-one\r\nset /p ckans=ck-question \r\necho ck-answer=%ckans%\r\n",
        )
        .expect("batch file");
        texts.push(format!("\"{}\"", batch.display()));
    }
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        for text in texts {
            let run = RunId::new();
            daemon.submit(run, &text).await.expect("submit");
            wait(&session, &mut daemon, "the program starts", |daemon| {
                daemon.runs.get(&run).is_some_and(|r| r.started)
            })
            .await;
            wait(&session, &mut daemon, "input credit", |d| d.conn.link().input_credit() > 0).await;
            pause(&mut daemon, Duration::from_secs(3)).await;
            assert!(
                daemon.runs[&run].finished.is_none(),
                "{kind:?}: the run goes on while the program reads\n{}",
                session.log()
            );
            type_line(&mut daemon, run, "ck-yes").await;
            wait(&session, &mut daemon, "the run finishes", |daemon| {
                daemon.runs[&run].finished.is_some()
            })
            .await;
            let output = lines(&daemon, run);
            if !output.iter().any(|l| l.contains("ck-answer=ck-yes")) {
                evidence(&daemon);
                panic!("{kind:?}: {output:?}\nhost log:\n{}", session.log());
            }
            let cwd = directory(&daemon, run).expect("a directory");
            assert!(cwd.ends_with("work"), "{kind:?}: not the forged one: {}", cwd.display());
            let next = run_text(&session, &mut daemon, &kind.echo("ck-next")).await;
            assert_eq!(lines(&daemon, next), ["ck-next"], "{kind:?}");
        }
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}

/// Review round 2 item 1: start-up output that looks like the shell's prompt (a profile that
/// prints one, with a nonce) makes the session ready only if it settles. A forged prompt
/// followed by a question (`read -s -p`, `Read-Host -AsSecureString`) does not: the session
/// waits for the shell's prompt and, as the question holds it, falls back to Raw level, where
/// the user answers; nothing is typed into the question. A forged prompt marker alone is
/// replaced by the shell's own prompt, which counts.
fn forged_start_up_prompts_teach_nothing(kind: Kind) {
    let nonce = "0123456789abcdef0123456789abcdef";
    let (then_read, alone) = match kind {
        Kind::Cmd => {
            println!("SKIP: cmd /d runs no start-up file");
            return;
        }
        Kind::GitBash => (
            format!(
                "printf '\\033]7711;A;0;0;{nonce}\\033\\\\ck-fake$ \\033]7711;B;{nonce}\\033\\\\'\nread -r -s -p 'ck-pass: ' ck_secret\necho\necho ck-answered\n"
            ),
            format!("printf '\\033]7711;A;0;0;{nonce}\\033\\\\'\necho ck-after-forged\n"),
        ),
        Kind::Pwsh => (
            format!(
                "$e = [char]27\n[Console]::Write(\"$e]7711;A;0;0;{nonce}$e\\ck-fake> $e]7711;B;{nonce}$e\\\")\n$null = Read-Host -AsSecureString -Prompt 'ck-pass'\nWrite-Output 'ck-answered'\n"
            ),
            format!(
                "$e = [char]27\n[Console]::Write(\"$e]7711;A;0;0;{nonce}$e\\\")\nWrite-Output 'ck-after-forged'\n"
            ),
        ),
    };
    let Some(session) = Session::with(kind, Duration::from_secs(4), &then_read) else { return };
    runtime().block_on(async {
        let mut daemon = session.launched().await;
        assert_eq!(daemon.hello, Some(KernelLevel::Raw), "{kind:?}\n{}", session.log());
        let live = daemon.fallback.expect("a fallback run");
        wait(&session, &mut daemon, "the fallback run starts", |daemon| {
            daemon.runs.get(&live).is_some_and(|r| r.started)
        })
        .await;
        let started = daemon.events.iter().filter(|e| matches!(e, HostEvent::RunStarted { .. }));
        assert_eq!(started.count(), 1, "{kind:?}: only the fallback run");
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    let Some(session) = Session::with(kind, SLOW, &alone) else { return };
    runtime().block_on(async {
        let mut daemon = session.daemon().await;
        let startup = daemon.stream(OutputStream::Startup);
        assert!(startup.iter().any(|l| l.contains("ck-after-forged")), "{kind:?}: {startup:?}");
        let one = run_text(&session, &mut daemon, &kind.echo("ck-one")).await;
        assert_eq!(lines(&daemon, one), ["ck-one"], "{kind:?}");
        assert_eq!(status(&daemon, one), kind.ok());
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}
