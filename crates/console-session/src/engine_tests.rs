//! Engine tests: a deterministic world of one engine, one daemon [`Link`] at a time, and a fake
//! pseudoterminal. Messages travel through in-memory queues that a reconnect empties, so every
//! interleaving of feeds, deliveries, acknowledgements, credit returns, and reconnects can be
//! produced (spec §6.3, §6.5, §6.8, §10.2, §10.3).

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use console_domain::env::ExecEnv;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{FailureReason, KernelExit, KernelLevel, LaunchSpec, TerminalSize};
use console_domain::time::Timestamp;
use console_protocol::host::{
    CropAssetPart, CropItem, CropMessage, CropReceipt, DAEMON_UNFLUSHED_BUDGET, HOST_INPUT_WINDOW,
    HOST_UNACKED_BUDGET, HostCommand, HostEvent, OutputStream, is_reliable, pb,
};
use console_protocol::{Channel, ProtocolVersion};
use proptest::prelude::*;
use prost::Message;

use super::*;
use consoled::hosts::{DaemonIdentity, FromHost, Link};

type Screen = console_terminal::DefaultScreen;

/// The release channel of the tests' host and daemon.
const CHANNEL: &str = "t-engine";

/// What the daemon's store holds: lines by index, the reliable messages it stored, and what it
/// acknowledged (spec §10.2). A daemon may resume from less than it stored; what it gets again
/// is applied idempotently (lines by index, run events by sequence number), or the store forgets
/// what lies beyond the point it resumes from ([`Store::truncate`]).
#[derive(Debug, Default)]
struct Store {
    lines: Vec<String>,
    /// How many lines the store held as of each reliable message it stored, in order.
    marks: Vec<(u64, usize)>,
    stored_through: u64,
    acked: u64,
    started: Option<u64>,
    exit: Option<KernelExit>,
    failed: Option<FailureReason>,
    /// The kernel was lost (host 1.3 `kernel_lost`).
    lost: Option<console_domain::kernel::LostReason>,
    /// The sequence number of the message that ended the session, or 0.
    ended: u64,
}

impl Store {
    /// Forgets everything stored after `through`: a store that keeps only what it resumes
    /// from.
    fn truncate(&mut self, through: u64) {
        self.marks.retain(|(seq, _)| *seq <= through);
        let kept = self.marks.last().map_or(0, |(_, lines)| *lines);
        self.lines.truncate(kept);
        if self.started.is_some_and(|seq| seq > through) {
            self.started = None;
        }
        if self.ended > through {
            (self.exit, self.failed, self.lost, self.ended) = (None, None, None, 0);
        }
    }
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
    /// The monotonic clock (the engine's screen timing), in milliseconds.
    now: u64,
    /// The wall clock (timestamps), in milliseconds.
    wall: u64,
    /// The host received `watch_screen` for the run on this connection.
    host_watching: bool,
    /// The next screen the host sends must be a reset.
    expect_reset: bool,
    screens: usize,
    /// Bytes written to the pseudoterminal for input.
    written: Vec<u8>,
    writes: VecDeque<WriteCredit>,
    /// Clipboard writes the daemon received.
    clipboard: Vec<ClipboardWrite>,
    pty: Vec<u8>,
    fed: usize,
    /// The pseudoterminal's output ended.
    closed: bool,
    /// The current daemon stopped during its handshake: nothing moves between it and the host
    /// until the next one connects.
    daemon_gone: bool,
    status: Option<HostStatus>,
    /// CROP messages the daemon received (host 1.3), with their sequence numbers.
    crops: Vec<(u64, CropReceipt)>,
}

fn identity() -> DaemonIdentity {
    DaemonIdentity::new("test-daemon", Channel::new(CHANNEL).unwrap())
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

/// A frame the engine yields, decoded as the daemon's reader decodes it, with its payload
/// length (what credit counts).
fn decoded(frame: &Frame) -> (pb::HostMessage, u64) {
    let mut buf = BytesMut::from(&frame[..]);
    let message = codec().decode::<pb::HostMessage>(&mut buf).unwrap().expect("a whole frame");
    assert!(buf.is_empty(), "exactly one frame");
    (message, (frame.len() - HEADER_LEN) as u64)
}

/// The lines a terminal holds after `bytes` of numbered output: every complete line, and the
/// partial last one (a screen row has no trailing blanks, so neither has that one).
fn lines_of(bytes: &[u8]) -> Vec<String> {
    let text = std::str::from_utf8(bytes).unwrap();
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|line| line.trim_end_matches('\r').trim_end_matches(' ').to_owned())
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

impl World {
    fn new(pty: Vec<u8>) -> Self {
        let session = KernelSessionId::new();
        Self {
            session,
            run: RunId::new(),
            engine: Engine::new(session, Channel::new(CHANNEL).unwrap(), "test-host"),
            link: Link::new(identity(), Some(session)),
            to_daemon: VecDeque::new(),
            to_host: VecDeque::new(),
            store: Store::default(),
            unreturned: 0,
            now: 1_000,
            wall: 1_700_000_000_000,
            host_watching: false,
            expect_reset: false,
            screens: 0,
            written: Vec::new(),
            writes: VecDeque::new(),
            clipboard: Vec::new(),
            pty,
            fed: 0,
            closed: false,
            daemon_gone: false,
            status: None,
            crops: Vec::new(),
        }
    }

    fn at(&self) -> Timestamp {
        Timestamp(self.wall)
    }

    fn mono(&self) -> Duration {
        Duration::from_millis(self.now)
    }

    /// A new connection of a daemon with `identity` answers the host's `hello` (spec §6.3).
    /// Returns the daemon's link and the host's verdict on the answer; accepted, the new
    /// connection is the engine's current one.
    fn answer_hello(&mut self, identity: DaemonIdentity) -> (Link, Result<(), ProtocolError>) {
        let mut link = Link::new(identity, Some(self.session));
        let (hello, len) = decoded(&self.engine.hello());
        // A daemon that refuses the host queues its refusal and reports the error.
        let _ = link.receive(hello, len);
        let answer = link.poll_message().expect("the daemon answers the hello");
        let verdict = self.engine.hello_answered(answer);
        (link, verdict)
    }

    /// A new daemon process connects and is accepted: the old connection's messages in flight
    /// are gone.
    fn reconnect_without_resuming(&mut self) {
        self.reconnect_as(identity());
    }

    /// [`World::reconnect_without_resuming`] with a daemon of `identity`.
    fn reconnect_as(&mut self, identity: DaemonIdentity) {
        self.to_daemon.clear();
        self.to_host.clear();
        let (link, verdict) = self.answer_hello(identity);
        verdict.expect("a daemon of the host's channel is accepted");
        self.link = link;
        self.daemon_gone = false;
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
    /// everything it stored. With `truncate` the store forgets what it held beyond that point
    /// and has it resent; without, what is resent must match what it holds.
    fn connect(&mut self, resume_from_acked: bool, truncate: bool) {
        self.reconnect_without_resuming();
        let stored = if resume_from_acked { self.store.acked } else { self.store.stored_through };
        self.link.resume(stored).unwrap();
        if truncate {
            self.store.truncate(stored);
        } else {
            self.store.marks.retain(|(seq, _)| *seq <= stored);
        }
        self.store.acked = stored;
        self.store.stored_through = stored;
        self.pump_daemon();
    }

    /// The daemon dies and a new one connects and stops during the handshake, after `stage` of
    /// its steps: 0, the host's `hello` is not delivered; 1, the daemon answered it, but the
    /// answer is lost; 2, the host accepted the answer and sent its `status` and input window;
    /// 3, the daemon received them and never resumes. Before stage 2 the new connection never
    /// became the engine's, which keeps the dead daemon's connection until it notices the end.
    /// Then the connection hangs, or its end is noticed (`closes`).
    fn reconnect_partly(&mut self, stage: u8, closes: bool) {
        self.to_daemon.clear();
        self.to_host.clear();
        self.daemon_gone = true;
        let mut link = Link::new(identity(), Some(self.session));
        if stage >= 1 {
            let (hello, len) = decoded(&self.engine.hello());
            assert!(link.receive(hello, len).expect("the hello is accepted").is_none());
        }
        if stage >= 2 {
            let answer = link.poll_message().expect("the daemon answers the hello");
            self.engine.hello_answered(answer).expect("a daemon of the host's channel");
            self.link = link;
            self.daemon_gone = false;
            self.host_watching = false;
            self.expect_reset = false;
            self.status = None;
            self.unreturned = 0;
            self.pump_host();
        }
        if stage >= 3 {
            self.deliver_to_daemon(usize::MAX);
            assert!(self.status.is_some(), "the status reached the daemon");
        }
        self.to_daemon.clear();
        self.to_host.clear();
        self.daemon_gone = true;
        if closes {
            self.engine.disconnected();
        }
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
        if self.daemon_gone {
            return;
        }
        self.link.command(&HostCommand::WatchScreen { run: self.run, watch }).unwrap();
        self.pump_daemon();
    }

    fn pump_host(&mut self) {
        while let Some(frame) = self.engine.poll_message() {
            let (message, len) = decoded(&frame);
            if let Some(pb::host_message::Body::Screen(screen)) = &message.body {
                assert!(self.host_watching, "a screen was sent while not watched");
                if self.expect_reset {
                    assert!(screen.reset, "the first screen after watch_screen is a reset");
                    self.expect_reset = false;
                }
            }
            if !self.daemon_gone {
                self.to_daemon.push_back((message, len));
            }
        }
    }

    fn pump_daemon(&mut self) {
        if self.daemon_gone {
            return;
        }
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
                Some(FromHost::Completions(_)) => panic!("completions this daemon did not ask for"),
                Some(FromHost::PathAnswer(_) | FromHost::LinkAnswer(_)) => {
                    panic!("answers this daemon did not ask for")
                }
                Some(FromHost::Clipboard(write)) => self.clipboard.push(write),
                Some(FromHost::Event { seq, event, credit }) => {
                    self.store_event(seq, event);
                    self.store.stored_through = seq;
                    self.unreturned += credit;
                }
                Some(FromHost::Crop { seq, receipt, credit }) => {
                    self.crops.push((seq, receipt));
                    self.store.stored_through = seq;
                    self.unreturned += credit;
                }
            }
        }
        self.pump_daemon();
    }

    fn store_event(&mut self, seq: u64, event: HostEvent) {
        let mut lines_as_of = self.store.marks.last().map_or(0, |(_, lines)| *lines);
        match event {
            HostEvent::Output { stream, first_line, lines, .. } => {
                assert_eq!(stream, OutputStream::Run(self.run));
                lines_as_of = first_line as usize + lines.len();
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
            HostEvent::KernelExited { exit, .. } => {
                self.store.exit = Some(exit);
                self.store.ended = seq;
            }
            HostEvent::KernelLost { reason, .. } => {
                self.store.lost = Some(reason);
                self.store.ended = seq;
            }
            HostEvent::SpawnFailed(reason) => {
                self.store.failed = Some(reason);
                self.store.ended = seq;
            }
            other => panic!("unexpected event {other:?}"),
        }
        self.store.marks.push((seq, lines_as_of));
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
                Action::Spawn { .. } => self.engine.spawned(self.at(), None),
                Action::Write { bytes, credit } => {
                    self.written.extend_from_slice(&bytes);
                    if let Some(credit) = credit {
                        self.writes.push_back(credit);
                    }
                }
                Action::Resize(_)
                | Action::Interrupt
                | Action::Terminate
                | Action::Kill
                | Action::Channel(_)
                | Action::Rebind { .. }
                | Action::SwitchChannel
                | Action::CloseChannel
                | Action::Translate { .. }
                | Action::Resolve { .. }
                | Action::Type(_) => {}
            }
        }
    }

    /// The daemon tells the host its clipboard verdict, and everything settles.
    fn clipboard_verdict(&mut self, verdict: ClipboardVerdict) {
        self.link.clipboard_verdict(verdict).unwrap();
        self.pump_daemon();
        self.settle();
    }

    fn complete_writes(&mut self) {
        while let Some(credit) = self.writes.pop_front() {
            self.engine.written(credit);
        }
    }

    fn ack(&mut self) {
        if self.daemon_gone {
            return;
        }
        if self.store.stored_through > self.store.acked {
            self.link.ack(self.store.stored_through).unwrap();
            self.store.acked = self.store.stored_through;
        }
        self.pump_daemon();
    }

    fn return_credit(&mut self) {
        if self.daemon_gone {
            return;
        }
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

    /// The kernel exits (its output may not have ended yet).
    fn kernel_exits(&mut self) {
        self.engine.kernel_exited(KernelExit::Code(0), self.at());
    }

    /// The pseudoterminal's output ends: no byte after the ones fed so far ever arrives.
    fn close_pty(&mut self) {
        self.closed = true;
        self.engine.pty_closed(self.at());
    }

    /// Both clocks move on by `ms`.
    fn tick(&mut self, ms: u64) {
        self.now += ms;
        self.wall += ms;
        self.engine.tick(self.mono());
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

    /// Ends the kernel (unless its output already ended) and lets everything settle: the
    /// session is done.
    fn finish(&mut self) {
        if !self.closed {
            self.run_out();
        }
        self.kernel_exits();
        self.close_pty();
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
    started_with(bytes, lines)
}

/// A world whose kernel was launched and runs, with `pty` to come.
fn started_with(pty: Vec<u8>, lines: Vec<String>) -> (World, Vec<String>) {
    let mut world = World::new(pty);
    world.connect(true, true);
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

/// Host protocol 1.1 (spec §4.8): a Raw-level kernel completes nothing, so every `complete` is
/// answered at once, with the same `req`, unreliably.
#[test]
fn a_completion_question_is_answered_at_once_as_unavailable() {
    let (mut world, _) = started(1);
    let query = console_protocol::host::CompletionQuery {
        req: 9,
        text: console_domain::completion::CompletionRequest {
            before: "Get-Chi".into(),
            after: String::new(),
        },
    };
    let complete = message(pb::daemon_message::Body::Complete((&query).into()));
    world.engine.receive(complete, 0, world.at()).unwrap();
    let answer = std::iter::from_fn(|| world.engine.poll_message())
        .map(|frame| decoded(&frame).0)
        .find_map(|message| match message.body {
            Some(pb::host_message::Body::Completions(answer)) => Some((message.seq, answer)),
            _ => None,
        })
        .expect("an answer");
    assert_eq!(answer.0, 0, "not reliable");
    let unavailable = console_protocol::host::CompletionReply::unavailable(9);
    assert_eq!(console_protocol::host::CompletionReply::try_from(answer.1), Ok(unavailable));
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
    let (link, verdict) = world.answer_hello(identity());
    verdict.unwrap();
    world.link = link;
    world.status = None;
    for _ in 0..4 {
        while let Some(frame) = world.engine.poll_message() {
            let (message, len) = decoded(&frame);
            let body = message.body.as_ref().unwrap();
            assert!(!is_reliable(body), "a reliable message before the daemon's ack: {body:?}");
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

/// Spec §10.3: what the budget counts is what is held. Unacknowledged messages are kept as the
/// frames that were sent, so the bytes held are the encoded lengths the budget counts (plus a
/// frame header each), and a resend after a reconnect is the very same bytes.
#[test]
fn unacknowledged_messages_are_held_as_the_frames_that_were_sent() {
    let (mut world, lines) = started(2_000);
    let reliable = |world: &mut World| {
        let mut frames = BTreeMap::new();
        while let Some(frame) = world.engine.poll_message() {
            let (message, _) = decoded(&frame);
            if message.body.as_ref().is_some_and(is_reliable) {
                frames.insert(message.seq, frame);
            }
        }
        frames
    };
    // Each feed's lines go into messages of their own, sent before the next feed (the engine
    // takes no output while a reliable message waits to be sent).
    let mut sent = BTreeMap::new();
    for _ in 0..4 {
        world.feed(4 * 1024);
        sent.append(&mut reliable(&mut world));
    }
    assert!(sent.len() > 1, "{} reliable frames", sent.len());
    let entries = &world.engine.unacked;
    let held: u64 = entries.iter().map(|entry| entry.frame.len() as u64).sum();
    let headers = (HEADER_LEN * entries.len()) as u64;
    assert_eq!(held, world.engine.unacked_bytes() + headers);
    // The daemon dies before it stores them; the next one resumes from its acknowledgement.
    world.connect(true, true);
    world.deliver_to_host(usize::MAX);
    let resent = reliable(&mut world);
    for (seq, frame) in &sent {
        assert_eq!(resent.get(seq), Some(frame), "message {seq} is resent as it was sent");
    }
    for (message, len) in resent.values().map(decoded) {
        world.to_daemon.push_back((message, len));
    }
    world.deliver_to_daemon(usize::MAX);
    world.finish();
    assert_eq!(world.store.lines, lines);
}

#[test]
fn a_daemon_that_returns_credit_but_never_acknowledges_stops_the_reading_at_the_budget() {
    // Long lines, so the budget is reached with fewer of them.
    let line = "x".repeat(70);
    let bytes: Vec<u8> = (0..200_000).flat_map(|_| format!("{line}\r\n").into_bytes()).collect();
    let mut world = World::new(bytes);
    world.connect(true, true);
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
    world.connect(true, true);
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
    world.connect(true, true);
    world.feed(200);
    world.settle();
    world.watch(true);
    world.settle();
    world.finish();
}

#[test]
fn a_synchronized_update_holds_the_screen_until_its_timeout() {
    let mut world = World::new(b"\x1b[?2026hheld".to_vec());
    world.connect(true, true);
    world.launch();
    world.settle();
    world.run_out();
    world.watch(true);
    world.settle();
    assert_eq!(world.screens, 0, "the synchronized update holds the first screen");
    let deadline = world.engine.next_deadline().expect("a deadline for the timeout");
    world.now = u64::try_from(deadline.as_millis()).unwrap();
    world.engine.tick(deadline);
    world.pump_host();
    world.deliver_to_daemon(usize::MAX);
    assert_eq!(world.screens, 1, "after the timeout the screen is sent");
}

/// Spec §5.3: screen timing runs on the monotonic clock, timestamps on the wall clock. A wall
/// clock that jumps back an hour does not hold the next screen until it has caught up, and one
/// that jumps forward does not end a synchronized update before its 150 ms.
#[test]
fn a_wall_clock_that_jumps_neither_holds_nor_hurries_the_screen() {
    let (mut pty, _) = numbered_lines(50);
    let first_part = pty.len();
    pty.extend_from_slice(b"after the jump back\r\n");
    let second_part = pty.len();
    pty.extend_from_slice(b"\x1b[?2026hheld");
    let (mut world, _) = started_with(pty, Vec::new());
    world.watch(true);
    world.feed(first_part);
    world.settle_until(|world| world.screens > 0);
    world.settle();
    let shown = world.screens;

    world.wall -= 3_600_000;
    world.feed(second_part - first_part);
    world.settle();
    assert!(world.screens > shown, "a wall clock an hour back holds nothing");

    let shown = world.screens;
    world.wall += 2 * 3_600_000;
    world.feed(64 * 1024);
    world.settle();
    assert_eq!(world.screens, shown, "a wall clock an hour ahead ends no synchronized update");
    let deadline = world.engine.next_deadline().expect("a deadline for the timeout");
    assert!(deadline <= world.mono() + Duration::from_millis(SYNC_TIMEOUT_MS), "{deadline:?}");
    world.now = u64::try_from(deadline.as_millis()).unwrap();
    world.engine.tick(deadline);
    world.pump_host();
    world.deliver_to_daemon(usize::MAX);
    assert_eq!(world.screens, shown + 1, "the timeout on the monotonic clock sends the screen");
}

/// Spec §6.8: a host serves the daemon of its own release channel only. One of another channel
/// is refused at its `hello_ack`, before the host says anything about its session.
#[test]
fn a_daemon_of_another_channel_is_refused() {
    let mut world = World::new(Vec::new());
    let other = DaemonIdentity::new("test-daemon", Channel::new("t-other").unwrap());
    let (_, refused) = world.answer_hello(other);
    assert!(
        matches!(
            &refused,
            Err(ProtocolError::WrongChannel { expected, got })
                if expected.as_str() == CHANNEL && got.as_str() == "t-other"
        ),
        "{refused:?}"
    );
    assert!(world.engine.poll_message().is_none(), "no status for a daemon of another channel");
    // The driver closes that connection; the daemon of the host's own channel is served.
    world.connect(true, true);
    assert_eq!(world.status.map(|status| status.kernel_session), Some(world.session));
}

/// Spec §6.3, §6.8: a new connection becomes the host's only once its `hello_ack` is accepted.
/// A daemon of another channel, one that refuses this host's protocol version, and an answer
/// that is not a `hello_ack` are refused and change nothing: the connected daemon keeps the
/// session, and nothing it is owed is lost or sent twice. A daemon of the host's own channel
/// then takes over and resumes.
#[test]
fn a_refused_new_connection_leaves_the_connected_daemon_serving() {
    let (mut world, lines) = started(10_000);
    world.feed(20_000);
    world.settle();
    let before = world.store.lines.len();
    let epoch = world.engine.epoch;
    let next = ProtocolVersion::new(host::CURRENT.major + 1, 0);
    let refusing = DaemonIdentity { supported: vec![next], ..identity() };
    let other = DaemonIdentity::new("test-daemon", Channel::new("t-other").unwrap());
    for daemon in [other, refusing] {
        let (_, verdict) = world.answer_hello(daemon);
        assert!(
            matches!(verdict, Err(ProtocolError::WrongChannel { .. } | ProtocolError::Remote(_))),
            "{verdict:?}"
        );
    }
    let credit = message(pb::daemon_message::Body::Credit(pb::Credit { bytes: 1 }));
    assert!(world.engine.hello_answered(credit).is_err(), "only a hello_ack is an answer");
    assert_eq!(world.engine.epoch, epoch, "the connection was not replaced");
    // The connected daemon goes on as if nothing had happened.
    world.feed(20_000);
    world.settle();
    let held = world.store.lines.len();
    assert!(held > before, "the connected daemon keeps receiving: {before}, then {held} lines");
    assert_eq!(world.store.lines[..], lines[..held]);
    // A daemon of the host's own channel takes over (the old one died meanwhile).
    world.connect(true, true);
    assert_eq!(world.engine.epoch, epoch + 1);
    world.finish();
    assert_eq!(world.store.lines, lines);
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
    world.connect(true, true);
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
    world.connect(true, true);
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
    world.connect(true, true);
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

/// Spec §4.2, host.md "Fallback to Raw level": a Full- or Prompt-level launch the driver could
/// start only without a kernel channel falls back to Raw level at once: `kernel_hello` Raw, then
/// `run_started` for the launch's fallback run; without a fallback run there is no fallback (no
/// `kernel_hello`). A second launch is an error.
#[test]
fn a_launch_without_its_integration_falls_back_to_raw_and_a_second_launch_is_an_error() {
    for (level, fallback) in [
        (KernelLevel::Full, Some(RunId::new())),
        (KernelLevel::Prompt, Some(RunId::new())),
        (KernelLevel::Full, None),
    ] {
        let mut world = World::new(Vec::new());
        world.connect(true, true);
        let launch = LaunchSpec { level, ..raw_launch() };
        world
            .link
            .command(&HostCommand::Launch { launch, size: size(80, 24), raw_run: fallback })
            .unwrap();
        world.pump_daemon();
        world.deliver_to_host(usize::MAX);
        let expected = fallback.map(|_| KernelLevel::Raw);
        assert_eq!(world.engine.level(), expected, "{level:?}");
        let mut events = Vec::new();
        while let Some(frame) = world.engine.poll_message() {
            match decoded(&frame).0.body {
                Some(pb::host_message::Body::KernelHello(kernel)) => {
                    events.push(format!("hello {}", kernel.level));
                }
                Some(pb::host_message::Body::RunStarted(started)) => {
                    let run = RunId::from_wire(&started.run).unwrap();
                    assert_eq!(Some(run), fallback, "{level:?}");
                    events.push("run_started".to_owned());
                }
                _ => {}
            }
        }
        let wanted: Vec<String> = match fallback {
            Some(_) => {
                vec![format!("hello {}", common_pb::KernelLevel::Raw as i32), "run_started".into()]
            }
            None => Vec::new(),
        };
        assert_eq!(events, wanted, "{level:?}");
        let again = HostCommand::Launch {
            launch: raw_launch(),
            size: size(80, 24),
            raw_run: Some(world.run),
        };
        assert!(world.engine.receive(command(&again), 0, world.at()).is_err());
    }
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

/// Spec §7.2: every message fits one frame. The largest screen part the engine can send is one
/// row of the widest terminal ([`MAX_TERMINAL_COLS`] cells) with a style of its own in every cell
/// (24-bit colours and every attribute, alternating so that no two runs merge) and as much text
/// as a row may carry ([`MAX_TEXT_BYTES`]: clusters of a base and combining marks), in a first
/// part that also carries the longest title and working directory. It is one part and one
/// frame.
#[test]
fn a_screen_part_with_one_maximal_row_at_maximal_style_density_fits_one_frame() {
    use console_domain::limits::{
        MAX_PATH_BYTES, MAX_TERMINAL_COLS, MAX_TEXT_BYTES, MAX_TITLE_CHARS,
    };
    use console_protocol::common::MAX_FRAME_LEN;

    let cols = usize::from(MAX_TERMINAL_COLS);
    let every = [
        vt::Attrs::BOLD,
        vt::Attrs::DIM,
        vt::Attrs::ITALIC,
        vt::Attrs::CURLY_UNDERLINE,
        vt::Attrs::INVERSE,
        vt::Attrs::HIDDEN,
        vt::Attrs::STRIKEOUT,
    ]
    .into_iter()
    .fold(vt::Attrs::empty(), vt::Attrs::union);
    let styles = [
        vt::Style {
            fg: vt::Color::Rgb(255, 254, 253),
            bg: vt::Color::Rgb(252, 251, 250),
            attrs: every,
        },
        vt::Style {
            fg: vt::Color::Rgb(249, 248, 247),
            bg: vt::Color::Rgb(246, 245, 244),
            attrs: every,
        },
    ];
    // A cell is "é" and combining acute accents, two bytes each; some cells get one more accent,
    // so that the row holds exactly MAX_TEXT_BYTES.
    let marks = (MAX_TEXT_BYTES / cols - 2) / 2;
    let longer = (MAX_TEXT_BYTES - cols * (2 + 2 * marks)) / 2;
    let (mut text, mut runs) = (String::new(), Vec::new());
    for index in 0..cols {
        let accents = if index < longer { marks + 1 } else { marks };
        let cell: String =
            std::iter::once('é').chain(std::iter::repeat_n('\u{301}', accents)).collect();
        let start = u32::try_from(text.len()).unwrap();
        let len = u32::try_from(cell.len()).unwrap();
        runs.push(vt::StyleRun { start, len, cells: 1, wide: false, style: styles[index % 2] });
        text.push_str(&cell);
    }
    assert_eq!(text.len(), MAX_TEXT_BYTES);
    let size = TerminalSize::new(MAX_TERMINAL_COLS, 24).unwrap();
    let source = vt::ScreenUpdate {
        size: (MAX_TERMINAL_COLS, 24),
        full: false,
        rows: vec![(0, vt::Row { text, runs, wrapped: true })],
        cursor: vt::CursorState::default(),
        modes: vt::Modes::default(),
    };
    let mut update = convert::screen_update(RunId::new(), size, &source, None, None);
    update.reset = true;
    update.title = Some("\u{1F600}".repeat(MAX_TITLE_CHARS));
    update.cwd = Some(EnvPath::Host(std::path::PathBuf::from("p".repeat(MAX_PATH_BYTES))));
    let row = &update.rows[0].1;
    assert_eq!(row.text.text().len(), MAX_TEXT_BYTES, "the whole row is carried");
    assert_eq!(row.text.styles().len(), cols, "one style run per cell");

    let parts = convert::screen_parts(&update);
    assert_eq!(parts.len(), 1, "one row is never split");
    // `frame` panics if the message does not fit one frame.
    let (bytes, len) = frame(&host_message(HostBody::Screen(parts[0].clone())));
    assert!(len <= MAX_FRAME_LEN as u64, "{len} bytes");
    assert_eq!(bytes.len() as u64, len + HEADER_LEN as u64);
}

#[test]
fn a_resize_reaches_the_pseudoterminal_and_the_status() {
    let (mut world, _) = started(1);
    world.engine.receive(command(&HostCommand::Resize(size(100, 40))), 0, world.at()).unwrap();
    assert_eq!(world.engine.poll_action(), Some(Action::Resize(size(100, 40))));
    assert_eq!(world.engine.status().size, size(100, 40));
    assert_eq!(world.engine.emulator().unwrap().size(), (100, 40));
}

/// What a program sets before it asks in the tests below: a title and an icon name that are
/// shell commands, colours, the pen, a scroll region, and the cursor at row 5, column 10.
const PROGRAM_STATE: &[u8] = b"\x1b]2;$(touch /tmp/pwned)\x07\x1b]1;rm -rf ~\x07\
    \x1b]4;1;rgb:12/34/56\x07\x1b]10;#123456\x07\x1b[1;38;2;1;2;3m\x1b[2;20r\x1b[5;10H";

/// Spec §12.2, §15.2, Scenario O: the bytes the engine writes to the pseudoterminal for every
/// query of the policy table (`console_terminal` `replies.rs`): numbers and fixed text only,
/// nothing a program set, and in order.
#[test]
fn queries_are_answered_with_fixed_text_and_numbers_only() {
    let answered: &[(&[u8], &[u8])] = &[
        (b"\x1b[c", b"\x1b[?62;22c"),
        (b"\x1b[>c", b"\x1b[>1;0;0c"),
        (b"\x1b[=c", b"\x1bP!|00000000\x1b\\"),
        (b"\x1b[5n", b"\x1b[0n"),
        (b"\x1b[6n", b"\x1b[5;10R"),
        (b"\x1b[?6n", b"\x1b[?5;10;1R"),
        (b"\x1b[?2004$p", b"\x1b[?2004;2$y"),
        (b"\x1b[?u", b"\x1b[?0u"),
    ];
    let unanswered: &[&[u8]] = &[
        b"\x1b[21t",
        b"\x1b[20t",
        b"\x1b[14t",
        b"\x1b[18t",
        b"\x1bP$qm\x1b\\",
        b"\x1bP$qr\x1b\\",
        b"\x1bP+q544e\x1b\\",
        b"\x1b]4;1;?\x1b\\",
        b"\x1b]10;?\x07",
        b"\x1b]11;?\x07",
        b"\x1b]52;c;?\x07",
        b"\x1b]52;;?\x1b\\",
        b"\x1b]5522;type=read\x07",
        b"\x05",
        b"\x1b_Gi=1,a=q;AAAA\x1b\\",
    ];
    let mut pty = PROGRAM_STATE.to_vec();
    let mut expected = Vec::new();
    for (index, (query, reply)) in answered.iter().enumerate() {
        pty.extend_from_slice(query);
        expected.extend_from_slice(reply);
        // An unanswered query between every two answered ones: nothing of it in between.
        pty.extend_from_slice(unanswered[index % unanswered.len()]);
    }
    for query in unanswered {
        pty.extend_from_slice(query);
    }
    pty.extend_from_slice(b"\x1b[>q");
    expected.extend_from_slice(
        format!("\x1bP>|Console {}\x1b\\", env!("CARGO_PKG_VERSION")).as_bytes(),
    );
    let mut world = World::new(pty);
    world.connect(true, true);
    world.launch();
    world.settle();
    world.run_out();
    assert_eq!(world.written.escape_ascii().to_string(), expected.escape_ascii().to_string());
    assert!(world.clipboard.is_empty(), "a clipboard read is no request");
}

/// The text a test's `OSC 52` writes, base64-encoded: "hello".
const HELLO: &str = "aGVsbG8=";

/// A write of the test's kernel's run, as the daemon receives it.
fn clipboard_write(world: &World, clipboard: bool, primary: bool, text: &str) -> ClipboardWrite {
    ClipboardWrite { run: Some(world.run), clipboard, primary, text: text.into() }
}

/// Spec §5.6, §12.2, host.md "Clipboard (1.2)": an OSC 52 read is never answered. A write waits
/// for the daemon's verdict on the connection: held until one arrives; on undecided it is the
/// question, and only the latest later write is held (whole even when it spans many reads);
/// on allow the held write goes, then every later one; after deny none. Nothing of it reaches
/// the emulator, and nothing is written to the pseudoterminal.
#[test]
fn clipboard_reads_are_denied_and_writes_wait_for_the_daemons_verdict() {
    let mut world = World::new(format!("\x1b]52;c;?\x07\x1b]52;c;{HELLO}\x07").into_bytes());
    world.connect(true, true);
    world.launch();
    world.settle();
    world.run_out();
    assert!(world.clipboard.is_empty(), "no verdict heard on this connection yet");
    assert_eq!(world.engine.clipboard.held(), Some(&clipboard_write(&world, true, false, "hello")));

    world.clipboard_verdict(ClipboardVerdict::Undecided);
    assert_eq!(world.clipboard, [clipboard_write(&world, true, false, "hello")], "the question");
    // While the question is open: a long write spans many reads and is held whole; a later one
    // replaces it; nothing more is reported.
    let long = "QUFB".repeat(150_000);
    world.pty.extend_from_slice(format!("\x1b]52;p;{long}\x1b\\").as_bytes());
    world.run_out();
    let held = clipboard_write(&world, false, true, &"A".repeat(450_000));
    assert_eq!(world.engine.clipboard.held(), Some(&held));
    world.pty.extend_from_slice(b"\x1b]52;c;c2Vjb25k\x07");
    world.run_out();
    assert_eq!(
        world.engine.clipboard.held(),
        Some(&clipboard_write(&world, true, false, "second"))
    );
    assert_eq!(world.clipboard.len(), 1, "one question until the verdict");

    world.clipboard_verdict(ClipboardVerdict::Allow);
    assert_eq!(world.engine.clipboard.held(), None);
    world.pty.extend_from_slice(format!("\x1b]52;c;{HELLO}\x07").as_bytes());
    world.run_out();
    assert_eq!(
        world.clipboard[1..],
        [
            clipboard_write(&world, true, false, "second"),
            clipboard_write(&world, true, false, "hello")
        ],
        "the held write, then every write"
    );

    world.clipboard_verdict(ClipboardVerdict::Deny);
    let count = world.clipboard.len();
    world.pty.extend_from_slice(format!("\x1b]52;c;{HELLO}\x07\x1b]52;c;?\x07").as_bytes());
    // Longer than the limit: dropped whole by the scanner, never shown.
    let over = "QUFB".repeat(osc::CLIPBOARD_OSC_LIMIT / 4 + 1);
    world.pty.extend_from_slice(format!("\x1b]52;c;{over}\x07after").as_bytes());
    world.run_out();
    assert_eq!(world.clipboard.len(), count, "denied: nothing is passed on");
    assert!(world.written.is_empty(), "nothing is ever answered");
    assert_eq!(world.engine.scanner.buffered(), 0);
    let screen: Vec<String> =
        (0..24).map(|row| world.engine.emulator().unwrap().row(row).text).collect();
    assert!(screen.iter().any(|row| row == "after"), "{screen:?}");
    assert!(!screen.iter().any(|row| row.contains("QUFB")), "nothing of it is shown");
}

/// Host.md "Clipboard (1.2)": a deny drops the held write and every later one; a verdict that
/// comes before any write (the daemon's setting) holds from the start. The host keeps no
/// verdict across connections: after a new daemon connects (a restart, which asks again)
/// writes are held until it tells its verdict, and a write let through but not sent when the
/// connection ended waits for that verdict too.
#[test]
fn a_deny_drops_the_held_write_and_a_new_connection_forgets_the_verdict() {
    let two = format!("\x1b]52;c;{HELLO}\x07\x1b]52;c;c2Vjb25k\x07");
    let mut world = World::new(two.clone().into_bytes());
    world.connect(true, true);
    world.clipboard_verdict(ClipboardVerdict::Undecided);
    world.launch();
    world.settle();
    world.run_out();
    assert_eq!(world.clipboard, [clipboard_write(&world, true, false, "hello")]);
    assert!(world.engine.clipboard.held().is_some());
    world.clipboard_verdict(ClipboardVerdict::Deny);
    assert_eq!(world.engine.clipboard.held(), None);
    world.pty.extend_from_slice(two.as_bytes());
    world.run_out();
    assert_eq!(world.clipboard.len(), 1, "nothing after the deny");

    // A new daemon: the deny is forgotten; the write waits for its verdict, which allows.
    world.connect(true, false);
    world.pty.extend_from_slice(format!("\x1b]52;c;{HELLO}\x07").as_bytes());
    world.run_out();
    assert_eq!(world.clipboard.len(), 1, "no verdict heard on the new connection");
    world.clipboard_verdict(ClipboardVerdict::Allow);
    assert_eq!(world.clipboard[1..], [clipboard_write(&world, true, false, "hello")]);

    // Let through, then the connection ends before it is sent: it waits for the next verdict.
    world.pty.extend_from_slice(b"\x1b]52;c;c2Vjb25k\x07");
    world.feed(64 * 1024);
    assert!(!world.engine.clipboard_out.is_empty(), "let through, not sent");
    world.connect(true, false);
    assert_eq!(
        world.engine.clipboard.held(),
        Some(&clipboard_write(&world, true, false, "second"))
    );
    assert_eq!(world.clipboard.len(), 2);
    world.clipboard_verdict(ClipboardVerdict::Allow);
    assert_eq!(world.clipboard[2..], [clipboard_write(&world, true, false, "second")]);

    let mut world = World::new(two.into_bytes());
    world.connect(true, true);
    world.clipboard_verdict(ClipboardVerdict::Allow);
    world.launch();
    world.settle();
    world.run_out();
    assert_eq!(world.clipboard.len(), 2, "allowed from the start: every write is reported");
}

/// Host.md "Clipboard (1.2)": the question (W1) is let through but not sent yet, a newer write
/// (W2) is held behind it, and the connection ends: the next connection's verdict sees only
/// W2, the newest.
#[test]
fn a_disconnect_keeps_only_the_newest_unsent_write() {
    let mut world = World::new(Vec::new());
    world.connect(true, true);
    world.clipboard_verdict(ClipboardVerdict::Undecided);
    world.launch();
    world.settle_until(|world| world.store.started.is_some());
    let two = format!("\x1b]52;c;{HELLO}\x07\x1b]52;c;c2Vjb25k\x07");
    world.pty.extend_from_slice(two.as_bytes());
    // Fed, not sent.
    world.feed(64 * 1024);
    let second = clipboard_write(&world, true, false, "second");
    assert_eq!(world.engine.clipboard_out.len(), 1, "W1, the question, waits to be sent");
    assert_eq!(world.engine.clipboard.held(), Some(&second));
    world.connect(true, false);
    assert!(world.engine.clipboard_out.is_empty());
    assert_eq!(world.engine.clipboard.held(), Some(&second), "only W2");
    assert!(world.clipboard.is_empty());
    world.clipboard_verdict(ClipboardVerdict::Undecided);
    assert_eq!(world.clipboard, [second], "W2 is the question now");
}

/// A program that writes the clipboard between every two lines it prints, under allow: every
/// line still arrives, in order (a write waiting for credit never holds output back: the engine
/// takes no output while output waits to be sent); the daemon's window is never overrun (the
/// test daemon's link would fail); the writes that arrive are in order and end with the last.
#[test]
fn a_looping_clipboard_writer_never_starves_output_or_overruns_the_window() {
    let mut pty = Vec::new();
    let mut lines = Vec::new();
    for n in 0..3_000 {
        let line = format!("line {n:06}");
        let write = base64(format!("w{n}").as_bytes());
        pty.extend_from_slice(format!("\x1b]52;c;{write}\x07{line}\r\n").as_bytes());
        lines.push(line);
    }
    let mut world = World::new(pty);
    world.connect(true, true);
    world.clipboard_verdict(ClipboardVerdict::Allow);
    world.launch();
    world.settle_until(|world| world.store.started.is_some());
    world.finish();
    assert_eq!(world.store.lines, lines, "every line, in order");
    let numbers: Vec<u32> =
        world.clipboard.iter().map(|write| write.text[1..].parse().unwrap()).collect();
    assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]), "{numbers:?}");
    assert_eq!(numbers.last(), Some(&2_999), "the last write arrives");
}

/// Host.md "Clipboard (1.2)": a daemon below 1.2 gets no write (the host holds the newest one,
/// nothing more), and a `clipboard_decision` on such a connection breaks the protocol.
#[test]
fn a_daemon_below_1_2_gets_no_clipboard_write() {
    let two = format!("\x1b]52;c;{HELLO}\x07\x1b]52;c;c2Vjb25k\x07");
    let mut world = World::new(two.into_bytes());
    world.reconnect_as(DaemonIdentity {
        supported: vec![console_protocol::host::V1_1],
        ..identity()
    });
    world.link.resume(0).unwrap();
    world.pump_daemon();
    world.launch();
    world.settle();
    world.run_out();
    assert!(world.store.started.is_some(), "the kernel runs");
    assert!(world.clipboard.is_empty());
    assert_eq!(
        world.engine.clipboard.held(),
        Some(&clipboard_write(&world, true, false, "second"))
    );
    let decision = console_protocol::host::clipboard_decision(ClipboardVerdict::Allow);
    let decision = message(pb::daemon_message::Body::ClipboardDecision(decision));
    assert!(world.engine.receive(decision, 2, world.at()).is_err());
}

/// Spec §9.4, §12.2, Scenario O: kitty graphics commands that name a file, a temporary file, or
/// shared memory are rejected; direct transmissions of any length are discarded chunk by chunk,
/// with at most one chunk held; none is answered, and a file a command names is untouched.
#[test]
fn kitty_graphics_commands_read_nothing_and_are_never_answered() {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir()
        .join(format!("tty-graphics-protocol-engine-{}-{n}.rgb", std::process::id()));
    std::fs::write(&path, [7u8, 8, 9]).unwrap();
    let named = base64(path.to_string_lossy().as_bytes());
    let mut pty = Vec::new();
    for medium in ["f", "t", "s"] {
        pty.extend_from_slice(
            format!("\x1b_Gi=4{medium},a=T,t={medium},f=24,s=1,v=1;{named}\x1b\\").as_bytes(),
        );
    }
    pty.extend_from_slice(b"\x1b_Gi=9,a=q,s=1,v=1,f=24;AAAA\x1b\\");
    // 8 MiB of direct transmission in chunks of 4 KiB of base64, and one chunk over the limit.
    let chunk = "A".repeat(4096);
    pty.extend_from_slice(format!("\x1b_Ga=T,f=24,s=2048,v=1024,m=1;{chunk}\x1b\\").as_bytes());
    for _ in 0..2048 {
        pty.extend_from_slice(format!("\x1b_Gm=1;{chunk}\x1b\\").as_bytes());
    }
    pty.extend_from_slice(format!("\x1b_Gm=1;{}\x1b\\", "A".repeat(16 * 1024)).as_bytes());
    pty.extend_from_slice(b"\x1b_Gm=0;\x1b\\after\r\n");
    let mut world = World::new(pty);
    world.connect(true, true);
    world.launch();
    world.settle();
    // At most one chunk is ever held.
    let bound =
        console_terminal::ScanLimits::default().max_apc_payload + console_terminal::SCAN_OVERHEAD;
    while world.fed < world.pty.len() {
        world.settle();
        if world.feed(4096) == 0 {
            world.settle();
            assert!(world.feed(4096) > 0, "the engine stopped taking output");
        }
        assert!(world.engine.scanner.buffered() <= bound);
    }
    world.finish();
    assert_eq!(world.store.lines, ["after"]);
    assert!(world.written.is_empty(), "no command is answered");
    assert_eq!(std::fs::read(&path).unwrap(), [7, 8, 9], "the file is untouched");
    std::fs::remove_file(&path).unwrap();
}

/// Standard base64 with padding (RFC 4648), for the tests' payloads.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let word = chunk.iter().fold(0u32, |word, &byte| word << 8 | u32::from(byte))
            << (8 * (3 - chunk.len()));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(char::from(ALPHABET[(word >> (18 - 6 * index) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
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
    /// A new daemon connects. It resumes from what it acknowledged or from everything it
    /// stored, and its store forgets what lies beyond that point (`truncate`) or keeps it; or
    /// it stops at a stage of the handshake and hangs or closes (`stop`).
    Reconnect {
        from_acked: bool,
        truncate: bool,
        stop: Option<(u8, bool)>,
    },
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
        2 => (any::<bool>(), any::<bool>(), proptest::option::of((0u8..4, any::<bool>())))
            .prop_map(|(from_acked, truncate, stop)| Step::Reconnect { from_acked, truncate, stop }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// Spec §6.3, §6.5, §6.6, §6.8, §10.2, §10.3: whatever the interleaving of output,
    /// deliveries, acknowledgements, credit, input, resizes, the kernel's exit, the end of its
    /// output, and reconnects at any point (resuming from what was acknowledged or stored, with
    /// a store that keeps or forgets what lies beyond, or stopping during the handshake), the
    /// daemon ends with every line once and in order, every input event is written at most once
    /// and in order, credit and the budget are never exceeded, and screens flow only while
    /// watched.
    #[test]
    fn order_no_loss_no_duplicate_credit_and_budget_hold_across_reconnects(
        count in 1usize..1500,
        steps in proptest::collection::vec(step(), 1..400),
        exit_at in proptest::option::of(0usize..400),
        close_at in proptest::option::of(0usize..400),
    ) {
        let (mut world, lines) = started(count);
        // Every text is sent once by `Input` (and again, with the same number, by
        // `RepeatInput`); its sequence number is what the host orders by.
        let mut sequence_of: BTreeMap<String, u64> = BTreeMap::new();
        let mut last: Option<(u64, String)> = None;
        let mut next_text = 0usize;
        for (index, step) in steps.into_iter().enumerate() {
            if exit_at == Some(index) {
                world.kernel_exits();
            }
            if close_at == Some(index) {
                world.close_pty();
            }
            match step {
                Step::Feed(max) => { world.feed(max); }
                Step::ToDaemon(count) => world.deliver_to_daemon(count),
                Step::ToHost(count) => world.deliver_to_host(count),
                Step::Ack => world.ack(),
                Step::ReturnCredit => world.return_credit(),
                Step::Writes => world.complete_writes(),
                Step::Tick(ms) => world.tick(ms),
                Step::Watch(watch) => world.watch(watch),
                Step::Input if !world.daemon_gone => {
                    let text = format!("<{next_text}>");
                    if let Ok(seq) = world.link.input(world.run, InputEvent::Text(text.clone())) {
                        sequence_of.insert(text.clone(), seq);
                        next_text += 1;
                        last = Some((seq, text));
                        world.pump_daemon();
                    }
                }
                Step::RepeatInput if !world.daemon_gone => {
                    // A daemon repeats an event under its number, also on a later connection.
                    if let Some((seq, text)) = last.clone()
                        && world.link.input_with_seq(world.run, seq, InputEvent::Text(text)).is_ok()
                    {
                        world.pump_daemon();
                    }
                }
                Step::Input | Step::RepeatInput => {}
                Step::Resize(cols, rows) if !world.daemon_gone => {
                    world.link.command(&HostCommand::Resize(size(cols, rows))).unwrap();
                    world.pump_daemon();
                }
                Step::Resize(..) => {}
                Step::Reconnect { from_acked, truncate, stop: None } => {
                    world.connect(from_acked, truncate);
                }
                Step::Reconnect { stop: Some((stage, closes)), .. } => {
                    world.reconnect_partly(stage, closes);
                }
            }
            world.pump_host();
            world.check_invariants();
        }
        if world.daemon_gone {
            world.connect(true, true);
        }
        let cut_short = world.closed;
        world.settle();
        world.finish();
        // Every line the terminal received, once and in order: all of them, or those before
        // its output ended.
        if !cut_short {
            prop_assert_eq!(&world.store.lines, &lines);
        }
        prop_assert_eq!(&world.store.lines, &lines_of(&world.pty[..world.fed]));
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

/// Spec §10.3: "Binary or pathological output never causes unbounded allocation; invalid UTF-8
/// is replaced at decode time." Bytes that are not UTF-8 arrive as U+FFFD between the text
/// around them.
#[test]
fn invalid_utf8_is_replaced_and_the_text_around_it_kept() {
    let bytes = b"ok \xff\xfe bad \xc3( end \xe2\x82\r\nnext\r\n".to_vec();
    let (mut world, _) = started_with(bytes, Vec::new());
    world.finish();
    let first = &world.store.lines[0];
    assert!(first.starts_with("ok "), "{first:?}");
    assert!(first.contains('\u{FFFD}'), "{first:?}");
    assert!(first.contains(" bad "), "{first:?}");
    assert!(first.contains("( end"), "{first:?}");
    assert_eq!(world.store.lines[1], "next");
}

/// Spec §10.3: a line far longer than a segment and an escape sequence of a megabyte are taken
/// in bounded pieces: within the budget at every step (the world checks it), every segment at
/// most 16 KiB of text, no character of the long line lost, and the text after them arrives.
#[test]
fn a_line_without_end_and_a_megabyte_escape_sequence_are_taken_in_bounded_pieces() {
    const LONG: usize = 4 << 20;
    let mut bytes = vec![b'y'; LONG];
    bytes.extend_from_slice(b"\r\n\x1b]2;");
    bytes.extend(std::iter::repeat_n(b't', 1 << 20));
    bytes.extend_from_slice(b"\x1b\\after\r\n");
    let (mut world, _) = started_with(bytes, Vec::new());
    world.finish();
    let lines = &world.store.lines;
    let limit = console_domain::limits::MAX_TEXT_BYTES;
    assert!(lines.iter().all(|line| line.len() <= limit), "a segment over {limit} bytes");
    let ys: usize = lines.iter().map(|line| line.bytes().filter(|b| *b == b'y').count()).sum();
    assert_eq!(ys, LONG, "every character of the long line");
    assert!(lines.len() > LONG / limit, "the long line is carried in segments");
    assert_eq!(lines.last().map(String::as_str), Some("after"), "{:?}", lines.last());
}

/// Pathological pieces of output: arbitrary bytes (mostly not UTF-8), a line without end,
/// an escape sequence that does not end, thousands of parameters, broken multi-byte
/// characters.
fn pathological_part() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..2048),
        (0usize..40_000).prop_map(|n| vec![b'x'; n]),
        (0usize..8192).prop_map(|n| {
            let mut bytes = b"\x1b]0;".to_vec();
            bytes.extend(std::iter::repeat_n(b'a', n));
            bytes
        }),
        (0usize..4000).prop_map(|n| {
            let mut bytes = b"\x1b[".to_vec();
            for _ in 0..n {
                bytes.extend_from_slice(b"7;");
            }
            bytes
        }),
        Just(b"\xff\xfe\xc3(\xe2\x82\xf0\x9f\x98".to_vec()),
        Just(b"\r\n".to_vec()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// Spec §10.3, §6.3: whatever the output, the engine takes all of it within its budget (the
    /// world checks the budget and the credit at every step), the session ends normally, and
    /// every line is valid text of at most one segment.
    #[test]
    fn pathological_output_is_taken_within_the_budget_as_bounded_valid_text(
        parts in proptest::collection::vec(pathological_part(), 1..24),
    ) {
        let (mut world, _) = started_with(parts.concat(), Vec::new());
        world.finish();
        let limit = console_domain::limits::MAX_TEXT_BYTES;
        for line in &world.store.lines {
            prop_assert!(line.len() <= limit, "a segment of {} bytes", line.len());
        }
    }
}

/// [`Shown`] fed one byte at a time by the rules of its states: the reference for its runs.
fn shown_by_bytes(bytes: &[u8]) -> (Escape, Vec<u8>, u64, bool) {
    let (mut state, mut tail, mut count, mut any) = (Escape::Ground, Vec::new(), 0u64, false);
    for &byte in bytes {
        state = match state {
            Escape::Ground if byte == 0x1b => Escape::Esc,
            Escape::Ground => {
                if is_shown(byte) {
                    any = true;
                    count += 1;
                    tail.push(byte);
                    if tail.len() > SHOWN_TAIL {
                        tail.remove(0);
                    }
                }
                Escape::Ground
            }
            other => Shown::step(other, byte),
        };
    }
    (state, tail, count, any)
}

/// Bytes of terminal output: text, controls, and escape sequences of every kind.
fn shown_bytes() -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![
        proptest::collection::vec(any::<u8>(), 0..80),
        Just(b"\x1b[2J".to_vec()),
        Just(b"\x1b]0;title\x07".to_vec()),
        Just(b"\x1b]8;;x\x1b\\".to_vec()),
        Just(b"\x1b(B".to_vec()),
        Just(b"\x1bP1$r\x1b\\".to_vec()),
        Just(b"0123456789 abcdefghijklmnopqrstuvwxyz\r\n".to_vec()),
        Just("\u{e9}\u{4e2d}\t\x08\x07\x0b".as_bytes().to_vec()),
    ];
    proptest::collection::vec(piece, 0..24).prop_map(|pieces| pieces.concat())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// The shown-text tracker of Prompt-level kernels counts, keeps, and parses exactly as its
    /// rules taken one byte at a time say, however the stream is cut into feeds (it takes the
    /// text between escape sequences a run at a time).
    #[test]
    fn shown_text_is_tracked_alike_however_the_stream_is_cut(
        bytes in shown_bytes(),
        cuts in proptest::collection::vec(any::<prop::sample::Index>(), 0..6),
    ) {
        let (state, tail, count, any_shown) = shown_by_bytes(&bytes);
        let mut at: Vec<usize> = cuts.iter().map(|cut| cut.index(bytes.len() + 1)).collect();
        at.extend([0, bytes.len()]);
        at.sort_unstable();
        let mut shown = Shown::default();
        let mut reported = false;
        for pair in at.windows(2) {
            reported |= shown.feed(&bytes[pair[0]..pair[1]]);
        }
        prop_assert_eq!(shown.state, state);
        prop_assert_eq!(shown.tail.iter().copied().collect::<Vec<u8>>(), tail);
        prop_assert_eq!(shown.count, count);
        prop_assert_eq!(reported, any_shown);
    }
}

// --- CROP (host protocol 1.3; host.md "Rich output (1.3)", ADR-115) ----------------------------

/// A valid text item as the host's endpoint hands it over (no run yet: the engine sets it).
fn crop_item(text: &str) -> CropItem {
    CropItem {
        id: console_domain::ids::ItemId::new(),
        run: None,
        kind: "console.text".into(),
        schema_version: 1,
        fallback_text: text.into(),
        payload: "{}".into(),
        state: console_domain::item::ItemState::Ok,
        assets: Vec::new(),
        producer_pid: Some(4242),
        at: Timestamp(7),
    }
}

/// An item submitted during the run goes to that run, after its `run_started` and before the
/// end of its kernel (a Raw run's end); an asset part goes into the sequence as it is; an item
/// the host finds invalid reaches the daemon as an error item, never refused. Every one of them
/// is acknowledged, and the session ends.
#[test]
fn items_of_a_run_follow_its_start_and_precede_its_end() {
    let (mut world, _) = started(10);
    assert_eq!(world.engine.crop_gate(), CropGate::Open);
    let part = CropAssetPart {
        asset: console_domain::ids::AssetId::new(),
        offset: 0,
        data: vec![1, 2, 3],
        size: 3,
        media_type: "image/png".into(),
    };
    assert_eq!(world.engine.crop(CropMessage::AssetPart(part), world.at()), CropTaken::Part);
    let item = crop_item("parse\t12.4");
    let taken = world.engine.crop(CropMessage::Item(item.clone()), world.at());
    assert_eq!(taken, CropTaken::Item(console_domain::item::ItemState::Ok));
    let bad = CropItem { kind: "Not A Kind".into(), ..crop_item("a\u{7}b") };
    let taken = world.engine.crop(CropMessage::Item(bad), world.at());
    assert!(matches!(taken, CropTaken::Item(console_domain::item::ItemState::Error(_))));
    world.finish();
    let started = world.store.started.expect("the run started");
    assert_eq!(world.crops.len(), 3);
    for (seq, _) in &world.crops {
        assert!(*seq > started && *seq < world.store.ended, "{seq}: inside the run");
    }
    let CropReceipt::Store(CropMessage::Item(stored)) = &world.crops[1].1 else {
        panic!("the item is stored: {:?}", world.crops[1].1)
    };
    assert_eq!(stored.run, Some(world.run), "the run in progress");
    assert_eq!((stored.id, stored.producer_pid), (item.id, Some(4242)));
    let CropReceipt::Store(CropMessage::Item(error)) = &world.crops[2].1 else {
        panic!("an invalid item arrives as an error item")
    };
    assert_eq!((error.kind.as_str(), error.fallback_text.as_str()), ("console.error", "ab"));
    assert!(matches!(error.state, console_domain::item::ItemState::Error(_)));
}

/// Host.md "Versions": below 1.3 nothing a producer submits enters the reliable sequence, and
/// the endpoint answers "unavailable"; a host that holds an unacknowledged CROP message accepts
/// only a daemon of 1.3 or later.
#[test]
fn below_1_3_crop_is_unavailable_and_a_host_holding_crop_refuses_such_a_daemon() {
    let old = || DaemonIdentity { supported: vec![console_protocol::host::V1_2], ..identity() };
    let mut world = World::new(Vec::new());
    assert_eq!(world.engine.crop_gate(), CropGate::Unavailable, "no daemon heard yet");
    world.reconnect_as(old());
    world.link.resume(0).unwrap();
    world.pump_daemon();
    world.launch();
    world.settle_until(|world| world.store.started.is_some());
    assert_eq!(world.engine.crop_gate(), CropGate::Unavailable);
    let next = world.engine.status().next_seq;
    let taken = world.engine.crop(CropMessage::Item(crop_item("x")), world.at());
    assert_eq!(taken, CropTaken::Unavailable);
    assert_eq!(world.engine.status().next_seq, next, "nothing entered the sequence");

    // A daemon of 1.3: CROP flows. Its item stays unacknowledged when it goes away.
    world.connect(true, false);
    assert_eq!(world.engine.crop_gate(), CropGate::Open);
    world.engine.crop(CropMessage::Item(crop_item("held")), world.at());
    world.pump_host();
    world.engine.disconnected();
    assert_eq!(world.engine.crop_gate(), CropGate::Open, "the last connection carried CROP");
    let (_, verdict) = world.answer_hello(old());
    assert!(verdict.is_err(), "a daemon below 1.3 is refused while CROP waits: {verdict:?}");
    // A daemon of 1.3 gets the item again, and once it is acknowledged 1.2 is fine.
    world.connect(true, false);
    world.settle();
    assert!(world.crops.iter().any(|(_, receipt)| matches!(
        receipt,
        CropReceipt::Store(CropMessage::Item(item)) if item.fallback_text == "held"
    )));
    let (_, verdict) = world.answer_hello(old());
    assert!(verdict.is_ok(), "nothing of CROP is held any more: {verdict:?}");
}

/// While the 8 MB budget has no room for one more message, the endpoint waits (and with it the
/// producer).
#[test]
fn the_endpoint_waits_while_the_budget_is_full() {
    let (mut world, _) = started(1);
    let big = "x".repeat(900_000);
    let mut taken = 0;
    while world.engine.crop_gate() == CropGate::Open {
        world.engine.crop(CropMessage::Item(crop_item(&big)), world.at());
        taken += 1;
        assert!(taken < 20, "the budget never filled");
    }
    assert_eq!(world.engine.crop_gate(), CropGate::Wait);
    assert!(world.engine.unacked_bytes() <= HOST_UNACKED_BUDGET);
    world.settle();
    assert_eq!(world.engine.crop_gate(), CropGate::Open, "acknowledged: room again");
    assert_eq!(world.crops.len(), taken);
}

/// Host.md "Paths and links (1.3)": a session that is no WSL2 session answers a path or link
/// question UNAVAILABLE at once, unreliably, with its `req`.
#[test]
fn a_link_question_is_answered_unavailable_at_once() {
    let (mut world, _) = started(1);
    let question = pb::ResolveLink { req: 11, uri: "file:///tmp/notes.txt".into() };
    let question = message(pb::daemon_message::Body::ResolveLink(question));
    world.engine.receive(question, 0, world.at()).unwrap();
    let answer = std::iter::from_fn(|| world.engine.poll_message())
        .map(|frame| decoded(&frame).0)
        .find_map(|message| match message.body {
            Some(pb::host_message::Body::LinkResolved(answer)) => Some((message.seq, answer)),
            _ => None,
        })
        .expect("an answer");
    assert_eq!(answer.0, 0, "not reliable");
    let answer = console_protocol::host::LinkAnswer::try_from(answer.1).unwrap();
    assert_eq!(answer.req, 11);
    assert_eq!(answer.resolution, console_protocol::host::Resolution::Unavailable);
}

/// Spec §6.6 `Lost`, §6.8 "WSL VM shutdown": a lost kernel ends the session with `kernel_lost`
/// (host 1.3) after every line it wrote, and a daemon of 1.3 is the only one the host accepts
/// until that is acknowledged.
#[test]
fn a_lost_kernel_ends_with_kernel_lost_after_its_output() {
    use console_domain::kernel::LostReason;
    let (mut world, lines) = started(50);
    world.run_out();
    world.engine.kernel_lost(LostReason::WslStopped, world.at());
    world.engine.pty_closed(world.at());
    world.closed = true;
    world.pump_host();
    world.engine.disconnected();
    let old = DaemonIdentity { supported: vec![console_protocol::host::V1_2], ..identity() };
    let (_, verdict) = world.answer_hello(old);
    assert!(verdict.is_err(), "a daemon below 1.3 is refused while kernel_lost waits");
    world.connect(true, false);
    world.settle_until(|world| world.engine.is_done());
    assert_eq!(world.store.lost, Some(LostReason::WslStopped));
    assert_eq!(world.store.exit, None, "lost, not exited");
    assert_eq!(world.store.lines, lines, "every line before the end");
    assert_eq!(world.store.ended, world.engine.status().next_seq - 1, "the last message");
}

/// A daemon below 1.3 cannot read `kernel_lost`: to it a lost kernel ended with an unknown exit.
#[test]
fn to_a_daemon_below_1_3_a_lost_kernel_exited_unknown() {
    use console_domain::kernel::LostReason;
    let old = || DaemonIdentity { supported: vec![console_protocol::host::V1_2], ..identity() };
    let mut world = World::new(Vec::new());
    world.reconnect_as(old());
    world.link.resume(0).unwrap();
    world.pump_daemon();
    world.launch();
    world.settle_until(|world| world.store.started.is_some());
    world.engine.kernel_lost(LostReason::WslStopped, world.at());
    world.close_pty();
    world.settle_until(|world| world.engine.is_done());
    assert_eq!(world.store.exit, Some(KernelExit::Unknown));
    assert_eq!(world.store.lost, None);
}
