//! M-05 end to end (spec §1.5: cell submitted → the kernel reports the run started, p95 ≤ 15 ms,
//! program time excluded), through a real daemon and a real session host, for each shell of the
//! platform that has a kernel. Windows: `M-05.e2e.pwsh` (PowerShell 7), `M-05.e2e.winps`
//! (Windows PowerShell 5.1), `M-05.e2e.gitbash` (Git Bash, Prompt level). Linux (and other POSIX
//! hosts): `M-05.e2e.bash`, `M-05.e2e.zsh`, `M-05.e2e.fish` (Prompt level), `M-05.e2e.pwsh`.
//!
//! The method: a daemon of a unique channel starts the shell's session host (the detected
//! profile's launch, as the first run makes it); a client subscribed to the document submits
//! `Write-Output 'm05'` (`echo m05` for the POSIX shells) with `submit_command` and takes the time
//! from just before the request to the delta that carries the run's start. Each sample waits until the
//! kernel is idle again. What is excluded: the program's own run time (the command is trivial and
//! its end is not timed). What is included, unlike the kernel-level `M-05.pwsh` of
//! `console-kernel`: the client's request, the daemon's store thread and kernel manager, the host
//! hop, and the delta back to the subscriber.
//!
//! # Why a test target
//!
//! Session hosts are started detached from the daemon's job (spec §6.3). Inside `cargo bench`'s
//! job object Windows refuses that, so this measurement runs as a test of `cargo nextest`
//! (`remote run --direct-nextest`), which `cargo xtask bench` starts after the `cargo bench`
//! targets. The driver is `console_benchmarks::suite`'s, so results, baselines, and the
//! 10 % gate are those of every other metric; its arguments come from `CONSOLE_BENCH_ARGS`
//! (`;`-separated, set by `cargo xtask bench`). Without it the scenarios only say that they were not run.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use console_benchmarks::suite::{self, Ctx, Group, slowdown, spin};
use console_benchmarks::{BenchResult, Direction, Statistic, Summary};
use console_domain::kernel::{KernelLevel, KernelState, LaunchSpec};
use console_domain::run::RunStatus;
use console_integration_tests::follower::Follower;
use console_integration_tests::harness::{DaemonHarness, STEP, wait_until};
use console_integration_tests::notebook::{
    HostsGuard, Request, host_log, kernel_sessions, seed, start_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::pb;
use console_protocol::common::WireId;
use console_protocol::common::handshake::ClientKind;

/// Untimed runs, timed runs per repeat, and repeats: fixed, never calibrated.
const WARMUP: usize = 10;
const SAMPLES: usize = 40;
const REPEATS: usize = 3;

/// How long one shell's scenario may take in all before it stops and shows the host's log:
/// `xtask bench` runs it in nextest's `ci` profile, which ends a test at 180 s without a word. A
/// Prompt-level run takes about a second from submit to an idle kernel (fish, M3-05), so its
/// 130 samples take longer than the default profile's 120 s.
const SAMPLES_LIMIT: Duration = Duration::from_secs(170);

/// A shell: the metric, its profile, its name, the command that prints one word, and the level
/// its profile runs it at.
struct Shell {
    metric: &'static str,
    profile: &'static str,
    name: &'static str,
    command: &'static str,
    level: KernelLevel,
}

/// Every shell measured on some platform; a machine measures those it detects with the level
/// expected here (`host:pwsh` on Windows and on Linux).
const SHELLS: [Shell; 6] = [
    Shell {
        metric: "M-05.e2e.pwsh",
        profile: "host:pwsh",
        name: "PowerShell 7",
        command: "Write-Output 'm05'",
        level: KernelLevel::Full,
    },
    Shell {
        metric: "M-05.e2e.winps",
        profile: "host:powershell",
        name: "Windows PowerShell 5.1",
        command: "Write-Output 'm05'",
        level: KernelLevel::Full,
    },
    Shell {
        metric: "M-05.e2e.gitbash",
        profile: "host:git-bash",
        name: "Git Bash (Prompt level)",
        command: "echo m05",
        level: KernelLevel::Prompt,
    },
    Shell {
        metric: "M-05.e2e.bash",
        profile: "host:bash",
        name: "bash",
        command: "echo m05",
        level: KernelLevel::Full,
    },
    Shell {
        metric: "M-05.e2e.zsh",
        profile: "host:zsh",
        name: "zsh",
        command: "echo m05",
        level: KernelLevel::Full,
    },
    Shell {
        metric: "M-05.e2e.fish",
        profile: "host:fish",
        name: "fish (Prompt level)",
        command: "echo m05",
        level: KernelLevel::Prompt,
    },
];

/// The launch the first run gives the detected profile of `shell`, when this machine has it at
/// the level expected (bash on Windows is WSL's launcher, at another level: not measured here).
fn launch_of(shell: &Shell) -> Option<LaunchSpec> {
    let detection = console_platform::profiles::detect();
    let detected = detection.profiles.iter().find(|p| p.id == shell.profile)?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    (profile.launch.level == shell.level).then_some(profile.launch)
}

fn idle(follower: &Follower, kernel: console_domain::ids::KernelSessionId) -> bool {
    wait_until(STEP, || {
        kernel_sessions(follower.client())
            .is_ok_and(|all| all.iter().any(|k| k.id == kernel && k.state == KernelState::Idle))
    })
}

/// Puts the pinned ConPTY pair beside the daemon and the host, where an optimised build looks
/// for it (spec §13.2), as an installation would.
fn install_pinned_conpty() {
    use console_pty::pin;
    let (Some(files), Some(root), Ok(exe)) =
        (pin::for_host(), pin::dev_cache_root(), std::env::current_exe())
    else {
        return;
    };
    let Some(install_dir) = exe.parent().and_then(|deps| deps.parent()) else { return };
    let (from, to) = (pin::dir_under(&root, files), pin::dir_under(install_dir, files));
    let Ok(entries) = std::fs::read_dir(&from) else { return };
    if std::fs::create_dir_all(&to).is_err() {
        return;
    }
    for entry in entries.flatten() {
        let _ = std::fs::copy(entry.path(), to.join(entry.file_name()));
    }
}

fn measure(ctx: &Ctx<'_>, shell: &Shell) -> Result<BenchResult, String> {
    let launch = launch_of(shell).ok_or_else(|| format!("{} is not available", shell.name))?;
    let level = launch.level;
    install_pinned_conpty();
    let slow = slowdown(shell.metric);
    let mut harness = DaemonHarness::without_daemon("m05e2e").map_err(|e| format!("{e:#}"))?;
    let hosts = HostsGuard::new(&harness);
    let outcome = (|| -> anyhow::Result<Vec<Summary>> {
        let scenario_began = Instant::now();
        let seeded = seed(&harness, launch)?;
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        let ready = wait_until(Duration::from_secs(90), || {
            kernel_sessions(&client).is_ok_and(|all| {
                all.iter().any(|k| k.id == info.id && k.state == KernelState::Idle)
            })
        });
        if !ready {
            let log = host_log(&harness, info.id);
            let tail: String = log.chars().skip(log.chars().count().saturating_sub(4000)).collect();
            anyhow::bail!("the kernel did not become idle; its host's log ends:\n{tail}");
        }
        follower.subscribe(seeded.document)?;
        let host_tail = || {
            let log = host_log(&harness, info.id);
            log.chars().skip(log.chars().count().saturating_sub(4000)).collect::<String>()
        };
        let ready_after = scenario_began.elapsed();
        let mut taken = 0_usize;
        // Not part of M-05 (an idle kernel): how long each run took to finish and the kernel to
        // be idle again, which is what the scenario's own time is made of.
        let mut finished_after = Vec::new();
        let mut idle_after = Vec::new();
        let mut one = |timed: bool| -> anyhow::Result<f64> {
            let began = Instant::now();
            let run = follower.client().submit_command(seeded.document, shell.command)?.id;
            follower.until("the run to start", STEP, |f| {
                f.status(run).is_some_and(|s| s != RunStatus::Queued)
            })?;
            let mut elapsed = began.elapsed();
            follower.finished(run, STEP)?;
            finished_after.push(began.elapsed());
            ensure!(idle(&follower, info.id), "the kernel did not return to idle");
            idle_after.push(began.elapsed());
            taken += 1;
            if scenario_began.elapsed() > SAMPLES_LIMIT {
                anyhow::bail!(
                    "idle after {ready_after:?}, then {taken} samples, {:?} in all, the last {:?} \
                     (started after {elapsed:?}); the host's log ends:\n{}",
                    scenario_began.elapsed(),
                    began.elapsed(),
                    host_tail()
                );
            }
            // A PowerShell kernel says "ready" 100 ms after a run ended (late Ctrl-C, kernel.ps1
            // `SettleMs`): a command submitted sooner waits for the rest. M-05 is for an idle
            // kernel, so the next sample starts after that.
            std::thread::sleep(Duration::from_millis(250));
            if timed && let Some(extra) = slow {
                spin(extra);
                elapsed += Duration::from_nanos(extra);
            }
            Ok(elapsed.as_nanos() as f64)
        };
        for _ in 0..WARMUP {
            one(false)?;
        }
        let mut repeats = Vec::with_capacity(REPEATS);
        for _ in 0..REPEATS {
            let mut ns = Vec::with_capacity(SAMPLES);
            for _ in 0..SAMPLES {
                ns.push(one(true)?);
            }
            repeats.push(Summary::from_values(&ns));
        }
        let median = |all: &mut Vec<Duration>| {
            all.sort();
            all.get(all.len() / 2).copied().unwrap_or_default()
        };
        println!(
            "{}: submit to the run's end, median {:?}; to an idle kernel, median {:?} (not \
             part of M-05)",
            shell.name,
            median(&mut finished_after),
            median(&mut idle_after)
        );
        let end = pb::EndKernel { kernel_session: info.id.to_wire() };
        let _ = client.request(Request::EndKernel(end));
        Ok(repeats)
    })();
    if harness.daemon_running() {
        let _ = harness.stop();
    }
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    hosts.end_all();
    let repeats = outcome.map_err(|e| format!("{}: {e:#}", shell.name))?;
    let mut conditions = BTreeMap::new();
    let mut put = |k: &str, v: String| {
        conditions.insert(k.to_owned(), v);
    };
    put("shell", shell.name.to_owned());
    put("kernel_level", format!("{level:?}"));
    put("dataset", format!("`{}` submitted to an idle kernel", shell.command));
    put("session", "one daemon, one session host, runs back to back".to_owned());
    put("samples", format!("{SAMPLES} per repeat after {WARMUP} untimed runs"));
    put("repeats", REPEATS.to_string());
    put(
        "timer",
        "std::time::Instant in the client: before submit_command to the delta that starts the run"
            .to_owned(),
    );
    put("excludes", "program time, rendering".to_owned());
    put(
        "includes",
        "client request, daemon store thread and kernel manager, host hop, delta to the client"
            .to_owned(),
    );
    Ok(ctx.result(
        shell.metric,
        "ns",
        Direction::LowerIsBetter,
        Statistic::P95,
        1,
        repeats,
        conditions,
    ))
}

/// The suite's group for shell `N` of [`SHELLS`], named `$name`: the metric is listed when this
/// machine has the shell.
macro_rules! group {
    ($group:ident, $n:expr, $name:expr) => {
        fn $group() -> Group {
            fn metrics() -> Vec<&'static str> {
                if launch_of(&SHELLS[$n]).is_some() { vec![SHELLS[$n].metric] } else { Vec::new() }
            }
            fn run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
                Ok(vec![measure(ctx, &SHELLS[$n])?])
            }
            Group { name: $name, metrics, run }
        }
    };
}
group!(group_pwsh, 0, "submit to running, end to end (PowerShell 7)");
group!(group_winps, 1, "submit to running, end to end (Windows PowerShell)");
group!(group_gitbash, 2, "submit to running, end to end (Git Bash)");
group!(group_bash, 3, "submit to running, end to end (bash)");
group!(group_zsh, 4, "submit to running, end to end (zsh)");
group!(group_fish, 5, "submit to running, end to end (fish, Prompt level)");

/// Whether the reference builder of this platform has `shell` (Windows: PowerShell 7, Windows
/// PowerShell, Git Bash; Linux: bash, zsh, fish, PowerShell 7).
fn expected_here(shell: &Shell) -> bool {
    let metrics: &[&str] = if cfg!(windows) {
        &["M-05.e2e.pwsh", "M-05.e2e.winps", "M-05.e2e.gitbash"]
    } else if cfg!(target_os = "linux") {
        &["M-05.e2e.bash", "M-05.e2e.zsh", "M-05.e2e.fish", "M-05.e2e.pwsh"]
    } else {
        &[]
    };
    metrics.contains(&shell.metric)
}

/// Runs the group of shell `n` under the suite's driver with the arguments of
/// `CONSOLE_BENCH_ARGS`. Another platform's shell prints `SKIP`; one of this platform's
/// reference builder that is missing (or not at its level) fails, so that `xtask bench` never
/// loses a metric without a word.
fn scenario(n: usize, group: fn() -> Group) -> anyhow::Result<()> {
    let Some(raw) = std::env::var_os("CONSOLE_BENCH_ARGS") else {
        println!("SKIP: M-05 end to end is measured by `cargo xtask bench`");
        return Ok(());
    };
    let shell = &SHELLS[n];
    if launch_of(shell).is_none() {
        ensure!(
            !expected_here(shell),
            "{} is not on this machine at {:?} level, which this platform's reference builder \
             has: {} cannot be measured",
            shell.name,
            shell.level,
            shell.metric
        );
        println!("SKIP: {} is not on this machine at {:?} level", shell.name, shell.level);
        return Ok(());
    }
    let raw = raw.to_str().context("CONSOLE_BENCH_ARGS is not text")?;
    let args: Vec<String> = raw.split(';').map(str::to_owned).collect();
    let code = suite::run("m05e2e", &[group()], args);
    export_results();
    ensure!(format!("{code:?}") == format!("{:?}", ExitCode::SUCCESS), "the gate failed: {code:?}");
    Ok(())
}

/// Copies the result and baseline files to `<target>/criterion/`, which `remote run` brings
/// back: under nextest the driver's own lookup of the target directory finds none.
fn export_results() {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("target")
        .join("criterion");
    for (from, to) in [
        (console_benchmarks::suite_results_dir(), target.join("console-bench")),
        (console_benchmarks::suite_baseline_out_dir(), target.join("console-baseline")),
    ] {
        let Ok(files) = std::fs::read_dir(&from) else { continue };
        if std::fs::create_dir_all(&to).is_err() {
            continue;
        }
        for file in files.flatten() {
            let _ = std::fs::copy(file.path(), to.join(file.file_name()));
        }
    }
}

fn pwsh() -> anyhow::Result<()> {
    scenario(0, group_pwsh)
}
fn winps() -> anyhow::Result<()> {
    scenario(1, group_winps)
}
fn gitbash() -> anyhow::Result<()> {
    scenario(2, group_gitbash)
}
fn bash() -> anyhow::Result<()> {
    scenario(3, group_bash)
}
fn zsh() -> anyhow::Result<()> {
    scenario(4, group_zsh)
}
fn fish() -> anyhow::Result<()> {
    scenario(5, group_fish)
}

/// DIAGNOSIS (M3-19, removed after it): PowerShell 7, submits after a pause of 250 ms and of
/// 600 ms, each split into the reply and the start; the slow ones are listed.
fn diagnose() -> anyhow::Result<()> {
    if std::env::var_os("CONSOLE_M05_DIAGNOSE").is_none() {
        println!("SKIP: diagnosis only");
        return Ok(());
    }
    let shell = &SHELLS[if cfg!(windows) { 0 } else { 3 }];
    let launch = launch_of(shell).context("the shell")?;
    install_pinned_conpty();
    let mut harness = DaemonHarness::without_daemon("m05diag")?;
    println!("DIAG data directory {}", harness.data_dir().display());
    let hosts = HostsGuard::new(&harness);
    let outcome = (|| -> anyhow::Result<()> {
        let seeded = seed(&harness, launch)?;
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        ensure!(wait_until(Duration::from_secs(90), || {
            kernel_sessions(&client).is_ok_and(|all| {
                all.iter().any(|k| k.id == info.id && k.state == KernelState::Idle)
            })
        }));
        follower.subscribe(seeded.document)?;
        for pause in [250u64, 600, 250, 600] {
            let mut totals = Vec::new();
            for n in 0..70 {
                let began = Instant::now();
                let run = follower.client().submit_command(seeded.document, shell.command)?.id;
                let replied = began.elapsed();
                follower.until("start", STEP, |f| {
                    f.status(run).is_some_and(|s| s != RunStatus::Queued)
                })?;
                let total = began.elapsed();
                follower.finished(run, STEP)?;
                ensure!(idle(&follower, info.id));
                if n >= 10 {
                    totals.push(total);
                    if total > Duration::from_millis(8) {
                        println!(
                            "DIAG pause {pause} ms sample {n}: {:.2} ms (reply {:.2} ms, then start {:.2} ms)",
                            total.as_secs_f64() * 1e3,
                            replied.as_secs_f64() * 1e3,
                            (total - replied).as_secs_f64() * 1e3
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(pause));
            }
            totals.sort();
            let at = |p: f64| totals[((p * totals.len() as f64).ceil() as usize).saturating_sub(1)];
            println!(
                "DIAG pause {pause} ms: p50 {:.2} ms p95 {:.2} ms max {:.2} ms",
                at(0.5).as_secs_f64() * 1e3,
                at(0.95).as_secs_f64() * 1e3,
                totals.last().copied().unwrap_or_default().as_secs_f64() * 1e3
            );
        }
        let end = pb::EndKernel { kernel_session: info.id.to_wire() };
        let _ = client.request(Request::EndKernel(end));
        Ok(())
    })();
    if harness.daemon_running() {
        let _ = harness.stop();
    }
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    hosts.end_all();
    outcome
}

/// Puts the daemons' data directories on the builder's scratch volume when it has one (`remote
/// run --scratch-volume`, which `cargo xtask bench` asks for): a new builder's root volume is
/// restored lazily from its image, and a store's commits that meet blocks not restored yet take
/// up to a tenth of a second.
fn use_scratch_volume() {
    let Some(dir) = std::env::var_os("CONSOLE_SCRATCH_DIR") else { return };
    for name in ["TMP", "TEMP", "TMPDIR"] {
        // SAFETY: the first thing `main` does, before this process starts any thread, so
        // nothing reads or writes the environment at the same time.
        unsafe { std::env::set_var(name, &dir) };
    }
}

fn main() {
    use_scratch_volume();
    let scenarios: &[Scenario] = &[
        ("m05_e2e_diagnose", diagnose),
        ("m05_e2e_pwsh", pwsh),
        ("m05_e2e_winps", winps),
        ("m05_e2e_gitbash", gitbash),
        ("m05_e2e_bash", bash),
        ("m05_e2e_zsh", zsh),
        ("m05_e2e_fish", fish),
    ];
    runner::main(scenarios)
}
