//! Benchmark support for the spec §1.5 metrics. Results record hardware, OS, and build
//! profile next to every number; baselines live under `benchmarks/baselines/<platform>/`.
//!
//! * [`machine`] — [`MachineInfo`]: the hardware, OS, and build facts spec §1.5 requires
//!   with every result.
//! * [`latency`] — [`LatencyRecorder`] and [`Summary`]: exact p50/p95/p99.
//! * [`result`] — [`BenchResult`] and the JSON result/baseline file format.
//! * [`mod@compare`] — the 10 % regression gate of spec §1.5 ([`compare()`], [`compare_dirs`]),
//!   run in CI by the `bench-compare` binary (spec §15.1 "Performance gates").
//! * [`baseline`] — storing a run as the baseline ([`save_baselines`]), with the checks that
//!   keep a baseline honest.
//! * [`suite`] — the registered benchmarks ([`Group`]) and the driver every bench target
//!   runs; `cargo xtask bench` is its front end.
//! * [`protocol`] — the C-2.0 codec: key event, 50-row screen, 64 KiB of lines.
//! * [`endpoint`] — the local endpoint itself: round trips and connect + handshake.
//! * `fixture` (feature `fixture`) — store fixtures for Spike S: a notebook of 10,000 cells.
//! * [`cli`] — argument parsing for `bench-compare`.
//! * [`report`] — the console output the bench targets share.
//! * [`runset`] — checks on a set of results: one run, one machine, one clean commit.
//!
//! The measurements that need a session host, a kernel, or an emulator are bench targets of
//! the crates that own those (`apps/console-host/benches/m04.rs`,
//! `crates/console-kernel/benches/m05.rs`, `crates/console-terminal/benches/vt.rs`); they
//! register [`Group`]s with the same driver.
//!
//! This package is test tooling, not product code: it may use `cfg(windows)` /
//! `cfg(target_os)` directly (only [`machine`] does) and is never linked into a shipped
//! binary.
//!
//! # Running
//!
//! Benchmarks run on the reference builder of the platform, never on a developer's PC:
//!
//! ```text
//! cargo xtask bench --os windows|linux-arm64 [--metric <id>]... [--save-baseline]
//! ```
//!
//! It runs `cargo bench` for every bench target on the builder (never `--release`: the
//! bench profile is optimised already, and every result records the profile it was built
//! with), judges each target's metrics against `benchmarks/baselines/<os>/` there, and brings
//! the result files back into `benchmarks/results/<os>/`. The `bench-compare` binary does the
//! same judgement for any two directories, and stores a run as baselines (`--save-baseline
//! --conditions quiet|shared`, measured on a committed tree only).
//!
//! # What the gate refuses
//!
//! The gate never passes silently (WP M0-12, STATUS.md F-24). Without an explicit flag it
//! fails on: a metric without a baseline (`--allow-new`), a baseline without a result
//! (`--allow-missing`), another CPU model or core count (`--allow-different-cpu`), another
//! OS product or OS build (`--allow-different-os-build`; an update revision of the same
//! build is a note), a baseline taken on a shared machine (`--allow-shared-baseline`), and
//! current results from a dirty tree or from two commits (`--allow-dirty-current`).
//!
//! It always fails on a different batch size, unit, gate statistic, or build profile; on an
//! unknown machine; on a gate value of zero; on current results that carry no run ID, more
//! than one run ID (stale files), or more than one machine; and when nothing was compared
//! at all. Comparing a directory with itself is an error.

pub mod baseline;
pub mod cli;
pub mod compare;
pub mod endpoint;
#[cfg(feature = "fixture")]
pub mod fixture;
pub mod latency;
pub mod machine;
pub mod protocol;
pub mod report;
pub mod result;
pub mod runset;
pub mod suite;

pub use baseline::{Refusal, SaveReport, save_baselines};
pub use compare::{
    CompareError, CompareOptions, Comparison, DEFAULT_THRESHOLD, GATING_CONDITION, GateOptions,
    GateReport, INFORMATIONAL, Outcome, Verdict, compare, compare_dirs, compare_dirs_only,
    compare_with,
};
pub use latency::{LatencyRecorder, Summary};
pub use machine::MachineInfo;
pub use result::{
    BenchResult, Direction, MachineConditions, SCHEMA_VERSION, Statistic, baseline_dir,
    default_results_dir, median_by, platform_dir_name, read_result, suite_baseline_out_dir,
    suite_results_dir, write_result,
};
pub use runset::{SetProblem, check_run_set};
pub use suite::{Ctx, Group, Plan, time_batches};
