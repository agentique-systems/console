//! The result and baseline file format (spec §1.5).
//!
//! One metric is one JSON file, `<metric>.json`. Stored baselines live in
//! `benchmarks/baselines/<platform>/` ("each platform has its own stored baseline"); the
//! results of an ordinary run go to a directory outside the repository.
//!
//! The JSON is pretty-printed with a fixed key order — struct fields in declaration order,
//! `conditions` sorted by key — and ends with a newline, so a baseline update shows up in
//! review as a small diff of the numbers that changed.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::latency::Summary;
use crate::machine::MachineInfo;

/// Version of the result file format. Bumped on an incompatible change; a file with another
/// version is rejected instead of being misread.
///
/// Version 2 (WP M0-12) added the required `batch` and `machine_conditions` keys. The
/// optional `run_id` key was added later without a new version: a file without it reads as
/// a result that belongs to no run, which the gate refuses as a current result.
pub const SCHEMA_VERSION: u32 = 2;

/// Environment variable that overrides [`default_results_dir`].
pub const RESULTS_DIR_ENV: &str = "CONSOLE_BENCH_OUT";

/// Which way a metric improves. Explicit in every result so that the comparer never has to
/// guess from the unit (spec §1.5 has both kinds: latencies, and the M-06 throughput).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Smaller values are better (latency, frame time, memory).
    LowerIsBetter,
    /// Larger values are better (throughput).
    HigherIsBetter,
}

/// Which statistic of the [`Summary`] the regression gate compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Statistic {
    /// Smallest sample.
    Min,
    /// Median.
    P50,
    /// 95th percentile: the statistic the spec §1.5 latency targets are written in.
    P95,
    /// 99th percentile.
    P99,
    /// Largest sample.
    Max,
    /// Arithmetic mean.
    Mean,
}

impl Statistic {
    /// The value of this statistic in `summary`.
    #[must_use]
    pub fn of(self, summary: &Summary) -> f64 {
        match self {
            Statistic::Min => summary.min,
            Statistic::P50 => summary.p50,
            Statistic::P95 => summary.p95,
            Statistic::P99 => summary.p99,
            Statistic::Max => summary.max,
            Statistic::Mean => summary.mean,
        }
    }
}

/// How busy the machine was while a baseline was measured (spec §1.5: baselines are taken "on
/// fixed reference hardware"). Stated by the person who stores the baseline
/// (`bench-compare --save-baseline --conditions quiet|shared`) and kept in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineConditions {
    /// Nothing else of note was running: the numbers can gate.
    Quiet,
    /// Other work shared the machine (builds, a desktop session in use): the numbers are
    /// indicative only, and the gate refuses them unless `--allow-shared-baseline` is given.
    Shared,
}

impl MachineConditions {
    /// The word used on the command line and in result files.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            MachineConditions::Quiet => "quiet",
            MachineConditions::Shared => "shared",
        }
    }
}

impl std::str::FromStr for MachineConditions {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "quiet" => Ok(MachineConditions::Quiet),
            "shared" => Ok(MachineConditions::Shared),
            other => Err(format!("{other:?} is not one of: quiet, shared")),
        }
    }
}

/// One measured metric with everything spec §1.5 requires next to the number: unit,
/// conditions and dataset, hardware, OS, and build profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchResult {
    /// File format version; see [`SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Metric name, e.g. `M-04.codec.decode.screen50`. Also the file name, so it is limited to
    /// ASCII letters, digits, `.`, `_`, and `-`, and must not start with `.`.
    pub metric: String,
    /// Unit of every value in `summary` and `repeats`, e.g. `ns/msg` or `MB/s`.
    pub unit: String,
    /// Which way the metric improves.
    pub direction: Direction,
    /// The statistic the regression gate compares.
    pub gate: Statistic,
    /// Operations timed per sample; never zero. Fixed in code for every metric and never
    /// calibrated at run time: samples of another batch size have a different distribution,
    /// so two results with different batches are not comparable.
    pub batch: u64,
    /// The run the gate compares. With repeats this is one of them, chosen by the harness
    /// (the choice is stated in `conditions`).
    pub summary: Summary,
    /// Every repeat of the run in execution order, so a reader can judge run-to-run noise
    /// against the regression threshold. Empty when the run was not repeated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repeats: Vec<Summary>,
    /// Measurement conditions and dataset: iteration counts, batch size, message size, what
    /// is and is not included, whether the machine was shared.
    pub conditions: BTreeMap<String, String>,
    /// How busy the machine was. `null` in the result of an ordinary run; always set in a
    /// stored baseline (see [`MachineConditions`]).
    pub machine_conditions: Option<MachineConditions>,
    /// The run that wrote this result: one invocation of a bench target, or several that
    /// were given the same `--run-id`. Empty in files written before run IDs existed (the
    /// key is then absent). The gate accepts a set of current results only when all of them
    /// carry the same, non-empty run ID, so a file left over from an earlier run cannot
    /// stand in for a benchmark that stopped running.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_id: String,
    /// The machine and build that produced the numbers.
    pub machine: MachineInfo,
}

/// A run ID that no other invocation has: seconds since the Unix epoch and the process ID.
#[must_use]
pub fn default_run_id() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    format!("{seconds}-{}", std::process::id())
}

/// Whether `run_id` can be given with `--run-id`: 1–64 ASCII letters, digits, `.`, `_`, `-`.
#[must_use]
pub fn is_valid_run_id(run_id: &str) -> bool {
    (1..=64).contains(&run_id.len())
        && run_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl BenchResult {
    /// Builds the result of a repeated measurement: `summary` is the repeat whose `gate`
    /// statistic is the median of all repeats ([`median_by`]), and that choice is recorded
    /// in the conditions (spec §1.5).
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn from_repeats(
        metric: impl Into<String>,
        unit: &str,
        direction: Direction,
        gate: Statistic,
        batch: u64,
        repeats: Vec<Summary>,
        mut conditions: BTreeMap<String, String>,
        machine: &MachineInfo,
    ) -> BenchResult {
        conditions.insert(
            "selection".to_owned(),
            format!("summary = the repeat with the median {gate:?} (upper median if even)"),
        );
        BenchResult {
            schema_version: SCHEMA_VERSION,
            metric: metric.into(),
            unit: unit.to_owned(),
            direction,
            gate,
            batch,
            summary: median_by(&repeats, gate),
            repeats,
            conditions,
            machine_conditions: None,
            // Stamped when the results are written (`report::write_results`).
            run_id: String::new(),
            machine: machine.clone(),
        }
    }
}

/// The summary whose `gate` statistic is the median of all summaries (the upper median for
/// an even count). An empty slice gives the empty summary.
///
/// On a machine that is not idle, one repeat of unchanged code can differ from the next by
/// more than the 10 % threshold of spec §1.5; the median of three is what the gate compares.
#[must_use]
pub fn median_by(summaries: &[Summary], gate: Statistic) -> Summary {
    let mut sorted: Vec<&Summary> = summaries.iter().collect();
    sorted.sort_by(|a, b| gate.of(a).total_cmp(&gate.of(b)));
    sorted.get(sorted.len() / 2).map_or(Summary::EMPTY, |s| **s)
}

/// The baseline directory name for the running platform, the name `cargo xtask bench --os`
/// uses: `windows`, `linux-arm64`, `linux-x64`, or `macos` (spec §1.5: per-platform
/// baselines).
#[must_use]
pub fn platform_dir_name() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "aarch64") => "linux-arm64",
        ("linux", "x86_64") => "linux-x64",
        (os, _) => os,
    }
}

/// `benchmarks/baselines/<platform>/` in the source tree this crate was built from.
#[must_use]
pub fn baseline_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("baselines").join(platform_dir_name())
}

/// Where the results of an ordinary run go: `$CONSOLE_BENCH_OUT` when set, otherwise
/// `<system temp dir>/console-bench/<platform>/` — outside the repository, so a run never
/// dirties the working tree.
#[must_use]
pub fn default_results_dir() -> PathBuf {
    match std::env::var_os(RESULTS_DIR_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::temp_dir().join("console-bench").join(platform_dir_name()),
    }
}

/// The Cargo target directory of the running bench or test binary (`<target>/<profile>/deps/
/// <binary>`), when the binary sits in one.
fn target_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.ancestors().nth(3)?;
    dir.join("CACHEDIR.TAG").exists().then(|| dir.to_path_buf())
}

/// Where the bench targets of `cargo xtask bench` write their results and the baselines they
/// are asked to save: below `<target>/criterion/`, the directory `remote run` brings back from
/// a builder (`target/remote/<run>/criterion/`). `$CONSOLE_BENCH_OUT` overrides the results
/// directory; without a Cargo target directory it falls back to [`default_results_dir`].
#[must_use]
pub fn suite_results_dir() -> PathBuf {
    match (std::env::var_os(RESULTS_DIR_ENV), target_dir()) {
        (Some(dir), _) if !dir.is_empty() => PathBuf::from(dir),
        (_, Some(target)) => target.join("criterion").join("console-bench"),
        _ => default_results_dir(),
    }
}

/// Where a bench target stores the baselines it was asked to save (see
/// [`suite_results_dir`]); `cargo xtask bench --save-baseline` copies them into
/// `benchmarks/baselines/<platform>/`.
#[must_use]
pub fn suite_baseline_out_dir() -> PathBuf {
    match target_dir() {
        Some(target) => target.join("criterion").join("console-baseline"),
        None => std::env::temp_dir().join("console-baseline").join(platform_dir_name()),
    }
}

/// Whether `metric` is usable as a file name on every platform and cannot leave the
/// directory it is written to.
fn is_valid_metric_name(metric: &str) -> bool {
    !metric.is_empty()
        && !metric.starts_with('.')
        && metric.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The file a metric is stored in inside `dir`.
fn result_path(dir: &Path, metric: &str) -> io::Result<PathBuf> {
    if !is_valid_metric_name(metric) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("metric name {metric:?} is not a valid file name"),
        ));
    }
    Ok(dir.join(format!("{metric}.json")))
}

/// Renders `r` exactly as [`write_result`] stores it.
pub fn to_json(r: &BenchResult) -> io::Result<String> {
    let mut json = serde_json::to_string_pretty(r)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    json.push('\n');
    Ok(json)
}

/// Writes `r` to `<dir>/<metric>.json`, creating `dir` if needed, and returns the path
/// (spec §1.5). The output is deterministic: the same result always produces the same bytes.
pub fn write_result(dir: &Path, r: &BenchResult) -> io::Result<PathBuf> {
    let path = result_path(dir, &r.metric)?;
    let json = to_json(r)?;
    std::fs::create_dir_all(dir)?;
    std::fs::write(&path, json)?;
    Ok(path)
}

/// Reads a result or baseline file written by [`write_result`].
///
/// Fails with [`io::ErrorKind::InvalidData`] when the file is not valid JSON of this format
/// or has a different [`SCHEMA_VERSION`].
pub fn read_result(path: &Path) -> io::Result<BenchResult> {
    let text = std::fs::read_to_string(path)?;
    let result: BenchResult =
        serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if result.schema_version != SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "schema_version {} is not supported (expected {SCHEMA_VERSION})",
                result.schema_version
            ),
        ));
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A change applied to a fixture result in a table-driven test.
    pub(crate) type Change = fn(&mut BenchResult);

    /// A machine record with fixed values, so tests do not depend on the host.
    pub(crate) fn machine() -> MachineInfo {
        MachineInfo {
            os: "Test OS".into(),
            os_build: "1.2.3".into(),
            arch: "x86_64".into(),
            cpu_model: "Test CPU".into(),
            logical_cores: 12,
            ram_bytes: 17_096_318_976,
            rustc: "rustc 1.97.1".into(),
            target: "x86_64-pc-windows-msvc".into(),
            profile: "release".into(),
            opt_level: "3".into(),
            debug_assertions: false,
            git_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            git_dirty: Some(false),
            realtime_av: Some(true),
            display_hz: None,
            process_priority: Some("BelowNormal".into()),
            cpu_load_percent: Some(7),
            codegen_units: "23".into(),
        }
    }

    /// A lower-is-better latency result whose p95 (the gate) is `p95`.
    pub(crate) fn latency_result(metric: &str, p95: f64) -> BenchResult {
        BenchResult {
            schema_version: SCHEMA_VERSION,
            metric: metric.into(),
            unit: "ns/msg".into(),
            direction: Direction::LowerIsBetter,
            gate: Statistic::P95,
            batch: 1,
            summary: Summary {
                count: 1000,
                min: p95 * 0.5,
                p50: p95 * 0.75,
                p95,
                p99: p95 * 1.5,
                max: p95 * 4.0,
                mean: p95 * 0.8,
            },
            repeats: Vec::new(),
            conditions: BTreeMap::from([("iterations".to_owned(), "1000".to_owned())]),
            // A stored baseline always states its conditions; only `quiet` ones can gate.
            machine_conditions: Some(MachineConditions::Quiet),
            run_id: "run-1".to_owned(),
            machine: machine(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{latency_result, machine};
    use super::*;

    fn sample() -> BenchResult {
        let mut r = latency_result("M-04.codec.decode.screen50", 2300.0);
        // An awkward mean: not exactly representable, many digits.
        r.summary.mean = 2_187.123_456_789_012_3;
        r.repeats = vec![r.summary, r.summary.scaled(1.0 / 3.0), r.summary.scaled(1.1)];
        // Inserted out of order on purpose.
        r.conditions = BTreeMap::new();
        for (k, v) in [("rows", "24"), ("dataset", "delta-v1"), ("iterations", "100000")] {
            r.conditions.insert(k.to_owned(), v.to_owned());
        }
        r
    }

    #[test]
    fn write_then_read_round_trips_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let original = sample();
        let path = write_result(dir.path(), &original).unwrap();
        assert_eq!(path, dir.path().join("M-04.codec.decode.screen50.json"));
        assert_eq!(read_result(&path).unwrap(), original);
    }

    #[test]
    fn a_result_without_repeats_round_trips_and_omits_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let original = latency_result("M-03.x", 10.0);
        let path = write_result(dir.path(), &original).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("\"repeats\""));
        assert_eq!(read_result(&path).unwrap(), original);
    }

    #[test]
    fn write_creates_missing_directories_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("windows");
        let first = latency_result("M-03.x", 10.0);
        let path = write_result(&nested, &first).unwrap();
        let second = latency_result("M-03.x", 20.0);
        assert_eq!(write_result(&nested, &second).unwrap(), path);
        assert_eq!(read_result(&path).unwrap(), second);
    }

    #[test]
    fn json_key_order_is_stable_and_diff_friendly() {
        let json = to_json(&sample()).unwrap();

        // Top-level keys in declaration order, machine keys in declaration order.
        let expected_order = [
            "\n  \"schema_version\":",
            "\n  \"metric\":",
            "\n  \"unit\":",
            "\n  \"direction\":",
            "\n  \"gate\":",
            "\n  \"batch\":",
            "\n  \"summary\":",
            "\n    \"count\":",
            "\n    \"min\":",
            "\n    \"p50\":",
            "\n    \"p95\":",
            "\n    \"p99\":",
            "\n    \"max\":",
            "\n    \"mean\":",
            "\n  \"repeats\":",
            "\n  \"conditions\":",
            // BTreeMap: sorted by key whatever the insertion order was.
            "\n    \"dataset\":",
            "\n    \"iterations\":",
            "\n    \"rows\":",
            "\n  \"machine_conditions\":",
            "\n  \"run_id\":",
            "\n  \"machine\":",
            "\n    \"os\":",
            "\n    \"os_build\":",
            "\n    \"arch\":",
            "\n    \"cpu_model\":",
            "\n    \"logical_cores\":",
            "\n    \"ram_bytes\":",
            "\n    \"rustc\":",
            "\n    \"target\":",
            "\n    \"profile\":",
            "\n    \"opt_level\":",
            "\n    \"debug_assertions\":",
            "\n    \"git_commit\":",
            "\n    \"git_dirty\":",
            "\n    \"realtime_av\":",
            "\n    \"display_hz\":",
            "\n    \"process_priority\":",
            "\n    \"cpu_load_percent\":",
            "\n    \"codegen_units\":",
        ];
        let mut cursor = 0;
        for key in expected_order {
            let found = json[cursor..]
                .find(key)
                .unwrap_or_else(|| panic!("key {key:?} missing or out of order in:\n{json}"));
            cursor += found + key.len();
        }

        // One value per line, LF only, trailing newline: line-based diffs stay small.
        assert!(json.ends_with("}\n"));
        assert!(!json.contains('\r'));
        assert!(json.contains("\n  \"metric\": \"M-04.codec.decode.screen50\",\n"));
        assert!(json.contains("\n  \"direction\": \"lower_is_better\",\n"));
        assert!(json.contains("\n  \"gate\": \"p95\",\n"));
        assert!(json.contains("\n  \"batch\": 1,\n"));
        assert!(json.contains("\n  \"machine_conditions\": \"quiet\",\n"));
        assert!(json.contains("\n    \"display_hz\": null,\n"));
    }

    #[test]
    fn serialization_is_deterministic_and_stable_across_a_round_trip() {
        let original = sample();
        let first = to_json(&original).unwrap();
        assert_eq!(first, to_json(&original.clone()).unwrap());
        // Reading a file and writing it back must not change a byte, or every baseline
        // refresh would rewrite unrelated lines.
        let reparsed: BenchResult = serde_json::from_str(&first).unwrap();
        assert_eq!(to_json(&reparsed).unwrap(), first);
    }

    #[test]
    fn metric_names_that_are_not_safe_file_names_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", ".hidden", "..", "../escape", "a/b", "a\\b", "c:evil", "sp ace", "é"] {
            let mut r = latency_result("ok", 1.0);
            r.metric = bad.to_owned();
            let err = write_result(dir.path(), &r).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "metric {bad:?}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(is_valid_metric_name("M-06.flood_ingest.1GB"));
    }

    #[test]
    fn reading_rejects_garbage_missing_files_and_other_schema_versions() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_result(&dir.path().join("absent.json")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let garbage = dir.path().join("garbage.json");
        std::fs::write(&garbage, "{ not json").unwrap();
        assert_eq!(read_result(&garbage).unwrap_err().kind(), io::ErrorKind::InvalidData);

        let mut future = latency_result("M-03.x", 1.0);
        future.schema_version = SCHEMA_VERSION + 1;
        let path = write_result(dir.path(), &future).unwrap();
        let err = read_result(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("schema_version"), "{err}");
    }

    #[test]
    fn a_file_of_the_previous_schema_version_is_rejected_not_misread() {
        // Version 1 had no `batch` and no `machine_conditions`: such a baseline cannot be
        // compared and must be stored again, whichever check notices it first.
        let dir = tempfile::tempdir().unwrap();
        let path = write_result(dir.path(), &latency_result("M-03.x", 1.0)).unwrap();
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.contains("\"schema_version\": 2,"), "{current}");

        let relabelled = current.replace("\"schema_version\": 2,", "\"schema_version\": 1,");
        std::fs::write(&path, relabelled).unwrap();
        let err = read_result(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("schema_version 1 is not supported"), "{err}");

        let without_batch = current.replace("  \"batch\": 1,\n", "");
        assert_ne!(without_batch, current);
        std::fs::write(&path, without_batch).unwrap();
        let err = read_result(&path).unwrap_err();
        assert!(err.to_string().contains("missing field `batch`"), "{err}");
    }

    #[test]
    fn machine_conditions_are_two_exact_words() {
        for (word, conditions) in
            [("quiet", MachineConditions::Quiet), ("shared", MachineConditions::Shared)]
        {
            assert_eq!(word.parse::<MachineConditions>(), Ok(conditions));
            assert_eq!(conditions.as_str(), word);
            assert_eq!(serde_json::to_string(&conditions).unwrap(), format!("\"{word}\""));
        }
        for bad in ["", "Quiet", "SHARED", "busy", "quiet ", "idle"] {
            let err = bad.parse::<MachineConditions>().unwrap_err();
            assert!(err.contains("quiet, shared"), "{err}");
        }
        // An ordinary run states nothing, and the key is still written.
        let mut run = latency_result("M-03.x", 1.0);
        run.machine_conditions = None;
        assert!(to_json(&run).unwrap().contains("\n  \"machine_conditions\": null,\n"));
    }

    #[test]
    fn a_file_without_a_run_id_reads_as_belonging_to_no_run() {
        let dir = tempfile::tempdir().unwrap();
        let stamped = latency_result("M-03.x", 1.0);
        let path = write_result(dir.path(), &stamped).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\n  \"run_id\": \"run-1\",\n"), "{text}");

        // Baselines stored before run IDs existed have no such key and stay readable; an
        // empty ID is not written, so reading and rewriting them changes nothing.
        let without = text.replace("  \"run_id\": \"run-1\",\n", "");
        std::fs::write(&path, &without).unwrap();
        let old = read_result(&path).unwrap();
        assert_eq!(old.run_id, "");
        assert_eq!(to_json(&old).unwrap(), without);
    }

    #[test]
    fn run_ids_are_unique_per_process_and_restricted_to_safe_characters() {
        let id = default_run_id();
        assert!(is_valid_run_id(&id), "{id}");
        assert!(id.ends_with(&format!("-{}", std::process::id())), "{id}");
        for good in ["ci-1234", "2026-11-14_a.b", "x", &"a".repeat(64)] {
            assert!(is_valid_run_id(good), "{good}");
        }
        for bad in ["", "two words", "a/b", "é", &"a".repeat(65)] {
            assert!(!is_valid_run_id(bad), "{bad}");
        }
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

        let result = BenchResult::from_repeats(
            "M-03.x",
            "ns/msg",
            Direction::LowerIsBetter,
            Statistic::P95,
            8,
            runs.to_vec(),
            BTreeMap::new(),
            &machine(),
        );
        assert_eq!(result.summary, runs[2]);
        assert_eq!(result.repeats, runs);
        assert_eq!((result.batch, result.schema_version), (8, SCHEMA_VERSION));
        // A run never states machine conditions; only a stored baseline does. The run ID
        // is stamped when the results are written.
        assert_eq!(result.machine_conditions, None);
        assert_eq!(result.run_id, "");
        assert!(result.conditions["selection"].contains("median P95"), "{:?}", result.conditions);
    }

    #[test]
    fn baseline_and_result_directories_are_per_platform() {
        let platform = platform_dir_name();
        assert!(["windows", "linux-arm64", "linux-x64", "macos"].contains(&platform), "{platform}");
        let baselines = baseline_dir();
        assert!(baselines.ends_with(Path::new("baselines").join(platform)));
        assert!(baselines.starts_with(env!("CARGO_MANIFEST_DIR")));
        // The default results directory is outside the repository.
        if std::env::var_os(RESULTS_DIR_ENV).is_none() {
            let results = default_results_dir();
            assert!(results.ends_with(Path::new("console-bench").join(platform)));
            assert!(!results.starts_with(env!("CARGO_MANIFEST_DIR")));
        }
    }

    #[test]
    fn statistic_selects_the_matching_summary_field() {
        let s = Summary { count: 6, min: 1.0, p50: 2.0, p95: 3.0, p99: 4.0, max: 5.0, mean: 2.5 };
        let picked: Vec<f64> = [
            Statistic::Min,
            Statistic::P50,
            Statistic::P95,
            Statistic::P99,
            Statistic::Max,
            Statistic::Mean,
        ]
        .iter()
        .map(|stat| stat.of(&s))
        .collect();
        assert_eq!(picked, [1.0, 2.0, 3.0, 4.0, 5.0, 2.5]);
    }

    #[test]
    fn machine_fixture_serializes_every_field() {
        // Guards the key-order test above against a field being added without a key check.
        let value = serde_json::to_value(machine()).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 18);
    }
}
