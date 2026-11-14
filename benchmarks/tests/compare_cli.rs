//! The `bench-compare` binary is the CI regression gate (spec §2.4: "Regressions beyond 10%
//! against the stored baseline fail CI performance gates"; §14.1 "Performance gates"). CI
//! only sees its exit code, so these tests run the real binary and check exactly that.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

use console_benchmarks::{
    BenchResult, Direction, MachineInfo, SCHEMA_VERSION, Statistic, Summary, write_result,
};

fn machine() -> MachineInfo {
    MachineInfo {
        os: "Test OS".into(),
        os_build: "1".into(),
        arch: "x86_64".into(),
        cpu_model: "Test CPU".into(),
        logical_cores: 8,
        ram_bytes: 1 << 34,
        rustc: "rustc 1.97.1".into(),
        target: "x86_64-pc-windows-msvc".into(),
        profile: "release".into(),
        opt_level: "3".into(),
        debug_assertions: false,
        git_commit: "0000000000000000000000000000000000000000".into(),
        git_dirty: Some(false),
        realtime_av: Some(true),
        display_hz: Some(60),
        process_priority: None,
        cpu_load_percent: None,
        codegen_units: "16".into(),
    }
}

fn result(
    metric: &str,
    unit: &str,
    direction: Direction,
    gate: Statistic,
    value: f64,
) -> BenchResult {
    BenchResult {
        schema_version: SCHEMA_VERSION,
        metric: metric.into(),
        unit: unit.into(),
        direction,
        gate,
        // Every statistic carries the same value, so the test does not depend on the gate.
        summary: Summary {
            count: 10,
            min: value,
            p50: value,
            p95: value,
            p99: value,
            max: value,
            mean: value,
        },
        repeats: Vec::new(),
        conditions: BTreeMap::new(),
        machine: machine(),
    }
}

fn latency(metric: &str, p95_ns: f64) -> BenchResult {
    result(metric, "ns/msg", Direction::LowerIsBetter, Statistic::P95, p95_ns)
}

fn throughput(metric: &str, mb_per_s: f64) -> BenchResult {
    result(metric, "MB/s", Direction::HigherIsBetter, Statistic::P50, mb_per_s)
}

struct Fixture {
    _root: tempfile::TempDir,
    baseline: std::path::PathBuf,
    current: std::path::PathBuf,
}

fn fixture(baselines: &[BenchResult], currents: &[BenchResult]) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let baseline = root.path().join("baseline");
    let current = root.path().join("current");
    std::fs::create_dir_all(&baseline).unwrap();
    std::fs::create_dir_all(&current).unwrap();
    for r in baselines {
        write_result(&baseline, r).unwrap();
    }
    for r in currents {
        write_result(&current, r).unwrap();
    }
    Fixture { _root: root, baseline, current }
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bench-compare"))
        .args(args)
        // A developer's override must not leak into the defaults under test.
        .env_remove("CONSOLE_BENCH_OUT")
        .output()
        .expect("bench-compare must start")
}

fn gate(f: &Fixture, extra: &[&str]) -> (Option<i32>, String) {
    let mut args =
        vec!["--baseline", f.baseline.to_str().unwrap(), "--current", f.current.to_str().unwrap()];
    args.extend_from_slice(extra);
    let out = run(&args);
    let text =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.code(), text)
}

#[test]
fn exits_zero_when_nothing_regressed() {
    let f = fixture(
        &[latency("M-03.a", 1000.0), throughput("M-06.b", 500.0)],
        // 9.9 % slower and 9.9 % less throughput: inside the default 10 %.
        &[latency("M-03.a", 1099.0), throughput("M-06.b", 450.5)],
    );
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("2 metric(s) compared, 0 failure(s): gate PASSED"), "{text}");
}

#[test]
fn exits_one_when_a_latency_regresses_beyond_ten_percent() {
    let f = fixture(
        &[latency("M-03.a", 1000.0), latency("M-03.ok", 1000.0)],
        &[latency("M-03.a", 1101.0), latency("M-03.ok", 900.0)],
    );
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("REGRESSION M-03.a"), "{text}");
    assert!(text.contains("PASS       M-03.ok"), "{text}");
    assert!(text.contains("gate FAILED"), "{text}");
}

#[test]
fn exits_one_when_a_throughput_drops_beyond_ten_percent() {
    let f = fixture(&[throughput("M-06.b", 500.0)], &[throughput("M-06.b", 449.5)]);
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("REGRESSION M-06.b"), "{text}");
    assert!(text.contains("higher is better"), "{text}");
}

#[test]
fn higher_throughput_and_lower_latency_exit_zero() {
    let f = fixture(
        &[latency("M-03.a", 1000.0), throughput("M-06.b", 500.0)],
        &[latency("M-03.a", 10.0), throughput("M-06.b", 50_000.0)],
    );
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(0), "{text}");
}

#[test]
fn the_threshold_flag_changes_the_verdict() {
    let f = fixture(&[latency("M-03.a", 1000.0)], &[latency("M-03.a", 1040.0)]);
    assert_eq!(gate(&f, &[]).0, Some(0));
    assert_eq!(gate(&f, &["--threshold", "0.03"]).0, Some(1));
    assert_eq!(gate(&f, &["--threshold", "0.05"]).0, Some(0));
}

#[test]
fn exits_one_when_results_cannot_be_compared() {
    // Same file name, different unit.
    let mut other_unit = latency("M-03.a", 1.0);
    other_unit.unit = "us/msg".into();
    let f = fixture(&[latency("M-03.a", 1000.0)], &[other_unit]);
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("INCOMPARABLE M-03.a: unit mismatch"), "{text}");

    // A current file that is not a result.
    let f = fixture(&[latency("M-03.a", 1000.0)], &[]);
    std::fs::write(f.current.join("M-03.a.json"), "not json").unwrap();
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("UNREADABLE M-03.a"), "{text}");
}

#[test]
fn a_missing_result_fails_unless_allowed() {
    let f = fixture(
        &[latency("M-03.a", 1000.0), latency("M-03.gone", 1000.0)],
        &[latency("M-03.a", 1000.0)],
    );
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("MISSING    M-03.gone"), "{text}");
    assert_eq!(gate(&f, &["--allow-missing"]).0, Some(0));
}

#[test]
fn a_gate_with_nothing_to_compare_fails() {
    let f = fixture(&[], &[]);
    let (code, text) = gate(&f, &["--allow-missing"]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("0 metric(s) compared"), "{text}");
}

#[test]
fn usage_and_io_errors_exit_two() {
    let out = run(&["--no-such-flag"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage: bench-compare"));

    let out = run(&["--threshold", "lots"]);
    assert_eq!(out.status.code(), Some(2));

    let f = fixture(&[latency("M-03.a", 1000.0)], &[latency("M-03.a", 1000.0)]);
    let missing = f.current.join("does-not-exist");
    let out =
        run(&["--baseline", f.baseline.to_str().unwrap(), "--current", missing.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn help_exits_zero_and_documents_the_exit_codes() {
    let out = run(&["--help"]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--threshold") && text.contains("0.10"), "{text}");
}

/// The baselines committed for this platform must be readable by the gate, and must pass
/// against themselves: a stored baseline the comparer cannot use protects nothing.
#[test]
fn committed_baselines_for_this_platform_pass_against_themselves() {
    let dir = console_benchmarks::baseline_dir();
    let has_baselines = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .any(|e| Path::new(&e.file_name()).extension().is_some_and(|x| x == "json"))
        })
        .unwrap_or(false);
    if !has_baselines {
        // Not an error: baselines are taken per platform on reference hardware (spec §2.4).
        eprintln!(
            "SKIPPED: no baselines stored for platform {:?} in {}",
            console_benchmarks::platform_dir_name(),
            dir.display()
        );
        return;
    }
    let dir = dir.to_str().unwrap();
    let out = run(&["--baseline", dir, "--current", dir, "--threshold", "0"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("0 failure(s): gate PASSED"), "{text}");
    assert!(!text.contains("note:"), "a baseline differs from itself:\n{text}");
}
