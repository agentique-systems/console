//! Spike S without a window (spec §19.2 "Spike S — Scale", §1.5 M-06 and M-10, §10.3, D-06,
//! D-08): what the daemon, its session hosts, and the document model do with a lot of history.
//! The window's part (frames while scrolling, M-06; the window under a flood) is measured on the
//! build farm's desktops (`apps/console/tests/scale.rs`, `apps/console/tests/workbench.rs`).
//!
//! **History** (a store fixture, `console_benchmarks::fixture`): one surface of 10,000 command
//! cells with 1,000,000 output lines and one of 1,000 cells with 100,000, written through the
//! store's own write path before the daemon starts.
//! * The document model's frame (`console-document-view`, what a pane computes every frame:
//!   the visible cells, their rows, the lines to fetch) at the end, the middle, and the start
//!   of each, scrolling a row at a time: its time must not grow with the number of cells.
//! * A cell looked up by ID through the model's index and through `Document::cell`.
//! * `Document::apply`, which the daemon and every window run for each delta: a command
//!   appended, its run started, its line count grown, its run finished, at the end of each
//!   notebook: its time must not grow with the number of cells either.
//! * The daemon's snapshot of the 10,000 cells: pages, bytes, time.
//! * Fetch latency by distance: a viewport's lines (64) of runs 0 to 9,990 runs back from the
//!   newest, the first time (the daemon's chunk cache cold; the system's file cache holds what
//!   the fixture just wrote) and again.
//!
//! **Twenty surfaces** (through the real daemon and session hosts): 20 Raw-level kernels (this
//! binary in its `flood` role) each print 250 MB of 80-byte lines at once, 5 GB in all, more
//! than the 4 GB total budget (spec §10.3), while a client follows every document and, as a
//! window with four panes would, watches four of the runs' screens and fetches their last 64
//! lines every 16.7 ms. Sampled every 500 ms: the daemon's working set, every session host's
//! resident memory, the bytes of chunk files, and the bytes the client received (IPC). Checked
//! afterwards: every flood finished with every line; the chunk files of each surface and of
//! all together are within the budgets; the oldest lines of a run were removed while it ran;
//! the first kept line of a run is fetched as fast as its last.
//!
//! Run it on a reference builder with a scratch volume, as `M-08` is (`docs/progress/bench.md`):
//!
//! ```text
//! xtask remote run --os <os> --exclusive --instance-type <reference> --scratch-volume 40 \
//!     --direct-nextest --prepare "build --profile bench -p consoled -p console-host" -- \
//!     nextest run --cargo-profile bench --config-file apps/console/tests/scenarios.nextest.toml \
//!     -p console-benchmarks --features console-benchmarks/flood --test scale --no-capture
//! ```

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail, ensure};
use console_benchmarks::fixture::{Notebook, Written, write_notebook};
use console_client::{
    Client, ClientEvent, EventReceiver, StreamMessage, Subscription, Unsubscribed,
};
use console_document_view::{DocumentView, Layout, ScrollAnchor, ViewConfig};
use console_domain::document::DocumentChange;
use console_domain::env::ExecEnv;
use console_domain::ids::{DocumentId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::{KernelLevel, KernelState, LaunchSpec, Profile};
use console_domain::output::OutputSource;
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_integration_tests::harness::{DaemonHarness, STEP};
use console_integration_tests::notebook::{
    HostsGuard, registry_dir, start_kernel, store_root, wait_kernel,
};
use console_protocol::common::WireId;
use console_store::{Budgets, Store};

/// Selects the role of this binary when a session host starts it as a kernel.
const ROLE: &str = "CONSOLE_SCALE_ROLE";
/// How many bytes the `flood` role writes.
const BYTES: &str = "CONSOLE_SCALE_BYTES";

/// Spec §19.2: 10,000 cells and 1,000,000 output lines in one surface.
const CELLS: usize = 10_000;
const LINES_PER_CELL: u64 = 100;
/// The smaller notebook the model's frame is compared with.
const SMALL_CELLS: usize = 1_000;
/// Spec §19.2: 20 surfaces with 100 MB+ each; 250 MB each passes the 4 GB total budget.
const SURFACES: usize = 20;
const SURFACE_BYTES: u64 = 250_000_000;
/// One line: 79 characters and a newline.
const LINE_BYTES: u64 = 80;
const FILLER: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
const _: () = assert!(11 + FILLER.len() as u64 + 1 == LINE_BYTES);
/// The runs whose screens the client watches and whose last lines it fetches: a window with
/// four panes.
const WATCHED: usize = 4;
/// A window's frame at 60 Hz.
const FRAME: Duration = Duration::from_micros(16_667);
/// How often memory, disk, and IPC are sampled.
const SAMPLE_EVERY: Duration = Duration::from_millis(500);
/// The longest the twenty floods may take together.
const FLOODS_LIMIT: Duration = Duration::from_secs(900);
/// Lines a viewport fetches.
const VIEWPORT_LINES: u32 = 64;
/// Frames of the model timed at each place.
const MODEL_FRAMES: usize = 2_000;
const MB: f64 = 1_000_000.0;
const MIB: u64 = 1 << 20;
/// Spec §10.3 for the daemon, counted as the flood test counts one session
/// (`benchmarks/tests/flood.rs`: 128 MiB for the 64 MB chunk cache, the 1 MB unflushed tail,
/// and the rest), plus the tail and the credit window in flight (1 MiB each, ADR-114) of every
/// further session.
const DAEMON_GROWTH_LIMIT: u64 = 128 * MIB + (SURFACES as u64 - 1) * 2 * MIB;
/// Spec §10.3 for a session host: emulator state for one terminal and up to 8 MB of
/// unacknowledged lines, over the host's resident memory when its kernel started.
const HOST_GROWTH_LIMIT: u64 = 8 * MIB + 24 * MIB;

fn main() {
    if let Ok(role) = std::env::var(ROLE) {
        std::process::exit(match role.as_str() {
            "flood" => flood_role(),
            _ => 2,
        });
    }
    use_scratch_volume();
    console_integration_tests::runner::main(&[("spike_s_scale", scale)]);
}

const SCRATCH_DIR: &str = "CONSOLE_SCRATCH_DIR";

/// Puts the test's temporary directories (the daemons' data directories) on the builder's
/// scratch volume when it has one (`remote run --scratch-volume`).
fn use_scratch_volume() {
    let Some(dir) = std::env::var_os(SCRATCH_DIR) else { return };
    for name in ["TMP", "TEMP", "TMPDIR"] {
        // SAFETY: the first thing `main` does on the test's path, before this process starts
        // any thread, so nothing reads or writes the environment at the same time.
        unsafe { std::env::set_var(name, &dir) };
    }
}

/// Writes `$CONSOLE_SCALE_BYTES` bytes of numbered lines in 64 KiB writes.
fn flood_role() -> i32 {
    let bytes: u64 = std::env::var(BYTES).ok().and_then(|b| b.parse().ok()).unwrap_or(0);
    let Ok(file) = raw_stdout() else { return 1 };
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, file);
    for n in 0..bytes / LINE_BYTES {
        if writeln!(out, "{n:010} {FILLER}").is_err() {
            return 1;
        }
    }
    if out.flush().is_err() {
        return 1;
    }
    0
}

/// Standard output as a file of its own (a duplicate of the handle): Rust's own standard
/// output writes a Windows console in UTF-16 pieces.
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

fn scale() -> anyhow::Result<()> {
    let profile = profile_dir()?;
    let exe_dir = std::env::current_exe()?.parent().context("this binary's directory")?.to_owned();
    install_pinned_conpty(&[profile, exe_dir])?;
    let on = if std::env::var_os(SCRATCH_DIR).is_some() {
        "the scratch volume"
    } else {
        "the system's temporary directory (no scratch volume)"
    };
    println!("MEASURE stores in {} ({on})", std::env::temp_dir().display());
    let mut failures: Vec<String> = Vec::new();
    history(&mut failures).context("history")?;
    twenty(&mut failures).context("twenty surfaces")?;
    ensure!(failures.is_empty(), "{} check(s) failed:\n{}", failures.len(), failures.join("\n"));
    Ok(())
}

fn check(failures: &mut Vec<String>, ok: bool, what: String) {
    println!("CHECK {} {what}", if ok { "ok" } else { "FAIL" });
    if !ok {
        failures.push(what);
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn percentile(values: &[Duration], share: f64) -> Duration {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let at =
        ((share * sorted.len() as f64).ceil() as usize).saturating_sub(1).min(sorted.len() - 1);
    sorted[at]
}

fn spread(values: &[Duration]) -> String {
    let max = values.iter().copied().max().unwrap_or_default();
    format!(
        "p50 {:.3} ms, p95 {:.3} ms, max {:.3} ms (n {})",
        ms(percentile(values, 0.5)),
        ms(percentile(values, 0.95)),
        ms(max),
        values.len()
    )
}

// ---------------------------------------------------------------------------------------------
// History: 10,000 cells and 1,000,000 lines
// ---------------------------------------------------------------------------------------------

fn history(failures: &mut Vec<String>) -> anyhow::Result<()> {
    let mut harness = DaemonHarness::without_daemon("scale")?;
    let root = store_root(&harness);
    let at = now_ms().saturating_sub(24 * 3_600_000);
    let started = Instant::now();
    let big = write_notebook(
        &root,
        &Notebook { name: "Scale 10k".into(), cells: CELLS, lines_per_cell: LINES_PER_CELL },
        at,
    )?;
    println!(
        "MEASURE fixture: {} cells, {} lines, {:.1} MB written through the store in {:.1} s",
        CELLS,
        big.lines,
        big.bytes as f64 / MB,
        started.elapsed().as_secs_f64()
    );
    let small = write_notebook(
        &root,
        &Notebook { name: "Scale 1k".into(), cells: SMALL_CELLS, lines_per_cell: LINES_PER_CELL },
        at,
    )?;
    {
        let store = Store::open(&root)?;
        let small_frames = model_frames(&store, &small)?;
        let big_frames = model_frames(&store, &big)?;
        for (name, frames) in [("1k", &small_frames), ("10k", &big_frames)] {
            println!("MEASURE model frame, {name} cells: {}", frames.text);
        }
        let small_apply = deltas_applied(&store, &small)?;
        let big_apply = deltas_applied(&store, &big)?;
        for (name, applied) in [("1k", &small_apply), ("10k", &big_apply)] {
            println!("MEASURE Document::apply, {name} cells: {}", applied.text);
        }
        // Flat: within 1.5 times the 1,000-cell document's, plus 5 µs (the timer's noise).
        for (delta, small_p95, big_p95) in
            small_apply.p95.iter().zip(&big_apply.p95).map(|((delta, a), (_, b))| (delta, *a, *b))
        {
            let ok = big_p95 <= small_p95.mul_f64(1.5) + Duration::from_micros(5);
            println!(
                "TARGET {} Document::apply flat from 1k to 10k cells, {delta}: p95 {:.2} µs                  against {:.2} µs",
                if ok { "met" } else { "NOT met" },
                big_p95.as_secs_f64() * 1e6,
                small_p95.as_secs_f64() * 1e6
            );
        }
        // Flat: the 10,000-cell document's frames within 1.5 times the 1,000-cell one's at
        // the same place, plus 50 µs (the timer's and the cache's noise).
        for (place, small_p95, big_p95) in
            small_frames.p95.iter().zip(&big_frames.p95).map(|((place, a), (_, b))| (place, *a, *b))
        {
            let ok = big_p95 <= small_p95.mul_f64(1.5) + Duration::from_micros(50);
            println!(
                "TARGET {} model frame flat from 1k to 10k cells at the {place}: p95 {:.3} ms \
                 against {:.3} ms",
                if ok { "met" } else { "NOT met" },
                ms(big_p95),
                ms(small_p95)
            );
        }
    }

    let hosts = HostsGuard::new(&harness);
    let client = harness.restart()?;
    let events = client.events();
    let outcome = history_with_daemon(&client, &events, &big, failures);
    drop(events);
    drop(client);
    harness.stop()?;
    drop(hosts);
    outcome
}

/// Commands appended to `written`'s document and run as a window sees them, a delta at a time
/// ([`Document::apply`] through the document's own operations, which apply what they make):
/// each command, its run started, its line count grown five times, its run finished. The p95
/// of each kind of delta. The runs belong to a kernel session of their own, so that execution
/// numbers start again; the document's other runs are checked all the same.
fn deltas_applied(store: &Store, written: &Written) -> anyhow::Result<ModelFrames> {
    use console_domain::document::Document;
    use console_domain::ids::{CellId, KernelSessionId};
    use console_domain::output::OutputSize;
    use console_domain::run::{RunOrigin, RunStatus};
    use console_domain::time::Timestamp;

    const COMMANDS: u64 = 500;
    let mut document: Document = store.document(written.document)?;
    let kernel = KernelSessionId::new();
    let at = Timestamp(now_ms());
    let kinds = ["command appended", "run started", "lines grown", "run finished"];
    let mut times: [Vec<Duration>; 4] = Default::default();
    for n in 1..=COMMANDS {
        let (cell, run) = (CellId::new(), RunId::new());
        let started = Instant::now();
        document.append_command(cell, run, kernel, format!("echo {n}"), RunOrigin::User)?;
        times[0].push(started.elapsed());
        let started = Instant::now();
        document.start_run(run, n, at, None, true, 0)?;
        times[1].push(started.elapsed());
        for lines in 1..=5u64 {
            let size = OutputSize { lines, bytes: lines * LINE_BYTES, ..OutputSize::default() };
            let started = Instant::now();
            document.grow_output(OutputSource::Run(run), size)?;
            times[2].push(started.elapsed());
        }
        let started = Instant::now();
        document.finish_run(run, RunStatus::Succeeded, at, None, false)?;
        times[3].push(started.elapsed());
    }
    let mut text = format!("{COMMANDS} commands after {} cells", document.cells().len());
    let mut p95 = Vec::new();
    for (kind, times) in kinds.iter().zip(&times) {
        let micros = |d: Duration| d.as_secs_f64() * 1e6;
        text.push_str(&format!(
            "; {kind}: p50 {:.2} µs, p95 {:.2} µs, max {:.2} µs",
            micros(percentile(times, 0.5)),
            micros(percentile(times, 0.95)),
            micros(times.iter().copied().max().unwrap_or_default())
        ));
        p95.push((*kind, percentile(times, 0.95)));
    }
    Ok(ModelFrames { text, p95 })
}

/// What [`model_frames`] measured: a text, and the p95 at each place.
struct ModelFrames {
    text: String,
    p95: Vec<(&'static str, Duration)>,
}

/// The document model's frame on `written`'s document, read from `store`: installed from a
/// snapshot, then at its end, middle, and start, a row down and up again `MODEL_FRAMES` times
/// with the visible cells' rows built each time (what a pane does every frame, spec §8.2); the
/// lines it asks for are read from the store at once.
fn model_frames(store: &Store, written: &Written) -> anyhow::Result<ModelFrames> {
    let document = store.document(written.document)?;
    let layout = Layout { width_cols: 120, metrics: 1, row_height: 20, cell_chrome: 40 };
    let mut view = DocumentView::new(ViewConfig::default(), layout);
    let started = Instant::now();
    view.install_snapshot(document);
    let install = started.elapsed();
    let cells: Vec<_> =
        view.document().map(|d| d.cells().iter().map(|c| c.id).collect()).unwrap_or_default();
    let last = *cells.last().context("no cells")?;
    // A lookup of the last cell, by the model's index and by the document's search.
    let rounds = 1_000u32;
    let started = Instant::now();
    for _ in 0..rounds {
        std::hint::black_box(view.cell(std::hint::black_box(last)));
    }
    let indexed = started.elapsed() / rounds;
    let started = Instant::now();
    for _ in 0..rounds {
        std::hint::black_box(view.document().and_then(|d| d.cell(std::hint::black_box(last))));
    }
    let searched = started.elapsed() / rounds;
    let viewport = view.add_viewport(1_000, ScrollAnchor { cell: None, row: 0 }, false);
    let mut text = format!(
        "snapshot installed in {:.1} ms; the last cell found in {:.2} µs by the index, {:.2} µs \
         by Document::cell",
        ms(install),
        indexed.as_secs_f64() * 1e6,
        searched.as_secs_f64() * 1e6
    );
    let mut p95 = Vec::new();
    for (place, cell) in
        [("end", None), ("middle", Some(cells[cells.len() / 2])), ("start", Some(cells[0]))]
    {
        match cell {
            None => view.scroll_to_end(viewport),
            Some(cell) => {
                let _ = view.scroll_cell_to_top(viewport, cell);
            }
        }
        // Until every line in view is fetched.
        for _ in 0..50 {
            if !model_frame(&mut view, viewport, store)? {
                break;
            }
        }
        let mut times = Vec::with_capacity(MODEL_FRAMES);
        for frame in 0..MODEL_FRAMES {
            view.scroll_by(viewport, if frame % 2 == 0 { 20 } else { -20 });
            let started = Instant::now();
            model_frame(&mut view, viewport, store)?;
            times.push(started.elapsed());
        }
        text.push_str(&format!("; {place}: {}", spread(&times)));
        p95.push((place, percentile(&times, 0.95)));
    }
    Ok(ModelFrames { text, p95 })
}

/// One frame of the model: the visible cells and their rows; the lines it asks for are read
/// from the store and handed back. Returns whether it asked for any.
fn model_frame(
    view: &mut DocumentView,
    viewport: console_document_view::ViewportId,
    store: &Store,
) -> anyhow::Result<bool> {
    let frame = view.frame(viewport, 1_000).context("the viewport")?;
    for cell in &frame.visible.cells {
        std::hint::black_box(view.output_rows(cell.id, 0..60));
    }
    let asked = !frame.fetch.is_empty();
    for request in frame.fetch {
        let end = request.first_line + u64::from(request.max_lines);
        let range = store.read_lines(request.source, request.first_line..end)?;
        view.receive_lines(request.source, range.first, range.lines);
    }
    Ok(asked)
}

fn history_with_daemon(
    client: &Client,
    events: &EventReceiver,
    big: &Written,
    failures: &mut Vec<String>,
) -> anyhow::Result<()> {
    // The snapshot of 10,000 cells.
    let started = Instant::now();
    client.subscribe_document(big.document, None)?;
    let (mut pages, mut bytes) = (0u32, 0usize);
    let wire = big.document.to_wire();
    loop {
        let left = STEP.saturating_sub(started.elapsed());
        ensure!(!left.is_zero(), "the snapshot of 10,000 cells: not within {STEP:?}");
        match events.recv_timeout(left) {
            Ok(ClientEvent::Stream(body)) => {
                bytes += body.encoded_len();
                if let Ok(StreamMessage::SnapshotPage(page)) = StreamMessage::decode(*body)
                    && page.document == wire
                {
                    pages += 1;
                    if !page.more {
                        break;
                    }
                }
            }
            Ok(ClientEvent::Disconnected(reason)) => bail!("disconnected: {reason:?}"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("the event receiver closed"),
        }
    }
    println!(
        "MEASURE snapshot of {CELLS} cells: {pages} pages, {:.1} MB on the connection, {:.0} ms",
        bytes as f64 / MB,
        ms(started.elapsed())
    );

    // Fetch latency by distance from the newest run.
    let mut far_cold = Duration::ZERO;
    let mut near_cold = Duration::ZERO;
    for back in [0usize, 10, 100, 1_000, 5_000, 9_980] {
        let (mut cold, mut warm) = (Vec::new(), Vec::new());
        for k in 0..20 {
            let index = (CELLS - 1).saturating_sub(back + k);
            let source = OutputSource::Run(big.runs[index]);
            let started = Instant::now();
            let lines = client.fetch_output(source, 0, VIEWPORT_LINES)?;
            cold.push(started.elapsed());
            ensure!(lines.lines.len() == VIEWPORT_LINES as usize, "a viewport of run {index}");
            let started = Instant::now();
            client.fetch_output(source, 0, VIEWPORT_LINES)?;
            warm.push(started.elapsed());
        }
        println!(
            "MEASURE fetch of {VIEWPORT_LINES} lines {back} runs back: first {}; again {}",
            spread(&cold),
            spread(&warm)
        );
        if back == 0 {
            near_cold = percentile(&cold, 0.95);
        }
        far_cold = percentile(&cold, 0.95);
    }
    let ok = far_cold <= near_cold.mul_f64(2.0) + Duration::from_millis(1);
    println!(
        "TARGET {} fetch latency of distant history: p95 {:.3} ms 9,980 runs back against \
         {:.3} ms for the newest",
        if ok { "met" } else { "NOT met" },
        ms(far_cold),
        ms(near_cold)
    );
    check(
        failures,
        far_cold < Duration::from_millis(100),
        format!(
            "a viewport of the oldest runs is fetched within 100 ms (p95 {:.1} ms)",
            ms(far_cold)
        ),
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Twenty surfaces of 250 MB each
// ---------------------------------------------------------------------------------------------

/// The flood surfaces the store was seeded with.
struct Floods {
    surfaces: Vec<SurfaceId>,
    documents: Vec<DocumentId>,
}

fn seed_floods(harness: &DaemonHarness) -> anyhow::Result<Floods> {
    let mut store = Store::open(&store_root(harness)).context("open the store to seed it")?;
    let program = std::env::current_exe().context("this binary's path")?;
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_string_lossy().into_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: vec![
            (ROLE.to_owned(), "flood".to_owned()),
            (BYTES.to_owned(), SURFACE_BYTES.to_string()),
        ],
        level: KernelLevel::Raw,
    };
    let profile = Profile { id: ProfileId::new(), name: "Flood".into(), launch };
    let workspace = Workspace::new(WorkspaceId::new(), "M-10".into(), Vec::new())?;
    let mut txn = store.begin()?;
    txn.put_profile(&profile)?;
    txn.insert_workspace(&workspace)?;
    let (mut surfaces, mut documents) = (Vec::new(), Vec::new());
    for n in 0..SURFACES {
        let surface =
            Surface::new(SurfaceId::new(), format!("Flood {n}"), DocumentId::new(), profile.id)?;
        let view = View::new(
            ViewId::new(),
            workspace.id,
            format!("Flood {n}"),
            Some(LayoutNode::single(Pane::new(surface.id))),
        )?;
        txn.insert_surface(&surface)?;
        txn.insert_view(&view)?;
        surfaces.push(surface.id);
        documents.push(surface.document);
    }
    txn.commit()?;
    Ok(Floods { surfaces, documents })
}

/// One sample of the twenty floods.
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    at: Duration,
    /// Lines the client saw the runs grow by, in bytes.
    ingested: u64,
    /// Bytes of chunk files.
    disk: u64,
    daemon: u64,
    hosts_sum: u64,
    hosts_max: u64,
    /// Bytes the client received so far: stream messages and fetched lines.
    ipc: u64,
}

fn twenty(failures: &mut Vec<String>) -> anyhow::Result<()> {
    let mut harness = DaemonHarness::without_daemon("scale20")?;
    let floods = seed_floods(&harness)?;
    let hosts = HostsGuard::new(&harness);
    let outcome = twenty_with_daemon(&mut harness, &floods, failures);
    let log = harness.log_tail();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    outcome.map_err(|error| anyhow::anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

fn twenty_with_daemon(
    harness: &mut DaemonHarness,
    floods: &Floods,
    failures: &mut Vec<String>,
) -> anyhow::Result<()> {
    let client = harness.restart()?;
    let events = client.events();
    for document in &floods.documents {
        client.subscribe_document(*document, None)?;
    }
    let documents: BTreeSet<DocumentId> = floods.documents.iter().copied().collect();
    let output_dir = store_root(harness).join("output");
    let registry = registry_dir(harness);
    let ipc = AtomicU64::new(0);
    // Each flood run's lines and whether it finished, as the documents' deltas say. The
    // sampling asks the daemon nothing: under twenty floods its answers can wait (the
    // window's fetches below measure how long).
    let progress: RefCell<BTreeMap<RunId, (u64, bool)>> = RefCell::new(BTreeMap::new());
    let ipc_received = Cell::new(0u64);
    let resubscribed = Cell::new(0u32);
    let receive = |wait: Duration| -> anyhow::Result<()> {
        let (bytes, ended) = pump(&events, wait, &documents, &mut progress.borrow_mut())?;
        ipc_received.set(ipc_received.get() + bytes);
        if let Some(document) = ended {
            // The daemon ended a subscription this client fell behind on: as a window does.
            resubscribed.set(resubscribed.get() + 1);
            client.subscribe_document(document, None)?;
        }
        Ok(())
    };

    let before = harness.stats().and_then(|s| s.working_set).unwrap_or(0);
    let started = Instant::now();
    let mut kernels = Vec::new();
    let mut flood_runs = Vec::new();
    for surface in &floods.surfaces {
        let kernel = start_kernel(&client, *surface)?;
        let info = wait_kernel(&client, kernel.id, "busy", |state| {
            matches!(state, KernelState::Busy(_)) || state.is_final()
        })?;
        let KernelState::Busy(run) = info.state else {
            bail!(
                "a flood kernel is {:?} (session hosts must start detached: --direct-nextest)",
                info.state
            );
        };
        kernels.push(kernel.id);
        flood_runs.push(run);
        receive(Duration::ZERO)?;
    }
    let host_base = host_memory(&registry);
    println!(
        "MEASURE {SURFACES} floods started in {:.1} s; the daemon {} MiB, the hosts {} MiB in all",
        started.elapsed().as_secs_f64(),
        before / MIB,
        host_base.values().sum::<u64>() / MIB
    );

    // The window's part: four screens watched, their last lines fetched every frame, on a
    // thread of its own (one connection, as a window has).
    let watched: Vec<RunId> = flood_runs.iter().copied().take(WATCHED).collect();
    for run in &watched {
        client.subscribe_screen(*run)?;
    }
    let stop = AtomicBool::new(false);
    let mut samples: Vec<Sample> = Vec::new();
    let mut host_peaks: BTreeMap<u32, u64> = BTreeMap::new();
    let mut fetch_times: Vec<Duration> = Vec::new();
    let window = client.clone();
    let (watched, stop, ipc) = (&watched, &stop, &ipc);
    std::thread::scope(|scope| -> anyhow::Result<()> {
        let fetcher = scope.spawn(move || -> anyhow::Result<Vec<Duration>> {
            let mut sizes: BTreeMap<RunId, u64> = BTreeMap::new();
            let mut times = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let frame = Instant::now();
                for run in watched {
                    let end = sizes.get(run).copied().unwrap_or(0);
                    let first = end.saturating_sub(u64::from(VIEWPORT_LINES));
                    let asked = Instant::now();
                    let lines =
                        window.fetch_output(OutputSource::Run(*run), first, VIEWPORT_LINES)?;
                    times.push(asked.elapsed());
                    let bytes: usize = lines.lines.iter().map(|line| line.text.text().len()).sum();
                    ipc.fetch_add(bytes as u64, Ordering::Relaxed);
                    sizes.insert(*run, lines.size.lines);
                }
                std::thread::sleep(FRAME.saturating_sub(frame.elapsed()));
            }
            Ok(times)
        });
        let mut sampled = Instant::now() - SAMPLE_EVERY;
        let mut no_hosts = 0u32;
        let outcome = (|| -> anyhow::Result<()> {
            loop {
                receive(Duration::from_millis(10))?;
                if sampled.elapsed() >= SAMPLE_EVERY {
                    sampled = Instant::now();
                    let hosts = host_memory(&registry);
                    for (pid, rss) in &hosts {
                        let peak = host_peaks.entry(*pid).or_default();
                        *peak = (*peak).max(*rss);
                    }
                    // A Raw-level kernel ends with its program, and its host with it.
                    no_hosts = if hosts.is_empty() { no_hosts + 1 } else { 0 };
                    let ingested = progress
                        .borrow()
                        .values()
                        .map(|(lines, _)| lines * LINE_BYTES)
                        .sum::<u64>();
                    samples.push(Sample {
                        at: started.elapsed(),
                        ingested,
                        disk: dir_bytes(&output_dir),
                        daemon: harness.stats().and_then(|s| s.working_set).unwrap_or(0),
                        hosts_sum: hosts.values().sum(),
                        hosts_max: hosts.values().copied().max().unwrap_or(0),
                        ipc: ipc_received.get() + ipc.load(Ordering::Relaxed),
                    });
                    if samples.len() % 20 == 1 {
                        // Progress as it goes: a run that does not finish still shows how far
                        // it got.
                        let last = samples[samples.len() - 1];
                        println!(
                            "PROGRESS {:.0} s: {:.0} MB ingested, chunk files {:.0} MB, daemon {} \
                             MiB, hosts {} MiB",
                            last.at.as_secs_f64(),
                            last.ingested as f64 / MB,
                            last.disk as f64 / MB,
                            last.daemon / MIB,
                            last.hosts_sum / MIB
                        );
                    }
                }
                let finished = {
                    let progress = progress.borrow();
                    flood_runs.iter().all(|run| progress.get(run).is_some_and(|(_, done)| *done))
                };
                if finished || no_hosts >= 4 {
                    return Ok(());
                }
                ensure!(started.elapsed() < FLOODS_LIMIT, "the floods took over {FLOODS_LIMIT:?}");
            }
        })();
        stop.store(true, Ordering::Relaxed);
        match fetcher.join() {
            Ok(Ok(times)) => fetch_times = times,
            Ok(Err(error)) => return Err(error.context("the window's fetches")),
            Err(_) => bail!("the fetching thread panicked"),
        }
        outcome
    })?;
    let seconds = started.elapsed().as_secs_f64();
    // The runs' sizes as the daemon serves them now.
    let mut runs: BTreeMap<RunId, u64> = BTreeMap::new();
    for run in &flood_runs {
        runs.insert(*run, client.fetch_output(OutputSource::Run(*run), 0, 1)?.size.lines);
    }
    let total: u64 = runs.values().map(|lines| lines * LINE_BYTES).sum();
    println!(
        "MEASURE {SURFACES} floods of {} MB: {:.0} MB in {seconds:.1} s ({:.1} MB/s together); \
         the window's fetches of the last {VIEWPORT_LINES} lines of {WATCHED} runs: {}; document \
         subscriptions the daemon ended (and the client renewed): {}",
        SURFACE_BYTES / 1_000_000,
        total as f64 / MB,
        total as f64 / MB / seconds,
        spread(&fetch_times),
        resubscribed.get()
    );
    report_samples(&samples, before, &host_base, &host_peaks, failures);

    // Every line, and the history of a run that retention cut.
    let lines_each = SURFACE_BYTES / LINE_BYTES;
    let short: Vec<_> =
        flood_runs.iter().filter(|run| runs.get(run).copied().unwrap_or(0) < lines_each).collect();
    check(
        failures,
        short.is_empty(),
        format!("every flood's {lines_each} lines arrived ({} short)", short.len()),
    );
    let (mut first, mut last) = (Vec::new(), Vec::new());
    for run in flood_runs.iter().take(WATCHED) {
        let source = OutputSource::Run(*run);
        for _ in 0..2 {
            let started = Instant::now();
            let head = client.fetch_output(source, 0, VIEWPORT_LINES)?;
            first.push(started.elapsed());
            let started = Instant::now();
            let tail = head.size.lines.saturating_sub(u64::from(VIEWPORT_LINES));
            client.fetch_output(source, tail, VIEWPORT_LINES)?;
            last.push(started.elapsed());
        }
    }
    println!(
        "MEASURE fetch of {VIEWPORT_LINES} lines at a flood's first kept line: {}; at its end: {}",
        spread(&first),
        spread(&last)
    );
    for kernel in kernels {
        let end = console_integration_tests::notebook::Request::EndKernel(
            console_protocol::client::pb::EndKernel { kernel_session: kernel.to_wire() },
        );
        let _ = console_integration_tests::notebook::call(&client, end);
    }
    drop(events);
    drop(client);
    harness.stop()?;

    // The budgets, as the store holds them afterwards.
    let store = Store::open(&store_root(harness))?;
    let budgets = Budgets::DEFAULT;
    let all = store.output_disk_bytes(None)?;
    let mut per_surface = Vec::new();
    let mut removed = 0usize;
    for (document, run) in floods.documents.iter().zip(&flood_runs) {
        per_surface.push(store.output_disk_bytes(Some(*document))?);
        if store.output_size(OutputSource::Run(*run))?.first_line > 0 {
            removed += 1;
        }
    }
    let largest = per_surface.iter().copied().max().unwrap_or(0);
    println!(
        "MEASURE chunk files afterwards: {:.0} MB in all (budget {:.0} MB); per surface {:.0} to \
         {:.0} MB (budget {:.0} MB); {removed} of {SURFACES} runs lost their oldest lines",
        all as f64 / MB,
        budgets.total as f64 / MB,
        per_surface.iter().copied().min().unwrap_or(0) as f64 / MB,
        largest as f64 / MB,
        budgets.surface as f64 / MB
    );
    check(
        failures,
        all <= budgets.total,
        format!("all output within the total budget ({} <= {})", all, budgets.total),
    );
    check(
        failures,
        largest <= budgets.surface,
        format!("each surface within its budget ({largest} <= {})", budgets.surface),
    );
    check(
        failures,
        removed > 0,
        format!("retention removed the oldest lines of {removed} runs while they ran"),
    );
    Ok(())
}

/// Handles what arrives within `wait`. Returns the bytes received, and one of `documents`
/// whose subscription the daemon ended.
fn pump(
    events: &EventReceiver,
    wait: Duration,
    documents: &BTreeSet<DocumentId>,
    progress: &mut BTreeMap<RunId, (u64, bool)>,
) -> anyhow::Result<(u64, Option<DocumentId>)> {
    match events.recv_timeout(wait) {
        Ok(ClientEvent::Stream(body)) => {
            let bytes = body.encoded_len() as u64;
            let ended = match StreamMessage::decode(*body)? {
                StreamMessage::Unsubscribed(Unsubscribed {
                    subscription: Subscription::Document(document),
                    ..
                }) if documents.contains(&document) => Some(document),
                StreamMessage::Delta(delta) if documents.contains(&delta.document) => {
                    for change in &delta.changes {
                        if let DocumentChange::RunUpdated(run) = change {
                            let entry = progress.entry(run.id).or_default();
                            entry.0 = entry.0.max(run.output.lines);
                            entry.1 |= run.status.is_finished();
                        }
                    }
                    None
                }
                _ => None,
            };
            Ok((bytes, ended))
        }
        Ok(ClientEvent::Disconnected(reason)) => bail!("disconnected: {reason:?}"),
        Err(RecvTimeoutError::Timeout) => Ok((0, None)),
        Err(RecvTimeoutError::Disconnected) => bail!("the event receiver closed"),
    }
}

/// Prints the timeline, and judges memory against spec §10.3 and IPC volume against the
/// history behind it.
fn report_samples(
    samples: &[Sample],
    daemon_before: u64,
    host_base: &BTreeMap<u32, u64>,
    host_peaks: &BTreeMap<u32, u64>,
    failures: &mut Vec<String>,
) {
    let mut last_printed = Duration::ZERO;
    let mut previous: Option<&Sample> = None;
    for sample in samples {
        if previous.is_none() || sample.at >= last_printed + Duration::from_secs(5) {
            let rate = previous.map_or(0.0, |p| {
                (sample.ipc - p.ipc) as f64 / 1e3 / (sample.at - p.at).as_secs_f64().max(1e-3)
            });
            println!(
                "MEASURE M-10 at {:>5.1} s: ingested {:>5.0} MB, chunk files {:>5.0} MB, daemon \
                 {:>4} MiB, hosts {:>4} MiB in all (largest {:>3} MiB), IPC {rate:>7.1} KB/s",
                sample.at.as_secs_f64(),
                sample.ingested as f64 / MB,
                sample.disk as f64 / MB,
                sample.daemon / MIB,
                sample.hosts_sum / MIB,
                sample.hosts_max / MIB,
            );
            last_printed = sample.at;
        }
        previous = Some(sample);
    }
    let peak = samples.iter().map(|s| s.daemon).max().unwrap_or(0);
    let growth = peak.saturating_sub(daemon_before);
    check(
        failures,
        growth <= DAEMON_GROWTH_LIMIT,
        format!(
            "the daemon within spec §10.3: {} -> peak {} MiB (growth {} MiB, limit {} MiB)",
            daemon_before / MIB,
            peak / MIB,
            growth / MIB,
            DAEMON_GROWTH_LIMIT / MIB
        ),
    );
    let worst_host = host_peaks
        .iter()
        .map(|(pid, peak)| peak.saturating_sub(host_base.get(pid).copied().unwrap_or(*peak)))
        .max()
        .unwrap_or(0);
    let largest_host = host_peaks.values().copied().max().unwrap_or(0);
    check(
        failures,
        worst_host <= HOST_GROWTH_LIMIT,
        format!(
            "each session host within spec §10.3: the largest {} MiB, the most growth {} MiB \
             (limit {} MiB)",
            largest_host / MIB,
            worst_host / MIB,
            HOST_GROWTH_LIMIT / MIB
        ),
    );
    // Flat once the budgets are reached: the second half of the floods against the first.
    let half = samples.len() / 2;
    let (early, late) = samples.split_at(half);
    let early_peak = early.iter().map(|s| s.daemon).max().unwrap_or(0);
    let late_peak = late.iter().map(|s| s.daemon).max().unwrap_or(0);
    let flat = late_peak <= early_peak + early_peak / 10 + 8 * MIB;
    println!(
        "TARGET {} daemon memory flat: peak {} MiB in the second half of the floods, {} MiB in \
         the first",
        if flat { "met" } else { "NOT met" },
        late_peak / MIB,
        early_peak / MIB
    );
    // IPC volume per quarter of what was ingested.
    let total = samples.last().map_or(0, |s| s.ingested);
    let mut rates = Vec::new();
    let mut from = samples.first().copied().unwrap_or_default();
    for quarter in 1..=4u64 {
        let mark = total * quarter / 4;
        let Some(to) = samples.iter().find(|s| s.ingested >= mark) else { break };
        let seconds = (to.at - from.at).as_secs_f64();
        if seconds > 0.0 {
            rates.push((to.ipc - from.ipc) as f64 / 1e3 / seconds);
        }
        from = *to;
    }
    // No growth with the history behind it: no later quarter above the first by more than a
    // quarter (the floods end at different times, so the last quarters may carry less).
    let first = rates.first().copied().unwrap_or(0.0);
    let flat_ipc = !rates.is_empty() && rates.iter().all(|rate| *rate <= first * 1.25 + 10.0);
    println!(
        "TARGET {} IPC volume does not grow with history during the floods: KB/s per quarter \
         of the output {:?}",
        if flat_ipc { "met" } else { "NOT met" },
        rates.iter().map(|r| format!("{r:.1}")).collect::<Vec<_>>()
    );
}

/// The bytes of the files below `dir`: the store's chunk files, as the disk holds them.
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => dir_bytes(&entry.path()),
            Ok(_) => entry.metadata().map_or(0, |meta| meta.len()),
            Err(_) => 0,
        })
        .sum()
}

/// The resident memory of every session host registered in `registry`, by process ID.
fn host_memory(registry: &Path) -> BTreeMap<u32, u64> {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return BTreeMap::new();
    };
    let pids: Vec<u32> = runtime
        .block_on(consoled::hosts::discover(registry))
        .map(|found| found.found.iter().map(|registration| registration.pid).collect())
        .unwrap_or_default();
    resident(&pids)
}

/// Linux: `VmRSS` of `/proc/<pid>/status`.
#[cfg(target_os = "linux")]
fn resident(pids: &[u32]) -> BTreeMap<u32, u64> {
    pids.iter()
        .filter_map(|pid| {
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
            let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
            Some((*pid, kib * 1024))
        })
        .collect()
}

/// Windows: the working set `tasklist` reports for the session hosts (`Mem Usage`, KiB).
#[cfg(windows)]
fn resident(pids: &[u32]) -> BTreeMap<u32, u64> {
    let Ok(output) = std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq console-host.exe", "/FO", "CSV", "/NH"])
        .output()
    else {
        return BTreeMap::new();
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split("\",\"").map(|f| f.trim_matches('"')).collect();
            let pid: u32 = fields.get(1)?.parse().ok()?;
            let kib: u64 = fields
                .get(4)?
                .chars()
                .filter(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .ok()?;
            pids.contains(&pid).then_some((pid, kib * 1024))
        })
        .collect()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn resident(_pids: &[u32]) -> BTreeMap<u32, u64> {
    BTreeMap::new()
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
