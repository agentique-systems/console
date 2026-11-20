//! The client ↔ daemon protocol (spec §7): versions, the rules every request follows, and the
//! wire forms of document synchronization (spec §7.4), of the input editor's requests
//! (spec §3.3, §4.8), of search (spec §3.8), and of OSC 52 clipboard writes (spec §12.2).
//!
//! The schema is `proto/console/client/v1/client.proto` ([`pb`]); its comments name the reply
//! of every request. Every request gets exactly one answer: that reply or an error (spec §7.5).
//! Mutating requests carry an [`OperationKey`] and are applied at most once within
//! [`IDEMPOTENCY_WINDOW`], across reconnects: an [`OperationId`] per request, or, for the
//! high-rate requests of [`uses_sequence`] since 2.1, a [`SequencedId`] whose stream the daemon
//! remembers instead of every request.

use std::time::Duration;

use console_domain::clipboard::{ClipboardRequest, ClipboardVerdict};
use console_domain::completion::{CompletionRequest, Completions};
use console_domain::document::{Delta, Snapshot};
use console_domain::history::{HistoryQuery, TextFilter, TextMatch};
use console_domain::ids::{KernelSessionId, SurfaceId, ViewId};
use console_domain::limits::{COMPLETION_DEADLINE_MS, MAX_COMPLETION_DEADLINE_MS};
use console_domain::search::{
    SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope,
};
use console_domain::workspace::{LayoutError, LayoutNode};
use prost::Message;

use crate::common::convert::{
    ConvertError, WireId, clipboard_verdict_from_wire, clipboard_verdict_to_wire,
    completion_items_to_wire, id, kernel_completion_from_wire, kernel_completion_to_wire,
    optional_id, optional_id_bytes, optional_path, wire_needs_c2_2_keys,
};
use crate::common::error::{ErrorCode, RemoteError};
use crate::common::handshake::ClientKind;
use crate::version::ProtocolVersion;

/// Generated types of package `console.client.v1`.
pub use crate::wire::console::client::v1 as pb;

use pb::client_message::Body as Request;
use pb::server_message::Body as Answer;

/// Client protocol 2.0 (contract C-2.0).
pub const V2_0: ProtocolVersion = ProtocolVersion::new(2, 0);

/// Client protocol 2.1 (contract C-2.1): completion and history requests, sequenced operation
/// IDs, marker lines, and the discarded type-ahead of a run.
pub const V2_1: ProtocolVersion = ProtocolVersion::new(2, 1);

/// Client protocol 2.2 (contract C-2.2): search within output, the modifier and media keys, a
/// key's shifted character and Windows virtual key, and OSC 52 clipboard writes.
pub const V2_2: ProtocolVersion = ProtocolVersion::new(2, 2);

/// The client protocol version this build implements. Major 2 follows the earlier `console.v1`
/// protocol (major 1), so that either side of such a mismatch refuses the handshake. A peer of
/// 2.0 or 2.1 negotiates its version (spec §7.2: minors only add).
pub const CURRENT: ProtocolVersion = V2_2;

/// Versions a daemon of this build serves: 2.0, 2.1, and 2.2, by negotiation.
pub const DAEMON_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// Versions a client of this build speaks. The GUI supports the current and the previous major
/// (spec §6.8); 2 is the first major of this protocol, so there is no previous one yet.
pub const CLIENT_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// The client kinds the daemon's client endpoint accepts (spec §7.2).
pub const ACCEPTED_KINDS: &[ClientKind] = &[ClientKind::Gui, ClientKind::Cli, ClientKind::Crop];

/// How long a mutating request stays idempotent: 5 minutes *(tunable)* (spec §7.5).
pub const IDEMPOTENCY_WINDOW: Duration = Duration::from_secs(5 * 60);

/// The margin on both sides of [`IDEMPOTENCY_WINDOW`]: 30 seconds *(tunable)*. The daemon
/// remembers an operation for the window plus the margin, and a client repeats one only while
/// it is younger than the window minus the margin, so a repeat sent just inside the window and
/// delivered late never finds its operation forgotten and is never carried out twice.
pub const IDEMPOTENCY_MARGIN: Duration = Duration::from_secs(30);

// The margin leaves a client a window to repeat in.
const _: () = assert!(IDEMPOTENCY_MARGIN.as_secs() * 2 < IDEMPOTENCY_WINDOW.as_secs());

/// The idempotency key of a mutating request (spec §7.5): 16 bytes chosen by the client. A
/// client that repeats a request after a lost connection repeats its operation ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OperationId([u8; 16]);

impl OperationId {
    /// A fresh operation ID (a UUIDv7).
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7().into_bytes())
    }

    /// The operation ID from its wire bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The wire bytes.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

impl Default for OperationId {
    fn default() -> Self {
        Self::new()
    }
}

/// A stream of sequenced operations (since 2.1): 16 bytes chosen by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId([u8; 16]);

impl StreamId {
    /// A fresh stream ID (a UUIDv7).
    #[must_use]
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7().into_bytes())
    }

    /// The stream ID from its wire bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// The wire bytes.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; 16] {
        self.0
    }
}

impl Default for StreamId {
    fn default() -> Self {
        Self::new()
    }
}

/// A sequenced operation ID (since 2.1; spec §7.5): the request's stream and its counter, which
/// grows by exactly one per request of the stream. The daemon remembers, per stream, only the
/// highest counter it carried out and that request's answer, for [`IDEMPOTENCY_WINDOW`] (plus
/// [`IDEMPOTENCY_MARGIN`]) after the stream's last use: a repeat of that request is answered
/// again and not carried out, and a lower counter or a skipped one is refused (`UNSUPPORTED`)
/// and not carried out. Only the requests of [`uses_sequence`] carry one.
///
/// A stream belongs to one daemon process (one daemon instance ID, spec §7.2): the daemon keeps
/// streams in memory only and never persists them, whatever it does with plain operation IDs.
/// After a reconnect to another daemon instance a client never repeats an unanswered sequenced
/// request, and it starts a new stream for the requests that follow; it starts a new stream
/// after a refused skipped counter too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SequencedId {
    /// The stream.
    pub stream: StreamId,
    /// The request's place in its stream, from 1.
    pub counter: u64,
}

impl SequencedId {
    /// Length of the wire form: the stream, then the counter big-endian.
    pub const WIRE_LEN: usize = 24;

    /// The plain operation ID this request carries to a 2.0 daemon, which does not know
    /// sequences: the stream ID with the counter XORed into its last 8 bytes. A repeat carries
    /// the same one and stays idempotent; another counter of the stream gives another ID, and
    /// another stream almost surely does too, because those bytes are the random part of the
    /// stream's UUIDv7 (the first 8 hold its millisecond, which streams created together
    /// share).
    #[must_use]
    pub fn as_operation_id(self) -> OperationId {
        let mut bytes = self.stream.0;
        for (byte, counter) in bytes[8..].iter_mut().zip(self.counter.to_be_bytes()) {
            *byte ^= counter;
        }
        OperationId(bytes)
    }
}

/// The idempotency key of a mutating request (spec §7.5): what its `operation_id` field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationKey {
    /// An operation ID of its own: 16 bytes.
    Unique(OperationId),
    /// A place in a stream of operations: 24 bytes (since 2.1).
    Sequenced(SequencedId),
}

impl OperationKey {
    /// The bytes of the `operation_id` field.
    #[must_use]
    pub fn to_wire(self) -> Vec<u8> {
        match self {
            OperationKey::Unique(id) => id.0.to_vec(),
            OperationKey::Sequenced(SequencedId { stream, counter }) => {
                let mut bytes = Vec::with_capacity(SequencedId::WIRE_LEN);
                bytes.extend_from_slice(&stream.0);
                bytes.extend_from_slice(&counter.to_be_bytes());
                bytes
            }
        }
    }

    /// The key in an `operation_id` field: `None` when it is empty; an error for any length
    /// other than 16 and 24, and for counter 0.
    pub fn from_wire(bytes: &[u8]) -> Result<Option<OperationKey>, RemoteError> {
        let malformed = |why: &str| Err(RemoteError::new(ErrorCode::Unsupported, why));
        if let Ok(id) = <[u8; 16]>::try_from(bytes) {
            return Ok(Some(OperationKey::Unique(OperationId(id))));
        }
        if let Ok(id) = <[u8; SequencedId::WIRE_LEN]>::try_from(bytes) {
            let mut stream = [0u8; 16];
            stream.copy_from_slice(&id[..16]);
            let mut counter = [0u8; 8];
            counter.copy_from_slice(&id[16..]);
            let counter = u64::from_be_bytes(counter);
            if counter == 0 {
                return malformed("a sequenced operation id counts from 1");
            }
            let stream = StreamId(stream);
            return Ok(Some(OperationKey::Sequenced(SequencedId { stream, counter })));
        }
        if bytes.is_empty() {
            return Ok(None);
        }
        malformed("an operation id has 16 bytes, or 24 when sequenced")
    }
}

/// The kind of successful reply a request gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)] // One variant per reply arm of `ServerMessage`, same names.
pub enum Reply {
    Done,
    Workspaces,
    Views,
    Surfaces,
    KernelSessions,
    Profiles,
    Workspace,
    View,
    Surface,
    Cell,
    Run,
    KernelSession,
    Size,
    InputAccepted,
    DocumentSubscribed,
    OutputLines,
    DaemonStatus,
    DaemonStopping,
    PaneDraft,
    Completions,
    History,
    SearchResults,
    ClipboardDecided,
}

/// The reply a request gets when it succeeds; `None` for `hello`, which is answered by the
/// handshake.
#[must_use]
pub fn expected_reply(request: &Request) -> Option<Reply> {
    let reply = match request {
        Request::Hello(_) => return None,
        Request::ListWorkspaces(_) => Reply::Workspaces,
        Request::ListViews(_) => Reply::Views,
        Request::ListSurfaces(_) => Reply::Surfaces,
        Request::ListKernelSessions(_) => Reply::KernelSessions,
        Request::ListProfiles(_) => Reply::Profiles,
        Request::GetPaneDraft(_) => Reply::PaneDraft,
        Request::Search(_) => Reply::SearchResults,
        Request::CreateWorkspace(_) | Request::RenameWorkspace(_) => Reply::Workspace,
        Request::CreateView(_)
        | Request::RenameView(_)
        | Request::ReopenView(_)
        | Request::CloseView(_)
        | Request::ApplyLayout(_) => Reply::View,
        Request::CreateSurface(_) | Request::RenameSurface(_) => Reply::Surface,
        Request::InsertCell(_) | Request::EditCell(_) => Reply::Cell,
        Request::SubmitCommand(_) | Request::RunCell(_) => Reply::Run,
        Request::StartKernel(_) | Request::RestartKernel(_) => Reply::KernelSession,
        Request::Resize(_) => Reply::Size,
        Request::Input(_) => Reply::InputAccepted,
        Request::SubscribeDocument(_) => Reply::DocumentSubscribed,
        Request::FetchOutput(_) => Reply::OutputLines,
        Request::DaemonStatus(_) => Reply::DaemonStatus,
        Request::StopDaemon(_) => Reply::DaemonStopping,
        Request::Complete(_) => Reply::Completions,
        Request::QueryHistory(_) => Reply::History,
        Request::DecideClipboard(_) => Reply::ClipboardDecided,
        Request::SetPaneState(_)
        | Request::SubscribeKernelSessions(_)
        | Request::DeleteWorkspace(_)
        | Request::DeleteSurface(_)
        | Request::MoveCell(_)
        | Request::DeleteCell(_)
        | Request::InterruptRun(_)
        | Request::CancelRun(_)
        | Request::ClearOutput(_)
        | Request::EndKernel(_)
        | Request::UnsubscribeDocument(_)
        | Request::SubscribeScreen(_)
        | Request::UnsubscribeScreen(_)
        | Request::UnsubscribeKernelSessions(_) => Reply::Done,
    };
    Some(reply)
}

/// The reply kind of an answer; `None` for errors, the handshake, and stream messages.
#[must_use]
pub fn reply_kind(answer: &Answer) -> Option<Reply> {
    Some(match answer {
        Answer::Done(_) => Reply::Done,
        Answer::Workspaces(_) => Reply::Workspaces,
        Answer::Views(_) => Reply::Views,
        Answer::Surfaces(_) => Reply::Surfaces,
        Answer::KernelSessions(_) => Reply::KernelSessions,
        Answer::Profiles(_) => Reply::Profiles,
        Answer::Workspace(_) => Reply::Workspace,
        Answer::View(_) => Reply::View,
        Answer::Surface(_) => Reply::Surface,
        Answer::Cell(_) => Reply::Cell,
        Answer::Run(_) => Reply::Run,
        Answer::KernelSession(_) => Reply::KernelSession,
        Answer::Size(_) => Reply::Size,
        Answer::InputAccepted(_) => Reply::InputAccepted,
        Answer::DocumentSubscribed(_) => Reply::DocumentSubscribed,
        Answer::OutputLines(_) => Reply::OutputLines,
        Answer::DaemonStatus(_) => Reply::DaemonStatus,
        Answer::DaemonStopping(_) => Reply::DaemonStopping,
        Answer::PaneDraft(_) => Reply::PaneDraft,
        Answer::Completions(_) => Reply::Completions,
        Answer::History(_) => Reply::History,
        Answer::SearchResults(_) => Reply::SearchResults,
        Answer::ClipboardDecided(_) => Reply::ClipboardDecided,
        Answer::Error(_)
        | Answer::HelloAck(_)
        | Answer::SnapshotPage(_)
        | Answer::Delta(_)
        | Answer::Screen(_)
        | Answer::KernelSessionChanged(_)
        | Answer::Unsubscribed(_)
        | Answer::ClipboardRequest(_)
        | Answer::ClipboardSettled(_) => return None,
    })
}

/// True when `answer` is a valid answer to `request`: its reply kind or an error (spec §7.5).
#[must_use]
pub fn answers(request: &Request, answer: &Answer) -> bool {
    matches!(answer, Answer::Error(_))
        || (reply_kind(answer).is_some() && reply_kind(answer) == expected_reply(request))
}

/// True for requests that change daemon state and therefore carry an operation ID (spec
/// §7.5): everything except the handshake, queries, subscriptions, fetches, and
/// `decide_clipboard`, which is idempotent by its own rule (the first decision for a kernel
/// session counts; a repeat changes nothing).
#[must_use]
pub fn is_mutating(request: &Request) -> bool {
    !matches!(
        request,
        Request::Hello(_)
            | Request::ListWorkspaces(_)
            | Request::ListViews(_)
            | Request::ListSurfaces(_)
            | Request::ListKernelSessions(_)
            | Request::ListProfiles(_)
            | Request::GetPaneDraft(_)
            | Request::Search(_)
            | Request::SubscribeDocument(_)
            | Request::UnsubscribeDocument(_)
            | Request::SubscribeScreen(_)
            | Request::UnsubscribeScreen(_)
            | Request::SubscribeKernelSessions(_)
            | Request::UnsubscribeKernelSessions(_)
            | Request::FetchOutput(_)
            | Request::DaemonStatus(_)
            | Request::Complete(_)
            | Request::QueryHistory(_)
            | Request::DecideClipboard(_)
    )
}

/// The requests that may carry a [`SequencedId`] instead of an [`OperationId`] (since 2.1):
/// the high-rate ones, `input`, `resize`, and `set_pane_state`.
#[must_use]
pub fn uses_sequence(request: &Request) -> bool {
    matches!(request, Request::Input(_) | Request::Resize(_) | Request::SetPaneState(_))
}

/// The protocol version that introduced a request, or what it carries: a connection that
/// negotiated an earlier one gets `UNSUPPORTED` for it ([`check_request`]), and a client does
/// not send it there. An `input` of a named key that is not of C-2.0 (the modifier and media
/// keys, and keys of later minors; [`crate::common::convert::is_c2_0_named_key`]) is of 2.2.
#[must_use]
pub fn introduced_in(request: &Request) -> ProtocolVersion {
    match request {
        Request::Complete(_) | Request::QueryHistory(_) => V2_1,
        Request::Search(_) | Request::DecideClipboard(_) => V2_2,
        Request::Input(pb::Input { event: Some(event), .. }) if wire_needs_c2_2_keys(event) => V2_2,
        _ => V2_0,
    }
}

/// How long the daemon waits for a kernel's completions when a client asks for `deadline_ms`
/// (spec §4.8): 0 is the default of 150 ms *(tunable)*, and no client gets more than
/// [`MAX_COMPLETION_DEADLINE_MS`].
#[must_use]
pub fn completion_deadline(deadline_ms: u32) -> Duration {
    let ms = if deadline_ms == 0 { COMPLETION_DEADLINE_MS } else { deadline_ms };
    Duration::from_millis(u64::from(ms.min(MAX_COMPLETION_DEADLINE_MS)))
}

/// Fills one page of a list reply: items in order, at most `limit` of them (0: no count limit),
/// ending early so that their encoded size stays within `budget` bytes, but never empty while
/// items remain. Returns the page and whether items remain after it (the reply's `more`).
///
/// Every list item is bounded (`console_domain::limits`) so that one item fits a frame with room
/// to spare; a `budget` of [`crate::common::STREAM_TARGET_LEN`] keeps pages near the stream
/// target (spec §7.2).
pub fn take_page<T: Message>(
    items: impl IntoIterator<Item = T>,
    limit: usize,
    budget: usize,
) -> (Vec<T>, bool) {
    let mut items = items.into_iter().peekable();
    let mut page = Vec::new();
    let mut size = 0usize;
    while let Some(item) = items.peek() {
        let len = item.encoded_len() + 8;
        let full = (limit != 0 && page.len() >= limit) || (!page.is_empty() && size + len > budget);
        if full {
            break;
        }
        size += len;
        if let Some(item) = items.next() {
            page.push(item);
        }
    }
    let more = items.peek().is_some();
    (page, more)
}

/// Checks a request after the handshake, on a connection that negotiated `negotiated`: a
/// non-zero request ID, a body other than `hello` that this version knows
/// ([`introduced_in`]), and an operation key exactly on mutating requests, sequenced only on
/// [`uses_sequence`] requests from 2.1. Returns the operation key, if any. Every refusal is
/// `UNSUPPORTED` (spec §7.3: a malformed request).
pub fn check_request(
    message: &pb::ClientMessage,
    negotiated: ProtocolVersion,
) -> Result<Option<OperationKey>, RemoteError> {
    let unsupported = |why: &str| Err(RemoteError::new(ErrorCode::Unsupported, why));
    if message.request_id == 0 {
        return unsupported("request id 0");
    }
    let Some(body) = &message.body else { return unsupported("request without a body") };
    if matches!(body, Request::Hello(_)) {
        return unsupported("hello after the handshake");
    }
    if negotiated < introduced_in(body) {
        return unsupported("the request is not part of the protocol version of this connection");
    }
    match (is_mutating(body), OperationKey::from_wire(&message.operation_id)?) {
        (true, Some(OperationKey::Sequenced(_))) if negotiated < V2_1 || !uses_sequence(body) => {
            unsupported("only input, resize, and pane state carry a sequenced id, from 2.1")
        }
        (true, Some(key)) => Ok(Some(key)),
        (true, None) => unsupported("a mutating request needs an operation id"),
        (false, None) => Ok(None),
        (false, Some(_)) => unsupported("only mutating requests carry an operation id"),
    }
}

/// Builds an `apply_layout` request after checking the layout as the daemon will: canonical
/// form, at most [`console_domain::limits::MAX_PANES_PER_VIEW`] panes, splits nested at most
/// [`console_domain::limits::MAX_LAYOUT_DEPTH`] deep (spec §3.9, §7.2). A layout that fails
/// would be refused, or would not decode at all, so a client never sends one.
pub fn apply_layout_request(
    view: ViewId,
    expected_revision: u64,
    layout: Option<&LayoutNode>,
) -> Result<pb::ApplyLayout, LayoutError> {
    if let Some(layout) = layout {
        layout.validate()?;
    }
    Ok(pb::ApplyLayout { view: view.to_wire(), expected_revision, layout: layout.map(Into::into) })
}

// ---------------------------------------------------------------------------------------------
// The input editor (spec §3.3, §4.8; since 2.1)
// ---------------------------------------------------------------------------------------------

/// A `complete` request for the text of `request` in `surface`'s input editor, waiting at most
/// `deadline_ms` for the kernel (0: the daemon's default; see [`completion_deadline`]).
#[must_use]
pub fn complete_request(
    surface: SurfaceId,
    request: &CompletionRequest,
    deadline_ms: u32,
) -> pb::Complete {
    pb::Complete {
        surface: surface.to_wire(),
        before: request.before.clone(),
        after: request.after.clone(),
        deadline_ms,
    }
}

/// The text of a `complete` request, checked ([`CompletionRequest::validate`]).
impl TryFrom<&pb::Complete> for CompletionRequest {
    type Error = ConvertError;

    fn try_from(complete: &pb::Complete) -> Result<Self, ConvertError> {
        let request =
            CompletionRequest { before: complete.before.clone(), after: complete.after.clone() };
        request
            .validate()
            .map_err(|e| ConvertError::Invalid { field: "complete", reason: e.to_string() })?;
        Ok(request)
    }
}

/// A reply as the daemon sends it: its items cut to fit one frame
/// ([`completion_items_to_wire`]); `truncated` also when they were cut here.
impl From<&Completions> for pb::Completions {
    fn from(completions: &Completions) -> Self {
        let (items, cut) = completion_items_to_wire(&completions.items);
        pb::Completions {
            items,
            truncated: completions.truncated || cut,
            kernel: kernel_completion_to_wire(completions.kernel),
        }
    }
}

/// A reply from the wire, checked ([`Completions::validate`]).
impl TryFrom<pb::Completions> for Completions {
    type Error = ConvertError;

    fn try_from(completions: pb::Completions) -> Result<Self, ConvertError> {
        let completions = Completions {
            items: completions
                .items
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, ConvertError>>()?,
            truncated: completions.truncated,
            kernel: kernel_completion_from_wire(completions.kernel)?,
        };
        completions
            .validate()
            .map_err(|e| ConvertError::Invalid { field: "completions", reason: e.to_string() })?;
        Ok(completions)
    }
}

/// The filters of a `query_history` request; its page (`after`, `limit`) is left empty.
impl TryFrom<&HistoryQuery> for pb::QueryHistory {
    type Error = ConvertError;

    fn try_from(query: &HistoryQuery) -> Result<Self, ConvertError> {
        let text = query.text.as_ref().map(|filter| {
            let mode = match filter.mode {
                TextMatch::Prefix => pb::TextMatch::Prefix,
                TextMatch::Substring => pb::TextMatch::Substring,
            };
            pb::TextFilter {
                text: filter.text.clone(),
                mode: mode as i32,
                ignore_case: filter.ignore_case,
            }
        });
        Ok(pb::QueryHistory {
            workspace: optional_id_bytes(query.workspace),
            directory: query
                .directory
                .as_ref()
                .map(crate::common::pb::EnvPath::try_from)
                .transpose()?,
            text,
            after: Vec::new(),
            limit: 0,
        })
    }
}

/// The filters of a `query_history` request, checked ([`HistoryQuery::validate`]). Its page is
/// read from the message: `after` with [`optional_id`], `limit` as it is.
impl TryFrom<&pb::QueryHistory> for HistoryQuery {
    type Error = ConvertError;

    fn try_from(query: &pb::QueryHistory) -> Result<Self, ConvertError> {
        let text = match &query.text {
            None => None,
            Some(filter) => Some(TextFilter {
                text: filter.text.clone(),
                mode: match pb::TextMatch::try_from(filter.mode) {
                    Ok(pb::TextMatch::Prefix) => TextMatch::Prefix,
                    Ok(pb::TextMatch::Substring) => TextMatch::Substring,
                    Ok(pb::TextMatch::Unspecified) | Err(_) => {
                        return Err(ConvertError::UnknownEnum("mode"));
                    }
                },
                ignore_case: filter.ignore_case,
            }),
        };
        let history = HistoryQuery {
            workspace: optional_id("workspace", &query.workspace)?,
            directory: optional_path(query.directory.clone())?,
            text,
        };
        history
            .validate()
            .map_err(|e| ConvertError::Invalid { field: "query_history", reason: e.to_string() })?;
        Ok(history)
    }
}

// ---------------------------------------------------------------------------------------------
// Search (spec §3.4, §3.8, §10.5, F-019; since 2.2)
// ---------------------------------------------------------------------------------------------

impl From<&SearchPosition> for pb::SearchPosition {
    fn from(position: &SearchPosition) -> Self {
        pb::SearchPosition {
            source: Some(position.source.into()),
            line: position.line,
            offset: position.offset,
        }
    }
}

impl TryFrom<pb::SearchPosition> for SearchPosition {
    type Error = ConvertError;

    fn try_from(position: pb::SearchPosition) -> Result<Self, ConvertError> {
        Ok(SearchPosition {
            source: position.source.ok_or(ConvertError::Missing("source"))?.try_into()?,
            line: position.line,
            offset: position.offset,
        })
    }
}

/// A `search` request as a client sends it.
impl From<&SearchRequest> for pb::Search {
    fn from(request: &SearchRequest) -> Self {
        use pb::search::Scope;
        let scope = match request.scope {
            SearchScope::Cell(cell) => Scope::Cell(cell.to_wire()),
            SearchScope::Surface(surface) => Scope::Surface(surface.to_wire()),
        };
        pb::Search {
            scope: Some(scope),
            text: request.query.text.clone(),
            ignore_case: request.query.ignore_case,
            after: request.after.as_ref().map(Into::into),
            limit: request.limit,
        }
    }
}

/// A `search` request from the wire, checked ([`SearchQuery::validate`]). It needs a scope: one
/// of a later minor reads as none.
impl TryFrom<&pb::Search> for SearchRequest {
    type Error = ConvertError;

    fn try_from(search: &pb::Search) -> Result<Self, ConvertError> {
        use pb::search::Scope;
        let scope = match search.scope.as_ref().ok_or(ConvertError::Missing("scope"))? {
            Scope::Cell(cell) => SearchScope::Cell(id("scope.cell", cell)?),
            Scope::Surface(surface) => SearchScope::Surface(id("scope.surface", surface)?),
        };
        let query = SearchQuery { text: search.text.clone(), ignore_case: search.ignore_case };
        query
            .validate()
            .map_err(|e| ConvertError::Invalid { field: "search", reason: e.to_string() })?;
        Ok(SearchRequest {
            scope,
            query,
            after: search.after.clone().map(TryInto::try_into).transpose()?,
            limit: search.limit,
        })
    }
}

impl From<&SearchMatch> for pb::SearchMatch {
    fn from(found: &SearchMatch) -> Self {
        pb::SearchMatch { cell: found.cell.to_wire(), at: Some((&found.at).into()), len: found.len }
    }
}

impl TryFrom<pb::SearchMatch> for SearchMatch {
    type Error = ConvertError;

    fn try_from(found: pb::SearchMatch) -> Result<Self, ConvertError> {
        Ok(SearchMatch {
            cell: id("cell", &found.cell)?,
            at: found.at.ok_or(ConvertError::Missing("at"))?.try_into()?,
            len: found.len,
        })
    }
}

/// A page of results as the daemon sends it. A page of at most
/// [`console_domain::limits::MAX_SEARCH_MATCHES`] matches always fits one frame.
impl From<&SearchPage> for pb::SearchResults {
    fn from(page: &SearchPage) -> Self {
        pb::SearchResults {
            matches: page.matches.iter().map(Into::into).collect(),
            next: page.next.as_ref().map(Into::into),
            unsearchable: page.unsearchable,
        }
    }
}

/// A page of results from the wire, checked as far as it can be without its request
/// ([`SearchPage::validate`] without `after`); a client checks it against its `after` as well.
impl TryFrom<pb::SearchResults> for SearchPage {
    type Error = ConvertError;

    fn try_from(page: pb::SearchResults) -> Result<Self, ConvertError> {
        let page = SearchPage {
            matches: page
                .matches
                .into_iter()
                .map(TryInto::try_into)
                .collect::<Result<_, ConvertError>>()?,
            next: page.next.map(TryInto::try_into).transpose()?,
            unsearchable: page.unsearchable,
        };
        page.validate(None).map_err(|e| ConvertError::Invalid {
            field: "search_results",
            reason: e.to_string(),
        })?;
        Ok(page)
    }
}

// ---------------------------------------------------------------------------------------------
// OSC 52 clipboard writes (spec §5.6, §12.2; since 2.2)
// ---------------------------------------------------------------------------------------------

/// A `clipboard_request` stream message as the daemon sends it.
impl From<&ClipboardRequest> for pb::ClipboardRequest {
    fn from(request: &ClipboardRequest) -> Self {
        pb::ClipboardRequest {
            kernel_session: request.kernel_session.to_wire(),
            surface: request.surface.to_wire(),
            write: Some((&request.write).into()),
            ask: request.ask,
        }
    }
}

/// A `clipboard_request` from the wire, checked (`ClipboardWrite::validate`).
impl TryFrom<pb::ClipboardRequest> for ClipboardRequest {
    type Error = ConvertError;

    fn try_from(request: pb::ClipboardRequest) -> Result<Self, ConvertError> {
        Ok(ClipboardRequest {
            kernel_session: id("kernel_session", &request.kernel_session)?,
            surface: id("surface", &request.surface)?,
            write: request.write.ok_or(ConvertError::Missing("write"))?.try_into()?,
            ask: request.ask,
        })
    }
}

/// The verdict on a kernel session's OSC 52 writes, as the reply `clipboard_decided` and the
/// stream message `clipboard_settled` carry it (since 2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClipboardSettled {
    /// The kernel session.
    pub kernel_session: KernelSessionId,
    /// The verdict in effect; an unknown or unspecified one reads as undecided.
    pub verdict: ClipboardVerdict,
}

impl From<&ClipboardSettled> for pb::ClipboardDecided {
    fn from(settled: &ClipboardSettled) -> Self {
        pb::ClipboardDecided {
            kernel_session: settled.kernel_session.to_wire(),
            verdict: clipboard_verdict_to_wire(settled.verdict),
        }
    }
}

impl TryFrom<pb::ClipboardDecided> for ClipboardSettled {
    type Error = ConvertError;

    fn try_from(decided: pb::ClipboardDecided) -> Result<Self, ConvertError> {
        Ok(ClipboardSettled {
            kernel_session: id("kernel_session", &decided.kernel_session)?,
            verdict: clipboard_verdict_from_wire(decided.verdict),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Document synchronization (spec §7.4 kind 1)
// ---------------------------------------------------------------------------------------------

impl TryFrom<&Delta> for pb::DocumentDelta {
    type Error = ConvertError;

    fn try_from(delta: &Delta) -> Result<Self, ConvertError> {
        Ok(pb::DocumentDelta {
            document: delta.document.to_wire(),
            seq: delta.seq,
            changes: delta.changes.iter().map(TryInto::try_into).collect::<Result<_, _>>()?,
        })
    }
}

impl TryFrom<pb::DocumentDelta> for Delta {
    type Error = ConvertError;

    fn try_from(delta: pb::DocumentDelta) -> Result<Self, ConvertError> {
        Ok(Delta {
            document: id("document", &delta.document)?,
            seq: delta.seq,
            changes: delta.changes.into_iter().map(TryInto::try_into).collect::<Result<_, _>>()?,
        })
    }
}

/// Splits a snapshot into pages of about `target_bytes` each (spec §7.2: stream messages target
/// 64 KiB; §7.4: snapshots are sent in pages). A page holds at least one record, so a record
/// larger than the target gets a page of its own. There is always at least one page.
pub fn snapshot_pages(
    snapshot: &Snapshot,
    target_bytes: usize,
) -> Result<Vec<pb::DocumentSnapshotPage>, ConvertError> {
    let blank = |page: u32| pb::DocumentSnapshotPage {
        document: snapshot.document.to_wire(),
        surface: snapshot.surface.to_wire(),
        seq: snapshot.seq,
        page,
        more: true,
        cells: Vec::new(),
        runs: Vec::new(),
    };
    let mut pages = vec![blank(0)];
    let mut size = 0usize;
    let mut fits = |pages: &mut Vec<pb::DocumentSnapshotPage>, len: usize| {
        let last = pages.len() - 1;
        let empty = pages[last].cells.is_empty() && pages[last].runs.is_empty();
        if !empty && size + len > target_bytes {
            let next = u32::try_from(pages.len()).unwrap_or(u32::MAX);
            pages.push(blank(next));
            size = 0;
        }
        size += len;
    };
    for cell in &snapshot.cells {
        let cell = crate::common::pb::Cell::from(cell);
        fits(&mut pages, cell.encoded_len() + 8);
        if let Some(page) = pages.last_mut() {
            page.cells.push(cell);
        }
    }
    for run in &snapshot.runs {
        let run = crate::common::pb::Run::try_from(run)?;
        fits(&mut pages, run.encoded_len() + 8);
        if let Some(page) = pages.last_mut() {
            page.runs.push(run);
        }
    }
    if let Some(page) = pages.last_mut() {
        page.more = false;
    }
    Ok(pages)
}

/// Collects the pages of one snapshot in order and yields the [`Snapshot`] with the last page.
/// A page out of order, or from another snapshot, is an error: the client resubscribes.
#[derive(Debug, Default)]
pub struct SnapshotAssembler {
    partial: Option<Snapshot>,
    next_page: u32,
}

impl SnapshotAssembler {
    /// An assembler waiting for page 0.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the next page; returns the snapshot when `page.more` is false.
    pub fn push(
        &mut self,
        page: pb::DocumentSnapshotPage,
    ) -> Result<Option<Snapshot>, ConvertError> {
        let out_of_order = || ConvertError::Invalid {
            field: "page",
            reason: "out of order or from another snapshot".into(),
        };
        if page.page != self.next_page {
            return Err(out_of_order());
        }
        let document = id("document", &page.document)?;
        let surface = id("surface", &page.surface)?;
        let snapshot = self.partial.get_or_insert_with(|| Snapshot {
            document,
            surface,
            seq: page.seq,
            cells: Vec::new(),
            runs: Vec::new(),
        });
        if snapshot.document != document || snapshot.surface != surface || snapshot.seq != page.seq
        {
            return Err(out_of_order());
        }
        for cell in page.cells {
            snapshot.cells.push(cell.try_into()?);
        }
        for run in page.runs {
            snapshot.runs.push(run.try_into()?);
        }
        self.next_page += 1;
        if page.more {
            return Ok(None);
        }
        self.next_page = 0;
        Ok(self.partial.take())
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
