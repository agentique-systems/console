//! The `bench-compare` binary is the CI regression gate (spec §2.4: "Regressions beyond 10%
//! against the stored baseline fail CI performance gates"; §14.1 "Performance gates"). CI
//! only sees its exit code, so these tests run the real binary and check exactly that.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};

use console_benchmarks::{
    BenchResult, Direction, MachineConditions, MachineInfo, SCHEMA_VERSION, Statistic, Summary,
    read_result, write_result,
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
        batch: 1,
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
        // As a stored baseline states it. The gate ignores this field of a current result.
        machine_conditions: Some(MachineConditions::Quiet),
        machine: machine(),
    }
}

/// A result as a benchmark run writes it: no stated machine conditions.
fn run_result(metric: &str, p95_ns: f64) -> BenchResult {
    let mut r = latency(metric, p95_ns);
    r.machine_conditions = None;
    r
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

// ----- WP M0-12: the gate never passes silently ---------------------------------------------

#[test]
fn a_metric_without_a_baseline_exits_one_unless_allow_new() {
    let f = fixture(
        &[latency("M-03.a", 1000.0)],
        &[run_result("M-03.a", 1000.0), run_result("M-03.new", 1000.0)],
    );
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("NEW        M-03.new: no baseline stored; store one"), "{text}");
    assert!(text.contains("PASS       M-03.a"), "{text}");
    assert!(text.contains("1 metric(s) compared, 1 failure(s): gate FAILED"), "{text}");
    // Another exception does not cover it.
    assert_eq!(gate(&f, &["--allow-missing"]).0, Some(1));

    let (code, text) = gate(&f, &["--allow-new"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("NEW        M-03.new: no baseline stored (not gated"), "{text}");

    // New metrics alone verify nothing, allowed or not.
    let f = fixture(&[], &[run_result("M-03.new", 1000.0)]);
    assert_eq!(gate(&f, &["--allow-new"]).0, Some(1));
}

#[test]
fn another_cpu_or_os_build_exits_one_unless_allow_different_machine() {
    for change in
        [(|m: &mut MachineInfo| m.cpu_model = "Other CPU".into()) as fn(&mut MachineInfo), |m| {
            m.os_build = "2".into()
        }]
    {
        let mut current = run_result("M-03.a", 1000.0);
        change(&mut current.machine);
        let f = fixture(&[latency("M-03.a", 1000.0)], &[current]);
        let (code, text) = gate(&f, &[]);
        assert_eq!(code, Some(1), "{text}");
        assert!(text.contains("INCOMPARABLE M-03.a: different machine"), "{text}");
        assert!(text.contains("--allow-different-machine"), "{text}");
        assert_eq!(gate(&f, &["--allow-shared-baseline", "--allow-new"]).0, Some(1));

        let (code, text) = gate(&f, &["--allow-different-machine"]);
        assert_eq!(code, Some(0), "{text}");
        assert!(text.contains("note:") && text.contains("differs"), "{text}");
    }

    // The same machine passes without the flag, and the flag does not hide a regression.
    let f = fixture(&[latency("M-03.a", 1000.0)], &[run_result("M-03.a", 1000.0)]);
    assert_eq!(gate(&f, &[]).0, Some(0));
    let mut slower = run_result("M-03.a", 1200.0);
    slower.machine.cpu_model = "Other CPU".into();
    let f = fixture(&[latency("M-03.a", 1000.0)], &[slower]);
    assert_eq!(gate(&f, &["--allow-different-machine"]).0, Some(1));
}

#[test]
fn a_shared_baseline_exits_one_unless_allow_shared_baseline() {
    let mut shared = latency("M-03.a", 1000.0);
    shared.machine_conditions = Some(MachineConditions::Shared);
    let f = fixture(std::slice::from_ref(&shared), &[run_result("M-03.a", 1000.0)]);
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("INCOMPARABLE M-03.a: the baseline for M-03.a was taken on a shared"),
        "{text}"
    );
    assert_eq!(gate(&f, &["--allow-different-machine", "--allow-new"]).0, Some(1));

    let (code, text) = gate(&f, &["--allow-shared-baseline"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("indicative only"), "{text}");
    // Indicative, but a regression still fails.
    let f = fixture(&[shared], &[run_result("M-03.a", 1200.0)]);
    assert_eq!(gate(&f, &["--allow-shared-baseline"]).0, Some(1));

    // A baseline that states no conditions was not stored through the tool: never usable.
    let f = fixture(&[run_result("M-03.a", 1000.0)], &[run_result("M-03.a", 1000.0)]);
    let (code, text) = gate(&f, &["--allow-shared-baseline", "--allow-different-machine"]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("does not state its machine conditions"), "{text}");
}

#[test]
fn a_different_batch_exits_one_whatever_is_allowed() {
    let mut rebatched = run_result("M-03.a", 1000.0);
    rebatched.batch = 512;
    let f = fixture(&[latency("M-03.a", 1000.0)], std::slice::from_ref(&rebatched));
    let (code, text) = gate(&f, &[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("INCOMPARABLE M-03.a: batch mismatch"), "{text}");
    let everything = [
        "--allow-new",
        "--allow-missing",
        "--allow-different-machine",
        "--allow-shared-baseline",
        "--threshold",
        "100",
    ];
    assert_eq!(gate(&f, &everything).0, Some(1));

    // The same batch on both sides is comparable.
    let mut baseline = rebatched.clone();
    baseline.machine_conditions = Some(MachineConditions::Quiet);
    let f = fixture(&[baseline], &[rebatched]);
    assert_eq!(gate(&f, &[]).0, Some(0));
}

fn json_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> =
        entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

fn save(f: &Fixture, extra: &[&str]) -> (Option<i32>, String) {
    let mut args = vec!["--save-baseline"];
    args.extend_from_slice(extra);
    gate(f, &args)
}

#[test]
fn save_baseline_stores_a_clean_run_with_its_conditions() {
    let f = fixture(&[], &[run_result("M-03.a", 1000.0), run_result("M-03.b", 2000.0)]);
    let (code, text) = save(&f, &["--conditions", "shared"]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("2 baseline(s) stored, conditions: shared"), "{text}");
    assert_eq!(json_files(&f.baseline), ["M-03.a.json", "M-03.b.json"]);
    let stored = read_result(&f.baseline.join("M-03.a.json")).unwrap();
    assert_eq!(stored.machine_conditions, Some(MachineConditions::Shared));
    assert_eq!(stored.summary, run_result("M-03.a", 1000.0).summary);
    let raw = std::fs::read_to_string(f.baseline.join("M-03.a.json")).unwrap();
    assert!(raw.contains("\n  \"machine_conditions\": \"shared\",\n"), "{raw}");

    // The stored word is enforced by the gate afterwards.
    assert_eq!(gate(&f, &[]).0, Some(1));
    assert_eq!(gate(&f, &["--allow-shared-baseline"]).0, Some(0));

    // The same run stored as `quiet` gates without a flag.
    let (code, text) = save(&f, &["--conditions", "quiet"]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(gate(&f, &[]).0, Some(0));
}

#[test]
fn save_baseline_refuses_a_dirty_tree_and_stores_nothing() {
    let mut dirty = run_result("M-03.dirty", 1000.0);
    dirty.machine.git_dirty = Some(true);
    let f = fixture(&[], &[run_result("M-03.clean", 1000.0), dirty]);
    let (code, text) = save(&f, &["--conditions", "quiet"]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("REFUSED    M-03.dirty: measured on a dirty working tree"), "{text}");
    assert!(text.contains("NOT SAVED  M-03.clean"), "{text}");
    assert!(text.contains("1 result(s) refused: nothing stored"), "{text}");
    assert!(json_files(&f.baseline).is_empty(), "{:?}", json_files(&f.baseline));

    // A tree whose state is unknown is not known to be clean.
    let mut unknown = run_result("M-03.unknown", 1000.0);
    unknown.machine.git_dirty = None;
    let f = fixture(&[], &[unknown]);
    let (code, text) = save(&f, &["--conditions", "quiet"]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("the commit or the state of the working tree is unknown"), "{text}");
    assert!(json_files(&f.baseline).is_empty());

    // An existing baseline is left alone by a refused save.
    let mut dirty = run_result("M-03.a", 5.0);
    dirty.machine.git_dirty = Some(true);
    let f = fixture(&[latency("M-03.a", 1000.0)], &[dirty]);
    assert_eq!(save(&f, &["--conditions", "quiet"]).0, Some(1));
    assert_eq!(read_result(&f.baseline.join("M-03.a.json")).unwrap(), latency("M-03.a", 1000.0));
}

#[test]
fn save_baseline_requires_explicit_conditions() {
    let f = fixture(&[], &[run_result("M-03.a", 1000.0)]);
    let (code, text) = save(&f, &[]);
    assert_eq!(code, Some(2), "{text}");
    assert!(text.contains("--save-baseline requires --conditions quiet|shared"), "{text}");
    for bad in [&["--conditions", "busy"][..], &["--conditions", "quiet", "--allow-new"]] {
        let (code, text) = save(&f, bad);
        assert_eq!(code, Some(2), "{bad:?}: {text}");
    }
    // `--conditions` alone is not a compare run.
    assert_eq!(gate(&f, &["--conditions", "quiet"]).0, Some(2));
    assert!(json_files(&f.baseline).is_empty());

    // An empty run stores nothing and says so with a failure.
    let f = fixture(&[], &[]);
    let (code, text) = save(&f, &["--conditions", "quiet"]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("no result files found: nothing stored"), "{text}");
}

/// The baselines committed for this platform must be readable by the gate, and must pass
/// against themselves: a stored baseline the comparer cannot use protects nothing. Baselines
/// taken on a shared machine pass only with the flag that says so.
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
    let mut shared = 0;
    let mut total = 0;
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|x| x == "json") {
            let baseline = read_result(&path).unwrap();
            // Every committed baseline was stored through `bench-compare --save-baseline`:
            // clean tree, stated conditions, a fixed batch.
            assert_eq!(baseline.machine.git_dirty, Some(false), "{}", path.display());
            assert!(baseline.machine_conditions.is_some(), "{}", path.display());
            assert!(baseline.batch >= 1, "{}", path.display());
            total += 1;
            if baseline.machine_conditions == Some(MachineConditions::Shared) {
                shared += 1;
            }
        }
    }
    let dir = dir.to_str().unwrap();
    let strict = run(&["--baseline", dir, "--current", dir, "--threshold", "0"]);
    let lenient =
        run(&["--baseline", dir, "--current", dir, "--threshold", "0", "--allow-shared-baseline"]);
    let text = String::from_utf8_lossy(&lenient.stdout);
    assert_eq!(lenient.status.code(), Some(0), "{text}");
    assert!(
        text.contains(&format!("{total} metric(s) compared, 0 failure(s): gate PASSED")),
        "{text}"
    );
    // The only note a baseline may get against itself is the shared-machine warning.
    assert_eq!(text.matches("note:").count(), shared, "a baseline differs from itself:\n{text}");
    println!("{total} committed baseline(s), {shared} taken on a shared machine");
    if shared > 0 {
        // Indicative baselines cannot gate by accident.
        let text = String::from_utf8_lossy(&strict.stdout);
        assert_eq!(strict.status.code(), Some(1), "{text}");
        assert!(text.contains("taken on a shared machine and cannot gate"), "{text}");
    } else {
        assert_eq!(strict.status.code(), Some(0));
    }
}
