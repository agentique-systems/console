//! Codec cost for delta-sized messages (spec §6.5 "Framing and encoding": "A benchmark in M0
//! confirms decode cost for delta streams"; §20 question 5; metric M-03 of §2.4).
//!
//! Everything here goes through [`FrameCodec`], the codec the daemon and the clients use.
//! The timed operations are shared by both benchmark targets, so the criterion numbers and
//! the percentile numbers describe exactly the same work:
//!
//! * **encode** — clear a reused `BytesMut`, append one frame.
//! * **decode** — take one frame out of a `BytesMut` that was filled *outside* the timed
//!   section, decode it, and drop the decoded message.
//! * **roundtrip** — encode one frame into a reused `BytesMut`, decode it from the same
//!   buffer, drop the decoded message.
//!
//! **Not included:** pipe or socket I/O, system calls, wake-ups, and the work of producing
//! or applying a delta. The numbers are single-threaded, hot-cache codec cost only, so they
//! are a lower bound for what a real daemon hop spends on a message. The endpoint itself is
//! measured by [`crate::ipc`].
//!
//! **Batches are fixed.** Messages that take less than a few timer steps are timed in
//! batches. The batch of every metric is a constant in [`FIXED_BATCHES`]; it is never
//! calibrated at run time, because a batch chosen under load differs from run to run and
//! makes the samples of two runs incomparable (WP M0-08 review, STATUS.md F-24).
//!
//! **Frame-size sweep.** `16kib`, `64kib`, `256kib`, and `1mib` are one `DocumentDelta`
//! frame each, timed one frame per sample, so their percentiles are per-frame times. They
//! are the evidence for `console_protocol::STREAM_FRAME_TARGET_LEN`.

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use console_protocol::{FrameCodec, FrameError, pb};
use prost::Message;

use crate::delta::{self, DATASET, DATASET_SEED};
use crate::latency::{LatencyRecorder, Summary};
use crate::machine::MachineInfo;
use crate::result::{BenchResult, Direction, Statistic};

/// The M-03 budget of spec §2.4: daemon hop overhead p95 ≤ 1 ms, in nanoseconds.
pub const M03_BUDGET_NS: f64 = 1_000_000.0;

/// One mebibyte.
pub const MIB: usize = 1024 * 1024;

/// Metric name of the headline measurement: per-message encode + decode of a 24-row delta.
pub const HEADLINE_METRIC: &str = "M-03.codec.roundtrip.24rows";

/// Unit of the per-message latency metrics.
pub const UNIT_NS_PER_MSG: &str = "ns/msg";

/// Unit of the throughput metric: megabytes (10^6 bytes) of frame data per second.
pub const UNIT_MB_PER_S: &str = "MB/s";

/// Decode buffers are refilled with at most this many bytes of frames at a time (always at
/// least one frame): the size of a typical pipe read, small enough to stay in the L2 cache.
const FILL_BYTES: usize = 64 * 1024;

/// The median sample of a batched metric must last at least this many timer steps, so that
/// timer granularity contributes at most 2 % to a sample. A run on a machine so fast (or
/// with a timer so coarse) that a fixed batch falls below this fails instead of reporting
/// quantised numbers; the batch constant then has to grow, with a new baseline.
const MIN_STEPS_PER_SAMPLE: u64 = 50;

/// Messages timed per sample for one message kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Batches {
    /// Messages per sample of the encode metric.
    pub encode: u64,
    /// Messages per sample of the decode metric (and of a throughput metric derived from it).
    pub decode: u64,
}

/// The batch of every batched codec metric, by message name: `(name, batches)`.
///
/// The values put one sample at 40–60 µs on the Windows reference machine (Ryzen 5 5600X,
/// 100 ns timer step): at least 400 timer steps. They are part of the definition of the
/// metric. Changing one makes old baselines incomparable (`bench-compare` refuses a batch
/// mismatch), so a change needs new baselines in the same commit.
pub const FIXED_BATCHES: &[(&str, Batches)] = &[
    ("toy", Batches { encode: 1024, decode: 256 }),
    ("input", Batches { encode: 1024, decode: 256 }),
    ("1row", Batches { encode: 256, decode: 64 }),
    ("24rows", Batches { encode: 8, decode: 4 }),
    ("200rows", Batches { encode: 1, decode: 1 }),
    // The frame-size sweep: one frame per sample, so the percentiles are per-frame times.
    ("16kib", Batches { encode: 1, decode: 1 }),
    ("64kib", Batches { encode: 1, decode: 1 }),
    ("256kib", Batches { encode: 1, decode: 1 }),
    ("1mib", Batches { encode: 1, decode: 1 }),
];

/// The frame-size sweep: `(name, largest payload in bytes)`. Each frame is as close to its
/// size as whole rows allow without exceeding it (see [`delta::sized_frame`]).
pub const SWEEP_SIZES: &[(&str, usize)] =
    &[("16kib", 16 * 1024), ("64kib", 64 * 1024), ("256kib", 256 * 1024), ("1mib", MIB)];

/// The fixed batches of the message kind `name`.
#[must_use]
pub fn fixed_batches(name: &str) -> Option<Batches> {
    FIXED_BATCHES.iter().find(|(n, _)| *n == name).map(|(_, b)| *b)
}

/// Why a codec measurement could not be completed. Every variant fails the run: a benchmark
/// that measured something else than intended must not produce a number.
#[derive(Debug, thiserror::Error)]
pub enum CodecBenchError {
    /// The codec rejected a frame.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// The decoder found no complete frame where one was buffered.
    #[error("decoder returned no frame although a complete frame was buffered")]
    Incomplete,
    /// A decoded message differed from the message that was encoded.
    #[error("decoded message differs from the encoded message")]
    Mismatch,
    /// The recorder was too small for the run (see `LatencyRecorder` overflow rules).
    #[error("latency recorder dropped {0} sample(s)")]
    DroppedSamples(u64),
    /// A sample took no measurable time, so no rate can be derived from it.
    #[error("a sample of {0} lasted less than one timer step")]
    TimerTooCoarse(String),
    /// The fixed batch of a metric is too small for this machine's timer.
    #[error(
        "the median sample of {metric} lasted {median_ns} ns, less than {min_ns} ns \
         ({MIN_STEPS_PER_SAMPLE} timer steps): raise its batch in FIXED_BATCHES and store new \
         baselines"
    )]
    SampleTooShort {
        /// The metric.
        metric: String,
        /// Median duration of one sample (a whole batch) in nanoseconds.
        median_ns: u64,
        /// The shortest acceptable median.
        min_ns: u64,
    },
    /// A message kind has no entry in [`FIXED_BATCHES`].
    #[error("no fixed batch is defined for {0}")]
    NoFixedBatch(String),
    /// The run did not finish inside its time box (CLAUDE.md: benchmarks are time-boxed).
    #[error("time box of {0:?} exceeded")]
    TimeBoxExceeded(Duration),
}

/// The M0 toy stream event in its real envelope: `ServerFrame { toy_event }`.
#[must_use]
pub fn toy_event_frame() -> pb::ServerFrame {
    pb::ServerFrame {
        request_id: 0,
        body: Some(pb::server_frame::Body::ToyEvent(pb::ToyEvent {
            resource_id: (0x10..0x20).collect(),
            seq: 123_456,
            value: 987_654_321,
        })),
    }
}

/// Encodes `msg` as one frame, checks that it decodes back to an equal message, and returns
/// the frame bytes (header included). Run before timing anything.
pub fn verified_wire<M>(codec: &FrameCodec, msg: &M) -> Result<Vec<u8>, CodecBenchError>
where
    M: Message + Default + PartialEq,
{
    let mut buf = BytesMut::new();
    codec.encode(msg, &mut buf)?;
    let wire = buf.to_vec();
    match codec.decode::<M>(&mut buf)? {
        Some(decoded) if decoded == *msg && buf.is_empty() => Ok(wire),
        Some(_) => Err(CodecBenchError::Mismatch),
        None => Err(CodecBenchError::Incomplete),
    }
}

/// Time to encode `msg` `count` times into `buf` (cleared before every frame, so its
/// allocation is reused as a connection's write buffer would be).
pub fn time_encodes<M: Message>(
    codec: &FrameCodec,
    msg: &M,
    buf: &mut BytesMut,
    count: u64,
) -> Result<Duration, CodecBenchError> {
    let start = Instant::now();
    for _ in 0..count {
        buf.clear();
        codec.encode(black_box(msg), buf)?;
        black_box(&*buf);
    }
    Ok(start.elapsed())
}

/// How many frames of `wire_len` bytes one buffer fill holds.
fn frames_per_fill(wire_len: usize) -> u64 {
    (FILL_BYTES / wire_len.max(1)).max(1) as u64
}

/// Time to decode `count` frames and drop the decoded messages. `wire` is one complete
/// frame; `buf` is refilled with copies of it outside the timed sections.
pub fn time_decodes<M: Message + Default>(
    codec: &FrameCodec,
    wire: &[u8],
    buf: &mut BytesMut,
    count: u64,
) -> Result<Duration, CodecBenchError> {
    let per_fill = frames_per_fill(wire.len());
    let mut remaining = count;
    let mut total = Duration::ZERO;
    while remaining > 0 {
        let frames = remaining.min(per_fill);
        buf.clear();
        for _ in 0..frames {
            buf.extend_from_slice(wire);
        }
        let start = Instant::now();
        for _ in 0..frames {
            match codec.decode::<M>(black_box(&mut *buf))? {
                Some(message) => drop(black_box(message)),
                None => return Err(CodecBenchError::Incomplete),
            }
        }
        total += start.elapsed();
        remaining -= frames;
    }
    Ok(total)
}

/// Time to encode `msg` and decode it again `count` times through one buffer, dropping each
/// decoded message. One timed section: nothing but the codec work is between the two calls.
pub fn time_roundtrips<M: Message + Default>(
    codec: &FrameCodec,
    msg: &M,
    buf: &mut BytesMut,
    count: u64,
) -> Result<Duration, CodecBenchError> {
    buf.clear();
    let start = Instant::now();
    for _ in 0..count {
        codec.encode(black_box(msg), buf)?;
        match codec.decode::<M>(buf)? {
            Some(message) => drop(black_box(message)),
            None => return Err(CodecBenchError::Incomplete),
        }
    }
    Ok(start.elapsed())
}

/// Properties of `std::time::Instant` on this machine, recorded with every result because
/// they bound what a single-message sample can resolve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimerFacts {
    /// Smallest non-zero difference observed between two consecutive readings, in ns.
    /// Windows: the `QueryPerformanceCounter` period, typically 100 ns.
    pub step_ns: u64,
    /// Mean cost of one start/elapsed pair in ns. Part of it is inside every sample; it is
    /// reported, not subtracted.
    pub overhead_ns: f64,
}

impl TimerFacts {
    /// Measures the timer (about 10 ms).
    #[must_use]
    pub fn measure() -> TimerFacts {
        let mut step_ns = u64::MAX;
        for _ in 0..2_000 {
            let first = Instant::now();
            let mut second = Instant::now();
            while second == first {
                second = Instant::now();
            }
            let step = u64::try_from(second.duration_since(first).as_nanos()).unwrap_or(u64::MAX);
            step_ns = step_ns.min(step);
        }
        const PAIRS: u32 = 200_000;
        let start = Instant::now();
        for _ in 0..PAIRS {
            black_box(black_box(Instant::now()).elapsed());
        }
        let overhead_ns = start.elapsed().as_nanos() as f64 / f64::from(PAIRS);
        TimerFacts { step_ns, overhead_ns }
    }

    /// The shortest acceptable median duration of one sample on this timer, in ns.
    fn min_sample_ns(&self) -> u64 {
        self.step_ns.saturating_mul(MIN_STEPS_PER_SAMPLE)
    }
}

/// How much work the suite does.
#[derive(Debug, Clone)]
pub struct SuiteConfig {
    /// Single-message samples per repeat of the headline measurement.
    pub headline_iterations: usize,
    /// Untimed round trips before the headline measurement.
    pub warmup_iterations: u64,
    /// Batched samples per repeat for every other metric.
    pub batch_samples: usize,
    /// How often every measurement is repeated. All repeats are stored in the result.
    pub repeats: usize,
    /// The whole suite fails when it runs longer than this.
    pub time_box: Duration,
    /// Extra conditions recorded in every result, e.g. whether the machine was shared.
    pub extra_conditions: BTreeMap<String, String>,
}

impl SuiteConfig {
    /// The measurement the WP M0-08 brief asks for: 100,000 single-message samples, three
    /// repeats, 300 s time box.
    #[must_use]
    pub fn full() -> SuiteConfig {
        SuiteConfig {
            headline_iterations: 100_000,
            warmup_iterations: 10_000,
            batch_samples: 2_000,
            repeats: 3,
            time_box: Duration::from_secs(300),
            extra_conditions: BTreeMap::new(),
        }
    }

    /// A few samples of everything: checks that the suite works, measures nothing useful.
    #[must_use]
    pub fn smoke() -> SuiteConfig {
        SuiteConfig {
            headline_iterations: 300,
            warmup_iterations: 30,
            batch_samples: 12,
            repeats: 2,
            time_box: Duration::from_secs(120),
            extra_conditions: BTreeMap::new(),
        }
    }
}

/// State shared by every measurement of one suite run.
struct Run<'a> {
    codec: FrameCodec,
    config: &'a SuiteConfig,
    machine: &'a MachineInfo,
    timer: TimerFacts,
    deadline: Instant,
}

impl Run<'_> {
    fn check_time_box(&self) -> Result<(), CodecBenchError> {
        if Instant::now() > self.deadline {
            return Err(CodecBenchError::TimeBoxExceeded(self.config.time_box));
        }
        Ok(())
    }

    /// Records `samples` samples per repeat, after `warmup` discarded samples. Each sample
    /// is whatever `sample` times.
    fn record_repeats(
        &self,
        samples: usize,
        warmup: usize,
        mut sample: impl FnMut() -> Result<Duration, CodecBenchError>,
    ) -> Result<Vec<LatencyRecorder>, CodecBenchError> {
        for i in 0..warmup {
            sample()?;
            if i % 256 == 0 {
                self.check_time_box()?;
            }
        }
        let mut repeats = Vec::with_capacity(self.config.repeats);
        for _ in 0..self.config.repeats {
            let mut recorder = LatencyRecorder::with_capacity(samples);
            for i in 0..samples {
                recorder.record(sample()?);
                // Between samples, never inside one.
                if i % 256 == 0 {
                    self.check_time_box()?;
                }
            }
            if recorder.dropped() > 0 {
                return Err(CodecBenchError::DroppedSamples(recorder.dropped()));
            }
            repeats.push(recorder);
        }
        self.check_time_box()?;
        Ok(repeats)
    }

    /// Fails when the median sample (one whole batch) of any repeat is too short for the
    /// timer. Samples only get longer under load, so this cannot fail because the machine
    /// is busy.
    fn check_sample_length(
        &self,
        metric: &str,
        repeats: &[LatencyRecorder],
    ) -> Result<(), CodecBenchError> {
        let min_ns = self.timer.min_sample_ns();
        for recorder in repeats {
            // The summary of whole nanosecond samples: exact, and never negative.
            let median_ns = recorder.summary().p50 as u64;
            if median_ns < min_ns {
                return Err(CodecBenchError::SampleTooShort {
                    metric: metric.to_owned(),
                    median_ns,
                    min_ns,
                });
            }
        }
        Ok(())
    }

    /// Conditions common to every result of this run.
    fn conditions(
        &self,
        operation: &str,
        dataset: &str,
        frame_bytes: usize,
    ) -> BTreeMap<String, String> {
        let mut c = self.config.extra_conditions.clone();
        let mut put = |k: &str, v: String| {
            c.insert(k.to_owned(), v);
        };
        put("operation", operation.to_owned());
        put("dataset", dataset.to_owned());
        put("frame_bytes", frame_bytes.to_string());
        put("codec", "console_protocol::FrameCodec (prost), 4-byte length prefix".to_owned());
        put("includes", "codec work only, one thread, hot caches, reused buffers".to_owned());
        put(
            "excludes",
            "pipe I/O, system calls, wake-ups, producing or applying the delta".to_owned(),
        );
        put("repeats", self.config.repeats.to_string());
        put("timer", "std::time::Instant".to_owned());
        // The timer's call overhead is printed by the harness, not stored: it varies from
        // run to run and would show up as a changed condition in every comparison.
        put("timer_step_ns", self.timer.step_ns.to_string());
        c
    }

    /// Builds the latency result for one metric from its repeats. Each recorded sample is
    /// the time of `batch` messages; the result is in ns per message.
    fn result(
        &self,
        metric: String,
        gate: Statistic,
        batch: u64,
        repeats: &[LatencyRecorder],
        conditions: BTreeMap<String, String>,
    ) -> BenchResult {
        let scale = 1.0 / batch as f64;
        let summaries: Vec<Summary> = repeats.iter().map(|r| r.summary().scaled(scale)).collect();
        BenchResult::from_repeats(
            metric,
            UNIT_NS_PER_MSG,
            Direction::LowerIsBetter,
            gate,
            batch,
            summaries,
            conditions,
            self.machine,
        )
    }

    /// Encode and decode cost for one message kind. Each sample times the kind's fixed
    /// batch ([`FIXED_BATCHES`]). Gate: the median of the per-message batch means.
    fn encode_and_decode<M>(
        &self,
        name: &str,
        dataset: &str,
        msg: &M,
        out: &mut Vec<BenchResult>,
    ) -> Result<(), CodecBenchError>
    where
        M: Message + Default + PartialEq,
    {
        let batches =
            fixed_batches(name).ok_or_else(|| CodecBenchError::NoFixedBatch(name.to_owned()))?;
        let wire = verified_wire(&self.codec, msg)?;
        let mut buf = BytesMut::new();
        let warmup = self.config.batch_samples / 10;
        let batch_text = |batch: u64| {
            format!("{batch} message(s) per sample, fixed in code; values are batch means")
        };

        let metric = format!("M-03.codec.encode.{name}");
        let batch = batches.encode;
        let repeats = self.record_repeats(self.config.batch_samples, warmup, || {
            time_encodes(&self.codec, msg, &mut buf, batch)
        })?;
        self.check_sample_length(&metric, &repeats)?;
        let mut conditions = self.conditions("FrameCodec::encode", dataset, wire.len());
        conditions.insert("samples".to_owned(), self.config.batch_samples.to_string());
        conditions.insert("warmup_samples".to_owned(), warmup.to_string());
        conditions.insert("batch".to_owned(), batch_text(batch));
        out.push(self.result(metric, Statistic::P50, batch, &repeats, conditions));

        let metric = format!("M-03.codec.decode.{name}");
        let batch = batches.decode;
        let repeats = self.record_repeats(self.config.batch_samples, warmup, || {
            time_decodes::<M>(&self.codec, &wire, &mut buf, batch)
        })?;
        self.check_sample_length(&metric, &repeats)?;
        let mut conditions = self.conditions("FrameCodec::decode + drop", dataset, wire.len());
        conditions.insert("samples".to_owned(), self.config.batch_samples.to_string());
        conditions.insert("warmup_samples".to_owned(), warmup.to_string());
        conditions.insert("batch".to_owned(), batch_text(batch));
        out.push(self.result(metric, Statistic::P50, batch, &repeats, conditions.clone()));
        if name == "1mib" {
            let bytes_per_sample = wire.len() as f64 * batch as f64;
            out.push(self.throughput(name, batch, &repeats, bytes_per_sample, conditions)?);
        }
        Ok(())
    }

    /// Decode throughput in MB/s, derived sample by sample from the decode run.
    fn throughput(
        &self,
        name: &str,
        batch: u64,
        repeats: &[LatencyRecorder],
        bytes_per_sample: f64,
        conditions: BTreeMap<String, String>,
    ) -> Result<BenchResult, CodecBenchError> {
        let metric = format!("M-03.codec.decode.{name}.throughput");
        let mut summaries = Vec::with_capacity(repeats.len());
        for recorder in repeats {
            if recorder.samples().contains(&0) {
                return Err(CodecBenchError::TimerTooCoarse(metric));
            }
            // bytes / ns = GB/s; times 1000 = MB/s.
            let rates: Vec<f64> =
                recorder.samples().iter().map(|&ns| bytes_per_sample / ns as f64 * 1e3).collect();
            summaries.push(Summary::from_values(&rates));
        }
        Ok(BenchResult::from_repeats(
            metric,
            UNIT_MB_PER_S,
            Direction::HigherIsBetter,
            Statistic::P50,
            batch,
            summaries,
            conditions,
            self.machine,
        ))
    }

    /// The headline: one sample per message, so the percentiles are real per-message tail
    /// latencies (spec §2.4 states M-03 as a p95).
    fn headline(&self) -> Result<BenchResult, CodecBenchError> {
        let rows = 24;
        let msg = delta::delta_frame(rows, DATASET_SEED);
        let wire = verified_wire(&self.codec, &msg)?;
        let mut buf = BytesMut::new();
        time_roundtrips(&self.codec, &msg, &mut buf, self.config.warmup_iterations)?;
        let repeats = self.record_repeats(self.config.headline_iterations, 0, || {
            time_roundtrips(&self.codec, &msg, &mut buf, 1)
        })?;
        let mut conditions = self.conditions(
            "FrameCodec::encode + FrameCodec::decode + drop",
            &delta_dataset(rows),
            wire.len(),
        );
        conditions.insert("samples".to_owned(), self.config.headline_iterations.to_string());
        conditions.insert("batch".to_owned(), "1 message per sample".to_owned());
        conditions
            .insert("warmup_iterations".to_owned(), self.config.warmup_iterations.to_string());
        conditions
            .insert("budget".to_owned(), "M-03: daemon hop p95 <= 1 ms (spec 2.4)".to_owned());
        Ok(self.result(HEADLINE_METRIC.to_owned(), Statistic::P95, 1, &repeats, conditions))
    }
}

/// Dataset description for a delta of `rows` rows.
fn delta_dataset(rows: usize) -> String {
    format!(
        "{DATASET} seed {DATASET_SEED:#x}: console.v1.ServerFrame {{ document_delta {{ one \
         RowsDelta op: block id 16 B, revision, cursor, {rows} row(s) of {}-{} B UTF-8 text \
         with 0-{} style runs }} }}",
        delta::MIN_TEXT_BYTES,
        delta::MAX_TEXT_BYTES,
        delta::MAX_STYLE_RUNS
    )
}

/// Runs every codec measurement and returns one [`BenchResult`] per metric:
///
/// * `M-03.codec.roundtrip.24rows` — the headline; gate p95 of single-message samples;
/// * `M-03.codec.{encode,decode}.{toy,input,1row,24rows,200rows}` — gate p50 of batch
///   means (`input` is the keypress request the daemon decodes at the start of the M-03 path);
/// * `M-03.codec.{encode,decode}.{16kib,64kib,256kib,1mib}` — the frame-size sweep
///   ([`SWEEP_SIZES`]), one frame per sample, gate p50;
/// * `M-03.codec.decode.1mib.throughput` — MB/s, higher is better.
///
/// `machine` is attached to every result (spec §2.4).
pub fn run_suite(
    config: &SuiteConfig,
    machine: &MachineInfo,
) -> Result<Vec<BenchResult>, CodecBenchError> {
    let run = Run {
        codec: FrameCodec::new(),
        config,
        machine,
        timer: TimerFacts::measure(),
        deadline: Instant::now() + config.time_box,
    };
    let mut results = vec![run.headline()?];
    run.encode_and_decode(
        "toy",
        "console.v1.ServerFrame { toy_event: 16 B resource id, seq, value }",
        &toy_event_frame(),
        &mut results,
    )?;
    run.encode_and_decode(
        "input",
        "console.v1.ClientFrame { session_input: 16 B session id, 1 B data }",
        &delta::input_frame(),
        &mut results,
    )?;
    for (name, rows) in [("1row", 1), ("24rows", 24), ("200rows", 200)] {
        let msg = delta::delta_frame(rows, DATASET_SEED);
        run.encode_and_decode(name, &delta_dataset(rows), &msg, &mut results)?;
    }
    for (name, max_payload) in SWEEP_SIZES {
        let frame = delta::sized_frame(*max_payload, DATASET_SEED);
        run.encode_and_decode(name, &sweep_dataset(*max_payload), &frame, &mut results)?;
    }
    Ok(results)
}

/// Dataset description for a sweep frame of at most `max_payload` bytes.
fn sweep_dataset(max_payload: usize) -> String {
    format!(
        "{DATASET} seed {DATASET_SEED:#x}: console.v1.ServerFrame {{ document_delta }} holding \
         distinct {}-row RowsDelta ops plus one shorter op, the largest payload of whole rows \
         that does not exceed {max_payload} B",
        delta::BATCH_DELTA_ROWS
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::testing::machine;

    #[test]
    fn toy_frame_and_deltas_survive_verification() {
        let codec = FrameCodec::new();
        let wire = verified_wire(&codec, &toy_event_frame()).unwrap();
        assert_eq!(wire.len(), 4 + toy_event_frame().encoded_len());
        assert_eq!(
            u32::from_be_bytes([wire[0], wire[1], wire[2], wire[3]]) as usize,
            wire.len() - 4
        );
        for rows in [1, 24, 200] {
            verified_wire(&codec, &delta::delta_frame(rows, DATASET_SEED)).unwrap();
        }
    }

    #[test]
    fn verification_rejects_a_frame_the_codec_refuses() {
        let tiny = FrameCodec::with_max_frame_len(8);
        let err = verified_wire(&tiny, &delta::delta_frame(1, 1)).unwrap_err();
        assert!(matches!(err, CodecBenchError::Frame(FrameError::TooLarge { .. })), "{err}");
    }

    #[test]
    fn encode_timing_leaves_exactly_one_frame_in_the_buffer() {
        let codec = FrameCodec::new();
        let msg = delta::delta_frame(24, DATASET_SEED);
        let wire = verified_wire(&codec, &msg).unwrap();
        let mut buf = BytesMut::new();
        time_encodes(&codec, &msg, &mut buf, 50).unwrap();
        assert_eq!(&buf[..], &wire[..]);
        // Zero iterations do nothing.
        buf.clear();
        time_encodes(&codec, &msg, &mut buf, 0).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn decode_timing_consumes_every_frame_across_refills() {
        let codec = FrameCodec::new();
        let msg = toy_event_frame();
        let wire = verified_wire(&codec, &msg).unwrap();
        let per_fill = frames_per_fill(wire.len());
        assert!(per_fill > 100, "{per_fill}");
        let mut buf = BytesMut::new();
        // More than two fills plus a remainder.
        time_decodes::<pb::ServerFrame>(&codec, &wire, &mut buf, per_fill * 2 + 3).unwrap();
        assert!(buf.is_empty());
        assert_eq!(
            time_decodes::<pb::ServerFrame>(&codec, &wire, &mut buf, 0).unwrap(),
            Duration::ZERO
        );
    }

    #[test]
    fn fills_hold_at_least_one_frame_and_at_most_64_kib() {
        assert_eq!(frames_per_fill(100), 655);
        assert_eq!(frames_per_fill(FILL_BYTES), 1);
        assert_eq!(frames_per_fill(MIB + 4), 1);
        assert_eq!(frames_per_fill(0), FILL_BYTES as u64);
    }

    #[test]
    fn decode_timing_fails_on_truncated_or_corrupt_frames() {
        let codec = FrameCodec::new();
        let wire = verified_wire(&codec, &delta::delta_frame(1, 1)).unwrap();
        let mut buf = BytesMut::new();

        let truncated = &wire[..wire.len() - 1];
        let err = time_decodes::<pb::ServerFrame>(&codec, truncated, &mut buf, 1).unwrap_err();
        assert!(matches!(err, CodecBenchError::Incomplete), "{err}");

        // Drop the last payload byte and declare the shorter length in the header: the frame
        // is complete, but the nested message lengths now reach past its end.
        let mut corrupt = wire.clone();
        let last = corrupt.len() - 1;
        corrupt.truncate(last);
        let declared = (corrupt.len() - 4) as u32;
        corrupt[..4].copy_from_slice(&declared.to_be_bytes());
        let err = time_decodes::<pb::ServerFrame>(&codec, &corrupt, &mut buf, 1).unwrap_err();
        assert!(matches!(err, CodecBenchError::Frame(FrameError::Decode(_))), "{err}");
    }

    #[test]
    fn roundtrip_timing_leaves_the_buffer_empty() {
        let codec = FrameCodec::new();
        let msg = delta::delta_frame(24, DATASET_SEED);
        let mut buf = BytesMut::from(&b"stale bytes from an earlier use"[..]);
        let took = time_roundtrips(&codec, &msg, &mut buf, 20).unwrap();
        assert!(buf.is_empty());
        assert!(took > Duration::ZERO);
    }

    #[test]
    fn the_timer_is_measurable() {
        let timer = TimerFacts::measure();
        assert!(timer.step_ns > 0 && timer.step_ns < 1_000_000, "{timer:?}");
        assert!(timer.overhead_ns > 0.0 && timer.overhead_ns < 100_000.0, "{timer:?}");
        assert_eq!(timer.min_sample_ns(), timer.step_ns * 50);
    }

    /// WP M0-12 required test 2: the batch of a metric is a constant, so two runs record
    /// the same one, whatever the load during either run.
    #[test]
    fn two_runs_record_the_same_fixed_batch_for_every_metric() {
        let config = SuiteConfig::smoke();
        let machine = machine();
        let first = run_suite(&config, &machine).unwrap();
        let second = run_suite(&config, &machine).unwrap();
        assert_eq!(first.len(), second.len());
        for (a, b) in first.iter().zip(&second) {
            assert_eq!(a.metric, b.metric);
            assert_eq!(a.batch, b.batch, "{}", a.metric);
            assert_eq!(a.conditions["batch"], b.conditions["batch"], "{}", a.metric);

            // The recorded batch is the constant in the table, not something measured.
            let expected = if a.metric == HEADLINE_METRIC {
                1
            } else {
                let mut parts = a.metric.split('.').skip(2);
                let (operation, name) = (parts.next().unwrap(), parts.next().unwrap());
                let batches = fixed_batches(name).unwrap();
                if operation == "encode" { batches.encode } else { batches.decode }
            };
            assert_eq!(a.batch, expected, "{}", a.metric);
        }
        // An unchanged benchmark is comparable with itself; one with another batch is not.
        let baseline = {
            let mut r = first[1].clone();
            r.machine_conditions = Some(crate::result::MachineConditions::Quiet);
            r
        };
        assert!(!matches!(
            crate::compare(&baseline, &second[1], 10.0),
            crate::Verdict::Incomparable(_)
        ));
        let mut recalibrated = second[1].clone();
        recalibrated.batch *= 2;
        assert!(matches!(
            crate::compare(&baseline, &recalibrated, 10.0),
            crate::Verdict::Incomparable(crate::CompareError::BatchMismatch { .. })
        ));
    }

    #[test]
    fn the_batch_table_is_complete_and_uses_powers_of_two() {
        let names: Vec<&str> = FIXED_BATCHES.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            ["toy", "input", "1row", "24rows", "200rows", "16kib", "64kib", "256kib", "1mib"]
        );
        for (name, batches) in FIXED_BATCHES {
            assert!(batches.encode.is_power_of_two(), "{name}");
            assert!(batches.decode.is_power_of_two(), "{name}");
        }
        // The sweep is timed one frame per sample: its percentiles are per-frame times.
        for (name, _) in SWEEP_SIZES {
            assert_eq!(fixed_batches(name), Some(Batches { encode: 1, decode: 1 }), "{name}");
        }
        assert_eq!(fixed_batches("no-such-message"), None);
    }

    #[test]
    fn a_sample_shorter_than_the_timer_can_resolve_fails_the_run() {
        let config = SuiteConfig::smoke();
        let machine = machine();
        let run = Run {
            codec: FrameCodec::new(),
            config: &config,
            machine: &machine,
            // A timer with a 1 s step: no sample can last 50 steps.
            timer: TimerFacts { step_ns: 1_000_000_000, overhead_ns: 0.0 },
            deadline: Instant::now() + config.time_box,
        };
        let mut results = Vec::new();
        let err = run
            .encode_and_decode("toy", "toy", &toy_event_frame(), &mut results)
            .unwrap_err();
        assert!(
            matches!(&err, CodecBenchError::SampleTooShort { metric, min_ns, .. }
                if metric == "M-03.codec.encode.toy" && *min_ns == 50_000_000_000),
            "{err}"
        );
        assert!(results.is_empty());

        let err = run
            .encode_and_decode("unlisted", "toy", &toy_event_frame(), &mut results)
            .unwrap_err();
        assert!(matches!(err, CodecBenchError::NoFixedBatch(_)), "{err}");
    }

    #[test]
    fn smoke_suite_produces_every_metric_with_complete_results() {
        let mut config = SuiteConfig::smoke();
        config.extra_conditions.insert("machine_shared".into(), "unit test".into());
        let machine = machine();
        let results = run_suite(&config, &machine).unwrap();

        let names: Vec<&str> = results.iter().map(|r| r.metric.as_str()).collect();
        assert_eq!(
            names,
            [
                "M-03.codec.roundtrip.24rows",
                "M-03.codec.encode.toy",
                "M-03.codec.decode.toy",
                "M-03.codec.encode.input",
                "M-03.codec.decode.input",
                "M-03.codec.encode.1row",
                "M-03.codec.decode.1row",
                "M-03.codec.encode.24rows",
                "M-03.codec.decode.24rows",
                "M-03.codec.encode.200rows",
                "M-03.codec.decode.200rows",
                "M-03.codec.encode.16kib",
                "M-03.codec.decode.16kib",
                "M-03.codec.encode.64kib",
                "M-03.codec.decode.64kib",
                "M-03.codec.encode.256kib",
                "M-03.codec.decode.256kib",
                "M-03.codec.encode.1mib",
                "M-03.codec.decode.1mib",
                "M-03.codec.decode.1mib.throughput",
            ]
        );

        for r in &results {
            let expected_samples = if r.metric == HEADLINE_METRIC {
                config.headline_iterations
            } else {
                config.batch_samples
            };
            assert_eq!(r.schema_version, crate::SCHEMA_VERSION);
            assert!(r.batch >= 1, "{}", r.metric);
            // A run states no machine conditions; only a stored baseline does.
            assert_eq!(r.machine_conditions, None, "{}", r.metric);
            assert_eq!(r.repeats.len(), config.repeats, "{}", r.metric);
            assert!(r.repeats.contains(&r.summary), "{}", r.metric);
            for s in &r.repeats {
                assert_eq!(s.count as usize, expected_samples, "{}", r.metric);
                assert!(s.min > 0.0 && s.min <= s.p50 && s.p50 <= s.p95, "{}: {s:?}", r.metric);
                assert!(
                    s.p95 <= s.p99 && s.p99 <= s.max && s.max.is_finite(),
                    "{}: {s:?}",
                    r.metric
                );
            }
            assert_eq!(r.machine, machine);
            for key in [
                "operation",
                "dataset",
                "frame_bytes",
                "samples",
                "batch",
                "repeats",
                "selection",
                "includes",
                "excludes",
                "timer_step_ns",
                "machine_shared",
            ] {
                assert!(r.conditions.contains_key(key), "{} lacks condition {key}", r.metric);
            }
            assert!(r.conditions["excludes"].contains("pipe I/O"));
            if r.metric.ends_with(".throughput") {
                assert_eq!(
                    (r.unit.as_str(), r.direction, r.gate),
                    ("MB/s", Direction::HigherIsBetter, Statistic::P50)
                );
            } else {
                assert_eq!((r.unit.as_str(), r.direction), ("ns/msg", Direction::LowerIsBetter));
            }
        }

        let headline = &results[0];
        assert_eq!(headline.gate, Statistic::P95);
        assert_eq!(headline.conditions["batch"], "1 message per sample");

        let frame_bytes = |metric: &str| -> usize {
            results.iter().find(|r| r.metric == metric).unwrap().conditions["frame_bytes"]
                .parse()
                .unwrap()
        };
        // The sweep: every frame is within 1 % below its size, header included, so a sender
        // that splits at that size produces frames like the measured ones.
        for (name, max_payload) in SWEEP_SIZES {
            for operation in ["encode", "decode"] {
                let bytes = frame_bytes(&format!("M-03.codec.{operation}.{name}"));
                let payload = bytes - 4;
                assert!(payload <= *max_payload, "{name}: {payload}");
                assert!(payload * 100 >= *max_payload * 99, "{name}: {payload}");
            }
        }
        assert!(frame_bytes("M-03.codec.decode.1row") < frame_bytes("M-03.codec.decode.24rows"));
        assert!(frame_bytes("M-03.codec.decode.24rows") < frame_bytes("M-03.codec.decode.200rows"));
        assert_eq!(frame_bytes(HEADLINE_METRIC), frame_bytes("M-03.codec.decode.24rows"));

        // Throughput and latency of the 1 MiB decode describe the same samples.
        let latency = results.iter().find(|r| r.metric == "M-03.codec.decode.1mib").unwrap();
        let rate =
            results.iter().find(|r| r.metric == "M-03.codec.decode.1mib.throughput").unwrap();
        let bytes = frame_bytes("M-03.codec.decode.1mib") as f64;
        for (l, t) in latency.repeats.iter().zip(&rate.repeats) {
            // The fastest sample is the highest rate.
            let expected = bytes / l.min * 1e3;
            assert!((t.max - expected).abs() <= expected * 1e-9, "{} vs {expected}", t.max);
        }
    }

    #[test]
    fn an_exhausted_time_box_fails_the_run_instead_of_truncating_it() {
        let mut config = SuiteConfig::smoke();
        config.time_box = Duration::ZERO;
        let err = run_suite(&config, &machine()).unwrap_err();
        assert!(matches!(err, CodecBenchError::TimeBoxExceeded(_)), "{err}");
    }

    #[test]
    fn the_full_configuration_is_the_one_the_brief_requires() {
        let full = SuiteConfig::full();
        assert_eq!(full.headline_iterations, 100_000);
        assert_eq!(full.repeats, 3);
        assert_eq!(full.time_box, Duration::from_secs(300));
        assert_eq!(M03_BUDGET_NS, 1e6);
    }
}
