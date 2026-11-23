//! Tests for the client protocol: one answer per request, operation IDs on mutating requests,
//! versions, and document synchronization on the wire (spec §7.2, §7.4, §7.5).

use console_domain::document::{Document, NewCell, Snapshot};
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId};
use console_domain::output::OutputSource;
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
        Request::Complete(Default::default()),
        Request::QueryHistory(Default::default()),
        Request::Search(Default::default()),
        Request::DecideClipboard(Default::default()),
        Request::SetRunMarks(Default::default()),
        Request::RunCells(Default::default()),
        Request::ImportRunbook(Default::default()),
        Request::FetchItem(Default::default()),
        Request::FetchAsset(Default::default()),
        Request::GetWorkspaceSettings(Default::default()),
        Request::SetWorkspaceSettings(Default::default()),
        Request::SubscribeWorkbench(Default::default()),
        Request::UnsubscribeWorkbench(Default::default()),
        Request::DetectProfiles(Default::default()),
        Request::SetDefaultProfile(Default::default()),
        Request::TranslatePath(Default::default()),
        Request::ResolveLink(Default::default()),
    ]
}

/// The requests of client protocol 2.3 (contract C-2.3).
fn requests_of_2_3() -> Vec<Request> {
    every_request().into_iter().skip(every_request().len() - 13).collect()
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
        Answer::Completions(Default::default()),
        Answer::History(Default::default()),
        Answer::SearchResults(Default::default()),
        Answer::ClipboardDecided(Default::default()),
        Answer::ClipboardRequest(Default::default()),
        Answer::ClipboardSettled(Default::default()),
        Answer::SnapshotPage(Default::default()),
        Answer::Delta(Default::default()),
        Answer::Screen(Default::default()),
        Answer::KernelSessionChanged(Default::default()),
        Answer::Unsubscribed(Default::default()),
        Answer::RunsQueued(Default::default()),
        Answer::ItemContent(Default::default()),
        Answer::AssetPart(Default::default()),
        Answer::WorkspaceSettings(Default::default()),
        Answer::WorkbenchSubscribed(Default::default()),
        Answer::ProfilesDetected(Default::default()),
        Answer::TranslatedPath(Default::default()),
        Answer::ResolvedLink(Default::default()),
        Answer::WorkbenchEvent(Default::default()),
        Answer::KernelSessionRemoved(Default::default()),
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
                | Answer::ClipboardRequest(_)
                | Answer::ClipboardSettled(_)
                | Answer::WorkbenchEvent(_)
                | Answer::KernelSessionRemoved(_)
        );
        if stream || matches!(answer, Answer::HelloAck(_) | Answer::Error(_)) {
            assert_eq!(reply_kind(answer), None);
        }
        assert_eq!(stream, stream_introduced_in(answer).is_some(), "{answer:?}");
    }
}

#[test]
fn every_stream_message_goes_through_one_gate_by_version() {
    // Client.md "Versions": a stream message of a later minor never reaches an earlier client,
    // and one of 2.2 or earlier gets deltas and snapshot pages without items.
    for answer in every_answer() {
        for negotiated in [V2_0, V2_1, V2_2, V2_3] {
            let sent = stream_message_for(&answer, negotiated);
            match stream_introduced_in(&answer) {
                Some(introduced) if negotiated < introduced => assert!(sent.is_none()),
                _ => assert!(sent.is_some(), "{answer:?} on {negotiated:?}"),
            }
        }
    }
    let (run, kernel) = (RunId::new(), KernelSessionId::new());
    let mut doc = Document::new(DocumentId::new(), SurfaceId::new());
    doc.append_command(CellId::new(), run, kernel, "show".into(), RunOrigin::User).unwrap();
    doc.start_run(run, 1, Timestamp(1), None, true, 0).unwrap();
    let delta = doc.add_item(table(run, kernel)).unwrap().pop().unwrap();
    let delta = Answer::Delta(pb::DocumentDelta::try_from(&delta).unwrap());
    assert_eq!(stream_message_for(&delta, V2_3).as_deref(), Some(&delta), "as it is");
    let Some(Answer::Delta(older)) = stream_message_for(&delta, V2_2).map(Cow::into_owned) else {
        panic!("a delta")
    };
    assert_eq!(older.changes.len(), 1, "the run's record without the item");
    let pages = snapshot_pages(&doc.snapshot(), 64 * 1024).unwrap();
    let page = Answer::SnapshotPage(pages[0].clone());
    assert!(matches!(&page, Answer::SnapshotPage(p) if p.items.len() == 1));
    let Some(Answer::SnapshotPage(older)) = stream_message_for(&page, V2_2).map(Cow::into_owned)
    else {
        panic!("a page")
    };
    assert!(older.items.is_empty() && older.runs.len() == 1, "the page without its items");
}

#[test]
fn mutating_requests_and_only_they_carry_an_operation_id() {
    // Spec §7.5: mutating requests carry an operation ID.
    let mutating: Vec<bool> = every_request().iter().map(is_mutating).collect();
    assert_eq!(mutating.iter().filter(|m| **m).count(), 33);
    // Of 2.3: the changes carry an operation ID; questions, fetches, and subscriptions none.
    let changes: Vec<bool> = requests_of_2_3().iter().map(is_mutating).collect();
    assert_eq!(
        changes,
        [true, true, true, false, false, false, true, false, false, true, true, false, false]
    );
    assert!(is_mutating(&Request::ReopenView(Default::default())));
    assert_eq!(expected_reply(&Request::ReopenView(Default::default())), Some(Reply::View));
    assert!(is_mutating(&Request::StopDaemon(Default::default())));
    assert!(!is_mutating(&Request::DaemonStatus(Default::default())));
    assert!(is_mutating(&Request::SetPaneState(Default::default())));
    assert!(is_mutating(&Request::Input(Default::default())), "typing twice must be impossible");
    assert!(!is_mutating(&Request::FetchOutput(Default::default())));

    let op = OperationId::new();
    let unique = Some(OperationKey::Unique(op));
    let message = |body: Request, op: Vec<u8>| pb::ClientMessage {
        request_id: 7,
        operation_id: op,
        body: Some(body),
    };
    for version in [V2_0, V2_1] {
        let check = |message: &pb::ClientMessage| check_request(message, version);
        let insert = Request::InsertCell(Default::default());
        assert_eq!(check(&message(insert.clone(), op.to_bytes().to_vec())), Ok(unique));
        let refused = check(&message(insert.clone(), Vec::new())).unwrap_err();
        assert_eq!(refused.code, ErrorCode::Unsupported);
        assert!(check(&message(insert, vec![1; 15])).is_err());
        let fetch = Request::FetchOutput(Default::default());
        assert_eq!(check(&message(fetch.clone(), Vec::new())), Ok(None));
        assert!(check(&message(fetch, op.to_bytes().to_vec())).is_err());
        // A 2.0 client's input keeps its plain operation ID on either version.
        let input = Request::Input(Default::default());
        assert_eq!(check(&message(input, op.to_bytes().to_vec())), Ok(unique));
    }
}

#[test]
fn malformed_envelopes_are_refused() {
    let zero = pb::ClientMessage {
        request_id: 0,
        operation_id: Vec::new(),
        body: Some(Request::ListProfiles(Default::default())),
    };
    assert!(check_request(&zero, CURRENT).is_err());
    let empty = pb::ClientMessage { request_id: 1, operation_id: Vec::new(), body: None };
    assert!(check_request(&empty, CURRENT).is_err());
    let late_hello = pb::ClientMessage {
        request_id: 1,
        operation_id: Vec::new(),
        body: Some(Request::Hello(Default::default())),
    };
    assert!(check_request(&late_hello, CURRENT).is_err());
}

#[test]
fn sequenced_ids_are_for_high_rate_requests_from_2_1() {
    // Plan decision 1: input, resize, and pane state carry a stream and a counter.
    let id = SequencedId { stream: StreamId::new(), counter: 7 };
    let key = OperationKey::Sequenced(id);
    let wire = key.to_wire();
    assert_eq!(wire.len(), SequencedId::WIRE_LEN);
    assert_eq!(wire[..16], id.stream.to_bytes());
    assert_eq!(wire[16..], 7u64.to_be_bytes());
    assert_eq!(OperationKey::from_wire(&wire), Ok(Some(key)));
    let unique = OperationKey::Unique(OperationId::new());
    assert_eq!(OperationKey::from_wire(&unique.to_wire()), Ok(Some(unique)));
    assert_eq!(OperationKey::from_wire(&[]), Ok(None));
    let mut zero = wire.clone();
    zero[16..].fill(0);
    assert!(OperationKey::from_wire(&zero).is_err(), "counters start at 1");
    assert!(OperationKey::from_wire(&[1; 20]).is_err());

    let message = |body: Request| pb::ClientMessage {
        request_id: 3,
        operation_id: wire.clone(),
        body: Some(body),
    };
    let sequenced = [
        Request::Input(Default::default()),
        Request::Resize(Default::default()),
        Request::SetPaneState(Default::default()),
    ];
    for body in every_request().into_iter().filter(|r| !matches!(r, Request::Hello(_))) {
        let high_rate = sequenced.contains(&body);
        assert_eq!(uses_sequence(&body), high_rate, "{body:?}");
        assert!(!high_rate || is_mutating(&body));
        let on_2_1 = check_request(&message(body.clone()), V2_1);
        if high_rate {
            assert_eq!(on_2_1, Ok(Some(key)));
        } else {
            assert_eq!(on_2_1.unwrap_err().code, ErrorCode::Unsupported, "{body:?}");
        }
        // A 2.0 connection knows no sequences.
        let on_2_0 = check_request(&message(body.clone()), V2_0);
        assert_eq!(on_2_0.unwrap_err().code, ErrorCode::Unsupported, "{body:?}");
    }
    // On a 2.0 daemon a sequenced request carries a plain ID derived from it: the same for a
    // repeat, another for every other counter or stream.
    let next = SequencedId { counter: 8, ..id };
    assert_eq!(id.as_operation_id(), id.as_operation_id());
    assert_ne!(id.as_operation_id(), next.as_operation_id());
    // Streams created in the same millisecond share the first half of their IDs.
    let mut derived = std::collections::HashSet::new();
    for _ in 0..1_000 {
        let stream = StreamId::new();
        for counter in 1..=3 {
            let id = SequencedId { stream, counter }.as_operation_id();
            assert!(derived.insert(id), "{id:?} derived twice");
        }
    }
}

fn checked_message(body: Request) -> pb::ClientMessage {
    pb::ClientMessage {
        request_id: 1,
        operation_id: if is_mutating(&body) {
            OperationId::new().to_bytes().to_vec()
        } else {
            Vec::new()
        },
        body: Some(body),
    }
}

#[test]
fn requests_of_a_later_minor_are_unsupported_on_an_earlier_connection() {
    // Spec §7.2: minors only add; a 2.0 or 2.1 client keeps working and never sees them.
    for body in every_request().into_iter().filter(|r| !matches!(r, Request::Hello(_))) {
        let message = checked_message(body.clone());
        let introduced = match body {
            Request::Complete(_) | Request::QueryHistory(_) => V2_1,
            Request::Search(_) | Request::DecideClipboard(_) => V2_2,
            _ if requests_of_2_3().contains(&body) => V2_3,
            _ => V2_0,
        };
        assert_eq!(introduced_in(&body), introduced, "{body:?}");
        for version in [V2_0, V2_1, V2_2, V2_3] {
            let checked = check_request(&message, version);
            assert_eq!(checked.is_err(), version < introduced, "{version} {body:?}");
            if let Err(error) = checked {
                // Refused for its version, before its operation ID is looked at.
                assert_eq!(error.code, ErrorCode::Unsupported);
            }
        }
    }
    // What a request of an earlier version carries can make it one of 2.3.
    let item = Request::Search(pb::Search {
        scope: Some(pb::search::Scope::Item(vec![1; 16])),
        ..Default::default()
    });
    assert_eq!(introduced_in(&item), V2_3);
    let hand_over = Request::StopDaemon(pb::StopDaemon { force: false, hand_over: true });
    assert_eq!(introduced_in(&hand_over), V2_3);
    assert_eq!(introduced_in(&Request::StopDaemon(Default::default())), V2_0);
    for request in requests_of_2_3() {
        assert!(expected_reply(&request).is_some(), "{request:?}");
    }
    assert_eq!(expected_reply(&Request::Complete(Default::default())), Some(Reply::Completions));
    assert_eq!(expected_reply(&Request::QueryHistory(Default::default())), Some(Reply::History));
    assert_eq!(expected_reply(&Request::Search(Default::default())), Some(Reply::SearchResults));
    assert_eq!(
        expected_reply(&Request::DecideClipboard(Default::default())),
        Some(Reply::ClipboardDecided)
    );
    // A daemon of this build serves 2.0, 2.1, and 2.2 clients.
    for version in [V2_0, V2_1, V2_2] {
        let old = hello(ClientKind::Gui, "0.0.9", &[version], &[]);
        let accepted = accept_hello(&old, DAEMON_SUPPORTED, ACCEPTED_KINDS).unwrap();
        assert_eq!(accepted.negotiated, version);
    }
}

#[test]
fn clipboard_requests_and_decisions_survive_the_wire_and_fit_a_frame() {
    use console_domain::clipboard::{ClipboardRequest, ClipboardWrite};
    use console_domain::limits::MAX_CLIPBOARD_BYTES;
    // Spec §12.2: the largest write a client is told about, as a stream message.
    let request = ClipboardRequest {
        kernel_session: KernelSessionId::new(),
        surface: SurfaceId::new(),
        write: ClipboardWrite {
            run: Some(RunId::new()),
            clipboard: true,
            primary: true,
            text: "😀".repeat(MAX_CLIPBOARD_BYTES / 4),
        },
        ask: true,
    };
    let message = pb::ServerMessage {
        request_id: 0,
        body: Some(Answer::ClipboardRequest(pb::ClipboardRequest::from(&request))),
    };
    let bytes = message.encode_to_vec();
    assert!(bytes.len() <= crate::common::MAX_FRAME_LEN, "{} bytes", bytes.len());
    let decoded = pb::ServerMessage::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.request_id, 0, "a stream message");
    let Some(Answer::ClipboardRequest(wire)) = decoded.body else { panic!("a clipboard request") };
    assert_eq!(reply_kind(&Answer::ClipboardRequest(wire.clone())), None);
    assert_eq!(ClipboardRequest::try_from(wire.clone()), Ok(request.clone()));
    let allowed = ClipboardRequest {
        ask: false,
        write: ClipboardWrite { run: None, primary: false, text: String::new(), ..request.write },
        ..request
    };
    assert_eq!(ClipboardRequest::try_from(pb::ClipboardRequest::from(&allowed)), Ok(allowed));
    let no_write = pb::ClipboardRequest { write: None, ..wire.clone() };
    assert_eq!(ClipboardRequest::try_from(no_write), Err(ConvertError::Missing("write")));
    let mut nul = wire;
    if let Some(write) = nul.write.as_mut() {
        write.text = "a\0b".into();
    }
    assert!(matches!(ClipboardRequest::try_from(nul), Err(ConvertError::Invalid { .. })));

    // The decision: not mutating, answered with the decision in effect.
    let decide = Request::DecideClipboard(pb::DecideClipboard {
        kernel_session: KernelSessionId::new().to_bytes().to_vec(),
        allow: true,
    });
    assert!(!is_mutating(&decide));
    assert_eq!(check_request(&checked_message(decide.clone()), V2_2), Ok(None));
    use console_domain::clipboard::ClipboardVerdict;
    let kernel_session = KernelSessionId::new();
    for verdict in [ClipboardVerdict::Allow, ClipboardVerdict::Deny, ClipboardVerdict::Undecided] {
        let settled = ClipboardSettled { kernel_session, verdict };
        // The reply, and the stream message every asked client gets.
        let decided = Answer::ClipboardDecided(pb::ClipboardDecided::from(&settled));
        assert!(answers(&decide, &decided));
        let reply = pb::ServerMessage { request_id: 4, body: Some(decided) };
        let decoded = pb::ServerMessage::decode(reply.encode_to_vec().as_slice()).unwrap();
        let Some(Answer::ClipboardDecided(wire)) = decoded.body else { panic!("a reply") };
        assert_eq!(ClipboardSettled::try_from(wire), Ok(settled));
        let stream = Answer::ClipboardSettled(pb::ClipboardDecided::from(&settled));
        assert_eq!(reply_kind(&stream), None, "a stream message");
        assert!(!answers(&decide, &stream));
    }
    // Unknown and unspecified verdicts read as undecided: never an allow.
    for unknown in [0, 9] {
        let wire = pb::ClipboardDecided {
            kernel_session: kernel_session.to_bytes().to_vec(),
            verdict: unknown,
        };
        let settled = ClipboardSettled::try_from(wire).unwrap();
        assert_eq!(settled.verdict, ClipboardVerdict::Undecided);
    }
    let anonymous = pb::ClipboardDecided { kernel_session: Vec::new(), verdict: 1 };
    assert_eq!(ClipboardSettled::try_from(anonymous), Err(ConvertError::Missing("kernel_session")));
}

fn key_input(key: console_domain::input::Key) -> Request {
    use console_domain::input::{InputEvent, KeyAction, KeyEvent, Modifiers};
    let event = InputEvent::Key(KeyEvent {
        key,
        action: KeyAction::Press,
        modifiers: Modifiers::empty(),
        text: String::new(),
        physical: None,
        shifted: None,
        windows_vk: None,
    });
    Request::Input(pb::Input {
        run: RunId::new().to_bytes().to_vec(),
        event: Some(crate::common::pb::InputEvent::from(&event)),
    })
}

#[test]
fn modifier_and_media_keys_are_of_2_2() {
    use console_domain::input::{Key, NamedKey};
    // Contract C-2.2: a 2.1 daemon could not decode them, so a client sends them only on 2.2.
    for named in [NamedKey::ShiftLeft, NamedKey::SuperRight, NamedKey::MediaPlay] {
        let body = key_input(Key::Named(named));
        assert_eq!(introduced_in(&body), V2_2, "{named:?}");
        let message = checked_message(body);
        assert_eq!(check_request(&message, V2_1).unwrap_err().code, ErrorCode::Unsupported);
        assert!(check_request(&message, V2_2).is_ok());
    }
    // A key of a later minor counts as one of 2.2 at least.
    assert_eq!(introduced_in(&key_input(Key::Named(NamedKey::Other(500)))), V2_2);
    for old in [Key::Named(NamedKey::Escape), Key::Named(NamedKey::KeypadBegin), Key::Char('x')] {
        assert_eq!(introduced_in(&key_input(old)), V2_0, "{old:?}");
    }
    assert_eq!(introduced_in(&Request::Input(pb::Input::default())), V2_0);
}

#[test]
fn search_requests_and_pages_survive_the_wire() {
    use console_domain::search::{
        SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope,
    };
    let cell = CellId::new();
    let source = OutputSource::Run(RunId::new());
    let position = SearchPosition { source, line: 7, offset: 12 };
    let request = SearchRequest {
        scope: SearchScope::Cell(cell),
        query: SearchQuery { text: "error".into(), ignore_case: true },
        after: Some(position),
        limit: 100,
    };
    let wire = pb::Search::from(&request);
    let decoded = pb::Search::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(SearchRequest::try_from(&decoded), Ok(request.clone()));
    let surface =
        SearchRequest { scope: SearchScope::Surface(SurfaceId::new()), after: None, ..request };
    assert_eq!(SearchRequest::try_from(&pb::Search::from(&surface)), Ok(surface.clone()));
    // A scope is required (one of a later minor reads as none), and the text is checked.
    let no_scope = pb::Search { scope: None, ..pb::Search::from(&surface) };
    assert_eq!(SearchRequest::try_from(&no_scope), Err(ConvertError::Missing("scope")));
    for text in ["", "a\nb"] {
        let bad = pb::Search { text: text.into(), ..pb::Search::from(&surface) };
        assert!(matches!(SearchRequest::try_from(&bad), Err(ConvertError::Invalid { .. })));
    }
    let bad_after = pb::Search {
        after: Some(pb::SearchPosition { source: None, line: 1, offset: 0 }),
        ..pb::Search::from(&surface)
    };
    assert_eq!(SearchRequest::try_from(&bad_after), Err(ConvertError::Missing("source")));

    let found =
        |line, offset| SearchMatch { cell, at: SearchPosition { source, line, offset }, len: 5 };
    let page = SearchPage {
        matches: vec![found(7, 20), found(9, 0)],
        next: Some(SearchPosition { source, line: 40, offset: 0 }),
        unsearchable: false,
    };
    let wire = pb::SearchResults::from(&page);
    let decoded = pb::SearchResults::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(SearchPage::try_from(decoded), Ok(page.clone()));
    let last = SearchPage { next: None, ..page.clone() };
    assert_eq!(SearchPage::try_from(pb::SearchResults::from(&last)), Ok(last));
    // An ephemeral scope: not searched, which the page says (spec §10.5).
    let unsearchable = SearchPage::unsearchable();
    let wire = pb::SearchResults::from(&unsearchable);
    assert!(wire.unsearchable && wire.matches.is_empty());
    let decoded = pb::SearchResults::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(SearchPage::try_from(decoded), Ok(unsearchable));
    let contradictory = pb::SearchResults { unsearchable: true, ..pb::SearchResults::from(&page) };
    assert!(matches!(SearchPage::try_from(contradictory), Err(ConvertError::Invalid { .. })));
    // A page out of order is refused.
    let swapped =
        SearchPage { matches: vec![found(9, 0), found(7, 20)], next: None, unsearchable: false };
    assert!(matches!(
        SearchPage::try_from(pb::SearchResults::from(&swapped)),
        Err(ConvertError::Invalid { .. })
    ));
    let no_cell = pb::SearchResults {
        matches: vec![pb::SearchMatch { cell: Vec::new(), ..pb::SearchMatch::from(&found(1, 1)) }],
        next: None,
        unsearchable: false,
    };
    assert_eq!(SearchPage::try_from(no_cell), Err(ConvertError::Missing("cell")));

    // Since 2.3 a match of an item scope names the item, and only such a match does: a find
    // that merges scopes never takes one for a match in output at the same position.
    let item = ItemId::new();
    let in_item = SearchScope::Item(item);
    let wire = search_results(&page, &in_item);
    assert!(wire.matches.iter().all(|m| m.item == item.to_wire()));
    let received = pb::SearchResults::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(search_page(received, &in_item), Ok(page.clone()));
    let output = SearchScope::Surface(SurfaceId::new());
    assert!(search_results(&page, &output).matches.iter().all(|m| m.item.is_empty()));
    assert!(search_page(wire.clone(), &output).is_err(), "an item's matches for output");
    assert!(search_page(wire, &SearchScope::Item(ItemId::new())).is_err(), "another item's");
    let unnamed = search_results(&page, &output);
    assert!(search_page(unnamed, &in_item).is_err(), "output matches for an item");
}

#[test]
fn the_largest_search_request_and_page_fit_a_frame() {
    // Spec §7.2: every answer fits one frame. The largest page: the most matches, each with
    // the largest values.
    use console_domain::limits::{MAX_SEARCH_MATCHES, MAX_SEARCH_TEXT_BYTES};
    use console_domain::search::{
        MAX_MATCH_BYTES, SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest,
        SearchScope,
    };
    let cell = CellId::new();
    let source = OutputSource::Cell(cell);
    let matches: Vec<SearchMatch> = (0..MAX_SEARCH_MATCHES as u64)
        .map(|i| SearchMatch {
            cell,
            at: SearchPosition { source, line: u64::MAX - 10_000 + i, offset: 16 * 1024 - 1 },
            len: u32::try_from(MAX_MATCH_BYTES).unwrap(),
        })
        .collect();
    let page = SearchPage {
        matches,
        next: Some(SearchPosition { source, line: u64::MAX, offset: u32::MAX }),
        unsearchable: false,
    };
    assert_eq!(page.validate(None), Ok(()));
    let reply = pb::ServerMessage {
        request_id: u64::MAX,
        body: Some(Answer::SearchResults(pb::SearchResults::from(&page))),
    };
    let len = reply.encoded_len();
    assert!(len < MAX_SEARCH_MATCHES * 100, "{len} bytes: under 100 bytes a match (client.md)");
    assert!(len < 400 * 1024, "{len} bytes, within a frame of 1 MiB");
    // The largest request: the longest text, of 4-byte characters.
    let request = SearchRequest {
        scope: SearchScope::Surface(SurfaceId::new()),
        query: SearchQuery { text: "😀".repeat(MAX_SEARCH_TEXT_BYTES / 4), ignore_case: true },
        after: page.next,
        limit: u32::MAX,
    };
    assert_eq!(request.query.validate(), Ok(()));
    let message = pb::ClientMessage {
        request_id: u64::MAX,
        operation_id: Vec::new(),
        body: Some(Request::Search(pb::Search::from(&request))),
    };
    assert!(message.encoded_len() < 8 * 1024, "{} bytes", message.encoded_len());
}

#[test]
fn the_completion_deadline_is_bounded() {
    // Spec §4.8: 150 ms by default (tunable); a client cannot ask for more than the bound.
    assert_eq!(completion_deadline(0), Duration::from_millis(150));
    assert_eq!(completion_deadline(40), Duration::from_millis(40));
    assert_eq!(completion_deadline(1_000), Duration::from_secs(1));
    assert_eq!(completion_deadline(u32::MAX), Duration::from_secs(1));
}

#[test]
fn completion_requests_and_replies_survive_the_wire() {
    use console_domain::completion::{
        CompletionItem, CompletionKind, CompletionRequest, CompletionSource, Completions,
        KernelCompletion,
    };
    let surface = SurfaceId::new();
    let text = CompletionRequest { before: "git ch".into(), after: String::new() };
    let request = complete_request(surface, &text, 0);
    let decoded = pb::Complete::decode(request.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.surface, surface.to_bytes());
    assert_eq!(CompletionRequest::try_from(&decoded), Ok(text));
    let nul = pb::Complete { after: "\0".into(), ..decoded };
    assert!(CompletionRequest::try_from(&nul).is_err());

    let item = |text: &str, source| CompletionItem {
        text: text.into(),
        replace_before: 2,
        replace_after: 0,
        display: None,
        description: None,
        kind: Some(CompletionKind::Command),
        source,
    };
    let reply = Completions {
        items: vec![
            item("checkout", CompletionSource::Kernel),
            item("cherry-pick", CompletionSource::Kernel),
            CompletionItem {
                replace_before: 6,
                ..item("git checkout main", CompletionSource::History)
            },
        ],
        truncated: false,
        kernel: KernelCompletion::Answered,
    };
    let wire = pb::Completions::from(&reply);
    let decoded = pb::Completions::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(Completions::try_from(decoded), Ok(reply.clone()));
    // Console's own items when the kernel timed out; never the kernel's.
    let timed_out = Completions { kernel: KernelCompletion::TimedOut, ..reply };
    assert!(Completions::try_from(pb::Completions::from(&timed_out)).is_err());
    let own = Completions { items: timed_out.items[2..].to_vec(), ..timed_out };
    assert_eq!(Completions::try_from(pb::Completions::from(&own)), Ok(own));
    let unknown = pb::Completions { kernel: 0, ..Default::default() };
    assert!(Completions::try_from(unknown).is_err());
}

#[test]
fn history_queries_survive_the_wire() {
    use console_domain::env::EnvPath;
    use console_domain::history::{HistoryQuery, TextFilter, TextMatch};
    use console_domain::ids::WorkspaceId;
    let query = HistoryQuery {
        workspace: Some(WorkspaceId::new()),
        directory: Some(EnvPath::Host("C:\\src".into())),
        text: Some(TextFilter { text: "cargo".into(), mode: TextMatch::Prefix, ignore_case: true }),
    };
    let mut wire = pb::QueryHistory::try_from(&query).unwrap();
    assert!(wire.after.is_empty() && wire.limit == 0, "the page is the caller's");
    wire.after = RunId::new().to_bytes().to_vec();
    wire.limit = 50;
    let decoded = pb::QueryHistory::decode(wire.encode_to_vec().as_slice()).unwrap();
    assert_eq!(HistoryQuery::try_from(&decoded), Ok(query));
    let everything = HistoryQuery::default();
    let wire = pb::QueryHistory::try_from(&everything).unwrap();
    assert_eq!(wire, pb::QueryHistory::default());
    assert_eq!(HistoryQuery::try_from(&wire), Ok(everything));
    for mode in [TextMatch::Prefix, TextMatch::Substring] {
        let filter = TextFilter { text: "x".into(), mode, ignore_case: false };
        let query = HistoryQuery { text: Some(filter), ..HistoryQuery::default() };
        assert_eq!(HistoryQuery::try_from(&pb::QueryHistory::try_from(&query).unwrap()), Ok(query));
    }
    let no_mode = pb::QueryHistory { text: Some(pb::TextFilter::default()), ..Default::default() };
    assert_eq!(HistoryQuery::try_from(&no_mode), Err(ConvertError::UnknownEnum("mode")));
}

#[test]
fn client_and_daemon_of_this_build_agree_and_accept_their_kinds() {
    assert_eq!(negotiate(CLIENT_SUPPORTED, DAEMON_SUPPORTED), Ok(CURRENT));
    assert_eq!(CURRENT, V2_3);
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
    assert_eq!(
        IDEMPOTENCY_MARGIN.as_secs(),
        30,
        "the daemon keeps 5:30, a client repeats within 4:30"
    );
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
        build: "0.2.0-1".into(),
        build_installed_ms: 1_700_000_000_000,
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
        deltas.push(doc.start_run(run, i + 1, Timestamp(i * 10), None, true, i % 2).unwrap());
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

// --- Contract C-2.3 ---------------------------------------------------------------------------

use console_domain::document::DocumentChange;
use console_domain::item::{ItemState, OutputItem, Provenance};
use console_domain::limits::{
    MAX_ASSET_BYTES, MAX_ASSET_PART_BYTES, MAX_BATCH_CELLS, MAX_CROP_MESSAGE_BYTES,
    MAX_RUNBOOK_CELLS,
};
use console_domain::output::OutputSize;

fn decoded<M: Message + Default>(message: &M) -> M {
    M::decode(message.encode_to_vec().as_slice()).unwrap()
}

fn table(run: RunId, kernel: KernelSessionId) -> OutputItem {
    OutputItem {
        id: ItemId::new(),
        target: OutputSource::Run(run),
        kind: "console.table".into(),
        schema_version: 1,
        fallback_preview: "name duration\nparse 12.4".into(),
        fallback_bytes: 24,
        state: ItemState::Ok,
        payload_bytes: 120,
        assets: vec![console_domain::item::AssetRef {
            id: AssetId::new(),
            media_type: "image/png".into(),
            size: 4_096,
        }],
        provenance: Provenance { kernel_session: kernel, run: Some(run), producer_pid: Some(42) },
        created_at: Timestamp(9),
    }
}

#[test]
fn run_batches_are_bounded_and_survive_the_wire() {
    // Spec §3.6 run all / from here / selection; client.md "Run batches".
    let document = DocumentId::new();
    let cells: Vec<(CellId, u64)> = (0..3).map(|i| (CellId::new(), i + 1)).collect();
    let batch = RunCellsRequest { document, cells: cells.clone(), continue_on_failure: false };
    let wire = decoded(&pb::RunCells::from(&batch));
    assert_eq!(RunCellsRequest::try_from(&wire), Ok(batch));
    let empty = RunCellsRequest { document, cells: Vec::new(), continue_on_failure: true };
    assert!(empty.validate().is_err());
    let twice =
        RunCellsRequest { document, cells: vec![cells[0], cells[0]], continue_on_failure: false };
    assert!(RunCellsRequest::try_from(&pb::RunCells::from(&twice)).is_err(), "a cell twice");
    let full: Vec<(CellId, u64)> = (0..=MAX_BATCH_CELLS).map(|_| (CellId::new(), 1)).collect();
    let wide = RunCellsRequest { document, cells: full, continue_on_failure: false };
    assert!(RunCellsRequest::try_from(&pb::RunCells::from(&wide)).is_err(), "over the bound");
    // The largest batch and its reply fit a frame.
    let largest = RunCellsRequest { cells: wide.cells[..MAX_BATCH_CELLS].to_vec(), ..wide };
    assert!(pb::RunCells::from(&largest).encoded_len() < MAX_FRAME_LEN / 4);
    let runs: Vec<RunId> = (0..MAX_BATCH_CELLS).map(|_| RunId::new()).collect();
    let queued = pb::RunsQueued { runs: runs.iter().map(|r| r.to_wire()).collect() };
    assert!(queued.encoded_len() < MAX_FRAME_LEN / 4);
    assert_eq!(runs_queued(&decoded(&queued)), Ok(runs.clone()));
    let repeated = pb::RunsQueued { runs: vec![runs[0].to_wire(), runs[0].to_wire()] };
    assert!(runs_queued(&repeated).is_err());
    assert!(runs_queued(&pb::RunsQueued::default()).is_err());
    // Marks.
    let marks = RunMarks { pinned: true, bookmarked: true };
    let request = set_run_marks_request(document, runs[0], marks);
    assert!(request.pinned && request.bookmarked);
}

#[test]
fn a_runbook_import_fits_one_request_and_is_checked() {
    // Spec §3.7, §12.2; plan decision 1d: atomic and bounded to one frame.
    let import = RunbookImport {
        title: "Release checklist".into(),
        profile: ProfileId::new(),
        cells: vec![
            NewCell::Markdown("# Release\n\nRun in order.".into()),
            NewCell::Command("cargo test".into()),
        ],
    };
    assert_eq!(import.validate(), Ok(()));
    let wire = decoded(&pb::ImportRunbook::from(&import));
    assert_eq!(RunbookImport::try_from(&wire), Ok(import.clone()));
    let mut empty_cell = wire.clone();
    empty_cell.cells.push(pb::RunbookCell { content: None });
    assert!(RunbookImport::try_from(&empty_cell).is_err(), "a cell without content");
    let titled = RunbookImport { title: "bad\u{7}".into(), ..import.clone() };
    assert!(titled.validate().is_err());
    let nul = RunbookImport { cells: vec![NewCell::Command("a\0b".into())], ..import.clone() };
    assert!(nul.validate().is_err());
    let many = RunbookImport {
        cells: (0..=MAX_RUNBOOK_CELLS).map(|_| NewCell::Markdown(String::new())).collect(),
        ..import.clone()
    };
    assert!(many.validate().is_err());
    // Within the cell bound but beyond a frame together: refused before it is sent.
    let big = RunbookImport {
        cells: (0..5).map(|_| NewCell::Command("x".repeat(MAX_CELL_TEXT_BYTES))).collect(),
        ..import
    };
    assert!(big.validate().is_err());
}

#[test]
fn items_assets_and_their_content_survive_the_wire_within_their_bounds() {
    // Spec §9.1 (1 MB messages, assets by reference), §9.5.
    let (run, kernel) = (RunId::new(), KernelSessionId::new());
    let item = table(run, kernel);
    let change = DocumentChange::ItemAdded(item.clone());
    let wire = decoded(&crate::common::pb::DocumentChange::try_from(&change).unwrap());
    assert_eq!(DocumentChange::try_from(wire), Ok(change));
    let removed = DocumentChange::ItemRemoved(item.id);
    let wire = crate::common::pb::DocumentChange::try_from(&removed).unwrap();
    assert_eq!(DocumentChange::try_from(wire), Ok(removed));
    let error = OutputItem { state: ItemState::Error("not valid JSON".into()), ..item.clone() };
    assert_eq!(OutputItem::try_from(crate::common::pb::OutputItem::from(&error)), Ok(error));
    // A reason without an error, an unspecified state, a foreign provenance: refused.
    let mut wire = crate::common::pb::OutputItem::from(&item);
    wire.error = "why".into();
    assert!(OutputItem::try_from(wire.clone()).is_err());
    wire.error.clear();
    wire.state = 0;
    assert!(OutputItem::try_from(wire.clone()).is_err());
    wire.state = crate::common::pb::ItemState::Ok as i32;
    wire.provenance.as_mut().unwrap().run = RunId::new().to_wire();
    assert!(OutputItem::try_from(wire).is_err());

    // What a descriptor counts against its document's budget is at least its encoded size,
    // also for the largest one (spec §7.4: a snapshot of a few megabytes).
    use console_domain::limits::{
        MAX_ITEM_ASSETS, MAX_ITEM_ERROR_BYTES, MAX_ITEM_KIND_BYTES, MAX_ITEM_PREVIEW_BYTES,
        MAX_MEDIA_TYPE_BYTES,
    };
    let largest = OutputItem {
        kind: "k".repeat(MAX_ITEM_KIND_BYTES),
        schema_version: u32::MAX,
        fallback_preview: "é".repeat(MAX_ITEM_PREVIEW_BYTES / 2),
        fallback_bytes: 900_000,
        state: ItemState::Error("e".repeat(MAX_ITEM_ERROR_BYTES)),
        payload_bytes: 99_999,
        assets: (0..MAX_ITEM_ASSETS)
            .map(|_| console_domain::item::AssetRef {
                id: AssetId::new(),
                media_type: format!("a/{}", "b".repeat(MAX_MEDIA_TYPE_BYTES - 2)),
                size: MAX_ASSET_BYTES,
            })
            .collect(),
        provenance: Provenance {
            kernel_session: kernel,
            run: Some(run),
            producer_pid: Some(u32::MAX),
        },
        created_at: Timestamp(u64::MAX),
        ..item.clone()
    };
    assert_eq!(largest.validate(), Ok(()));
    for descriptor in [&item, &largest] {
        let encoded = crate::common::pb::OutputItem::from(descriptor).encoded_len() as u64;
        assert!(encoded <= descriptor.budget_bytes(), "{encoded} > {}", descriptor.budget_bytes());
    }

    // The largest content fits a frame.
    let content = ItemContent {
        item: item.id,
        payload: "p".repeat(MAX_CROP_MESSAGE_BYTES / 2),
        fallback_text: "é".repeat(MAX_CROP_MESSAGE_BYTES / 4),
    };
    let wire = pb::ItemContent::from(&content);
    assert!(wire.encoded_len() < MAX_FRAME_LEN - 1024);
    assert_eq!(ItemContent::try_from(decoded(&wire)), Ok(content.clone()));
    let over = pb::ItemContent { payload: "p".repeat(MAX_CROP_MESSAGE_BYTES / 2 + 1), ..wire };
    assert!(ItemContent::try_from(over).is_err());

    // Asset parts: bounded, within their asset, not empty before its end.
    let asset = AssetId::new();
    let part = AssetPart { asset, offset: 0, data: vec![7; MAX_ASSET_PART_BYTES], size: 1 << 22 };
    let wire = pb::AssetPart::from(&part);
    assert!(wire.encoded_len() < MAX_FRAME_LEN - 1024);
    assert_eq!(AssetPart::try_from(decoded(&wire)), Ok(part));
    let at_end = pb::AssetPart { asset: asset.to_wire(), offset: 10, data: Vec::new(), size: 10 };
    assert!(AssetPart::try_from(at_end).is_ok(), "nothing remains");
    for bad in [
        pb::AssetPart { asset: asset.to_wire(), offset: 0, data: Vec::new(), size: 10 },
        pb::AssetPart { asset: asset.to_wire(), offset: 8, data: vec![0; 4], size: 10 },
        pb::AssetPart {
            asset: asset.to_wire(),
            offset: 0,
            data: vec![0; 1],
            size: MAX_ASSET_BYTES + 1,
        },
        pb::AssetPart {
            asset: asset.to_wire(),
            offset: 0,
            data: vec![0; MAX_ASSET_PART_BYTES + 1],
            size: MAX_ASSET_BYTES,
        },
    ] {
        assert!(AssetPart::try_from(bad.clone()).is_err(), "{bad:?}");
    }
    assert_eq!(asset_part_len(0), MAX_ASSET_PART_BYTES);
    assert_eq!(asset_part_len(10), 10);
    assert_eq!(asset_part_len(u32::MAX), MAX_ASSET_PART_BYTES);

    // An item scope of a search (since 2.3).
    let search = SearchRequest {
        scope: SearchScope::Item(item.id),
        query: SearchQuery { text: "parse".into(), ignore_case: false },
        after: None,
        limit: 0,
    };
    assert_eq!(SearchRequest::try_from(&decoded(&pb::Search::from(&search))), Ok(search));
}

#[test]
fn a_subscriber_of_2_2_gets_deltas_without_item_changes_that_still_apply() {
    // client.md "Versions": item changes are oneof arms a reader of 2.2 cannot skip.
    let mut doc = Document::new(DocumentId::new(), SurfaceId::new());
    let kernel = KernelSessionId::new();
    let (cell, run) = (CellId::new(), RunId::new());
    doc.append_command(cell, run, kernel, "show".into(), RunOrigin::User).unwrap();
    doc.start_run(run, 1, Timestamp(1), None, true, 0).unwrap();
    let mut older = Document::from_snapshot(doc.snapshot()).unwrap();
    let delta = doc.add_item(table(run, kernel)).unwrap().pop().unwrap();
    let wire = pb::DocumentDelta::try_from(&delta).unwrap();
    assert!(takes_items(V2_3) && !takes_items(V2_2));
    let stripped = without_items(&wire);
    assert_eq!((stripped.seq, stripped.changes.len()), (wire.seq, 1));
    older.apply(&Delta::try_from(stripped).unwrap()).unwrap();
    assert_eq!(older.items().count(), 0);
    assert_eq!(older.run(run), doc.run(run));
}

#[test]
fn snapshots_carry_items_after_cells_and_runs() {
    let (mut doc, _) = busy_document();
    let kernel = KernelSessionId::new();
    let (cell, run) = (CellId::new(), RunId::new());
    doc.append_command(cell, run, kernel, "show".into(), RunOrigin::User).unwrap();
    doc.start_run(run, 1, Timestamp(1), None, true, 0).unwrap();
    for _ in 0..30 {
        doc.add_item(OutputItem { id: ItemId::new(), ..table(run, kernel) }).unwrap();
    }
    assert!(doc.item_bytes() < 30 * 1024, "descriptors of a few hundred bytes each");
    let snapshot = doc.snapshot();
    let pages = snapshot_pages(&snapshot, 4 * 1024).unwrap();
    let mut assembler = SnapshotAssembler::new();
    let mut result = None;
    for page in pages {
        result = assembler.push(decoded(&page)).unwrap();
    }
    let rebuilt = result.unwrap();
    assert_eq!(rebuilt.items.len(), 30);
    assert_eq!(Document::from_snapshot(rebuilt).unwrap(), doc);
}

#[test]
fn workbench_events_survive_the_wire() {
    // Plan decision 1g: created, changed, and deleted records with sequence numbers.
    let workspace = Workspace::new(WorkspaceId::new(), "Backend".into(), Vec::new()).unwrap();
    let view = View::new(ViewId::new(), workspace.id, "Development".into(), None).unwrap();
    let profile = console_domain::kernel::Profile {
        id: ProfileId::new(),
        name: "Ubuntu (WSL)".into(),
        launch: console_domain::kernel::LaunchSpec {
            env: ExecEnv::Wsl { distro: "Ubuntu".into() },
            program: "bash".into(),
            args: vec!["-l".into()],
            cwd: None,
            env_overrides: Vec::new(),
            level: console_domain::kernel::KernelLevel::Full,
        },
    };
    let surface = console_domain::workspace::Surface::new(
        SurfaceId::new(),
        "API".into(),
        DocumentId::new(),
        profile.id,
    )
    .unwrap();
    let settings = WorkspaceSettings {
        workspace: workspace.id,
        revision: 2,
        clipboard: console_domain::clipboard::ClipboardPolicy::Deny,
    };
    let changes = [
        WorkbenchChange::Workspace(workspace.clone()),
        WorkbenchChange::WorkspaceDeleted(workspace.id),
        WorkbenchChange::View(view.clone()),
        WorkbenchChange::ViewDeleted(view.id),
        WorkbenchChange::Surface(surface.clone()),
        WorkbenchChange::SurfaceDeleted(surface.id),
        WorkbenchChange::Profile(profile.clone()),
        WorkbenchChange::ProfileDeleted(profile.id),
        WorkbenchChange::DefaultProfile(Some(profile.id)),
        WorkbenchChange::DefaultProfile(None),
        WorkbenchChange::Settings(settings),
    ];
    for (seq, change) in (1..).zip(changes) {
        let event = WorkbenchEvent { seq, change };
        let wire = decoded(&pb::WorkbenchEvent::try_from(&event).unwrap());
        assert_eq!(WorkbenchEvent::try_from(wire), Ok(event));
    }
    let zero = pb::WorkbenchEvent {
        seq: 0,
        event: Some(pb::workbench_event::Event::ViewDeleted(view.id.to_wire())),
    };
    assert!(WorkbenchEvent::try_from(zero).is_err(), "sequence numbers count from 1");
    assert!(WorkbenchEvent::try_from(pb::WorkbenchEvent { seq: 1, event: None }).is_err());
    let unknown = crate::common::pb::WorkspaceSettings { clipboard: 9, ..(&settings).into() };
    assert!(WorkspaceSettings::try_from(unknown).is_err(), "never read as a weaker setting");
    // Detection.
    let detected = DetectedProfiles { added: vec![profile.id], changed: Vec::new() };
    let wire = decoded(&pb::ProfilesDetected::from(&detected));
    assert_eq!(DetectedProfiles::try_from(wire), Ok(detected));
    let many = pb::ProfilesDetected {
        added: (0..=MAX_DETECTED_PROFILES).map(|_| ProfileId::new().to_wire()).collect(),
        changed: Vec::new(),
    };
    assert!(DetectedProfiles::try_from(many).is_err());
}

#[test]
fn kernel_status_carries_the_last_input_for_the_typing_indicator() {
    // Spec §4.6 "another client typed into the session in the last 10 s", Scenario K.
    let info = KernelSessionInfo {
        id: KernelSessionId::new(),
        surface: SurfaceId::new(),
        launch: console_domain::kernel::LaunchSpec {
            env: ExecEnv::Host,
            program: "pwsh".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: console_domain::kernel::KernelLevel::Full,
        },
        level: console_domain::kernel::KernelLevel::Full,
        state: console_domain::kernel::KernelState::Idle,
        size: console_domain::kernel::TerminalSize::new(80, 24).unwrap(),
        cwd: None,
        fallback_run: None,
        wsl: None,
    };
    let other = LastInput { at: Timestamp(100_000), here: false };
    let change = KernelSessionChange { info: info.clone(), last_input: Some(other) };
    let wire = decoded(&pb::KernelSessionChanged::try_from(&change).unwrap());
    assert_eq!(KernelSessionChange::try_from(wire), Ok(change));
    // 10 s, plus the 2 s the last key can be younger than the last report.
    assert_eq!(other.indicator_ends(), Timestamp(112_000));
    assert!(other.another_client_typed(Timestamp(111_999)));
    assert!(!other.another_client_typed(Timestamp(112_000)), "12 s later");
    assert!(!LastInput { here: true, ..other }.another_client_typed(Timestamp(100_001)));
    // From a daemon of 2.2: no input known.
    let old = pb::KernelSessionChanged {
        kernel_session: Some((&info).try_into().unwrap()),
        last_input_at_ms: None,
        last_input_here: false,
    };
    assert_eq!(KernelSessionChange::try_from(old).unwrap().last_input, None);
}

#[test]
fn paths_links_and_the_hand_over_are_checked_before_they_are_sent() {
    // Spec §13.4, §12.2 "Links", §6.8.
    let host = EnvPath::Host(std::env::temp_dir().join("app"));
    let to = ExecEnv::Wsl { distro: "Ubuntu".into() };
    let request = decoded(&translate_path_request(&host, &to).unwrap());
    assert_eq!(translate_path_query(&request), Ok((host.clone(), to.clone())));
    assert!(translate_path_query(&pb::TranslatePath::default()).is_err());
    // Only absolute paths, so the agent is never handed a relative or option-like one.
    for relative in ["notes.md", "-u", r"..\x", "C:x"] {
        let relative = EnvPath::Host(std::path::PathBuf::from(relative));
        assert!(translate_path_request(&relative, &to).is_err(), "{relative:?}");
        let wire = pb::TranslatePath {
            path: Some((&relative).try_into().unwrap()),
            to: Some((&to).into()),
        };
        assert!(translate_path_query(&wire).is_err(), "{relative:?}");
    }
    let kernel = KernelSessionId::new();
    assert!(resolve_link_request(kernel, "file:///home/u/x.txt").is_ok());
    assert!(resolve_link_request(kernel, "FILE://localhost/C:/x").is_ok());
    let long = "file:///".repeat(2000);
    for bad in ["", "https://example.com/", "file:///a\u{7}", "fil", long.as_str()] {
        assert!(resolve_link_request(kernel, bad).is_err(), "{bad:?}");
    }
    let ubuntu = |path: &str| EnvPath::Wsl { distro: "Ubuntu".into(), path: path.into() };
    let windows = |path: &str| EnvPath::Host(std::path::PathBuf::from(path));
    let link = ResolvedLink {
        path: ubuntu("/home/u/x.txt"),
        host_path: windows(r"\\wsl.localhost\Ubuntu\home\u\x.txt"),
    };
    let wire = decoded(&pb::ResolvedLink::try_from(&link).unwrap());
    assert_eq!(ResolvedLink::try_from(wire), Ok(link.clone()));
    assert_eq!(link.check_for(&to), Ok(()));
    assert!(link.check_for(&ExecEnv::Wsl { distro: "Debian".into() }).is_err(), "not its kernel's");
    let local = ResolvedLink { path: host.clone(), host_path: host.clone() };
    assert_eq!(
        ResolvedLink::try_from(decoded(&pb::ResolvedLink::try_from(&local).unwrap())),
        Ok(local)
    );
    // Spec §12.2 "Links": never a network or device path, nor a foreign or WSL `host_path`,
    // neither encoded nor decoded (the client checks again whatever a daemon sends).
    let raw = |path: &EnvPath, host_path: &EnvPath| pb::ResolvedLink {
        path: Some(path.try_into().unwrap()),
        host_path: Some(host_path.try_into().unwrap()),
    };
    let refused = [
        (ubuntu("/home/u/x.txt"), ubuntu("/home/u/x.txt")),
        (ubuntu("//evil/share"), windows(r"\\evil\share")),
        (windows("//evil/share/doc.pdf"), windows("//evil/share/doc.pdf")),
        (windows(r"/\\evil\share\doc.pdf"), windows(r"/\\evil\share\doc.pdf")),
        (windows(r"\\?\UNC\evil\share\x"), windows(r"\\?\UNC\evil\share\x")),
        (windows(r"\\.\pipe\x"), windows(r"\\.\pipe\x")),
        (ubuntu("/x"), windows(r"\\wsl.localhost\Debian\x")),
        (windows(r"C:\x"), windows(r"C:\y")),
    ];
    for (path, host_path) in refused {
        let link = ResolvedLink { path: path.clone(), host_path: host_path.clone() };
        assert!(link.validate().is_err(), "{link:?}");
        assert!(pb::ResolvedLink::try_from(&link).is_err(), "never encoded: {link:?}");
        assert!(ResolvedLink::try_from(raw(&path, &host_path)).is_err(), "never decoded: {link:?}");
    }
    assert_eq!(
        stop_daemon_request(false, true),
        Ok(pb::StopDaemon { force: false, hand_over: true })
    );
    assert!(stop_daemon_request(true, true).is_err());
}

/// `OutputSize`, `CommandCell`, and `Run` of contract C-2.2, as a client of 2.2 decodes them.
#[derive(Clone, PartialEq, prost::Message)]
struct OldOutputSize {
    #[prost(uint64, tag = "1")]
    lines: u64,
    #[prost(uint64, tag = "4")]
    first_line: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct OldCommandCell {
    #[prost(string, tag = "1")]
    text: String,
    #[prost(bytes = "vec", repeated, tag = "3")]
    runs: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct OldRun {
    #[prost(bytes = "vec", tag = "1")]
    id: Vec<u8>,
    #[prost(uint64, tag = "16")]
    type_ahead_discarded: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct OldHelloAck {
    #[prost(string, tag = "2")]
    daemon_version: String,
    #[prost(bytes = "vec", tag = "6")]
    daemon_instance_id: Vec<u8>,
}

#[test]
fn fields_of_2_3_are_ignored_by_a_reader_of_2_2_and_absent_from_a_writer_of_2_2() {
    // Spec §7.2: minors only add; common.proto evolution rules.
    let size = OutputSize {
        lines: 9,
        bytes: 90,
        longest_line_cells: 3,
        first_line: 4,
        removed: Some(console_domain::output::OutputRemoval::Retention),
    };
    let bytes = crate::common::pb::OutputSize::from(size).encode_to_vec();
    let old = OldOutputSize::decode(bytes.as_slice()).unwrap();
    assert_eq!((old.lines, old.first_line), (9, 4));
    // A writer of 2.2 sends no reason: lines removed, reason not recorded.
    let back = crate::common::pb::OutputSize::decode(old.encode_to_vec().as_slice()).unwrap();
    assert_eq!(OutputSize::try_from(back).unwrap().removed, None);
    // A reason of a later minor reads as none, and never makes the size invalid.
    let later = crate::common::pb::OutputSize { removed: 9, ..size.into() };
    assert_eq!(OutputSize::try_from(later).unwrap().removed, None);

    let cell = crate::common::pb::CommandCell {
        text: "ls".into(),
        draft: None,
        runs: Vec::new(),
        imported: true,
    };
    let old = OldCommandCell::decode(cell.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old.text, "ls");
    let back = crate::common::pb::CommandCell::decode(old.encode_to_vec().as_slice()).unwrap();
    assert!(!back.imported, "a cell of 2.2 is never imported");

    let run = crate::common::pb::Run {
        id: RunId::new().to_wire(),
        type_ahead_discarded: 5,
        pinned: true,
        bookmarked: true,
        ..Default::default()
    };
    let old = OldRun::decode(run.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old.type_ahead_discarded, 5);
    let back = crate::common::pb::Run::decode(old.encode_to_vec().as_slice()).unwrap();
    assert!(!back.pinned && !back.bookmarked);

    let mut ack = crate::common::pb::HelloAck {
        daemon_version: "0.3".into(),
        daemon_instance_id: vec![1; 16],
        ..Default::default()
    };
    let build = crate::common::handshake::daemon_build("0.3.0-7", 1_700_000_000_000).unwrap();
    crate::common::handshake::set_build(&mut ack, Some(&build));
    let old = OldHelloAck::decode(ack.encode_to_vec().as_slice()).unwrap();
    assert_eq!(old.daemon_version, "0.3");
    assert_eq!(crate::common::handshake::daemon_build("", 0), None, "a daemon of 2.2");
    assert_eq!(crate::common::handshake::daemon_build(".hidden", 1), None);
    assert_eq!(crate::common::handshake::daemon_build(&"b".repeat(65), 1), None);
}
