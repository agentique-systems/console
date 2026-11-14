//! Criterion benchmark of the IPC codec for delta-sized messages (spec §6.5 "Framing and
//! encoding"; §20 question 5).
//!
//! Reports time per message and throughput in MB/s (10^6 bytes of frame data per second)
//! for encode, decode, and encode + decode through `FrameCodec`:
//!
//! * `toy` — `pb::ServerFrame` carrying a `ToyEvent`;
//! * `input` — `pb::ClientFrame` carrying a one-byte `SessionInputRequest` (a keypress);
//! * `1row`, `24rows`, `200rows` — `pb::ServerFrame` carrying a `DocumentDelta` with one
//!   `RowsDelta` (contract C-1.0, `session.proto`);
//! * `1mib` — one `DocumentDelta` frame of 24-row `RowsDelta` ops, payload at least 1 MiB.
//!
//! The timed operations are the ones in `console_benchmarks::codec`, shared with the
//! percentile benchmark (`--bench codec_p95`). Pipe I/O is not measured.
//!
//! ```text
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench codec
//! ```
//!
//! Time box: 17 benchmarks of 1 s warm-up + 3 s measurement, about 85 s in total.
// criterion 0.7's `criterion_group!` expands to a public function without a doc comment, and the
// workspace warns on `missing_docs`; nothing else in this bench target is public.
#![allow(missing_docs)]

use std::time::Duration;

use bytes::BytesMut;
use console_benchmarks::codec::{
    MIB, time_decodes, time_encodes, time_roundtrips, toy_event_frame, verified_wire,
};
use console_benchmarks::delta::{DATASET_SEED, batch_frame, delta_frame, input_frame};
use console_protocol::FrameCodec;
use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use prost::Message;

fn bench_message<M>(c: &mut Criterion, name: &str, msg: &M, roundtrip: bool)
where
    M: Message + Default + PartialEq,
{
    let codec = FrameCodec::new();
    let wire = verified_wire(&codec, msg).expect("message must round-trip before it is timed");
    println!("codec/{name}: frame is {} bytes (4-byte header included)", wire.len());

    let mut group = c.benchmark_group(format!("codec/{name}"));
    group.throughput(Throughput::BytesDecimal(wire.len() as u64));

    let mut buf = BytesMut::new();
    group.bench_function("encode", |b| {
        b.iter_custom(|iters| time_encodes(&codec, msg, &mut buf, iters).expect("encode"));
    });
    group.bench_function("decode", |b| {
        b.iter_custom(|iters| time_decodes::<M>(&codec, &wire, &mut buf, iters).expect("decode"));
    });
    if roundtrip {
        group.bench_function("roundtrip", |b| {
            b.iter_custom(|iters| {
                time_roundtrips(&codec, msg, &mut buf, iters).expect("roundtrip")
            });
        });
    }
    group.finish();
}

fn codec(c: &mut Criterion) {
    bench_message(c, "toy", &toy_event_frame(), true);
    bench_message(c, "input", &input_frame(), true);
    for (name, rows) in [("1row", 1), ("24rows", 24), ("200rows", 200)] {
        bench_message(c, name, &delta_frame(rows, DATASET_SEED), true);
    }
    bench_message(c, "1mib", &batch_frame(MIB, DATASET_SEED), false);
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3))
        .sample_size(50)
        .without_plots();
    targets = codec
}
criterion_main!(benches);
