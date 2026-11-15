//! Terminal sessions in the real `consoled`, with real shells, driven by raw connections
//! (WP M1-23 required daemon tests; spec §4.5, §6.2–§6.5, §6.7, §13; contract C-1.5).
//!
//! Every test starts its own daemon on a unique channel with a temporary `--data-dir`; the
//! daemon's environment has no `PSExecutionPolicyPreference` (`common::daemon_command`). The
//! shells are `cmd.exe /d` (no AutoRun) and, when it is installed, Git Bash with `HOME` in a
//! temporary directory, so no profile of the person using the machine runs. Processes are
//! only ever waited for, never ended by the tests: the daemon ends its sessions.
//!
//! The shells exist on Windows; elsewhere the tests say that they were skipped.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use console_platform::process::ProcessHandle;
use console_protocol::pb;
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;

use common::{Raw, Received, STEP, TestDaemon};

/// Printed by the shells and searched for in the daemon's log, which must not contain it.
const SECRET: &str = "m123-SeCrEt-0f-the-terminal";

/// A variable set only in the test daemon's own environment.
const MARKER_NAME: &str = "M123_DAEMON_ONLY_MARKER";

fn cmd_exe() -> Option<PathBuf> {
    let root = std::env::var_os("SystemRoot")?;
    let cmd = Path::new(&root).join("System32").join("cmd.exe");
    cmd.is_file().then_some(cmd)
}

fn git_bash() -> Option<PathBuf> {
    let bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
    bash.is_file().then_some(bash)
}

fn skip(why: &str) {
    eprintln!("SKIPPED: {why}");
}

/// The launch spec of a shell in `home`, with the user directories moved there.
fn launch(program: &Path, args: &[&str], home: &Path) -> pb::LaunchSpec {
    let home_text = home.to_string_lossy().into_owned();
    pb::LaunchSpec {
        env: None,
        program: program.to_string_lossy().into_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: Some(pb::EnvPath { wsl_distro: String::new(), path: home_text.clone() }),
        env_overrides: vec![
            pb::EnvVar { name: "HOME".into(), value: home_text.clone() },
            pb::EnvVar { name: "USERPROFILE".into(), value: home_text },
        ],
    }
}

/// What a raw client has seen of one document and of the sessions.
#[derive(Default, Debug)]
struct View {
    /// Row texts as they arrived, per block.
    rows: HashMap<Vec<u8>, Vec<String>>,
    /// The latest metadata per block.
    blocks: HashMap<Vec<u8>, pb::BlockInfo>,
    seqs: Vec<u64>,
    events: Vec<pb::SessionInfo>,
}

impl View {
    fn take(&mut self, frame: &pb::ServerFrame) {
        match &frame.body {
            Some(Reply::SessionEvent(event)) => self.events.extend(event.session.clone()),
            Some(Reply::DocumentSubscribe(page)) => {
                for block in &page.blocks {
                    self.blocks.insert(block.block_id.clone(), block.clone());
                }
            }
            Some(Reply::DocumentDelta(delta)) => {
                self.seqs.push(delta.seq);
                for op in &delta.ops {
                    match &op.op {
                        Some(pb::document_op::Op::BlockOpened(opened)) => {
                            if let Some(block) = &opened.block {
                                self.blocks.insert(block.block_id.clone(), block.clone());
                            }
                        }
                        Some(pb::document_op::Op::BlockChanged(block)) => {
                            self.blocks.insert(block.block_id.clone(), block.clone());
                        }
                        Some(pb::document_op::Op::Rows(rows)) => {
                            let held = self.rows.entry(rows.block_id.clone()).or_default();
                            let first = usize::try_from(rows.first_row).unwrap_or(usize::MAX);
                            held.truncate(first.min(held.len()));
                            held.resize(first, String::new());
                            held.extend(rows.rows.iter().map(|row| row.text.clone()));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn text(&self) -> String {
        let mut all: Vec<&String> = self.rows.values().flatten().collect();
        all.sort();
        all.into_iter().map(String::as_str).collect::<Vec<_>>().join("\n")
    }

    fn saw(&self, text: &str) -> bool {
        self.rows.values().flatten().any(|row| row.contains(text))
    }

    fn state(&self, session: &[u8]) -> Option<pb::SessionState> {
        let info = self.events.iter().rev().find(|info| info.session_id == session)?;
        pb::SessionState::try_from(info.state).ok()
    }

    fn kinds(&self) -> Vec<String> {
        self.blocks.values().map(|block| block.kind.clone()).collect()
    }
}

/// A raw client that keeps what it has seen.
struct Client {
    raw: Raw,
    view: View,
}

impl Client {
    fn connect(daemon: &TestDaemon) -> Client {
        let mut raw = Raw::connect(&daemon.channel);
        let ack = raw.handshake();
        assert_eq!(ack.daemon_instance_id.len(), 16);
        Client { raw, view: View::default() }
    }

    fn next(&mut self, deadline: Instant) -> pb::ServerFrame {
        let left = deadline.saturating_duration_since(Instant::now());
        match self.raw.recv(left) {
            Received::Frame(frame) => frame,
            other => panic!("expected a frame, got {other:?}; seen so far:\n{}", self.view.text()),
        }
    }

    /// Sends a request and returns its first reply; stream frames go to the view.
    fn ask(&mut self, body: Request) -> Reply {
        let request_id = self.raw.send(body);
        let deadline = Instant::now() + STEP;
        loop {
            let frame = self.next(deadline);
            if frame.request_id == request_id {
                self.view.take(&frame);
                return frame.body.expect("a body");
            }
            self.view.take(&frame);
        }
    }

    fn until(&mut self, what: &str, done: impl Fn(&View) -> bool) {
        let deadline = Instant::now() + STEP * 3;
        while !done(&self.view) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}:\n{}",
                self.view.text()
            );
            let frame = self.next(deadline);
            self.view.take(&frame);
        }
    }

    fn watch(&mut self) {
        let reply = self.ask(Request::SessionSubscribe(pb::SessionSubscribeRequest {}));
        assert!(matches!(reply, Reply::SessionSubscribe(_)), "{reply:?}");
    }

    fn create(&mut self, launch: pb::LaunchSpec, integration: bool) -> pb::SessionInfo {
        let request = pb::SessionCreateRequest {
            launch: Some(launch),
            cols: 120,
            rows: 30,
            disable_shell_integration: !integration,
        };
        match self.ask(Request::SessionCreate(request)) {
            Reply::SessionCreate(created) => created.session.expect("a session"),
            other => panic!("unexpected reply {other:?}"),
        }
    }

    /// Subscribes and reads every page; returns `(snapshot, resume_seq)`.
    fn subscribe(&mut self, document: &[u8], last_seq: u64) -> (bool, u64) {
        let request = pb::DocumentSubscribeRequest {
            document_id: document.to_vec(),
            last_seq,
            window: Some(pb::ViewportWindow {
                follow_tail: true,
                tail_blocks: 64,
                ..Default::default()
            }),
            cols: 120,
            force_snapshot: false,
            layout_cols: 120,
        };
        let request_id = self.raw.send(Request::DocumentSubscribe(request));
        let deadline = Instant::now() + STEP;
        loop {
            let frame = self.next(deadline);
            if frame.request_id == request_id {
                let Some(Reply::DocumentSubscribe(page)) = &frame.body else {
                    panic!("unexpected reply {frame:?}")
                };
                let (more, snapshot, resume) = (page.more, page.snapshot, page.resume_seq);
                self.view.take(&frame);
                if !more {
                    return (snapshot, resume);
                }
            } else {
                self.view.take(&frame);
            }
        }
    }

    fn type_text(&mut self, session: &[u8], text: &str) -> u64 {
        let input = pb::SessionInputRequest {
            session_id: session.to_vec(),
            data: text.as_bytes().to_vec(),
        };
        match self.ask(Request::SessionInput(input)) {
            Reply::SessionInput(response) => response.input_seq,
            other => panic!("unexpected reply {other:?}"),
        }
    }
}

/// The process IDs the daemon logged for running sessions.
fn logged_pids(log: &str) -> Vec<u32> {
    log.lines()
        .filter(|line| line.contains("session state") && line.contains("state=Running"))
        .filter_map(|line| {
            let field = line.split_whitespace().find(|word| word.starts_with("pid="))?;
            field.trim_start_matches("pid=").parse().ok()
        })
        .collect()
}

/// Waits until the shell prints something, which it does when it is ready for input.
fn wait_ready(client: &mut Client) {
    client.until("the shell's first output", |view| {
        view.rows.values().flatten().any(|row| !row.trim().is_empty())
    });
}

/// cmd.exe: create → the document fills → `echo` → the output rows arrive as deltas → the
/// exit code → the end. The session runs under the machine's own environment, not the
/// daemon's (spec §6.6), and nothing it printed reaches the daemon's log (spec §13).
#[test]
fn cmd_runs_a_typed_command_and_exits_with_its_code() {
    let Some(cmd) = cmd_exe() else { return skip("no cmd.exe on this machine") };
    // A harmless variable only the daemon's own environment has (`CONSOLE_*` would be
    // stripped by design, which proves nothing).
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let marker = format!("m123marker{}x{nanos}", std::process::id());
    let daemon = TestDaemon::start_with_env("s-cmd", &[(MARKER_NAME, &marker)]);
    let home = tempfile::tempdir().expect("home");
    let mut client = Client::connect(&daemon);
    client.watch();
    let created = client.create(launch(&cmd, &["/d"], home.path()), true);
    let session = created.session_id.clone();
    client.until("the session to run", |view| {
        view.state(&session) == Some(pb::SessionState::Running)
    });
    client.subscribe(&created.document_id, 0);
    wait_ready(&mut client);
    // cmd's integration is its prompt (partial, unverified): the prompt is a block.
    client.until("a prompt block", |view| view.kinds().iter().any(|kind| kind == "console.prompt"));

    client.type_text(&session, &format!("echo {SECRET}\r"));
    client.until("the echo's output", |view| {
        view.rows.values().flatten().filter(|row| row.contains(SECRET)).count() >= 2
    });
    // The daemon's own environment does not reach a session (Windows: the login
    // environment is rebuilt from the registry, spec §6.6): a variable that only the daemon
    // has stays unexpanded, while one the launch spec sets (`HOME`) is expanded, which shows
    // that the line did expand variables.
    let home_text = home.path().to_string_lossy().into_owned();
    client.type_text(&session, &format!("echo m123-env-[%{MARKER_NAME}%]-[%HOME%]\r"));
    client.until("the expanded line", |view| view.saw(&format!("]-[{home_text}]")));
    assert!(!client.view.saw(&marker), "the daemon's environment reached the session");
    assert!(client.view.saw(&format!("m123-env-[%{MARKER_NAME}%]-[{home_text}]")));

    client.type_text(&session, "exit 7\r");
    client.until("the exit", |view| view.state(&session) == Some(pb::SessionState::Exited));
    let exited = client.view.events.iter().rev().find(|info| info.session_id == session).unwrap();
    assert_eq!(
        exited.exit,
        Some(pb::ExitStatus { status: Some(pb::exit_status::Status::Code(7)) })
    );

    let log = daemon.log();
    assert!(log.contains("session state"), "{log}");
    assert!(!log.contains(SECRET), "terminal output reached the daemon's log");
    assert!(!log.contains("m123-env"), "input reached the daemon's log");
}

/// Git Bash with shell integration: the prompt block, the command block with its exit code,
/// two clients on the same document, and a client that disconnects and returns.
#[test]
fn bash_blocks_reach_two_clients_and_a_returning_one() {
    let Some(bash) = git_bash() else { return skip("Git Bash is not installed") };
    let daemon = TestDaemon::start("s-bash");
    let home = tempfile::tempdir().expect("home");
    let mut first = Client::connect(&daemon);
    first.watch();
    let created = first.create(launch(&bash, &[], home.path()), true);
    let session = created.session_id.clone();
    first.until("the session to run", |view| {
        view.state(&session) == Some(pb::SessionState::Running)
    });
    first.subscribe(&created.document_id, 0);
    first.until("a prompt block", |view| view.kinds().iter().any(|kind| kind == "console.prompt"));

    let mut second = Client::connect(&daemon);
    second.subscribe(&created.document_id, 0);

    first.type_text(&session, "echo m123-$((6*7))\r");
    let closed_with_zero = |view: &View| {
        view.blocks.values().any(|block| {
            block.kind == "console.command"
                && block.command.as_ref().is_some_and(|meta| meta.exit_code == Some(0))
        })
    };
    first.until("the command block with its exit code", closed_with_zero);
    first.until("the output rows", |view| view.saw("m123-42"));
    second.until("the same rows on the second client", |view| view.saw("m123-42"));
    second.until("the same command block", closed_with_zero);
    let verified = first.view.events.iter().rev().find(|info| info.session_id == session).unwrap();
    assert_eq!(verified.verification, pb::SessionVerification::Verified as i32, "{verified:?}");

    // The second client goes away; the session does not notice.
    let last = second.view.seqs.last().copied().expect("deltas arrived");
    drop(second);
    first.type_text(&session, "echo m123-while-away\r");
    first.until("the output typed while away", |view| view.saw("m123-while-away"));

    // It returns and resumes by sequence number: a replay, from where it stopped.
    let mut back = Client::connect(&daemon);
    let (snapshot, resume) = back.subscribe(&created.document_id, last);
    assert!(!snapshot);
    assert_eq!(resume, last);
    back.until("the rows typed while away", |view| view.saw("m123-while-away"));
    assert_eq!(back.view.seqs.first().copied(), Some(last + 1));

    first.type_text(&session, "exit\r");
    first.until("the exit", |view| view.state(&session) == Some(pb::SessionState::Exited));
}

/// Spec §4.5, §6.7: a forced `DaemonStop` ends every shell. The proof is each shell's process
/// as the daemon reported it (its log), pinned by a handle while the shell runs, never a name.
#[test]
fn a_forced_stop_leaves_no_shell() {
    let Some(cmd) = cmd_exe() else { return skip("no cmd.exe on this machine") };
    let mut daemon = TestDaemon::start("s-stop");
    let home = tempfile::tempdir().expect("home");
    let mut client = Client::connect(&daemon);
    client.watch();
    let mut sessions = vec![client.create(launch(&cmd, &["/d"], home.path()), true)];
    if let Some(bash) = git_bash() {
        sessions.push(client.create(launch(&bash, &[], home.path()), true));
    } else {
        skip("Git Bash is not installed: only cmd.exe is stopped");
    }
    for created in &sessions {
        let id = created.session_id.clone();
        client
            .until("the session to run", |view| view.state(&id) == Some(pb::SessionState::Running));
    }
    let deadline = Instant::now() + STEP;
    let pids = loop {
        let pids = logged_pids(&daemon.log());
        if pids.len() == sessions.len() {
            break pids;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon did not log the shells' pids:\n{}",
            daemon.log()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // Pinned while the shells run: the handles keep naming them whatever happens to the IDs.
    let shells: Vec<ProcessHandle> = pids
        .iter()
        .map(|pid| ProcessHandle::open(*pid).expect("open").expect("the shell runs"))
        .collect();
    assert!(shells.iter().all(ProcessHandle::is_alive));

    // Without force the stop is refused: sessions run.
    let refused = client.ask(Request::DaemonStop(pb::DaemonStopRequest { force: false }));
    assert!(
        matches!(&refused, Reply::Error(error) if error.code == pb::ErrorCode::PermissionDenied as i32),
        "{refused:?}"
    );
    let stopped = client.ask(Request::DaemonStop(pb::DaemonStopRequest { force: true }));
    assert_eq!(stopped, Reply::DaemonStop(pb::DaemonStopResponse {}));
    let started = Instant::now();
    assert_eq!(daemon.wait_exit(STEP), Some(0), "the daemon did not exit:\n{}", daemon.log());
    eprintln!("the daemon exited {:?} after the forced stop", started.elapsed());
    for shell in &shells {
        let exit = shell.wait(STEP).expect("wait");
        assert!(exit.is_some(), "shell {} outlived the daemon", shell.pid());
    }
    assert!(daemon.log().contains("sessions ended"), "{}", daemon.log());
}
