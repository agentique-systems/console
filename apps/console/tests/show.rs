//! `console show` end to end without a window (spec §9.1, §9.2, §18 Scenario J): the real
//! `console` binary run by the machine's default Full-level shell (PowerShell on Windows, bash
//! elsewhere) in a real session host of a real daemon, and the same binary outside Console.
//!
//! * Scenario J: `console show results.csv` attaches a table to the run that ran it; its
//!   fallback text is found by a search of the item and is what export fetches (`fetch_item`).
//! * Outside Console (no CROP variables) `console show` prints the fallback text.
//!
//! Build the daemon and the session host next to `console` in the same command, and run with
//! `--direct-nextest` on Windows so that hosts start detached:
//!
//! ```text
//! xtask remote run --os windows --gpui --direct-nextest -- nextest run -p console -p consoled \
//!     -p console-host -E 'binary(show)'
//! ```

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_domain::ids::{KernelSessionId, RunId};
use console_domain::item::ItemState;
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState, LaunchSpec};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_domain::search::{SearchQuery, SearchRequest, SearchScope};
use console_integration_tests::follower::Follower;
use console_integration_tests::harness::{DaemonHarness, STEP};
use console_integration_tests::notebook::{
    Answer, HostsGuard, REQUIRE_DETACHMENT, Request, call, host_refused, kernel_sessions, seed,
    start_kernel,
};
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::pb;
use console_protocol::common::WireId;
use console_protocol::common::handshake::ClientKind;

fn main() {
    let scenarios: &[Scenario] = &[
        ("scenario_j_console_show_attaches_a_table_to_its_run", scenario_j),
        ("outside_console_show_prints_the_fallback_text", outside_console),
    ];
    runner::main(scenarios)
}

/// How long the default kernel may take to say `Hello` (a cold PowerShell on a busy builder).
const HELLO: Duration = Duration::from_secs(60);

/// The CSV of Scenario J, and the fallback text of the table it becomes.
const CSV: &str = "name,duration_ms\nparse,12.4\nrender,8.1\n";
const TABLE_TEXT: &str = "name\tduration_ms\nparse\t12.4\nrender\t8.1";

fn console() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_console"))
}

/// The shell of Scenario J here: PowerShell 7 on Windows, bash elsewhere, as detection finds it
/// and the first run makes its profile (Full level); `None` when this machine has none.
fn full_launch() -> Option<LaunchSpec> {
    let wanted = if cfg!(windows) { "host:pwsh" } else { "host:bash" };
    let detection = console_platform::profiles::detect();
    let detected = detection.profiles.iter().find(|p| p.id == wanted)?;
    let profile = consoled::notebook::first_run::profile_of(detected)?;
    (profile.launch.level == KernelLevel::Full).then_some(profile.launch)
}

/// Waits up to `timeout` for the kernel session to be in a state `done` accepts.
fn wait_state(
    client: &console_client::Client,
    id: KernelSessionId,
    timeout: Duration,
    done: impl Fn(KernelState) -> bool,
) -> anyhow::Result<KernelSessionInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(info) = kernel_sessions(client)?.into_iter().find(|info| info.id == id)
            && (done(info.state) || Instant::now() >= deadline)
        {
            return Ok(info);
        }
        ensure!(Instant::now() < deadline, "kernel session {id} is not listed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A single-quoted shell word for `path` (PowerShell and POSIX shells alike).
fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

/// Spec §18 Scenario J (headless): `console show results.csv` in a Full-level kernel attaches a
/// table item to its run, with the producer's PID; the run succeeds; a search of the item finds
/// its fallback text, and `fetch_item` (what export uses) returns the table and its text.
fn scenario_j() -> anyhow::Result<()> {
    let Some(launch) = full_launch() else {
        // A builder has the shell; a developer's machine may not.
        ensure!(std::env::var_os(REQUIRE_DETACHMENT).is_none(), "no Full-level shell here");
        println!("SKIP: scenario J: no Full-level PowerShell 7 or bash on this machine");
        return Ok(());
    };
    let powershell = {
        let program = launch.program.to_ascii_lowercase();
        program.contains("pwsh") || program.contains("powershell")
    };
    let files = tempfile::tempdir()?;
    let csv = files.path().join("results.csv");
    std::fs::write(&csv, CSV)?;
    let mut harness = DaemonHarness::without_daemon("scenj")?;
    let seeded = seed(&harness, launch)?;
    let hosts = HostsGuard::new(&harness);
    let result = (|| -> anyhow::Result<()> {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let ready =
            wait_state(&client, info.id, HELLO, |s| s == KernelState::Idle || s.is_final())?;
        if host_refused(&harness, &ready, "scenario_j")? {
            drop(client);
            return harness.stop();
        }
        ensure!(ready.state == KernelState::Idle, "the kernel is {:?}", ready.state);
        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        follower.subscribe(seeded.document)?;
        // `console show` as a user types it, with the binary of this build.
        let program = quoted(console());
        let text = if powershell {
            format!("& {program} show {}", quoted(&csv))
        } else {
            format!("{program} show {}", quoted(&csv))
        };
        let request =
            Request::SubmitCommand(pb::SubmitCommand { document: seeded.document.to_wire(), text });
        let Answer::Run(run) = call(&client, request)? else { bail!("expected a run") };
        let run = RunId::from_bytes(&run.id)?;
        let finished = follower.finished(run, Duration::from_secs(60))?;
        ensure!(finished.status == RunStatus::Succeeded, "console show: {:?}", finished.status);
        follower.until("the item", STEP, |f| {
            f.document().is_ok_and(|doc| doc.items_of(OutputSource::Run(run)).next().is_some())
        })?;
        let doc = follower.document()?;
        let items: Vec<_> = doc.items_of(OutputSource::Run(run)).cloned().collect();
        ensure!(items.len() == 1, "one item: {items:?}");
        let item = &items[0];
        ensure!(item.kind == "console.table" && item.state == ItemState::Ok, "{item:?}");
        ensure!(item.provenance.run == Some(run) && item.provenance.kernel_session == info.id);
        ensure!(item.provenance.producer_pid.is_some(), "the producer's PID is recorded");
        ensure!(item.fallback_preview == TABLE_TEXT, "{:?}", item.fallback_preview);

        // Export takes the item's content; search finds its fallback text.
        let content = client.fetch_item(item.id)?;
        ensure!(content.fallback_text == TABLE_TEXT, "{:?}", content.fallback_text);
        let payload: serde_json::Value = serde_json::from_str(&content.payload)?;
        ensure!(payload["rows"][1][0] == "render", "{payload}");
        let search = SearchRequest {
            scope: SearchScope::Item(item.id),
            query: SearchQuery { text: "render".into(), ignore_case: false },
            after: None,
            limit: 0,
        };
        let page = client.search(&search)?;
        ensure!(page.matches.len() == 1, "{page:?}");
        ensure!(page.matches[0].at.line == 2 && page.matches[0].at.offset == 0, "{page:?}");

        let end = Request::EndKernel(pb::EndKernel { kernel_session: info.id.to_wire() });
        call(&client, end)?;
        wait_state(&client, info.id, STEP, KernelState::is_final)?;
        drop((client, follower));
        harness.stop()
    })();
    let log = harness.log_tail();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

/// Spec §9.2: outside Console (no CROP variables) `console show` prints the fallback text.
fn outside_console() -> anyhow::Result<()> {
    let files = tempfile::tempdir()?;
    let csv = files.path().join("results.csv");
    std::fs::write(&csv, CSV)?;
    let output = Command::new(console())
        .arg("show")
        .arg(&csv)
        .env_remove(console_crop::ENDPOINT_VARIABLE)
        .env_remove(console_crop::TOKEN_VARIABLE)
        .output()
        .context("console show")?;
    ensure!(output.status.success(), "{:?}", output.status);
    let printed = String::from_utf8(output.stdout)?;
    ensure!(printed.replace("\r\n", "\n") == format!("{TABLE_TEXT}\n"), "{printed:?}");
    Ok(())
}
