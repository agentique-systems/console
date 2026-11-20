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
//! ```text
//! cargo xtask bench --os windows --metric M-05.e2e
//! ```
// The harness has more than this benchmark uses.
#![allow(missing_docs)]

use std::collections::BTreeMap;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use console_benchmarks::suite::{self, Ctx, Group, slowdown, spin};
use console_benchmarks::{BenchResult, Direction, Statistic, Summary};
use console_domain::kernel::{KernelLevel, KernelState};
use console_integration_tests::follower::Follower;
use console_integration_tests::harness::{DaemonHarness, STEP, wait_until};
use console_integration_tests::notebook::{HostsGuard, kernel_sessions, seed, start_kernel};
use console_protocol::common::handshake::ClientKind;

/// Untimed runs, timed runs per repeat, and repeats: fixed, never calibrated.
const WARMUP: usize = 10;
const SAMPLES: usize = 60;
const REPEATS: usize = 3;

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
fn launch_of(id: &str) -> Option<console_domain::kernel::LaunchSpec> {
    let detection = console_platform::profiles::detect();
    let detected = detection.profiles.iter().find(|p| p.id == id)?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    (profile.launch.level != KernelLevel::Raw).then_some(profile.launch)
}

fn metrics() -> Vec<&'static str> {
    if !cfg!(windows) {
        return Vec::new();
    }
    SHELLS.iter().filter(|s| launch_of(s.profile).is_some()).map(|s| s.metric).collect()
}

/// Builds the daemon and the session host beside this binary when they are not there: a bench
/// target does not build the binaries of other packages.
fn ensure_binaries() -> Result<(), String> {
    if console_integration_tests::harness::consoled_program().is_ok()
        && std::env::current_exe().is_ok_and(|exe| {
            exe.parent().and_then(|dir| dir.parent()).is_some_and(|dir| {
                dir.join(format!("console-host{}", std::env::consts::EXE_SUFFIX)).is_file()
            })
        })
    {
        return Ok(());
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let status = Command::new(cargo)
        .args(["build", "--profile", "bench", "-p", "consoled", "-p", "console-host"])
        .status()
        .map_err(|e| format!("building the daemon and the session host: {e}"))?;
    if status.success() { Ok(()) } else { Err("building the daemon and the host failed".into()) }
}

fn measure(ctx: &Ctx<'_>, shell: &Shell) -> Result<BenchResult, String> {
    let launch =
        launch_of(shell.profile).ok_or_else(|| format!("{} is not available", shell.name))?;
    let level = launch.level;
    let slow = slowdown(shell.metric);
    let mut harness = DaemonHarness::without_daemon("m05e2e").map_err(|e| format!("{e:#}"))?;
    let hosts = HostsGuard::new(&harness);
    let seeded = seed(&harness, launch).map_err(|e| format!("{e:#}"))?;
    let outcome = (|| -> anyhow::Result<Vec<Summary>> {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let ready = wait_until(Duration::from_secs(120), || {
            kernel_sessions(&client).is_ok_and(|all| {
                all.iter().any(|k| k.id == info.id && k.state == KernelState::Idle)
            })
        });
        anyhow::ensure!(ready, "the kernel did not become idle");
        let gui = harness.client(ClientKind::Gui)?;
        let mut follower = Follower::new(gui);
        follower.subscribe(seeded.document)?;
        let mut one = |timed: bool| -> anyhow::Result<f64> {
            let began = Instant::now();
            let run = follower.client().submit_command(seeded.document, shell.command)?.id;
            follower.until("the run to start", STEP, |f| {
                f.status(run).is_some_and(|s| s != console_domain::run::RunStatus::Queued)
            })?;
            let mut elapsed = began.elapsed();
            follower.finished(run, STEP)?;
            let idle = wait_until(STEP, || {
                kernel_sessions(follower.client()).is_ok_and(|all| {
                    all.iter().any(|k| k.id == info.id && k.state == KernelState::Idle)
                })
            });
            anyhow::ensure!(idle, "the kernel did not return to idle");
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
        let end = console_protocol::client::pb::EndKernel {
            kernel_session: console_protocol::common::WireId::to_wire(info.id),
        };
        let _ = client.request(console_integration_tests::notebook::Request::EndKernel(end));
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

fn run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
    ensure_binaries()?;
    let wanted = metrics();
    let mut results = Vec::new();
    for shell in SHELLS.iter().filter(|s| wanted.contains(&s.metric)) {
        results.push(measure(ctx, shell)?);
    }
    Ok(results)
}

fn main() -> ExitCode {
    suite::main("m05e2e", &[Group { name: "submit to running, end to end", metrics, run }])
}
