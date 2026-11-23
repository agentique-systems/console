//! M-08 "Output flood" and Scenario H (spec §1.5, §18): 1 GB of plain text in one cell through
//! the real daemon, session hosts, and kernels while keys are typed into a live cell of another
//! surface, and the stages of that pipeline on their own.
//!
//! **End to end.** A daemon (the `consoled` binary of this profile) serves a store seeded with
//! two surfaces of Raw-level kernels played by this binary: `echo` (a line reader whose
//! terminal echoes what is typed) and `flood` (1 GB of 80-byte lines, then an end marker). A
//! client (`console-client`) types into the echo cell and times each key from `input` to the
//! screen update that shows its echo, first with nothing else running, then while the flood
//! runs; it follows the flood's document deltas to time the ingestion, samples the daemon's
//! working set, fetches the last lines, and finally reads the store: the run's oldest lines
//! were removed while it ran (the 500 MB surface budget, spec §10.3) and its output is within
//! that budget.
//!
//! **Stages** (each 256 MB of the same lines): `pty` — the kernel through the pseudoterminal
//! alone (ConPTY on Windows), read and thrown away; `host` — the kernel through a session host
//! (`console-host` binary: pseudoterminal, marker scanner, emulator, line conversion, framing)
//! to a stand-in daemon that acknowledges at once, and the host's work without its I/O on the
//! pseudoterminal's output (emulator, logical lines, wire encoding; where the host's time
//! goes); `store` — the daemon's store work for the same lines (writer, writes to the chunk
//! file with every message, transactions with the flush policy of spec §10.2, the budget check;
//! ADR-114) without the pipeline before it, called in order on one thread, and the same through
//! the daemon's store thread, whose flush thread overlaps chunk-file flushes with later writes
//! (ADR-114). After the store stage the search index is built in the idle store thread's steps,
//! whose times are reported against a bound (`UPKEEP_STEP_BOUND`). Also measured: how long a
//! write through a file's handle waits while the file is flushed through a second handle, the
//! first duplicated or the file opened again (`stage_flush_handle`).
//!
//! What is not measured here: the GUI's part of M-02/M-03 (keystroke to photon); the times are
//! to the client receiving the update. Search near the end (Scenario H) waits for the search
//! index (M2-05).
//!
//! Run it with `cargo xtask bench --os windows --metric M-08` (spec §1.5 reference builder; the
//! test needs session hosts started detached, `remote run --direct-nextest`). Results are
//! written like every bench target's (`<target>/criterion/console-bench/`), offered as baseline
//! candidates (`<target>/criterion/console-baseline/`), and judged against
//! `benchmarks/baselines/<os>/` when baselines of M-08 exist.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail, ensure};
use console_benchmarks::suite::Ctx;
use console_benchmarks::{
    BenchResult, Direction, GateOptions, MachineConditions, MachineInfo, Statistic, Summary,
    baseline_dir, compare_dirs_only, save_baselines, suite_baseline_out_dir, suite_results_dir,
};
use console_client::{Client, ClientEvent, EventReceiver, StreamMessage};
use console_domain::document::{Document, DocumentChange};
use console_domain::env::ExecEnv;
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{
    KernelEvent, KernelLevel, KernelSession, KernelState, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSize, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::screen::{Cursor, Screen};
use console_domain::time::Timestamp;
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_integration_tests::harness::{DaemonHarness, STEP};
use console_integration_tests::notebook::{
    Answer, HostsGuard, Request, call, start_kernel, store_root, wait_kernel,
};
use console_protocol::Channel;
use console_protocol::client::pb;
use console_protocol::common::WireId;
use console_protocol::host::{HostCommand, HostEvent};
use console_store::{Budgets, IndexLimits, KernelSessionRecord, Store};
use consoled::hosts::{DaemonIdentity, FromHost};
use consoled::notebook::kernels::WRITE_BYTES;

/// Selects the role of this binary when a session host starts it as a kernel.
const ROLE: &str = "CONSOLE_FLOOD_ROLE";
/// How many bytes the `flood` role writes.
const BYTES: &str = "CONSOLE_FLOOD_BYTES";

/// Spec §1.5 M-08: 1 GB of plain text.
const FLOOD_BYTES: u64 = 1_000_000_000;
/// The output of each stage measured on its own.
const STAGE_BYTES: u64 = 256_000_000;
/// One line: 79 characters and a newline, one row of the default 80-column terminal.
const LINE_BYTES: u64 = 80;
/// The 68 characters after a line's number and a space.
const FILLER: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
const _: () = assert!(11 + FILLER.len() as u64 + 1 == LINE_BYTES);
/// The flood's last line.
const END_MARKER: &str = "FLOOD-END";

/// The longest the end-to-end flood may take; a slower one is ended and measured as far as
/// it got (the run fails then).
const FLOOD_LIMIT: Duration = Duration::from_secs(90);
/// The longest a stage may take.
const STAGE_LIMIT: Duration = Duration::from_secs(30);
/// Keys timed with nothing else running.
const IDLE_KEYS: usize = 100;
/// The pause after each key: a person typing fast, about 30 keys a second.
const KEY_PAUSE: Duration = Duration::from_millis(25);
/// How often the daemon's working set is sampled.
const SAMPLE_EVERY: Duration = Duration::from_millis(100);
/// Most the daemon may grow while the flood runs (spec §10.3: 1 MB of unflushed output per
/// kernel session, a 64 MB cache of chunks; everything else bounded).
const DAEMON_GROWTH_LIMIT: u64 = 128 << 20;
/// The surface budget of the store stage, so that the stage removes output as it goes.
const STORE_STAGE_BUDGET: u64 = 64_000_000;
/// The longest a store stage, or the index build after it, goes on: on a new builder the disk
/// can be slow for a while, and the whole test must finish within nextest's limit. A stage
/// that stops early reports its rate over what it did.
const STORE_STAGE_LIMIT: Duration = Duration::from_secs(12);
/// Megabyte, as spec §1.5 writes M-08's target.
const MB: f64 = 1_000_000.0;
/// Spec §1.5 M-08 target.
const TARGET_MB_PER_S: f64 = 50.0;
/// Spec §1.5 M-08: other surfaces stay within M-03 × 2, keystroke to photon (2 × 20 ms at
/// 60 Hz). What this test measures ends where the GUI's part begins, so it must leave one
/// frame (16.7 ms) of that bound to the GUI.
const LIVE_CELL_BOUND_MS: f64 = 40.0 - 16.7;

fn main() {
    if let Ok(role) = std::env::var(ROLE) {
        std::process::exit(match role.as_str() {
            "flood" => flood_role(),
            "echo" => echo_role(),
            _ => 2,
        });
    }
    use_scratch_volume();
    console_integration_tests::runner::main(&[("m08_output_flood", flood)]);
}

/// The run's directory on the builder's scratch volume (`remote run --scratch-volume`,
/// `docs/infra/remote.md`): a new, empty volume, unlike the builder's root volume, which is
/// restored lazily from its image and made the flood's chunk flushes wait for it.
const SCRATCH_DIR: &str = "CONSOLE_SCRATCH_DIR";

/// Puts every temporary directory of the test on the scratch volume when the builder has one:
/// the stores of the store stages, the daemon's data directory (its store), and the session
/// hosts' registry and logs, here and in the daemon and hosts it starts, which inherit the
/// variables.
fn use_scratch_volume() {
    let Some(dir) = std::env::var_os(SCRATCH_DIR) else { return };
    for name in ["TMP", "TEMP", "TMPDIR"] {
        // SAFETY: the first thing `main` does on the test's path, before this process starts
        // any thread, so nothing reads or writes the environment at the same time.
        unsafe { std::env::set_var(name, &dir) };
    }
}

// ---------------------------------------------------------------------------------------------
// Kernel roles
// ---------------------------------------------------------------------------------------------

fn flood_line(n: u64) -> String {
    format!("{n:010} {FILLER}")
}

/// Writes `$CONSOLE_FLOOD_BYTES` bytes of numbered lines, then the end marker.
///
/// The lines go out in blocks of 64 KiB with one write each, as `cat` writes a file: through
/// standard output as a plain file, because Rust's own standard output turns every write into
/// UTF-16 pieces of 8 KiB on a Windows console. The text is ASCII, the same in every code
/// page.
fn flood_role() -> i32 {
    let bytes: u64 = std::env::var(BYTES).ok().and_then(|b| b.parse().ok()).unwrap_or(FLOOD_BYTES);
    let Ok(file) = raw_stdout() else { return 1 };
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, file);
    for n in 0..bytes / LINE_BYTES {
        if writeln!(out, "{n:010} {FILLER}").is_err() {
            return 1;
        }
    }
    if writeln!(out, "{END_MARKER}").and_then(|()| out.flush()).is_err() {
        return 1;
    }
    0
}

/// Standard output as a file of its own (a duplicate of the handle).
fn raw_stdout() -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    let owned = {
        use std::os::windows::io::AsHandle as _;
        std::io::stdout().as_handle().try_clone_to_owned()?
    };
    #[cfg(unix)]
    let owned = {
        use std::os::fd::AsFd as _;
        std::io::stdout().as_fd().try_clone_to_owned()?
    };
    Ok(std::fs::File::from(owned))
}

/// Prints `ready`, then `echo: <line>` for every line it reads, for at most ten minutes.
fn echo_role() -> i32 {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(600));
        std::process::exit(0);
    });
    let mut out = std::io::stdout().lock();
    if writeln!(out, "ready").and_then(|()| out.flush()).is_err() {
        return 1;
    }
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { return 1 };
        if writeln!(out, "echo: {}", line.trim()).and_then(|()| out.flush()).is_err() {
            return 1;
        }
    }
    0
}

/// A Raw-level launch of this binary in `role`.
fn role_launch(role: &str, bytes: u64) -> anyhow::Result<LaunchSpec> {
    let program = std::env::current_exe().context("this binary's path")?;
    Ok(LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_string_lossy().into_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: vec![
            (ROLE.to_owned(), role.to_owned()),
            (BYTES.to_owned(), bytes.to_string()),
        ],
        level: KernelLevel::Raw,
    })
}

// ---------------------------------------------------------------------------------------------
// The scenario
// ---------------------------------------------------------------------------------------------

fn flood() -> anyhow::Result<()> {
    let profile = profile_dir()?;
    let exe_dir = std::env::current_exe()?.parent().context("this binary's directory")?.to_owned();
    install_pinned_conpty(&[profile.clone(), exe_dir])?;
    let machine = MachineInfo::collect();
    let ctx = Ctx { machine: &machine };
    let mut problems: Vec<String> = Vec::new();
    let on = if std::env::var_os(SCRATCH_DIR).is_some() {
        "the scratch volume"
    } else {
        "the system's temporary directory (no scratch volume: a new builder's root volume can be \
         slow at first)"
    };
    println!("MEASURE stores in {} ({on})", std::env::temp_dir().display());

    let pty_stage = stage_pty().context("stage pty")?;
    let pty = pty_stage.rate;
    println!("MEASURE stage.pty {pty:.1} MB/s; {}", pty_stage.reads);
    let host_stage = stage_host(&profile).context("stage host")?;
    let host = host_stage.rate;
    println!("MEASURE stage.host {host:.1} MB/s; {}", host_stage.inside);
    let host_side = stage_host_side(&pty_stage.captured, pty_stage.read).context("host work")?;
    println!("MEASURE stage.host without its I/O, one thread: {host_side}");
    drop(pty_stage);
    let (store, breakdown, idle_steps) =
        stage_store(STAGE_BYTES, console_store::output::FLUSH_BYTES, true)
            .context("stage store")?;
    println!("MEASURE stage.store {store:.1} MB/s; per commit {breakdown}");
    let (larger, breakdown, _) =
        stage_store(STAGE_BYTES / 2, 1024 * 1024, false).context("stage store, 1 MiB commits")?;
    println!("MEASURE stage.store with 1 MiB commits {larger:.1} MB/s; per commit {breakdown}");
    let (threaded, commits, sent, credit) =
        stage_store_thread(STAGE_BYTES / 2).context("stage store thread")?;
    println!(
        "MEASURE stage.store through the store thread {threaded:.1} MB/s ({:.0} MB, {commits} \
         commits, {:.0} KB each); a write's credit back after {credit}",
        sent as f64 / MB,
        sent as f64 / 1e3 / commits.max(1) as f64
    );
    let handles = stage_flush_handle().context("stage flush handle")?;
    println!("MEASURE a write while another handle of its file is flushed: {handles}");
    // Each store stage stops after `STORE_STAGE_LIMIT`, so the flood starts in time however
    // slow a new builder's disk is for a while.
    let e2e = end_to_end().context("end to end")?;

    let lines = FLOOD_BYTES / LINE_BYTES;
    let rates = e2e.window_rates(lines);
    let overall = e2e.overall_rate();
    println!("MEASURE flood.ingest {overall:.1} MB/s (windows {rates:.1?})");
    let idle = Summary::from_values(&e2e.idle);
    let busy = Summary::from_values(&e2e.busy);
    println!(
        "MEASURE live_cell idle p50 {:.2} ms p95 {:.2} ms; during the flood p50 {:.2} ms p95 \
         {:.2} ms ({} keys); ratio p95 {:.2}",
        idle.p50 / 1e6,
        idle.p95 / 1e6,
        busy.p50 / 1e6,
        busy.p95 / 1e6,
        e2e.busy.len(),
        busy.p95 / idle.p95
    );
    println!(
        "MEASURE daemon working set {} MiB before, {} MiB peak during the flood",
        e2e.memory_before >> 20,
        e2e.memory_peak >> 20
    );
    println!(
        "MEASURE flood run: {:?}, lines {} (first kept {}), {} bytes of chunk files kept",
        e2e.status, e2e.size.lines, e2e.stored.first_line, e2e.disk
    );
    println!("MEASURE flood inside the daemon: {}", e2e.diagnosis);

    // Spec §1.5 M-08, §10.3, Scenario H.
    if !e2e.complete {
        problems.push(format!("the flood did not finish within {FLOOD_LIMIT:?}"));
    } else if !(lines + 1..=lines + 3).contains(&e2e.size.lines) {
        problems.push(format!("the flood run has {} lines, not {}", e2e.size.lines, lines + 1));
    }
    if e2e.complete && !e2e.tail_ok {
        problems.push(format!("the last lines are not the flood's end: {:?}", e2e.tail));
    }
    if e2e.stored.first_line == 0 {
        problems.push("no earlier output was removed (spec §10.3 surface budget)".to_owned());
    }
    if e2e.disk > Budgets::DEFAULT.surface {
        problems.push(format!("the flood's surface holds {} bytes of output", e2e.disk));
    }
    let growth = e2e.memory_peak.saturating_sub(e2e.memory_before);
    if growth > DAEMON_GROWTH_LIMIT {
        problems.push(format!("the daemon grew by {growth} bytes during the flood"));
    }
    let steps = idle_steps.unwrap_or_default();
    for (what, met) in [
        (
            format!(
                "slowest idle step of indexing {:.2} ms <= {} ms (checkpoints, which wait for \
                 the disk, up to {:.2} ms; the first after the store stage's commits {:.2} ms, \
                 {} frames)",
                steps.indexing.as_secs_f64() * 1e3,
                UPKEEP_STEP_BOUND.as_millis(),
                steps.checkpoint.as_secs_f64() * 1e3,
                steps.after_commits.as_secs_f64() * 1e3,
                steps.after_commits_frames
            ),
            steps.indexing <= UPKEEP_STEP_BOUND,
        ),
        (
            format!("ingestion {overall:.1} MB/s >= {TARGET_MB_PER_S} MB/s"),
            overall >= TARGET_MB_PER_S,
        ),
        (
            format!(
                "live cell p95 during the flood {:.2} ms <= {LIVE_CELL_BOUND_MS:.1} ms (M-03 x 2 \
                 = 40 ms, less one 60 Hz frame for the GUI's part)",
                busy.p95 / 1e6
            ),
            busy.p95 / 1e6 <= LIVE_CELL_BOUND_MS,
        ),
        (
            format!(
                "live cell p95 during the flood {:.2} ms <= twice its idle p95 {:.2} ms",
                busy.p95 / 1e6,
                idle.p95 / 1e6
            ),
            busy.p95 <= 2.0 * idle.p95,
        ),
    ] {
        println!("TARGET {}: {what}", if met { "met" } else { "NOT met" });
    }

    let mut conditions = BTreeMap::new();
    conditions.insert(
        "dataset".to_owned(),
        format!(
            "{FLOOD_BYTES} bytes of {LINE_BYTES}-byte lines (79 ASCII characters and a newline) \
             from a Raw kernel, 80x24 terminal; daemon budgets {:?}",
            Budgets::DEFAULT
        ),
    );
    conditions.insert("complete".to_owned(), e2e.complete.to_string());
    conditions.insert("lines".to_owned(), e2e.size.lines.to_string());
    conditions.insert("first_kept_line_after".to_owned(), e2e.stored.first_line.to_string());
    conditions.insert("disk_bytes_after".to_owned(), e2e.disk.to_string());
    conditions.insert("daemon_working_set_before".to_owned(), e2e.memory_before.to_string());
    conditions.insert("daemon_working_set_peak".to_owned(), e2e.memory_peak.to_string());
    conditions.insert("overall_mb_per_s".to_owned(), format!("{overall:.2}"));
    let throughput = |metric: &str, values: &[f64], what: &str| {
        let mut conditions = conditions.clone();
        conditions.insert("measures".to_owned(), what.to_owned());
        ctx.result(
            metric,
            "MB/s",
            Direction::HigherIsBetter,
            Statistic::P50,
            1,
            vec![Summary::from_values(values)],
            conditions,
        )
    };
    let latency = |metric: &str, values: &[f64], what: &str| {
        let mut conditions = conditions.clone();
        conditions.insert("measures".to_owned(), what.to_owned());
        conditions.insert("keys".to_owned(), values.len().to_string());
        ctx.result(
            metric,
            "ns",
            Direction::LowerIsBetter,
            Statistic::P95,
            1,
            vec![Summary::from_values(values)],
            conditions,
        )
    };
    let results: Vec<BenchResult> = vec![
        throughput(
            "M-08.flood.ingest",
            &rates,
            "kernel bytes per second from the run's first growth to its end in the client's \
             document deltas, per quarter of the flood; the daemon publishes a size delta when \
             it plans the commit, at most one commit before it is durable, which over 1 GB \
             leaves the rate unchanged",
        ),
        latency(
            "M-08.flood.live_cell",
            &e2e.busy,
            "key event sent by a client to the screen update with its echo, in another \
             surface's live cell while the flood runs (daemon, session host, pseudoterminal; no \
             GUI)",
        ),
        latency(
            "M-08.idle.live_cell",
            &e2e.idle,
            "the same with nothing else running: the reference for the 2x rule",
        ),
        throughput(
            "M-08.stage.pty",
            &[pty],
            "the kernel through the pseudoterminal alone, read and thrown away",
        ),
        throughput(
            "M-08.stage.host",
            &[host],
            "the kernel through a session host to a daemon that acknowledges at once",
        ),
        throughput(
            "M-08.stage.store",
            &[store],
            "the store's work for the lines: writer, chunk files, transactions, budget check",
        ),
    ];
    for result in &results {
        print!("{}", console_benchmarks::report::result_text(result));
    }

    let out = suite_results_dir();
    let run_id = console_benchmarks::result::default_run_id();
    ensure!(
        console_benchmarks::report::write_results("flood", &out, &run_id, &results),
        "the results could not be written"
    );
    match save_baselines(&out, &suite_baseline_out_dir(), MachineConditions::Quiet) {
        Ok(report) => println!("baseline candidates: {report}"),
        Err(error) => println!("baseline candidates not stored: {error}"),
    }
    let produced: Vec<String> = results.iter().map(|r| r.metric.clone()).collect();
    if produced.iter().any(|m| baseline_dir().join(format!("{m}.json")).is_file()) {
        let report = compare_dirs_only(
            &baseline_dir(),
            &out,
            &GateOptions::default(),
            Some(produced.as_slice()),
        )
        .map_err(|error| anyhow!("cannot compare with the baselines: {error}"))?;
        println!("{report}");
        if !report.passed() {
            problems.push("a metric regressed against its baseline".to_owned());
        }
    } else {
        println!("no baselines of M-08 in {}: not judged", baseline_dir().display());
    }
    ensure!(problems.is_empty(), "{}", problems.join("; "));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Stage: the pseudoterminal alone
// ---------------------------------------------------------------------------------------------

/// What the pseudoterminal stage read.
struct PtyStage {
    /// MB/s of the kernel's bytes.
    rate: f64,
    /// How it read: the reads, their mean size, and the kernel's CPU time where the system
    /// says it (`/proc/<pid>/stat` on Linux).
    reads: String,
    /// The first [`CAPTURE_BYTES`] the pseudoterminal gave: what a session host feeds its
    /// emulator ([`stage_host_side`]).
    captured: Vec<u8>,
    /// Bytes the pseudoterminal gave in all, for [`STAGE_BYTES`] of the kernel's.
    read: u64,
}

/// Bytes of the pseudoterminal's output kept for [`stage_host_side`].
const CAPTURE_BYTES: usize = 32 * 1024 * 1024;

/// The kernel writes [`STAGE_BYTES`] into a pseudoterminal that is read as fast as it gives;
/// MB/s of the kernel's bytes from the first byte read to the end marker. Keeps the first
/// [`CAPTURE_BYTES`] it reads.
fn stage_pty() -> anyhow::Result<PtyStage> {
    use console_pty::{Pty, PtyBackend, PtySize, SpawnSpec};
    let backend = PtyBackend::native_default()?;
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    env.push((ROLE.into(), "flood".into()));
    env.push((BYTES.into(), STAGE_BYTES.to_string().into()));
    let spec = SpawnSpec {
        program: std::env::current_exe()?.into_os_string(),
        args: Vec::new(),
        cwd: None,
        env,
        size: PtySize::new(80, 24),
    };
    let (pty, mut reader, mut writer) = Pty::spawn(&backend, &spec)?;
    let pid = pty.pid();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let finder = memchr::memmem::Finder::new(END_MARKER.as_bytes());
        let mut buf = vec![0u8; 64 * 1024];
        let mut carry: Vec<u8> = Vec::new();
        let mut captured: Vec<u8> = Vec::with_capacity(CAPTURE_BYTES);
        let mut read = 0u64;
        let mut reads = 0u64;
        let mut first: Option<Instant> = None;
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            first.get_or_insert_with(Instant::now);
            read += n as u64;
            reads += 1;
            let room = CAPTURE_BYTES - captured.len();
            captured.extend_from_slice(&buf[..n.min(room)]);
            carry.extend_from_slice(&buf[..n]);
            if finder.find(&carry).is_some() {
                let elapsed = first.map(|first| first.elapsed());
                let _ = done.send(elapsed.map(|elapsed| (elapsed, captured, read, reads)));
                return;
            }
            let keep = carry.len().saturating_sub(END_MARKER.len());
            carry.drain(..keep);
        }
        let _ = done.send(None);
    });
    // A terminal answers the console host's start-up query (primary device attributes).
    writer.write_all(b"\x1b[?1;0c")?;
    let finished = finished.recv_timeout(STAGE_LIMIT);
    // Before the kill: the kernel has written its end marker and is still this adapter's
    // (a zombie at most: it is reaped only when the `Pty` is dropped).
    let kernel_cpu = linux_cpu_time(pid);
    let _ = pty.kill();
    drop(pty);
    let (elapsed, captured, read, reads) = finished
        .map_err(|_| anyhow!("no end marker within {STAGE_LIMIT:?}"))?
        .context("the output ended before the end marker")?;
    let cpu = kernel_cpu.map_or_else(
        || "unknown here".to_owned(),
        |(user, system)| {
            format!(
                "{:.0} ms in the program and {:.0} ms in the system, of {:.0} ms ({:.2} cores)",
                user.as_secs_f64() * 1e3,
                system.as_secs_f64() * 1e3,
                elapsed.as_secs_f64() * 1e3,
                (user + system).as_secs_f64() / elapsed.as_secs_f64()
            )
        },
    );
    let reads = format!(
        "{reads} reads of {:.0} bytes on average; the kernel's CPU time {cpu}",
        read as f64 / reads.max(1) as f64
    );
    Ok(PtyStage { rate: STAGE_BYTES as f64 / MB / elapsed.as_secs_f64(), reads, captured, read })
}

/// The user and system CPU time of process `pid` from `/proc/<pid>/stat` (Linux; `None`
/// elsewhere or when it cannot be read). On Linux the kernel of the pseudoterminal stage is
/// CPU-bound in the system: each line it writes goes through the terminal's output processing
/// (the newline becomes CR LF), two writes into the pseudoterminal per line.
fn linux_cpu_time(pid: u32) -> Option<(Duration, Duration)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The fields after the command name, which is in parentheses and may hold spaces, start
    // with field 3 (the state); utime is field 14 and stime field 15, in clock ticks of 1/100 s
    // (USER_HZ, which Linux keeps at 100 in /proc on every architecture).
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = |field: usize| fields.get(field - 3)?.parse::<u32>().ok();
    let tick = Duration::from_millis(10);
    Some((tick * ticks(14)?, tick * ticks(15)?))
}

// ---------------------------------------------------------------------------------------------
// The session host's work without its I/O: where the host stage's time goes
// ---------------------------------------------------------------------------------------------

/// What a session host does with the pseudoterminal's output, in one thread and without its
/// I/O, on `captured` (the start of the flood as the pseudoterminal gave it, `read` bytes of
/// it for [`STAGE_BYTES`] of the kernel's): the emulator alone, fed in 64 KiB writes with its
/// output and replies taken as the host takes them (`console_session::engine`); then also the
/// emulator's lines turned into their wire form (`console_session::convert::wire_segments`);
/// then also those encoded, as the host's `output` messages carry them; and the real engine
/// ([`stage_engine`]). MB/s of the kernel's bytes each, the better of two passes.
fn stage_host_side(captured: &[u8], read: u64) -> anyhow::Result<String> {
    use bytes::BytesMut;
    use console_protocol::common::STREAM_TARGET_LEN;
    use console_protocol::host::pb as host_pb;
    use console_terminal::{Chunk, DefaultEmulator, MarkerScanner, OutputEvent, ScreenOptions};
    use prost::Message as _;
    #[derive(Clone, Copy, PartialEq)]
    enum Part {
        Emulator,
        Lines,
        Encoded,
        Framed,
    }
    /// The encoded `lines` as one `output` message's frame, as the engine frames it.
    fn frame(lines: &[u8], run: &[u8]) -> anyhow::Result<bytes::Bytes> {
        let stream = host_pb::output_stream::Stream::Run(run.to_vec());
        let stream = host_pb::OutputStream { stream: Some(stream) };
        Ok(console_protocol::host::output_frame(1, &stream, 1, lines, 1)?.0)
    }
    let run = RunId::new().to_wire();
    let pass = |part: Part| -> anyhow::Result<(Duration, usize)> {
        let mut emulator = DefaultEmulator::new(80, 24, ScreenOptions::default())
            .map_err(|error| anyhow!("{error}"))?;
        let mut scanner = MarkerScanner::default();
        let mut lines = 0usize;
        let mut encoded: Vec<u8> = Vec::with_capacity(128 * 1024);
        let mut wire = Vec::new();
        let mut take = |events: Vec<OutputEvent>, lines: &mut usize, encoded: &mut Vec<u8>| {
            // As the engine batches them: messages of about 64 KiB, the last one of each feed
            // shorter.
            let (mut batch, mut batch_len) = (BytesMut::new(), 0usize);
            for event in events {
                let OutputEvent::Line(line) = event else { continue };
                if part == Part::Emulator {
                    *lines += 1;
                    continue;
                }
                // The lines in their wire form, as the engine makes them.
                wire.clear();
                console_session::convert::wire_segments(line, &mut wire);
                *lines += wire.len();
                if part == Part::Encoded {
                    for line in &wire {
                        if encoded.len() > 64 * 1024 {
                            encoded.clear();
                        }
                        line.encode_length_delimited(encoded)
                            .map_err(|error| anyhow!("encode: {error}"))?;
                    }
                }
                if part == Part::Framed {
                    for line in wire.drain(..) {
                        let len = line.encoded_len() + 4;
                        if batch_len + len > STREAM_TARGET_LEN && !batch.is_empty() {
                            drop(frame(&batch, &run)?);
                            batch.clear();
                            batch_len = 0;
                        }
                        console_protocol::host::push_output_line(&line, &mut batch);
                        batch_len += len;
                    }
                }
            }
            if !batch.is_empty() {
                drop(frame(&batch, &run)?);
            }
            anyhow::Ok(())
        };
        let started = Instant::now();
        for write in captured.chunks(64 * 1024) {
            // The engine scans for its markers first and keeps the bytes in a piece of its own.
            let scanned;
            let mut rest = if part == Part::Framed {
                let mut piece = Vec::new();
                for chunk in scanner.feed(write) {
                    if let Chunk::Vt(bytes) = chunk {
                        piece.extend_from_slice(bytes);
                    }
                }
                scanned = piece;
                &scanned[..]
            } else {
                write
            };
            while !rest.is_empty() {
                let used = emulator.feed(rest);
                ensure!(used > 0, "the emulator took no input");
                rest = &rest[used..];
                take(emulator.take_output(), &mut lines, &mut encoded)?;
                drop(emulator.take_replies());
            }
        }
        take(emulator.finish_run(), &mut lines, &mut encoded)?;
        Ok((started.elapsed(), lines))
    };
    // The kernel's bytes the captured output stands for.
    let kernel_bytes = captured.len() as f64 * STAGE_BYTES as f64 / read.max(1) as f64;
    let mut report = format!(
        "{:.1} MB of pseudoterminal output ({:.3} bytes per kernel byte):",
        captured.len() as f64 / MB,
        read as f64 / STAGE_BYTES as f64
    );
    for (part, name) in [
        (Part::Emulator, "emulator"),
        (Part::Lines, "+ lines in their wire form"),
        (Part::Encoded, "+ their encoding"),
        (Part::Framed, "the emulator and lines, scanned before and framed as messages"),
    ] {
        let mut best = Duration::MAX;
        let mut lines = 0;
        for _ in 0..2 {
            let (elapsed, produced) = pass(part)?;
            best = best.min(elapsed);
            lines = produced;
        }
        report.push_str(&format!(
            " {name} {:.1} MB/s ({lines} lines);",
            kernel_bytes / MB / best.as_secs_f64()
        ));
    }
    let (mut engine, mut daemon) = (Duration::MAX, Duration::MAX);
    for _ in 0..2 {
        let (engine_time, daemon_time) = stage_engine(captured)?;
        (engine, daemon) = (engine.min(engine_time), daemon.min(daemon_time));
    }
    report.push_str(&format!(
        " the session host's engine {:.1} MB/s; the daemon's decoding of its frames {:.1} MB/s",
        kernel_bytes / MB / engine.as_secs_f64(),
        kernel_bytes / MB / daemon.as_secs_f64()
    ));
    Ok(report)
}

/// The session host's engine itself (`console_session::Engine`, the libghostty-vt screen) on
/// one thread, fed `captured` 64 KiB at a time as the host feeds it, with a daemon's link in
/// memory that acknowledges every reliable message and returns its credit at once
/// (`consoled::hosts::Link`, as the engine's tests drive it). Returns the engine's time
/// (scanner, emulator, lines in their wire form, framing, budget and credit) and the
/// daemon's (each frame decoded as its reader decodes it, then `Link::receive`, which turns its
/// lines into the domain's types).
fn stage_engine(captured: &[u8]) -> anyhow::Result<(Duration, Duration)> {
    use bytes::BytesMut;
    use console_protocol::common::codec;
    use console_protocol::frame::HEADER_LEN;
    use console_protocol::host::pb as host_pb;
    use console_session::{Action, Engine};
    use consoled::hosts::Link;
    use prost::Message as _;

    type HostEngine = Engine<console_terminal::DefaultScreen>;

    /// Moves every frame of the engine to the daemon's link and every answer back until
    /// neither has anything left; returns the daemon's share of the time.
    fn pump(engine: &mut HostEngine, link: &mut Link) -> anyhow::Result<Duration> {
        let at = Timestamp(1);
        let mut daemon = Duration::ZERO;
        loop {
            let mut moved = false;
            while let Some(frame) = engine.poll_message() {
                moved = true;
                let started = Instant::now();
                let mut buf = BytesMut::from(&frame[..]);
                let message = codec()
                    .decode::<host_pb::HostMessage>(&mut buf)?
                    .context("a frame of the engine is whole")?;
                let event = link.receive(message, (frame.len() - HEADER_LEN) as u64)?;
                let (status, acked) = match &event {
                    Some(FromHost::Status(_)) => (true, None),
                    Some(FromHost::Event { seq, credit, .. }) => (false, Some((*seq, *credit))),
                    _ => (false, None),
                };
                // The daemon is done with the message's lines (dropping them is its work too).
                drop(event);
                daemon += started.elapsed();
                if status {
                    link.resume(0)?;
                }
                if let Some((seq, credit)) = acked {
                    link.ack(seq)?;
                    link.consumed(credit);
                }
            }
            while let Some(message) = link.poll_message() {
                moved = true;
                let len = message.encoded_len() as u64;
                engine.receive(message, len, at)?;
            }
            if !moved {
                return Ok(daemon);
            }
        }
    }

    let channel = Channel::new("f-m08-engine")?;
    let kernel_session = KernelSessionId::new();
    let mut engine: HostEngine = Engine::new(kernel_session, channel.clone(), "m08");
    let mut link = Link::new(DaemonIdentity::new("m08", channel), Some(kernel_session));
    let hello = engine.hello();
    let len = (hello.len() - HEADER_LEN) as u64;
    let mut buf = BytesMut::from(&hello[..]);
    let hello = codec().decode::<host_pb::HostMessage>(&mut buf)?.context("the hello")?;
    link.receive(hello, len)?;
    engine.hello_answered(link.poll_message().context("the daemon's answer")?)?;
    pump(&mut engine, &mut link)?;
    let launch = role_launch("flood", 0)?;
    let size = TerminalSize::new(80, 24)?;
    link.command(&HostCommand::Launch { launch, size, raw_run: Some(RunId::new()) })?;
    pump(&mut engine, &mut link)?;
    while let Some(action) = engine.poll_action() {
        if let Action::Spawn { .. } = action {
            engine.spawned(Timestamp(1), None);
        }
    }
    pump(&mut engine, &mut link)?;
    let mut daemon = Duration::ZERO;
    let started = Instant::now();
    for chunk in captured.chunks(64 * 1024) {
        let mut offset = 0;
        while offset < chunk.len() {
            ensure!(engine.wants_pty_output(), "the engine takes no output with nothing unsent");
            offset += engine.pty_output(&chunk[offset..], Timestamp(2));
            engine.tick(Duration::from_secs(1));
            while engine.poll_action().is_some() {}
            daemon += pump(&mut engine, &mut link)?;
        }
    }
    let elapsed = started.elapsed();
    Ok((elapsed.saturating_sub(daemon), daemon))
}

// ---------------------------------------------------------------------------------------------
// Stage: a session host and a daemon that acknowledges at once
// ---------------------------------------------------------------------------------------------

/// What the host stage measured.
struct HostStage {
    /// MB/s of the kernel's bytes.
    rate: f64,
    /// The host's CPU time over that span, and its own timing counters when it was built with
    /// them (`console-host` feature `profile`).
    inside: String,
}

/// The `console-host` binary of this profile, a child of this test (not detached), launches the
/// kernel; this test is its daemon and acknowledges and returns the credit of every message at
/// once. MB/s of the kernel's bytes from the first `output` message to the last, with the
/// host's CPU time (all its threads) over that span.
fn stage_host(profile: &Path) -> anyhow::Result<HostStage> {
    let dir = tempfile::Builder::new().prefix("m08-host").tempdir()?;
    let registry = dir.path().join("registry");
    let channel = Channel::new(format!("f-m08-{}", std::process::id() % 100_000))?;
    let kernel_session = KernelSessionId::new();
    let program = profile.join(format!("console-host{}", std::env::consts::EXE_SUFFIX));
    ensure!(
        program.is_file(),
        "{} is missing: build `console-host` with this profile",
        program.display()
    );
    let mut command = Command::new(&program);
    command
        .args([
            OsString::from("--channel"),
            channel.as_str().into(),
            "--kernel-session".into(),
            kernel_session.to_string().into(),
            "--registry-dir".into(),
            registry.clone().into_os_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.path().join("host.log"))?);
    console_integration_tests::os::quiet(&mut command);
    let host = ChildGuard(command.spawn().context("start console-host")?);
    let cpu = || console_integration_tests::os::child_stats(&host.0).cpu_time;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let measured = runtime.block_on(async {
        let identity = DaemonIdentity::new("m08-bench", channel.clone());
        let mut conn =
            consoled::hosts::connect_when_listening(kernel_session, &identity, STEP).await?;
        conn.resume(0).await?;
        let launch = role_launch("flood", STAGE_BYTES)?;
        let size = TerminalSize::new(80, 24)?;
        conn.send(&HostCommand::Launch { launch, size, raw_run: Some(RunId::new()) }).await?;
        // When the first and the last output arrived, with the host's CPU time then.
        let mut first: Option<(Instant, Option<Duration>)> = None;
        let mut last: Option<(Instant, Option<Duration>)> = None;
        let (mut messages, mut bytes) = (0u64, 0u64);
        let deadline = tokio::time::Instant::now() + STAGE_LIMIT;
        loop {
            let next = tokio::time::timeout_at(deadline, conn.next())
                .await
                .map_err(|_| anyhow!("the host did not finish within {STAGE_LIMIT:?}"))??;
            match next {
                Some(FromHost::Event { seq, event, credit }) => {
                    if matches!(event, HostEvent::Output { .. }) {
                        let now = (Instant::now(), cpu());
                        first.get_or_insert(now);
                        last = Some(now);
                        messages += 1;
                        bytes += credit;
                    }
                    conn.ack(seq).await?;
                    conn.consumed(credit).await?;
                }
                Some(_) => {}
                None => break,
            }
        }
        anyhow::Ok(first.zip(last).map(|(first, last)| (first, last, messages, bytes)))
    });
    drop(host);
    let ((first, cpu_first), (last, cpu_last), messages, bytes) =
        measured?.context("the host sent no output")?;
    let seconds = (last - first).as_secs_f64();
    let cpu = match (cpu_first, cpu_last) {
        (Some(from), Some(to)) => format!(
            "the host's CPU time over the span {:.0} ms of {:.0} ms ({:.2} cores)",
            (to - from).as_secs_f64() * 1e3,
            seconds * 1e3,
            (to - from).as_secs_f64() / seconds
        ),
        _ => "the host's CPU time unknown".to_owned(),
    };
    let log = std::fs::read_to_string(dir.path().join("host.log")).unwrap_or_default();
    let counters: Vec<&str> =
        log.lines().filter(|line| line.contains("console_host::profile")).collect();
    let inside = format!(
        "{cpu}; {messages} output messages of {:.1} KiB on average{}{}",
        bytes as f64 / 1024.0 / messages.max(1) as f64,
        if counters.is_empty() { "" } else { "; the host's counters: " },
        counters.join(" | ")
    );
    Ok(HostStage { rate: STAGE_BYTES as f64 / MB / seconds, inside })
}

/// A child process, killed and reaped on drop unless it has exited.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if !matches!(self.0.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---------------------------------------------------------------------------------------------
// Stage: the store
// ---------------------------------------------------------------------------------------------

/// What a store stage measured: MB/s, where an average commit's time went (with the search
/// index's build, if any), and the idle steps of that build.
type StoreStage = (f64, String, Option<IdleSteps>);

/// The idle steps after a store stage ([`search_index`]).
#[derive(Debug, Default, Clone, Copy)]
struct IdleSteps {
    /// The slowest step of indexing.
    indexing: Duration,
    /// The slowest checkpoint between them.
    checkpoint: Duration,
    /// The first checkpoint, of what the stage's commits left in the write-ahead log (SQLite
    /// checkpoints inside a commit at `wal_autocheckpoint` frames, so that bounds it): a job
    /// that comes right after a session printed may wait for it.
    after_commits: Duration,
    /// The frames that first checkpoint copied.
    after_commits_frames: u64,
}

/// The daemon's store work for [`STAGE_BYTES`] of the same lines: lines handed to the run's
/// writer as host messages bring them (64 KiB at a time), written to the chunk file with each
/// message (where the daemon returns their output credit, `WRITE_BYTES`, ADR-114), and
/// published (the chunk file flushed, the rows) with the size delta, the budget check, and the
/// acknowledged sequence whenever `commit_bytes` of written lines wait (spec §10.2), with a
/// surface budget small enough that output is removed as it goes. MB/s of the kernel's bytes.
///
/// `bytes` of lines. Also returns where the time of an average commit went, with the search
/// index built afterwards if `index` ([`search_index`]), and the slowest idle steps of that.
fn stage_store(bytes: u64, commit_bytes: u64, index: bool) -> anyhow::Result<StoreStage> {
    let dir = tempfile::Builder::new().prefix("m08-store").tempdir()?;
    let mut store = Store::open(&dir.path().join("store"))?;
    store.set_budgets(Budgets { surface: STORE_STAGE_BUDGET, total: u64::MAX });
    let (mut document, kernel, run) = stored_run(&mut store)?;
    let source = OutputSource::Run(run);
    let total = bytes / LINE_BYTES;
    let per_message = 64 * 1024 / LINE_BYTES;
    let mut writer = store.output_writer(source)?;
    let mut next = 0u64;
    let mut seq = 0u64;
    // Chunk-file bytes written since the last commit.
    let mut waiting = 0u64;
    // Time spent appending lines, writing them to the chunk file, making the chunk files
    // durable, writing the rows, and committing.
    let mut spent = [Duration::ZERO; 5];
    let mut clock = Instant::now();
    let mut lap = |slot: usize, spent: &mut [Duration; 5]| {
        let now = Instant::now();
        spent[slot] += now - clock;
        clock = now;
    };
    let started = Instant::now();
    while next < total {
        let end = (next + per_message).min(total);
        let lines: Vec<LogicalLine> = (next..end)
            .map(|n| Ok(LogicalLine::segment(StyledText::plain(flood_line(n))?, 79, false)))
            .collect::<anyhow::Result<_>>()?;
        lap(0, &mut spent);
        writer.append(next, &lines)?;
        next = end;
        lap(0, &mut spent);
        if writer.pending_bytes() >= WRITE_BYTES || next == total {
            waiting += writer.pending_bytes();
            store.write_output(&mut writer)?;
            lap(1, &mut spent);
        }
        if waiting >= commit_bytes || next == total {
            seq += 1;
            waiting = 0;
            let mut txn = store.begin()?;
            let size = txn.publish(&mut writer)?;
            lap(2, &mut spent);
            let grown = document.grow_output(source, size)?;
            txn.apply_delta(&grown)?;
            for pruned in txn.enforce_budgets()? {
                let removed = document.remove_output(pruned.source, pruned.first_line)?;
                txn.apply_delta(&removed)?;
            }
            txn.set_acked_seq(kernel, seq)?;
            lap(3, &mut spent);
            txn.commit()?;
            lap(4, &mut spent);
            // Everything appended is committed here.
            if started.elapsed() > STORE_STAGE_LIMIT {
                break;
            }
        }
    }
    let elapsed = started.elapsed();
    let kept = store.output_size(source)?;
    ensure!(kept.lines == next, "the store holds {} lines, not {next}", kept.lines);
    ensure!(next < total || kept.first_line > 0, "the store stage removed no output");
    let per = |slot: usize| spent[slot].as_secs_f64() * 1e3 / seq.max(1) as f64;
    let mut breakdown = format!(
        "{:.0} MB in {:.1} s, {:.2} ms over {seq} commits: lines {:.2} ms, writes {:.2} ms, \
         chunk files durable {:.2} ms, rows {:.2} ms, commit {:.2} ms",
        (next * LINE_BYTES) as f64 / MB,
        elapsed.as_secs_f64(),
        elapsed.as_secs_f64() * 1e3 / seq.max(1) as f64,
        per(0),
        per(1),
        per(2),
        per(3),
        per(4)
    );
    let mut steps = None;
    if index {
        let (report, idle) = search_index(&mut store)?;
        breakdown.push_str("; ");
        breakdown.push_str(&report);
        steps = Some(idle);
    }
    Ok(((next * LINE_BYTES) as f64 / MB / elapsed.as_secs_f64(), breakdown, steps))
}

/// Most one idle step of indexing may take: a job that arrives meanwhile waits for it (M2-14:
/// some steps took about 140 ms, an FTS5 merge or a checkpoint inside them; now each is a
/// bounded step of its own). Reported, not gated: a checkpoint, and on a new builder any step
/// that touches disk the volume has not read yet, waits for the disk.
const UPKEEP_STEP_BOUND: Duration = Duration::from_millis(25);

/// The value at `share` (0 to 1) of sorted `values`.
fn percentile(values: &[Duration], share: f64) -> Duration {
    let last = values.len().saturating_sub(1);
    values.get((last as f64 * share).round() as usize).copied().unwrap_or_default()
}

/// p50, p99, and the slowest of `steps`, in ms.
fn step_times(steps: &mut [Duration]) -> String {
    steps.sort();
    format!(
        "p50 {:.2} ms, p99 {:.2} ms, slowest {:.2} ms",
        percentile(steps, 0.5).as_secs_f64() * 1e3,
        percentile(steps, 0.99).as_secs_f64() * 1e3,
        percentile(steps, 1.0).as_secs_f64() * 1e3
    )
}

/// Builds the search index of the output the store keeps, after the timing, step by step as
/// the daemon's idle store thread does (`consoled::storage`: a checkpoint of the write-ahead
/// log when one is due, else a step of indexing, which merges the index's segments when that
/// is due), and reports its size beside the chunk files and how long its steps take. Also
/// returns the slowest of them, and the first checkpoint after the stage.
fn search_index(store: &mut Store) -> anyhow::Result<(String, IdleSteps)> {
    // What the stage's commits left in the write-ahead log: SQLite checkpoints it inside the
    // commit that takes it to `wal_autocheckpoint` frames, which bounds it; the daemon's idle
    // store thread checkpoints it as a step of its own once the session stops printing. Not
    // part of the indexing's steps.
    let left = store.wal_frames()?;
    let started = Instant::now();
    store.checkpoint_if_due()?;
    let flood_checkpoint = started.elapsed();
    let (mut indexing, mut checkpoints) = (Vec::new(), Vec::new());
    let started = Instant::now();
    loop {
        let step = Instant::now();
        if store.checkpoint_if_due()? {
            checkpoints.push(step.elapsed());
            continue;
        }
        let step = Instant::now();
        let more = store.index_output(IndexLimits::DEFAULT)?;
        indexing.push(step.elapsed());
        if !more || started.elapsed() > STORE_STAGE_LIMIT {
            // The checkpoint of what the last steps wrote, when one is due.
            let step = Instant::now();
            if store.checkpoint_if_due()? {
                checkpoints.push(step.elapsed());
            }
            break;
        }
    }
    let built = started.elapsed();
    let stopped = if built > STORE_STAGE_LIMIT { " (stopped at its time limit)" } else { "" };
    let chunks = store.output_disk_bytes(None)?;
    let disk = store.search_index_disk_bytes()?;
    let counted = store.search_index_bytes()?;
    let mut steps: Vec<Duration> = indexing.iter().chain(&checkpoints).copied().collect();
    let all = step_times(&mut steps);
    let (count, checkpointed) = (indexing.len(), checkpoints.len());
    let indexing_times = step_times(&mut indexing);
    let checkpoint_times = step_times(&mut checkpoints);
    Ok((
        format!(
            "the stage left {left} frames in the write-ahead log, checkpointed in {:.1} ms; \
             search index {:.1} MB on disk ({:.1} % of {:.1} MB of chunk files), counted at \
             {:.1} MB, built at {:.1} MB/s in idle steps{stopped} ({all}): {count} of indexing \
             ({}), {checkpointed} checkpoints ({})",
            flood_checkpoint.as_secs_f64() * 1e3,
            disk as f64 / MB,
            disk as f64 * 100. / chunks.max(1) as f64,
            chunks as f64 / MB,
            counted as f64 / MB,
            chunks as f64 / MB / built.as_secs_f64().max(1e-9),
            indexing_times,
            checkpoint_times,
        ),
        IdleSteps {
            indexing: percentile(&indexing, 1.0),
            checkpoint: percentile(&checkpoints, 1.0),
            after_commits: flood_checkpoint,
            after_commits_frames: left,
        },
    ))
}

/// Rounds of [`stage_flush_handle`] per kind of handle.
const FLUSH_HANDLE_ROUNDS: usize = 12;

/// How long a write through a chunk file's writing handle takes while the file is flushed
/// through a second handle (ADR-114 decision 7: the flush thread flushes while the store thread
/// writes): the second handle either the first duplicated (`File::try_clone`; on Windows the
/// same file object, whose synchronous I/O is serialized) or the file opened again, as
/// `console_store` does. Each round writes 4 MiB, starts its flush on another thread, writes
/// 64 KiB more meanwhile, and times that write and the flush. Returns p50 and the slowest of
/// each, per kind.
fn stage_flush_handle() -> anyhow::Result<String> {
    let dir = tempfile::Builder::new().prefix("m08-handle").tempdir()?;
    let block = vec![b'x'; 4 * 1024 * 1024];
    let more = vec![b'y'; 64 * 1024];
    let mut report = Vec::new();
    for reopened in [false, true] {
        let (mut writes, mut flushes) = (Vec::new(), Vec::new());
        for round in 0..FLUSH_HANDLE_ROUNDS {
            let path = dir.path().join(format!("{reopened}-{round}"));
            let mut file =
                std::fs::OpenOptions::new().create_new(true).read(true).write(true).open(&path)?;
            file.write_all(&block)?;
            let flusher = if reopened {
                std::fs::OpenOptions::new().write(true).open(&path)?
            } else {
                file.try_clone()?
            };
            let (started, flushing) = std::sync::mpsc::channel();
            let flush = std::thread::spawn(move || {
                let _ = started.send(());
                let at = Instant::now();
                flusher.sync_data().map(|()| at.elapsed())
            });
            flushing.recv()?;
            // The flush is under way once its thread runs; a write of 4 MiB takes milliseconds
            // to flush even on a fast volume.
            std::thread::sleep(Duration::from_micros(500));
            let at = Instant::now();
            file.write_all(&more)?;
            writes.push(at.elapsed());
            let flushed = flush.join().map_err(|_| anyhow!("the flush thread panicked"))??;
            flushes.push(flushed);
        }
        writes.sort();
        flushes.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        report.push(format!(
            "{}: the write p50 {:.3} ms, slowest {:.3} ms; the flush p50 {:.1} ms, slowest {:.1} ms",
            if reopened { "the file opened again" } else { "a duplicated handle" },
            ms(percentile(&writes, 0.5)),
            ms(percentile(&writes, 1.0)),
            ms(percentile(&flushes, 0.5)),
            ms(percentile(&flushes, 1.0)),
        ));
    }
    Ok(report.join("; "))
}

/// The store's work for `bytes` of the same lines (or those sent within `STORE_STAGE_LIMIT`)
/// through the daemon's store thread (`consoled::storage`) with the daemon's policy
/// (`consoled::notebook`): lines handed over as host messages bring them (64 KiB), written to
/// the chunk file with each message (`WRITE_BYTES`) with their output credit returned after
/// the write (ADR-114), and a commit (rows, budget check, acknowledged
/// sequence) once 256 KB wait and no acknowledgement is on its way (ADR-113); the chunk files
/// are flushed on the store's flush thread while later lines are written. The host sends only
/// within its credit window (1 MB, spec §10.3) and is otherwise instant. Without the document's
/// size delta (one row per commit; the store stage has it). MB/s of the kernel's bytes, the
/// commits it took, the bytes sent, and how long the credit of a write took to come back from
/// the moment its job was queued (p50, p99, slowest): the store thread's part of the credit
/// round trip, writes waiting behind commits included.
fn stage_store_thread(bytes: u64) -> anyhow::Result<(f64, u64, u64, String)> {
    use consoled::notebook::{Effect, HostRequest};
    use consoled::storage::{Commit, Done, Job, Step};
    use tokio::sync::oneshot;

    /// The write of every line not written yet, and their credit after it.
    fn write(steps: &mut Vec<Step>, kernel: KernelSessionId, unwritten: &mut u64) {
        if *unwritten > 0 {
            steps.push(Step::Write { kernel });
            let credit = HostRequest::Credit { credit: *unwritten };
            steps.push(Step::Effects(vec![Effect::Host { kernel, request: credit }]));
            *unwritten = 0;
        }
    }

    let dir = tempfile::Builder::new().prefix("m08-thread").tempdir()?;
    let mut store = Store::open(&dir.path().join("store"))?;
    store.set_budgets(Budgets { surface: STORE_STAGE_BUDGET, total: u64::MAX });
    let (_, kernel, run) = stored_run(&mut store)?;
    let source = OutputSource::Run(run);
    let (handle, mut reports, thread) = consoled::storage::start(store)?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let total = bytes / LINE_BYTES;
    let per_message = 64 * 1024 / LINE_BYTES;
    let flush_bytes = console_store::output::FLUSH_BYTES;
    let measured = runtime.block_on(async {
        // When each write's job was queued, in order; and how long each credit took.
        let mut queued: std::collections::VecDeque<Instant> = std::collections::VecDeque::new();
        let mut round_trips: Vec<Duration> = Vec::new();
        let mut credit = console_protocol::host::DAEMON_UNFLUSHED_BUDGET;
        let mut counted = console_store::StreamSize::default();
        let (mut unwritten, mut unflushed, mut seq, mut commits) = (0u64, 0u64, 0u64, 0u64);
        let mut durable: Option<oneshot::Receiver<()>> = None;
        let mut next = 0u64;
        // The lines the stage sends: all of them, or those sent until its time limit.
        let mut total = total;
        let started = Instant::now();
        loop {
            if started.elapsed() > STORE_STAGE_LIMIT {
                total = total.min(next);
            }
            let mut steps = Vec::new();
            let mut commit = |steps: &mut Vec<Step>,
                              unwritten: &mut u64,
                              unflushed: &mut u64,
                              counted: &console_store::StreamSize,
                              seq: u64| {
                write(steps, kernel, unwritten);
                let (done, receiver) = oneshot::channel();
                steps.push(Step::Commit(Commit {
                    publish: Some(kernel),
                    expect: vec![(source, counted.size())],
                    acked: Some((kernel, seq)),
                    ..Commit::default()
                }));
                steps.push(Step::Effects(vec![Effect::Notify(done)]));
                *unflushed = 0;
                commits += 1;
                receiver
            };
            // The host sends while its credit lasts.
            while next < total && credit >= per_message * LINE_BYTES {
                let end = (next + per_message).min(total);
                let lines: Vec<LogicalLine> = (next..end)
                    .map(|n| Ok(LogicalLine::segment(StyledText::plain(flood_line(n))?, 79, false)))
                    .collect::<anyhow::Result<_>>()?;
                let message = (end - next) * LINE_BYTES;
                counted.append(next, &lines)?;
                steps.push(Step::Append { kernel, source, first_line: next, lines });
                next = end;
                seq += 1;
                credit -= message;
                unwritten += message;
                unflushed += message;
                if unflushed >= flush_bytes && durable.is_none() {
                    durable =
                        Some(commit(&mut steps, &mut unwritten, &mut unflushed, &counted, seq));
                } else if unwritten >= WRITE_BYTES {
                    write(&mut steps, kernel, &mut unwritten);
                }
            }
            // A flush that waited for the acknowledgement before it, and the last one.
            let due = unflushed >= flush_bytes || (next == total && unflushed > 0);
            if due && durable.is_none() {
                durable = Some(commit(&mut steps, &mut unwritten, &mut unflushed, &counted, seq));
            }
            if !steps.is_empty() {
                let writes = steps.iter().filter(|step| matches!(step, Step::Write { .. })).count();
                let permit = handle.reserve().await?;
                queued.extend(std::iter::repeat_n(Instant::now(), writes));
                permit.send(Job { steps });
            }
            if next == total && unflushed == 0 && durable.is_none() {
                break;
            }
            match reports.recv().await {
                Some(Done::Effects(effects)) => {
                    for effect in effects {
                        match effect {
                            Effect::Host {
                                request: HostRequest::Credit { credit: back }, ..
                            } => {
                                credit += back;
                                if let Some(at) = queued.pop_front() {
                                    round_trips.push(at.elapsed());
                                }
                            }
                            Effect::Notify(done) => {
                                let _ = done.send(());
                            }
                            _ => {}
                        }
                    }
                }
                Some(Done::Pruned(_)) => {}
                // The flood stores no CROP assets.
                Some(Done::AssetsLost(assets)) => bail!("the store lost {} assets", assets.len()),
                Some(Done::Failed(why)) => bail!("the store failed: {why}"),
                None => bail!("the store thread ended"),
            }
            if durable.as_mut().is_some_and(|receiver| receiver.try_recv().is_ok()) {
                durable = None;
            }
        }
        let elapsed = started.elapsed();
        let size = handle.read(move |store| store.output_size(source)).await??;
        ensure!(size.lines == total, "the store holds {} lines, not {total}", size.lines);
        let all = total == bytes / LINE_BYTES;
        ensure!(!all || size.first_line > 0, "the stage removed no output");
        let sent = total * LINE_BYTES;
        let credit = step_times(&mut round_trips);
        anyhow::Ok((sent as f64 / MB / elapsed.as_secs_f64(), commits, sent, credit))
    });
    drop(handle);
    let _ = thread.join();
    measured
}

/// A stored surface whose kernel session runs one run, as the daemon stores them.
fn stored_run(store: &mut Store) -> anyhow::Result<(Document, KernelSessionId, RunId)> {
    let launch = LaunchSpec { level: KernelLevel::Full, ..role_launch("flood", 0)? };
    let profile = Profile { id: ProfileId::new(), name: "Flood".into(), launch: launch.clone() };
    let mut surface =
        Surface::new(SurfaceId::new(), "Flood".into(), DocumentId::new(), profile.id)?;
    let mut kernel =
        KernelSession::new(KernelSessionId::new(), surface.id, launch, TerminalSize::new(80, 24)?)?;
    kernel.apply(KernelEvent::Hello(KernelLevel::Full))?;
    let record = |kernel: &KernelSession| KernelSessionRecord {
        info: kernel.info(),
        runs_started: kernel.runs_started(),
        started_at: Timestamp(1),
        ended_at: None,
    };
    let mut document = Document::new(surface.document, surface.id);
    let mut txn = store.begin()?;
    txn.put_profile(&profile)?;
    txn.insert_surface(&surface)?;
    txn.insert_kernel_session(&record(&kernel))?;
    let before = surface.revision;
    surface.bind_kernel(&kernel, None)?;
    txn.update_surface(&surface, before)?;
    txn.commit()?;

    let (cell, run) = (CellId::new(), RunId::new());
    let queued =
        document.append_command(cell, run, kernel.id(), "flood".into(), RunOrigin::User)?;
    kernel.submit(run)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&queued)?;
    txn.commit()?;
    ensure!(kernel.dispatch() == Some(run), "the run is handed over");
    let number = kernel.run_started(run)?;
    let started = document.start_run(run, number, Timestamp(10), None, true, 0)?;
    let mut txn = store.begin()?;
    txn.apply_delta(&started)?;
    txn.update_kernel_session(&record(&kernel))?;
    txn.commit()?;
    Ok((document, kernel.id(), run))
}

// ---------------------------------------------------------------------------------------------
// End to end
// ---------------------------------------------------------------------------------------------

/// What the end-to-end flood measured.
struct EndToEnd {
    /// Key to echo with nothing else running, ns.
    idle: Vec<f64>,
    /// Key to echo while the flood ran, ns.
    busy: Vec<f64>,
    /// The flood run's line count as the client saw it grow, with when.
    progress: Vec<(Instant, u64)>,
    /// The flood finished within [`FLOOD_LIMIT`].
    complete: bool,
    /// When the client saw the run finish.
    finished_at: Instant,
    status: RunStatus,
    size: OutputSize,
    /// The last lines, as the client fetched them.
    tail: Vec<String>,
    /// They end with the end marker after the last numbered line.
    tail_ok: bool,
    /// The run's output as the store holds it after the daemon stopped.
    stored: OutputSize,
    /// Bytes of chunk files of the flood's surface after the daemon stopped.
    disk: u64,
    memory_before: u64,
    memory_peak: u64,
    /// How the flood went inside the daemon ([`diagnose`]).
    diagnosis: String,
}

/// How the end-to-end flood went inside the daemon: how often and by how much the client saw
/// the run grow (each growth is a commit the daemon planned), the chunk files the store holds
/// afterwards, and the daemon's warnings and errors.
fn diagnose(harness: &DaemonHarness, progress: &[(Instant, u64)]) -> anyhow::Result<String> {
    let mut gaps: Vec<Duration> = progress.windows(2).map(|w| w[1].0 - w[0].0).collect();
    let mut grown: Vec<u64> = progress.windows(2).map(|w| w[1].1 - w[0].1).collect();
    grown.sort_unstable();
    let median_grown = grown.get(grown.len() / 2).copied().unwrap_or_default();
    let db = store_root(harness).join("db").join("console.db");
    let conn = console_store::rusqlite::Connection::open_with_flags(
        &db,
        console_store::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let (chunks, mean_len, largest): (i64, f64, i64) = conn.query_row(
        "SELECT count(*), coalesce(avg(file_len), 0), coalesce(max(file_len), 0) \
         FROM output_chunks",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let log = harness.log();
    let warnings: Vec<&str> =
        log.lines().filter(|line| line.contains("WARN") || line.contains("ERROR")).collect();
    let mut text = format!(
        "{} growths seen (gaps {}; median {median_grown} lines each); {chunks} chunk files, {:.0} \
         KB on average, the largest {:.0} KB; {} warnings or errors in the daemon log",
        progress.len(),
        step_times(&mut gaps),
        mean_len / 1e3,
        largest as f64 / 1e3,
        warnings.len()
    );
    for line in warnings.iter().take(12) {
        text.push_str("\n  ");
        text.push_str(line);
    }
    Ok(text)
}

impl EndToEnd {
    /// MB/s of the kernel's bytes from the first growth the client saw to the run's end.
    fn overall_rate(&self) -> f64 {
        let Some(&(first_at, first_lines)) = self.progress.first() else { return 0.0 };
        let lines = self.size.lines.saturating_sub(first_lines);
        let seconds = (self.finished_at - first_at).as_secs_f64();
        if seconds <= 0.0 { 0.0 } else { (lines * LINE_BYTES) as f64 / MB / seconds }
    }

    /// MB/s in each quarter of `lines` that the flood got through.
    fn window_rates(&self, lines: u64) -> Vec<f64> {
        let mut rates = Vec::new();
        let Some(&(mut since, mut from)) = self.progress.first() else { return rates };
        for quarter in 1..=4u64 {
            let mark = lines * quarter / 4;
            let Some(&(at, reached)) = self.progress.iter().find(|(_, l)| *l >= mark) else {
                break;
            };
            let seconds = (at - since).as_secs_f64();
            if seconds > 0.0 && reached > from {
                rates.push(((reached - from) * LINE_BYTES) as f64 / MB / seconds);
            }
            (since, from) = (at, reached);
        }
        if rates.is_empty() {
            rates.push(self.overall_rate());
        }
        rates
    }
}

/// What the store was seeded with.
struct Seeded {
    echo: SurfaceId,
    flood: SurfaceId,
    flood_document: DocumentId,
}

/// A workspace with two views: one surface of the echo kernel, one of the flood.
fn seed(harness: &DaemonHarness) -> anyhow::Result<Seeded> {
    let mut store = Store::open(&store_root(harness)).context("open the store to seed it")?;
    let echo_profile =
        Profile { id: ProfileId::new(), name: "Echo".into(), launch: role_launch("echo", 0)? };
    let flood_profile = Profile {
        id: ProfileId::new(),
        name: "Flood".into(),
        launch: role_launch("flood", FLOOD_BYTES)?,
    };
    let echo = Surface::new(SurfaceId::new(), "Echo".into(), DocumentId::new(), echo_profile.id)?;
    let flood =
        Surface::new(SurfaceId::new(), "Flood".into(), DocumentId::new(), flood_profile.id)?;
    let workspace = Workspace::new(WorkspaceId::new(), "M-08".into(), Vec::new())?;
    let views = [
        View::new(
            ViewId::new(),
            workspace.id,
            "Typing".into(),
            Some(LayoutNode::single(Pane::new(echo.id))),
        )?,
        View::new(
            ViewId::new(),
            workspace.id,
            "Flood".into(),
            Some(LayoutNode::single(Pane::new(flood.id))),
        )?,
    ];
    let mut txn = store.begin()?;
    txn.put_profile(&echo_profile)?;
    txn.put_profile(&flood_profile)?;
    txn.insert_surface(&echo)?;
    txn.insert_surface(&flood)?;
    txn.insert_workspace(&workspace)?;
    for view in &views {
        txn.insert_view(view)?;
    }
    txn.commit()?;
    Ok(Seeded { echo: echo.id, flood: flood.id, flood_document: flood.document })
}

fn end_to_end() -> anyhow::Result<EndToEnd> {
    let mut harness = DaemonHarness::without_daemon("flood")?;
    let seeded = seed(&harness)?;
    let hosts = HostsGuard::new(&harness);
    let outcome = run_end_to_end(&mut harness, &seeded);
    let log = harness.log_tail();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    let measured = outcome.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(measured)
}

fn run_end_to_end(harness: &mut DaemonHarness, seeded: &Seeded) -> anyhow::Result<EndToEnd> {
    let client = harness.restart()?;
    let mut watch = Watch::new(client.events(), seeded.flood_document);
    let mut nothing = || {};

    let echo = start_kernel(&client, seeded.echo)?;
    let info = wait_kernel(&client, echo.id, "busy", |state| {
        matches!(state, KernelState::Busy(_)) || state.is_final()
    })?;
    let KernelState::Busy(echo_run) = info.state else {
        bail!(
            "the echo kernel is {:?} (session hosts must start detached: --direct-nextest)",
            info.state
        );
    };
    client.subscribe_screen(echo_run)?;
    watch.until("the echo kernel's prompt", STEP, &mut nothing, |w| {
        w.screen_text(echo_run).contains("ready")
    })?;
    let idle = type_keys(
        &client,
        &mut watch,
        echo_run,
        &mut |_: &Watch, typed: usize| typed < IDLE_KEYS,
        &mut nothing,
    )?;

    client.subscribe_document(seeded.flood_document, None)?;
    let before = harness.stats();
    let memory_before = before.and_then(|s| s.working_set).unwrap_or(0);
    let cpu_before = before.and_then(|s| s.cpu_time);
    let mut memory_peak = memory_before;
    let flood = start_kernel(&client, seeded.flood)?;
    let started = Instant::now();
    let busy = {
        let harness = &*harness;
        let mut sampled = Instant::now();
        let mut sample = || {
            if sampled.elapsed() >= SAMPLE_EVERY {
                sampled = Instant::now();
                if let Some(now) = harness.stats().and_then(|s| s.working_set) {
                    memory_peak = memory_peak.max(now);
                }
            }
        };
        type_keys(
            &client,
            &mut watch,
            echo_run,
            &mut |w: &Watch, _: usize| w.finished.is_none() && started.elapsed() < FLOOD_LIMIT,
            &mut sample,
        )?
    };
    let complete = watch.finished.is_some();
    let cpu_after = harness.stats().and_then(|s| s.cpu_time);
    let daemon_cpu = cpu_before.zip(cpu_after).map(|(from, to)| (to - from, started.elapsed()));
    if !complete {
        end_kernel(&client, flood.id)?;
    }
    watch.until("the flood run's end", STEP, &mut nothing, |w| w.finished.is_some())?;
    let flood_run = watch.flood_run.context("the flood run was never seen")?;
    let (finished_at, status, size) = watch.finished.context("the flood run's end")?;

    let source = OutputSource::Run(flood_run);
    let tail = client.fetch_output(source, size.lines.saturating_sub(5), 5)?;
    let tail: Vec<String> = tail.lines.iter().map(|line| line.text.text().to_owned()).collect();
    let last = flood_line(FLOOD_BYTES / LINE_BYTES - 1);
    let tail_ok = tail
        .iter()
        .position(|line| line == END_MARKER)
        .is_some_and(|end| end > 0 && tail[end - 1] == last);

    end_kernel(&client, echo.id)?;
    let progress = std::mem::take(&mut watch.progress);
    drop(watch);
    drop(client);
    harness.stop()?;
    let store = Store::open(&store_root(harness)).context("open the store after the daemon")?;
    let stored = store.output_size(source)?;
    let disk = store.output_disk_bytes(Some(seeded.flood_document))?;
    drop(store);
    let mut diagnosis = diagnose(harness, &progress)?;
    // The flood's session host's own counters, when it was built with them (`console-host`
    // feature `profile`): its log is `<kernel session>.log` below the daemon's data directory.
    if let Some(log) = find_file(harness.data_dir(), &format!("{}.log", flood.id), 6) {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        for line in text.lines().filter(|line| line.contains("console_host::profile")) {
            diagnosis.push_str("\n  the flood's session host: ");
            diagnosis.push_str(line);
        }
    }
    if let Some((cpu, wall)) = daemon_cpu {
        diagnosis.insert_str(
            0,
            &format!(
                "the daemon's CPU time from the flood's start to its end {:.0} ms of {:.0} ms \
                 ({:.2} cores); ",
                cpu.as_secs_f64() * 1e3,
                wall.as_secs_f64() * 1e3,
                cpu.as_secs_f64() / wall.as_secs_f64().max(1e-9)
            ),
        );
    }
    Ok(EndToEnd {
        diagnosis,
        idle,
        busy,
        progress,
        complete,
        finished_at,
        status,
        size,
        tail,
        tail_ok,
        stored,
        disk,
        memory_before,
        memory_peak,
    })
}

fn end_kernel(client: &Client, kernel: KernelSessionId) -> anyhow::Result<()> {
    let end = Request::EndKernel(pb::EndKernel { kernel_session: kernel.to_wire() });
    ensure!(matches!(call(client, end)?, Answer::Done(_)), "end_kernel was not done");
    wait_kernel(client, kernel, "ended", KernelState::is_final)?;
    Ok(())
}

/// Types `x` into `run` while `go(watch, keys typed)` holds, a line at a time, and returns how
/// long each key took from `input` to the screen update that shows its echo, in ns.
fn type_keys(
    client: &Client,
    watch: &mut Watch,
    run: RunId,
    go: &mut dyn FnMut(&Watch, usize) -> bool,
    sample: &mut dyn FnMut(),
) -> anyhow::Result<Vec<f64>> {
    let mut latencies = Vec::new();
    let mut key = 0usize;
    while go(watch, latencies.len()) {
        key += 1;
        if key.is_multiple_of(40) {
            // End the line: the kernel prints it back, and the next line starts empty.
            let enter = PastePart { text: "\r".into(), first: true, last: true };
            client.input(run, &InputEvent::Paste(enter))?;
            watch.pump(Duration::from_millis(100), sample)?;
            continue;
        }
        let (seen, before) = (watch.updates(run), watch.cursor(run));
        let sent = Instant::now();
        client.input(run, &InputEvent::Text("x".into()))?;
        watch.until("the echo of a key", STEP, sample, |w| {
            w.updates(run) > seen && w.cursor(run) != before
        })?;
        latencies.push(sent.elapsed().as_nanos() as f64);
        watch.pump(KEY_PAUSE, sample)?;
    }
    Ok(latencies)
}

/// What a client sees: the screens it watches, and the flood run's growth and end.
struct Watch {
    events: EventReceiver,
    flood_document: DocumentId,
    screens: BTreeMap<RunId, (Screen, Cursor, u64)>,
    flood_run: Option<RunId>,
    progress: Vec<(Instant, u64)>,
    finished: Option<(Instant, RunStatus, OutputSize)>,
}

impl Watch {
    fn new(events: EventReceiver, flood_document: DocumentId) -> Self {
        Self {
            events,
            flood_document,
            screens: BTreeMap::new(),
            flood_run: None,
            progress: Vec::new(),
            finished: None,
        }
    }

    fn updates(&self, run: RunId) -> u64 {
        self.screens.get(&run).map_or(0, |(_, _, updates)| *updates)
    }

    fn cursor(&self, run: RunId) -> Option<Cursor> {
        self.screens.get(&run).map(|(_, cursor, _)| *cursor)
    }

    fn screen_text(&self, run: RunId) -> String {
        self.screens.get(&run).map_or_else(String::new, |(screen, _, _)| {
            screen.rows().iter().map(|row| row.text.text()).collect::<Vec<_>>().join("\n")
        })
    }

    fn event(&mut self, event: ClientEvent) -> anyhow::Result<()> {
        match event {
            ClientEvent::Stream(body) => self.apply(StreamMessage::decode(*body)?),
            ClientEvent::Disconnected(reason) => bail!("the client was disconnected: {reason:?}"),
        }
    }

    fn apply(&mut self, message: StreamMessage) -> anyhow::Result<()> {
        match message {
            StreamMessage::Screen(update) => {
                let run = update.run;
                if update.reset {
                    self.screens.insert(run, (Screen::new(update.size), update.cursor, 0));
                }
                let (screen, cursor, updates) =
                    self.screens.get_mut(&run).context("a screen change before its reset")?;
                screen.apply(&update)?;
                *cursor = update.cursor;
                *updates += 1;
            }
            StreamMessage::Delta(delta) if delta.document == self.flood_document => {
                for change in &delta.changes {
                    let DocumentChange::RunUpdated(run) = change else { continue };
                    let flood_run = *self.flood_run.get_or_insert(run.id);
                    if run.id != flood_run {
                        continue;
                    }
                    let now = Instant::now();
                    if run.output.lines > self.progress.last().map_or(0, |(_, lines)| *lines) {
                        self.progress.push((now, run.output.lines));
                    }
                    if run.status.is_finished() && self.finished.is_none() {
                        self.finished = Some((now, run.status, run.output));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Handles the next event, if one arrives within `wait`.
    fn receive(&mut self, wait: Duration) -> anyhow::Result<()> {
        match self.events.recv_timeout(wait) {
            Ok(event) => self.event(event),
            Err(RecvTimeoutError::Timeout) => Ok(()),
            Err(RecvTimeoutError::Disconnected) => bail!("the client's event receiver closed"),
        }
    }

    /// Handles what arrives for `wait`.
    fn pump(&mut self, wait: Duration, sample: &mut dyn FnMut()) -> anyhow::Result<()> {
        let until = Instant::now() + wait;
        loop {
            sample();
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            self.receive(left)?;
        }
    }

    /// Handles what arrives until `done` holds, at most `limit`.
    fn until(
        &mut self,
        what: &str,
        limit: Duration,
        sample: &mut dyn FnMut(),
        done: impl Fn(&Self) -> bool,
    ) -> anyhow::Result<()> {
        let deadline = Instant::now() + limit;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "{what}: not within {limit:?}");
            sample();
            self.receive(left.min(SAMPLE_EVERY))?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// The first file named `name` below `dir`, at most `depth` directories down.
fn find_file(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirectories = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_file() && entry.file_name() == name => return Some(path),
            Ok(kind) if kind.is_dir() => subdirectories.push(path),
            _ => {}
        }
    }
    if depth == 0 {
        return None;
    }
    subdirectories.iter().find_map(|subdirectory| find_file(subdirectory, name, depth - 1))
}

/// The directory Cargo puts the profile's executables in.
fn profile_dir() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("this binary's directory")?;
    Ok(match dir.file_name() {
        Some(name) if name == "deps" => dir.parent().unwrap_or(dir),
        _ => dir,
    }
    .to_path_buf())
}

/// Windows: puts the pinned ConPTY pair into each of `dirs`, beside the executables that load
/// it, as an installation would (an optimised build loads it only from there, spec §13.2).
fn install_pinned_conpty(dirs: &[PathBuf]) -> anyhow::Result<()> {
    if !cfg!(windows) {
        return Ok(());
    }
    use console_pty::pin;
    let files = pin::for_host().context("no pinned ConPTY build for this architecture")?;
    let root = pin::dev_cache_root().context("no ConPTY developer cache (`cargo xtask conpty`)")?;
    let from = pin::dir_under(&root, files);
    for dir in dirs {
        let to = pin::dir_under(dir, files);
        std::fs::create_dir_all(&to)?;
        for entry in std::fs::read_dir(&from).with_context(|| format!("{}", from.display()))? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if !target.exists() {
                std::fs::copy(entry.path(), &target)?;
            }
        }
    }
    Ok(())
}
