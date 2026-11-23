//! The session host's CROP endpoint against the real binary (spec §9.1, §9.5, §12.1, §12.2;
//! ADR-115; host.md "Rich output (1.3)"): items of a run with their producer's PID, in order with
//! the run, also across a daemon restart; invalid, unknown, and oversized submissions as error
//! items; tokens of another session and of an ended one refused; the producer limits; and
//! "unavailable" below host protocol 1.3.
//!
//! The kernel is this test binary in the `crop` role: a producer that reads commands from its
//! terminal (`<tag> <command> ...`), submits through the session's endpoint and token from its
//! environment, and reports each outcome as a line `@@ <tag> ...`, which the test reads from the
//! run's screen. The test daemon (`common::Daemon`) stores what the host relays.

mod common;

use std::io::Write as _;
use std::time::{Duration, Instant};

use common::*;
use console_crop::message::ItemMessage;
use console_crop::producer::{Producer, ProducerError, Taken};
use console_crop::wire::AssetDeclaration;
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::item::ItemState;
use console_domain::kernel::{KernelExit, TerminalSize};
use console_platform::ipc::blocking::{Stream, connect_crop};
use console_protocol::host::{self, CropItem, CropMessage, CropReceipt, HostCommand, HostEvent};
use consoled::hosts::DaemonIdentity;
use serde_json::json;

const TESTS: &[Test] = &[
    (
        "an_item_of_a_run_arrives_inside_it_with_its_producers_pid",
        an_item_of_a_run_arrives_inside_it_with_its_producers_pid,
    ),
    (
        "invalid_unknown_and_oversized_submissions_become_error_items",
        invalid_unknown_and_oversized_submissions_become_error_items,
    ),
    (
        "tokens_of_another_session_and_of_an_ended_one_are_refused",
        tokens_of_another_session_and_of_an_ended_one_are_refused,
    ),
    (
        "a_seventeenth_and_an_idle_connection_are_closed",
        a_seventeenth_and_an_idle_connection_are_closed,
    ),
    ("below_1_3_the_endpoint_answers_unavailable", below_1_3_the_endpoint_answers_unavailable),
    (
        "an_item_reaches_the_next_daemon_inside_its_run",
        an_item_reaches_the_next_daemon_inside_its_run,
    ),
];

fn main() {
    common::main(TESTS, |role| match role {
        "crop" => Some(crop_kernel()),
        _ => None,
    });
}

// --- the producer (the kernel) ------------------------------------------------------------------

/// The fallback text of the table the `item` command submits.
const TABLE_TEXT: &str = "name\tms\nparse\t12.4";

/// A tiny PNG header: what the `image` command uploads.
fn png() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend_from_slice(&2u32.to_be_bytes());
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    png
}

fn item(kind: &str, fallback: &str, payload: serde_json::Value, assets: &[&str]) -> Vec<u8> {
    ItemMessage {
        kind: kind.into(),
        schema_version: 1,
        fallback_text: fallback.into(),
        payload,
        assets: assets.iter().map(|name| (*name).to_owned()).collect(),
    }
    .to_json()
}

fn connect(endpoint: &str, token: &str) -> Result<Producer<Stream>, ProducerError> {
    let stream = connect_crop(endpoint)
        .map_err(|error| ProducerError::Io(std::io::Error::other(error.to_string())))?;
    Producer::start(stream, token)
}

fn outcome(result: Result<Taken, ProducerError>) -> String {
    match result {
        Ok(Taken { error: None, .. }) => "ok".into(),
        Ok(Taken { error: Some(reason), .. }) => format!("error {reason}"),
        Err(ProducerError::Refused) => "refused".into(),
        Err(ProducerError::Busy) => "busy".into(),
        Err(ProducerError::Unavailable) => "unavailable".into(),
        Err(error) => format!("failed {error}"),
    }
}

/// What a fresh connection to `endpoint` that presents `token` gets: `ready`, `busy` when the
/// endpoint has no room for it, `closed` when it closes it without an answer (a wrong token), or
/// `unreachable`.
fn hello(endpoint: &str, token: &str) -> &'static str {
    let Ok(stream) = connect_crop(endpoint) else { return "unreachable" };
    match Producer::start(stream, token) {
        Ok(_) => "ready",
        Err(ProducerError::Unavailable) => "unavailable",
        Err(ProducerError::Busy) => "busy",
        Err(_) => "closed",
    }
}

/// `hello` until it is `ready`, for up to five seconds.
fn ready_again(endpoint: &str, token: &str) -> &'static str {
    let mut last = "closed";
    for _ in 0..50 {
        last = hello(endpoint, token);
        if last == "ready" {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    last
}

/// The `limits` command: sixteen connections that presented the token stay open, a seventeenth
/// is answered busy, a freed place takes a new one; connections that send nothing fill only the
/// places of those still to present a token, for two seconds; a connection that sends nothing
/// for longer than the idle timeout after its token is closed.
fn limits(tag: &str, endpoint: &str, token: &str, report: &dyn Fn(String)) {
    let mut open = Vec::new();
    for _ in 0..16 {
        match connect(endpoint, token) {
            Ok(producer) => open.push(producer),
            Err(error) => return report(format!("{tag} open failed {error}")),
        }
    }
    report(format!("{tag} sixteen open"));
    report(format!("{tag} seventeenth {}", hello(endpoint, token)));
    drop(open.pop());
    report(format!("{tag} freed {}", ready_again(endpoint, token)));
    drop(open);
    let silent: Vec<_> = (0..8).filter_map(|_| connect_crop(endpoint).ok()).collect();
    std::thread::sleep(Duration::from_millis(200));
    report(format!("{tag} ninth {}", hello(endpoint, token)));
    report(format!("{tag} later {}", ready_again(endpoint, token)));
    drop(silent);
    let idle = match connect(endpoint, token) {
        Ok(mut producer) => {
            std::thread::sleep(Duration::from_secs(12));
            match producer.item(&item("console.text", "late", json!({}), &[])) {
                Ok(_) => "taken",
                Err(_) => "closed",
            }
        }
        Err(_) => "unreachable",
    };
    report(format!("{tag} idle {idle}"));
}

/// The `crop` kernel role (module documentation).
fn crop_kernel() -> i32 {
    let endpoint = std::env::var(console_crop::ENDPOINT_VARIABLE).unwrap_or_default();
    let token = std::env::var(console_crop::TOKEN_VARIABLE).unwrap_or_default();
    let report = |text: String| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "@@ {text}");
        let _ = out.flush();
    };
    let started = Instant::now();
    for line in std::io::stdin().lines() {
        let Ok(line) = line else { break };
        if started.elapsed() > Duration::from_secs(600) {
            break;
        }
        let words: Vec<&str> = line.trim_end_matches('\r').split_whitespace().collect();
        let submit =
            |message: &[u8]| outcome(connect(&endpoint, &token).and_then(|mut p| p.item(message)));
        match words.as_slice() {
            ["quit"] => break,
            [tag, "pid"] => report(format!("{tag} pid {}", std::process::id())),
            [tag, "endpoint"] => {
                report(format!("{tag} e {endpoint}"));
                report(format!("{tag} t {token}"));
            }
            [tag, "item"] => {
                let payload = json!({
                    "columns": [{"name": "name", "type": "string"}, {"name": "ms", "type": "number"}],
                    "rows": [["parse", 12.4]]
                });
                report(format!(
                    "{tag} {}",
                    submit(&item("console.table", TABLE_TEXT, payload, &[]))
                ));
            }
            [tag, "image"] => {
                let png = png();
                let result = connect(&endpoint, &token).and_then(|mut producer| {
                    let declaration = AssetDeclaration {
                        name: "img".into(),
                        media_type: "image/png".into(),
                        size: png.len() as u64,
                    };
                    producer.asset(&declaration, &mut png.as_slice())?;
                    let message =
                        item("console.image", "a tiny image", json!({"asset": 0}), &["img"]);
                    producer.item(&message)
                });
                report(format!("{tag} {}", outcome(result)));
            }
            [tag, "invalid"] => {
                let broken =
                    br#"{"crop":1,"kind":"console.table","fallback_text":"broken but kept","payload":[1,"#;
                report(format!("{tag} {}", submit(broken)));
            }
            [tag, "unknown"] => {
                report(format!(
                    "{tag} {}",
                    submit(&item("acme.chart", "acme fallback", json!({}), &[]))
                ));
            }
            [tag, "missing"] => {
                let message =
                    item("console.image", "missing asset fallback", json!({"asset": 0}), &["nope"]);
                report(format!("{tag} {}", submit(&message)));
            }
            [tag, "oversized"] => {
                let mut big = br#"{"crop":1,"kind":"console.text","schema_version":1,"fallback_text":"big one","payload":{"text":""#.to_vec();
                big.resize(1_000_100, b'x');
                report(format!("{tag} {}", submit(&big)));
            }
            [tag, "try", endpoint, token] => report(format!("{tag} {}", hello(endpoint, token))),
            [tag, "limits"] => limits(tag, &endpoint, &token, &report),
            _ => report("? unknown command".into()),
        }
    }
    0
}

// --- the test side --------------------------------------------------------------------------------

/// A wide terminal, so that a report (an endpoint name, a token) fits one row.
fn wide() -> TerminalSize {
    TerminalSize::new(300, 50).expect("a valid size")
}

/// Starts a host for a new kernel session of `channel`.
fn start(
    dir: &std::path::Path,
    channel: &console_protocol::Channel,
    name: &str,
) -> (ChildGuard, KernelSessionId) {
    let registry = dir.join("hosts");
    let kernel_session = KernelSessionId::new();
    let host =
        start_host_child(&registry, channel, kernel_session, &dir.join(format!("{name}.log")));
    (host, kernel_session)
}

/// Launches the `crop` kernel on a wide terminal whose screen the daemon watches.
async fn launch(daemon: &mut Daemon) -> RunId {
    let run = RunId::new();
    let launch = HostCommand::Launch {
        launch: kernel_launch("crop", &[]),
        size: wide(),
        raw_run: Some(run),
    };
    daemon.conn.send(&launch).await.unwrap();
    daemon.run = Some(run);
    watch(daemon, run).await;
    run
}

async fn watch(daemon: &mut Daemon, run: RunId) {
    daemon.until(STEP, |daemon| daemon.started).await.unwrap();
    daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.unwrap();
    daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.unwrap();
}

/// The text after `@@ <tag> ` on the run's screen or among its lines, once it is there.
fn reported(daemon: &Daemon, tag: &str) -> Option<String> {
    let prefix = format!("@@ {tag} ");
    let rows =
        daemon.screens.iter().flat_map(|update| update.rows.iter().map(|(_, row)| row.text.text()));
    daemon.lines.iter().map(String::as_str).chain(rows).find_map(|text| {
        let at = text.find(&prefix)?;
        Some(text[at + prefix.len()..].trim_end().to_owned())
    })
}

/// Types `<tag> <command>`.
async fn send(daemon: &mut Daemon, tag: &str, command: &str) {
    let run = daemon.run.expect("a run");
    let paste = PastePart { text: format!("{tag} {command}\n"), first: true, last: true };
    daemon.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
}

/// Waits for the report `@@ <tag> ...` and returns the text after the tag.
async fn report(daemon: &mut Daemon, tag: &str, timeout: Duration) -> String {
    daemon
        .until(timeout, |daemon| reported(daemon, tag).is_some())
        .await
        .unwrap_or_else(|error| panic!("no report for {tag}: {error}"));
    reported(daemon, tag).unwrap_or_default()
}

/// Types `<tag> <command>` and waits for its report.
async fn command(daemon: &mut Daemon, tag: &str, command: &str, timeout: Duration) -> String {
    send(daemon, tag, command).await;
    report(daemon, tag, timeout).await
}

/// The `endpoint` command: the session's endpoint name and token. The kernel reports them on
/// lines of their own, the token's last, so both are complete once the token's line is there.
async fn endpoint(daemon: &mut Daemon, tag: &str) -> (String, String) {
    send(daemon, tag, "endpoint").await;
    let token = report(daemon, &format!("{tag} t"), STEP).await;
    let endpoint = report(daemon, &format!("{tag} e"), STEP).await;
    (endpoint, token)
}

/// Ends the kernel (`quit`) and the session.
async fn quit(daemon: &mut Daemon) {
    let run = daemon.run.expect("a run");
    let paste = PastePart { text: "quit\n".into(), first: true, last: true };
    daemon.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
    daemon.until(STEP, |daemon| daemon.exit.is_some()).await.unwrap();
    assert_eq!(daemon.exit, Some(KernelExit::Code(0)));
    daemon.until_closed(STEP).await.unwrap();
}

/// The items stored, with their sequence numbers.
fn items(daemon: &Daemon) -> Vec<(u64, CropItem)> {
    daemon
        .crops
        .iter()
        .filter_map(|(seq, receipt)| match receipt {
            CropReceipt::Store(CropMessage::Item(item)) => Some((*seq, item.clone())),
            _ => None,
        })
        .collect()
}

/// The sequence numbers of the run's start and of the kernel's exit.
fn run_bounds(daemon: &Daemon) -> (u64, u64) {
    let seq_of = |wanted: fn(&HostEvent) -> bool| {
        daemon
            .events
            .iter()
            .zip(&daemon.event_seqs)
            .find(|(event, _)| wanted(event))
            .map(|(_, seq)| *seq)
            .expect("the event")
    };
    (
        seq_of(|event| matches!(event, HostEvent::RunStarted { .. })),
        seq_of(|event| matches!(event, HostEvent::KernelExited { .. })),
    )
}

/// Spec §9.1: an item a program of the run submits goes to that run, between its start and its
/// end, with the producer's PID from the endpoint's peer credentials (the kernel here); an image
/// arrives as an asset in parts before the item that names it.
fn an_item_of_a_run_arrives_inside_it_with_its_producers_pid() {
    let dir = private_dir();
    let channel = unique_channel("crop-item");
    let identity = common::identity(&channel);
    let (mut host, kernel_session) = start(dir.path(), &channel, "h");
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        let run = launch(&mut daemon).await;
        let pid: u32 = command(&mut daemon, "p1", "pid", STEP)
            .await
            .strip_prefix("pid ")
            .and_then(|pid| pid.parse().ok())
            .expect("the kernel's PID");
        assert_eq!(command(&mut daemon, "i1", "item", STEP).await, "ok");
        assert_eq!(command(&mut daemon, "g1", "image", STEP).await, "ok");
        quit(&mut daemon).await;
        let (started, exited) = run_bounds(&daemon);
        let items = items(&daemon);
        assert_eq!(items.len(), 2, "{:?}", daemon.crops);
        for (seq, item) in &items {
            assert!(started < *seq && *seq < exited, "item {seq} inside the run {started}..{exited}");
            assert_eq!(item.run, Some(run), "the run in progress");
            assert_eq!(item.producer_pid, Some(pid), "the producer's PID");
            assert_eq!(item.state, ItemState::Ok);
        }
        let (_, table) = &items[0];
        assert_eq!((table.kind.as_str(), table.fallback_text.as_str()), ("console.table", TABLE_TEXT));
        assert_eq!(
            table.payload,
            r#"{"columns":[{"name":"name","type":"string"},{"name":"ms","type":"number"}],"rows":[["parse",12.4]]}"#
        );
        let (image_seq, image) = &items[1];
        assert_eq!(image.assets.len(), 1);
        let asset = &image.assets[0];
        assert_eq!((asset.media_type.as_str(), asset.size), ("image/png", png().len() as u64));
        let parts: Vec<(u64, Vec<u8>)> = daemon
            .crops
            .iter()
            .filter_map(|(seq, receipt)| match receipt {
                CropReceipt::Store(CropMessage::AssetPart(part)) if part.asset == asset.id => {
                    Some((*seq, part.data.clone()))
                }
                _ => None,
            })
            .collect();
        assert!(parts.iter().all(|(seq, _)| seq < image_seq), "parts before the item");
        assert_eq!(parts.into_iter().flat_map(|(_, data)| data).collect::<Vec<u8>>(), png());
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §9.1, §12.2: a message that is not valid JSON, an unknown kind, an item naming an asset
/// it did not upload, and a message over 1 MB each become an error item that keeps the
/// producer's fallback text, never a refused message; the session goes on.
fn invalid_unknown_and_oversized_submissions_become_error_items() {
    let dir = private_dir();
    let channel = unique_channel("crop-bad");
    let identity = common::identity(&channel);
    let (mut host, kernel_session) = start(dir.path(), &channel, "h");
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        launch(&mut daemon).await;
        for (tag, name) in
            [("v1", "invalid"), ("v2", "unknown"), ("v3", "missing"), ("v4", "oversized")]
        {
            let report = command(&mut daemon, tag, name, STEP).await;
            assert!(report.starts_with("error "), "{name}: {report}");
        }
        assert_eq!(command(&mut daemon, "v5", "item", STEP).await, "ok", "the session goes on");
        quit(&mut daemon).await;
        let items = items(&daemon);
        let errors: Vec<(&str, &str)> = items
            .iter()
            .filter(|(_, item)| matches!(item.state, ItemState::Error(_)))
            .map(|(_, item)| (item.kind.as_str(), item.fallback_text.as_str()))
            .collect();
        assert_eq!(
            errors,
            [
                ("console.table", "broken but kept"),
                ("acme.chart", "acme fallback"),
                ("console.image", "missing asset fallback"),
                ("console.text", "big one"),
            ]
        );
        for (_, item) in items.iter().filter(|(_, item)| item.state != ItemState::Ok) {
            assert!(item.payload.is_empty() && item.assets.is_empty());
        }
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Spec §9.1, §12.1, ADR-115: the token guards the endpoint. A session's endpoint refuses the
/// token of another session (it closes the connection without an answer), the other session's
/// endpoint refuses this one's, and once a session has ended its endpoint is gone with it: its
/// token is worthless.
fn tokens_of_another_session_and_of_an_ended_one_are_refused() {
    let dir = private_dir();
    let channel = unique_channel("crop-token");
    let identity = common::identity(&channel);
    let (mut host_a, session_a) = start(dir.path(), &channel, "a");
    let (mut host_b, session_b) = start(dir.path(), &channel, "b");
    runtime().block_on(async {
        let mut a = Daemon::connect(session_a, &identity, 0, Vec::new()).await.unwrap();
        let mut b = Daemon::connect(session_b, &identity, 0, Vec::new()).await.unwrap();
        launch(&mut a).await;
        launch(&mut b).await;
        let (endpoint_a, token_a) = endpoint(&mut a, "a1").await;
        let (endpoint_b, token_b) = endpoint(&mut b, "b1").await;
        assert_ne!(endpoint_a, endpoint_b, "a fresh name per session");
        assert_ne!(token_a, token_b, "a fresh token per session");
        assert_eq!(token_a.len(), console_crop::TOKEN_HEX_LEN);
        assert_eq!(
            command(&mut a, "x1", &format!("try {endpoint_a} {token_b}"), STEP).await,
            "closed"
        );
        assert_eq!(
            command(&mut a, "x2", &format!("try {endpoint_b} {token_a}"), STEP).await,
            "closed"
        );
        assert_eq!(
            command(&mut a, "x3", &format!("try {endpoint_a} {token_a}"), STEP).await,
            "ready"
        );
        quit(&mut b).await;
        assert_eq!(host_b.wait(STEP), Some(0), "session b ended");
        assert_eq!(
            command(&mut a, "x4", &format!("try {endpoint_b} {token_b}"), STEP).await,
            "unreachable",
            "the ended session's endpoint is gone"
        );
        quit(&mut a).await;
        assert!(a.crops.is_empty() && b.crops.is_empty(), "nothing was submitted");
    });
    assert_eq!(host_a.wait(STEP), Some(0));
}

/// ADR-115 "Bounded producers": at most sixteen connections that presented the token at a time
/// (a seventeenth is answered busy, a freed place takes a new one); connections that send no
/// token take only the eight places of those still to present one (a ninth is answered busy),
/// for two seconds; and one that sends nothing for ten seconds after its token is closed.
fn a_seventeenth_and_an_idle_connection_are_closed() {
    let dir = private_dir();
    let channel = unique_channel("crop-limits");
    let identity = common::identity(&channel);
    let (mut host, kernel_session) = start(dir.path(), &channel, "h");
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        launch(&mut daemon).await;
        let run = daemon.run.unwrap();
        let paste = PastePart { text: "l1 limits\n".into(), first: true, last: true };
        daemon.conn.input(run, InputEvent::Paste(paste)).await.unwrap();
        daemon.until(STEP * 2, |daemon| reported(daemon, "l1 idle").is_some()).await.unwrap();
        assert_eq!(reported(&daemon, "l1 sixteen").as_deref(), Some("open"));
        assert_eq!(reported(&daemon, "l1 seventeenth").as_deref(), Some("busy"));
        assert_eq!(reported(&daemon, "l1 freed").as_deref(), Some("ready"));
        assert_eq!(reported(&daemon, "l1 ninth").as_deref(), Some("busy"));
        assert_eq!(reported(&daemon, "l1 later").as_deref(), Some("ready"));
        assert_eq!(reported(&daemon, "l1 idle").as_deref(), Some("closed"));
        quit(&mut daemon).await;
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Host.md "Versions": with a daemon below 1.3 the endpoint answers "unavailable", and nothing a
/// producer submits reaches the daemon.
fn below_1_3_the_endpoint_answers_unavailable() {
    let dir = private_dir();
    let channel = unique_channel("crop-old");
    let identity = DaemonIdentity { supported: vec![host::V1_2], ..common::identity(&channel) };
    let (mut host, kernel_session) = start(dir.path(), &channel, "h");
    runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        assert_eq!(daemon.conn.link().negotiated(), Some(host::V1_2));
        launch(&mut daemon).await;
        assert_eq!(command(&mut daemon, "u1", "item", STEP).await, "unavailable");
        quit(&mut daemon).await;
        assert!(daemon.crops.is_empty());
    });
    assert_eq!(host.wait(STEP), Some(0));
}

/// Host.md "Rich output (1.3)", spec §6.8: an item the daemon received but did not acknowledge
/// reaches the next daemon again, still between its run's start and its end.
fn an_item_reaches_the_next_daemon_inside_its_run() {
    let dir = private_dir();
    let channel = unique_channel("crop-restart");
    let identity = common::identity(&channel);
    let (mut host, kernel_session) = start(dir.path(), &channel, "h");
    runtime().block_on(async {
        let mut first = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        first.hold_acks = true;
        let run = launch(&mut first).await;
        assert_eq!(command(&mut first, "r1", "item", STEP).await, "ok");
        first.until(STEP, |daemon| !daemon.crops.is_empty()).await.unwrap();
        drop(first);
        // The next daemon's store holds nothing: everything comes again, in order.
        let mut next = Daemon::connect(kernel_session, &identity, 0, Vec::new()).await.unwrap();
        assert_eq!(next.run, Some(run));
        watch(&mut next, run).await;
        quit(&mut next).await;
        let (started, exited) = run_bounds(&next);
        let items = items(&next);
        assert_eq!(items.len(), 1, "{:?}", next.crops);
        let (seq, item) = &items[0];
        assert!(started < *seq && *seq < exited, "item {seq} inside the run {started}..{exited}");
        assert_eq!((item.run, item.fallback_text.as_str()), (Some(run), TABLE_TEXT));
    });
    assert_eq!(host.wait(STEP), Some(0));
}
