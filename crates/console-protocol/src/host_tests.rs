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
fn credit_is_granted_in_bytes_and_spent_by_messages() {
    // Spec §6.3, §6.5: credit-based flow control; out of credit, the sender holds back.
    let mut credit = Credit::new();
    assert!(!credit.try_spend(1));
    credit.grant(DAEMON_UNFLUSHED_BUDGET);
    let batch = 64 * 1024;
    let mut sent = 0;
    while credit.try_spend(batch) {
        sent += batch;
    }
    assert_eq!(sent, DAEMON_UNFLUSHED_BUDGET);
    assert_eq!(credit.available(), 0);
    credit.grant(batch);
    assert!(credit.try_spend(batch));
    credit.grant(u64::MAX);
    credit.grant(u64::MAX);
    assert_eq!(credit.available(), u64::MAX, "grants saturate");

    // Which messages count.
    let output = HostBody::try_from(&events()[2]).unwrap();
    assert!(host_message_uses_credit(&output));
    assert!(host_message_uses_credit(&HostBody::Screen(Default::default())));
    assert!(!host_message_uses_credit(&HostBody::Credit(pb::Credit { bytes: 1 })));
    assert!(!host_message_uses_credit(&HostBody::Status(pb::HostStatus::default())));
    assert!(daemon_message_uses_credit(&DaemonBody::Input(Default::default())));
    assert!(!daemon_message_uses_credit(&DaemonBody::Ack(pb::Ack { through_seq: 1 })));
    assert_eq!(HOST_UNACKED_BUDGET, 8 * 1024 * 1024);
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
