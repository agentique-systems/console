//! Engine tests: a deterministic world of one engine, one daemon [`Link`] at a time, and a fake
//! pseudoterminal. Messages travel through in-memory queues that a reconnect empties, so every
//! interleaving of feeds, deliveries, acknowledgements, credit returns, and reconnects can be
//! produced (spec §6.3, §6.5, §6.8, §10.2, §10.3).

use std::collections::{BTreeMap, VecDeque};

use console_domain::env::ExecEnv;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::time::Timestamp;
use console_protocol::Channel;
use console_protocol::host::{
    DAEMON_UNFLUSHED_BUDGET, HOST_INPUT_WINDOW, HOST_UNACKED_BUDGET, HostCommand, HostEvent,
    OutputStream, is_reliable, pb,
};
use proptest::prelude::*;
use prost::Message;

use super::*;
use consoled::hosts::{DaemonIdentity, FromHost, Link};

#[cfg(feature = "ghostty")]
type Screen = console_terminal::GhosttyScreen;
#[cfg(not(feature = "ghostty"))]
type Screen = console_terminal::DefaultScreen;

/// What the daemon's store holds: lines by index, the reliable messages it stored, and what it
/// acknowledged (spec §10.2). A daemon may resume from less than it stored; what it gets again
/// is applied idempotently (lines by index, run events by sequence number).
#[derive(Debug, Default)]
struct Store {
    lines: Vec<String>,
    stored_through: u64,
    acked: u64,
    started: Option<u64>,
    exit: Option<KernelExit>,
    failed: Option<FailureReason>,
}

struct World {
    session: KernelSessionId,
    run: RunId,
    engine: Engine<Screen>,
    link: Link,
    to_daemon: VecDeque<(pb::HostMessage, u64)>,
    to_host: VecDeque<pb::DaemonMessage>,
    store: Store,
    /// Credit of stored output not yet returned.
    unreturned: u64,
    now: u64,
    /// The host received `watch_screen` for the run on this connection.
    host_watching: bool,
    /// The next screen the host sends must be a reset.
    expect_reset: bool,
    screens: usize,
    /// Bytes written to the pseudoterminal for input.
    written: Vec<u8>,
    writes: VecDeque<WriteCredit>,
    pty: Vec<u8>,
    fed: usize,
    status: Option<HostStatus>,
}

fn identity() -> DaemonIdentity {
    DaemonIdentity::new("test-daemon", Channel::new("t-engine").unwrap())
}

fn size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols, rows).unwrap()
}

fn raw_launch() -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Host,
        program: "/kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Raw,
    }
}

fn message(body: pb::daemon_message::Body) -> pb::DaemonMessage {
    pb::DaemonMessage { body: Some(body) }
}

fn command(command: &HostCommand) -> pb::DaemonMessage {
    message(pb::daemon_message::Body::try_from(command).unwrap())
}

impl World {
    fn new(pty: Vec<u8>) -> Self {
        let session = KernelSessionId::new();
        Self {
            session,
            run: RunId::new(),
            engine: Engine::new(session, "test-host"),
            link: Link::new(identity(), Some(session)),
            to_daemon: VecDeque::new(),
            to_host: VecDeque::new(),
            store: Store::default(),
            unreturned: 0,
            now: 1_000,
            host_watching: false,
            expect_reset: false,
            screens: 0,
            written: Vec::new(),
            writes: VecDeque::new(),
            pty,
            fed: 0,
            status: None,
        }
    }

    fn at(&self) -> Timestamp {
        Timestamp(self.now)
    }

    /// A new daemon process connects: the old connection's messages in flight are gone.
    fn reconnect_without_resuming(&mut self) {
        self.to_daemon.clear();
        self.to_host.clear();
        self.engine.connected();
        self.link = Link::new(identity(), Some(self.session));
        self.host_watching = false;
        self.expect_reset = false;
        self.status = None;
        self.unreturned = 0;
        for _ in 0..10 {
            if self.status.is_some() {
                return;
            }
            self.pump_host();
            self.deliver_to_daemon(usize::MAX);
            self.deliver_to_host(usize::MAX);
        }
        assert!(self.status.is_some(), "no status after the handshake");
    }

    /// A new daemon connects and resumes from its store: from what it acknowledged, or from
    /// everything it stored.
    fn connect(&mut self, resume_from_acked: bool) {
        self.reconnect_without_resuming();
        let stored = if resume_from_acked { self.store.acked } else { self.store.stored_through };
        self.link.resume(stored).unwrap();
        self.store.acked = stored;
        self.store.stored_through = stored;
        self.pump_daemon();
    }

    fn launch(&mut self) {
        let launch = HostCommand::Launch {
            launch: raw_launch(),
            size: size(80, 24),
            raw_run: Some(self.run),
        };
        self.link.command(&launch).unwrap();
        self.pump_daemon();
    }

    fn watch(&mut self, watch: bool) {
        self.link.command(&HostCommand::WatchScreen { run: self.run, watch }).unwrap();
        self.pump_daemon();
    }

    fn pump_host(&mut self) {
        while let Some(message) = self.engine.poll_message() {
            if let Some(pb::host_message::Body::Screen(screen)) = &message.body {
                assert!(self.host_watching, "a screen was sent while not watched");
                if self.expect_reset {
                    assert!(screen.reset, "the first screen after watch_screen is a reset");
                    self.expect_reset = false;
                }
            }
            let len = message.encoded_len() as u64;
            self.to_daemon.push_back((message, len));
        }
    }

    fn pump_daemon(&mut self) {
        while let Some(message) = self.link.poll_message() {
            self.to_host.push_back(message);
        }
    }

    fn deliver_to_daemon(&mut self, count: usize) {
        for _ in 0..count {
            let Some((message, len)) = self.to_daemon.pop_front() else { break };
            match self.link.receive(message, len).expect("the host keeps the protocol") {
                None => {}
                Some(FromHost::Status(status)) => self.status = Some(status),
                Some(FromHost::Screen(_)) => self.screens += 1,
                Some(FromHost::InputCredit(_)) => {}
                Some(FromHost::Event { seq, event, credit }) => {
                    self.store_event(seq, event);
                    self.store.stored_through = seq;
                    self.unreturned += credit;
                }
            }
        }
        self.pump_daemon();
    }

    fn store_event(&mut self, seq: u64, event: HostEvent) {
        match event {
            HostEvent::Output { stream, first_line, lines, .. } => {
                assert_eq!(stream, OutputStream::Run(self.run));
                for (offset, line) in lines.into_iter().enumerate() {
                    let index = first_line as usize + offset;
                    let text = line.text.text().to_owned();
                    match index.cmp(&self.store.lines.len()) {
                        std::cmp::Ordering::Less => {
                            assert_eq!(self.store.lines[index], text, "a resent line changed");
                        }
                        std::cmp::Ordering::Equal => self.store.lines.push(text),
                        std::cmp::Ordering::Greater => panic!("line {index} after a gap"),
                    }
                }
            }
            HostEvent::RunStarted { run, .. } => {
                assert_eq!(run, self.run);
                let first = *self.store.started.get_or_insert(seq);
                assert_eq!(first, seq, "the run started twice");
            }
            HostEvent::KernelExited { exit, .. } => self.store.exit = Some(exit),
            HostEvent::SpawnFailed(reason) => self.store.failed = Some(reason),
            other => panic!("unexpected event {other:?}"),
        }
    }

    fn deliver_to_host(&mut self, count: usize) {
        for _ in 0..count {
            let Some(message) = self.to_host.pop_front() else { break };
            if let Some(pb::daemon_message::Body::WatchScreen(watch)) = &message.body {
                self.host_watching = watch.watch;
                self.expect_reset = watch.watch;
            }
            let len = message.encoded_len() as u64;
            self.engine.receive(message, len, self.at()).expect("the daemon keeps the protocol");
        }
        self.run_actions();
    }

    fn run_actions(&mut self) {
        while let Some(action) = self.engine.poll_action() {
            match action {
                Action::Spawn { .. } => self.engine.spawned(self.at()),
                Action::Write { bytes, credit } => {
                    self.written.extend_from_slice(&bytes);
                    if let Some(credit) = credit {
                        self.writes.push_back(credit);
                    }
                }
                Action::Resize(_) | Action::Interrupt | Action::Terminate | Action::Kill => {}
            }
        }
    }

    fn complete_writes(&mut self) {
        while let Some(credit) = self.writes.pop_front() {
            self.engine.written(credit);
        }
    }

    fn ack(&mut self) {
        if self.store.stored_through > self.store.acked {
            self.link.ack(self.store.stored_through).unwrap();
            self.store.acked = self.store.stored_through;
        }
        self.pump_daemon();
    }

    fn return_credit(&mut self) {
        self.link.consumed(std::mem::take(&mut self.unreturned));
        self.pump_daemon();
    }

    fn feed(&mut self, max: usize) -> usize {
        let end = (self.fed + max).min(self.pty.len());
        let used = self.engine.pty_output(&self.pty[self.fed..end], self.at());
        self.fed += used;
        self.run_actions();
        used
    }

    fn tick(&mut self, ms: u64) {
        self.now += ms;
        self.engine.tick(self.at());
    }

    fn check_invariants(&self) {
        let held = self.engine.unacked_bytes();
        assert!(held <= HOST_UNACKED_BUDGET, "{held} bytes unacknowledged");
        assert!(self.link.output_held() <= DAEMON_UNFLUSHED_BUDGET);
    }

    /// Moves messages (no new pseudoterminal output) until nothing moves or `done` holds.
    fn settle_until(&mut self, done: impl Fn(&World) -> bool) {
        for _ in 0..100_000 {
            if done(self) {
                return;
            }
            self.pump_host();
            self.deliver_to_daemon(usize::MAX);
            self.ack();
            self.return_credit();
            self.deliver_to_host(usize::MAX);
            self.complete_writes();
            self.tick(SCREEN_INTERVAL_MS);
            self.check_invariants();
            if self.to_daemon.is_empty()
                && self.to_host.is_empty()
                && self.writes.is_empty()
                && !self.engine.has_message()
            {
                return;
            }
        }
        panic!("the world did not settle");
    }

    fn settle(&mut self) {
        self.settle_until(|_| false);
    }

    /// Feeds all pseudoterminal output, moving messages in between.
    fn run_out(&mut self) {
        while self.fed < self.pty.len() {
            self.settle();
            if self.feed(64 * 1024) == 0 {
                self.settle();
                assert!(self.feed(64 * 1024) > 0, "the engine stopped taking output");
            }
        }
        self.settle();
    }

    /// Ends the kernel and lets everything settle: the session is done.
    fn finish(&mut self) {
        self.run_out();
        self.engine.kernel_exited(KernelExit::Code(0), self.at());
        self.engine.pty_closed(self.at());
        self.settle_until(|world| world.engine.is_done());
        assert!(self.engine.is_done());
        assert_eq!(self.store.exit, Some(KernelExit::Code(0)));
    }
}

fn numbered_lines(count: usize) -> (Vec<u8>, Vec<String>) {
    let lines: Vec<String> = (0..count).map(|n| format!("line {n:06}")).collect();
    let bytes = lines.iter().flat_map(|line| format!("{line}\r\n").into_bytes()).collect();
    (bytes, lines)
}

/// A world whose kernel was launched and runs, with `count` numbered lines to come.
fn started(count: usize) -> (World, Vec<String>) {
    let (bytes, lines) = numbered_lines(count);
    let mut world = World::new(bytes);
    world.connect(true);
    let status = world.status.unwrap();
    assert!(!status.launched);
    assert_eq!((status.next_seq, status.run, status.last_input_seq), (1, None, 0));
    world.launch();
    world.settle_until(|world| world.store.started.is_some());
    assert!(world.store.started.is_some());
    (world, lines)
}

#[test]
fn a_raw_kernel_runs_its_output_arrives_in_order_and_the_session_ends_acknowledged() {
    let (mut world, lines) = started(500);
    let status = world.engine.status();
    assert!(status.launched);
    assert_eq!(status.run, Some(world.run));
    world.finish();
    assert_eq!(world.store.lines, lines);
    assert_eq!(world.engine.status().run, None, "the run ended with the kernel");
    assert_eq!(world.engine.kernel(), KernelPhase::Ended);
}

#[test]
fn after_a_reconnect_nothing_reliable_is_sent_before_the_ack_and_everything_after_it_is_resent() {
    let (mut world, lines) = started(2_000);
    world.feed(10_000);
    world.pump_host();
    // The daemon stores one message and dies without acknowledging it.
    world.deliver_to_daemon(1);
    let stored = world.store.stored_through;
    world.feed(10_000);
    world.to_daemon.clear();
    world.to_host.clear();
    world.engine.connected();
    world.link = Link::new(identity(), Some(world.session));
    world.status = None;
    for _ in 0..4 {
        while let Some(message) = world.engine.poll_message() {
            let body = message.body.as_ref().unwrap();
            assert!(!is_reliable(body), "a reliable message before the daemon's ack: {body:?}");
            let len = message.encoded_len() as u64;
            world.to_daemon.push_back((message, len));
        }
        world.deliver_to_daemon(usize::MAX);
        world.deliver_to_host(usize::MAX);
    }
    let status = world.status.unwrap();
    assert!(status.next_seq > stored + 1, "messages were created meanwhile");
    // The new daemon's store holds what the old one stored, without an acknowledgement.
    world.link.resume(stored).unwrap();
    world.store.acked = stored;
    world.pump_daemon();
    world.finish();
    assert_eq!(world.store.lines, lines);
}

#[test]
fn a_daemon_that_returns_credit_but_never_acknowledges_stops_the_reading_at_the_budget() {
    // Long lines, so the budget is reached with fewer of them.
    let line = "x".repeat(70);
    let bytes: Vec<u8> = (0..200_000).flat_map(|_| format!("{line}\r\n").into_bytes()).collect();
    let mut world = World::new(bytes);
    world.connect(true);
    world.launch();
    for _ in 0..100_000 {
        world.pump_host();
        world.deliver_to_daemon(usize::MAX);
        world.return_credit();
        world.deliver_to_host(usize::MAX);
        world.check_invariants();
        if world.feed(64 * 1024) == 0 && !world.engine.has_message() {
            break;
        }
    }
    assert!(!world.engine.wants_pty_output(), "the budget must stop the reading");
    assert!(world.fed < world.pty.len());
    let held = world.engine.unacked_bytes();
    assert!(held + MAX_PENDING_BYTES as u64 > HOST_UNACKED_BUDGET, "stopped early: {held}");
    assert!(held <= HOST_UNACKED_BUDGET, "{held}");
    // Acknowledging lets it read again.
    world.ack();
    world.deliver_to_host(usize::MAX);
    assert!(world.engine.wants_pty_output());
}

#[test]
fn a_daemon_that_returns_no_credit_receives_at_most_its_window_and_reading_stops() {
    let (bytes, _) = numbered_lines(200_000);
    let mut world = World::new(bytes);
    world.connect(true);
    world.launch();
    for _ in 0..10_000 {
        world.pump_host();
        world.deliver_to_daemon(usize::MAX);
        world.ack();
        world.deliver_to_host(usize::MAX);
        if world.feed(64 * 1024) == 0 && !world.engine.has_message() {
            break;
        }
    }
    assert!(world.unreturned <= DAEMON_UNFLUSHED_BUDGET);
    assert!(world.unreturned > DAEMON_UNFLUSHED_BUDGET / 2, "{}", world.unreturned);
    assert!(!world.engine.wants_pty_output(), "output waits for credit, so reading stops");
    assert!(world.fed < world.pty.len());
    world.return_credit();
    world.deliver_to_host(usize::MAX);
    world.pump_host();
    assert!(!world.to_daemon.is_empty(), "returned credit lets output flow again");
}

#[test]
fn screens_flow_only_while_watched_and_start_with_a_reset_on_every_connection() {
    let (mut world, _) = started(50);
    world.feed(200);
    world.settle();
    assert_eq!(world.screens, 0, "nothing is watched yet");
    world.watch(true);
    world.settle_until(|world| world.screens > 0);
    assert!(world.screens > 0, "a reset with the whole screen");
    world.settle();
    let first = world.screens;
    world.feed(200);
    world.settle();
    let watched = world.screens;
    assert!(watched > first, "changes follow while watched");
    world.watch(false);
    world.settle();
    world.feed(200);
    world.settle();
    assert_eq!(world.screens, watched, "no screen after watch_screen(false)");
    // A new connection watches nothing until it says so (pump_host asserts it).
    world.watch(true);
    world.deliver_to_host(usize::MAX);
    world.connect(true);
    world.feed(200);
    world.settle();
    world.watch(true);
    world.settle();
    world.finish();
}

#[test]
fn a_synchronized_update_holds_the_screen_until_its_timeout() {
    let mut world = World::new(b"\x1b[?2026hheld".to_vec());
    world.connect(true);
    world.launch();
    world.settle();
    world.run_out();
    world.watch(true);
    world.settle();
    assert_eq!(world.screens, 0, "the synchronized update holds the first screen");
    let deadline = world.engine.next_deadline().expect("a deadline for the timeout");
    world.now = deadline.0;
    world.engine.tick(world.at());
    world.pump_host();
    world.deliver_to_daemon(usize::MAX);
    assert_eq!(world.screens, 1, "after the timeout the screen is sent");
}

#[test]
fn input_is_written_once_in_order_and_its_credit_always_returns() {
    let (mut world, _) = started(10);
    let mut seqs = Vec::new();
    for n in 0..20 {
        seqs.push(world.link.input(world.run, InputEvent::Text(format!("<{n}>"))).unwrap());
    }
    // Input for another run is dropped, with its credit.
    world.link.input(RunId::new(), InputEvent::Text("<other>".into())).unwrap();
    world.pump_daemon();
    world.deliver_to_host(usize::MAX);
    // A repetition of an applied number is dropped.
    world.link.input_with_seq(world.run, seqs[3], InputEvent::Text("<3>".into())).unwrap();
    world.pump_daemon();
    world.deliver_to_host(usize::MAX);
    world.complete_writes();
    world.settle();
    let expected: String = (0..20).map(|n| format!("<{n}>")).collect();
    assert_eq!(String::from_utf8(world.written.clone()).unwrap(), expected);
    assert_eq!(world.engine.status().last_input_seq, *seqs.last().unwrap());
    assert_eq!(world.link.input_credit(), HOST_INPUT_WINDOW);
}

#[test]
fn a_new_input_window_opens_only_when_input_of_the_old_connection_is_written() {
    let (mut world, _) = started(10);
    world.link.input(world.run, InputEvent::Text("pending".into())).unwrap();
    world.pump_daemon();
    world.deliver_to_host(usize::MAX);
    assert_eq!(world.writes.len(), 1, "written later");
    let held = std::mem::take(&mut world.writes);
    // Reconnect while that input waits to be written.
    world.connect(true);
    assert_eq!(world.status.unwrap().last_input_seq, 1, "the order continues");
    world.settle();
    assert_eq!(world.link.input_credit(), 0, "no window while old input is held");
    world.writes = held;
    world.complete_writes();
    world.settle();
    assert_eq!(world.link.input_credit(), HOST_INPUT_WINDOW);
    let seq = world.link.input(world.run, InputEvent::Text("next".into())).unwrap();
    assert_eq!(seq, 2);
}

#[test]
fn a_paste_is_bracketed_when_the_program_asked_for_it() {
    let mut world = World::new(b"\x1b[?2004h".to_vec());
    world.connect(true);
    world.launch();
    world.settle();
    world.run_out();
    for (text, first, last) in [("a\r", true, false), ("\nb\x1b[201~", false, true)] {
        let part = InputEvent::Paste(PastePart { text: text.into(), first, last });
        world.link.input(world.run, part).unwrap();
    }
    world.pump_daemon();
    world.deliver_to_host(usize::MAX);
    assert_eq!(world.written, b"\x1b[200~a\rb[201~\x1b[201~");
}

#[test]
fn the_daemon_ends_a_session_before_or_after_launch() {
    // Before launch: nothing ran, nothing to acknowledge, the host is done.
    let mut world = World::new(Vec::new());
    world.connect(true);
    world.link.command(&HostCommand::Terminate).unwrap();
    world.pump_daemon();
    world.deliver_to_host(usize::MAX);
    assert!(world.engine.is_done());
    assert!(!world.engine.status().launched);

    // After launch: the end is the kernel's; interrupts reach only its run.
    let (mut world, _) = started(1);
    for sent in [
        HostCommand::Kill,
        HostCommand::Interrupt(world.run),
        HostCommand::Interrupt(RunId::new()),
        HostCommand::Terminate,
    ] {
        world.engine.receive(command(&sent), 0, world.at()).unwrap();
    }
    let actions: Vec<Action> = std::iter::from_fn(|| world.engine.poll_action()).collect();
    assert_eq!(actions, [Action::Kill, Action::Interrupt, Action::Terminate]);
}

#[test]
fn submit_run_repeating_the_raw_run_is_ignored_and_any_other_is_an_error() {
    let (mut world, _) = started(1);
    let repeat = HostCommand::SubmitRun { run: world.run, text: "x".into() };
    let other = HostCommand::SubmitRun { run: RunId::new(), text: "x".into() };
    for (sent, ok) in [(repeat, true), (other, false)] {
        assert_eq!(world.engine.receive(command(&sent), 0, world.at()).is_ok(), ok, "{sent:?}");
    }
}

#[test]
fn a_launch_of_another_level_fails_to_spawn_and_a_second_launch_is_an_error() {
    let mut world = World::new(Vec::new());
    world.connect(true);
    let full = LaunchSpec { level: KernelLevel::Full, ..raw_launch() };
    world
        .link
        .command(&HostCommand::Launch { launch: full, size: size(80, 24), raw_run: None })
        .unwrap();
    world.pump_daemon();
    world.settle_until(|world| world.engine.is_done());
    assert_eq!(world.store.failed, Some(FailureReason::Other));
    let again =
        HostCommand::Launch { launch: raw_launch(), size: size(80, 24), raw_run: Some(world.run) };
    assert!(world.engine.receive(command(&again), 0, world.at()).is_err());
}

#[test]
fn acknowledgements_of_unsent_or_forgotten_messages_are_errors() {
    let (mut world, _) = started(2_000);
    world.feed(4096);
    world.settle();
    let ack = |through_seq| message(pb::daemon_message::Body::Ack(pb::Ack { through_seq }));
    let beyond = world.engine.status().next_seq + 5;
    assert!(matches!(
        world.engine.receive(ack(beyond), 0, world.at()),
        Err(ProtocolError::BadAck { .. })
    ));
    // A new daemon whose store lost what was acknowledged cannot be served.
    let acked = world.store.acked;
    assert!(acked > 1);
    world.reconnect_without_resuming();
    assert!(matches!(
        world.engine.receive(ack(acked - 1), 0, world.at()),
        Err(ProtocolError::BadAck { .. })
    ));
}

#[test]
fn a_resize_reaches_the_pseudoterminal_and_the_status() {
    let (mut world, _) = started(1);
    world.engine.receive(command(&HostCommand::Resize(size(100, 40))), 0, world.at()).unwrap();
    assert_eq!(world.engine.poll_action(), Some(Action::Resize(size(100, 40))));
    assert_eq!(world.engine.status().size, size(100, 40));
    assert_eq!(world.engine.emulator().unwrap().size(), (100, 40));
}

/// One step of the property test.
#[derive(Debug, Clone)]
enum Step {
    Feed(usize),
    ToDaemon(usize),
    ToHost(usize),
    Ack,
    ReturnCredit,
    Writes,
    Tick(u64),
    Watch(bool),
    Input,
    RepeatInput,
    Resize(u16, u16),
    Reconnect { from_acked: bool },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (1usize..3000).prop_map(Step::Feed),
        6 => (1usize..8).prop_map(Step::ToDaemon),
        6 => (1usize..8).prop_map(Step::ToHost),
        3 => Just(Step::Ack),
        3 => Just(Step::ReturnCredit),
        2 => Just(Step::Writes),
        2 => (0u64..20).prop_map(Step::Tick),
        1 => any::<bool>().prop_map(Step::Watch),
        2 => Just(Step::Input),
        1 => Just(Step::RepeatInput),
        1 => (20u16..120, 4u16..40).prop_map(|(c, r)| Step::Resize(c, r)),
        1 => any::<bool>().prop_map(|from_acked| Step::Reconnect { from_acked }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// Spec §6.3, §6.5, §6.8, §10.2, §10.3: whatever the interleaving of output, deliveries,
    /// acknowledgements, credit, input, resizes, and reconnects at any point, the daemon ends
    /// with every line once and in order, every input event is written at most once and in
    /// order, credit and the budget are never exceeded, and screens flow only while watched.
    #[test]
    fn order_no_loss_no_duplicate_credit_and_budget_hold_across_reconnects(
        count in 1usize..1500,
        steps in proptest::collection::vec(step(), 1..400),
    ) {
        let (mut world, lines) = started(count);
        // Every text is sent once by `Input` (and again, with the same number, by
        // `RepeatInput`); its sequence number is what the host orders by.
        let mut sequence_of: BTreeMap<String, u64> = BTreeMap::new();
        let mut last: Option<(u64, String)> = None;
        let mut next_text = 0usize;
        for step in steps {
            match step {
                Step::Feed(max) => { world.feed(max); }
                Step::ToDaemon(count) => world.deliver_to_daemon(count),
                Step::ToHost(count) => world.deliver_to_host(count),
                Step::Ack => world.ack(),
                Step::ReturnCredit => world.return_credit(),
                Step::Writes => world.complete_writes(),
                Step::Tick(ms) => world.tick(ms),
                Step::Watch(watch) => world.watch(watch),
                Step::Input => {
                    let text = format!("<{next_text}>");
                    if let Ok(seq) = world.link.input(world.run, InputEvent::Text(text.clone())) {
                        sequence_of.insert(text.clone(), seq);
                        next_text += 1;
                        last = Some((seq, text));
                        world.pump_daemon();
                    }
                }
                Step::RepeatInput => {
                    // A daemon repeats an event under its number, also on a later connection.
                    if let Some((seq, text)) = last.clone()
                        && world.link.input_with_seq(world.run, seq, InputEvent::Text(text)).is_ok()
                    {
                        world.pump_daemon();
                    }
                }
                Step::Resize(cols, rows) => {
                    world.link.command(&HostCommand::Resize(size(cols, rows))).unwrap();
                    world.pump_daemon();
                }
                Step::Reconnect { from_acked } => world.connect(from_acked),
            }
            world.pump_host();
            world.check_invariants();
        }
        world.settle();
        world.finish();
        prop_assert_eq!(&world.store.lines, &lines);
        // Every input event reached the pseudoterminal at most once, in the order of its sequence
        // number (spec §4.6): events in flight during a reconnect may be lost, never repeated,
        // and a number the host applied is never applied again, whatever event carries it.
        let written = String::from_utf8(world.written.clone()).unwrap();
        let mut previous = 0u64;
        for token in written.split_inclusive('>') {
            let seq = *sequence_of.get(token).expect("only sent texts are written");
            prop_assert!(seq > previous, "{} written after {}: {}", token, previous, written);
            previous = seq;
        }
    }
}
