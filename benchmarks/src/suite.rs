//! The registered benchmarks and the one driver every bench target runs (spec §1.5, §15.1
//! "Performance gates").
//!
//! A bench target (`harness = false`) lists its [`Group`]s and calls [`main`]. Every group
//! declares the metric IDs it produces: a §1.5 metric (`M-05.pwsh`), a component of one
//! (`M-04.codec.encode.key`), or a library fact under a free name (`vt.throughput.plain`).
//! `cargo xtask bench` runs all targets in one `cargo bench` command with the same
//! `--run-id` and `--out`, so the results of one run sit together; each target then
//! judges its own metrics against `benchmarks/baselines/<os>/` with the 10 % rule of
//! [`crate::compare`], or, with `--save-baseline`, stores them as new baselines.
//!
//! A metric whose run-to-run spread on the reference builder is above the threshold is
//! listed in [`NOT_GATED`]: it is measured and compared, and a regression is reported
//! but does not fail the gate (`docs/progress/bench.md` has the spreads).
//!
//! Every measurement is time-boxed by its own fixed counts, and the machine facts of every
//! result are collected before the first measurement so that collecting them is not part of
//! any sample.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::baseline::save_baselines;
use crate::compare::{GATING_CONDITION, GateOptions, INFORMATIONAL, compare_dirs_only};
use crate::latency::{LatencyRecorder, Summary};
use crate::machine::MachineInfo;
use crate::report::{machine_text, result_text, write_results};
use crate::result::{
    BenchResult, Direction, MachineConditions, Statistic, baseline_dir, default_run_id,
    is_valid_run_id, platform_dir_name, suite_baseline_out_dir, suite_results_dir,
};

/// Environment variable that slows one metric down on purpose, as `<metric>=<ns>[,…]`: every
/// timed operation of that metric then takes `<ns>` nanoseconds longer. It exists to prove
/// that the gate fails for the affected metric only (`cargo xtask bench --slow`); it is read
/// by the benchmark code, never by product code.
pub const SLOWDOWN_ENV: &str = "CONSOLE_BENCH_SLOWDOWN";

/// Metrics that are measured and compared but not gated on a platform, with the spread that
/// justifies it: `(platform directory, metric, note)`. The rule: a metric whose gate value
/// varies by 7 % or more (maximum minus minimum over the median) between three runs of an
/// unchanged build on fresh reference builders is not gated, because the 10 % limit would then
/// fail unchanged builds. The table is `docs/progress/bench.md`'s, spread for spread.
pub const NOT_GATED: &[(&str, &str, &str)] = &[
    ("linux-arm64", "M-04.codec.encode.screen50", "spread 11.5 % over 6 runs"),
    ("linux-arm64", "M-04.host.input_to_pty_written", "spread 39 % over 5 runs"),
    ("linux-arm64", "M-04.host.console_share", "spread 7.6 % over 3 runs"),
    ("linux-arm64", "M-04.host.pty_read_to_screen", "spread 10.1 % over 3 runs"),
    ("linux-arm64", "M-04.ipc.ping.async", "spread 14.5 % over 3 runs"),
    ("linux-arm64", "M-04.ipc.ping.blocking", "spread 8.3 % over 3 runs"),
    ("linux-arm64", "M-05.bash", "spread 7.0 % over 3 runs"),
    ("linux-arm64", "M-05.pwsh", "spread 20.6 % over 3 runs"),
    ("linux-arm64", "M-07.ipc.connect", "spread 17.6 % over 3 runs"),
    ("windows", "M-04.codec.decode.lines64k", "spread 9.8 % over 3 runs"),
    ("windows", "M-04.codec.decode.screen50", "spread 8.3 % over 3 runs"),
    ("windows", "M-04.codec.encode.lines64k", "spread 9.6 % over 3 runs"),
    ("windows", "M-04.host.console_share", "spread 20.2 % over 3 runs"),
    ("windows", "M-04.host.input_to_pty_written", "spread 20.6 % over 3 runs"),
    ("windows", "M-04.host.pty_read_to_screen", "spread 12.9 % over 3 runs"),
    ("windows", "M-05.pwsh", "spread 24.8 % over 3 runs"),
    ("windows", "M-07.ipc.connect", "spread 7.4 % over 3 runs"),
    ("windows", "vt.throughput.plain", "spread 19.4 % over 3 runs"),
    ("windows", "vt.throughput.sgr", "spread 12.7 % over 3 runs"),
    ("windows", "vt.throughput.tui", "spread 12.9 % over 3 runs"),
    // The flood (M-08, `tests/flood.rs`): one run per platform so far, spread not measured.
    ("linux-arm64", "M-08.flood.ingest", "spread not measured yet"),
    ("linux-arm64", "M-08.flood.live_cell", "spread not measured yet"),
    ("linux-arm64", "M-08.idle.live_cell", "spread not measured yet"),
    ("linux-arm64", "M-08.stage.pty", "spread not measured yet"),
    ("linux-arm64", "M-08.stage.host", "spread not measured yet"),
    ("linux-arm64", "M-08.stage.store", "spread not measured yet"),
    ("windows", "M-08.flood.ingest", "spread not measured yet"),
    ("windows", "M-08.flood.live_cell", "spread not measured yet"),
    ("windows", "M-08.idle.live_cell", "spread not measured yet"),
    ("windows", "M-08.stage.pty", "spread not measured yet"),
    ("windows", "M-08.stage.host", "spread not measured yet"),
    ("windows", "M-08.stage.store", "spread not measured yet"),
    ("windows", "M-05.e2e.pwsh", "one baseline run: spread not measured yet"),
    ("windows", "M-05.e2e.winps", "one baseline run: spread not measured yet"),
    ("windows", "M-05.e2e.gitbash", "one baseline run: spread not measured yet"),
];

/// How long one bench target may run before it ends itself with a failure.
const TIME_BOX: Duration = Duration::from_secs(20 * 60);

/// Usage text of the bench targets (after `--`).
pub const USAGE: &str = "\
usage: ... --bench <target> -- [--metric <id>]... [--out <dir>] [--run-id <id>]
                               [--save-baseline quiet|shared] [--allow-shared-baseline]

  --metric <id>           measure only this metric, or every metric below this prefix
                          (`M-04` selects M-04.codec.encode.key and the others); default: all
  --out <dir>             where result files go; default: $CONSOLE_BENCH_OUT, else
                          <target dir>/criterion/console-bench
  --run-id <id>           stamped into every result; default: unique per invocation. Targets of
                          one run share it
  --save-baseline <c>     store the run as the baselines of this platform (into
                          <target dir>/criterion/console-baseline) instead of comparing;
                          <c> states how busy the machine was
  --allow-shared-baseline compare against baselines taken on a shared machine

Without cargo's --bench flag (`cargo test --benches`) nothing is measured.";

/// One benchmark: the metrics it produces and how to measure them.
pub struct Group {
    /// Name for messages.
    pub name: &'static str,
    /// The metric IDs [`Group::run`] returns, on this platform.
    pub metrics: fn() -> Vec<&'static str>,
    /// Measures every metric of the group.
    pub run: fn(&Ctx<'_>) -> Result<Vec<BenchResult>, String>,
}

/// What a measurement needs besides its own code.
pub struct Ctx<'a> {
    /// The hardware, OS, build, and commit facts stored with every result.
    pub machine: &'a MachineInfo,
}

impl Ctx<'_> {
    /// A result of repeated measurements: `repeats` hold the per-repeat summaries (in
    /// `unit`), `conditions` the dataset and what is and is not included. The metric is
    /// marked informational ([`NOT_GATED`]) when this platform's table says so.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn result(
        &self,
        metric: &str,
        unit: &str,
        direction: Direction,
        gate: Statistic,
        batch: u64,
        repeats: Vec<Summary>,
        mut conditions: BTreeMap<String, String>,
    ) -> BenchResult {
        if let Some((_, _, note)) = NOT_GATED
            .iter()
            .find(|(platform, id, _)| *platform == platform_dir_name() && *id == metric)
        {
            conditions.insert(GATING_CONDITION.to_owned(), format!("{INFORMATIONAL} ({note})"));
        }
        BenchResult::from_repeats(
            metric,
            unit,
            direction,
            gate,
            batch,
            repeats,
            conditions,
            self.machine,
        )
    }
}

/// The nanoseconds [`SLOWDOWN_ENV`] adds to every timed operation of `metric`, if any.
#[must_use]
pub fn slowdown(metric: &str) -> Option<u64> {
    slowdown_in(&std::env::var(SLOWDOWN_ENV).ok()?, metric)
}

/// [`slowdown`] for a given value of [`SLOWDOWN_ENV`].
fn slowdown_in(value: &str, metric: &str) -> Option<u64> {
    value
        .split(',')
        .filter_map(|entry| entry.split_once('='))
        .find_map(|(id, ns)| (id.trim() == metric).then(|| ns.trim().parse::<u64>().ok()).flatten())
}

/// Waits `ns` nanoseconds by spinning: the deliberate slowdown must not depend on timer
/// resolution or scheduler wake-ups.
pub fn spin(ns: u64) {
    let until = Instant::now() + Duration::from_nanos(ns);
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}

/// How a batched measurement is repeated. The counts are fixed in code for every metric and
/// never calibrated at run time (see [`BenchResult::batch`]).
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    /// Untimed batches before the first repeat.
    pub warmup: usize,
    /// Timed batches per repeat.
    pub samples: usize,
    /// Repeats; every one is stored in the result.
    pub repeats: usize,
    /// Operations per timed batch.
    pub batch: u64,
}

/// Times `plan.batch` operations per sample and returns one summary per repeat, in
/// nanoseconds per operation. `setup` runs before every batch, untimed; `run` is given its
/// product and the batch size.
pub fn time_batches<S>(
    plan: &Plan,
    mut setup: impl FnMut() -> S,
    mut run: impl FnMut(S, u64),
) -> Result<Vec<Summary>, String> {
    for _ in 0..plan.warmup {
        run(setup(), plan.batch);
    }
    let mut summaries = Vec::with_capacity(plan.repeats);
    for _ in 0..plan.repeats {
        let mut recorder = LatencyRecorder::with_capacity(plan.samples);
        for _ in 0..plan.samples {
            let input = setup();
            let start = Instant::now();
            run(input, plan.batch);
            recorder.record(start.elapsed());
        }
        if recorder.dropped() > 0 {
            return Err(format!("the recorder dropped {} sample(s)", recorder.dropped()));
        }
        summaries.push(recorder.summary().scaled(1.0 / plan.batch as f64));
    }
    Ok(summaries)
}

/// The arguments of a bench target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// Cargo passed `--bench`: measure. Otherwise nothing is measured.
    pub bench_mode: bool,
    /// Metric IDs or prefixes to measure; empty: all.
    pub metrics: Vec<String>,
    /// Where result files go.
    pub out: PathBuf,
    /// The run ID stamped into every result.
    pub run_id: String,
    /// Store the run as baselines with these conditions instead of comparing.
    pub save_baseline: Option<MachineConditions>,
    /// Compare against baselines of a shared machine.
    pub allow_shared_baseline: bool,
}

fn value(flag: &str, args: &mut impl Iterator<Item = String>) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

impl Args {
    /// Parses the arguments after the program name. Unknown arguments are errors: a mistyped
    /// flag must not turn the gate into a no-op.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
        let mut parsed = Args {
            bench_mode: false,
            metrics: Vec::new(),
            out: suite_results_dir(),
            run_id: default_run_id(),
            save_baseline: None,
            allow_shared_baseline: false,
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bench" => parsed.bench_mode = true,
                "--metric" => parsed.metrics.push(value(&arg, &mut args)?),
                "--out" => parsed.out = PathBuf::from(value(&arg, &mut args)?),
                "--run-id" => {
                    let id = value(&arg, &mut args)?;
                    if !is_valid_run_id(&id) {
                        return Err(format!(
                            "--run-id {id:?} is not 1-64 ASCII letters, digits, '.', '_' or '-'"
                        ));
                    }
                    parsed.run_id = id;
                }
                "--save-baseline" => {
                    let text = value(&arg, &mut args)?;
                    parsed.save_baseline = Some(
                        text.parse::<MachineConditions>()
                            .map_err(|e| format!("--save-baseline: {e}"))?,
                    );
                }
                "--allow-shared-baseline" => parsed.allow_shared_baseline = true,
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        if parsed.save_baseline.is_some() && parsed.allow_shared_baseline {
            return Err("--allow-shared-baseline has no effect with --save-baseline".to_owned());
        }
        Ok(parsed)
    }

    /// Whether `metric` is selected: no `--metric` at all, the exact ID, or an ID below the
    /// given prefix.
    #[must_use]
    pub fn selects(&self, metric: &str) -> bool {
        self.metrics.is_empty()
            || self.metrics.iter().any(|m| {
                metric == m
                    || metric.strip_prefix(m.as_str()).is_some_and(|rest| rest.starts_with('.'))
            })
    }
}

/// Runs the selected groups, writes their results, and judges them (or saves them as
/// baselines). Returns the process exit code: 0 passed, 1 a metric regressed or could not be
/// measured or compared, 2 a usage error.
#[must_use]
pub fn main(tool: &str, groups: &[Group]) -> ExitCode {
    run(tool, groups, std::env::args().skip(1).collect())
}

/// [`main`] for a driver that has its arguments from elsewhere (a test target, which a test
/// runner starts with arguments of its own), `raw` being what follows the program name.
#[must_use]
pub fn run(tool: &str, groups: &[Group], raw: Vec<String>) -> ExitCode {
    if raw.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let args = match Args::parse(raw) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{tool}: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let chosen: Vec<(&Group, Vec<&'static str>)> = groups
        .iter()
        .map(|group| (group, (group.metrics)().into_iter().filter(|m| args.selects(m)).collect()))
        .filter(|(_, ids): &(&Group, Vec<&'static str>)| !ids.is_empty())
        .collect();
    if chosen.is_empty() {
        println!("{tool}: no metric of this target is selected");
        return ExitCode::SUCCESS;
    }
    if !args.bench_mode {
        println!("{tool}: no --bench flag: nothing is measured");
        return ExitCode::SUCCESS;
    }

    // A measurement that hangs must not hold a builder until its timeout: the target ends
    // itself at its time box.
    let tool_name = tool.to_owned();
    let watchdog = std::thread::Builder::new().name("bench-time-box".to_owned()).spawn(move || {
        std::thread::sleep(TIME_BOX);
        eprintln!("{tool_name}: time box of {} s exceeded", TIME_BOX.as_secs());
        std::process::exit(1);
    });
    if let Err(e) = watchdog {
        eprintln!("{tool}: cannot start the time-box thread: {e}");
        return ExitCode::from(1);
    }

    let machine = MachineInfo::collect();
    println!("{}", machine_text(&machine));
    if machine.git_dirty == Some(true) {
        // Name what makes the tree dirty: such a run can be judged but never stored.
        let status = std::process::Command::new("git")
            .args(["-C", env!("CARGO_MANIFEST_DIR"), "status", "--porcelain", "--", ":/"])
            .output();
        if let Ok(status) = status {
            println!("uncommitted changes:\n{}", String::from_utf8_lossy(&status.stdout));
        }
    }
    let ctx = Ctx { machine: &machine };
    let mut produced: Vec<String> = Vec::new();
    let mut ok = true;
    for (group, ids) in chosen {
        let started = Instant::now();
        let results = match (group.run)(&ctx) {
            Ok(results) => results,
            Err(e) => {
                eprintln!("{tool}: {}: FAILED: {e}", group.name);
                ok = false;
                continue;
            }
        };
        println!("{}: {:.1} s", group.name, started.elapsed().as_secs_f64());
        let declared = (group.metrics)();
        let measured: Vec<&str> = results.iter().map(|r| r.metric.as_str()).collect();
        if declared.iter().any(|id| !measured.contains(id))
            || measured.iter().any(|id| !declared.contains(id))
        {
            eprintln!(
                "{tool}: {}: declares {declared:?} but measured {measured:?}: fix the registration",
                group.name
            );
            ok = false;
            continue;
        }
        let selected: Vec<BenchResult> =
            results.into_iter().filter(|r| ids.contains(&r.metric.as_str())).collect();
        for result in &selected {
            print!("{}", result_text(result));
        }
        ok &= write_results(tool, &args.out, &args.run_id, &selected);
        produced.extend(selected.into_iter().map(|r| r.metric));
    }
    if !ok {
        return ExitCode::from(1);
    }
    judge(tool, &args, &produced)
}

/// Saves the run as baselines, or compares the `produced` metrics with the stored ones.
fn judge(tool: &str, args: &Args, produced: &[String]) -> ExitCode {
    if let Some(conditions) = args.save_baseline {
        let out = suite_baseline_out_dir();
        return match save_baselines(&args.out, &out, conditions) {
            Ok(report) => {
                println!("{report}");
                if report.saved() { ExitCode::SUCCESS } else { ExitCode::from(1) }
            }
            Err(e) => {
                eprintln!("{tool}: cannot store the baselines: {e}");
                ExitCode::from(1)
            }
        };
    }
    let mut options = GateOptions::default();
    options.compare.allow_shared_baseline = args.allow_shared_baseline;
    match compare_dirs_only(&baseline_dir(), &args.out, &options, Some(produced)) {
        Ok(report) => {
            println!("{report}");
            if report.passed() { ExitCode::SUCCESS } else { ExitCode::from(1) }
        }
        Err(e) => {
            eprintln!(
                "{tool}: cannot compare with {}: {e}\n(no baseline yet? run with --save-baseline)",
                baseline_dir().display()
            );
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn metrics_are_selected_by_id_or_prefix_on_a_dot_boundary() {
        let parsed =
            Args::parse(args(&["--metric", "M-04", "--metric", "vt.throughput.plain"])).unwrap();
        assert!(parsed.selects("M-04.codec.encode.key"));
        assert!(parsed.selects("vt.throughput.plain"));
        assert!(!parsed.selects("M-040.x"));
        assert!(!parsed.selects("M-05.pwsh"));
        assert!(!parsed.selects("vt.throughput.sgr"));
        assert!(Args::parse(args(&[])).unwrap().selects("anything"));
    }

    #[test]
    fn the_flags_are_parsed_and_misuse_is_refused() {
        let parsed = Args::parse(args(&[
            "--bench",
            "--run-id",
            "r-1",
            "--out",
            "somewhere",
            "--save-baseline",
            "quiet",
        ]))
        .unwrap();
        assert!(parsed.bench_mode);
        assert_eq!(parsed.run_id, "r-1");
        assert_eq!(parsed.out, PathBuf::from("somewhere"));
        assert_eq!(parsed.save_baseline, Some(MachineConditions::Quiet));
        for bad in [
            &["--run-id", "two words"][..],
            &["--metric"],
            &["--save-baseline", "busy"],
            &["--save-baseline", "quiet", "--allow-shared-baseline"],
            &["--release"],
        ] {
            assert!(Args::parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn the_slowdown_names_one_metric() {
        let value = "M-05.pwsh=2000, vt.x=5";
        assert_eq!(slowdown_in(value, "M-05.pwsh"), Some(2000));
        assert_eq!(slowdown_in(value, "vt.x"), Some(5));
        assert_eq!(slowdown_in(value, "M-05"), None);
        assert_eq!(slowdown_in(value, "other"), None);
        assert_eq!(slowdown_in("", "M-05.pwsh"), None);
    }

    #[test]
    fn batches_are_timed_per_operation() {
        let plan = Plan { warmup: 1, samples: 4, repeats: 3, batch: 10 };
        let mut setups = 0;
        let repeats = time_batches(
            &plan,
            || {
                setups += 1;
            },
            |(), batch| spin(batch * 1_000),
        )
        .unwrap();
        assert_eq!(repeats.len(), 3);
        for repeat in &repeats {
            assert_eq!(repeat.count, 4);
            // At least the spin, at most a generous bound for a loaded machine.
            assert!(repeat.min >= 1_000.0 && repeat.min < 1_000_000.0, "{repeat:?}");
        }
        assert_eq!(setups, 1 + 3 * 4);
    }
}
