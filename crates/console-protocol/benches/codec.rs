//! Encode + decode + framing cost of the hot messages (spec D-07: the M0 codec measurement
//! against M-04, Console's own share of a keystroke's latency, p95 ≤ 1 ms for both hops).
//!
//! Each message is measured on both hops it travels, from domain value to frame bytes
//! (`encode`), from frame bytes to domain value (`decode`), and both (`roundtrip`):
//!
//! * `key` — one key event: client → daemon (`Input` with an operation ID) and daemon → host;
//! * `lines64k` — a batch of output lines of about 64 KiB: host → daemon (reliable `Output`)
//!   and daemon → client (`OutputLines` fetch reply);
//! * `screen50x200` — a live-screen update with 50 changed rows of 200 columns: host → daemon
//!   and daemon → client.
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 bench -p console-protocol --bench codec
//! ```
// criterion's macros expand to public functions without doc comments.
#![allow(missing_docs)]

use std::time::Duration;

use bytes::BytesMut;
use console_domain::ids::RunId;
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers};
use console_domain::kernel::TerminalSize;
use console_domain::output::{
    Color, LogicalLine, OutputSize, OutputSource, Style, StyleFlags, StyleRun, StyledText,
};
use console_domain::screen::{Cursor, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::time::Timestamp;
use console_protocol::client::{self, OperationId};
use console_protocol::common;
use console_protocol::host::{self, HostEvent, OutputStream};
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};

type Encode = Box<dyn Fn(&mut BytesMut)>;
type Decode = Box<dyn Fn(&mut BytesMut)>;

fn key_event() -> InputEvent {
    InputEvent::Key(KeyEvent {
        key: Key::Char('a'),
        action: KeyAction::Press,
        modifiers: Modifiers::empty(),
        text: "a".into(),
        physical: Some(0x04),
        shifted: None,
        windows_vk: None,
    })
}

/// A styled text of `chars` ASCII characters with a run every 16 bytes, like colored compiler
/// output.
fn styled(chars: usize, salt: usize) -> StyledText {
    let text: String =
        (0..chars).map(|i| char::from(b'a' + u8::try_from((i + salt) % 26).unwrap())).collect();
    let styles = (0..chars / 16)
        .map(|i| StyleRun {
            len: 16,
            style: Style {
                fg: if i.is_multiple_of(2) { Color::Indexed(2) } else { Color::Rgb(200, 120, 40) },
                flags: if i.is_multiple_of(3) { StyleFlags::BOLD } else { StyleFlags::empty() },
                ..Style::default()
            },
        })
        .collect();
    StyledText::new(text, styles, Vec::new()).unwrap()
}

/// About 64 KiB of encoded 100-column lines.
fn lines_64k() -> Vec<LogicalLine> {
    let mut lines = Vec::new();
    let mut bytes = 0;
    while bytes < 64 * 1024 {
        let line = LogicalLine::segment(styled(100, lines.len()), 100, false);
        bytes += prost::Message::encoded_len(&common::pb::Line::from(&line)) + 3;
        lines.push(line);
    }
    lines
}

fn screen_update(run: RunId) -> ScreenUpdate {
    ScreenUpdate {
        run,
        reset: false,
        size: TerminalSize::new(200, 60).unwrap(),
        alternate: true,
        cursor: Cursor { col: 10, row: 20, visible: true, ..Cursor::default() },
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: (0..50)
            .map(|i| (i, ScreenRow { text: styled(200, usize::from(i)), wrapped: false }))
            .collect(),
        more: false,
    }
}

fn frame<M: prost::Message>(message: &M, dst: &mut BytesMut) {
    common::codec().encode(message, dst).expect("fits a frame");
}

fn take<M: prost::Message + Default>(src: &mut BytesMut) -> M {
    common::codec().decode::<M>(src).expect("valid frame").expect("complete frame")
}

fn cases() -> Vec<(&'static str, Encode, Decode)> {
    let run = RunId::new();
    let op = OperationId::new().to_bytes().to_vec();
    let key = key_event();
    let lines = lines_64k();
    let screen = screen_update(run);

    let key_client: Encode = {
        let (key, op) = (key.clone(), op.clone());
        Box::new(move |dst| {
            let body = client::pb::client_message::Body::Input(client::pb::Input {
                run: run.to_bytes().to_vec(),
                event: Some((&key).into()),
            });
            frame(
                &client::pb::ClientMessage {
                    request_id: 7,
                    operation_id: op.clone(),
                    body: Some(body),
                },
                dst,
            );
        })
    };
    let key_host: Encode = {
        let key = key.clone();
        Box::new(move |dst| {
            let body = host::pb::daemon_message::Body::Input(host::pb::Input {
                run: run.to_bytes().to_vec(),
                seq: 99,
                event: Some((&key).into()),
            });
            frame(&host::pb::DaemonMessage { body: Some(body) }, dst);
        })
    };
    let lines_host: Encode = {
        let lines = lines.clone();
        Box::new(move |dst| {
            let event = HostEvent::Output {
                stream: OutputStream::Run(run),
                first_line: 1_000,
                lines: lines.clone(),
                at: Timestamp(1),
            };
            let body = host::pb::host_message::Body::from(&event);
            frame(&host::pb::HostMessage { seq: 5, body: Some(body) }, dst);
        })
    };
    let lines_client: Encode = {
        let lines = lines.clone();
        Box::new(move |dst| {
            let reply = client::pb::OutputLines {
                source: Some(OutputSource::Run(run).into()),
                first_line: 1_000,
                lines: lines.iter().map(Into::into).collect(),
                size: Some(
                    OutputSize {
                        lines: 2_000,
                        bytes: 200_000,
                        longest_line_cells: 100,
                        first_line: 0,
                        removed: None,
                    }
                    .into(),
                ),
            };
            let body = client::pb::server_message::Body::OutputLines(reply);
            frame(&client::pb::ServerMessage { request_id: 7, body: Some(body) }, dst);
        })
    };
    let screen_host: Encode = {
        let screen = screen.clone();
        Box::new(move |dst| {
            let body = host::pb::host_message::Body::Screen((&screen).into());
            frame(&host::pb::HostMessage { seq: 0, body: Some(body) }, dst);
        })
    };
    let screen_client: Encode = Box::new(move |dst| {
        let body = client::pb::server_message::Body::Screen((&screen).into());
        frame(&client::pb::ServerMessage { request_id: 0, body: Some(body) }, dst);
    });

    let key_client_decode: Decode = Box::new(|src| {
        let message: client::pb::ClientMessage = take(src);
        let Some(client::pb::client_message::Body::Input(input)) = message.body else { panic!() };
        let event = InputEvent::try_from(input.event.unwrap()).unwrap();
        std::hint::black_box(event);
    });
    let key_host_decode: Decode = Box::new(|src| {
        let message: host::pb::DaemonMessage = take(src);
        std::hint::black_box(host::HostCommand::try_from(message.body.unwrap()).unwrap());
    });
    let lines_host_decode: Decode = Box::new(|src| {
        let message: host::pb::HostMessage = take(src);
        std::hint::black_box(HostEvent::try_from(message.body.unwrap()).unwrap());
    });
    let lines_client_decode: Decode = Box::new(|src| {
        let message: client::pb::ServerMessage = take(src);
        let Some(client::pb::server_message::Body::OutputLines(reply)) = message.body else {
            panic!()
        };
        let lines: Vec<LogicalLine> =
            reply.lines.into_iter().map(|l| l.try_into().unwrap()).collect();
        std::hint::black_box(lines);
    });
    let screen_host_decode: Decode = Box::new(|src| {
        let message: host::pb::HostMessage = take(src);
        let Some(host::pb::host_message::Body::Screen(update)) = message.body else { panic!() };
        std::hint::black_box(ScreenUpdate::try_from(update).unwrap());
    });
    let screen_client_decode: Decode = Box::new(|src| {
        let message: client::pb::ServerMessage = take(src);
        let Some(client::pb::server_message::Body::Screen(update)) = message.body else { panic!() };
        std::hint::black_box(ScreenUpdate::try_from(update).unwrap());
    });

    vec![
        ("key/client", key_client, key_client_decode),
        ("key/host", key_host, key_host_decode),
        ("lines64k/host", lines_host, lines_host_decode),
        ("lines64k/client", lines_client, lines_client_decode),
        ("screen50x200/host", screen_host, screen_host_decode),
        ("screen50x200/client", screen_client, screen_client_decode),
    ]
}

fn codec(c: &mut Criterion) {
    for (name, encode, decode) in cases() {
        let mut wire = BytesMut::new();
        encode(&mut wire);
        println!("codec/{name}: frame is {} bytes (4-byte header included)", wire.len());

        let mut group = c.benchmark_group(format!("codec/{name}"));
        group.throughput(Throughput::BytesDecimal(wire.len() as u64));
        let mut buf = BytesMut::with_capacity(wire.len());
        group.bench_function("encode", |b| {
            b.iter(|| {
                buf.clear();
                encode(&mut buf);
            });
        });
        group.bench_function("decode", |b| {
            b.iter_batched_ref(
                || BytesMut::from(&wire[..]),
                |src| decode(src),
                BatchSize::SmallInput,
            );
        });
        group.bench_function("roundtrip", |b| {
            b.iter(|| {
                buf.clear();
                encode(&mut buf);
                decode(&mut buf);
            });
        });
        group.finish();
    }
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2))
        .sample_size(50)
        .without_plots();
    targets = codec
}
criterion_main!(benches);
