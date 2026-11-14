//! Script hygiene checked with the real interpreters (WP M1-06 required test 4): the
//! PowerShell text parses without errors under `pwsh` and `powershell.exe`, and the POSIX
//! scripts pass their shell's syntax check.
//!
//! The tests take the scripts from the public API, so they check what is shipped. An
//! interpreter that is not installed gives a visible `SKIP:` line. Interpreters are started
//! without a window and with a time limit.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use console_shell::{
    BootstrapToken, InjectionPlan, InjectionRequest, ShellKind, plan_injection,
    remote_install_snippet,
};

mod support;

const TIMEOUT: Duration = Duration::from_secs(100);

fn plan(shell: ShellKind) -> InjectionPlan {
    let token = BootstrapToken::generate().expect("random source");
    plan_injection(&InjectionRequest {
        shell,
        program: "shell",
        args: &[],
        env: &[],
        token: &token,
        integration_dir: Path::new("/console/shell/1"),
    })
}

/// An interpreter, or `None` after a visible skip line.
fn interpreter(name: &str) -> Option<PathBuf> {
    let found = match (support::on_windows(), name) {
        (true, "powershell") => {
            let system = std::env::var_os("SystemRoot").unwrap_or("C:\\Windows".into());
            Some(PathBuf::from(system).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe"))
        }
        (true, "bash") => Some(support::git_bash()),
        (false, "powershell") => None,
        (_, other) => support::on_path(other),
    }
    .filter(|path| path.is_file());
    if found.is_none() {
        eprintln!("SKIP: {name} is not installed on this machine; its syntax check did not run.");
    }
    found
}

/// Runs a command without a window and with a time limit.
fn run(mut command: Command) -> Output {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // A PowerShell started from another PowerShell must compute its own module path.
    command.env_remove("PSModulePath");
    support::no_window(&mut command);
    let mut child = command.spawn().expect("start the interpreter");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait().expect("wait for the interpreter") {
            Some(_) => return child.wait_with_output().expect("collect the output"),
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the interpreter did not finish within {TIMEOUT:?}");
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

fn write_temp(dir: &tempfile::TempDir, name: &str, text: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, text).expect("write the script");
    path
}

/// The inline bootstrap of a local PowerShell session.
fn powershell_bootstrap() -> String {
    plan(ShellKind::Pwsh).args.last().expect("the bootstrap is the last argument").clone()
}

/// The PowerShell script as a remote profile gets it, cut out of the install snippet.
fn powershell_file() -> String {
    let snippet = remote_install_snippet(ShellKind::Pwsh).expect("snippet");
    let start = snippet.find("@'\n").expect("here-string start") + 3;
    let end = snippet.find("\n'@\n").expect("here-string end") + 1;
    snippet[start..end].to_owned()
}

/// Parses `text` with the PowerShell language parser of `interpreter` and fails on any error.
/// The check is inline `-Command` text, so no execution policy is involved.
fn assert_powershell_parses(interpreter: &Path, what: &str, text: &str) {
    const CHECK: &str = "$errors = $null; $tokens = $null; \
        $text = [System.IO.File]::ReadAllText($env:CONSOLE_SHELL_PARSE_FILE); \
        [void][System.Management.Automation.Language.Parser]::ParseInput($text, [ref]$tokens, [ref]$errors); \
        if ($errors.Count -gt 0) { $errors | ForEach-Object { $_.ToString() }; exit 1 }; \
        'PARSE-OK ' + $tokens.Count";
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_temp(&dir, "check.ps1.txt", text);
    let mut command = Command::new(interpreter);
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", CHECK])
        .env("CONSOLE_SHELL_PARSE_FILE", &file);
    let output = run(command);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("PARSE-OK"),
        "{what} does not parse under {}:\n{stdout}\n{}",
        interpreter.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn powershell_parses_under(name: &str) {
    let Some(interpreter) = interpreter(name) else { return };
    assert_powershell_parses(&interpreter, "the inline bootstrap", &powershell_bootstrap());
    assert_powershell_parses(&interpreter, "console.ps1", &powershell_file());
    let snippet = remote_install_snippet(ShellKind::Pwsh).expect("snippet");
    assert_powershell_parses(&interpreter, "the remote install snippet", &snippet);
}

#[test]
fn powershell_script_parses_under_pwsh() {
    powershell_parses_under("pwsh");
}

#[test]
fn powershell_script_parses_under_windows_powershell() {
    powershell_parses_under("powershell");
}

/// Checks `text` with `<shell> <flag> <file>`.
fn assert_syntax(interpreter: &Path, flag: &str, what: &str, text: &str) {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_temp(&dir, "script", text);
    let mut command = Command::new(interpreter);
    command.arg(flag).arg(&file);
    let output = run(command);
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{what} fails `{} {flag}`:\n{}",
        interpreter.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn file_text(plan: &InjectionPlan, name: &str) -> String {
    let (_, bytes) = plan
        .files
        .iter()
        .find(|(path, _)| path.to_string_lossy().ends_with(name))
        .unwrap_or_else(|| panic!("no file {name} in {plan:?}"));
    String::from_utf8(bytes.clone()).expect("scripts are UTF-8")
}

#[test]
fn bash_scripts_pass_bash_n() {
    let Some(bash) = interpreter("bash") else { return };
    let plan = plan(ShellKind::Bash);
    assert_syntax(&bash, "-n", "the bash init file", &file_text(&plan, "console-init.bash"));
    let snippet = remote_install_snippet(ShellKind::Bash).expect("snippet");
    assert_syntax(&bash, "-n", "the bash remote install snippet", &snippet);
}

/// zsh is not installed on the development machine: unverified, pending CI.
#[test]
fn zsh_scripts_pass_zsh_n() {
    let Some(zsh) = interpreter("zsh") else { return };
    let plan = plan(ShellKind::Zsh);
    for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin", "console.zsh"] {
        assert_syntax(&zsh, "-n", name, &file_text(&plan, name));
    }
    let snippet = remote_install_snippet(ShellKind::Zsh).expect("snippet");
    assert_syntax(&zsh, "-n", "the zsh remote install snippet", &snippet);
}

/// fish is not installed on the development machine: unverified, pending CI.
#[test]
fn fish_script_passes_fish_no_execute() {
    let Some(fish) = interpreter("fish") else { return };
    let plan = plan(ShellKind::Fish);
    assert_syntax(&fish, "--no-execute", "console.fish", &file_text(&plan, "console.fish"));
    let snippet = remote_install_snippet(ShellKind::Fish).expect("snippet");
    assert_syntax(&fish, "--no-execute", "the fish remote install snippet", &snippet);
}
