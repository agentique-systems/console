//! What a window costs an output flood, without the window (spec §1.5 M-08, §6.5, §7.4, §18
//! Scenario H): a client never slows ingestion.
//!
//! A real daemon (`consoled` of this profile), a real session host (`console-host`), and a
//! Raw-level kernel played by this binary that writes [`FLOOD_BYTES`] of 80-byte lines in 64 KiB
//! writes. An observer client subscribes to the flood's document and times the run's growth
//! from its deltas, as `benchmarks/tests/flood.rs` times M-08. Each phase starts a fresh daemon
//! and floods once, for at most [`PHASE_LIMIT`]; what differs is who else is connected:
//!
//! * `headless`: nobody (the M-08 setup); run first, between, and last, so a drift of the
//!   machine shows;
//! * `window`: a stand-in for a window's pane that follows the flood (below);
//! * `fetch-only` and `screens-only`: the stand-in without its live-screen subscription, and
//!   without its fetches, to tell the two apart;
//! * `unread`: a client that subscribes to the document and the kernel sessions and then never
//!   reads anything: the slowest client there is (spec §6.5: it is bounded and resynchronises;
//!   it never holds back the host or the store).
//!
//! **The stand-in** does what a pane of `console-ui` does, on the same libraries, without
//! GPUI: one connection, its stream messages handled as they arrive, kernel session status
//! subscribed, the document followed through `console_document_view::DocumentView` (snapshot
//! pages, deltas, a new subscription that resumes after an `unsubscribed` or a delta that does
//! not apply), the live screen of every running run subscribed (and its 24 rows drawn below the
//! output), and a frame every [`FRAME`] when something changed: [`DocumentView::frame`] with
//! one viewport of overdraw, whose fetches go, in order, to a thread of their own that performs
//! one request at a time and hands the lines back (`console-ui`'s request thread). The pane is
//! [`VIEWPORT_ROWS`] rows high, 80 columns wide, and follows output.
//!
//! What it reports per phase (`MEASURE` lines): MB/s of the kernel's bytes from the run's first
//! growth to its end (or to the phase limit) as the observer saw it, per quarter of the lines
//! it got through, and without the gaps longer than [`STALL`] (commits waiting for the disk);
//! the daemon's CPU time and peak working set; the stand-in's frames, fetches (with their
//! latency), deltas, screen updates, and new subscriptions; the daemon's warnings. It fails
//! when a phase with a client ingests, without stalls, more than [`ALLOWED_COST`] slower than
//! the median headless phase, or when a phase did not finish.
//!
//! **The disk.** A builder's volume is restored from its image lazily, and a commit then waits
//! up to seconds for its chunk files: that drowns what a client costs. Where the platform has a
//! file system in memory ([`MEMORY_DIR`], Linux) the phases' stores go there; on Windows the
//! rate without stalls is the comparison.
//!
//! Run it on purpose only (it floods 1 GB per phase; session hosts start detached, so
//! `--direct-nextest` on Windows), on the M-08 reference builder (`--os linux-arm64` and
//! `--instance-type c7g.4xlarge` on Linux):
//!
//! ```text
//! xtask remote run --os windows --exclusive --instance-type c7i.2xlarge --direct-nextest \
//!     --prepare "build --profile bench -p consoled -p console-host" --wp <id> -- \
//!     nextest run --cargo-profile bench \
//!     --config-file crates/console-client/tests/flood.nextest.toml \
//!     -p console-client --features console-client/flood --test flood --no-capture
//! ```

use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail, ensure};
use console_client::{
    Client, ClientEvent, EventReceiver, OutputLines, StreamMessage, Subscription,
};
use console_document_view::{
    DocumentView, Layout, LineRequest, ScrollAnchor, ViewConfig, ViewportId,
};
use console_domain::document::DocumentChange;
use console_domain::env::ExecEnv;
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::{KernelLevel, KernelState, LaunchSpec, Profile};
use console_domain::output::OutputSize;
use console_domain::run::RunStatus;
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_integration_tests::harness::{DaemonHarness, STEP};
use console_integration_tests::notebook::{
    Answer, HostsGuard, Request, call, start_kernel, store_root, wait_kernel,
};
use console_integration_tests::raw::RawClient;
use console_protocol::client::{CLIENT_SUPPORTED, pb};
use console_protocol::common::WireId;
use console_protocol::common::handshake::ClientKind;
use console_pty::pin;
use console_store::Store;

/// Selects the role of this binary when a session host starts it as a kernel.
const ROLE: &str = "CONSOLE_CLIENT_FLOOD_ROLE";
/// How many bytes the flood role writes.
const BYTES: &str = "CONSOLE_CLIENT_FLOOD_BYTES";

/// Spec §1.5 M-08: 1 GB of plain text.
const FLOOD_BYTES: u64 = 1_000_000_000;
/// One line: 79 characters and a newline, one row of the 80-column terminal.
const LINE_BYTES: u64 = 80;
/// The 68 characters after a line's number and a space.
const FILLER: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
const _: () = assert!(11 + FILLER.len() as u64 + 1 == LINE_BYTES);

/// The longest one phase's flood goes on; a slower one is ended and measured as far as it got.
const PHASE_LIMIT: Duration = Duration::from_secs(60);
/// How often the daemon's working set is sampled.
const SAMPLE_EVERY: Duration = Duration::from_millis(100);
/// The stand-in's frame interval: a 60 Hz display.
const FRAME: Duration = Duration::from_micros(16_667);
/// The stand-in pane's height in rows of text.
const VIEWPORT_ROWS: u64 = 36;
/// Layout units per pixel, as `console-ui` counts them.
const UNITS_PER_PX: u64 = 64;
/// Rows a live screen of the flood's 80 × 24 terminal adds below the output.
const SCREEN_ROWS: u64 = 24;
/// Megabyte, as spec §1.5 writes M-08's target.
const MB: f64 = 1_000_000.0;
/// How much slower than headless a phase with a client may ingest (the 10 % of the lead's
/// target: a client never slows ingestion beyond the noise of the measurement).
const ALLOWED_COST: f64 = 0.10;

fn main() {
    if std::env::var(ROLE).as_deref() == Ok("flood") {
        std::process::exit(flood_role());
    }
    console_integration_tests::runner::main(&[(
        "a_window_costs_a_flood_nothing",
        a_window_costs_a_flood_nothing,
    )]);
}

// ---------------------------------------------------------------------------------------------
// The kernel
// ---------------------------------------------------------------------------------------------

/// Writes `$CONSOLE_CLIENT_FLOOD_BYTES` bytes of numbered lines, then `FLOOD-END`.
///
/// The lines go to the terminal in blocks of 64 KiB with one write each, as `cat` writes a file:
/// through the terminal device opened as a plain file, not through Rust's standard output,
/// which on a Windows console turns every write into UTF-16 pieces of 8 KiB. The text is ASCII,
/// the same in every code page.
fn flood_role() -> i32 {
    let bytes: u64 = std::env::var(BYTES).ok().and_then(|b| b.parse().ok()).unwrap_or(FLOOD_BYTES);
    let device = if std::env::consts::OS == "windows" { "CONOUT$" } else { "/dev/stdout" };
    let Ok(file) = OpenOptions::new().read(true).write(true).open(device) else { return 1 };
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, file);
    for n in 0..bytes / LINE_BYTES {
        if writeln!(out, "{n:010} {FILLER}").is_err() {
            return 1;
        }
    }
    if writeln!(out, "FLOOD-END").and_then(|()| out.flush()).is_err() {
        return 1;
    }
    0
}

/// A Raw-level launch of this binary as the flood.
fn flood_launch() -> anyhow::Result<LaunchSpec> {
    let program = std::env::current_exe().context("this binary's path")?;
    Ok(LaunchSpec {
        env: ExecEnv::Host,
        program: program.to_string_lossy().into_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: vec![
            (ROLE.to_owned(), "flood".to_owned()),
            (BYTES.to_owned(), FLOOD_BYTES.to_string()),
        ],
        level: KernelLevel::Raw,
    })
}

/// What the store was seeded with.
struct Seeded {
    surface: SurfaceId,
    document: DocumentId,
}

/// A workspace whose one view shows one surface of the flood kernel.
fn seed(harness: &DaemonHarness) -> anyhow::Result<Seeded> {
    let mut store = Store::open(&store_root(harness)).context("open the store to seed it")?;
    let profile = Profile { id: ProfileId::new(), name: "Flood".into(), launch: flood_launch()? };
    let surface = Surface::new(SurfaceId::new(), "Flood".into(), DocumentId::new(), profile.id)?;
    let workspace = Workspace::new(WorkspaceId::new(), "M-08".into(), Vec::new())?;
    let view = View::new(
        ViewId::new(),
        workspace.id,
        "Flood".into(),
        Some(LayoutNode::single(Pane::new(surface.id))),
    )?;
    let mut txn = store.begin()?;
    txn.put_profile(&profile)?;
    txn.insert_surface(&surface)?;
    txn.insert_workspace(&workspace)?;
    txn.insert_view(&view)?;
    txn.commit()?;
    Ok(Seeded { surface: surface.id, document: surface.document })
}

// ---------------------------------------------------------------------------------------------
// The scenario
// ---------------------------------------------------------------------------------------------

/// Who else is connected while the flood runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Company {
    /// Nobody but the observer.
    Headless,
    /// The stand-in pane, with or without its fetches and its live-screen subscriptions.
    Window { fetch: bool, screens: bool },
    /// A client that never reads.
    Unread,
}

impl Company {
    fn name(self) -> &'static str {
        match self {
            Company::Headless => "headless",
            Company::Window { fetch: true, screens: true } => "window",
            Company::Window { fetch: true, screens: false } => "fetch-only",
            Company::Window { fetch: false, screens: true } => "screens-only",
            Company::Window { fetch: false, screens: false } => "document-only",
            Company::Unread => "unread",
        }
    }
}

/// Headless first, between, and last, so that a drift of the machine shows.
const PHASES: &[Company] = &[
    Company::Headless,
    Company::Window { fetch: true, screens: true },
    Company::Headless,
    Company::Window { fetch: true, screens: true },
    Company::Window { fetch: true, screens: false },
    Company::Window { fetch: false, screens: true },
    Company::Unread,
    Company::Headless,
];

/// A gap between two growths of the run longer than this is a stall of the disk (a commit
/// waiting for its chunk files to be flushed) and is left out of [`Phase::steady`].
const STALL: Duration = Duration::from_millis(250);

/// Where the stores of the phases go where the platform has a file system in memory: the disk's
/// latency (a volume restored lazily from its image stalls commits for up to seconds) would
/// drown what a client costs.
const MEMORY_DIR: &str = "/dev/shm";

/// The directory Cargo puts the profile's executables in (`consoled`, `console-host`).
fn profile_dir() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("this binary's directory")?;
    Ok(match dir.file_name() {
        Some(name) if name == "deps" => dir.parent().unwrap_or(dir),
        _ => dir,
    }
    .to_path_buf())
}

/// Puts the pinned ConPTY pair beside the session host, as an installation would: an
/// optimised build loads it only from there (spec §13.2). Nothing to do where the developer
/// cache holds no pair (every platform but Windows).
fn install_pinned_conpty() -> anyhow::Result<()> {
    let (Some(files), Some(root)) = (pin::for_host(), pin::dev_cache_root()) else {
        return Ok(());
    };
    let from = pin::dir_under(&root, files);
    if !from.is_dir() {
        return Ok(());
    }
    let to = pin::dir_under(&profile_dir()?, files);
    std::fs::create_dir_all(&to)?;
    for name in [pin::DLL_NAME, pin::HOST_NAME] {
        let target = to.join(name);
        if !target.exists() {
            std::fs::copy(from.join(name), &target)
                .with_context(|| format!("copy {} to {}", name, to.display()))?;
        }
    }
    Ok(())
}

fn a_window_costs_a_flood_nothing() -> anyhow::Result<()> {
    install_pinned_conpty()?;
    let memory = std::path::Path::new(MEMORY_DIR).is_dir();
    if memory {
        // SAFETY: this runs on the scenario's thread before it starts any thread or process of
        // its own; no other thread reads the environment meanwhile.
        unsafe { std::env::set_var("TMPDIR", MEMORY_DIR) };
    }
    println!(
        "MEASURE stores in {}",
        if memory { MEMORY_DIR } else { "the system's temporary directory (on disk)" }
    );
    let mut measured = Vec::new();
    for company in PHASES {
        let phase = phase(*company).with_context(|| format!("phase {}", company.name()))?;
        phase.print();
        measured.push(phase);
    }
    let mut headless: Vec<f64> =
        measured.iter().filter(|m| m.company == Company::Headless).map(|m| m.steady).collect();
    headless.sort_by(f64::total_cmp);
    let reference = headless.get(headless.len() / 2).copied().unwrap_or(0.0);
    println!(
        "MEASURE headless reference {reference:.1} MB/s without stalls (median of {headless:.1?})"
    );
    let mut problems = Vec::new();
    for phase in &measured {
        if !phase.complete {
            problems
                .push(format!("{}: the flood did not finish within {PHASE_LIMIT:?}", phase.name()));
        }
        if phase.company == Company::Headless {
            continue;
        }
        let cost = 1.0 - phase.steady / reference;
        let met = cost <= ALLOWED_COST;
        println!(
            "TARGET {}: {}: {:.1} MB/s without stalls ({:.1} with), {:+.1} % against headless \
             (allowed: {:.0} % slower)",
            if met { "met" } else { "NOT met" },
            phase.name(),
            phase.steady,
            phase.rate,
            -cost * 100.0,
            ALLOWED_COST * 100.0
        );
        if !met {
            problems.push(format!(
                "{} ingests {:.0} % slower than headless",
                phase.name(),
                cost * 100.0
            ));
        }
    }
    ensure!(problems.is_empty(), "{}", problems.join("; "));
    Ok(())
}

/// What one phase measured.
struct Phase {
    company: Company,
    complete: bool,
    /// MB/s from the first growth to the end (or the phase limit).
    rate: f64,
    /// The same without the gaps longer than [`STALL`] between growths.
    steady: f64,
    /// Those gaps, together.
    stalled: Duration,
    quarters: Vec<f64>,
    lines: u64,
    first_kept: u64,
    daemon_cpu: Duration,
    memory_before: u64,
    memory_peak: u64,
    window: Option<WindowStats>,
    warnings: Vec<String>,
}

impl Phase {
    fn name(&self) -> &'static str {
        self.company.name()
    }

    fn print(&self) {
        println!(
            "MEASURE {}: {:.1} MB/s (quarters {:.1?}), {:.1} MB/s without {:.1} s of stalls, {} \
             lines (first kept {}), complete {}; daemon CPU {:.1} s, working set {} MiB before, \
             {} MiB peak",
            self.name(),
            self.rate,
            self.quarters,
            self.steady,
            self.stalled.as_secs_f64(),
            self.lines,
            self.first_kept,
            self.complete,
            self.daemon_cpu.as_secs_f64(),
            self.memory_before >> 20,
            self.memory_peak >> 20
        );
        if let Some(window) = &self.window {
            println!("MEASURE {}: the client {window}", self.name());
        }
        println!(
            "MEASURE {}: {} warnings or errors in the daemon log",
            self.name(),
            self.warnings.len()
        );
        for line in self.warnings.iter().take(8) {
            println!("  {line}");
        }
    }
}

fn phase(company: Company) -> anyhow::Result<Phase> {
    let mut harness = DaemonHarness::without_daemon("cflood")?;
    let seeded = seed(&harness)?;
    let hosts = HostsGuard::new(&harness);
    let outcome = run_phase(&mut harness, &seeded, company);
    let log = harness.log();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    let mut phase = outcome.map_err(|error| anyhow!("{error:#}\n{}", harness.log_tail()))?;
    ensure!(left == 0, "{left} session host(s) were left running");
    phase.warnings = log
        .lines()
        .filter(|line| line.contains("WARN") || line.contains("ERROR"))
        .map(str::to_owned)
        .collect();
    Ok(phase)
}

fn run_phase(
    harness: &mut DaemonHarness,
    seeded: &Seeded,
    company: Company,
) -> anyhow::Result<Phase> {
    let observer = harness.restart()?;
    let mut watch = Watch::new(observer.events(), seeded.document);
    observer.subscribe_document(seeded.document, None)?;

    let stop = Arc::new(AtomicBool::new(false));
    let mut window = None;
    let mut unread = None;
    match company {
        Company::Headless => {}
        Company::Window { fetch, screens } => {
            let client = harness.client(ClientKind::Gui)?;
            let (ready, is_ready) = mpsc::channel();
            let stop = Arc::clone(&stop);
            let document = seeded.document;
            window =
                Some(std::thread::Builder::new().name("stand-in".into()).spawn(move || {
                    StandIn::new(client, document, fetch, screens).run(&stop, &ready)
                })?);
            is_ready.recv_timeout(STEP).context("the stand-in pane never showed the document")?;
        }
        Company::Unread => {
            let mut raw = RawClient::connect_unread(harness.channel())?;
            raw.send_hello_as(ClientKind::Gui, CLIENT_SUPPORTED)?;
            raw.send(Request::SubscribeKernelSessions(pb::SubscribeKernelSessions {}))?;
            raw.send(Request::SubscribeDocument(pb::SubscribeDocument {
                document: seeded.document.to_wire(),
                resume_after: None,
            }))?;
            unread = Some(raw);
        }
    }

    let stats = || harness.stats();
    let memory_before = stats().and_then(|s| s.working_set).unwrap_or(0);
    let cpu_before = stats().and_then(|s| s.cpu_time).unwrap_or_default();
    let mut memory_peak = memory_before;
    let kernel = start_kernel(&observer, seeded.surface)?;
    let started = Instant::now();
    let mut sampled = Instant::now();
    while watch.finished.is_none() && started.elapsed() < PHASE_LIMIT {
        if sampled.elapsed() >= SAMPLE_EVERY {
            sampled = Instant::now();
            if let Some(now) = stats().and_then(|s| s.working_set) {
                memory_peak = memory_peak.max(now);
            }
        }
        watch.receive(SAMPLE_EVERY)?;
    }
    let complete = watch.finished.is_some();
    if !complete {
        end_kernel(&observer, kernel.id)?;
    }
    watch.until_finished(STEP)?;
    let cpu_after = stats().and_then(|s| s.cpu_time).unwrap_or_default();
    stop.store(true, Ordering::SeqCst);
    let window = match window {
        Some(thread) => Some(
            thread
                .join()
                .map_err(|_| anyhow!("the stand-in pane panicked"))?
                .context("the stand-in pane")?,
        ),
        None => None,
    };
    drop(unread);

    let (_, status, size) = watch.finished.context("the flood run's end")?;
    ensure!(complete || status.is_finished(), "the flood run is {status:?}");
    let lines = size.lines;
    let (rate, quarters) = watch.rates();
    let (steady, stalled) = watch.steady_rate();
    drop(watch);
    drop(observer);
    harness.stop()?;
    Ok(Phase {
        company,
        complete,
        rate,
        steady,
        stalled,
        quarters,
        lines,
        first_kept: size.first_line,
        daemon_cpu: cpu_after.saturating_sub(cpu_before),
        memory_before,
        memory_peak,
        window,
        warnings: Vec::new(),
    })
}

fn end_kernel(client: &Client, kernel: KernelSessionId) -> anyhow::Result<()> {
    let end = Request::EndKernel(pb::EndKernel { kernel_session: kernel.to_wire() });
    ensure!(matches!(call(client, end)?, Answer::Done(_)), "end_kernel was not done");
    wait_kernel(client, kernel, "ended", KernelState::is_final)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The observer
// ---------------------------------------------------------------------------------------------

/// What the observer sees: the flood run's growth and its end.
struct Watch {
    events: EventReceiver,
    document: DocumentId,
    flood_run: Option<RunId>,
    progress: Vec<(Instant, u64)>,
    finished: Option<(Instant, RunStatus, OutputSize)>,
}

impl Watch {
    fn new(events: EventReceiver, document: DocumentId) -> Self {
        Self { events, document, flood_run: None, progress: Vec::new(), finished: None }
    }

    /// Handles the next event, if one arrives within `wait`.
    fn receive(&mut self, wait: Duration) -> anyhow::Result<()> {
        let event = match self.events.recv_timeout(wait) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => return Ok(()),
            Err(RecvTimeoutError::Disconnected) => bail!("the observer's event receiver closed"),
        };
        let body = match event {
            ClientEvent::Stream(body) => body,
            ClientEvent::Disconnected(reason) => bail!("the observer was disconnected: {reason:?}"),
        };
        let StreamMessage::Delta(delta) = StreamMessage::decode(*body)? else { return Ok(()) };
        if delta.document != self.document {
            return Ok(());
        }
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
        Ok(())
    }

    fn until_finished(&mut self, limit: Duration) -> anyhow::Result<()> {
        let deadline = Instant::now() + limit;
        while self.finished.is_none() {
            ensure!(Instant::now() < deadline, "the flood run did not end within {limit:?}");
            self.receive(SAMPLE_EVERY)?;
        }
        Ok(())
    }

    /// MB/s of the kernel's bytes from the first growth seen to the last line counted, with the
    /// gaps between growths longer than [`STALL`] left out, and those gaps together.
    fn steady_rate(&self) -> (f64, Duration) {
        let mut busy = Duration::ZERO;
        let mut stalled = Duration::ZERO;
        for pair in self.progress.windows(2) {
            let gap = pair[1].0 - pair[0].0;
            if gap > STALL {
                stalled += gap;
            } else {
                busy += gap;
            }
        }
        let lines = match (self.progress.first(), self.progress.last()) {
            (Some(first), Some(last)) => last.1 - first.1,
            _ => 0,
        };
        let seconds = busy.as_secs_f64();
        let rate = if seconds <= 0.0 { 0.0 } else { (lines * LINE_BYTES) as f64 / MB / seconds };
        (rate, stalled)
    }

    /// MB/s of the kernel's bytes from the first growth seen to the last line counted, overall
    /// and per quarter of the lines.
    fn rates(&self) -> (f64, Vec<f64>) {
        let (Some(&(first_at, first)), Some(&(last_at, last))) =
            (self.progress.first(), self.progress.last())
        else {
            return (0.0, Vec::new());
        };
        let rate = |from: (Instant, u64), to: (Instant, u64)| {
            let seconds = (to.0 - from.0).as_secs_f64();
            if seconds <= 0.0 { 0.0 } else { ((to.1 - from.1) * LINE_BYTES) as f64 / MB / seconds }
        };
        let overall = rate((first_at, first), (last_at, last));
        let mut quarters = Vec::new();
        let mut since = (first_at, first);
        for quarter in 1..=4u64 {
            let mark = first + (last - first) * quarter / 4;
            let Some(&reached) = self.progress.iter().find(|(_, lines)| *lines >= mark) else {
                break;
            };
            if reached.1 > since.1 {
                quarters.push(rate(since, reached));
            }
            since = reached;
        }
        (overall, quarters)
    }
}

// ---------------------------------------------------------------------------------------------
// The stand-in pane
// ---------------------------------------------------------------------------------------------

/// What the stand-in pane did.
#[derive(Debug, Default)]
struct WindowStats {
    frames: u64,
    deltas: u64,
    screen_updates: u64,
    subscriptions: u64,
    fetches: u64,
    fetch_failures: u64,
    lines: u64,
    /// Time from asking to the answer, per fetch.
    fetch_latency: Vec<Duration>,
    /// The most fetches waiting for the request thread at once.
    fetch_backlog: u64,
}

impl std::fmt::Display for WindowStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut latency = self.fetch_latency.clone();
        latency.sort_unstable();
        let at = |share: f64| {
            latency
                .get(((latency.len() as f64 * share).ceil() as usize).saturating_sub(1))
                .map_or(0.0, |d| d.as_secs_f64() * 1e3)
        };
        write!(
            f,
            "{} frames, {} deltas, {} screen updates, {} subscriptions, {} fetches ({} failed, \
             {} lines; latency p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms; at most {} waiting)",
            self.frames,
            self.deltas,
            self.screen_updates,
            self.subscriptions,
            self.fetches,
            self.fetch_failures,
            self.lines,
            at(0.5),
            at(0.95),
            at(1.0),
            self.fetch_backlog
        )
    }
}

/// What the pane asks its request thread for, in order.
enum Ask {
    Document(Option<u64>),
    Screen(RunId),
    Fetch(LineRequest),
}

/// What the request thread hands back.
enum Answered {
    Lines(OutputLines, LineRequest, Duration),
    FetchFailed(LineRequest),
    ScreenFailed(RunId),
    DocumentFailed,
}

/// Performs the pane's requests one at a time, in order, as `console-ui`'s request thread does.
fn serve(client: &Client, document: DocumentId, asks: &Receiver<Ask>, out: &Sender<Answered>) {
    while let Ok(ask) = asks.recv() {
        let answered = match ask {
            Ask::Document(resume) => match client.subscribe_document(document, resume) {
                Ok(_) => continue,
                Err(_) => Answered::DocumentFailed,
            },
            Ask::Screen(run) => match client.subscribe_screen(run) {
                Ok(()) => continue,
                Err(_) => Answered::ScreenFailed(run),
            },
            Ask::Fetch(fetch) => {
                let asked = Instant::now();
                match client.fetch_output(fetch.source, fetch.first_line, fetch.max_lines) {
                    Ok(lines) => Answered::Lines(lines, fetch, asked.elapsed()),
                    Err(_) => Answered::FetchFailed(fetch),
                }
            }
        };
        if out.send(answered).is_err() {
            return;
        }
    }
}

/// The stand-in pane (see the top of this file).
struct StandIn {
    client: Client,
    document: DocumentId,
    fetch: bool,
    screens: bool,
    view: DocumentView,
    viewport: ViewportId,
    watched: BTreeSet<RunId>,
    stats: WindowStats,
    waiting_fetches: u64,
}

impl StandIn {
    fn new(client: Client, document: DocumentId, fetch: bool, screens: bool) -> Self {
        let row_height = 16 * UNITS_PER_PX;
        let layout =
            Layout { width_cols: 80, metrics: 0, row_height, cell_chrome: 42 * UNITS_PER_PX };
        let mut view = DocumentView::new(ViewConfig::default(), layout);
        view.bind_instance(client.daemon().instance.to_bytes());
        let viewport = view.add_viewport(VIEWPORT_ROWS * row_height, ScrollAnchor::default(), true);
        Self {
            client,
            document,
            fetch,
            screens,
            view,
            viewport,
            watched: BTreeSet::new(),
            stats: WindowStats::default(),
            waiting_fetches: 0,
        }
    }

    fn run(mut self, stop: &AtomicBool, ready: &Sender<()>) -> anyhow::Result<WindowStats> {
        let events = self.client.events();
        let (ask, asks) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let requests = {
            let (client, document) = (self.client.clone(), self.document);
            std::thread::Builder::new()
                .name("stand-in-requests".into())
                .spawn(move || serve(&client, document, &asks, &answer))?
        };
        self.client.subscribe_kernel_sessions()?;
        ask.send(Ask::Document(self.view.begin_subscribe()))?;
        let mut shown = false;
        let mut changed = true;
        let mut next_frame = Instant::now();
        while !stop.load(Ordering::SeqCst) {
            let wait = next_frame.saturating_duration_since(Instant::now());
            match events.recv_timeout(wait) {
                Ok(event) => {
                    self.event(event, &ask)?;
                    loop {
                        match events.try_recv() {
                            Ok(event) => self.event(event, &ask)?,
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => bail!("the event stream closed"),
                        }
                    }
                    changed = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("the event stream closed"),
            }
            while let Ok(answered) = answers.try_recv() {
                self.answered(answered);
                changed = true;
            }
            if Instant::now() < next_frame {
                continue;
            }
            next_frame = Instant::now() + FRAME;
            if !changed {
                continue;
            }
            changed = false;
            self.frame(&ask)?;
            if !shown && self.view.document().is_some() {
                shown = true;
                let _ = ready.send(());
            }
        }
        drop(ask);
        let _ = requests.join();
        Ok(self.stats)
    }

    fn resubscribe(&mut self, ask: &Sender<Ask>) -> anyhow::Result<()> {
        self.stats.subscriptions += 1;
        ask.send(Ask::Document(self.view.begin_subscribe()))?;
        Ok(())
    }

    fn event(&mut self, event: ClientEvent, ask: &Sender<Ask>) -> anyhow::Result<()> {
        let body = match event {
            ClientEvent::Stream(body) => body,
            ClientEvent::Disconnected(reason) => bail!("disconnected: {reason:?}"),
        };
        // A message that does not decode is dropped, as the window drops it.
        let Ok(message) = StreamMessage::decode(*body) else { return Ok(()) };
        match message {
            StreamMessage::SnapshotPage(page) => {
                // The replica assembles the pages of one snapshot.
                if self.view.push_snapshot_page(page).is_err() {
                    self.resubscribe(ask)?;
                }
            }
            StreamMessage::Delta(delta) => {
                self.stats.deltas += 1;
                if delta.document == self.document && self.view.apply_delta(&delta).is_err() {
                    self.resubscribe(ask)?;
                }
            }
            StreamMessage::Screen(_) => self.stats.screen_updates += 1,
            StreamMessage::Unsubscribed(ended) => match ended.subscription {
                Subscription::Document(document) if document == self.document => {
                    self.view.on_unsubscribed();
                    self.resubscribe(ask)?;
                }
                Subscription::Screen(run) => {
                    self.watched.remove(&run);
                }
                Subscription::Document(_)
                | Subscription::KernelSessions
                | Subscription::Workbench => {}
            },
            StreamMessage::KernelSession(_)
            | StreamMessage::KernelSessionRemoved(_)
            | StreamMessage::Workbench(_)
            | StreamMessage::Clipboard(_)
            | StreamMessage::ClipboardSettled(_) => {}
        }
        Ok(())
    }

    fn answered(&mut self, answered: Answered) {
        match answered {
            Answered::Lines(lines, fetch, latency) => {
                self.waiting_fetches = self.waiting_fetches.saturating_sub(1);
                self.stats.fetch_latency.push(latency);
                self.stats.lines += lines.lines.len() as u64;
                if lines.lines.is_empty() {
                    self.view.fetch_failed(fetch.source, fetch.first_line);
                } else {
                    self.view.receive_lines(lines.source, lines.first_line, lines.lines);
                    if lines.first_line != fetch.first_line {
                        // The lines asked for were removed meanwhile: the range is not in
                        // flight any more.
                        self.view.fetch_failed(fetch.source, fetch.first_line);
                    }
                }
            }
            Answered::FetchFailed(fetch) => {
                self.waiting_fetches = self.waiting_fetches.saturating_sub(1);
                self.stats.fetch_failures += 1;
                self.view.fetch_failed(fetch.source, fetch.first_line);
            }
            Answered::ScreenFailed(run) => {
                self.watched.remove(&run);
            }
            Answered::DocumentFailed => {
                self.view.on_unsubscribed();
            }
        }
    }

    /// One frame: the screens of running runs subscribed, their rows given to the view, and
    /// the fetches the view asks for sent.
    fn frame(&mut self, ask: &Sender<Ask>) -> anyhow::Result<()> {
        self.stats.frames += 1;
        let running: Vec<(RunId, CellId)> = self
            .view
            .document()
            .map(|document| {
                document
                    .runs()
                    .filter(|run| run.status == RunStatus::Running)
                    .map(|run| (run.id, run.cell))
                    .collect()
            })
            .unwrap_or_default();
        if self.screens {
            for (run, cell) in &running {
                if self.watched.insert(*run) {
                    ask.send(Ask::Screen(*run))?;
                }
                self.view.set_extra_rows(*cell, SCREEN_ROWS);
            }
        }
        let overdraw = VIEWPORT_ROWS * 16 * UNITS_PER_PX;
        let Some(frame) = self.view.frame(self.viewport, overdraw) else { return Ok(()) };
        for fetch in frame.fetch {
            if self.fetch {
                self.stats.fetches += 1;
                self.waiting_fetches += 1;
                self.stats.fetch_backlog = self.stats.fetch_backlog.max(self.waiting_fetches);
                ask.send(Ask::Fetch(fetch))?;
            } else {
                self.view.fetch_failed(fetch.source, fetch.first_line);
            }
        }
        Ok(())
    }
}
