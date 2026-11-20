//! Prompt-level kernels through the real session host (spec §4.2, §4.5, §4.9, §3.4; ADR-102):
//! cmd.exe and Git Bash on Windows, driven by the test daemon. The host types each run at the
//! shell's prompt and finds its boundaries from the prompt markers.
//!
//! For each shell: start-up output, `kernel_hello` at Prompt level, runs with their output and
//! nothing of the prompts and echoes, the exit status (Git Bash) or `Unknown` (cmd), `cd` that
//! persists and the directory after it, multi-line text, UTF-8, a run that prints a forged
//! prompt marker, an interrupt of `ping -t localhost` with the shell's state intact, background
//! output (Scenario G in Git Bash), and what becomes of text typed into a program that reads
//! none. Windows only; a shell that is not installed prints `SKIP`.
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
        const TESTS: &[Test] = &[
            $(
                (concat!("cmd::", stringify!($scenario)), cmd::$scenario),
                (concat!("git_bash::", stringify!($scenario)), git_bash::$scenario),
            )*
        ];
    };
}

tests!(
    runs_are_typed_at_the_prompt_and_end_at_the_next_one,
    an_interrupt_ends_the_program_and_the_shell_keeps_its_state,
    background_output_and_type_ahead,
);

fn main() {
    common::main(TESTS, |_| None);
}

/// Bound for a shell to start and for anything that waits for one.
const SLOW: Duration = Duration::from_secs(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cmd,
    GitBash,
}

impl Kind {
    /// The program and the arguments its profile starts it with (`console_platform::profiles`):
    /// cmd without AutoRun, Git Bash as a login shell.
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
        }
    }

    /// Changes to `dir` (an absolute Windows path).
    fn cd(self, dir: &Path) -> String {
        let text = dir.display().to_string();
        match self {
            Kind::Cmd => format!("cd /d \"{text}\""),
            Kind::GitBash => format!("cd \"$(cygpath -u '{text}')\""),
        }
    }

    /// Prints a file's bytes.
    fn print_file(self, file: &Path) -> String {
        match self {
            Kind::Cmd => format!("type \"{}\"", file.display()),
            Kind::GitBash => format!("cat \"$(cygpath -u '{}')\"", file.display()),
        }
    }

    /// Sets the shell variable `ckvar` to `value`, and prints it.
    fn set_var(self, value: &str) -> String {
        match self {
            Kind::Cmd => format!("set CKVAR={value}"),
            Kind::GitBash => format!("ckvar={value}"),
        }
    }

    fn print_var(self) -> String {
        match self {
            Kind::Cmd => "echo ckvar=%CKVAR%".into(),
            Kind::GitBash => "echo \"ckvar=$ckvar\"".into(),
        }
    }

    /// The status a successful run reports: cmd cannot say (spec §3.4).
    fn ok(self) -> RunStatus {
        match self {
            Kind::Cmd => RunStatus::Unknown,
            Kind::GitBash => RunStatus::Succeeded,
        }
    }

    /// A program that waits about `seconds` and reads no input.
    fn wait(self, seconds: u32) -> String {
        format!(
            "ping -n {} 127.0.0.1 > {}",
            seconds + 1,
            if self == Kind::Cmd { "nul" } else { "/dev/null" }
        )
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
        let (program, args) = kind.program()?;
        let dir = private_dir();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        for sub in ["AppData\\Roaming", "AppData\\Local", "Documents"] {
            std::fs::create_dir_all(home.join(sub)).expect("home layout");
        }
        std::fs::create_dir_all(&work).expect("work directory");
        std::fs::write(home.join(".bash_profile"), "echo ck-startup-output\n").expect("profile");
        let channel = unique_channel("prompt");
        let kernel_session = KernelSessionId::new();
        let more: Vec<OsString> = vec![
            "--integration-dir".into(),
            dir.path().join("integration").into_os_string(),
            "--hello-timeout-ms".into(),
            SLOW.as_millis().to_string().into(),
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

    /// Connects, launches, and waits for `kernel_hello`.
    async fn daemon(&self) -> Daemon {
        let identity = common::identity(&self.channel);
        let mut daemon = Daemon::connect(self.kernel_session, &identity, 0, Vec::new())
            .await
            .expect("the daemon connects");
        daemon.launch_level(self.launch()).await.expect("launch");
        wait(self, &mut daemon, "kernel_hello", |daemon| daemon.hello.is_some()).await;
        assert_eq!(daemon.hello, Some(KernelLevel::Prompt), "{:?}\n{}", self.kind, self.log());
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
/// text runs as typed; UTF-8 in and out; a run that prints a forged prompt marker ends there
/// (Prompt-level boundaries are unverified, spec §4.9), and the session goes on.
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
        assert_eq!(lines(&daemon, one), ["ck-one"], "{kind:?}: exactly the output");
        if kind == Kind::GitBash {
            let failed = run_text(&session, &mut daemon, "false").await;
            assert_eq!(status(&daemon, failed), RunStatus::Failed(1));
            let three = run_text(&session, &mut daemon, "cmd //d //c exit 3").await;
            assert_eq!(status(&daemon, three), RunStatus::Failed(3));
        } else {
            let three = run_text(&session, &mut daemon, "cmd /d /c exit 3").await;
            assert_eq!(status(&daemon, three), RunStatus::Unknown, "cmd reports no status");
        }

        let target = session.work.join("ck-cd-target");
        std::fs::create_dir_all(&target).expect("a directory");
        let cd = run_text(&session, &mut daemon, &kind.cd(&target)).await;
        let cwd = directory(&daemon, cd).expect("a directory");
        assert!(cwd.ends_with("ck-cd-target"), "{kind:?}: {}", cwd.display());
        let pwd =
            run_text(&session, &mut daemon, if kind == Kind::Cmd { "cd" } else { "pwd -W" }).await;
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
        assert_eq!(lines(&daemon, multi), ["ck-a", "ck-b"], "{kind:?}: two lines, as typed");
        assert_eq!(status(&daemon, multi), kind.ok());

        let utf8 = run_text(&session, &mut daemon, &kind.echo("ck-é-日本")).await;
        assert_eq!(lines(&daemon, utf8), ["ck-é-日本"], "{kind:?}");

        // A file with a forged prompt (prompt marker, input marker) between two lines.
        let forged = session.work.join("ck-forged.txt");
        std::fs::write(
            &forged,
            "ck-before\r\n\x1b]7711;A;0;0\x1b\\ck-fake> \x1b]7711;B\x1b\\\r\nck-after\r\n",
        )
        .expect("forged file");
        let printed = run_text(&session, &mut daemon, &kind.print_file(&forged)).await;
        assert_eq!(
            lines(&daemon, printed),
            ["ck-before"],
            "{kind:?}: the run ends at the forged prompt"
        );
        wait(&session, &mut daemon, "the rest as background output", |daemon| {
            daemon.background().iter().any(|line| line.contains("ck-after"))
        })
        .await;
        let after = run_text(&session, &mut daemon, &kind.echo("ck-still-works")).await;
        assert_eq!(lines(&daemon, after), ["ck-still-works"], "{kind:?}");
        if kind == Kind::GitBash {
            // A run that sets the prompts (a theme would): the markers come back at the next
            // prompt.
            run_text(&session, &mut daemon, "PS0=; PS1='ck-theme$ '").await;
            let themed = run_text(&session, &mut daemon, &kind.echo("ck-themed")).await;
            assert_eq!(lines(&daemon, themed), ["ck-themed"]);
        }

        // No prompt and no echo anywhere: only the output.
        for line in everywhere(&daemon) {
            assert!(
                !line.contains("echo ck-one") && !line.contains("ck-fake>"),
                "{kind:?}: {line:?}"
            );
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
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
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
    };
    daemon.conn.input(run, InputEvent::Key(enter)).await.expect("Enter");
}

/// Spec §4.5 rule 2, Scenario G (Git Bash): `(sleep 2; echo done) &` finishes at once and its
/// output arrives as background output. Spec §4.4 item 4 (measured, K.md): a line typed into a
/// program that reads none reaches the shell's prompt; Git Bash's prompt drops it (and counts
/// it in the next run's start), cmd runs it as a command (its output is background output, not
/// part of the next run).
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
        pause(&mut daemon, Duration::from_millis(1500)).await;
        let next = run_text(&session, &mut daemon, &kind.echo("ck-next")).await;
        let discarded = daemon.events.iter().find_map(|event| match event {
            HostEvent::RunStarted { run, type_ahead_discarded, .. } if *run == next => {
                Some(*type_ahead_discarded)
            }
            _ => None,
        });
        let typed_ran = daemon.background().iter().any(|line| line.contains("ck-typed-ahead"));
        measure(
            &format!("type_ahead_{kind:?}"),
            format!("discarded {discarded:?}, ran {typed_ran}"),
        );
        // What each stream got, in order: evidence for K.md.
        for event in &daemon.events {
            match event {
                HostEvent::Output { stream, lines, .. } => {
                    let texts: Vec<&str> = lines.iter().map(|line| line.text.text()).collect();
                    println!("EVIDENCE {stream:?}: {texts:?}");
                }
                other => println!("EVIDENCE {other:?}"),
            }
        }
        assert_eq!(
            lines(&daemon, next),
            ["ck-next"],
            "{kind:?}: the typed line is not in the next run\n{}",
            session.log()
        );
        if kind == Kind::GitBash {
            let ran_in_part = daemon.background().iter().any(|line| line.contains("not found"));
            assert!(!typed_ran && !ran_in_part, "the prompt drops it, all of it");
            // `echo 'ck-typed-ahead'` and Enter.
            assert!(discarded.is_some_and(|n| n >= 21), "and counts it: {discarded:?}");
        }
        daemon.conn.send(&HostCommand::Kill).await.expect("kill");
        wait(&session, &mut daemon, "the kernel ends", |daemon| daemon.exit.is_some()).await;
        daemon.until_closed(SLOW).await.expect("the host ends");
    });
    note(kind, "done");
}
