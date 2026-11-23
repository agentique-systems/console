//! `cargo xtask ci`: the integration gate, in Rust, the same on Windows, Linux, and macOS
//! (spec §11.4 "Automation in Rust" and "CI", §13.5 "CI", §11.1 rule 2, §13.2 "Supply chain",
//! F-047).
//!
//! Steps, in this order: `fmt` → `hygiene` → `clippy` → `nextest` → `check` (one compile check
//! per §13.5 target) → `deny`. Every step runs even when an earlier one failed; the summary
//! lists each step as ok, FAILED, or skipped (with the reason), and the process exits with the
//! exit code of the first step that failed.
//!
//! Windows note: while the gate runs, this program is `target/debug/xtask.exe`, and Windows
//! cannot replace a running executable. No step relinks it, because cargo builds a package's
//! binary for tests only when the package has integration tests. Keep xtask's tests as unit
//! tests inside `xtask/src`; an `xtask/tests/` directory would break `cargo xtask ci` on
//! Windows whenever the binary is stale.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::hygiene;

/// The GPUI crates: the window's library and its program (ADR-117). They build GPUI and its C
/// libraries.
const GPUI_CRATES: &[&str] = &["console-ui", "console-gui"];

/// The packages `--gui` adds: the GPUI crates, and `console` (the CLI, without GPUI), whose
/// end-to-end tests start the window beside it. None is a workspace default member (GPUI is
/// heavy to build), so the gate checks them only with `--gui` or an explicit `-p`.
const GUI_PACKAGES: &[&str] = &["console-ui", "console-gui", "console"];

/// The programs the GUI crates' end-to-end tests start beside `console` (`tests/show.rs`,
/// `tests/e2e.rs`: the daemon and the session host). With `--gui` the test step builds them too
/// and runs only the tests of the packages in scope; the default gate tests them. On Linux the
/// end-to-end tests then run for real. On Windows the gate runs inside cargo's job object, which
/// forbids breakaway, so the daemon cannot start its session hosts detached and those tests print
/// `SKIP`; they run for real only through `remote run --direct-nextest` (see `tests/show.rs`).
const GUI_TEST_PROGRAMS: &[&str] = &["consoled", "console-host"];

/// Why a cross-architecture Linux compile check leaves the GUI crates out (printed with it).
const LINUX_CROSS_GUI_NOTE: &str = "left out: the GUI crates (their C libraries are the \
                                    host architecture's only; each Linux builder builds them)";

/// Why a cross-architecture Linux compile check of the GUI crates alone does not run.
const LINUX_CROSS_GUI_SKIP: &str = "the GUI crates' C libraries (fontconfig, FreeType, \
                                    xkbcommon, X11) are installed for this host's architecture \
                                    only; each Linux builder builds them natively";

/// Why an Apple compile check on a non-Apple host does not run when every package named needs
/// Apple's toolchain.
const APPLE_ALL_EXCLUDED_SKIP: &str =
    "every package named needs Apple's own toolchain (C dependencies, or the Apple SDK)";

/// The compile-check targets of spec §13.5 that the product's own crates build for (the two
/// musl targets are for the WSL agent crate, which does not exist yet).
const TARGETS: &[&str] = &[
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
];

/// Workspace crates a Linux host cannot compile-check for an Apple target: they build C code
/// (bundled SQLite in `console-store`, libghostty-vt in `console-terminal`) with the target's
/// own C toolchain, which a Linux builder does not have (`cc` rejects `-mmacosx-version-min`),
/// and every crate that depends on them. The GUI crates need Apple's SDK as well.
const APPLE_NEEDS_APPLE_TOOLCHAIN: &[&str] = &[
    "console-store",
    "console-terminal",
    "console-session",
    "console-host",
    "consoled",
    "console-integration-tests",
    "console-ui",
    "console-gui",
];

/// Why [`APPLE_NEEDS_APPLE_TOOLCHAIN`] are left out of an Apple compile check on a non-Apple
/// host; printed with the step.
const APPLE_EXCLUSION_NOTE: &str =
    "left out: crates whose C dependencies need Apple's own toolchain (and the GUI crates)";

/// Exit code used when a step's command cannot be started at all.
const CANNOT_RUN: i32 = 127;

/// Arguments for `cargo xtask ci`.
#[derive(clap::Args, Debug, Default)]
pub struct Args {
    /// Check only this package (repeatable). Default: the workspace default members.
    #[arg(short = 'p', long = "package", value_name = "CRATE")]
    packages: Vec<String>,

    /// Add the GUI crates: `-p console-ui -p console-gui -p console`. The test step also builds the daemon
    /// and the session host, which the GUI crates' end-to-end tests start beside `console`, and
    /// runs only the tests of the packages in scope (on Windows those tests skip inside cargo's
    /// job object; `remote run --direct-nextest` runs them for real).
    #[arg(long)]
    gui: bool,

    /// Skip a step (repeatable). `check` skips every target compile check.
    #[arg(long, value_enum, value_name = "STEP")]
    skip: Vec<Step>,
}

/// One kind of step of the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Step {
    /// `cargo fmt --all --check`.
    Fmt,
    /// The repository hygiene rules of `cargo xtask hygiene`.
    Hygiene,
    /// `cargo clippy --all-targets -- -D warnings`.
    Clippy,
    /// `cargo nextest run --profile ci`.
    Nextest,
    /// `cargo check --target <target>` for each spec §13.5 target the host can check.
    Check,
    /// `cargo deny check licenses advisories bans sources` (spec §13.2 "Supply chain").
    Deny,
}

impl Step {
    /// Every kind of step, in execution order.
    const ALL: [Step; 6] =
        [Step::Fmt, Step::Hygiene, Step::Clippy, Step::Nextest, Step::Check, Step::Deny];

    fn name(self) -> &'static str {
        match self {
            Step::Fmt => "fmt",
            Step::Hygiene => "hygiene",
            Step::Clippy => "clippy",
            Step::Nextest => "nextest",
            Step::Check => "check",
            Step::Deny => "deny",
        }
    }
}

/// What the host can build for: its own target triple and the §13.5 targets whose standard
/// library is installed.
#[derive(Debug, Clone, Default)]
struct Toolchain {
    host: String,
    installed: Vec<String>,
    /// The other-architecture Linux targets whose C compiler this host has (see
    /// [`cross_c_compiler`]).
    c_compilers: Vec<String>,
}

impl Toolchain {
    /// Asks `rustc` for its host triple and, for each candidate target, whether its standard
    /// library directory exists in the sysroot. A missing `rustc` yields an empty toolchain,
    /// so every compile check is skipped with a reason.
    fn probe(root: &Path) -> Toolchain {
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
        let output = |args: &[&str]| {
            let out = Command::new(&rustc).args(args).current_dir(root).output().ok()?;
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let host = output(&["-vV"])
            .and_then(|text| {
                text.lines().find_map(|line| line.strip_prefix("host: ").map(str::to_string))
            })
            .unwrap_or_default();
        let installed = TARGETS
            .iter()
            .filter(|target| {
                output(&["--print", "target-libdir", "--target", target])
                    .is_some_and(|dir| Path::new(dir.trim()).is_dir())
            })
            .map(|target| (*target).to_string())
            .collect();
        let c_compilers = TARGETS
            .iter()
            .filter(|target| linux_cross_architecture(&host, target))
            .filter(|target| cross_c_compiler(target, &env_var, &on_path).is_some())
            .map(|target| (*target).to_string())
            .collect();
        Toolchain { host, installed, c_compilers }
    }

    /// Why this host cannot compile-check `target`, or `None` when it can. The product's C
    /// dependencies (bundled SQLite and others) are compiled by the target's own C toolchain,
    /// so a host checks only targets of its own operating system.
    fn skip_reason(&self, target: &str) -> Option<String> {
        let family = |triple: &str| {
            ["windows", "apple", "linux"].into_iter().find(|name| triple.contains(name))
        };
        if self.host.is_empty() {
            Some("rustc did not report its host".to_string())
        } else if target == self.host {
            Some("the host target; clippy and the tests cover it".to_string())
        } else if family(target) != family(&self.host)
            && !(family(target) == Some("apple") && family(&self.host) == Some("linux"))
        {
            Some("its C dependencies need that platform's own toolchain and SDK".to_string())
        } else if !self.installed.iter().any(|installed| installed == target) {
            Some(format!("no standard library installed (rustup target add {target})"))
        } else if linux_cross_architecture(&self.host, target)
            && !self.c_compilers.iter().any(|found| found == target)
        {
            Some(format!(
                "no C compiler for it ({} on PATH, or CC_{}), which its C dependencies (bundled \
                 SQLite) need; a developer machine needs none, the builders have one",
                default_cross_gcc(target),
                target.replace('-', "_")
            ))
        } else {
            None
        }
    }
}

/// The C compiler the `cc` crate takes for `target` by default on another architecture:
/// `x86_64-linux-gnu-gcc` for `x86_64-unknown-linux-gnu`.
fn default_cross_gcc(target: &str) -> String {
    let arch = target.split('-').next().unwrap_or(target);
    format!("{arch}-linux-gnu-gcc")
}

/// The C compiler a build script's `cc` would use for `target`, if this host has it: the one
/// `CC_<target>` (either spelling) or `TARGET_CC` names, as `cc` looks them up, else
/// [`default_cross_gcc`]. `None` when the program named is not there: then a compile check of
/// `target` fails at the first C dependency, so `xtask ci` skips it (a fresh machine set up as
/// the README says has none; the builders install `gcc-x86-64-linux-gnu`).
fn cross_c_compiler(
    target: &str,
    env: &dyn Fn(&str) -> Option<OsString>,
    exists: &dyn Fn(&OsStr) -> bool,
) -> Option<OsString> {
    let named = [format!("CC_{target}"), format!("CC_{}", target.replace('-', "_"))]
        .into_iter()
        .chain(["TARGET_CC".to_string()])
        .find_map(|name| env(&name).filter(|value| !value.is_empty()));
    // A value may carry arguments (`ccache gcc`): the program is its first word.
    let program = match named {
        Some(value) => {
            OsString::from(value.to_string_lossy().split_whitespace().next().unwrap_or_default())
        }
        None => OsString::from(default_cross_gcc(target)),
    };
    (!program.is_empty() && exists(&program)).then_some(program)
}

/// This process's environment variable `name`.
fn env_var(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Whether `program` is a file: as a path when it has a separator, else in a `PATH` directory.
fn on_path(program: &OsStr) -> bool {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return path.is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|dirs| std::env::split_paths(&dirs).any(|dir| dir.join(program).is_file()))
}

/// What a step does.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Runs cargo with these arguments in the workspace root.
    Cargo(Vec<String>),
    /// Runs the hygiene rules in this process.
    Hygiene,
    /// Does not run; the reason is printed.
    Skip(String),
}

/// A step of the plan.
#[derive(Debug, PartialEq, Eq)]
struct Planned {
    step: Step,
    /// The name in the summary: the step name, plus the target for a compile check.
    label: String,
    action: Action,
    /// Printed with the step when something was left out of it on purpose.
    note: Option<&'static str>,
}

impl Planned {
    /// The command as a contributor would type it.
    fn command_line(&self) -> String {
        match &self.action {
            Action::Cargo(args) => format!("cargo {}", args.join(" ")),
            Action::Hygiene => "cargo xtask hygiene".to_string(),
            Action::Skip(reason) => format!("skipped: {reason}"),
        }
    }
}

/// The packages in scope: those named with `-p`, then with `--gui` the GPUI crates, each once.
/// Empty means the workspace default members.
fn scope_packages(args: &Args) -> Vec<&str> {
    let mut packages: Vec<&str> = args.packages.iter().map(String::as_str).collect();
    if args.gui {
        for package in GUI_PACKAGES {
            if !packages.contains(package) {
                packages.push(package);
            }
        }
    }
    packages
}

/// `-p` arguments for `packages`.
fn package_args<'a>(packages: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    packages.into_iter().flat_map(|package| ["-p".to_string(), package.to_string()]).collect()
}

/// The `-p` arguments for clippy, nextest, and the compile checks. Empty means the workspace
/// default members.
fn scope(args: &Args) -> Vec<String> {
    package_args(scope_packages(args))
}

/// The arguments of the test step. With `--gui` it also builds [`GUI_TEST_PROGRAMS`], which the
/// GUI crates' end-to-end tests start beside `console`, and runs only the tests of the packages
/// in scope (a nextest filter), so that those tests do not skip for want of the programs (on
/// Windows they still skip inside cargo's job; see [`GUI_TEST_PROGRAMS`]).
fn nextest_args(args: &Args) -> Vec<String> {
    let packages = scope_packages(args);
    let mut words: Vec<String> = ["nextest", "run"].map(str::to_string).into();
    words.extend(package_args(packages.iter().copied()));
    if args.gui {
        let programs = GUI_TEST_PROGRAMS.iter().copied().filter(|p| !packages.contains(p));
        words.extend(package_args(programs));
        let filter: Vec<String> = packages.iter().map(|p| format!("package({p})")).collect();
        words.extend(["-E".to_string(), filter.join(" | ")]);
    }
    words.extend(["--profile", "ci", "--no-tests=warn"].map(str::to_string));
    words
}

/// The arguments of a compile check for an Apple target on a host that is not an Apple one:
/// the requested packages without [`APPLE_NEEDS_APPLE_TOOLCHAIN`]; with no package named, every
/// workspace member except those. `None` when packages were named and every one needs Apple's
/// toolchain (a check without `-p` would check the default members instead).
fn apple_cross_check(args: &Args, target: &str) -> Option<Vec<String>> {
    let mut words = vec!["check".to_string()];
    let named = scope_packages(args);
    if named.is_empty() {
        words.push("--workspace".to_string());
        for crate_name in APPLE_NEEDS_APPLE_TOOLCHAIN {
            words.extend(["--exclude".to_string(), (*crate_name).to_string()]);
        }
    } else {
        let left: Vec<&str> =
            named.into_iter().filter(|p| !APPLE_NEEDS_APPLE_TOOLCHAIN.contains(p)).collect();
        if left.is_empty() {
            return None;
        }
        words.extend(package_args(left));
    }
    words.extend(["--target".to_string(), target.to_string()]);
    Some(words)
}

/// Whether a compile check for `target` on `host` is one between two Linux architectures, where
/// the GUI crates' C libraries exist for the host's architecture only.
fn linux_cross_architecture(host: &str, target: &str) -> bool {
    host.contains("linux") && target.contains("linux") && host != target
}

/// The steps to run, in order, without the skipped ones. A compile check the host cannot do is
/// kept in the plan as a skip with its reason.
fn plan(args: &Args, toolchain: &Toolchain) -> Vec<Planned> {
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
    let one = |step: Step, action: Action| {
        vec![Planned { step, label: step.name().to_string(), action, note: None }]
    };
    Step::ALL
        .into_iter()
        .filter(|step| !args.skip.contains(step))
        .flat_map(|step| match step {
            Step::Fmt => one(step, cargo(&["fmt", "--all", "--check"], false, &[])),
            Step::Hygiene => one(step, Action::Hygiene),
            Step::Clippy => {
                let lints = ["--all-targets", "--", "-D", "warnings"];
                let mut planned = one(step, cargo(&["clippy"], true, &lints));
                // The window's frame timer (`console-ui` feature `profile`: M-06 on the farm's
                // desktops) is built by no other step.
                if scope_packages(args).contains(&"console-ui") {
                    let head = ["clippy", "-p", "console-ui", "--features", "profile"];
                    planned.push(Planned {
                        step,
                        label: "clippy profile".to_string(),
                        action: cargo(&head, false, &lints),
                        note: None,
                    });
                }
                planned
            }
            Step::Nextest => one(step, Action::Cargo(nextest_args(args))),
            Step::Check => TARGETS
                .iter()
                .map(|target| {
                    let label = format!("check {target}");
                    let skip = |reason: String| Planned {
                        step,
                        label: label.clone(),
                        action: Action::Skip(reason),
                        note: None,
                    };
                    if let Some(reason) = toolchain.skip_reason(target) {
                        return skip(reason);
                    }
                    if target.contains("apple") && !toolchain.host.contains("apple") {
                        let Some(words) = apple_cross_check(args, target) else {
                            return skip(APPLE_ALL_EXCLUDED_SKIP.to_string());
                        };
                        let action = Action::Cargo(words);
                        return Planned { step, label, action, note: Some(APPLE_EXCLUSION_NOTE) };
                    }
                    let packages = scope_packages(args);
                    if linux_cross_architecture(&toolchain.host, target)
                        && packages.iter().any(|p| GPUI_CRATES.contains(p))
                    {
                        let left: Vec<&str> =
                            packages.into_iter().filter(|p| !GPUI_CRATES.contains(p)).collect();
                        if left.is_empty() {
                            return skip(LINUX_CROSS_GUI_SKIP.to_string());
                        }
                        let mut words = vec!["check".to_string()];
                        words.extend(package_args(left));
                        words.extend(["--target".to_string(), target.to_string()]);
                        let action = Action::Cargo(words);
                        return Planned { step, label, action, note: Some(LINUX_CROSS_GUI_NOTE) };
                    }
                    let action = cargo(&["check"], true, &["--target", target]);
                    Planned { step, label, action, note: None }
                })
                .collect(),
            Step::Deny => {
                // `sources` enforces the pinned GPUI git source (spec §13.2, ADR-016).
                let checks = ["deny", "check", "licenses", "advisories", "bans", "sources"];
                one(step, cargo(&checks, false, &[]))
            }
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
            Action::Skip(_) => 0,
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

/// How a planned step ended.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Passed,
    Failed(i32),
    Skipped(String),
}

/// The result of a planned step.
#[derive(Debug)]
struct StepResult {
    step: Step,
    label: String,
    verdict: Verdict,
    elapsed: Duration,
}

impl StepResult {
    fn describe(&self) -> String {
        match &self.verdict {
            Verdict::Passed => format!("ok in {}", seconds(self.elapsed)),
            Verdict::Failed(code) => {
                format!("FAILED (exit code {code}) in {}", seconds(self.elapsed))
            }
            Verdict::Skipped(reason) => format!("skipped ({reason})"),
        }
    }
}

/// The result of the whole gate.
#[derive(Debug)]
struct Outcome {
    /// One result per planned step, in order.
    results: Vec<StepResult>,
}

impl Outcome {
    /// The first step that failed, if any, with its exit code.
    fn failure(&self) -> Option<(&StepResult, i32)> {
        self.results.iter().find_map(|result| match result.verdict {
            Verdict::Failed(code) => Some((result, code)),
            _ => None,
        })
    }

    /// The exit code of the gate: the first failing step's, or 0.
    fn exit_code(&self) -> i32 {
        self.failure().map_or(0, |(_, code)| code)
    }
}

/// Runs every planned step in order, whatever happens to the earlier ones. Prints one line per
/// step.
fn execute(plan: &[Planned], runner: &mut dyn Runner, out: &mut dyn Write) -> io::Result<Outcome> {
    let mut results = Vec::new();
    for planned in plan {
        writeln!(out, "\n=== ci: {}: {} ===", planned.label, planned.command_line())?;
        if let Some(note) = planned.note {
            writeln!(out, "ci: {}: {note}", planned.label)?;
        }
        out.flush()?;
        let started = Instant::now();
        let verdict = match &planned.action {
            Action::Skip(reason) => Verdict::Skipped(reason.clone()),
            _ => match runner.run(planned) {
                0 => Verdict::Passed,
                code => Verdict::Failed(code),
            },
        };
        let result = StepResult {
            step: planned.step,
            label: planned.label.clone(),
            verdict,
            elapsed: started.elapsed(),
        };
        writeln!(out, "ci: {}: {}", result.label, result.describe())?;
        results.push(result);
    }
    Ok(Outcome { results })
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
    let width = outcome.results.iter().map(|result| result.label.len()).max().unwrap_or(0);
    for step in Step::ALL {
        let mut any = false;
        for result in outcome.results.iter().filter(|result| result.step == step) {
            writeln!(out, "  {:<width$} {}", result.label, result.describe())?;
            any = true;
        }
        if !any && skipped.contains(&step) {
            let name = step.name();
            writeln!(out, "  {name:<width$} skipped (--skip {name})")?;
        }
    }
    let failed: Vec<&str> = outcome
        .results
        .iter()
        .filter(|result| matches!(result.verdict, Verdict::Failed(_)))
        .map(|result| result.label.as_str())
        .collect();
    if failed.is_empty() {
        writeln!(out, "ci: passed in {}", seconds(total))
    } else {
        writeln!(
            out,
            "ci: FAILED: {} (exit code {}) after {}",
            failed.join(", "),
            outcome.exit_code(),
            seconds(total)
        )
    }
}

/// Runs `cargo xtask ci`. When a step fails the process exits with the first failing step's
/// exit code, after every step has run.
pub fn run(args: Args) -> anyhow::Result<()> {
    let root = hygiene::workspace_root();
    let plan = plan(&args, &Toolchain::probe(&root));
    let mut runner = CargoRunner { cargo: hygiene::cargo(), root };
    let mut out = io::stdout();
    let started = Instant::now();
    let outcome = execute(&plan, &mut runner, &mut out)?;
    write_summary(&outcome, &args.skip, started.elapsed(), &mut out)?;
    if let Some((failed, _)) = outcome.failure() {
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

    /// A host with these targets' standard libraries and, as on the builders, a C compiler for
    /// each.
    fn toolchain(host: &str, installed: &[&str]) -> Toolchain {
        let installed: Vec<String> = installed.iter().map(|target| (*target).to_string()).collect();
        Toolchain { host: host.to_string(), c_compilers: installed.clone(), installed }
    }

    /// A fresh Linux arm64 machine set up as the README says: the toolchain file's targets, no
    /// C cross compiler. The x86_64 check is skipped with its reason; the builders, which have
    /// the compiler, run it.
    #[test]
    fn a_linux_host_without_a_c_cross_compiler_skips_the_other_architecture() {
        let fresh = Toolchain { c_compilers: Vec::new(), ..linux_arm64() };
        let reason = fresh.skip_reason("x86_64-unknown-linux-gnu").expect("skipped");
        assert!(
            reason.contains("x86_64-linux-gnu-gcc")
                && reason.contains("CC_x86_64_unknown_linux_gnu"),
            "{reason}"
        );
        let line = lines(&Args::default(), &fresh)
            .into_iter()
            .find(|l| l.starts_with("check x86_64-unknown-linux-gnu: "))
            .unwrap();
        assert!(line.contains("skipped: no C compiler"), "{line}");
        // The Apple check does not depend on it.
        assert_eq!(fresh.skip_reason("aarch64-apple-darwin"), None);
        assert_eq!(linux_arm64().skip_reason("x86_64-unknown-linux-gnu"), None);

        let os = |text: &str| Some(OsString::from(text));
        let none = |_: &str| -> Option<OsString> { None };
        let gcc_only = |program: &OsStr| program == "x86_64-linux-gnu-gcc";
        let target = "x86_64-unknown-linux-gnu";
        assert_eq!(cross_c_compiler(target, &none, &gcc_only), os("x86_64-linux-gnu-gcc"));
        assert_eq!(cross_c_compiler(target, &none, &|_| false), None);
        assert_eq!(default_cross_gcc("aarch64-unknown-linux-gnu"), "aarch64-linux-gnu-gcc");
        // `CC_<target>` and `TARGET_CC` name the compiler, with its arguments.
        let env = |name: &str| -> Option<OsString> {
            (name == "CC_x86_64_unknown_linux_gnu").then(|| "ccache clang --target=x86_64".into())
        };
        let ccache = |program: &OsStr| program == "ccache";
        assert_eq!(cross_c_compiler(target, &env, &ccache), os("ccache"));
        assert_eq!(cross_c_compiler(target, &env, &gcc_only), None, "the named one only");
        let target_cc =
            |name: &str| -> Option<OsString> { (name == "TARGET_CC").then(|| "/opt/cc".into()) };
        let opt = |program: &OsStr| program == "/opt/cc";
        assert_eq!(cross_c_compiler(target, &target_cc, &opt), os("/opt/cc"));
    }

    /// A Linux arm64 builder: both Linux targets and one Apple target installed.
    fn linux_arm64() -> Toolchain {
        toolchain(
            "aarch64-unknown-linux-gnu",
            &["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu", "aarch64-apple-darwin"],
        )
    }

    /// A Windows x64 host with the ARM64 Windows target and the toolchain file's targets.
    fn windows_x64() -> Toolchain {
        toolchain(
            "x86_64-pc-windows-msvc",
            &[
                "x86_64-pc-windows-msvc",
                "aarch64-pc-windows-msvc",
                "x86_64-unknown-linux-gnu",
                "aarch64-apple-darwin",
            ],
        )
    }

    /// `label: command` for every planned step.
    fn lines(args: &Args, toolchain: &Toolchain) -> Vec<String> {
        plan(args, toolchain)
            .iter()
            .map(|planned| format!("{}: {}", planned.label, planned.command_line()))
            .collect()
    }

    /// A step runner that returns scripted exit codes per step label and records what it ran.
    struct FakeRunner {
        fail: Vec<(&'static str, i32)>,
        ran: Vec<String>,
    }

    impl Runner for FakeRunner {
        fn run(&mut self, planned: &Planned) -> i32 {
            self.ran.push(planned.label.clone());
            self.fail.iter().find(|(label, _)| *label == planned.label).map_or(0, |&(_, c)| c)
        }
    }

    fn run_with(
        fail: &[(&'static str, i32)],
        args: &Args,
        toolchain: &Toolchain,
    ) -> (FakeRunner, Outcome, String) {
        let mut runner = FakeRunner { fail: fail.to_vec(), ran: Vec::new() };
        let mut out = Vec::new();
        let outcome = execute(&plan(args, toolchain), &mut runner, &mut out)
            .expect("writing to a Vec cannot fail");
        write_summary(&outcome, &args.skip, Duration::from_secs(2), &mut out)
            .expect("writing to a Vec cannot fail");
        (runner, outcome, String::from_utf8(out).expect("the output is UTF-8"))
    }

    #[test]
    fn the_default_gate_is_the_common_gates_in_order() {
        let lines = lines(&Args::default(), &linux_arm64());
        assert_eq!(
            lines[..4],
            [
                "fmt: cargo fmt --all --check",
                "hygiene: cargo xtask hygiene",
                "clippy: cargo clippy --all-targets -- -D warnings",
                "nextest: cargo nextest run --profile ci --no-tests=warn",
            ]
        );
        assert_eq!(
            lines.last().map(String::as_str),
            Some("deny: cargo deny check licenses advisories bans sources")
        );
        let checks = lines.iter().filter(|line| line.starts_with("check ")).count();
        assert_eq!(checks, TARGETS.len(), "one compile check line per target: {lines:?}");
        assert!(
            lines.contains(
                &"check x86_64-unknown-linux-gnu: cargo check --target x86_64-unknown-linux-gnu"
                    .to_string()
            )
        );
    }

    #[test]
    fn targets_the_host_cannot_check_are_skipped_with_a_reason() {
        let lines = lines(&Args::default(), &linux_arm64());
        let find = |target: &str| {
            lines.iter().find(|l| l.starts_with(&format!("check {target}: "))).expect("a line")
        };
        assert!(find("aarch64-unknown-linux-gnu").contains("skipped: the host target"));
        assert!(
            find("x86_64-pc-windows-msvc")
                .contains("skipped: its C dependencies need that platform")
        );
        assert!(
            find("aarch64-pc-windows-msvc")
                .contains("skipped: its C dependencies need that platform")
        );
        let mac = toolchain("aarch64-apple-darwin", &["aarch64-apple-darwin"]);
        assert!(mac.skip_reason("x86_64-pc-windows-msvc").is_some());
        assert!(
            mac.skip_reason("x86_64-apple-darwin")
                .is_some_and(|r| r.contains("rustup target add x86_64-apple-darwin"))
        );
    }

    /// A Linux builder checks the Apple target for the crates that build there, and says what it
    /// leaves out; a crate named with `-p` that cannot be checked is dropped, not tried.
    #[test]
    fn a_linux_host_checks_apple_targets_without_the_crates_that_need_apples_toolchain() {
        let all = lines(&Args::default(), &linux_arm64());
        let line = all.iter().find(|l| l.starts_with("check aarch64-apple-darwin: ")).unwrap();
        assert!(line.contains("--workspace"), "{line}");
        for excluded in ["consoled", "console-store", "console-terminal", "console-ui"] {
            assert!(line.contains(&format!("--exclude {excluded} ")), "{excluded}: {line}");
        }
        assert!(line.ends_with("--target aarch64-apple-darwin"), "{line}");
        // The other Apple target is not installed on that builder: skipped with its reason.
        let other = all.iter().find(|l| l.starts_with("check x86_64-apple-darwin: ")).unwrap();
        assert!(other.contains("rustup target add x86_64-apple-darwin"), "{other}");

        let args = parse(&["-p", "console-domain", "-p", "consoled", "-p", "console-client"])
            .expect("valid arguments");
        let line = lines(&args, &linux_arm64())
            .into_iter()
            .find(|l| l.starts_with("check aarch64-apple-darwin: "))
            .unwrap();
        assert_eq!(
            line,
            "check aarch64-apple-darwin: cargo check -p console-domain -p console-client --target aarch64-apple-darwin"
        );
        let planned = plan(&Args::default(), &linux_arm64());
        let apple = planned.iter().find(|p| p.label == "check aarch64-apple-darwin").unwrap();
        assert_eq!(apple.note, Some(APPLE_EXCLUSION_NOTE));
    }

    #[test]
    fn a_windows_host_checks_only_the_other_windows_target() {
        let toolchain = windows_x64();
        assert_eq!(toolchain.skip_reason("aarch64-pc-windows-msvc"), None);
        assert!(toolchain.skip_reason("x86_64-unknown-linux-gnu").is_some());
        assert!(
            toolchain
                .skip_reason("aarch64-apple-darwin")
                .is_some_and(|r| r.contains("C dependencies"))
        );
        assert!(
            toolchain
                .skip_reason("x86_64-pc-windows-msvc")
                .is_some_and(|r| r.contains("host target"))
        );
    }

    #[test]
    fn an_unknown_host_skips_every_compile_check() {
        let none = Toolchain::default();
        for target in TARGETS {
            assert!(none.skip_reason(target).is_some(), "{target}");
        }
    }

    #[test]
    fn packages_scope_clippy_nextest_and_checks_only() {
        let args = parse(&["-p", "console-domain", "--package", "console-protocol"])
            .expect("valid arguments");
        let lines = lines(&args, &linux_arm64());
        for expected in [
            "clippy: cargo clippy -p console-domain -p console-protocol --all-targets -- -D warnings",
            "nextest: cargo nextest run -p console-domain -p console-protocol --profile ci --no-tests=warn",
            "check x86_64-unknown-linux-gnu: cargo check -p console-domain -p console-protocol --target x86_64-unknown-linux-gnu",
            "fmt: cargo fmt --all --check",
        ] {
            assert!(lines.iter().any(|line| line == expected), "{expected}\n{lines:#?}");
        }
    }

    #[test]
    fn gui_adds_the_gpui_crates_once() {
        let args = parse(&["--gui"]).expect("valid arguments");
        assert_eq!(scope(&args), ["-p", "console-ui", "-p", "console-gui", "-p", "console"]);

        let args =
            parse(&["-p", "console", "-p", "console-client", "--gui"]).expect("valid arguments");
        assert_eq!(
            scope(&args),
            ["-p", "console", "-p", "console-client", "-p", "console-ui", "-p", "console-gui"]
        );
        assert!(lines(&args, &linux_arm64())[2].starts_with(
            "clippy: cargo clippy -p console -p console-client -p console-ui -p console-gui "
        ));
    }

    /// `ci --gui` lints `console-ui` with its frame timer too (feature `profile`), which no
    /// other step builds.
    #[test]
    fn gui_lints_the_frame_timer() {
        let profile = "clippy profile: cargo clippy -p console-ui --features profile --all-targets -- -D warnings";
        for args in [&["--gui"][..], &["-p", "console-ui"]] {
            let all = lines(&parse(args).unwrap(), &linux_arm64());
            let at = all.iter().position(|line| line == profile).expect(profile);
            assert!(all[at - 1].starts_with("clippy: "), "{all:#?}");
        }
        let plain = lines(&parse(&[]).unwrap(), &linux_arm64());
        assert!(!plain.iter().any(|line| line.starts_with("clippy profile")), "{plain:#?}");
    }

    /// `ci --gui` builds the daemon and the session host the GUI crates' end-to-end tests start
    /// beside `console` (`tests/show.rs`), and runs only the tests of the packages in scope.
    #[test]
    fn gui_tests_build_the_programs_the_end_to_end_tests_start() {
        let args = parse(&["--gui"]).expect("valid arguments");
        let all = lines(&args, &linux_arm64());
        let nextest = all.iter().find(|l| l.starts_with("nextest: ")).unwrap();
        assert_eq!(
            nextest,
            "nextest: cargo nextest run -p console-ui -p console-gui -p console -p consoled \
             -p console-host -E package(console-ui) | package(console-gui) | package(console) \
             --profile ci --no-tests=warn"
        );
        // Clippy keeps to the scope: the default gate covers the daemon and the host.
        let clippy = all.iter().find(|l| l.starts_with("clippy: ")).unwrap();
        assert!(!clippy.contains("consoled"), "{clippy}");
        // Without --gui the test step is unchanged.
        let plain = lines(&parse(&[]).unwrap(), &linux_arm64());
        assert!(plain.contains(&"nextest: cargo nextest run --profile ci --no-tests=warn".into()));
        // A program already named is not named twice.
        let named = parse(&["-p", "consoled", "--gui"]).unwrap();
        let nextest =
            lines(&named, &linux_arm64()).into_iter().find(|l| l.starts_with("nextest: ")).unwrap();
        assert_eq!(nextest.matches("-p consoled").count(), 1, "{nextest}");
        assert!(nextest.contains(
            "package(consoled) | package(console-ui) | package(console-gui) | package(console)"
        ));
    }

    /// On a Linux builder the GPUI crates' C libraries are the builder's architecture only, and
    /// an Apple check of crates that all need Apple's toolchain would check the default members
    /// instead: both are left out with their reasons. The CLI (no GPUI) is checked for both.
    #[test]
    fn gui_cross_checks_leave_out_what_the_host_cannot_build() {
        let gpui = parse(&["-p", "console-ui", "-p", "console-gui"]).unwrap();
        let all = lines(&gpui, &linux_arm64());
        let x64 = all.iter().find(|l| l.starts_with("check x86_64-unknown-linux-gnu: ")).unwrap();
        assert_eq!(
            x64,
            &format!("check x86_64-unknown-linux-gnu: skipped: {LINUX_CROSS_GUI_SKIP}")
        );
        let apple = all.iter().find(|l| l.starts_with("check aarch64-apple-darwin: ")).unwrap();
        assert_eq!(
            apple,
            &format!("check aarch64-apple-darwin: skipped: {APPLE_ALL_EXCLUDED_SKIP}")
        );
        // The GUI scope: the CLI is checked for the other Linux and for Apple, noted.
        let gui = parse(&["--gui"]).unwrap();
        let planned = plan(&gui, &linux_arm64());
        let x64 = planned.iter().find(|p| p.label == "check x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(x64.command_line(), "cargo check -p console --target x86_64-unknown-linux-gnu");
        assert_eq!(x64.note, Some(LINUX_CROSS_GUI_NOTE));
        let apple = planned.iter().find(|p| p.label == "check aarch64-apple-darwin").unwrap();
        assert_eq!(apple.command_line(), "cargo check -p console --target aarch64-apple-darwin");
        // With other packages named, those are checked and the GPUI crates left out, noted.
        let mixed = parse(&["-p", "console-domain", "--gui"]).unwrap();
        let planned = plan(&mixed, &linux_arm64());
        let x64 = planned.iter().find(|p| p.label == "check x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(
            x64.command_line(),
            "cargo check -p console-domain -p console --target x86_64-unknown-linux-gnu"
        );
        assert_eq!(x64.note, Some(LINUX_CROSS_GUI_NOTE));
        let apple = planned.iter().find(|p| p.label == "check aarch64-apple-darwin").unwrap();
        assert_eq!(
            apple.command_line(),
            "cargo check -p console-domain -p console --target aarch64-apple-darwin"
        );
        // Without the GUI crates nothing changes: the default members are cross-checked.
        let plain = lines(&parse(&[]).unwrap(), &linux_arm64());
        assert!(plain.contains(
            &"check x86_64-unknown-linux-gnu: cargo check --target x86_64-unknown-linux-gnu".into()
        ));
        // A Windows host checks the GUI crates for ARM64 Windows as before (no C libraries).
        let windows = lines(&gui, &windows_x64());
        assert!(windows.contains(
            &"check aarch64-pc-windows-msvc: cargo check -p console-ui -p console-gui -p console --target aarch64-pc-windows-msvc"
                .into()
        ));
    }

    #[test]
    fn skip_removes_steps_and_keeps_the_order() {
        let args = parse(&["--skip", "deny", "--skip", "fmt", "--skip", "check"])
            .expect("valid arguments");
        let steps: Vec<Step> =
            plan(&args, &linux_arm64()).iter().map(|planned| planned.step).collect();
        assert_eq!(steps, [Step::Hygiene, Step::Clippy, Step::Nextest]);
    }

    #[test]
    fn unknown_steps_and_flags_are_rejected() {
        assert!(parse(&["--skip", "lint"]).is_err());
        assert!(parse(&["--release"]).is_err());
        assert!(parse(&["-p"]).is_err());
    }

    #[test]
    fn a_passing_gate_runs_every_runnable_step_and_exits_zero() {
        let (runner, outcome, text) = run_with(&[], &Args::default(), &linux_arm64());
        assert_eq!(
            runner.ran,
            [
                "fmt",
                "hygiene",
                "clippy",
                "nextest",
                "check x86_64-unknown-linux-gnu",
                "check aarch64-apple-darwin",
                "deny"
            ]
        );
        assert_eq!(outcome.exit_code(), 0);
        assert!(
            text.contains("ci: check aarch64-unknown-linux-gnu: skipped (the host target"),
            "{text}"
        );
        assert!(text.ends_with("ci: passed in 2.0s\n"), "{text}");
    }

    #[test]
    fn a_failing_step_does_not_stop_the_later_steps() {
        let (runner, outcome, text) = run_with(
            &[("clippy", 101), ("deny", 4), ("check x86_64-unknown-linux-gnu", 101)],
            &Args::default(),
            &linux_arm64(),
        );
        assert!(runner.ran.contains(&"nextest".to_string()), "later steps must run");
        assert_eq!(runner.ran.last().map(String::as_str), Some("deny"));
        assert_eq!(outcome.exit_code(), 101, "the first failure's code");
        assert!(text.contains("ci: fmt: ok in "), "{text}");
        assert!(text.contains("ci: clippy: FAILED (exit code 101) in "), "{text}");
        assert!(text.contains("ci: deny: FAILED (exit code 4) in "), "{text}");
        assert!(
            text.ends_with(
                "ci: FAILED: clippy, check x86_64-unknown-linux-gnu, deny (exit code 101) after 2.0s\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_failure_in_the_last_step_fails_the_gate() {
        let (_, outcome, _) = run_with(&[("deny", 1)], &Args::default(), &linux_arm64());
        assert_eq!(outcome.exit_code(), 1);
    }

    #[test]
    fn a_skipped_failing_step_does_not_fail_the_gate() {
        let args = parse(&["--skip", "nextest"]).expect("valid arguments");
        let (runner, outcome, text) = run_with(&[("nextest", 100)], &args, &linux_arm64());
        assert!(!runner.ran.contains(&"nextest".to_string()));
        assert_eq!(outcome.exit_code(), 0);
        assert!(text.contains("skipped (--skip nextest)\n"), "{text}");
    }

    #[test]
    fn a_command_that_cannot_start_fails_its_step() {
        let mut runner = CargoRunner {
            cargo: OsString::from("console-xtask-no-such-program"),
            root: hygiene::workspace_root(),
        };
        let planned = Planned {
            step: Step::Fmt,
            label: "fmt".to_string(),
            action: Action::Cargo(vec!["fmt".to_string()]),
            note: None,
        };
        assert_eq!(runner.run(&planned), CANNOT_RUN);
    }
}
