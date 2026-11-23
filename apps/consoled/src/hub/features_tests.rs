//! Client protocol 2.3 through the hub and its store: the workbench stream (events after their
//! commit and before their reply, resume, a fresh start after a restart), workspace settings
//! across a restart, an imported runbook that runs nothing, a run batch whose rule survives a
//! restart, `kernel_session_removed`, the hand-over, profiles detected on demand, and the
//! build.

use console_domain::ids::DocumentId;
use console_platform::profiles::{DetectedProfile, Detection, ProfileSource, ShellFamily};

use super::*;

/// Every frame queued for the fixture's client now, as `(request ID, body)`.
fn frames(link: &mut ClientLink) -> Vec<(u64, Answer)> {
    let mut frames = Vec::new();
    while let Ok(queued) = link.frames.try_recv() {
        link.outlet.taken(&queued);
        frames.push((queued.frame.request_id, queued.frame.body.expect("a body")));
    }
    frames
}

/// The sequence numbers of the workbench events among `frames`, and where the reply to
/// `request_id` is among all of them.
fn events_and_reply(frames: &[(u64, Answer)], request_id: u64) -> (Vec<u64>, Option<usize>) {
    let events = frames
        .iter()
        .filter_map(|(_, body)| match body {
            Answer::WorkbenchEvent(event) => Some(event.seq),
            _ => None,
        })
        .collect();
    (events, frames.iter().position(|(id, _)| *id == request_id))
}

fn subscribe(resume_after: Option<u64>) -> Request {
    Request::SubscribeWorkbench(pb::SubscribeWorkbench { resume_after })
}

fn create_workspace(name: &str) -> Request {
    Request::CreateWorkspace(pb::CreateWorkspace { name: name.into(), roots: vec![] })
}

/// Client 2.3 "The workbench stream": an event follows the commit of its change and comes
/// before the reply to the request that made it; numbers grow by one; a subscriber that
/// resumes within the events kept gets the later ones again; a number beyond them starts
/// afresh (the client lists everything); after a restart, another daemon instance numbers
/// from 1 and a number of the old one starts afresh too.
#[tokio::test]
async fn the_workbench_stream_orders_events_before_replies_and_resumes() {
    let (dir, _) = seeded();
    let mut fx = Fixture::open(dir.path());
    let id = fx.send(subscribe(None), None).await;
    let fresh = Answer::WorkbenchSubscribed(pb::WorkbenchSubscribed { resumed: false, seq: 0 });
    assert_eq!(frames(&mut fx.link), [(id, fresh)]);

    let id = fx.send(create_workspace("W"), None).await;
    let got = frames(&mut fx.link);
    assert_eq!(events_and_reply(&got, id), (vec![1], Some(1)), "{got:?}");
    let Answer::Workspace(workspace) = &got[1].1 else { panic!("{got:?}") };
    let workspace = workspace.clone();
    let rename = Request::RenameWorkspace(pb::RenameWorkspace {
        workspace: workspace.id.clone(),
        expected_revision: workspace.revision,
        name: "Work".into(),
    });
    let id = fx.send(rename, None).await;
    assert_eq!(events_and_reply(&frames(&mut fx.link), id), (vec![2], Some(1)));
    let view = Request::CreateView(pb::CreateView {
        workspace: workspace.id.clone(),
        name: "Main".into(),
        layout: None,
    });
    let id = fx.send(view, None).await;
    let got = frames(&mut fx.link);
    assert_eq!(events_and_reply(&got, id), (vec![3, 4], Some(2)), "the view, then its workspace");
    let first = match &got[0].1 {
        Answer::WorkbenchEvent(event) => event.event.clone(),
        other => panic!("an event: {other:?}"),
    };
    assert!(matches!(first, Some(pb::workbench_event::Event::View(_))), "{first:?}");

    // Resumed within what is kept: the later events again.
    let id = fx.send(subscribe(Some(2)), None).await;
    let got = frames(&mut fx.link);
    let resumed = Answer::WorkbenchSubscribed(pb::WorkbenchSubscribed { resumed: true, seq: 2 });
    assert_eq!(got[0], (id, resumed));
    assert_eq!(events_and_reply(&got, id).0, [3, 4]);
    // Beyond what this daemon numbered: a fresh start at the last event.
    let id = fx.send(subscribe(Some(99)), None).await;
    let last = Answer::WorkbenchSubscribed(pb::WorkbenchSubscribed { resumed: false, seq: 4 });
    assert_eq!(frames(&mut fx.link), [(id, last)]);
    // A settings change is an event too; unsubscribed, nothing more comes.
    let settings = Request::SetWorkspaceSettings(pb::SetWorkspaceSettings {
        workspace: workspace.id.clone(),
        expected_revision: 0,
        clipboard: common_pb::ClipboardPolicy::Deny as i32,
    });
    let id = fx.send(settings, None).await;
    assert_eq!(events_and_reply(&frames(&mut fx.link), id), (vec![5], Some(1)));
    fx.send(Request::UnsubscribeWorkbench(pb::UnsubscribeWorkbench {}), None).await;
    frames(&mut fx.link);
    let id = fx.send(create_workspace("X"), None).await;
    assert_eq!(events_and_reply(&frames(&mut fx.link), id), (vec![], Some(0)));
    fx.close();

    // Another daemon instance: numbers start again, an old number means a fresh start, and
    // the client lists what exists.
    let mut fx = Fixture::open(dir.path());
    let id = fx.send(subscribe(Some(2)), None).await;
    assert_eq!(frames(&mut fx.link), [(id, fresh_at(0))]);
    let list = Request::ListWorkspaces(pb::ListWorkspaces { after: Vec::new(), limit: 0 });
    let Answer::Workspaces(listed) = fx.call(list).await else { panic!("workspaces") };
    assert!(listed.workspaces.iter().any(|w| w.id == workspace.id && w.name == "Work"));
    let id = fx.send(create_workspace("Y"), None).await;
    assert_eq!(events_and_reply(&frames(&mut fx.link), id), (vec![1], Some(1)));
    fx.close();
}

fn fresh_at(seq: u64) -> Answer {
    Answer::WorkbenchSubscribed(pb::WorkbenchSubscribed { resumed: false, seq })
}

/// A subscriber that falls behind the events kept is told `OVERRUN` and its subscription ends;
/// it subscribes again.
#[test]
fn a_subscriber_behind_the_events_kept_is_overrun() {
    let mut stream = super::super::WorkbenchStream::default();
    assert_eq!(stream.subscribe(1, None).seq, 0);
    for _ in 0..=client::WORKBENCH_EVENTS_KEPT {
        stream.publish(console_protocol::client::WorkbenchChange::DefaultProfile(None));
    }
    let overrun = pb::Unsubscribed {
        target: Some(pb::unsubscribed::Target::Workbench(true)),
        reason: pb::UnsubscribedReason::Overrun as i32,
    };
    assert_eq!(stream.next(1), Some(Answer::Unsubscribed(overrun)));
    assert_eq!(stream.next(1), None, "the subscription ended");
    let last = client::WORKBENCH_EVENTS_KEPT as u64 + 1;
    let again = stream.subscribe(1, Some(0));
    assert!(!again.resumed && again.seq == last, "event 1 is no longer kept");
    let kept = stream.subscribe(1, Some(1));
    assert!(kept.resumed && kept.seq == 1, "from event 2 on, everything is kept");
    let Some(Answer::WorkbenchEvent(next)) = stream.next(1) else { panic!("an event") };
    assert_eq!(next.seq, 2);
}

/// The events kept are bounded by their bytes as well as by their count: a subscriber behind
/// them is overrun, a resume from before them starts afresh, one within them resumes.
#[test]
fn the_events_kept_are_bounded_by_bytes_too() {
    const BYTES: usize = 256;
    let mut stream =
        super::super::WorkbenchStream::with_limits(client::WORKBENCH_EVENTS_KEPT, BYTES);
    assert_eq!(stream.subscribe(1, None).seq, 0);
    for _ in 0..64 {
        let change =
            console_protocol::client::WorkbenchChange::DefaultProfile(Some(ProfileId::new()));
        stream.publish(change);
    }
    let kept = stream.kept_bytes();
    assert!(kept > 0 && kept <= BYTES, "{kept} bytes kept");
    assert!(matches!(stream.next(1), Some(Answer::Unsubscribed(_))), "event 1 is gone: overrun");
    let afresh = stream.subscribe(1, Some(1));
    assert!(!afresh.resumed && afresh.seq == 64, "{afresh:?}");
    let resumed = stream.subscribe(1, Some(63));
    assert!(resumed.resumed);
    let Some(Answer::WorkbenchEvent(last)) = stream.next(1) else { panic!("event 64") };
    assert_eq!(last.seq, 64);
    assert_eq!(stream.next(1), None);
}

/// Spec §10.6: a workspace's settings are stored with their revision and read back by the
/// next daemon.
#[tokio::test]
async fn workspace_settings_survive_a_restart() {
    let (dir, _) = seeded();
    let mut fx = Fixture::open(dir.path());
    let Answer::Workspace(workspace) = fx.call(create_workspace("W")).await else { panic!() };
    let get =
        Request::GetWorkspaceSettings(pb::GetWorkspaceSettings { workspace: workspace.id.clone() });
    let Answer::WorkspaceSettings(defaults) = fx.call(get.clone()).await else { panic!() };
    assert_eq!(
        (defaults.revision, defaults.clipboard),
        (0, common_pb::ClipboardPolicy::Ask as i32)
    );
    let set = |expected_revision, clipboard: common_pb::ClipboardPolicy| {
        Request::SetWorkspaceSettings(pb::SetWorkspaceSettings {
            workspace: workspace.id.clone(),
            expected_revision,
            clipboard: clipboard as i32,
        })
    };
    let Answer::WorkspaceSettings(set_to) = fx.call(set(0, common_pb::ClipboardPolicy::Deny)).await
    else {
        panic!()
    };
    assert_eq!(set_to.revision, 1);
    let Answer::Error(stale) = fx.call(set(0, common_pb::ClipboardPolicy::Allow)).await else {
        panic!()
    };
    assert_eq!(RemoteError::from(stale).code, ErrorCode::StaleRevision);
    fx.close();
    let mut fx = Fixture::open(dir.path());
    let Answer::WorkspaceSettings(kept) = fx.call(get).await else { panic!() };
    assert_eq!(kept, set_to, "kept across a restart");
    fx.close();
}

/// Spec §3.7: an imported runbook is a surface with its document, stored at once; nothing runs
/// and no kernel starts; the next daemon has it as imported.
#[tokio::test]
async fn an_imported_runbook_runs_nothing_and_is_kept() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let import = Request::ImportRunbook(pb::ImportRunbook {
        title: "deploy".into(),
        profile: profile.to_wire(),
        cells: vec![
            pb::RunbookCell {
                content: Some(pb::runbook_cell::Content::Markdown("# Deploy".into())),
            },
            pb::RunbookCell { content: Some(pb::runbook_cell::Content::Command("make".into())) },
        ],
    });
    let Answer::Surface(surface) = fx.call(import).await else { panic!("a surface") };
    assert!(fx.orders.try_recv().is_err(), "no kernel starts");
    fx.close();
    let fx = Fixture::open(dir.path());
    let notebook = fx.hub.core().unwrap().notebook();
    let surface = SurfaceId::from_wire(&surface.id).unwrap();
    let document = notebook.surfaces().find(|s| s.id == surface).expect("kept").document;
    let document = notebook.document(document).expect("its document");
    assert_eq!(document.cells().len(), 2);
    assert!(document.cells()[1].imported());
    assert_eq!(document.runs().count(), 0);
    fx.close();
}

/// A store with one Full-level profile.
fn seeded_full() -> (tempfile::TempDir, ProfileId) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
    let mut txn = store.begin().unwrap();
    txn.put_profile(&profile).unwrap();
    txn.commit().unwrap();
    (dir, profile.id)
}

/// Client 2.3 "Run batches": "Durable. The daemon stores the batch with its runs, so the rule
/// survives a daemon restart": the next daemon withdraws the rest when the run in progress
/// fails.
#[tokio::test]
async fn a_batch_keeps_its_rule_across_a_restart() {
    let (dir, profile) = seeded_full();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let kernel = running.kernel;
    let hello = HostEvent::KernelHello { level: KernelLevel::Full, cwd: None, wsl: None };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_event(kernel, 1, hello, 0, permit);
    fx.settle().await;
    let document = running.surface.document.clone();
    let mut cells = Vec::new();
    for text in ["one", "two", "three"] {
        let insert = Request::InsertCell(pb::InsertCell {
            document: document.clone(),
            after: cells.last().map(|(cell, _): &(Vec<u8>, u64)| cell.clone()).unwrap_or_default(),
            content: Some(pb::insert_cell::Content::Command(text.into())),
        });
        let Answer::Cell(cell) = fx.call(insert).await else { panic!("a cell") };
        cells.push((cell.id, cell.revision));
    }
    let batch = Request::RunCells(pb::RunCells {
        document: document.clone(),
        cells: cells
            .iter()
            .map(|(cell, revision)| pb::CellAtRevision {
                cell: cell.clone(),
                expected_revision: *revision,
            })
            .collect(),
        continue_on_failure: false,
    });
    let Answer::RunsQueued(queued) = fx.call(batch).await else { panic!("runs queued") };
    let runs = client::runs_queued(&queued).unwrap();
    let started = HostEvent::RunStarted {
        run: runs[0],
        at: Timestamp(5),
        cwd: None,
        type_ahead_discarded: 0,
    };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_event(kernel, 2, started, 0, permit);
    fx.settle().await;
    let stored = fx.store.read(|store| store.run_batches().unwrap()).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].runs, runs);
    fx.close();

    let mut fx = Fixture::open(dir.path());
    let batches = &fx.hub.core().unwrap().notebook().batches;
    assert!(batches.contains_key(&runs[0]), "the batch is read back");
    let status = HostStatus {
        kernel_session: kernel,
        launched: true,
        next_seq: 3,
        size: TerminalSize::new(80, 24).unwrap(),
        run: Some(runs[0]),
        last_input_seq: 0,
    };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_connected(kernel, &status, HOST, permit);
    fx.settle().await;
    let failed = HostEvent::RunFinished {
        run: runs[0],
        at: Timestamp(6),
        status: console_domain::run::RunStatus::Failed(1),
        cwd: None,
        interactive: false,
    };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.host_event(kernel, 3, failed, 0, permit);
    fx.settle().await;
    let notebook = fx.hub.core().unwrap().notebook();
    let doc = notebook.document(DocumentId::from_wire(&document).unwrap()).unwrap();
    assert!(doc.run(runs[1]).is_none() && doc.run(runs[2]).is_none(), "the rest is withdrawn");
    assert!(notebook.batches.is_empty());
    assert!(fx.store.read(|store| store.run_batches().unwrap()).await.unwrap().is_empty());
    fx.close();
}

/// Client 2.3: once the daemon no longer holds a deleted surface's kernel sessions, a
/// subscriber of 2.3 gets `kernel_session_removed` after the session's last change; one of 2.2
/// gets nothing of 2.3.
#[tokio::test]
async fn a_deleted_surfaces_kernel_sessions_are_removed_for_subscribers_of_2_3() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let running = shown_and_running(&mut fx, profile).await;
    let older = fx.hub.connection_opened().unwrap();
    let mut older_link = fx.hub.client_joined(older, client::V2_2);
    for conn in [fx.conn, older] {
        let subscribe = pb::ClientMessage {
            request_id: 900,
            operation_id: Vec::new(),
            body: Some(Request::SubscribeKernelSessions(pb::SubscribeKernelSessions {})),
        };
        assert_eq!(fx.hub.handle(conn, subscribe, None), Next::Continue);
    }
    frames(&mut fx.link);
    frames(&mut older_link);
    let deleted = fx.send(delete(&running, Some(running.kernel)), None).await;
    exits(&mut fx, running.kernel).await;
    fx.tick().await;
    let removed = |frames: &[(u64, Answer)]| {
        frames.iter().position(|(_, body)| matches!(body, Answer::KernelSessionRemoved(r) if r.kernel_session == running.kernel.to_wire()))
    };
    let changed = |frames: &[(u64, Answer)]| {
        frames.iter().rposition(|(_, body)| matches!(body, Answer::KernelSessionChanged(_)))
    };
    let got = frames(&mut fx.link);
    assert!(got.contains(&(deleted, Answer::Done(pb::Done {}))), "{got:?}");
    let at = removed(&got).expect("removed for a subscriber of 2.3");
    assert!(changed(&got).is_some_and(|last| last < at), "after the session's last change");
    let older_got = frames(&mut older_link);
    assert!(removed(&older_got).is_none() && changed(&older_got).is_some(), "{older_got:?}");
    fx.close();
}

/// Spec §6.8 *Keep it running* (client 2.3 `hand_over`): the daemon stops without ending any
/// kernel session and never `BUSY`; the reply names no kernel; with `force` it is refused.
#[tokio::test]
async fn a_hand_over_stops_the_daemon_and_ends_no_kernel() {
    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let mut running = shown_and_running(&mut fx, profile).await;
    let stop = |force| pb::ClientMessage {
        request_id: 77,
        operation_id: OperationId::new().to_bytes().to_vec(),
        body: Some(Request::StopDaemon(pb::StopDaemon { force, hand_over: true })),
    };
    let permit = fx.store.reserve().await.unwrap();
    assert_eq!(fx.hub.handle(fx.conn, stop(true), Some(permit)), Next::Continue);
    let refused = frames(&mut fx.link);
    assert!(
        matches!(&refused[..], [(77, Answer::Error(e))] if e.code == common_pb::ErrorCode::Unsupported as i32)
    );
    assert_eq!(fx.hub.stop_reason(), None);

    let permit = fx.store.reserve().await.unwrap();
    assert_eq!(fx.hub.handle(fx.conn, stop(false), Some(permit)), Next::Close);
    let stopping = Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() });
    assert_eq!(frames(&mut fx.link), [(77, stopping)]);
    assert_eq!(fx.hub.stop_reason(), Some(crate::hub::StopReason::HandOver));
    fx.settle().await;
    assert!(commands(&mut running.requests).is_empty(), "no kernel is told to end");
    assert_eq!(fx.hub.core().unwrap().notebook().live_kernels(), 1);
    fx.close();
}

/// Spec §10.6, F-040 (client 2.3 `detect_profiles`): detection runs off the hub (the executor),
/// another one meanwhile is `BUSY`, and the answer follows the stored profiles; the build the
/// daemon runs from is in `daemon_status`.
#[tokio::test]
async fn profiles_are_detected_on_demand_and_the_build_is_reported() {
    let (dir, _) = seeded();
    let mut fx = Fixture::open(dir.path());
    let detect = |request_id| pb::ClientMessage {
        request_id,
        operation_id: OperationId::new().to_bytes().to_vec(),
        body: Some(Request::DetectProfiles(pb::DetectProfiles {})),
    };
    let permit = fx.store.reserve().await.unwrap();
    assert_eq!(fx.hub.handle(fx.conn, detect(31), Some(permit)), Next::Continue);
    let detecting = match fx.orders.try_recv() {
        Ok(Order::DetectProfiles(detecting)) => detecting,
        other => panic!("a detection is ordered: {other:?}"),
    };
    assert!(frames(&mut fx.link).is_empty(), "answered once detected");
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.handle(fx.conn, detect(32), Some(permit));
    let busy = frames(&mut fx.link);
    assert!(
        matches!(&busy[..], [(32, Answer::Error(e))] if e.code == common_pb::ErrorCode::Busy as i32)
    );

    let found = DetectedProfile {
        id: "host:new".into(),
        name: "New shell".into(),
        family: ShellFamily::Other,
        source: ProfileSource::HostShell,
        launch: console_domain::LaunchSpec {
            env: ExecEnv::Host,
            program: "/bin/new".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
        },
        version: None,
        hidden: false,
        note: None,
    };
    let detection = Detection { profiles: vec![found], default_id: None, warnings: Vec::new() };
    let permit = fx.store.reserve().await.unwrap();
    fx.hub.profiles_detected(detecting, Some(&detection), Some(permit));
    fx.settle().await;
    let got = frames(&mut fx.link);
    let [(31, Answer::ProfilesDetected(detected))] = &got[..] else { panic!("{got:?}") };
    assert_eq!((detected.added.len(), detected.changed.len()), (1, 0));
    let stored = fx.store.read(|store| store.profiles().unwrap().len()).await.unwrap();
    assert_eq!(stored, 2, "stored before the answer");

    fx.hub.set_daemon_build(console_protocol::common::handshake::daemon_build("b-7", 1234));
    let Answer::DaemonStatus(status) = fx.call(Request::DaemonStatus(pb::DaemonStatus {})).await
    else {
        panic!("a status")
    };
    assert_eq!((status.build.as_str(), status.build_installed_ms), ("b-7", 1234));
    fx.close();
}

/// What two clients' frames say about the last input of `kernel`: per kernel session status
/// that carries one, whether it came from that client.
fn told_here(frames: &[(u64, Answer)], kernel: KernelSessionId) -> Vec<bool> {
    frames
        .iter()
        .filter_map(|(_, body)| match body {
            Answer::KernelSessionChanged(changed)
                if changed.kernel_session.as_ref().is_some_and(|k| k.id == kernel.to_wire())
                    && changed.last_input_at_ms.is_some() =>
            {
                Some(changed.last_input_here)
            }
            _ => None,
        })
        .collect()
}

/// Spec §4.6, §7.6, Scenario K (client 2.3 "Typing indicator"): two clients (two windows) type
/// into one live cell. Their input is numbered in one order, the order it arrived in, each event
/// once; every subscriber learns which client typed last, `here` only for that one; the size
/// follows the client that typed last, not the one that asked for a size last.
#[tokio::test]
async fn two_clients_typing_into_one_session_are_serialized_and_told_who_typed() {
    use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers};
    use console_domain::kernel::KernelState;

    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let mut running = shown_and_running(&mut fx, profile).await;
    let kernel = running.kernel;
    let state = fx.hub.core().unwrap().notebook().kernel(kernel).expect("live").session().state();
    let KernelState::Busy(run) = state else { panic!("the Raw-level kernel is {state:?}") };
    let (a, b) = (fx.conn, fx.hub.connection_opened().unwrap());
    let mut b_link = fx.hub.client_joined(b, client::CURRENT);
    for (conn, request_id) in [(a, 900), (b, 901)] {
        let subscribe = pb::ClientMessage {
            request_id,
            operation_id: Vec::new(),
            body: Some(Request::SubscribeKernelSessions(pb::SubscribeKernelSessions {})),
        };
        assert_eq!(fx.hub.handle(conn, subscribe, None), Next::Continue);
    }
    // Each window asks for the size of its own pane; the first is the authority at first.
    for (conn, cols, rows) in [(a, 100, 30), (b, 60, 20)] {
        let resize = pb::ClientMessage {
            request_id: 902,
            operation_id: OperationId::new().to_bytes().to_vec(),
            body: Some(Request::Resize(pb::Resize {
                kernel_session: kernel.to_wire(),
                size: Some(common_pb::TerminalSize { cols, rows }),
                claim_authority: false,
            })),
        };
        assert_eq!(fx.hub.handle(conn, resize, None), Next::Continue);
    }
    tokio::time::sleep(crate::serving::RESIZE_DEBOUNCE * 2).await;
    fx.tick().await;
    frames(&mut fx.link);
    frames(&mut b_link);
    let resized = |requests: &mut mpsc::UnboundedReceiver<HostRequest>| {
        commands(requests)
            .into_iter()
            .filter_map(|command| match command {
                HostCommand::Resize(size) => Some((size.cols(), size.rows())),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(resized(&mut running.requests), [(100, 30)], "the first to ask");

    let streams = [StreamId::new(), StreamId::new()];
    let mut counters = [0u64; 2];
    let mut typed = Vec::new();
    let keys = [(0, "a1"), (1, "b1"), (0, "a2"), (1, "b2"), (1, "b3"), (0, "a3")];
    for (request_id, (who, text)) in (1_001u64..).zip(keys) {
        counters[who] += 1;
        let key =
            OperationKey::Sequenced(SequencedId { stream: streams[who], counter: counters[who] });
        let event = common_pb::InputEvent::from(&InputEvent::Text(text.into()));
        let input = pb::Input { run: run.to_wire(), event: Some(event) };
        let frame = pb::ClientMessage {
            request_id,
            operation_id: key.to_wire(),
            body: Some(Request::Input(input)),
        };
        assert!(!fx.hub.needs_store_slot(&frame), "nothing is queued for the session");
        assert_eq!(fx.hub.handle([a, b][who], frame, None), Next::Continue);
        typed.push(text);
    }

    // One order across both clients, as they arrived, each event once.
    let mut inputs = Vec::new();
    let mut resizes = Vec::new();
    while let Ok(request) = running.requests.try_recv() {
        match request {
            HostRequest::Input { seq, event: InputEvent::Text(text), .. } => {
                inputs.push((seq, text))
            }
            HostRequest::Command(HostCommand::Resize(size)) => resizes.push(size),
            _ => {}
        }
    }
    let texts: Vec<&str> = inputs.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(texts, typed, "each event once, in the order it arrived");
    let seqs: Vec<u64> = inputs.iter().map(|(seq, _)| *seq).collect();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "one sequence: {seqs:?}");
    assert!(resizes.is_empty(), "debounced");

    // Every subscriber is told whenever the client that typed changed (a, b, a, b, a), each
    // with `here` for itself; b's second key in a row is not reported again.
    assert_eq!(told_here(&frames(&mut fx.link), kernel), [true, false, true, false, true]);
    assert_eq!(told_here(&frames(&mut b_link), kernel), [false, true, false, true, false]);

    // The size follows the client that typed last: a.
    tokio::time::sleep(crate::serving::RESIZE_DEBOUNCE * 2).await;
    fx.tick().await;
    assert_eq!(resized(&mut running.requests), Vec::<(u16, u16)>::new(), "a's size is in effect");
    let send = |hub: &mut Hub, who: usize, counter, request_id, event: InputEvent| {
        let key = OperationKey::Sequenced(SequencedId { stream: streams[who], counter });
        let event = common_pb::InputEvent::from(&event);
        let input = pb::Input { run: run.to_wire(), event: Some(event) };
        let frame = pb::ClientMessage {
            request_id,
            operation_id: key.to_wire(),
            body: Some(Request::Input(input)),
        };
        assert_eq!(hub.handle([a, b][who], frame, None), Next::Continue);
    };
    // b's window gets the focus back: a focus report is no typing, neither for the indicator
    // nor for the size.
    send(&mut fx.hub, 1, counters[1] + 1, 1_999, InputEvent::Focus(true));
    assert!(told_here(&frames(&mut fx.link), kernel).is_empty());
    assert!(told_here(&frames(&mut b_link), kernel).is_empty());
    tokio::time::sleep(crate::serving::RESIZE_DEBOUNCE * 2).await;
    fx.tick().await;
    assert_eq!(resized(&mut running.requests), Vec::<(u16, u16)>::new(), "still a's size");
    // b types once more: its size.
    send(&mut fx.hub, 1, counters[1] + 2, 2_000, InputEvent::Text("b4".into()));
    tokio::time::sleep(crate::serving::RESIZE_DEBOUNCE * 2).await;
    fx.tick().await;
    assert_eq!(resized(&mut running.requests), [(60, 20)], "b typed last");
    // Its typing, and then its size's status: each says that b typed last.
    let told = told_here(&frames(&mut b_link), kernel);
    assert!(!told.is_empty() && told.iter().all(|here| *here), "{told:?}");
    frames(&mut fx.link);
    // a's window lost the focus and releases a key still held (the Alt of Alt+Tab): no typing,
    // neither for the indicator nor for the size.
    let release = KeyEvent {
        key: Key::Char('a'),
        action: KeyAction::Release,
        modifiers: Modifiers::empty(),
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    };
    send(&mut fx.hub, 0, counters[0] + 1, 2_001, InputEvent::Key(release));
    assert!(told_here(&frames(&mut fx.link), kernel).is_empty());
    assert!(told_here(&frames(&mut b_link), kernel).is_empty());
    tokio::time::sleep(crate::serving::RESIZE_DEBOUNCE * 2).await;
    fx.tick().await;
    assert_eq!(resized(&mut running.requests), Vec::<(u16, u16)>::new(), "still b's size");
    fx.close();
}

/// Client.md "Paste", "Errors", "Typing indicator" (2.3): while one client's paste is open on a
/// kernel session, another client's input is `BUSY` with the reason `PASTE_OPEN` (none to a
/// client of 2.2), gets no number, and is taken when sent again after the paste ended; the
/// typing reports go to the clients of 2.3 only.
#[tokio::test]
async fn input_during_another_clients_paste_is_busy_with_its_reason() {
    use console_domain::input::{InputEvent, PastePart};
    use console_domain::kernel::KernelState;

    let (dir, profile) = seeded();
    let mut fx = Fixture::open(dir.path());
    let mut running = shown_and_running(&mut fx, profile).await;
    let kernel = running.kernel;
    let state = fx.hub.core().unwrap().notebook().kernel(kernel).expect("live").session().state();
    let KernelState::Busy(run) = state else { panic!("the Raw-level kernel is {state:?}") };
    let a = fx.conn;
    let b = fx.hub.connection_opened().unwrap();
    let old = fx.hub.connection_opened().unwrap();
    let mut b_link = fx.hub.client_joined(b, client::CURRENT);
    let mut old_link = fx.hub.client_joined(old, client::V2_2);
    for (conn, request_id) in [(a, 900), (b, 901), (old, 902)] {
        let subscribe = pb::ClientMessage {
            request_id,
            operation_id: Vec::new(),
            body: Some(Request::SubscribeKernelSessions(pb::SubscribeKernelSessions {})),
        };
        assert_eq!(fx.hub.handle(conn, subscribe, None), Next::Continue);
    }
    frames(&mut fx.link);
    frames(&mut b_link);
    frames(&mut old_link);

    let streams = [StreamId::new(), StreamId::new(), StreamId::new()];
    let mut counters = [0u64; 3];
    let mut send = |hub: &mut Hub, who: usize, request_id: u64, event: InputEvent| {
        counters[who] += 1;
        let key =
            OperationKey::Sequenced(SequencedId { stream: streams[who], counter: counters[who] });
        let input = pb::Input { run: run.to_wire(), event: Some((&event).into()) };
        let frame = pb::ClientMessage {
            request_id,
            operation_id: key.to_wire(),
            body: Some(Request::Input(input)),
        };
        assert_eq!(hub.handle([a, b, old][who], frame, None), Next::Continue);
    };
    let refusal = |frames: &[(u64, Answer)], request_id: u64| {
        frames.iter().find_map(|(id, body)| match body {
            Answer::Error(error) if *id == request_id => Some((error.code, error.reason)),
            _ => None,
        })
    };
    let busy = common_pb::ErrorCode::Busy as i32;
    let paste_open = common_pb::ErrorReason::PasteOpen as i32;

    // a pastes in two parts (as a paste of more than 256 KiB is sent); b and the client of 2.2
    // type meanwhile.
    let part = |text: &str, first, last| PastePart { text: text.to_owned(), first, last };
    send(&mut fx.hub, 0, 1, InputEvent::Paste(part("p1", true, false)));
    send(&mut fx.hub, 1, 2, InputEvent::Text("l".into()));
    send(&mut fx.hub, 2, 3, InputEvent::Text("x".into()));
    assert_eq!(refusal(&frames(&mut b_link), 2), Some((busy, paste_open)), "with its reason");
    let old_frames = frames(&mut old_link);
    assert_eq!(refusal(&old_frames, 3), Some((busy, 0)), "no reason before 2.3");
    assert!(told_here(&old_frames, kernel).is_empty(), "no typing report before 2.3");
    send(&mut fx.hub, 0, 4, InputEvent::Paste(part("p2", false, true)));
    // b sends the refused key again: taken now, after the paste.
    send(&mut fx.hub, 1, 5, InputEvent::Text("l".into()));
    assert!(refusal(&frames(&mut b_link), 5).is_none());

    let mut inputs = Vec::new();
    while let Ok(request) = running.requests.try_recv() {
        if let HostRequest::Input { seq, event, .. } = request {
            inputs.push((seq, event));
        }
    }
    let events: Vec<&InputEvent> = inputs.iter().map(|(_, event)| event).collect();
    assert_eq!(
        events,
        [
            &InputEvent::Paste(part("p1", true, false)),
            &InputEvent::Paste(part("p2", false, true)),
            &InputEvent::Text("l".into()),
        ],
        "the refused inputs got no number; the one sent again comes once, after the paste"
    );
    let seqs: Vec<u64> = inputs.iter().map(|(seq, _)| *seq).collect();
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1), "no gap: {seqs:?}");
    assert!(told_here(&frames(&mut fx.link), kernel).contains(&true), "a is told it typed");
    assert!(told_here(&frames(&mut old_link), kernel).is_empty());
    fx.close();
}
