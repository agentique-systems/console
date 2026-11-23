//! The typed notebook requests and stream messages against [`NotebookDaemon`], over the real
//! endpoint (spec §7.4, §4.6, §4.8, §7.6).

use console_domain::clipboard::{ClipboardRequest, ClipboardVerdict, ClipboardWrite};
use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionRequest, CompletionSource, Completions,
    KernelCompletion,
};
use console_domain::document::{Delta, Document, NewCell};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::{HistoryEntry, HistoryQuery, TextFilter, TextMatch};
use console_domain::ids::{CellId, KernelSessionId, RunId, SurfaceId, WorkspaceId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{
    KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSource, StyledText};
use console_domain::run::RunStatus;
use console_domain::screen::{Cursor, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::search::{SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope};
use console_domain::time::Timestamp;
use console_protocol::client::{ClipboardSettled, KernelSessionChange, SnapshotAssembler};
use console_protocol::common::ErrorCode;

use crate::fake::{NotebookDaemon, STEP};
use crate::{
    ClientError, ClientEvent, EventReceiver, StreamMessage, Subscription, Unsubscribed,
    UnsubscribedReason,
};

/// The next stream message, decoded.
fn next(events: &EventReceiver) -> StreamMessage {
    match events.recv_timeout(STEP).expect("a stream message") {
        ClientEvent::Stream(body) => StreamMessage::decode(*body).expect("it decodes"),
        other => panic!("expected a stream message, got {other:?}"),
    }
}

/// A replica of the daemon's document, built from what arrives (spec §7.4 kind 1).
fn receive_snapshot(events: &EventReceiver) -> Document {
    let mut assembler = SnapshotAssembler::new();
    loop {
        let StreamMessage::SnapshotPage(page) = next(events) else { panic!("a snapshot page") };
        if let Some(snapshot) = assembler.push(page).expect("pages in order") {
            return Document::from_snapshot(snapshot).expect("a valid snapshot");
        }
    }
}

fn receive_delta(events: &EventReceiver, replica: &mut Document) -> Delta {
    let StreamMessage::Delta(delta) = next(events) else { panic!("a delta") };
    replica.apply(&delta).expect("the delta applies");
    delta
}

fn line(text: &str) -> LogicalLine {
    LogicalLine::segment(StyledText::plain(text).unwrap(), 10, false)
}

fn screen(run: RunId, reset: bool, rows: &[(u16, &str)]) -> ScreenUpdate {
    ScreenUpdate {
        run,
        reset,
        size: TerminalSize::new(80, 24).unwrap(),
        alternate: false,
        cursor: Cursor::default(),
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: rows
            .iter()
            .map(|(i, t)| (*i, ScreenRow { text: StyledText::plain(*t).unwrap(), wrapped: false }))
            .collect(),
        more: false,
    }
}

fn cwd() -> EnvPath {
    // An absolute path of this platform; nothing is read there.
    EnvPath::Host(std::env::temp_dir().join("src"))
}

/// Submits a command and starts its run; returns the run.
fn running_command(
    daemon: &NotebookDaemon,
    client: &crate::Client,
    events: &EventReceiver,
    replica: &mut Document,
) -> RunId {
    let document = replica.id();
    let run = client.submit_command(document, "python").expect("submitted");
    assert_eq!(run.status, RunStatus::Queued);
    assert_eq!(run.submitted_text, "python");
    receive_delta(events, replica);
    daemon.change(|d| d.start_run(run.id, 1, Timestamp(1), Some(cwd()), true, 0)).unwrap();
    receive_delta(events, replica);
    run.id
}

#[test]
fn a_notebook_is_followed_through_its_document_output_and_screen() {
    let daemon = NotebookDaemon::start("nb");
    let client = daemon.connect().unwrap();
    let events = client.events();
    let document = daemon.document().id();

    let subscribed = client.subscribe_document(document, None).unwrap();
    assert!(subscribed.snapshot);
    let mut replica = receive_snapshot(&events);
    let run = running_command(&daemon, &client, &events, &mut replica);

    // Output lines: the size grows by delta, the lines are fetched (spec §7.4 kind 2).
    let lines: Vec<LogicalLine> = (0..5).map(|i| line(&format!("line {i}"))).collect();
    daemon.append_output(OutputSource::Run(run), lines.clone()).unwrap();
    receive_delta(&events, &mut replica);
    assert_eq!(replica.run(run).map(|r| r.output.lines), Some(5));
    let fetched = client.fetch_output(OutputSource::Run(run), 2, 2).unwrap();
    assert_eq!(fetched.first_line, 2);
    assert_eq!(fetched.lines, lines[2..4]);
    assert_eq!(fetched.size.lines, 5);
    let all = client.fetch_output(OutputSource::Run(run), 0, 0).unwrap();
    assert_eq!(all.lines, lines);

    // The live screen: a reset on subscribing, then changes, then the end (spec §7.4 kind 3).
    let unknown = client.subscribe_screen(RunId::new());
    assert_eq!(unknown.as_ref().map_err(ClientError::code), Err(Some(ErrorCode::NotFound)));
    daemon.screen(&screen(run, true, &[(0, ">>> ")])).unwrap();
    client.subscribe_screen(run).unwrap();
    let StreamMessage::Screen(first) = next(&events) else { panic!("a screen") };
    assert!(first.reset);
    assert_eq!(first.rows[0].1.text.text(), ">>> ");
    daemon.screen(&screen(run, false, &[(1, "hello")])).unwrap();
    let StreamMessage::Screen(change) = next(&events) else { panic!("a screen") };
    assert_eq!((change.reset, change.rows.len()), (false, 1));
    daemon.end_screen(run);
    let ended = Unsubscribed {
        subscription: Subscription::Screen(run),
        reason: UnsubscribedReason::Finished,
    };
    assert_eq!(next(&events), StreamMessage::Unsubscribed(ended));

    assert_eq!(replica, daemon.document(), "the replica is the daemon's document");
}

#[test]
fn input_paste_and_resize_reach_the_daemon_in_order() {
    let daemon = NotebookDaemon::start("in");
    let client = daemon.connect().unwrap();
    let events = client.events();
    client.subscribe_document(daemon.document().id(), None).unwrap();
    let mut replica = receive_snapshot(&events);
    let run = running_command(&daemon, &client, &events, &mut replica);

    assert_eq!(client.input(run, &InputEvent::Text("print(1)".into())).unwrap(), 1);
    let pasted = "x".repeat(crate::PASTE_PART_BYTES + 10);
    client.paste(run, &pasted).unwrap();
    client.input(run, &InputEvent::Focus(false)).unwrap();
    let inputs: Vec<InputEvent> = daemon
        .inputs()
        .into_iter()
        .map(|(r, e)| {
            assert_eq!(r, run);
            e
        })
        .collect();
    assert_eq!(inputs.len(), 4);
    assert_eq!(inputs[0], InputEvent::Text("print(1)".into()));
    let InputEvent::Paste(PastePart { text, first: true, last: false }) = &inputs[1] else {
        panic!("{:?}", inputs[1])
    };
    let InputEvent::Paste(PastePart { text: rest, first: false, last: true }) = &inputs[2] else {
        panic!("{:?}", inputs[2])
    };
    assert_eq!(format!("{text}{rest}"), pasted);
    assert_eq!(inputs[3], InputEvent::Focus(false));

    // Refused here, before anything is sent: the daemon would refuse it too.
    let empty = client.input(run, &InputEvent::Text(String::new()));
    assert_eq!(empty.as_ref().map_err(ClientError::code), Err(Some(ErrorCode::Unsupported)));
    assert_eq!(daemon.inputs().len(), 4, "nothing was sent");
    client.paste(run, "").unwrap();
    assert_eq!(daemon.inputs().len(), 4, "an empty paste sends nothing");
    // Refused by the daemon: input for a run that is not running never reaches another.
    let idle = client.input(RunId::new(), &InputEvent::Focus(true));
    assert_eq!(idle.as_ref().map_err(ClientError::code), Err(Some(ErrorCode::Busy)));

    let size = TerminalSize::new(120, 40).unwrap();
    assert_eq!(client.resize(daemon.kernel_session(), size, true).unwrap(), size);
}

#[test]
fn a_paste_part_refused_as_busy_is_sent_again_so_the_paste_completes() {
    let daemon = NotebookDaemon::start("pb");
    let client = daemon.connect().unwrap();
    let events = client.events();
    client.subscribe_document(daemon.document().id(), None).unwrap();
    let mut replica = receive_snapshot(&events);
    let run = running_command(&daemon, &client, &events, &mut replica);

    // The second part is refused twice, then taken.
    daemon.busy_inputs(&[false, true, true]);
    let pasted = "y".repeat(crate::PASTE_PART_BYTES + 10);
    client.paste(run, &pasted).unwrap();
    let parts: Vec<(bool, bool)> = daemon
        .inputs()
        .into_iter()
        .map(|(_, event)| match event {
            InputEvent::Paste(part) => (part.first, part.last),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(parts, [(true, false), (false, true), (false, true), (false, true)]);

    // A refused first part opened nothing: it is not sent again.
    daemon.busy_inputs(&[true]);
    let refused = client.paste(run, "z");
    assert_eq!(refused.as_ref().map_err(ClientError::code), Err(Some(ErrorCode::Busy)));
    assert_eq!(daemon.inputs().len(), 5);

    // A part refused every time gives up, well within the daemon's paste timeout.
    daemon.busy_inputs(&[false, true, true, true, true, true, true, true, true, true]);
    let started = std::time::Instant::now();
    let given_up = client.paste(run, &pasted);
    assert_eq!(given_up.as_ref().map_err(ClientError::code), Err(Some(ErrorCode::Busy)));
    let tries = 1 + crate::PASTE_RETRY_PAUSES.len();
    assert_eq!(daemon.inputs().len(), 5 + 1 + tries);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn a_client_that_reconnects_resumes_after_its_last_delta() {
    let daemon = NotebookDaemon::start("re");
    let client = daemon.connect().unwrap();
    let events = client.events();
    let document = daemon.document().id();
    client.subscribe_document(document, None).unwrap();
    let mut replica = receive_snapshot(&events);
    client.submit_command(document, "ls").unwrap();
    receive_delta(&events, &mut replica);

    daemon.disconnect_all();
    assert!(matches!(events.recv_timeout(STEP), Ok(ClientEvent::Disconnected(_))));
    // Changes while the client is away.
    let cell = replica.cells()[0].id;
    daemon.change(|d| d.edit_cell(cell, 1, "ls -la".into())).unwrap();
    daemon.change(|d| d.edit_cell(cell, 2, "ls -l".into())).unwrap();

    let again = daemon.connect().unwrap();
    assert_eq!(again.daemon().instance, client.daemon().instance, "the same daemon process");
    let events = again.events();
    let resumed = again.subscribe_document(document, Some(replica.seq())).unwrap();
    assert!(!resumed.snapshot);
    assert_eq!(resumed.seq, 1);
    receive_delta(&events, &mut replica);
    receive_delta(&events, &mut replica);
    assert_eq!(replica, daemon.document());
}

#[test]
fn completions_and_history_come_back_typed() {
    let daemon = NotebookDaemon::start("ed");
    let client = daemon.connect().unwrap();
    let surface: SurfaceId = daemon.document().surface();

    let completions = Completions {
        items: vec![CompletionItem {
            text: "Get-ChildItem".into(),
            replace_before: 7,
            replace_after: 0,
            display: None,
            description: Some("Gets the items in a location.".into()),
            kind: Some(CompletionKind::Command),
            source: CompletionSource::Kernel,
        }],
        truncated: false,
        kernel: KernelCompletion::Answered,
    };
    daemon.set_completions(completions.clone());
    let request = CompletionRequest { before: "Get-Chi".into(), after: String::new() };
    assert_eq!(client.complete(surface, &request, 0).unwrap(), completions);
    let too_long = CompletionRequest { before: "\0".into(), after: String::new() };
    assert!(client.complete(surface, &too_long, 0).is_err());

    let workspace = WorkspaceId::new();
    let entries: Vec<HistoryEntry> = ["git status", "git log", "ls", "git diff"]
        .into_iter()
        .map(|text| HistoryEntry {
            run: RunId::new(),
            text: text.into(),
            surface,
            workspace: Some(workspace),
            cwd: Some(cwd()),
            started_at: Some(Timestamp(1)),
            status: RunStatus::Succeeded,
        })
        .collect();
    for entry in &entries {
        daemon.add_history(entry.clone());
    }
    let git = HistoryQuery {
        workspace: Some(workspace),
        directory: Some(cwd()),
        text: Some(TextFilter { text: "GIT ".into(), mode: TextMatch::Prefix, ignore_case: true }),
    };
    let first = client.query_history(&git, None, 2).unwrap();
    assert!(first.more);
    assert_eq!(first.entries, [entries[3].clone(), entries[1].clone()], "newest first");
    let after = first.entries.last().map(|e| e.run);
    let second = client.query_history(&git, after, 2).unwrap();
    assert!(!second.more);
    assert_eq!(second.entries, [entries[0].clone()]);
}

#[test]
fn search_pages_through_output_no_client_has_loaded() {
    // Spec §3.8, F-019: a cell or a whole surface, including output not loaded.
    let daemon = NotebookDaemon::start("se");
    let client = daemon.connect().unwrap();
    let events = client.events();
    let document = daemon.document();
    client.subscribe_document(document.id(), None).unwrap();
    let mut replica = receive_snapshot(&events);
    let out = |texts: &[&str]| texts.iter().map(|t| line(t)).collect::<Vec<_>>();
    let first = running_command(&daemon, &client, &events, &mut replica);
    daemon
        .append_output(OutputSource::Run(first), out(&["Error: one", "fine", "an ERROR"]))
        .unwrap();
    receive_delta(&events, &mut replica);
    daemon
        .change(|d| d.finish_run(first, RunStatus::Succeeded, Timestamp(2), None, false))
        .unwrap();
    receive_delta(&events, &mut replica);
    let second = client.submit_command(document.id(), "python").unwrap().id;
    receive_delta(&events, &mut replica);
    daemon.change(|d| d.start_run(second, 2, Timestamp(3), Some(cwd()), true, 0)).unwrap();
    receive_delta(&events, &mut replica);
    daemon.append_output(OutputSource::Run(second), out(&["error again"])).unwrap();
    // A logical line in two segments: the match runs on into the second one.
    let split = vec![
        LogicalLine::segment(StyledText::plain("an err").unwrap(), 6, true),
        LogicalLine::segment(StyledText::plain("or").unwrap(), 2, false),
    ];
    daemon.append_output(OutputSource::Run(second), split).unwrap();
    let query = SearchQuery { text: "error".into(), ignore_case: true };
    let surface = SearchRequest {
        scope: SearchScope::Surface(document.surface()),
        query: query.clone(),
        after: None,
        limit: 2,
    };
    let at = |run, line, offset| SearchPosition { source: OutputSource::Run(run), line, offset };
    let page = client.search(&surface).unwrap();
    assert_eq!(
        page.matches.iter().map(|m| m.at).collect::<Vec<_>>(),
        [at(first, 0, 0), at(first, 2, 3)]
    );
    let cell = replica.run(first).unwrap().cell;
    assert!(page.matches.iter().all(|m| m.cell == cell && m.len == 5));
    assert_eq!(page.next, Some(at(first, 2, 3)));
    let rest = client.search(&SearchRequest { after: page.next, ..surface.clone() }).unwrap();
    assert_eq!(
        rest.matches.iter().map(|m| m.at).collect::<Vec<_>>(),
        [at(second, 0, 0), at(second, 1, 3)]
    );
    assert_eq!(rest.next, None);
    // One cell; case matters when asked.
    let exact = SearchRequest {
        scope: SearchScope::Cell(cell),
        query: SearchQuery { text: "ERROR".into(), ignore_case: false },
        after: None,
        limit: 0,
    };
    let page = client.search(&exact).unwrap();
    assert_eq!(page.matches.iter().map(|m| m.at).collect::<Vec<_>>(), [at(first, 2, 3)]);
    // Unknown scopes and bad texts.
    let unknown = SearchRequest { scope: SearchScope::Cell(CellId::new()), ..exact.clone() };
    assert_eq!(client.search(&unknown).map_err(|e| e.code()), Err(Some(ErrorCode::NotFound)));
    let empty =
        SearchRequest { query: SearchQuery { text: String::new(), ignore_case: false }, ..exact };
    assert_eq!(client.search(&empty).map_err(|e| e.code()), Err(Some(ErrorCode::Unsupported)));
}

#[test]
fn a_clipboard_write_is_asked_about_and_the_first_decision_counts() {
    // Spec §12.2: OSC 52 write, by default asked once per kernel session.
    let daemon = NotebookDaemon::start("cb");
    let client = daemon.connect().unwrap();
    let events = client.events();
    let document = daemon.document();
    client.subscribe_document(document.id(), None).unwrap();
    receive_snapshot(&events);
    let kernel = daemon.kernel_session();
    let write = |text: &str| ClipboardWrite {
        run: None,
        clipboard: true,
        primary: false,
        text: text.into(),
    };
    let asking = ClipboardRequest {
        kernel_session: kernel,
        surface: document.surface(),
        write: write("key"),
        ask: true,
    };
    // A stale answer, with no question open, is ignored: it never makes a write happen.
    assert_eq!(client.decide_clipboard(kernel, true).unwrap(), ClipboardVerdict::Undecided);
    // A second client is asked too.
    let other = daemon.connect().unwrap();
    let other_events = other.events();
    other.subscribe_document(document.id(), None).unwrap();
    receive_snapshot(&other_events);
    daemon.clipboard_write(kernel, write("key"));
    assert_eq!(next(&events), StreamMessage::Clipboard(asking.clone()));
    assert_eq!(next(&other_events), StreamMessage::Clipboard(asking));
    // A client that subscribes after the question was asked is not asked, nor settled.
    let late = daemon.connect().unwrap();
    let late_events = late.events();
    late.subscribe_document(document.id(), None).unwrap();
    receive_snapshot(&late_events);
    assert_eq!(client.decide_clipboard(kernel, false).unwrap(), ClipboardVerdict::Deny);
    // Every asked client closes its prompt.
    let settled = ClipboardSettled { kernel_session: kernel, verdict: ClipboardVerdict::Deny };
    assert_eq!(next(&events), StreamMessage::ClipboardSettled(settled));
    assert_eq!(next(&other_events), StreamMessage::ClipboardSettled(settled));
    daemon.change(|d| d.insert_cell(CellId::new(), None, NewCell::Markdown("x".into()))).unwrap();
    assert!(matches!(next(&late_events), StreamMessage::Delta(_)), "nothing of the question");
    let again = other.decide_clipboard(kernel, true).unwrap();
    assert_eq!(again, ClipboardVerdict::Deny, "the first answer counts");
    assert_eq!(daemon.clipboard_verdict(kernel), ClipboardVerdict::Deny);
    let unknown = client.decide_clipboard(KernelSessionId::new(), true);
    assert_eq!(unknown.map_err(|e| e.code()), Err(Some(ErrorCode::NotFound)));
}

#[test]
fn after_an_allow_the_newest_held_write_comes_before_the_settlement() {
    // Client rule: a client writes only on `clipboard_settled` with Allow or on an allowed
    // request, and never older text after newer.
    let daemon = NotebookDaemon::start("cba");
    let client = daemon.connect().unwrap();
    let events = client.events();
    let document = daemon.document();
    client.subscribe_document(document.id(), None).unwrap();
    receive_snapshot(&events);
    let kernel = daemon.kernel_session();
    let request = |text: &str, ask| ClipboardRequest {
        kernel_session: kernel,
        surface: document.surface(),
        write: ClipboardWrite { run: None, clipboard: true, primary: false, text: text.into() },
        ask,
    };
    daemon.clipboard_write(kernel, request("a", true).write);
    assert_eq!(next(&events), StreamMessage::Clipboard(request("a", true)));
    // Writes while the question is open: one held, the newest, never asked about.
    daemon.clipboard_write(kernel, request("b", true).write);
    daemon.clipboard_write(kernel, request("c", true).write);
    assert_eq!(client.decide_clipboard(kernel, true).unwrap(), ClipboardVerdict::Allow);
    assert_eq!(next(&events), StreamMessage::Clipboard(request("c", false)));
    let settled = ClipboardSettled { kernel_session: kernel, verdict: ClipboardVerdict::Allow };
    assert_eq!(next(&events), StreamMessage::ClipboardSettled(settled));
    // Allowed from now on.
    daemon.clipboard_write(kernel, request("d", false).write);
    assert_eq!(next(&events), StreamMessage::Clipboard(request("d", false)));
}

#[test]
fn a_search_of_an_ephemeral_surface_says_it_was_not_searched() {
    // Spec §10.5: nothing of an ephemeral surface is searched, which is not "no match".
    let daemon = NotebookDaemon::start("eph");
    let client = daemon.connect().unwrap();
    let request = SearchRequest {
        scope: SearchScope::Surface(daemon.document().surface()),
        query: SearchQuery { text: "x".into(), ignore_case: false },
        after: None,
        limit: 0,
    };
    let page = client.search(&request).unwrap();
    assert!(!page.unsearchable && page.matches.is_empty(), "searched, nothing found");
    daemon.set_ephemeral(true);
    assert_eq!(client.search(&request).unwrap(), SearchPage::unsearchable());
}

#[test]
fn kernel_sessions_are_listed_then_followed() {
    let daemon = NotebookDaemon::start("ks");
    let info = KernelSessionInfo {
        id: KernelSessionId::new(),
        surface: daemon.document().surface(),
        launch: LaunchSpec {
            env: ExecEnv::Host,
            program: "pwsh".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        },
        level: KernelLevel::Full,
        state: KernelState::Starting,
        size: TerminalSize::new(80, 24).unwrap(),
        cwd: None,
        fallback_run: Some(RunId::new()),
        wsl: None,
    };
    daemon.kernel_session_changed(info.clone());
    let client = daemon.connect().unwrap();
    let events = client.events();
    client.subscribe_kernel_sessions().unwrap();
    let changed = |info: KernelSessionInfo| KernelSessionChange { info, last_input: None };
    assert_eq!(next(&events), StreamMessage::KernelSession(Box::new(changed(info.clone()))));
    let idle = KernelSessionInfo { state: KernelState::Idle, ..info };
    daemon.kernel_session_changed(idle.clone());
    assert_eq!(next(&events), StreamMessage::KernelSession(Box::new(changed(idle))));
    client.unsubscribe_kernel_sessions().unwrap();
}
