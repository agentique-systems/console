//! `console show` end to end without a window (spec §9.1, §9.2, §18 Scenario J): the real
//! `console` binary run by the machine's default Full-level shell (PowerShell on Windows, bash
//! elsewhere) in a real session host of a real daemon, and the same binary outside Console.
//!
//! * Scenario J: `console show results.csv` attaches a table to the run that ran it; its
//!   fallback text is found by a search of the item and is what export fetches (`fetch_item`).
//! * Outside Console (no CROP variables) `console show` prints the fallback text.
//! * An image uploaded in parts across a daemon's hand-over (ADR-115 "survives daemon restarts
//!   or upgrades"): the parts the first daemon stored are not sent again, the next daemon goes
//!   on from them, and the item is an OK image whose asset holds every byte.
//!
//! The two scenarios with a daemon need `consoled` and `console-host` built next to `console` in
//! the same command, and on Windows hosts that start detached (`--direct-nextest`):
//!
//! ```text
//! xtask remote run --os windows --gpui --direct-nextest -- nextest run -p console -p consoled \
//!     -p console-host -E 'binary(show)'
//! ```
//!
//! A run of the GUI crates alone (`xtask ci --gui`) builds neither: there they print `SKIP` with
//! the reason, as the window's end-to-end test does (`tests/e2e.rs`). A run that must make the
//! real check (`CONSOLE_REQUIRE_DETACHMENT` set, as `--direct-nextest` does) fails instead.

use std::io::{Read, Write as _};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_crop::message::ItemMessage;
use console_crop::wire::{
    Answer as CropAnswer, AssetDeclaration, FrameKind, HEADER_LEN, Header, MAX_DATA_BYTES,
    Request as CropRequest, frame, token_line,
};
use console_domain::ids::{ItemId, KernelSessionId, RunId};
use console_domain::item::ItemState;
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState, LaunchSpec};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_domain::search::{SearchQuery, SearchRequest, SearchScope};
use console_integration_tests::follower::Follower;
use console_integration_tests::harness::{DaemonHarness, STEP, eventually};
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
        ("an_image_upload_goes_on_across_a_hand_over", hand_over),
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

/// Whether the daemon and the session host were built next to `console` (module
/// documentation). When they were not, prints `SKIP` for `scenario` and returns `false`; where
/// the real check is required (`CONSOLE_REQUIRE_DETACHMENT`), that is an error.
fn daemon_built(scenario: &str) -> anyhow::Result<bool> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let missing: Vec<String> = [console_client::DAEMON_PROGRAM_NAME, "console-host"]
        .into_iter()
        .map(|name| console().with_file_name(format!("{name}{suffix}")))
        .filter(|path| !path.is_file())
        .map(|path| path.display().to_string())
        .collect();
    if missing.is_empty() {
        return Ok(true);
    }
    let how = "build them in the same command: `-p console -p consoled -p console-host`";
    ensure!(
        std::env::var_os(REQUIRE_DETACHMENT).is_none(),
        "{scenario}: {} missing, and {REQUIRE_DETACHMENT} is set; {how}",
        missing.join(" and ")
    );
    println!("SKIP: {scenario}: {} missing; {how}", missing.join(" and "));
    Ok(false)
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
    if !daemon_built("scenario J")? {
        return Ok(());
    }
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

/// The bytes of a PNG of `size` bytes: its signature and header, then filler.
fn image_bytes(size: usize) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend_from_slice(&[0, 0, 4, 0, 0, 0, 3, 0, 8, 6, 0, 0, 0]);
    let filler = size - png.len();
    png.extend((0..filler).map(|n| u8::try_from(n % 251).unwrap_or(0)));
    png
}

/// The endpoint's next answer on `stream`.
fn crop_answer(stream: &mut impl Read) -> anyhow::Result<CropAnswer> {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).context("an answer's header")?;
    let header = Header::parse(header).map_err(|error| anyhow!("{error:?}"))?;
    let mut payload = vec![0u8; header.payload_len()];
    stream.read_exact(&mut payload).context("an answer")?;
    CropAnswer::parse(&payload).map_err(|error| anyhow!("{error:?}"))
}

/// ADR-115 "survives daemon restarts or upgrades", host.md "Rich output (1.3)": a producer of the
/// session (the test, with the session's endpoint and token, which a command of the session
/// wrote to a file) uploads the first two parts of a four-part image; the daemon stores them and
/// acknowledges them, then hands over (spec §6.8). The next daemon of the same channel goes on
/// with the upload where it was durable (it says so in its log), takes the last two parts, and
/// the item that names the image is an OK image item whose asset holds every byte.
fn hand_over() -> anyhow::Result<()> {
    if !daemon_built("hand-over")? {
        return Ok(());
    }
    let Some(launch) = full_launch() else {
        ensure!(std::env::var_os(REQUIRE_DETACHMENT).is_none(), "no Full-level shell here");
        println!("SKIP: hand-over: no Full-level PowerShell 7 or bash on this machine");
        return Ok(());
    };
    let powershell = {
        let program = launch.program.to_ascii_lowercase();
        program.contains("pwsh") || program.contains("powershell")
    };
    let files = tempfile::tempdir()?;
    let written = files.path().join("crop.txt");
    let mut harness = DaemonHarness::without_daemon("cropho")?;
    let seeded = seed(&harness, launch)?;
    let hosts = HostsGuard::new(&harness);
    let result = (|| -> anyhow::Result<()> {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let ready =
            wait_state(&client, info.id, HELLO, |s| s == KernelState::Idle || s.is_final())?;
        if host_refused(&harness, &ready, "hand_over")? {
            drop(client);
            return harness.stop();
        }
        ensure!(ready.state == KernelState::Idle, "the kernel is {:?}", ready.state);
        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        follower.subscribe(seeded.document)?;
        let (endpoint_variable, token_variable) =
            (console_crop::ENDPOINT_VARIABLE, console_crop::TOKEN_VARIABLE);
        let text = if powershell {
            format!(
                "Set-Content -LiteralPath {} -Value @($env:{endpoint_variable}, $env:{token_variable})",
                quoted(&written)
            )
        } else {
            format!(
                "printf '%s\\n%s\\n' \"${endpoint_variable}\" \"${token_variable}\" > {}",
                quoted(&written)
            )
        };
        let request =
            Request::SubmitCommand(pb::SubmitCommand { document: seeded.document.to_wire(), text });
        let Answer::Run(run) = call(&client, request)? else { bail!("expected a run") };
        let run = RunId::from_bytes(&run.id)?;
        let finished = follower.finished(run, Duration::from_secs(60))?;
        ensure!(finished.status == RunStatus::Succeeded, "the command: {:?}", finished.status);
        let variables = std::fs::read_to_string(&written)?;
        std::fs::remove_file(&written)?;
        let mut lines = variables.lines().map(str::trim);
        let (Some(endpoint), Some(token)) = (lines.next(), lines.next()) else {
            bail!("no endpoint and token were written");
        };

        // The first two of four parts go to this daemon, which stores them.
        let image = image_bytes(3 * MAX_DATA_BYTES + 1000);
        let parts: Vec<&[u8]> = image.chunks(MAX_DATA_BYTES).collect();
        ensure!(parts.len() == 4, "{} parts", parts.len());
        let mut producer = console_platform::ipc::blocking::connect_crop(endpoint)
            .map_err(|error| anyhow!("connect to the endpoint: {error}"))?;
        producer.write_all(&token_line(token))?;
        ensure!(crop_answer(&mut producer)? == CropAnswer::Ready, "the token was not accepted");
        let declaration = AssetDeclaration {
            name: "big".into(),
            media_type: "image/png".into(),
            size: image.len() as u64,
        };
        producer.write_all(&frame(FrameKind::Json, &CropRequest::Asset(declaration).to_json()))?;
        for part in &parts[..2] {
            producer.write_all(&frame(FrameKind::Data, part))?;
        }
        producer.flush()?;
        // More than the daemon's flush interval: the parts are durable and acknowledged.
        std::thread::sleep(Duration::from_secs(3));

        // The hand-over: the daemon exits by itself, its session host waits for the next one.
        let stopping = client.hand_over_daemon().context("hand over")?;
        ensure!(stopping.ending_kernels.is_empty(), "{stopping:?}");
        drop((client, follower));
        let code = harness.wait_exit(STEP)?;
        ensure!(code == 0, "the daemon exited with {code}");
        let client = harness.restart()?;
        eventually("the next daemon goes on with the upload", || {
            harness.log().contains(consoled::log_message::UPLOADS_RESUMED)
        })?;

        // The last two parts, and the item, go to the next daemon.
        for part in &parts[2..] {
            producer.write_all(&frame(FrameKind::Data, part))?;
        }
        producer.flush()?;
        let taken = crop_answer(&mut producer)?;
        ensure!(taken == CropAnswer::Asset { name: "big".into() }, "{taken:?}");
        let message = ItemMessage {
            kind: "console.image".into(),
            schema_version: 1,
            fallback_text: "a large image".into(),
            payload: serde_json::json!({"asset": 0}),
            assets: vec!["big".into()],
        };
        producer.write_all(&frame(FrameKind::Json, &message.to_json()))?;
        producer.flush()?;
        let CropAnswer::Item { id, error } = crop_answer(&mut producer)? else {
            bail!("the item was not taken");
        };
        ensure!(error.is_none(), "the endpoint made it an error item: {error:?}");
        let id: ItemId = id.parse().map_err(|error| anyhow!("an item ID: {error:?}"))?;
        drop(producer);

        let mut follower = Follower::new(harness.client(ClientKind::Gui)?);
        follower.subscribe(seeded.document)?;
        follower
            .until("the item", STEP, |f| f.document().is_ok_and(|doc| doc.item(id).is_some()))?;
        let item = follower.document()?.item(id).cloned().context("the item")?;
        ensure!(item.kind == "console.image" && item.state == ItemState::Ok, "{item:?}");
        let [asset] = item.assets.as_slice() else { bail!("one asset: {item:?}") };
        ensure!(asset.size == image.len() as u64, "{asset:?}");
        let mut fetched = Vec::new();
        while (fetched.len() as u64) < asset.size {
            let part = client.fetch_asset(asset.id, fetched.len() as u64, 0)?;
            ensure!(!part.data.is_empty(), "nothing at {}", fetched.len());
            fetched.extend_from_slice(&part.data);
        }
        ensure!(fetched == image, "the asset holds the image's bytes");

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
