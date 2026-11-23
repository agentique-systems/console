//! Evidence for the fish kernel (spec §19.2 Spike K). Both tests assert nothing: they measure.
//! They run where fish is installed (Linux builders) and print `SKIP` elsewhere.
//!
//! * How can code running in a `fish_prompt` event handler make fish's line reader execute a
//!   given command line? (The kernel's handler must hand each Run's text to the reader, so that
//!   fish runs it as a typed line, at the top level.) Each strategy runs in a fish session of
//!   its own, without the kernel; the test prints whether the command ran and what the terminal
//!   showed.
//! * Which programs that fish starts reach the kernel channel when a run's text is wrapped in
//!   `begin … end N<&- M>&-` (K.md, "fish and the channel"): the probe (`probe.rs`) started
//!   directly, from a command substitution, a function, a pipeline, a background job, `eval`,
//!   a nested fish, and from the event handlers and the command-not-found handler that fish
//!   itself calls around a run.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use console_kernel::{HostMessage, ShellKind};
use console_pty::{Pty, PtySize, SpawnSpec};

use crate::harness::{Kernel, Options, Shell, backend, visible, windows};

/// Every probe of [`fish_channel_and_block_redirections`] reports with this label prefix.
const PROBE_LABELS: &[&str] = &[
    "unwrapped",
    "direct",
    "cmdsub",
    "cmdsub-closed",
    "function",
    "pipeline",
    "background",
    "eval",
    "subfish",
    "onvar",
    "preexec",
    "postexec",
    "prompt",
    "cnf",
    "completion",
];

#[test]
fn fish_channel_and_block_redirections() {
    if windows() {
        eprintln!("SKIP: fish runs on POSIX");
        return;
    }
    let Some(shell) = Shell::find(ShellKind::Fish) else { return };
    let Some(backend) = backend() else { return };
    let exe = std::env::current_exe().expect("this test binary").display().to_string();
    let args = "--exact probe::channel_probe --nocapture --test-threads 1";
    let probe = |label: &str, names: &str| format!("env CK_PROBE='{label};{names}' '{exe}' {args}");
    // Handlers fish calls itself; each probes once, when a run has set its flag.
    let setup = |home: &Path| {
        let config = home.join(".config/fish");
        std::fs::create_dir_all(&config).expect("dir");
        let handler = |name: &str, event: &str, flag: &str, label: &str| {
            format!(
                "function {name} {event}\n    if set -q {flag}\n        set -e {flag}\n        \
                 env CK_PROBE=\"{label};$ck_names\" '{exe}' {args}\n    end\nend\n"
            )
        };
        let mut text = String::new();
        text.push_str(&handler("ck_pre", "--on-event fish_preexec", "ck_probe_pre", "preexec"));
        text.push_str(&handler("ck_post", "--on-event fish_postexec", "ck_probe_post", "postexec"));
        text.push_str(&handler("ck_prompt", "--on-event fish_prompt", "ck_probe_prompt", "prompt"));
        text.push_str(&format!(
            "function fish_command_not_found\n    env CK_PROBE=\"cnf;$ck_names\" '{exe}' {args}\nend\n"
        ));
        std::fs::write(config.join("config.fish"), text).expect("config");
    };
    let mut kernel =
        Kernel::start(&shell, &backend, &Options { setup: &setup, ..Options::default() });
    let names = kernel.channel_names.join(",");
    let from = kernel.channel_names[0].clone();
    let to = kernel.channel_names[1].clone();
    let wrap = |text: &str| format!("begin\n{text}\nend {from}<&- {to}>&-");
    let runs = [
        format!("set -g ck_names {names}"),
        probe("unwrapped", &names),
        wrap(&probe("direct", &names)),
        wrap(&format!("echo ({})", probe("cmdsub", &names))),
        wrap(&format!("echo ({})", wrap(&probe("cmdsub-closed", &names)))),
        format!("function ck_fn; {}; end", probe("function", &names)),
        wrap("ck_fn"),
        wrap(&format!("{} | cat", probe("pipeline", &names))),
        wrap(&format!("{} &\nwait", probe("background", &names))),
        wrap(&format!("eval \"{}\"", probe("eval", &names))),
        wrap(&format!("fish --no-config -c \"{}\"", probe("subfish", &names))),
        format!("function ck_onvar --on-variable ck_v; {}; end", probe("onvar", &names)),
        wrap("set -g ck_v 1"),
        "set -g ck_probe_pre 1; set -g ck_probe_post 1; set -g ck_probe_prompt 1".to_owned(),
        wrap("true"),
        wrap("ck-no-such-command"),
        // Inside double quotes fish takes `(…)` literally; `complete` evaluates it later.
        format!(
            "complete -c ck-pc -f -a \"({} >/dev/tty 2>&1; echo ck-x)\"",
            probe("completion", &names)
        ),
    ];
    for text in &runs {
        let run = kernel.run(text);
        eprintln!("fish run {text:?}: exit {:?}", run.exit);
    }
    let (reply, _) = kernel.request(&HostMessage::Complete {
        req: 3,
        before: "ck-pc ".into(),
        after: String::new(),
    });
    eprintln!("fish completion reply: {reply:?}");
    let last = kernel.run("echo ck-probes-done");
    assert_eq!(last.exit, Some(0));
    std::thread::sleep(Duration::from_secs(3));
    let text = visible(&kernel.bytes());
    for label in PROBE_LABELS {
        let line = text
            .lines()
            .filter_map(|line| line.find(&format!("CKPROBE {label} ")).map(|at| &line[at..]))
            .next()
            .unwrap_or("(no report)");
        eprintln!("fish channel with block redirections: {label}: {line}");
    }
}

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
