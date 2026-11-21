//! Serving notebooks to clients through the daemon and real session hosts (spec §4.6, §4.8,
//! §6.5, §7.4, §7.5, §7.6): document snapshots and deltas with resume, live screens, output
//! fetches, input from several clients, the size authority, completion, and history.
//!
//! Every scenario seeds the store of a daemon on a channel of its own, starts that daemon as a
//! child of the test, and drives it through `console-client` (one scenario also through a raw
//! connection that never reads). Kernels are Raw-level runs of the helper executable
//! (`it-client kernel ...`), so they behave the same on every platform; a Full-level kernel's
//! completion needs the session engine of M1-02. Session hosts are ended through the daemon, and
//! a scenario that fails half-way ends the ones still registered through their own endpoints
//! (`notebook::HostsGuard`). On Windows a test inside cargo's job cannot start hosts detached;
//! the scenarios then print a visible `SKIP` (run them with `remote run --direct-nextest`).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail, ensure};
use console_client::{
    Client, ClientEvent, EventReceiver, StreamMessage, Subscription, UnsubscribedReason,
};
use console_domain::completion::{
    CompletionKind, CompletionRequest, CompletionSource, KernelCompletion,
};
use console_domain::document::Document;
use console_domain::env::EnvPath;
use console_domain::history::{HistoryQuery, TextFilter, TextMatch};
use console_domain::ids::{DocumentId, KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelSessionInfo, KernelState, LaunchSpec, TerminalSize};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_domain::screen::{Screen, ScreenUpdate};
use console_domain::time::Timestamp;
use console_integration_tests::harness::{DaemonHarness, STEP, private_temp_dir, wait_until};
use console_integration_tests::notebook::{
    Answer, HostsGuard, Request, Seeded, call, host_refused, kernel_sessions, raw_kernel, seed,
    start_kernel, store_root, stored_document, wait_kernel,
};
use console_integration_tests::raw::RawClient;
use console_integration_tests::runner::{self, Scenario};
use console_protocol::client::{SnapshotAssembler, pb};
use console_protocol::common::handshake::ClientKind;
use console_protocol::common::{WireId, pb as common_pb};
use console_store::{NewHistoryEntry, Store};

fn main() {
    let scenarios: &[Scenario] = &[
        ("two_clients_see_the_same_document_and_screen", same_document_and_screen),
        ("a_client_that_does_not_read_is_kept_and_bounded", slow_client),
        ("a_client_resumes_after_its_last_delta_and_starts_over_with_a_new_daemon", resume),
        ("a_run_of_100000_lines_is_fetched_in_pages", fetch_100k),
        ("input_from_two_clients_is_serialized", input_from_two_clients),
        ("an_open_paste_ends_when_its_client_leaves_or_sends_nothing_for_5_s", paste_rule),
        ("the_terminal_size_follows_the_size_authority", size_authority),
        ("completion_answers_within_its_deadline_from_history_and_paths", completion),
        ("a_full_kernel_completes_when_idle_with_history_after_its_items", full_completion),
        ("history_is_filtered_by_directory_and_paged", history),
        ("a_programs_clipboard_write_is_asked_once_per_kernel_session", clipboard),
    ];
    runner::main(scenarios)
}

/// How long a long run (a flood, 100,000 lines through a pseudoconsole) may take.
const LONG: Duration = Duration::from_secs(180);

/// Runs `body` against a daemon whose store holds a surface of a profile with `launch`.
/// Afterwards no session host may be left registered; one that is (a failed scenario) is ended.
fn with_notebook(
    tag: &str,
    launch: LaunchSpec,
    body: impl FnOnce(&mut DaemonHarness, &Seeded) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut harness = DaemonHarness::without_daemon(tag)?;
    let seeded = seed(&harness, launch)?;
    let hosts = HostsGuard::new(&harness);
    let result = body(&mut harness, &seeded);
    let log = harness.log_tail();
    if harness.daemon_running() {
        let _ = harness.kill_daemon();
    }
    let left = hosts.end_all();
    result.map_err(|error| anyhow!("{error:#}\n{log}"))?;
    ensure!(left == 0, "{left} session host(s) were left running\n{log}");
    Ok(())
}

/// Starts the kernel of the seeded surface and waits until its one run is running. `None` when
/// the host could not be started detached here (a visible `SKIP`).
fn running_kernel(
    harness: &DaemonHarness,
    client: &Client,
    seeded: &Seeded,
    scenario: &str,
) -> anyhow::Result<Option<(KernelSessionId, RunId)>> {
    let info = start_kernel(client, seeded.surface)?;
    let running = wait_kernel(client, info.id, "busy", |state| {
        matches!(state, KernelState::Busy(_)) || state.is_final()
    })?;
    if host_refused(harness, &running, scenario)? {
        return Ok(None);
    }
    let KernelState::Busy(run) = running.state else {
        bail!("{scenario}: the kernel is {:?}", running.state);
    };
    Ok(Some((info.id, run)))
}

fn end_kernel(client: &Client, kernel: KernelSessionId) -> anyhow::Result<KernelSessionInfo> {
    let end = Request::EndKernel(pb::EndKernel { kernel_session: kernel.to_wire() });
    ensure!(matches!(call(client, end)?, Answer::Done(_)));
    wait_kernel(client, kernel, "ended", KernelState::is_final)
}

/// A client that keeps a replica of one document and of the screens it watches, from what
/// arrives on its events (spec §7.4).
struct Follower {
    client: Client,
    events: EventReceiver,
    document: Option<Document>,
    pages: Option<SnapshotAssembler>,
    screens: BTreeMap<RunId, Screen>,
    finished: Vec<RunId>,
}

impl Follower {
    fn new(client: Client) -> Self {
        let events = client.events();
        Self {
            client,
            events,
            document: None,
            pages: None,
            screens: BTreeMap::new(),
            finished: Vec::new(),
        }
    }

    /// Subscribes, resuming after the replica held when `resume` is set.
    fn subscribe(
        &mut self,
        document: DocumentId,
        resume: bool,
    ) -> anyhow::Result<pb::DocumentSubscribed> {
        let after = if resume { self.document.as_ref().map(Document::seq) } else { None };
        let reply = self.client.subscribe_document(document, after)?;
        if reply.snapshot {
            self.pages = Some(SnapshotAssembler::new());
        } else {
            let held = self.document.as_ref().map(Document::seq);
            ensure!(held == Some(reply.seq), "a resume continues the replica: {held:?} {reply:?}");
        }
        Ok(reply)
    }

    fn apply(&mut self, message: StreamMessage) -> anyhow::Result<()> {
        match message {
            StreamMessage::SnapshotPage(page) => {
                let pages = self.pages.as_mut().context("a page without a subscription")?;
                if let Some(snapshot) = pages.push(page)? {
                    self.document = Some(Document::from_snapshot(snapshot)?);
                    self.pages = None;
                }
            }
            StreamMessage::Delta(delta) => {
                ensure!(self.pages.is_none(), "a delta inside a snapshot");
                let document = self.document.as_mut().context("a delta without a document")?;
                document.apply(&delta)?;
            }
            StreamMessage::Screen(update) => self.screen(&update)?,
            StreamMessage::Unsubscribed(notice) => match notice.subscription {
                Subscription::Screen(run) => {
                    ensure!(notice.reason == UnsubscribedReason::Finished, "{notice:?}");
                    self.finished.push(run);
                }
                other => bail!("unexpected unsubscribed {other:?} {:?}", notice.reason),
            },
            StreamMessage::KernelSession(_)
            | StreamMessage::KernelSessionRemoved(_)
            | StreamMessage::Workbench(_)
            | StreamMessage::Clipboard(_)
            | StreamMessage::ClipboardSettled(_) => {}
        }
        Ok(())
    }

    fn screen(&mut self, update: &ScreenUpdate) -> anyhow::Result<()> {
        if update.reset {
            self.screens.insert(update.run, Screen::new(update.size));
        }
        let screen = self.screens.get_mut(&update.run).context("a change before the reset")?;
        screen.apply(update)?;
        Ok(())
    }

    /// Applies what arrives until `done` holds, at most `limit`.
    fn until(
        &mut self,
        what: &str,
        limit: Duration,
        done: impl Fn(&Self) -> bool,
    ) -> anyhow::Result<()> {
        let deadline = Instant::now() + limit;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "{what}: not within {limit:?}");
            match self.events.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(ClientEvent::Stream(body)) => self.apply(StreamMessage::decode(*body)?)?,
                Ok(ClientEvent::Disconnected(reason)) => bail!("{what}: disconnected: {reason:?}"),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// Applies what arrives until nothing has arrived for `quiet`.
    fn settle(&mut self, quiet: Duration) -> anyhow::Result<()> {
        while let Ok(event) = self.events.recv_timeout(quiet) {
            match event {
                ClientEvent::Stream(body) => self.apply(StreamMessage::decode(*body)?)?,
                ClientEvent::Disconnected(reason) => bail!("disconnected: {reason:?}"),
            }
        }
        Ok(())
    }

    fn run_status(&self, run: RunId) -> Option<RunStatus> {
        self.document.as_ref()?.run(run).map(|run| run.status)
    }

    fn screen_text(&self, run: RunId) -> String {
        self.screens.get(&run).map_or_else(String::new, |screen| {
            screen.rows().iter().map(|row| row.text.text()).collect::<Vec<_>>().join("\n")
        })
    }
}

/// Spec §7.6 "Every client sees the same document and the same live screens".
fn same_document_and_screen() -> anyhow::Result<()> {
    with_notebook("same", raw_kernel(&["wait"])?, |harness, seeded| {
        let mut a = Follower::new(harness.restart()?);
        let mut b = Follower::new(harness.client(ClientKind::Cli)?);
        ensure!(a.subscribe(seeded.document, false)?.snapshot);
        ensure!(b.subscribe(seeded.document, false)?.snapshot);
        let Some((kernel, run)) = running_kernel(harness, &a.client, seeded, "same")? else {
            return harness.stop();
        };
        for follower in [&mut a, &mut b] {
            follower.client.subscribe_screen(run)?;
            follower.until("the run is running", STEP, |f| {
                f.run_status(run) == Some(RunStatus::Running)
            })?;
            follower
                .until("the kernel's screen", STEP, |f| f.screen_text(run).contains("ready"))?;
        }
        a.settle(Duration::from_millis(300))?;
        b.settle(Duration::from_millis(300))?;
        ensure!(a.document == b.document, "the same document");
        ensure!(a.screens.get(&run) == b.screens.get(&run), "the same screen");

        end_kernel(&a.client, kernel)?;
        for follower in [&mut a, &mut b] {
            follower.until("the run's end", STEP, |f| {
                f.run_status(run).is_some_and(RunStatus::is_finished) && f.finished.contains(&run)
            })?;
            follower.settle(Duration::from_millis(300))?;
        }
        ensure!(a.document == b.document, "the same document after the end");
        let replica = a.document.clone().context("a replica")?;
        drop((a, b));
        harness.stop()?;
        ensure!(replica == stored_document(harness, seeded.document)?, "the daemon's document");
        Ok(())
    })
}

/// A clipboard stream message (client protocol 2.2).
#[derive(Debug)]
enum Clip {
    Request(console_domain::clipboard::ClipboardRequest),
    Settled(console_protocol::client::ClipboardSettled),
}

/// The clipboard messages that arrive on `events` until none has for `quiet`, or until `count`
/// did.
fn clipboard_messages(
    events: &EventReceiver,
    count: usize,
    quiet: Duration,
) -> anyhow::Result<Vec<Clip>> {
    let mut found = Vec::new();
    while found.len() < count {
        match events.recv_timeout(quiet) {
            Ok(ClientEvent::Stream(body)) => match StreamMessage::decode(*body)? {
                StreamMessage::Clipboard(request) => found.push(Clip::Request(request)),
                StreamMessage::ClipboardSettled(settled) => found.push(Clip::Settled(settled)),
                _ => {}
            },
            Ok(ClientEvent::Disconnected(reason)) => bail!("disconnected: {reason:?}"),
            Err(_) => break,
        }
    }
    Ok(found)
}

/// `line` and Enter, pasted into `run`.
fn type_line(client: &Client, run: RunId, line: &str) -> anyhow::Result<()> {
    let paste =
        console_domain::input::PastePart { text: format!("{line}\n"), first: true, last: true };
    client.input(run, &InputEvent::Paste(paste))?;
    Ok(())
}
/// [`type_line`] once the daemon takes input for `run` again: after a daemon restart, input is
/// refused until the run's session host has reconnected.
fn type_line_when_connected(client: &Client, run: RunId, line: &str) -> anyhow::Result<()> {
    let deadline = Instant::now() + STEP;
    loop {
        match type_line(client, run, line) {
            Ok(()) => return Ok(()),
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => return Err(error.context("the host did not reconnect")),
        }
    }
}

/// Spec §12.2, client.md "Clipboard", host.md "Clipboard (1.2)", through the real daemon and a
/// real session host: a program's first OSC 52 write is asked about (the 2.2 client showing
/// the surface gets it with `ask`); later writes wait, the newest replacing; the first answer
/// allows: the answering client gets the allowed write, the settlement, the newest held write,
/// and the next one. After a daemon restart (through the supervisor's resume verdict) the next
/// write asks again. A restarted kernel is a new kernel session and asks again; a deny settles
/// it and nothing more comes.
fn clipboard() -> anyhow::Result<()> {
    use console_domain::clipboard::ClipboardVerdict;
    with_notebook("clip", raw_kernel(&["clipboard"])?, |harness, seeded| {
        let client = harness.restart()?;
        let events = client.events();
        ensure!(client.subscribe_document(seeded.document, None)?.snapshot);
        let Some((kernel, run)) = running_kernel(harness, &client, seeded, "clip")? else {
            return harness.stop();
        };
        let text = |clip: &Clip| match clip {
            Clip::Request(request) => (request.ask, request.write.text.clone()),
            Clip::Settled(settled) => (false, format!("settled {:?}", settled.verdict)),
        };
        type_line(&client, run, "w one")?;
        let asked = clipboard_messages(&events, 1, STEP)?;
        ensure!(asked.iter().map(text).eq([(true, "one".to_owned())]), "{asked:?}");
        let Clip::Request(request) = &asked[0] else { bail!("a request") };
        ensure!(request.kernel_session == kernel && request.surface == seeded.surface);
        ensure!(request.write.run == Some(run) && request.write.clipboard, "{request:?}");
        type_line(&client, run, "w two")?;
        type_line(&client, run, "w three")?;
        let held = clipboard_messages(&events, 1, Duration::from_secs(2))?;
        ensure!(held.is_empty(), "nothing until the answer: {held:?}");

        ensure!(client.decide_clipboard(kernel, true)? == ClipboardVerdict::Allow);
        // The writer gets the write it allowed, the settlement, then the newest write the
        // host held while the question was open.
        let after = clipboard_messages(&events, 3, STEP)?;
        let expected = [
            (false, "one".to_owned()),
            (false, "settled Allow".to_owned()),
            (false, "three".to_owned()),
        ];
        ensure!(after.iter().map(text).eq(expected), "{after:?}");
        type_line(&client, run, "w four")?;
        let four = clipboard_messages(&events, 1, STEP)?;
        ensure!(four.iter().map(text).eq([(false, "four".to_owned())]), "{four:?}");

        // A daemon restart: the new daemon holds no verdict; through its resume the host
        // forgets the allow, and the next write asks again.
        drop((events, client));
        harness.kill_daemon()?;
        let client = harness.restart()?;
        let events = client.events();
        ensure!(client.subscribe_document(seeded.document, None)?.snapshot);
        type_line_when_connected(&client, run, "w seven")?;
        let asked = clipboard_messages(&events, 1, STEP)?;
        ensure!(asked.iter().map(text).eq([(true, "seven".to_owned())]), "{asked:?}");
        ensure!(client.decide_clipboard(kernel, false)? == ClipboardVerdict::Deny);
        // The asked client hears the settlement too, as after the allow.
        let denied = clipboard_messages(&events, 1, STEP)?;
        ensure!(denied.iter().map(text).eq([(false, "settled Deny".to_owned())]), "{denied:?}");
        end_kernel(&client, kernel)?;
        ensure!(client.decide_clipboard(kernel, true).is_err(), "an ended kernel session");

        let Some((next, run)) = running_kernel(harness, &client, seeded, "clip")? else {
            return harness.stop();
        };
        type_line(&client, run, "w five")?;
        let asked = clipboard_messages(&events, 1, STEP)?;
        ensure!(asked.iter().map(text).eq([(true, "five".to_owned())]), "asks again: {asked:?}");
        ensure!(client.decide_clipboard(next, false)? == ClipboardVerdict::Deny);
        let denied = clipboard_messages(&events, 1, STEP)?;
        ensure!(denied.iter().map(text).eq([(false, "settled Deny".to_owned())]), "{denied:?}");
        type_line(&client, run, "w six")?;
        let none = clipboard_messages(&events, 1, Duration::from_secs(2))?;
        ensure!(none.is_empty(), "denied: {none:?}");
        end_kernel(&client, next)?;
        drop((events, client));
        harness.stop()
    })
}

/// Spec §6.5: a client that does not read is neither disconnected nor a reason for the daemon to
/// hold more: it gets the latest state when it reads again.
fn slow_client() -> anyhow::Result<()> {
    const LINES: u64 = 100_000;
    let launch = raw_kernel(&["print", &LINES.to_string(), "0"])?;
    with_notebook("slow", launch, |harness, seeded| {
        let client = harness.restart()?;
        let before = harness.stats().and_then(|s| s.working_set);
        // A client that sends its requests and reads nothing for the whole flood.
        let mut slow = RawClient::connect_unread(harness.channel())?;
        slow.send_hello(console_protocol::client::CLIENT_SUPPORTED)?;
        slow.send(Request::SubscribeDocument(pb::SubscribeDocument {
            document: seeded.document.to_wire(),
            resume_after: None,
        }))?;
        let Some((kernel, run)) = running_kernel(harness, &client, seeded, "slow")? else {
            return harness.stop();
        };
        slow.send(Request::SubscribeScreen(pb::SubscribeScreen { run: run.to_wire() }))?;
        let mut peak = before.unwrap_or(0);
        let ended = {
            let deadline = Instant::now() + LONG;
            loop {
                if let Some(now) = harness.stats().and_then(|s| s.working_set) {
                    peak = peak.max(now);
                }
                let info = kernel_sessions(&client)?.into_iter().find(|i| i.id == kernel);
                if info.as_ref().is_some_and(|i| i.state.is_final()) {
                    break info;
                }
                ensure!(Instant::now() < deadline, "the flood did not end within {LONG:?}");
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        ensure!(ended.is_some());
        // Bounded: far below what the flood would hold if it were queued for the client.
        if let Some(before) = before {
            let grown = peak.saturating_sub(before);
            ensure!(grown < 128 << 20, "the daemon grew by {grown} bytes during the flood");
        }
        ensure!(
            !harness.log().contains(consoled::log_message::SLOW_CLIENT),
            "the slow client was not disconnected"
        );
        // It reads now and gets a consistent stream: snapshot, deltas, the end of the screen.
        slow.start_reading()?;
        let mut pages = SnapshotAssembler::new();
        let mut document: Option<Document> = None;
        let mut finished = false;
        let deadline = Instant::now() + LONG;
        while !(finished
            && document.as_ref().and_then(|d| d.run(run)).is_some_and(|r| r.is_finished()))
        {
            ensure!(Instant::now() < deadline, "the slow client did not catch up");
            let frame = match slow.recv(STEP) {
                console_integration_tests::raw::Received::Frame(frame) => frame,
                other => bail!("the slow client got {other:?}"),
            };
            let Some(body) = frame.body else { continue };
            if frame.request_id != 0 {
                continue;
            }
            match StreamMessage::decode(body)? {
                StreamMessage::SnapshotPage(page) => {
                    if let Some(snapshot) = pages.push(page)? {
                        document = Some(Document::from_snapshot(snapshot)?);
                    }
                }
                StreamMessage::Delta(delta) => {
                    document.as_mut().context("a delta before the snapshot")?.apply(&delta)?;
                }
                StreamMessage::Unsubscribed(notice) => match notice.subscription {
                    Subscription::Screen(ended) if ended == run => finished = true,
                    // It fell behind what the document keeps: it subscribes again.
                    Subscription::Document(_) if notice.reason == UnsubscribedReason::Overrun => {
                        slow.send(Request::SubscribeDocument(pb::SubscribeDocument {
                            document: seeded.document.to_wire(),
                            resume_after: None,
                        }))?;
                        pages = SnapshotAssembler::new();
                        document = None;
                    }
                    other => bail!("unexpected unsubscribed {other:?}"),
                },
                StreamMessage::Screen(_)
                | StreamMessage::KernelSession(_)
                | StreamMessage::KernelSessionRemoved(_)
                | StreamMessage::Workbench(_)
                | StreamMessage::Clipboard(_)
                | StreamMessage::ClipboardSettled(_) => {}
            }
        }
        drop(slow);
        drop(client);
        harness.stop()?;
        let stored = stored_document(harness, seeded.document)?;
        ensure!(document.as_ref() == Some(&stored), "the slow client caught up with the document");
        Ok(())
    })
}

/// Spec §7.4 kind 1 "On reconnect the client sends its last sequence number and receives the
/// deltas since then"; §7.2: another daemon instance voids it.
fn resume() -> anyhow::Result<()> {
    with_notebook("resume", raw_kernel(&["wait"])?, |harness, seeded| {
        let mut first = Follower::new(harness.restart()?);
        first.subscribe(seeded.document, false)?;
        let Some((kernel, run)) = running_kernel(harness, &first.client, seeded, "resume")? else {
            return harness.stop();
        };
        first
            .until("the run is running", STEP, |f| f.run_status(run) == Some(RunStatus::Running))?;
        let instance = first.client.daemon().instance;
        let replica = first.document.take();
        drop(first);

        // While no client is subscribed, the kernel ends.
        let other = harness.client(ClientKind::Cli)?;
        end_kernel(&other, kernel)?;

        let mut again = Follower::new(harness.client(ClientKind::Cli)?);
        ensure!(again.client.daemon().instance == instance);
        again.document = replica;
        let resumed = again.subscribe(seeded.document, true)?;
        ensure!(!resumed.snapshot, "the deltas since were kept: {resumed:?}");
        again.until("the run's end", STEP, |f| {
            f.run_status(run).is_some_and(RunStatus::is_finished)
        })?;
        again.settle(Duration::from_millis(300))?;
        let mut fresh = Follower::new(harness.client(ClientKind::Cli)?);
        ensure!(fresh.subscribe(seeded.document, false)?.snapshot);
        fresh.until("the snapshot", STEP, |f| f.document.is_some())?;
        ensure!(again.document == fresh.document, "the resumed replica is the daemon's document");
        let replica = again.document.take();
        drop((again, fresh, other));

        // A new daemon instance: a client starts over with a snapshot.
        harness.stop()?;
        let mut next = Follower::new(harness.restart()?);
        ensure!(next.client.daemon().instance != instance, "another daemon instance");
        ensure!(next.subscribe(seeded.document, false)?.snapshot);
        next.until("the snapshot", STEP, |f| f.document.is_some())?;
        ensure!(next.document == replica, "nothing was lost across the restart");
        drop(next);
        harness.stop()
    })
}

/// Spec §7.4 kind 2: output lines are fetched by range, in pages that fit a frame.
fn fetch_100k() -> anyhow::Result<()> {
    const LINES: u64 = 100_000;
    let launch = raw_kernel(&["print", &LINES.to_string(), "0"])?;
    with_notebook("fetch", launch, |harness, seeded| {
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        let deadline = Instant::now() + LONG;
        let ended = loop {
            let info = kernel_sessions(&client)?.into_iter().find(|i| i.id == info.id);
            if let Some(info) = info.filter(|i| i.state.is_final()) {
                break info;
            }
            ensure!(Instant::now() < deadline, "the kernel did not end within {LONG:?}");
            std::thread::sleep(Duration::from_millis(100));
        };
        if host_refused(harness, &ended, "fetch")? {
            return harness.stop();
        }
        let mut follower = Follower::new(client);
        follower.subscribe(seeded.document, false)?;
        follower.until("the snapshot", STEP, |f| f.document.is_some())?;
        let document = follower.document.clone().context("a replica")?;
        let run = document.runs().next().context("the run")?.clone();
        ensure!(run.output.lines >= LINES, "{:?}", run.output);
        let mut texts = Vec::new();
        let mut next = 0;
        let mut pages = 0;
        while next < run.output.lines {
            let page = follower.client.fetch_output(OutputSource::Run(run.id), next, 0)?;
            ensure!(page.first_line == next && !page.lines.is_empty(), "page at {next}");
            next += page.lines.len() as u64;
            texts.extend(page.lines.iter().map(|line| line.text.text().trim_end().to_owned()));
            pages += 1;
        }
        ensure!(pages > 1, "{pages} pages");
        let printed: Vec<String> = texts.into_iter().filter(|line| !line.is_empty()).collect();
        let expected: Vec<String> = (0..LINES).map(|n| format!("line {n}")).collect();
        ensure!(printed.len() == expected.len(), "{} lines", printed.len());
        ensure!(printed == expected, "the lines in order");
        // Many full-frame fetches at once: the connection holds requests back while their
        // replies are being built, instead of disconnecting a client that reads them all.
        let client = &follower.client;
        let pages: Vec<anyhow::Result<usize>> = std::thread::scope(|scope| {
            let fetches: Vec<_> = (0..16u64)
                .map(|n| {
                    scope.spawn(move || {
                        let page = client.fetch_output(OutputSource::Run(run.id), n * 1_000, 0)?;
                        Ok(page.lines.len())
                    })
                })
                .collect();
            fetches.into_iter().map(|f| f.join().expect("a fetch thread")).collect()
        });
        for page in pages {
            ensure!(page? > 0, "every pipelined fetch is answered");
        }
        drop(follower);
        harness.stop()
    })
}

/// Spec §4.6: input from several clients is serialized per kernel session with one monotonic
/// sequence number, and reaches the program in that order.
fn input_from_two_clients() -> anyhow::Result<()> {
    with_notebook("input", raw_kernel(&["echo"])?, |harness, seeded| {
        let a = harness.restart()?;
        let b = harness.client(ClientKind::Cli)?;
        let Some((kernel, run)) = running_kernel(harness, &a, seeded, "input")? else {
            return harness.stop();
        };
        let mut follower = Follower::new(harness.client(ClientKind::Cli)?);
        follower.client.subscribe_screen(run)?;
        follower.until("the kernel reads", STEP, |f| f.screen_text(run).contains("ready"))?;
        let mut seqs = Vec::new();
        let mut words = Vec::new();
        for n in 0..10 {
            let (client, word) =
                if n % 2 == 0 { (&a, format!("a{n}")) } else { (&b, format!("b{n}")) };
            seqs.push(client.input(run, &InputEvent::Text(word.clone()))?);
            seqs.push(client.paste(run, "\r").map(|()| 0)?);
            words.push(word);
        }
        let numbered: Vec<u64> = seqs.iter().copied().filter(|seq| *seq != 0).collect();
        ensure!(numbered.windows(2).all(|w| w[0] < w[1]), "one increasing order: {numbered:?}");
        follower.until("every line echoed", STEP, |f| {
            f.screen_text(run).contains(&format!("echo: {}", words[9]))
        })?;
        a.paste(run, "quit\r")?;
        let ended = wait_kernel(&a, kernel, "ended", KernelState::is_final)?;
        ensure!(matches!(ended.state, KernelState::Ended(_)), "{:?}", ended.state);
        drop((a, b, follower));
        harness.stop()?;
        let lines =
            console_integration_tests::notebook::stored_lines(harness, OutputSource::Run(run))?;
        let echoed: Vec<String> = lines
            .iter()
            // The terminal echoes typed text too, which may share a row with the program's line.
            .filter_map(|line| line.find("echo: ").map(|at| line[at + 6..].trim_end().to_owned()))
            .collect();
        ensure!(echoed == words, "the program got the input in its order: {echoed:?}");
        Ok(())
    })
}

/// Whether `client` may send input to `run` now, or another client's paste holds it (`BUSY`).
fn input_admitted(client: &Client, run: RunId) -> anyhow::Result<bool> {
    match client.input(run, &InputEvent::Focus(true)) {
        Ok(_) => Ok(true),
        Err(error) if error.code() == Some(console_protocol::common::ErrorCode::Busy) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// client.md "Paste": one paste is open per kernel session; while it is open other input is
/// `BUSY`; the daemon ends it when the pasting client disconnects, or after 5 s without a part.
fn paste_rule() -> anyhow::Result<()> {
    use console_domain::input::PastePart;
    with_notebook("paste", raw_kernel(&["echo"])?, |harness, seeded| {
        let other = harness.restart()?;
        let Some((kernel, run)) = running_kernel(harness, &other, seeded, "paste")? else {
            return harness.stop();
        };
        let open = |client: &Client| -> anyhow::Result<()> {
            let part = PastePart { text: "pasted".into(), first: true, last: false };
            client.input(run, &InputEvent::Paste(part))?;
            Ok(())
        };
        // The pasting client leaves: the paste ends at once.
        let paster = harness.client(ClientKind::Cli)?;
        open(&paster)?;
        ensure!(!input_admitted(&other, run)?, "input waits while a paste is open");
        drop(paster);
        ensure!(
            wait_until(STEP, || input_admitted(&other, run).unwrap_or(false)),
            "the paste of a client that left was ended"
        );
        // A paste that sees no part for 5 s ends too.
        let paster = harness.client(ClientKind::Cli)?;
        let started = Instant::now();
        open(&paster)?;
        ensure!(!input_admitted(&other, run)?);
        ensure!(
            wait_until(STEP, || input_admitted(&other, run).unwrap_or(false)),
            "the paste timed out"
        );
        ensure!(started.elapsed() >= Duration::from_secs(4), "{:?}", started.elapsed());
        end_kernel(&other, kernel)?;
        drop((other, paster));
        harness.stop()
    })
}

/// Waits until kernel session `kernel` has `size`.
fn wait_size(client: &Client, kernel: KernelSessionId, size: TerminalSize) -> anyhow::Result<()> {
    let mut last = None;
    let reached = wait_until(STEP, || {
        last = kernel_sessions(client)
            .ok()
            .and_then(|all| all.into_iter().find(|info| info.id == kernel).map(|info| info.size));
        last == Some(size)
    });
    ensure!(reached, "the size is {last:?}, not {size:?}");
    Ok(())
}

fn size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols, rows).expect("a valid size")
}

/// Spec §7.6: the size authority is the most recently focused client that sent keyboard input;
/// resizes are debounced and clamped to the minimum pane size.
fn size_authority() -> anyhow::Result<()> {
    with_notebook("size", raw_kernel(&["wait"])?, |harness, seeded| {
        let a = harness.restart()?;
        let b = harness.client(ClientKind::Cli)?;
        let Some((kernel, run)) = running_kernel(harness, &a, seeded, "size")? else {
            return harness.stop();
        };
        ensure!(a.resize(kernel, size(100, 30), true)? == size(100, 30));
        wait_size(&a, kernel, size(100, 30))?;
        // Another client's size waits until it is the authority.
        ensure!(b.resize(kernel, size(60, 20), false)? == size(100, 30));
        std::thread::sleep(Duration::from_millis(300));
        wait_size(&a, kernel, size(100, 30))?;
        b.input(run, &InputEvent::Text("x".into()))?;
        wait_size(&a, kernel, size(60, 20))?;
        // Claimed with focus, clamped to 20 × 4 by the daemon.
        let tiny = Request::Resize(pb::Resize {
            kernel_session: kernel.to_wire(),
            size: Some(common_pb::TerminalSize { cols: 5, rows: 1 }),
            claim_authority: true,
        });
        let Answer::Size(clamped) = call(&a, tiny)? else { bail!("expected a size") };
        ensure!(TerminalSize::try_from(clamped)? == size(20, 4));
        wait_size(&a, kernel, size(20, 4))?;
        end_kernel(&a, kernel)?;
        drop((a, b));
        harness.stop()
    })
}

/// Seeds history entries for the seeded surface, oldest first, before the daemon starts.
fn seed_history(
    harness: &DaemonHarness,
    seeded: &Seeded,
    entries: &[(&str, Option<EnvPath>)],
) -> anyhow::Result<Vec<RunId>> {
    let mut store = Store::open(&store_root(harness))?;
    let mut txn = store.begin()?;
    let mut runs = Vec::new();
    for (n, (text, cwd)) in entries.iter().enumerate() {
        let run = RunId::new();
        txn.add_history(&NewHistoryEntry {
            run,
            surface: seeded.surface,
            workspace: Some(seeded.workspace),
            text: (*text).to_owned(),
            cwd: cwd.clone(),
            submitted_at: Timestamp(1_000 + n as u64),
        })?;
        runs.push(run);
    }
    txn.commit()?;
    Ok(runs)
}

/// Spec §4.8: completion answers within its deadline; a kernel that cannot complete (here a
/// Raw-level one) leaves Console's own history and path completions.
fn completion() -> anyhow::Result<()> {
    let (_temp, dir) = private_temp_dir()?;
    std::fs::write(dir.join("alpha.txt"), "")?;
    std::fs::create_dir(dir.join("alps"))?;
    let mut launch = raw_kernel(&["wait"])?;
    launch.cwd = Some(EnvPath::Host(dir.clone()));
    with_notebook("complete", launch, |harness, seeded| {
        seed_history(harness, seeded, &[("git status", None), ("ls", None), ("git stash", None)])?;
        let client = harness.restart()?;
        let Some((kernel, _run)) = running_kernel(harness, &client, seeded, "complete")? else {
            return harness.stop();
        };
        let deadline = 150;
        let request =
            |before: &str| CompletionRequest { before: before.into(), after: String::new() };
        let started = Instant::now();
        let completions = client.complete(seeded.surface, &request("git st"), deadline)?;
        let took = started.elapsed();
        ensure!(took < Duration::from_millis(u64::from(deadline) + 1_000), "{took:?}");
        ensure!(completions.kernel == KernelCompletion::Unavailable, "{completions:?}");
        let history: Vec<&str> = completions
            .items
            .iter()
            .filter(|item| item.source == CompletionSource::History)
            .map(|item| item.text.as_str())
            .collect();
        ensure!(history == ["git stash", "git status"], "newest first: {history:?}");

        let paths = client.complete(seeded.surface, &request("cat al"), deadline)?;
        let mut found: Vec<(String, Option<CompletionKind>)> = paths
            .items
            .iter()
            .filter(|item| item.source == CompletionSource::Path)
            .map(|item| (item.text.clone(), item.kind))
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let separator = std::path::MAIN_SEPARATOR;
        let expected = vec![
            ("alpha.txt".to_owned(), Some(CompletionKind::File)),
            (format!("alps{separator}"), Some(CompletionKind::Directory)),
        ];
        ensure!(found == expected, "{found:?}");
        end_kernel(&client, kernel)?;
        drop(client);
        harness.stop()
    })
}

/// The shell with a Full-level kernel this scenario uses here: Windows PowerShell 5.1 on
/// Windows, bash elsewhere; `None` when it is not installed.
fn full_shell() -> Option<std::path::PathBuf> {
    if std::env::consts::OS == "windows" {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Some(std::path::Path::new(&root).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe"))
            .filter(|path| path.is_file())
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join("bash"))
            .find(|candidate| candidate.is_file())
    }
}

/// A hermetic Full-level launch of `program`: its home (and on Windows its profile and
/// application data) a directory of the test, with an empty startup file; it starts in `work`.
fn full_launch(
    program: &std::path::Path,
    home: &std::path::Path,
    work: &std::path::Path,
) -> LaunchSpec {
    let text = home.display().to_string();
    let mut overrides: Vec<(String, String)> = vec![
        ("HOME".into(), text.clone()),
        ("HISTFILE".into(), format!("{text}/.ck_history")),
        ("XDG_CONFIG_HOME".into(), format!("{text}/.config")),
        ("XDG_DATA_HOME".into(), format!("{text}/.local/share")),
        ("XDG_CACHE_HOME".into(), format!("{text}/.cache")),
        ("XDG_STATE_HOME".into(), format!("{text}/.local/state")),
        ("POWERSHELL_TELEMETRY_OPTOUT".into(), "1".into()),
    ];
    if std::env::consts::OS == "windows" {
        overrides.push(("USERPROFILE".into(), text.clone()));
        overrides.push(("APPDATA".into(), format!("{text}\\AppData\\Roaming")));
        overrides.push(("LOCALAPPDATA".into(), format!("{text}\\AppData\\Local")));
    }
    LaunchSpec {
        env: console_domain::env::ExecEnv::Host,
        program: program.display().to_string(),
        args: Vec::new(),
        cwd: Some(EnvPath::Host(work.to_path_buf())),
        env_overrides: overrides,
        level: console_domain::kernel::KernelLevel::Full,
    }
}

/// Spec §4.8, §3.3: an idle Full-level kernel completes, and Console's earlier commands follow
/// its items; a busy one is not asked (Console's own completions answer); a kernel answer later
/// than the deadline is dropped, and the kernel completes again afterwards.
fn full_completion() -> anyhow::Result<()> {
    let Some(program) = full_shell() else {
        println!("SKIP: no shell with a Full-level kernel is installed");
        return Ok(());
    };
    let windows = std::env::consts::OS == "windows";
    let (_temp, dir) = private_temp_dir()?;
    let (home, work) = (dir.join("home"), dir.join("work"));
    for sub in ["AppData\\Roaming", "AppData\\Local", "Documents\\WindowsPowerShell"] {
        std::fs::create_dir_all(if windows { home.join(sub) } else { home.clone() })?;
    }
    std::fs::create_dir_all(&work)?;
    std::fs::write(work.join("alpha.txt"), "")?;
    let startup = if windows {
        home.join("Documents\\WindowsPowerShell\\Microsoft.PowerShell_profile.ps1")
    } else {
        home.join(".bashrc")
    };
    std::fs::write(startup, "")?;
    let launch = full_launch(&program, &home, &work);
    with_notebook("fullcmp", launch, |harness, seeded| {
        // A command the shell completes for certain, and an earlier one that continues it.
        let (typed, earlier) = if windows {
            ("Get-Chil", "Get-ChildItem from-history")
        } else {
            ("ech", "echo from-history")
        };
        seed_history(harness, seeded, &[(earlier, None)])?;
        let client = harness.restart()?;
        let info = start_kernel(&client, seeded.surface)?;
        // A Full-level kernel says hello once its integration is loaded: give it time.
        let deadline = Instant::now() + LONG;
        let idle = loop {
            let info = kernel_sessions(&client)?.into_iter().find(|i| i.id == info.id);
            if let Some(info) = info.filter(|i| i.state == KernelState::Idle || i.state.is_final())
            {
                break info;
            }
            ensure!(Instant::now() < deadline, "the kernel was not idle within {LONG:?}");
            std::thread::sleep(Duration::from_millis(100));
        };
        if host_refused(harness, &idle, "fullcmp")? {
            return harness.stop();
        }
        ensure!(idle.state == KernelState::Idle, "{:?}", idle.state);
        ensure!(idle.level == console_domain::kernel::KernelLevel::Full, "{:?}", idle.level);
        let request =
            |before: &str| CompletionRequest { before: before.into(), after: String::new() };
        // Idle: the kernel answers (a first completion may warm the shell up; ask again until
        // it answers in time), and the earlier command follows its items.
        let mut answered = None;
        let until = Instant::now() + LONG;
        while answered.is_none() && Instant::now() < until {
            let completions = client.complete(seeded.surface, &request(typed), 1_000)?;
            if completions.kernel == KernelCompletion::Answered {
                answered = Some(completions);
            } else {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        let answered = answered.context("the idle kernel never answered in time")?;
        let sources: Vec<CompletionSource> = answered.items.iter().map(|i| i.source).collect();
        let first_history = sources.iter().position(|s| *s == CompletionSource::History);
        ensure!(sources.first() == Some(&CompletionSource::Kernel), "{answered:?}");
        ensure!(
            first_history
                .is_some_and(|at| sources[at..].iter().all(|s| *s != CompletionSource::Kernel)),
            "history after the kernel's items: {answered:?}"
        );
        ensure!(answered.items.iter().any(|i| i.text == earlier), "{answered:?}");

        // Late: a deadline the kernel cannot meet; the reply comes at once without its items,
        // and the kernel completes again afterwards.
        let started = Instant::now();
        let late = client.complete(seeded.surface, &request(typed), 1)?;
        ensure!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        ensure!(late.items.iter().all(|i| i.source != CompletionSource::Kernel), "{late:?}");
        ensure!(
            wait_until(LONG, || client
                .complete(seeded.surface, &request(typed), 1_000)
                .is_ok_and(|c| c.kernel == KernelCompletion::Answered)),
            "the kernel did not complete again after a late answer"
        );

        // Busy: a run in progress; the kernel is not asked.
        let sleep = if windows { "Start-Sleep -Seconds 10" } else { "sleep 10" };
        client.submit_command(seeded.document, sleep)?;
        wait_kernel(&client, info.id, "busy", |state| matches!(state, KernelState::Busy(_)))?;
        // The protocol caps a deadline at one second, which a builder with a cold volume can
        // miss for the first path scan (the reply is then `truncated` and empty). The scan is
        // asked again while the run goes on; the kernel must be reported busy every time.
        let run_goes_on = Instant::now() + Duration::from_secs(6);
        let busy = loop {
            let busy = client.complete(seeded.surface, &request("cat al"), 1_000)?;
            ensure!(busy.kernel == KernelCompletion::Busy, "{busy:?}");
            if busy.items.iter().any(|i| i.text == "alpha.txt") || Instant::now() >= run_goes_on {
                break busy;
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        ensure!(busy.items.iter().any(|i| i.text == "alpha.txt"), "path items: {busy:?}");
        wait_kernel(&client, info.id, "idle", |state| state == KernelState::Idle)?;
        end_kernel(&client, info.id)?;
        drop(client);
        harness.stop()
    })
}

/// Spec §3.3: the history is filtered by directory and paged, newest first.
fn history() -> anyhow::Result<()> {
    with_notebook("history", raw_kernel(&["wait"])?, |harness, seeded| {
        // Absolute paths of this platform; nothing is read there.
        let here = EnvPath::Host(std::env::temp_dir().join("work"));
        let there = EnvPath::Host(std::env::temp_dir().join("other"));
        let runs = seed_history(
            harness,
            seeded,
            &[
                ("make", Some(here.clone())),
                ("ls", Some(there.clone())),
                ("make test", Some(here.clone())),
                ("make install", Some(here.clone())),
            ],
        )?;
        let client = harness.restart()?;
        let query = HistoryQuery { workspace: None, directory: Some(here.clone()), text: None };
        let first = client.query_history(&query, None, 2)?;
        let texts: Vec<&str> = first.entries.iter().map(|e| e.text.as_str()).collect();
        ensure!(texts == ["make install", "make test"], "{texts:?}");
        ensure!(first.more);
        let second = client.query_history(&query, first.entries.last().map(|e| e.run), 2)?;
        let texts: Vec<&str> = second.entries.iter().map(|e| e.text.as_str()).collect();
        ensure!(texts == ["make"] && !second.more, "{texts:?}");
        ensure!(second.entries[0].run == runs[0]);
        let filtered = HistoryQuery {
            workspace: Some(seeded.workspace),
            directory: None,
            text: Some(TextFilter {
                text: "TEST".into(),
                mode: TextMatch::Substring,
                ignore_case: true,
            }),
        };
        let found = client.query_history(&filtered, None, 0)?;
        ensure!(found.entries.len() == 1 && found.entries[0].text == "make test");
        let none = HistoryQuery {
            workspace: None,
            directory: Some(there),
            text: Some(TextFilter {
                text: "make".into(),
                mode: TextMatch::Prefix,
                ignore_case: false,
            }),
        };
        ensure!(client.query_history(&none, None, 0)?.entries.is_empty());
        drop(client);
        harness.stop()
    })
}
