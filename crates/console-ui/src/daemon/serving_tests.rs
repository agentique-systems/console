//! Tests of the serving link against `console-client`'s stand-in daemon ([`NotebookDaemon`]):
//! a real connection over the platform's IPC endpoint, no `consoled`, no kernel.

use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use console_client::fake::NotebookDaemon;
use console_domain::completion::CompletionRequest;
use console_domain::document::{Document, NewCell};
use console_domain::env::ExecEnv;
use console_domain::history::HistoryQuery;
use console_domain::ids::{CellId, ProfileId, SurfaceId, ViewId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{
    KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSource, StyledText};
use console_domain::run::RunStatus;
use console_domain::screen::{Cursor, ScreenModes, ScreenUpdate};
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use console_protocol::client::snapshot_pages;

use super::*;

/// How long a test waits for something the daemon does.
const WAIT: Duration = Duration::from_secs(20);

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// The next thing the link says, waiting at most [`WAIT`].
fn next(link: &mut dyn Link) -> Result<DaemonEvent, String> {
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = link.next();
    let deadline = Instant::now() + WAIT;
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        let now = Instant::now();
        assert!(now < deadline, "the link said nothing in time");
        std::thread::park_timeout(deadline - now);
    }
}

/// Skips events until one matches.
#[track_caller]
fn until(link: &mut dyn Link, wanted: impl Fn(&DaemonEvent) -> bool) -> DaemonEvent {
    loop {
        let event = next(link).expect("the connection stays open");
        if wanted(&event) {
            return event;
        }
    }
}

/// Waits until `check` holds.
#[track_caller]
fn eventually(check: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "not in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The workbench of `daemon` as a test gives it: one workspace with one view showing the one
/// surface (the stand-in daemon serves no lists).
fn workbench_of(daemon: &NotebookDaemon) -> WorkbenchState {
    use console_domain::ids::WorkspaceId;
    use console_domain::workspace::{LayoutNode, Pane, View, Workspace};
    let document = daemon.document();
    let surface =
        Surface::new(document.surface(), "Notebook".to_owned(), document.id(), ProfileId::new())
            .expect("a valid surface");
    let mut workspace =
        Workspace::new(WorkspaceId::new(), "Default".to_owned(), Vec::new()).expect("valid");
    let view = View::new(
        ViewId::new(),
        workspace.id,
        "Main".to_owned(),
        Some(LayoutNode::single(Pane::new(surface.id))),
    )
    .expect("a valid view");
    workspace.views = vec![view.id];
    WorkbenchState {
        workspaces: vec![workspace],
        views: vec![view],
        surfaces: vec![surface],
        profiles: Vec::new(),
    }
}

/// A connection to `daemon` through the serving link, with a fixed workbench; the count of
/// listings goes up by one each time the link lists it.
fn open_counting(
    daemon: &NotebookDaemon,
) -> (Connected, WorkbenchState, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let client = daemon.connect().expect("the stand-in daemon answers");
    let workbench = workbench_of(daemon);
    let given = workbench.clone();
    let listings = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&listings);
    let list: ListWorkbench = Arc::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(given.clone())
    });
    let connected = attach(client, list).expect("the link starts");
    (connected, workbench, listings)
}

/// A connection to `daemon` through the serving link, with a fixed workbench.
fn open(daemon: &NotebookDaemon) -> (Connected, WorkbenchState) {
    let (connected, workbench, _) = open_counting(daemon);
    (connected, workbench)
}

fn kernel(daemon: &NotebookDaemon) -> KernelSessionInfo {
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "pwsh".to_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    KernelSessionInfo {
        id: daemon.kernel_session(),
        surface: daemon.document().surface(),
        launch,
        level: KernelLevel::Full,
        state: KernelState::Idle,
        size: TerminalSize::new(80, 24).expect("a valid size"),
        cwd: None,
        fallback_run: None,
        wsl: None,
    }
}

fn line(text: &str) -> LogicalLine {
    LogicalLine::segment(StyledText::plain(text).expect("plain text"), text.len() as u32, false)
}

fn send(requests: &async_channel::Sender<DaemonRequest>, request: DaemonRequest) {
    requests.try_send(request).expect("the request queue has room");
}

#[test]
fn a_connection_carries_the_notebook_both_ways() {
    let daemon = NotebookDaemon::start("ui-serve");
    let (Connected { daemon: identity, mut link, requests }, workbench) = open(&daemon);
    let link = link.as_mut();
    assert_eq!(identity.instance, daemon.instance().to_bytes());
    // The workbench comes first; kernel status is subscribed by the link itself.
    assert_eq!(next(link), Ok(DaemonEvent::Workbench(Box::new(workbench))));
    daemon.kernel_session_changed(kernel(&daemon));
    let DaemonEvent::Kernel(info) = until(link, |e| matches!(e, DaemonEvent::Kernel(_))) else {
        unreachable!()
    };
    assert_eq!(info.id, daemon.kernel_session());

    // The document: a snapshot, then deltas (spec §7.4 kind 1).
    let document = daemon.document().id();
    send(&requests, DaemonRequest::SubscribeDocument { document, resume_after: None });
    let DaemonEvent::Snapshot(snapshot) = until(link, |e| matches!(e, DaemonEvent::Snapshot(_)))
    else {
        unreachable!()
    };
    assert_eq!(snapshot.document, document);
    send(&requests, DaemonRequest::Submit { document, text: "python".to_owned() });
    until(link, |e| matches!(e, DaemonEvent::Delta(_)));
    let run = daemon.document().runs().next().map(|run| run.id).expect("the submitted run");
    daemon
        .change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0))
        .expect("the run starts");
    until(link, |e| matches!(e, DaemonEvent::Delta(delta) if delta.seq == 2));

    // Output lines by range (kind 2).
    let source = OutputSource::Run(run);
    daemon.append_output(source, vec![line(">>> 1 + 1"), line("2")]).expect("output grows");
    send(&requests, DaemonRequest::Fetch { source, first_line: 0, max_lines: 10 });
    let DaemonEvent::Lines(lines) = until(link, |e| matches!(e, DaemonEvent::Lines(_))) else {
        unreachable!()
    };
    assert_eq!((lines.source, lines.first_line, lines.lines.len()), (source, 0, 2));

    // The live screen (kind 3): a reset first, then changes; the end when the run ends.
    let size = TerminalSize::new(40, 10).expect("a valid size");
    let update = ScreenUpdate {
        run,
        reset: true,
        size,
        alternate: false,
        cursor: Cursor { col: 4, row: 0, visible: true, ..Cursor::default() },
        modes: ScreenModes::default(),
        title: None,
        cwd: None,
        rows: Vec::new(),
        more: false,
    };
    daemon.screen(&update).expect("the screen exists");
    send(&requests, DaemonRequest::SubscribeScreen(run));
    let DaemonEvent::Screen(first) = until(link, |e| matches!(e, DaemonEvent::Screen(_))) else {
        unreachable!()
    };
    assert!(first.reset && first.run == run);

    // Input in order, and a paste whose later part meets `BUSY` twice is completed.
    send(&requests, DaemonRequest::Input { run, event: InputEvent::Text("x".to_owned()) });
    eventually(|| !daemon.inputs().is_empty());
    daemon.busy_inputs(&[false, true, true]);
    let parts = [
        PastePart { text: "a\n".to_owned(), first: true, last: false },
        PastePart { text: "b\n".to_owned(), first: false, last: true },
    ];
    for part in &parts {
        send(&requests, DaemonRequest::Input { run, event: InputEvent::Paste(part.clone()) });
    }
    send(&requests, DaemonRequest::Resize { kernel: daemon.kernel_session(), size, claim: true });
    // The daemon records every attempt: the later part three times.
    eventually(|| daemon.inputs().len() >= 5);
    let mut events: Vec<InputEvent> = daemon.inputs().into_iter().map(|(_, event)| event).collect();
    let attempts = events.iter().filter(|e| **e == InputEvent::Paste(parts[1].clone())).count();
    assert_eq!(attempts, 3);
    events.dedup();
    assert_eq!(
        events,
        [
            InputEvent::Text("x".to_owned()),
            InputEvent::Paste(parts[0].clone()),
            InputEvent::Paste(parts[1].clone())
        ]
    );

    // The editor's completion and history (C-2.1).
    let request = CompletionRequest { before: "Get-Ch".to_owned(), after: String::new() };
    let surface = daemon.document().surface();
    send(&requests, DaemonRequest::Complete { id: 7, surface, request });
    assert!(matches!(
        until(link, |e| matches!(e, DaemonEvent::Completions { .. })),
        DaemonEvent::Completions { id: 7, .. }
    ));
    let query = HistoryQuery { workspace: None, directory: None, text: None };
    send(&requests, DaemonRequest::QueryHistory { id: 8, query, after: None, limit: 10 });
    assert!(matches!(
        until(link, |e| matches!(e, DaemonEvent::History { .. })),
        DaemonEvent::History { id: 8, .. }
    ));

    // The run finishes: the daemon ends the screen subscription.
    daemon
        .change(|d| d.finish_run(run, RunStatus::Succeeded, Timestamp(2_000), None, true))
        .expect("the run finishes");
    daemon.end_screen(run);
    assert_eq!(
        until(link, |e| matches!(e, DaemonEvent::ScreenEnded(_))),
        DaemonEvent::ScreenEnded(run)
    );
}

/// Spec §4.6, §7.6, Scenario K: two windows are two connections. Their keys to one live cell
/// reach the daemon in the order they were typed, each once; each window learns from the
/// kernel session's status who typed last, `here` only for its own keys (client 2.3).
#[test]
fn two_windows_type_into_one_live_cell_and_each_learns_who_typed() {
    let daemon = NotebookDaemon::start("ui-two");
    let (Connected { link: mut first, requests: to_first, .. }, _) = open(&daemon);
    let (Connected { link: mut second, requests: to_second, .. }, _) = open(&daemon);
    let (first, second) = (first.as_mut(), second.as_mut());
    daemon.kernel_session_changed(kernel(&daemon));
    until(first, |e| matches!(e, DaemonEvent::Kernel(_)));
    until(second, |e| matches!(e, DaemonEvent::Kernel(_)));

    // A command runs in a live cell both windows show.
    let document = daemon.document().id();
    send(&to_first, DaemonRequest::Submit { document, text: "cat".to_owned() });
    eventually(|| daemon.document().runs().next().is_some());
    let run = daemon.document().runs().next().map(|run| run.id).expect("the submitted run");
    daemon
        .change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0))
        .expect("the run starts");

    // Interleaved, a key at a time from each window.
    let typed = [(true, "a1"), (false, "b1"), (true, "a2"), (false, "b2"), (false, "b3")];
    for (count, (from_first, text)) in typed.iter().enumerate() {
        let to = if *from_first { &to_first } else { &to_second };
        send(to, DaemonRequest::Input { run, event: InputEvent::Text((*text).to_owned()) });
        eventually(|| daemon.inputs().len() > count);
    }
    let texts: Vec<String> = daemon
        .inputs()
        .into_iter()
        .map(|(_, event)| match event {
            InputEvent::Text(text) => text,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(texts, ["a1", "b1", "a2", "b2", "b3"], "in order, each once");

    // The second window typed last: it is told so with `here`, the first without.
    let last_input = |link: &mut dyn Link, here: bool| {
        until(link, |e| matches!(e, DaemonEvent::LastInput { input, .. } if input.here == here))
    };
    let DaemonEvent::LastInput { kernel: told, .. } = last_input(&mut *first, false) else {
        unreachable!()
    };
    assert_eq!(told, daemon.kernel_session());
    last_input(&mut *second, true);
}

/// Client.md "Paste" (2.3), Scenario K: one window pastes more than 256 KiB (in two parts)
/// while another types. The daemon refuses the other window's key while the paste is open
/// (`BUSY`, `PASTE_OPEN`); the window sends it again, so every key arrives once, in order,
/// after the paste: none is lost, a key never overtakes the one before it.
#[test]
fn keys_typed_while_another_window_pastes_arrive_once_and_in_order() {
    let daemon = NotebookDaemon::start("ui-paste-two");
    let (Connected { link: _first, requests: to_first, .. }, _) = open(&daemon);
    let (Connected { link: _second, requests: to_second, .. }, _) = open(&daemon);
    let document = daemon.document().id();
    send(&to_first, DaemonRequest::Submit { document, text: "cat".to_owned() });
    eventually(|| daemon.document().runs().next().is_some());
    let run = daemon.document().runs().next().map(|run| run.id).expect("the submitted run");
    daemon
        .change(|d| d.start_run(run, 1, Timestamp(1_000), None, true, 0))
        .expect("the run starts");

    let parts = [
        PastePart { text: "p".repeat(console_client::PASTE_PART_BYTES), first: true, last: false },
        PastePart { text: "q".to_owned(), first: false, last: true },
    ];
    let paste =
        |part: &PastePart| DaemonRequest::Input { run, event: InputEvent::Paste(part.clone()) };
    send(&to_first, paste(&parts[0]));
    eventually(|| daemon.accepted_inputs().len() == 1);
    // The second window types while the paste is open.
    let keys = ["l", "s"].map(|key| InputEvent::Text(key.to_owned()));
    for key in &keys {
        send(&to_second, DaemonRequest::Input { run, event: key.clone() });
    }
    eventually(|| daemon.inputs().iter().any(|(_, event)| *event == keys[0]));
    assert_eq!(daemon.accepted_inputs().len(), 1, "refused while the paste is open");
    send(&to_first, paste(&parts[1]));
    eventually(|| daemon.accepted_inputs().len() == 4);
    let accepted: Vec<InputEvent> =
        daemon.accepted_inputs().into_iter().map(|(_, event)| event).collect();
    assert_eq!(
        accepted,
        [
            InputEvent::Paste(parts[0].clone()),
            InputEvent::Paste(parts[1].clone()),
            keys[0].clone(),
            keys[1].clone(),
        ]
    );
    // Nothing more comes: each key once.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(daemon.accepted_inputs().len(), 4);
}

#[test]
fn a_refused_request_comes_back_as_a_failure_and_a_lost_connection_ends_the_link() {
    let daemon = NotebookDaemon::start("ui-fail");
    let (Connected { mut link, requests, .. }, _) = open(&daemon);
    let link = link.as_mut();
    // A run that does not exist has no screen.
    let run = console_domain::ids::RunId::new();
    send(&requests, DaemonRequest::SubscribeScreen(run));
    let failed = until(link, |e| matches!(e, DaemonEvent::Failed { .. }));
    assert!(
        matches!(failed, DaemonEvent::Failed { request: RequestKind::SubscribeScreen(r), .. } if r == run),
        "{failed:?}"
    );

    daemon.disconnect_all();
    let ended = loop {
        match next(link) {
            Ok(_) => continue,
            Err(reason) => break reason,
        }
    };
    assert_eq!(ended, "the daemon closed the connection");
}

// --- stream messages without a connection ----------------------------------------------------

/// Client 2.3: the daemon repeats a kernel session's status unchanged to say who typed last;
/// the window hears only changes of the status (the typing report goes to the panes of that
/// session), and an ended session is not remembered.
#[test]
fn an_unchanged_kernel_status_is_passed_on_once() {
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "bash".to_owned(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let live = KernelSessionInfo {
        id: KernelSessionId::new(),
        surface: SurfaceId::new(),
        launch,
        level: KernelLevel::Full,
        state: KernelState::Idle,
        size: TerminalSize::new(80, 24).expect("a valid size"),
        cwd: None,
        fallback_run: None,
        wsl: None,
    };
    let mut statuses = Statuses::default();
    assert!(statuses.changes(&live), "the first status");
    assert!(!statuses.changes(&live), "the same again: a typing report");
    let resized = KernelSessionInfo { size: TerminalSize::new(100, 30).unwrap(), ..live.clone() };
    assert!(statuses.changes(&resized));
    assert!(!statuses.changes(&resized));
    let other = KernelSessionInfo { id: KernelSessionId::new(), ..live.clone() };
    assert!(statuses.changes(&other), "another session");
    let ended = KernelSessionInfo {
        state: KernelState::Ended(console_domain::kernel::KernelExit::Code(0)),
        ..live
    };
    assert!(statuses.changes(&ended));
    assert_eq!(statuses.0.len(), 1, "the ended session is forgotten");
}

fn page_answers(document: &Document) -> Vec<Answer> {
    let pages = snapshot_pages(&document.snapshot(), 120).expect("pages");
    pages.into_iter().map(Answer::SnapshotPage).collect()
}

#[test]
fn snapshot_pages_are_assembled_and_a_broken_one_resubscribes() {
    let mut document = Document::new(DocumentId::new(), SurfaceId::new());
    let mut after = None;
    for _ in 0..16 {
        let cell = CellId::new();
        document.insert_cell(cell, after, NewCell::Markdown("a note".into())).expect("insert");
        after = Some(cell);
    }
    let answers = page_answers(&document);
    assert!(answers.len() > 2, "at least three pages: {}", answers.len());
    let mut assembler = SnapshotAssembler::new();
    let mut whole = Vec::new();
    for answer in answers.clone() {
        match translate(answer, &mut assembler) {
            Translated::Event(event) => whole.push(*event),
            Translated::Nothing => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(whole, [DaemonEvent::Snapshot(document.snapshot())]);

    // Page 0 again starts the snapshot afresh; a page out of order makes the window subscribe
    // again.
    let mut assembler = SnapshotAssembler::new();
    assert_eq!(translate(answers[0].clone(), &mut assembler), Translated::Nothing);
    assert_eq!(translate(answers[0].clone(), &mut assembler), Translated::Nothing);
    assert_eq!(
        translate(answers[2].clone(), &mut assembler),
        Translated::Event(Box::new(DaemonEvent::DocumentEnded(document.id())))
    );
}

#[test]
fn ended_subscriptions_say_what_to_do() {
    use console_protocol::client::pb::unsubscribed::Target;
    let mut assembler = SnapshotAssembler::new();
    let notice = |target| {
        Answer::Unsubscribed(pb::Unsubscribed {
            target: Some(target),
            reason: pb::UnsubscribedReason::Overrun.into(),
        })
    };
    let document = DocumentId::new();
    assert_eq!(
        translate(notice(Target::Document(document.to_wire())), &mut assembler),
        Translated::Event(Box::new(DaemonEvent::DocumentEnded(document)))
    );
    let run = console_domain::ids::RunId::new();
    assert_eq!(
        translate(notice(Target::ScreenRun(run.to_wire())), &mut assembler),
        Translated::Event(Box::new(DaemonEvent::ScreenEnded(run)))
    );
    assert!(matches!(
        translate(notice(Target::KernelSessions(true)), &mut assembler),
        Translated::End(_)
    ));
    // The workbench stream: the window subscribes again (client.md "The workbench stream").
    assert_eq!(
        translate(notice(Target::Workbench(true)), &mut assembler),
        Translated::WorkbenchEnded
    );
    // Its events keep their place in the stream, for that.
    let view = console_domain::ids::ViewId::new();
    let event = Answer::WorkbenchEvent(pb::WorkbenchEvent {
        seq: 7,
        event: Some(pb::workbench_event::Event::ViewDeleted(view.to_wire())),
    });
    assert_eq!(
        translate(event, &mut assembler),
        Translated::Workbench {
            seq: 7,
            change: Box::new(console_protocol::client::WorkbenchChange::ViewDeleted(view))
        }
    );
    // Something that is no stream message is dropped.
    assert_eq!(translate(Answer::Done(pb::Done {}), &mut assembler), Translated::Nothing);
}

/// Workbench operations go to their own thread and are answered by id; the workbench is listed
/// again after them, and on a refresh (spec §3.9: the client refreshes after a stale revision).
#[test]
fn workbench_operations_are_answered_by_id_and_followed_by_a_new_listing() {
    use std::sync::atomic::Ordering;
    let daemon = NotebookDaemon::start("ui-wb");
    let (Connected { mut link, requests, .. }, workbench, listings) = open_counting(&daemon);
    let link = link.as_mut();
    assert!(matches!(next(link), Ok(DaemonEvent::Workbench(_))));
    assert_eq!(listings.load(Ordering::SeqCst), 1);

    // The stand-in daemon serves no workspace operation: the refusal comes back by id, with the
    // daemon's code, and the workbench is listed again.
    let op = WorkbenchOp::CreateWorkspace { name: "Second".to_owned() };
    send(&requests, DaemonRequest::Workbench { id: 41, op });
    let answered = until(link, |e| matches!(e, DaemonEvent::Answered { .. }));
    let DaemonEvent::Answered { id: 41, result: Err(error) } = answered else {
        panic!("{answered:?}")
    };
    assert_eq!(error.code, Some(ErrorCode::Unsupported));
    assert_eq!(next(link), Ok(DaemonEvent::Workbench(Box::new(workbench.clone()))));
    assert_eq!(listings.load(Ordering::SeqCst), 2);

    send(&requests, DaemonRequest::Refresh);
    assert_eq!(next(link), Ok(DaemonEvent::Workbench(Box::new(workbench))));
    assert_eq!(listings.load(Ordering::SeqCst), 3);

    // A document subscription is answered while the workbench thread is busy elsewhere.
    let document = daemon.document().id();
    send(&requests, DaemonRequest::SubscribeDocument { document, resume_after: None });
    until(link, |e| matches!(e, DaemonEvent::Snapshot(_)));
}

#[test]
fn only_a_successful_layout_transaction_or_rename_skips_the_listing() {
    use console_domain::ids::WorkspaceId;
    let view = ViewId::new();
    let layout = WorkbenchOp::ApplyLayout { view, revision: 1, layout: None };
    let rename = WorkbenchOp::RenameView { view, revision: 1, name: "V".to_owned() };
    let workspace = WorkbenchOp::RenameWorkspace {
        workspace: WorkspaceId::new(),
        revision: 1,
        name: "W".into(),
    };
    for op in [&layout, &rename, &workspace] {
        assert!(!op.refreshes_after(true), "{op:?}");
        assert!(op.refreshes_after(false), "{op:?}: a refused one is followed by a listing");
    }
    let close = WorkbenchOp::CloseView { view, revision: 1, end_kernels: Vec::new() };
    let delete =
        WorkbenchOp::DeleteSurface { surface: SurfaceId::new(), revision: 1, end_kernel: None };
    assert!(close.refreshes_after(true));
    assert!(delete.refreshes_after(true));
}
