//! The session host against the real binary (spec §6.3, §6.6, §6.7, §6.8, §7.1, §12.2, §19.2
//! Spike H): a Raw kernel's life, resuming with a new daemon, input and kill, OSC 52 writes and
//! the daemon's verdict, an interrupt that cannot be written yet, an exited kernel whose
//! terminal stays open, start failures, version skew, a daemon of another channel, the last
//! frames at exit, and detachment from the launcher's job or process group.
//!
//! The binary has its own `main` (`harness = false`, see `common`), which also plays the
//! helper processes: the kernels (`print`, `flood`, `echo`, `deaf`, `clipboard`) and a launcher
//! that starts a host detached.

mod common;

use std::io::{BufReader, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use console_domain::clipboard::ClipboardVerdict;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{FailureReason, KernelExit};
use console_host::HostOptions;
use console_integration_tests::os;
use console_protocol::ProtocolVersion;
use console_protocol::common::handshake::HandshakeError;
use console_protocol::host::{self, HostCommand};
use consoled::hosts::{ConnectionError, HostCommandLine, LinkError};

const TESTS: &[Test] = &[
    (
        "a_host_runs_a_raw_kernel_and_exits_once_everything_is_acknowledged",
        a_host_runs_a_raw_kernel_and_exits_once_everything_is_acknowledged,
    ),
    (
        "a_new_daemon_resumes_from_its_store_without_a_lost_or_repeated_line",
        a_new_daemon_resumes_from_its_store_without_a_lost_or_repeated_line,
    ),
    (
        "only_an_accepted_daemon_takes_the_host_from_the_connected_one",
        only_an_accepted_daemon_takes_the_host_from_the_connected_one,
    ),
    ("input_reaches_the_kernel_and_kill_ends_it", input_reaches_the_kernel_and_kill_ends_it),
    (
        "clipboard_writes_reach_the_daemon_only_as_its_verdict_lets_them",
        clipboard_writes_reach_the_daemon_only_as_its_verdict_lets_them,
    ),
    (
        "a_daemon_below_host_protocol_1_2_gets_no_clipboard_write",
        a_daemon_below_host_protocol_1_2_gets_no_clipboard_write,
    ),
    (
        "an_interrupt_while_the_terminal_takes_no_input_does_not_stop_the_host",
        an_interrupt_while_the_terminal_takes_no_input_does_not_stop_the_host,
    ),
    (
        "an_exited_kernel_whose_terminal_stays_open_ends_its_session",
        an_exited_kernel_whose_terminal_stays_open_ends_its_session,
    ),
    (
        "a_daemon_of_another_channel_is_refused_and_the_host_serves_its_own",
        a_daemon_of_another_channel_is_refused_and_the_host_serves_its_own,
    ),
    (
        "a_host_asked_to_stop_ends_its_kernel_and_exits",
        a_host_asked_to_stop_ends_its_kernel_and_exits,
    ),
    (
        "a_kernel_that_cannot_start_is_reported_and_the_host_exits",
        a_kernel_that_cannot_start_is_reported_and_the_host_exits,
    ),
    ("a_session_ended_before_launch_ends_the_host", a_session_ended_before_launch_ends_the_host),
    (
        "a_second_host_for_one_kernel_session_is_refused",
        a_second_host_for_one_kernel_session_is_refused,
    ),
    (
        "a_daemon_of_the_next_major_accepts_this_host_and_one_without_its_major_is_refused",
        a_daemon_of_the_next_major_accepts_this_host_and_one_without_its_major_is_refused,
    ),
    (
        "a_host_outlives_the_job_or_process_group_of_its_launcher",
        a_host_outlives_the_job_or_process_group_of_its_launcher,
    ),
];

/// Environment of the `launcher` role.
const LAUNCH_REGISTRY: &str = "CONSOLE_HOST_TEST_REGISTRY";
const LAUNCH_CHANNEL: &str = "CONSOLE_HOST_TEST_CHANNEL";
const LAUNCH_SESSION: &str = "CONSOLE_HOST_TEST_SESSION";
const LAUNCH_LOG: &str = "CONSOLE_HOST_TEST_LOG";

fn main() {
    common::main(TESTS, |role| match role {
        "launcher" => Some(launcher()),
        _ => None,
    });
}

/// A launcher (an IDE, a terminal, the daemon's own launcher): waits for `go` on standard
/// input, starts a host detached the way the daemon does (spec §6.3), reports the result, and
/// then waits until it is killed.
fn launcher() -> i32 {
    let mut go = String::new();
    if std::io::stdin().read_line(&mut go).is_err() {
        return 2;
    }
    let var = |name: &str| std::env::var_os(name).expect("the launcher's environment");
    let command = HostCommandLine {
        program: host_program(),
        channel: var(LAUNCH_CHANNEL).to_string_lossy().parse().expect("a channel"),
        kernel_session: var(LAUNCH_SESSION).to_string_lossy().parse().expect("a kernel session"),
        registry_dir: Some(var(LAUNCH_REGISTRY).into()),
        log_file: var(LAUNCH_LOG).into(),
    };
    match consoled::hosts::spawn_host(&command) {
        Ok(spawned) => println!("@@ result spawned {}", spawned.method),
        Err(console_platform::spawn::SpawnError::BreakawayRefused { .. }) => {
            println!("@@ result refused");
        }
        Err(error) => println!("@@ result error {error}"),
    }
    let _ = std::io::stdout().flush();
    // Until killed (or the test closes standard input).
    let _ = std::io::stdin().read_line(&mut go);
    0
}

fn expected_lines(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("line {n}")).collect()
}

/// Spec §6.3, §6.6: a daemon at its start finds the host through the registry; a Raw kernel
/// runs, its output arrives in order, its exit is reported, and the host exits once the daemon
/// acknowledged everything, removing its registration.
fn a_host_runs_a_raw_kernel_and_exits_once_everything_is_acknowledged() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("run");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        // The host registers once it listens; discovery connects to it and leaves it serving.
        let deadline = Instant::now() + STEP;
        let registered = loop {
            let found = consoled::hosts::discover(&registry).await.unwrap().found;
            if !found.is_empty() || Instant::now() > deadline {
                break found;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(registered.len(), 1, "{registered:?}");
        assert_eq!(registered[0].kernel_session, kernel_session);
        assert_eq!(registered[0].pid, host.0.id());
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let status = daemon.status();
        assert_eq!(status.kernel_session, kernel_session);
        assert!(!status.launched);
        assert_eq!((status.next_seq, status.run, status.last_input_seq), (1, None, 0));
        let launch = kernel_launch("print", &[(COUNT, "300".into()), (EXIT, "3".into())]);
        daemon.launch(launch).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        assert!(daemon.started);
        assert_eq!(daemon.exit, Some(KernelExit::Code(3)));
        assert_eq!(daemon.lines, expected_lines(300));
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0), "the host exits once its session ended");
    assert!(discover(&registry).is_empty(), "and unregisters");
}

/// Spec §6.8, §10.2, §10.4: a daemon that stored more than it acknowledged dies; the next one
/// resumes from its acknowledgement, gets the rest again (identical, idempotent by line index),
/// and ends with every line once.
fn a_new_daemon_resumes_from_its_store_without_a_lost_or_repeated_line() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("resume");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        let mut first = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let run = first
            .launch(kernel_launch("print", &[(COUNT, "20000".into()), (EXIT, "0".into())]))
            .await
            .unwrap();
        first.until(STEP, |daemon| daemon.lines.len() >= 2_000).await.unwrap();
        (first.hold_acks, first.hold_credit) = (true, true);
        first.until(STEP, |daemon| daemon.lines.len() >= 6_000).await.unwrap();
        let (acked, lines) = (first.acked, first.lines.clone());
        assert!(first.stored > acked, "stored more than acknowledged");
        drop(first);

        let mut second = Daemon::connect(kernel_session, &identity, acked, lines).await.unwrap();
        let status = second.status();
        assert!(status.launched);
        assert!(status.next_seq > acked + 1, "messages after the acknowledgement are kept");
        // The run may have ended meanwhile (the status then names none).
        second.run = Some(run);
        second.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        assert_eq!(second.exit, Some(KernelExit::Code(0)));
        assert_eq!(second.lines, expected_lines(20_000));
        second.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §6.3, §6.8, §7.1: the host switches to a new connection only once its daemon has
/// answered `hello` and passed the channel check. While a daemon is connected, a probe
/// (`discover`), a connection that never answers, a daemon of another channel, and a daemon
/// without the host's protocol major come and go; the connected daemon keeps its connection: its
/// input reaches the kernel and the echo comes back. Then it dies, and a new daemon of the
/// host's channel takes over and resumes.
fn only_an_accepted_daemon_takes_the_host_from_the_connected_one() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("switch");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    let other = common::identity(&unique_channel("other"));
    let mut newer_only = identity.clone();
    newer_only.supported = vec![ProtocolVersion::new(host::CURRENT.major + 1, 0)];
    let echoed = |daemon: &Daemon, text: &str| {
        daemon
            .screens
            .iter()
            .flat_map(|update| &update.rows)
            .any(|(_, row)| row.text.text().contains(text))
            || daemon.lines.iter().any(|line| line.contains(text))
    };
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let run = daemon.launch(kernel_launch("echo", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();

        let found = consoled::hosts::discover(&registry).await.unwrap().found;
        assert_eq!(found.len(), 1, "{found:?}");
        let endpoint = console_platform::ipc::HostEndpoint::new(kernel_session);
        let silent = console_platform::ipc::connect_host(&endpoint).await.unwrap();
        let refused = consoled::hosts::connect(kernel_session, &other).await;
        assert!(
            matches!(refused, Err(ConnectionError::Closed | ConnectionError::Ipc(_))),
            "{refused:?}"
        );
        match consoled::hosts::connect(kernel_session, &newer_only).await {
            Err(ConnectionError::Link(LinkError::Refused(HandshakeError::Incompatible(_)))) => {}
            other => panic!("expected a refusal, got {other:?}"),
        }

        let paste = PastePart { text: "still here\n".into(), first: true, last: true };
        daemon.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
        daemon.until(STEP, |daemon| echoed(daemon, "got: still here")).await.unwrap();
        drop(silent);
        let (acked, lines) = (daemon.acked, daemon.lines.clone());
        drop(daemon);

        let mut next = Daemon::connect(kernel_session, &identity, acked, lines).await.unwrap();
        assert_eq!(next.status().run, Some(run), "the run goes on");
        next.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        next.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
        let paste = PastePart { text: "taken over\n".into(), first: true, last: true };
        next.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
        next.until(STEP, |daemon| echoed(daemon, "got: taken over")).await.unwrap();
        next.conn.send(&HostCommand::Kill).await.unwrap();
        next.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        next.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §4.6, §5.5, §6.7: a paste reaches the kernel's input (as CR line ends); kill ends the
/// kernel and everything in its containment.
fn input_reaches_the_kernel_and_kill_ends_it() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("input");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let run = daemon.launch(kernel_launch("echo", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        // The host's input window arrives right after its status.
        daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        let paste = PastePart { text: "hello\nworld\n".into(), first: true, last: true };
        daemon.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
        daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
        daemon
            .until(STEP, |daemon| {
                let seen = |text: &str| {
                    daemon
                        .screens
                        .iter()
                        .flat_map(|update| &update.rows)
                        .any(|(_, row)| row.text.text().contains(text))
                        || daemon.lines.iter().any(|line| line.contains(text))
                };
                seen("got: hello") && seen("got: world")
            })
            .await
            .unwrap();
        assert!(daemon.screens[0].reset, "the first screen after watch_screen is a reset");
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        assert_eq!(daemon.exit, Some(KernelExit::Signal(9)), "ended by the kill");
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Whether `text` is on the screen of the run or among its lines.
fn shown(daemon: &Daemon, text: &str) -> bool {
    daemon.screens.iter().flat_map(|update| &update.rows).any(|(_, row)| row.text.text() == text)
        || daemon.lines.iter().any(|line| line == text)
}

/// Pastes `line` and a line end into the `clipboard` kernel and waits until its report shows.
async fn command(daemon: &mut Daemon, run: RunId, line: &str, report: &str) {
    let paste = PastePart { text: format!("{line}\n"), first: true, last: true };
    daemon.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
    daemon.until(STEP, |daemon| shown(daemon, report)).await.unwrap();
    // A write the host reported before the report reaches the daemon first; one it did not
    // would have arrived by now.
    let _ = daemon.until(Duration::from_millis(500), |_| false).await;
}

/// The texts of the clipboard writes the daemon received.
fn written(daemon: &Daemon) -> Vec<&str> {
    daemon.clipboard.iter().map(|write| write.text.as_str()).collect()
}

/// Host 1.2 (host.md "Clipboard (1.2)", spec §12.2) through the real binary: a program's OSC 52
/// writes reach the daemon only as its verdict lets them. With no verdict heard nothing goes;
/// undecided lets one through (the question) and holds the newest later one; allow sends it,
/// then every write, never an older after a newer; deny sends none. A new daemon connection
/// forgets the verdict, as after a daemon restart, which asks again.
fn clipboard_writes_reach_the_daemon_only_as_its_verdict_lets_them() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("clip");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let run = daemon.launch(kernel_launch("clipboard", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();

        command(&mut daemon, run, "w one", "wrote one").await;
        assert!(daemon.clipboard.is_empty(), "no verdict heard: {:?}", written(&daemon));
        daemon.conn.clipboard_verdict(ClipboardVerdict::Undecided).await.unwrap();
        daemon.until(STEP, |daemon| !daemon.clipboard.is_empty()).await.unwrap();
        assert_eq!(written(&daemon), ["one"], "the question");
        assert_eq!(daemon.clipboard[0].run, Some(run));
        assert!(daemon.clipboard[0].clipboard && !daemon.clipboard[0].primary);
        command(&mut daemon, run, "w two", "wrote two").await;
        command(&mut daemon, run, "w three", "wrote three").await;
        assert_eq!(written(&daemon), ["one"], "one question until the verdict");

        daemon.conn.clipboard_verdict(ClipboardVerdict::Allow).await.unwrap();
        daemon.until(STEP, |daemon| daemon.clipboard.len() == 2).await.unwrap();
        assert_eq!(written(&daemon), ["one", "three"], "the newest held write");
        command(&mut daemon, run, "loop 200", "looped 200").await;
        daemon.until(STEP, |d| written(d).last() == Some(&"n199")).await.unwrap();
        // Every write, or the newest of those waiting for credit: never an older after a newer.
        let numbers: Vec<u32> =
            written(&daemon)[2..].iter().map(|text| text[1..].parse().unwrap()).collect();
        assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]), "{numbers:?}");

        daemon.conn.clipboard_verdict(ClipboardVerdict::Deny).await.unwrap();
        let before = daemon.clipboard.len();
        command(&mut daemon, run, "w four", "wrote four").await;
        assert_eq!(daemon.clipboard.len(), before, "denied: {:?}", written(&daemon));

        // A new daemon: the deny is forgotten; nothing goes until it tells its verdict.
        let (acked, lines) = (daemon.acked, daemon.lines.clone());
        drop(daemon);
        let mut next = Daemon::connect(kernel_session, &identity, acked, lines).await.unwrap();
        next.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        next.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
        command(&mut next, run, "w five", "wrote five").await;
        assert!(next.clipboard.is_empty(), "no verdict heard: {:?}", written(&next));
        next.conn.clipboard_verdict(ClipboardVerdict::Undecided).await.unwrap();
        next.until(STEP, |daemon| !daemon.clipboard.is_empty()).await.unwrap();
        assert_eq!(written(&next), ["five"], "asks again");
        next.conn.send(&HostCommand::Kill).await.unwrap();
        next.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        next.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Host.md "Clipboard (1.2)": a daemon of host protocol 1.1 is told no verdict and gets no
/// `clipboard_write` (it would end the connection for one); the session goes on.
fn a_daemon_below_host_protocol_1_2_gets_no_clipboard_write() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("clip11");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let mut identity = common::identity(&channel);
    identity.supported = vec![host::V1_1];
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        assert_eq!(daemon.conn.link().negotiated(), Some(host::V1_1));
        assert!(!daemon.conn.link().takes_clipboard());
        let run = daemon.launch(kernel_launch("clipboard", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
        // Told nothing: the link sends no verdict to a host below 1.2.
        daemon.conn.clipboard_verdict(ClipboardVerdict::Allow).await.unwrap();
        command(&mut daemon, run, "w one", "wrote one").await;
        command(&mut daemon, run, "w two", "wrote two").await;
        assert!(daemon.clipboard.is_empty(), "{:?}", written(&daemon));
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §6.5, §6.7: an interrupt for a program that reads no input, while the terminal's input
/// is full, does not hold up the host: a kill sent after it still ends the kernel, and the
/// session ends. (On Linux the input fills; Windows' console host keeps taking it.)
fn an_interrupt_while_the_terminal_takes_no_input_does_not_stop_the_host() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("deaf");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let run = daemon.launch(kernel_launch("deaf", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        // Lines of input until the host returns no credit for two seconds: its writer is
        // blocked on a full terminal (or, where the terminal keeps taking input, until twice
        // the host's input window was sent).
        let line = PastePart { text: format!("{}\n", "x".repeat(1_000)), first: true, last: true };
        let mut sent = 0usize;
        let full = loop {
            match daemon.conn.input(run, InputEvent::Paste(line.clone())).await {
                Ok(_) => sent += line.text.len(),
                Err(ConnectionError::Link(LinkError::NoCredit)) => {
                    let credit = |daemon: &Daemon| daemon.conn.link().input_credit() >= 1_100;
                    let waited =
                        tokio::time::timeout(Duration::from_secs(2), daemon.until(STEP, credit));
                    match waited.await {
                        Ok(result) => result.unwrap(),
                        Err(_) => break true,
                    }
                }
                Err(error) => panic!("sending input: {error}"),
            }
            if sent as u64 >= 2 * host::HOST_INPUT_WINDOW {
                break false;
            }
        };
        println!("the terminal's input filled: {full} ({sent} bytes sent)");
        if std::env::consts::OS == "linux" {
            assert!(full, "the terminal took {sent} bytes of input that no program reads");
        }
        daemon.conn.send(&HostCommand::Interrupt(run)).await.unwrap();
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        if full {
            // Ctrl-C waits behind the unread input; the kill ends the kernel.
            assert_eq!(daemon.exit, Some(KernelExit::Signal(9)));
        } else {
            assert!(matches!(daemon.exit, Some(KernelExit::Signal(2 | 9))), "{:?}", daemon.exit);
        }
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §6.6, §6.7: on POSIX a background job of an interactive shell, in a process group of
/// its own, holds the terminal open after the shell exited, so the terminal never reports the
/// end of its output. The host gives the output `EXIT_GRACE`, ends the kernel's containment,
/// and ends the session anyway. The job (`sleep 60`) ends by itself after the test.
fn an_exited_kernel_whose_terminal_stays_open_ends_its_session() {
    let bash = Path::new("/bin/bash");
    if std::env::var_os("SystemRoot").is_some() || !bash.exists() {
        println!(
            "SKIP: an_exited_kernel_whose_terminal_stays_open_ends_its_session: POSIX job \
             control only (Windows closes the pseudoconsole when the kernel exits)"
        );
        return;
    }
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("job");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        // Interactive (job control), without line editing so that typed lines are not a
        // bracketed paste.
        let shell = program_launch(bash, &["--noprofile", "--norc", "--noediting", "-i"]);
        let run = daemon.launch(shell).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        let typed = PastePart { text: "sleep 60 &\nexit\n".into(), first: true, last: true };
        let typed_at = Instant::now();
        daemon.conn.input(run, InputEvent::Paste(typed)).await.unwrap();
        daemon.until(Duration::from_secs(30), |daemon| daemon.exit.is_some()).await.unwrap();
        let ended = typed_at.elapsed();
        assert_eq!(daemon.exit, Some(KernelExit::Code(0)));
        assert!(ended >= console_host::EXIT_GRACE, "the output had its grace: {ended:?}");
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §6.8, §7.1: a daemon of another release channel is refused (the host closes the
/// connection after its `hello_ack`), and the host goes on serving the daemon of its own.
fn a_daemon_of_another_channel_is_refused_and_the_host_serves_its_own() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("own");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    let other = common::identity(&unique_channel("other"));
    runtime().block_on(async {
        let refused = consoled::hosts::connect_when_listening(kernel_session, &other, STEP).await;
        assert!(
            matches!(refused, Err(ConnectionError::Closed | ConnectionError::Ipc(_))),
            "{refused:?}"
        );
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        daemon.launch(kernel_launch("print", &[(COUNT, "5".into())])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        assert_eq!(daemon.lines, expected_lines(5));
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// A host asked to stop ends its kernel and exits, and its daemon reads the end of the
/// connection at a frame boundary (a frame cut short would be `IpcError::Closed`). Before the
/// stop the daemon stops returning credit and takes what was sent, so nothing is in flight when
/// the host exits: on Windows a named-pipe write stays in flight until the daemon reads it, and
/// a host that has stopped no longer completes it. (Frames queued at exit: the unit test
/// `at_exit_the_frames_queued_for_the_daemon_are_written_whole`.) The host runs in this
/// process, as the debugger's `--foreground` host does.
fn a_host_asked_to_stop_ends_its_kernel_and_exits() {
    let dir = private_dir();
    let channel = unique_channel("stop");
    let identity = common::identity(&channel);
    let kernel_session = KernelSessionId::new();
    let options = HostOptions::new(channel, kernel_session, dir.path().join("hosts"));
    let (stop, shutdown) = tokio::sync::mpsc::unbounded_channel();
    let host = std::thread::spawn(move || console_host::run(&options, shutdown));
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        daemon.launch(kernel_launch("flood", &[(TAG, "stop".into())])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.lines.len() >= 20_000).await.unwrap();
        daemon.hold_credit = true;
        while let Ok(step) = tokio::time::timeout(Duration::from_millis(500), daemon.step()).await {
            assert!(step.unwrap(), "the host closed the connection");
        }
        stop.send(()).unwrap();
        // From here the daemon only reads: the host no longer does.
        daemon.hold_acks = true;
        daemon.until_closed(STEP).await.unwrap();
    });
    host.join().unwrap().unwrap();
}

/// Spec §6.6 `Failed(reason)`: a program that does not exist is reported, and the host exits.
fn a_kernel_that_cannot_start_is_reported_and_the_host_exits() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("fail");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    let missing = dir.path().join("no-such-program");
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        daemon.launch(program_launch(&missing, &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.failed.is_some()).await.unwrap();
        assert_eq!(daemon.failed, Some(FailureReason::ProgramNotFound));
        assert!(!daemon.started);
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// A daemon that ends a session before launching its kernel ends the host (spec §6.6).
fn a_session_ended_before_launch_ends_the_host() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("early");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        daemon.conn.send(&HostCommand::Terminate).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
    assert!(discover(&registry).is_empty());
}

/// Spec §7.1 first-instance creation: a second host cannot take the endpoint of a kernel
/// session that is served, and does not touch the first one's registration.
fn a_second_host_for_one_kernel_session_is_refused() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("twice");
    let kernel_session = KernelSessionId::new();
    let mut first =
        start_host_child(&registry, &channel, kernel_session, &dir.path().join("1.log"));
    let identity = common::identity(&channel);
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let mut second =
            start_host_child(&registry, &channel, kernel_session, &dir.path().join("2.log"));
        assert_eq!(second.wait(STEP), Some(1), "the second host must not start");
        // Read without connecting: the test daemon keeps its connection.
        let registered = registrations(&registry);
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].pid, first.0.id());
        daemon.conn.send(&HostCommand::Terminate).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(first.wait(STEP), Some(0));
}

/// Spec §6.8 version skew: a daemon supports the current and the previous host protocol
/// major. Simulated with a daemon identity of the next major (2, plus 1 as its previous one)
/// against this host (1.0, the "old host"): it is accepted at 1.0. A daemon that serves only
/// the next major is refused with `IncompatibleVersion`, and the host keeps serving.
fn a_daemon_of_the_next_major_accepts_this_host_and_one_without_its_major_is_refused() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("skew");
    let kernel_session = KernelSessionId::new();
    let mut host = start_host_child(&registry, &channel, kernel_session, &dir.path().join("h.log"));
    let next = ProtocolVersion::new(host::CURRENT.major + 1, 0);
    let current = common::identity(&channel);
    let mut new_daemon = current.clone();
    new_daemon.supported = vec![next, host::CURRENT];
    let mut newer_only = current.clone();
    newer_only.supported = vec![next];
    runtime().block_on(async {
        let connection = consoled::hosts::connect_when_listening(kernel_session, &new_daemon, STEP)
            .await
            .unwrap();
        // The newest version both speak: what this build's host speaks of the daemon's offer.
        let common =
            console_protocol::version::negotiate(&new_daemon.supported, host::HOST_SUPPORTED);
        assert_eq!(connection.link().negotiated(), common.ok());
        drop(connection);
        match consoled::hosts::connect(kernel_session, &newer_only).await {
            Err(ConnectionError::Link(LinkError::Refused(HandshakeError::Incompatible(_)))) => {}
            other => panic!("expected a refusal, got {other:?}"),
        }
        let mut daemon = Daemon::connect(kernel_session, &current, 0, Vec::new()).await.unwrap();
        daemon.launch(kernel_launch("print", &[(COUNT, "5".into())])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        assert_eq!(daemon.lines, expected_lines(5));
        daemon.until_closed(STEP).await.unwrap();
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §6.3, §6.8, §19.2 Spike H "verify detachment from kill-on-close jobs and process
/// groups": a host started detached by a launcher keeps serving its kernel after the launcher's
/// kill-on-close job is closed (Windows) or its process group is hung up and killed (POSIX).
/// Inside a job that forbids breakaway (cargo's, on Windows) nothing may start; the test then
/// checks that and prints a visible SKIP.
fn a_host_outlives_the_job_or_process_group_of_its_launcher() {
    let dir = private_dir();
    let registry = dir.path().join("hosts");
    let channel = unique_channel("detach");
    let kernel_session = KernelSessionId::new();
    let identity = common::identity(&channel);
    let mut hosts = DetachedHosts::new(identity.clone());

    let mut command = Command::new(this_binary());
    command
        .env(ROLE, "launcher")
        .env(LAUNCH_REGISTRY, &registry)
        .env(LAUNCH_CHANNEL, channel.as_str())
        .env(LAUNCH_SESSION, kernel_session.to_string())
        .env(LAUNCH_LOG, dir.path().join("host.log"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    os::quiet(&mut command);
    os::own_group(&mut command);
    let job = os::Job::kill_on_close_with_breakaway().ok();
    let mut launcher = ChildGuard(command.spawn().unwrap());
    if let Some(job) = &job {
        job.assign(&launcher.0).unwrap();
    }
    let mut stdin = launcher.0.stdin.take().unwrap();
    writeln!(stdin, "go").unwrap();
    let mut stdout = BufReader::new(launcher.0.stdout.take().unwrap());
    let result = read_marked(&mut stdout, "result").unwrap();
    if result == "refused" {
        assert!(discover(&registry).is_empty(), "nothing may have started");
        detachment_refused("a_host_outlives_the_job_or_process_group_of_its_launcher");
        return;
    }
    assert!(result.starts_with("spawned "), "{result}");
    hosts.hosts.insert(kernel_session, 0);

    let (run, acked, lines) = runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let run = daemon.launch(kernel_launch("echo", &[])).await.unwrap();
        daemon.until(STEP, |daemon| daemon.started).await.unwrap();
        (run, daemon.acked, daemon.lines.clone())
    });
    hosts.hosts.insert(kernel_session, acked);

    // The launcher goes, the way its kind goes: its job is closed, or its process group is
    // hung up and killed.
    match job {
        Some(job) => job.close(),
        None => os::hang_up_and_kill_group(&launcher.0).unwrap(),
    }
    assert!(launcher.wait(STEP).is_some(), "the launcher is gone");

    runtime().block_on(async {
        // The host and its kernel are still there: a new daemon resumes, the kernel answers.
        let mut daemon = Daemon::connect(kernel_session, &identity, acked, lines).await.unwrap();
        assert_eq!(daemon.status().run, Some(run));
        daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
        let paste = PastePart { text: "alive\n".into(), first: true, last: true };
        daemon.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
        daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
        daemon
            .until(STEP, |daemon| {
                daemon
                    .screens
                    .iter()
                    .flat_map(|update| &update.rows)
                    .any(|(_, row)| row.text.text().contains("got: alive"))
                    || daemon.lines.iter().any(|line| line.contains("got: alive"))
            })
            .await
            .unwrap();
        daemon.conn.send(&HostCommand::Kill).await.unwrap();
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
        daemon.until_closed(STEP).await.unwrap();
        hosts.hosts.clear();
        wait_until_gone(kernel_session, &identity, STEP).await.unwrap();
    });
    drop(stdin);
}
