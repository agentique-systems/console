//! Command-line arguments of the benchmark tools: the `bench-compare` gate (spec §14.1
//! "Performance gates") and the bench targets that write result files (spec §2.4).
//!
//! Parsing is a few flags, done by hand so that the benchmark package does not need an
//! argument-parsing dependency. Unknown arguments and flags that have no effect in the
//! chosen mode are errors: a mistyped or misplaced flag must not turn a gate into a no-op.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::compare::GateOptions;
use crate::result::{MachineConditions, baseline_dir, default_results_dir};

/// Usage text of `bench-compare`.
pub const GATE_USAGE: &str = "\
usage: bench-compare [--baseline <dir>] [--current <dir>] [--threshold <fraction>]
                     [--allow-missing] [--allow-new] [--allow-different-machine]
                     [--allow-shared-baseline]
       bench-compare --save-baseline --conditions quiet|shared [--baseline <dir>] [--current <dir>]

Compare (default): judges every <metric>.json in --current against the baseline of the same
name and exits
  0  when at least one metric was compared and nothing failed,
  1  when a metric regressed, could not be compared, has no baseline, or is missing,
  2  on a usage or I/O error.

  --baseline <dir>        default: benchmarks/baselines/<platform>/ of this source tree
  --current <dir>         default: $CONSOLE_BENCH_OUT, else <temp>/console-bench/<platform>/
  --threshold <fraction>  default: 0.10 (spec 2.4: regressions beyond 10 % fail)
  --allow-missing         a baseline without a current result is skipped, not a failure
  --allow-new             a current result without a baseline is reported, not a failure
  --allow-different-machine
                          compare although the CPU model or the OS build differs
  --allow-shared-baseline compare against baselines taken on a shared machine; the verdict
                          is then indicative only

Results with different batch sizes, units, gate statistics, or build profiles are never
comparable.

Save: stores every result in --current as the baseline in --baseline and exits
  0  when every result was stored,
  1  when a result was refused (then nothing is stored): measured on a dirty working tree,
     unknown commit, results of several commits, no samples, or an unreadable file,
  2  on a usage or I/O error.

  --conditions quiet|shared
                          required; how busy the machine was during the run. Written into
                          every baseline: `shared` baselines are indicative only";

/// Usage text of the result-writing bench targets (after `--`).
pub const SUITE_USAGE: &str = "\
usage: ... --bench <codec_p95|ipc_roundtrip> -- [--out <dir>] [--condition <key>=<value>]...

  --out <dir>             where result files go; default: $CONSOLE_BENCH_OUT, else
                          <temp>/console-bench/<platform>/ (outside the repository)
  --condition <k>=<v>     recorded in every result, e.g. load=\"two builds, one game\"

A run never writes into the repository. To store a run as the baseline:
  bench-compare --save-baseline --conditions quiet|shared --current <dir>

Without cargo's --bench flag (for example under `cargo test --benches`) the suite runs a
short smoke configuration and writes nothing.";

/// What `bench-compare` was asked to do.
#[derive(Debug, Clone, PartialEq)]
pub enum GateMode {
    /// Judge the current results against the baselines.
    Compare(GateOptions),
    /// Store the current results as the baselines, stamped with these conditions.
    SaveBaseline(MachineConditions),
}

/// Arguments of `bench-compare`.
#[derive(Debug, Clone, PartialEq)]
pub struct GateArgs {
    /// Directory of stored baselines.
    pub baseline: PathBuf,
    /// Directory of the results to judge or to store.
    pub current: PathBuf,
    /// Compare or save.
    pub mode: GateMode,
}

/// The value following a flag.
fn value_of(flag: &str, args: &mut impl Iterator<Item = String>) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

impl GateArgs {
    /// Parses the arguments after the program name.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<GateArgs, String> {
        let mut baseline = baseline_dir();
        let mut current = default_results_dir();
        let mut options = GateOptions::default();
        let mut save = false;
        let mut conditions = None;
        // Flags that only mean something when comparing, as given.
        let mut compare_only: Vec<String> = Vec::new();

        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--baseline" => baseline = PathBuf::from(value_of(&arg, &mut args)?),
                "--current" => current = PathBuf::from(value_of(&arg, &mut args)?),
                "--threshold" => {
                    let text = value_of(&arg, &mut args)?;
                    options.compare.threshold = text
                        .parse::<f64>()
                        .ok()
                        .filter(|t| t.is_finite() && *t >= 0.0)
                        .ok_or_else(|| {
                            format!(
                                "--threshold {text:?} is not a non-negative fraction such as 0.10"
                            )
                        })?;
                    compare_only.push(arg);
                }
                "--allow-missing" => {
                    options.allow_missing = true;
                    compare_only.push(arg);
                }
                "--allow-new" => {
                    options.allow_new = true;
                    compare_only.push(arg);
                }
                "--allow-different-machine" => {
                    options.compare.allow_different_machine = true;
                    compare_only.push(arg);
                }
                "--allow-shared-baseline" => {
                    options.compare.allow_shared_baseline = true;
                    compare_only.push(arg);
                }
                "--save-baseline" => save = true,
                "--conditions" => {
                    let text = value_of(&arg, &mut args)?;
                    conditions = Some(
                        text.parse::<MachineConditions>()
                            .map_err(|e| format!("--conditions: {e}"))?,
                    );
                }
                other => return Err(format!("unknown argument {other:?}")),
            }
        }

        let mode = match (save, conditions) {
            (false, None) => GateMode::Compare(options),
            (false, Some(_)) => {
                return Err("--conditions is only valid together with --save-baseline".to_owned());
            }
            (true, None) => {
                return Err("--save-baseline requires --conditions quiet|shared: say how busy \
                            the machine was during the run"
                    .to_owned());
            }
            (true, Some(_)) if !compare_only.is_empty() => {
                return Err(format!(
                    "{} has no effect with --save-baseline",
                    compare_only.join(", ")
                ));
            }
            (true, Some(conditions)) => GateMode::SaveBaseline(conditions),
        };
        Ok(GateArgs { baseline, current, mode })
    }
}

/// Arguments of a result-writing bench target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuiteArgs {
    /// True when cargo passed `--bench`: run the full measurement. Otherwise (the target
    /// was started by `cargo test --benches` or by hand) run the smoke configuration.
    pub bench_mode: bool,
    /// Directory the results are written to.
    pub out: PathBuf,
    /// Extra conditions recorded in every result.
    pub conditions: BTreeMap<String, String>,
}

impl SuiteArgs {
    /// Parses the arguments after the program name.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<SuiteArgs, String> {
        let mut bench_mode = false;
        let mut out = None;
        let mut conditions = BTreeMap::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                // Passed by `cargo bench` to every bench target.
                "--bench" => bench_mode = true,
                "--out" => out = Some(PathBuf::from(value_of(&arg, &mut args)?)),
                "--condition" => {
                    let text = value_of(&arg, &mut args)?;
                    let (key, value) = text
                        .split_once('=')
                        .map(|(k, v)| (k.trim(), v.trim()))
                        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                        .ok_or_else(|| format!("--condition {text:?} is not <key>=<value>"))?;
                    conditions.insert(key.to_owned(), value.to_owned());
                }
                // A run measures; storing a baseline is a separate, checked step.
                "--save-baseline" | "--conditions" => {
                    return Err(format!(
                        "{arg} is not an option of a benchmark run: run with --out <dir>, then \
                         store it with `bench-compare --save-baseline --conditions \
                         quiet|shared --current <dir>`"
                    ));
                }
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        Ok(SuiteArgs { bench_mode, out: out.unwrap_or_else(default_results_dir), conditions })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::{CompareOptions, DEFAULT_THRESHOLD};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn compare_options(parsed: &GateArgs) -> GateOptions {
        match &parsed.mode {
            GateMode::Compare(options) => *options,
            GateMode::SaveBaseline(_) => panic!("not a compare: {parsed:?}"),
        }
    }

    #[test]
    fn gate_defaults_are_the_platform_baselines_ten_percent_and_no_exceptions() {
        let parsed = GateArgs::parse(args(&[])).unwrap();
        assert_eq!(parsed.baseline, baseline_dir());
        assert_eq!(parsed.current, default_results_dir());
        let options = compare_options(&parsed);
        assert_eq!(options.compare.threshold, 0.10);
        assert!(!options.allow_missing);
        assert!(!options.allow_new);
        assert!(!options.compare.allow_different_machine);
        assert!(!options.compare.allow_shared_baseline);
        assert_eq!(options, GateOptions::default());
        assert_eq!(options.compare, CompareOptions::strict(DEFAULT_THRESHOLD));
    }

    #[test]
    fn gate_flags_are_parsed() {
        let parsed = GateArgs::parse(args(&[
            "--current",
            "cur",
            "--baseline",
            "base",
            "--threshold",
            "0.05",
            "--allow-missing",
        ]))
        .unwrap();
        assert_eq!(parsed.baseline, PathBuf::from("base"));
        assert_eq!(parsed.current, PathBuf::from("cur"));
        let options = compare_options(&parsed);
        assert_eq!(options.compare.threshold, 0.05);
        assert!(options.allow_missing);
        assert!(!options.allow_new);
    }

    #[test]
    fn every_exception_has_its_own_flag() {
        for (flag, check) in [
            ("--allow-missing", (|o: &GateOptions| o.allow_missing) as fn(&GateOptions) -> bool),
            ("--allow-new", |o| o.allow_new),
            ("--allow-different-machine", |o| o.compare.allow_different_machine),
            ("--allow-shared-baseline", |o| o.compare.allow_shared_baseline),
        ] {
            let options = compare_options(&GateArgs::parse(args(&[flag])).unwrap());
            assert!(check(&options), "{flag}");
            // Exactly one exception is switched on.
            let on = [
                options.allow_missing,
                options.allow_new,
                options.compare.allow_different_machine,
                options.compare.allow_shared_baseline,
            ];
            assert_eq!(on.iter().filter(|b| **b).count(), 1, "{flag}: {options:?}");
        }
    }

    #[test]
    fn gate_rejects_bad_input() {
        for bad in [
            &["--threshold"][..],
            &["--threshold", "ten"],
            &["--threshold", "-0.1"],
            &["--threshold", "NaN"],
            &["--threshold", "inf"],
            &["--baseline"],
            &["--current"],
            &["--alow-missing"],
            &["--allow-new-metrics"],
            &["extra"],
        ] {
            assert!(GateArgs::parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn saving_a_baseline_requires_stated_conditions() {
        let parsed = GateArgs::parse(args(&[
            "--save-baseline",
            "--conditions",
            "shared",
            "--current",
            "run",
        ]))
        .unwrap();
        assert_eq!(parsed.mode, GateMode::SaveBaseline(MachineConditions::Shared));
        assert_eq!(parsed.current, PathBuf::from("run"));
        assert_eq!(parsed.baseline, baseline_dir());

        let parsed = GateArgs::parse(args(&["--conditions", "quiet", "--save-baseline"])).unwrap();
        assert_eq!(parsed.mode, GateMode::SaveBaseline(MachineConditions::Quiet));

        let err = GateArgs::parse(args(&["--save-baseline"])).unwrap_err();
        assert!(err.contains("requires --conditions quiet|shared"), "{err}");

        for bad in [
            &["--save-baseline", "--conditions"][..],
            &["--save-baseline", "--conditions", "busy"],
            &["--save-baseline", "--conditions", "Quiet"],
            &["--save-baseline", "--conditions", ""],
            // The word alone must not be mistaken for a compare run.
            &["--conditions", "quiet"],
            // Compare flags would be silently ignored.
            &["--save-baseline", "--conditions", "quiet", "--allow-new"],
            &["--save-baseline", "--conditions", "quiet", "--threshold", "0.5"],
            &["--save-baseline", "--conditions", "quiet", "--allow-shared-baseline"],
        ] {
            assert!(GateArgs::parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn suite_defaults_to_smoke_mode_outside_the_repository() {
        let parsed = SuiteArgs::parse(args(&[])).unwrap();
        assert!(!parsed.bench_mode);
        assert_eq!(parsed.out, default_results_dir());
        assert!(parsed.conditions.is_empty());
    }

    #[test]
    fn suite_flags_are_parsed() {
        let parsed = SuiteArgs::parse(args(&[
            "--condition",
            "machine_shared=yes: eight workers = busy",
            "--out",
            "somewhere",
            "--bench",
            "--condition",
            " power = mains ",
        ]))
        .unwrap();
        assert!(parsed.bench_mode);
        assert_eq!(parsed.out, PathBuf::from("somewhere"));
        assert_eq!(parsed.conditions["machine_shared"], "yes: eight workers = busy");
        assert_eq!(parsed.conditions["power"], "mains");
    }

    #[test]
    fn suite_rejects_bad_input() {
        for bad in [
            &["--out"][..],
            &["--condition"],
            &["--condition", "no-equals"],
            &["--condition", "=value"],
            &["--condition", "key="],
            &["--save-baselines"],
        ] {
            assert!(SuiteArgs::parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_benchmark_run_cannot_write_baselines_itself() {
        // A run never writes into the repository: there is no flag that points it at the
        // baseline directory, and the old one names the checked replacement.
        for flag in ["--save-baseline", "--conditions"] {
            let err = SuiteArgs::parse(args(&["--bench", flag])).unwrap_err();
            assert!(err.contains("bench-compare --save-baseline"), "{err}");
        }
        let parsed = SuiteArgs::parse(args(&["--bench"])).unwrap();
        assert!(
            !parsed.out.starts_with(env!("CARGO_MANIFEST_DIR")) || {
                // Only a developer's explicit override can point into the repository.
                std::env::var_os(crate::result::RESULTS_DIR_ENV).is_some()
            }
        );
    }
}
