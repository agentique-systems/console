//! M-04 "Console's own share of M-03" through a session host (spec §1.5: daemon and session
//! host hops, p95 ≤ 1 ms, timestamps at each hop), under the driver of
//! `console_benchmarks::suite`.
//!
//! The method is Spike H's (`docs/progress/spikes/H.md`, `tests/load.rs`
//! `hop_cost_of_a_typed_character`): the host's loop runs on a thread of this process, so one
//! clock sees every hop; a test daemon types a character into a Raw kernel that echoes it, and
//! the host's `console_host::hop` trace events give the instants the bytes were written to the
//! pseudoterminal and read back from it.
//!
//! * `M-04.host.console_share`: input sent → bytes written, plus bytes read → screen update
//!   received (what Console adds; the terminal's own echo between them is not Console's);
//! * `M-04.host.input_to_pty_written` and `M-04.host.pty_read_to_screen`: the two hops.
//!
//! ```text
//! cargo xtask bench --os linux-arm64 --metric M-04.host
//! ```
// The shared test helpers have more than this benchmark uses.
#![allow(dead_code, missing_docs)]

#[path = "../tests/common/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Daemon, ROLE, STEP, identity, kernel_launch, private_dir, runtime, unique_channel};
use console_benchmarks::suite::{self, Ctx, Group, slowdown};
use console_benchmarks::{BenchResult, Direction, Statistic, Summary};
use console_domain::ids::KernelSessionId;
use console_domain::input::{InputEvent, PastePart};
use console_domain::screen::Cursor;
use console_host::HostOptions;
use console_protocol::host::HostCommand;

/// Keystrokes timed in one session, split into [`REPEATS`] equal repeats.
const KEYS: usize = 700;
const REPEATS: usize = 3;

fn metrics() -> Vec<&'static str> {
    vec![
        "M-04.host.console_share",
        "M-04.host.input_to_pty_written",
        "M-04.host.pty_read_to_screen",
    ]
}

/// A hop timestamp the host emitted (`console_host::hop` trace events).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hop {
    Written,
    Read,
}

/// Records the host's hop events with the instant they were emitted.
#[derive(Debug, Default)]
struct Hops {
    events: Mutex<Vec<(Instant, Hop)>>,
}

impl Hops {
    /// The first event of `kind` at or after `after`.
    fn first(&self, kind: Hop, after: Instant) -> Option<Instant> {
        let events = self.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        events.iter().filter(|(at, hop)| *hop == kind && *at >= after).map(|(at, _)| *at).min()
    }
}

struct Recorder(Arc<Hops>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorder {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != "console_host::hop" {
            return;
        }
        let at = Instant::now();
        struct Visit(Option<Hop>);
        impl tracing::field::Visit for Visit {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "hop" {
                    self.0 = match value {
                        "pty_written" => Some(Hop::Written),
                        "pty_read" => Some(Hop::Read),
                        _ => None,
                    };
                }
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut visit = Visit(None);
        event.record(&mut visit);
        if let Some(hop) = visit.0 {
            self.0.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((at, hop));
        }
    }
}

/// Handles messages until none arrived for `quiet`.
async fn settle(daemon: &mut Daemon, quiet: Duration) -> Result<(), String> {
    loop {
        match tokio::time::timeout(quiet, daemon.step()).await {
            Err(_) => return Ok(()),
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Err("the host closed the connection".to_owned()),
            Ok(Err(error)) => return Err(format!("{error:#}")),
        }
    }
}

fn last_cursor(daemon: &Daemon) -> Option<Cursor> {
    daemon.screens.last().map(|update| update.cursor)
}

/// Types `keys` characters one by one into an echoing kernel and returns, per keystroke, when
/// it was sent and when the screen update showing its echo arrived.
async fn type_and_wait(
    daemon: &mut Daemon,
    keys: usize,
) -> Result<Vec<(Instant, Instant)>, String> {
    fn fail(e: impl std::fmt::Display) -> String {
        format!("{e:#}")
    }
    let run = daemon.run.ok_or("the kernel has no run")?;
    daemon.until(STEP, |daemon| daemon.conn.link().input_credit() > 0).await.map_err(fail)?;
    daemon.conn.send(&HostCommand::WatchScreen { run, watch: true }).await.map_err(fail)?;
    daemon.until(STEP, |daemon| !daemon.screens.is_empty()).await.map_err(fail)?;
    settle(daemon, Duration::from_millis(500)).await?;
    let mut samples = Vec::new();
    for key in 0..keys {
        if key % 40 == 39 {
            // End the line: the kernel prints it back, and the next line starts empty.
            let enter = PastePart { text: "\r".into(), first: true, last: true };
            daemon.conn.input(run, InputEvent::Paste(enter)).await.map_err(fail)?;
            settle(daemon, Duration::from_millis(300)).await?;
            continue;
        }
        let before = last_cursor(daemon);
        let seen = daemon.screens.len();
        let sent = Instant::now();
        daemon.conn.input(run, InputEvent::Text("a".into())).await.map_err(fail)?;
        daemon
            .until(STEP, |daemon| daemon.screens.len() > seen && last_cursor(daemon) != before)
            .await
            .map_err(fail)?;
        samples.push((sent, Instant::now()));
        settle(daemon, Duration::from_millis(20)).await?;
    }
    Ok(samples)
}

fn run(ctx: &Ctx<'_>) -> Result<Vec<BenchResult>, String> {
    let hops = Arc::new(Hops::default());
    {
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::util::SubscriberInitExt as _;
        tracing_subscriber::registry()
            .with(Recorder(Arc::clone(&hops)))
            .try_init()
            .map_err(|e| e.to_string())?;
    }

    // In process: the host's loop on a thread of this process.
    let dir = private_dir();
    let channel = unique_channel("m04");
    let identity = identity(&channel);
    let kernel_session = KernelSessionId::new();
    let options = HostOptions {
        channel: channel.clone(),
        kernel_session,
        registry_dir: dir.path().join("hosts"),
    };
    let (stop, shutdown) = tokio::sync::mpsc::unbounded_channel();
    let host = std::thread::spawn(move || console_host::run(&options, shutdown));
    let samples = runtime().block_on(async {
        let mut daemon = Daemon::connect(kernel_session, &identity, 0, Vec::new())
            .await
            .map_err(|e| format!("{e:#}"))?;
        daemon.launch(kernel_launch("echo", &[])).await.map_err(|e| format!("{e:#}"))?;
        daemon.until(STEP, |daemon| daemon.started).await.map_err(|e| format!("{e:#}"))?;
        let samples = type_and_wait(&mut daemon, KEYS).await?;
        daemon.conn.send(&HostCommand::Kill).await.map_err(|e| format!("{e:#}"))?;
        daemon.until(STEP, |daemon| daemon.exit.is_some()).await.map_err(|e| format!("{e:#}"))?;
        daemon.until_closed(STEP).await.map_err(|e| format!("{e:#}"))?;
        Ok::<_, String>(samples)
    })?;
    drop(stop);
    host.join().map_err(|_| "the host thread panicked".to_owned())?.map_err(|e| e.to_string())?;

    // (input hop, output hop, both) in nanoseconds, per keystroke whose hops were seen.
    let mut hop_ns: Vec<(f64, f64, f64)> = Vec::new();
    for (sent, shown) in &samples {
        let Some(written) = hops.first(Hop::Written, *sent).filter(|at| at <= shown) else {
            continue;
        };
        let Some(read) = hops.first(Hop::Read, written).filter(|at| at <= shown) else {
            continue;
        };
        let input = (written - *sent).as_nanos() as f64;
        let output = (*shown - read).as_nanos() as f64;
        hop_ns.push((input, output, input + output));
    }
    if hop_ns.len() * 10 < samples.len() * 9 {
        return Err(format!(
            "hop events for only {} of {} keystrokes",
            hop_ns.len(),
            samples.len()
        ));
    }

    let per_repeat = hop_ns.len() / REPEATS;
    let summarise = |pick: fn(&(f64, f64, f64)) -> f64, slow: Option<u64>| -> Vec<Summary> {
        hop_ns
            .chunks(per_repeat)
            .take(REPEATS)
            .map(|chunk| {
                let values: Vec<f64> = chunk
                    .iter()
                    .map(|sample| pick(sample) + slow.map_or(0.0, |ns| ns as f64))
                    .collect();
                Summary::from_values(&values)
            })
            .collect()
    };
    let mut conditions = BTreeMap::new();
    let mut put = |k: &str, v: String| {
        conditions.insert(k.to_owned(), v);
    };
    put("dataset", "one character typed into a Raw kernel that echoes its input, 80x24".to_owned());
    put(
        "topology",
        "the session host's loop on a thread of this process, a test daemon on the main \
         thread; one clock sees every hop"
            .to_owned(),
    );
    put("samples", format!("{per_repeat} keystrokes per repeat, {REPEATS} repeats"));
    put("timer", "std::time::Instant at the host's hop trace events".to_owned());
    put(
        "excludes",
        "the terminal's own echo between the two hops, the client and the GUI".to_owned(),
    );
    let mut results = Vec::new();
    for (id, pick) in [
        ("M-04.host.console_share", (|s| s.2) as fn(&(f64, f64, f64)) -> f64),
        ("M-04.host.input_to_pty_written", |s| s.0),
        ("M-04.host.pty_read_to_screen", |s| s.1),
    ] {
        let slow = slowdown(id);
        results.push(ctx.result(
            id,
            "ns",
            Direction::LowerIsBetter,
            Statistic::P95,
            1,
            summarise(pick, slow),
            conditions.clone(),
        ));
    }
    Ok(results)
}

/// The kernel role the test daemon starts this binary in: echoes every line it reads as
/// `got: <line>`; ends at `quit` or the end of input.
fn echo_role() -> i32 {
    let mut out = std::io::stdout().lock();
    let started = Instant::now();
    for line in std::io::stdin().lines() {
        let Ok(line) = line else { break };
        let line = line.trim_end_matches('\r');
        if line == "quit" || started.elapsed() > Duration::from_secs(600) {
            break;
        }
        if writeln!(out, "got: {line}").and_then(|()| out.flush()).is_err() {
            break;
        }
    }
    0
}

fn main() -> ExitCode {
    if let Ok(role) = std::env::var(ROLE) {
        return match role.as_str() {
            "echo" => ExitCode::from(u8::try_from(echo_role()).unwrap_or(1)),
            other => {
                eprintln!("unknown helper role {other:?}");
                ExitCode::from(2)
            }
        };
    }
    suite::main("m04", &[Group { name: "console share of a keystroke", metrics, run }])
}
