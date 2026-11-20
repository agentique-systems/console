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
use console_domain::ids::{CellId, PaneId, ProfileId, ViewId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{
    KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSource, StyledText};
use console_domain::run::RunStatus;
use console_domain::screen::{Cursor, ScreenModes, ScreenUpdate};
use console_domain::time::Timestamp;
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

fn placement_of(daemon: &NotebookDaemon) -> Placement {
    let document = daemon.document();
    let surface =
        Surface::new(document.surface(), "Notebook".to_owned(), document.id(), ProfileId::new())
            .expect("a valid surface");
    Placement {
        view: ViewId::new(),
        pane: PaneId::new(),
        surface,
        draft: "echo draft".to_owned(),
        scroll: None,
        follow: true,
    }
}

/// A connection to `daemon` through the serving link, with a fixed placement.
fn open(daemon: &NotebookDaemon) -> (Connected, Placement) {
    let client = daemon.connect().expect("the stand-in daemon answers");
    let placement = placement_of(daemon);
    let given = placement.clone();
    let connected = attach(client, Box::new(move |_| Ok(Some(given)))).expect("the link starts");
    (connected, placement)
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
    let (Connected { daemon: identity, mut link, requests }, placement) = open(&daemon);
    let link = link.as_mut();
    assert_eq!(identity.instance, daemon.instance().to_bytes());
    // The placement comes first; kernel status is subscribed by the link itself.
    assert_eq!(next(link), Ok(DaemonEvent::Placement(Some(placement))));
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

fn page_answers(document: &Document) -> Vec<Answer> {
    let pages = snapshot_pages(&document.snapshot(), 120).expect("pages");
    pages.into_iter().map(Answer::SnapshotPage).collect()
}

#[test]
fn snapshot_pages_are_assembled_and_a_broken_one_resubscribes() {
    let mut document = Document::new(DocumentId::new(), SurfaceId::new());
    let mut after = None;
    for _ in 0..5 {
        let cell = CellId::new();
        document.insert_cell(cell, after, NewCell::Markdown("a note".into())).expect("insert");
        after = Some(cell);
    }
    let answers = page_answers(&document);
    assert!(answers.len() > 1, "several pages");
    let mut assembler = SnapshotAssembler::new();
    let mut whole = Vec::new();
    for answer in answers.clone() {
        match translate(answer, &mut assembler) {
            Translated::Event(event) => whole.push(*event),
            Translated::Nothing => {}
            Translated::End(reason) => panic!("{reason}"),
        }
    }
    assert_eq!(whole, [DaemonEvent::Snapshot(document.snapshot())]);

    // Page 0 again starts the snapshot afresh; a page out of order makes the window subscribe
    // again.
    assert!(answers.len() > 2, "at least three pages");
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
    // Something that is no stream message is dropped.
    assert_eq!(translate(Answer::Done(pb::Done {}), &mut assembler), Translated::Nothing);
}

#[test]
fn the_first_open_view_and_its_first_pane_are_shown() {
    use console_domain::ids::{SurfaceId, WorkspaceId};
    use console_domain::workspace::LayoutNode;
    let workspace_id = WorkspaceId::new();
    let mut workspace =
        Workspace::new(workspace_id, "Default".to_owned(), Vec::new()).expect("a workspace");
    let pane = |surface| Pane::new(surface);
    let (closed_pane, shown_pane) = (pane(SurfaceId::new()), pane(SurfaceId::new()));
    let mut closed = View::new(
        ViewId::new(),
        workspace_id,
        "Old".to_owned(),
        Some(LayoutNode::single(closed_pane)),
    )
    .expect("a view");
    closed.archived_at = Some(Timestamp(1));
    let open = View::new(
        ViewId::new(),
        workspace_id,
        "Main".to_owned(),
        Some(LayoutNode::single(shown_pane.clone())),
    )
    .expect("a view");
    workspace.views = vec![closed.id, open.id];
    assert_eq!(first_pane(&workspace, &[open.clone(), closed]), Some((open.id, shown_pane)));
    assert_eq!(first_pane(&workspace, &[]), None);
}
