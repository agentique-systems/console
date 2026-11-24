//! Prompt level (spec §4.2, §4.9, ADR-102): cmd.exe, Git Bash, and PowerShell started from their
//! Prompt-level plans in the pinned ConPTY, and fish (POSIX) in a pseudoterminal, without a
//! session host: the prompt markers each prompt writes (`A` with the status, the directory as
//! OSC 9;9, or OSC 7 for fish, `B`; Git Bash and fish also `C` after an accepted line), what the
//! terminal shows of a typed line, interrupts, background output, and the UTF-8 code page.
//! cmd, Git Bash and PowerShell on Windows, fish elsewhere; a shell that is not installed prints
//! `SKIP`.
//!
//! These tests drive the shell the way the session host does at Prompt level: they type only
//! after the input marker `B`. The bytes between the markers are printed (`--no-capture`) as the
//! evidence for K.md's Prompt-level section.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use console_domain::ExitStatus;
use console_domain::env::ExecEnv;
use console_domain::kernel::{KernelLevel, LaunchSpec};
use console_kernel::marker::Marker;
use console_kernel::{BootstrapRequest, ShellKind, plan};
use console_pty::{Pty, PtySize, PtyWriter, SpawnSpec};

use crate::harness::{
    Screen, Shared, TIMEOUT, backend, capture_screen, environment, find, printable, scan, visible,
    windows,
};

/// Bound for a shell to show its first prompt.
const FIRST_PROMPT: Duration = Duration::from_secs(90);

/// One shell at Prompt level.
struct Session {
    pty: Pty,
    input: Arc<Mutex<PtyWriter>>,
    screen: Arc<Shared<Screen>>,
    work: PathBuf,
    _dirs: Vec<tempfile::TempDir>,
}

/// Where a prompt is: its `A` marker and the end of its `B` marker.
#[derive(Debug, Clone)]
struct Prompt {
    at: usize,
    input: usize,
    exit: Option<i32>,
    discarded: u64,
    /// The session's nonce, as hex (bash, PowerShell).
    nonce: Option<String>,
}

impl Session {
    /// Starts `program` with `args` from its Prompt-level plan, in a hermetic home that `setup`
    /// fills, and waits for its first prompt.
    fn start(program: &Path, args: &[&str], setup: &dyn Fn(&Path)) -> Option<(Session, Prompt)> {
        Session::start_with(program, args, &[], setup)
    }

    /// [`Session::start`] with `env` added to the environment.
    fn start_with(
        program: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        setup: &dyn Fn(&Path),
    ) -> Option<(Session, Prompt)> {
        let backend = backend()?;
        let home = tempfile::Builder::new().prefix("ck-home-").tempdir().expect("home");
        let work = tempfile::Builder::new().prefix("ck-work-").tempdir().expect("work");
        let integration = tempfile::Builder::new().prefix("ck-int-").tempdir().expect("dir");
        for sub in ["AppData\\Roaming", "AppData\\Local", "Documents"] {
            std::fs::create_dir_all(home.path().join(sub)).expect("home layout");
        }
        setup(home.path());
        let spec = LaunchSpec {
            env: ExecEnv::Host,
            program: program.display().to_string(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Prompt,
        };
        let mut base = environment(Some(home.path()));
        base.extend(env.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())));
        let plan = plan(&BootstrapRequest {
            spec: &spec,
            base_env: &base,
            channel: None,
            integration_dir: integration.path(),
            windows: windows(),
        })
        .expect("a Prompt-level plan");
        assert_eq!(plan.level, KernelLevel::Prompt);
        for file in &plan.files {
            let path = integration.path().join(&file.relative_path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(&path, &file.contents).expect("write plan file");
        }
        let spawn = SpawnSpec {
            program: OsString::from(&plan.program),
            args: plan.args.iter().map(OsString::from).collect(),
            cwd: Some(work.path().to_path_buf()),
            env: plan.env.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect(),
            size: PtySize::new(100, 30),
        };
        let started = Instant::now();
        let (pty, reader, writer) =
            Pty::spawn_inheriting(&backend, &spawn, Vec::new()).expect("spawn the shell");
        let input = Arc::new(Mutex::new(writer));
        let screen = Shared::new(Screen::default());
        capture_screen(reader, Arc::clone(&screen), Arc::clone(&input));
        let session = Session {
            pty,
            input,
            screen,
            work: work.path().to_path_buf(),
            _dirs: vec![home, work, integration],
        };
        let first = session.prompt(0, FIRST_PROMPT);
        eprintln!(
            "MEASURE first_prompt_ms_{} {}",
            plan.shell.name(),
            started.elapsed().as_millis()
        );
        Some((session, first))
    }

    fn bytes(&self) -> Vec<u8> {
        self.screen.lock().bytes.clone()
    }

    fn type_bytes(&self, bytes: &[u8]) {
        let mut input = self.input.lock().expect("lock");
        input.write_all(bytes).expect("write the terminal");
        input.flush().expect("flush");
    }

    /// The next whole prompt (`A`, then `B`) that starts at or after `from`.
    fn prompt(&self, from: usize, timeout: Duration) -> Prompt {
        let mut found = None;
        let (guard, ok) = self.screen.wait_until(timeout, |screen| {
            let markers = scan(&screen.bytes, from);
            let a = markers.iter().find_map(|(at, _, marker)| match marker {
                Some(Marker::Prompt { exit, discarded, nonce }) => Some((
                    *at,
                    *exit,
                    *discarded,
                    nonce.as_ref().map(console_kernel::Token::to_hex),
                )),
                _ => None,
            });
            if let Some((at, exit, discarded, nonce)) = a
                && let Some((_, input, b)) = markers
                    .iter()
                    .find(|(b, _, m)| *b > at && matches!(m, Some(Marker::Input { .. })))
            {
                let Some(Marker::Input { nonce: same }) = b else { unreachable!() };
                assert_eq!(
                    same.as_ref().map(console_kernel::Token::to_hex),
                    nonce,
                    "B's nonce is A's"
                );
                found = Some(Prompt { at, input: *input, exit, discarded, nonce });
                return true;
            }
            screen.ended
        });
        drop(guard);
        match (ok, found) {
            (true, Some(prompt)) => prompt,
            _ => panic!(
                "no prompt after {from}. Terminal: {}",
                printable(&self.bytes()[from.min(self.bytes().len())..])
            ),
        }
    }

    /// Waits until `text` is visible after `from`; its offset.
    fn wait_text(&self, from: usize, text: &str, timeout: Duration) -> usize {
        let mut at = None;
        let (guard, ok) = self.screen.wait_until(timeout, |screen| {
            at = find(&screen.bytes[from.min(screen.bytes.len())..], text.as_bytes());
            at.is_some() || screen.ended
        });
        drop(guard);
        match (ok, at) {
            (true, Some(at)) => from + at,
            _ => panic!("{text:?} not seen. Terminal: {}", printable(&self.bytes()[from..])),
        }
    }

    /// Types `line` and Enter after `prompt`, and returns the next prompt and the bytes between.
    fn run(&self, prompt: &Prompt, typed: &[u8]) -> (Prompt, Vec<u8>) {
        self.type_bytes(typed);
        let next = self.prompt(prompt.input, TIMEOUT);
        let between = self.bytes()[prompt.input..next.at].to_vec();
        (next, between)
    }

    /// The directory the prompt at `prompt` reported (OSC 9;9 between `A` and `B`).
    fn directory(&self, prompt: &Prompt) -> Option<String> {
        let bytes = self.bytes();
        let region = &bytes[prompt.at..prompt.input];
        let start = find(region, b"\x1b]9;9;")? + 6;
        let end = find(&region[start..], b"\x1b\\")?;
        Some(String::from_utf8_lossy(&region[start..start + end]).into_owned())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.pty.kill();
        let _ = self.pty.wait(TIMEOUT);
        let _ = self.pty.terminate();
        let ended = self.screen.wait_until(TIMEOUT, |screen| screen.ended).1;
        if !ended {
            eprintln!("the terminal output did not end within {TIMEOUT:?}");
        }
        if let Ok(Some(count)) = self.pty.process_count() {
            assert_eq!(count, 0, "a process of the session was left running");
        }
    }
}

fn system32(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    Path::new(&root).join("System32").join(name)
}

fn evidence(what: &str, bytes: &[u8]) {
    eprintln!("EVIDENCE {what}: {}", printable(bytes));
}

/// cmd.exe at Prompt level: `PROMPT` writes `A` (no status: cmd cannot report one), the
/// directory, and `B`; the terminal shows the typed line (cmd's echo) before its output; the code
/// page is UTF-8; Ctrl-C ends `ping -t`; multi-line text cmd continues (`More?`) shows no prompt
/// until the block is complete.
#[test]
fn cmd_marks_its_prompt() {
    if !windows() {
        eprintln!("SKIP: cmd.exe is Windows only");
        return;
    }
    let cmd = system32("cmd.exe");
    let Some((session, first)) = Session::start(&cmd, &["/d"], &|_| {}) else { return };
    assert_eq!(first.exit, None, "cmd has no exit status");
    assert_eq!(first.nonce, None, "cmd's PROMPT is in every program's environment: no nonce");
    let name = session.work.file_name().expect("a name").to_string_lossy().into_owned();
    let dir = session.directory(&first).expect("a directory");
    assert!(dir.ends_with(&name), "{dir} is the work directory {}", session.work.display());
    evidence("cmd first prompt", &session.bytes()[first.at..first.input]);

    let (one, between) = session.run(&first, b"echo ck-one\r");
    evidence("cmd echo ck-one", &between);
    assert_eq!(
        visible(&between).matches("ck-one").count(),
        2,
        "the echo of the typed line, then the output"
    );
    assert_eq!(one.exit, None);

    let (page, between) = session.run(&one, b"chcp\r");
    assert!(visible(&between).contains("65001"), "{}", visible(&between));

    let started = session.bytes().len();
    session.type_bytes(b"ping -t 127.0.0.1\r");
    let reply = session.wait_text(started, "Reply", TIMEOUT);
    std::thread::sleep(Duration::from_millis(1500));
    let sent = Instant::now();
    session.type_bytes(b"\x03");
    let interrupted = session.prompt(reply, TIMEOUT);
    eprintln!("MEASURE cmd_interrupt_to_prompt_ms {}", sent.elapsed().as_millis());
    evidence("cmd after Ctrl-C", &session.bytes()[reply..interrupted.at]);
    let _ = page;

    // A block cmd continues: no prompt until it is complete.
    let before = session.bytes().len();
    session.type_bytes(b"(\r");
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        !scan(&session.bytes(), before)
            .iter()
            .any(|(_, _, m)| matches!(m, Some(Marker::Prompt { .. }))),
        "no prompt while cmd continues the block"
    );
    session.type_bytes(b"echo ck-in-block\r");
    std::thread::sleep(Duration::from_millis(300));
    session.type_bytes(b")\r");
    let block = session.prompt(interrupted.input, TIMEOUT);
    evidence("cmd block", &session.bytes()[interrupted.input..block.at]);

    let long = format!("echo ck-long-{}\r", "x".repeat(150));
    let (wrapped, between) = session.run(&block, long.as_bytes());
    evidence("cmd long line", &between);

    let (up, _) = session.run(&wrapped, b"cd ..\r");
    let parent = session.work.parent().and_then(Path::file_name).expect("a parent");
    let up = session.directory(&up).expect("a directory");
    assert!(up.ends_with(&*parent.to_string_lossy()), "{up}");
    session.type_bytes(b"exit 3\r");
    assert!(matches!(session.pty.wait(TIMEOUT), Ok(Some(ExitStatus::Code(3)))));
}

/// Git Bash at Prompt level (ADR-102): `A` with `$?` and the type-ahead count, the directory
/// as a Windows path, `B` at the end of PS1, bracketed paste on before it, `C` after an accepted
/// line; multi-line text as one paste runs as one line with one prompt after it; background
/// output after the prompt; Ctrl-C under MSYS2; type-ahead; the UTF-8 code page.
#[test]
fn git_bash_marks_its_prompt() {
    if !windows() {
        eprintln!("SKIP: Git Bash is Windows only");
        return;
    }
    let bash = PathBuf::from("C:\\Program Files\\Git\\bin\\bash.exe");
    if !bash.is_file() {
        eprintln!("SKIP: Git Bash is not installed on this machine");
        return;
    }
    let setup = |home: &Path| {
        std::fs::write(
            home.join(".bash_profile"),
            "echo ck-startup-output\nck_greet() { echo ck-greeting; }\n",
        )
        .expect("profile");
    };
    let Some((session, first)) = Session::start(&bash, &["--login", "-i"], &setup) else { return };
    let start = session.bytes();
    assert!(visible(&start[..first.at]).contains("ck-startup-output"));
    assert!(
        find(&start[..first.input], b"\x1b[?2004h").is_some(),
        "bracketed paste is on: {}",
        printable(&start)
    );
    evidence("bash first prompt", &start[first.at..first.input]);
    let nonce = first.nonce.clone().expect("bash's prompt carries the session's nonce");
    let dir = session.directory(&first).expect("a directory");
    eprintln!("bash directory {dir:?}, work {}", session.work.display());

    let paste = |text: &str| format!("\x1b[200~{text}\x1b[201~\r").into_bytes();
    let (two, between) = session.run(&first, &paste("echo ck-a\necho ck-b; ck_greet"));
    evidence("bash two lines", &between);
    let execute = scan(&between, 0)
        .into_iter()
        .filter(|(_, _, m)| matches!(m, Some(Marker::Execute { .. })))
        .map(|(_, end, _)| end)
        .collect::<Vec<_>>();
    assert!(!execute.is_empty(), "C after the accepted line");
    let output = visible(&between[execute[0]..]);
    assert!(
        output.contains("ck-a") && output.contains("ck-b") && output.contains("ck-greeting"),
        "{output}"
    );
    assert_eq!(two.exit, Some(0));
    assert_eq!(two.nonce.as_deref(), Some(nonce.as_str()), "one nonce for the session");
    assert!(
        scan(&between, 0).iter().all(|(_, _, m)| match m {
            Some(Marker::Execute { nonce: c }) =>
                c.as_ref().map(console_kernel::Token::to_hex) == Some(nonce.clone()),
            _ => true,
        }),
        "C carries the nonce"
    );
    eprintln!("MEASURE bash_execute_markers_for_two_lines {}", execute.len());

    // The nonce is in no program's environment, also with PS1 and PS0 exported and allexport on
    // while the prompt is made.
    let (exported, _) = session.run(&two, &paste("set -a; export PS1 PS0"));
    let (shown, between) =
        session.run(&exported, &paste(&format!("echo ck-env=$(env | grep -c {nonce})")));
    assert!(visible(&between).contains("ck-env=0"), "{}", visible(&between));
    let (hidden, _) = session.run(&shown, &paste("set +a"));

    let (failed, _) = session.run(&hidden, &paste("false"));
    assert_eq!(failed.exit, Some(1));

    let (background, between) = session.run(&failed, &paste("(sleep 2; echo ck-bg) &"));
    let (_, executes, _) = scan(&between, 0)
        .into_iter()
        .find(|(_, _, m)| matches!(m, Some(Marker::Execute { .. })))
        .expect("C after the accepted line");
    assert!(!visible(&between[executes..]).contains("ck-bg"), "the run ends at once");
    let bg = session.wait_text(background.input, "ck-bg", TIMEOUT);
    evidence("bash background", &session.bytes()[background.input..bg + 5]);

    let started = session.bytes().len();
    session.type_bytes(&paste("ping -t 127.0.0.1"));
    let reply = session.wait_text(started, "Reply", TIMEOUT);
    std::thread::sleep(Duration::from_millis(1500));
    let sent = Instant::now();
    session.type_bytes(b"\x03");
    let interrupted = session.prompt(reply, TIMEOUT);
    eprintln!(
        "MEASURE bash_interrupt_to_prompt_ms {} exit {:?}",
        sent.elapsed().as_millis(),
        interrupted.exit
    );
    evidence("bash after Ctrl-C", &session.bytes()[reply..interrupted.at]);

    // Type-ahead: a line typed into `sleep`, which reads nothing, is dropped at the prompt.
    session.type_bytes(&paste("sleep 2"));
    std::thread::sleep(Duration::from_millis(500));
    session.type_bytes(b"echo ck-typed-ahead\r");
    let after = session.prompt(interrupted.input, TIMEOUT);
    eprintln!("MEASURE bash_type_ahead_discarded {} (typed 20)", after.discarded);
    std::thread::sleep(Duration::from_millis(1000));
    let later = session.bytes();
    evidence("bash after type-ahead", &later[after.input..]);
    let shown = visible(&later[after.input..]);
    assert!(
        !shown.contains("ck-typed-ahead") && !shown.contains("not found"),
        "the typed-ahead line never runs, not even in part"
    );
    assert!(after.discarded >= 19, "all of it is counted: {}", after.discarded);

    let (code_page, between) =
        session.run(&after, &paste("chcp.com; echo 'é 日本' | od -c | head -1"));
    eprintln!("bash code page: {}", visible(&between));
    assert!(visible(&between).contains("65001"), "{}", visible(&between));

    let (root, _) = session.run(&code_page, &paste("cd /c"));
    assert_eq!(session.directory(&root).as_deref(), Some("C:\\"));
    session.type_bytes(&paste("exit 3"));
    assert!(matches!(session.pty.wait(TIMEOUT), Ok(Some(ExitStatus::Code(3)))));
}

/// Review round 2 item 3: bash's nonce is in no program's environment and in no trace, also in
/// a shell that starts with allexport and xtrace on (an inherited `SHELLOPTS`).
#[test]
fn git_bash_keeps_its_nonce_out_of_exports_and_traces() {
    if !windows() {
        eprintln!("SKIP: Git Bash is Windows only");
        return;
    }
    let bash = PathBuf::from("C:\\Program Files\\Git\\bin\\bash.exe");
    if !bash.is_file() {
        eprintln!("SKIP: Git Bash is not installed on this machine");
        return;
    }
    let env = [("SHELLOPTS", "allexport:xtrace")];
    let Some((session, first)) = Session::start_with(&bash, &["--login", "-i"], &env, &|_| {})
    else {
        return;
    };
    let nonce = first.nonce.clone().expect("bash's prompt carries the session's nonce");
    let check = "{ set +x; } 2>/dev/null; if [[ $(env) == *\"$__ck_nonce\"* ]]; then echo ck-leak; \
                 else echo ck-clean; fi; set -x";
    let (next, between) = session.run(&first, format!("\x1b[200~{check}\x1b[201~\r").as_bytes());
    assert!(visible(&between).contains("ck-clean"), "{}", visible(&between));
    let (_, traced) = session.run(&next, b"\x1b[200~echo ck-traced\x1b[201~\r");
    assert!(visible(&traced).contains("+ echo ck-traced"), "xtrace is on: {}", visible(&traced));
    let all = session.bytes();
    assert!(!visible(&all).contains(&nonce), "the nonce is never shown as text");
}

/// PowerShell started from its Prompt-level plan (no channel): the kernel marks the user's
/// prompt; `A` carries `$?` and a native program's exit code.
#[test]
fn powershell_marks_its_prompt_without_a_channel() {
    if !windows() {
        eprintln!("SKIP: the Prompt-level PowerShell test runs on Windows");
        return;
    }
    for kind in [ShellKind::Pwsh, ShellKind::WindowsPowerShell] {
        let program = match kind {
            ShellKind::WindowsPowerShell => system32("WindowsPowerShell\\v1.0\\powershell.exe"),
            _ => PathBuf::from("C:\\Program Files\\PowerShell\\7\\pwsh.exe"),
        };
        if !program.is_file() {
            eprintln!("SKIP: {kind:?} is not installed on this machine");
            continue;
        }
        let setup = |home: &Path| {
            let profile = crate::harness::powershell_profile(kind, home);
            std::fs::create_dir_all(profile.parent().expect("parent")).expect("dir");
            std::fs::write(&profile, "function prompt { 'CKPROMPT> ' }\n").expect("profile");
        };
        let Some((session, first)) = Session::start(&program, &[], &setup) else { return };
        evidence(&format!("{kind:?} first prompt"), &session.bytes()[first.at..first.input]);
        assert!(visible(&session.bytes()[first.at..first.input]).contains("CKPROMPT> "));
        assert!(first.nonce.is_some(), "PowerShell's prompt carries the session's nonce");
        let (one, between) = session.run(&first, b"Write-Output 'ck-one'\r");
        evidence(&format!("{kind:?} echo ck-one"), &between);
        assert_eq!(one.exit, Some(0));
        let (three, _) = session.run(&one, b"cmd.exe /d /c exit 3\r");
        assert_eq!(three.exit, Some(3), "{kind:?}");
        let (failed, _) = session.run(&three, b"Get-Item -LiteralPath 'ck-nothing'\r");
        assert_eq!(failed.exit, Some(1), "{kind:?}");

        // A program that prints a forged prompt and reads a line: what it prints after the
        // line it read comes before the shell's next prompt marker.
        let forged = session.work.join("ck-forged-prompt.txt");
        std::fs::write(&forged, "\x1b]7711;A;0;0\x1b\\ck-fake> \x1b]7711;B\x1b\\")
            .expect("forged prompt");
        let start = session.bytes().len();
        let text = format!(
            "cmd.exe /d /c type \"{}\"; $ckans = [Console]::ReadLine(); Write-Output \"ck-answer=$ckans\"\r",
            forged.display()
        );
        session.type_bytes(text.as_bytes());
        let fake = session.wait_text(start, "ck-fake>", TIMEOUT);
        std::thread::sleep(Duration::from_millis(1000));
        session.type_bytes(b"ck-yes\r");
        let answered = session.prompt(fake, TIMEOUT);
        std::thread::sleep(Duration::from_millis(500));
        let bytes = session.bytes();
        evidence(&format!("{kind:?} read after a forged prompt"), &bytes[fake..answered.at]);
        evidence(&format!("{kind:?} the prompt after it"), &bytes[answered.at..]);
        assert!(
            visible(&bytes[fake..answered.at]).contains("ck-answer=ck-yes"),
            "{kind:?}: the output before the prompt marker"
        );
        drop(session);
    }
}

/// Waits until `session` has written nothing for `period` (at most 10 s).
fn quiet(session: &Session, period: Duration) {
    let mut len = session.bytes().len();
    let mut since = Instant::now();
    let limit = Instant::now() + Duration::from_secs(10);
    while since.elapsed() < period && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(5));
        let now = session.bytes().len();
        if now != len {
            len = now;
            since = Instant::now();
        }
    }
}

/// `text` as one bracketed paste and Enter.
fn paste(text: &str) -> Vec<u8> {
    format!("\x1b[200~{text}\x1b[201~\r").into_bytes()
}

/// What wakes readline before a paste after a resize (the session host's `WAKE`): a space and
/// a backspace, which leave the line as it was.
const WAKE: &[u8] = b" \x7f";

/// Spec §4.2, §5.5 (M2-13): under MSYS2 readline handles SIGWINCH only once it reads typed
/// text. A paste typed after a resize, even once the terminal has been quiet for 150 ms, can
/// reach readline with its prompt's redraw between the paste's `ESC` and `[200~`: readline takes
/// the `ESC` alone and runs `[200~…` (measured and printed, not asserted: it is a race). Woken
/// first with a space and a backspace, readline redraws its prompt then (its input marker once
/// more) and takes every paste whole.
#[test]
fn git_bash_takes_a_paste_after_a_resize_once_woken() {
    if !windows() {
        eprintln!("SKIP: Git Bash is Windows only");
        return;
    }
    let bash = PathBuf::from("C:\\Program Files\\Git\\bin\\bash.exe");
    if !bash.is_file() {
        eprintln!("SKIP: Git Bash is not installed on this machine");
        return;
    }
    let Some((session, first)) = Session::start(&bash, &["--login", "-i"], &|_| {}) else {
        return;
    };
    let (_, version) = session.run(&first, &paste("uname -r; echo \"$BASH_VERSION\""));
    eprintln!("EVIDENCE msys runtime and bash: {}", visible(&version));
    let mut prompt = session.prompt(first.input, TIMEOUT);
    let mut n = 0u32;
    for woken in [false, true] {
        let runs = if woken { 24 } else { 12 };
        let (mut failed, mut redrawn) = (0u32, 0u32);
        for _ in 0..runs {
            n += 1;
            let cols = if n.is_multiple_of(2) { 100 } else { 60 };
            session.pty.resize(PtySize::new(cols, 30)).expect("resize");
            quiet(&session, Duration::from_millis(150));
            if woken {
                let from = session.bytes().len();
                session.type_bytes(WAKE);
                quiet(&session, Duration::from_millis(150));
                let markers = scan(&session.bytes(), from);
                redrawn += u32::from(
                    markers.iter().any(|(_, _, m)| matches!(m, Some(Marker::Input { .. }))),
                );
            }
            session.type_bytes(&paste(&format!("echo ck-{n}")));
            let next = session.prompt(prompt.input, TIMEOUT);
            let bytes = session.bytes();
            let text = visible(&bytes[prompt.input..next.at]);
            let ok = next.exit == Some(0)
                && !text.contains("[200~")
                && text.lines().any(|line| line.trim() == format!("ck-{n}"));
            if !ok {
                failed += 1;
                if failed == 1 {
                    eprintln!(
                        "EVIDENCE a paste after a resize, woken {woken}, failed (exit {:?}): {}",
                        next.exit,
                        printable(&bytes[prompt.input..next.input])
                    );
                }
            }
            prompt = next;
        }
        eprintln!(
            "MEASURE pastes_after_a_resize woken {woken}: failed {failed}/{runs}, prompt drawn \
             again on the wake {redrawn}"
        );
        if woken {
            assert_eq!(failed, 0, "a woken readline takes every paste whole");
        }
    }
}

/// The directory an OSC 7 between `A` and `B` of `prompt` reports (`file://HOST/PATH`, the path
/// percent-encoded): fish's.
fn osc7_directory(session: &Session, prompt: &Prompt) -> Option<String> {
    let bytes = session.bytes();
    let region = &bytes[prompt.at..prompt.input];
    let start = find(region, b"\x1b]7;file://")? + 11;
    let end = find(&region[start..], b"\x1b\\")?;
    let uri = &region[start..start + end];
    let path = &uri[uri.iter().position(|b| *b == b'/')?..];
    let mut out = Vec::new();
    let mut at = 0;
    while at < path.len() {
        if path[at] == b'%' {
            let hex = std::str::from_utf8(path.get(at + 1..at + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(path[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// fish at Prompt level (`prompt.fish`; its Full-level kernel is not adopted, K.md): `A` with
/// `$status` and the type-ahead count, the directory as OSC 7, then `B`, the user's prompt
/// between them (shown when a session falls back to Raw level) and no right prompt after them,
/// bracketed paste on, `C` at `fish_preexec`; one nonce for the session, in no program's
/// environment; multi-line text as one paste; a run that defines a prompt of its own, wrapped
/// and called at the next prompt; background output after the prompt; Ctrl-C; type-ahead
/// dropped and counted. POSIX; a machine without fish prints `SKIP`.
#[test]
fn fish_marks_its_prompt() {
    if windows() {
        eprintln!("SKIP: fish runs at Prompt level on POSIX hosts");
        return;
    }
    let Some(fish) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("fish"))
        .find(|path| path.is_file())
    else {
        eprintln!("SKIP: fish is not installed on this machine");
        return;
    };
    // The user's prompt, autoloaded as most fish users have it, prints and has a side effect.
    let setup = |home: &Path| {
        let config = home.join(".config/fish");
        std::fs::create_dir_all(config.join("functions")).expect("dir");
        std::fs::write(
            config.join("config.fish"),
            "echo ck-startup-output\nfunction ck_greet; echo ck-greeting; end\n\
             function fish_right_prompt; echo -n ck-right; end\n",
        )
        .expect("config");
        std::fs::write(
            config.join("functions/fish_prompt.fish"),
            "function fish_prompt\n    set -g ck_user_prompt_ran 1\n    echo -n 'ck-prompt> '\nend\n",
        )
        .expect("prompt");
    };
    let Some((session, first)) = Session::start(&fish, &["-i"], &setup) else { return };
    let start = session.bytes();
    assert!(visible(&start[..first.at]).contains("ck-startup-output"));
    evidence("fish first prompt", &start[first.at..first.input]);
    assert_eq!(
        visible(&start[first.at..first.input]).trim(),
        "ck-prompt>",
        "the user's prompt between A and B"
    );
    let nonce = first.nonce.clone().expect("fish's prompt carries the session's nonce");
    let dir = osc7_directory(&session, &first).expect("a directory");
    assert_eq!(Path::new(&dir), session.work.as_path(), "OSC 7 names the directory");
    quiet(&session, Duration::from_millis(300));
    let drawn = session.bytes();
    evidence("fish after its first prompt", &drawn[first.input..]);
    eprintln!(
        "MEASURE fish_carriage_returns_after_the_first_prompt {}",
        drawn[first.input..].iter().filter(|&&byte| byte == b'\r').count()
    );
    assert!(find(&drawn, b"\x1b[?2004h").is_some(), "bracketed paste is on");
    assert!(!visible(&drawn[first.input..]).contains("ck-right"), "no right prompt after B");

    let (two, between) = session.run(&first, &paste("echo ck-a\necho ck-b; ck_greet"));
    evidence("fish two lines", &between);
    let execute: Vec<usize> = scan(&between, 0)
        .into_iter()
        .filter(|(_, _, m)| matches!(m, Some(Marker::Execute { .. })))
        .map(|(_, end, _)| end)
        .collect();
    assert!(!execute.is_empty(), "C after the accepted line");
    let output = visible(&between[execute[0]..]);
    assert!(
        output.contains("ck-a") && output.contains("ck-b") && output.contains("ck-greeting"),
        "{output}"
    );
    assert_eq!(two.exit, Some(0));
    assert_eq!(two.nonce.as_deref(), Some(nonce.as_str()), "one nonce for the session");
    eprintln!("MEASURE fish_execute_markers_for_two_lines {}", execute.len());

    let (shown, between) = session.run(
        &two,
        &paste(&format!("echo ck-env=(env | grep -c {nonce}) ck-user=$ck_user_prompt_ran")),
    );
    let text = visible(&between);
    assert!(text.contains("ck-env=0"), "the nonce in no environment: {text}");
    assert!(text.contains("ck-user=1"), "the user's prompt runs: {text}");
    let (failed, _) = session.run(&shown, &paste("false"));
    assert_eq!(failed.exit, Some(1));
    let (three, _) = session.run(&failed, &paste("sh -c 'exit 3'"));
    assert_eq!(three.exit, Some(3));

    let (themed, _) = session.run(
        &three,
        &paste("function fish_prompt; set -g ck_prompt_ran 1; echo -n 'ck-theme> '; end"),
    );
    let (after_theme, between) = session.run(&themed, &paste("echo ck-ran=$ck_prompt_ran"));
    assert!(visible(&between).contains("ck-ran=1"), "the run's prompt runs: {}", visible(&between));
    let region = visible(&session.bytes()[after_theme.at..after_theme.input]);
    assert_eq!(region.trim(), "ck-theme>", "and wrapped: drawn between the markers");
    assert_eq!(after_theme.nonce.as_deref(), Some(nonce.as_str()));

    // A prompt of two lines (a theme's status line above it) is drawn between the markers whole.
    let (two_lines, _) = session
        .run(&after_theme, &paste("function fish_prompt; echo ck-status; echo -n 'ck-two> '; end"));
    let (after_two, _) = session.run(&two_lines, &paste("true"));
    let region = visible(&session.bytes()[after_two.at..after_two.input]);
    assert!(
        region.contains("ck-status") && region.trim_end().ends_with("ck-two>"),
        "both lines between the markers: {region:?}"
    );

    let (background, between) = session.run(&after_two, &paste("sh -c 'sleep 2; echo ck-bg' &"));
    let (_, executes, _) = scan(&between, 0)
        .into_iter()
        .find(|(_, _, m)| matches!(m, Some(Marker::Execute { .. })))
        .expect("C after the accepted line");
    assert!(!visible(&between[executes..]).contains("ck-bg"), "the run ends at once");
    let bg = session.wait_text(background.input, "ck-bg", TIMEOUT);
    // fish draws its prompt again after the job's output (its markers again, with the nonce).
    quiet(&session, Duration::from_millis(500));
    evidence("fish background", &session.bytes()[background.input..bg + 5]);
    let execute = |from: usize| session.wait_text(from, "\x1b]7711;C;", TIMEOUT);

    let started = session.bytes().len();
    session.type_bytes(&paste("sleep 60"));
    let running = execute(started);
    std::thread::sleep(Duration::from_millis(1500));
    let sent = Instant::now();
    session.type_bytes(b"\x03");
    let interrupted = session.prompt(running, TIMEOUT);
    eprintln!(
        "MEASURE fish_interrupt_to_prompt_ms {} exit {:?}",
        sent.elapsed().as_millis(),
        interrupted.exit
    );
    assert!(sent.elapsed() < Duration::from_secs(15), "Ctrl-C ended the program");

    // Type-ahead: a line typed into `sleep`, which reads nothing, is dropped at the prompt.
    quiet(&session, Duration::from_millis(300));
    let started = session.bytes().len();
    session.type_bytes(&paste("sleep 2"));
    let running = execute(started);
    std::thread::sleep(Duration::from_millis(500));
    session.type_bytes(b"echo ck-typed-ahead\r");
    let after = session.prompt(running, TIMEOUT);
    eprintln!("MEASURE fish_type_ahead_discarded {} (typed 20)", after.discarded);
    // `echo ck-typed-ahead` and Enter: 20 bytes, every one of them counted.
    assert_eq!(after.discarded, 20, "the type-ahead count");
    // The next run ends at its own prompt: had fish kept the typed line, it would have run it
    // first, between this prompt and that one.
    let (next, _) = session.run(&after, &paste("echo ck-next"));
    let shown = visible(&session.bytes()[after.input..next.at]);
    evidence("fish after type-ahead", &session.bytes()[after.input..next.at]);
    assert!(shown.contains("ck-next"), "{shown:?}");
    assert!(!shown.contains("ck-typed-ahead"), "the typed-ahead line never runs: {shown:?}");

    let (root, _) = session.run(&next, &paste("cd /tmp"));
    assert_eq!(osc7_directory(&session, &root).as_deref(), Some("/tmp"));
    session.type_bytes(&paste("exit 3"));
    assert!(matches!(session.pty.wait(TIMEOUT), Ok(Some(ExitStatus::Code(3)))));
}
