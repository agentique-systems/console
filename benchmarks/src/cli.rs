//! Command-line arguments of the benchmark tools: the `bench-compare` gate (spec §14.1
//! "Performance gates") and the bench targets that write result files (spec §2.4).
//!
//! Parsing is a few flags, done by hand so that the benchmark package does not need an
//! argument-parsing dependency. Unknown arguments are errors: a mistyped flag must not turn
//! a gate into a no-op.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::compare::DEFAULT_THRESHOLD;
use crate::result::{baseline_dir, default_results_dir};

/// Usage text of `bench-compare`.
pub const GATE_USAGE: &str = "\
usage: bench-compare [--baseline <dir>] [--current <dir>] [--threshold <fraction>] [--allow-missing]

Compares every <metric>.json in --current with the baseline of the same name and exits
  0  when at least one metric was compared and none regressed beyond the threshold,
  1  when a metric regressed, could not be compared, or (without --allow-missing) is missing,
  2  on a usage or I/O error.

  --baseline <dir>        default: benchmarks/baselines/<platform>/ of this source tree
  --current <dir>         default: $CONSOLE_BENCH_OUT, else <temp>/console-bench/<platform>/
  --threshold <fraction>  default: 0.10 (spec 2.4: regressions beyond 10 % fail)
  --allow-missing         a baseline without a current result is skipped, not a failure";

/// Usage text of the result-writing bench targets (after `--`).
pub const SUITE_USAGE: &str = "\
usage: ... --bench codec_p95 -- [--out <dir>] [--save-baseline] [--condition <key>=<value>]...

  --out <dir>             where result files go; default: $CONSOLE_BENCH_OUT, else
                          <temp>/console-bench/<platform>/ (outside the repository)
  --save-baseline         write to benchmarks/baselines/<platform>/ instead
  --condition <k>=<v>     recorded in every result, e.g. machine_shared=\"yes: ...\"

Without cargo's --bench flag (for example under `cargo test --benches`) the suite runs a
short smoke configuration and writes nothing.";

/// Arguments of `bench-compare`.
#[derive(Debug, Clone, PartialEq)]
pub struct GateArgs {
    /// Directory of stored baselines.
    pub baseline: PathBuf,
    /// Directory of the results to judge.
    pub current: PathBuf,
    /// Regression threshold as a fraction.
    pub threshold: f64,
    /// Whether a baseline without a current result is tolerated.
    pub allow_missing: bool,
}

/// The value following a flag.
fn value_of(flag: &str, args: &mut impl Iterator<Item = String>) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

impl GateArgs {
    /// Parses the arguments after the program name.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<GateArgs, String> {
        let mut parsed = GateArgs {
            baseline: baseline_dir(),
            current: default_results_dir(),
            threshold: DEFAULT_THRESHOLD,
            allow_missing: false,
        };
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--baseline" => parsed.baseline = PathBuf::from(value_of(&arg, &mut args)?),
                "--current" => parsed.current = PathBuf::from(value_of(&arg, &mut args)?),
                "--threshold" => {
                    let text = value_of(&arg, &mut args)?;
                    parsed.threshold = text
                        .parse::<f64>()
                        .ok()
                        .filter(|t| t.is_finite() && *t >= 0.0)
                        .ok_or_else(|| {
                            format!(
                                "--threshold {text:?} is not a non-negative fraction such as 0.10"
                            )
                        })?;
                }
                "--allow-missing" => parsed.allow_missing = true,
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        Ok(parsed)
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
    /// True when the results are stored as baselines (`out` is the baseline directory).
    pub save_baseline: bool,
    /// Extra conditions recorded in every result.
    pub conditions: BTreeMap<String, String>,
}

impl SuiteArgs {
    /// Parses the arguments after the program name.
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<SuiteArgs, String> {
        let mut bench_mode = false;
        let mut out = None;
        let mut save_baseline = false;
        let mut conditions = BTreeMap::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                // Passed by `cargo bench` to every bench target.
                "--bench" => bench_mode = true,
                "--out" => out = Some(PathBuf::from(value_of(&arg, &mut args)?)),
                "--save-baseline" => save_baseline = true,
                "--condition" => {
                    let text = value_of(&arg, &mut args)?;
                    let (key, value) = text
                        .split_once('=')
                        .map(|(k, v)| (k.trim(), v.trim()))
                        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                        .ok_or_else(|| format!("--condition {text:?} is not <key>=<value>"))?;
                    conditions.insert(key.to_owned(), value.to_owned());
                }
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        if save_baseline && out.is_some() {
            return Err("--save-baseline and --out exclude each other".to_owned());
        }
        let out = match out {
            Some(dir) => dir,
            None if save_baseline => baseline_dir(),
            None => default_results_dir(),
        };
        Ok(SuiteArgs { bench_mode, out, save_baseline, conditions })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn gate_defaults_are_the_platform_baselines_and_ten_percent() {
        let parsed = GateArgs::parse(args(&[])).unwrap();
        assert_eq!(parsed.baseline, baseline_dir());
        assert_eq!(parsed.current, default_results_dir());
        assert_eq!(parsed.threshold, 0.10);
        assert!(!parsed.allow_missing);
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
        assert_eq!(
            parsed,
            GateArgs {
                baseline: PathBuf::from("base"),
                current: PathBuf::from("cur"),
                threshold: 0.05,
                allow_missing: true
            }
        );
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
            &["extra"],
        ] {
            assert!(GateArgs::parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn suite_defaults_to_smoke_mode_outside_the_repository() {
        let parsed = SuiteArgs::parse(args(&[])).unwrap();
        assert!(!parsed.bench_mode);
        assert!(!parsed.save_baseline);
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

        let parsed = SuiteArgs::parse(args(&["--bench", "--save-baseline"])).unwrap();
        assert!(parsed.save_baseline);
        assert_eq!(parsed.out, baseline_dir());
    }

    #[test]
    fn suite_rejects_bad_input() {
        for bad in [
            &["--out"][..],
            &["--condition"],
            &["--condition", "no-equals"],
            &["--condition", "=value"],
            &["--condition", "key="],
            &["--save-baseline", "--out", "x"],
            &["--save-baselines"],
        ] {
            assert!(SuiteArgs::parse(args(bad)).is_err(), "{bad:?} was accepted");
        }
    }
}
