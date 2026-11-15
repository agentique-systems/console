//! PowerShell-only tests: profile loading and execution policy (required test 10), a nested
//! shell (required test 12), exit codes, long and multi-line command lines, cursor-position
//! requests, and the open-channel variant.
//!
//! PowerShell runs the user's profiles itself, before the `-Command` text. These tests check
//! that Console's text leaves the result alone. That order means that a program which a
//! profile starts inherits the bootstrap token; the tests in `rekey.rs` prove that it can
//! forge nothing with it (ADR-008 Amendment B).
//!
//! How profiles are tested without touching a user file: PowerShell derives `$PROFILE` from
//! the Documents folder, and Windows derives that from `%USERPROFILE%`. The session runs with
//! `USERPROFILE` pointing at a temporary directory, so the profiles are files the test wrote.

use std::time::{Duration, Instant};

use console_shell::{IntegrationLevel, ShellKind, VerifiedMarker, remote_install_snippet};

use crate::flow::{osc_texts, squeeze};
use crate::harness::{
    Home, Options, START_TIMEOUT, STEP_TIMEOUT, Shell, Target, briefs, find, find_all, git_bash,
    oscs_7711, printable, scan_osc, serial, verified,
};

/// The directory of the current user's profiles below the home directory.
fn profile_dir(target: Target) -> &'static str {
    match target {
        Target::Pwsh => "Documents\\PowerShell",
        _ => "Documents\\WindowsPowerShell",
    }
}

/// The current-user, all-hosts profile (`$PROFILE.CurrentUserAllHosts`).
pub fn profile_path(target: Target) -> String {
    format!("{}\\profile.ps1", profile_dir(target))
}

/// The current-user, current-host profile (`$PROFILE` itself). PowerShell loads it after the
/// all-hosts one.
pub fn host_profile_path(target: Target) -> String {
    format!("{}\\Microsoft.PowerShell_profile.ps1", profile_dir(target))
}

/// A profile as users write them. It records each load, starts a child process and writes
/// down whether that child saw the bootstrap token, and defines a prompt, a function, an
/// alias, and two variables (one without a scope prefix: it is global only if the file is
/// dot-sourced into the global scope, as PowerShell does).
const PROFILE: &str = r#"Add-Content -LiteralPath (Join-Path $env:USERPROFILE 'profile-loads.txt') -Value 'all-hosts'
$child = & cmd.exe /d /c "if defined CONSOLE_BOOTSTRAP_TOKEN (echo child-sees-the-token) else (echo child-is-clean)"
$inside = if (Test-Path Env:CONSOLE_BOOTSTRAP_TOKEN) { 'profile-sees-the-token' } else { 'profile-is-clean' }
Set-Content -LiteralPath (Join-Path $env:USERPROFILE 'profile-child.txt') -Value "$child $inside"
function prompt { 'TESTPROMPT' + '> ' }
function Get-ProfileThing { 'thing-' + 'from-profile' }
Set-Alias -Name pthing -Value Get-ProfileThing
$ProfileScoped = 'scoped-' + 'variable'
$global:ProfileMark = 'profile-' + 'ran'
"#;

/// The second profile PowerShell loads.
const HOST_PROFILE: &str = "Add-Content -LiteralPath (Join-Path $env:USERPROFILE 'profile-loads.txt') -Value 'current-host'\n\
$HostProfileSaw = 'saw-' + $ProfileMark\n";

/// One line that shows what the profiles left behind, between `<<` and `>>`. The typed text
/// contains no `<<`, so the echo of the typing cannot be taken for the answer.
const PROFILE_STATE: &str = "'<' + '<' + (pthing) + '|' + $ProfileScoped + '|' + $ProfileMark + '|' + $HostProfileSaw + '|' + (Get-Alias pthing).Definition + '|' + (Split-Path -Leaf $PROFILE.CurrentUserAllHosts) + '|' + (Split-Path -Leaf $PROFILE) + '>' + '>'";

/// What [`PROFILE_STATE`] prints when both profiles were loaded as PowerShell loads them.
const PROFILE_STATE_EXPECTED: &str = "thing-from-profile|scoped-variable|profile-ran|saw-profile-ran|Get-ProfileThing|profile.ps1|Microsoft.PowerShell_profile.ps1";

/// Prints the process-scope execution policy, which is where a policy switch puts it.
/// `Get-ExecutionPolicy` would load a module, and under `Restricted` PowerShell 7 asks its
/// publisher question for that module too.
const POLICY: &str = "'policy=' + $env:PSExecutionPolicyPreference + '.'";

/// What PowerShell said when the execution policy of this machine refused a script file (a
/// profile) in `bytes`, a session's output: the message on one line, or `None` when nothing was
/// refused.
///
/// The tests start PowerShell under the machine's real policy: no policy switch, and the
/// harness removes the process-scope policy that the tool running the tests passes down
/// (`Home::env`). A refusal is the machine owner's answer; a test that needs the profile then
/// prints `SKIP` with this message and tries nothing else (COMMON.md, STATUS F-53). It is known
/// by the help topic or the link that PowerShell names in each of its policy messages,
/// translated or not, wherever the console width broke the text.
pub fn policy_refusal(bytes: &[u8]) -> Option<String> {
    let squeezed = squeeze(bytes);
    if !(squeezed.contains("about_Execution_Policies") || squeezed.contains("LinkID=135170")) {
        return None;
    }
    let text = plain_text(bytes).split_whitespace().collect::<Vec<_>>().join(" ");
    let end = ["135170.", "135170", "about_Execution_Policies"]
        .iter()
        .find_map(|mark| text.find(mark).map(|at| at + mark.len()))
        .unwrap_or(text.len());
    let start = text[..end]
        .rfind("File ")
        .unwrap_or_else(|| text[..end].char_indices().rev().nth(300).map_or(0, |(at, _)| at));
    Some(text[start..end].chars().take(400).collect())
}

/// `bytes` as text without escape sequences: each sequence and each control character becomes
/// a blank.
fn plain_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.next() {
                // CSI: up to the final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ST.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
            out.push(' ');
        } else if c.is_control() {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

/// The skip path of the tests below, without a machine that refuses: a refusal is read from
/// the output as the console host draws it, and nothing else counts as one.
#[test]
fn a_policy_refusal_is_read_from_the_output() {
    // Windows PowerShell 5.1 under `Restricted`, red, broken at the console width, with the
    // markers of the injected text after it.
    let restricted = b"\x1b[91m. : File C:\\Users\\u\\AppData\\Local\\Temp\\cs-live-1\\Documents\\WindowsPowerShell\\profile.ps1 \
cannot be loaded because running scripts is disabled on this system. For more information, see about_Execution_Pol\r\n\
icies at https:/go.microsoft.com/fwlink/?LinkID=135170.\r\nAt line:1 char:3\x1b[m\r\n\x1b]7711;abc;H;powershell;1;2;full\x07PS> ";
    let said = policy_refusal(restricted).expect("a refusal");
    assert!(
        said.starts_with(
            "File C:\\Users\\u\\AppData\\Local\\Temp\\cs-live-1\\Documents\\WindowsPowerShell\\\
             profile.ps1 cannot be loaded because running scripts is disabled on this system."
        ),
        "{said}"
    );
    assert!(said.ends_with("LinkID=135170."), "{said}");
    assert!(!said.contains('\u{1b}') && !said.contains('\n') && said.chars().count() <= 400);

    // PowerShell 7 under `AllSigned`.
    let unsigned = b"File C:\\t\\profile.ps1 cannot be loaded. The file C:\\t\\profile.ps1 is not \
digitally signed. You cannot run this script on the current system. For more information about \
running scripts and setting execution policy, see about_Execution_Policies at \
https://go.microsoft.com/fwlink/?LinkID=135170.\r\n";
    assert!(policy_refusal(unsigned).is_some_and(|said| said.contains("not digitally signed")));

    // Not refusals.
    for output in [
        &b""[..],
        b"TESTPROMPT> ",
        b"Exception calling \"Parse\" with \"1\" argument(s): \"Input string was not in a correct format.\"",
        b"profile-boom\r\nAt C:\\t\\profile.ps1:4 char:1",
    ] {
        assert_eq!(policy_refusal(output), None, "{}", String::from_utf8_lossy(output));
    }
}

/// Prints the `SKIP` line of a test that needs its profile to run, when the machine's policy
/// refused it. True when the test must stop (the caller then finishes the shell).
pub fn skipped_for_policy(shell: &Shell, what: &str) -> bool {
    let Some(said) = policy_refusal(&shell.cap.snapshot()) else { return false };
    eprintln!(
        "SKIP: {:?}: the execution policy of this machine refused the profile, so {what} was \
         not exercised. The policy was not overridden. PowerShell said: {said}",
        shell.target
    );
    true
}

/// The profiles that ran, in order.
fn loads(home_path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(home_path.join("profile-loads.txt"))
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The text between the first `start` and the following `end` in `text`.
fn between(text: &str, start: &str, end: &str) -> Option<String> {
    let from = text.find(start)? + start.len();
    let to = from + text[from..].find(end)?;
    Some(text[from..to].to_owned())
}

/// The text between the last `<<` and the following `>>` in `bytes`.
fn between_marks(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let start = text.rfind("<<")? + 2;
    let end = start + text[start..].find(">>")?;
    Some(text[start..end].to_owned())
}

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

/// What the profiles leave behind in a PowerShell that Console did not touch: started with
/// the same home and the same arguments, no injection. The reference for the test below.
fn profile_state_without_console(target: Target) -> Option<String> {
    let home = Home::new();
    home.write(&profile_path(target), PROFILE);
    home.write(&host_profile_path(target), HOST_PROFILE);
    let options = Options { args: &["-NoLogo"], no_injection: true, ..Options::default() };
    let mut shell = Shell::start(target, home, &options)?;
    // No markers here: the profile's prompt text says that the shell is ready, unless the
    // machine's policy refused the profile.
    let profiled = shell.cap.wait_until(shell.left(START_TIMEOUT), |bytes| {
        if find(bytes, b"TESTPROMPT> ").is_some() {
            return Some(true);
        }
        policy_refusal(bytes).map(|_| false)
    });
    if profiled == Some(false) && skipped_for_policy(&shell, "loading the profiles") {
        shell.finish();
        return None;
    }
    let ready = shell.wait_text("TESTPROMPT> ", 0, START_TIMEOUT);
    shell.type_line(PROFILE_STATE);
    let answered = shell.wait_text(">>", ready, STEP_TIMEOUT);
    let state = between_marks(&shell.cap.snapshot()[..answered + 2]).expect("an answer");
    shell.finish();
    Some(state)
}

/// Required test 10, first half: with `-NoExit -Command`, PowerShell loads the profiles by
/// itself, each exactly once, in its own order, before Console's text runs. The text does not
/// load them again and does not disturb what they define: the profile's function, alias,
/// variables and prompt are there afterwards, and `$PROFILE` has its note properties. The
/// answer is the same as from a PowerShell without Console.
fn profiles_load_once_and_leave_what_powershell_leaves(target: Target) {
    let _serial = serial();
    let Some(reference) = profile_state_without_console(target) else { return };
    assert_eq!(reference, PROFILE_STATE_EXPECTED, "PowerShell without Console");

    let home = Home::new();
    let home_path = home.path().to_path_buf();
    home.write(&profile_path(target), PROFILE);
    home.write(&host_profile_path(target), HOST_PROFILE);
    // The user's own arguments, under the machine's policy. Console adds no policy to them,
    // and no profile switch.
    let options = Options { args: &["-NoLogo"], ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };
    assert!(!shell.plan.args.contains(&"-NoProfile".to_owned()), "{:?}", shell.plan);
    assert!(
        !shell.plan.args.iter().any(|arg| arg.to_ascii_lowercase().contains("executionpolicy")),
        "{:?}",
        shell.plan
    );

    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"]);
    if skipped_for_policy(&shell, "loading the profiles under Console") {
        shell.finish();
        return;
    }
    assert_eq!(loads(&home_path), ["all-hosts", "current-host"], "each profile once, in order");

    // A fact of this order, pinned: while a profile runs, the bootstrap token is in the
    // environment, so the profile and every program it starts can read it. That is what the
    // rekey is for; `rekey.rs` shows what such a program can do with it. From the first
    // prompt on it is gone.
    let seen =
        std::fs::read_to_string(home_path.join("profile-child.txt")).expect("the profile ran");
    assert_eq!(seen.trim(), "child-sees-the-token profile-sees-the-token");

    // The user's prompt function still draws the prompt, between P and I.
    let bytes = shell.cap.snapshot();
    let (p, i) = (&boot[2], &boot[3]);
    assert_eq!(String::from_utf8_lossy(&bytes[p.end..i.start]), "TESTPROMPT> ");

    // What the user's history holds before they have typed anything. PowerShell records the
    // `-Command` text there; taking it out again would need `Clear-History` in that text.
    let ran = shell.run("'hist=' + @(Get-History).Count + '.'");
    let history = between(&ran.output_text(), "hist=", ".").unwrap_or_default();
    eprintln!("MEASURE [{target:?}] Get-History entries before the first command: {history}");

    // What the profiles defined is there, exactly as without Console.
    let ran = shell.run(PROFILE_STATE);
    assert_eq!(between_marks(&ran.output).as_deref(), Some(reference.as_str()));
    assert_eq!(loads(&home_path).len(), 2, "running commands loads no profile again");
    let ran = shell.run(
        "cmd /d /c \"if defined CONSOLE_BOOTSTRAP_TOKEN (echo later-child-sees-it) else (echo later-child-is-clean)\"",
    );
    assert!(ran.output_text().contains("later-child-is-clean"), "{}", ran.output_text());
    shell.finish();
}
for_powershells!(
    test10_profiles_load_once_and_leave_what_powershell_leaves,
    crate::powershell::profiles_load_once_and_leave_what_powershell_leaves
);

/// A profile with an error in it. PowerShell shows the error and goes on: after an error in
/// one statement with the next statement, after a `throw` with the next profile. Console's
/// text runs after all of that and the session is integrated all the same.
fn a_failing_profile_fails_as_in_powershell(target: Target) {
    let _serial = serial();
    let home = Home::new();
    home.write(
        &profile_path(target),
        "$global:StepA = 'a'\n\
         [int]::Parse('not-a-number')\n\
         $global:StepB = 'b'\n\
         throw ('profile-' + 'boom')\n\
         $global:StepC = 'c'\n",
    );
    home.write(&host_profile_path(target), "$global:StepD = 'd'\n");
    let options = Options { args: &["-NoLogo"], ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };

    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"], "the integration is active all the same");
    if skipped_for_policy(&shell, "a failing profile") {
        shell.finish();
        return;
    }
    let start_up = squeeze(&shell.cap.snapshot()[..boot[0].start]);
    assert!(start_up.contains("profile-boom"), "the exception is shown: {start_up}");
    assert!(start_up.contains("not-a-number") || start_up.contains("Parse"), "{start_up}");

    // The statement after the first error ran, the one after the throw did not, and the
    // second profile was loaded.
    let ran =
        shell.run("'<' + '<' + $StepA + '|' + $StepB + '|' + $StepC + '|' + $StepD + '>' + '>'");
    assert_eq!(between_marks(&ran.output).as_deref(), Some("a|b||d"));
    shell.finish();
}
for_powershells!(
    test10_a_failing_profile_fails_as_in_powershell,
    crate::powershell::a_failing_profile_fails_as_in_powershell
);

/// Required test 10, second half (spec §5.4: "PowerShell injection MUST work under the
/// default execution policy without changing it"): under `Restricted`, which blocks every
/// script file including the profile, the inline bootstrap still integrates the session.
///
/// What "integrates" means depends on PowerShell itself. Windows PowerShell 5.1 loads
/// PSReadLine under `Restricted`, and the session is fully integrated. PowerShell 7.5 refuses
/// PSReadLine's own format file under `Restricted` (it asks about the "untrusted publisher"
/// first, then says "Cannot load PSReadline module"), with or without Console. The script
/// then reports prompts, exit codes and the directory, and says so in its hello: `partial`.
fn integrates_under_restricted_policy(target: Target) {
    let _serial = serial();
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    home.write(&profile_path(target), PROFILE);
    // The one policy switch of these tests, and an explicit hygiene allow-list entry
    // (`xtask/src/hygiene/policy.rs`): it stands for a user who asked for the *strictest*
    // policy, which loosens nothing on this machine (COMMON.md). Spec §5.4 requires injection
    // to work there without changing it.
    let options = Options { args: &["-ExecutionPolicy", "Restricted"], ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };

    // PowerShell may ask its publisher question before anything of Console's runs. The test
    // answers like a user who presses Enter: the default, "Do not run".
    let auth = shell.auth.clone();
    let mut answered = 0;
    loop {
        let question = shell
            .cap
            .wait_until(shell.left(START_TIMEOUT), |bytes| {
                if !verified(bytes, &auth).is_empty() {
                    return Some(None);
                }
                let asked = find_all(bytes, b"(default is \"D\"):").len();
                (asked > answered).then_some(Some(asked))
            })
            .unwrap_or_else(|| panic!("neither a hello nor a question:\n{}", shell.dump()));
        match question {
            None => break,
            Some(asked) => {
                answered = asked;
                shell.send(b"\r");
            }
        }
    }

    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"]);
    let VerifiedMarker::Hello { level, .. } = boot[0].marker.clone() else {
        panic!("first marker is {:?}", boot[0].marker);
    };
    eprintln!(
        "MEASURE [{target:?}] under the Restricted policy: hello level {level:?}, \
         {answered} publisher question(s) from PowerShell"
    );
    if target == Target::WindowsPowerShell {
        assert_eq!(level, IntegrationLevel::Full);
    }

    // PowerShell itself tried the profile once and the policy refused it, as it does without
    // Console. Nothing loaded it behind the policy's back.
    let start_up = squeeze(&shell.cap.snapshot()[..boot[0].start]);
    assert_eq!(
        start_up.matches("runningscriptsisdisabled").count(),
        1,
        "one refusal for the one profile file: {start_up}"
    );
    assert_eq!(loads(&home_path).len(), 0, "the profile must not run under Restricted");

    if level == IntegrationLevel::Full {
        let ran = shell.run("echo ('con'+'sole-hi')");
        assert_eq!(ran.names(), ["X(echo ('con'+'sole-hi'))", "E(0)", "W", "P"]);
        assert!(ran.output_text().contains("console-hi"));
        assert_eq!(shell.run("cmd /c exit 7").exit(), Some(7));
        // The policy is what the user asked for: injection did not change it.
        let ran = shell.run(POLICY);
        assert!(ran.output_text().contains("policy=Restricted."), "{}", ran.output_text());
    } else {
        // Prompt-only: the command end and its exit code, but no output start and no
        // command line, because none is known (spec §5.4 rule 6).
        let (names, bytes) = shell.run_prompt_only("echo ('con'+'sole-hi')");
        assert_eq!(names, ["E(0)"]);
        assert!(find(&bytes, b"console-hi").is_some());
        let (names, _) = shell.run_prompt_only("cmd /c exit 7");
        assert_eq!(names, ["E(7)"]);
        assert_eq!(shell.enter_blank(""), ["W", "P"], "Enter on an empty line claims no command");
        let (_, bytes) = shell.run_prompt_only(POLICY);
        assert!(find(&bytes, b"policy=Restricted.").is_some());
    }
    assert_eq!(loads(&home_path).len(), 0);
    shell.finish();
}
for_powershells!(
    test10_integrates_under_restricted_policy,
    crate::powershell::integrates_under_restricted_policy
);

/// `-NoProfile` stays the user's decision: nothing loads the profile for them.
fn no_profile_is_respected(target: Target) {
    let _serial = serial();
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    home.write(&profile_path(target), PROFILE);
    let options = Options { args: &["-NoProfile"], ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };
    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    assert_eq!(shell.run("echo ('con'+'sole-hi')").exit(), Some(0));
    assert_eq!(loads(&home_path).len(), 0);
    // The switch is the user's own; Console adds none.
    let switches = shell.plan.args.iter().filter(|arg| arg.as_str() == "-NoProfile").count();
    assert_eq!(switches, 1, "{:?}", shell.plan);
    shell.finish();
}
for_powershells!(test10_no_profile_is_respected, crate::powershell::no_profile_is_respected);

/// Required test 12: a nested shell started without injection (pwsh → Git Bash) produces no
/// verified markers of its own, and cannot see the bootstrap token.
fn nested_git_bash_is_silent(target: Target) {
    let _serial = serial();
    let bash = git_bash();
    if !bash.is_file() {
        eprintln!("SKIP: Git Bash is not installed; the nested-shell test needs it.");
        return;
    }
    let Some(mut shell) = Shell::start(target, Home::new(), &Options::default()) else { return };
    shell.boot();

    let typed_at = shell.cap.snapshot().len();
    shell.type_line(&format!("& '{}' --login -i", bash.display()));
    let inside =
        shell.peek("the output start (X)", |m| matches!(m, VerifiedMarker::OutputStart { .. })).end;
    // Git Bash's prompt ends with "$ ".
    let prompt = shell.wait_text("$ ", inside, START_TIMEOUT);
    shell.type_line("echo nested-$((40+2)) token=${CONSOLE_BOOTSTRAP_TOKEN:-none}");
    let answered = shell.wait_text("nested-42 token=none", prompt, STEP_TIMEOUT);
    shell.wait_text("$ ", answered, STEP_TIMEOUT);
    shell.type_line("exit");
    let ran = shell.finish_run(typed_at);
    assert_eq!(ran.exit(), Some(0));

    // Between the outer X and E lies everything the nested shell wrote.
    assert!(find(&ran.output, b"nested-42 token=none").is_some());
    assert_eq!(oscs_7711(&ran.output), Vec::new(), "no OSC 7711 from inside");
    let inner = osc_texts(&ran.output, 0, ran.output.len());
    assert!(
        inner.iter().all(|osc| !osc.starts_with("133;") && !osc.starts_with("7711;")),
        "the nested shell reported: {inner:?}"
    );
    shell.finish();
}
for_powershells!(test12_nested_git_bash_is_silent, crate::powershell::nested_git_bash_is_silent);

/// ADR-008 decision 6: without a nonce the same script reports on the open channel
/// (OSC 133 with `aid`, OSC 9;9 for the directory on Windows) and never on OSC 7711.
///
/// The manual install as a user has it: the script where the install snippet puts it
/// (`$HOME\.config\console\console.ps1`) and the one line the snippet adds to `$PROFILE`.
/// PowerShell is started without any argument of Console's and without a policy argument:
/// it loads the profile itself, under the execution policy of this machine. Where that
/// policy does not load profile scripts the test says so and stops; it never overrides the
/// policy.
fn open_channel_without_a_nonce(target: Target) {
    let _serial = serial();
    let snippet = remote_install_snippet(ShellKind::Pwsh).expect("snippet");
    let start = snippet.find("@'\n").expect("here-string start") + 3;
    let end = snippet.find("\n'@\n").expect("here-string end") + 1;
    let home = Home::new();
    let script = home.write(".config\\console\\console.ps1", &snippet[start..end]);
    // The line the snippet adds: `. '<file>'`, with a quote in the path doubled.
    let line = format!(". '{}'\n", script.display().to_string().replace('\'', "''"));
    assert!(snippet.contains("Add-Content -LiteralPath $PROFILE -Value ('. '''"), "{snippet}");
    home.write(&host_profile_path(target), &line);
    let work = home.work();
    let options = Options { args: &["-NoLogo"], no_injection: true, ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };

    // Either the profile loaded and the first prompt carries the markers, or PowerShell
    // reached its prompt without them: the machine's policy refused the profile.
    let started = shell.cap.wait_until(shell.left(START_TIMEOUT), |bytes| {
        let ready = scan_osc(bytes).into_iter().find(|osc| osc.text().starts_with("133;B"));
        if ready.is_some() {
            return Some(ready);
        }
        let text = squeeze(bytes);
        let at_a_bare_prompt = find(bytes, b"\x1b]133;A").is_none() && text.ends_with('>');
        (text.contains("runningscriptsisdisabled") || (at_a_bare_prompt && text.contains("PS")))
            .then_some(None)
    });
    let first = match started {
        Some(Some(first)) => first,
        // Only a refusal by the machine's policy is a skip. A prompt without markers that
        // PowerShell did not refuse is a broken manual install: it fails.
        Some(None) if skipped_for_policy(&shell, "the manual install in a profile") => {
            shell.finish();
            return;
        }
        Some(None) => {
            panic!("{target:?}: a prompt without markers, and no refusal:\n{}", shell.dump())
        }
        None => panic!("{target:?}: no prompt:\n{}", shell.dump()),
    };
    shell.type_line("echo ('con'+'sole-hi')");
    let done = shell
        .until_osc(first.end, "the command end (133;D)", |osc| osc.text().starts_with("133;D"));
    let next = shell
        .until_osc(done.end, "the next input start (133;B)", |osc| osc.text().starts_with("133;B"));
    shell.type_line("cmd /c exit 7");
    let failed =
        shell.until_osc(next.end, "the command end (133;D)", |osc| osc.text().starts_with("133;D"));
    let last = shell.until_osc(failed.end, "the next input start (133;B)", |osc| {
        osc.text().starts_with("133;B")
    });

    let bytes = shell.cap.snapshot();
    let texts = osc_texts(&bytes, 0, last.end);
    // The `aid` is the shell's own `$PID`. It is not always the id of the process Console
    // started: a pwsh installed as a .NET tool is a launcher that starts the real one.
    let pid = texts[1].strip_prefix("133;A;aid=").expect("133;A with aid").to_owned();
    assert!(!pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()), "{pid}");
    if target == Target::WindowsPowerShell {
        assert_eq!(pid, shell.session.pid().to_string());
    }
    let cwd = format!("9;9;{}", work.display());
    assert_eq!(
        texts,
        [
            cwd.clone(),
            format!("133;A;aid={pid}"),
            format!("133;B;aid={pid}"),
            format!("133;C;aid={pid}"),
            format!("133;D;0;aid={pid}"),
            cwd.clone(),
            format!("133;A;aid={pid}"),
            format!("133;B;aid={pid}"),
            format!("133;C;aid={pid}"),
            format!("133;D;7;aid={pid}"),
            cwd,
            format!("133;A;aid={pid}"),
            format!("133;B;aid={pid}"),
        ]
    );
    assert!(find(&bytes, b"]7711;").is_none(), "no verified channel without a nonce");
    shell.finish();
}
for_powershells!(open_channel_without_a_nonce, crate::powershell::open_channel_without_a_nonce);

/// ED 2 and ED 3: what a terminal recognises as a clear (the script writes cursor home, ED 2,
/// ED 3; the console host passes the two erases on and may fold the cursor move into its own).
const ED2: &[u8] = b"\x1b[2J";
const ED3: &[u8] = b"\x1b[3J";

/// Where the last clear in `bytes` ends: the end of the last ED 3 that has an ED 2 before it.
fn last_clear(bytes: &[u8]) -> Option<usize> {
    let ed3 = *find_all(bytes, ED3).last()?;
    find(&bytes[..ed3], ED2).map(|_| ed3 + ED3.len())
}

/// A profile that defines its own `Clear-Host`, as some users do: it leaves a trace in a file
/// and prints a line.
const USER_CLEAR_HOST: &str = "function Clear-Host { Add-Content -LiteralPath (Join-Path $env:USERPROFILE 'user-clear.txt') -Value 'ran'; 'user-' + 'clear-ran' }\n";

/// Spec §5.5 item 4, Scenario M, Spike A finding 2: `Clear-Host` and `cls` typed at the prompt
/// reach the terminal as a clear it recognises (ED 2 and ED 3), so that the session can scroll
/// the next prompt to the top.
///
/// PowerShell clears through the console API (`SetBufferContents` over the whole buffer).
/// The pseudoconsole turns that into `ESC [ 3 J` only for a client whose image is `pwsh.exe`
/// or `powershell.exe` (the console host's shim for microsoft/terminal#3126); any other
/// PowerShell 7 (on this machine a .NET tool: `dotnet.exe`) reaches the terminal as a repaint
/// of blank rows. The test prints what PowerShell's own `Clear-Host` sent, then checks the
/// wrapper: the clear sequence comes after PowerShell's own bytes, nothing visible follows it
/// before the command ends, and the command still succeeds.
fn clear_host_reaches_the_terminal_as_a_clear(target: Target) {
    let _serial = serial();
    let Some(mut shell) = Shell::start(target, Home::new(), &Options::default()) else { return };
    shell.boot();

    // The evidence for the report: the image of the PowerShell process, and the bytes of
    // PowerShell's own Clear-Host (kept by the script, run without the wrapper).
    let image = shell.run(
        "'<' + '<' + [Diagnostics.Process]::GetCurrentProcess().MainModule.FileName + '>' + '>'",
    );
    let image = between_marks(&image.output).unwrap_or_default();
    let own = shell.run("& $global:__ConsoleShell.ClearHost");
    assert_eq!(own.exit(), Some(0));
    let shown: String = printable(&own.output).chars().take(160).collect();
    eprintln!(
        "MEASURE [{target:?}] PowerShell's own Clear-Host from {image}: {} bytes, ED 2 at {:?}, \
         ED 3 at {:?}, starts {shown}",
        own.output.len(),
        find(&own.output, b"\x1b[2J"),
        find(&own.output, b"\x1b[3J"),
    );

    for line in ["Clear-Host", "cls"] {
        let ran = shell.run(line);
        assert_eq!(ran.exit(), Some(0), "{line}");
        let end = last_clear(&ran.output).unwrap_or_else(|| {
            panic!("{target:?}: {line} sent no clear:\n{}", printable(&ran.output))
        });
        // Nothing visible after the clear before the command ends: the session treats the
        // command as a clear at the prompt only then (ADR-021 §3).
        let after = plain_text(&ran.output[end..]);
        assert!(after.trim().is_empty(), "{target:?}: {line} drew after the clear: {after:?}");
        let tail: String =
            printable(&ran.output[end.saturating_sub(40)..]).chars().take(200).collect();
        eprintln!(
            "MEASURE [{target:?}] {line} with the integration: {} bytes, the clear ends at byte \
             {end}; its last bytes: {tail}",
            ran.output.len(),
        );
    }
    // Other commands do not clear.
    let ran = shell.run("echo ('con'+'sole-hi')");
    assert_eq!(last_clear(&ran.output), None);
    shell.finish();

    // A user's own Clear-Host from a profile keeps running, and is followed by the clear.
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    home.write(&profile_path(target), USER_CLEAR_HOST);
    let options = Options { args: &["-NoLogo"], ..Options::default() };
    let Some(mut shell) = Shell::start(target, home, &options) else { return };
    shell.boot();
    if skipped_for_policy(&shell, "a user's own Clear-Host") {
        shell.finish();
        return;
    }
    for (count, line) in ["Clear-Host", "cls"].into_iter().enumerate() {
        let ran = shell.run(line);
        assert_eq!(ran.exit(), Some(0), "{line}");
        let text = ran.output_text();
        assert!(
            text.contains("user-clear-ran"),
            "{target:?}: the user's {line} did not run: {text}"
        );
        assert!(last_clear(&ran.output).is_some(), "{target:?}: {line} sent no clear: {text}");
        let traces = std::fs::read_to_string(home_path.join("user-clear.txt")).unwrap_or_default();
        assert_eq!(traces.lines().count(), count + 1, "the user's function ran once per call");
    }
    shell.finish();
}
for_powershells!(
    clear_host_reaches_the_terminal_as_a_clear,
    crate::powershell::clear_host_reaches_the_terminal_as_a_clear
);

/// The exit code of `E` (spec §5.4 table: "derived from `$?`/`$LASTEXITCODE`"; rule 6: none
/// is invented). `$LASTEXITCODE` keeps the code of the last native program for ever, so it
/// counts only when a native program ran in this command line. The script tells by the
/// identity of the stored value, which PowerShell replaces each time a native program exits.
fn exit_codes_are_not_taken_from_a_stale_lastexitcode(target: Target) {
    let _serial = serial();
    let Some(mut shell) = Shell::start(target, Home::new(), &Options::default()) else { return };
    shell.boot();

    assert_eq!(shell.run("cmd /c exit 7").exit(), Some(7));
    // A cmdlet that fails without an error record (`-ErrorAction Ignore`): `$?` is false and
    // `$LASTEXITCODE` still says 7, from the command before. The command's code is 1.
    let ran = shell.run(r"Get-Item C:\nope-nope-nope -ErrorAction Ignore");
    assert_eq!(ran.exit(), Some(1), "a stale $LASTEXITCODE must not be reported");
    // A cmdlet that fails with an error record.
    assert_eq!(shell.run(r"Get-Item C:\nope-nope-nope").exit(), Some(1));
    // The same native code twice in a row is still that code, both times.
    assert_eq!(shell.run("cmd /c exit 7").exit(), Some(7));
    assert_eq!(shell.run("cmd /c exit 7").exit(), Some(7));
    // A native program that succeeds, then a cmdlet that fails: there is no code but 1.
    let ran = shell.run(r"cmd /c exit 0; Get-Item C:\nope-nope-nope -ErrorAction Ignore");
    assert_eq!(ran.exit(), Some(1));
    // A native failure followed by a success is a success, as in every shell.
    assert_eq!(shell.run("cmd /c exit 3; 'fine'").exit(), Some(0));
    // The user's own view of the last native exit code is untouched by all this.
    let ran = shell.run("'code=' + $LASTEXITCODE + '.'");
    assert!(ran.output_text().contains("code=3."), "{}", ran.output_text());
    shell.finish();
}
for_powershells!(
    exit_codes_are_not_taken_from_a_stale_lastexitcode,
    crate::powershell::exit_codes_are_not_taken_from_a_stale_lastexitcode
);

/// A command over several lines arrives in `X` with its line feeds (ADR-021 decision 4), and
/// a command line longer than the payload limit is cut at 3000 bytes with the flag `t`.
fn multi_line_and_long_command_lines(target: Target) {
    let _serial = serial();
    let Some(mut shell) = Shell::start(target, Home::new(), &Options::default()) else { return };
    shell.boot();

    // An open parenthesis makes PSReadLine ask for more input; its prompt for that is `>> `.
    let typed_at = shell.cap.snapshot().len();
    shell.type_line("echo ('multi-' +");
    shell.wait_text(">> ", typed_at, STEP_TIMEOUT);
    shell.type_line("'line')");
    let ran = shell.finish_run(typed_at);
    assert_eq!(ran.names(), ["X(echo ('multi-' +\n'line'))", "E(0)", "W", "P"]);
    assert!(ran.output_text().contains("multi-line"), "{}", ran.output_text());

    // A long line. Typing 3500 characters would make PSReadLine redraw the line 3500 times,
    // so a key handler inserts the text and the test presses that key, then Enter.
    let ran = shell.run(
        "Set-PSReadLineKeyHandler -Key F8 -ScriptBlock { \
         [Microsoft.PowerShell.PSConsoleReadLine]::Insert('(''' + ('x' * 3500) + ''').Length') }",
    );
    assert_eq!(ran.exit(), Some(0), "{}", ran.output_text());
    let typed_at = shell.cap.snapshot().len();
    shell.send(b"\x1b[19~");
    shell.wait_text("xxxxxxxxxxxxxxxx", typed_at, STEP_TIMEOUT);
    shell.send(b"\r");
    let ran = shell.finish_run(typed_at);
    let long = format!("('{}').Length", "x".repeat(3500));
    match &ran.markers[0].marker {
        VerifiedMarker::OutputStart { command: Some(command), truncated: true } => {
            assert_eq!(command.len(), 3000);
            assert!(long.starts_with(command.as_str()));
        }
        other => panic!("expected a truncated command line, got {other:?}"),
    }
    assert!(ran.output_text().contains("3500"), "the whole line ran: {}", ran.output_text());
    shell.finish();
}
for_powershells!(
    multi_line_and_long_command_lines,
    crate::powershell::multi_line_and_long_command_lines
);

/// The claim of the spike report about cursor-position requests, as a test. After output it
/// passes through without interpreting it (every OSC 7711), the pinned console host asks the
/// terminal for the cursor position (`CSI 6 n`) when a program reads it, and waits for the
/// report. A terminal that does not answer makes every command slower by that wait.
///
/// What is asserted is what holds on a busy machine as well: the requests are there, without
/// an answer a command takes at least most of one wait (about 510 ms were measured), and the
/// fastest unanswered command is slower than the fastest answered one. The medians are
/// printed and not asserted.
#[test]
fn unanswered_cursor_requests_delay_every_command() {
    let _serial = serial();
    let target = Target::WindowsPowerShell;
    let mut medians = Vec::new();
    let mut fastest = Vec::new();
    for mute_terminal in [false, true] {
        let options = Options { mute_terminal, ..Options::default() };
        let Some(mut shell) = Shell::start(target, Home::new(), &options) else { return };
        if mute_terminal {
            // A session without answers was once seen to stop reacting. If that happens
            // here, say so after 20 seconds instead of using up the whole test.
            shell.step_limit = Some(Duration::from_secs(20));
        }
        shell.boot();
        let mut times = Vec::new();
        for _ in 0..5 {
            // Stay clear of the host's wait that follows the prompt: input typed during an
            // unanswered request was seen to get lost once (spike report, §3.1).
            std::thread::sleep(Duration::from_millis(1500));
            let typed = Instant::now();
            let ran = shell.run("echo ('con'+'sole-hi')");
            times.push(typed.elapsed());
            assert_eq!(ran.exit(), Some(0));
        }
        times.sort();
        let bytes = shell.cap.snapshot();
        let requests = find_all(&bytes, b"\x1b[6n").len();
        let prompts = verified(&bytes, &shell.auth)
            .iter()
            .filter(|seen| seen.marker == VerifiedMarker::PromptStart)
            .count();
        eprintln!(
            "MEASURE [{target:?}] cursor requests {}: {requests} requests for {prompts} prompts; \
             command round trip min {:?}, median {:?}, max {:?}",
            if mute_terminal { "unanswered" } else { "answered" },
            times[0],
            times[2],
            times[4]
        );
        assert!(requests >= prompts, "one request per prompt at least: {requests} < {prompts}");
        if mute_terminal {
            assert!(
                times[0] >= Duration::from_millis(400),
                "without an answer every command waits for the host: fastest was {:?}",
                times[0]
            );
        }
        medians.push(times[2]);
        fastest.push(times[0]);
        shell.finish();
    }
    // The comparison that cannot pass by accident on a slow machine: the same five commands,
    // and the best case without answers is slower than the best case with them.
    assert!(
        fastest[1] > fastest[0],
        "unanswered ({:?}) must be slower than answered ({:?})",
        fastest[1],
        fastest[0]
    );
    eprintln!(
        "MEASURE [{target:?}] median command round trip: answered {:?}, unanswered {:?}",
        medians[0], medians[1]
    );
}
