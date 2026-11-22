//! What only the daemon holds whole (the window's accessible text has the rows it shows): the
//! output of the runs Scenarios R, W and H are about, read as a second client, and the end of
//! the run's daemon.

use std::time::Duration;

use console_client::{Client, ClientOptions};
use console_domain::history::HistoryQuery;
use console_domain::ids::RunId;
use console_domain::output::{OutputSize, OutputSource};
use console_protocol::Channel;
use console_protocol::common::handshake::ClientKind;

/// Stops the daemon of a channel when dropped: on every way out of a test.
pub(crate) struct StopDaemon(pub(crate) Channel);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        match client(&self.0) {
            // The kernels of this run end with it: the builder is disposable.
            Some(client) => {
                if let Err(error) = client.stop_daemon(true) {
                    eprintln!("stopping the daemon failed: {error}");
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            None => eprintln!("no daemon to stop"),
        }
    }
}

/// A command-line client of the channel's daemon, if one serves it.
pub(crate) fn client(channel: &Channel) -> Option<Client> {
    Client::connect(&ClientOptions::new(channel.clone(), ClientKind::Cli)).ok()
}

/// How many kernel sessions the daemon holds, and how many are live.
pub(crate) fn report_kernels(channel: &Channel) {
    let Some(client) = client(channel) else {
        eprintln!("no daemon to ask about its kernels");
        return;
    };
    match client.list_kernel_sessions() {
        Ok(kernels) => {
            let live = kernels.iter().filter(|k| k.state.is_live()).count();
            println!("kernel sessions: {} held, {live} live", kernels.len());
        }
        Err(error) => eprintln!("listing kernel sessions failed: {error}"),
    }
}

/// The run of the daemon's history whose command is `command`.
pub(crate) fn run_of(client: &Client, command: &str) -> Result<RunId, String> {
    let mut after = None;
    loop {
        let page = client
            .query_history(&HistoryQuery::default(), after, 0)
            .map_err(|error| format!("history: {error}"))?;
        if let Some(entry) = page.entries.iter().find(|entry| entry.text == command) {
            return Ok(entry.run);
        }
        match page.entries.last() {
            Some(last) if page.more => after = Some(last.run),
            _ => return Err(format!("no run of {command:?} in the history")),
        }
    }
}

/// The lines of a run's output from `from` (or the first one kept), and the output's size.
pub(crate) fn served(
    client: &Client,
    run: RunId,
    from: u64,
) -> Result<(Vec<String>, OutputSize), String> {
    let mut lines = Vec::new();
    let mut next = from;
    loop {
        let page = client
            .fetch_output(OutputSource::Run(run), next, 0)
            .map_err(|error| format!("fetch: {error}"))?;
        if page.lines.is_empty() {
            return Ok((lines, page.size));
        }
        next = page.first_line + page.lines.len() as u64;
        lines.extend(page.lines.iter().map(|line| line.text.text().to_owned()));
        if next >= page.size.lines {
            return Ok((lines, page.size));
        }
    }
}

/// The non-blank lines of the run of `command`, as the daemon serves them.
fn run_lines(channel: &Channel, command: &str) -> Result<Vec<String>, String> {
    let client = client(channel).ok_or_else(|| "no daemon to ask".to_owned())?;
    let run = run_of(&client, command)?;
    let (lines, _) = served(&client, run, 0)?;
    Ok(lines.iter().map(|line| line.trim().to_owned()).filter(|line| !line.is_empty()).collect())
}

/// Scenario R: every loop's output, as the daemon holds it, has each of its `ticks` lines once
/// and in order: nothing was lost or repeated across the daemon's kill.
pub(crate) fn loops_output(
    channel: &Channel,
    loops: &[(String, String)],
    ticks: u32,
) -> Result<String, String> {
    let mut summary = Vec::new();
    for (command, prefix) in loops {
        let lines = run_lines(channel, command)?;
        let expected: Vec<String> = (1..=ticks).map(|i| format!("{prefix} tick {i}")).collect();
        if lines != expected {
            return Err(format!(
                "{command:?}: {} lines, first {:?}, last {:?}",
                lines.len(),
                lines.first(),
                lines.last()
            ));
        }
        summary.push(format!("{prefix}: {ticks} lines"));
    }
    Ok(summary.join(", "))
}

/// Scenario W: the test loop's output has every tick once, in order, each answered 200.
pub(crate) fn workflow_output(
    channel: &Channel,
    command: &str,
    ticks: usize,
) -> Result<String, String> {
    let lines = run_lines(channel, command)?;
    for (index, line) in lines.iter().enumerate() {
        let prefix = format!("tick {} 200 ", index + 1);
        if !line.starts_with(&prefix) {
            return Err(format!("{line:?} where a line starting {prefix:?} belongs"));
        }
    }
    if lines.len() != ticks {
        return Err(format!("{} tick lines, {ticks} expected", lines.len()));
    }
    Ok(format!("ticks 1 to {ticks}, each once, in order, all answered 200"))
}

/// Scenario H: all of the flood was counted, and its last lines (the needle 100 lines before the
/// end, the closing line) are there.
pub(crate) fn flood_output(
    channel: &Channel,
    command: &str,
    flood_mb: u64,
) -> Result<String, String> {
    let client = client(channel).ok_or_else(|| "no daemon to ask".to_owned())?;
    let run = run_of(&client, command)?;
    let size = client
        .fetch_output(OutputSource::Run(run), 0, 1)
        .map_err(|error| format!("fetch: {error}"))?
        .size;
    let sent = flood_mb * 1_000_000 / 80 + 1;
    if size.lines < sent {
        return Err(format!("{} lines held, {sent} written", size.lines));
    }
    let (tail, _) = served(&client, run, size.lines.saturating_sub(300))?;
    let needle = tail.iter().any(|line| line.starts_with("needle-near-the-end "));
    let done = tail.iter().any(|line| line.starts_with("flood-done "));
    if !(needle && done) {
        return Err(format!("the last lines lack the needle ({needle}) or the end ({done})"));
    }
    Ok(format!(
        "{} lines counted ({sent} written), {} bytes, first kept line {}: the needle and the closing line are there",
        size.lines, size.bytes, size.first_line
    ))
}
