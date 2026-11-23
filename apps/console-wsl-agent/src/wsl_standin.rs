//! Test fixture: a stand-in for `wsl.exe` on machines without WSL2 (the session host's WSL2
//! tests, `apps/console-host/tests/wsl.rs`). Never shipped.
//!
//! It takes `wsl.exe`'s arguments, `--distribution <name> [--user <user>] [--cd <dir>]
//! [--exec <program> <args>…]`, and does what `WSL_STANDIN_MODE` says:
//!
//! * `exec`: runs `<program> <args>…` on this machine with `HOME=$WSL_STANDIN_HOME`, its
//!   standard streams inherited, and exits with its status. On Linux the session host's real
//!   start and install scripts then run against the real agent; this machine plays the
//!   distribution.
//! * `script`: plays the distribution itself, with no POSIX tools (Windows): the start (it
//!   streams `$WSL_STANDIN_DIR/<file>` and becomes the scripted agent on `go`) and the install
//!   of `console_wsl::install`, `$WSL_STANDIN_DIR` standing for `$HOME/.local/share/console`.
//!   `WSL_STANDIN_FILE=not-private` makes the start refuse the installed copy (exit 93).
//! * `agent`: is the scripted agent at once, whatever the arguments.
//!
//! The scripted agent follows `$WSL_STANDIN_AGENT`: `ok` (the default) echoes input lines,
//! `exit <n>` ends with that code, `vanish` exits without an exit report; `refuse-root`,
//! `garbage` (text instead of A-1), `hang` (the preamble, then nothing, reading nothing),
//! `other-uid` (a hello from user 1001), `flood` (a window of output, then it reads nothing
//! more), `crop-open` (a producer connection right after the spawn), `crop-close-twice`,
//! `crop-data-after-close`, `crop-trickle` (a window of producer bytes in one-byte frames, then
//! the close), `ignore-signals` (reads terminate and kill and does nothing), `crop-submit` (a
//! producer connection that submits one CROP item; every answer it gets is logged as
//! `crop answer …`), `crop-churn` (50 producer connections one after another, each with a
//! frame the endpoint refuses, the next opened when the host has closed the one before; logs
//! `churned` after the last). With
//! `$WSL_STANDIN_LOCK` it holds an exclusive lock on that file for as long as its process lives,
//! so a test can tell that the process is gone.
//!
//! Without `--exec` (the fallback, spec §6.10) it prints a banner and echoes its input. Every
//! command it is given is appended to `$WSL_STANDIN_LOG`, if set.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use console_domain::ExitStatus;
use console_wsl::install::{CLEANUP_SCRIPT, INSTALL_SCRIPT, START_SCRIPT};
use console_wsl::protocol::{
    AGENT_PREAMBLE, CROP_WINDOW, HOST_PREAMBLE, Hello, PTY_OUTPUT_WINDOW, Refusal, Signal, Stream,
    ToAgent, ToHost, Translation, VERSION, build_id, read_preamble,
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
        (Some("agent"), _) => agent().unwrap_or(1),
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

/// Plays the scripts and, after a verified start, the agent.
fn script(command: &[String]) -> i32 {
    let [sh, flag, script, _, name] = command else { return 2 };
    if sh != "/bin/sh" || flag != "-c" {
        return 2;
    }
    if var("WSL_STANDIN_ROOT").is_some() {
        return 96;
    }
    let Some(dir) = install_dir() else { return 97 };
    match script.as_str() {
        START_SCRIPT => start(&dir, name),
        INSTALL_SCRIPT => install(&dir, name),
        CLEANUP_SCRIPT => 0,
        _ => 2,
    }
}

/// The start: the header, the installed copy, then the answer; on `go` the agent.
fn start(dir: &Path, name: &str) -> i32 {
    let arch = var("WSL_STANDIN_ARCH").unwrap_or_else(|| std::env::consts::ARCH.into());
    let mut out = io::stdout();
    let _ = writeln!(out, "{arch}\n1000\n{}", home());
    let Ok(bytes) = std::fs::read(dir.join(name)) else {
        let _ = out.flush();
        return 95;
    };
    // An installed copy another user could write (`WSL_STANDIN_FILE=not-private`): refused
    // before a byte of it is streamed.
    if var("WSL_STANDIN_FILE").as_deref() == Some("not-private") {
        let _ = out.flush();
        return 93;
    }
    let _ = writeln!(out, "{}", bytes.len());
    let _ = out.write_all(&bytes);
    let _ = out.flush();
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while let Ok(1) = io::stdin().read(&mut byte) {
        if byte[0] == b'\n' {
            break;
        }
        answer.push(byte[0]);
    }
    if answer != b"go" {
        return 94;
    }
    log(&format!("start {name}"));
    agent().unwrap_or(1)
}

fn install(dir: &Path, name: &str) -> i32 {
    match var("WSL_STANDIN_INSTALL").as_deref() {
        Some("fail") => return 98,
        Some("not-private") => return 99,
        _ => {}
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

/// The producer connections of `crop-churn`.
const CHURN: u32 = 50;

/// Sleeps for good: a process that neither reads nor writes (it is ended from outside).
fn stall() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// The hostile behaviour after the spawn, if any.
fn after_spawn(mode: Option<&str>, out: &mut impl Write) -> io::Result<()> {
    let crop = |conn: u32, data: &[u8]| ToHost::CropData { conn, data: data.to_vec() };
    match mode {
        Some("flood") => {
            // All the window the banner before it left, never more: an agent that sent beyond
            // its window would break A-1 (and the session would end for that instead).
            let chunk = vec![b'f'; 16 * 1024];
            for _ in 0..(PTY_OUTPUT_WINDOW as usize / chunk.len() - 1) {
                send(out, &ToHost::PtyOutput(chunk.clone()))?;
            }
            log("flooded");
            stall();
        }
        Some("crop-open") => send(out, &ToHost::CropOpen { conn: 1, pid: None }),
        Some("crop-close-twice") => {
            send(out, &ToHost::CropOpen { conn: 1, pid: None })?;
            send(out, &ToHost::CropClose { conn: 1 })?;
            send(out, &ToHost::CropClose { conn: 1 })
        }
        Some("crop-data-after-close") => {
            send(out, &ToHost::CropOpen { conn: 1, pid: None })?;
            send(out, &ToHost::CropClose { conn: 1 })?;
            send(out, &crop(1, b"late"))
        }
        Some("crop-submit") => {
            let item = br#"{"crop":1,"kind":"console.text","schema_version":1,"fallback_text":"from the agent","payload":{"text":"from the agent"}}"#;
            let mut frame = vec![b'J'];
            frame.extend_from_slice(&u32::try_from(item.len()).unwrap_or(0).to_le_bytes());
            frame.extend_from_slice(item);
            send(out, &ToHost::CropOpen { conn: 1, pid: Some(77) })?;
            send(out, &crop(1, &frame))
        }
        Some("crop-churn") => {
            send(out, &ToHost::CropOpen { conn: 1, pid: None })?;
            send(out, &crop(1, b"X\0\0\0\0"))
        }
        Some("crop-trickle") => {
            send(out, &ToHost::CropOpen { conn: 1, pid: Some(7) })?;
            for _ in 0..CROP_WINDOW {
                send(out, &crop(1, b"x"))?;
            }
            send(out, &ToHost::CropClose { conn: 1 })?;
            log("trickled");
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The scripted agent (module documentation).
fn agent() -> io::Result<i32> {
    if let Some(path) = var("WSL_STANDIN_LOCK") {
        let file =
            std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
        file.lock()?;
        // Held until the process ends, however it ends.
        std::mem::forget(file);
        log("locked");
    }
    let mode = var("WSL_STANDIN_AGENT");
    let mode = mode.as_deref();
    let mut out = io::stdout().lock();
    out.write_all(&AGENT_PREAMBLE)?;
    match mode {
        Some("refuse-root") => {
            send(&mut out, &ToHost::Refused(Refusal::Root))?;
            return Ok(3);
        }
        Some("garbage") => {
            out.write_all(b"\r\nnot an agent\r\n")?;
            return Ok(1);
        }
        Some("hang") => {
            out.flush()?;
            log("hanging");
            stall();
        }
        _ => {}
    }
    let home = home();
    let hello = Hello {
        version: VERSION,
        build: build_id(),
        uid: if mode == Some("other-uid") { 1001 } else { 1000 },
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
        directory_note: None,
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
                after_spawn(mode, &mut out)?;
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
            ToAgent::Signal(Signal::Terminate | Signal::Kill) if mode == Some("ignore-signals") => {
                log("ignored a signal");
            }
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
            ToAgent::CropData { conn, data } => {
                log(&format!("crop answer {conn} {}", String::from_utf8_lossy(&data)));
            }
            ToAgent::CropClose { conn } => {
                log(&format!("crop closed {conn}"));
                // The real agent sends no close for a connection the host closed.
                if mode == Some("crop-churn") {
                    if conn < CHURN {
                        let next = conn + 1;
                        send(&mut out, &ToHost::CropOpen { conn: next, pid: None })?;
                        let bad = b"X\0\0\0\0".to_vec();
                        send(&mut out, &ToHost::CropData { conn: next, data: bad })?;
                    } else {
                        log("churned");
                    }
                }
            }
            ToAgent::ChannelInput(_) | ToAgent::CloseChannel | ToAgent::Credit { .. } => {}
        }
    }
}
