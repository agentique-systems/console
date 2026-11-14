//! POSIX shells driven through pipes: bash, zsh and fish started from their injection plan
//! with `-i`, fed commands on standard input (WP M1-06; spec §5.4, §14.1 "PTY integration").
//!
//! These tests need no pseudoterminal, so they run on every platform that has the shell:
//! bash runs on the development machine (Git Bash) and on Linux and macOS in CI; zsh and
//! fish are not installed on the development machine and print a visible `SKIP:` line there
//! (**unverified, pending CI**). The ConPTY tests in `tests/live` cover what pipes cannot:
//! line editing, Ctrl-C, and the exact position of markers in one output stream.
//!
//! With pipes a shell writes prompts to standard error and command output to standard
//! output, so the order of markers across the two streams is unknown; the tests look at each
//! kind of marker in the order it arrived.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use console_shell::{
    AuthOutcome, AuthState, BootstrapToken, InjectionPlan, InjectionRequest, IntegrationLevel,
    PoisonReason, REKEY_SOURCE_ENV, SessionAuth, ShellKind, VerifiedMarker, is_reserved_env,
    plan_injection, remote_install_snippet,
};

mod support;

const TIMEOUT: Duration = Duration::from_secs(100);

/// The shell's executable, or `None` after a visible skip line.
fn shell(name: &str) -> Option<PathBuf> {
    let found = if support::on_windows() && name == "bash" {
        Some(support::git_bash())
    } else {
        support::on_path(name)
    }
    .filter(|path| path.is_file());
    if found.is_none() {
        eprintln!("SKIP: {name} is not installed on this machine; its piped test did not run.");
    }
    found
}

/// A temporary home directory with the plan's files written below `integration`.
struct Session {
    home: tempfile::TempDir,
    token: BootstrapToken,
    plan: InjectionPlan,
}

impl Session {
    fn new(kind: ShellKind, program: PathBuf, args: &[&str], env: &[(&str, &str)]) -> Session {
        let home = tempfile::Builder::new().prefix("cs-piped-").tempdir().expect("temp dir");
        let token = BootstrapToken::generate().expect("random source");
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let env: Vec<(String, String)> =
            env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let integration_dir = home.path().join("integration");
        let plan = plan_injection(&InjectionRequest {
            shell: kind,
            program: program.to_str().expect("UTF-8"),
            args: &args,
            env: &env,
            token: &token,
            integration_dir: &integration_dir,
        });
        for (path, bytes) in &plan.files {
            assert!(path.starts_with(&integration_dir), "{} is outside", path.display());
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            std::fs::write(path, bytes).expect("write plan file");
        }
        Session { home, token, plan }
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.home.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        std::fs::write(path, text).expect("write file");
    }

    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.home.path().join(relative)).unwrap_or_default()
    }

    /// Starts the planned shell, writes `input` to it, and collects both output streams.
    fn drive(&self, extra_env: &[(&str, &str)], input: &str) -> Streams {
        let mut command = Command::new(&self.plan.program);
        command.args(&self.plan.args);
        self.run(command, extra_env, input)
    }

    /// Runs `command` in this home directory with `input` on standard input.
    fn run(&self, mut command: Command, extra_env: &[(&str, &str)], input: &str) -> Streams {
        // Like the session host: no variable that Console reserves is passed on (spec §6.6).
        for (name, _) in std::env::vars_os() {
            if is_reserved_env(&name.to_string_lossy()) {
                command.env_remove(name);
            }
        }
        for name in [
            "PROMPT_COMMAND",
            "PS0",
            "PS1",
            "ENV",
            "BASH_ENV",
            "ZDOTDIR",
            "XDG_DATA_DIRS",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "HISTFILE",
            "HISTCONTROL",
            "HISTIGNORE",
            "SHLVL",
        ] {
            command.env_remove(name);
        }
        command
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("TERM", "xterm-256color")
            .envs(extra_env.iter().copied())
            .envs(self.plan.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .current_dir(self.home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        support::no_window(&mut command);
        let mut child = command.spawn().expect("start the shell");
        let mut stdin = child.stdin.take().expect("stdin");
        let text = input.to_owned();
        let writer = std::thread::spawn(move || {
            // The shell may exit before it has read everything.
            let _ = stdin.write_all(text.as_bytes());
        });
        let mut stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let out = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            bytes
        });
        let err = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            bytes
        });
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match child.try_wait().expect("wait for the shell") {
                Some(_) => break,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the shell did not exit within {TIMEOUT:?}");
                }
                None => std::thread::sleep(Duration::from_millis(25)),
            }
        }
        writer.join().expect("writer thread");
        let streams = Streams {
            out: out.join().expect("stdout thread"),
            err: err.join().expect("stderr thread"),
        };
        streams.assert_secrets_confined(&self.token);
        streams
    }

    fn home_name(&self) -> String {
        self.home.path().file_name().expect("name").to_string_lossy().into_owned()
    }
}

struct Streams {
    out: Vec<u8>,
    err: Vec<u8>,
}

/// The payload of every complete OSC in `bytes` (`ESC ] payload (BEL | ESC \)`).
fn scan_osc(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(offset) = bytes[at..].windows(2).position(|pair| pair == b"\x1b]") {
        let body = at + offset + 2;
        let end = (body..bytes.len())
            .find(|&i| bytes[i] == 0x07 || (bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\')));
        match end {
            Some(end) => {
                found.push(bytes[body..end].to_vec());
                at = end + 1;
            }
            None => break,
        }
    }
    found
}

impl Streams {
    fn text(&self) -> String {
        format!(
            "--- stdout ---\n{}\n--- stderr ---\n{}",
            String::from_utf8_lossy(&self.out).replace('\u{1b}', "\\e"),
            String::from_utf8_lossy(&self.err).replace('\u{1b}', "\\e")
        )
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out).into_owned()
    }

    /// Every OSC payload of both streams, standard output first.
    fn oscs(&self) -> Vec<String> {
        scan_osc(&self.out)
            .into_iter()
            .chain(scan_osc(&self.err))
            .map(|payload| String::from_utf8_lossy(&payload).into_owned())
            .collect()
    }

    /// What a controller makes of the session: every OSC 7711 payload of both streams fed to
    /// one [`SessionAuth`], standard output first, and the state afterwards. The hello is
    /// written to standard output before anything else, so this order keeps it first.
    fn replay(&self, token: &BootstrapToken) -> (Vec<AuthOutcome>, AuthState) {
        let mut auth = SessionAuth::new(token.clone());
        let outcomes = scan_osc(&self.out)
            .into_iter()
            .chain(scan_osc(&self.err))
            .filter_map(|payload| Some(auth.accept(payload.strip_prefix(b"7711;")?)))
            .collect();
        (outcomes, auth.state())
    }

    /// The verified markers of both streams, standard output first.
    fn verified(&self, token: &BootstrapToken) -> Vec<VerifiedMarker> {
        self.replay(token)
            .0
            .into_iter()
            .filter_map(|outcome| match outcome {
                AuthOutcome::Verified(marker) => Some(marker),
                AuthOutcome::Rejected(_) | AuthOutcome::Poisoned(_) => None,
            })
            .collect()
    }

    /// The nonces that hellos under `token` announce, read from the raw streams.
    fn announced_nonces(&self, token: &BootstrapToken) -> Vec<String> {
        let head = format!("7711;{};H;", token.as_hex());
        scan_osc(&self.out)
            .into_iter()
            .chain(scan_osc(&self.err))
            .filter_map(|payload| {
                let text = String::from_utf8_lossy(&payload).into_owned();
                let rest = text.strip_prefix(&head)?;
                Some(rest.split(';').find_map(|field| field.strip_prefix("n="))?.to_owned())
            })
            .collect()
    }

    /// Neither secret appears anywhere but in its place inside an OSC 7711: the token as the
    /// first field of a hello, a nonce as the `n=` argument of that hello and as the first
    /// field of the markers after it.
    fn assert_secrets_confined(&self, token: &BootstrapToken) {
        let nonces = self.announced_nonces(token);
        let everything =
            format!("{}{}", String::from_utf8_lossy(&self.out), String::from_utf8_lossy(&self.err));
        let hello = format!("\u{1b}]7711;{};H;", token.as_hex());
        assert_eq!(
            everything.matches(token.as_hex()).count(),
            everything.matches(&hello).count(),
            "the bootstrap token appears outside the hello"
        );
        for nonce in nonces {
            let marker = format!("\u{1b}]7711;{nonce};");
            let announced = format!(";n={nonce}\u{1b}\\");
            assert_eq!(
                everything.matches(&nonce).count(),
                everything.matches(&marker).count() + everything.matches(&announced).count(),
                "a session nonce appears outside OSC 7711"
            );
        }
    }
}

fn commands(markers: &[VerifiedMarker]) -> Vec<Option<String>> {
    markers
        .iter()
        .filter_map(|marker| match marker {
            VerifiedMarker::OutputStart { command, .. } => Some(command.clone()),
            _ => None,
        })
        .collect()
}

fn exits(markers: &[VerifiedMarker]) -> Vec<Option<i32>> {
    markers
        .iter()
        .filter_map(|marker| match marker {
            VerifiedMarker::CommandEnd { exit } => Some(*exit),
            _ => None,
        })
        .collect()
}

fn cwds(markers: &[VerifiedMarker]) -> Vec<String> {
    markers
        .iter()
        .filter_map(|marker| match marker {
            VerifiedMarker::Cwd(cwd) => Some(cwd.clone()),
            _ => None,
        })
        .collect()
}

fn hellos(markers: &[VerifiedMarker]) -> Vec<(String, IntegrationLevel)> {
    markers
        .iter()
        .filter_map(|marker| match marker {
            VerifiedMarker::Hello { shell, level, version, .. } => {
                assert_eq!(version, console_shell::INTEGRATION_VERSION);
                Some((shell.clone(), *level))
            }
            _ => None,
        })
        .collect()
}

fn count(markers: &[VerifiedMarker], wanted: &VerifiedMarker) -> usize {
    markers.iter().filter(|marker| *marker == wanted).count()
}

fn some(commands: &[&str]) -> Vec<Option<String>> {
    commands.iter().map(|command| Some((*command).to_owned())).collect()
}

const BASH_INPUT: &str = "echo con''sole-hi\n\
$BASH -c 'exit 7'\n\
\n\
cd integration\n\
false | true | $BASH -c 'exit 3'\n\
echo \"statuses=${PIPESTATUS[*]}.\"\n\
echo \"child=$($BASH -c 'echo ${CONSOLE_BOOTSTRAP_TOKEN:-none}') login=${CONSOLE_BASH_LOGIN:-none}\"\n\
exit\n";

fn assert_bash_session(session: &Session, streams: &Streams) {
    let markers = streams.verified(&session.token);
    assert_eq!(
        hellos(&markers),
        [("bash".to_owned(), IntegrationLevel::Full)],
        "{}",
        streams.text()
    );
    assert_eq!(
        commands(&markers),
        some(&[
            "echo con''sole-hi",
            "$BASH -c 'exit 7'",
            "cd integration",
            "false | true | $BASH -c 'exit 3'",
            "echo \"statuses=${PIPESTATUS[*]}.\"",
            "echo \"child=$($BASH -c 'echo ${CONSOLE_BOOTSTRAP_TOKEN:-none}') login=${CONSOLE_BASH_LOGIN:-none}\"",
            "exit",
        ]),
        "{}",
        streams.text()
    );
    // `exit` never returns to a prompt, so it has no end marker.
    assert_eq!(
        exits(&markers),
        [Some(0), Some(7), Some(0), Some(3), Some(0), Some(0)],
        "{}",
        streams.text()
    );
    // One prompt at the start, one after each of the six commands, one after the empty line.
    assert_eq!(count(&markers, &VerifiedMarker::PromptStart), 8, "{}", streams.text());
    assert_eq!(count(&markers, &VerifiedMarker::InputStart), 8, "{}", streams.text());
    let cwds = cwds(&markers);
    assert_eq!(cwds.len(), 8);
    assert!(cwds[0].ends_with(&session.home_name()), "{cwds:?}");
    assert!(cwds[7].ends_with(&format!("{}/integration", session.home_name())), "{cwds:?}");
    // The statuses of a pipeline survive the hooks that run between two commands.
    assert!(streams.stdout().contains("statuses=1 0 3."), "{}", streams.text());
    assert!(streams.stdout().contains("console-hi"));
    assert!(streams.stdout().contains("child=none login=none"), "{}", streams.text());
    // Only the verified channel: no OSC 133 next to it (ADR-008 decision 1).
    assert!(streams.oscs().iter().all(|osc| !osc.starts_with("133;")), "{:?}", streams.oscs());
}

/// bash, non-login: the plan's init file loads `~/.bashrc` once and reports every boundary.
#[test]
fn bash_interactive() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Bash, program, &["-i"], &[]);
    session.write(".bashrc", "echo bashrc >> ~/loads.txt\n");
    session.write(".bash_profile", "echo bash_profile >> ~/loads.txt\n");
    let streams = session.drive(&[], BASH_INPUT);
    assert_bash_session(&session, &streams);
    assert_eq!(session.read("loads.txt"), "bashrc\n");
}

/// bash asked to be a login shell: the first of the login files is loaded, once, and
/// `~/.bashrc` is not (bash itself would not read it either).
#[test]
fn bash_login() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Bash, program, &["--login", "-i"], &[]);
    session.write(".bashrc", "echo bashrc >> ~/loads.txt\n");
    session.write(".bash_login", "echo bash_login >> ~/loads.txt\n");
    session.write(".profile", "echo profile >> ~/loads.txt\n");
    let streams = session.drive(&[], BASH_INPUT);
    assert_bash_session(&session, &streams);
    assert_eq!(session.read("loads.txt"), "bash_login\n");
}

/// The hook for bash older than 4.4 (a `DEBUG` trap), forced on whatever bash is installed.
#[test]
fn bash_debug_trap_hook() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Bash, program, &["-i"], &[]);
    let streams = session.drive(&[("CONSOLE_BASH_HOOK", "debug")], BASH_INPUT);
    assert_bash_session(&session, &streams);
}

/// Spec §5.4 rule 6: a line that history did not record is not guessed.
#[test]
fn bash_does_not_guess_a_line_hidden_from_history() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Bash, program, &["-i"], &[]);
    let input = "echo one\n echo hidden\necho one\nexit\n";
    let streams = session.drive(&[("HISTCONTROL", "ignorespace")], input);
    let markers = streams.verified(&session.token);
    assert_eq!(
        commands(&markers),
        [Some("echo one".to_owned()), None, Some("echo one".to_owned()), Some("exit".to_owned())],
        "{}",
        streams.text()
    );
    assert_eq!(exits(&markers), [Some(0), Some(0), Some(0)]);
}

/// The remote install snippet (spec §5.4 "Remote shells"), pasted into bash twice: it writes
/// the script, adds one line to `~/.bashrc`, and an interactive bash then reports on the open
/// channel (OSC 133 with `aid`, OSC 7) and never on OSC 7711.
#[test]
fn bash_remote_snippet_installs_the_open_channel() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Unknown, program.clone(), &[], &[]);
    assert_eq!(session.plan.level, IntegrationLevel::None);
    session.write(".bashrc", "# the user's own file\n");
    let snippet = remote_install_snippet(ShellKind::Bash).expect("snippet");
    for _ in 0..2 {
        // Pasted into a shell: here, read from standard input by a non-interactive bash.
        let streams = session.run(Command::new(&program), &[], &snippet);
        assert!(streams.oscs().is_empty(), "a non-interactive shell reports nothing");
    }
    let rc = session.read(".bashrc");
    assert!(rc.starts_with("# the user's own file\n"), "{rc}");
    assert_eq!(rc.matches("console/console.bash").count(), 2, "one line, added once: {rc}");
    let installed = session.read(".config/console/console.bash");
    assert!(snippet.contains(&installed) && installed.contains("__console_precmd"));

    let mut command = Command::new(&program);
    command.arg("-i");
    let streams = session.run(command, &[], "echo con''sole-hi\n$BASH -c 'exit 7'\nexit\n");
    let oscs = streams.oscs();
    let aid = oscs
        .iter()
        .find_map(|osc| osc.strip_prefix("133;A;aid="))
        .unwrap_or_else(|| panic!("no 133;A with aid: {}", streams.text()))
        .to_owned();
    assert!(!aid.is_empty() && aid.bytes().all(|b| b.is_ascii_digit()), "{aid}");
    let of = |prefix: &str| -> Vec<String> {
        oscs.iter().filter(|osc| osc.starts_with(prefix)).cloned().collect()
    };
    assert_eq!(of("133;A"), vec![format!("133;A;aid={aid}"); 3]);
    assert_eq!(of("133;B"), vec![format!("133;B;aid={aid}"); 3]);
    assert_eq!(of("133;C"), vec![format!("133;C;aid={aid}"); 3]);
    assert_eq!(of("133;D"), [format!("133;D;0;aid={aid}"), format!("133;D;7;aid={aid}")]);
    let directories = of("7;file://");
    assert_eq!(directories.len(), 3);
    assert!(directories[0].ends_with(&session.home_name()), "{directories:?}");
    assert!(oscs.iter().all(|osc| !osc.starts_with("7711;")), "{oscs:?}");
}

/// zsh through the wrapper `ZDOTDIR`. **Unverified, pending CI** (zsh is not installed on the
/// development machine).
#[test]
fn zsh_interactive() {
    let Some(program) = shell("zsh") else { return };
    let session = Session::new(ShellKind::Zsh, program, &["-i"], &[]);
    session.write(".zshenv", "echo zshenv >> ~/loads.txt\n");
    // A precmd function of the user's, which runs after Console's: it must find the
    // statuses of the user's pipeline, as without Console.
    session.write(
        ".zshrc",
        "echo zshrc >> ~/loads.txt\n\
         see() { print \"user ps=[$pipestatus] ?=$?\" >> ~/seen.txt }\n\
         precmd_functions+=(see)\n",
    );
    session.write(".zprofile", "echo zprofile >> ~/loads.txt\n");
    let input = "echo con''sole-hi\n\
        sh -c 'exit 7'\n\
        cd integration\n\
        false | true | sh -c 'exit 3'\n\
        echo \"statuses=${pipestatus[*]}.\"\n\
        echo \"child=$(zsh -c 'echo ${CONSOLE_BOOTSTRAP_TOKEN:-none}') zdotdir=${ZDOTDIR:-unset}\"\n\
        exit\n";
    let streams = session.drive(&[], input);
    let markers = streams.verified(&session.token);
    assert_eq!(
        hellos(&markers),
        [("zsh".to_owned(), IntegrationLevel::Full)],
        "{}",
        streams.text()
    );
    assert_eq!(
        commands(&markers),
        some(&[
            "echo con''sole-hi",
            "sh -c 'exit 7'",
            "cd integration",
            "false | true | sh -c 'exit 3'",
            "echo \"statuses=${pipestatus[*]}.\"",
            "echo \"child=$(zsh -c 'echo ${CONSOLE_BOOTSTRAP_TOKEN:-none}') zdotdir=${ZDOTDIR:-unset}\"",
            "exit",
        ]),
        "{}",
        streams.text()
    );
    assert_eq!(
        exits(&markers),
        [Some(0), Some(7), Some(0), Some(3), Some(0), Some(0)],
        "{}",
        streams.text()
    );
    assert_eq!(count(&markers, &VerifiedMarker::PromptStart), 7, "{}", streams.text());
    assert!(streams.stdout().contains("statuses=1 0 3."), "{}", streams.text());
    let cwds = cwds(&markers);
    assert!(cwds.last().expect("W").ends_with("/integration"), "{cwds:?}");
    // The user's files loaded once each, in zsh's order, and ZDOTDIR is the user's again.
    assert_eq!(session.read("loads.txt"), "zshenv\nzshrc\n");
    assert!(streams.stdout().contains("child=none zdotdir=unset"), "{}", streams.text());
    assert!(
        session.read("seen.txt").contains("user ps=[1 0 3] ?=3"),
        "{}",
        session.read("seen.txt")
    );
    assert!(streams.oscs().iter().all(|osc| !osc.starts_with("133;")), "{:?}", streams.oscs());
}

/// fish through the vendor snippet in `XDG_DATA_DIRS`. **Unverified, pending CI** (fish is not
/// installed on the development machine). fish does not run its prompt and command events
/// for input read from a pipe, so the test emits them itself.
#[test]
fn fish_interactive() {
    let Some(program) = shell("fish") else { return };
    let session = Session::new(ShellKind::Fish, program, &["-i"], &[]);
    let input = "echo \"nonce=[$CONSOLE_BOOTSTRAP_TOKEN] inject=[$CONSOLE_FISH_INJECT] xdg=[$XDG_DATA_DIRS]\"\n\
        functions -q __console_preexec __console_postexec __console_prompt; and echo handlers-ok\n\
        emit fish_preexec 'echo hi'\n\
        true\n\
        emit fish_postexec 'echo hi'\n\
        emit fish_prompt\n\
        exit\n";
    let streams = session.drive(&[], input);
    let markers = streams.verified(&session.token);
    assert_eq!(
        hellos(&markers),
        [("fish".to_owned(), IntegrationLevel::Full)],
        "{}",
        streams.text()
    );
    assert!(streams.stdout().contains("nonce=[] inject=[] xdg=[]"), "{}", streams.text());
    assert!(streams.stdout().contains("handlers-ok"), "{}", streams.text());
    assert_eq!(session.plan.args, ["--features", "no-mark-prompt", "-i"]);
    assert!(commands(&markers).contains(&Some("echo hi".to_owned())), "{}", streams.text());
    assert!(count(&markers, &VerifiedMarker::PromptStart) >= 1, "{}", streams.text());
    // With the native prompt marks switched off, the verified channel is the only one.
    assert!(streams.oscs().iter().all(|osc| !osc.starts_with("133;")), "{:?}", streams.oscs());
    assert!(exits(&markers).contains(&Some(0)), "{}", streams.text());
    assert!(
        cwds(&markers).iter().any(|cwd| cwd.ends_with(&session.home_name())),
        "{}",
        streams.text()
    );
}

// ---------------------------------------------------------------------------------------
// Rekey at hello (WP M1-15, ADR-008 Amendment B). bash runs on the development machine;
// zsh and fish print a visible SKIP line there (unverified, pending CI).
// ---------------------------------------------------------------------------------------

/// Commands that list what a child process would inherit and what the shell shows of its
/// own variables where the design hides the nonce. Any appearance of a secret outside
/// OSC 7711 fails [`Streams::assert_secrets_confined`], which every run ends with.
fn listing_input(kind: ShellKind) -> &'static str {
    match kind {
        // `set` and `declare -p` list the nonce variable in bash (accepted, ADR-008
        // Amendment A); what a child inherits is the environment.
        ShellKind::Bash => "env\nexport -p\n$BASH -c env\nexit\n",
        // zsh hides the value from listings (`typeset -H`).
        ShellKind::Zsh => "env\nexport -p\ntypeset\nzsh -c env\nexit\n",
        // fish lists it with `set` (accepted); `set -x` is what a child inherits.
        _ => "env\nset -x\nfish -c env\nexit\n",
    }
}

/// Required test 4 through pipes: the hello announces a nonce that is not the token, a
/// second session gets another one, and no variable of Console's is in the environment of a
/// child process.
fn two_sessions_have_two_nonces_and_a_clean_environment(name: &str, kind: ShellKind) {
    let mut nonces = Vec::new();
    for _ in 0..2 {
        let Some(program) = shell(name) else { return };
        let session = Session::new(kind, program, &["-i"], &[]);
        let streams = session.drive(&[], listing_input(kind));
        let (outcomes, state) = streams.replay(&session.token);
        assert_eq!(state, AuthState::Verified, "{}", streams.text());
        assert!(
            matches!(outcomes.first(), Some(AuthOutcome::Verified(VerifiedMarker::Hello { .. }))),
            "the hello is the first sequence: {}",
            streams.text()
        );
        assert_eq!(hellos(&streams.verified(&session.token)).len(), 1, "{}", streams.text());
        let announced = streams.announced_nonces(&session.token);
        assert_eq!(announced.len(), 1, "{}", streams.text());
        assert_ne!(announced[0], session.token.as_hex());
        assert!(announced[0].len() == 32 && announced[0].bytes().all(|b| b.is_ascii_hexdigit()));
        // The listings ran, and show nothing of Console's: the script took its launch
        // variables out of the environment, the token first.
        assert!(streams.stdout().contains("HOME="), "{}", streams.text());
        assert!(!streams.stdout().contains("CONSOLE_"), "{}", streams.text());
        nonces.push(announced[0].clone());
    }
    assert_ne!(nonces[0], nonces[1], "every session makes its own nonce");
}

#[test]
fn bash_two_sessions_have_two_nonces_and_a_clean_environment() {
    two_sessions_have_two_nonces_and_a_clean_environment("bash", ShellKind::Bash);
}

/// **Unverified, pending CI** (zsh is not installed on the development machine).
#[test]
fn zsh_two_sessions_have_two_nonces_and_a_clean_environment() {
    two_sessions_have_two_nonces_and_a_clean_environment("zsh", ShellKind::Zsh);
}

/// **Unverified, pending CI** (fish is not installed on the development machine).
#[test]
fn fish_two_sessions_have_two_nonces_and_a_clean_environment() {
    two_sessions_have_two_nonces_and_a_clean_environment("fish", ShellKind::Fish);
}

/// Required test 5 through pipes: without a cryptographic random source (the test switch)
/// a script makes no nonce. It spends the token on a hello without one, which the controller
/// answers with `Poisoned(InvalidHello)`, and sends nothing else on the verified channel; the
/// token has left the environment all the same. For bash and zsh the open channel then
/// carries the markers.
fn without_a_random_source_the_token_is_spent(name: &str, kind: ShellKind) {
    let Some(program) = shell(name) else { return };
    let session = Session::new(kind, program, &["-i"], &[]);
    let streams = session.drive(&[(REKEY_SOURCE_ENV, "none")], listing_input(kind));
    let (outcomes, state) = streams.replay(&session.token);
    assert_eq!(
        outcomes,
        [AuthOutcome::Poisoned(PoisonReason::InvalidHello)],
        "one sequence on the verified channel, the spent token: {}",
        streams.text()
    );
    assert_eq!(state, AuthState::Poisoned);
    let spent = format!("7711;{};H;{name};", session.token.as_hex());
    let verified_channel: Vec<String> =
        streams.oscs().into_iter().filter(|osc| osc.starts_with("7711;")).collect();
    assert_eq!(verified_channel.len(), 1);
    assert!(verified_channel[0].starts_with(&spent) && verified_channel[0].ends_with(";none"));
    assert!(streams.announced_nonces(&session.token).is_empty());
    assert!(streams.stdout().contains("HOME="), "{}", streams.text());
    assert!(!streams.stdout().contains("CONSOLE_"), "{}", streams.text());
    if kind != ShellKind::Fish {
        // fish does not run its prompt events for input from a pipe.
        let oscs = streams.oscs();
        for open in ["133;A;aid=", "133;C;aid=", "133;D;0;aid=", "7;file://"] {
            assert!(oscs.iter().any(|osc| osc.starts_with(open)), "no {open}: {oscs:?}");
        }
    }
}

#[test]
fn bash_without_a_random_source_the_token_is_spent() {
    without_a_random_source_the_token_is_spent("bash", ShellKind::Bash);
}

/// **Unverified, pending CI** (zsh is not installed on the development machine).
#[test]
fn zsh_without_a_random_source_the_token_is_spent() {
    without_a_random_source_the_token_is_spent("zsh", ShellKind::Zsh);
}

/// **Unverified, pending CI** (fish is not installed on the development machine).
#[test]
fn fish_without_a_random_source_the_token_is_spent() {
    without_a_random_source_the_token_is_spent("fish", ShellKind::Fish);
}

/// bash older than 5.1 has no `SRANDOM` and reads `/dev/urandom` itself. Forced on whatever
/// bash is installed, so that both sources are run wherever the tests run.
#[test]
fn bash_reads_dev_urandom_where_there_is_no_srandom() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Bash, program, &["-i"], &[]);
    let streams = session.drive(&[(REKEY_SOURCE_ENV, "urandom")], BASH_INPUT);
    assert_bash_session(&session, &streams);
    assert_eq!(streams.replay(&session.token).1, AuthState::Verified);
}

/// Required test 6 through pipes: a shell that only inherited a bootstrap token. The manual
/// install (the remote snippet's script in the user's startup file) never looks at it: no
/// hello, nothing on OSC 7711, the open channel carries the markers, and the token is still
/// where it was (the script is not the one that may spend it).
#[test]
fn bash_manual_install_with_an_inherited_token_says_no_hello() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Unknown, program.clone(), &[], &[]);
    assert_eq!(session.plan.level, IntegrationLevel::None);
    let snippet = remote_install_snippet(ShellKind::Bash).expect("snippet");
    let start = snippet.find("EOF'\n").expect("here-document start") + 5;
    let end = snippet.find("\nCONSOLE_INTEGRATION_EOF\n").expect("here-document end") + 1;
    session.write(".config/console/console.bash", &snippet[start..end]);
    session.write(".bashrc", ". ~/.config/console/console.bash\n");
    let mut command = Command::new(&program);
    command.arg("-i");
    let inherited = session.token.as_hex().to_owned();
    let streams = session.run(
        command,
        &[("CONSOLE_BOOTSTRAP_TOKEN", inherited.as_str()), ("__console_nonce", inherited.as_str())],
        "echo con''sole-hi token=${CONSOLE_BOOTSTRAP_TOKEN:+inherited}\nexit\n",
    );
    assert!(streams.stdout().contains("console-hi token=inherited"), "{}", streams.text());
    let oscs = streams.oscs();
    assert!(oscs.iter().all(|osc| !osc.starts_with("7711;")), "{oscs:?}");
    assert_eq!(streams.replay(&session.token), (Vec::new(), AuthState::Unused));
    for open in ["133;A;aid=", "133;B;aid=", "133;C;aid=", "133;D;0;aid="] {
        assert!(oscs.iter().any(|osc| osc.starts_with(open)), "no {open}: {oscs:?}");
    }
}

/// What a function that the user's prompt code calls finds in `PIPESTATUS` and `$?`.
const BASH_SEE: &str =
    "see() { local r=$? p=\"${PIPESTATUS[*]}\"; echo \"$1 ps=[$p] ?=$r\" >> ~/seen.txt; }\n";

const BASH_PIPELINES: &str =
    "false | true | $BASH -c 'exit 3'\n! true | false\n! false | true\n$BASH -c 'exit 5'\nexit\n";

/// The lines `see` wrote for one caller, without the one from the first prompt.
fn seen(session: &Session, caller: &str) -> Vec<String> {
    let prefix = format!("{caller} ");
    session
        .read("seen.txt")
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
        .skip(1)
        .collect()
}

const BASH_STATUSES: [&str; 4] = ["ps=[1 0 3] ?=3", "ps=[0 1] ?=0", "ps=[1 0] ?=1", "ps=[5] ?=5"];

/// The user's own `PROMPT_COMMAND` (a string, the usual case) sees `$?` and `PIPESTATUS` of
/// the user's command although Console's hook runs before it. On bash 5.1 and later through
/// the array form, on older versions through the pipeline that rebuilds the statuses, so
/// this test covers whichever path the installed bash takes.
#[test]
fn bash_user_prompt_command_sees_pipestatus() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Bash, program, &["-i"], &[]);
    session.write(".bashrc", &format!("{BASH_SEE}PROMPT_COMMAND='see user'\n"));
    let streams = session.drive(&[], BASH_PIPELINES);
    assert_eq!(seen(&session, "user"), BASH_STATUSES, "{}", streams.text());
}

/// The same on the path for bash older than 5.1, forced on whatever bash is installed.
#[test]
fn bash_user_prompt_command_sees_pipestatus_on_the_path_for_older_bash() {
    let Some(program) = shell("bash") else { return };
    let session = Session::new(ShellKind::Bash, program, &["-i"], &[]);
    session.write(".bashrc", &format!("{BASH_SEE}PROMPT_COMMAND='see user'\n"));
    let streams = session.drive(&[("CONSOLE_BASH_HOOK", "debug")], BASH_PIPELINES);
    assert_eq!(seen(&session, "user"), BASH_STATUSES, "{}", streams.text());
    // The limit of that path: a pipeline of more than eight commands is given back as its
    // result only.
    let session = Session::new(ShellKind::Bash, shell("bash").expect("found above"), &["-i"], &[]);
    session.write(".bashrc", &format!("{BASH_SEE}PROMPT_COMMAND='see user'\n"));
    let nine = "true|true|true|true|true|true|true|true|false\nexit\n";
    let streams = session.drive(&[("CONSOLE_BASH_HOOK", "debug")], nine);
    assert_eq!(seen(&session, "user"), ["ps=[1] ?=1"], "{}", streams.text());
}

/// An array `PROMPT_COMMAND` (bash 5.1 and later): every entry of the user's sees them.
#[test]
fn bash_user_prompt_command_array_sees_pipestatus() {
    let Some(program) = shell("bash") else { return };
    let mut version = Command::new(&program);
    version.args(["-c", "echo $(( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] ))"]);
    version.stdin(Stdio::null()).stderr(Stdio::null());
    support::no_window(&mut version);
    let output = version.output().expect("ask bash for its version");
    let number: u32 = String::from_utf8_lossy(&output.stdout).trim().parse().unwrap_or(0);
    if number < 501 {
        eprintln!("SKIP: bash {number} runs no array PROMPT_COMMAND (5.1 and later do).");
        return;
    }
    let session = Session::new(ShellKind::Bash, program, &["-i"], &[]);
    session.write(".bashrc", &format!("{BASH_SEE}PROMPT_COMMAND=('see one' 'see two')\n"));
    let streams = session.drive(&[], BASH_PIPELINES);
    assert_eq!(seen(&session, "one"), BASH_STATUSES, "{}", streams.text());
    assert_eq!(seen(&session, "two"), BASH_STATUSES, "{}", streams.text());
}
