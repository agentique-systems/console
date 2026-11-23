//! The requests and stream messages of client protocol 2.3 against [`NotebookDaemon`], over the
//! real endpoint: run marks and batches, runbook import, items and assets, workspace settings
//! with Settle, the workbench stream, profiles, paths and links, the typing indicator's data,
//! the build, and the hand-over (contract C-2.3).

use std::path::PathBuf;

use console_domain::clipboard::{
    ClipboardPolicy, ClipboardRequest, ClipboardVerdict, ClipboardWrite,
};
use console_domain::document::{CellKind, Document, NewCell};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{AssetId, CellId, ItemId, ProfileId, RunId};
use console_domain::input::InputEvent;
use console_domain::item::{AssetRef, ItemState, OutputItem, Provenance};
use console_domain::kernel::{
    KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::OutputSource;
use console_domain::run::{RunMarks, RunOrigin, RunStatus};
use console_domain::search::{SearchQuery, SearchRequest, SearchScope};
use console_domain::time::Timestamp;
use console_protocol::client::{
    ClipboardSettled, ItemContent, KernelSessionChange, SnapshotAssembler, WorkbenchChange,
};
use console_protocol::common::ErrorCode;
use proptest::prelude::*;

use crate::fake::{NotebookDaemon, STEP};
use crate::{ClientEvent, EventReceiver, StreamMessage};

/// The next stream message, decoded.
fn next(events: &EventReceiver) -> StreamMessage {
    match events.recv_timeout(STEP).expect("a stream message") {
        ClientEvent::Stream(body) => StreamMessage::decode(*body).expect("it decodes"),
        other => panic!("expected a stream message, got {other:?}"),
    }
}

/// The document a subscription's snapshot pages build.
fn snapshot(events: &EventReceiver) -> Document {
    let mut assembler = SnapshotAssembler::new();
    loop {
        let StreamMessage::SnapshotPage(page) = next(events) else { panic!("a snapshot page") };
        if let Some(snapshot) = assembler.push(page).expect("pages in order") {
            return Document::from_snapshot(snapshot).expect("a valid snapshot");
        }
    }
}

/// Command cells with `texts`, inserted into the stand-in's first document; their IDs.
fn commands(daemon: &NotebookDaemon, texts: &[&str]) -> Vec<CellId> {
    let mut after = None;
    texts
        .iter()
        .map(|text| {
            let cell = CellId::new();
            let content = NewCell::Command((*text).to_owned());
            daemon.change(|d| d.insert_cell(cell, after, content)).unwrap();
            after = Some(cell);
            cell
        })
        .collect()
}

fn code<T: std::fmt::Debug>(result: Result<T, crate::ClientError>) -> Option<ErrorCode> {
    result.expect_err("refused").code()
}

#[test]
fn marks_go_on_runs_and_a_batch_stops_at_its_first_failure() {
    // Spec §3.4 pin and bookmark; §3.6 run all; Scenario I "runs them in order, and stops at
    // the first failure".
    let daemon = NotebookDaemon::start("batch");
    let client = daemon.connect().unwrap();
    let document = daemon.document().id();
    let cells = commands(&daemon, &["Get-Date", "exit 1", "Get-Process"]);
    let batch: Vec<(CellId, u64)> = cells.iter().map(|cell| (*cell, 1)).collect();
    // A stale revision refuses the whole batch: exactly what the user confirmed runs.
    let stale = [(cells[0], 1), (cells[1], 7)];
    assert_eq!(code(client.run_cells(document, &stale, false)), Some(ErrorCode::StaleRevision));
    assert_eq!(daemon.document().runs().count(), 0, "all or nothing");

    let runs = client.run_cells(document, &batch, false).unwrap();
    assert_eq!(runs.len(), 3);
    assert!(daemon.finish_run(runs[0], RunStatus::Succeeded).unwrap().is_empty());
    assert_eq!(daemon.finish_run(runs[1], RunStatus::Failed(1)).unwrap(), vec![runs[2]]);
    let done = daemon.document();
    assert!(done.run(runs[2]).is_none(), "withdrawn");
    let CellKind::Command(third) = &done.cell(cells[2]).unwrap().kind else { panic!() };
    assert!(third.runs.is_empty(), "the third cell has no run");

    let pinned = RunMarks { pinned: true, bookmarked: false };
    let marked = client.set_run_marks(document, runs[0], pinned).unwrap();
    assert_eq!(marked.marks, pinned);
    assert_eq!(client.set_run_marks(document, runs[0], pinned).unwrap(), marked, "a repeat");
    assert_eq!(
        code(client.set_run_marks(document, RunId::new(), pinned)),
        Some(ErrorCode::NotFound)
    );
    // Checked before it is sent.
    let twice = [(cells[0], 2), (cells[0], 2)];
    assert_eq!(code(client.run_cells(document, &twice, false)), Some(ErrorCode::Unsupported));
}

fn status() -> impl Strategy<Value = RunStatus> {
    prop_oneof![
        Just(RunStatus::Succeeded),
        (1i32..9).prop_map(RunStatus::Failed),
        Just(RunStatus::Interrupted),
        Just(RunStatus::Unknown),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Whatever the runs end with, the cells after the first interrupt, or the first failure
    /// unless the batch continues on failure, are left without a run and nothing of them ever
    /// started.
    #[test]
    fn a_batch_never_runs_past_its_first_failure(
        statuses in proptest::collection::vec(status(), 1..7),
        continue_on_failure in any::<bool>(),
    ) {
        let daemon = NotebookDaemon::start("batchprop");
        let client = daemon.connect().unwrap();
        let texts: Vec<String> = (0..statuses.len()).map(|i| format!("step {i}")).collect();
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let cells = commands(&daemon, &texts);
        let batch: Vec<(CellId, u64)> = cells.iter().map(|cell| (*cell, 1)).collect();
        let document = daemon.document().id();
        let runs = client.run_cells(document, &batch, continue_on_failure).unwrap();
        let mut withdrawn = Vec::new();
        for (run, status) in runs.iter().zip(&statuses) {
            if !withdrawn.contains(run) {
                withdrawn.extend(daemon.finish_run(*run, *status).unwrap());
            }
        }
        // An interrupt stops the batch always, a failure unless it continues on failure.
        let first_stop = statuses.iter().position(|s| match s {
            RunStatus::Interrupted => true,
            RunStatus::Failed(_) => !continue_on_failure,
            _ => false,
        });
        let ran = first_stop.map_or(statuses.len(), |at| at + 1);
        let done = daemon.document();
        for (i, cell) in cells.iter().enumerate() {
            let CellKind::Command(command) = &done.cell(*cell).unwrap().kind else { panic!() };
            prop_assert_eq!(command.runs.len(), usize::from(i < ran), "cell {}", i);
        }
        prop_assert!(done.runs().all(|run| run.started_at.is_some()), "no withdrawn run started");
        prop_assert_eq!(withdrawn.len(), statuses.len() - ran);
    }
}

#[test]
fn the_users_interrupt_stops_a_batch_that_continues_on_failure() {
    // Spec §3.6 "continue on failure" is about failures: Ctrl-C (`interrupt_run`, or a Ctrl-C key
    // that ends the run) still stops the rest, without a `cancel_run` per queued run.
    let daemon = NotebookDaemon::start("batchint");
    let client = daemon.connect().unwrap();
    let document = daemon.document().id();
    let cells = commands(&daemon, &["false", "sleep 100", "echo after"]);
    let batch: Vec<(CellId, u64)> = cells.iter().map(|cell| (*cell, 1)).collect();
    let runs = client.run_cells(document, &batch, true).unwrap();
    assert!(daemon.finish_run(runs[0], RunStatus::Failed(1)).unwrap().is_empty(), "it goes on");
    assert_eq!(daemon.finish_run(runs[1], RunStatus::Interrupted).unwrap(), vec![runs[2]]);
    assert!(daemon.document().run(runs[2]).is_none(), "withdrawn, never started");
}

#[test]
fn an_imported_runbook_opens_as_a_new_surface_where_nothing_ran() {
    // Spec §3.7: Scenario I "a surface shows Markdown cells and three command cells with no
    // runs, and nothing has run".
    let daemon = NotebookDaemon::start("runbook");
    let client = daemon.connect().unwrap();
    let events = client.events();
    assert!(!client.subscribe_workbench(None).unwrap().resumed);
    let (profiles, default) = client.list_profiles_and_default().unwrap();
    assert_eq!(default, Some(profiles[0].id));
    let cells = vec![
        NewCell::Markdown("# Release".into()),
        NewCell::Command("Get-Date".into()),
        NewCell::Command("exit 1".into()),
        NewCell::Command("Get-Process".into()),
    ];
    let surface = client.import_runbook("Release", profiles[0].id, cells).unwrap();
    let StreamMessage::Workbench(event) = next(&events) else { panic!("a workbench event") };
    assert_eq!(event.change, WorkbenchChange::Surface(surface.clone()));
    client.subscribe_document(surface.document, None).unwrap();
    let opened = snapshot(&events);
    assert_eq!(opened.cells().len(), 4);
    assert_eq!(opened.cells().iter().filter(|cell| cell.imported()).count(), 3);
    assert_eq!(opened.runs().count(), 0, "nothing ran");
    // The first run of an imported cell is the runbook's.
    let first = opened.cells()[1].id;
    let runs = client.run_cells(surface.document, &[(first, 1)], false).unwrap();
    let imported = daemon.document_of(surface.document).unwrap();
    assert_eq!(imported.run(runs[0]).unwrap().origin, RunOrigin::Runbook);
    assert_eq!(
        code(client.import_runbook("Release", ProfileId::new(), Vec::new())),
        Some(ErrorCode::NotFound)
    );
}

#[test]
fn items_are_fetched_whole_and_their_fallback_text_is_searched() {
    // Spec §9.1; Scenario J "export and search use its fallback text".
    let daemon = NotebookDaemon::start("items");
    let client = daemon.connect().unwrap();
    let kernel = daemon.kernel_session();
    let (cell, run) = (CellId::new(), RunId::new());
    daemon
        .change(|d| {
            d.append_command(cell, run, kernel, "console show r.csv".into(), RunOrigin::User)
        })
        .unwrap();
    daemon.change(|d| d.start_run(run, 1, Timestamp(1), None, true, 0)).unwrap();
    let asset = AssetId::new();
    let bytes: Vec<u8> = (0..2_000_000u32).map(|i| (i % 251) as u8).collect();
    daemon.add_asset(asset, bytes.clone());
    let fallback = "name\tms\nparse\t12.4\nrender\t8.1".to_owned();
    let item = OutputItem {
        id: ItemId::new(),
        target: OutputSource::Run(run),
        kind: "console.table".into(),
        schema_version: 1,
        fallback_preview: fallback.clone(),
        fallback_bytes: fallback.len() as u64,
        state: ItemState::Ok,
        payload_bytes: 2,
        assets: vec![AssetRef {
            id: asset,
            media_type: "image/png".into(),
            size: bytes.len() as u64,
        }],
        provenance: Provenance { kernel_session: kernel, run: Some(run), producer_pid: Some(9) },
        created_at: Timestamp(2),
    };
    let content = ItemContent { item: item.id, payload: "{}".into(), fallback_text: fallback };
    daemon.add_item(item.clone(), content.clone()).unwrap();

    let events = client.events();
    client.subscribe_document(daemon.document().id(), None).unwrap();
    assert_eq!(snapshot(&events).item(item.id), Some(&item));
    assert_eq!(client.fetch_item(item.id).unwrap(), content);
    assert_eq!(code(client.fetch_item(ItemId::new())), Some(ErrorCode::NotFound));
    // An asset comes back whole in parts.
    let mut fetched = Vec::new();
    while fetched.len() < bytes.len() {
        let part = client.fetch_asset(asset, fetched.len() as u64, 0).unwrap();
        assert_eq!(part.size, bytes.len() as u64);
        fetched.extend(part.data);
    }
    assert_eq!(fetched, bytes);
    let end = client.fetch_asset(asset, bytes.len() as u64, 0).unwrap();
    assert!(end.data.is_empty(), "nothing remains");
    // A search of the item scope finds its fallback text, not the output's; on the wire each
    // match names the item, which the client checks against the scope.
    let search = SearchRequest {
        scope: SearchScope::Item(item.id),
        query: SearchQuery { text: "render".into(), ignore_case: false },
        after: None,
        limit: 0,
    };
    let page = client.search(&search).unwrap();
    assert_eq!(page.matches.len(), 1);
    assert_eq!((page.matches[0].cell, page.matches[0].at.line), (cell, 2));
    let pages = SearchRequest {
        limit: 1,
        query: SearchQuery { text: "e".into(), ..search.query },
        ..search
    };
    let first = client.search(&pages).unwrap();
    assert_eq!((first.matches.len(), first.next), (1, Some(first.matches[0].at)), "paged");
}

#[test]
fn a_subscriber_of_2_2_gets_documents_without_items() {
    // Client.md "Versions": items are new arms of a oneof a 2.2 reader cannot skip, so it gets
    // snapshot pages and deltas without them, every other change intact.
    use console_platform::ipc::blocking;
    use console_protocol::client::{V2_2, pb};
    use console_protocol::common::codec;
    use console_protocol::common::handshake::{ClientKind, hello};
    use console_protocol::common::pb::document_change::Change;

    let daemon = NotebookDaemon::start("older");
    let kernel = daemon.kernel_session();
    let (cell, run) = (CellId::new(), RunId::new());
    daemon.change(|d| d.append_command(cell, run, kernel, "show".into(), RunOrigin::User)).unwrap();
    daemon.change(|d| d.start_run(run, 1, Timestamp(1), None, true, 0)).unwrap();
    let item = |text: &str| {
        let item = OutputItem {
            id: ItemId::new(),
            target: OutputSource::Run(run),
            kind: "console.text".into(),
            schema_version: 1,
            fallback_preview: text.into(),
            fallback_bytes: text.len() as u64,
            state: ItemState::Ok,
            payload_bytes: 2,
            assets: Vec::new(),
            provenance: Provenance { kernel_session: kernel, run: Some(run), producer_pid: None },
            created_at: Timestamp(2),
        };
        let content =
            ItemContent { item: item.id, payload: "{}".into(), fallback_text: text.into() };
        (item, content)
    };
    let (before, content) = item("before");
    daemon.add_item(before, content).unwrap();

    let stream = blocking::connect(daemon.channel()).unwrap();
    let mut writer = blocking::FrameWriter::new(stream.try_clone().unwrap(), codec());
    let mut reader = blocking::FrameReader::new(stream, codec());
    let mut send = |request_id: u64, body: crate::Request| {
        let message = pb::ClientMessage { request_id, operation_id: Vec::new(), body: Some(body) };
        writer.write(&message).unwrap();
    };
    let mut read = || reader.read::<pb::ServerMessage>().unwrap().expect("a frame").body.unwrap();
    send(1, crate::Request::Hello(hello(ClientKind::Gui, "0.2.0", &[V2_2], &[])));
    let crate::client::Answer::HelloAck(ack) = read() else { panic!("an acknowledgement") };
    let negotiated: Option<console_protocol::ProtocolVersion> = ack.negotiated.map(Into::into);
    assert_eq!(negotiated, Some(V2_2));
    let document = console_protocol::common::WireId::to_wire(daemon.document().id());
    let subscribe = pb::SubscribeDocument { document, resume_after: None };
    send(2, crate::Request::SubscribeDocument(subscribe));
    assert!(matches!(read(), crate::client::Answer::DocumentSubscribed(_)));
    loop {
        let crate::client::Answer::SnapshotPage(page) = read() else { panic!("a page") };
        assert!(page.items.is_empty(), "a page without items");
        if !page.more {
            break;
        }
    }
    let (after, content) = item("after");
    daemon.add_item(after, content).unwrap();
    let crate::client::Answer::Delta(delta) = read() else { panic!("a delta") };
    let changes: Vec<&Change> = delta.changes.iter().filter_map(|c| c.change.as_ref()).collect();
    assert!(matches!(changes.as_slice(), [Change::RunUpdated(_)]), "the run alone: {changes:?}");
    // A stream message of 2.3 never reaches it.
    send(3, crate::Request::SubscribeKernelSessions(pb::SubscribeKernelSessions {}));
    assert!(matches!(read(), crate::client::Answer::Done(_)));
    daemon.remove_kernel_session(kernel);
    send(4, crate::Request::DaemonStatus(pb::DaemonStatus {}));
    assert!(
        matches!(read(), crate::client::Answer::DaemonStatus(_)),
        "no kernel_session_removed first"
    );
}

#[test]
fn a_setting_that_decides_an_open_question_settles_it() {
    // Spec §12.2; plan decision 1f: Settle on a setting change.
    let daemon = NotebookDaemon::start("settle");
    let client = daemon.connect().unwrap();
    let events = client.events();
    let document = daemon.document();
    client.subscribe_document(document.id(), None).unwrap();
    snapshot(&events);
    let workspace = daemon.workspace().id;
    let settings = client.get_workspace_settings(workspace).unwrap();
    assert_eq!((settings.revision, settings.clipboard), (0, ClipboardPolicy::Ask));
    let kernel = daemon.kernel_session();
    let write = ClipboardWrite { run: None, clipboard: true, primary: false, text: "k".into() };
    daemon.clipboard_write(kernel, write.clone());
    let asking =
        ClipboardRequest { kernel_session: kernel, surface: document.surface(), write, ask: true };
    assert_eq!(next(&events), StreamMessage::Clipboard(asking));

    let denied = client.set_workspace_settings(workspace, 0, ClipboardPolicy::Deny).unwrap();
    assert_eq!((denied.revision, denied.clipboard), (1, ClipboardPolicy::Deny));
    let settled = ClipboardSettled { kernel_session: kernel, verdict: ClipboardVerdict::Deny };
    assert_eq!(next(&events), StreamMessage::ClipboardSettled(settled), "the prompt closes");
    assert_eq!(daemon.clipboard_verdict(kernel), ClipboardVerdict::Deny);
    let stale = client.set_workspace_settings(workspace, 0, ClipboardPolicy::Allow);
    assert_eq!(code(stale), Some(ErrorCode::StaleRevision));

    // Back to Ask, the next write asks again; a setting of Allow then delivers the question's
    // own write to the one writer (here the only client), before the prompt closes.
    client.set_workspace_settings(workspace, 1, ClipboardPolicy::Ask).unwrap();
    let question = ClipboardWrite { run: None, clipboard: true, primary: false, text: "q".into() };
    daemon.clipboard_write(kernel, question.clone());
    let surface = document.surface();
    let request = |ask: bool| ClipboardRequest {
        kernel_session: kernel,
        surface,
        write: question.clone(),
        ask,
    };
    assert_eq!(next(&events), StreamMessage::Clipboard(request(true)));
    client.set_workspace_settings(workspace, 2, ClipboardPolicy::Allow).unwrap();
    assert_eq!(next(&events), StreamMessage::Clipboard(request(false)), "the question's write");
    let allowed = ClipboardSettled { kernel_session: kernel, verdict: ClipboardVerdict::Allow };
    assert_eq!(next(&events), StreamMessage::ClipboardSettled(allowed));
    let other = client.get_workspace_settings(console_domain::ids::WorkspaceId::new());
    assert_eq!(code(other), Some(ErrorCode::NotFound));
}

#[test]
fn the_workbench_stream_resumes_or_starts_afresh() {
    // Plan decision 1g: events with sequence numbers; resume after the last one applied.
    let daemon = NotebookDaemon::start("wbstream");
    let client = daemon.connect().unwrap();
    let events = client.events();
    let subscribed = client.subscribe_workbench(None).unwrap();
    assert_eq!((subscribed.resumed, subscribed.seq), (false, 0));
    let (profiles, _) = client.list_profiles_and_default().unwrap();
    let wsl = Profile {
        id: ProfileId::new(),
        name: "Ubuntu (WSL)".into(),
        launch: LaunchSpec {
            env: ExecEnv::Wsl { distro: "Ubuntu".into() },
            program: "bash".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        },
    };
    daemon.set_detected_profiles(vec![profiles[0].clone(), wsl.clone()]);
    let detected = client.detect_profiles().unwrap();
    assert_eq!((detected.added, detected.changed), (vec![wsl.id], Vec::new()));
    client.set_default_profile(wsl.id).unwrap();
    let first = next(&events);
    let second = next(&events);
    let (StreamMessage::Workbench(first), StreamMessage::Workbench(second)) = (first, second)
    else {
        panic!("two workbench events")
    };
    assert_eq!((first.seq, first.change.clone()), (1, WorkbenchChange::Profile(wsl.clone())));
    assert_eq!((second.seq, second.change), (2, WorkbenchChange::DefaultProfile(Some(wsl.id))));
    assert_eq!(client.list_profiles_and_default().unwrap().1, Some(wsl.id));
    assert_eq!(code(client.set_default_profile(ProfileId::new())), Some(ErrorCode::NotFound));

    // Another connection resumes after the first event, or starts afresh after an unknown one.
    let again = daemon.connect().unwrap();
    let again_events = again.events();
    let resumed = again.subscribe_workbench(Some(1)).unwrap();
    assert_eq!((resumed.resumed, resumed.seq), (true, 1));
    let StreamMessage::Workbench(event) = next(&again_events) else { panic!("the second event") };
    assert_eq!(event.seq, 2);
    let afresh = again.subscribe_workbench(Some(99)).unwrap();
    assert_eq!((afresh.resumed, afresh.seq), (false, 2));
    again.unsubscribe_workbench().unwrap();
}

#[test]
fn paths_and_links_follow_the_stand_ins_rules() {
    // Spec §13.4; Scenario Q: `C:\src\app\file.txt` is `/mnt/c/src/app/file.txt` in WSL2.
    let daemon = NotebookDaemon::start("paths");
    let client = daemon.connect().unwrap();
    let windows = EnvPath::Host(PathBuf::from(r"C:\src\app\file.txt"));
    let ubuntu = ExecEnv::Wsl { distro: "Ubuntu".into() };
    let inside = client.translate_path(&windows, &ubuntu).unwrap();
    let mounted = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c/src/app/file.txt".into() };
    assert_eq!(inside, mounted);
    let back = client.translate_path(&mounted, &ExecEnv::Host).unwrap();
    assert_eq!(
        back,
        EnvPath::Host(PathBuf::from(r"\\wsl.localhost\Ubuntu\mnt\c\src\app\file.txt"))
    );
    // Only absolute paths: a relative or option-like one never reaches an agent.
    for relative in ["notes.md", "-u", r"..\x"] {
        let relative = EnvPath::Host(PathBuf::from(relative));
        assert_eq!(code(client.translate_path(&relative, &ubuntu)), Some(ErrorCode::Unsupported));
    }
    let kernel = daemon.kernel_session();
    let link = client.resolve_link(kernel, "file://localhost/C:/src/app/file.txt").unwrap();
    assert_eq!(link.host_path, EnvPath::Host(PathBuf::from("C:/src/app/file.txt")));
    let remote = client.resolve_link(kernel, "file://elsewhere/etc/passwd");
    assert_eq!(code(remote), Some(ErrorCode::Unsupported));
    let refused = client.resolve_link(kernel, "https://example.com/");
    assert_eq!(code(refused), Some(ErrorCode::Unsupported), "refused before it is sent");
    // Spec §12.2: a network or device path is never answered as a local file, however the URI
    // spells it (four slashes, percent-encoded backslashes or slashes, a device prefix).
    for network in [
        "file:////evil/share/doc.pdf",
        "file:///%5C%5Cevil%5Cshare%5Cdoc.pdf",
        "file://localhost//evil/share/doc.pdf",
        "file:///%2F%2Fevil/share/doc.pdf",
        "file:///%5C%2Fevil/share",
        "file:///%5C%5C%3F%5CUNC%5Cevil%5Cshare%5Cdoc.pdf",
        "file:///%5C%5C.%5Cpipe%5Cx",
        "file://///evil/share",
    ] {
        assert_eq!(
            code(client.resolve_link(kernel, network)),
            Some(ErrorCode::Unsupported),
            "{network}"
        );
    }
    // A WSL2 kernel's files open through `\\wsl.localhost\<its distribution>`.
    let wsl = KernelSessionInfo {
        id: console_domain::ids::KernelSessionId::new(),
        surface: daemon.document().surface(),
        launch: LaunchSpec {
            env: ubuntu.clone(),
            program: "bash".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        },
        level: KernelLevel::Full,
        state: KernelState::Idle,
        size: TerminalSize::new(80, 24).unwrap(),
        cwd: None,
        fallback_run: None,
        wsl: None,
    };
    daemon.kernel_session_changed(wsl.clone());
    let inside = client.resolve_link(wsl.id, "file:///home/dev/notes.md").unwrap();
    assert_eq!(
        inside.host_path,
        EnvPath::Host(PathBuf::from(r"\\wsl.localhost\Ubuntu\home\dev\notes.md"))
    );
}

#[test]
fn kernel_status_tells_each_client_who_typed_and_which_sessions_went() {
    // Spec §4.6 "another client typed into the session in the last 10 s"; plan decision 1g:
    // kernel-session subscribers are told when a deleted surface's sessions go.
    let daemon = NotebookDaemon::start("typed");
    let (typist, watcher) = (daemon.connect().unwrap(), daemon.connect().unwrap());
    let (typist_events, watcher_events) = (typist.events(), watcher.events());
    let info = KernelSessionInfo {
        id: daemon.kernel_session(),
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
        state: KernelState::Idle,
        size: TerminalSize::new(80, 24).unwrap(),
        cwd: None,
        fallback_run: None,
        wsl: None,
    };
    daemon.kernel_session_changed(info.clone());
    for client in [&typist, &watcher] {
        client.subscribe_kernel_sessions().unwrap();
    }
    let quiet = KernelSessionChange { info: info.clone(), last_input: None };
    assert_eq!(next(&typist_events), StreamMessage::KernelSession(Box::new(quiet.clone())));
    assert_eq!(next(&watcher_events), StreamMessage::KernelSession(Box::new(quiet)));
    let run = typist.submit_command(daemon.document().id(), "python").unwrap().id;
    daemon.change(|d| d.start_run(run, 1, Timestamp(1), None, true, 0)).unwrap();
    typist.input(run, &InputEvent::Text("1+1".into())).unwrap();
    let typed = |events: &EventReceiver| match next(events) {
        StreamMessage::KernelSession(change) => change.last_input.expect("the last input"),
        other => panic!("{other:?}"),
    };
    assert!(typed(&typist_events).here, "this client typed");
    let seen = typed(&watcher_events);
    assert!(!seen.here && seen.another_client_typed(seen.at), "another client typed");
    // Typing on does not report again within the interval.
    typist.input(run, &InputEvent::Text("2".into())).unwrap();
    daemon.remove_kernel_session(info.id);
    assert_eq!(next(&watcher_events), StreamMessage::KernelSessionRemoved(info.id));
    assert_eq!(next(&typist_events), StreamMessage::KernelSessionRemoved(info.id));
}

#[test]
fn the_daemon_names_its_build_and_hands_over_without_ending_a_kernel() {
    // Spec §6.8 "Daemon upgrade", *Keep it running*.
    let daemon = NotebookDaemon::start("handover");
    let client = daemon.connect().unwrap();
    let build = client.daemon().build.clone().expect("a build");
    assert_eq!(build.name, "fake-build");
    let status = client.daemon_status().unwrap();
    assert_eq!(
        (status.build.as_str(), status.build_installed_ms),
        ("fake-build", build.installed.0)
    );
    let stopping = client.hand_over_daemon().unwrap();
    assert!(stopping.ending_kernels.is_empty(), "no kernel ends");
}

#[test]
fn clear_output_removes_lines_and_items_together() {
    // Spec §3.10 "Clear output"; §10.3: the reason of the removal is told.
    let daemon = NotebookDaemon::start("clear");
    let client = daemon.connect().unwrap();
    let document = daemon.document().id();
    let run = client.submit_command(document, "ls").unwrap().id;
    daemon.change(|d| d.start_run(run, 1, Timestamp(1), None, true, 0)).unwrap();
    let line = console_domain::output::LogicalLine::segment(
        console_domain::output::StyledText::plain("a").unwrap(),
        1,
        false,
    );
    daemon.append_output(OutputSource::Run(run), vec![line.clone(), line]).unwrap();
    daemon.finish_run(run, RunStatus::Succeeded).unwrap();
    let kernel = daemon.kernel_session();
    let item = OutputItem {
        id: ItemId::new(),
        target: OutputSource::Run(run),
        kind: "console.text".into(),
        schema_version: 1,
        fallback_preview: "a".into(),
        fallback_bytes: 1,
        state: ItemState::Ok,
        payload_bytes: 2,
        assets: Vec::new(),
        provenance: Provenance { kernel_session: kernel, run: Some(run), producer_pid: None },
        created_at: Timestamp(2),
    };
    let content = ItemContent { item: item.id, payload: "{}".into(), fallback_text: "a".into() };
    daemon.add_item(item.clone(), content.clone()).unwrap();
    assert_eq!(client.fetch_item(item.id).unwrap(), content);
    let request = console_protocol::client::pb::ClearOutput {
        scope: Some(console_protocol::client::pb::clear_output::Scope::Run(
            console_protocol::common::WireId::to_wire(run),
        )),
    };
    client.request(crate::Request::ClearOutput(request)).unwrap();
    let output = daemon.document().run(run).unwrap().output;
    assert_eq!(output.first_line, 2);
    assert_eq!(output.removed, Some(console_domain::output::OutputRemoval::Cleared));
    assert!(daemon.document().item(item.id).is_none(), "the item went with the lines");
    assert_eq!(code(client.fetch_item(item.id)), Some(ErrorCode::NotFound), "and its content");
}
