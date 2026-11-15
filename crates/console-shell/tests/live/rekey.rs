//! Rekey at hello against real shells (WP M1-15; spec §5.4 rule 2, ADR-008 Amendment B).
//!
//! The bootstrap token is in the environment a shell starts with, so whatever runs before
//! the injected script inherits it: a program that a PowerShell profile starts, a program
//! from before bash's launch wrapper. These tests let such a program do its worst and feed
//! the session's output to [`console_shell::SessionAuth`], as a controller does:
//!
//! * a marker it forges with the token is never verified;
//! * a hello it sends after the genuine one poisons the session;
//! * a hello it sends before the genuine one is exposed by the genuine one, which poisons
//!   the session;
//! * after the genuine hello nothing it sends is ever verified.
//!
//! They also cover a system without a cryptographic random source (the script spends the
//! token and the open channel still works), a nested shell that inherited the token (it says
//! no hello), the manual install in a PowerShell profile next to the injected text, and the
//! restated level of bash's and PowerShell's hello.
//!
//! The forging programs are `cmd.exe` running a batch file from the test's home, and bash
//! itself. No test types a secret: what a forger knows, it inherited.

use console_shell::{
    AuthOutcome, AuthState, IntegrationLevel, MarkerError, PoisonReason, REKEY_SOURCE_ENV,
    ShellKind, VerifiedMarker, remote_install_snippet,
};

use crate::flow::osc_texts;
use crate::harness::{
    Home, Options, Osc, START_TIMEOUT, STEP_TIMEOUT, Shell, Target, announced_nonces, briefs, find,
    git_bash, oscs_7711, replay, serial,
};
use crate::powershell::{host_profile_path, policy_refusal, profile_path, skipped_for_policy};

/// The nonce a forger announces. Not a secret: it is written in the forger's own file.
const FORGED: &str = "f0e1d2c3b4a5968778695a4b3c2d1e0f";

/// Two senders under the token: the second hello after a valid one.
const CONFLICT: AuthOutcome = AuthOutcome::Poisoned(PoisonReason::ConflictingHello);

/// A first hello under the token that cannot be accepted.
const INVALID: AuthOutcome = AuthOutcome::Poisoned(PoisonReason::InvalidHello);

macro_rules! for_powershells {
    ($name:ident, $body:path) => {
        mod $name {
            use crate::harness::Target;

            #[test]
            fn pwsh() {
                $body(Target::Pwsh);
            }

            #[test]
            fn windows_powershell() {
                $body(Target::WindowsPowerShell);
            }
        }
    };
}

macro_rules! for_shells {
    ($name:ident, $body:path) => {
        mod $name {
            use crate::harness::Target;

            #[test]
            fn pwsh() {
                $body(Target::Pwsh);
            }

            #[test]
            fn windows_powershell() {
                $body(Target::WindowsPowerShell);
            }

            #[test]
            fn git_bash() {
                $body(Target::GitBash);
            }
        }
    };
}

/// A batch file for `cmd.exe`: a program that uses the bootstrap token it finds in its own
/// environment. `%1` is what to do, `%2` the process id to state in the hello.
///
/// * `steal`: keep the inherited token for later (in a file next to the batch file).
/// * `later`: take the kept token, then forge.
/// * anything else: forge with the inherited token, now.
///
/// Forging is three sequences: a prompt marker under the token, a hello under the token
/// that announces [`FORGED`], and a prompt marker under [`FORGED`].
fn forger_batch() -> String {
    let esc = '\u{1b}';
    [
        "@echo off".to_owned(),
        "if \"%1\"==\"steal\" goto steal".to_owned(),
        "if \"%1\"==\"later\" set /p CONSOLE_BOOTSTRAP_TOKEN=<\"%~dp0stolen.txt\"".to_owned(),
        format!("echo {esc}]7711;%CONSOLE_BOOTSTRAP_TOKEN%;P{esc}\\"),
        format!("echo {esc}]7711;%CONSOLE_BOOTSTRAP_TOKEN%;H;forger;%2;2;full;n={FORGED}{esc}\\"),
        format!("echo {esc}]7711;{FORGED};P{esc}\\"),
        "echo forger-done".to_owned(),
        "goto :eof".to_owned(),
        ":steal".to_owned(),
        ">\"%~dp0stolen.txt\" echo %CONSOLE_BOOTSTRAP_TOKEN%".to_owned(),
        String::new(),
    ]
    .join("\r\n")
}

/// The three sequences of a forger, as a controller sees them: the text of each payload
/// with the token and the nonces replaced by names, and what the controller made of it.
fn outcomes(shell: &Shell) -> Vec<(String, AuthOutcome)> {
    let bytes = shell.cap.snapshot();
    let token = shell.auth.token.as_hex().to_owned();
    let genuine: Vec<String> = announced_nonces(&bytes, &shell.auth.token)
        .into_iter()
        .map(|(_, nonce)| nonce)
        .filter(|nonce| nonce != FORGED)
        .collect();
    replay(&bytes, &shell.auth)
        .0
        .into_iter()
        .map(|(osc, outcome)| {
            let mut text = osc.text().replace(&token, "N0").replace(FORGED, "FORGED");
            for nonce in &genuine {
                text = text.replace(nonce, "N1");
            }
            (text, outcome)
        })
        .collect()
}

fn is_input_start(osc: &Osc) -> bool {
    osc.payload.starts_with(b"7711;") && osc.payload.ends_with(b";I")
}

fn mismatch() -> AuthOutcome {
    AuthOutcome::Rejected(MarkerError::NonceMismatch)
}

fn forged_hello(pid: u32) -> AuthOutcome {
    AuthOutcome::Verified(VerifiedMarker::Hello {
        shell: "forger".into(),
        pid,
        version: "2".into(),
        level: IntegrationLevel::Full,
    })
}

/// The user's arguments for PowerShell. No policy switch: the profile runs under the machine's
/// own policy, and the harness removes the process-scope policy that the tool running the
/// tests passes down (COMMON.md).
const POWERSHELL_ARGS: &[&str] = &["-NoLogo"];

/// Starts PowerShell with a profile that runs the forger with `arguments`. Returns `None`
/// (after printing why) when the shell is missing, or when the machine's policy refused the
/// profile: then there is no forger, and nothing else is tried.
fn powershell_with_forger(target: Target, arguments: &str) -> Option<(Shell, std::path::PathBuf)> {
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    home.write("forger.cmd", &forger_batch());
    home.write(
        &profile_path(target),
        &format!("& cmd.exe /d /c (Join-Path $env:USERPROFILE 'forger.cmd') {arguments}\n"),
    );
    let options = Options { args: POWERSHELL_ARGS, ..Options::default() };
    let shell = Shell::start(target, home, &options)?;
    // PowerShell runs the profile before the injected text: by the time the genuine hello is
    // there, a refusal of the profile is there too.
    shell.cap.wait_until(shell.left(START_TIMEOUT), |bytes| {
        let hello = find(bytes, b";H;pwsh;").or_else(|| find(bytes, b";H;powershell;"));
        (hello.is_some() || policy_refusal(bytes).is_some()).then_some(())
    });
    if skipped_for_policy(&shell, "the forger it starts") {
        shell.finish();
        return None;
    }
    Some((shell, home_path))
}

/// Types a command in a session that has no verified markers any more and waits until its
/// output and the next prompt are there.
fn run_unverified(shell: &mut Shell, line: &str, expect: &str) {
    let from = shell.cap.snapshot().len();
    shell.type_line(line);
    let answered = shell.wait_text(expect, from, STEP_TIMEOUT);
    shell.until_osc(answered, "the next input start", is_input_start);
}

/// Required test 2, "before": a program that a profile starts inherits the bootstrap token
/// and says hello before the real bootstrap does. It states the shell's process id, which it
/// can look up like any child, so its hello is the first acceptable one: for the length of
/// the start-up it is the verified sender. The genuine hello is then the second hello under
/// the token: the session is poisoned, and nothing is verified again.
fn a_forger_that_says_hello_first_is_exposed_by_the_genuine_hello(target: Target) {
    let _serial = serial();
    let Some((mut shell, _)) = powershell_with_forger(target, "now $PID") else { return };

    shell.wait_auth_state(AuthState::Poisoned);
    let prompt = shell.until_osc(0, "the first input start", is_input_start);
    run_unverified(&mut shell, "echo ('con'+'sole-hi')", "console-hi");

    let seen = outcomes(&shell);
    let pid = match &seen[1].1 {
        AuthOutcome::Verified(VerifiedMarker::Hello { pid, .. }) => *pid,
        other => panic!("the forged hello was the first under the token, got {other:?}: {seen:?}"),
    };
    if target == Target::WindowsPowerShell {
        // Bound to the spawned process, and still accepted: the forger stated that id.
        assert_eq!(Some(pid), shell.auth.pid);
    }
    assert_eq!(
        seen[..3],
        [
            // The token authenticates no marker.
            ("7711;N0;P".to_owned(), mismatch()),
            (format!("7711;N0;H;forger;{pid};2;full;n=FORGED"), forged_hello(pid)),
            // Until the genuine hello arrives, the forger is the verified sender.
            ("7711;FORGED;P".to_owned(), AuthOutcome::Verified(VerifiedMarker::PromptStart)),
        ],
        "{seen:?}"
    );
    // The genuine hello is the fourth sequence, and poisons the session.
    assert!(seen[3].0.starts_with("7711;N0;H;p") && seen[3].0.ends_with(";n=N1"), "{seen:?}");
    assert!(seen.len() > 8, "the shell went on reporting: {seen:?}");
    for (text, outcome) in &seen[3..] {
        assert_eq!(*outcome, CONFLICT, "{text}");
    }
    assert!(prompt.start > 0 && shell.auth_state() == AuthState::Poisoned);
    shell.finish();
}
for_powershells!(
    test02_a_forger_that_says_hello_first_is_exposed_by_the_genuine_hello,
    crate::rekey::a_forger_that_says_hello_first_is_exposed_by_the_genuine_hello
);

/// The same forger without the right process id, where the controller can bind the hello to
/// the process it started (Windows PowerShell): its hello is not accepted even for the
/// length of the start-up. It is still a hello under the token, so the session is poisoned
/// from there on, and the forger never has a verified marker.
#[test]
fn test02_a_forger_with_another_pid_is_never_verified_where_the_hello_is_bound() {
    let _serial = serial();
    let target = Target::WindowsPowerShell;
    let Some((mut shell, _)) = powershell_with_forger(target, "now 1") else { return };
    assert!(shell.auth.pid.is_some(), "the hello of Windows PowerShell is bound");

    shell.wait_auth_state(AuthState::Poisoned);
    shell.until_osc(0, "the first input start", is_input_start);
    run_unverified(&mut shell, "echo ('con'+'sole-hi')", "console-hi");

    let seen = outcomes(&shell);
    assert_eq!(
        seen[..3],
        [
            ("7711;N0;P".to_owned(), mismatch()),
            // Not the process Console started: an invalid hello, and the token is dead.
            ("7711;N0;H;forger;1;2;full;n=FORGED".to_owned(), INVALID),
            ("7711;FORGED;P".to_owned(), INVALID),
        ],
        "{seen:?}"
    );
    assert!(seen.len() > 8, "{seen:?}");
    // The genuine hello after it changes nothing, not even the reason.
    for (text, outcome) in &seen[1..] {
        assert_eq!(*outcome, INVALID, "{text}");
    }
    shell.finish();
}

/// Required test 2, "after": a program that a profile starts inherits the bootstrap token
/// and keeps it. Whatever it does with it after the genuine hello: a marker under the token
/// is not verified, a hello under the token poisons the session, and the nonce it announced
/// is worth nothing.
fn a_forger_that_comes_after_the_genuine_hello_can_only_poison(target: Target) {
    let _serial = serial();
    let Some((mut shell, home_path)) = powershell_with_forger(target, "steal") else { return };

    // The genuine hello is the first: the session is verified and works.
    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    assert_eq!(shell.auth_state(), AuthState::Verified);
    // The profile's child process did inherit the token (it is compared here, not shown).
    let stolen = std::fs::read_to_string(home_path.join("stolen.txt")).expect("the forger ran");
    assert_eq!(stolen.trim(), shell.auth.token.as_hex(), "a profile's child inherits the token");
    assert_eq!(shell.run("echo ('con'+'sole-hi')").exit(), Some(0));

    // Later, from the prompt. The typed line holds no secret: the forger has its own copy.
    let from = shell.cap.snapshot().len();
    shell.type_line("cmd /d /c (Join-Path $env:USERPROFILE 'forger.cmd') later $PID");
    let done = shell.wait_text("forger-done", from, STEP_TIMEOUT);
    shell.until_osc(done, "the next input start", is_input_start);
    run_unverified(&mut shell, "echo ('con'+'sole-two')", "console-two");

    let seen = outcomes(&shell);
    let at = seen.iter().position(|(text, _)| text == "7711;N0;P").expect("the forged marker");
    // Everything up to and including the output start of the forger's command line was the
    // genuine shell's, and verified.
    for (text, outcome) in &seen[..at] {
        assert!(matches!(outcome, AuthOutcome::Verified(_)), "{text}: {outcome:?}");
    }
    assert!(at > 8 && seen[at - 1].0.starts_with("7711;N1;X;"), "{seen:?}");
    let pid = seen[at + 1].0.split(';').nth(4).expect("pid field").to_owned();
    assert_eq!(
        seen[at..at + 3],
        [
            // The token authenticates no marker, and says so like any wrong nonce.
            ("7711;N0;P".to_owned(), mismatch()),
            // A second hello under the token: fail closed.
            (format!("7711;N0;H;forger;{pid};2;full;n=FORGED"), CONFLICT),
            ("7711;FORGED;P".to_owned(), CONFLICT),
        ],
        "{seen:?}"
    );
    // The genuine shell's markers after it are not verified either: the controller cannot
    // tell the two senders apart, so it trusts neither.
    assert!(seen.len() > at + 8, "{seen:?}");
    for (text, outcome) in &seen[at + 3..] {
        assert_eq!(*outcome, CONFLICT, "{text}");
    }
    assert_eq!(shell.auth_state(), AuthState::Poisoned);
    shell.finish();
}
for_powershells!(
    test02_a_forger_that_comes_after_the_genuine_hello_can_only_poison,
    crate::rekey::a_forger_that_comes_after_the_genuine_hello_can_only_poison
);

/// A bash command that forges with the token in the variable `$1`: a prompt marker under
/// it, a hello under it that announces [`FORGED`], and a prompt marker under [`FORGED`].
fn bash_forgery(token_variable: &str) -> String {
    format!(
        "printf '\\033]7711;%s;P\\033\\\\' \"${{{token_variable}:-none}}\"\n\
         printf '\\033]7711;%s;H;forger;%s;2;full;n=%s\\033\\\\' \"${{{token_variable}:-none}}\" \"$$\" {FORGED}\n\
         printf '\\033]7711;%s;P\\033\\\\' {FORGED}\n"
    )
}

/// Required test 3, first half: a program started from `~/.bashrc`. The launch wrapper took
/// the token out of the environment and said hello before it read the file, so the program
/// inherits nothing. What it sends without the token is rejected, and the session stays
/// verified.
#[test]
fn test03_a_program_started_from_bashrc_inherits_no_token_and_forges_nothing() {
    let _serial = serial();
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    home.write("forge.sh", &bash_forgery("CONSOLE_BOOTSTRAP_TOKEN"));
    home.write(
        ".bashrc",
        "\"$BASH\" -c 'echo child=${CONSOLE_BOOTSTRAP_TOKEN:-clean}' >> ~/seen.txt\n\
         \"$BASH\" ~/forge.sh\n",
    );
    let options = Options { args: &["-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };

    // The genuine hello, then the three sequences of the forger, then the first prompt.
    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"]);
    assert_eq!(std::fs::read_to_string(home_path.join("seen.txt")).expect("ran"), "child=clean\n");
    let seen = outcomes(&shell);
    assert!(seen[0].0.starts_with("7711;N0;H;bash;") && seen[0].0.ends_with(";full;n=N1"));
    let texts: Vec<&str> = seen[1..4].iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(texts[0], "7711;none;P");
    assert!(texts[1].starts_with("7711;none;H;forger;"), "{texts:?}");
    assert_eq!(texts[2], "7711;FORGED;P");
    for (text, outcome) in &seen[1..4] {
        assert_eq!(*outcome, mismatch(), "{text}");
    }
    assert_eq!(shell.run("echo con''sole-hi").exit(), Some(0));
    assert_eq!(shell.auth_state(), AuthState::Verified);
    shell.finish();
}

/// Required test 3, second half, "after": a holder of the token from before the launch
/// wrapper (what a system-wide bashrc started, or a launcher that kept its environment; the
/// session variable `CS_HELD` stands for its copy) uses it once the session is running. Its
/// hello is the second under the token: the session is poisoned.
#[test]
fn test03_a_holder_from_before_the_wrapper_can_only_poison_a_running_session() {
    let _serial = serial();
    let home = Home::new();
    home.write("forge.sh", &bash_forgery("CS_HELD"));
    let options =
        Options { args: &["--login", "-i"], leak_token_as: Some("CS_HELD"), ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };
    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    assert_eq!(shell.run("echo con''sole-hi").exit(), Some(0));

    let from = shell.cap.snapshot().len();
    shell.type_line("\"$BASH\" ~/forge.sh; echo forger-d''one");
    let done = shell.wait_text("forger-done", from, STEP_TIMEOUT);
    shell.until_osc(done, "the next input start", is_input_start);
    run_unverified(&mut shell, "echo con''sole-two", "console-two");

    let seen = outcomes(&shell);
    let at = seen.iter().position(|(text, _)| text == "7711;N0;P").expect("the forged marker");
    for (text, outcome) in &seen[..at] {
        assert!(matches!(outcome, AuthOutcome::Verified(_)), "{text}: {outcome:?}");
    }
    assert!(at > 8 && seen[at - 1].0.starts_with("7711;N1;X;"), "{seen:?}");
    assert_eq!(seen[at], ("7711;N0;P".to_owned(), mismatch()), "{seen:?}");
    assert!(seen[at + 1].0.starts_with("7711;N0;H;forger;"), "{seen:?}");
    assert!(seen.len() > at + 6, "{seen:?}");
    for (text, outcome) in &seen[at + 1..] {
        assert_eq!(*outcome, CONFLICT, "{text}");
    }
    assert_eq!(shell.auth_state(), AuthState::Poisoned);
    shell.finish();
}

/// Required test 3, second half, "before": the temp-rooted stand-in for a program that a
/// system-wide bashrc starts. bash reads `/etc/bash.bashrc` before the launch wrapper, with
/// the token still in the environment; that file is the system's and is not touched here.
/// Instead a stage of the test's own runs before the planned shell, in the same
/// environment, says hello with the inherited token, and then becomes the planned shell
/// (`exec`). The wrapper's hello is the second under the token: poisoned.
#[test]
fn test03_a_program_from_before_the_wrapper_that_says_hello_first_is_exposed() {
    let _serial = serial();
    let home = Home::new();
    let stage = home.write(
        "stage.sh",
        &format!("{}exec \"$BASH\" \"$@\"\n", bash_forgery("CONSOLE_BOOTSTRAP_TOKEN")),
    );
    let stage = stage.to_str().expect("UTF-8").to_owned();
    let options = Options { args: &["-i"], run_through: Some(&stage), ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };

    shell.wait_auth_state(AuthState::Poisoned);
    shell.until_osc(0, "the first input start", is_input_start);
    run_unverified(&mut shell, "echo con''sole-hi", "console-hi");

    let seen = outcomes(&shell);
    assert_eq!(seen[0], ("7711;N0;P".to_owned(), mismatch()), "{seen:?}");
    assert!(seen[1].0.starts_with("7711;N0;H;forger;"), "{seen:?}");
    assert!(matches!(seen[1].1, AuthOutcome::Verified(VerifiedMarker::Hello { .. })), "{seen:?}");
    assert_eq!(
        seen[2],
        ("7711;FORGED;P".to_owned(), AuthOutcome::Verified(VerifiedMarker::PromptStart))
    );
    // The wrapper's hello, before any user file: the fourth sequence.
    assert!(seen[3].0.starts_with("7711;N0;H;bash;") && seen[3].0.ends_with(";n=N1"), "{seen:?}");
    assert!(seen.len() > 8, "{seen:?}");
    for (text, outcome) in &seen[3..] {
        assert_eq!(*outcome, CONFLICT, "{text}");
    }
    shell.finish();
}

/// Required test 5: a system without a cryptographic random source (simulated with the test
/// switch). The script never falls back to a weak source, and it does not leave the token
/// alive for whoever inherited it either: it spends it on a hello without a nonce, which the
/// controller answers with `Poisoned(InvalidHello)`. That is the only sequence on the
/// verified channel; the script reports on the open channel, which still works. The token
/// has left the environment all the same.
fn without_a_random_source_the_token_is_spent_and_the_open_channel_works(target: Target) {
    let _serial = serial();
    let (args, hello, probe): (&[&str], &str, &str) = match target {
        Target::GitBash => (
            &["--login", "-i"],
            "echo con''sole-hi",
            "\"$BASH\" -c 'echo child-${CONSOLE_BOOTSTRAP_TOKEN:-clean}-${CONSOLE_REKEY_SOURCE:-clean}'",
        ),
        _ => (
            &[],
            "echo ('con'+'sole-hi')",
            "cmd /d /c \"if defined CONSOLE_BOOTSTRAP_TOKEN (echo child-s^et) else (if defined CONSOLE_REKEY_SOURCE (echo child-s^et) else (echo child-cl^ean-cl^ean))\"",
        ),
    };
    let options = Options { args, env: &[(REKEY_SOURCE_ENV, "none")], ..Options::default() };
    let Some(mut shell) = Shell::start(target, Home::new(), &options) else { return };

    let is_b = |osc: &Osc| osc.text().starts_with("133;B");
    let is_d = |osc: &Osc| osc.text().starts_with("133;D");
    let first = shell.until_osc(0, "the first input start (133;B)", is_b);
    shell.type_line(hello);
    let done = shell.until_osc(first.end, "the command end (133;D)", is_d);
    let next = shell.until_osc(done.end, "the next input start (133;B)", is_b);
    shell.type_line(probe);
    let probed = shell.until_osc(next.end, "the command end (133;D)", is_d);
    let last = shell.until_osc(probed.end, "the next input start (133;B)", is_b);

    let bytes = shell.cap.snapshot();
    // One sequence on the verified channel, before the first prompt: the spent token.
    let seen = outcomes(&shell);
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].1, INVALID, "{seen:?}");
    assert_eq!(shell.auth_state(), AuthState::Poisoned);
    assert!(oscs_7711(&bytes)[0].end <= first.start, "the token is spent before the first prompt");
    assert!(find(&bytes[first.end..done.start], b"console-hi").is_some());
    assert!(
        find(&bytes[next.end..probed.start], b"child-clean-clean").is_some(),
        "the token and the switch left the environment: {}",
        String::from_utf8_lossy(&bytes[next.end..probed.start])
    );
    // The open channel: every boundary, with the shell's own process id as `aid`.
    let mut texts = osc_texts(&bytes, 0, last.end);
    texts.retain(|text| !text.starts_with("7711;"));
    let aid = texts
        .iter()
        .find_map(|text| text.strip_prefix("133;A;aid="))
        .unwrap_or_else(|| panic!("no 133;A with aid: {texts:?}"))
        .to_owned();
    assert!(!aid.is_empty() && aid.bytes().all(|b| b.is_ascii_digit()), "{aid}");
    let count = |prefix: &str| texts.iter().filter(|text| text.starts_with(prefix)).count();
    assert_eq!(count(&format!("133;A;aid={aid}")), 3, "{texts:?}");
    assert_eq!(count(&format!("133;C;aid={aid}")), 2, "{texts:?}");
    assert_eq!(count(&format!("133;D;0;aid={aid}")), 2, "{texts:?}");
    let directory = if target == Target::GitBash { "7;file://" } else { "9;9;" };
    assert_eq!(count(directory), 3, "{texts:?}");
    // The spent token is a hello without a nonce, from this very shell.
    let name = match target {
        Target::Pwsh => "pwsh",
        Target::WindowsPowerShell => "powershell",
        _ => "bash",
    };
    assert_eq!(seen[0].0, format!("7711;N0;H;{name};{aid};2;none"));
    shell.finish();
}
for_shells!(
    test05_without_a_random_source_the_token_is_spent_and_the_open_channel_works,
    crate::rekey::without_a_random_source_the_token_is_spent_and_the_open_channel_works
);

/// bash older than 5.1 has no `SRANDOM`: the wrapper reads sixteen bytes from `/dev/urandom`
/// by itself. That path is forced here on Git Bash's newer bash. The session is verified,
/// and two sessions get two nonces.
#[test]
fn bash_reads_dev_urandom_where_there_is_no_srandom() {
    let _serial = serial();
    let mut nonces = Vec::new();
    for _ in 0..2 {
        let options = Options {
            args: &["--login", "-i"],
            env: &[(REKEY_SOURCE_ENV, "urandom")],
            ..Options::default()
        };
        let Some(mut shell) = Shell::start(Target::GitBash, Home::new(), &options) else { return };
        assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
        let ran = shell.run("echo con''sole-hi source=${CONSOLE_REKEY_SOURCE:-gone}");
        assert!(ran.output_text().contains("console-hi source=gone"), "{}", ran.output_text());
        let nonce = shell.session_nonce();
        assert!(nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()), "32 hex digits");
        assert_ne!(nonce, shell.auth.token.as_hex());
        nonces.push(nonce);
        shell.finish();
    }
    assert_ne!(nonces[0], nonces[1], "every session makes its own nonce");
}

/// Required test 6: a nested shell that inherited the bootstrap token. The outer session
/// carries a copy of the token in `CS_HELD` (as in the tests above); the user's `~/.bashrc`
/// has the manual install; the nested Git Bash is started with the token in its
/// environment under the real name. The manual install never looks at it: no hello, nothing
/// on OSC 7711, its prompts go out on the open channel, and the outer session stays
/// verified.
fn a_nested_shell_with_an_inherited_token_says_no_hello(target: Target) {
    let _serial = serial();
    let bash = git_bash();
    if !bash.is_file() {
        eprintln!("SKIP: Git Bash is not installed; the nested-shell test needs it.");
        return;
    }
    let snippet = remote_install_snippet(ShellKind::Bash).expect("snippet");
    let start = snippet.find("EOF'\n").expect("here-document start") + 5;
    let end = snippet.find("\nCONSOLE_INTEGRATION_EOF\n").expect("here-document end") + 1;
    let home = Home::new();
    home.write(".config/console/console.bash", &snippet[start..end]);
    home.write(".bashrc", "PS1='NESTED\\$ '\n. ~/.config/console/console.bash\n");
    let (args, nested): (&[&str], String) = match target {
        // A login shell reads `~/.bash_profile` and not `~/.bashrc`: only the nested one
        // has the manual install.
        Target::GitBash => {
            (&["--login", "-i"], "CONSOLE_BOOTSTRAP_TOKEN=$CS_HELD \"$BASH\" -i".to_owned())
        }
        _ => (
            &[],
            format!(
                "$env:CONSOLE_BOOTSTRAP_TOKEN = $env:CS_HELD; & '{}' -i; $env:CONSOLE_BOOTSTRAP_TOKEN = $null",
                bash.display()
            ),
        ),
    };
    let options = Options { args, leak_token_as: Some("CS_HELD"), ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };
    shell.boot();
    assert_eq!(shell.auth_state(), AuthState::Verified);

    let typed_at = shell.cap.snapshot().len();
    shell.type_line(&nested);
    let inside =
        shell.peek("the output start (X)", |m| matches!(m, VerifiedMarker::OutputStart { .. })).end;
    // The nested shell is at its prompt when its own input-start marker is there.
    let prompt = shell.until_osc(inside, "the nested input start (133;B)", |osc| {
        osc.text().starts_with("133;B;aid=")
    });
    // It did inherit the token, and left it alone. `${…:+…}` shows that without the value.
    shell.type_line("echo nested-$((40+2)) token=${CONSOLE_BOOTSTRAP_TOKEN:+inherited}");
    let answered = shell.wait_text("nested-42 token=inherited", prompt.end, STEP_TIMEOUT);
    shell.until_osc(answered, "the nested input start (133;B)", |osc| {
        osc.text().starts_with("133;B;aid=")
    });
    shell.type_line("exit");
    let ran = shell.finish_run(typed_at);

    // Between the outer X and E lies everything the nested shell wrote.
    assert_eq!(oscs_7711(&ran.output), Vec::new(), "no hello and no marker on OSC 7711");
    let inner = osc_texts(&ran.output, 0, ran.output.len());
    for kind in ["133;A;aid=", "133;B;aid=", "133;C;aid=", "133;D;0;aid=", "7;file://"] {
        assert!(inner.iter().any(|osc| osc.starts_with(kind)), "no {kind} in {inner:?}");
    }
    // The outer session is as verified as before, and goes on working.
    assert_eq!(shell.auth_state(), AuthState::Verified);
    let hellos = shell
        .markers()
        .iter()
        .filter(|seen| matches!(seen.marker, VerifiedMarker::Hello { .. }))
        .count();
    assert_eq!(hellos, 1);
    let again =
        if target == Target::GitBash { "echo con''sole-hi" } else { "echo ('con'+'sole-hi')" };
    assert_eq!(shell.run(again).exit(), Some(0));
    shell.finish();
}
for_shells!(
    test06_a_nested_shell_with_an_inherited_token_says_no_hello,
    crate::rekey::a_nested_shell_with_an_inherited_token_says_no_hello
);

/// The text between the last `<<` and the following `>>` in `text`.
fn answer(text: &str) -> Option<String> {
    let start = text.rfind("<<")? + 2;
    let end = start + text[start..].find(">>")?;
    Some(text[start..end].to_owned())
}

/// The manual install in the user's profile, in a session that Console starts: the profile
/// loads the script first (it never looks at the token and sets up the open channel), then
/// the injected text says hello and switches the hooks that are already there to the session
/// nonce. One hello, a verified session, and every boundary reported once, on one channel.
///
/// The profile is loaded by PowerShell under the policy of this machine, which is not
/// overridden: where it does not load profile scripts, the test says so and stops.
fn the_manual_install_in_a_profile_plus_injection_reports_once(target: Target) {
    let _serial = serial();
    let snippet = remote_install_snippet(ShellKind::Pwsh).expect("snippet");
    let start = snippet.find("@'\n").expect("here-string start") + 3;
    let end = snippet.find("\n'@\n").expect("here-string end") + 1;
    let home = Home::new();
    let script = home.write(".config\\console\\console.ps1", &snippet[start..end]);
    let profile = format!(
        ". '{}'\n$global:ManualInstall = 'manual-' + 'loaded'\n",
        script.display().to_string().replace('\'', "''")
    );
    home.write(&host_profile_path(target), &profile);
    let options = Options { args: &["-NoLogo"], ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };

    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    let line = "'<' + '<' + $ManualInstall + '|' + [Console]::OutputEncoding.CodePage + '>' + '>'";
    let ran = shell.run(line);
    let state = answer(&ran.output_text()).unwrap_or_default();
    if !state.starts_with("manual-loaded") {
        let said = policy_refusal(&shell.cap.snapshot());
        eprintln!(
            "SKIP: {target:?}: the execution policy of this machine does not load profile \
             scripts, so the manual install did not run before the injected text. The policy \
             was not overridden. PowerShell said: {}",
            said.as_deref().unwrap_or("(nothing about the profile)")
        );
        shell.finish();
        return;
    }
    // The hooks of the manual copy now belong to a session Console started: UTF-8 (spec §6.6).
    assert_eq!(state, "manual-loaded|65001");
    // Each boundary once: the exact run of markers, and nothing on another channel.
    assert_eq!(ran.names(), [format!("X({line})").as_str(), "E(0)", "W", "P"]);
    let ran = shell.run("cmd /c exit 7");
    assert_eq!(ran.names(), ["X(cmd /c exit 7)", "E(7)", "W", "P"]);
    let bytes = shell.cap.snapshot();
    let others =
        osc_texts(&bytes, 0, bytes.len()).iter().filter(|text| !text.starts_with("7711;")).count();
    assert_eq!(others, 0, "no OSC 133 and no OSC 9;9 next to the verified channel");
    let seen = outcomes(&shell);
    assert!(seen.iter().all(|(_, outcome)| matches!(outcome, AuthOutcome::Verified(_))));
    let hellos = seen.iter().filter(|(text, _)| text.contains(";H;")).count();
    assert_eq!(hellos, 1, "one hello: the injected text's");
    assert_eq!(shell.auth_state(), AuthState::Verified);
    shell.finish();
}
for_powershells!(
    the_manual_install_in_a_profile_plus_injection_reports_once,
    crate::rekey::the_manual_install_in_a_profile_plus_injection_reports_once
);

/// PowerShell says hello before it installs its hooks, with the level it can see then:
/// `partial` when PSReadLine is not loaded. When PSReadLine is loaded later, command lines
/// are reported from the next prompt on, and the script restates the hello with `full`,
/// under the session nonce. The command that loaded PSReadLine still gets its command end.
///
/// The profile takes PSReadLine out before the injected text runs. Where PowerShell has not
/// loaded it by then, there is nothing to take out and the hello says `full`: the test says
/// so and stops.
fn powershell_restates_its_level_when_psreadline_is_loaded_later(target: Target) {
    let _serial = serial();
    let home = Home::new();
    home.write(&profile_path(target), "Remove-Module PSReadLine -ErrorAction SilentlyContinue\n");
    let options = Options { args: POWERSHELL_ARGS, ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };

    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"]);
    if skipped_for_policy(&shell, "the profile that takes PSReadLine out") {
        shell.finish();
        return;
    }
    let VerifiedMarker::Hello { pid, level, .. } = boot[0].marker.clone() else {
        panic!("first marker is {:?}", boot[0].marker);
    };
    if level == IntegrationLevel::Full {
        eprintln!(
            "SKIP: {target:?}: PSReadLine was not loaded yet when the profile ran, so the \
             profile could not remove it and the hello says full. The restated hello was \
             not exercised."
        );
        shell.finish();
        return;
    }

    // Prompt-only: a command end with its exit code, no output start.
    let (names, bytes) = shell.run_prompt_only("echo ('con'+'sole-hi')");
    assert_eq!(names, ["E(0)"]);
    assert!(find(&bytes, b"console-hi").is_some());

    // PSReadLine arrives. At the next prompt the hook is installed and the hello restated;
    // the command that loaded it was not read through the hook and still ends with `E`.
    let (names, _) = shell.run_prompt_only("Import-Module PSReadLine");
    assert_eq!(names, ["H", "E(0)"]);
    let restated = shell
        .markers()
        .into_iter()
        .filter_map(|seen| match seen.marker {
            VerifiedMarker::Hello { pid, level, .. } => Some((pid, level)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(restated, [(pid, IntegrationLevel::Partial), (pid, IntegrationLevel::Full)]);
    // Under the nonce, not under the token: the session is as verified as before.
    let seen = outcomes(&shell);
    let hellos: Vec<&str> = seen
        .iter()
        .filter(|(text, _)| text.contains(";H;"))
        .map(|(text, _)| &text[..text.find(";H;").expect("found above")])
        .collect();
    assert_eq!(hellos, ["7711;N0", "7711;N1"]);
    assert_eq!(shell.auth_state(), AuthState::Verified);

    // From here on the session is fully integrated.
    let ran = shell.run("echo ('con'+'sole-two')");
    assert_eq!(ran.names(), ["X(echo ('con'+'sole-two'))", "E(0)", "W", "P"]);
    assert!(ran.output_text().contains("console-two"));
    shell.finish();
}
for_powershells!(
    powershell_restates_its_level_when_psreadline_is_loaded_later,
    crate::rekey::powershell_restates_its_level_when_psreadline_is_loaded_later
);

/// bash says hello before it reads the user's files, so it announces `full` before it knows
/// whether its hook can be installed. On bash older than 4.4 the hook is a `DEBUG` trap, and
/// a user file may have taken that: the integration then restates the hello with `partial`,
/// under the session nonce. Forced here on Git Bash's newer bash.
#[test]
fn bash_corrects_the_level_of_its_hello_when_the_debug_trap_is_taken() {
    let _serial = serial();
    let home = Home::new();
    home.write(".bashrc", "trap ':' DEBUG\n");
    let options =
        Options { args: &["-i"], env: &[("CONSOLE_BASH_HOOK", "debug")], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };
    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "H", "W", "P", "I"]);
    let levels: Vec<(u32, IntegrationLevel)> = boot
        .iter()
        .filter_map(|seen| match &seen.marker {
            VerifiedMarker::Hello { pid, level, .. } => Some((*pid, *level)),
            _ => None,
        })
        .collect();
    assert_eq!(levels[0].1, IntegrationLevel::Full, "announced before the user's files");
    assert_eq!(levels[1], (levels[0].0, IntegrationLevel::Partial), "corrected after them");
    // The correction is a marker under the nonce, not a second hello under the token.
    let seen = outcomes(&shell);
    assert!(seen[0].0.starts_with("7711;N0;H;bash;") && seen[1].0.starts_with("7711;N1;H;bash;"));
    assert!(seen[1].0.ends_with(";partial"), "{seen:?}");
    assert_eq!(shell.auth_state(), AuthState::Verified);
    // Prompts and the directory are still reported; command lines are not.
    assert_eq!(shell.enter_blank(""), ["W", "P"]);
    shell.finish();
}
