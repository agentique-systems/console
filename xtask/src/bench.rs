//! `cargo xtask bench`: the performance gate (spec §1.5, §15.1 "Performance gates").
//!
//! Runs every registered benchmark on the **reference builder** of a platform and judges the
//! results against `benchmarks/baselines/<os>/` with the 10 % rule of `console-benchmarks`.
//! Benchmarks never run on a developer's PC (COMMON.md): this command is a front end of
//! `cargo xtask remote run`, which it starts as a child process of this binary, so it takes
//! the same AWS profile, budget guard, and builder lifecycle.
//!
//! * **The command.** One `cargo bench` for the bench targets of `console-benchmarks`
//!   (codec, local endpoint), `console-host` (M-04 through a session host), `console-kernel`
//!   (M-05 per shell), and `console-terminal` (emulator throughput). Every target gets the same
//!   `--run-id`, judges its own metrics on the builder, and writes its results below
//!   `target/criterion/`, which `remote run` brings back.
//! * **M-05 end to end (Windows and Linux).** `console-benchmarks`' test target `m05e2e` needs
//!   session hosts started detached, which `cargo bench`'s job object forbids on Windows, so a
//!   second remote command on a second reference builder runs it with `--direct-nextest`
//!   ([`e2e_remote_args`]), on Linux the same way; its results and baselines join those of the
//!   first. It measures the shells the platform has: PowerShell 7, Windows PowerShell and Git
//!   Bash on Windows; bash, zsh, fish and PowerShell 7 on Linux.
//! * **The reference builder.** One fixed instance type per OS ([`reference_type`]), never
//!   shared with another run while it measures (`remote run --instance-type <type>
//!   --exclusive`). The type is part of every result through the machine facts the results
//!   record, so a baseline taken on another type is refused by the gate.
//! * **Results.** `benchmarks/results/<os>/` (git-ignored) holds the result files of the last
//!   run. With `--save-baseline` the builder stores the run as baselines instead of judging
//!   it, and this command copies them into `benchmarks/baselines/<os>/` for review and commit.
//! * **Exit status.** That of the remote command: non-zero when a metric regressed by more than
//!   10 %, could not be measured, or could not be compared.
//! * **M-08 runs alone** (`--metric M-08`): the output flood goes through the real daemon and
//!   session hosts, which must start detached, so it is the test `console-benchmarks/tests/
//!   flood.rs` run by `cargo-nextest` directly (`remote run --direct-nextest`), in the bench
//!   profile, after the `consoled` and `console-host` binaries of that profile are built. Its
//!   stores go on a new, empty volume of the builder (`remote run --scratch-volume`), not on the
//!   root volume, which a new builder restores lazily from its image. It writes its results and
//!   baseline candidates where the bench targets do.

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, bail};

use crate::remote::Os;

/// The reference instance type of a platform: same family as the builders of that platform
/// (`remote prices`), on demand or spot, but always this type.
///
/// Graviton vCPUs are whole cores, which keeps the arm64 numbers steadier than SMT siblings;
/// the Windows type is the newest of the x86_64 family the Windows builders use.
pub fn reference_type(os: Os) -> Option<&'static str> {
    match os {
        Os::LinuxArm64 => Some("c7g.4xlarge"),
        Os::Windows => Some("c7i.2xlarge"),
        Os::LinuxX64 => None,
    }
}

/// Arguments for `cargo xtask bench`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// Platform to measure on. Default: `windows` on a Windows PC, else `linux-arm64`.
    #[arg(long, value_enum)]
    os: Option<Os>,
    /// Measure only this metric, or every metric below this prefix (`M-04`, `vt.throughput`).
    /// Repeatable. Default: every registered metric.
    #[arg(long = "metric", value_name = "ID")]
    metrics: Vec<String>,
    /// Store the run as the baselines of this platform instead of judging it: they are copied
    /// into `benchmarks/baselines/<os>/`. Measured on the reference builder, so they state
    /// quiet conditions.
    #[arg(long)]
    save_baseline: bool,
    /// Slow one metric down on purpose, `<metric>=<nanoseconds>` per timed operation, to show
    /// that the gate fails for that metric only. Read by the benchmark code only.
    #[arg(long, value_name = "METRIC=NS")]
    slow: Option<String>,
    /// AWS CLI profile (as for `remote`).
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,
    /// AWS region (as for `remote`).
    #[arg(long, value_name = "REGION")]
    region: Option<String>,
}

/// The bench targets of one `cargo bench` command, and the emulator library they use.
const PACKAGES: [&str; 4] =
    ["console-benchmarks", "console-host", "console-kernel", "console-terminal"];
/// The bench targets: the driver is `harness = false` in each, so no libtest target may be run.
const TARGETS: [&str; 4] = ["suite", "m04", "m05", "vt"];

/// The metric family that runs on its own ([`flood_args`]).
const FLOOD: &str = "M-08";

/// The flood's scratch volume, in GiB (`remote run --scratch-volume`): its stores keep at most
/// about 600 MB at a time (the 500 MB surface budget, the database, the stages' 64 MB).
const FLOOD_SCRATCH_GIB: &str = "20";

/// The end-to-end M-05's scratch volume, in GiB: its stores are a few MB. On the root volume,
/// restored lazily from the builder's image, a store's commits met blocks not restored yet and
/// took up to 140 ms (M3-19), against at most 20 ms on a scratch volume.
const E2E_SCRATCH_GIB: &str = "5";

/// Whether `id` selects the flood's metrics: `M-08` or an ID below it.
fn is_flood(id: &str) -> bool {
    id == FLOOD || id.strip_prefix(FLOOD).is_some_and(|rest| rest.starts_with('.'))
}

/// Whether `id` is usable as a `--metric` value: ASCII letters, digits, `.`, `_`, `-`.
fn valid_metric(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether `value` is `<metric>=<ns>[,<metric>=<ns>…]`.
fn valid_slowdown(value: &str) -> bool {
    value.split(',').all(|entry| {
        entry.split_once('=').is_some_and(|(id, ns)| valid_metric(id) && ns.parse::<u64>().is_ok())
    })
}

impl Args {
    fn os(&self) -> Os {
        self.os.unwrap_or(if cfg!(windows) { Os::Windows } else { Os::LinuxArm64 })
    }

    fn check(&self) -> anyhow::Result<()> {
        if reference_type(self.os()).is_none() {
            bail!(
                "there is no reference builder for {}: use windows or linux-arm64",
                self.os().name()
            );
        }
        for id in &self.metrics {
            if !valid_metric(id) {
                bail!("--metric {id:?}: letters, digits, '.', '_' and '-' only");
            }
        }
        if let Some(slow) = &self.slow
            && !valid_slowdown(slow)
        {
            bail!("--slow {slow:?} is not <metric>=<nanoseconds>");
        }
        if self.save_baseline && self.slow.is_some() {
            bail!("--slow cannot be combined with --save-baseline: a slowed run is not a baseline");
        }
        if self.flood() {
            if self.metrics.iter().any(|id| !is_flood(id)) {
                bail!("--metric {FLOOD} runs alone: it is a test of its own (see bench.md)");
            }
            if self.slow.is_some() {
                bail!("--slow does not apply to {FLOOD}");
            }
        }
        Ok(())
    }

    /// Whether the run measures the flood (M-08), which runs alone.
    fn flood(&self) -> bool {
        self.metrics.iter().any(|id| is_flood(id))
    }
}

/// The arguments of `xtask remote …` that run the flood test (M-08) on the reference builder:
/// `cargo-nextest` directly, so that its session hosts start detached, in the bench profile,
/// after building the binaries it starts.
fn flood_args(args: &Args) -> Vec<String> {
    let os = args.os();
    let mut out: Vec<String> = vec!["remote".to_owned()];
    if let Some(profile) = &args.profile {
        out.extend(["--profile".to_owned(), profile.clone()]);
    }
    if let Some(region) = &args.region {
        out.extend(["--region".to_owned(), region.clone()]);
    }
    out.extend(
        [
            "run",
            "--os",
            os.name(),
            "--wp",
            "bench",
            "--exclusive",
            "--instance-type",
            reference_type(os).unwrap_or_default(),
            // The flood's stores go on a new, empty volume (`CONSOLE_SCRATCH_DIR`): the root
            // volume of a new builder is restored lazily from its image, and writes that wait
            // for that made the flood's chunk flushes take up to a second.
            "--scratch-volume",
            FLOOD_SCRATCH_GIB,
            "--direct-nextest",
            "--prepare",
            "build --profile bench -p consoled -p console-host",
            "--",
            "nextest",
            "run",
            "--cargo-profile",
            "bench",
            "--profile",
            "ci",
            "--no-capture",
            "-p",
            "console-benchmarks",
            "--features",
            "console-benchmarks/flood",
            "--test",
            "flood",
        ]
        .map(str::to_owned),
    );
    out
}

/// The arguments of `xtask remote …` that run the benchmarks with run ID `run_id`.
fn remote_args(args: &Args, run_id: &str) -> Vec<String> {
    if args.flood() {
        return flood_args(args);
    }
    let os = args.os();
    let mut out: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| out.extend(items.iter().map(|s| (*s).to_owned()));
    push(&["remote"]);
    if let Some(profile) = &args.profile {
        push(&["--profile", profile]);
    }
    if let Some(region) = &args.region {
        push(&["--region", region]);
    }
    push(&["run", "--os", os.name(), "--wp", "bench", "--exclusive", "--instance-type"]);
    push(&[reference_type(os).unwrap_or_default()]);
    push(&["--", "bench"]);
    for package in PACKAGES {
        push(&["-p", package]);
    }
    push(&["--no-fail-fast"]);
    for target in TARGETS {
        push(&["--bench", target]);
    }
    // The contract harness fetches the shells it lacks only on a builder that says so.
    push(&["--config", "env.CK_REMOTE_BUILDER='1'"]);
    if let Some(slow) = &args.slow {
        push(&["--config", &format!("env.CONSOLE_BENCH_SLOWDOWN='{slow}'")]);
    }
    push(&["--", "--run-id", run_id]);
    for metric in &args.metrics {
        push(&["--metric", metric]);
    }
    if args.save_baseline {
        push(&["--save-baseline", "quiet"]);
    }
    out
}

/// The arguments of the second `xtask remote …` command of a Windows run: the end-to-end M-05
/// scenarios of `console-benchmarks` under `cargo-nextest`, which takes its arguments for the
/// suite's driver from `CONSOLE_BENCH_ARGS`.
fn e2e_remote_args(args: &Args, run_id: &str) -> Vec<String> {
    let os = args.os();
    let mut out: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| out.extend(items.iter().map(|s| (*s).to_owned()));
    push(&["remote"]);
    if let Some(profile) = &args.profile {
        push(&["--profile", profile]);
    }
    if let Some(region) = &args.region {
        push(&["--region", region]);
    }
    push(&["run", "--os", os.name(), "--wp", "bench", "--exclusive", "--instance-type"]);
    push(&[reference_type(os).unwrap_or_default()]);
    push(&["--scratch-volume", E2E_SCRATCH_GIB, "--direct-nextest", "--", "nextest", "run"]);
    for package in ["console-benchmarks", "consoled", "console-host"] {
        push(&["-p", package]);
    }
    // Optimised like the `cargo bench` targets, one scenario at a time (`--no-capture`), in the
    // `ci` profile: a Prompt-level shell's 130 samples take longer than the default 120 s.
    push(&["--cargo-profile", "bench", "--profile", "ci", "--no-capture"]);
    push(&["-E", "binary(m05e2e)", "--no-fail-fast"]);
    let mut bench = format!("--bench;--run-id;{run_id}");
    for metric in &args.metrics {
        bench.push_str(&format!(";--metric;{metric}"));
    }
    if args.save_baseline {
        bench.push_str(";--save-baseline;quiet");
    }
    push(&["--config", &format!("env.CONSOLE_BENCH_ARGS='{bench}'")]);
    if let Some(slow) = &args.slow {
        push(&["--config", &format!("env.CONSOLE_BENCH_SLOWDOWN='{slow}'")]);
    }
    out
}

/// Whether this invocation also runs the end-to-end M-05 scenarios: when no metric is chosen or
/// one at or below `M-05` is (every platform with a reference builder).
fn runs_e2e(args: &Args) -> bool {
    args.metrics.is_empty()
        || args
            .metrics
            .iter()
            .any(|m| "M-05.e2e".starts_with(m.as_str()) || m.starts_with("M-05.e2e"))
}

/// A run ID for the bench targets of one invocation.
fn new_run_id() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    format!("bench-{seconds}")
}

/// The `*.json` files directly in `dir`, sorted.
fn json_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Copies the result files of the run in `run_dir` (the download of `remote run`) into
/// `results` (replacing what a previous run left there when `clear`), and, when the run saved baselines,
/// those into `baselines` (adding to or replacing files of the same metric, so a run of a few
/// metrics updates only those). Returns the number of results and of baselines copied.
fn collect(
    run_dir: &Path,
    results: &Path,
    baselines: &Path,
    saved: bool,
    clear: bool,
) -> anyhow::Result<(usize, usize)> {
    let measured = run_dir.join("criterion").join("console-bench");
    let files = if measured.is_dir() { json_files(&measured)? } else { Vec::new() };
    if clear && results.is_dir() {
        for old in json_files(results)? {
            fs::remove_file(&old).with_context(|| format!("removing {}", old.display()))?;
        }
    }
    if !files.is_empty() {
        fs::create_dir_all(results)?;
    }
    for file in &files {
        let name = file.file_name().context("a result file without a name")?;
        fs::copy(file, results.join(name))?;
    }
    let mut stored = 0;
    if saved {
        let from = run_dir.join("criterion").join("console-baseline");
        let files = if from.is_dir() { json_files(&from)? } else { Vec::new() };
        if files.is_empty() {
            bail!("the run stored no baselines (see its log)");
        }
        fs::create_dir_all(baselines)?;
        for file in &files {
            let name = file.file_name().context("a baseline file without a name")?;
            fs::copy(file, baselines.join(name))?;
            stored += 1;
        }
    }
    Ok((files.len(), stored))
}

/// Starts `xtask remote <args>` as a child process, prints its output, and returns its exit code
/// and the ID of the run (its first line names the run's directory below target/remote/).
fn stream_remote(
    exe: &Path,
    root: &Path,
    remote_args: &[String],
) -> anyhow::Result<(i32, Option<String>)> {
    let mut child = Command::new(exe)
        .current_dir(root)
        .args(remote_args)
        .stdout(Stdio::piped())
        .spawn()
        .context("starting `xtask remote run`")?;
    let mut remote_run: Option<String> = None;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            if remote_run.is_none()
                && let Some(rest) = line.strip_prefix("run ")
                && let Some((id, _)) = rest.split_once(':')
            {
                remote_run = Some(id.to_owned());
            }
            println!("{line}");
        }
    }
    let status = child.wait()?;
    Ok((status.code().unwrap_or(1), remote_run))
}

/// Whether the `cargo bench` command has anything to measure: no metric is chosen, or one is
/// that the end-to-end scenarios do not own.
fn runs_cargo_bench(args: &Args) -> bool {
    args.metrics.is_empty() || args.metrics.iter().any(|m| !m.starts_with("M-05.e2e"))
}

/// Runs `cargo xtask bench`.
pub fn run(args: Args) -> anyhow::Result<()> {
    args.check()?;
    // The checkout this command runs in, as for `remote run`: a copy of this binary run from a
    // worktree measures that worktree's `HEAD`, not the checkout it was built from.
    let root = crate::remote::checkout_root().unwrap_or_else(crate::hygiene::workspace_root);
    let os = args.os();
    let run_id = new_run_id();
    let exe = std::env::current_exe().context("the path of this program")?;
    println!(
        "bench {run_id}: {} on a reference builder ({})",
        os.name(),
        reference_type(os).unwrap_or_default()
    );
    let mut commands = Vec::new();
    if runs_cargo_bench(&args) {
        commands.push(remote_args(&args, &run_id));
    }
    if runs_e2e(&args) {
        commands.push(e2e_remote_args(&args, &run_id));
    }
    let results = root.join("benchmarks").join("results").join(os.name());
    let baselines = root.join("benchmarks").join("baselines").join(os.name());
    let mut failed = 0;
    // Every command runs before any baseline is written: `remote run` refuses a checkout with
    // uncommitted changes, and saved baselines are changes.
    let mut runs = Vec::new();
    for command in &commands {
        let (code, remote_run) = stream_remote(&exe, &root, command)?;
        let Some(remote_run) = remote_run else {
            bail!("`xtask remote run` printed no run ID (exit status {code})");
        };
        runs.push((code, remote_run));
    }
    for (index, (code, remote_run)) in runs.into_iter().enumerate() {
        let run_dir = root.join("target").join("remote").join(&remote_run);
        // The first command's results replace the last invocation's; the second adds to them.
        let saved = args.save_baseline && code == 0;
        match collect(&run_dir, &results, &baselines, saved, index == 0) {
            Ok((measured, stored)) => {
                println!("results: {measured} file(s) in {}", results.display());
                if stored > 0 {
                    println!(
                        "baselines: {stored} file(s) in {}: review the diff and commit",
                        baselines.display()
                    );
                }
            }
            Err(e) => {
                eprintln!("bench: {e:#}");
                failed = if code == 0 { 1 } else { code };
            }
        }
        if code != 0 {
            failed = code;
        }
    }
    if failed != 0 {
        std::process::exit(failed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Args {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: Args,
        }
        Wrapper::try_parse_from(std::iter::once("bench").chain(list.iter().copied()))
            .map(|w| w.args)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn the_remote_command_runs_every_bench_target_on_the_reference_builder() {
        let a = args(&["--os", "linux-arm64"]);
        let out = remote_args(&a, "bench-1");
        let line = out.join(" ");
        assert!(
            line.starts_with(
                "remote run --os linux-arm64 --wp bench --exclusive --instance-type c7g.4xlarge -- bench"
            ),
            "{line}"
        );
        for package in PACKAGES {
            assert!(line.contains(&format!("-p {package}")), "{line}");
        }
        assert!(line.contains("--no-fail-fast --bench suite"), "{line}");
        assert!(!line.contains("--features"), "{line}");
        assert!(line.contains("--bench suite --bench m04 --bench m05 --bench vt"), "{line}");
        assert!(line.contains("--config env.CK_REMOTE_BUILDER='1'"), "{line}");
        assert!(line.ends_with("-- --run-id bench-1"), "{line}");
        // Never a release build (COMMON.md): `cargo bench` is already optimised.
        assert!(!line.contains("--release"));
    }

    #[test]
    fn the_flood_runs_alone_through_nextest_in_the_bench_profile() {
        let a = args(&["--os", "windows", "--metric", "M-08"]);
        a.check().unwrap();
        let out = remote_args(&a, "bench-3");
        let line = out.join(" ");
        assert!(
            line.starts_with(
                "remote run --os windows --wp bench --exclusive --instance-type c7i.2xlarge --scratch-volume 20 --direct-nextest --prepare"
            ),
            "{line}"
        );
        assert!(out.contains(&"build --profile bench -p consoled -p console-host".to_owned()));
        assert!(line.ends_with(
            "-- nextest run --cargo-profile bench --profile ci --no-capture -p console-benchmarks --features console-benchmarks/flood --test flood"
        ));
        assert!(!line.contains("--release"));
        assert!(out.iter().all(|word| !word.contains('"')), "{out:?}");
        assert!(args(&["--metric", "M-08.flood.ingest", "--save-baseline"]).check().is_ok());
        for bad in [
            &["--metric", "M-08", "--metric", "M-04"][..],
            &["--metric", "M-08", "--slow", "M-08.flood.ingest=5"],
        ] {
            assert!(args(bad).check().is_err(), "{bad:?} was accepted");
        }
        assert!(!args(&["--metric", "M-080"]).flood());
    }

    #[test]
    fn reference_types_are_candidates_that_meet_the_memory_floor() {
        use crate::remote::prices;
        // (type, vCPUs, GiB) as offered by AWS.
        for (os, itype, vcpus, gib) in
            [(Os::LinuxArm64, "c7g.4xlarge", 16, 32), (Os::Windows, "c7i.2xlarge", 8, 16)]
        {
            assert_eq!(reference_type(os), Some(itype));
            assert!(prices::candidates(os).contains(&itype), "{itype} is not a candidate");
            assert!(gib >= prices::memory_floor_gib(os, false, vcpus), "{itype}");
        }
    }

    #[test]
    fn the_windows_reference_type_and_no_double_quotes() {
        let a = args(&["--os", "windows", "--metric", "M-04", "--metric", "vt.throughput.plain"]);
        let out = remote_args(&a, "bench-2");
        let line = out.join(" ");
        assert!(line.contains("--os windows --wp bench --exclusive --instance-type c7i.2xlarge"));
        assert!(line.ends_with("-- --run-id bench-2 --metric M-04 --metric vt.throughput.plain"));
        // `remote run` cannot pass double quotes to Windows PowerShell.
        assert!(out.iter().all(|word| !word.contains('"')), "{out:?}");
    }

    #[test]
    fn saving_and_slowing_pass_through_and_exclude_each_other() {
        let save = remote_args(&args(&["--os", "windows", "--save-baseline"]), "r");
        assert_eq!(&save[save.len() - 2..], ["--save-baseline", "quiet"]);
        let slow = remote_args(&args(&["--slow", "M-05.pwsh=2000000"]), "r");
        assert!(slow.join(" ").contains("--config env.CONSOLE_BENCH_SLOWDOWN='M-05.pwsh=2000000'"));
        let both = args(&["--slow", "M-05.pwsh=1", "--save-baseline"]);
        assert!(both.check().is_err());
        for bad in [
            &["--slow", "M-05.pwsh"][..],
            &["--slow", "M-05.pwsh=fast"],
            &["--metric", "a b"],
            &["--metric", ""],
            &["--os", "linux-x64"],
        ] {
            assert!(args(bad).check().is_err(), "{bad:?} was accepted");
        }
        assert!(
            args(&["--os", "linux-arm64", "--metric", "M-04.codec.encode.key"]).check().is_ok()
        );
    }

    #[test]
    fn the_end_to_end_m05_runs_under_nextest_on_every_reference_platform() {
        let all = args(&["--os", "windows"]);
        assert!(runs_e2e(&all) && runs_cargo_bench(&all));
        let line = e2e_remote_args(&all, "bench-3").join(" ");
        assert!(
            line.starts_with(
                "remote run --os windows --wp bench --exclusive --instance-type c7i.2xlarge \
                 --scratch-volume 5 --direct-nextest -- nextest run -p console-benchmarks \
                 -p consoled -p console-host"
            ),
            "{line}"
        );
        assert!(
            line.contains("--cargo-profile bench --profile ci --no-capture -E binary(m05e2e)"),
            "{line}"
        );
        assert!(line.contains("--config env.CONSOLE_BENCH_ARGS='--bench;--run-id;bench-3'"));
        assert!(!line.contains("--release"));
        let only = args(&["--os", "windows", "--metric", "M-05.e2e.pwsh", "--save-baseline"]);
        assert!(runs_e2e(&only) && !runs_cargo_bench(&only));
        let line = e2e_remote_args(&only, "r").join(" ");
        assert!(line.contains("'--bench;--run-id;r;--metric;M-05.e2e.pwsh;--save-baseline;quiet'"));
        let other = args(&["--os", "windows", "--metric", "M-04"]);
        assert!(!runs_e2e(&other) && runs_cargo_bench(&other));
        // Linux: bash, zsh, fish and PowerShell 7 on the Linux reference builder.
        let linux = args(&["--os", "linux-arm64"]);
        assert!(runs_e2e(&linux) && runs_cargo_bench(&linux));
        let line = e2e_remote_args(&linux, "bench-4").join(" ");
        assert!(
            line.starts_with(
                "remote run --os linux-arm64 --wp bench --exclusive --instance-type c7g.4xlarge \
                 --scratch-volume 5 --direct-nextest -- nextest run -p console-benchmarks \
                 -p consoled -p console-host"
            ),
            "{line}"
        );
        let fish = args(&["--os", "linux-arm64", "--metric", "M-05.e2e.fish"]);
        assert!(runs_e2e(&fish) && !runs_cargo_bench(&fish));
        assert!(!runs_e2e(&args(&["--os", "linux-arm64", "--metric", "M-08"])));
    }

    #[test]
    fn results_replace_the_previous_run_and_baselines_add() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let measured = run.join("criterion").join("console-bench");
        let saved = run.join("criterion").join("console-baseline");
        fs::create_dir_all(&measured).unwrap();
        fs::create_dir_all(&saved).unwrap();
        fs::write(measured.join("M-04.a.json"), "{}").unwrap();
        fs::write(measured.join("notes.txt"), "x").unwrap();
        fs::write(saved.join("M-04.a.json"), "{\"new\":1}").unwrap();
        let results = dir.path().join("results");
        let baselines = dir.path().join("baselines");
        fs::create_dir_all(&results).unwrap();
        fs::write(results.join("old.json"), "{}").unwrap();
        fs::create_dir_all(&baselines).unwrap();
        fs::write(baselines.join("M-04.a.json"), "{\"old\":1}").unwrap();
        fs::write(baselines.join("M-05.b.json"), "{\"keep\":1}").unwrap();

        assert_eq!(collect(&run, &results, &baselines, false, true).unwrap(), (1, 0));
        assert!(!results.join("old.json").exists());
        assert!(results.join("M-04.a.json").is_file());
        assert!(!results.join("notes.txt").exists());
        assert_eq!(fs::read_to_string(baselines.join("M-04.a.json")).unwrap(), "{\"old\":1}");

        assert_eq!(collect(&run, &results, &baselines, true, true).unwrap(), (1, 1));
        assert_eq!(fs::read_to_string(baselines.join("M-04.a.json")).unwrap(), "{\"new\":1}");
        assert_eq!(fs::read_to_string(baselines.join("M-05.b.json")).unwrap(), "{\"keep\":1}");

        // A run that stored nothing is an error, and leaves the baselines alone.
        fs::remove_file(saved.join("M-04.a.json")).unwrap();
        assert!(collect(&run, &results, &baselines, true, true).is_err());
        assert_eq!(fs::read_to_string(baselines.join("M-04.a.json")).unwrap(), "{\"new\":1}");
    }
}
