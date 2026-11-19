//! Full-level engine tests (spec §4.2–§4.5, §5.3, §5.6; K-0): a deterministic world of one
//! engine, a daemon that stores every reliable message, acknowledges it, and returns its credit
//! at once, and a fake kernel that writes terminal bytes (with markers) and channel lines.
//!
//! The daemon side is written out here rather than taken from `consoled::hosts::Link`, which
//! refuses a `kernel_hello` at Raw level (host protocol 1.0); the fallback of spec §4.2 sends
//! one.

use std::collections::HashMap;
use std::time::Duration;

use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::run::RunStatus;
use console_domain::screen::ScreenUpdate;
use console_domain::time::Timestamp;
use console_kernel::{HostMessage, Marker, ShellMessage, Token};
use console_protocol::Channel;
use console_protocol::common::convert::optional_path;
use console_protocol::host::{DAEMON_UNFLUSHED_BUDGET, HostCommand, HostEvent, OutputStream, pb};
use consoled::hosts::{DaemonIdentity, Link};
use proptest::prelude::*;

use super::*;

type Screen = console_terminal::DefaultScreen;

/// The release channel of the tests' host and daemon.
const CHANNEL: &str = "t-full";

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
    /// Lines the host wrote to the kernel channel.
    channel: Vec<String>,
    written: Vec<u8>,
    interrupts: usize,
    closed: bool,
    rebinds: Vec<u32>,
    switched: bool,
    input_seq: u64,
    /// The monotonic clock, in milliseconds.
    now: u64,
    wall: u64,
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
            channel: Vec::new(),
            written: Vec::new(),
            interrupts: 0,
            closed: false,
            rebinds: Vec::new(),
            switched: false,
            input_seq: 0,
            now: 1_000,
            wall: 1_700_000_000_000,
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
            env: ExecEnv::Host,
            program: absolute("pwsh"),
            args: Vec::new(),
            cwd: Some(EnvPath::Host(absolute("start").into())),
            env_overrides: Vec::new(),
            level,
        };
        let size = TerminalSize::new(80, 24).unwrap();
        self.send(&HostCommand::Launch { launch, size, raw_run: None });
    }

    fn pump(&mut self) {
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
                return;
            }
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Spawn { launch, .. } => {
                let channel = (launch.level == KernelLevel::Full && self.driver.channel)
                    .then_some(KernelChannel { rebind: self.driver.rebind });
                self.engine.spawned(self.at(), channel);
            }
            Action::Write { bytes, credit } => {
                self.written.extend_from_slice(&bytes);
                if let Some(credit) = credit {
                    self.engine.written(credit);
                }
            }
            Action::Interrupt => self.interrupts += 1,
            Action::Channel(line) => self.channel.push(String::from_utf8(line).unwrap()),
            Action::Rebind { pid } => self.rebinds.push(pid),
            Action::SwitchChannel => self.switched = true,
            Action::CloseChannel => self.closed = true,
            Action::Resize(_) | Action::Terminate | Action::Kill => {}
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
            let event = match body {
                HostBody::KernelHello(hello)
                    if hello.level == common_pb::KernelLevel::Raw as i32 =>
                {
                    HostEvent::KernelHello {
                        level: KernelLevel::Raw,
                        cwd: optional_path(hello.cwd).unwrap(),
                    }
                }
                body => HostEvent::try_from(body).expect("a valid event"),
            };
            if let HostEvent::Output { stream, first_line, lines, .. } = &event {
                let stored = self.lines.entry(*stream).or_default();
                assert_eq!(*first_line as usize, stored.len(), "consecutive indexes in {stream:?}");
                stored.extend(lines.iter().map(|line| line.text.text().to_owned()));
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
        }
    }

    /// Terminal output; the engine must take it.
    fn pty(&mut self, bytes: &[u8]) {
        assert!(self.engine.wants_pty_output(), "the engine takes no output now");
        assert_eq!(self.engine.pty_output(bytes, self.at()), bytes.len());
        // The driver ticks right after it fed bytes.
        self.engine.tick(Duration::from_millis(self.now));
        self.pump();
    }

    /// One kernel-channel line.
    fn line(&mut self, message: &ShellMessage) {
        let line = message.encode().unwrap();
        self.engine.channel_line(Ok(line.trim_end_matches('\n').as_bytes().to_vec()));
        self.pump();
    }

    fn tick(&mut self, ms: u64) {
        self.now += ms;
        self.wall += ms;
        self.engine.tick(Duration::from_millis(self.now));
        self.pump();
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
                HostEvent::KernelHello { level, cwd } => Some((*level, cwd.clone())),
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
    World::new(Driver { channel: true, rebind: false })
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

/// Spec §4.4 items 4 and 5, K-0: live input and an interrupt for a run that has not reached its
/// start marker wait for it (until then the kernel discards type-ahead and takes Ctrl-C as a
/// key); a run the host interrupted ends `Interrupted` whatever its exit status.
#[test]
fn input_and_an_interrupt_before_the_start_marker_wait_for_it() {
    let mut world = full_world();
    world.start();
    let (run, token) = world.submit("Read-Host");
    world.input(run, InputEvent::Text("typed".into()));
    world.send(&HostCommand::Interrupt(run));
    assert!(world.written.is_empty() && world.interrupts == 0, "nothing before the start marker");
    world.pty(&Marker::Start { run_id: run, token: token.clone(), discarded: 0 }.encode());
    assert_eq!(world.written, b"typed");
    assert_eq!(world.interrupts, 1);
    world.input(run, InputEvent::Text(" more".into()));
    assert_eq!(world.written, b"typed more");
    world.pty(&Marker::End { run_id: run, token, exit: Some(0) }.encode());
    world.line(&ShellMessage::Finished { run_id: run, exit: Some(0), cwd: absolute("x") });
    assert_eq!(world.finished(run).map(|f| f.0), Some(RunStatus::Interrupted));
    // Input for a run that has ended is dropped.
    world.input(run, InputEvent::Text("late".into()));
    assert_eq!(world.written, b"typed more");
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

/// Spec §4.8, K.md "Cold start": a kernel that answers `complete` gets one throw-away request
/// once it is ready; a run submitted while the kernel works on it is handed over (`status`
/// names it) but waits in the host until the answer comes; a kernel without `complete` gets
/// none.
#[test]
fn a_kernel_that_completes_is_warmed_once_and_a_run_waits_for_its_answer() {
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
    let Ok(HostMessage::Complete { req, before, after }) =
        HostMessage::decode(world.channel.last().unwrap())
    else {
        panic!("a warm-up completion: {:?}", world.channel)
    };
    assert_eq!((before.as_str(), after.as_str()), (full::WARM_UP, ""));
    let sent = world.channel.len();
    let run = RunId::new();
    world.send(&HostCommand::SubmitRun { run, text: "echo x".into() });
    assert_eq!(world.channel.len(), sent, "the run waits for the kernel's answer");
    assert_eq!(world.engine.status().run, Some(run));
    world.send(&HostCommand::Interrupt(run));
    world.line(&ShellMessage::Completions {
        req,
        replaced: full::WARM_UP.into(),
        items: vec!["Get-ChildItem".into()],
    });
    let Ok(HostMessage::Run { run_id, token, .. }) =
        HostMessage::decode(world.channel.last().unwrap())
    else {
        panic!("the run goes out: {:?}", world.channel)
    };
    assert_eq!(run_id, run);
    assert_eq!(world.interrupts, 0, "held until the start marker");
    world.pty(&Marker::Start { run_id: run, token, discarded: 0 }.encode());
    assert_eq!(world.interrupts, 1);
    // A kernel without `complete` is not asked.
    let mut world = full_world();
    world.start();
    assert!(!world.channel.iter().any(|line| line.starts_with("complete ")));
}

/// Spec §4.2: a kernel that is not ready within the hello timeout falls back to Raw level: the
/// host closes the channel, `kernel_hello` says Raw, the daemon names the one live run, which
/// starts with the screen as it is (what the shell waits for) and takes input. A hello that
/// comes later is no boundary.
#[test]
fn no_hello_in_time_falls_back_to_raw_level_with_the_screen_kept() {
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
    let run = RunId::new();
    world.send(&HostCommand::SubmitRun { run, text: String::new() });
    assert!(world.started(run));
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
    assert!(world.engine.is_done());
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
    let mut world = World::new(Driver { channel: false, rebind: false });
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
    let mut world = World::new(Driver { channel: true, rebind: true });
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
        let mut world = World::new(Driver { channel: true, rebind: true });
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
        /// `finished` reaches the host before the end marker.
        finished_first: bool,
    },
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        3 => (1usize..6).prop_map(Event::Background),
        1 => Just(Event::Gap),
        4 => (0usize..40, any::<bool>(), any::<bool>(), proptest::option::of(0i32..3), any::<bool>())
            .prop_map(|(lines, display, forged, exit, finished_first)| Event::Run {
                lines, display, forged, exit, finished_first
            }),
    ]
}

/// Feeds `bytes` in pieces whose sizes come from `cuts`.
fn feed(world: &mut World, bytes: &[u8], cuts: &mut impl Iterator<Item = usize>) {
    let mut rest = bytes;
    while !rest.is_empty() {
        let size = cuts.next().unwrap_or(rest.len()).clamp(1, rest.len());
        world.pty(&rest[..size]);
        rest = &rest[size..];
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// Spec §4.5 rule 1, §5.2: whatever the interleaving of start-up output, background bursts,
    /// silences, runs (with a shell's display of the command, forged markers, either order of
    /// end marker and `finished`), and wherever the reads split the stream (markers included),
    /// every line lands in exactly one stream, in order: start-up output, the run it was
    /// written in, or the background burst it belongs to.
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
        let mut bytes: Vec<u8> =
            (0..startup).flat_map(|n| format!("s-{n}\r\n").into_bytes()).collect();
        bytes.extend(Marker::Hello { token }.encode());
        feed(&mut world, &bytes, &mut cuts);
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
                    let text: Vec<u8> = lines.iter().flat_map(|l| format!("{l}\r\n").into_bytes()).collect();
                    feed(&mut world, &text, &mut cuts);
                    if !open {
                        bursts.push(Vec::new());
                        open = true;
                    }
                    bursts.last_mut().unwrap().extend(lines);
                }
                Event::Gap => {
                    world.tick(BACKGROUND_GAP.as_millis() as u64 + 1);
                    open = false;
                }
                Event::Run { lines, display, forged, exit, finished_first } => {
                    open = false;
                    let (run, token) = world.submit(&format!("run {index}"));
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
                    feed(&mut world, &bytes, &mut cuts);
                    let finished = ShellMessage::Finished { run_id: run, exit, cwd: absolute("x") };
                    if finished_first {
                        world.line(&finished);
                    }
                    feed(&mut world, &Marker::End { run_id: run, token, exit }.encode(), &mut cuts);
                    if !finished_first {
                        world.line(&finished);
                    }
                    runs.push((run, output, exit));
                }
            }
        }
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
