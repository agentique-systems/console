//! The real `consoled` binary behind its real endpoint, driven by `console_client` and by raw
//! connections (WP M0-06 required tests 1–4, 6, 7, 9–13; spec §4.5, §6.5, §6.7, §13.2).
//!
//! Each test starts its own daemon on a unique channel with a temporary `--data-dir`, as a
//! child process that a guard kills on every exit path. The detached start through
//! `console_client`'s autostart, and the killed client process, are in `launch.rs`.

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use console_client::{Client, ClientError, ClientEvent, DisconnectReason};
use console_protocol::version::{CLIENT_SUPPORTED, CURRENT};
use console_protocol::{ProtocolVersion, capability, pb};
use pb::client_frame::Body as Request;
use pb::server_frame::Body as Reply;

mod common;

use common::{Raw, Received, STEP, TestDaemon, expect_no_event, toy_event, wait_until};

/// The code of a typed error the daemon answered a request with.
fn remote_code<T: std::fmt::Debug>(result: Result<T, ClientError>) -> pb::ErrorCode {
    match result {
        Err(ClientError::Remote(remote)) => remote.code,
        other => panic!("expected a typed error from the daemon, got {other:?}"),
    }
}

fn client_count(client: &Client) -> u32 {
    client.daemon_status().expect("status").client_count
}

// --- 1. Handshake ----------------------------------------------------------------------------

#[test]
fn handshake_reports_the_negotiated_version_channel_and_pid() {
    let daemon = TestDaemon::start("hs");
    let client = daemon.client();
    assert_eq!(client.negotiated(), CURRENT);
    assert_eq!(client.daemon().channel, daemon.channel);
    assert_eq!(client.daemon().pid, daemon.pid());
    assert_eq!(client.daemon().version, env!("CARGO_PKG_VERSION"));
    assert_eq!(client.daemon().capabilities, [capability::TOY, capability::SESSIONS]);
    assert_eq!(client.spawned(), None, "nothing was started by this connect");

    // The same on the wire.
    let mut raw = Raw::connect(&daemon.channel);
    let ack = raw.handshake();
    assert_eq!(ack.negotiated, Some(CURRENT.into()));
    assert_eq!(ack.channel, daemon.channel.as_str());
    assert_eq!(ack.daemon_pid, daemon.pid());
    // C-1.5: 16 random bytes per process: the same on every connection of this process.
    assert_eq!(ack.daemon_instance_id.len(), 16);
    let mut again = Raw::connect(&daemon.channel);
    assert_eq!(again.handshake().daemon_instance_id, ack.daemon_instance_id);
}

// --- 2. Refused handshakes -------------------------------------------------------------------

#[test]
fn a_hello_with_only_an_unknown_major_gets_incompatible_version_and_a_close() {
    let daemon = TestDaemon::start("major");
    let mut raw = Raw::connect(&daemon.channel);
    let request_id = raw.send_hello(&[ProtocolVersion::new(CURRENT.major + 8, 0)]);
    raw.expect_error_then_close(request_id, pb::ErrorCode::IncompatibleVersion);

    // The daemon is unimpressed.
    assert_eq!(daemon.client().ping(1).unwrap(), 1);
}

#[test]
fn a_first_frame_that_is_not_hello_gets_invalid_request_and_a_close() {
    let daemon = TestDaemon::start("first");
    let mut raw = Raw::connect(&daemon.channel);
    let request_id = raw.send(Request::Ping(pb::PingRequest { nonce: 1 }));
    raw.expect_error_then_close(request_id, pb::ErrorCode::InvalidRequest);
    assert_eq!(daemon.client().ping(2).unwrap(), 2);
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
    assert_eq!(daemon.client().ping(3).unwrap(), 3);
}

// --- 3. Malformed input ----------------------------------------------------------------------

#[test]
fn garbage_and_oversized_frames_close_only_their_own_connection() {
    let mut daemon = TestDaemon::start("junk");
    let bystander = daemon.client();
    let events = bystander.events();
    let toy = bystander.toy_create(0).unwrap();
    bystander.toy_subscribe(toy, 0).unwrap();

    // Before the handshake: a valid length, then bytes that are not a message.
    let mut raw = Raw::connect(&daemon.channel);
    raw.write_bytes(&[0, 0, 0, 2, 0x12, 0x7F]);
    raw.expect_error_then_close(0, pb::ErrorCode::InvalidRequest);

    // Before the handshake: a header that announces 4 GiB.
    let mut raw = Raw::connect(&daemon.channel);
    raw.write_bytes(&[0xFF; 4]);
    raw.expect_error_then_close(0, pb::ErrorCode::InvalidRequest);

    // After the handshake: the same two, and a frame without a body.
    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();
    raw.write_bytes(&[0, 0, 0, 2, 0x12, 0x7F]);
    raw.expect_error_then_close(0, pb::ErrorCode::InvalidRequest);

    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();
    raw.write_bytes(&u32::MAX.to_be_bytes());
    raw.expect_error_then_close(0, pb::ErrorCode::InvalidRequest);

    let mut raw = Raw::connect(&daemon.channel);
    raw.handshake();
    raw.send_frame(&pb::ClientFrame { request_id: 7, operation_id: Vec::new(), body: None });
    raw.expect_error_then_close(7, pb::ErrorCode::InvalidRequest);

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

    // The client that was connected the whole time keeps working, and so does its resource.
    assert!(daemon.is_running(), "the daemon died");
    assert_eq!(bystander.toy_bump(toy).unwrap(), 1);
    assert_eq!(toy_event(&events), (1, 1));
    let status = bystander.daemon_status().unwrap();
    assert_eq!((status.client_count, status.live_resource_count), (1, 1));
}

#[test]
fn requests_for_what_the_daemon_does_not_hold_are_answered_with_typed_errors() {
    let daemon = TestDaemon::start("unsup");
    let client = daemon.client();
    // A session request that names nothing the daemon holds.
    let input = pb::SessionInputRequest {
        session_id: console_domain::ResourceId::new().to_bytes().to_vec(),
        data: b"x".to_vec(),
    };
    assert_eq!(remote_code(client.request(Request::SessionInput(input))), pb::ErrorCode::NotFound);
    let missing = console_domain::ResourceId::new();
    assert_eq!(remote_code(client.toy_bump(missing)), pb::ErrorCode::NotFound);
    assert_eq!(remote_code(client.toy_subscribe(missing, 0)), pb::ErrorCode::NotFound);
    assert_eq!(remote_code(client.toy_destroy(missing)), pb::ErrorCode::NotFound);
    assert_eq!(remote_code(client.toy_create(1)), pb::ErrorCode::InvalidRequest);
    // The connection is still good.
    assert_eq!(client.ping(4).unwrap(), 4);
}

/// Text that a client chose must not reach the log, or the operator's terminal in
/// `--foreground` mode, as it is: no escape sequence, no bell (spec §13.2).
#[test]
fn control_characters_from_a_client_never_reach_the_log_or_the_terminal() {
    let daemon = TestDaemon::start_foreground("esc");
    // "Clear the screen", then ring the bell, then try to forge a log line.
    let hostile = "1.0\u{1b}[2J\u{7}\r\n2026-01-01T00:00:00Z  INFO forged";
    let mut raw = Raw::connect(&daemon.channel);
    let hello =
        console_protocol::handshake::hello(pb::ClientKind::Cli, hostile, CLIENT_SUPPORTED, &[]);
    let request_id = raw.send(Request::Hello(hello));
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
    raw.send(Request::Ping(pb::PingRequest { nonce: 1 }));
    assert!(
        matches!(raw.recv(STEP), Received::Frame(frame) if frame.body == Some(Reply::Ping(pb::PingResponse { nonce: 1 })))
    );
}

// --- Requests faster than replies (spec §6.4) ------------------------------------------------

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
    let bytes = common::encode_frames((0..REQUESTS).map(|i| pb::ClientFrame {
        request_id: first_id + i,
        operation_id: Vec::new(),
        body: Some(Request::Ping(pb::PingRequest { nonce: i })),
    }));
    let begun = Instant::now();
    // One write; the reader thread of `raw` takes the replies meanwhile.
    raw.write_bytes(&bytes);
    for i in 0..REQUESTS {
        match raw.recv(STEP) {
            Received::Frame(frame) => {
                assert_eq!(frame.request_id, first_id + i, "replies out of order");
                assert_eq!(frame.body, Some(Reply::Ping(pb::PingResponse { nonce: i })));
            }
            other => panic!("after {i} of {REQUESTS} replies: {other:?}"),
        }
    }
    println!(
        "{REQUESTS} pipelined pings ({} bytes) answered in {:?}",
        bytes.len(),
        begun.elapsed()
    );

    // Still connected, and the daemon did not count it as slow.
    raw.send(Request::Ping(pb::PingRequest { nonce: 7 }));
    assert!(
        matches!(raw.recv(STEP), Received::Frame(frame) if frame.body == Some(Reply::Ping(pb::PingResponse { nonce: 7 })))
    );
    // The daemon logs `why=...` when it disconnects a client by its own decision.
    assert!(!daemon.log().contains("why="), "{}", daemon.log());
    assert_eq!(daemon.client().daemon_status().unwrap().client_count, 2);
}

/// The other half: a client that sends a flood of requests and reads its replies late. The
/// daemon must hold the requests back, not drop replies and not disconnect the client, and
/// must serve everybody else meanwhile. When the client reads, every reply is there, in order.
#[test]
fn a_client_that_reads_its_replies_late_is_held_back_and_not_disconnected() {
    use std::io::Write;

    const REQUESTS: u64 = 60_000;
    let daemon = TestDaemon::start("late");
    let other = daemon.client();
    let mut raw = Raw::connect_unread(&daemon.channel);

    // The handshake and the flood in one stream of bytes, far more than the pipe and the
    // daemon's queue hold together.
    let hello = console_protocol::handshake::hello(
        pb::ClientKind::Cli,
        "0.0.1-test",
        CLIENT_SUPPORTED,
        &[],
    );
    let frames = std::iter::once(pb::ClientFrame {
        request_id: 1,
        operation_id: Vec::new(),
        body: Some(Request::Hello(hello)),
    })
    .chain((0..REQUESTS).map(|i| pb::ClientFrame {
        request_id: 2 + i,
        operation_id: Vec::new(),
        body: Some(Request::Ping(pb::PingRequest { nonce: i })),
    }));
    let bytes = common::encode_frames(frames);
    let mut stream = raw.clone_stream();
    let writing = std::thread::spawn(move || stream.write_all(&bytes));

    // Nobody reads the replies. The daemon answers what it has room for and then stops
    // taking requests from this client, so the client's write does not finish.
    assert!(wait_until(STEP, || client_count(&other) == 2), "the flooding client did not connect");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!writing.is_finished(), "the daemon took requests it had no room to answer");
    assert_eq!(client_count(&other), 2, "the client was disconnected for reading late");
    assert!(!daemon.log().contains("why="), "{}", daemon.log());
    // Everybody else is served promptly.
    let begun = Instant::now();
    assert_eq!(other.ping(5).unwrap(), 5);
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "another client waited {:?}",
        begun.elapsed()
    );

    // Now the client reads: the acknowledgement, then every reply in order.
    raw.start_reading();
    assert!(matches!(
        raw.recv(STEP),
        Received::Frame(pb::ServerFrame { request_id: 1, body: Some(Reply::HelloAck(_)) })
    ));
    for i in 0..REQUESTS {
        match raw.recv(STEP) {
            Received::Frame(frame) => {
                assert_eq!(frame.request_id, 2 + i, "replies out of order");
                assert_eq!(frame.body, Some(Reply::Ping(pb::PingResponse { nonce: i })));
            }
            other => panic!("after {i} of {REQUESTS} replies: {other:?}"),
        }
    }
    writing.join().unwrap().expect("the client's write");
    assert_eq!(client_count(&other), 2);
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
    let toy = other.toy_create(0).unwrap();
    let before = other.daemon_status().unwrap();
    assert_eq!((before.client_count, before.live_resource_count), (1, 1));

    let raw = Raw::connect_unread(&daemon.channel);
    let hello = console_protocol::handshake::hello(
        pb::ClientKind::Cli,
        "0.0.1-test",
        CLIENT_SUPPORTED,
        &[],
    );
    let frames = std::iter::once(pb::ClientFrame {
        request_id: 1,
        operation_id: Vec::new(),
        body: Some(Request::Hello(hello)),
    })
    .chain((0..REQUESTS).map(|i| pb::ClientFrame {
        request_id: 2 + i,
        operation_id: Vec::new(),
        body: Some(Request::Ping(pb::PingRequest { nonce: i })),
    }));
    let bytes = common::encode_frames(frames);
    let mut stream = raw.clone_stream();
    let writing = std::thread::spawn(move || stream.write_all(&bytes));
    assert!(wait_until(STEP, || client_count(&other) == 2), "the flooding client did not connect");
    // Let the flood back up against the daemon, which holds the requests back: however long
    // this waits, the write cannot finish while nobody reads the replies.
    std::thread::sleep(Duration::from_millis(500));
    assert!(!writing.is_finished(), "the daemon swallowed the whole flood");

    // The client leaves without having read anything. Closing its end also ends its own
    // blocked write.
    drop(raw);
    let written = writing.join().expect("the writing thread");
    assert!(written.is_err(), "the flood cannot have been written completely");

    let begun = Instant::now();
    assert!(
        wait_until(STEP, || client_count(&other) == 1),
        "the daemon still counts a client that is gone:\n{}",
        daemon.log()
    );
    println!("flood then close: forgotten {:?} after the client closed", begun.elapsed());
    // Nothing but that client's own bookkeeping changed (spec §4.5 invariant).
    let after = other.daemon_status().unwrap();
    assert_eq!((after.pid, after.client_count, after.live_resource_count), (before.pid, 1, 1));
    assert_eq!(other.toy_bump(toy).unwrap(), 1);
    assert_eq!(daemon.client().ping(9).unwrap(), 9);
}

// --- The log belongs to the lock holder (spec §6.7) ------------------------------------------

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
    assert_eq!(client.ping(1).unwrap(), 1);
}

// --- 4. Single instance (spec §6.7) ----------------------------------------------------------

/// Exit code 4: the instance lock is free, but something else already listens on the
/// channel's endpoint (a process squatting the name, spec §13.2; on Linux and macOS also a
/// daemon with another `--data-dir`). The daemon must not serve, and must say why.
#[test]
fn a_daemon_that_finds_the_endpoint_taken_exits_with_its_own_code() {
    let channel = common::unique_channel("squat");
    let dir = tempfile::tempdir().unwrap();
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
    assert_eq!(client.ping(1).unwrap(), 1);
    let again = daemon.client();
    assert_eq!(again.daemon().pid, daemon.pid());
    // It said why it left, quietly.
    assert!(daemon.log().contains(consoled::log_message::ALREADY_RUNNING), "{}", daemon.log());
}

#[test]
fn daemons_on_different_channels_run_side_by_side() {
    let one = TestDaemon::start("side-a");
    let two = TestDaemon::start("side-b");
    let (a, b) = (one.client(), two.client());
    assert_ne!(a.daemon().pid, b.daemon().pid);
    assert_eq!((a.daemon().pid, b.daemon().pid), (one.pid(), two.pid()));
    assert_eq!((&a.daemon().channel, &b.daemon().channel), (&one.channel, &two.channel));

    // Their resources are separate.
    a.toy_create(0).unwrap();
    assert_eq!(a.daemon_status().unwrap().live_resource_count, 1);
    assert_eq!(b.daemon_status().unwrap().live_resource_count, 0);
}

// --- 6. Event sequence -----------------------------------------------------------------------

#[test]
fn toy_events_arrive_in_sequence_without_gaps() {
    let daemon = TestDaemon::start("seq");

    // A counter that advances on request.
    let client = daemon.client();
    let events = client.events();
    let toy = client.toy_create(0).unwrap();
    let subscription = client.toy_subscribe(toy, 0).unwrap();
    assert_eq!((subscription.snapshot, subscription.resume_seq), (false, 0));
    for expected in 1..=25 {
        assert_eq!(client.toy_bump(toy).unwrap(), expected);
    }
    for expected in 1..=25 {
        assert_eq!(toy_event(&events), (expected, expected));
    }
    expect_no_event(&events);

    // A counter that ticks by itself.
    let ticking = daemon.client();
    let ticks = ticking.events();
    let toy = ticking.toy_create(10).unwrap();
    ticking.toy_subscribe(toy, 0).unwrap();
    for expected in 1..=30 {
        assert_eq!(toy_event(&ticks), (expected, expected));
    }
    ticking.toy_destroy(toy).unwrap();
    let listed = ticking.toy_list().unwrap();
    assert_eq!(listed.len(), 1, "only the first counter is left: {listed:?}");
    assert_eq!((listed[0].last_seq, listed[0].value), (25, 25));
}

// --- 7. Reconnect (spec §6.5 "Reliability") --------------------------------------------------

#[test]
fn a_reconnecting_client_resumes_right_after_the_last_event_it_saw() {
    let daemon = TestDaemon::start("resume");
    let driver = daemon.client();
    let toy = driver.toy_create(0).unwrap();

    // The client sees three of five events before its connection goes away mid-stream.
    let client = daemon.client();
    let events = client.events();
    client.toy_subscribe(toy, 0).unwrap();
    for _ in 0..5 {
        driver.toy_bump(toy).unwrap();
    }
    let mut last_seen = 0;
    for expected in 1..=3 {
        assert_eq!(toy_event(&events), (expected, expected));
        last_seen = expected;
    }
    drop(client);
    drop(events);
    assert!(wait_until(STEP, || client_count(&driver) == 1), "the client was not forgotten");

    // The resource advances while the client is away.
    for _ in 0..7 {
        driver.toy_bump(toy).unwrap();
    }

    // It comes back with the last sequence number it applied.
    let client = daemon.client();
    let events = client.events();
    let subscription = client.toy_subscribe(toy, last_seen).unwrap();
    assert_eq!((subscription.snapshot, subscription.resume_seq), (false, last_seen));
    for expected in last_seen + 1..=12 {
        assert_eq!(toy_event(&events), (expected, expected), "no gap and no duplicate");
    }
    // Live events follow the replay, once.
    assert_eq!(driver.toy_bump(toy).unwrap(), 13);
    assert_eq!(toy_event(&events), (13, 13));
    expect_no_event(&events);
}

#[test]
fn a_client_whose_position_was_pruned_from_the_log_gets_a_snapshot() {
    let daemon = TestDaemon::start("snap");
    let log_capacity = consoled::hub::Limits::default().toy_log_capacity as u64;
    let driver = daemon.client();
    let toy = driver.toy_create(0).unwrap();

    // Far more events than the log keeps.
    let total = log_capacity + 100;
    for expected in 1..=total {
        assert_eq!(driver.toy_bump(toy).unwrap(), expected);
    }
    let oldest_kept = total - log_capacity + 1;

    // A client that last saw event 3 cannot be brought up to date with deltas.
    let stale = daemon.client();
    let events = stale.events();
    let subscription = stale.toy_subscribe(toy, 3).unwrap();
    assert!(subscription.snapshot);
    assert_eq!((subscription.resume_seq, subscription.snapshot_value), (total, total));
    // The stream continues from `resume_seq`.
    assert_eq!(driver.toy_bump(toy).unwrap(), total + 1);
    assert_eq!(toy_event(&events), (total + 1, total + 1));
    drop(stale);

    // The boundary: one event further back than the log reaches is a snapshot, ...
    let oldest_kept = oldest_kept + 1; // one more event was appended
    let just_too_old = daemon.client();
    let subscription = just_too_old.toy_subscribe(toy, oldest_kept - 2).unwrap();
    assert!(subscription.snapshot, "event {} is no longer kept", oldest_kept - 1);
    assert_eq!(subscription.resume_seq, total + 1);

    // ... and a client that needs exactly the oldest kept event gets the whole log replayed.
    let just_in_time = daemon.client();
    let events = just_in_time.events();
    let subscription = just_in_time.toy_subscribe(toy, oldest_kept - 1).unwrap();
    assert_eq!((subscription.snapshot, subscription.resume_seq), (false, oldest_kept - 1));
    for expected in oldest_kept..=total + 1 {
        assert_eq!(toy_event(&events), (expected, expected));
    }
    expect_no_event(&events);
}

// --- 9. Several subscribers ------------------------------------------------------------------

#[test]
fn two_subscribers_of_one_resource_see_identical_sequences() {
    let daemon = TestDaemon::start("two");
    let first = daemon.client();
    let first_events = first.events();
    let toy = first.toy_create(10).unwrap();
    first.toy_subscribe(toy, 0).unwrap();

    // The second subscriber arrives while the counter is running.
    std::thread::sleep(Duration::from_millis(150));
    let second = daemon.client();
    let second_events = second.events();
    second.toy_subscribe(toy, 0).unwrap();

    let collect = |events| (0..60).map(|_| toy_event(events)).collect::<Vec<_>>();
    let (seen_first, seen_second) = (collect(&first_events), collect(&second_events));
    assert_eq!(seen_first, seen_second);
    assert_eq!(seen_first, (1..=60).map(|n| (n, n)).collect::<Vec<_>>());
}

// --- 10. A subscriber that does not read (spec §6.4) -----------------------------------------

#[test]
fn a_subscriber_that_never_reads_does_not_delay_another_subscriber() {
    let daemon = TestDaemon::start("slow");
    let fast = daemon.client();
    let events = fast.events();
    let toy = fast.toy_create(0).unwrap();
    fast.toy_subscribe(toy, 0).unwrap();

    // Shakes hands and subscribes, then never reads a byte of what the daemon sends.
    let mut slow = Raw::connect_unread(&daemon.channel);
    slow.send_hello(CLIENT_SUPPORTED);
    slow.send(Request::ToySubscribe(pb::ToySubscribeRequest {
        resource_id: toy.to_bytes().to_vec(),
        last_seq: 0,
    }));
    assert!(wait_until(STEP, || client_count(&fast) == 2), "the slow client did not connect");

    // Bump until the daemon gives up on the slow client: its pipe fills, then its queue.
    let begun = Instant::now();
    let mut bumps = 0u64;
    let mut worst = Duration::ZERO;
    while client_count(&fast) == 2 {
        assert!(bumps < 200_000, "the slow client was never disconnected");
        for _ in 0..200 {
            let sent = Instant::now();
            bumps += 1;
            assert_eq!(fast.toy_bump(toy).unwrap(), bumps);
            assert_eq!(toy_event(&events), (bumps, bumps));
            worst = worst.max(sent.elapsed());
        }
    }
    println!(
        "slow subscriber: disconnected after {bumps} events in {:?}; the fast subscriber's \
         slowest round trip (request, event, reply) took {worst:?}",
        begun.elapsed()
    );
    assert!(worst < Duration::from_secs(2), "the fast subscriber was held up for {worst:?}");

    // Nothing but the slow client's own bookkeeping changed.
    let status = fast.daemon_status().unwrap();
    assert_eq!((status.client_count, status.live_resource_count), (1, 1));
    assert_eq!(fast.toy_bump(toy).unwrap(), bumps + 1);
    assert_eq!(toy_event(&events), (bumps + 1, bumps + 1));

    // What the slow client finds when it finally reads: the two replies, an unbroken prefix
    // of the events, and the end of the connection.
    slow.start_reading();
    let mut replies = 0;
    let mut seen = 0u64;
    loop {
        match slow.recv(STEP) {
            Received::Frame(pb::ServerFrame {
                request_id: 0,
                body: Some(Reply::ToyEvent(event)),
            }) => {
                assert_eq!(event.seq, seen + 1, "gap in what the slow client received");
                seen = event.seq;
            }
            Received::Frame(frame) => {
                assert_ne!(frame.request_id, 0, "unexpected stream frame {frame:?}");
                replies += 1;
            }
            Received::Closed => break,
            Received::Timeout => panic!("the slow client's connection was never closed"),
        }
    }
    assert_eq!(replies, 2, "the handshake and the subscription were answered");
    assert!(seen > 0 && seen < bumps, "the slow client saw {seen} of {bumps} events");

    // It reconnects and resumes by sequence number (spec §6.5 "Reliability").
    let back = daemon.client();
    let back_events = back.events();
    let subscription = back.toy_subscribe(toy, seen).unwrap();
    let current = bumps + 1;
    if subscription.snapshot {
        assert_eq!((subscription.resume_seq, subscription.snapshot_value), (current, current));
    } else {
        for expected in seen + 1..=current {
            assert_eq!(toy_event(&back_events), (expected, expected));
        }
    }
    assert_eq!(fast.toy_bump(toy).unwrap(), current + 1);
    assert_eq!(toy_event(&back_events), (current + 1, current + 1));
}

// --- 11. Status and stop ---------------------------------------------------------------------

#[test]
fn status_counts_clients_and_resources_and_stop_needs_force_while_resources_live() {
    let mut daemon = TestDaemon::start("status");
    let a = daemon.client();
    let status = a.daemon_status().unwrap();
    assert_eq!(status.daemon_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(status.channel, daemon.channel.as_str());
    assert_eq!(status.pid, daemon.pid());
    assert_eq!((status.client_count, status.live_resource_count), (1, 0));

    let b = daemon.client();
    let first = b.toy_create(0).unwrap();
    let _second = b.toy_create(50).unwrap();
    let status = a.daemon_status().unwrap();
    assert_eq!((status.client_count, status.live_resource_count), (2, 2));
    assert!(a.daemon_status().unwrap().uptime_ms >= status.uptime_ms);

    // A client leaves; the resources it created stay (spec §4.5 invariant).
    drop(b);
    assert!(wait_until(STEP, || client_count(&a) == 1));
    assert_eq!(a.daemon_status().unwrap().live_resource_count, 2);

    // Stopping would end them, so it needs an explicit choice.
    assert_eq!(remote_code(a.daemon_stop(false)), pb::ErrorCode::PermissionDenied);
    a.toy_destroy(first).unwrap();
    assert_eq!(remote_code(a.daemon_stop(false)), pb::ErrorCode::PermissionDenied);
    assert_eq!(a.ping(1).unwrap(), 1, "a refused stop changes nothing");
    assert!(daemon.is_running());

    let events = a.events();
    a.daemon_stop(true).unwrap();
    assert_eq!(daemon.wait_exit(STEP), Some(i32::from(consoled::exit_code::OK)));
    assert_eq!(
        events.recv_timeout(STEP).unwrap(),
        ClientEvent::Disconnected(DisconnectReason::Remote)
    );
    assert!(matches!(a.ping(2), Err(ClientError::Disconnected)));
    assert!(matches!(
        Client::connect(&common::options(&daemon.channel)),
        Err(ClientError::NotRunning)
    ));
}

#[test]
fn stop_without_force_works_when_no_resource_lives_and_the_channel_is_free_again() {
    let mut daemon = TestDaemon::start("stop");
    let first_pid = daemon.pid();
    let client = daemon.client();
    let toy = client.toy_create(0).unwrap();
    client.toy_destroy(toy).unwrap();
    client.daemon_stop(false).unwrap();
    assert_eq!(daemon.wait_exit(STEP), Some(i32::from(consoled::exit_code::OK)));
    assert!(daemon.log().contains(consoled::log_message::STOPPED));

    // Lock and endpoint are released: a new daemon takes the same channel and directory.
    daemon.restart(600);
    let client = daemon.client();
    assert_eq!(client.daemon().pid, daemon.pid());
    assert_ne!(client.daemon().pid, first_pid);
    assert!(client.toy_list().unwrap().is_empty(), "toy resources do not outlive their daemon");
}

// --- 12. Idle exit (spec §6.7) ---------------------------------------------------------------

#[test]
fn an_idle_daemon_exits_with_code_zero() {
    let mut daemon = TestDaemon::start_with("idle", 1);
    let begun = Instant::now();
    assert_eq!(daemon.wait_exit(Duration::from_secs(5)), Some(i32::from(consoled::exit_code::OK)));
    println!("idle exit after {:?} (limit 1 s, counted from the readiness probe)", begun.elapsed());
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
    assert_eq!(daemon.client().ping(1).unwrap(), 1);
    assert!(!daemon.log().contains("panic"), "{}", daemon.log());
}

#[test]
fn a_daemon_with_a_client_or_a_resource_does_not_exit_idle() {
    let (mut daemon, client) = TestDaemon::start_connected("busy", 1);

    // A connected client keeps it alive, three idle periods long.
    std::thread::sleep(Duration::from_secs(3));
    assert!(daemon.is_running(), "exited with a client connected");
    assert_eq!(client.ping(1).unwrap(), 1);

    // So does a resource with no client at all.
    let toy = client.toy_create(0).unwrap();
    drop(client);
    std::thread::sleep(Duration::from_secs(3));
    assert!(daemon.is_running(), "exited with a live resource");

    // Once both are gone it leaves by itself.
    let client = daemon.client();
    assert_eq!(client.toy_list().unwrap().len(), 1);
    client.toy_destroy(toy).unwrap();
    drop(client);
    assert_eq!(daemon.wait_exit(Duration::from_secs(5)), Some(i32::from(consoled::exit_code::OK)));
}

// --- 13. Request/reply correlation -----------------------------------------------------------

#[test]
fn concurrent_requests_on_one_client_get_their_own_replies() {
    const THREADS: u64 = 8;
    const PINGS: u64 = 200;
    let daemon = TestDaemon::start("corr");
    let client = daemon.client();
    let start = Arc::new(Barrier::new(THREADS as usize));

    let threads: Vec<_> = (0..THREADS)
        .map(|thread| {
            let (client, start) = (client.clone(), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                for i in 0..PINGS {
                    let nonce = (thread << 32) | i;
                    assert_eq!(client.ping(nonce).unwrap(), nonce, "thread {thread}, ping {i}");
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("a ping thread failed");
    }
    assert_eq!(client_count(&client), 1, "all of it went over one connection");
}

// --- Measurement -----------------------------------------------------------------------------

/// Not a pass/fail gate: prints the connect-plus-handshake latency against a running daemon
/// for the WP report. Run with `--no-capture` to see it.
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
        "connect + handshake, 100 samples: median {:?}, p95 {:?}, max {:?}",
        samples[49], samples[94], samples[99]
    );
}
