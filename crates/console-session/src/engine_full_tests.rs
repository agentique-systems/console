//! Full-level engine tests (spec §4.2–§4.5, §5.3, §5.6; K-0): a deterministic world of one
//! engine, a daemon that stores every reliable message, acknowledges it, and returns its credit
//! at once, and a fake kernel that writes terminal bytes (with markers) and channel lines.
//!
//! The daemon side is written out here rather than taken from `consoled::hosts::Link`, so that
//! the tests see every message (completion answers too) and control every acknowledgement.

use std::collections::HashMap;
use std::time::Duration;

use console_domain::completion::{CompletionRequest, CompletionSource, KernelCompletion};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers, PastePart};
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::run::RunStatus;
use console_domain::screen::ScreenUpdate;
use console_domain::time::Timestamp;
use console_kernel::{HostMessage, Marker, PromptMarkers, ShellMessage, Token};
use console_protocol::Channel;
use console_protocol::host::{
    CompletionQuery, CompletionReply, DAEMON_UNFLUSHED_BUDGET, HostCommand, HostEvent,
    OutputStream, pb,
};
use consoled::hosts::{DaemonIdentity, Link};
use proptest::prelude::*;

use super::*;

type Screen = console_terminal::DefaultScreen;

/// The release channel of the tests' host and daemon.
const CHANNEL: &str = "t-full";

/// How the tests' daemon stores a "cleared here" marker line.
const CLEARED: &str = "<cleared>";

fn message(body: pb::daemon_message::Body) -> pb::DaemonMessage {
    pb::DaemonMessage { body: Some(body) }
}

fn command(command: &HostCommand) -> pb::DaemonMessage {
    message(pb::daemon_message::Body::try_from(command).unwrap())
}

fn decoded(frame: &Frame) -> (pb::HostMessage, u64) {
    let mut buf = BytesMut::from(&frame[..]);
    let message = codec().decode::<pb::HostMessage>(&mut buf).unwrap().expect("a whole frame");
    (message, (frame.len() - HEADER_LEN) as u64)
}

/// A path that is absolute on the machine the test runs on.
fn absolute(name: &str) -> String {
    std::env::temp_dir().join(name).display().to_string()
}

/// How the fake driver answers [`Action::Spawn`].
#[derive(Debug, Clone, Copy)]
struct Driver {
    /// A Full-level launch gets its channel.
    channel: bool,
    /// The kernel moves to a second channel (Windows).
    rebind: bool,
    /// The shell marks its prompt (a Prompt-level plan; for a Full-level one, when its kernel
    /// cannot run).
    prompt: Option<PromptMarkers>,
}

struct World {
    session: KernelSessionId,
    engine: Engine<Screen>,
    driver: Driver,
    /// Every reliable event, in order.
    events: Vec<HostEvent>,
    lines: HashMap<OutputStream, Vec<String>>,
    screens: Vec<ScreenUpdate>,
    received: u64,
    /// Answers to `complete`, in order.
    answers: Vec<CompletionReply>,
    /// Lines the host wrote to the kernel channel.
    channel: Vec<String>,
    written: Vec<u8>,
    /// What the host typed into a Prompt-level shell, one entry per action.
    typed: Vec<String>,
    /// The sizes the pseudoterminal was given, in order.
    resizes: Vec<TerminalSize>,
    interrupts: usize,
    closed: bool,
    rebinds: Vec<u32>,
    switched: bool,
    input_seq: u64,
    /// The monotonic clock, in milliseconds.
    now: u64,
    wall: u64,
    /// Where the launch runs.
    env: ExecEnv,
    /// How a WSL2 kernel runs, as the driver tells the engine before it is spawned.
    wsl: Option<WslKernel>,
    /// Path and link questions the engine handed the driver.
    questions: Vec<Action>,
    /// Answers to path and link questions the daemon received.
    path_answers: Vec<HostBody>,
    /// The fallback run the launch names.
    fallback: RunId,
}

impl World {
    fn new(driver: Driver) -> Self {
        let session = KernelSessionId::new();
        let mut world = Self {
            session,
            engine: Engine::new(session, Channel::new(CHANNEL).unwrap(), "test-host"),
            driver,
            events: Vec::new(),
            lines: HashMap::new(),
            screens: Vec::new(),
            received: 0,
            answers: Vec::new(),
            channel: Vec::new(),
            written: Vec::new(),
            typed: Vec::new(),
            resizes: Vec::new(),
            interrupts: 0,
            closed: false,
            rebinds: Vec::new(),
            switched: false,
            input_seq: 0,
            now: 1_000,
            wall: 1_700_000_000_000,
            fallback: RunId::new(),
            env: ExecEnv::Host,
            wsl: None,
            questions: Vec::new(),
            path_answers: Vec::new(),
        };
        world.connect();
        world
    }

    fn at(&self) -> Timestamp {
        Timestamp(self.wall)
    }

    /// A daemon connects and resumes from everything it received.
    fn connect(&mut self) {
        let mut link = Link::new(
            DaemonIdentity::new("test-daemon", Channel::new(CHANNEL).unwrap()),
            Some(self.session),
        );
        let (hello, len) = decoded(&self.engine.hello());
        link.receive(hello, len).unwrap();
        let answer = link.poll_message().expect("a hello_ack");
        self.engine.hello_answered(answer).unwrap();
        let ack = message(pb::daemon_message::Body::Ack(pb::Ack { through_seq: self.received }));
        self.engine.receive(ack, 0, self.at()).unwrap();
        let grant = pb::Credit { bytes: DAEMON_UNFLUSHED_BUDGET };
        self.engine
            .receive(message(pb::daemon_message::Body::Credit(grant)), 0, self.at())
            .unwrap();
        self.pump();
    }

    fn try_send(&mut self, sent: &HostCommand) -> Result<(), ProtocolError> {
        let message = command(sent);
        let len = message.encoded_len() as u64;
        let result = self.engine.receive(message, len, self.at());
        self.pump();
        result
    }

    fn send(&mut self, sent: &HostCommand) {
        self.try_send(sent).expect("the daemon keeps the protocol");
    }

    fn input(&mut self, run: RunId, event: InputEvent) {
        self.input_seq += 1;
        let input =
            pb::Input { run: run.to_wire(), seq: self.input_seq, event: Some((&event).into()) };
        let message = message(pb::daemon_message::Body::Input(input));
        let len = message.encoded_len() as u64;
        self.engine.receive(message, len, self.at()).unwrap();
        self.pump();
    }

    fn launch(&mut self, level: KernelLevel) {
        let launch = LaunchSpec {
            env: self.env.clone(),
            program: absolute("pwsh"),
            args: Vec::new(),
            cwd: Some(match &self.env {
                ExecEnv::Host => EnvPath::Host(absolute("start").into()),
                ExecEnv::Wsl { distro } => {
                    EnvPath::Wsl { distro: distro.clone(), path: "/start".into() }
                }
            }),
            env_overrides: Vec::new(),
            level,
        };
        let size = TerminalSize::new(80, 24).unwrap();
        // A Full-level launch names its fallback run (host 1.1).
        let raw_run = Some(self.fallback);
        self.send(&HostCommand::Launch { launch, size, raw_run });
    }

    /// Performs the engine's actions and takes its messages until there are none; whether there
    /// were any.
    fn pump(&mut self) -> bool {
        let mut any = false;
        loop {
            let mut moved = false;
            while let Some(action) = self.engine.poll_action() {
                moved = true;
                self.act(action);
            }
            while let Some(frame) = self.engine.poll_message() {
                moved = true;
                self.take(&frame);
            }
            if !moved {
                return any;
            }
            any = true;
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Spawn { launch, .. } => {
                let Driver { channel, rebind, prompt } = self.driver;
                let integration = match launch.level {
                    KernelLevel::Full if channel => {
                        Some(Integration::Full(KernelChannel { rebind, prompt }))
                    }
                    KernelLevel::Full | KernelLevel::Prompt => prompt.map(Integration::Prompt),
                    KernelLevel::Raw => None,
                };
                if let Some(wsl) = self.wsl.clone() {
                    self.engine.wsl_kernel(wsl);
                }
                self.engine.spawned(self.at(), integration);
            }
            Action::Write { bytes, credit } => {
                self.written.extend_from_slice(&bytes);
                if let Some(credit) = credit {
                    self.engine.written(credit);
                }
            }
            Action::Type(bytes) => {
                self.typed.push(String::from_utf8_lossy(&bytes).into_owned());
                self.written.extend_from_slice(&bytes);
            }
            Action::Interrupt => self.interrupts += 1,
            Action::Channel(line) => self.channel.push(String::from_utf8(line).unwrap()),
            Action::Rebind { pid } => self.rebinds.push(pid),
            Action::SwitchChannel => self.switched = true,
            Action::CloseChannel => self.closed = true,
            Action::Resize(size) => self.resizes.push(size),
            Action::Terminate | Action::Kill => {}
            question @ (Action::Translate { .. } | Action::Resolve { .. }) => {
                self.questions.push(question);
            }
        }
    }

    /// The daemon takes a frame: stores, acknowledges, and returns credit at once.
    fn take(&mut self, frame: &Frame) {
        let (received, len) = decoded(frame);
        let body = received.body.expect("a body");
        let credit = |engine: &mut Engine<Screen>, at| {
            let grant = message_credit(len);
            engine.receive(grant, 0, at).unwrap();
        };
        if host::is_reliable(&body) {
            assert_eq!(received.seq, self.received + 1, "reliable messages in order, no gap");
            self.received = received.seq;
            let event = HostEvent::try_from(body).expect("a valid event");
            if let HostEvent::Output { stream, first_line, lines, .. } = &event {
                let stored = self.lines.entry(*stream).or_default();
                assert_eq!(*first_line as usize, stored.len(), "consecutive indexes in {stream:?}");
                stored.extend(lines.iter().map(|line| {
                    if line.is_marker() { CLEARED.to_owned() } else { line.text.text().to_owned() }
                }));
                let at = self.at();
                credit(&mut self.engine, at);
            }
            self.events.push(event);
            let ack =
                message(pb::daemon_message::Body::Ack(pb::Ack { through_seq: self.received }));
            self.engine.receive(ack, 0, self.at()).unwrap();
        } else if let HostBody::Screen(screen) = body {
            let at = self.at();
            credit(&mut self.engine, at);
            self.screens.push(ScreenUpdate::try_from(screen).expect("a valid screen"));
        } else if let HostBody::Completions(answer) = body {
            assert_eq!(received.seq, 0, "an answer is not reliable");
            self.answers.push(CompletionReply::try_from(answer).expect("a valid answer"));
        } else if matches!(body, HostBody::PathTranslated(_) | HostBody::LinkResolved(_)) {
            assert_eq!(received.seq, 0, "an answer is not reliable");
            self.path_answers.push(body);
        }
    }

    /// The daemon asks to complete `before` (cursor at its end).
    fn ask(&mut self, req: u64, before: &str) {
        let text = CompletionRequest { before: before.into(), after: String::new() };
        let complete = pb::daemon_message::Body::Complete((&CompletionQuery { req, text }).into());
        self.engine.receive(message(complete), 0, self.at()).unwrap();
        self.pump();
    }

    /// The last K-0 `complete` the host sent: its request number and text before the cursor.
    fn asked(&self) -> Option<(u64, String)> {
        self.channel.iter().rev().find_map(|line| match HostMessage::decode(line) {
            Ok(HostMessage::Complete { req, before, .. }) => Some((req, before)),
            _ => None,
        })
    }

    /// Terminal output; the engine must take it.
    fn pty(&mut self, bytes: &[u8]) {
        assert!(self.engine.wants_pty_output(), "the engine takes no output now");
        assert_eq!(self.engine.pty_output(bytes, self.at()), bytes.len());
        self.settle();
    }

    /// One kernel-channel line.
    fn line(&mut self, message: &ShellMessage) {
        let line = message.encode().unwrap();
        self.engine.channel_line(Ok(line.trim_end_matches('\n').as_bytes().to_vec()));
        self.settle();
    }

    fn tick(&mut self, ms: u64) {
        self.now += ms;
        self.wall += ms;
        self.settle();
    }

    /// The driver's loop at one moment: it ticks after every event and after it sent what the
    /// engine produced, until nothing moves (output that waited for the budget is taken now).
    fn settle(&mut self) {
        for _ in 0..100 {
            self.engine.tick(Duration::from_millis(self.now));
            if !self.pump() {
                return;
            }
        }
        panic!("the engine does not settle");
    }

    /// The token of `init`.
    fn init(&self) -> Token {
        match HostMessage::decode(&self.channel[0]) {
            Ok(HostMessage::Init { token }) => token,
            other => panic!("the first channel line is init: {other:?}"),
        }
    }

    /// Start-up output, the hello marker, `hello`, and `ready`: the kernel is ready.
    fn start(&mut self) {
        self.launch(KernelLevel::Full);
        let token = self.init();
        self.pty(b"profile output\r\n");
        self.pty(&Marker::Hello { token }.encode());
        self.line(&hello(Some(4242)));
        self.line(&ShellMessage::Ready { cwd: absolute("home") });
        assert_eq!(self.engine.level(), Some(KernelLevel::Full));
    }

    /// `submit_run`: the run's id and the token the host gave it.
    fn submit(&mut self, text: &str) -> (RunId, Token) {
        let run = RunId::new();
        self.send(&HostCommand::SubmitRun { run, text: text.into() });
        match HostMessage::decode(self.channel.last().expect("a channel line")) {
            Ok(HostMessage::Run { run_id, token, text: sent }) => {
                assert_eq!((run_id, sent.as_str()), (run, text));
                (run, token)
            }
            other => panic!("expected a run, got {other:?}"),
        }
    }

    /// A whole run: start marker, `output`, end marker with `exit`, `finished` in `cwd`.
    fn run(&mut self, text: &str, output: &[u8], exit: Option<i32>, cwd: &str) -> RunId {
        let (run, token) = self.submit(text);
        self.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
        self.pty(output);
        self.pty(&Marker::End { run_id: run, token, exit }.encode());
        self.line(&ShellMessage::Finished { run_id: run, exit, cwd: cwd.into() });
        run
    }

    fn run_lines(&self, run: RunId) -> Vec<String> {
        self.lines.get(&OutputStream::Run(run)).cloned().unwrap_or_default()
    }

    fn finished(&self, run: RunId) -> Option<(RunStatus, Option<EnvPath>, bool)> {
        self.events.iter().find_map(|event| match event {
            HostEvent::RunFinished { run: id, status, cwd, interactive, .. } if *id == run => {
                Some((*status, cwd.clone(), *interactive))
            }
            _ => None,
        })
    }

    fn started(&self, run: RunId) -> bool {
        self.events
            .iter()
            .any(|event| matches!(event, HostEvent::RunStarted { run: id, .. } if *id == run))
    }

    fn hellos(&self) -> Vec<(KernelLevel, Option<EnvPath>)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                HostEvent::KernelHello { level, cwd, .. } => Some((*level, cwd.clone())),
                _ => None,
            })
            .collect()
    }
}

fn message_credit(bytes: u64) -> pb::DaemonMessage {
    message(pb::daemon_message::Body::Credit(pb::Credit { bytes }))
}

fn hello(pid: Option<u32>) -> ShellMessage {
    ShellMessage::Hello {
        protocol: "k0".into(),
        shell: "pwsh".into(),
        version: "7.5".into(),
        level: KernelLevel::Full,
        capabilities: Vec::new(),
        pid,
    }
}

fn full_world() -> World {
    World::new(Driver { channel: true, rebind: false, prompt: None })
}

fn path(text: &str) -> Option<EnvPath> {
    Some(EnvPath::Host(text.into()))
}

/// Spec §4.4 item 7, K-0: everything before the hello marker with the init token is start-up
/// output; a hello marker with another token is no boundary; the kernel is ready (Full, in the
/// directory of its first `ready`) only once marker, `hello`, and `ready` have arrived.
#[test]
fn a_full_kernel_reports_its_startup_output_and_is_ready_after_its_hello() {
    let mut world = full_world();
    world.launch(KernelLevel::Full);
    assert!(world.channel[0].starts_with("init "), "{:?}", world.channel);
    let token = world.init();
    let forged = Token::generate().unwrap();
    world.pty(b"profile one\r\n");
    world.pty(&Marker::Hello { token: forged }.encode());
    world.pty(b"profile two\r\n");
    world.line(&hello(Some(7)));
    world.line(&ShellMessage::Ready { cwd: absolute("home") });
    assert!(world.hellos().is_empty(), "no hello before the marker");
    assert_eq!(world.engine.level(), None);
    world.pty(&Marker::Hello { token: token.clone() }.encode());
    assert_eq!(world.hellos(), [(KernelLevel::Full, path(&absolute("home")))]);
    assert_eq!(world.lines[&OutputStream::Startup], ["profile one", "profile two"]);
    // A second hello marker is no boundary any more.
    world.pty(&Marker::Hello { token }.encode());
    assert_eq!(world.hellos().len(), 1);
    assert!(world.rebinds.is_empty() && !world.closed);
}

/// Spec §5.8 item 3, ADR-105, ADR-111: the pseudoconsole's own start-up sequences reach the
/// emulator before the program's first byte: their modes are in effect (focus reports,
/// win32-input-mode) and their device-attributes query is answered at once; they are output of
/// no stream.
#[test]
fn the_transports_start_up_sequences_set_modes_and_are_answered_but_are_no_output() {
    let mut world = full_world();
    world.launch(KernelLevel::Full);
    world.engine.transport_start(b"\x1b[1t\x1b[c\x1b[?1004h\x1b[?9001h");
    world.pump();
    let modes = world.engine.emulator().expect("an emulator").modes();
    assert!(modes.focus_events && modes.win32_input, "{modes:?}");
    assert!(
        world.written.starts_with(b"\x1b[?") && world.written.ends_with(b"c"),
        "a DA1 answer: {:?}",
        String::from_utf8_lossy(&world.written)
    );
    let token = world.init();
    world.pty(b"profile\r\n");
    world.pty(&Marker::Hello { token }.encode());
    assert_eq!(world.lines[&OutputStream::Startup], ["profile"]);
}

/// Spec §4.3–§4.5, §4.9: a run's output is exactly what lies between its start and end markers;
/// its status comes from the end marker (`Unknown` without one) and its directory from
/// `finished`, whichever of the two streams brings its part first.
#[test]
fn runs_report_verified_boundaries_exit_status_directory_and_exactly_their_output() {
    let mut world = full_world();
    world.start();
    let first = world.run("echo hi", b"hi\r\nthere\r\n", Some(0), &absolute("a"));
    assert!(world.started(first));
    assert_eq!(world.run_lines(first), ["hi", "there"]);
    assert_eq!(world.finished(first), Some((RunStatus::Succeeded, path(&absolute("a")), false)));
    let failed = world.run("exit 3", b"oops\r\n", Some(3), &absolute("b"));
    assert_eq!(world.finished(failed).map(|f| f.0), Some(RunStatus::Failed(3)));
    let unknown = world.run("x", b"", None, &absolute("b"));
    assert_eq!(world.finished(unknown).map(|f| f.0), Some(RunStatus::Unknown));
    assert!(world.run_lines(unknown).is_empty());

    // `finished` first (PowerShell sends it before its end marker reaches the terminal).
    let (run, token) = world.submit("dir");
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 2 }.encode());
    world.pty(b"listing\r\n");
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("c") });
    assert_eq!(world.finished(run), None, "the run ends at its end marker");
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    assert_eq!(world.finished(run), Some((RunStatus::Succeeded, path(&absolute("c")), false)));

    // The end marker first: nothing after it is taken before `finished` arrives.
    let (run, token) = world.submit("cd d");
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    assert!(!world.engine.wants_pty_output(), "the run's end waits for finished");
    assert_eq!(world.finished(run), None);
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("d") });
    assert_eq!(world.finished(run).and_then(|f| f.1), path(&absolute("d")));
    assert!(world.engine.wants_pty_output());

    // A `finished` that never comes: the run ends after the wait, in the last known directory.
    let (run, token) = world.submit("late");
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    world.pty(&Marker::End { run_id: run, token, exit: Some(1) }.encode());
    world.tick(FINISHED_WAIT_MS - 1);
    assert_eq!(world.finished(run), None);
    world.tick(2);
    assert_eq!(world.finished(run), Some((RunStatus::Failed(1), path(&absolute("d")), false)));
}

const FINISHED_WAIT_MS: u64 = full::FINISHED_WAIT.as_millis() as u64;

/// Spec §4.3, §4.9: a marker with a wrong token, or one that is out of order, is no boundary:
/// it is removed and the run goes on. Removing it never joins bytes into another sequence.
#[test]
fn a_marker_with_a_wrong_token_or_out_of_order_is_no_boundary() {
    let mut world = full_world();
    world.start();
    let (run, token) = world.submit("cat forged.txt");
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    let forged = Token::generate().unwrap();
    let mut output = b"before".to_vec();
    output.extend(Marker::End { run_id: run, token: forged.clone(), exit: Some(0) }.encode());
    output.extend(b"after\r\n");
    // A start marker again, with the right token: out of order.
    output.extend(Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    output.extend(Marker::Output { run_id: run, token: forged }.encode());
    output.extend(b"\x1b");
    output
        .extend(Marker::End { run_id: RunId::new(), token: token.clone(), exit: Some(0) }.encode());
    output.extend(b"cstill\r\n");
    world.pty(&output);
    assert_eq!(world.finished(run), None, "no forged end");
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
    // `ESC`, a removed marker, `c` is no full reset (spec §5.2).
    assert_eq!(world.run_lines(run), ["beforeafter", "cstill"]);
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Succeeded));
}

/// K-0 output marker: what the shell showed between the start marker and the first output
/// marker is its display of the command line, not output; a later output marker is removed.
#[test]
fn an_output_marker_drops_the_shells_display_of_the_command_line() {
    // Every read boundary gives the same result.
    for cut in [1, 5, 40, 120, 1000] {
        let mut world = full_world();
        world.start();
        let (run, token) = world.submit("echo hi");
        let mut bytes = Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode();
        bytes.extend(b"% echo hi\r\n");
        bytes.extend(Marker::Output { run_id: run, token: token.clone() }.encode());
        bytes.extend(b"hi\r\nx");
        bytes.extend(Marker::Output { run_id: run, token: token.clone() }.encode());
        bytes.extend(b"y\r\n");
        bytes.extend(Marker::End { run_id: run, token, exit: Some(0) }.encode());
        for piece in bytes.chunks(cut) {
            world.pty(piece);
        }
        world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
        assert_eq!(world.run_lines(run), ["hi", "xy"], "read in pieces of {cut}");
    }
}

/// Spec §4.5 rule 2, §4.7: bytes while no run is in progress are background output, a new
/// numbered burst after 2 s of silence; a run's start ends the burst before it.
#[test]
fn background_output_comes_in_bursts_after_two_seconds_of_silence() {
    let mut world = full_world();
    world.start();
    world.pty(b"bg one\r\n");
    world.tick(1_000);
    world.pty(b"bg two\r\n");
    world.tick(BACKGROUND_GAP.as_millis() as u64);
    world.pty(b"bg three\r\n");
    world.tick(500);
    let run = world.run("echo r", b"r\r\n", Some(0), &absolute("x"));
    world.pty(b"bg four\r\n");
    world.tick(BACKGROUND_GAP.as_millis() as u64);
    assert_eq!(world.lines[&OutputStream::Background(1)], ["bg one", "bg two"]);
    assert_eq!(world.lines[&OutputStream::Background(2)], ["bg three"]);
    assert_eq!(world.lines[&OutputStream::Background(3)], ["bg four"]);
    assert_eq!(world.run_lines(run), ["r"]);
    // Silence alone opens no burst.
    world.tick(10_000);
    assert!(!world.lines.contains_key(&OutputStream::Background(4)));
    // Burst numbers go on for the host's lifetime: a daemon that reconnects maps each number
    // to its own cell.
    world.engine.disconnected();
    world.connect();
    world.pty(b"bg five\r\n");
    world.tick(BACKGROUND_GAP.as_millis() as u64);
    assert_eq!(world.lines[&OutputStream::Background(4)], ["bg five"]);
}

/// Spec §4.4 items 4 and 5, K-0: live input and interrupts for a run that has not reached its
/// start marker wait for it (until then the kernel discards type-ahead and takes Ctrl-C as a
/// key), and then reach the terminal in the order they came; a run the host interrupted ends
/// `Interrupted` whatever its exit status. The start marker's count of discarded type-ahead
/// reaches `run_started`.
/// Ctrl+C typed on a client's keyboard.
fn ctrl_c() -> InputEvent {
    InputEvent::Key(KeyEvent {
        key: Key::Char('c'),
        action: KeyAction::Press,
        modifiers: Modifiers::CTRL_LEFT,
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    })
}

/// Spec §3.5, §4.4 item 5 (review rounds 3 to 5): a Ctrl-C key typed into a run reaches the
/// program like any key (the byte 0x03, or a win32-input-mode record once the console host
/// asked for those). The run ends `Interrupted` when its status says a Ctrl-C ended it (the
/// console host's STATUS_CONTROL_C_EXIT, POSIX's 130), or when it ends within a second of the
/// key with no other key after it, whatever its status (a program that catches the interrupt
/// and exits 0 or 1); a program that took the Ctrl-C and went on (a REPL: keys follow) keeps
/// the status it ends with, and so does a run that ends long after the key; a 130 without a
/// Ctrl-C key, or after a pasted U+0003 (removed from the paste), is a plain failure.
#[test]
fn a_ctrl_c_key_typed_into_a_run_ends_it_interrupted_when_a_ctrl_c_ended_it() {
    let mut world = full_world();
    world.start();
    let finish = |world: &mut World, before: &[InputEvent], wait: u64, exit: Option<i32>| {
        let (run, token) = world.submit("ck-run");
        world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
        for event in before {
            world.input(run, event.clone());
        }
        // The driver ticks right after it hands over input.
        world.tick(0);
        world.tick(wait);
        world.pty(&Marker::End { run_id: run, token, exit }.encode());
        world.line(&ShellMessage::Finished { run_id: run, exit, cwd: absolute("home") });
        world.finished(run).map(|f| f.0)
    };
    for win32 in [false, true] {
        if win32 {
            world.pty(b"\x1b[?9001h");
        }
        let before = world.written.len();
        let status = finish(&mut world, &[ctrl_c()], 0, Some(-1_073_741_510));
        let written = world.written[before..].to_vec();
        let encoded = if win32 { written.starts_with(b"\x1b[") } else { written == [0x03] };
        assert!(encoded, "win32 {win32}: {:?}", String::from_utf8_lossy(&written));
        assert_eq!(world.interrupts, 0, "a key, not the host's interrupt");
        assert_eq!(status, Some(RunStatus::Interrupted), "win32 {win32}");
    }
    let interrupted = Some(RunStatus::Interrupted);
    assert_eq!(finish(&mut world, &[ctrl_c()], 2_000, Some(130)), interrupted);
    // Linux `ping`: it catches the interrupt, prints its summary, and exits 0 (1 without
    // replies), at once.
    assert_eq!(finish(&mut world, &[ctrl_c()], 0, Some(0)), interrupted);
    assert_eq!(finish(&mut world, &[ctrl_c()], 0, Some(1)), interrupted);
    // A REPL took it, and the user left with `exit()`.
    let repl = [ctrl_c(), InputEvent::Text("exit()".into())];
    assert_eq!(finish(&mut world, &repl, 0, Some(0)), Some(RunStatus::Succeeded));
    let late = finish(&mut world, &[ctrl_c()], 1_500, Some(1));
    assert_eq!(late, Some(RunStatus::Failed(1)), "long after the key");
    assert_eq!(finish(&mut world, &[], 0, Some(130)), Some(RunStatus::Failed(130)));
    let before = world.written.len();
    let paste = PastePart { text: "a\u{3}b".into(), first: true, last: true };
    let status = finish(&mut world, &[InputEvent::Paste(paste)], 0, Some(130));
    assert!(!world.written[before..].contains(&0x03), "U+0003 is removed from a paste");
    assert_eq!(status, Some(RunStatus::Failed(130)));
}

#[test]
fn input_and_interrupts_before_the_start_marker_wait_for_it_in_order() {
    let mut world = full_world();
    world.start();
    let (run, token) = world.submit("Read-Host");
    world.input(run, InputEvent::Text("typed".into()));
    world.send(&HostCommand::Interrupt(run));
    world.input(run, InputEvent::Text("y".into()));
    assert!(world.written.is_empty() && world.interrupts == 0, "nothing before the start marker");
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 5 }.encode());
    assert_eq!(world.written, b"typed\x03y", "Ctrl-C between the input around it");
    assert_eq!(world.interrupts, 0);
    let discarded = world.events.iter().find_map(|event| match event {
        HostEvent::RunStarted { type_ahead_discarded, .. } => Some(*type_ahead_discarded),
        _ => None,
    });
    assert_eq!(discarded, Some(5));
    world.input(run, InputEvent::Text(" more".into()));
    assert_eq!(world.written, b"typed\x03y more");
    world.send(&HostCommand::Interrupt(run));
    assert_eq!(world.interrupts, 1, "after the start marker: at once");
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
    // Input for a run that has ended is dropped.
    world.input(run, InputEvent::Text("late".into()));
    assert_eq!(world.written, b"typed\x03y more");
    // An interrupt for a run that is not in progress does nothing.
    world.send(&HostCommand::Interrupt(RunId::new()));
    assert_eq!(world.interrupts, 1);
}

/// Spec §4.5 rule 3: a run without its end marker when the kernel exits ends `Interrupted`
/// (its output kept), before `kernel_exited`; so does a run handed over and never started.
#[test]
fn the_kernels_exit_ends_a_run_without_its_end_marker_interrupted() {
    for started in [true, false] {
        let mut world = full_world();
        world.start();
        let (run, token) = world.submit("exit");
        if started {
            world.pty(&Marker::Start { run_id: run, token, discarded: 0 }.encode());
            world.pty(b"partial\r\nlast");
        }
        world.engine.kernel_exited(KernelExit::Code(0), world.at());
        world.engine.pty_closed(world.at());
        world.pump();
        assert_eq!(world.started(run), started);
        assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
        if started {
            assert_eq!(world.run_lines(run), ["partial", "last"]);
        }
        let finished_at =
            world.events.iter().position(|e| matches!(e, HostEvent::RunFinished { .. }));
        let exited_at =
            world.events.iter().position(|e| matches!(e, HostEvent::KernelExited { .. }));
        assert!(finished_at < exited_at && exited_at == Some(world.events.len() - 1));
        assert!(world.engine.is_done());
    }
}

/// Spec §3.6, host.md: one run at a time, only once the kernel is ready; a repetition of the
/// run handed over last is ignored, also after it ended (no hidden replay).
#[test]
fn submit_run_is_for_a_ready_kernel_one_run_at_a_time_and_never_twice() {
    let mut world = full_world();
    world.launch(KernelLevel::Full);
    assert!(
        world.try_send(&HostCommand::SubmitRun { run: RunId::new(), text: "x".into() }).is_err()
    );
    let mut world = full_world();
    world.start();
    let (run, token) = world.submit("one");
    let sent = world.channel.len();
    world.send(&HostCommand::SubmitRun { run, text: "one".into() });
    assert_eq!(world.channel.len(), sent, "a repetition is not sent again");
    let other = HostCommand::SubmitRun { run: RunId::new(), text: "two".into() };
    assert!(world.try_send(&other).is_err(), "another run while one is in progress");
    assert_eq!(world.engine.status().run, Some(run));
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
    assert_eq!(world.engine.status().run, None);
    world.send(&HostCommand::SubmitRun { run, text: "one".into() });
    assert_eq!(world.channel.len(), sent, "nor after it ended");
    // A text the channel cannot carry never starts.
    let nul = RunId::new();
    world.send(&HostCommand::SubmitRun { run: nul, text: "a\0b".into() });
    assert_eq!(world.finished(nul).map(|f| f.0), Some(RunStatus::Interrupted));
    assert!(!world.started(nul));
}

/// A ready kernel that answers `complete`.
fn completing_world() -> World {
    let mut world = full_world();
    world.launch(KernelLevel::Full);
    let token = world.init();
    world.pty(&Marker::Hello { token }.encode());
    let mut completing = hello(Some(1));
    if let ShellMessage::Hello { capabilities, .. } = &mut completing {
        *capabilities = vec!["complete".into(), "add-history".into()];
    }
    world.line(&completing);
    world.line(&ShellMessage::Ready { cwd: absolute("home") });
    assert_eq!(world.engine.level(), Some(KernelLevel::Full));
    world
}

const WARM_UP_IDLE_MS: u64 = full::WARM_UP_IDLE.as_millis() as u64;
const COMPLETION_WAIT_MS: u64 = full::COMPLETION_WAIT.as_millis() as u64;

/// Host 1.1, spec §4.8: a question goes to an idle kernel as K-0 `complete` with a request
/// number of the host's, and the answer goes back with the daemon's `req`: the kernel's items,
/// each replacing the text it said, without empty items or items with control characters; an
/// answer whose replaced text does not end the question has no items. While the kernel works,
/// a second question is answered `busy` at once.
#[test]
fn a_question_goes_to_an_idle_kernel_and_its_answer_back_under_the_daemons_req() {
    let mut world = completing_world();
    world.ask(7, "ls; Get-Chi");
    let (req, before) = world.asked().expect("a K-0 complete");
    assert_eq!(before, "ls; Get-Chi");
    world.ask(8, "x");
    assert_eq!(world.answers, [CompletionReply::busy(8)]);
    world.line(&ShellMessage::Completions {
        req,
        replaced: "Get-Chi".into(),
        items: vec!["Get-ChildItem".into(), String::new(), "Get-\u{7}Bell".into(), "Get-Ch".into()],
    });
    let answer = &world.answers[1];
    assert_eq!(answer.req, 7);
    assert_eq!(answer.completions.kernel, KernelCompletion::Answered);
    let texts: Vec<&str> = answer.completions.items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(texts, ["Get-ChildItem", "Get-Ch"]);
    let item = &answer.completions.items[0];
    assert_eq!(
        (item.replace_before, item.replace_after, item.source),
        (7, 0, CompletionSource::Kernel)
    );
    assert_eq!(
        item.apply(&CompletionRequest { before: "ls; Get-Chi".into(), after: String::new() }),
        Some(("ls; Get-ChildItem".to_owned(), 17))
    );
    // A `replaced` that does not end the question: answered, without items.
    world.ask(9, "abc");
    let (req, _) = world.asked().unwrap();
    world.line(&ShellMessage::Completions { req, replaced: "zz".into(), items: vec!["x".into()] });
    let answer = world.answers.last().unwrap();
    assert_eq!((answer.req, answer.completions.kernel), (9, KernelCompletion::Answered));
    assert!(answer.completions.items.is_empty());
}

/// Host 1.1, spec §4.2, §4.8: questions are answered at once `unavailable` by a session without
/// a kernel that completes (none launched, a kernel without `complete`, Raw level after a
/// fallback), and `busy` while the kernel starts, while a run is handed over (started or not),
/// and after a run until the kernel's `ready`.
#[test]
fn busy_and_unavailable_are_answered_at_once() {
    let mut world = full_world();
    world.ask(1, "a");
    assert_eq!(world.answers, [CompletionReply::unavailable(1)], "nothing launched");
    world.launch(KernelLevel::Full);
    world.ask(2, "a");
    assert_eq!(world.answers.last(), Some(&CompletionReply::busy(2)), "starting");

    let mut world = full_world();
    world.start();
    world.ask(3, "a");
    assert_eq!(world.answers, [CompletionReply::unavailable(3)], "no complete capability");

    let mut world = completing_world();
    let (run, token) = world.submit("sleep 1");
    world.ask(4, "a");
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    world.ask(5, "a");
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
    world.ask(6, "a");
    let busy: Vec<_> = (4..=6).map(CompletionReply::busy).collect();
    assert_eq!(world.answers, busy, "handed, started, ended without ready");
    assert!(world.asked().is_none());
    world.line(&ShellMessage::Ready { cwd: absolute("x") });
    world.ask(7, "a");
    assert_eq!(world.asked().map(|(_, before)| before).as_deref(), Some("a"));

    let mut world = full_world();
    world.engine.set_hello_timeout(Duration::from_secs(1));
    world.launch(KernelLevel::Full);
    world.tick(0);
    world.tick(1_100);
    assert_eq!(world.engine.level(), Some(KernelLevel::Raw));
    world.ask(8, "a");
    assert_eq!(world.answers, [CompletionReply::unavailable(8)], "Raw level");
}

/// Spec §4.8, K.md "Cold start": a kernel that answers `complete` gets one throw-away request
/// once it has been idle for a while with no run handed over (a run submitted at once does not
/// wait behind it); its answer goes nowhere. A run submitted while the kernel works on it is
/// handed over but its `run` line waits in the host until the kernel has answered (host.md
/// "Completion"). A kernel without `complete` gets none.
#[test]
fn an_idle_kernel_that_completes_is_warmed_once() {
    let mut world = completing_world();
    world.tick(0);
    world.tick(WARM_UP_IDLE_MS - 100);
    let run = world.run("echo first", b"first\r\n", Some(0), &absolute("x"));
    assert!(world.finished(run).is_some());
    world.tick(500);
    assert!(world.asked().is_none(), "no warm-up before the kernel's ready");
    world.line(&ShellMessage::Ready { cwd: absolute("x") });
    world.tick(WARM_UP_IDLE_MS - 1);
    assert!(world.asked().is_none(), "not idle long enough");
    world.tick(1);
    let (req, before) = world.asked().expect("the warm-up");
    assert_eq!(before, full::WARM_UP);
    // A run submitted now is handed over but waits in the host for the kernel's answer.
    let run = RunId::new();
    let sent = world.channel.len();
    world.send(&HostCommand::SubmitRun { run, text: "echo second".into() });
    assert_eq!(world.channel.len(), sent, "held");
    assert_eq!(world.engine.status().run, Some(run));
    world.line(&ShellMessage::Completions {
        req,
        replaced: full::WARM_UP.into(),
        items: vec!["Get-ChildItem".into()],
    });
    assert!(world.answers.is_empty(), "the warm-up's answer goes nowhere");
    let Ok(HostMessage::Run { run_id, token, .. }) =
        HostMessage::decode(world.channel.last().unwrap())
    else {
        panic!("the run goes out after the answer: {:?}", world.channel)
    };
    assert_eq!(run_id, run);
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
    world.line(&ShellMessage::Ready { cwd: absolute("x") });
    world.tick(10 * WARM_UP_IDLE_MS);
    let warm_ups = world.channel.iter().filter(|line| line.starts_with("complete ")).count();
    assert_eq!(warm_ups, 1, "once");
    // A kernel without `complete` is not asked.
    let mut world = full_world();
    world.start();
    world.tick(10 * WARM_UP_IDLE_MS);
    assert!(world.asked().is_none());
}

/// Host 1.1, spec §4.8: a question waits for the kernel at most as long as a daemon's longest
/// deadline; then it is answered `busy`, the kernel's late answer is dropped, and the kernel
/// counts as busy until it has answered. An answer to a question of an earlier connection is
/// dropped too.
#[test]
fn a_late_answer_is_dropped_and_the_kernel_is_busy_until_it_answers() {
    let mut world = completing_world();
    // The warm-up first, out of the way.
    world.tick(WARM_UP_IDLE_MS);
    let (warm_up, _) = world.asked().expect("the warm-up");
    world.line(&ShellMessage::Completions { req: warm_up, replaced: String::new(), items: vec![] });
    world.ask(1, "slow");
    let (req, _) = world.asked().unwrap();
    world.tick(COMPLETION_WAIT_MS - 1);
    assert!(world.answers.is_empty());
    world.tick(1);
    assert_eq!(world.answers, [CompletionReply::busy(1)]);
    world.ask(2, "next");
    assert_eq!(world.answers.last(), Some(&CompletionReply::busy(2)), "the kernel still works");
    world.line(&ShellMessage::Completions {
        req,
        replaced: "slow".into(),
        items: vec!["x".into()],
    });
    assert_eq!(world.answers.len(), 2, "the late answer is dropped");
    world.ask(3, "next");
    let (req, before) = world.asked().unwrap();
    assert_eq!(before, "next");
    // The daemon reconnects before the kernel answers.
    world.engine.disconnected();
    world.connect();
    world.line(&ShellMessage::Completions {
        req,
        replaced: "next".into(),
        items: vec!["y".into()],
    });
    assert_eq!(world.answers.len(), 2, "no answer on the new connection");
    world.ask(4, "again");
    assert_eq!(world.asked().map(|(_, before)| before).as_deref(), Some("again"));
}

/// Host 1.1, host.md "Completion": a run submitted while the kernel completes is handed over
/// but held in the host; an interrupt for it is the way out of a completion that does not end:
/// Ctrl-C goes to the kernel, and the run is withdrawn (`run_finished` `Interrupted`, no
/// `run_started`, its line never sent). The completion then ends with the kernel's answer, or
/// with its `ready` when it abandoned it (bash; the question is answered `busy`); the kernel is
/// idle again and takes the next question and run.
#[test]
fn an_interrupt_withdraws_a_run_held_behind_a_completion() {
    for abandoned in [true, false] {
        let mut world = completing_world();
        world.ask(1, "stuck");
        let (req, _) = world.asked().unwrap();
        let run = RunId::new();
        world.send(&HostCommand::SubmitRun { run, text: "echo after".into() });
        world.input(run, InputEvent::Text("typed".into()));
        world.send(&HostCommand::Interrupt(run));
        assert_eq!(world.interrupts, 1, "Ctrl-C for the completion");
        assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
        assert!(!world.started(run));
        assert_eq!(world.engine.status().run, None);
        if abandoned {
            world.line(&ShellMessage::Ready { cwd: absolute("home") });
            assert_eq!(world.answers, [CompletionReply::busy(1)]);
        } else {
            world.line(&ShellMessage::Completions {
                req,
                replaced: String::new(),
                items: Vec::new(),
            });
            assert_eq!(world.answers.len(), 1);
            assert_eq!(world.answers[0].completions.kernel, KernelCompletion::Answered);
        }
        let runs = world.channel.iter().filter(|line| line.starts_with("run ")).count();
        assert_eq!(runs, 0, "the withdrawn run never goes to the kernel");
        assert!(world.written.is_empty(), "nothing typed for it");
        world.ask(2, "free");
        assert_eq!(world.asked().map(|(_, before)| before).as_deref(), Some("free"), "{abandoned}");
        let (req, _) = world.asked().unwrap();
        world.line(&ShellMessage::Completions { req, replaced: String::new(), items: Vec::new() });
        world.run("echo next", b"next\r\n", Some(0), &absolute("x"));
    }
}

/// The kernel channel ends (K-0) or the kernel exits while a question is outstanding: it is
/// answered `unavailable`; a run handed over and not started never starts and ends
/// `Interrupted`.
#[test]
fn a_question_outstanding_when_the_channel_ends_or_the_kernel_exits_is_unavailable() {
    let mut world = completing_world();
    world.ask(1, "a");
    let run = RunId::new();
    world.send(&HostCommand::SubmitRun { run, text: "echo never".into() });
    world.engine.channel_closed();
    world.pump();
    assert_eq!(world.answers, [CompletionReply::unavailable(1)]);
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
    assert!(!world.started(run));
    world.ask(2, "a");
    assert_eq!(world.answers.last(), Some(&CompletionReply::unavailable(2)));

    let mut world = completing_world();
    world.ask(1, "a");
    world.engine.kernel_exited(KernelExit::Code(0), world.at());
    world.engine.pty_closed(world.at());
    world.pump();
    assert_eq!(world.answers, [CompletionReply::unavailable(1)]);
    world.ask(2, "a");
    assert_eq!(world.answers.last(), Some(&CompletionReply::unavailable(2)));
}

/// Spec §5.3 "cleared here": a clear of the display or the scrollback is a marker line at its
/// position, once for consecutive clears; at a run's start it says rows were erased before they
/// became output; before the first line of a background burst it marks nothing.
#[test]
fn clears_are_marker_lines_in_the_stream() {
    let mut world = full_world();
    world.start();
    let lines: Vec<u8> = (0..30).flat_map(|n| format!("l{n}\r\n").into_bytes()).collect();
    let mut output = b"gone\r\n\x1b[2J\x1b[H".to_vec();
    output.extend(&lines);
    output.extend(b"\x1b[2J\x1b[3J\x1b[Hkept");
    let run = world.run("ls; clear", &output, Some(0), &absolute("x"));
    let got = world.run_lines(run);
    assert_eq!(got.first().map(String::as_str), Some(CLEARED), "{got:?}");
    assert_eq!(got.iter().filter(|line| *line == CLEARED).count(), 2, "{got:?}");
    assert_eq!(got.last().map(String::as_str), Some("kept"));
    let scrolled = got.iter().position(|line| line == "l0").expect("rows that scrolled off");
    assert_eq!(scrolled, 1, "{got:?}");
    assert!(!got.contains(&"gone".to_owned()), "erased before it became output");
    // Background: a clear before the burst's first line marks nothing.
    let mut background = b"\x1b[2J\x1b[H".to_vec();
    background.extend((0..30).flat_map(|n| format!("b{n}\r\n").into_bytes()));
    background.extend(b"\x1b[2J");
    world.pty(&background);
    world.tick(BACKGROUND_GAP.as_millis() as u64 + 1);
    let burst = world.lines.get(&OutputStream::Background(1)).cloned().unwrap_or_default();
    assert_eq!(burst.first().map(String::as_str), Some("b0"), "{burst:?}");
    assert_eq!(burst.last().map(String::as_str), Some(CLEARED), "{burst:?}");
}

/// Spec §4.2, host.md "Fallback to Raw level": a kernel that is not ready within the hello
/// timeout falls back to Raw level by itself: the host closes the channel and sends
/// `kernel_hello` Raw, then `run_started` for the launch's fallback run, which starts with the
/// screen as it is (what the shell waits for), takes input, and is what `status` names. A
/// hello that comes later is no boundary; `submit_run` is refused (a repetition of the fallback
/// run is ignored). Without a fallback run the kernel never falls back.
#[test]
fn no_hello_in_time_falls_back_to_raw_level_as_the_fallback_run() {
    let mut world = full_world();
    world.engine.set_hello_timeout(Duration::from_secs(5));
    world.launch(KernelLevel::Full);
    let token = world.init();
    world.pty(b"Do you want to run software from this untrusted publisher? [R] ");
    world.tick(4_900);
    assert!(world.hellos().is_empty() && !world.closed);
    world.tick(200);
    assert!(world.closed, "the channel is closed");
    assert_eq!(world.hellos(), [(KernelLevel::Raw, path(&absolute("start")))]);
    assert_eq!(world.engine.level(), Some(KernelLevel::Raw));
    let run = world.fallback;
    let hello_at = world.events.iter().position(|e| matches!(e, HostEvent::KernelHello { .. }));
    let started_at = world.events.iter().position(
        |e| matches!(e, HostEvent::RunStarted { run: r, type_ahead_discarded: 0, .. } if *r == run),
    );
    assert_eq!(started_at, hello_at.map(|at| at + 1), "run_started right after kernel_hello");
    assert_eq!(world.engine.status().run, Some(run));
    world.send(&HostCommand::SubmitRun { run, text: String::new() });
    assert!(
        world.try_send(&HostCommand::SubmitRun { run: RunId::new(), text: "dir".into() }).is_err()
    );
    world.send(&HostCommand::WatchScreen { run, watch: true });
    world.tick(10);
    let screen = world.screens.first().expect("a screen");
    assert!(screen.reset);
    assert!(screen.rows.iter().any(|(_, row)| row.text.text().contains("untrusted publisher")));
    world.input(run, InputEvent::Text("R".into()));
    assert_eq!(world.written, b"R");
    // The kernel starts after all: its hello is no boundary; the run goes on.
    world.pty(&Marker::Hello { token }.encode());
    world.pty(b"PS> \r\n");
    world.line(&hello(Some(1)));
    assert_eq!(world.hellos().len(), 1);
    assert!(world.finished(run).is_none());
    assert!(
        world.try_send(&HostCommand::SubmitRun { run: RunId::new(), text: "x".into() }).is_err()
    );
    world.engine.kernel_exited(KernelExit::Code(0), world.at());
    world.engine.pty_closed(world.at());
    world.pump();
    assert!(world.run_lines(run).iter().any(|line| line.contains("untrusted publisher")));
    assert!(world.finished(run).is_none(), "the fallback run ends with the kernel");
    assert!(world.engine.is_done());

    // A launch without a fallback run (a 1.0 daemon) has nothing to fall back to: no wait ends,
    // the channel stays open, and a slow kernel still comes up at Full level; the output until
    // then is start-up output.
    let mut world = full_world();
    world.engine.set_hello_timeout(Duration::from_secs(1));
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: absolute("pwsh"),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let size = TerminalSize::new(80, 24).unwrap();
    world.send(&HostCommand::Launch { launch, size, raw_run: None });
    world.tick(0);
    world.tick(60_000);
    assert!(!world.closed, "the channel stays open");
    assert!(world.hellos().is_empty());
    assert_eq!(world.engine.level(), None);
    assert!(
        world.engine.next_deadline().is_none_or(|due| due > Duration::from_millis(world.now)),
        "no wait is due, so the driver sleeps"
    );
    world.pty(b"still startup\r\n");
    let token = world.init();
    world.pty(&Marker::Hello { token }.encode());
    world.line(&hello(Some(1)));
    world.line(&ShellMessage::Ready { cwd: absolute("home") });
    assert_eq!(world.hellos(), [(KernelLevel::Full, path(&absolute("home")))]);
    assert_eq!(world.lines[&OutputStream::Startup], ["still startup"]);
}

/// Spec §4.2: the wait for the hello counts only while the engine takes output, so a hello
/// that waits in the terminal while no daemon takes the start-up output is not given up.
#[test]
fn the_hello_timeout_counts_only_while_output_is_taken() {
    let mut world = full_world();
    world.engine.set_hello_timeout(Duration::from_secs(5));
    world.launch(KernelLevel::Full);
    // The wait starts at the driver's first tick after the start.
    world.tick(0);
    world.tick(1_000);
    // The daemon goes away; start-up output fills the screen and waits for it.
    world.engine.disconnected();
    let lines: Vec<u8> = (0..40).flat_map(|n| format!("startup {n}\r\n").into_bytes()).collect();
    assert_eq!(world.engine.pty_output(&lines, world.at()), lines.len());
    world.tick(0);
    assert!(!world.engine.wants_pty_output());
    world.tick(60_000);
    assert!(world.hellos().is_empty() && !world.closed, "not given up while blocked");
    world.connect();
    world.tick(0);
    world.tick(3_900);
    assert!(world.hellos().is_empty(), "1 s before and 3.9 s after: 0.1 s left");
    world.tick(200);
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Raw));
}

/// Spec §4.2: a Full-level launch the driver could start only without its channel (no plan for
/// the program), or a kernel that does not speak K-0, runs at Raw level.
#[test]
fn a_kernel_without_its_channel_or_with_another_protocol_runs_at_raw_level() {
    let mut world = World::new(Driver { channel: false, rebind: false, prompt: None });
    world.launch(KernelLevel::Full);
    assert_eq!(world.hellos(), [(KernelLevel::Raw, path(&absolute("start")))]);
    let mut world = full_world();
    world.launch(KernelLevel::Full);
    let token = world.init();
    world.pty(&Marker::Hello { token }.encode());
    let mut other = hello(Some(1));
    if let ShellMessage::Hello { protocol, .. } = &mut other {
        *protocol = "k9".into();
    }
    world.line(&other);
    assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Raw));
    assert!(world.closed);
}

/// K-0 `rebind` (Windows): only after the hello marker and `hello` (with the kernel's process
/// id) and `ready` is the second channel asked for; `rebind` goes out, nothing else until
/// `rebound`; then the kernel is ready and the host writes to the new channel. A rebind that
/// fails, or a kernel that names no process, falls back to Raw level.
#[test]
fn windows_kernels_move_to_a_second_channel_before_they_take_runs() {
    let mut world = World::new(Driver { channel: true, rebind: true, prompt: None });
    world.launch(KernelLevel::Full);
    let token = world.init();
    world.line(&hello(Some(77)));
    world.line(&ShellMessage::Ready { cwd: absolute("home") });
    assert!(world.rebinds.is_empty(), "not before the hello marker");
    world.pty(&Marker::Hello { token }.encode());
    assert_eq!(world.rebinds, [77]);
    assert!(world.hellos().is_empty());
    world.engine.rebind_ready("11".into(), "12".into());
    world.pump();
    assert_eq!(world.channel.last().map(String::as_str), Some("rebind 11 12\n"));
    assert!(
        world.try_send(&HostCommand::SubmitRun { run: RunId::new(), text: "x".into() }).is_err()
    );
    world.line(&ShellMessage::Rebound);
    assert!(world.switched);
    assert_eq!(world.hellos(), [(KernelLevel::Full, path(&absolute("home")))]);
    world.submit("echo after rebind");

    for case in ["fails", "no pid", "times out"] {
        let mut world = World::new(Driver { channel: true, rebind: true, prompt: None });
        world.launch(KernelLevel::Full);
        let token = world.init();
        world.pty(&Marker::Hello { token }.encode());
        world.line(&hello((case != "no pid").then_some(5)));
        world.line(&ShellMessage::Ready { cwd: absolute("home") });
        match case {
            "fails" => {
                world.engine.rebind_failed();
                world.pump();
            }
            "times out" => {
                world.engine.rebind_ready("1".into(), "2".into());
                world.tick(0);
                world.tick(full::REBIND_TIMEOUT.as_millis() as u64 + 1);
            }
            _ => {}
        }
        assert_eq!(world.hellos().first().map(|h| h.0), Some(KernelLevel::Raw), "{case}");
        assert!(world.closed, "{case}");
    }
}

/// Spec §5.6, host.md "Program-controlled text": a title (OSC 0/2) and a reported directory
/// (OSC 9;9, OSC 7) reach the live run's screen updates, sanitized and validated, and belong to
/// that run only.
#[test]
fn titles_and_directories_reach_the_live_screen_of_their_run() {
    let mut world = full_world();
    world.start();
    let (run, token) = world.submit("vim");
    world.send(&HostCommand::WatchScreen { run, watch: true });
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    world.tick(10);
    let dir = absolute("project");
    let long = "t".repeat(1500);
    world
        .pty(format!("\x1b]2;{long}\x07\x1b]9;9;\"{dir}\"\x1b\\\x1b[?1049hfull screen").as_bytes());
    world.tick(10);
    let last = world.screens.last().expect("a screen");
    let title = world.screens.iter().rev().find_map(|s| s.title.clone()).expect("a title");
    assert_eq!(title.chars().count(), console_domain::limits::MAX_TITLE_CHARS);
    assert!(world.screens.iter().any(|s| s.cwd == path(&dir)), "{:?}", world.screens);
    assert!(last.alternate);
    // Only the title changes: an update with no rows carries it.
    let before = world.screens.len();
    world.pty(b"\x1b]0;second\x07");
    world.tick(10);
    assert_eq!(world.screens.len(), before + 1);
    assert_eq!(world.screens.last().and_then(|s| s.title.clone()).as_deref(), Some("second"));
    // An invalid directory is dropped.
    world.pty(b"\x1b]7;file://host/relative%0Apath\x07");
    world.tick(10);
    assert_eq!(world.screens.len(), before + 1);
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
    assert_eq!(world.finished(run).map(|f| f.2), Some(true), "the run used the alternate screen");
    // Outside a run, nothing is shown.
    let screens = world.screens.len();
    world.pty(b"\x1b]2;background\x07");
    world.tick(10);
    assert_eq!(world.screens.len(), screens);
}

/// What the fake kernel does next in the property test.
#[derive(Debug, Clone)]
enum Event {
    /// Background output: lines.
    Background(usize),
    /// Silence longer than the burst gap.
    Gap,
    /// A run.
    Run {
        lines: usize,
        /// The shell shows the command line first, then writes the output marker.
        display: bool,
        /// Markers with a wrong token between the lines.
        forged: bool,
        exit: Option<i32>,
        /// After how many reads of the terminal `finished` reaches the host (at the latest when
        /// the engine waits for it): before the start marker is read, between the markers, or
        /// after the end marker.
        finished_after: usize,
        /// Background bytes written since the last run stay unread until the run is submitted,
        /// so one read can hold them and the run's start marker; otherwise the host reads them
        /// (and the last run's end marker with them) first.
        joined: bool,
    },
}

fn event() -> impl Strategy<Value = Event> {
    let run = (
        0usize..40,
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(0i32..3),
        0usize..8,
        any::<bool>(),
    );
    prop_oneof![
        3 => (1usize..6).prop_map(Event::Background),
        1 => Just(Event::Gap),
        4 => run.prop_map(|(lines, display, forged, exit, finished_after, joined)| Event::Run {
            lines, display, forged, exit, finished_after, joined
        }),
    ]
}

/// The fake kernel's writes that the host has not read yet: all its terminal bytes since the
/// last read, one stream however they were written, and its last `finished`.
#[derive(Default)]
struct Unread {
    tty: Vec<u8>,
    /// Where the bytes of the last run end (after its end marker).
    run_end: usize,
    /// The last run's `finished`, and after how many reads it arrives.
    finished: Option<(ShellMessage, usize)>,
}

impl Unread {
    /// The host reads the first `len` bytes, in pieces whose sizes come from `cuts`; `finished`
    /// arrives after its number of reads, when the engine stops taking output to wait for it,
    /// or at the end.
    fn read(&mut self, world: &mut World, len: usize, cuts: &mut impl Iterator<Item = usize>) {
        let bytes: Vec<u8> = self.tty.drain(..len).collect();
        self.run_end = self.run_end.saturating_sub(len);
        let mut rest = &bytes[..];
        let mut reads = 0;
        loop {
            let waits = !rest.is_empty() && !world.engine.wants_pty_output();
            let due = |after: usize| reads >= after || waits || rest.is_empty();
            if let Some((finished, _)) = self.finished.take_if(|(_, after)| due(*after)) {
                world.line(&finished);
            }
            if rest.is_empty() {
                return;
            }
            let size = cuts.next().unwrap_or(rest.len()).clamp(1, rest.len());
            world.pty(&rest[..size]);
            rest = &rest[size..];
            reads += 1;
        }
    }

    fn read_all(&mut self, world: &mut World, cuts: &mut impl Iterator<Item = usize>) {
        let len = self.tty.len();
        self.read(world, len, cuts);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 160, ..ProptestConfig::default() })]

    /// Spec §4.5 rule 1, §5.2: whatever the interleaving of start-up output, background bursts,
    /// silences, runs (with a shell's display of the command, forged markers, `finished` at any
    /// point of the run's bytes), and wherever the reads split the terminal's bytes (markers
    /// included; background bytes and a start marker, or an end marker and the bytes after it,
    /// in one read), every line lands in exactly one stream, in order: start-up output, the run
    /// it was written in, or the background burst it belongs to.
    #[test]
    fn every_line_is_attributed_to_exactly_one_stream_in_order(
        startup in 0usize..30,
        events in proptest::collection::vec(event(), 1..25),
        cuts in proptest::collection::vec(1usize..200, 0..400),
    ) {
        let mut cuts = cuts.into_iter().cycle();
        let mut world = full_world();
        world.launch(KernelLevel::Full);
        let token = world.init();
        let mut tty: Vec<u8> = (0..startup).flat_map(|n| format!("s-{n}\r\n").into_bytes()).collect();
        tty.extend(Marker::Hello { token }.encode());
        let mut unread = Unread { tty, ..Unread::default() };
        unread.read_all(&mut world, &mut cuts);
        world.line(&hello(Some(1)));
        world.line(&ShellMessage::Ready { cwd: absolute("home") });

        let mut bursts: Vec<Vec<String>> = Vec::new();
        let mut open = false;
        let mut runs: Vec<(RunId, Vec<String>, Option<i32>)> = Vec::new();
        let mut background = 0usize;
        for (index, event) in events.into_iter().enumerate() {
            match event {
                Event::Background(count) => {
                    let lines: Vec<String> =
                        (0..count).map(|n| { background += 1; format!("b-{index}-{n}") }).collect();
                    unread.tty.extend(lines.iter().flat_map(|l| format!("{l}\r\n").into_bytes()));
                    if !open {
                        bursts.push(Vec::new());
                        open = true;
                    }
                    bursts.last_mut().unwrap().extend(lines);
                }
                Event::Gap => {
                    unread.read_all(&mut world, &mut cuts);
                    world.tick(BACKGROUND_GAP.as_millis() as u64 + 1);
                    open = false;
                }
                Event::Run { lines, display, forged, exit, finished_after, joined } => {
                    // The daemon submits once the last run has finished.
                    let len = if joined { unread.run_end } else { unread.tty.len() };
                    unread.read(&mut world, len, &mut cuts);
                    let (run, token) = world.submit(&format!("run {index}"));
                    // The run's start ends the burst before it, read or not.
                    open = false;
                    let output: Vec<String> = (0..lines).map(|n| format!("r-{index}-{n}")).collect();
                    let mut bytes = Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode();
                    if display {
                        bytes.extend(format!("$ run {index}\r\n").into_bytes());
                        bytes.extend(Marker::Output { run_id: run, token: token.clone() }.encode());
                    }
                    for (n, line) in output.iter().enumerate() {
                        bytes.extend(format!("{line}\r\n").into_bytes());
                        if forged && n % 3 == 0 {
                            let wrong = Token::generate().unwrap();
                            bytes.extend(Marker::End { run_id: run, token: wrong.clone(), exit: Some(0) }.encode());
                            bytes.extend(Marker::Output { run_id: run, token: wrong.clone() }.encode());
                            bytes.extend(Marker::Start { run_id: run, token: wrong, discarded: 0 }.encode());
                        }
                    }
                    bytes.extend(Marker::End { run_id: run, token, exit }.encode());
                    unread.tty.extend(bytes);
                    unread.run_end = unread.tty.len();
                    let finished = ShellMessage::Finished { run_id: run, exit, cwd: absolute("x") };
                    unread.finished = Some((finished, finished_after));
                    runs.push((run, output, exit));
                }
            }
        }
        unread.read_all(&mut world, &mut cuts);
        world.tick(BACKGROUND_GAP.as_millis() as u64 + 1);

        let expected_startup: Vec<String> = (0..startup).map(|n| format!("s-{n}")).collect();
        prop_assert_eq!(world.lines.get(&OutputStream::Startup).cloned().unwrap_or_default(), expected_startup);
        for (run, output, exit) in &runs {
            prop_assert_eq!(&world.run_lines(*run), output);
            let status = exit.map_or(RunStatus::Unknown, RunStatus::from_exit_code);
            prop_assert_eq!(world.finished(*run).map(|f| f.0), Some(status));
            // Its start, its output, then its end.
            let at = |want: &dyn Fn(&HostEvent) -> bool| world.events.iter().position(want);
            let started = at(&|e| matches!(e, HostEvent::RunStarted { run: r, .. } if r == run));
            let ended = at(&|e| matches!(e, HostEvent::RunFinished { run: r, .. } if r == run));
            for (n, event) in world.events.iter().enumerate() {
                if matches!(event, HostEvent::Output { stream: OutputStream::Run(r), .. } if r == run) {
                    prop_assert!(started < Some(n) && Some(n) < ended);
                }
            }
        }
        for (n, burst) in bursts.iter().enumerate() {
            let number = n as u64 + 1;
            prop_assert_eq!(world.lines.get(&OutputStream::Background(number)), Some(burst));
        }
        let streams = 1 + runs.iter().filter(|(_, output, _)| !output.is_empty()).count() + bursts.len();
        let expected = streams - usize::from(startup == 0);
        prop_assert_eq!(world.lines.len(), expected, "no other stream: {:?}", world.lines.keys().collect::<Vec<_>>());
        prop_assert_eq!(world.lines.values().map(Vec::len).sum::<usize>(),
            startup + background + runs.iter().map(|(_, o, _)| o.len()).sum::<usize>());
    }
}

#[path = "engine_prompt_tests.rs"]
mod prompt_tests;

fn wsl_world(fallback: Option<console_domain::kernel::WslFallbackReason>) -> World {
    let mut world = full_world();
    world.env = ExecEnv::Wsl { distro: "Ubuntu".into() };
    let identity =
        console_domain::kernel::WslIdentity { user: "dev".into(), shell: "/usr/bin/zsh".into() };
    world.wsl = Some(WslKernel { identity: fallback.is_none().then_some(identity), fallback });
    world
}

/// Spec §6.10, §13.4, host 1.3: a WSL2 kernel's hello says how it runs, and the directories it
/// reports are paths of its distribution, not of the host.
#[test]
fn a_wsl_kernel_says_how_it_runs_and_reports_directories_of_its_distribution() {
    let mut world = wsl_world(None);
    world.launch(KernelLevel::Full);
    let token = world.init();
    world.pty(&Marker::Hello { token }.encode());
    world.line(&hello(Some(7)));
    world.line(&ShellMessage::Ready { cwd: "/home/dev".into() });
    let hello = world.events.iter().find_map(|event| match event {
        HostEvent::KernelHello { level, cwd, wsl } => Some((*level, cwd.clone(), wsl.clone())),
        _ => None,
    });
    let in_ubuntu = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/dev".into() };
    assert_eq!(hello, Some((KernelLevel::Full, Some(in_ubuntu), world.wsl.clone())));
    // OSC 7 of a program in the distribution is a path there too.
    let run = world.run("cd /tmp", b"\x1b]7;file://pc/tmp/x%20y\x07", Some(0), "/tmp");
    let (_, cwd, _) = world.finished(run).expect("finished");
    assert_eq!(cwd, Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/tmp".into() }));
}

/// Host.md "Paths and links (1.3)": a WSL2 kernel that runs through its agent hands path and
/// link questions to the driver, whose answer goes out once, on the connection that asked; in
/// fallback mode the session answers UNAVAILABLE at once.
#[test]
fn a_wsl_kernel_answers_path_questions_through_its_agent_on_the_connection_that_asked() {
    use console_protocol::host::{PathAnswer, PathQuery, Resolution};
    let ask = |world: &mut World, req: u64| {
        let query = PathQuery {
            req,
            path: EnvPath::Host(absolute("file.txt").into()),
            to: ExecEnv::Wsl { distro: "Ubuntu".into() },
        };
        let body = pb::daemon_message::Body::TranslatePath((&query).try_into().unwrap());
        world.engine.receive(message(body), 0, world.at()).unwrap();
        world.settle();
    };
    let mut world = wsl_world(None);
    world.start();
    ask(&mut world, 5);
    let Some(Action::Translate { epoch, query }) = world.questions.pop() else {
        panic!("the question went to the driver: {:?}", world.questions)
    };
    assert_eq!(query.req, 5);
    assert!(world.path_answers.is_empty(), "nothing answered before the agent did");
    let found = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c/file.txt".into() };
    world.engine.path_answered(epoch, PathAnswer { req: 5, resolution: Resolution::Found(found) });
    world.settle();
    let Some(HostBody::PathTranslated(answer)) = world.path_answers.pop() else {
        panic!("an answer")
    };
    let answer = PathAnswer::try_from(answer).unwrap();
    assert!(matches!(answer.resolution, Resolution::Found(_)) && answer.req == 5);
    // An answer for a connection that is gone is dropped.
    ask(&mut world, 6);
    let Some(Action::Translate { epoch, .. }) = world.questions.pop() else { panic!("asked") };
    world.connect();
    let late = PathAnswer { req: 6, resolution: Resolution::None };
    world.engine.path_answered(epoch, late);
    world.settle();
    assert!(world.path_answers.is_empty(), "the old connection's answer is dropped");

    // Fallback mode: no agent to ask.
    let mut fallback = wsl_world(Some(console_domain::kernel::WslFallbackReason::NotShipped));
    fallback.launch(KernelLevel::Full);
    ask(&mut fallback, 7);
    assert!(fallback.questions.is_empty());
    let Some(HostBody::PathTranslated(answer)) = fallback.path_answers.pop() else {
        panic!("answered at once")
    };
    assert_eq!(PathAnswer::try_from(answer).unwrap().resolution, Resolution::Unavailable);
}

/// Spec §6.6 `Lost`: a WSL2 kernel whose agent went away is lost, and its run in progress ends
/// with it; the event says why.
#[test]
fn a_lost_wsl_kernel_ends_with_kernel_lost() {
    let mut world = wsl_world(None);
    world.start();
    let (run, token) = world.submit("sleep 100");
    world.pty(&Marker::Start { run_id: run, token, discarded: 0 }.encode());
    world.pty(b"working\r\n");
    world.engine.kernel_lost(console_domain::kernel::LostReason::WslStopped, world.at());
    world.engine.pty_closed(world.at());
    world.settle();
    assert!(matches!(
        world.events.last(),
        Some(HostEvent::KernelLost { reason: console_domain::kernel::LostReason::WslStopped, .. })
    ));
    assert!(!world.events.iter().any(|event| matches!(event, HostEvent::KernelExited { .. })));
    assert_eq!(world.run_lines(run), ["working"]);
}
