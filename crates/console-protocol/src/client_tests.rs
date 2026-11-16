//! Tests for the client protocol: one answer per request, operation IDs on mutating requests,
//! versions, and document synchronization on the wire (spec §7.2, §7.4, §7.5).

use console_domain::document::{Document, NewCell, Snapshot};
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use prost::Message;

use super::*;
use crate::common::handshake::{accept_hello, hello};
use crate::version::negotiate;

fn every_request() -> Vec<Request> {
    vec![
        Request::Hello(Default::default()),
        Request::ListWorkspaces(Default::default()),
        Request::ListViews(Default::default()),
        Request::ListSurfaces(Default::default()),
        Request::ListKernelSessions(Default::default()),
        Request::ListProfiles(Default::default()),
        Request::GetPaneDraft(Default::default()),
        Request::CreateWorkspace(Default::default()),
        Request::RenameWorkspace(Default::default()),
        Request::DeleteWorkspace(Default::default()),
        Request::CreateView(Default::default()),
        Request::RenameView(Default::default()),
        Request::CloseView(Default::default()),
        Request::ApplyLayout(Default::default()),
        Request::SetPaneState(Default::default()),
        Request::CreateSurface(Default::default()),
        Request::RenameSurface(Default::default()),
        Request::DeleteSurface(Default::default()),
        Request::ReopenView(Default::default()),
        Request::InsertCell(Default::default()),
        Request::EditCell(Default::default()),
        Request::MoveCell(Default::default()),
        Request::DeleteCell(Default::default()),
        Request::SubmitCommand(Default::default()),
        Request::RunCell(Default::default()),
        Request::InterruptRun(Default::default()),
        Request::CancelRun(Default::default()),
        Request::ClearOutput(Default::default()),
        Request::StartKernel(Default::default()),
        Request::RestartKernel(Default::default()),
        Request::EndKernel(Default::default()),
        Request::Resize(Default::default()),
        Request::Input(Default::default()),
        Request::SubscribeDocument(Default::default()),
        Request::UnsubscribeDocument(Default::default()),
        Request::SubscribeScreen(Default::default()),
        Request::UnsubscribeScreen(Default::default()),
        Request::SubscribeKernelSessions(Default::default()),
        Request::UnsubscribeKernelSessions(Default::default()),
        Request::FetchOutput(Default::default()),
        Request::DaemonStatus(Default::default()),
        Request::StopDaemon(Default::default()),
    ]
}

fn every_answer() -> Vec<Answer> {
    vec![
        Answer::Error(Default::default()),
        Answer::HelloAck(Default::default()),
        Answer::Done(Default::default()),
        Answer::Workspaces(Default::default()),
        Answer::Views(Default::default()),
        Answer::Surfaces(Default::default()),
        Answer::KernelSessions(Default::default()),
        Answer::Profiles(Default::default()),
        Answer::Workspace(Default::default()),
        Answer::View(Default::default()),
        Answer::Surface(Default::default()),
        Answer::Cell(Default::default()),
        Answer::Run(Default::default()),
        Answer::KernelSession(Default::default()),
        Answer::Size(Default::default()),
        Answer::InputAccepted(Default::default()),
        Answer::DocumentSubscribed(Default::default()),
        Answer::OutputLines(Default::default()),
        Answer::DaemonStatus(Default::default()),
        Answer::DaemonStopping(Default::default()),
        Answer::PaneDraft(Default::default()),
        Answer::SnapshotPage(Default::default()),
        Answer::Delta(Default::default()),
        Answer::Screen(Default::default()),
        Answer::KernelSessionChanged(Default::default()),
        Answer::Unsubscribed(Default::default()),
    ]
}

#[test]
fn every_request_has_exactly_one_kind_of_reply_or_an_error() {
    // Spec §7.5: every request gets exactly one answer, a reply or a typed error.
    let answers_list = every_answer();
    for request in every_request() {
        let valid: Vec<&Answer> = answers_list.iter().filter(|a| answers(&request, a)).collect();
        match expected_reply(&request) {
            None => assert!(matches!(request, Request::Hello(_))),
            Some(reply) => {
                assert_eq!(valid.len(), 2, "{request:?}: its reply and an error");
                assert!(valid.iter().any(|a| matches!(a, Answer::Error(_))));
                assert!(valid.iter().any(|a| reply_kind(a) == Some(reply)));
            }
        }
    }
    // Stream messages and the handshake are never replies.
    for answer in &answers_list {
        let stream = matches!(
            answer,
            Answer::SnapshotPage(_)
                | Answer::Delta(_)
                | Answer::Screen(_)
                | Answer::KernelSessionChanged(_)
                | Answer::Unsubscribed(_)
        );
        if stream || matches!(answer, Answer::HelloAck(_) | Answer::Error(_)) {
            assert_eq!(reply_kind(answer), None);
        }
    }
}

#[test]
fn mutating_requests_and_only_they_carry_an_operation_id() {
    // Spec §7.5: mutating requests carry an operation ID.
    let mutating: Vec<bool> = every_request().iter().map(is_mutating).collect();
    assert_eq!(mutating.iter().filter(|m| **m).count(), 27);
    assert!(is_mutating(&Request::ReopenView(Default::default())));
    assert_eq!(expected_reply(&Request::ReopenView(Default::default())), Some(Reply::View));
    assert!(is_mutating(&Request::StopDaemon(Default::default())));
    assert!(!is_mutating(&Request::DaemonStatus(Default::default())));
    assert!(is_mutating(&Request::SetPaneState(Default::default())));
    assert!(is_mutating(&Request::Input(Default::default())), "typing twice must be impossible");
    assert!(!is_mutating(&Request::FetchOutput(Default::default())));

    let op = OperationId::new();
    let message = |body: Request, op: Vec<u8>| pb::ClientMessage {
        request_id: 7,
        operation_id: op,
        body: Some(body),
    };
    let insert = Request::InsertCell(Default::default());
    assert_eq!(check_request(&message(insert.clone(), op.to_bytes().to_vec())), Ok(Some(op)));
    let refused = check_request(&message(insert.clone(), Vec::new())).unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unsupported);
    assert!(check_request(&message(insert, vec![1; 15])).is_err());
    let fetch = Request::FetchOutput(Default::default());
    assert_eq!(check_request(&message(fetch.clone(), Vec::new())), Ok(None));
    assert!(check_request(&message(fetch, op.to_bytes().to_vec())).is_err());
}

#[test]
fn malformed_envelopes_are_refused() {
    let zero = pb::ClientMessage {
        request_id: 0,
        operation_id: Vec::new(),
        body: Some(Request::ListProfiles(Default::default())),
    };
    assert!(check_request(&zero).is_err());
    let empty = pb::ClientMessage { request_id: 1, operation_id: Vec::new(), body: None };
    assert!(check_request(&empty).is_err());
    let late_hello = pb::ClientMessage {
        request_id: 1,
        operation_id: Vec::new(),
        body: Some(Request::Hello(Default::default())),
    };
    assert!(check_request(&late_hello).is_err());
}

#[test]
fn client_and_daemon_of_this_build_agree_and_accept_their_kinds() {
    assert_eq!(negotiate(CLIENT_SUPPORTED, DAEMON_SUPPORTED), Ok(CURRENT));
    assert_eq!(CURRENT.major, 2);
    for kind in ACCEPTED_KINDS {
        assert!(
            accept_hello(
                &hello(*kind, "0.1.0", CLIENT_SUPPORTED, &[]),
                DAEMON_SUPPORTED,
                ACCEPTED_KINDS
            )
            .is_ok()
        );
    }
    let host = hello(ClientKind::Host, "0.1.0", CLIENT_SUPPORTED, &[]);
    assert!(accept_hello(&host, DAEMON_SUPPORTED, ACCEPTED_KINDS).is_err());
    assert_eq!(IDEMPOTENCY_WINDOW.as_secs(), 300);
}

#[test]
fn daemon_control_and_pane_state_have_their_replies() {
    // Spec §6.1 `console daemon status|stop`, F-044.
    assert_eq!(
        expected_reply(&Request::DaemonStatus(Default::default())),
        Some(Reply::DaemonStatus)
    );
    assert_eq!(
        expected_reply(&Request::StopDaemon(Default::default())),
        Some(Reply::DaemonStopping)
    );
    // Pane state is outside the view's revision: its reply carries no view. The draft is a
    // separate record, read on its own.
    assert_eq!(expected_reply(&Request::SetPaneState(Default::default())), Some(Reply::Done));
    assert_eq!(expected_reply(&Request::GetPaneDraft(Default::default())), Some(Reply::PaneDraft));
    assert!(!is_mutating(&Request::GetPaneDraft(Default::default())));
    // The kernel-session list streams after the reply, one session per frame.
    assert_eq!(
        expected_reply(&Request::SubscribeKernelSessions(Default::default())),
        Some(Reply::Done)
    );
    let status = pb::DaemonStatusReply {
        daemon_version: "0.2.0".into(),
        channel: "dev".into(),
        instance_id: vec![7; 16],
        uptime_ms: 1_000,
        clients: 2,
        kernel_sessions: 3,
    };
    let answer = Answer::DaemonStatus(status.clone());
    assert!(answers(&Request::DaemonStatus(Default::default()), &answer));
    assert_eq!(pb::DaemonStatusReply::decode(status.encode_to_vec().as_slice()).unwrap(), status);
}

#[test]
fn list_pages_fit_their_budget_and_never_come_back_empty() {
    // Spec §7.2: every reply fits one frame. Items are bounded; pages stop at a budget.
    let item = |n: usize| crate::common::pb::Surface { title: "s".repeat(n), ..Default::default() };
    let items: Vec<_> = (0..100).map(|_| item(1_000)).collect();
    let (page, more) = take_page(items.clone(), 0, 10_000);
    assert!(more);
    assert!(!page.is_empty() && page.len() < 10, "{} items", page.len());
    let (page, more) = take_page(items.clone(), 5, 1 << 20);
    assert_eq!((page.len(), more), (5, true));
    let (page, more) = take_page(items, 0, 1 << 20);
    assert_eq!((page.len(), more), (100, false));
    let (page, more) = take_page(vec![item(50_000)], 0, 100);
    assert_eq!((page.len(), more), (1, false), "one item always goes out");
    let (page, more) = take_page(Vec::<crate::common::pb::Surface>::new(), 0, 100);
    assert!(page.is_empty() && !more);
}

#[test]
fn a_layout_is_checked_before_it_is_sent_and_the_deepest_one_decodes() {
    use console_domain::ids::{ViewId, WorkspaceId};
    use console_domain::limits::MAX_LAYOUT_DEPTH;
    use console_domain::workspace::{Edge, LayoutError, LayoutNode, Pane, View};
    // The deepest layout the cap allows: splits alternating axis, each inside the last.
    let first = Pane::new(SurfaceId::new());
    let mut layout = LayoutNode::single(first.clone());
    let mut target = first.id;
    for i in 0..MAX_LAYOUT_DEPTH {
        let next = Pane::new(SurfaceId::new());
        let edge = if i.is_multiple_of(2) { Edge::Right } else { Edge::Bottom };
        layout.split(target, edge, next.clone()).unwrap();
        target = next.id;
    }
    let view_id = ViewId::new();
    let request = apply_layout_request(view_id, 3, Some(&layout)).unwrap();
    assert_eq!(request.expected_revision, 3);

    // It decodes inside the deepest message that carries it: a `views` reply.
    let view = View::new(view_id, WorkspaceId::new(), "deep".into(), Some(layout.clone())).unwrap();
    let reply = pb::ServerMessage {
        request_id: 9,
        body: Some(Answer::Views(pb::Views {
            views: vec![crate::common::pb::View::from(&view)],
            more: false,
        })),
    };
    let decoded = pb::ServerMessage::decode(reply.encode_to_vec().as_slice()).unwrap();
    let Some(Answer::Views(views)) = decoded.body else { panic!("not a views reply") };
    assert_eq!(View::try_from(views.views[0].clone()).unwrap(), view);

    // One level more is refused before it is sent.
    let mut deeper = layout;
    let edge = if MAX_LAYOUT_DEPTH.is_multiple_of(2) { Edge::Right } else { Edge::Bottom };
    deeper.split(target, edge, Pane::new(SurfaceId::new())).unwrap();
    assert_eq!(
        apply_layout_request(view_id, 3, Some(&deeper)),
        Err(LayoutError::Invalid("splits nested too deeply"))
    );
    assert!(apply_layout_request(view_id, 3, None).is_ok(), "a view with no panes");

    // Why the cap exists: far deeper nesting does not decode at all.
    let mut node = crate::common::pb::LayoutNode {
        node: Some(crate::common::pb::layout_node::Node::Pane(crate::common::pb::Pane::default())),
    };
    for _ in 0..40 {
        let split = crate::common::pb::Split {
            axis: crate::common::pb::Axis::Horizontal as i32,
            children: vec![crate::common::pb::SplitChild { weight: 1.0, node: Some(node) }],
        };
        node = crate::common::pb::LayoutNode {
            node: Some(crate::common::pb::layout_node::Node::Split(split)),
        };
    }
    let too_deep = crate::common::pb::View { layout: Some(node), ..Default::default() };
    assert!(crate::common::pb::View::decode(too_deep.encode_to_vec().as_slice()).is_err());
}

fn busy_document() -> (Document, Vec<Delta>) {
    let mut doc = Document::new(DocumentId::new(), SurfaceId::new());
    let kernel = KernelSessionId::new();
    let mut deltas = Vec::new();
    for i in 0..40u64 {
        let (cell, run) = (CellId::new(), RunId::new());
        deltas.push(
            doc.append_command(
                cell,
                run,
                kernel,
                format!("echo {i} {}", "x".repeat(200)),
                RunOrigin::User,
            )
            .unwrap(),
        );
        deltas.push(doc.start_run(run, i + 1, Timestamp(i * 10), None, true).unwrap());
        deltas.push(
            doc.finish_run(
                run,
                RunStatus::from_exit_code(i32::try_from(i % 3).unwrap()),
                Timestamp(i * 10 + 5),
                None,
                false,
            )
            .unwrap(),
        );
        if i.is_multiple_of(4) {
            deltas.push(
                doc.insert_cell(CellId::new(), Some(cell), NewCell::Markdown(format!("note {i}")))
                    .unwrap(),
            );
        }
    }
    (doc, deltas)
}

#[test]
fn deltas_survive_the_wire_and_rebuild_the_document() {
    // Spec §7.4 kind 1: a snapshot followed by ordered deltas.
    let (doc, deltas) = busy_document();
    let mut replica = Document::new(doc.id(), doc.surface());
    for delta in &deltas {
        let wire = pb::DocumentDelta::try_from(delta).unwrap();
        let decoded = pb::DocumentDelta::decode(wire.encode_to_vec().as_slice()).unwrap();
        let back = Delta::try_from(decoded).unwrap();
        assert_eq!(&back, delta);
        replica.apply(&back).unwrap();
    }
    assert_eq!(replica, doc);
}

#[test]
fn snapshots_are_paged_and_reassembled() {
    // Spec §7.4: "sent in pages"; spec §7.2: stream messages target 64 KiB.
    let (doc, _) = busy_document();
    let snapshot = doc.snapshot();
    let pages = snapshot_pages(&snapshot, 4 * 1024).unwrap();
    assert!(pages.len() > 3, "{} pages", pages.len());
    for page in &pages[..pages.len() - 1] {
        assert!(page.more);
        assert!(page.encoded_len() <= 4 * 1024 + 1024, "page of {} bytes", page.encoded_len());
    }
    assert!(!pages.last().unwrap().more);

    let mut assembler = SnapshotAssembler::new();
    let mut result = None;
    for page in pages.clone() {
        result = assembler.push(page).unwrap();
    }
    let rebuilt: Snapshot = result.expect("complete after the last page");
    assert_eq!(rebuilt, snapshot);
    assert_eq!(Document::from_snapshot(rebuilt).unwrap(), doc);

    // A missing or repeated page is refused.
    let mut assembler = SnapshotAssembler::new();
    assembler.push(pages[0].clone()).unwrap();
    assert!(assembler.push(pages[2].clone()).is_err());
    let mut assembler = SnapshotAssembler::new();
    assert!(assembler.push(pages[1].clone()).is_err(), "must start at page 0");

    // An empty document is one page.
    let empty = Document::new(DocumentId::new(), SurfaceId::new()).snapshot();
    let pages = snapshot_pages(&empty, 64 * 1024).unwrap();
    assert_eq!(pages.len(), 1);
    assert_eq!(SnapshotAssembler::new().push(pages[0].clone()).unwrap(), Some(empty));
}
