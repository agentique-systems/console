//! M-05 end to end (spec §1.5: cell submitted → the kernel reports the run started, p95 ≤ 15 ms,
//! program time excluded), through a real daemon and a real session host, for each Windows shell
//! that has a kernel: `M-05.e2e.pwsh` (PowerShell 7), `M-05.e2e.winps` (Windows PowerShell 5.1),
//! `M-05.e2e.gitbash` (Git Bash, Prompt level).
//!
//! The method: a daemon of a unique channel starts the shell's session host (the default
//! profile's launch, as the first run makes it); a client subscribed to the document submits
//! `Write-Output 'm05'` (`echo m05` for Git Bash) with `submit_command` and takes the time from
//! just before the request to the delta that carries the run's start. Each sample waits until the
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
    HostsGuard, Request, kernel_sessions, seed, start_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::pb;
use console_protocol::common::WireId;
use console_protocol::common::handshake::ClientKind;

/// Untimed runs, timed runs per repeat, and repeats: fixed, never calibrated.
const WARMUP: usize = 10;
const SAMPLES: usize = 40;
const REPEATS: usize = 3;

/// Whether this build has a Prompt-level Git Bash kernel (it comes with the Prompt-level kernels).
const GIT_BASH_KERNEL: bool = true;

/// A shell: the metric, its profile, its name, and the command that prints one word.
struct Shell {
    metric: &'static str,
    profile: &'static str,
    name: &'static str,
    command: &'static str,
}

const SHELLS: [Shell; 3] = [
    Shell {
        metric: "M-05.e2e.pwsh",
        profile: "host:pwsh",
        name: "PowerShell 7",
        command: "Write-Output 'm05'",
    },
    Shell {
        metric: "M-05.e2e.winps",
        profile: "host:powershell",
        name: "Windows PowerShell 5.1",
        command: "Write-Output 'm05'",
    },
    Shell {
        metric: "M-05.e2e.gitbash",
        profile: "host:git-bash",
        name: "Git Bash (Prompt level)",
        command: "echo m05",
    },
];

/// The launch the first run gives the detected profile `id`, when this machine has it.
fn launch_of(id: &str) -> Option<LaunchSpec> {
    let detection = console_platform::profiles::detect();
    let detected = detection.profiles.iter().find(|p| p.id == id)?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    // Git Bash has a kernel only at Prompt level; before that its launch is not one that can run.
    if id == "host:git-bash" && !GIT_BASH_KERNEL {
        return None;
    }
    let usable = if id == "host:git-bash" { KernelLevel::Prompt } else { KernelLevel::Full };
    (profile.launch.level == usable).then_some(profile.launch)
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
    let launch =
        launch_of(shell.profile).ok_or_else(|| format!("{} is not available", shell.name))?;
    let level = launch.level;
    install_pinned_conpty();
    let slow = slowdown(shell.metric);
    let mut harness = DaemonHarness::without_daemon("m05e2e").map_err(|e| format!("{e:#}"))?;
    let hosts = HostsGuard::new(&harness);
    let outcome = (|| -> anyhow::Result<Vec<Summary>> {
        let seeded = seed(&harness, launch)?;
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        let ready = wait_until(Duration::from_secs(90), || {
            kernel_sessions(&client).is_ok_and(|all| {
                all.iter().any(|k| k.id == info.id && k.state == KernelState::Idle)
            })
        });
        ensure!(ready, "the kernel did not become idle");
        follower.subscribe(seeded.document)?;
        let mut one = |timed: bool| -> anyhow::Result<f64> {
            let began = Instant::now();
            let run = follower.client().submit_command(seeded.document, shell.command)?.id;
            follower.until("the run to start", STEP, |f| {
                f.status(run).is_some_and(|s| s != RunStatus::Queued)
            })?;
            let mut elapsed = began.elapsed();
            follower.finished(run, STEP)?;
            ensure!(idle(&follower, info.id), "the kernel did not return to idle");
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

/// A group for shell `N`: the metric is listed when this machine has the shell.
macro_rules! group {
    ($metrics:ident, $run:ident, $n:expr) => {
        fn $metrics() -> Vec<&'static str> {
            if launch_of(SHELLS[$n].profile).is_some() {
                vec![SHELLS[$n].metric]
            } else {
                Vec::new()
            }
        }
        fn $run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
            Ok(vec![measure(ctx, &SHELLS[$n])?])
        }
    };
}
group!(metrics_pwsh, run_pwsh, 0);
group!(metrics_winps, run_winps, 1);
group!(metrics_gitbash, run_gitbash, 2);

/// Runs the group of shell `n` under the suite's driver with the arguments of
/// `CONSOLE_BENCH_ARGS`.
fn scenario(n: usize) -> anyhow::Result<()> {
    let Some(raw) = std::env::var_os("CONSOLE_BENCH_ARGS") else {
        println!("SKIP: M-05 end to end is measured by `cargo xtask bench`");
        return Ok(());
    };
    ensure!(cfg!(windows), "the Windows shells are measured on Windows");
    let raw = raw.to_str().context("CONSOLE_BENCH_ARGS is not text")?;
    let args: Vec<String> = raw.split(';').map(str::to_owned).collect();
    let group = match n {
        0 => Group {
            name: "submit to running, end to end (PowerShell 7)",
            metrics: metrics_pwsh,
            run: run_pwsh,
        },
        1 => Group {
            name: "submit to running, end to end (Windows PowerShell)",
            metrics: metrics_winps,
            run: run_winps,
        },
        _ => Group {
            name: "submit to running, end to end (Git Bash)",
            metrics: metrics_gitbash,
            run: run_gitbash,
        },
    };
    let code = suite::run("m05e2e", &[group], args);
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
    scenario(0)
}
fn winps() -> anyhow::Result<()> {
    scenario(1)
}
fn gitbash() -> anyhow::Result<()> {
    scenario(2)
}

fn main() {
    let scenarios: &[Scenario] =
        &[("m05_e2e_pwsh", pwsh), ("m05_e2e_winps", winps), ("m05_e2e_gitbash", gitbash)];
    runner::main(scenarios)
}
