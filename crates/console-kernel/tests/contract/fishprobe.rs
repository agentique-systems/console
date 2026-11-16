//! Evidence for the fish kernel: how can code running in a `fish_prompt` event handler make
//! fish's line reader execute a given command line? (The kernel's handler must hand each Run's
//! text to the reader, so that fish runs it as a typed line, at the top level.) Each strategy
//! runs in a fish session of its own, without the kernel; the test prints whether the command
//! ran and what the terminal showed. It asserts nothing: it measures (spec §19.2 Spike K).
//! Runs where fish is installed (Linux builders); prints `SKIP` elsewhere.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

use console_pty::{Pty, PtySize, SpawnSpec};

use crate::harness::{backend, visible, windows};

/// The handler bodies tried. Each makes fish run `echo CKINJ-<name>` once.
const STRATEGIES: &[(&str, &str)] = &[
    ("A-commandline-execute", "commandline -r 'echo CKINJ-A'; commandline -f execute"),
    (
        "B-history-search-execute",
        "builtin history append -- 'echo CKINJ-B'; commandline -f history-search-backward execute",
    ),
    (
        "C-history-up-line-execute",
        "builtin history append -- 'echo CKINJ-C'; commandline -f up-line execute",
    ),
    (
        "D-binding-on-status-reply",
        "bind \\e\\[0n 'commandline -r \"echo CKINJ-D\"; commandline -f execute'; printf '\\e[5n'",
    ),
    (
        "E-history-merge-search-execute",
        "builtin history append -- 'echo CKINJ-E'; builtin history save; builtin history merge; commandline -f history-search-backward execute",
    ),
    (
        "F-history-search-only",
        "builtin history append -- 'echo CKINJ-F'; commandline -f history-search-backward",
    ),
];

#[test]
fn fish_command_injection_strategies() {
    if windows() {
        eprintln!("SKIP: fish runs on POSIX");
        return;
    }
    let Some(fish) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("fish"))
        .find(|path| path.is_file())
    else {
        eprintln!("SKIP: fish is not installed");
        return;
    };
    let Some(backend) = backend() else { return };
    for (name, body) in STRATEGIES {
        let home = tempfile::tempdir().expect("home");
        let config = home.path().join(".config/fish");
        std::fs::create_dir_all(&config).expect("dir");
        std::fs::write(
            config.join("config.fish"),
            format!(
                "set -g fish_greeting\nfunction __ck_probe --on-event fish_prompt\n    functions -e __ck_probe\n    {body}\nend\n"
            ),
        )
        .expect("config");
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(k, _)| {
                let k = k.to_string_lossy();
                !k.starts_with("XDG_") && k != "HOME" && k != "TERM"
            })
            .collect();
        env.push(("HOME".into(), home.path().into()));
        env.push(("TERM".into(), "xterm-256color".into()));
        let spec = SpawnSpec {
            program: fish.clone().into_os_string(),
            args: vec![OsString::from("-i")],
            cwd: Some(home.path().to_path_buf()),
            env,
            size: PtySize::new(120, 40),
        };
        let (pty, mut reader, mut writer) = Pty::spawn(&backend, &spec).expect("spawn fish");
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut bytes = Vec::new();
        let mut answered = 0;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                bytes.extend(chunk);
            }
            // Answer the queries a terminal answers: status, cursor position, DA1.
            let new = &bytes[answered.min(bytes.len())..];
            let mut replies: Vec<&[u8]> = Vec::new();
            for (query, reply) in [
                (&b"\x1b[5n"[..], &b"\x1b[0n"[..]),
                (b"\x1b[6n", b"\x1b[1;1R"),
                (b"\x1b[c", b"\x1b[?1;2c"),
            ] {
                if new.windows(query.len()).any(|w| w == query) {
                    replies.push(reply);
                }
            }
            answered = bytes.len();
            for reply in replies {
                let _ = writer.write_all(reply).and_then(|()| writer.flush());
            }
        }
        let text = visible(&bytes);
        let marker = format!("CKINJ-{}", &name[..1]);
        let ran = text.lines().any(|line| line.trim() == marker);
        let tail: String =
            text.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
        eprintln!("fish injection {name}: ran={ran}; terminal tail: {tail:?}");
        let _ = pty.kill();
    }
}
