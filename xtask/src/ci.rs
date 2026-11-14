//! `cargo xtask ci`: the integration gate, in Rust, the same on Windows, Linux, and macOS
//! (spec §11.4 "Automation in Rust" and "CI", §11.1 rule 2, §13.2 "Supply chain", F-047).
//!
//! Steps, in this order: `fmt` → `clippy` → `nextest` → `deny` → `hygiene`. The gate stops at
//! the first step that fails and exits with that step's exit code.
//!
//! Windows note: while the gate runs, this program is `target/debug/xtask.exe`, and Windows
//! cannot replace a running executable. No step relinks it, because cargo builds a package's
//! binary for tests only when the package has integration tests. Keep xtask's tests as unit
//! tests inside `xtask/src`; an `xtask/tests/` directory would break `cargo xtask ci` on
//! Windows whenever the binary is stale.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::hygiene;

/// The GPUI crates. They are not workspace default members (they are heavy to build), so the
/// gate checks them only with `--gui` or an explicit `-p`.
const GUI_PACKAGES: &[&str] = &["console-ui", "console"];

/// Exit code used when a step's command cannot be started at all.
const CANNOT_RUN: i32 = 127;

/// Arguments for `cargo xtask ci`.
#[derive(clap::Args, Debug, Default)]
pub struct Args {
    /// Check only this package (repeatable). Default: the workspace default members.
    #[arg(short = 'p', long = "package", value_name = "CRATE")]
    packages: Vec<String>,

    /// Add the GPUI crates: `-p console-ui -p console`.
    #[arg(long)]
    gui: bool,

    /// Skip a step (repeatable).
    #[arg(long, value_enum, value_name = "STEP")]
    skip: Vec<Step>,
}

/// One step of the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Step {
    /// `cargo fmt --all --check`.
    Fmt,
    /// `cargo clippy --all-targets -- -D warnings`.
    Clippy,
    /// `cargo nextest run --profile ci`.
    Nextest,
    /// `cargo deny check licenses advisories bans sources` (spec §13.2 "Supply chain").
    Deny,
    /// The repository hygiene rules of `cargo xtask hygiene`.
    Hygiene,
}

impl Step {
    /// Every step, in execution order.
    const ALL: [Step; 5] = [Step::Fmt, Step::Clippy, Step::Nextest, Step::Deny, Step::Hygiene];

    fn name(self) -> &'static str {
        match self {
            Step::Fmt => "fmt",
            Step::Clippy => "clippy",
            Step::Nextest => "nextest",
            Step::Deny => "deny",
            Step::Hygiene => "hygiene",
        }
    }
}

/// What a step does.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Runs cargo with these arguments in the workspace root.
    Cargo(Vec<String>),
    /// Runs the hygiene rules in this process.
    Hygiene,
}

/// A step that will run.
#[derive(Debug, PartialEq, Eq)]
struct Planned {
    step: Step,
    action: Action,
}

impl Planned {
    /// The command as a contributor would type it.
    fn command_line(&self) -> String {
        match &self.action {
            Action::Cargo(args) => format!("cargo {}", args.join(" ")),
            Action::Hygiene => "cargo xtask hygiene".to_string(),
        }
    }
}

/// The `-p` arguments for clippy and nextest. Empty means the workspace default members.
fn scope(args: &Args) -> Vec<String> {
    let mut packages: Vec<&str> = args.packages.iter().map(String::as_str).collect();
    if args.gui {
        for package in GUI_PACKAGES {
            if !packages.contains(package) {
                packages.push(package);
            }
        }
    }
    packages.into_iter().flat_map(|package| ["-p".to_string(), package.to_string()]).collect()
}

/// The steps to run, in order, without the skipped ones.
fn plan(args: &Args) -> Vec<Planned> {
    let scope = scope(args);
    let cargo = |head: &[&str], scoped: bool, tail: &[&str]| {
        let scope = if scoped { scope.as_slice() } else { &[] };
        let words = head
            .iter()
            .copied()
            .chain(scope.iter().map(String::as_str))
            .chain(tail.iter().copied());
        Action::Cargo(words.map(str::to_string).collect())
    };
    Step::ALL
        .into_iter()
        .filter(|step| !args.skip.contains(step))
        .map(|step| {
            let action = match step {
                Step::Fmt => cargo(&["fmt", "--all", "--check"], false, &[]),
                Step::Clippy => {
                    cargo(&["clippy"], true, &["--all-targets", "--", "-D", "warnings"])
                }
                Step::Nextest => {
                    cargo(&["nextest", "run"], true, &["--profile", "ci", "--no-tests=warn"])
                }
                Step::Deny => {
                    // `sources` enforces the pinned GPUI git source (spec §13.2, ADR-016).
                    let checks = ["deny", "check", "licenses", "advisories", "bans", "sources"];
                    cargo(&checks, false, &[])
                }
                Step::Hygiene => Action::Hygiene,
            };
            Planned { step, action }
        })
        .collect()
}

/// Runs one step and returns its exit code. Tests inject a fake.
trait Runner {
    fn run(&mut self, planned: &Planned) -> i32;
}

/// Runs the real commands.
struct CargoRunner {
    cargo: OsString,
    root: PathBuf,
}

impl Runner for CargoRunner {
    fn run(&mut self, planned: &Planned) -> i32 {
        match &planned.action {
            Action::Hygiene => hygiene::run_step(),
            Action::Cargo(args) => {
                match Command::new(&self.cargo).args(args).current_dir(&self.root).status() {
                    // No exit code means the process was killed by a signal.
                    Ok(status) => status.code().unwrap_or(1),
                    Err(error) => {
                        eprintln!("ci: cannot run {}: {error}", planned.command_line());
                        CANNOT_RUN
                    }
                }
            }
        }
    }
}

/// The result of a step that ran.
#[derive(Debug)]
struct StepResult {
    step: Step,
    code: i32,
    elapsed: Duration,
}

impl StepResult {
    fn verdict(&self) -> String {
        match self.code {
            0 => "ok".to_string(),
            code => format!("FAILED (exit code {code})"),
        }
    }
}

/// The result of the whole gate.
#[derive(Debug)]
struct Outcome {
    /// Steps that ran, in order. Only the last one can have failed.
    results: Vec<StepResult>,
    /// Planned steps that did not run because an earlier step failed.
    not_run: Vec<Step>,
}

impl Outcome {
    /// The step that failed, if any.
    fn failure(&self) -> Option<&StepResult> {
        self.results.iter().find(|result| result.code != 0)
    }

    /// The exit code of the gate: the failing step's, or 0.
    fn exit_code(&self) -> i32 {
        self.failure().map_or(0, |result| result.code)
    }
}

/// Runs the planned steps in order and stops at the first failure. Prints one line per step
/// with its duration.
fn execute(plan: &[Planned], runner: &mut dyn Runner, out: &mut dyn Write) -> io::Result<Outcome> {
    let mut results = Vec::new();
    let mut steps = plan.iter();
    for planned in steps.by_ref() {
        writeln!(out, "\n=== ci: {}: {} ===", planned.step.name(), planned.command_line())?;
        out.flush()?;
        let started = Instant::now();
        let code = runner.run(planned);
        let result = StepResult { step: planned.step, code, elapsed: started.elapsed() };
        writeln!(
            out,
            "ci: {}: {} in {}",
            result.step.name(),
            result.verdict(),
            seconds(result.elapsed)
        )?;
        results.push(result);
        if code != 0 {
            break;
        }
    }
    let not_run = steps.map(|planned| planned.step).collect();
    Ok(Outcome { results, not_run })
}

fn seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

/// Prints the table of all steps and the final verdict.
fn write_summary(
    outcome: &Outcome,
    skipped: &[Step],
    total: Duration,
    out: &mut dyn Write,
) -> io::Result<()> {
    writeln!(out, "\nci summary:")?;
    for step in Step::ALL {
        let name = step.name();
        if let Some(result) = outcome.results.iter().find(|result| result.step == step) {
            writeln!(out, "  {name:<8} {} in {}", result.verdict(), seconds(result.elapsed))?;
        } else if outcome.not_run.contains(&step) {
            writeln!(out, "  {name:<8} not run")?;
        } else if skipped.contains(&step) {
            writeln!(out, "  {name:<8} skipped (--skip {name})")?;
        }
    }
    match outcome.failure() {
        Some(failed) => writeln!(
            out,
            "ci: FAILED at {} (exit code {}) after {}",
            failed.step.name(),
            failed.code,
            seconds(total)
        ),
        None => writeln!(out, "ci: passed in {}", seconds(total)),
    }
}

/// Runs `cargo xtask ci`. When a step fails the process exits with that step's exit code.
pub fn run(args: Args) -> anyhow::Result<()> {
    let plan = plan(&args);
    let mut runner = CargoRunner { cargo: hygiene::cargo(), root: hygiene::workspace_root() };
    let mut out = io::stdout();
    let started = Instant::now();
    let outcome = execute(&plan, &mut runner, &mut out)?;
    write_summary(&outcome, &args.skip, started.elapsed(), &mut out)?;
    if let Some(failed) = outcome.failure() {
        if matches!(failed.step, Step::Nextest | Step::Deny) {
            eprintln!("ci: if cargo reported `no such command`, run `cargo xtask bootstrap` first");
        }
        out.flush()?;
        // `main` can only turn an error into exit code 1; the gate reports the step's own code.
        std::process::exit(outcome.exit_code());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    fn parse(argv: &[&str]) -> Result<Args, clap::Error> {
        Cli::try_parse_from(["ci"].into_iter().chain(argv.iter().copied())).map(|cli| cli.args)
    }

    fn command_lines(args: &Args) -> Vec<String> {
        plan(args).iter().map(Planned::command_line).collect()
    }

    /// A step runner that returns scripted exit codes and records what it was asked to run.
    struct FakeRunner {
        fail: Vec<(Step, i32)>,
        ran: Vec<Step>,
    }

    impl Runner for FakeRunner {
        fn run(&mut self, planned: &Planned) -> i32 {
            self.ran.push(planned.step);
            self.fail.iter().find(|(step, _)| *step == planned.step).map_or(0, |&(_, code)| code)
        }
    }

    fn run_with(fail: &[(Step, i32)], args: &Args) -> (FakeRunner, Outcome, String) {
        let mut runner = FakeRunner { fail: fail.to_vec(), ran: Vec::new() };
        let mut out = Vec::new();
        let outcome =
            execute(&plan(args), &mut runner, &mut out).expect("writing to a Vec cannot fail");
        write_summary(&outcome, &args.skip, Duration::from_secs(2), &mut out)
            .expect("writing to a Vec cannot fail");
        (runner, outcome, String::from_utf8(out).expect("the output is UTF-8"))
    }

    #[test]
    fn the_default_gate_runs_the_five_steps_on_the_default_members() {
        assert_eq!(
            command_lines(&Args::default()),
            [
                "cargo fmt --all --check",
                "cargo clippy --all-targets -- -D warnings",
                "cargo nextest run --profile ci --no-tests=warn",
                "cargo deny check licenses advisories bans sources",
                "cargo xtask hygiene",
            ]
        );
    }

    #[test]
    fn packages_scope_clippy_and_nextest_only() {
        let args = parse(&["-p", "console-domain", "--package", "console-protocol"])
            .expect("valid arguments");
        assert_eq!(
            command_lines(&args),
            [
                "cargo fmt --all --check",
                "cargo clippy -p console-domain -p console-protocol --all-targets -- -D warnings",
                "cargo nextest run -p console-domain -p console-protocol --profile ci --no-tests=warn",
                "cargo deny check licenses advisories bans sources",
                "cargo xtask hygiene",
            ]
        );
    }

    #[test]
    fn gui_adds_the_gpui_crates_once() {
        let args = parse(&["--gui"]).expect("valid arguments");
        assert_eq!(scope(&args), ["-p", "console-ui", "-p", "console"]);

        let args =
            parse(&["-p", "console", "-p", "console-client", "--gui"]).expect("valid arguments");
        assert_eq!(scope(&args), ["-p", "console", "-p", "console-client", "-p", "console-ui"]);
        assert!(
            command_lines(&args)[1]
                .starts_with("cargo clippy -p console -p console-client -p console-ui ")
        );
    }

    #[test]
    fn skip_removes_steps_and_keeps_the_order() {
        let args = parse(&["--skip", "deny", "--skip", "fmt"]).expect("valid arguments");
        let steps: Vec<Step> = plan(&args).iter().map(|planned| planned.step).collect();
        assert_eq!(steps, [Step::Clippy, Step::Nextest, Step::Hygiene]);
    }

    #[test]
    fn unknown_steps_and_flags_are_rejected() {
        assert!(parse(&["--skip", "lint"]).is_err());
        assert!(parse(&["--release"]).is_err());
        assert!(parse(&["-p"]).is_err());
    }

    #[test]
    fn a_passing_gate_runs_every_step_and_exits_zero() {
        let (runner, outcome, text) = run_with(&[], &Args::default());
        assert_eq!(runner.ran, Step::ALL);
        assert_eq!(outcome.exit_code(), 0);
        assert!(outcome.not_run.is_empty());
        for step in Step::ALL {
            assert!(text.contains(&format!("ci: {}: ok in ", step.name())), "{text}");
        }
        assert!(text.ends_with("ci: passed in 2.0s\n"), "{text}");
    }

    #[test]
    fn the_gate_stops_at_the_first_failing_step_with_its_exit_code() {
        let (runner, outcome, text) =
            run_with(&[(Step::Clippy, 101), (Step::Deny, 4)], &Args::default());
        assert_eq!(runner.ran, [Step::Fmt, Step::Clippy], "later steps must not run");
        assert_eq!(outcome.exit_code(), 101);
        assert_eq!(outcome.not_run, [Step::Nextest, Step::Deny, Step::Hygiene]);
        assert!(text.contains("ci: fmt: ok in "), "{text}");
        assert!(text.contains("ci: clippy: FAILED (exit code 101) in "), "{text}");
        assert!(
            text.contains("  nextest  not run\n  deny     not run\n  hygiene  not run\n"),
            "{text}"
        );
        assert!(text.ends_with("ci: FAILED at clippy (exit code 101) after 2.0s\n"), "{text}");
    }

    #[test]
    fn a_failure_in_the_last_step_fails_the_gate() {
        let (runner, outcome, _) = run_with(&[(Step::Hygiene, 1)], &Args::default());
        assert_eq!(runner.ran, Step::ALL);
        assert_eq!(outcome.exit_code(), 1);
    }

    #[test]
    fn a_skipped_failing_step_does_not_fail_the_gate() {
        let args = parse(&["--skip", "nextest"]).expect("valid arguments");
        let (runner, outcome, text) = run_with(&[(Step::Nextest, 100)], &args);
        assert_eq!(runner.ran, [Step::Fmt, Step::Clippy, Step::Deny, Step::Hygiene]);
        assert_eq!(outcome.exit_code(), 0);
        assert!(text.contains("  nextest  skipped (--skip nextest)\n"), "{text}");
    }

    #[test]
    fn a_command_that_cannot_start_fails_its_step() {
        let mut runner = CargoRunner {
            cargo: OsString::from("console-xtask-no-such-program"),
            root: hygiene::workspace_root(),
        };
        let planned = Planned { step: Step::Fmt, action: Action::Cargo(vec!["fmt".to_string()]) };
        assert_eq!(runner.run(&planned), CANNOT_RUN);
    }
}
