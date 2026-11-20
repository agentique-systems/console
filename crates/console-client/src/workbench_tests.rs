//! The typed workbench requests against a scripted daemon ([`FakeDaemon`]) over the real
//! endpoint: what goes on the wire, how lists are paged, and what is refused before sending
//! (spec §3.9, §3.10, §7.3).

use std::sync::{Arc, Mutex};

use console_domain::ids::{KernelSessionId, PaneId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::workspace::{Axis, LayoutNode, Pane, View, Workspace};
use console_protocol::client::pb;
use console_protocol::common::{ErrorCode, RemoteError, WireId, pb as common_pb};

use super::*;
use crate::fake::{Act, FakeDaemon, after_handshake, error, frame, options, unique_channel};

/// A scripted daemon that records every request after the handshake and answers it with
/// `answer`.
fn recording(
    tag: &str,
    answer: impl Fn(&pb::ClientMessage) -> Act + Send + Sync + 'static,
) -> (FakeDaemon, Client, Arc<Mutex<Vec<pb::ClientMessage>>>) {
    let channel = unique_channel(tag);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let daemon = FakeDaemon::start(
        &channel,
        after_handshake(&channel, move |request| {
            log.lock().expect("no test panics while holding the log").push(request.clone());
            answer(request)
        }),
    );
    let client = Client::connect(&options(&channel)).expect("the scripted daemon answers");
    (daemon, client, seen)
}

fn workspace(name: &str) -> Workspace {
    Workspace::new(WorkspaceId::new(), name.to_owned(), Vec::new()).expect("a valid workspace")
}

#[test]
fn every_page_of_a_list_is_read_after_the_last_item_received() {
    let first = workspace("First");
    let second = workspace("Second");
    let pages = vec![first.clone(), second.clone()];
    let (_daemon, client, seen) = recording("wb-pages", move |request| {
        let Some(Request::ListWorkspaces(list)) = &request.body else { return Act::Close };
        // One workspace per page, after the one named by `after`.
        let index = if list.after.is_empty() { 0 } else { 1 };
        let page = pb::Workspaces {
            workspaces: vec![common_pb::Workspace::try_from(&pages[index]).expect("encodes")],
            more: index == 0,
        };
        Act::Send(vec![frame(request.request_id, Answer::Workspaces(page))])
    });

    let listed = client.list_workspaces().expect("both pages");
    assert_eq!(listed, [first.clone(), second]);
    let afters: Vec<Vec<u8>> = seen
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| match &request.body {
            Some(Request::ListWorkspaces(list)) => Some(list.after.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(afters, [Vec::new(), first.id.to_wire()]);
}

#[test]
fn a_daemon_that_always_says_more_cannot_keep_the_caller_in_a_loop() {
    let (_daemon, client, seen) = recording("wb-more", |request| {
        let page = pb::Surfaces { surfaces: Vec::new(), more: true };
        Act::Send(vec![frame(request.request_id, Answer::Surfaces(page))])
    });
    // An empty page ends the list whatever `more` says.
    assert_eq!(client.list_surfaces().expect("a list"), Vec::new());
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_layout_transaction_carries_the_revision_and_the_canonical_tree() {
    let view_id = ViewId::new();
    let (left, right) = (Pane::new(SurfaceId::new()), Pane::new(SurfaceId::new()));
    let mut layout = LayoutNode::single(left.clone());
    layout.split(left.id, console_domain::workspace::Edge::Right, right).expect("a split");
    let answered = View::new(view_id, WorkspaceId::new(), "Main".to_owned(), Some(layout.clone()))
        .expect("a valid view");
    let reply = common_pb::View::from(&answered);
    let (_daemon, client, seen) = recording("wb-layout", move |request| match &request.body {
        Some(Request::ApplyLayout(_)) => {
            Act::Send(vec![frame(request.request_id, Answer::View(reply.clone()))])
        }
        _ => Act::Close,
    });

    let view = client.apply_layout(view_id, 7, Some(&layout)).expect("applied");
    assert_eq!(view, answered);
    let seen = seen.lock().unwrap();
    let Some(Request::ApplyLayout(sent)) = &seen[0].body else { panic!("{:?}", seen[0]) };
    assert_eq!(sent.expected_revision, 7);
    assert_eq!(sent.view, view_id.to_wire());
    assert_eq!(LayoutNode::try_from(sent.layout.clone().unwrap()).unwrap(), layout);
    assert!(!seen[0].operation_id.is_empty(), "a mutating request carries an operation ID");
}

#[test]
fn a_layout_outside_the_canonical_form_is_refused_without_sending() {
    let (_daemon, client, seen) = recording("wb-badlayout", |_| Act::Close);
    // A split with one child is not canonical.
    let lonely = LayoutNode::Split {
        axis: Axis::Horizontal,
        children: vec![(1.0, LayoutNode::single(Pane::new(SurfaceId::new())))],
    };
    let refused = client.apply_layout(ViewId::new(), 1, Some(&lonely)).unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
    let refused = client.create_view(WorkspaceId::new(), "V", Some(&lonely)).unwrap_err();
    assert_eq!(refused.code(), Some(ErrorCode::Unsupported));
    assert!(seen.lock().unwrap().is_empty(), "nothing reached the daemon");
}

#[test]
fn lifecycle_requests_name_exactly_the_kernels_the_user_chose() {
    let (view_id, workspace_id, surface_id) = (ViewId::new(), WorkspaceId::new(), SurfaceId::new());
    let ends = [KernelSessionId::new(), KernelSessionId::new()];
    let closed = View::new(view_id, workspace_id, "Main".to_owned(), None).expect("a view");
    let reply = common_pb::View::from(&closed);
    let (_daemon, client, seen) = recording("wb-life", move |request| match &request.body {
        Some(Request::CloseView(_)) => {
            Act::Send(vec![frame(request.request_id, Answer::View(reply.clone()))])
        }
        Some(Request::DeleteWorkspace(_) | Request::DeleteSurface(_) | Request::EndKernel(_)) => {
            Act::Send(vec![frame(request.request_id, Answer::Done(pb::Done {}))])
        }
        Some(Request::RestartKernel(_)) => {
            error(request.request_id, RemoteError::new(ErrorCode::NotFound, "no such surface"))
        }
        _ => Act::Close,
    });

    assert_eq!(client.close_view(view_id, 3, &ends[..1]).expect("closed"), closed);
    client.delete_workspace(workspace_id, 4, &ends).expect("deleted");
    client.delete_surface(surface_id, 5, None).expect("deleted");
    client.delete_surface(surface_id, 6, Some(ends[1])).expect("deleted");
    client.end_kernel(ends[0]).expect("ended");
    let missing = client.restart_kernel(surface_id, None).unwrap_err();
    assert_eq!(missing.code(), Some(ErrorCode::NotFound));

    let seen = seen.lock().unwrap();
    let bodies: Vec<&Request> = seen.iter().filter_map(|m| m.body.as_ref()).collect();
    let Request::CloseView(close) = bodies[0] else { panic!("{:?}", bodies[0]) };
    assert_eq!((close.expected_revision, close.end_kernels.clone()), (3, vec![ends[0].to_wire()]));
    let Request::DeleteWorkspace(delete) = bodies[1] else { panic!("{:?}", bodies[1]) };
    assert_eq!(delete.end_kernels, ends.iter().map(|k| k.to_wire()).collect::<Vec<_>>());
    let Request::DeleteSurface(keep) = bodies[2] else { panic!("{:?}", bodies[2]) };
    assert!(keep.end_kernel.is_empty(), "no kernel named: none is ended");
    let Request::DeleteSurface(end) = bodies[3] else { panic!("{:?}", bodies[3]) };
    assert_eq!(end.end_kernel, ends[1].to_wire());
    let Request::EndKernel(ended) = bodies[4] else { panic!("{:?}", bodies[4]) };
    assert_eq!(ended.kernel_session, ends[0].to_wire());
}

#[test]
fn a_new_surface_and_its_pane_draft_are_decoded() {
    let profile = ProfileId::new();
    let (view_id, pane) = (ViewId::new(), PaneId::new());
    let (_daemon, client, _seen) = recording("wb-surface", move |request| match &request.body {
        Some(Request::CreateSurface(create)) => {
            let surface = common_pb::Surface {
                id: SurfaceId::new().to_wire(),
                title: create.title.clone(),
                document: console_domain::ids::DocumentId::new().to_wire(),
                profile: create.profile.clone(),
                kernel: Vec::new(),
                revision: 1,
            };
            Act::Send(vec![frame(request.request_id, Answer::Surface(surface))])
        }
        Some(Request::GetPaneDraft(_)) => {
            let draft = pb::PaneDraft { draft: "echo draft".to_owned() };
            Act::Send(vec![frame(request.request_id, Answer::PaneDraft(draft))])
        }
        _ => Act::Close,
    });

    let surface = client.create_surface(profile, "PowerShell 7").expect("created");
    assert_eq!(
        (surface.title.as_str(), surface.profile, surface.kernel),
        ("PowerShell 7", profile, None)
    );
    assert_eq!(client.get_pane_draft(view_id, pane).expect("a draft"), "echo draft");
}
