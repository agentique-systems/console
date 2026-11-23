//! Tests for the host protocol: reliable sequence and resume after a daemon restart, credit,
//! typed events and commands on the wire (spec §6.3, §6.5, §6.8, §10.2, §10.4).

use std::path::PathBuf;

use console_domain::clipboard::ClipboardVerdict;
use console_domain::completion::CompletionItem;
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::CellId;
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers, NamedKey};
use console_domain::limits::MAX_CROP_MESSAGE_BYTES;
use console_domain::output::StyledText;
use prost::Message;

use super::*;
use crate::common::handshake::{accept_hello, hello};
use crate::version::negotiate;

fn reliable(seq: u64, body: HostBody) -> pb::HostMessage {
    pb::HostMessage { seq, body: Some(body) }
}

fn events() -> Vec<HostEvent> {
    let run = RunId::new();
    let cwd = Some(EnvPath::Host(PathBuf::from("C:\\src")));
    let line = LogicalLine::segment(StyledText::plain("Compiling api v1.4.0").unwrap(), 20, false);
    vec![
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: cwd.clone(), wsl: None },
        HostEvent::RunStarted { run, at: Timestamp(10), cwd: cwd.clone(), type_ahead_discarded: 5 },
        HostEvent::Output {
            stream: OutputStream::Run(run),
            first_line: 0,
            lines: vec![line.clone(), LogicalLine::cleared(), line.clone()],
            at: Timestamp(11),
        },
        HostEvent::Output {
            stream: OutputStream::Startup,
            first_line: 3,
            lines: vec![line.clone()],
            at: Timestamp(1),
        },
        HostEvent::Output {
            stream: OutputStream::Background(2),
            first_line: 0,
            lines: vec![line],
            at: Timestamp(30),
        },
        HostEvent::RunFinished {
            run,
            at: Timestamp(12),
            status: RunStatus::Failed(101),
            cwd,
            interactive: true,
        },
        HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(40) },
        HostEvent::SpawnFailed(FailureReason::AccessDenied),
        // Host 1.3: a WSL2 kernel's identity, a WSL2 kernel in fallback mode, a lost kernel.
        HostEvent::KernelHello {
            level: KernelLevel::Full,
            cwd: Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/dev".into() }),
            wsl: Some(WslKernel {
                identity: Some(WslIdentity { user: "dev".into(), shell: "/usr/bin/zsh".into() }),
                fallback: None,
            }),
        },
        HostEvent::KernelHello {
            level: KernelLevel::Raw,
            cwd: None,
            wsl: Some(WslKernel {
                identity: None,
                fallback: Some(WslFallbackReason::InstallDirNotPrivate),
            }),
        },
        HostEvent::KernelLost { reason: LostReason::WslStopped, at: Timestamp(50) },
    ]
}

#[test]
fn host_events_round_trip_and_are_the_reliable_messages() {
    for (seq, event) in (1u64..).zip(events()) {
        let body = HostBody::from(&event);
        assert!(is_reliable(&body));
        assert_eq!(ends_session(&body), event.ends_session(), "{event:?}");
        let message = reliable(seq, body);
        assert_eq!(check_host_message(&message), Ok(()));
        let decoded = pb::HostMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        assert_eq!(HostEvent::try_from(decoded.body.unwrap()), Ok(event));
    }
}

#[test]
fn reliable_messages_carry_a_sequence_number_and_others_do_not() {
    let event = HostBody::from(&HostEvent::SpawnFailed(FailureReason::Other));
    assert!(check_host_message(&reliable(0, event.clone())).is_err());
    let credit = HostBody::Credit(pb::Credit { bytes: 1 });
    assert!(!is_reliable(&credit));
    assert!(check_host_message(&reliable(5, credit.clone())).is_err());
    assert_eq!(check_host_message(&reliable(0, credit)), Ok(()));
    assert!(check_host_message(&pb::HostMessage { seq: 0, body: None }).is_err());
    assert!(HostEvent::try_from(HostBody::Status(pb::HostStatus::default())).is_err());
}

#[test]
fn a_fallback_run_is_named_only_to_hosts_of_1_1() {
    // A 1.0 host's launch rule refuses a `raw_run` on a Full launch; it never falls back.
    let full = LaunchSpec {
        env: ExecEnv::Host,
        program: "pwsh".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let raw = LaunchSpec { program: "python".into(), level: KernelLevel::Raw, ..full.clone() };
    let (size, run) = (TerminalSize::new(80, 24).unwrap(), RunId::new());
    assert!(supports_fallback(V1_1) && !supports_fallback(V1_0));
    let named = |launch: &LaunchSpec, version| match launch_command(
        launch.clone(),
        size,
        Some(run),
        version,
    ) {
        Ok(HostCommand::Launch { raw_run, .. }) => raw_run,
        other => panic!("{other:?}"),
    };
    assert_eq!(named(&full, V1_1), Some(run));
    assert_eq!(named(&full, V1_0), None);
    assert_eq!(named(&raw, V1_0), Some(run), "a Raw launch always names its run");
    assert_eq!(launch_command(raw, size, None, V1_1), Err(ConvertError::Missing("raw_run")));
    // What it builds for a 1.0 host decodes under the 1.0 rule too: no run on a Full launch.
    let for_old = launch_command(full, size, Some(run), V1_0).unwrap();
    let body = DaemonBody::try_from(&for_old).unwrap();
    let DaemonBody::Launch(wire) = body else { panic!("not a launch") };
    assert!(wire.raw_run.is_empty());
}

#[test]
fn a_kernel_that_falls_back_reports_raw_and_its_fallback_run() {
    // Spec §4.2 fallback (host 1.1): `kernel_hello` RAW, then `run_started` for the launch's
    // `raw_run`, which the host started itself.
    let run = RunId::new();
    for (seq, event) in (1u64..).zip([
        HostEvent::KernelHello { level: KernelLevel::Raw, cwd: None, wsl: None },
        HostEvent::RunStarted { run, at: Timestamp(3), cwd: None, type_ahead_discarded: 0 },
    ]) {
        let message = reliable(seq, HostBody::from(&event));
        let decoded = pb::HostMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        assert_eq!(HostEvent::try_from(decoded.body.unwrap()), Ok(event));
    }
}

#[test]
fn invalid_host_events_are_refused() {
    let running = HostBody::RunFinished(pb::RunFinished {
        run: RunId::new().to_bytes().to_vec(),
        status: crate::common::pb::RunStatus::Running as i32,
        ..Default::default()
    });
    assert!(HostEvent::try_from(running).is_err(), "a finished run has a final status");
    let burst_zero = HostBody::Output(pb::OutputLines {
        stream: Some(pb::OutputStream {
            stream: Some(pb::output_stream::Stream::BackgroundBurst(0)),
        }),
        ..Default::default()
    });
    assert_eq!(HostEvent::try_from(burst_zero), Err(ConvertError::OutOfRange("stream")));
}

#[test]
fn a_restarted_daemon_resumes_after_what_it_stored() {
    // Spec §6.8, §10.4: hosts resend what the daemon had not stored; nothing is applied twice and
    // a gap is an error.
    let mut daemon = ReliableReceiver::new(0);
    assert_eq!(daemon.receive(1), Ok(Delivery::New));
    assert_eq!(daemon.receive(2), Ok(Delivery::New));
    assert_eq!(daemon.receive(4), Err(SequenceGap { expected: 3, got: 4 }));
    assert_eq!(daemon.receive(0), Err(SequenceGap { expected: 3, got: 0 }));

    // The daemon dies after storing 1 but before acknowledging 2. The new daemon acknowledges
    // 1; the host resends 2 and 3 (it kept everything after its last acknowledgement).
    let mut restarted = ReliableReceiver::new(1);
    let resent = [2, 3];
    for seq in resent {
        assert_eq!(restarted.receive(seq), Ok(Delivery::New));
    }
    // Had the store already held 2, the resent 2 would be a duplicate.
    let mut ahead = ReliableReceiver::new(2);
    assert_eq!(ahead.receive(2), Ok(Delivery::Duplicate));
    assert_eq!(ahead.receive(3), Ok(Delivery::New));
    assert_eq!(ahead.last(), 3);
}

#[test]
fn credit_is_a_window_opened_once_and_returned_as_consumed() {
    // Spec §6.5, §10.3: outstanding credit never exceeds the window.
    let mut sender = Credit::new();
    assert!(!sender.try_spend(1), "no credit before the window opens");
    assert_eq!(sender.receive(64 * 1024), Err(CreditError::SmallWindow(64 * 1024)));
    let (mut receiver, initial) = Window::open(DAEMON_UNFLUSHED_BUDGET).unwrap();
    assert_eq!(initial, DAEMON_UNFLUSHED_BUDGET);
    sender.receive(initial).unwrap();
    assert_eq!(sender.window(), DAEMON_UNFLUSHED_BUDGET);

    let batch = 64 * 1024;
    let mut sent = 0;
    while sender.try_spend(batch) {
        receiver.received(batch).unwrap();
        sent += batch;
    }
    assert_eq!(sent, DAEMON_UNFLUSHED_BUDGET);
    assert_eq!(
        receiver.received(1),
        Err(CreditError::Overrun { window: DAEMON_UNFLUSHED_BUDGET, held: sent, len: 1 })
    );

    // The receiver returns exactly what it consumed, in any size.
    let grant = receiver.consumed(100);
    assert_eq!(grant, 100);
    sender.receive(grant).unwrap();
    assert!(sender.try_spend(100) && !sender.try_spend(1));
    receiver.received(100).unwrap();
    // Consuming everything returns the whole window, never more.
    let all = receiver.consumed(u64::MAX);
    assert_eq!(all, DAEMON_UNFLUSHED_BUDGET, "only what it held");
    sender.receive(all).unwrap();
    assert_eq!(sender.available(), DAEMON_UNFLUSHED_BUDGET);
    // A grant beyond the window is a protocol error.
    assert!(matches!(sender.receive(1), Err(CreditError::Overflow { .. })));
    assert_eq!(
        Window::open(MIN_WINDOW - 1).map(|_| ()),
        Err(CreditError::SmallWindow(MIN_WINDOW - 1))
    );
    assert_eq!(HOST_INPUT_WINDOW, MIN_WINDOW);
    assert_eq!(HOST_UNACKED_BUDGET, 8 * 1024 * 1024);
}

#[derive(Debug, Clone)]
enum Step {
    Send,
    DeliverData,
    DeliverGrant,
    Consume(u64),
    Reconnect,
}

fn step() -> impl proptest::strategy::Strategy<Value = Step> {
    use proptest::prelude::*;
    prop_oneof![
        4 => Just(Step::Send),
        3 => Just(Step::DeliverData),
        3 => Just(Step::DeliverGrant),
        3 => (0u64..=MIN_WINDOW).prop_map(Step::Consume),
        1 => Just(Step::Reconnect),
    ]
}

/// One direction of a connection: a sender with messages to send, data and grants in flight,
/// and a receiver that consumes at its own pace.
struct Link {
    window: u64,
    pending: std::collections::VecDeque<u64>,
    sender: Credit,
    receiver: Window,
    data: std::collections::VecDeque<u64>,
    grants: std::collections::VecDeque<u64>,
    delivered: usize,
}

impl Link {
    fn new(window: u64, messages: Vec<u64>) -> Self {
        let (receiver, initial) = Window::open(window).unwrap();
        Self {
            window,
            pending: messages.into(),
            sender: Credit::new(),
            receiver,
            data: std::collections::VecDeque::new(),
            grants: std::collections::VecDeque::from([initial]),
            delivered: 0,
        }
    }

    fn apply(&mut self, step: &Step) {
        match step {
            Step::Send => {
                if let Some(&len) = self.pending.front()
                    && self.sender.try_spend(len)
                {
                    self.pending.pop_front();
                    self.data.push_back(len);
                }
            }
            Step::DeliverData => {
                if let Some(len) = self.data.pop_front() {
                    self.receiver.received(len).unwrap();
                    self.delivered += 1;
                }
            }
            Step::DeliverGrant => {
                if let Some(grant) = self.grants.pop_front() {
                    self.sender.receive(grant).unwrap();
                }
            }
            Step::Consume(len) => {
                let grant = self.receiver.consumed(*len);
                if grant > 0 {
                    self.grants.push_back(grant);
                }
            }
            Step::Reconnect => {
                // In-flight data is resent on the new connection (reliable messages); grants
                // in flight are lost; the receiver consumes what it still holds before it opens
                // a new window; the sender starts without credit.
                for len in self.data.drain(..).rev() {
                    self.pending.push_front(len);
                }
                self.grants.clear();
                self.receiver.consumed(u64::MAX);
                let (receiver, initial) = Window::open(self.window).unwrap();
                self.receiver = receiver;
                self.grants.push_back(initial);
                self.sender = Credit::new();
            }
        }
    }

    /// Credit is conserved: what the sender may send, what is in flight, what the receiver
    /// holds, and what is being returned add up to the window, once it is open.
    fn check(&self) -> Result<(), proptest::test_runner::TestCaseError> {
        proptest::prop_assert!(self.receiver.held() <= self.window);
        proptest::prop_assert!(self.sender.available() <= self.window);
        let total = self.sender.available()
            + self.data.iter().sum::<u64>()
            + self.receiver.held()
            + self.grants.iter().sum::<u64>();
        proptest::prop_assert_eq!(total, self.window);
        Ok(())
    }
}

proptest::proptest! {
    /// Spec §6.5, §10.3: under any interleaving of sends, deliveries, consumption at any pace,
    /// and reconnects, outstanding credit never exceeds the window; and once the receiver keeps
    /// consuming, every message, up to a whole frame, is sent: the sender never stalls forever.
    #[test]
    fn credit_stays_within_its_window_and_never_stalls(
        large_window in proptest::prelude::any::<bool>(),
        messages in proptest::collection::vec(1u64..=MIN_WINDOW, 1..24),
        steps in proptest::collection::vec(step(), 0..200),
    ) {
        let window = if large_window { 3 * MIN_WINDOW } else { MIN_WINDOW };
        let count = messages.len();
        let mut link = Link::new(window, messages);
        for step in &steps {
            link.apply(step);
            link.check()?;
        }
        // From here on the receiver keeps up; a bounded number of rounds must finish the job.
        for _ in 0..4 * count + 4 {
            for step in [Step::DeliverGrant, Step::Send, Step::DeliverData, Step::Consume(u64::MAX)] {
                link.apply(&step);
                link.apply(&Step::DeliverGrant);
                link.check()?;
            }
        }
        proptest::prop_assert!(link.pending.is_empty() && link.data.is_empty(), "the sender stalled");
        proptest::prop_assert!(link.delivered >= count);
    }
}

#[test]
fn screens_and_resent_duplicates_never_exhaust_the_window() {
    // Consumed means: a screen applied to the relay's state, an output discarded as a duplicate.
    // Neither waits for a flush, so a stream of them flows even while nothing is flushed.
    let (mut daemon, initial) = Window::open(DAEMON_UNFLUSHED_BUDGET).unwrap();
    let mut host = Credit::new();
    host.receive(initial).unwrap();
    // The new daemon's store already holds everything the host resends: seq 1..=200.
    let mut sequence = ReliableReceiver::new(200);
    let run = RunId::new();
    let screen = HostBody::Screen(Default::default());
    let output = HostBody::from(&HostEvent::Output {
        stream: OutputStream::Run(run),
        first_line: 0,
        lines: Vec::new(),
        at: Timestamp(1),
    });
    let large = MIN_WINDOW / 2 + 1;
    for seq in 1..=200u64 {
        for (body, delivery) in [(&output, Some(sequence.receive(seq).unwrap())), (&screen, None)] {
            assert!(host.try_spend(large), "the window ran dry at seq {seq}");
            daemon.received(large).unwrap();
            assert_eq!(host_data_consumption(body, delivery), Some(Consumption::Now));
            host.receive(daemon.consumed(large)).unwrap();
        }
    }
    assert_eq!(daemon.held(), 0);
    // A new output waits for its flush; control uses no credit.
    assert_eq!(host_data_consumption(&output, Some(Delivery::New)), Some(Consumption::WhenFlushed));
    assert_eq!(host_data_consumption(&HostBody::Credit(Default::default()), None), None);
}

#[test]
fn input_is_written_or_dropped_and_its_credit_returns_either_way() {
    let (a, b) = (RunId::new(), RunId::new());
    let mut order = InputSequence::continuing_after(0);
    let mut handed = HandedRun::new();
    handed.submit(a).unwrap();
    assert_eq!(input_consumption(&mut order, &handed, a, 1), Consumption::WhenWritten);
    assert_eq!(
        input_consumption(&mut order, &handed, a, 1),
        Consumption::Now,
        "a repeat is dropped"
    );
    assert_eq!(input_consumption(&mut order, &handed, b, 2), Consumption::Now, "another run");
    handed.finished(a);
    assert_eq!(input_consumption(&mut order, &handed, a, 3), Consumption::Now, "the run ended");
}

#[test]
fn after_a_reconnection_no_screen_until_watched() {
    // Spec §6.8: a new daemon asks for the screens it relays.
    let (a, b) = (RunId::new(), RunId::new());
    let mut watch = ScreenWatch::new();
    assert!(!watch.may_send(a));
    watch.watch(a, true);
    assert!(watch.may_send(a) && !watch.may_send(b));
    watch.watch(b, false);
    assert!(watch.may_send(a), "stopping another run's screen changes nothing");
    watch.watch(a, false);
    assert!(!watch.may_send(a));
    watch.watch(a, true);
    let reconnected = ScreenWatch::new();
    assert!(!reconnected.may_send(a));
}

#[test]
fn program_controlled_text_never_wedges_a_session() {
    // A POSIX directory name may hold a newline, and a title may be anything: the host drops or
    // sanitizes them, so the daemon never refuses a reliable message or a screen update.
    let run = RunId::new();
    let odd = Some(EnvPath::Host(PathBuf::from("/tmp/a\nb")));
    for event in [
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: odd.clone(), wsl: None },
        HostEvent::RunStarted { run, at: Timestamp(1), cwd: odd.clone(), type_ahead_discarded: 0 },
        HostEvent::RunFinished {
            run,
            at: Timestamp(2),
            status: RunStatus::Succeeded,
            cwd: odd.clone(),
            interactive: false,
        },
    ] {
        let message = reliable(1, HostBody::from(&event));
        let decoded = pb::HostMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        let back = HostEvent::try_from(decoded.body.unwrap()).expect("decodes");
        let cwd = match back {
            HostEvent::KernelHello { cwd, .. }
            | HostEvent::RunStarted { cwd, .. }
            | HostEvent::RunFinished { cwd, .. } => cwd,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(cwd, None, "the invalid path became unknown");
    }

    let update = console_domain::screen::ScreenUpdate {
        run,
        reset: true,
        size: TerminalSize::new(80, 24).unwrap(),
        alternate: false,
        cursor: console_domain::screen::Cursor::default(),
        modes: console_domain::screen::ScreenModes::default(),
        title: Some(format!("evil\u{1b}]52;c;AAAA\u{7}{}", "t".repeat(2_000))),
        cwd: odd,
        rows: Vec::new(),
        more: false,
    };
    let body = HostBody::Screen((&update).into());
    let message = pb::HostMessage { seq: 0, body: Some(body) };
    let decoded = pb::HostMessage::decode(message.encode_to_vec().as_slice()).unwrap();
    let Some(HostBody::Screen(screen)) = decoded.body else { panic!("not a screen update") };
    let back = console_domain::screen::ScreenUpdate::try_from(screen).expect("decodes");
    let title = back.title.unwrap();
    assert_eq!(title.chars().count(), console_domain::limits::MAX_TITLE_CHARS);
    assert!(title.starts_with("evil]52;c;AAAA"));
    assert_eq!(back.cwd, None);
}

#[test]
fn credit_bounds_data_and_never_blocks_control() {
    // Daemon to host: only input counts. An interrupt or kill reaches a program that reads no
    // input, and a run is handed over even when input is held back.
    assert!(daemon_message_uses_credit(&DaemonBody::Input(Default::default())));
    for control in [
        DaemonBody::Launch(Default::default()),
        DaemonBody::SubmitRun(Default::default()),
        DaemonBody::Resize(Default::default()),
        DaemonBody::Interrupt(Default::default()),
        DaemonBody::Terminate(Default::default()),
        DaemonBody::Kill(Default::default()),
        DaemonBody::WatchScreen(Default::default()),
        DaemonBody::Credit(Default::default()),
        DaemonBody::Ack(Default::default()),
        DaemonBody::Error(Default::default()),
        DaemonBody::HelloAck(Default::default()),
        DaemonBody::Complete(Default::default()),
        DaemonBody::ClipboardDecision(Default::default()),
    ] {
        assert!(!daemon_message_uses_credit(&control), "{control:?}");
    }
    // Host to daemon: only output, screen, and clipboard writes count; run events and status
    // never wait for it.
    let output = HostBody::from(&events()[2]);
    assert!(host_message_uses_credit(&output));
    assert!(host_message_uses_credit(&HostBody::Screen(Default::default())));
    let clipboard = HostBody::ClipboardWrite(Default::default());
    assert!(host_message_uses_credit(&clipboard) && !is_reliable(&clipboard));
    assert_eq!(host_data_consumption(&clipboard, None), Some(Consumption::Now), "never stored");
    for (i, event) in events().iter().enumerate().filter(|(i, _)| ![2, 3, 4].contains(i)) {
        let body = HostBody::from(event);
        assert!(!host_message_uses_credit(&body), "event {i}");
    }
    for control in [
        HostBody::Hello(Default::default()),
        HostBody::Status(Default::default()),
        HostBody::Credit(Default::default()),
        HostBody::Completions(Default::default()),
    ] {
        assert!(!host_message_uses_credit(&control));
        assert!(!is_reliable(&control));
    }
}

#[test]
fn host_status_tells_a_new_daemon_where_to_resume() {
    // Spec §6.8, §10.4: the run handed to the kernel and the last input applied.
    let run = RunId::new();
    let status = HostStatus {
        kernel_session: console_domain::ids::KernelSessionId::new(),
        launched: true,
        next_seq: 42,
        size: TerminalSize::new(120, 30).unwrap(),
        run: Some(run),
        last_input_seq: 77,
    };
    let wire = pb::HostStatus::from(&status);
    let decoded = pb::HostStatus::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(HostStatus::try_from(decoded), Ok(status));
    let idle = HostStatus { run: None, ..status };
    assert_eq!(HostStatus::try_from(pb::HostStatus::from(&idle)), Ok(idle));
    let unlaunched = pb::HostStatus { launched: false, ..pb::HostStatus::from(&status) };
    assert!(HostStatus::try_from(unlaunched).is_err(), "no run before launch");
    let zero = pb::HostStatus { next_seq: 0, ..pb::HostStatus::from(&status) };
    assert_eq!(HostStatus::try_from(zero), Err(ConvertError::OutOfRange("next_seq")));
}

#[test]
fn a_repeated_submit_run_is_ignored_and_never_runs_twice() {
    // Spec §3.6 "No hidden replay": after a reconnect the daemon may repeat `submit_run` for the
    // run it handed over; the host executes it once.
    let (a, b) = (RunId::new(), RunId::new());
    let mut host = HandedRun::new();
    assert_eq!(host.in_progress(), None);
    assert_eq!(host.submit(a), Ok(Submission::Execute));
    assert_eq!(host.in_progress(), Some(a), "what `status.run` reports");
    assert_eq!(host.submit(a), Ok(Submission::AlreadyHandedOver));
    // Another run while one is in progress is a protocol error (spec §3.6: one at a time).
    assert_eq!(host.submit(b), Err(RunInProgress { current: a, submitted: b }));
    host.finished(a);
    assert_eq!(host.in_progress(), None);
    assert_eq!(host.submit(a), Ok(Submission::AlreadyHandedOver), "a finished run is not rerun");
    assert_eq!(host.submit(b), Ok(Submission::Execute));
}

#[test]
fn input_sequence_numbers_continue_across_reconnects() {
    // Spec §4.6: one monotonic sequence number per kernel session.
    let mut old_daemon = InputSequence::continuing_after(0);
    let mut host = InputSequence::continuing_after(0);
    for _ in 0..3 {
        let seq = old_daemon.assign();
        assert!(host.accept(seq));
    }
    // The daemon restarts; the host reports `last_input_seq` 3 in its status.
    let mut new_daemon = InputSequence::continuing_after(host.last());
    let next = new_daemon.assign();
    assert_eq!(next, 4);
    assert!(host.accept(next));
    // Nothing is typed twice: a number not above the last applied is ignored.
    assert!(!host.accept(4));
    assert!(!host.accept(2));
    assert_eq!(host.last(), 4);
}

#[test]
fn host_commands_round_trip() {
    let run = RunId::new();
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "C:\\Program Files\\PowerShell\\7\\pwsh.exe".into(),
        args: vec!["-NoLogo".into()],
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let raw = LaunchSpec { program: "python".into(), level: KernelLevel::Raw, ..launch.clone() };
    let size = TerminalSize::new(100, 30).unwrap();
    let key = InputEvent::Key(KeyEvent {
        key: Key::Char('c'),
        action: KeyAction::Press,
        modifiers: Modifiers::CTRL_LEFT,
        text: String::new(),
        physical: Some(0x06),
        shifted: Some('C'),
        windows_vk: Some(0x43),
    });
    for command in [
        HostCommand::Launch { launch: launch.clone(), size, raw_run: None },
        HostCommand::Launch { launch: raw.clone(), size, raw_run: Some(run) },
        HostCommand::SubmitRun { run, text: "git status".into() },
        HostCommand::Input { run, seq: 42, event: key },
        HostCommand::Resize(size),
        HostCommand::Interrupt(run),
        HostCommand::Terminate,
        HostCommand::Kill,
        HostCommand::WatchScreen { run, watch: true },
    ] {
        let message = pb::DaemonMessage { body: Some(DaemonBody::try_from(&command).unwrap()) };
        let decoded = pb::DaemonMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        assert_eq!(HostCommand::try_from(decoded.body.unwrap()), Ok(command));
    }
    // A Raw-level launch names its run, and only a Raw-level launch does (spec §6.6).
    let missing =
        DaemonBody::try_from(&HostCommand::Launch { launch: raw, size, raw_run: None }).unwrap();
    assert_eq!(HostCommand::try_from(missing), Err(ConvertError::Missing("raw_run")));
    // A Full or Prompt launch may name its fallback run (host 1.1; spec §4.2).
    let fallback = HostCommand::Launch { launch, size, raw_run: Some(run) };
    let message = pb::DaemonMessage { body: Some(DaemonBody::try_from(&fallback).unwrap()) };
    let decoded = pb::DaemonMessage::decode(message.encode_to_vec().as_slice()).unwrap();
    assert_eq!(HostCommand::try_from(decoded.body.unwrap()), Ok(fallback));
}

#[test]
fn hosts_and_daemons_of_this_build_agree() {
    // Contract C-2.3 defines 1.3; this build's daemon and hosts speak it (host.md "Versions").
    assert_eq!(CURRENT, V1_3);
    assert_eq!(negotiate(HOST_SUPPORTED, DAEMON_SUPPORTED), Ok(V1_3));
    // A host of this build meets a daemon of 1.2 (a rollback) at 1.2, where nothing of CROP
    // enters its reliable sequence.
    assert_eq!(negotiate(HOST_SUPPORTED, &[V1_2]), Ok(V1_2));
    assert_eq!(negotiate(&[V1_2], DAEMON_SUPPORTED), Ok(V1_2));
    assert!(!supports_crop(V1_2) && !supports_paths(V1_2));
    assert!(supports_crop(V1_3) && supports_paths(V1_3));
    let offer = hello(ClientKind::Host, "0.1.0", HOST_SUPPORTED, &[]);
    assert!(accept_hello(&offer, DAEMON_SUPPORTED, ACCEPTED_KINDS).is_ok());
    let gui = hello(ClientKind::Gui, "0.1.0", HOST_SUPPORTED, &[]);
    assert!(accept_hello(&gui, DAEMON_SUPPORTED, ACCEPTED_KINDS).is_err());
}

#[test]
fn the_daemon_serves_hosts_of_1_0_and_1_1_and_asks_only_1_1_hosts_to_complete() {
    // Spec §6.8, §7.2: minors only add; a daemon reconnects to the hosts it started before.
    let old_host = hello(ClientKind::Host, "0.0.9", &[V1_0], &[]);
    let accepted = accept_hello(&old_host, DAEMON_SUPPORTED, ACCEPTED_KINDS).unwrap();
    assert_eq!(accepted.negotiated, V1_0);
    assert!(!supports_completion(accepted.negotiated), "a 1.0 host gets no `complete`");
    let new_host = hello(ClientKind::Host, "0.1.0", HOST_SUPPORTED, &[]);
    let accepted = accept_hello(&new_host, DAEMON_SUPPORTED, ACCEPTED_KINDS).unwrap();
    assert!(supports_completion(accepted.negotiated));
    // A host of this build also serves a 1.0 daemon.
    assert_eq!(negotiate(HOST_SUPPORTED, &[V1_0]), Ok(V1_0));
    let host_1_1 = hello(ClientKind::Host, "0.1.9", &[V1_1], &[]);
    let accepted = accept_hello(&host_1_1, DAEMON_SUPPORTED, ACCEPTED_KINDS).unwrap();
    assert_eq!(accepted.negotiated, V1_1);
    assert!(supports_completion(accepted.negotiated));
}

#[test]
fn keys_of_1_2_go_only_to_hosts_of_1_2() {
    // Contract C-2.2: a host below 1.2 cannot decode a modifier or media key, or a key of a
    // later minor; it ignores the new fields of a key event.
    let key = |key: Key| {
        InputEvent::Key(KeyEvent {
            key,
            action: KeyAction::Press,
            modifiers: Modifiers::empty(),
            text: String::new(),
            physical: None,
            shifted: None,
            windows_vk: None,
        })
    };
    let old_keys = [
        key(Key::Named(NamedKey::Escape)),
        key(Key::Named(NamedKey::KeypadBegin)),
        key(Key::Char('a')),
        key(Key::Function(35)),
        InputEvent::Focus(true),
        InputEvent::Text("é".into()),
    ];
    let new_keys = [
        key(Key::Named(NamedKey::ShiftLeft)),
        key(Key::Named(NamedKey::VolumeMute)),
        key(Key::Named(NamedKey::Other(4_000))),
    ];
    for version in [V1_0, V1_1, V1_2] {
        for event in &old_keys {
            assert!(supports_input(version, event), "{version} {event:?}");
        }
        for event in &new_keys {
            assert_eq!(supports_input(version, event), version == V1_2, "{version} {event:?}");
        }
    }
    // What a 1.1 host reads of a 1.2 key event with the new fields: the key it knows.
    let two = KeyEvent {
        key: Key::Char('2'),
        action: KeyAction::Press,
        modifiers: Modifiers::SHIFT_LEFT,
        text: "@".into(),
        physical: Some(0x1F),
        shifted: Some('@'),
        windows_vk: Some(0x32),
    };
    let wire = crate::common::pb::InputEvent::from(&InputEvent::Key(two));
    let Some(crate::common::pb::input_event::Event::Key(wire)) = wire.event else {
        panic!("a key event")
    };
    let old = OldKeyEvent::decode(wire.encode_to_vec().as_slice()).unwrap();
    let expected = OldKeyEvent {
        key: Some(OldKey::Char(u32::from('2'))),
        action: crate::common::pb::KeyAction::Press as i32,
        modifiers: 1,
        text: "@".into(),
        physical: Some(0x1F),
    };
    assert_eq!(old, expected);
}

#[test]
fn clipboard_writes_and_decisions_survive_the_wire_and_fit_a_frame() {
    use console_domain::clipboard::ClipboardWrite;
    use console_domain::limits::MAX_CLIPBOARD_BYTES;
    // Spec §12.2: only on 1.2 connections; a host below 1.2 never sends one.
    assert!(supports_clipboard(V1_2) && !supports_clipboard(V1_1) && !supports_clipboard(V1_0));
    // The largest write: the longest text, of 4-byte characters, in a host message.
    let write = ClipboardWrite {
        run: Some(RunId::new()),
        clipboard: true,
        primary: true,
        text: "😀".repeat(MAX_CLIPBOARD_BYTES / 4),
    };
    let message = pb::HostMessage {
        seq: 0,
        body: Some(HostBody::ClipboardWrite(crate::common::pb::ClipboardWrite::from(&write))),
    };
    assert!(check_host_message(&message).is_ok(), "unsequenced");
    let bytes = message.encode_to_vec();
    assert!(bytes.len() <= crate::common::MAX_FRAME_LEN, "{} bytes", bytes.len());
    assert!(u64::try_from(bytes.len()).unwrap() <= DAEMON_UNFLUSHED_BUDGET, "fits the window");
    let decoded = pb::HostMessage::decode(bytes.as_slice()).unwrap();
    let Some(HostBody::ClipboardWrite(wire)) = decoded.body else { panic!("a clipboard write") };
    assert_eq!(ClipboardWrite::try_from(wire.clone()), Ok(write));
    assert!(HostEvent::try_from(HostBody::ClipboardWrite(wire.clone())).is_err(), "no event");
    // One byte more, a write with no selection, or NUL is refused.
    let mut long = wire.clone();
    long.text.push('x');
    assert!(matches!(ClipboardWrite::try_from(long), Err(ConvertError::Invalid { .. })));
    let nowhere = crate::common::pb::ClipboardWrite { clipboard: false, primary: false, ..wire };
    assert!(matches!(ClipboardWrite::try_from(nowhere), Err(ConvertError::Invalid { .. })));
    // The verdict: every value survives the wire; unknown and unspecified read as undecided.
    for verdict in [ClipboardVerdict::Allow, ClipboardVerdict::Deny, ClipboardVerdict::Undecided] {
        let decision = pb::DaemonMessage {
            body: Some(DaemonBody::ClipboardDecision(clipboard_decision(verdict))),
        };
        let decoded = pb::DaemonMessage::decode(decision.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, decision);
        let Some(DaemonBody::ClipboardDecision(wire)) = decoded.body else { unreachable!() };
        assert_eq!(clipboard_verdict(&wire), verdict);
        assert!(HostCommand::try_from(DaemonBody::ClipboardDecision(wire)).is_err(), "apart");
    }
    for unknown in [0, 4, 77, -1] {
        let wire = pb::ClipboardDecision { verdict: unknown };
        assert_eq!(clipboard_verdict(&wire), ClipboardVerdict::Undecided, "never an allow");
    }
}

#[test]
fn the_host_holds_one_write_until_it_hears_the_daemon() {
    use console_domain::clipboard::ClipboardWrite;
    let write = |text: &str| ClipboardWrite {
        run: None,
        clipboard: true,
        primary: false,
        text: text.into(),
    };
    let mut gate = ClipboardGate::new();
    // Nothing heard yet: the newest write waits.
    assert_eq!(gate.write(write("a")), None);
    assert_eq!(gate.write(write("b")), None);
    assert_eq!(gate.held(), Some(&write("b")), "a newer write replaces the one held");
    // Undecided: the one held is the question; one more is held until the next verdict.
    assert_eq!(gate.heard(ClipboardVerdict::Undecided), Some(write("b")));
    assert_eq!(gate.write(write("c")), None);
    assert_eq!(gate.write(write("d")), None);
    assert_eq!(gate.held(), Some(&write("d")));
    // Allowed: the one held goes, then every write.
    assert_eq!(gate.heard(ClipboardVerdict::Allow), Some(write("d")));
    assert_eq!(gate.write(write("e")), Some(write("e")));
    // A new connection: the host forgets the verdict and waits for the daemon's.
    gate.connection_changed();
    assert_eq!(gate.verdict(), None);
    assert_eq!(gate.write(write("f")), None, "held until the daemon speaks");
    assert_eq!(gate.heard(ClipboardVerdict::Allow), Some(write("f")));

    // Denied: the one held is dropped, and so is every write until another verdict.
    let mut gate = ClipboardGate::new();
    assert_eq!(gate.heard(ClipboardVerdict::Undecided), None, "nothing to ask with");
    assert_eq!(gate.write(write("a")), Some(write("a")));
    assert_eq!(gate.write(write("b")), None);
    assert_eq!(gate.heard(ClipboardVerdict::Deny), None);
    assert_eq!(gate.held(), None);
    assert_eq!(gate.write(write("c")), None);
    assert_eq!(gate.held(), None, "dropped, not held");

    // The daemon dropped the question (nobody to ask) and stays undecided: the held write
    // asks next.
    let mut gate = ClipboardGate::new();
    gate.heard(ClipboardVerdict::Undecided);
    assert_eq!(gate.write(write("a")), Some(write("a")));
    assert_eq!(gate.write(write("b")), None);
    assert_eq!(gate.heard(ClipboardVerdict::Undecided), Some(write("b")));
    assert_eq!(gate.write(write("c")), None, "one question at a time");
}

/// `KeyEvent` of contract C-2.1, as a host of 1.1 decodes it.
#[derive(Clone, PartialEq, prost::Message)]
struct OldKeyEvent {
    #[prost(oneof = "OldKey", tags = "1, 2, 3")]
    key: Option<OldKey>,
    #[prost(int32, tag = "4")]
    action: i32,
    #[prost(uint32, tag = "5")]
    modifiers: u32,
    #[prost(string, tag = "6")]
    text: String,
    #[prost(uint32, optional, tag = "7")]
    physical: Option<u32>,
}

/// The key of [`OldKeyEvent`].
#[derive(Clone, PartialEq, prost::Oneof)]
enum OldKey {
    #[prost(uint32, tag = "1")]
    Char(u32),
    #[prost(int32, tag = "2")]
    Named(i32),
    #[prost(uint32, tag = "3")]
    Function(u32),
}

fn kernel_item(text: &str) -> CompletionItem {
    CompletionItem {
        text: text.into(),
        replace_before: 3,
        replace_after: 0,
        display: None,
        description: Some("Gets the items in one or more locations.".into()),
        kind: Some(console_domain::completion::CompletionKind::Command),
        source: CompletionSource::Kernel,
    }
}

#[test]
fn completion_questions_and_answers_round_trip() {
    // Spec §4.8, K-0 `complete` / `completions` (host 1.1).
    let query = CompletionQuery {
        req: 7,
        text: CompletionRequest { before: "Get-Chi".into(), after: " -Path .".into() },
    };
    let message = pb::DaemonMessage { body: Some(DaemonBody::Complete((&query).into())) };
    let decoded = pb::DaemonMessage::decode(message.encode_to_vec().as_slice()).unwrap();
    let Some(DaemonBody::Complete(complete)) = decoded.body else { panic!("not a complete") };
    assert_eq!(CompletionQuery::try_from(complete.clone()), Ok(query));
    assert!(HostCommand::try_from(DaemonBody::Complete(complete.clone())).is_err(), "a query");
    assert_eq!(
        CompletionQuery::try_from(pb::Complete { req: 0, ..complete.clone() }),
        Err(ConvertError::OutOfRange("req"))
    );
    let nul = pb::Complete { before: "a\0".into(), ..complete };
    assert!(matches!(CompletionQuery::try_from(nul), Err(ConvertError::Invalid { .. })));

    let answered = CompletionReply {
        req: 7,
        completions: Completions {
            items: vec![kernel_item("Get-ChildItem"), kernel_item("Get-Children")],
            truncated: false,
            kernel: KernelCompletion::Answered,
        },
    };
    for reply in [answered.clone(), CompletionReply::busy(8), CompletionReply::unavailable(9)] {
        let message =
            pb::HostMessage { seq: 0, body: Some(HostBody::Completions((&reply).into())) };
        assert_eq!(check_host_message(&message), Ok(()), "not reliable: seq 0");
        let decoded = pb::HostMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        let Some(HostBody::Completions(wire)) = decoded.body else { panic!("not completions") };
        assert!(HostEvent::try_from(HostBody::Completions(wire.clone())).is_err(), "no event");
        assert_eq!(CompletionReply::try_from(wire), Ok(reply));
    }
    // What a session host never sends.
    let wire = pb::Completions::from(&answered);
    let timed_out = pb::Completions {
        kernel: crate::common::pb::KernelCompletion::TimedOut as i32,
        items: Vec::new(),
        ..wire.clone()
    };
    assert!(CompletionReply::try_from(timed_out).is_err(), "the deadline is the daemon's");
    let busy_with_items = pb::Completions {
        kernel: crate::common::pb::KernelCompletion::Busy as i32,
        ..wire.clone()
    };
    assert!(CompletionReply::try_from(busy_with_items).is_err());
    let mut history = wire.clone();
    history.items[0].source = crate::common::pb::CompletionSource::History as i32;
    assert!(CompletionReply::try_from(history).is_err(), "only the kernel's items");
    assert_eq!(
        CompletionReply::try_from(pb::Completions { req: 0, ..wire }),
        Err(ConvertError::OutOfRange("req"))
    );
}

#[test]
fn a_long_answer_is_cut_to_fit_a_frame() {
    // Spec §7.2: every message fits one frame; the kernel's list may be longer.
    let long = kernel_item(&"x".repeat(console_domain::limits::MAX_COMPLETION_TEXT_BYTES));
    let reply = CompletionReply {
        req: u64::MAX,
        completions: Completions {
            items: vec![long; console_domain::limits::MAX_COMPLETION_ITEMS],
            truncated: false,
            kernel: KernelCompletion::Answered,
        },
    };
    let message = pb::HostMessage { seq: 0, body: Some(HostBody::Completions((&reply).into())) };
    assert!(message.encoded_len() + 64 < MAX_FRAME_LEN, "{} bytes", message.encoded_len());
    let Some(HostBody::Completions(wire)) = message.body else { unreachable!() };
    assert!(wire.truncated);
    assert!(!wire.items.is_empty() && wire.items.len() < reply.completions.items.len());
    assert!(CompletionReply::try_from(wire).is_ok());
}

/// A line of `text` for [`output_frame`]'s tests: plain or bold, or a "cleared here" marker.
fn output_line(text: &str, bold: bool, marker: bool, continues: bool) -> crate::common::pb::Line {
    use console_domain::output::{Style, StyleFlags, StyleRun};
    if marker {
        return (&LogicalLine::cleared()).into();
    }
    let styles = if bold && !text.is_empty() {
        let style = Style { flags: StyleFlags::BOLD, ..Style::default() };
        vec![StyleRun { len: text.len() as u32, style }]
    } else {
        Vec::new()
    };
    let styled = StyledText::new(text.to_owned(), styles, Vec::new()).unwrap();
    (&LogicalLine::segment(styled, text.chars().count() as u32, continues)).into()
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig {
        cases: 256,
        ..proptest::prelude::ProptestConfig::default()
    })]

    /// An `output` frame built from lines encoded one at a time is the frame the codec makes of
    /// the same message, byte for byte, with the same payload length; zero sequence numbers,
    /// line indexes, and times included (proto3 leaves those fields out).
    #[test]
    fn an_output_frame_of_encoded_lines_is_the_codecs(
        lines in proptest::collection::vec(
            ("[ -~]{0,90}|\u{e9}\u{4e2d}{0,4}", proptest::bool::ANY, proptest::bool::weighted(0.1), proptest::bool::ANY),
            0..40,
        ),
        seq in proptest::prop_oneof![proptest::strategy::Just(0u64), proptest::prelude::any::<u64>()],
        first_line in proptest::prop_oneof![proptest::strategy::Just(0u64), 0u64..1 << 40],
        at_ms in proptest::prop_oneof![proptest::strategy::Just(0u64), proptest::prelude::any::<u64>()],
        kind in 0u8..3,
    ) {
        use pb::output_stream::Stream;
        let stream = pb::OutputStream {
            stream: Some(match kind {
                0 => Stream::Run(RunId::new().to_wire()),
                1 => Stream::Startup(true),
                _ => Stream::BackgroundBurst(first_line % 1000),
            }),
        };
        let wire: Vec<crate::common::pb::Line> = lines
            .iter()
            .map(|(text, bold, marker, continues)| output_line(text, *bold, *marker, *continues))
            .collect();
        let mut encoded = BytesMut::new();
        for line in &wire {
            push_output_line(line, &mut encoded);
        }
        let (frame, len) = output_frame(seq, &stream, first_line, &encoded, at_ms).unwrap();
        let output =
            pb::OutputLines { stream: Some(stream), first_line, lines: wire, at_ms };
        let message = pb::HostMessage { seq, body: Some(HostBody::Output(output)) };
        let mut expected = BytesMut::new();
        crate::common::codec().encode(&message, &mut expected).unwrap();
        proptest::prop_assert_eq!(&frame[..], &expected[..]);
        proptest::prop_assert_eq!(len, (expected.len() - HEADER_LEN) as u64);
    }
}

/// An `output` frame as large as the engine's real messages (16–64 KiB: a 3-byte length for the
/// lines), and a 16 KiB line of alternating style runs, is still the codec's frame, byte for byte.
#[test]
fn a_large_output_frame_of_encoded_lines_is_the_codecs() {
    use console_domain::limits::MAX_TEXT_BYTES;
    use console_domain::output::{Style, StyleFlags, StyleRun};
    let bold = Style { flags: StyleFlags::BOLD, ..Style::default() };
    let striped: Vec<StyleRun> = (0..MAX_TEXT_BYTES / 4)
        .map(|i| StyleRun { len: 4, style: if i % 2 == 0 { bold } else { Style::default() } })
        .collect();
    let striped = StyledText::new("x".repeat(MAX_TEXT_BYTES), striped, Vec::new()).unwrap();
    let striped: crate::common::pb::Line =
        (&LogicalLine::segment(striped, MAX_TEXT_BYTES as u32, false)).into();
    let plain = (0..700).map(|i| output_line(&format!("{i:>90}"), i % 3 == 0, false, false));
    let cases = [plain.collect::<Vec<_>>(), vec![striped.clone()], vec![striped.clone(), striped]];
    for wire in cases {
        let stream = pb::OutputStream { stream: Some(pb::output_stream::Stream::Startup(true)) };
        let mut encoded = BytesMut::new();
        for line in &wire {
            push_output_line(line, &mut encoded);
        }
        assert!(encoded.len() > 1 << 14, "{} bytes: no 3-byte length", encoded.len());
        let (frame, len) = output_frame(7, &stream, 1 << 33, &encoded, 1_700_000_000_000).unwrap();
        let output = pb::OutputLines {
            stream: Some(stream),
            first_line: 1 << 33,
            lines: wire,
            at_ms: 1_700_000_000_000,
        };
        let message = pb::HostMessage { seq: 7, body: Some(HostBody::Output(output)) };
        let mut expected = BytesMut::new();
        crate::common::codec().encode(&message, &mut expected).unwrap();
        assert_eq!(&frame[..], &expected[..]);
        assert_eq!(len, (expected.len() - HEADER_LEN) as u64);
    }
}

/// Lines beyond the frame limit are refused, as the codec refuses them.
#[test]
fn an_output_frame_beyond_the_frame_limit_is_refused() {
    let stream = pb::OutputStream { stream: Some(pb::output_stream::Stream::Startup(true)) };
    let lines = vec![b'x'; MAX_FRAME_LEN];
    assert!(matches!(
        output_frame(1, &stream, 0, &lines, 0),
        Err(FrameError::TooLarge { max: MAX_FRAME_LEN, .. })
    ));
}

// --- Host protocol 1.3 (contract C-2.3) --------------------------------------------------------

fn crop_item(run: Option<RunId>) -> CropItem {
    CropItem {
        id: ItemId::new(),
        run,
        kind: "console.table".into(),
        schema_version: 1,
        fallback_text: "name\tduration_ms\nparse\t12.4".into(),
        payload: r#"{"columns":[{"name":"name","type":"string"}],"rows":[["parse"]]}"#.into(),
        state: ItemState::Ok,
        assets: vec![AssetRef { id: AssetId::new(), media_type: "image/png".into(), size: 10 }],
        producer_pid: Some(4242),
        at: Timestamp(77),
    }
}

#[test]
fn crop_messages_are_reliable_credited_data_checked_again_by_the_daemon() {
    // Spec §9.1, §9.5, §12.1 "CROP producers"; ADR-115: items go to the daemon over host 1.3
    // and are validated again there.
    let item = CropMessage::Item(crop_item(Some(RunId::new())));
    let part = CropMessage::AssetPart(CropAssetPart {
        asset: AssetId::new(),
        offset: 0,
        data: vec![1; MAX_ASSET_PART_BYTES],
        size: 1 << 21,
        media_type: "image/png".into(),
    });
    for message in [item, part] {
        let body = HostBody::try_from(&message).unwrap();
        assert!(is_reliable(&body) && host_message_uses_credit(&body));
        assert_eq!(
            host_data_consumption(&body, Some(Delivery::New)),
            Some(Consumption::WhenFlushed)
        );
        assert_eq!(host_data_consumption(&body, Some(Delivery::Duplicate)), Some(Consumption::Now));
        let wire = reliable(9, body);
        assert!(wire.encoded_len() < MAX_FRAME_LEN, "fits a frame");
        assert_eq!(check_host_message(&wire), Ok(()));
        let decoded = pb::HostMessage::decode(wire.encode_to_vec().as_slice()).unwrap();
        let body = decoded.body.unwrap();
        assert!(HostEvent::try_from(body.clone()).is_err(), "not a run event");
        assert_eq!(CropMessage::try_from(body.clone()), Ok(message.clone()));
        let receipt = CropReceipt::read(body);
        assert_eq!(receipt.consumption(), Consumption::WhenFlushed);
        assert_eq!(receipt, CropReceipt::Store(message));
    }
    // An error item: the producer's fallback text, no payload, a reason.
    let error = CropItem {
        payload: String::new(),
        state: ItemState::Error("payload is not valid JSON".into()),
        ..crop_item(None)
    };
    assert_eq!(error.validate(), Ok(()));
    let descriptor = error.descriptor(KernelSessionId::new(), OutputSource::Cell(CellId::new()));
    assert_eq!(descriptor.validate(), Ok(()), "attached to an Output cell");
    // What the host must not send: it sends each as an ERROR item instead, and a daemon that
    // still finds one on the wire acknowledges it and drops it (never a protocol error).
    let refused = [
        CropItem { kind: "Console Table".into(), ..crop_item(None) },
        CropItem { payload: "x".repeat(MAX_CROP_MESSAGE_BYTES), ..crop_item(None) },
        CropItem { fallback_text: "\u{1b}[2J".into(), ..crop_item(None) },
        CropItem {
            state: ItemState::Error(String::new()),
            payload: String::new(),
            ..crop_item(None)
        },
        CropItem { state: ItemState::Error("bad".into()), ..crop_item(None) },
        CropItem {
            assets: (0..=MAX_ITEM_ASSETS)
                .map(|_| AssetRef { id: AssetId::new(), media_type: "image/png".into(), size: 1 })
                .collect(),
            ..crop_item(None)
        },
    ];
    for item in refused {
        let raw = HostBody::CropItem(crop_item_to_wire(&item));
        assert!(CropMessage::try_from(raw.clone()).is_err(), "{item:?}");
        let receipt = CropReceipt::read(raw);
        assert!(matches!(receipt, CropReceipt::Drop(_)), "{item:?}");
        assert_eq!(receipt.consumption(), Consumption::Now, "its credit returns at once");
        // The host's encoder makes it a valid ERROR item, with the producer's ID and run.
        let sent = HostBody::try_from(&CropMessage::Item(item.clone())).unwrap();
        let Ok(CropMessage::Item(error)) = CropMessage::try_from(sent) else {
            panic!("a valid item: {item:?}")
        };
        assert!(matches!(error.state, ItemState::Error(_)), "{item:?}");
        assert!(error.payload.is_empty() && error.assets.is_empty());
        assert_eq!((error.id, error.run, error.at), (item.id, item.run, item.at));
        assert_eq!(error, item.sanitized());
    }
    let control = CropItem { fallback_text: "a\u{1b}[2Jb\tc".into(), ..crop_item(None) };
    assert_eq!(control.sanitized().fallback_text, "a[2Jb\tc", "control characters removed");
    let unkind = CropItem { kind: "Console Table".into(), ..crop_item(None) };
    assert_eq!(unkind.sanitized().kind, ERROR_ITEM_KIND);
    let valid = crop_item(None);
    assert_eq!(valid.sanitized(), valid, "a valid item goes as it is");
    let part = |offset: u64, data: Vec<u8>, size: u64, media_type: &str| CropAssetPart {
        asset: AssetId::new(),
        offset,
        data,
        size,
        media_type: media_type.into(),
    };
    for bad in [
        part(0, Vec::new(), 4, "image/png"),
        part(3, vec![0; 2], 4, "image/png"),
        part(0, vec![0; 1], MAX_ASSET_BYTES + 1, "image/png"),
        part(0, vec![0; 1], 4, "png"),
        part(0, vec![0; 1], 4, ""),
    ] {
        let message = CropMessage::AssetPart(bad.clone());
        assert!(HostBody::try_from(&message).is_err(), "never sent: {bad:?}");
        let raw = HostBody::CropAssetPart(crop_asset_part_to_wire(&bad));
        assert!(CropMessage::try_from(raw.clone()).is_err(), "{bad:?}");
        assert!(matches!(CropReceipt::read(raw), CropReceipt::Drop(_)));
    }
    assert!(part(2, vec![0; 2], 4, "image/png").completes());
    // Not a CROP message at all: dropped as well, never decoded as one.
    let other = HostBody::Status(pb::HostStatus::default());
    assert!(matches!(CropReceipt::read(other), CropReceipt::Drop(_)));
}

#[test]
fn an_item_names_only_complete_assets_of_its_own_session() {
    // Host.md "Rich output (1.3)": the daemon serves an asset only for the session that sent
    // it, whole, with the size and media type the item gives.
    let session = KernelSessionId::new();
    let item = crop_item(Some(RunId::new()));
    let asset = item.assets[0].clone();
    let uploaded = UploadedAsset {
        kernel_session: session,
        media_type: asset.media_type.clone(),
        size: asset.size,
        complete: true,
    };
    let asset_id = asset.id;
    let held = |up: UploadedAsset| move |id: AssetId| (id == asset_id).then(|| up.clone());
    assert_eq!(item.clone().with_assets_checked(session, held(uploaded.clone())), item);
    let refused = [
        UploadedAsset { complete: false, ..uploaded.clone() },
        UploadedAsset { kernel_session: KernelSessionId::new(), ..uploaded.clone() },
        UploadedAsset { size: asset.size + 1, ..uploaded.clone() },
        UploadedAsset { media_type: "image/jpeg".into(), ..uploaded.clone() },
    ];
    for up in refused {
        let checked = item.clone().with_assets_checked(session, held(up.clone()));
        assert!(matches!(checked.state, ItemState::Error(_)), "{up:?}");
        assert!(checked.assets.is_empty() && checked.payload.is_empty(), "{up:?}");
        assert_eq!(checked.validate(), Ok(()), "a valid error item");
    }
    let missing = item.clone().with_assets_checked(session, |_| None);
    assert!(matches!(missing.state, ItemState::Error(_)));
    let none = CropItem { assets: Vec::new(), ..item };
    assert_eq!(none.clone().with_assets_checked(session, |_| None), none, "no asset to check");
}

#[test]
fn path_and_link_questions_have_exactly_one_answer_each() {
    // Spec §13.4: translation and link resolution inside the distribution (host 1.3).
    let query = PathQuery {
        req: 3,
        path: EnvPath::Host(PathBuf::from("C:\\src\\app\\file.txt")),
        to: ExecEnv::Wsl { distro: "Ubuntu".into() },
    };
    let message =
        pb::DaemonMessage { body: Some(DaemonBody::TranslatePath((&query).try_into().unwrap())) };
    let decoded = pb::DaemonMessage::decode(message.encode_to_vec().as_slice()).unwrap();
    let Some(DaemonBody::TranslatePath(wire)) = decoded.body else { panic!("a question") };
    assert_eq!(PathQuery::try_from(wire), Ok(query));
    assert!(HostCommand::try_from(DaemonBody::TranslatePath(Default::default())).is_err());
    let found = PathAnswer {
        req: 3,
        resolution: Resolution::Found(EnvPath::Wsl {
            distro: "Ubuntu".into(),
            path: "/mnt/c/src/app/file.txt".into(),
        }),
    };
    for answer in [found, PathAnswer { req: 3, resolution: Resolution::None }] {
        let wire = pb::PathTranslated::try_from(&answer).unwrap();
        let decoded = pb::PathTranslated::decode(wire.encode_to_vec().as_slice()).unwrap();
        assert_eq!(PathAnswer::try_from(decoded), Ok(answer));
    }
    // A value of a later minor reads as unavailable; a question needs a non-zero `req`.
    let later = pb::PathTranslated { req: 3, resolution: 9, path: None };
    assert_eq!(PathAnswer::try_from(later).unwrap().resolution, Resolution::Unavailable);
    assert!(PathQuery::try_from(pb::TranslatePath { req: 0, ..Default::default() }).is_err());
    // Only absolute paths reach the agent, in either direction.
    for relative in [EnvPath::Host(PathBuf::from("-u")), EnvPath::Host(PathBuf::from("a\\b"))] {
        let query = PathQuery { req: 5, path: relative.clone(), to: ExecEnv::Host };
        assert!(pb::TranslatePath::try_from(&query).is_err(), "{relative:?}");
        let wire = pb::TranslatePath {
            req: 5,
            path: Some((&relative).try_into().unwrap()),
            to: Some((&ExecEnv::Host).into()),
        };
        assert!(PathQuery::try_from(wire).is_err(), "{relative:?}");
    }

    let link = LinkQuery { req: 4, uri: "file:///home/dev/notes.md".into() };
    assert_eq!(LinkQuery::try_from(pb::ResolveLink::from(&link)), Ok(link));
    let remote = pb::ResolveLink { req: 4, uri: "https://example.com".into() };
    assert!(LinkQuery::try_from(remote).is_err());
    let resolved = LinkAnswer {
        req: 4,
        resolution: Resolution::Found(crate::client::ResolvedLink {
            path: EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/dev/notes.md".into() },
            host_path: EnvPath::Host(PathBuf::from(
                "\\\\wsl.localhost\\Ubuntu\\home\\dev\\notes.md",
            )),
        }),
    };
    let wire = pb::LinkResolved::try_from(&resolved).unwrap();
    let decoded = pb::LinkResolved::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(LinkAnswer::try_from(decoded), Ok(resolved));
    let missing =
        pb::LinkResolved { req: 4, resolution: pb::Resolution::Ok as i32, ..Default::default() };
    assert!(LinkAnswer::try_from(missing).is_err(), "found, but no path");
    // Spec §12.2: a link the agent resolves to a network path, or to another distribution, is
    // sent as NONE; one on the wire anyway is refused.
    let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "//evil/share".into() };
    for host_path in [r"\\evil\share", r"\\wsl.localhost\Debian\x", r"\\?\UNC\evil\share"] {
        let host_path = EnvPath::Host(PathBuf::from(host_path));
        let link = crate::client::ResolvedLink { path: wsl.clone(), host_path: host_path.clone() };
        let answer = LinkAnswer { req: 4, resolution: Resolution::Found(link) };
        let sent = pb::LinkResolved::try_from(&answer).unwrap();
        assert_eq!(sent.resolution, pb::Resolution::None as i32, "{host_path:?}");
        assert_eq!((sent.path, sent.host_path), (None, None));
        let raw = pb::LinkResolved {
            req: 4,
            resolution: pb::Resolution::Ok as i32,
            path: Some((&wsl).try_into().unwrap()),
            host_path: Some((&host_path).try_into().unwrap()),
        };
        assert!(LinkAnswer::try_from(raw).is_err(), "{host_path:?}");
    }
    // Neither question nor answer is reliable data.
    for body in
        [HostBody::PathTranslated(Default::default()), HostBody::LinkResolved(Default::default())]
    {
        assert!(!is_reliable(&body) && !host_message_uses_credit(&body));
    }
    assert!(!daemon_message_uses_credit(&DaemonBody::ResolveLink(Default::default())));
}

/// `KernelHello` of host 1.2, as a daemon of 1.2 decodes it.
#[derive(Clone, PartialEq, prost::Message)]
struct OldKernelHello {
    #[prost(int32, tag = "1")]
    level: i32,
}

#[test]
fn a_wsl_kernels_identity_is_checked_dropped_when_invalid_and_ignored_by_1_2() {
    // Spec §6.10 "The default shell is read from /etc/passwd"; §12.1: untrusted.
    let identity = WslIdentity { user: "dev".into(), shell: "/bin/bash".into() };
    let wsl = WslKernel { identity: Some(identity), fallback: None };
    let hello = HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: Some(wsl) };
    let HostBody::KernelHello(wire) = HostBody::from(&hello) else { panic!("a hello") };
    let old = OldKernelHello::decode(wire.encode_to_vec().as_slice()).unwrap();
    let full = crate::common::pb::KernelLevel::Full as i32;
    assert_eq!(old.level, full, "a daemon of 1.2 reads the level");
    assert_eq!(HostEvent::try_from(HostBody::KernelHello(wire)), Ok(hello));
    for bad in [
        WslIdentity { user: String::new(), shell: "/bin/sh".into() },
        WslIdentity { user: "a\nb".into(), shell: "/bin/sh".into() },
        WslIdentity { user: "dev".into(), shell: "bin/sh".into() },
    ] {
        assert!(!bad.is_valid(), "{bad:?}");
        // The host drops it, so the reliable hello is never refused for it.
        let wsl = WslKernel { identity: Some(bad.clone()), fallback: None };
        let event = HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: Some(wsl) };
        let HostBody::KernelHello(wire) = HostBody::from(&event) else { panic!("a hello") };
        assert_eq!(wire.wsl, None);
        // A daemon that gets one anyway (a host of another build) reads it as absent.
        let raw = pb::KernelHello {
            wsl: Some(pb::WslIdentity { user: bad.user, shell: bad.shell }),
            ..wire
        };
        let read = HostEvent::try_from(HostBody::KernelHello(raw)).expect("never refused");
        assert_eq!(read, HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None });
    }
}

#[test]
fn a_wsl_kernels_fallback_mode_is_named_with_its_reason_and_checked() {
    // Spec §6.10: "the surface shows that it is in fallback mode".
    let wsl = WslKernel { identity: None, fallback: Some(WslFallbackReason::ChecksumMismatch) };
    let hello = HostEvent::KernelHello { level: KernelLevel::Raw, cwd: None, wsl: Some(wsl) };
    let HostBody::KernelHello(wire) = HostBody::from(&hello) else { panic!("a hello") };
    let fallback = wire.fallback.expect("the fallback is on the wire");
    assert_eq!(fallback.mode, crate::common::pb::WslFallbackMode::WslExe as i32);
    assert_eq!(fallback.reason, crate::common::pb::WslFallbackReason::ChecksumMismatch as i32);
    let old = OldKernelHello::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old.level, crate::common::pb::KernelLevel::Raw as i32, "a daemon of 1.2 reads RAW");
    assert_eq!(HostEvent::try_from(HostBody::KernelHello(wire.clone())), Ok(hello));
    // An unknown or unspecified mode or reason (a later build's) reads as a fallback for an
    // unknown reason, never as a malformed hello (security review, M3-14).
    let unknown = |mode: i32, reason: i32| {
        let wire = pb::KernelHello {
            fallback: Some(crate::common::pb::WslFallback { mode, reason }),
            ..wire.clone()
        };
        HostEvent::try_from(HostBody::KernelHello(wire))
    };
    let read_as = |reason| {
        let wsl = WslKernel { identity: None, fallback: Some(reason) };
        Ok(HostEvent::KernelHello { level: KernelLevel::Raw, cwd: None, wsl: Some(wsl) })
    };
    let wsl_exe = crate::common::pb::WslFallbackMode::WslExe as i32;
    let reason = crate::common::pb::WslFallbackReason::ChecksumMismatch as i32;
    assert_eq!(unknown(0, reason), read_as(WslFallbackReason::ChecksumMismatch));
    assert_eq!(unknown(9, reason), read_as(WslFallbackReason::ChecksumMismatch));
    assert_eq!(unknown(wsl_exe, 77), read_as(WslFallbackReason::Unknown));
    assert_eq!(unknown(wsl_exe, 0), read_as(WslFallbackReason::Unknown));
    // `Unknown` goes out as UNSPECIFIED and comes back as itself.
    let wsl = WslKernel { identity: None, fallback: Some(WslFallbackReason::Unknown) };
    let hello = HostEvent::KernelHello { level: KernelLevel::Raw, cwd: None, wsl: Some(wsl) };
    assert_eq!(HostEvent::try_from(HostBody::from(&hello)), Ok(hello));
    // A fallback that also names an agent identity is refused: only the host's code writes it.
    let both = pb::KernelHello {
        wsl: Some(pb::WslIdentity { user: "dev".into(), shell: "/bin/sh".into() }),
        ..wire
    };
    assert!(HostEvent::try_from(HostBody::KernelHello(both)).is_err());
}

#[test]
fn a_lost_kernel_ends_the_session_with_its_reason() {
    // Spec §6.6 `Lost(reason)`, §6.8 "WSL VM shutdown".
    let lost = HostEvent::KernelLost { reason: LostReason::WslStopped, at: Timestamp(9) };
    let body = HostBody::from(&lost);
    assert!(is_reliable(&body) && ends_session(&body) && lost.ends_session());
    let HostBody::KernelLost(wire) = &body else { panic!("kernel_lost") };
    assert_eq!(wire.reason, crate::common::pb::LostReason::WslStopped as i32);
    assert_eq!(HostEvent::try_from(body.clone()), Ok(lost));
    let unknown = HostBody::KernelLost(pb::KernelLost { reason: 0, at_ms: 9 });
    assert!(HostEvent::try_from(unknown).is_err(), "a lost kernel names its reason");
    for not_final in [HostBody::from(&events()[0]), HostBody::from(&events()[1])] {
        assert!(!ends_session(&not_final));
    }
}

#[test]
fn hosts_of_1_3_and_daemons_of_1_2_meet_at_1_2() {
    // Spec §6.8: a newer host meets an older daemon; minors only add.
    let host = hello(ClientKind::Host, "0.3.0", &[V1_3], &[]);
    let accepted = accept_hello(&host, &[V1_2], ACCEPTED_KINDS).unwrap();
    assert_eq!(accepted.negotiated, V1_2);
    assert!(!supports_crop(accepted.negotiated), "the host's endpoint refuses submissions");
    assert!(!supports_paths(accepted.negotiated), "the daemon asks no path");
    let both = accept_hello(&host, &[V1_3], ACCEPTED_KINDS).unwrap();
    assert!(supports_crop(both.negotiated) && supports_paths(both.negotiated));
}
