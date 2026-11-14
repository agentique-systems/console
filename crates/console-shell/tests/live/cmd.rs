//! Required test 13: `cmd.exe` with the `PROMPT` plan reports on the open channel only
//! (spec §5.4 table: "Partial"; ADR-008 decision 7; ADR-021 decision 2: a prompt-level
//! context that declares itself).

use console_shell::IntegrationLevel;

use crate::flow::osc_texts;
use crate::harness::{Home, Options, Osc, Shell, Target, find, serial};

/// The input-start marker of cmd's prompt: fixed `aid`, and the declaration that no
/// output-start marker will follow.
const INPUT_START: &str = "133;B;aid=cmd;level=prompt";

fn next_input(shell: &Shell, from: usize) -> Osc {
    shell.until_osc(from, "the input start (133;B)", |osc| osc.text() == INPUT_START)
}

/// Open-channel `D`, `A`, OSC 9;9 and `B` arrive around each command, all with `aid=cmd`;
/// no exit code and no command line is claimed; nothing is sent on OSC 7711; the session has
/// no bootstrap token at all; the console code page is UTF-8 (spec §6.6).
#[test]
fn test13_cmd_prompt_markers() {
    let _serial = serial();
    let home = Home::new();
    let home_path = home.path().to_str().expect("UTF-8").to_owned();
    let work = home.work().to_str().expect("UTF-8").to_owned();
    home.write("work\\utf8.txt", "é 日本 😀\r\n");
    let Some(mut shell) = Shell::start(Target::Cmd, home, &Options::default()) else { return };
    assert_eq!(shell.plan.level, IntegrationLevel::Partial);
    assert!(shell.plan.env.iter().all(|(name, _)| name == "PROMPT"), "{:?}", shell.plan);

    let first = next_input(&shell, 0);
    // `con^sole-hi` prints `console-hi`: the caret is cmd's escape character.
    shell.type_line("echo con^sole-hi");
    let second = next_input(&shell, first.end);
    // A program that writes UTF-8 bytes: they arrive unchanged only if the console code page
    // is 65001. ConPTY sessions start in the OEM code page; the plan's `/K chcp 65001` is
    // what switches it.
    shell.type_line("type utf8.txt");
    let third = next_input(&shell, second.end);
    shell.type_line("chcp");
    let fourth = next_input(&shell, third.end);
    // A command that fails: cmd still reports a bare `D`.
    shell.type_line("cmd /c exit 7");
    let fifth = next_input(&shell, fourth.end);
    // The carets keep the answers out of the echo of the typing.
    shell.type_line(
        "(if defined CONSOLE_BOOTSTRAP_TOKEN (echo token-s^et) else (echo token-cl^ean)) & \
         (if defined CONSOLE_NONCE (echo nonce-s^et) else (echo nonce-cl^ean))",
    );
    let sixth = next_input(&shell, fifth.end);
    shell.type_line("cd ..");
    let seventh = next_input(&shell, sixth.end);

    let bytes = shell.cap.snapshot();
    let prompt = |cwd: &str| {
        [
            "133;D;aid=cmd".to_owned(),
            "133;A;aid=cmd".to_owned(),
            format!("9;9;{cwd}"),
            INPUT_START.to_owned(),
        ]
    };
    let mut expected = Vec::new();
    for _ in 0..6 {
        expected.extend(prompt(&work));
    }
    expected.extend(prompt(&home_path));
    assert_eq!(osc_texts(&bytes, 0, seventh.end), expected, "markers around each command");

    // The output of a command lies between `B` and the next `D`.
    let between = |from: &Osc, to: &Osc| {
        let region = &bytes[from.end..to.start];
        let d = find(region, b"\x1b]133;D").expect("D before the next prompt");
        region[..d].to_vec()
    };
    assert!(find(&between(&first, &second), b"console-hi").is_some());
    let typed = between(&second, &third);
    assert!(
        find(&typed, "é 日本 😀".as_bytes()).is_some(),
        "UTF-8 file content did not round-trip: {:?}",
        crate::harness::printable(&typed)
    );
    assert!(String::from_utf8_lossy(&between(&third, &fourth)).contains("65001"));
    // cmd got no bootstrap token (there is no script that could take it out of the
    // environment again and say hello), and the variable of the design before the rekey is
    // not there either. The two names are asked for by name: what other `CONSOLE_…`
    // variables the test runner has is not this test's business.
    let answer = String::from_utf8_lossy(&between(&fifth, &sixth)).into_owned();
    assert!(answer.contains("token-clean") && answer.contains("nonce-clean"), "{answer}");
    assert!(!answer.contains("token-set") && !answer.contains("nonce-set"), "{answer}");
    // No exit code is claimed anywhere (spec §5.4 rule 6), and nothing is "verified".
    assert!(find(&bytes, b"]133;D;0").is_none() && find(&bytes, b"]133;D;7").is_none());
    assert!(find(&bytes, b"]133;C").is_none(), "cmd has no output-start marker");
    assert!(find(&bytes, b"]7711;").is_none());
    shell.finish();
}

/// The user's own prompt text stays, wrapped in the markers.
#[test]
fn cmd_keeps_the_users_prompt() {
    let _serial = serial();
    let options = Options { env: &[("PROMPT", "TEST$G$S")], ..Options::default() };
    let Some(mut shell) = Shell::start(Target::Cmd, Home::new(), &options) else { return };
    let first = next_input(&shell, 0);
    let bytes = shell.cap.snapshot();
    assert!(
        bytes[..first.start].ends_with(b"TEST> "),
        "{:?}",
        String::from_utf8_lossy(&bytes[first.start.saturating_sub(40)..first.start])
    );
    shell.type_line("echo con^sole-hi");
    let second = next_input(&shell, first.end);
    assert!(find(&shell.cap.snapshot()[first.end..second.start], b"console-hi").is_some());
    shell.finish();
}

/// Ctrl-C (byte 0x03) during a running program: the program ends and cmd shows its next
/// prompt with the usual markers. cmd reports no exit code for it, as for every command.
#[test]
fn ctrl_c_ends_the_program_and_the_next_prompt_follows() {
    let _serial = serial();
    let Some(mut shell) = Shell::start(Target::Cmd, Home::new(), &Options::default()) else {
        return;
    };
    let first = next_input(&shell, 0);
    shell.type_line("ping -n 60 127.0.0.1");
    // The program is running once it has printed its first line.
    let running = shell.wait_text("Pinging", first.end, crate::harness::STEP_TIMEOUT);
    shell.send(b"\x03");
    let second = next_input(&shell, running);
    let bytes = shell.cap.snapshot();
    let between = String::from_utf8_lossy(&bytes[running..second.start]).into_owned();
    eprintln!("MEASURE [Cmd] Ctrl-C during `ping`: {:?}", osc_texts(&bytes, running, second.end));
    assert!(between.contains("^C"), "cmd echoes the interrupt: {between}");
    assert!(!between.contains("Reply from") || between.matches("Reply from").count() < 30);
    assert_eq!(
        osc_texts(&bytes, running, second.end)[..2],
        ["133;D;aid=cmd", "133;A;aid=cmd"],
        "a bare command end, then the next prompt"
    );
    // The session is still usable.
    shell.type_line("echo con^sole-hi");
    let third = next_input(&shell, second.end);
    assert!(find(&shell.cap.snapshot()[second.end..third.start], b"console-hi").is_some());
    shell.finish();
}

/// The batch file that switches the code page lives in the integration directory, and its
/// path is the one argument Console adds for cmd. A directory name with everything `cmd.exe`
/// gives a meaning to must still work: the PTY adapter quotes the argument as data.
#[test]
fn cmd_starts_from_an_integration_dir_with_hostile_characters() {
    let _serial = serial();
    let home = Home::new().with_integration_dir("it &%TEMP%!x$y 'q' (z);=,^ é日本");
    let Some(mut shell) = Shell::start(Target::Cmd, home, &Options::default()) else { return };
    assert!(shell.plan.args[1].contains("it &%TEMP%!x$y 'q' (z);=,^ é日本"), "{:?}", shell.plan);
    let first = next_input(&shell, 0);
    shell.type_line("chcp");
    let second = next_input(&shell, first.end);
    let bytes = shell.cap.snapshot();
    let output = String::from_utf8_lossy(&bytes[first.end..second.start]).into_owned();
    assert!(output.contains("65001"), "the batch file ran: {output}");
    // Nothing in the path was run or expanded on the way.
    let start_up = String::from_utf8_lossy(&bytes[..first.start]).into_owned();
    assert!(!start_up.contains("is not recognized"), "{start_up}");
    shell.finish();
}
