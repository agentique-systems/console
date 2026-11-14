//! Required tests 5 to 9 and 11, for PowerShell 7, Windows PowerShell 5.1 and Git Bash.
//!
//! Each test starts the shell from its injection plan with no user arguments beyond what a
//! profile for that shell would pass (`--login -i` for Git Bash), types commands, and reads
//! the raw output.

use std::time::Duration;

use console_shell::{AuthState, INTEGRATION_VERSION, IntegrationLevel, VerifiedMarker};

use crate::flow::{cwd_of, only_verified_markers, without_cursor_traffic};
use crate::harness::{
    Home, Options, STEP_TIMEOUT, Shell, Target, briefs, command_lines, descendants, find, serial,
};

/// The commands a test types, in one shell's language. Where a test looks for output, the
/// typed text never contains the output itself, so the echo of the typing cannot satisfy it.
struct Dialect {
    /// The name the shell gives in its hello.
    name: &'static str,
    /// Prints `console-hi` and a newline.
    hello: &'static str,
    /// Fails with exit code 7.
    exit_7: &'static str,
    /// Prints `console-nonl` without a newline.
    no_newline: &'static str,
    /// Runs for 30 seconds unless interrupted.
    sleep: &'static str,
    /// What `E` reports for the interrupted [`Dialect::sleep`].
    interrupted: i32,
    /// Changes to the parent directory.
    up: &'static str,
    /// Changes to the directory `dir é 日本`.
    into_unicode: &'static str,
    /// Prints `é 日本 😀` from ASCII input.
    unicode_out: &'static str,
    /// Prints the console code page as a native child sees it.
    code_page: &'static str,
    /// Has a native program write the bytes of `utf8.txt` to the console.
    native_utf8: &'static str,
    /// A line with non-ASCII characters in it, which prints them back.
    unicode_typed: &'static str,
    /// Lists the environment as a child process sees it.
    child_env: &'static str,
    /// A variable every child environment has, to prove the listing ran.
    env_witness: &'static str,
    /// The path separator of working directories.
    separator: char,
}

const POWERSHELL: Dialect = Dialect {
    name: "",
    hello: "echo ('con'+'sole-hi')",
    exit_7: "cmd /c exit 7",
    no_newline: "[Console]::Write('con'+'sole-nonl')",
    sleep: "Start-Sleep 30",
    interrupted: 1,
    up: "Set-Location ..",
    into_unicode: "Set-Location 'dir é 日本'",
    unicode_out: "[char]0xE9 + ' ' + [char]0x65E5 + [char]0x672C + ' ' + [char]::ConvertFromUtf32(0x1F600)",
    code_page: "cmd /c chcp",
    native_utf8: "cmd /c type utf8.txt",
    unicode_typed: "Write-Output 'é日本'",
    child_env: "cmd /c set",
    env_witness: "USERPROFILE=",
    separator: '\\',
};

const BASH: Dialect = Dialect {
    name: "bash",
    hello: "echo con''sole-hi",
    exit_7: "(exit 7)",
    no_newline: "printf %s con''sole-nonl",
    sleep: "sleep 30",
    interrupted: 130,
    up: "cd ..",
    into_unicode: "cd 'dir é 日本'",
    unicode_out: r"printf '\xc3\xa9 \xe6\x97\xa5\xe6\x9c\xac \xf0\x9f\x98\x80\n'",
    code_page: "cmd.exe //c chcp",
    native_utf8: "cmd.exe //c type utf8.txt",
    unicode_typed: "echo 'é日本'",
    child_env: "env",
    env_witness: "HOME=",
    separator: '/',
};

fn dialect(target: Target) -> Dialect {
    match target {
        Target::Pwsh => Dialect { name: "pwsh", ..POWERSHELL },
        Target::WindowsPowerShell => Dialect { name: "powershell", ..POWERSHELL },
        Target::GitBash => BASH,
        Target::Cmd => unreachable!("cmd has its own tests"),
    }
}

/// The arguments a profile for this shell passes.
fn user_args(target: Target) -> &'static [&'static str] {
    match target {
        Target::GitBash => &["--login", "-i"],
        _ => &[],
    }
}

fn start(target: Target, home: Home) -> Option<Shell> {
    Shell::start(target, home, &Options { args: user_args(target), ..Options::default() })
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// Declares one test per shell that runs `$body(target)`.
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

/// Required test 5: start-up emits `H` then `P`, `I`; a simple command yields `X` with the
/// exact command line, `E;0` and the next `P`; a failing command yields its exit code; Enter
/// on an empty line yields a new prompt without `X`/`E` (spec §5.4 rule 6).
fn boundaries(target: Target) {
    let _serial = serial();
    let d = dialect(target);
    let Some(mut shell) = start(target, Home::new()) else { return };

    let boot = shell.boot();
    assert_eq!(briefs(&boot), ["H", "W", "P", "I"], "start-up markers");
    match &boot[0].marker {
        VerifiedMarker::Hello { shell: name, pid, version, level } => {
            assert_eq!(name, d.name);
            assert_eq!(version, INTEGRATION_VERSION);
            assert_eq!(*level, IntegrationLevel::Full);
            assert_ne!(*pid, 0);
            if target == Target::WindowsPowerShell {
                // Only here is the id certain to be that of the process Console started:
                // MSYS2 numbers its processes itself, Git's `bin/bash.exe` and a pwsh
                // installed as a .NET tool are launchers that start the real shell.
                assert_eq!(*pid, shell.session.pid());
            }
        }
        other => panic!("first marker is {other:?}"),
    }

    let ran = shell.run(d.hello);
    assert_eq!(ran.names(), strings(&[&format!("X({})", d.hello), "E(0)", "W", "P"]));
    assert!(ran.output_text().contains("console-hi"), "output: {:?}", ran.output_text());
    assert!(
        find(&ran.echo, b"console-hi").is_none(),
        "the output must come after X, not before it"
    );

    let ran = shell.run(d.exit_7);
    assert_eq!(ran.names(), strings(&[&format!("X({})", d.exit_7), "E(7)", "W", "P"]));

    if target != Target::GitBash {
        // A cmdlet that fails has no exit code of its own: the script derives 1 from `$?`,
        // and does not repeat the 7 a native program left in $LASTEXITCODE (more cases in
        // `powershell::exit_codes_are_not_taken_from_a_stale_lastexitcode`).
        let ran = shell.run(r"Get-Item C:\nope-nope-nope");
        assert_eq!(ran.exit(), Some(1));
        let ran = shell.run("cmd /c exit 0");
        assert_eq!(ran.exit(), Some(0));
    } else {
        // The statuses of a pipeline survive the hooks that run between two commands.
        shell.run("false | true | (exit 3)");
        let ran = shell.run("echo \"statuses=${PIPESTATUS[*]}.\"");
        assert!(ran.output_text().contains("statuses=1 0 3."), "{}", ran.output_text());
        // Also across an empty line, which runs the prompt hooks once more.
        shell.run("false | true | (exit 3)");
        assert_eq!(shell.enter_blank(""), ["W", "P"]);
        let ran = shell.run("echo \"statuses=${PIPESTATUS[*]}.\"");
        assert!(ran.output_text().contains("statuses=1 0 3."), "{}", ran.output_text());
    }

    assert_eq!(shell.enter_blank(""), ["W", "P"], "Enter on an empty line claims no command");
    assert_eq!(shell.enter_blank("   "), ["W", "P"], "a blank line claims no command");

    // The shell still works after the blank lines.
    let ran = shell.run(d.hello);
    assert_eq!(ran.exit(), Some(0));
    shell.finish();
}
for_shells!(test05_boundaries, crate::shells::boundaries);

/// Required test 6: `cd` is reported with `W` in the shell's own path syntax.
fn working_directory(target: Target) {
    let _serial = serial();
    let d = dialect(target);
    let home = Home::new();
    let home_name = home.path().file_name().expect("name").to_str().expect("UTF-8").to_owned();
    let home_path = home.path().to_str().expect("UTF-8").to_owned();
    std::fs::create_dir(home.path().join("dir é 日本")).expect("create the directory");
    let Some(mut shell) = start(target, home) else { return };

    let first = cwd_of(&shell.boot());
    let sep = d.separator;
    assert!(first.ends_with(&format!("{home_name}{sep}work")), "{first}");

    let parent = shell.run(d.up).cwd();
    assert!(parent.ends_with(&home_name), "{parent}");
    if target == Target::GitBash {
        // MSYS2 syntax: rooted at `/`, forward slashes, no drive colon.
        assert!(parent.starts_with('/') && !parent.contains('\\') && !parent.contains(':'));
    } else {
        assert!(parent.eq_ignore_ascii_case(&home_path), "{parent} is not {home_path}");
    }

    // Spaces and non-ASCII characters survive the encoding.
    let ran = shell.run(d.into_unicode);
    assert_eq!(ran.exit(), Some(0));
    assert_eq!(ran.cwd(), format!("{parent}{sep}dir é 日本"));

    // The directory is reported at every prompt, also when it did not change.
    assert_eq!(shell.run(d.hello).cwd(), format!("{parent}{sep}dir é 日本"));
    shell.finish();
}
for_shells!(test06_working_directory, crate::shells::working_directory);

/// Required test 7 (Scenario F, spec §5.5 item 3): for output without a trailing newline,
/// `E` arrives right after the output bytes and the next prompt starts after it.
fn no_trailing_newline(target: Target) {
    let _serial = serial();
    let d = dialect(target);
    let Some(mut shell) = start(target, Home::new()) else { return };
    shell.boot();

    let ran = shell.run(d.no_newline);
    assert_eq!(ran.exit(), Some(0));
    let (e, p) = (ran.e(), ran.p());
    // Between the output and E the console host may talk to the terminal about the cursor
    // (a program read the cursor position, so the host asked: `CSI 6 n`, then `CSI r;c H`).
    // Those bytes come from the host, not from the shell, and print nothing.
    let before_e = without_cursor_traffic(&ran.bytes[..e.start]);
    assert!(
        before_e.ends_with(b"console-nonl"),
        "E must follow the output directly; before E: {:?}",
        String::from_utf8_lossy(&ran.bytes[e.start.saturating_sub(40)..e.start])
    );
    assert!(e.end <= p.start, "the prompt starts after the command end");
    assert!(
        only_verified_markers(&ran.bytes, e.end, p.start),
        "nothing but markers between E and P: {:?}",
        String::from_utf8_lossy(&ran.bytes[e.end..p.start])
    );
    shell.finish();
}
for_shells!(test07_no_trailing_newline, crate::shells::no_trailing_newline);

/// Required test 8: a command interrupted with Ctrl-C (byte 0x03) ends with an `E`, and
/// Ctrl-C on a line being edited gives a new `P` without `X`/`E`.
fn ctrl_c(target: Target) {
    let _serial = serial();
    let d = dialect(target);
    let Some(mut shell) = start(target, Home::new()) else { return };
    shell.boot();

    let typed_at = shell.cap.snapshot().len();
    shell.type_line(d.sleep);
    shell.until(STEP_TIMEOUT, "the output start (X)", |m| {
        matches!(m, VerifiedMarker::OutputStart { .. })
    });
    // Let the command get going before it is interrupted.
    std::thread::sleep(Duration::from_millis(1500));
    shell.send(b"\x03");
    let end = shell.until(STEP_TIMEOUT, "the command end (E) after Ctrl-C", |m| {
        matches!(m, VerifiedMarker::CommandEnd { .. })
    });
    let after = shell.until_input(STEP_TIMEOUT);
    eprintln!(
        "MEASURE [{target:?}] Ctrl-C during `{}`: {:?} then {:?}",
        d.sleep,
        briefs(&end),
        briefs(&after)
    );
    assert_eq!(briefs(&end), [format!("E({})", d.interrupted)]);
    assert_eq!(briefs(&after)[..2], ["W", "P"]);
    assert!(shell.cap.snapshot().len() > typed_at);

    // Ctrl-C while a line is being edited: the line is dropped and a new prompt follows.
    let before = shell.cap.snapshot().len();
    shell.send(b"abcxyz");
    shell.wait_text("abcxyz", before, STEP_TIMEOUT);
    shell.send(b"\x03");
    let after = shell.until_input(STEP_TIMEOUT);
    eprintln!("MEASURE [{target:?}] Ctrl-C at the prompt: {:?}", briefs(&after));
    assert_eq!(briefs(&after), ["W", "P", "I"], "a new prompt, and no command claimed");

    // The shell is still usable.
    assert_eq!(shell.run(d.hello).exit(), Some(0));
    shell.finish();
}
for_shells!(test08_ctrl_c, crate::shells::ctrl_c);

/// Required test 9 of WP M1-06 and test 4 of WP M1-15: neither secret is visible to a child
/// process, in the environment, on a command line, or in the listings where the design
/// hides it, and neither ever appears in the output stream outside OSC 7711
/// ([`Shell::finish`] checks the whole stream). The hello carries a nonce that is not the
/// token, and a second session gets another one.
fn secrets_are_hidden(target: Target) {
    let _serial = serial();
    let d = dialect(target);
    let Some(mut shell) = start(target, Home::new()) else { return };
    shell.boot();
    let token = shell.auth.token.as_hex().to_owned();
    let nonce = shell.session_nonce();
    assert!(
        nonce.len() == 32
            && nonce.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "the nonce is 32 lowercase hex digits"
    );
    assert_ne!(nonce, token, "the session nonce is not the bootstrap token");
    assert_eq!(shell.auth_state(), AuthState::Verified);

    let listings: &[&str] = match target {
        Target::GitBash => &[
            d.child_env,
            // Everything bash would hand to a child, PS1 included (Git for Windows exports it).
            "export -p",
            "$BASH -c 'echo child-${CONSOLE_BOOTSTRAP_TOKEN:-none}; env'",
        ],
        _ => &[
            d.child_env,
            "Get-ChildItem Env: | Format-Table -AutoSize | Out-String -Width 400",
            // The shell's own variables, as a user listing them would see them. PowerShell 7
            // prints the first entries of a table-valued variable, in an order that changes
            // from process to process, so the integration's own state is dumped in full too.
            "Get-Variable | Format-Table -AutoSize | Out-String -Width 400",
            "$__ConsoleShell.GetEnumerator() | Format-List | Out-String -Width 400",
            "Get-Variable | ForEach-Object { [string]$_.Value } | Out-String -Width 400",
        ],
    };
    for (index, listing) in listings.iter().enumerate() {
        let ran = shell.run(listing);
        let text = ran.output_text();
        if index == 0 {
            assert!(text.contains(d.env_witness), "the listing ran: {text}");
            // What a child process inherits: no variable of Console's at all. The script took
            // its launch variables out, and the session was started without any other.
            assert!(!text.contains("CONSOLE_"), "a child inherits a Console variable: {text}");
        }
        for name in ["CONSOLE_BOOTSTRAP_TOKEN", "CONSOLE_NONCE", "CONSOLE_REKEY_SOURCE"] {
            assert!(!text.contains(name), "`{listing}` shows {name}: {text}");
        }
        assert!(!text.contains(&token), "`{listing}` shows the bootstrap token");
        assert!(!text.contains(&nonce), "`{listing}` shows the session nonce");
    }
    if target == Target::GitBash {
        let ran = shell.run("$BASH -c 'echo child-${CONSOLE_BOOTSTRAP_TOKEN:-none}'");
        assert!(ran.output_text().contains("child-none"));
    }

    // Neither secret is on the command line of any process of the session.
    let pids: Vec<u32> = descendants(shell.session.pid()).iter().map(|p| p.pid).collect();
    let lines = command_lines(&pids);
    assert!(!lines.is_empty(), "the session's processes have command lines");
    for line in &lines {
        assert!(!line.contains(&token) && !line.contains(&nonce), "a secret on a command line");
    }

    shell.finish();

    // A second session of the same shell: another token, and another nonce.
    let Some(mut second) = start(target, Home::new()) else { return };
    second.boot();
    let second_nonce = second.session_nonce();
    assert_ne!(second.auth.token.as_hex(), token);
    assert_ne!(second_nonce, nonce, "every session makes its own nonce");
    assert_ne!(second_nonce, second.auth.token.as_hex());
    // The first session's nonce appears nowhere in the second.
    assert!(find(&second.cap.snapshot(), nonce.as_bytes()).is_none());
    second.finish();
}
for_shells!(test09_secrets_are_hidden, crate::shells::secrets_are_hidden);

/// Required test 11 (spec §6.6): non-ASCII output round-trips as UTF-8, the console code page
/// is 65001 for native children, and typed non-ASCII text arrives intact in `X`.
///
/// ConPTY sessions start in the OEM code page and the PTY adapter does not change it: the
/// switch to UTF-8 is the bootstrap's work. The native round trip proves it: `cmd /c type`
/// decodes the file's UTF-8 bytes with the console code page, so they come back unchanged
/// only under 65001.
fn utf8(target: Target) {
    let _serial = serial();
    let d = dialect(target);
    let home = Home::new();
    home.write("work\\utf8.txt", "é 日本 😀\r\n");
    let Some(mut shell) = start(target, home) else { return };
    shell.boot();

    let ran = shell.run(d.native_utf8);
    assert!(
        find(&ran.output, "é 日本 😀".as_bytes()).is_some(),
        "a native program's UTF-8 output did not round-trip: {:?}",
        crate::harness::printable(&ran.output)
    );

    let ran = shell.run(d.unicode_out);
    assert!(
        find(&ran.output, "é 日本 😀".as_bytes()).is_some(),
        "output is not UTF-8: {:?}",
        crate::harness::printable(&ran.output)
    );

    let ran = shell.run(d.code_page);
    assert!(ran.output_text().contains("65001"), "code page: {}", ran.output_text());

    if target != Target::GitBash {
        let ran = shell.run(
            "'cp=' + [Console]::OutputEncoding.CodePage + '/' + [Console]::InputEncoding.CodePage",
        );
        assert!(ran.output_text().contains("cp=65001/65001"), "{}", ran.output_text());
    }

    let ran = shell.run(d.unicode_typed);
    assert_eq!(ran.names()[0], format!("X({})", d.unicode_typed));
    assert!(find(&ran.output, "é日本".as_bytes()).is_some());
    shell.finish();
}
for_shells!(test11_utf8, crate::shells::utf8);
