//! The real `consoled` binary behind its real endpoint, driven by `console_client` and by raw
//! connections (spec §6.1, §6.8, §7.1, §7.2, §7.5, §12.2).
//!
//! Each test starts its own daemon on a unique channel with a private temporary `--data-dir`,
//! as a child process that a guard kills on every exit path. The detached start through
//! `console_client`'s autostart, and the killed client process, are in `launch.rs`.

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use console_client::{Client, ClientError, ClientEvent, DisconnectReason, Operation};
use console_protocol::ProtocolVersion;
use console_protocol::client::{CLIENT_SUPPORTED, CURRENT, DAEMON_SUPPORTED, pb};
use console_protocol::common::handshake::{ClientKind, check_ack, hello};
use console_protocol::common::{ErrorCode, RemoteError};

mod common;

use common::{
    DataDir, Raw, Received, Reply, Request, STEP, TestDaemon, hex, logged_instances, request,
    status_request, wait_until,
};

fn clients(client: &Client) -> u32 {
    client.daemon_status().expect("status").clients
}

/// Whether `received` is the answer `request_id` got, a daemon status.
fn is_status(received: &Received, request_id: u64) -> bool {
    matches!(
        received,
        Received::Frame(pb::ServerMessage { request_id: id, body: Some(Reply::DaemonStatus(_)) })
            if *id == request_id
    )
}

// --- 1. Handshake (spec §7.2) ------------------------------------------------------------------

#[test]
fn handshake_reports_the_negotiated_version_channel_and_instance() {
    let daemon = TestDaemon::start("hs");
    let client = daemon.client();
    assert_eq!(client.negotiated(), CURRENT);
    assert_eq!(client.daemon().channel, daemon.channel);
    assert_eq!(client.daemon().version, env!("CARGO_PKG_VERSION"));
    assert!(client.daemon().capabilities.is_empty());
    assert_eq!(client.spawned(), None, "nothing was started by this connect");

    // The same on the wire.
    let mut raw = Raw::connect(&daemon.channel);
    let ack = check_ack(&raw.handshake(), CLIENT_SUPPORTED).expect("a valid acknowledgement");
    assert_eq!(ack.negotiated, CURRENT);
    assert_eq!(ack.channel, daemon.channel);
    // Spec §7.2: one random value per daemon process, the same on every connection, and the
    // one the daemon logged with its process ID.
    assert_eq!(ack.instance, client.daemon().instance);
    let mut again = Raw::connect(&daemon.channel);
    let second = check_ack(&again.handshake(), CLIENT_SUPPORTED).unwrap();
    assert_eq!(second.instance, ack.instance);
    assert_eq!(
        logged_instances(&daemon.log()),
        [(daemon.pid(), hex(&ack.instance.to_bytes()))],
        "{}",
        daemon.log()
    );
    // And what `daemon_status` says.
    assert_eq!(client.daemon_status().unwrap().instance_id, ack.instance.to_bytes());
}

// --- 2. Refused handshakes ---------------------------------------------------------------------

#[test]
fn a_hello_with_only_an_unknown_major_gets_incompatible_version_and_a_close() {
    let daemon = TestDaemon::start("major");
    for major in [CURRENT.major + 8, 1] {
        let mut raw = Raw::connect(&daemon.channel);
        let request_id = raw.send_hello(&[ProtocolVersion::new(major, 0)]);
        match raw.recv(STEP) {
            Received::Frame(pb::ServerMessage { request_id: id, body: Some(Reply::Error(e)) }) => {
                assert_eq!(id, request_id);
                let error = RemoteError::from(e);
                assert_eq!(error.code, ErrorCode::IncompatibleVersion);
                // Spec §6.8 "Version skew": the refusal says what the daemon speaks.
                let versions = error.daemon.expect("the daemon's versions");
                assert_eq!(versions.supported, DAEMON_SUPPORTED);
                assert_eq!(versions.version, env!("CARGO_PKG_VERSION"));
            }
            other => panic!("expected INCOMPATIBLE_VERSION, got {other:?}"),
        }
        assert_eq!(raw.recv(STEP), Received::Closed);
    }
    // The daemon is unimpressed.
    assert_eq!(clients(&daemon.client()), 1);
}

#[test]
fn a_first_frame_that_is_not_hello_gets_unsupported_and_a_close() {
    let daemon = TestDaemon::start("first");
    let mut raw = Raw::connect(&daemon.channel);
    let request_id = raw.send(status_request());
    raw.expect_error_then_close(request_id, ErrorCode::Unsupported);
    assert_eq!(clients(&daemon.client()), 1);
}

/// The client endpoint serves the GUI, the CLI, and CROP producers (spec §7.2); a peer that
/// says it is a session host is refused there.
#[test]
fn a_peer_of_a_kind_the_endpoint_does_not_serve_is_refused() {
    let daemon = TestDaemon::start("kind");
    let mut raw = Raw::connect(&daemon.channel);
    let request_id = raw.send_hello_as(ClientKind::Host, CLIENT_SUPPORTED);
    raw.expect_error_then_close(request_id, ErrorCode::PermissionDenied);
    for kind in [ClientKind::Gui, ClientKind::Cli, ClientKind::Crop] {
        let mut raw = Raw::connect(&daemon.channel);
        let request_id = raw.send_hello_as(kind, CLIENT_SUPPORTED);
        assert!(
            matches!(raw.recv(STEP), Received::Frame(pb::ServerMessage { request_id: id, body: Some(Reply::HelloAck(_)) }) if id == request_id),
            "{kind:?}"
        );
    }
}

#[test]
fn a_connection_without_hello_is_closed_after_the_timeout() {
    let daemon = TestDaemon::start("mute");
    let begun = Instant::now();
    let raw = Raw::connect(&daemon.channel);
    // Not before the 5 s limit ...
    assert_eq!(raw.recv(Duration::from_secs(4)), Received::Timeout);
    // ... and soon after it.
    assert_eq!(raw.recv(Duration::from_secs(10)), Received::Closed);
    let closed_after = begun.elapsed();
    assert!(closed_after >= Duration::from_secs(5), "closed after {closed_after:?}");
    assert_eq!(clients(&daemon.client()), 1);
}

// --- 3. Malformed input (spec §12.2 "IPC") -----------------------------------------------------

#[test]
fn garbage_and_oversized_frames_close_only_their_own_connection() {
    let mut daemon = TestDaemon::start("junk");
    let bystander = daemon.client();

    // Before the handshake: a valid length, then bytes that are not a message.
    let mut raw = Raw::connect(&daemon.channel);
    raw.write_bytes(&[0, 0, 0, 2, 0x12, 0x7F]);
    raw.expect_error_then_close(0, ErrorCode::Unsupported);

    // Before the handshake: a header that announces 4 GiB.
    let mut raw = Raw::connect(&daemon.channel);
    raw.write_bytes(&[0xFF; 4]);
    raw.expect_error_then_close(0, ErrorCode::Unsupported);

    // After the handshake: the same two, one just past the 1 MiB limit, and a frame without
    // a body.
    for bytes in [
        vec![0, 0, 0, 2, 0x12, 0x7F],
        u32::MAX.to_be_bytes().to_vec(),
        (1u32 << 20 | 1).to_be_bytes().to_vec(),
    ] {
        let mut raw = Raw::connect(&daemon.channel);
        raw.handshake();
        raw.write_bytes(&bytes);
        raw.expect_error_then_close(0, ErrorCode::Unsupported);
    }
    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();
    raw.send_frame(&pb::ClientMessage { request_id: 7, operation_id: Vec::new(), body: None });
    raw.expect_error_then_close(7, ErrorCode::Unsupported);

    // Random-looking bytes of some length.
    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();
    let noise: Vec<u8> =
        (0..4096u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    raw.write_bytes(&noise);
    match raw.recv(STEP) {
        Received::Frame(frame) => {
            assert!(matches!(frame.body, Some(Reply::Error(_))), "unexpected frame {frame:?}");
            assert_eq!(raw.recv(STEP), Received::Closed);
        }
        other => panic!("expected a typed error and a close, got {other:?}"),
    }

    // The client that was connected the whole time keeps working.
    assert!(daemon.is_running(), "the daemon died");
    assert_eq!(clients(&bystander), 1);
}

/// Spec §7.5: every request gets exactly one answer. What the daemon does not serve yet is a
/// typed `UNSUPPORTED`, and malformed requests are answered too; the connection goes on.
#[test]
fn every_request_gets_exactly_one_answer_and_unserved_ones_are_unsupported() {
    let daemon = TestDaemon::start("unsup");
    let client = daemon.client();
    // Served: the queries answer from an empty store, and a subscription to kernel session
    // status (which lists none).
    for body in [
        Request::ListWorkspaces(pb::ListWorkspaces::default()),
        Request::ListKernelSessions(pb::ListKernelSessions::default()),
        Request::SubscribeKernelSessions(pb::SubscribeKernelSessions {}),
    ] {
        let what = format!("{body:?}");
        assert!(client.request(body).is_ok(), "{what}");
    }
    let unserved = [
        // A name with a control character is malformed (spec §12.2).
        Request::CreateWorkspace(pb::CreateWorkspace { name: "w\u{7}".into(), roots: Vec::new() }),
        // A malformed ID is UNSUPPORTED too (spec §7.3).
        Request::CreateSurface(pb::CreateSurface { profile: vec![1; 16], title: "t".into() }),
        // A fetch without its source is malformed.
        Request::FetchOutput(pb::FetchOutput::default()),
    ];
    for body in unserved {
        let what = format!("{body:?}");
        let answer = client.request(body);
        assert_eq!(
            answer.as_ref().err().and_then(ClientError::code),
            Some(ErrorCode::Unsupported),
            "{what}: {answer:?}"
        );
    }

    // On the wire: a mutating request without an operation ID, a query with one, a second
    // hello. One answer each, in order, and nothing else.
    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();
    let stop = raw.send(Request::StopDaemon(pb::StopDaemon { force: true, hand_over: false }));
    raw.send_frame(&pb::ClientMessage {
        request_id: 100,
        operation_id: vec![9; 16],
        body: Some(status_request()),
    });
    let second_hello = raw.send(Request::Hello(hello(ClientKind::Cli, "x", CLIENT_SUPPORTED, &[])));
    let status = raw.send(status_request());
    for expected in [stop, 100, second_hello] {
        match raw.recv(STEP) {
            Received::Frame(pb::ServerMessage { request_id, body: Some(Reply::Error(e)) }) => {
                assert_eq!(request_id, expected);
                assert_eq!(RemoteError::from(e).code, ErrorCode::Unsupported);
            }
            other => panic!("expected UNSUPPORTED for request {expected}, got {other:?}"),
        }
    }
    assert!(is_status(&raw.recv(STEP), status));
    assert_eq!(raw.recv(Duration::from_millis(300)), Received::Timeout, "exactly one answer each");
    assert!(
        daemon.client().daemon_status().is_ok(),
        "the stop without an operation ID was not carried out"
    );
}

/// Spec §7.5: a mutating request repeated with its operation ID after a lost connection is
/// answered with the first outcome and not carried out again.
#[test]
fn an_operation_repeated_on_a_new_connection_gets_its_first_answer() {
    let daemon = TestDaemon::start("opid");
    let operation = Operation::new(Request::CreateView(pb::CreateView {
        workspace: vec![1; 16],
        name: "v".into(),
        layout: None,
    }))
    .unwrap();
    let first = daemon.client();
    let answer = first.perform(&operation);
    assert_eq!(answer.as_ref().err().and_then(ClientError::code), Some(ErrorCode::Unsupported));
    drop(first);
    let again = daemon.client();
    let repeated = again.perform(&operation);
    assert_eq!(repeated.as_ref().err().and_then(ClientError::code), Some(ErrorCode::Unsupported));
    assert_eq!(format!("{answer:?}"), format!("{repeated:?}"), "the first answer, word for word");

    // The same operation ID on another kind of request is malformed.
    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();
    let id = operation.id().to_bytes().to_vec();
    raw.send_frame(&pb::ClientMessage {
        request_id: 5,
        operation_id: id,
        body: Some(Request::StopDaemon(pb::StopDaemon { force: true, hand_over: false })),
    });
    match raw.recv(STEP) {
        Received::Frame(pb::ServerMessage { request_id: 5, body: Some(Reply::Error(e)) }) => {
            assert_eq!(RemoteError::from(e).code, ErrorCode::Unsupported);
        }
        other => panic!("expected UNSUPPORTED, got {other:?}"),
    }
    assert!(wait_until(STEP, || clients(&again) == 2), "the stop was not carried out");
}

/// Text that a client chose must not reach the log, or the operator's terminal in
/// `--foreground` mode, as it is: no escape sequence, no bell (spec §12.2 "Logs").
#[test]
fn control_characters_from_a_client_never_reach_the_log_or_the_terminal() {
    let daemon = TestDaemon::start_foreground("esc");
    // "Clear the screen", then ring the bell, then try to forge a log line.
    let hostile = "1.0\u{1b}[2J\u{7}\r\n2026-01-01T00:00:00Z  INFO forged";
    let mut raw = Raw::connect(&daemon.channel);
    let request_id =
        raw.send(Request::Hello(hello(ClientKind::Cli, hostile, CLIENT_SUPPORTED, &[])));
    match raw.recv(STEP) {
        Received::Frame(frame) => {
            assert_eq!(frame.request_id, request_id);
            assert!(matches!(frame.body, Some(Reply::HelloAck(_))), "{frame:?}");
        }
        other => panic!("expected HelloAck, got {other:?}"),
    }

    let escaped = "1.0\\u{1b}[2J\\u{7}\\r\\n2026-01-01T00:00:00Z  INFO forged";
    let stderr_file = common::stderr_path(daemon.dir.path());
    let stderr = || String::from_utf8_lossy(&std::fs::read(&stderr_file).unwrap()).into_owned();
    assert!(
        wait_until(STEP, || daemon.log().contains(escaped) && stderr().contains(escaped)),
        "the client's version was not logged in escaped form\n--- log:\n{}\n--- stderr:\n{}",
        daemon.log(),
        stderr()
    );
    for (name, text) in [("log file", daemon.log()), ("standard error", stderr())] {
        let controls: Vec<char> =
            text.chars().filter(|c| c.is_control() && !matches!(c, '\n' | '\r')).collect();
        assert!(controls.is_empty(), "{name} contains control characters {controls:?}");
        assert!(
            !text.lines().any(|line| line.trim_start().starts_with("2026-01-01T00:00:00Z")),
            "{name} contains a line the client forged:\n{text}"
        );
    }
    // The connection itself is a perfectly good one.
    let request_id = raw.send(status_request());
    assert!(is_status(&raw.recv(STEP), request_id));
}

// --- Requests faster than answers (spec §6.5) ---------------------------------------------------

/// A client may send requests as fast as it likes. Far more requests than the daemon's
/// outbound queue holds, written at once while the client keeps reading: every one is
/// answered, in order, and the client is not disconnected.
#[test]
fn twenty_thousand_pipelined_requests_are_all_answered_in_order() {
    const REQUESTS: u64 = 20_000;
    let daemon = TestDaemon::start("pipe");
    assert!(REQUESTS as usize > 4 * consoled::hub::Limits::default().outbound_queue_frames);
    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();

    let first_id = 1_000;
    let bytes =
        common::encode_frames((0..REQUESTS).map(|i| request(first_id + i, status_request())));
    let begun = Instant::now();
    // One write; the reader thread of `raw` takes the answers meanwhile.
    raw.write_bytes(&bytes);
    for i in 0..REQUESTS {
        let received = raw.recv(STEP);
        assert!(
            is_status(&received, first_id + i),
            "after {i} of {REQUESTS} answers: {received:?}"
        );
    }
    println!(
        "{REQUESTS} pipelined status requests ({} bytes) answered in {:?}",
        bytes.len(),
        begun.elapsed()
    );

    // Still connected, and the daemon did not count it as slow.
    let request_id = raw.send(status_request());
    assert!(is_status(&raw.recv(STEP), request_id));
    // The daemon logs `why=...` when it disconnects a client by its own decision.
    assert!(!daemon.log().contains("why="), "{}", daemon.log());
    assert_eq!(clients(&daemon.client()), 2);
}

/// The other half: a client that sends a flood of requests and reads its answers late. The
/// daemon must hold the requests back, not drop answers and not disconnect the client, and
/// must serve everybody else meanwhile. When the client reads, every answer is there, in order.
#[test]
fn a_client_that_reads_its_answers_late_is_held_back_and_not_disconnected() {
    use std::io::Write;

    const REQUESTS: u64 = 60_000;
    let daemon = TestDaemon::start("late");
    let other = daemon.client();
    let mut raw = Raw::connect_unread(&daemon.channel);

    // The handshake and the flood in one stream of bytes, far more than the pipe and the
    // daemon's queue hold together.
    let hello = hello(ClientKind::Cli, "0.0.1-test", CLIENT_SUPPORTED, &[]);
    let frames = std::iter::once(request(1, Request::Hello(hello)))
        .chain((0..REQUESTS).map(|i| request(2 + i, status_request())));
    let bytes = common::encode_frames(frames);
    let mut stream = raw.clone_stream();
    let writing = std::thread::spawn(move || stream.write_all(&bytes));

    // Nobody reads the answers. The daemon answers what it has room for and then stops taking
    // requests from this client, so the client's write does not finish.
    assert!(wait_until(STEP, || clients(&other) == 2), "the flooding client did not connect");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!writing.is_finished(), "the daemon took requests it had no room to answer");
    assert_eq!(clients(&other), 2, "the client was disconnected for reading late");
    assert!(!daemon.log().contains("why="), "{}", daemon.log());
    // Everybody else is served promptly.
    let begun = Instant::now();
    other.daemon_status().unwrap();
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "another client waited {:?}",
        begun.elapsed()
    );

    // Now the client reads: the acknowledgement, then every answer in order.
    raw.start_reading();
    assert!(matches!(
        raw.recv(STEP),
        Received::Frame(pb::ServerMessage { request_id: 1, body: Some(Reply::HelloAck(_)) })
    ));
    for i in 0..REQUESTS {
        let received = raw.recv(STEP);
        assert!(is_status(&received, 2 + i), "after {i} of {REQUESTS} answers: {received:?}");
    }
    writing.join().unwrap().expect("the client's write");
    assert_eq!(clients(&other), 2);
}

/// Flood, never read, then leave. One connection sends far more requests than the daemon's
/// queue holds and closes without having read a byte. The daemon forgets it promptly: the
/// client count returns, nothing else changed, and the next client is served as usual.
#[test]
fn a_flooding_client_that_closes_without_reading_is_forgotten() {
    use std::io::Write;

    const REQUESTS: u64 = 60_000;
    let daemon = TestDaemon::start("flood");
    let other = daemon.client();
    let before = other.daemon_status().unwrap();
    assert_eq!(before.clients, 1);

    let raw = Raw::connect_unread(&daemon.channel);
    let hello = hello(ClientKind::Cli, "0.0.1-test", CLIENT_SUPPORTED, &[]);
    let frames = std::iter::once(request(1, Request::Hello(hello)))
        .chain((0..REQUESTS).map(|i| request(2 + i, status_request())));
    let bytes = common::encode_frames(frames);
    let mut stream = raw.clone_stream();
    let writing = std::thread::spawn(move || stream.write_all(&bytes));
    assert!(wait_until(STEP, || clients(&other) == 2), "the flooding client did not connect");
    // Let the flood back up against the daemon, which holds the requests back: however long
    // this waits, the write cannot finish while nobody reads the answers.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!writing.is_finished(), "the daemon swallowed the whole flood");

    // The client leaves without having read anything. Closing its end also ends its own
    // blocked write.
    drop(raw);
    let written = writing.join().expect("the writing thread");
    assert!(written.is_err(), "the flood cannot have been written completely");

    let begun = Instant::now();
    assert!(
        wait_until(STEP, || clients(&other) == 1),
        "the daemon still counts a client that is gone:\n{}",
        daemon.log()
    );
    println!("flood then close: forgotten {:?} after the client closed", begun.elapsed());
    // Nothing but that client's own bookkeeping changed (spec §3.10 invariant).
    let after = other.daemon_status().unwrap();
    assert_eq!((after.instance_id, after.clients), (before.instance_id, 1));
    assert_eq!(clients(&daemon.client()), 2);
}

// --- The log belongs to the lock holder (spec §6.8) ---------------------------------------------

/// A daemon that finds the channel taken leaves quietly: it must not rotate, truncate, or
/// otherwise disturb the serving daemon's log, however large that log is. The serving daemon
/// rotates its own log, and keeps logging into the file at the log's path afterwards.
#[test]
fn a_second_daemon_does_not_rotate_the_serving_daemons_log() {
    use std::io::Write;

    let daemon = TestDaemon::start("rotate");
    let log_file = common::log_path(daemon.dir.path(), &daemon.channel);
    let rotated = std::path::PathBuf::from(format!("{}.1", log_file.display()));
    // Wait until the daemon has logged the end of the readiness probe and is quiet.
    assert!(wait_until(STEP, || daemon.log().contains("client disconnected")), "{}", daemon.log());

    // The log grows past the rotation limit (here: by hand).
    let filler_line = format!("{}\n", "filler ".repeat(146));
    let lines = consoled::logging::MAX_LOG_BYTES as usize / filler_line.len() + 2;
    let mut file = std::fs::OpenOptions::new().append(true).open(&log_file).unwrap();
    file.write_all(filler_line.repeat(lines).as_bytes()).unwrap();
    drop(file);
    let size_before = std::fs::metadata(&log_file).unwrap().len();
    assert!(size_before > consoled::logging::MAX_LOG_BYTES);

    // A second daemon on the channel: exit code 3, one appended line, nothing renamed.
    let mut second = common::spawn_daemon(&daemon.channel, daemon.dir.path(), 600);
    let status = common::wait_exit(&mut second, STEP);
    if status.is_none() {
        let _ = second.kill();
        let _ = second.wait();
    }
    assert_eq!(
        status.expect("the second daemon did not exit").code(),
        Some(i32::from(consoled::exit_code::ALREADY_RUNNING))
    );
    assert!(!rotated.exists(), "the daemon that lost the lock rotated the log");
    let log = daemon.log();
    assert!(log.contains(consoled::log_message::LISTENING), "the serving daemon's lines are gone");
    let last = log.lines().last().unwrap();
    assert!(last.contains(consoled::log_message::ALREADY_RUNNING), "last line: {last}");
    let size_after = std::fs::metadata(&log_file).unwrap().len();
    assert_eq!(size_after, size_before + last.len() as u64 + 1, "exactly one line was appended");

    // The serving daemon logs again: it holds the lock, so it rotates, and its new lines are
    // in the file at the log's path, not in the one that was moved away. It did not write the
    // filler itself, so it learns of the size at its next look at the file, which it takes at
    // the latest after 64 lines or one second of logging: keep it logging until then.
    assert!(
        wait_until(STEP, || {
            drop(daemon.client());
            rotated.exists()
        }),
        "the lock holder did not rotate its full log"
    );
    let client = daemon.client();
    assert!(
        wait_until(STEP, || daemon.log().contains("client connected")),
        "the serving daemon lost its log after the rotation:\n{}",
        daemon.log()
    );
    let new_log = daemon.log();
    assert!(!new_log.contains("filler"), "the new log starts empty");
    assert!((new_log.len() as u64) < consoled::logging::MAX_LOG_BYTES);
    let old = String::from_utf8_lossy(&std::fs::read(&rotated).unwrap()).into_owned();
    assert!(old.contains(consoled::log_message::LISTENING));
    assert!(old.contains(consoled::log_message::ALREADY_RUNNING));
    assert!(client.daemon_status().is_ok());
}

// --- 4. Single instance (spec §6.8) ------------------------------------------------------------

/// Exit code 4: the instance lock is free, but something else already listens on the channel's
/// endpoint (a process squatting the name, which first-instance creation detects, spec §7.1; on
/// Linux and macOS also a daemon with another `--data-dir`). The daemon must not serve, and
/// must say why.
#[test]
fn a_daemon_that_finds_the_endpoint_taken_exits_with_its_own_code() {
    let channel = common::unique_channel("squat");
    let dir = DataDir::new();
    // This test process holds the endpoint, and no instance lock.
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let listener = {
        let _in_runtime = runtime.enter();
        console_platform::ipc::Listener::bind(&channel).expect("bind the endpoint")
    };

    let mut daemon = common::spawn_daemon(&channel, dir.path(), 600);
    let status = common::wait_exit(&mut daemon, STEP);
    if status.is_none() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    assert_eq!(
        status.expect("the daemon did not exit").code(),
        Some(i32::from(consoled::exit_code::ENDPOINT_IN_USE))
    );
    assert_eq!(consoled::exit_code::ENDPOINT_IN_USE, 4);
    let log = std::fs::read_to_string(common::log_path(dir.path(), &channel)).unwrap();
    assert!(log.contains(consoled::log_message::ENDPOINT_IN_USE), "{log}");
    assert!(!log.contains(consoled::log_message::LISTENING), "{log}");

    // It released the instance lock on its way out: once the endpoint is free, a daemon runs.
    drop(listener);
    drop(runtime);
    let mut daemon = common::spawn_daemon(&channel, dir.path(), 600);
    let served = wait_until(STEP, || Client::connect(&common::options(&channel)).is_ok());
    let _ = daemon.kill();
    let _ = daemon.wait();
    assert!(served, "no daemon could serve the channel after the endpoint was released");
}

#[test]
fn a_second_daemon_on_the_same_channel_exits_with_the_documented_code() {
    let daemon = TestDaemon::start("single");
    let client = daemon.client();

    let mut second = common::spawn_daemon(&daemon.channel, daemon.dir.path(), 600);
    let status = common::wait_exit(&mut second, STEP);
    if status.is_none() {
        let _ = second.kill();
        let _ = second.wait();
    }
    let status = status.expect("the second daemon did not exit");
    assert_eq!(status.code(), Some(i32::from(consoled::exit_code::ALREADY_RUNNING)));
    assert_eq!(consoled::exit_code::ALREADY_RUNNING, 3);

    // The first keeps serving, on the connection it had and on new ones.
    assert_eq!(clients(&client), 1);
    let again = daemon.client();
    assert!(again.same_daemon(&client));
    // It said why it left, quietly.
    assert!(daemon.log().contains(consoled::log_message::ALREADY_RUNNING), "{}", daemon.log());
}

#[test]
fn daemons_on_different_channels_run_side_by_side() {
    let one = TestDaemon::start("side-a");
    let two = TestDaemon::start("side-b");
    let (a, b) = (one.client(), two.client());
    assert!(!a.same_daemon(&b));
    assert_eq!((&a.daemon().channel, &b.daemon().channel), (&one.channel, &two.channel));
    // Their clients are separate.
    let _also_a = one.client();
    assert_eq!((clients(&a), clients(&b)), (2, 1));
}

// --- 5. Status and stop (spec §6.1 `console daemon status|stop`) --------------------------------

#[test]
fn status_counts_clients_and_stop_ends_the_daemon_with_code_zero() {
    let mut daemon = TestDaemon::start("status");
    let a = daemon.client();
    let status = a.daemon_status().unwrap();
    assert_eq!(status.daemon_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(status.channel, daemon.channel.as_str());
    assert_eq!(status.instance_id, a.daemon().instance.to_bytes());
    assert_eq!((status.clients, status.kernel_sessions), (1, 0));

    let b = daemon.client();
    let status = a.daemon_status().unwrap();
    assert_eq!(status.clients, 2);
    assert!(a.daemon_status().unwrap().uptime_ms >= status.uptime_ms);

    // A client leaves; nothing else changes (spec §3.10 invariant).
    drop(b);
    assert!(wait_until(STEP, || clients(&a) == 1));

    // With no kernel session live a stop needs no force and ends none.
    let events = a.events();
    let stopping = a.stop_daemon(false).unwrap();
    assert!(stopping.ending_kernels.is_empty());
    assert_eq!(daemon.wait_exit(STEP), Some(i32::from(consoled::exit_code::OK)));
    assert_eq!(
        events.recv_timeout(STEP).unwrap(),
        ClientEvent::Disconnected(DisconnectReason::Remote)
    );
    assert!(matches!(a.daemon_status(), Err(ClientError::Disconnected)));
    assert!(matches!(
        Client::connect(&common::options(&daemon.channel)),
        Err(ClientError::NotRunning)
    ));
    assert!(daemon.log().contains(consoled::log_message::STOPPED));
}

/// Spec §7.2: a restarted daemon is another daemon process, with another instance ID, on the
/// same channel and directory.
#[test]
fn a_restarted_daemon_has_a_new_instance_id_and_the_channel_is_free_again() {
    let mut daemon = TestDaemon::start("stop");
    let first = daemon.client();
    let first_instance = first.daemon().instance;
    first.stop_daemon(true).unwrap();
    assert_eq!(daemon.wait_exit(STEP), Some(i32::from(consoled::exit_code::OK)));

    // Lock and endpoint are released: a new daemon takes the same channel and directory.
    daemon.restart(600);
    let second = daemon.client();
    assert_ne!(second.daemon().instance, first_instance);
    assert!(!second.same_daemon(&first));
    let logged = logged_instances(&daemon.log());
    assert_eq!(logged.len(), 2, "{}", daemon.log());
    assert_eq!(logged[0].1, hex(&first_instance.to_bytes()));
    assert_eq!(logged[1], (daemon.pid(), hex(&second.daemon().instance.to_bytes())));
}

// --- 6. Idle exit (spec §6.1) ------------------------------------------------------------------

#[test]
fn an_idle_daemon_exits_with_code_zero() {
    let mut daemon = TestDaemon::start_with("idle", 1);
    let begun = Instant::now();
    assert_eq!(daemon.wait_exit(Duration::from_secs(5)), Some(i32::from(consoled::exit_code::OK)));
    println!("idle exit after {:?} (limit 1 s, counted from the readiness probe)", begun.elapsed());
    let log = daemon.log();
    assert!(log.contains(consoled::log_message::IDLE_EXIT), "{log}");
    assert!(log.contains(consoled::log_message::STOPPED), "{log}");
    assert!(matches!(
        Client::connect(&common::options(&daemon.channel)),
        Err(ClientError::NotRunning)
    ));
}

/// `--idle-exit-secs 18446744073709551615` once panicked on "overflow when adding duration to
/// instant". It means "practically never".
#[test]
fn the_largest_idle_exit_time_is_accepted() {
    let mut daemon = TestDaemon::start_with("huge", u64::MAX);
    // The idle deadline is computed when the readiness probe's connection has gone.
    assert!(wait_until(STEP, || daemon.log().contains("client disconnected")), "{}", daemon.log());
    std::thread::sleep(Duration::from_millis(300));
    assert!(daemon.is_running(), "the daemon died:\n{}", daemon.log());
    assert_eq!(clients(&daemon.client()), 1);
    assert!(!daemon.log().contains("panic"), "{}", daemon.log());
}

#[test]
fn a_daemon_with_a_client_does_not_exit_idle() {
    let (mut daemon, client) = TestDaemon::start_connected("busy", 1);

    // A connected client keeps it alive, three idle periods long.
    std::thread::sleep(Duration::from_secs(3));
    assert!(daemon.is_running(), "exited with a client connected");
    assert_eq!(clients(&client), 1);

    // Once it is gone the daemon leaves by itself.
    drop(client);
    assert_eq!(daemon.wait_exit(Duration::from_secs(5)), Some(i32::from(consoled::exit_code::OK)));
}

// --- 7. Request/answer correlation (spec §7.5) -------------------------------------------------

/// Threads share one client and send two kinds of request in turns; every answer reaches the
/// thread that asked, with the kind its request asks for.
#[test]
fn concurrent_requests_on_one_client_get_their_own_answers() {
    const THREADS: u64 = 8;
    const REQUESTS: u64 = 200;
    let daemon = TestDaemon::start("corr");
    let client = daemon.client();
    let start = Arc::new(Barrier::new(THREADS as usize));

    let threads: Vec<_> = (0..THREADS)
        .map(|thread| {
            let (client, start) = (client.clone(), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                for i in 0..REQUESTS {
                    if (thread + i) % 2 == 0 {
                        assert!(client.daemon_status().is_ok(), "thread {thread}, request {i}");
                    } else {
                        let answer = client.request(Request::ListViews(pb::ListViews::default()));
                        assert_eq!(
                            answer.as_ref().err().and_then(ClientError::code),
                            Some(ErrorCode::Unsupported),
                            "thread {thread}, request {i}: {answer:?}"
                        );
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("a request thread failed");
    }
    assert_eq!(clients(&client), 1, "all of it went over one connection");
}

// --- Measurement -------------------------------------------------------------------------------

/// Not a pass/fail gate: prints the connect-plus-handshake latency against a running daemon
/// for the report. Run with `--no-capture` to see it.
#[test]
fn report_connect_plus_handshake_latency() {
    let daemon = TestDaemon::start("lat");
    let options = common::options(&daemon.channel);
    let mut samples: Vec<Duration> = (0..100)
        .map(|_| {
            let begun = Instant::now();
            let client = Client::connect(&options).expect("connect");
            let taken = begun.elapsed();
            drop(client);
            taken
        })
        .collect();
    samples.sort();
    println!(
        "MEASURE connect + handshake, 100 samples: median {:?}, p95 {:?}, max {:?}",
        samples[49], samples[94], samples[99]
    );
}
