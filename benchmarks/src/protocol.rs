//! Cost of the C-2.0 codec on the hot messages (spec §7.4, §1.5 M-04: Console's own share of
//! a keystroke's latency, p95 ≤ 1 ms for the daemon and session-host hops together).
//!
//! Each message is measured from domain value to frame bytes (`encode`) and from frame bytes
//! to domain value (`decode`), in nanoseconds per message:
//!
//! * `key`: one key event as the client's `Input` request (client → daemon);
//! * `screen50`: a live-screen update of 50 changed rows of 200 columns (host → daemon);
//! * `lines64k`: a reliable `Output` batch of 100-column styled lines, about 64 KiB (host →
//!   daemon).
//!
//! Included: building the wire message from the domain value (or the reverse) and framing.
//! Not included: the transport, the daemon, and anything that waits. The datasets are
//! deterministic and fixed in code.

use std::collections::BTreeMap;

use bytes::BytesMut;
use console_domain::ids::RunId;
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers};
use console_domain::kernel::TerminalSize;
use console_domain::output::{Color, LogicalLine, Style, StyleFlags, StyleRun, StyledText};
use console_domain::screen::{Cursor, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::time::Timestamp;
use console_protocol::client::{self, OperationId};
use console_protocol::common;
use console_protocol::host::{self, HostEvent, OutputStream};

use crate::result::BenchResult;
use crate::result::{Direction, Statistic};
use crate::suite::{Ctx, Group, Plan, slowdown, spin, time_batches};

/// Unit of every codec metric.
const UNIT: &str = "ns/msg";

/// The codec benchmark of `cargo xtask bench`.
pub const GROUP: Group = Group { name: "codec", metrics, run };

/// One message kind: its dataset name, how to encode it, how to decode a frame of it.
struct Case {
    name: &'static str,
    plan: Plan,
    encode: Box<dyn Fn(&mut BytesMut)>,
    decode: Box<dyn Fn(&mut BytesMut)>,
    dataset: &'static str,
}

fn metrics() -> Vec<&'static str> {
    vec![
        "M-04.codec.encode.key",
        "M-04.codec.decode.key",
        "M-04.codec.encode.screen50",
        "M-04.codec.decode.screen50",
        "M-04.codec.encode.lines64k",
        "M-04.codec.decode.lines64k",
    ]
}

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

/// A styled text of `chars` ASCII characters with a style run every 16 bytes, like colored
/// compiler output.
fn styled(chars: usize, salt: usize) -> Result<StyledText, String> {
    let text: String =
        (0..chars).map(|i| char::from(b'a' + u8::try_from((i + salt) % 26).unwrap_or(0))).collect();
    let styles = (0..chars / 16)
        .map(|i| StyleRun {
            len: 16,
            style: Style {
                fg: if i % 2 == 0 { Color::Indexed(2) } else { Color::Rgb(200, 120, 40) },
                flags: if i % 3 == 0 { StyleFlags::BOLD } else { StyleFlags::empty() },
                ..Style::default()
            },
        })
        .collect();
    StyledText::new(text, styles, Vec::new()).map_err(|e| format!("dataset: {e:?}"))
}

/// About 64 KiB of encoded 100-column lines.
fn lines_64k() -> Result<Vec<LogicalLine>, String> {
    let mut lines = Vec::new();
    let mut bytes = 0;
    while bytes < 64 * 1024 {
        let line = LogicalLine::segment(styled(100, lines.len())?, 100, false);
        bytes += prost::Message::encoded_len(&common::pb::Line::from(&line)) + 3;
        lines.push(line);
    }
    Ok(lines)
}

fn screen_update(run: RunId) -> Result<ScreenUpdate, String> {
    let mut rows = Vec::new();
    for i in 0..50u16 {
        rows.push((i, ScreenRow { text: styled(200, usize::from(i))?, wrapped: false }));
    }
    Ok(ScreenUpdate {
        run,
        reset: false,
        size: TerminalSize::new(200, 60).map_err(|e| format!("dataset: {e:?}"))?,
        alternate: true,
        cursor: Cursor { col: 10, row: 20, visible: true, ..Cursor::default() },
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows,
        more: false,
    })
}

fn frame<M: prost::Message>(message: &M, dst: &mut BytesMut) {
    // A message of these datasets always fits a frame; a failure shows as a panic in the
    // dataset check before measuring.
    if common::codec().encode(message, dst).is_err() {
        dst.clear();
    }
}

fn take<M: prost::Message + Default>(src: &mut BytesMut) -> Option<M> {
    common::codec().decode::<M>(src).ok().flatten()
}

fn cases() -> Result<Vec<Case>, String> {
    let run = RunId::new();
    let op = OperationId::new().to_bytes().to_vec();
    let key = key_event();
    let lines = lines_64k()?;
    let screen = screen_update(run)?;

    let key_encode: Box<dyn Fn(&mut BytesMut)> = Box::new(move |dst| {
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
    });
    let key_decode: Box<dyn Fn(&mut BytesMut)> = Box::new(|src| {
        let Some(message) = take::<client::pb::ClientMessage>(src) else { return };
        if let Some(client::pb::client_message::Body::Input(input)) = message.body
            && let Some(event) = input.event
        {
            std::hint::black_box(InputEvent::try_from(event).ok());
        }
    });

    let lines_encode: Box<dyn Fn(&mut BytesMut)> = Box::new(move |dst| {
        let event = HostEvent::Output {
            stream: OutputStream::Run(run),
            first_line: 1_000,
            lines: lines.clone(),
            at: Timestamp(1),
        };
        let body = host::pb::host_message::Body::from(&event);
        frame(&host::pb::HostMessage { seq: 5, body: Some(body) }, dst);
    });
    let lines_decode: Box<dyn Fn(&mut BytesMut)> = Box::new(|src| {
        let Some(message) = take::<host::pb::HostMessage>(src) else { return };
        if let Some(body) = message.body {
            std::hint::black_box(HostEvent::try_from(body).ok());
        }
    });

    let screen_encode: Box<dyn Fn(&mut BytesMut)> = Box::new(move |dst| {
        let body = host::pb::host_message::Body::Screen((&screen).into());
        frame(&host::pb::HostMessage { seq: 0, body: Some(body) }, dst);
    });
    let screen_decode: Box<dyn Fn(&mut BytesMut)> = Box::new(|src| {
        let Some(message) = take::<host::pb::HostMessage>(src) else { return };
        if let Some(host::pb::host_message::Body::Screen(update)) = message.body {
            std::hint::black_box(ScreenUpdate::try_from(update).ok());
        }
    });

    Ok(vec![
        Case {
            name: "key",
            plan: Plan { warmup: 20, samples: 100, repeats: 5, batch: 1_000 },
            encode: key_encode,
            decode: key_decode,
            dataset: "one Key::Char('a') press with text, as the client's Input request with an \
                      operation ID",
        },
        Case {
            name: "screen50",
            plan: Plan { warmup: 10, samples: 100, repeats: 5, batch: 50 },
            encode: screen_encode,
            decode: screen_decode,
            dataset: "a host Screen update of 50 changed rows of 200 columns with a style run \
                      every 16 bytes, on a 200x60 alternate screen",
        },
        Case {
            name: "lines64k",
            plan: Plan { warmup: 10, samples: 100, repeats: 5, batch: 20 },
            encode: lines_encode,
            decode: lines_decode,
            dataset: "a host Output event of 100-column lines with a style run every 16 bytes, \
                      about 64 KiB encoded",
        },
    ])
}

fn run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
    let mut results = Vec::new();
    for case in cases()? {
        let mut wire = BytesMut::new();
        (case.encode)(&mut wire);
        if wire.is_empty() {
            return Err(format!("{}: the dataset does not encode", case.name));
        }
        let mut probe = wire.clone();
        (case.decode)(&mut probe);
        if !probe.is_empty() {
            return Err(format!("{}: the dataset does not decode", case.name));
        }
        let frame_len = wire.len();
        let conditions = |operation: &str| -> BTreeMap<String, String> {
            let mut c = BTreeMap::new();
            c.insert("operation".to_owned(), operation.to_owned());
            c.insert("dataset".to_owned(), case.dataset.to_owned());
            c.insert("frame_bytes".to_owned(), frame_len.to_string());
            c.insert("samples".to_owned(), format!("{} per repeat", case.plan.samples));
            c.insert("timer".to_owned(), "std::time::Instant, per batch".to_owned());
            c.insert(
                "includes".to_owned(),
                "conversion between the domain value and the wire message, framing".to_owned(),
            );
            c.insert("excludes".to_owned(), "transport, daemon, any waiting".to_owned());
            c
        };

        let id = format!("M-04.codec.encode.{}", case.name);
        let slow = slowdown(&id);
        let mut buf = BytesMut::with_capacity(frame_len);
        let repeats = time_batches(
            &case.plan,
            || (),
            |(), batch| {
                for _ in 0..batch {
                    buf.clear();
                    (case.encode)(&mut buf);
                    if let Some(ns) = slow {
                        spin(ns);
                    }
                }
                std::hint::black_box(&buf);
            },
        )?;
        results.push(ctx.result(
            &id,
            UNIT,
            Direction::LowerIsBetter,
            Statistic::P50,
            case.plan.batch,
            repeats,
            conditions("encode"),
        ));

        let id = format!("M-04.codec.decode.{}", case.name);
        let slow = slowdown(&id);
        let batch = usize::try_from(case.plan.batch).map_err(|e| e.to_string())?;
        let repeats = time_batches(
            &case.plan,
            || {
                let mut frames = BytesMut::with_capacity(frame_len * batch);
                for _ in 0..batch {
                    frames.extend_from_slice(&wire);
                }
                frames
            },
            |mut frames, _| {
                while !frames.is_empty() {
                    (case.decode)(&mut frames);
                    if let Some(ns) = slow {
                        spin(ns);
                    }
                }
            },
        )?;
        results.push(ctx.result(
            &id,
            UNIT,
            Direction::LowerIsBetter,
            Statistic::P50,
            case.plan.batch,
            repeats,
            conditions("decode"),
        ));
    }
    Ok(results)
}
