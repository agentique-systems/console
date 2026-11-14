//! The regression gate (spec §2.4: "Regressions beyond 10% against the stored baseline fail
//! CI performance gates and require explicit sign-off"; §14.1 "Performance gates").
//!
//! [`compare`] judges one metric; [`compare_dirs`] judges a directory of results against a
//! directory of baselines and is what the `bench-compare` binary runs in CI.

use std::fmt;
use std::io;
use std::path::Path;

use crate::result::{BenchResult, Direction, MachineConditions, Statistic, read_result};

/// The regression threshold of spec §2.4: 10 %.
pub const DEFAULT_THRESHOLD: f64 = 0.10;

/// What [`compare_with`] tolerates. The default tolerates nothing: every exception to the
/// rules of spec §2.4 ("each platform has its own stored baseline on fixed reference
/// hardware") has to be asked for by name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompareOptions {
    /// Regression threshold as a fraction; [`DEFAULT_THRESHOLD`] is the 10 % of spec §2.4.
    pub threshold: f64,
    /// Compare although the CPU model or the OS build differs from the baseline's
    /// (`--allow-different-machine`). The differences are reported as notes.
    pub allow_different_machine: bool,
    /// Compare against a baseline that was taken on a shared machine
    /// (`--allow-shared-baseline`). The verdict is then indicative only, and says so.
    pub allow_shared_baseline: bool,
}

impl CompareOptions {
    /// The strict rules with the given threshold.
    #[must_use]
    pub const fn strict(threshold: f64) -> CompareOptions {
        CompareOptions { threshold, allow_different_machine: false, allow_shared_baseline: false }
    }
}

impl Default for CompareOptions {
    fn default() -> Self {
        CompareOptions::strict(DEFAULT_THRESHOLD)
    }
}

/// What the directory gate ([`compare_dirs`]) tolerates. The default tolerates nothing.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct GateOptions {
    /// The rules for each pair of results.
    pub compare: CompareOptions,
    /// A baseline without a current result is skipped instead of failing (`--allow-missing`).
    pub allow_missing: bool,
    /// A current result without a baseline is reported instead of failing (`--allow-new`).
    pub allow_new: bool,
}

/// The numbers behind a verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    /// The metric that was compared.
    pub metric: String,
    /// Its unit.
    pub unit: String,
    /// The statistic that was compared.
    pub gate: Statistic,
    /// Which way the metric improves.
    pub direction: Direction,
    /// The baseline's value of the gate statistic.
    pub baseline: f64,
    /// The current run's value of the gate statistic.
    pub current: f64,
    /// How much worse the current run is, as a fraction of the baseline, taking the
    /// direction into account: `0.05` is 5 % worse, `-0.05` is 5 % better.
    pub worse_by: f64,
    /// The threshold that was applied.
    pub threshold: f64,
    /// Differences that do not make the results incomparable but that a reader must know
    /// about: different hardware, OS, compiler, or measurement conditions.
    pub warnings: Vec<String>,
}

/// Why two results cannot be compared at all. In a gate this is a failure, never a pass.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CompareError {
    /// The two results are for different metrics.
    #[error("metric mismatch: baseline is {baseline:?}, current is {current:?}")]
    MetricMismatch {
        /// Metric of the baseline.
        baseline: String,
        /// Metric of the current result.
        current: String,
    },
    /// The two results use different units.
    #[error("unit mismatch for {metric}: baseline is {baseline:?}, current is {current:?}")]
    UnitMismatch {
        /// The metric.
        metric: String,
        /// Unit of the baseline.
        baseline: String,
        /// Unit of the current result.
        current: String,
    },
    /// The two results disagree on which way the metric improves.
    #[error("direction mismatch for {metric}: baseline is {baseline:?}, current is {current:?}")]
    DirectionMismatch {
        /// The metric.
        metric: String,
        /// Direction of the baseline.
        baseline: Direction,
        /// Direction of the current result.
        current: Direction,
    },
    /// The two results gate on different statistics.
    #[error(
        "gate statistic mismatch for {metric}: baseline is {baseline:?}, current is {current:?}"
    )]
    GateMismatch {
        /// The metric.
        metric: String,
        /// Gate statistic of the baseline.
        baseline: Statistic,
        /// Gate statistic of the current result.
        current: Statistic,
    },
    /// The two results were built with different profiles (an unoptimised build measured
    /// against an optimised baseline says nothing about a regression).
    #[error("build profile mismatch for {metric}: baseline is {baseline}, current is {current}")]
    ProfileMismatch {
        /// The metric.
        metric: String,
        /// Profile and optimisation level of the baseline.
        baseline: String,
        /// Profile and optimisation level of the current result.
        current: String,
    },
    /// The two results timed a different number of operations per sample. Batch sizes are
    /// fixed in code, so this means the benchmark changed: store a new baseline.
    #[error(
        "batch mismatch for {metric}: the baseline timed {baseline} operation(s) per sample, \
         the current run {current}; store a new baseline"
    )]
    BatchMismatch {
        /// The metric.
        metric: String,
        /// Batch of the baseline.
        baseline: u64,
        /// Batch of the current result.
        current: u64,
    },
    /// A result claims to have timed zero operations per sample.
    #[error("{side} result for {metric} has a batch of zero")]
    ZeroBatch {
        /// The metric.
        metric: String,
        /// `baseline` or `current`.
        side: &'static str,
    },
    /// The results come from different hardware or a different OS build (spec §2.4: baselines
    /// are per platform, on fixed reference hardware). Tolerated only with
    /// `--allow-different-machine`.
    #[error(
        "different machine for {metric}: {fact} is {baseline:?} in the baseline and \
         {current:?} now (pass --allow-different-machine to compare anyway)"
    )]
    DifferentMachine {
        /// The metric.
        metric: String,
        /// `cpu_model` or `os_build`.
        fact: &'static str,
        /// The baseline's value.
        baseline: String,
        /// The current result's value.
        current: String,
    },
    /// The baseline was taken on a shared machine, so it is indicative only. Tolerated only
    /// with `--allow-shared-baseline`.
    #[error(
        "the baseline for {metric} was taken on a shared machine and cannot gate \
         (pass --allow-shared-baseline for an indicative comparison)"
    )]
    SharedBaseline {
        /// The metric.
        metric: String,
    },
    /// The baseline does not say under which conditions it was taken, so it was not stored
    /// with `bench-compare --save-baseline`. Never tolerated: store it properly.
    #[error(
        "the baseline for {metric} does not state its machine conditions; store it with \
         bench-compare --save-baseline --conditions quiet|shared"
    )]
    UnstatedBaselineConditions {
        /// The metric.
        metric: String,
    },
    /// One side has no samples.
    #[error("{side} result for {metric} has no samples")]
    NoSamples {
        /// The metric.
        metric: String,
        /// `baseline` or `current`.
        side: &'static str,
    },
    /// A gate value is not a finite, non-negative number, or the baseline is zero (a
    /// relative change against zero is undefined).
    #[error("{side} value {value} for {metric} cannot be used in a relative comparison")]
    UnusableValue {
        /// The metric.
        metric: String,
        /// `baseline` or `current`.
        side: &'static str,
        /// The offending value.
        value: f64,
    },
    /// The threshold is not a finite, non-negative fraction.
    #[error("threshold {0} is not a finite, non-negative fraction")]
    InvalidThreshold(f64),
}

/// The outcome of comparing a current result against its baseline.
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub enum Verdict {
    /// The current result is not worse than the baseline by more than the threshold.
    Pass(Comparison),
    /// The current result is worse than the baseline by more than the threshold.
    Regression(Comparison),
    /// The two results cannot be compared; a gate treats this as a failure.
    Incomparable(CompareError),
}

impl Verdict {
    /// True only for [`Verdict::Pass`].
    #[must_use]
    pub fn is_pass(&self) -> bool {
        matches!(self, Verdict::Pass(_))
    }
}

/// `profile` plus optimisation level and debug assertions, as one comparable string.
fn build_profile(r: &BenchResult) -> String {
    format!(
        "{} (opt-level {}, debug assertions {})",
        r.machine.profile,
        r.machine.opt_level,
        if r.machine.debug_assertions { "on" } else { "off" }
    )
}

/// Differences in machine and conditions that a reader of the verdict must know about.
fn collect_warnings(baseline: &BenchResult, current: &BenchResult) -> Vec<String> {
    let mut warnings = Vec::new();
    let (b, c) = (&baseline.machine, &current.machine);
    for (what, base, cur) in [
        ("cpu_model", &b.cpu_model, &c.cpu_model),
        ("os", &b.os, &c.os),
        ("os_build", &b.os_build, &c.os_build),
        ("arch", &b.arch, &c.arch),
        ("rustc", &b.rustc, &c.rustc),
        ("codegen_units", &b.codegen_units, &c.codegen_units),
    ] {
        if base != cur {
            warnings.push(format!("{what} differs: baseline {base:?}, current {cur:?}"));
        }
    }
    if b.logical_cores != c.logical_cores {
        warnings.push(format!(
            "logical_cores differs: baseline {}, current {}",
            b.logical_cores, c.logical_cores
        ));
    }
    if b.ram_bytes != c.ram_bytes {
        warnings
            .push(format!("ram_bytes differs: baseline {}, current {}", b.ram_bytes, c.ram_bytes));
    }
    if b.realtime_av != c.realtime_av {
        warnings.push(format!(
            "realtime_av differs: baseline {:?}, current {:?}",
            b.realtime_av, c.realtime_av
        ));
    }
    let keys: std::collections::BTreeSet<&String> =
        baseline.conditions.keys().chain(current.conditions.keys()).collect();
    for key in keys {
        let (base, cur) = (baseline.conditions.get(key), current.conditions.get(key));
        if base != cur {
            warnings.push(format!("condition {key:?} differs: baseline {base:?}, current {cur:?}"));
        }
    }
    warnings
}

/// Compares `current` against `baseline` under the strict rules (spec §2.4): shorthand for
/// [`compare_with`] and [`CompareOptions::strict`].
pub fn compare(baseline: &BenchResult, current: &BenchResult, threshold: f64) -> Verdict {
    compare_with(baseline, current, &CompareOptions::strict(threshold))
}

/// Compares `current` against `baseline` (spec §2.4).
///
/// The gate statistic and the direction are taken from the results themselves and must
/// agree. `current` is a regression when it is worse than the baseline by **more than**
/// `options.threshold` (a fraction; [`DEFAULT_THRESHOLD`] is 10 %): exactly at the threshold
/// passes. "Worse" is larger for [`Direction::LowerIsBetter`] and smaller for
/// [`Direction::HigherIsBetter`]. An improvement of any size passes.
///
/// The results are [`Verdict::Incomparable`] when
///
/// * metric, unit, direction, gate statistic, build profile, or batch size differ;
/// * the CPU model or the OS build differs, unless `options.allow_different_machine`;
/// * the baseline was taken on a shared machine, unless `options.allow_shared_baseline`,
///   or does not state its conditions at all;
/// * a summary is empty or a gate value is unusable.
pub fn compare_with(
    baseline: &BenchResult,
    current: &BenchResult,
    options: &CompareOptions,
) -> Verdict {
    match try_compare(baseline, current, options) {
        Ok(comparison) if comparison.worse_by > comparison.threshold => {
            Verdict::Regression(comparison)
        }
        Ok(comparison) => Verdict::Pass(comparison),
        Err(e) => Verdict::Incomparable(e),
    }
}

fn try_compare(
    baseline: &BenchResult,
    current: &BenchResult,
    options: &CompareOptions,
) -> Result<Comparison, CompareError> {
    let threshold = options.threshold;
    if !threshold.is_finite() || threshold < 0.0 {
        return Err(CompareError::InvalidThreshold(threshold));
    }
    let metric = baseline.metric.clone();
    if baseline.metric != current.metric {
        return Err(CompareError::MetricMismatch {
            baseline: metric,
            current: current.metric.clone(),
        });
    }
    if baseline.unit != current.unit {
        return Err(CompareError::UnitMismatch {
            metric,
            baseline: baseline.unit.clone(),
            current: current.unit.clone(),
        });
    }
    if baseline.direction != current.direction {
        return Err(CompareError::DirectionMismatch {
            metric,
            baseline: baseline.direction,
            current: current.direction,
        });
    }
    if baseline.gate != current.gate {
        return Err(CompareError::GateMismatch {
            metric,
            baseline: baseline.gate,
            current: current.gate,
        });
    }
    let (base_profile, cur_profile) = (build_profile(baseline), build_profile(current));
    if base_profile != cur_profile {
        return Err(CompareError::ProfileMismatch {
            metric,
            baseline: base_profile,
            current: cur_profile,
        });
    }
    for (side, result) in [("baseline", baseline), ("current", current)] {
        if result.batch == 0 {
            return Err(CompareError::ZeroBatch { metric, side });
        }
    }
    if baseline.batch != current.batch {
        return Err(CompareError::BatchMismatch {
            metric,
            baseline: baseline.batch,
            current: current.batch,
        });
    }
    if !options.allow_different_machine {
        for (fact, base, cur) in [
            ("cpu_model", &baseline.machine.cpu_model, &current.machine.cpu_model),
            ("os_build", &baseline.machine.os_build, &current.machine.os_build),
        ] {
            if base != cur {
                return Err(CompareError::DifferentMachine {
                    metric,
                    fact,
                    baseline: base.clone(),
                    current: cur.clone(),
                });
            }
        }
    }
    let mut warnings = collect_warnings(baseline, current);
    match baseline.machine_conditions {
        None => return Err(CompareError::UnstatedBaselineConditions { metric }),
        Some(MachineConditions::Shared) if !options.allow_shared_baseline => {
            return Err(CompareError::SharedBaseline { metric });
        }
        Some(MachineConditions::Shared) => warnings.insert(
            0,
            "the baseline was taken on a shared machine: this verdict is indicative only"
                .to_owned(),
        ),
        Some(MachineConditions::Quiet) => {}
    }
    for (side, result) in [("baseline", baseline), ("current", current)] {
        if result.summary.count == 0 {
            return Err(CompareError::NoSamples { metric, side });
        }
    }

    let gate = baseline.gate;
    let base = gate.of(&baseline.summary);
    let cur = gate.of(&current.summary);
    if !base.is_finite() || base <= 0.0 {
        return Err(CompareError::UnusableValue { metric, side: "baseline", value: base });
    }
    if !cur.is_finite() || cur < 0.0 {
        return Err(CompareError::UnusableValue { metric, side: "current", value: cur });
    }

    let worse_by = match baseline.direction {
        Direction::LowerIsBetter => (cur - base) / base,
        Direction::HigherIsBetter => (base - cur) / base,
    };
    Ok(Comparison {
        metric,
        unit: baseline.unit.clone(),
        gate,
        direction: baseline.direction,
        baseline: base,
        current: cur,
        worse_by,
        threshold,
        warnings,
    })
}

/// What the gate found for one metric file.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Both files exist and were compared.
    Compared(Verdict),
    /// The baseline has no counterpart in the current results. A failure unless missing
    /// results are allowed: a benchmark that silently stopped running hides regressions.
    MissingCurrent,
    /// A current result without a baseline. A failure unless new metrics are allowed: a
    /// metric that is measured but compared with nothing must not look like a pass.
    NoBaseline,
    /// A file could not be read or parsed. Always a failure.
    Unreadable(String),
}

/// The gate's findings for a pair of directories, one entry per metric file, sorted by name.
#[derive(Debug, Clone, PartialEq)]
pub struct GateReport {
    /// `(file stem, outcome)` for every metric found in either directory.
    pub entries: Vec<(String, Outcome)>,
    /// Whether a baseline without a current result is tolerated.
    pub allow_missing: bool,
    /// Whether a current result without a baseline is tolerated.
    pub allow_new: bool,
}

impl GateReport {
    /// Whether `outcome` fails the gate under this report's settings.
    #[must_use]
    pub fn is_failure(&self, outcome: &Outcome) -> bool {
        match outcome {
            Outcome::Compared(verdict) => !verdict.is_pass(),
            Outcome::MissingCurrent => !self.allow_missing,
            Outcome::NoBaseline => !self.allow_new,
            Outcome::Unreadable(_) => true,
        }
    }

    /// Number of entries that fail the gate.
    #[must_use]
    pub fn failures(&self) -> usize {
        self.entries.iter().filter(|(_, outcome)| self.is_failure(outcome)).count()
    }

    /// True when at least one metric was actually compared and nothing failed. A gate that
    /// compared nothing has not shown anything, so it does not pass.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.failures() == 0
            && self.entries.iter().any(|(_, outcome)| matches!(outcome, Outcome::Compared(_)))
    }
}

impl fmt::Display for GateReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (name, outcome) in &self.entries {
            match outcome {
                Outcome::Compared(Verdict::Pass(c)) => write_comparison(f, "PASS      ", c)?,
                Outcome::Compared(Verdict::Regression(c)) => write_comparison(f, "REGRESSION", c)?,
                Outcome::Compared(Verdict::Incomparable(e)) => {
                    writeln!(f, "INCOMPARABLE {name}: {e}")?;
                }
                Outcome::MissingCurrent => {
                    let label = if self.allow_missing { "SKIPPED   " } else { "MISSING   " };
                    writeln!(f, "{label} {name}: baseline exists but the run produced no result")?;
                }
                Outcome::NoBaseline if self.allow_new => {
                    writeln!(f, "NEW        {name}: no baseline stored (not gated: --allow-new)")?;
                }
                Outcome::NoBaseline => {
                    writeln!(
                        f,
                        "NEW        {name}: no baseline stored; store one, or pass --allow-new"
                    )?;
                }
                Outcome::Unreadable(why) => writeln!(f, "UNREADABLE {name}: {why}")?,
            }
        }
        let compared =
            self.entries.iter().filter(|(_, o)| matches!(o, Outcome::Compared(_))).count();
        write!(
            f,
            "{} metric(s) compared, {} failure(s): {}",
            compared,
            self.failures(),
            if self.passed() { "gate PASSED" } else { "gate FAILED" }
        )
    }
}

fn write_comparison(f: &mut fmt::Formatter<'_>, label: &str, c: &Comparison) -> fmt::Result {
    let change = c.worse_by * 100.0;
    let (amount, word) = if change >= 0.0 { (change, "worse") } else { (-change, "better") };
    writeln!(
        f,
        "{label} {}: {:?} {} -> {} {} ({amount:.2} % {word}, limit {:.2} % worse, {})",
        c.metric,
        c.gate,
        c.baseline,
        c.current,
        c.unit,
        c.threshold * 100.0,
        match c.direction {
            Direction::LowerIsBetter => "lower is better",
            Direction::HigherIsBetter => "higher is better",
        }
    )?;
    for warning in &c.warnings {
        writeln!(f, "           note: {warning}")?;
    }
    Ok(())
}

/// The `*.json` file stems in `dir`, sorted.
fn metric_files(dir: &Path) -> io::Result<Vec<String>> {
    let mut stems = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && path.is_file()
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            stems.push(stem.to_owned());
        }
    }
    stems.sort();
    Ok(stems)
}

/// Compares every result in `current_dir` with the baseline of the same file name in
/// `baseline_dir` (spec §2.4, §14.1 "Performance gates").
///
/// Fails with an I/O error only when a directory cannot be listed; problems with single
/// files become [`Outcome::Unreadable`] entries so that one bad file does not hide the
/// verdicts for the others.
pub fn compare_dirs(
    baseline_dir: &Path,
    current_dir: &Path,
    options: &GateOptions,
) -> io::Result<GateReport> {
    let baselines = metric_files(baseline_dir)?;
    let currents = metric_files(current_dir)?;
    let mut names: Vec<&String> = baselines.iter().chain(currents.iter()).collect();
    names.sort();
    names.dedup();

    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let has_baseline = baselines.binary_search(name).is_ok();
        let has_current = currents.binary_search(name).is_ok();
        let outcome = match (has_baseline, has_current) {
            (true, false) => Outcome::MissingCurrent,
            (false, _) => Outcome::NoBaseline,
            (true, true) => {
                let file = format!("{name}.json");
                match (
                    read_result(&baseline_dir.join(&file)),
                    read_result(&current_dir.join(&file)),
                ) {
                    (Ok(baseline), Ok(current)) => {
                        Outcome::Compared(compare_with(&baseline, &current, &options.compare))
                    }
                    (Err(e), _) => Outcome::Unreadable(format!("baseline: {e}")),
                    (_, Err(e)) => Outcome::Unreadable(format!("current: {e}")),
                }
            }
        };
        entries.push((name.clone(), outcome));
    }
    Ok(GateReport { entries, allow_missing: options.allow_missing, allow_new: options.allow_new })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::latency::Summary;
    use crate::result::testing::latency_result;
    use crate::result::write_result;

    const METRIC: &str = "M-03.codec.decode.24rows";

    /// A higher-is-better throughput result whose p50 (the gate) is `p50`.
    fn throughput_result(metric: &str, p50: f64) -> BenchResult {
        let mut r = latency_result(metric, 1.0);
        r.unit = "MB/s".into();
        r.direction = Direction::HigherIsBetter;
        r.gate = Statistic::P50;
        r.summary = Summary {
            count: 100,
            min: p50 * 0.5,
            p50,
            p95: p50 * 1.2,
            p99: p50 * 1.3,
            max: p50 * 1.4,
            mean: p50,
        };
        r
    }

    /// Gate options with the default threshold.
    fn gate(allow_missing: bool, allow_new: bool) -> GateOptions {
        GateOptions { compare: CompareOptions::default(), allow_missing, allow_new }
    }

    fn comparison(v: &Verdict) -> &Comparison {
        match v {
            Verdict::Pass(c) | Verdict::Regression(c) => c,
            Verdict::Incomparable(e) => panic!("incomparable: {e}"),
        }
    }

    #[test]
    fn default_threshold_is_the_ten_percent_of_spec_2_4() {
        assert_eq!(DEFAULT_THRESHOLD, 0.10);
    }

    #[test]
    fn equal_results_pass() {
        let v = compare(&latency_result(METRIC, 1000.0), &latency_result(METRIC, 1000.0), 0.10);
        assert!(v.is_pass(), "{v:?}");
        let c = comparison(&v);
        assert_eq!((c.baseline, c.current, c.worse_by), (1000.0, 1000.0, 0.0));
        assert_eq!((c.gate, c.direction), (Statistic::P95, Direction::LowerIsBetter));
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn lower_is_better_9_9_percent_worse_passes() {
        let v = compare(&latency_result(METRIC, 1000.0), &latency_result(METRIC, 1099.0), 0.10);
        assert!(matches!(v, Verdict::Pass(_)), "{v:?}");
        assert!((comparison(&v).worse_by - 0.099).abs() < 1e-12);
    }

    #[test]
    fn lower_is_better_10_1_percent_worse_is_a_regression() {
        let v = compare(&latency_result(METRIC, 1000.0), &latency_result(METRIC, 1101.0), 0.10);
        assert!(matches!(v, Verdict::Regression(_)), "{v:?}");
        assert!(!v.is_pass());
        assert!((comparison(&v).worse_by - 0.101).abs() < 1e-12);
    }

    #[test]
    fn exactly_at_the_threshold_passes() {
        // Spec §2.4: regressions *beyond* 10 % fail.
        let v = compare(&latency_result(METRIC, 1000.0), &latency_result(METRIC, 1100.0), 0.10);
        assert!(matches!(v, Verdict::Pass(_)), "{v:?}");
        let v = compare(
            &throughput_result("M-06.x", 1000.0),
            &throughput_result("M-06.x", 900.0),
            0.10,
        );
        assert!(matches!(v, Verdict::Pass(_)), "{v:?}");
    }

    #[test]
    fn lower_is_better_improvement_passes() {
        let v = compare(&latency_result(METRIC, 1000.0), &latency_result(METRIC, 400.0), 0.10);
        assert!(matches!(v, Verdict::Pass(_)), "{v:?}");
        assert!((comparison(&v).worse_by + 0.6).abs() < 1e-12);
    }

    #[test]
    fn higher_is_better_inverts_the_direction() {
        let base = throughput_result("M-06.flood", 500.0);
        // Equal.
        assert!(compare(&base, &throughput_result("M-06.flood", 500.0), 0.10).is_pass());
        // 9.9 % lower throughput: pass.
        let v = compare(&base, &throughput_result("M-06.flood", 450.5), 0.10);
        assert!(matches!(v, Verdict::Pass(_)), "{v:?}");
        // 10.1 % lower throughput: regression.
        let v = compare(&base, &throughput_result("M-06.flood", 449.5), 0.10);
        assert!(matches!(v, Verdict::Regression(_)), "{v:?}");
        assert_eq!(comparison(&v).direction, Direction::HigherIsBetter);
        assert_eq!(comparison(&v).gate, Statistic::P50);
        // Much higher throughput would be a "regression" for a latency; here it is better.
        let v = compare(&base, &throughput_result("M-06.flood", 5000.0), 0.10);
        assert!(matches!(v, Verdict::Pass(_)), "{v:?}");
        assert!(comparison(&v).worse_by < 0.0);
    }

    #[test]
    fn the_gate_statistic_decides_not_the_other_statistics() {
        let base = latency_result(METRIC, 1000.0);
        // p95 unchanged, everything else far worse: the gate is p95, so this passes.
        let mut current = base.clone();
        current.summary.max *= 50.0;
        current.summary.mean *= 3.0;
        current.summary.p99 *= 3.0;
        assert!(compare(&base, &current, 0.10).is_pass());
        // Only p95 worse: regression.
        let mut current = base.clone();
        current.summary.p95 = 1200.0;
        assert!(matches!(compare(&base, &current, 0.10), Verdict::Regression(_)));
    }

    #[test]
    fn the_threshold_is_a_parameter() {
        let base = latency_result(METRIC, 1000.0);
        let current = latency_result(METRIC, 1040.0);
        assert!(matches!(compare(&base, &current, 0.03), Verdict::Regression(_)));
        assert!(matches!(compare(&base, &current, 0.05), Verdict::Pass(_)));
        assert!(matches!(compare(&base, &base, 0.0), Verdict::Pass(_)));
        for bad in [-0.1, f64::NAN, f64::INFINITY] {
            assert!(matches!(
                compare(&base, &current, bad),
                Verdict::Incomparable(CompareError::InvalidThreshold(_))
            ));
        }
    }

    #[test]
    fn mismatched_metric_is_an_error() {
        let v = compare(&latency_result("M-03.a", 1000.0), &latency_result("M-03.b", 1000.0), 0.10);
        assert_eq!(
            v,
            Verdict::Incomparable(CompareError::MetricMismatch {
                baseline: "M-03.a".into(),
                current: "M-03.b".into()
            })
        );
        assert!(!v.is_pass());
    }

    #[test]
    fn mismatched_unit_is_an_error() {
        let mut current = latency_result(METRIC, 1.0);
        current.unit = "us/msg".into();
        // 1 us would be "1000 times better" than 1000 ns if units were ignored.
        let v = compare(&latency_result(METRIC, 1000.0), &current, 0.10);
        assert!(matches!(v, Verdict::Incomparable(CompareError::UnitMismatch { .. })), "{v:?}");
    }

    #[test]
    fn mismatched_direction_gate_or_profile_is_an_error() {
        let base = latency_result(METRIC, 1000.0);

        let mut current = base.clone();
        current.direction = Direction::HigherIsBetter;
        assert!(matches!(
            compare(&base, &current, 0.10),
            Verdict::Incomparable(CompareError::DirectionMismatch { .. })
        ));

        let mut current = base.clone();
        current.gate = Statistic::P50;
        assert!(matches!(
            compare(&base, &current, 0.10),
            Verdict::Incomparable(CompareError::GateMismatch { .. })
        ));

        // A debug build compared against an optimised baseline (in either order).
        let mut debug = base.clone();
        debug.machine.profile = "debug".into();
        debug.machine.opt_level = "0".into();
        debug.machine.debug_assertions = true;
        assert!(matches!(
            compare(&base, &debug, 0.10),
            Verdict::Incomparable(CompareError::ProfileMismatch { .. })
        ));
        assert!(matches!(
            compare(&debug, &base, 0.10),
            Verdict::Incomparable(CompareError::ProfileMismatch { .. })
        ));
    }

    #[test]
    fn empty_or_unusable_values_are_errors_not_passes() {
        let base = latency_result(METRIC, 1000.0);

        let mut empty = base.clone();
        empty.summary = Summary::EMPTY;
        assert_eq!(
            compare(&base, &empty, 0.10),
            Verdict::Incomparable(CompareError::NoSamples {
                metric: METRIC.into(),
                side: "current"
            })
        );
        assert_eq!(
            compare(&empty, &base, 0.10),
            Verdict::Incomparable(CompareError::NoSamples {
                metric: METRIC.into(),
                side: "baseline"
            })
        );

        // A zero baseline cannot anchor a relative threshold.
        let mut zero = base.clone();
        zero.summary.p95 = 0.0;
        assert!(matches!(
            compare(&zero, &base, 0.10),
            Verdict::Incomparable(CompareError::UnusableValue { side: "baseline", .. })
        ));
        // A current value of zero is a legitimate (if surprising) improvement.
        assert!(compare(&base, &zero, 0.10).is_pass());

        for bad in [f64::NAN, f64::INFINITY, -1.0] {
            let mut broken = base.clone();
            broken.summary.p95 = bad;
            assert!(matches!(
                compare(&base, &broken, 0.10),
                Verdict::Incomparable(CompareError::UnusableValue { side: "current", .. })
            ));
            assert!(matches!(
                compare(&broken, &base, 0.10),
                Verdict::Incomparable(CompareError::UnusableValue { side: "baseline", .. })
            ));
        }
    }

    #[test]
    fn different_hardware_and_conditions_are_reported_as_warnings_when_allowed() {
        let base = latency_result(METRIC, 1000.0);
        let mut current = base.clone();
        current.machine.cpu_model = "Other CPU".into();
        current.machine.logical_cores = 4;
        current.machine.realtime_av = Some(false);
        current.machine.codegen_units = "99".into();
        current.conditions.insert("iterations".into(), "5".into());
        current.conditions.insert("extra".into(), "yes".into());
        let lenient = CompareOptions { allow_different_machine: true, ..CompareOptions::default() };
        let v = compare_with(&base, &current, &lenient);
        assert!(v.is_pass(), "{v:?}");
        let warnings = comparison(&v).warnings.join("\n");
        for needle in [
            "cpu_model",
            "logical_cores",
            "realtime_av",
            "codegen_units",
            "\"iterations\"",
            "\"extra\"",
        ] {
            assert!(warnings.contains(needle), "missing {needle} in:\n{warnings}");
        }
        assert_eq!(comparison(&v).warnings.len(), 6, "{warnings}");
    }

    #[test]
    fn another_cpu_model_or_os_build_is_incomparable_unless_allowed() {
        let base = latency_result(METRIC, 1000.0);
        let lenient = CompareOptions { allow_different_machine: true, ..CompareOptions::default() };

        let mut other_cpu = base.clone();
        other_cpu.machine.cpu_model = "Other CPU".into();
        assert_eq!(
            compare(&base, &other_cpu, 0.10),
            Verdict::Incomparable(CompareError::DifferentMachine {
                metric: METRIC.into(),
                fact: "cpu_model",
                baseline: "Test CPU".into(),
                current: "Other CPU".into(),
            })
        );
        assert!(compare_with(&base, &other_cpu, &lenient).is_pass());

        // A patched OS (Windows revision, Linux kernel release) is another OS build: the
        // cost of system calls, which the IPC metrics consist of, changes with it.
        let mut other_os = base.clone();
        other_os.machine.os_build = "1.2.4".into();
        let v = compare(&base, &other_os, 0.10);
        assert!(
            matches!(
                v,
                Verdict::Incomparable(CompareError::DifferentMachine { fact: "os_build", .. })
            ),
            "{v:?}"
        );
        assert!(compare_with(&base, &other_os, &lenient).is_pass());

        // The exception does not hide a regression.
        let mut slower = other_cpu.clone();
        slower.summary.p95 = 2000.0;
        assert!(matches!(compare_with(&base, &slower, &lenient), Verdict::Regression(_)));

        // Facts that do not identify the machine stay notes under the strict rules.
        let mut other_ram = base.clone();
        other_ram.machine.ram_bytes /= 2;
        let v = compare(&base, &other_ram, 0.10);
        assert!(v.is_pass(), "{v:?}");
        assert_eq!(comparison(&v).warnings.len(), 1);
    }

    #[test]
    fn a_shared_baseline_is_incomparable_unless_allowed_and_then_says_so() {
        let current = latency_result(METRIC, 1000.0);
        let mut shared = current.clone();
        shared.machine_conditions = Some(MachineConditions::Shared);
        assert_eq!(
            compare(&shared, &current, 0.10),
            Verdict::Incomparable(CompareError::SharedBaseline { metric: METRIC.into() })
        );

        let lenient = CompareOptions { allow_shared_baseline: true, ..CompareOptions::default() };
        let v = compare_with(&shared, &current, &lenient);
        assert!(v.is_pass(), "{v:?}");
        assert!(comparison(&v).warnings[0].contains("indicative only"), "{v:?}");
        // The exception does not hide a regression.
        let mut slower = current.clone();
        slower.summary.p95 = 1200.0;
        assert!(matches!(compare_with(&shared, &slower, &lenient), Verdict::Regression(_)));

        // Only the baseline's conditions decide: an ordinary run states none.
        let mut ordinary = current.clone();
        ordinary.machine_conditions = None;
        assert!(compare(&current, &ordinary, 0.10).is_pass());
        let mut shared_run = current.clone();
        shared_run.machine_conditions = Some(MachineConditions::Shared);
        assert!(compare(&current, &shared_run, 0.10).is_pass());
    }

    #[test]
    fn a_baseline_without_stated_conditions_is_never_comparable() {
        let current = latency_result(METRIC, 1000.0);
        let mut unstated = current.clone();
        unstated.machine_conditions = None;
        let everything = CompareOptions {
            threshold: 0.10,
            allow_different_machine: true,
            allow_shared_baseline: true,
        };
        for options in [CompareOptions::default(), everything] {
            assert_eq!(
                compare_with(&unstated, &current, &options),
                Verdict::Incomparable(CompareError::UnstatedBaselineConditions {
                    metric: METRIC.into()
                })
            );
        }
    }

    #[test]
    fn a_different_batch_is_incomparable_whatever_is_allowed() {
        let base = latency_result(METRIC, 1000.0);
        let mut current = base.clone();
        current.batch = 64;
        let everything = CompareOptions {
            threshold: 0.10,
            allow_different_machine: true,
            allow_shared_baseline: true,
        };
        for options in [CompareOptions::default(), everything] {
            assert_eq!(
                compare_with(&base, &current, &options),
                Verdict::Incomparable(CompareError::BatchMismatch {
                    metric: METRIC.into(),
                    baseline: 1,
                    current: 64
                })
            );
            assert!(compare_with(&current, &current, &options).is_pass());
        }

        let mut zero = base.clone();
        zero.batch = 0;
        assert_eq!(
            compare(&base, &zero, 0.10),
            Verdict::Incomparable(CompareError::ZeroBatch {
                metric: METRIC.into(),
                side: "current"
            })
        );
        assert!(matches!(
            compare(&zero, &zero, 0.10),
            Verdict::Incomparable(CompareError::ZeroBatch { side: "baseline", .. })
        ));
    }

    proptest! {
        /// The verdict is exactly the threshold rule, for both directions.
        #[test]
        fn verdict_follows_the_threshold_rule(
            base in 1u32..1_000_000,
            cur in 0u32..2_000_000,
            threshold_permille in 0u32..500,
            higher_is_better in any::<bool>(),
        ) {
            let (base, cur) = (f64::from(base), f64::from(cur));
            let threshold = f64::from(threshold_permille) / 1000.0;
            let (b, c) = if higher_is_better {
                (throughput_result("m", base), throughput_result("m", cur))
            } else {
                (latency_result("m", base), latency_result("m", cur))
            };
            let verdict = compare(&b, &c, threshold);
            let worse_by = if higher_is_better { (base - cur) / base } else { (cur - base) / base };
            prop_assert_eq!(comparison(&verdict).worse_by, worse_by);
            prop_assert_eq!(matches!(verdict, Verdict::Regression(_)), worse_by > threshold);
            // Getting better never fails; a result always passes against itself.
            if worse_by <= 0.0 {
                prop_assert!(verdict.is_pass());
            }
            prop_assert!(compare(&b, &b, threshold).is_pass());
        }
    }

    // ----- compare_dirs ----------------------------------------------------------------

    struct Dirs {
        _root: tempfile::TempDir,
        baseline: std::path::PathBuf,
        current: std::path::PathBuf,
    }

    fn dirs() -> Dirs {
        let root = tempfile::tempdir().unwrap();
        let baseline = root.path().join("baseline");
        let current = root.path().join("current");
        std::fs::create_dir_all(&baseline).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        Dirs { _root: root, baseline, current }
    }

    #[test]
    fn gate_passes_when_every_metric_is_within_the_threshold() {
        let d = dirs();
        write_result(&d.baseline, &latency_result("M-03.a", 1000.0)).unwrap();
        write_result(&d.baseline, &throughput_result("M-06.b", 500.0)).unwrap();
        write_result(&d.current, &latency_result("M-03.a", 1050.0)).unwrap();
        write_result(&d.current, &throughput_result("M-06.b", 480.0)).unwrap();
        let report = compare_dirs(&d.baseline, &d.current, &gate(false, false)).unwrap();
        assert!(report.passed(), "{report}");
        assert_eq!(report.failures(), 0);
        assert_eq!(report.entries.len(), 2);
        assert!(report.to_string().ends_with("2 metric(s) compared, 0 failure(s): gate PASSED"));
    }

    #[test]
    fn one_regression_fails_the_gate_and_the_others_are_still_reported() {
        let d = dirs();
        write_result(&d.baseline, &latency_result("M-03.a", 1000.0)).unwrap();
        write_result(&d.baseline, &latency_result("M-03.b", 1000.0)).unwrap();
        write_result(&d.current, &latency_result("M-03.a", 1000.0)).unwrap();
        write_result(&d.current, &latency_result("M-03.b", 1500.0)).unwrap();
        let report = compare_dirs(&d.baseline, &d.current, &gate(false, false)).unwrap();
        assert!(!report.passed());
        assert_eq!(report.failures(), 1);
        let text = report.to_string();
        assert!(text.contains("PASS       M-03.a"), "{text}");
        assert!(text.contains("REGRESSION M-03.b"), "{text}");
        assert!(text.contains("50.00 % worse"), "{text}");
        assert!(text.ends_with("gate FAILED"), "{text}");
    }

    #[test]
    fn a_baseline_without_a_current_result_fails_unless_allowed() {
        let d = dirs();
        write_result(&d.baseline, &latency_result("M-03.a", 1000.0)).unwrap();
        write_result(&d.baseline, &latency_result("M-03.gone", 1000.0)).unwrap();
        write_result(&d.current, &latency_result("M-03.a", 1000.0)).unwrap();

        let strict = compare_dirs(&d.baseline, &d.current, &gate(false, false)).unwrap();
        assert!(!strict.passed());
        assert_eq!(strict.failures(), 1);
        assert!(strict.to_string().contains("MISSING    M-03.gone"), "{strict}");

        let lenient = compare_dirs(&d.baseline, &d.current, &gate(true, false)).unwrap();
        assert!(lenient.passed(), "{lenient}");
        assert!(lenient.to_string().contains("SKIPPED    M-03.gone"), "{lenient}");
    }

    #[test]
    fn a_new_metric_without_a_baseline_fails_unless_allowed() {
        let d = dirs();
        write_result(&d.baseline, &latency_result("M-03.a", 1000.0)).unwrap();
        write_result(&d.current, &latency_result("M-03.a", 1000.0)).unwrap();
        write_result(&d.current, &latency_result("M-03.new", 9e9)).unwrap();

        let strict = compare_dirs(&d.baseline, &d.current, &gate(false, false)).unwrap();
        assert!(!strict.passed(), "{strict}");
        assert_eq!(strict.failures(), 1);
        let text = strict.to_string();
        assert!(text.contains("NEW        M-03.new: no baseline stored; store one"), "{text}");
        assert!(text.ends_with("1 metric(s) compared, 1 failure(s): gate FAILED"), "{text}");

        // Allowing a missing result does not allow a new one.
        assert!(!compare_dirs(&d.baseline, &d.current, &gate(true, false)).unwrap().passed());

        let lenient = compare_dirs(&d.baseline, &d.current, &gate(false, true)).unwrap();
        assert!(lenient.passed(), "{lenient}");
        assert!(lenient.to_string().contains("NEW        M-03.new: no baseline stored (not gated"));
    }

    #[test]
    fn the_directory_gate_applies_the_machine_and_shared_baseline_rules() {
        let d = dirs();
        let mut shared = latency_result("M-03.a", 1000.0);
        shared.machine_conditions = Some(MachineConditions::Shared);
        write_result(&d.baseline, &shared).unwrap();
        let mut current = latency_result("M-03.a", 1000.0);
        current.machine_conditions = None;
        current.machine.cpu_model = "Other CPU".into();
        write_result(&d.current, &current).unwrap();

        let mut options = gate(false, false);
        let report = compare_dirs(&d.baseline, &d.current, &options).unwrap();
        assert!(!report.passed());
        assert!(report.to_string().contains("INCOMPARABLE M-03.a: different machine"), "{report}");

        options.compare.allow_different_machine = true;
        let report = compare_dirs(&d.baseline, &d.current, &options).unwrap();
        assert!(!report.passed());
        assert!(report.to_string().contains("taken on a shared machine"), "{report}");

        options.compare.allow_shared_baseline = true;
        let report = compare_dirs(&d.baseline, &d.current, &options).unwrap();
        assert!(report.passed(), "{report}");
        assert!(report.to_string().contains("note: the baseline was taken on a shared"));
    }

    #[test]
    fn a_gate_that_compared_nothing_does_not_pass() {
        let d = dirs();
        let report = compare_dirs(&d.baseline, &d.current, &gate(true, true)).unwrap();
        assert!(!report.passed());
        assert_eq!(report.failures(), 0);

        // Only new metrics, or only skipped ones: still nothing was verified.
        write_result(&d.current, &latency_result("M-03.new", 1.0)).unwrap();
        let report = compare_dirs(&d.baseline, &d.current, &gate(true, true)).unwrap();
        assert_eq!(report.failures(), 0);
        assert!(!report.passed());
    }

    #[test]
    fn unreadable_and_mismatched_files_fail_the_gate() {
        let d = dirs();
        write_result(&d.baseline, &latency_result("M-03.a", 1000.0)).unwrap();
        std::fs::write(d.current.join("M-03.a.json"), "{").unwrap();
        // File names agree, but the current file is for another metric.
        write_result(&d.baseline, &latency_result("M-03.b", 1000.0)).unwrap();
        let mut wrong = latency_result("M-03.b", 1000.0);
        wrong.unit = "ms".into();
        write_result(&d.current, &wrong).unwrap();
        // Not a result file at all: ignored.
        std::fs::write(d.current.join("notes.txt"), "hello").unwrap();

        let report = compare_dirs(&d.baseline, &d.current, &gate(true, false)).unwrap();
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.failures(), 2);
        assert!(!report.passed());
        let text = report.to_string();
        assert!(text.contains("UNREADABLE M-03.a: current:"), "{text}");
        assert!(text.contains("INCOMPARABLE M-03.b: unit mismatch"), "{text}");
    }

    #[test]
    fn a_missing_directory_is_an_io_error() {
        let d = dirs();
        let missing = d.baseline.join("nope");
        assert!(compare_dirs(&missing, &d.current, &gate(false, false)).is_err());
        assert!(compare_dirs(&d.baseline, &missing, &gate(false, false)).is_err());
    }
}
