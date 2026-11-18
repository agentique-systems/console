//! M-05 "submit to running" (spec §1.5: cell submitted → the kernel reports the run started,
//! p95 ≤ 15 ms, program time excluded) for each shell that has a Full-level kernel, under the
//! driver of `console_benchmarks::suite`.
//!
//! The method is Spike K's (`docs/progress/spikes/K.md`): a real shell in a real pseudoterminal
//! with its kernel channel, hermetic home and startup file, driven by the contract harness of
//! `tests/contract/`; a trivial command is submitted and the time from writing `run` to the
//! channel to seeing the start marker is taken from the harness (`Started::submit_to_running`).
//! One session per shell; the first runs are untimed.
//!
//! * `M-05.pwsh`: PowerShell 7 (Windows and Linux);
//! * `M-05.bash`: bash (Linux only: bash on Windows is Git Bash, which is Prompt level).
//!
//! ```text
//! cargo xtask bench --os linux-arm64 --metric M-05
//! ```
//!
//! The contract harness is shared with the contract suite by path, so the two cannot drift.
// The harness has more than this benchmark uses.
#![allow(dead_code, missing_docs)]

#[path = "../tests/contract/dialect.rs"]
mod dialect;
#[path = "../tests/contract/harness.rs"]
mod harness;
#[path = "../tests/contract/tools.rs"]
mod tools;

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Duration;

use console_benchmarks::suite::{self, Ctx, Group, slowdown, spin};
use console_benchmarks::{BenchResult, Direction, Statistic, Summary};
use console_kernel::ShellKind;
use dialect::Dialect;
use harness::{Kernel, Options, Shell, backend, windows};

/// Untimed runs, timed runs per repeat, and repeats: fixed, never calibrated.
const WARMUP: usize = 10;
const SAMPLES: usize = 100;
const REPEATS: usize = 3;

fn metrics() -> Vec<&'static str> {
    if windows() { vec!["M-05.pwsh"] } else { vec!["M-05.pwsh", "M-05.bash"] }
}

/// Windows: puts the pinned ConPTY pair beside this binary, where an optimised build looks for
/// it (the developer cache is loaded by debug builds only, spec §13.2), the way an installation
/// would. A missing cache leaves the harness to report the missing backend.
fn install_pinned_conpty() {
    use console_pty::pin;
    let (Some(files), Some(root), Ok(exe)) =
        (pin::for_host(), pin::dev_cache_root(), std::env::current_exe())
    else {
        return;
    };
    let Some(install_dir) = exe.parent() else { return };
    let (from, to) = (pin::dir_under(&root, files), pin::dir_under(install_dir, files));
    let Ok(entries) = std::fs::read_dir(&from) else { return };
    if std::fs::create_dir_all(&to).is_err() {
        return;
    }
    for entry in entries.flatten() {
        let _ = std::fs::copy(entry.path(), to.join(entry.file_name()));
    }
}

fn measure(
    ctx: &Ctx<'_>,
    id: &str,
    kind: ShellKind,
    shell_name: &str,
) -> Result<BenchResult, String> {
    let shell = Shell::find(kind).ok_or_else(|| format!("{shell_name} is not available"))?;
    if windows() {
        install_pinned_conpty();
    }
    let backend = backend().ok_or_else(|| "no pseudoterminal backend".to_owned())?;
    let dialect = Dialect(kind);
    let slow = slowdown(id);
    let mut kernel = Kernel::start(
        &shell,
        &backend,
        &Options { setup: &move |home| dialect.write_startup_file(home), ..Options::default() },
    );
    for _ in 0..WARMUP {
        kernel.run(&dialect.echo("warm-up"));
    }
    let mut repeats = Vec::with_capacity(REPEATS);
    for _ in 0..REPEATS {
        let mut ns = Vec::with_capacity(SAMPLES);
        for _ in 0..SAMPLES {
            let mut elapsed = kernel.run(&dialect.echo("m05")).started.submit_to_running;
            if let Some(extra) = slow {
                spin(extra);
                elapsed += Duration::from_nanos(extra);
            }
            ns.push(elapsed.as_nanos() as f64);
        }
        repeats.push(Summary::from_values(&ns));
    }
    let mut conditions = BTreeMap::new();
    let mut put = |k: &str, v: String| {
        conditions.insert(k.to_owned(), v);
    };
    put("shell", shell_name.to_owned());
    put("dataset", format!("`{}` submitted to an idle Full-level kernel", dialect.echo("m05")));
    put("session", "hermetic home and startup file, one session, runs back to back".to_owned());
    put("pty_backend", if backend.is_degraded() { "in-box" } else { "pinned" }.to_owned());
    put("samples", format!("{SAMPLES} per repeat after {WARMUP} untimed runs"));
    put("repeats", REPEATS.to_string());
    put(
        "timer",
        "std::time::Instant in the harness, write to the channel to start marker".to_owned(),
    );
    put("excludes", "program time, the daemon, the session host, rendering".to_owned());
    Ok(ctx.result(id, "ns", Direction::LowerIsBetter, Statistic::P95, 1, repeats, conditions))
}

fn run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
    let mut results = vec![measure(ctx, "M-05.pwsh", ShellKind::Pwsh, "PowerShell 7")?];
    if !windows() {
        results.push(measure(ctx, "M-05.bash", ShellKind::Bash, "bash")?);
    }
    Ok(results)
}

fn main() -> ExitCode {
    suite::main("m05", &[Group { name: "submit to running", metrics, run }])
}
