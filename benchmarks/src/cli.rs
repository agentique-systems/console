//! Command-line arguments of the benchmark tools: the `bench-compare` gate (spec §14.1
//! "Performance gates") and the bench targets that write result files (spec §1.5).
//!
//! Parsing is a few flags, done by hand so that the benchmark package does not need an
//! argument-parsing dependency. Unknown arguments and flags that have no effect in the
//! chosen mode are errors: a mistyped or misplaced flag must not turn a gate into a no-op.

use std::path::PathBuf;

use crate::compare::GateOptions;
use crate::result::{MachineConditions, baseline_dir, default_results_dir};

/// The largest `--threshold` the gate accepts: 50 %. Spec §1.5 sets 10 %; a larger tolerance
/// can be a deliberate, signed-off choice for a noisy metric, but a threshold that lets a
/// metric get half as bad again is no gate at all, so it is refused as a usage error.
pub const MAX_THRESHOLD: f64 = 0.5;

/// Usage text of `bench-compare`.
pub const GATE_USAGE: &str = "\
usage: bench-compare [--baseline <dir>] [--current <dir>] [--threshold <fraction>]
                     [--allow-missing] [--allow-new] [--allow-different-cpu]
                     [--allow-different-os-build] [--allow-shared-baseline]
                     [--allow-dirty-current]
       bench-compare --save-baseline --conditions quiet|shared [--baseline <dir>] [--current <dir>]

Compare (default): judges every <metric>.json in --current against the baseline of the same
name and exits
  0  when at least one metric was compared and nothing failed,
  1  when a metric regressed, could not be compared, has no baseline, or is missing, or
     when the current results are not one clean run on one machine,
  2  on a usage or I/O error, and when both directories are the same.

  --baseline <dir>        default: benchmarks/baselines/<platform>/ of this source tree
  --current <dir>         default: $CONSOLE_BENCH_OUT, else <temp>/console-bench/<platform>/
  --threshold <fraction>  default: 0.10 (spec 2.4: regressions beyond 10 % fail);
                          from 0 to 0.5
  --allow-missing         a baseline without a current result is skipped, not a failure
  --allow-new             a current result without a baseline is reported, not a failure
  --allow-different-cpu   compare although the CPU model or the logical core count differs
  --allow-different-os-build
                          compare although the OS product or the OS build differs (another
                          update revision of the same build, Windows 10.0.19045.<revision>,
                          is always compared and printed as a note)
  --allow-shared-baseline compare against baselines taken on a shared machine; the verdict
                          is then indicative only
  --allow-dirty-current   compare although the current results were measured on a working
                          tree with uncommitted changes, or at more than one commit

Never comparable, whatever is allowed: results with different batch sizes, units, gate
statistics, or build profiles; results from an unknown machine; a gate value of zero.
The current results must carry one run ID: files left over from an earlier run fail the
gate (use a fresh --out directory, or one --run-id for every suite of a run).

Save: stores every result in --current as the baseline in --baseline and exits
  0  when every result was stored,
  1  when a result was refused (then nothing is stored): measured on a dirty working tree,
     unknown commit or machine, results of several runs, commits, or machines, no samples,
     or an unreadable file,
  2  on a usage or I/O error.

  --conditions quiet|shared
                          required; how busy the machine was during the run. Written into
                          every baseline: `shared` baselines are indicative only";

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
                        .filter(|t| (0.0..=MAX_THRESHOLD).contains(t))
                        .ok_or_else(|| {
                            format!(
                                "--threshold {text:?} is not a fraction from 0 to \
                                 {MAX_THRESHOLD} such as 0.10"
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
                "--allow-different-cpu" => {
                    options.compare.allow_different_cpu = true;
                    compare_only.push(arg);
                }
                "--allow-different-os-build" => {
                    options.compare.allow_different_os_build = true;
                    compare_only.push(arg);
                }
                "--allow-dirty-current" => {
                    options.allow_dirty_current = true;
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
        assert!(!options.compare.allow_different_cpu);
        assert!(!options.compare.allow_different_os_build);
        assert!(!options.compare.allow_shared_baseline);
        assert!(!options.allow_dirty_current);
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
            ("--allow-different-cpu", |o| o.compare.allow_different_cpu),
            ("--allow-different-os-build", |o| o.compare.allow_different_os_build),
            ("--allow-shared-baseline", |o| o.compare.allow_shared_baseline),
            ("--allow-dirty-current", |o| o.allow_dirty_current),
        ] {
            let options = compare_options(&GateArgs::parse(args(&[flag])).unwrap());
            assert!(check(&options), "{flag}");
            // Exactly one exception is switched on.
            let on = [
                options.allow_missing,
                options.allow_new,
                options.compare.allow_different_cpu,
                options.compare.allow_different_os_build,
                options.compare.allow_shared_baseline,
                options.allow_dirty_current,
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
            // A threshold nobody can exceed is not a gate.
            &["--threshold", "0.51"],
            &["--threshold", "100"],
            &["--threshold", "1e9"],
            // The flag that was split in two.
            &["--allow-different-machine"],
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
    fn the_threshold_is_bounded() {
        for (text, value) in [("0", 0.0), ("0.10", 0.10), ("0.5", MAX_THRESHOLD)] {
            let parsed = GateArgs::parse(args(&["--threshold", text])).unwrap();
            assert_eq!(compare_options(&parsed).compare.threshold, value);
        }
        let err = GateArgs::parse(args(&["--threshold", "0.6"])).unwrap_err();
        assert!(err.contains("from 0 to 0.5"), "{err}");
        assert_eq!(MAX_THRESHOLD, 0.5);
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
            &["--save-baseline", "--conditions", "quiet", "--allow-dirty-current"],
        ] {
            assert!(GateArgs::parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }
}
