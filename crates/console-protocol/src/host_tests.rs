//! Tests for the host protocol: reliable sequence and resume after a daemon restart, credit,
//! typed events and commands on the wire (spec §6.3, §6.5, §6.8, §10.2, §10.4).

use std::path::PathBuf;

use console_domain::env::{EnvPath, ExecEnv};
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers};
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
    let line = LogicalLine {
        text: StyledText::plain("Compiling api v1.4.0").unwrap(),
        cells: 20,
        continues: false,
    };
    vec![
        HostEvent::KernelHello { level: KernelLevel::Full, cwd: cwd.clone() },
        HostEvent::RunStarted { run, at: Timestamp(10), cwd: cwd.clone() },
        HostEvent::Output {
            stream: OutputStream::Run(run),
            first_line: 0,
            lines: vec![line.clone(), line.clone()],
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
    ]
}

#[test]
fn host_events_round_trip_and_are_the_reliable_messages() {
    for (seq, event) in (1u64..).zip(events()) {
        let body = HostBody::try_from(&event).unwrap();
        assert!(is_reliable(&body));
        let message = reliable(seq, body);
        assert_eq!(check_host_message(&message), Ok(()));
        let decoded = pb::HostMessage::decode(message.encode_to_vec().as_slice()).unwrap();
        assert_eq!(HostEvent::try_from(decoded.body.unwrap()), Ok(event));
    }
}

#[test]
fn reliable_messages_carry_a_sequence_number_and_others_do_not() {
    let event = HostBody::try_from(&HostEvent::SpawnFailed(FailureReason::Other)).unwrap();
    assert!(check_host_message(&reliable(0, event.clone())).is_err());
    let credit = HostBody::Credit(pb::Credit { bytes: 1 });
    assert!(!is_reliable(&credit));
    assert!(check_host_message(&reliable(5, credit.clone())).is_err());
    assert_eq!(check_host_message(&reliable(0, credit)), Ok(()));
    assert!(check_host_message(&pb::HostMessage { seq: 0, body: None }).is_err());
    assert!(HostEvent::try_from(HostBody::Status(pb::HostStatus::default())).is_err());
}

#[test]
fn invalid_host_events_are_refused() {
    let raw_hello = HostBody::KernelHello(pb::KernelHello {
        level: crate::common::pb::KernelLevel::Raw as i32,
        cwd: None,
    });
    assert!(HostEvent::try_from(raw_hello).is_err(), "a Raw-level kernel has no Hello (spec §6.6)");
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
fn credit_is_granted_in_bytes_and_spent_by_data() {
    // Spec §6.3, §6.5: credit-based flow control; out of credit, the sender holds data back.
    let mut credit = Credit::new();
    assert!(!credit.try_spend(1), "credit starts at zero on every connection");
    credit.grant(DAEMON_UNFLUSHED_BUDGET).unwrap();
    let batch = 64 * 1024;
    let mut sent = 0;
    while credit.try_spend(batch) {
        sent += batch;
    }
    assert_eq!(sent, DAEMON_UNFLUSHED_BUDGET);
    assert_eq!(credit.available(), 0);
    // Every grant is at least the frame limit, so the next data message always fits.
    assert_eq!(credit.grant(batch), Err(SmallGrant(batch)));
    assert_eq!(credit.available(), 0);
    credit.grant(MIN_CREDIT_GRANT).unwrap();
    let largest_frame = u64::try_from(crate::common::MAX_FRAME_LEN).unwrap();
    assert!(credit.try_spend(largest_frame));
    credit.grant(u64::MAX).unwrap();
    credit.grant(u64::MAX).unwrap();
    assert_eq!(credit.available(), u64::MAX, "grants saturate");
    assert_eq!(HOST_UNACKED_BUDGET, 8 * 1024 * 1024);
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
    ] {
        assert!(!daemon_message_uses_credit(&control), "{control:?}");
    }
    // Host to daemon: only output and screen count; run events and status never wait for it.
    let output = HostBody::try_from(&events()[2]).unwrap();
    assert!(host_message_uses_credit(&output));
    assert!(host_message_uses_credit(&HostBody::Screen(Default::default())));
    for (i, event) in events().iter().enumerate().filter(|(i, _)| ![2, 3, 4].contains(i)) {
        let body = HostBody::try_from(event).unwrap();
        assert!(!host_message_uses_credit(&body), "event {i}");
    }
    for control in [
        HostBody::Hello(Default::default()),
        HostBody::Status(Default::default()),
        HostBody::Credit(Default::default()),
    ] {
        assert!(!host_message_uses_credit(&control));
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
    assert!(HostCommand::try_from(missing).is_err());
    let extra =
        DaemonBody::try_from(&HostCommand::Launch { launch, size, raw_run: Some(run) }).unwrap();
    assert!(HostCommand::try_from(extra).is_err());
}

#[test]
fn hosts_and_daemons_of_this_build_agree() {
    assert_eq!(negotiate(HOST_SUPPORTED, DAEMON_SUPPORTED), Ok(CURRENT));
    let offer = hello(ClientKind::Host, "0.1.0", HOST_SUPPORTED, &[]);
    assert!(accept_hello(&offer, DAEMON_SUPPORTED, ACCEPTED_KINDS).is_ok());
    let gui = hello(ClientKind::Gui, "0.1.0", HOST_SUPPORTED, &[]);
    assert!(accept_hello(&gui, DAEMON_SUPPORTED, ACCEPTED_KINDS).is_err());
}
