//! Git Bash-only tests: the user's startup files, prompt customisation, the `DEBUG`-trap hook
//! that bash older than 4.4 gets, history rules, a nested bash, and the open-channel variant.

use console_shell::{IntegrationLevel, ShellKind, VerifiedMarker, remote_install_snippet};

use crate::flow::osc_texts;
use crate::harness::{
    Home, Options, START_TIMEOUT, STEP_TIMEOUT, Shell, Target, briefs, find, oscs_7711, serial,
};

/// Startup files that record each time they are read.
fn write_startup_files(home: &Home) {
    // Each of the user's files also notes whether it, or a program it starts, can see the
    // bootstrap token. The launch wrapper takes it out of the environment, and spends it on
    // the hello, before it sources them.
    const SEES: &str = "echo \"self=${CONSOLE_BOOTSTRAP_TOKEN:-clean} \
                        child=$(\"$BASH\" -c 'echo ${CONSOLE_BOOTSTRAP_TOKEN:-clean}')\" >> ~/nonce.txt\n";
    home.write(".bash_profile", &format!("echo bash_profile >> ~/loads.txt\n{SEES}"));
    home.write(".bash_login", "echo bash_login >> ~/loads.txt\n");
    home.write(".profile", "echo profile >> ~/loads.txt\n");
    home.write(
        ".bashrc",
        "echo bashrc >> ~/loads.txt\n\
         echo \"self=${CONSOLE_BOOTSTRAP_TOKEN:-clean} child=$(\"$BASH\" -c 'echo ${CONSOLE_BOOTSTRAP_TOKEN:-clean}')\" >> ~/nonce.txt\n\
         PS1='TESTPROMPT\\$ '\n\
         PROMPT_COMMAND='user_status=$?; user_prompts=$(( ${user_prompts:-0} + 1 ))'\n\
         alias printf='echo ALIASED'\n",
    );
}

fn loads(home_path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(home_path.join("loads.txt"))
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Spec §5.4: "User configuration still loads normally." A login shell reads the first of
/// `~/.bash_profile`, `~/.bash_login`, `~/.profile`, once, and not `~/.bashrc`.
#[test]
fn login_shell_reads_the_login_file_once() {
    let _serial = serial();
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    write_startup_files(&home);
    let options = Options { args: &["--login", "-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };
    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    assert_eq!(shell.run("echo con''sole-hi").exit(), Some(0));
    assert_eq!(loads(&home_path), ["bash_profile"]);
    // Neither the user's file nor a program it started saw the nonce.
    let seen = std::fs::read_to_string(home_path.join("nonce.txt")).expect("the file ran");
    assert_eq!(seen.trim(), "self=clean child=clean");
    shell.finish();
}

/// A non-login shell reads `~/.bashrc`, once. The user's prompt, `PROMPT_COMMAND` and aliases
/// keep working around the integration.
#[test]
fn interactive_shell_reads_bashrc_once_and_keeps_the_users_prompt() {
    let _serial = serial();
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    write_startup_files(&home);
    let options = Options { args: &["-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };

    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"]);
    assert_eq!(loads(&home_path), ["bashrc"]);

    // The user's PS1 draws the prompt, and the input-start marker follows it directly.
    let bytes = shell.cap.snapshot();
    let i = boot.last().expect("I");
    assert!(
        bytes[..i.start].ends_with(b"TESTPROMPT$ "),
        "before I: {:?}",
        String::from_utf8_lossy(&bytes[i.start.saturating_sub(40)..i.start])
    );

    // The user's PROMPT_COMMAND still runs once per prompt (one prompt so far)…
    let ran = shell.run("echo prompts-$user_prompts");
    assert!(ran.output_text().contains("prompts-1"), "{}", ran.output_text());
    // …and sees the exit status of the user's command, not that of the integration's hook
    // which runs before it.
    assert_eq!(shell.run("(exit 9)").exit(), Some(9));
    let ran = shell.run("echo status-$user_status prompts-$user_prompts");
    assert!(ran.output_text().contains("status-9 prompts-3"), "{}", ran.output_text());

    // A user alias for a command the integration uses changes nothing for the integration,
    // and still works for the user.
    let ran = shell.run("printf x");
    assert!(ran.output_text().contains("ALIASED x"), "{}", ran.output_text());
    assert_eq!(ran.names()[0], "X(printf x)");

    assert_eq!(loads(&home_path), ["bashrc"], "nothing was read a second time");
    // Neither the user's file nor a program it started saw the nonce.
    let seen = std::fs::read_to_string(home_path.join("nonce.txt")).expect("the file ran");
    assert_eq!(seen.trim(), "self=clean child=clean");
    shell.finish();
}

/// The hook for bash older than 4.4 (macOS ships 3.2): a `DEBUG` trap instead of `PS0`.
/// Git Bash is newer, so the script is told to take that path; the markers are the same.
#[test]
fn debug_trap_hook_reports_the_same_markers() {
    let _serial = serial();
    let options = Options {
        args: &["--login", "-i"],
        env: &[("CONSOLE_BASH_HOOK", "debug")],
        ..Options::default()
    };
    let Some(mut shell) = Shell::start(Target::GitBash, Home::new(), &options) else { return };
    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"]);
    assert!(matches!(boot[0].marker, VerifiedMarker::Hello { level: IntegrationLevel::Full, .. }));

    let ran = shell.run("echo con''sole-hi | cat; echo two");
    assert_eq!(ran.names(), ["X(echo con''sole-hi | cat; echo two)", "E(0)", "W", "P"]);
    assert!(ran.output_text().contains("console-hi"));
    assert_eq!(shell.run("$BASH -c 'exit 7'").exit(), Some(7));
    assert_eq!(shell.enter_blank(""), ["W", "P"]);
    // The statuses of a pipeline survive the trap and the prompt hooks.
    shell.run("false | true | (exit 3)");
    let ran = shell.run("echo \"statuses=${PIPESTATUS[*]}.\"");
    assert!(ran.output_text().contains("statuses=1 0 3."), "{}", ran.output_text());
    // This really was the trap path, and the switch did not stay in the environment.
    let ran = shell.run("trap -p DEBUG");
    assert!(ran.output_text().contains("__console_debug"), "{}", ran.output_text());
    let ran = shell.run("echo \"ps0=[$PS0] hook=${CONSOLE_BASH_HOOK:-gone}\"");
    assert!(ran.output_text().contains("ps0=[] hook=gone"), "{}", ran.output_text());
    shell.finish();
}

/// Spec §5.4 rule 6 ("no inference"): bash learns the command line from its history. A line
/// that history did not record is reported without a command line, never with an older one.
#[test]
fn a_line_hidden_from_history_is_not_guessed() {
    let _serial = serial();
    let home = Home::new();
    home.write(".bash_profile", "HISTCONTROL=ignoreboth\n");
    let options = Options { args: &["--login", "-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };
    shell.boot();

    assert_eq!(shell.run("echo one").names()[0], "X(echo one)");
    // A leading blank keeps the line out of history: output start without a command line.
    let ran = shell.run(" echo con''sole-hi");
    assert_eq!(ran.names(), ["X(?)", "E(0)", "W", "P"]);
    assert!(ran.output_text().contains("console-hi"));
    // A repeated line is not recorded either, and under `ignoreboth` that cannot be told
    // from a hidden one.
    assert_eq!(shell.run("echo two").names()[0], "X(echo two)");
    assert_eq!(shell.run("echo two").names()[0], "X(?)");

    // With `ignoredups` alone a repeated line is known: it equals the newest entry.
    shell.run("HISTCONTROL=ignoredups");
    assert_eq!(shell.run("echo three").names()[0], "X(echo three)");
    assert_eq!(shell.run("echo three").names()[0], "X(echo three)");
    assert_eq!(shell.run(" echo four").names()[0], "X( echo four)");
    shell.finish();
}

/// Command lines keep their exact text: several commands, quotes, and several lines.
#[test]
fn command_lines_are_exact() {
    let _serial = serial();
    let options = Options { args: &["--login", "-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, Home::new(), &options) else { return };
    shell.boot();

    let line = r#"echo "a  b" 'c;d' | tr a-z A-Z; echo $((6 * 7)) # done"#;
    let ran = shell.run(line);
    assert_eq!(ran.names()[0], format!("X({line})"));
    assert!(ran.output_text().contains("A  B C;D") && ran.output_text().contains("42"));

    // A command over several lines arrives as bash records it in its history.
    let typed_at = shell.cap.snapshot().len();
    shell.type_line("for i in 1 2; do");
    shell.wait_text("> ", typed_at, STEP_TIMEOUT);
    shell.type_line("echo n$i");
    shell.type_line("done");
    let ran = shell.finish_run(typed_at);
    assert_eq!(ran.names()[0], "X(for i in 1 2; do echo n$i; done)");
    assert!(ran.output_text().contains("n1") && ran.output_text().contains("n2"));

    // A command line longer than the payload limit is cut and flagged.
    let long = format!("echo {} | wc -c", "x".repeat(3500));
    let ran = shell.run(&long);
    match &ran.markers[0].marker {
        VerifiedMarker::OutputStart { command: Some(command), truncated: true } => {
            assert_eq!(command.len(), 3000);
            assert!(long.starts_with(command.as_str()));
        }
        other => panic!("expected a truncated command line, got {other:?}"),
    }
    assert!(ran.output_text().contains("3501"), "{}", ran.output_text());
    shell.finish();
}

/// Required test 12 for bash: a nested bash without injection is silent, although it inherits
/// the exported `PS1` (Git for Windows exports it), because `PS1` only names a variable the
/// nested shell does not have.
#[test]
fn nested_bash_is_silent() {
    let _serial = serial();
    let options = Options { args: &["--login", "-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, Home::new(), &options) else { return };
    shell.boot();

    let typed_at = shell.cap.snapshot().len();
    // `$BASH` and never a bare `bash`: on Windows that name can also be the WSL launcher.
    shell.type_line("\"$BASH\" --norc -i");
    let inside =
        shell.peek("the output start (X)", |m| matches!(m, VerifiedMarker::OutputStart { .. })).end;
    let prompt = shell.wait_text("$ ", inside, START_TIMEOUT);
    shell.type_line(
        "echo nested-$((40+2)) token=${CONSOLE_BOOTSTRAP_TOKEN:-none} \
         nonce=${__console_nonce:-none} mark=${__console_input:-none}",
    );
    let answered =
        shell.wait_text("nested-42 token=none nonce=none mark=none", prompt, STEP_TIMEOUT);
    shell.wait_text("$ ", answered, STEP_TIMEOUT);
    shell.type_line("exit");
    let ran = shell.finish_run(typed_at);

    assert_eq!(oscs_7711(&ran.output), Vec::new(), "no OSC 7711 from inside");
    let inner = osc_texts(&ran.output, 0, ran.output.len());
    assert!(inner.iter().all(|osc| !osc.starts_with("133;")), "{inner:?}");
    shell.finish();
}

/// ADR-008 decision 6: sourced from `~/.bashrc` without a nonce, the same script reports on
/// the open channel (OSC 133 with `aid`, OSC 7) and never on OSC 7711.
#[test]
fn open_channel_without_a_nonce() {
    let _serial = serial();
    let snippet = remote_install_snippet(ShellKind::Bash).expect("snippet");
    let start = snippet.find("EOF'\n").expect("here-document start") + 5;
    let end = snippet.find("\nCONSOLE_INTEGRATION_EOF\n").expect("here-document end") + 1;
    let home = Home::new();
    home.write(".config/console/console.bash", &snippet[start..end]);
    home.write(".bashrc", "PS1='TESTPROMPT\\$ '\n. ~/.config/console/console.bash\n");
    let options = Options { args: &["-i"], no_injection: true, ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };

    let first =
        shell.until_osc(0, "the first input start (133;B)", |osc| osc.text().starts_with("133;B"));
    shell.type_line("echo con''sole-hi");
    let done = shell
        .until_osc(first.end, "the command end (133;D)", |osc| osc.text().starts_with("133;D"));
    let next = shell
        .until_osc(done.end, "the next input start (133;B)", |osc| osc.text().starts_with("133;B"));
    shell.type_line("(exit 7)");
    let failed =
        shell.until_osc(next.end, "the command end (133;D)", |osc| osc.text().starts_with("133;D"));
    let last = shell.until_osc(failed.end, "the next input start (133;B)", |osc| {
        osc.text().starts_with("133;B")
    });

    let bytes = shell.cap.snapshot();
    let texts = osc_texts(&bytes, 0, last.end);
    let aid = texts[1].strip_prefix("133;A;aid=").expect("133;A with aid").to_owned();
    assert!(!aid.is_empty() && aid.bytes().all(|b| b.is_ascii_digit()), "{aid}");
    let cwd = texts[0].clone();
    assert!(cwd.starts_with("7;file://") && cwd.ends_with("/work"), "{cwd}");
    assert_eq!(
        texts,
        [
            cwd.clone(),
            format!("133;A;aid={aid}"),
            format!("133;B;aid={aid}"),
            format!("133;C;aid={aid}"),
            format!("133;D;0;aid={aid}"),
            cwd.clone(),
            format!("133;A;aid={aid}"),
            format!("133;B;aid={aid}"),
            format!("133;C;aid={aid}"),
            format!("133;D;7;aid={aid}"),
            cwd,
            format!("133;A;aid={aid}"),
            format!("133;B;aid={aid}"),
        ]
    );
    assert!(find(&bytes, b"]7711;").is_none(), "no verified channel without a nonce");
    shell.finish();
}

/// A host that has the manual install in `~/.bashrc` and is also started by Console. The
/// launch wrapper has said hello before `~/.bashrc` is read, so the manual copy finds the
/// session nonce as a variable of this very shell and reports on the verified channel: one
/// hello (the wrapper's), and no OSC 133. The manual copy itself never reads a token.
#[test]
fn manual_install_plus_injection_reports_once_on_the_verified_channel() {
    let _serial = serial();
    let snippet = remote_install_snippet(ShellKind::Bash).expect("snippet");
    let start = snippet.find("EOF'\n").expect("here-document start") + 5;
    let end = snippet.find("\nCONSOLE_INTEGRATION_EOF\n").expect("here-document end") + 1;
    let home = Home::new();
    home.write(".config/console/console.bash", &snippet[start..end]);
    home.write(".bashrc", ". ~/.config/console/console.bash\n");
    let options = Options { args: &["-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };

    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    let ran = shell.run("echo con''sole-hi");
    assert_eq!(ran.names(), ["X(echo con''sole-hi)", "E(0)", "W", "P"]);
    let bytes = shell.cap.snapshot();
    assert!(osc_texts(&bytes, 0, bytes.len()).iter().all(|osc| osc.starts_with("7711;")));
    let hellos = shell
        .markers()
        .iter()
        .filter(|seen| matches!(seen.marker, VerifiedMarker::Hello { .. }))
        .count();
    assert_eq!(hellos, 1);
    shell.finish();
}

/// bash is started with `--init-file <integration_dir>/console-init.bash`. A directory name
/// with spaces, shell operators, quotes and non-ASCII characters must work unchanged.
#[test]
fn bash_starts_from_an_integration_dir_with_hostile_characters() {
    let _serial = serial();
    let home = Home::new().with_integration_dir("it &%TEMP%!x$y 'q' (z);=,^ é日本");
    let options = Options { args: &["--login", "-i"], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };
    assert!(shell.plan.args[1].contains("it &%TEMP%!x$y 'q' (z);=,^ é日本"), "{:?}", shell.plan);
    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    let ran = shell.run("echo con''sole-hi");
    assert_eq!(ran.names(), ["X(echo con''sole-hi)", "E(0)", "W", "P"]);
    shell.finish();
}

/// A `.bashrc` whose function `see` writes down what it finds in `PIPESTATUS` and `$?`, the
/// way a prompt theme reads them, followed by `rest` (which says where `see` is called from).
fn bashrc_that_records_statuses(rest: &str) -> String {
    format!(
        "see() {{ local r=$? p=\"${{PIPESTATUS[*]}}\"; echo \"$1 ps=[$p] ?=$r\" >> ~/seen.txt; }}\n{rest}\n"
    )
}

/// The lines `see` wrote for one caller, without the one from the first prompt (what the
/// start-up files leave in `PIPESTATUS` is not the subject).
fn seen(home_path: &std::path::Path, caller: &str) -> Vec<String> {
    let prefix = format!("{caller} ");
    std::fs::read_to_string(home_path.join("seen.txt"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
        .skip(1)
        .collect()
}

/// Review finding (round 2): the user's own `PROMPT_COMMAND` entries, and prompt themes that
/// read the statuses there or from a command substitution in `PS1`, must see `$?` and
/// `PIPESTATUS` of the user's command, as without Console (spec §5.4: "User configuration
/// still loads normally"). Console's hook runs first; what comes after it must not notice.
fn user_prompt_code_sees_the_statuses(bashrc: &str, env: &[(&str, &str)], callers: &[&str]) {
    let _serial = serial();
    let home = Home::new();
    let home_path = home.path().to_path_buf();
    home.write(".bashrc", &bashrc_that_records_statuses(bashrc));
    let options = Options { args: &["-i"], env, ..Options::default() };
    let Some(mut shell) = Shell::start(Target::GitBash, home, &options) else { return };
    assert_eq!(briefs(&shell.boot()), ["H", "W", "P", "I"]);
    assert_eq!(shell.run("false | true | (exit 3)").exit(), Some(3));
    // A negated pipeline: the statuses of its commands, and the opposite result.
    assert_eq!(shell.run("! true | false").exit(), Some(0));
    assert_eq!(shell.run("! false | true").exit(), Some(1));
    // A plain command, not a lone subshell: the hook for older bash does not see those.
    assert_eq!(shell.run("\"$BASH\" -c 'exit 5'").exit(), Some(5));
    for caller in callers {
        assert_eq!(
            seen(&home_path, caller),
            ["ps=[1 0 3] ?=3", "ps=[0 1] ?=0", "ps=[1 0] ?=1", "ps=[5] ?=5"],
            "what `{caller}` saw"
        );
    }
    shell.finish();
}

/// The default case: `PROMPT_COMMAND` is a string. bash 5.1 and later gets it as one entry of
/// an array, and bash runs every entry with the user's statuses. A function called from a
/// command substitution in `PS1` sees them too.
#[test]
fn a_users_prompt_command_string_sees_pipestatus() {
    user_prompt_code_sees_the_statuses(
        "PROMPT_COMMAND='see user'\nPS1='$(see ps1)TESTPROMPT\\$ '",
        &[],
        &["user", "ps1"],
    );
}

/// `PROMPT_COMMAND` as an array (bash 5.1 and later): every entry of the user's sees them.
#[test]
fn a_users_prompt_command_array_sees_pipestatus() {
    user_prompt_code_sees_the_statuses(
        "PROMPT_COMMAND=('see one' 'see two')",
        &[],
        &["one", "two"],
    );
}

/// The path for bash older than 5.1, where `PROMPT_COMMAND` stays one string: a pipeline of
/// the same shape runs between Console's hook and the user's text and gives the statuses
/// back. Forced on Git Bash's newer bash, as for the `DEBUG`-trap hook.
#[test]
fn a_users_prompt_command_sees_pipestatus_on_the_path_for_older_bash() {
    user_prompt_code_sees_the_statuses(
        "PROMPT_COMMAND='see user'\nPS1='$(see ps1)TESTPROMPT\\$ '",
        &[("CONSOLE_BASH_HOOK", "debug")],
        &["user", "ps1"],
    );
}
