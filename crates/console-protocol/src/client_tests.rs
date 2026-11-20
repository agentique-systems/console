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
            _ => V2_0,
        };
        assert_eq!(introduced_in(&body), introduced, "{body:?}");
        for version in [V2_0, V2_1, V2_2] {
            let checked = check_request(&message, version);
            assert_eq!(checked.is_err(), version < introduced, "{version} {body:?}");
            if let Err(error) = checked {
                assert!(!is_mutating(&body), "none of them carries an operation ID");
                assert_eq!(error.code, ErrorCode::Unsupported);
            }
        }
    }
    assert_eq!(expected_reply(&Request::Complete(Default::default())), Some(Reply::Completions));
    assert_eq!(expected_reply(&Request::QueryHistory(Default::default())), Some(Reply::History));
    assert_eq!(expected_reply(&Request::Search(Default::default())), Some(Reply::SearchResults));
    assert_eq!(
        expected_reply(&Request::DecideClipboard(Default::default())),
        Some(Reply::ClipboardDecided)
    );
    // A daemon of this build serves 2.0 and 2.1 clients.
    for version in [V2_0, V2_1] {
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
    assert_eq!(CURRENT, V2_2);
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
