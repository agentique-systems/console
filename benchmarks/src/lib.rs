//! Benchmark support for the spec §2.4 metrics. Results record hardware, OS, and build
//! profile next to every number; baselines live under `benchmarks/baselines/<platform>/`.
//!
//! * [`machine`] — [`MachineInfo`]: the hardware, OS, and build facts spec §2.4 requires
//!   with every result.
//! * [`latency`] — [`LatencyRecorder`] and [`Summary`]: exact p50/p95/p99.
//! * [`result`] — [`BenchResult`] and the JSON result/baseline file format.
//! * [`mod@compare`] — the 10 % regression gate of spec §2.4 ([`compare()`], [`compare_dirs`]),
//!   run in CI by the `bench-compare` binary (spec §14.1 "Performance gates").
//! * [`baseline`] — storing a run as the baseline ([`save_baselines`]), with the checks that
//!   keep a baseline honest.
//! * [`delta`] — deterministic `DocumentDelta` / `RowsDelta` frames (contract C-1.0) to measure.
//! * [`codec`] — codec cost against the M-03 budget (spec §6.5, §20 question 5), and the
//!   frame-size sweep.
//! * [`ipc`] — the local endpoint itself: round trips, connect + handshake, stream
//!   throughput (the transport's share of M-03 and M-05).
//! * [`cli`] — argument parsing for `bench-compare` and the result-writing bench targets.
//! * [`report`] — the console output those targets share.
//!
//! This package is test tooling, not product code: it may use `cfg(windows)` /
//! `cfg(target_os)` directly (only [`machine`] does) and is never linked into a shipped
//! binary.
//!
//! # Running
//!
//! ```text
//! # criterion: time per message and MB/s (about 85 s)
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench codec
//! # percentiles against the M-03 budget and the frame-size sweep; writes <dir>/<metric>.json
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench codec_p95 -- --out <dir>
//! # the endpoint: round trips, connect + handshake, streams; writes <dir>/<metric>.json
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench ipc_roundtrip -- --out <dir>
//! # the gate: exit code 1 when a metric is more than 10 % worse than its baseline
//! pwsh scripts/cargo-slot.ps1 run -p console-benchmarks --bin bench-compare -- --current <dir>
//! # store a run as the baselines of this platform (measured on a committed tree only)
//! pwsh scripts/cargo-slot.ps1 run -p console-benchmarks --bin bench-compare -- \
//!     --save-baseline --conditions quiet|shared --current <dir>
//! ```
//!
//! Never pass `--release`: `cargo bench` already uses the optimised bench profile, and every
//! result records the profile it was built with.
//!
//! # What the gate refuses
//!
//! The gate never passes silently (WP M0-12, STATUS.md F-24). Without an explicit flag it
//! fails on: a metric without a baseline (`--allow-new`), a baseline without a result
//! (`--allow-missing`), another CPU model or OS build (`--allow-different-machine`), and a
//! baseline taken on a shared machine (`--allow-shared-baseline`). It always fails on a
//! different batch size, unit, gate statistic, or build profile, and when nothing was
//! compared at all.

pub mod baseline;
pub mod cli;
pub mod codec;
pub mod compare;
pub mod delta;
pub mod ipc;
pub mod latency;
pub mod machine;
pub mod report;
pub mod result;

pub use baseline::{Refusal, SaveReport, save_baselines};
pub use compare::{
    CompareError, CompareOptions, Comparison, DEFAULT_THRESHOLD, GateOptions, GateReport, Outcome,
    Verdict, compare, compare_dirs, compare_with,
};
pub use latency::{LatencyRecorder, Summary};
pub use machine::MachineInfo;
pub use result::{
    BenchResult, Direction, MachineConditions, SCHEMA_VERSION, Statistic, baseline_dir,
    default_results_dir, median_by, platform_dir_name, read_result, write_result,
};
