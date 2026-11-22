//! Test fixture: a stand-in for `wsl.exe` on machines without WSL2 (the session host's WSL2
//! tests, `apps/console-host/tests/wsl.rs`). Never shipped.
//!
//! It takes `wsl.exe`'s arguments, `--distribution <name> [--user <user>] [--cd <dir>]
//! [--exec <program> <args>…]`, and does what `WSL_STANDIN_MODE` says:
//!
//! * `exec`: runs `<program> <args>…` on this machine with `HOME=$WSL_STANDIN_HOME`, its
//!   standard streams inherited, and exits with its status. On Linux the session host's real
//!   check, install, and start then run against the real agent; this machine plays the
//!   distribution.
//! * `script`: plays the distribution itself, with no POSIX tools (Windows): the check and the
//!   install of `console_wsl::install` against the directory `$WSL_STANDIN_DIR` (standing for
//!   `$HOME/.local/share/console`), and a scripted agent that speaks A-1 when the installed
//!   copy is started (`$WSL_STANDIN_AGENT`: `ok`, `refuse-root`, `garbage`; an input line
//!   `vanish` makes it exit without an exit report).
//!
//! Without `--exec` (the fallback, spec §6.10) it prints a banner and echoes its input. Every
//! command it is given is appended to `$WSL_STANDIN_LOG`, if set.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use console_domain::ExitStatus;
use console_wsl::install::{CHECK_SCRIPT, CLEANUP_SCRIPT, INSTALL_DIR, INSTALL_SCRIPT};
use console_wsl::protocol::{
    AGENT_PREAMBLE, HOST_PREAMBLE, Hello, Refusal, Signal, Stream, ToAgent, ToHost, Translation,
    VERSION, build_id, read_preamble,
};

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn log(line: &str) {
    if let Some(path) = var("WSL_STANDIN_LOG")
        && let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// The arguments after `--exec`, or `None` for the fallback form.
fn exec_part(args: &[String]) -> Option<&[String]> {
    let at = args.iter().position(|arg| arg == "--exec")?;
    Some(&args[at + 1..])
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    log(&format!("wsl {}", args.join(" | ")));
    let code = match (var("WSL_STANDIN_MODE").as_deref(), exec_part(&args)) {
        (_, None) => fallback_shell(),
        (Some("exec"), Some(command)) => exec(command),
        (_, Some(command)) => script(command),
    };
    ExitCode::from(u8::try_from(code.rem_euclid(256)).unwrap_or(1))
}

/// Runs `command` on this machine with the stand-in's home.
fn exec(command: &[String]) -> i32 {
    let Some((program, args)) = command.split_first() else { return 1 };
    let mut child = std::process::Command::new(program);
    child.args(args);
    if let Some(home) = var("WSL_STANDIN_HOME") {
        child.env("HOME", home);
    }
    match child.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 127,
    }
}

/// `wsl.exe` without `--exec`: the user's login shell, in the fallback.
fn fallback_shell() -> i32 {
    let mut stdout = io::stdout();
    let _ = stdout.write_all(b"standin fallback shell\r\n");
    let _ = stdout.flush();
    let mut buffer = [0u8; 4096];
    let mut stdin = io::stdin();
    while let Ok(read @ 1..) = stdin.read(&mut buffer) {
        if stdout.write_all(&buffer[..read]).and_then(|()| stdout.flush()).is_err() {
            break;
        }
    }
    0
}

/// The directory standing for `$HOME/.local/share/console`.
fn install_dir() -> Option<PathBuf> {
    var("WSL_STANDIN_DIR").map(PathBuf::from)
}

fn home() -> String {
    var("WSL_STANDIN_HOME").unwrap_or_else(|| "/home/standin".into())
}

/// Plays the scripts and the agent.
fn script(command: &[String]) -> i32 {
    match command {
        [sh, flag, script, _, name] if sh == "/bin/sh" && flag == "-c" => {
            if var("WSL_STANDIN_ROOT").is_some() {
                return 96;
            }
            let Some(dir) = install_dir() else { return 97 };
            match script.as_str() {
                CHECK_SCRIPT => check(&dir, name),
                INSTALL_SCRIPT => install(&dir, name),
                CLEANUP_SCRIPT => 0,
                _ => 2,
            }
        }
        [program] => {
            let prefix = format!("{}/{INSTALL_DIR}/", home());
            match program.strip_prefix(&prefix) {
                Some(name) if install_dir().is_some_and(|dir| dir.join(name).is_file()) => {
                    log(&format!("start {name}"));
                    agent().unwrap_or(1)
                }
                _ => 127,
            }
        }
        _ => 2,
    }
}

fn check(dir: &Path, name: &str) -> i32 {
    let arch = var("WSL_STANDIN_ARCH").unwrap_or_else(|| std::env::consts::ARCH.into());
    let mut out = io::stdout();
    let _ = writeln!(out, "{arch}\n{}", home());
    let Ok(bytes) = std::fs::read(dir.join(name)) else {
        let _ = out.flush();
        return 95;
    };
    let _ = writeln!(out, "{}", bytes.len());
    let _ = out.write_all(&bytes);
    let _ = out.flush();
    0
}

fn install(dir: &Path, name: &str) -> i32 {
    if var("WSL_STANDIN_INSTALL").as_deref() == Some("fail") {
        return 98;
    }
    let mut bytes = Vec::new();
    if io::stdin().read_to_end(&mut bytes).is_err() || std::fs::create_dir_all(dir).is_err() {
        return 98;
    }
    // A distribution that alters what it is given (`corrupt`): the copy never verifies.
    if var("WSL_STANDIN_INSTALL").as_deref() == Some("corrupt")
        && let Some(first) = bytes.first_mut()
    {
        *first ^= 0xff;
    }
    match std::fs::write(dir.join(name), &bytes) {
        Ok(()) => 0,
        Err(_) => 98,
    }
}

fn send(out: &mut impl Write, message: &ToHost) -> io::Result<()> {
    let frame = message.encode().map_err(io::Error::other)?;
    out.write_all(&frame)?;
    out.flush()
}

/// A scripted agent: echoes input lines, `exit <n>` ends with that code, `vanish` exits
/// without an exit report (the WSL VM stopped), signals and resizes are reported as text.
fn agent() -> io::Result<i32> {
    let mut out = io::stdout().lock();
    out.write_all(&AGENT_PREAMBLE)?;
    match var("WSL_STANDIN_AGENT").as_deref() {
        Some("refuse-root") => {
            send(&mut out, &ToHost::Refused(Refusal::Root))?;
            return Ok(3);
        }
        Some("garbage") => {
            out.write_all(b"\r\nnot an agent\r\n")?;
            return Ok(1);
        }
        _ => {}
    }
    let home = home();
    let hello = Hello {
        version: VERSION,
        build: build_id(),
        uid: 1000,
        user: b"standin".to_vec(),
        home: home.clone().into_bytes(),
        shell: b"/bin/sh".to_vec(),
        env: vec![
            (b"PATH".to_vec(), b"/usr/bin:/bin".to_vec()),
            (b"HOME".to_vec(), home.into_bytes()),
        ],
        channel: None,
        files_dir: None,
        crop_endpoint: None,
    };
    send(&mut out, &ToHost::Hello(hello))?;
    let mut input = io::stdin().lock();
    if read_preamble(&mut input, &HOST_PREAMBLE).is_err() {
        return Ok(1);
    }
    let mut line = Vec::new();
    loop {
        let Ok(Some(message)) = ToAgent::read_from(&mut input) else { return Ok(0) };
        let output = |text: String| ToHost::PtyOutput(text.into_bytes());
        match message {
            ToAgent::Spawn(spawn) => {
                let cwd = spawn.cwd.as_deref().map(String::from_utf8_lossy).unwrap_or_default();
                log(&format!("spawn {} cwd={cwd}", String::from_utf8_lossy(&spawn.program)));
                send(&mut out, &ToHost::Spawned { pid: 4242 })?;
                let program = String::from_utf8_lossy(&spawn.program).into_owned();
                send(&mut out, &output(format!("standin kernel {program}\r\n")))?;
            }
            ToAgent::PtyInput(bytes) => {
                let bytes_len = u32::try_from(bytes.len()).unwrap_or(1);
                send(&mut out, &ToHost::Credit { stream: Stream::Pty, bytes: bytes_len })?;
                for byte in bytes {
                    if byte != b'\r' && byte != b'\n' {
                        line.push(byte);
                        continue;
                    }
                    let text = String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned();
                    if text == "vanish" {
                        log("vanish");
                        return Ok(0);
                    }
                    if let Some(code) = text.strip_prefix("exit ").and_then(|n| n.parse().ok()) {
                        send(&mut out, &ToHost::Exited(ExitStatus::Code(code)))?;
                        send(&mut out, &ToHost::PtyEnd)?;
                    } else if !text.is_empty() {
                        send(&mut out, &output(format!("echo: {text}\r\n")))?;
                    }
                }
            }
            ToAgent::Resize { cols, rows } => {
                send(&mut out, &output(format!("resized {cols}x{rows}\r\n")))?;
            }
            ToAgent::Signal(Signal::Interrupt) => send(&mut out, &output("^C\r\n".into()))?,
            ToAgent::Signal(Signal::Terminate) => {
                send(&mut out, &ToHost::Exited(ExitStatus::Signaled(1)))?;
                send(&mut out, &ToHost::PtyEnd)?;
            }
            ToAgent::Signal(Signal::Kill) => {
                send(&mut out, &ToHost::Exited(ExitStatus::Signaled(9)))?;
                send(&mut out, &ToHost::PtyEnd)?;
            }
            ToAgent::Translate { req, .. } => {
                let result = Translation::Path(b"/mnt/c/standin".to_vec());
                send(&mut out, &ToHost::Translated { req, result })?;
            }
            ToAgent::ChannelInput(_)
            | ToAgent::CloseChannel
            | ToAgent::Credit { .. }
            | ToAgent::CropData { .. }
            | ToAgent::CropClose { .. } => {}
        }
    }
}
