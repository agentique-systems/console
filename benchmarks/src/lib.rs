//! Benchmark support for the spec §2.4 metrics. Results record hardware, OS, and build
//! profile next to every number; baselines live under `benchmarks/baselines/<platform>/`.
//!
//! * [`machine`] — [`MachineInfo`]: the hardware, OS, and build facts spec §2.4 requires
//!   with every result.
//! * [`latency`] — [`LatencyRecorder`] and [`Summary`]: exact p50/p95/p99.
//! * [`result`] — [`BenchResult`] and the JSON result/baseline file format.
//! * [`mod@compare`] — the 10 % regression gate of spec §2.4 ([`compare()`], [`compare_dirs`]),
//!   run in CI by the `bench-compare` binary (spec §14.1 "Performance gates").
//! * [`delta`] — deterministic `DocumentDelta` / `RowsDelta` frames (contract C-1.0) to measure.
//! * [`codec`] — codec cost against the M-03 budget (spec §6.5, §20 question 5).
//! * [`cli`] — argument parsing for `bench-compare` and the result-writing bench targets.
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
//! # percentiles against the M-03 budget; writes <dir>/<metric>.json (about 40 s)
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench codec_p95 -- --out <dir>
//! # the gate: exit code 1 when a metric is more than 10 % worse than its baseline
//! pwsh scripts/cargo-slot.ps1 run -p console-benchmarks --bin bench-compare -- --current <dir>
//! # store new baselines for this platform (from a committed tree; then review the diff)
//! pwsh scripts/cargo-slot.ps1 bench -p console-benchmarks --bench codec_p95 -- --save-baseline
//! ```
//!
//! Never pass `--release`: `cargo bench` already uses the optimised bench profile, and every
//! result records the profile it was built with.

pub mod cli;
pub mod codec;
pub mod compare;
pub mod delta;
pub mod latency;
pub mod machine;
pub mod result;

pub use compare::{
    CompareError, Comparison, DEFAULT_THRESHOLD, GateReport, Outcome, Verdict, compare,
    compare_dirs,
};
pub use latency::{LatencyRecorder, Summary};
pub use machine::MachineInfo;
pub use result::{
    BenchResult, Direction, SCHEMA_VERSION, Statistic, baseline_dir, default_results_dir,
    platform_dir_name, read_result, write_result,
};
