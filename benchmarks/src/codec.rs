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
//! are a lower bound for what a real daemon hop spends on a message.

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use console_protocol::{FrameCodec, FrameError, pb};
use prost::Message;

use crate::delta::{self, DATASET, DATASET_SEED};
use crate::latency::{LatencyRecorder, Summary};
use crate::machine::MachineInfo;
use crate::result::{BenchResult, Direction, SCHEMA_VERSION, Statistic};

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

/// A batched sample must last at least this many timer steps, so that timer granularity
/// contributes at most 0.5 % to a sample.
const MIN_STEPS_PER_SAMPLE: u32 = 200;

/// Upper bound for the calibrated batch size.
const MAX_BATCH: u64 = 1 << 20;

/// Fewest samples taken per candidate batch size during calibration.
const CALIBRATION_RUNS: u32 = 5;

/// Shortest time spent sampling one candidate batch size during calibration.
const CALIBRATION_WINDOW: Duration = Duration::from_millis(20);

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

    /// The shortest duration a batched sample should last on this timer.
    fn min_sample(&self) -> Duration {
        Duration::from_nanos(self.step_ns.saturating_mul(u64::from(MIN_STEPS_PER_SAMPLE)))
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

    /// The smallest power-of-two batch whose sample lasts at least `MIN_STEPS_PER_SAMPLE`
    /// timer steps.
    ///
    /// Each candidate is judged by its fastest sample over a window of at least
    /// `CALIBRATION_RUNS` samples and `CALIBRATION_WINDOW`: on a shared machine a burst of
    /// outside load slows several consecutive samples, and a batch chosen from slow samples
    /// would be too small and differ from run to run.
    fn calibrate_batch(
        &self,
        mut run_batch: impl FnMut(u64) -> Result<Duration, CodecBenchError>,
    ) -> Result<u64, CodecBenchError> {
        let target = self.timer.min_sample();
        let mut batch = 1u64;
        loop {
            // Warm caches and buffers for this batch size.
            run_batch(batch)?;
            let window = Instant::now();
            let mut fastest = Duration::MAX;
            let mut runs = 0u32;
            while runs < CALIBRATION_RUNS || window.elapsed() < CALIBRATION_WINDOW {
                fastest = fastest.min(run_batch(batch)?);
                runs += 1;
            }
            if fastest >= target || batch >= MAX_BATCH {
                return Ok(batch);
            }
            batch *= 2;
            self.check_time_box()?;
        }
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

    /// Builds the result for one metric from its repeats; `scale` converts a recorded
    /// sample (ns per batch) into the unit of the result.
    fn result(
        &self,
        metric: String,
        gate: Statistic,
        repeats: &[LatencyRecorder],
        scale: f64,
        mut conditions: BTreeMap<String, String>,
    ) -> BenchResult {
        let summaries: Vec<Summary> = repeats.iter().map(|r| r.summary().scaled(scale)).collect();
        conditions.insert(
            "selection".to_owned(),
            format!("summary = the repeat with the median {gate:?} (upper median if even)"),
        );
        BenchResult {
            schema_version: SCHEMA_VERSION,
            metric,
            unit: UNIT_NS_PER_MSG.to_owned(),
            direction: Direction::LowerIsBetter,
            gate,
            summary: median_by(&summaries, gate),
            repeats: summaries,
            conditions,
            machine: self.machine.clone(),
        }
    }

    /// Encode and decode cost for one message type, batched so that each sample is long
    /// enough for the timer. Gate: the median of the per-message batch means.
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
        let wire = verified_wire(&self.codec, msg)?;
        let mut buf = BytesMut::new();

        let warmup = self.config.batch_samples / 10;
        let batch = self.calibrate_batch(|n| time_encodes(&self.codec, msg, &mut buf, n))?;
        let repeats = self.record_repeats(self.config.batch_samples, warmup, || {
            time_encodes(&self.codec, msg, &mut buf, batch)
        })?;
        let mut conditions = self.conditions("FrameCodec::encode", dataset, wire.len());
        conditions.insert("samples".to_owned(), self.config.batch_samples.to_string());
        conditions.insert("warmup_samples".to_owned(), warmup.to_string());
        conditions.insert(
            "batch".to_owned(),
            format!("{batch} messages per sample; values are batch means"),
        );
        out.push(self.result(
            format!("M-03.codec.encode.{name}"),
            Statistic::P50,
            &repeats,
            1.0 / batch as f64,
            conditions,
        ));

        let batch = self.calibrate_batch(|n| time_decodes::<M>(&self.codec, &wire, &mut buf, n))?;
        let repeats = self.record_repeats(self.config.batch_samples, warmup, || {
            time_decodes::<M>(&self.codec, &wire, &mut buf, batch)
        })?;
        let mut conditions = self.conditions("FrameCodec::decode + drop", dataset, wire.len());
        conditions.insert("samples".to_owned(), self.config.batch_samples.to_string());
        conditions.insert("warmup_samples".to_owned(), warmup.to_string());
        conditions.insert(
            "batch".to_owned(),
            format!("{batch} messages per sample; values are batch means"),
        );
        let decode = self.result(
            format!("M-03.codec.decode.{name}"),
            Statistic::P50,
            &repeats,
            1.0 / batch as f64,
            conditions.clone(),
        );

        out.push(decode);
        if wire.len() >= MIB {
            let bytes_per_sample = wire.len() as f64 * batch as f64;
            out.push(self.throughput(name, &repeats, bytes_per_sample, conditions)?);
        }
        Ok(())
    }

    /// Decode throughput in MB/s, derived sample by sample from the decode run.
    fn throughput(
        &self,
        name: &str,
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
        let gate = Statistic::P50;
        let mut conditions = conditions;
        conditions.insert(
            "selection".to_owned(),
            format!("summary = the repeat with the median {gate:?} (upper median if even)"),
        );
        Ok(BenchResult {
            schema_version: SCHEMA_VERSION,
            metric,
            unit: UNIT_MB_PER_S.to_owned(),
            direction: Direction::HigherIsBetter,
            gate,
            summary: median_by(&summaries, gate),
            repeats: summaries,
            conditions,
            machine: self.machine.clone(),
        })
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
        Ok(self.result(HEADLINE_METRIC.to_owned(), Statistic::P95, &repeats, 1.0, conditions))
    }
}

/// The summary whose `gate` statistic is the median of all summaries (the upper median for
/// an even count). An empty slice gives the empty summary.
fn median_by(summaries: &[Summary], gate: Statistic) -> Summary {
    let mut sorted: Vec<&Summary> = summaries.iter().collect();
    sorted.sort_by(|a, b| gate.of(a).total_cmp(&gate.of(b)));
    sorted.get(sorted.len() / 2).map_or(Summary::EMPTY, |s| **s)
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
/// * `M-03.codec.{encode,decode}.{toy,input,1row,24rows,200rows,1mib}` — gate p50 of batch
///   means (`input` is the keypress request the daemon decodes at the start of the M-03 path);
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
    let batch = delta::batch_frame(MIB, DATASET_SEED);
    let dataset = format!(
        "{DATASET} seed {DATASET_SEED:#x}: console.v1.ServerFrame {{ document_delta }} holding \
         the smallest number of distinct {}-row RowsDelta ops with a payload of at least 1 MiB",
        delta::BATCH_DELTA_ROWS
    );
    run.encode_and_decode("1mib", &dataset, &batch, &mut results)?;
    Ok(results)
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
        assert_eq!(timer.min_sample(), Duration::from_nanos(timer.step_ns * 200));
    }

    #[test]
    fn median_selection_picks_the_middle_repeat_by_the_gate() {
        let s = |p50: f64, p95: f64| Summary {
            count: 1,
            min: 0.0,
            p50,
            p95,
            p99: p95,
            max: p95,
            mean: p50,
        };
        let runs = [s(3.0, 10.0), s(1.0, 30.0), s(2.0, 20.0)];
        assert_eq!(median_by(&runs, Statistic::P95), runs[2]);
        assert_eq!(median_by(&runs, Statistic::P50), runs[2]);
        assert_eq!(median_by(&runs[..2], Statistic::P95), runs[1]);
        assert_eq!(median_by(&runs[..1], Statistic::P95), runs[0]);
        assert_eq!(median_by(&[], Statistic::P95), Summary::EMPTY);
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
            assert_eq!(r.schema_version, SCHEMA_VERSION);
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

        // Frame sizes: the 1 MiB frame really is at least 1 MiB; larger deltas are larger.
        let frame_bytes = |metric: &str| -> usize {
            results.iter().find(|r| r.metric == metric).unwrap().conditions["frame_bytes"]
                .parse()
                .unwrap()
        };
        assert!(frame_bytes("M-03.codec.decode.1mib") >= MIB + 4);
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
