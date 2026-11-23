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

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::time::Duration;

use console_domain::clipboard::{ClipboardRequest, ClipboardVerdict};
use console_domain::completion::{CompletionRequest, Completions};
use console_domain::document::{Delta, NewCell, Snapshot};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::{HistoryQuery, TextFilter, TextMatch};
use console_domain::ids::{
    AssetId, CellId, DocumentId, ItemId, KernelSessionId, ProfileId, RunId, SurfaceId, ViewId,
    WorkspaceId,
};
use console_domain::item::validate_content;
use console_domain::kernel::{KernelSessionInfo, Profile, is_valid_name};
use console_domain::limits::{
    COMPLETION_DEADLINE_MS, MAX_ASSET_BYTES, MAX_ASSET_PART_BYTES, MAX_BATCH_CELLS,
    MAX_CELL_TEXT_BYTES, MAX_COMPLETION_DEADLINE_MS, MAX_LINK_URI_BYTES, MAX_RUNBOOK_CELLS,
    has_control_chars,
};
use console_domain::run::RunMarks;
use console_domain::search::{
    SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope,
};
use console_domain::time::Timestamp;
use console_domain::workspace::{
    LayoutError, LayoutNode, Surface, View, Workspace, WorkspaceSettings,
};
use prost::Message;

use crate::common::MAX_FRAME_LEN;
use crate::common::convert::{
    ConvertError, WireId, clipboard_verdict_from_wire, clipboard_verdict_to_wire,
    completion_items_to_wire, id, ids, kernel_completion_from_wire, kernel_completion_to_wire,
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

/// Client protocol 2.3 (contract C-2.3): run marks, run batches, imported cells and runbook
/// import, typed output items and assets, workspace settings, the workbench stream, profiles on
/// demand, paths and links, the typing indicator's data, the daemon's build, and `hand_over`.
pub const V2_3: ProtocolVersion = ProtocolVersion::new(2, 3);

/// The client protocol version this build implements. Major 2 follows the earlier `console.v1`
/// protocol (major 1), so that either side of such a mismatch refuses the handshake. A peer of
/// 2.0, 2.1, or 2.2 negotiates its version (spec §7.2: minors only add).
pub const CURRENT: ProtocolVersion = V2_3;

/// Versions a daemon of this build serves: 2.0 to 2.3, by negotiation.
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
    RunsQueued,
    ItemContent,
    AssetPart,
    WorkspaceSettings,
    WorkbenchSubscribed,
    ProfilesDetected,
    TranslatedPath,
    ResolvedLink,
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
        Request::CreateSurface(_) | Request::RenameSurface(_) | Request::ImportRunbook(_) => {
            Reply::Surface
        }
        Request::InsertCell(_) | Request::EditCell(_) => Reply::Cell,
        Request::SubmitCommand(_) | Request::RunCell(_) | Request::SetRunMarks(_) => Reply::Run,
        Request::RunCells(_) => Reply::RunsQueued,
        Request::StartKernel(_) | Request::RestartKernel(_) => Reply::KernelSession,
        Request::Resize(_) => Reply::Size,
        Request::Input(_) => Reply::InputAccepted,
        Request::SubscribeDocument(_) => Reply::DocumentSubscribed,
        Request::SubscribeWorkbench(_) => Reply::WorkbenchSubscribed,
        Request::FetchOutput(_) => Reply::OutputLines,
        Request::FetchItem(_) => Reply::ItemContent,
        Request::FetchAsset(_) => Reply::AssetPart,
        Request::DaemonStatus(_) => Reply::DaemonStatus,
        Request::StopDaemon(_) => Reply::DaemonStopping,
        Request::Complete(_) => Reply::Completions,
        Request::QueryHistory(_) => Reply::History,
        Request::DecideClipboard(_) => Reply::ClipboardDecided,
        Request::GetWorkspaceSettings(_) | Request::SetWorkspaceSettings(_) => {
            Reply::WorkspaceSettings
        }
        Request::DetectProfiles(_) => Reply::ProfilesDetected,
        Request::TranslatePath(_) => Reply::TranslatedPath,
        Request::ResolveLink(_) => Reply::ResolvedLink,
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
        | Request::UnsubscribeKernelSessions(_)
        | Request::UnsubscribeWorkbench(_)
        | Request::SetDefaultProfile(_) => Reply::Done,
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
        Answer::RunsQueued(_) => Reply::RunsQueued,
        Answer::ItemContent(_) => Reply::ItemContent,
        Answer::AssetPart(_) => Reply::AssetPart,
        Answer::WorkspaceSettings(_) => Reply::WorkspaceSettings,
        Answer::WorkbenchSubscribed(_) => Reply::WorkbenchSubscribed,
        Answer::ProfilesDetected(_) => Reply::ProfilesDetected,
        Answer::TranslatedPath(_) => Reply::TranslatedPath,
        Answer::ResolvedLink(_) => Reply::ResolvedLink,
        Answer::Error(_)
        | Answer::HelloAck(_)
        | Answer::SnapshotPage(_)
        | Answer::Delta(_)
        | Answer::Screen(_)
        | Answer::KernelSessionChanged(_)
        | Answer::Unsubscribed(_)
        | Answer::ClipboardRequest(_)
        | Answer::ClipboardSettled(_)
        | Answer::WorkbenchEvent(_)
        | Answer::KernelSessionRemoved(_) => return None,
    })
}

/// The protocol version that introduced a stream message: the daemon sends none on a connection
/// that negotiated an earlier one (`None` for answers, which are not stream messages).
/// [`stream_message_for`] applies it to every stream message.
#[must_use]
pub fn stream_introduced_in(answer: &Answer) -> Option<ProtocolVersion> {
    Some(match answer {
        Answer::SnapshotPage(_)
        | Answer::Delta(_)
        | Answer::Screen(_)
        | Answer::KernelSessionChanged(_)
        | Answer::Unsubscribed(_) => V2_0,
        Answer::ClipboardRequest(_) | Answer::ClipboardSettled(_) => V2_2,
        Answer::WorkbenchEvent(_) | Answer::KernelSessionRemoved(_) => V2_3,
        _ => return None,
    })
}

/// True when `answer` is a valid answer to `request`: its reply kind or an error (spec §7.5).
#[must_use]
pub fn answers(request: &Request, answer: &Answer) -> bool {
    matches!(answer, Answer::Error(_))
        || (reply_kind(answer).is_some() && reply_kind(answer) == expected_reply(request))
}

/// True for requests that change daemon state and therefore carry an operation ID (spec
/// §7.5): everything except the handshake, queries, subscriptions, fetches, path and link
/// questions, and `decide_clipboard`, which is idempotent by its own rule (the first decision
/// for a kernel session counts; a repeat changes nothing).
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
            | Request::GetWorkspaceSettings(_)
            | Request::Search(_)
            | Request::SubscribeDocument(_)
            | Request::UnsubscribeDocument(_)
            | Request::SubscribeScreen(_)
            | Request::UnsubscribeScreen(_)
            | Request::SubscribeKernelSessions(_)
            | Request::UnsubscribeKernelSessions(_)
            | Request::SubscribeWorkbench(_)
            | Request::UnsubscribeWorkbench(_)
            | Request::FetchOutput(_)
            | Request::FetchItem(_)
            | Request::FetchAsset(_)
            | Request::DaemonStatus(_)
            | Request::Complete(_)
            | Request::QueryHistory(_)
            | Request::DecideClipboard(_)
            | Request::TranslatePath(_)
            | Request::ResolveLink(_)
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
/// keys, and keys of later minors; [`crate::common::convert::is_c2_0_named_key`]) is of 2.2; a
/// `search` of an item and a `stop_daemon` with `hand_over` are of 2.3.
#[must_use]
pub fn introduced_in(request: &Request) -> ProtocolVersion {
    match request {
        Request::Complete(_) | Request::QueryHistory(_) => V2_1,
        Request::Search(pb::Search { scope: Some(pb::search::Scope::Item(_)), .. })
        | Request::StopDaemon(pb::StopDaemon { hand_over: true, .. })
        | Request::SetRunMarks(_)
        | Request::RunCells(_)
        | Request::ImportRunbook(_)
        | Request::FetchItem(_)
        | Request::FetchAsset(_)
        | Request::GetWorkspaceSettings(_)
        | Request::SetWorkspaceSettings(_)
        | Request::SubscribeWorkbench(_)
        | Request::UnsubscribeWorkbench(_)
        | Request::DetectProfiles(_)
        | Request::SetDefaultProfile(_)
        | Request::TranslatePath(_)
        | Request::ResolveLink(_) => V2_3,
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
            SearchScope::Item(item) => Scope::Item(item.to_wire()),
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
            Scope::Item(item) => SearchScope::Item(id("scope.item", item)?),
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

/// A match in output: without `item` ([`search_results`] adds it for an item scope).
impl From<&SearchMatch> for pb::SearchMatch {
    fn from(found: &SearchMatch) -> Self {
        pb::SearchMatch {
            cell: found.cell.to_wire(),
            at: Some((&found.at).into()),
            len: found.len,
            item: Vec::new(),
        }
    }
}

/// A match without its `item` (2.3): [`search_page`] checks that against the scope asked.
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

/// The page that answers a search of `scope`, as the daemon sends it: in a page of an item scope
/// every match names the item (`SearchMatch.item`, 2.3), so that a find that merges the matches
/// of a surface and of its items never takes one in an item's fallback text for one in output at
/// the same position (client.md "Search").
#[must_use]
pub fn search_results(page: &SearchPage, scope: &SearchScope) -> pb::SearchResults {
    let mut wire = pb::SearchResults::from(page);
    if let SearchScope::Item(item) = scope {
        for found in &mut wire.matches {
            found.item = item.to_wire();
        }
    }
    wire
}

/// A page from the wire that answers a search of `scope`, checked: every match of an item scope
/// names that item, no match of another scope names one, and the page is valid as far as it can
/// be checked without its `after` (`TryFrom<pb::SearchResults>`). A client keeps the item of
/// each match with it when it merges scopes.
pub fn search_page(
    reply: pb::SearchResults,
    scope: &SearchScope,
) -> Result<SearchPage, ConvertError> {
    let expected = match scope {
        SearchScope::Item(item) => Some(*item),
        SearchScope::Cell(_) | SearchScope::Surface(_) => None,
    };
    for found in &reply.matches {
        let item: Option<ItemId> = optional_id("item", &found.item)?;
        if item != expected {
            return Err(ConvertError::Invalid {
                field: "search_results",
                reason: "a match of another scope".into(),
            });
        }
    }
    SearchPage::try_from(reply)
}

/// A page of results from the wire, checked as far as it can be without its request
/// ([`SearchPage::validate`] without `after`); a client checks it against its `after` as well,
/// and against its scope ([`search_page`]).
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
// Run marks and run batches (spec §3.4, §3.6; since 2.3)
// ---------------------------------------------------------------------------------------------

/// A `set_run_marks` request.
#[must_use]
pub fn set_run_marks_request(document: DocumentId, run: RunId, marks: RunMarks) -> pb::SetRunMarks {
    pb::SetRunMarks {
        document: document.to_wire(),
        run: run.to_wire(),
        pinned: marks.pinned,
        bookmarked: marks.bookmarked,
    }
}

/// A run batch as the daemon takes it (`run_cells`, client.md "Run batches").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCellsRequest {
    /// The document.
    pub document: DocumentId,
    /// The cells, in the order their runs are queued, each at the revision the user confirmed.
    pub cells: Vec<(CellId, u64)>,
    /// Run on after a run that fails or is interrupted.
    pub continue_on_failure: bool,
}

impl RunCellsRequest {
    /// Checks the batch's shape as the daemon does: 1 to [`MAX_BATCH_CELLS`] cells, each once.
    pub fn validate(&self) -> Result<(), ConvertError> {
        let invalid =
            |reason: &str| ConvertError::Invalid { field: "cells", reason: reason.into() };
        if self.cells.is_empty() || self.cells.len() > MAX_BATCH_CELLS {
            return Err(invalid("a batch holds 1 to 1,024 cells"));
        }
        let distinct: BTreeSet<CellId> = self.cells.iter().map(|(cell, _)| *cell).collect();
        if distinct.len() != self.cells.len() {
            return Err(invalid("a cell is listed twice"));
        }
        Ok(())
    }
}

impl From<&RunCellsRequest> for pb::RunCells {
    fn from(request: &RunCellsRequest) -> Self {
        pb::RunCells {
            document: request.document.to_wire(),
            cells: request
                .cells
                .iter()
                .map(|(cell, revision)| pb::CellAtRevision {
                    cell: cell.to_wire(),
                    expected_revision: *revision,
                })
                .collect(),
            continue_on_failure: request.continue_on_failure,
        }
    }
}

/// A `run_cells` request from the wire, checked ([`RunCellsRequest::validate`]); a list longer
/// than the bound is refused before its cells are read.
impl TryFrom<&pb::RunCells> for RunCellsRequest {
    type Error = ConvertError;

    fn try_from(request: &pb::RunCells) -> Result<Self, ConvertError> {
        if request.cells.len() > MAX_BATCH_CELLS {
            return Err(ConvertError::OutOfRange("cells"));
        }
        let cells: Vec<(CellId, u64)> = request
            .cells
            .iter()
            .map(|cell| Ok((id("cells.cell", &cell.cell)?, cell.expected_revision)))
            .collect::<Result<_, ConvertError>>()?;
        let batch = RunCellsRequest {
            document: id("document", &request.document)?,
            cells,
            continue_on_failure: request.continue_on_failure,
        };
        batch.validate()?;
        Ok(batch)
    }
}

/// The runs a batch queued, in the order of its cells: at most [`MAX_BATCH_CELLS`], each once.
pub fn runs_queued(reply: &pb::RunsQueued) -> Result<Vec<RunId>, ConvertError> {
    if reply.runs.is_empty() || reply.runs.len() > MAX_BATCH_CELLS {
        return Err(ConvertError::OutOfRange("runs"));
    }
    let runs: Vec<RunId> = ids("runs", &reply.runs)?;
    let distinct: BTreeSet<RunId> = runs.iter().copied().collect();
    if distinct.len() != runs.len() {
        return Err(ConvertError::Invalid {
            field: "runs",
            reason: "a run is listed twice".into(),
        });
    }
    Ok(runs)
}

// ---------------------------------------------------------------------------------------------
// Runbook import (spec §3.7; since 2.3)
// ---------------------------------------------------------------------------------------------

/// A runbook to open (`import_runbook`): the surface's title and profile, and its cells in
/// order, parsed by the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunbookImport {
    /// The new surface's title (a valid name, spec §12.2).
    pub title: String,
    /// The profile its kernel will start from.
    pub profile: ProfileId,
    /// The cells: command cells (imported) and Markdown cells, at most [`MAX_RUNBOOK_CELLS`].
    pub cells: Vec<NewCell>,
}

impl RunbookImport {
    /// Checks the import as the daemon does: a valid title, at most [`MAX_RUNBOOK_CELLS`] cells,
    /// each text at most [`MAX_CELL_TEXT_BYTES`] without NUL, and the whole request within one
    /// frame ([`MAX_FRAME_LEN`], with room for its envelope).
    pub fn validate(&self) -> Result<(), ConvertError> {
        let invalid =
            |reason: &str| ConvertError::Invalid { field: "import", reason: reason.into() };
        if !is_valid_name(&self.title) {
            return Err(invalid("invalid title"));
        }
        if self.cells.len() > MAX_RUNBOOK_CELLS {
            return Err(invalid("too many cells"));
        }
        for cell in &self.cells {
            let (NewCell::Command(text) | NewCell::Markdown(text)) = cell;
            if text.len() > MAX_CELL_TEXT_BYTES || text.contains('\0') {
                return Err(invalid("a cell's text is too long or holds NUL"));
            }
        }
        if pb::ImportRunbook::from(self).encoded_len() > MAX_FRAME_LEN - 1024 {
            return Err(invalid("the runbook does not fit one request"));
        }
        Ok(())
    }
}

impl From<&RunbookImport> for pb::ImportRunbook {
    fn from(import: &RunbookImport) -> Self {
        use pb::runbook_cell::Content;
        pb::ImportRunbook {
            title: import.title.clone(),
            profile: import.profile.to_wire(),
            cells: import
                .cells
                .iter()
                .map(|cell| pb::RunbookCell {
                    content: Some(match cell {
                        NewCell::Command(text) => Content::Command(text.clone()),
                        NewCell::Markdown(source) => Content::Markdown(source.clone()),
                    }),
                })
                .collect(),
        }
    }
}

/// An `import_runbook` request from the wire, checked ([`RunbookImport::validate`]): a cell
/// without content, or with content of a later minor, is refused.
impl TryFrom<&pb::ImportRunbook> for RunbookImport {
    type Error = ConvertError;

    fn try_from(import: &pb::ImportRunbook) -> Result<Self, ConvertError> {
        use pb::runbook_cell::Content;
        if import.cells.len() > MAX_RUNBOOK_CELLS {
            return Err(ConvertError::OutOfRange("cells"));
        }
        let cells: Vec<NewCell> = import
            .cells
            .iter()
            .map(|cell| match cell.content.as_ref().ok_or(ConvertError::Missing("content"))? {
                Content::Command(text) => Ok(NewCell::Command(text.clone())),
                Content::Markdown(source) => Ok(NewCell::Markdown(source.clone())),
            })
            .collect::<Result<_, ConvertError>>()?;
        let import = RunbookImport {
            title: import.title.clone(),
            profile: id("profile", &import.profile)?,
            cells,
        };
        import.validate()?;
        Ok(import)
    }
}

// ---------------------------------------------------------------------------------------------
// Typed output items and assets (spec §9.1, §9.5; since 2.3)
// ---------------------------------------------------------------------------------------------

/// An item's content (`fetch_item`): its payload and its whole fallback text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemContent {
    /// The item.
    pub item: ItemId,
    /// The payload, JSON text the daemon validated for the item's kind (empty for an error
    /// item). Untrusted all the same: decoded by a trusted renderer under quotas (spec §9.5).
    pub payload: String,
    /// The whole fallback text.
    pub fallback_text: String,
}

impl From<&ItemContent> for pb::ItemContent {
    fn from(content: &ItemContent) -> Self {
        pb::ItemContent {
            item: content.item.to_wire(),
            payload: content.payload.clone(),
            fallback_text: content.fallback_text.clone(),
        }
    }
}

/// Checked ([`validate_content`]: the CROP message limit, a fallback text without control
/// characters but tab and line feed).
impl TryFrom<pb::ItemContent> for ItemContent {
    type Error = ConvertError;

    fn try_from(content: pb::ItemContent) -> Result<Self, ConvertError> {
        validate_content(&content.payload, &content.fallback_text)
            .map_err(|e| ConvertError::Invalid { field: "item_content", reason: e.to_string() })?;
        Ok(ItemContent {
            item: id("item", &content.item)?,
            payload: content.payload,
            fallback_text: content.fallback_text,
        })
    }
}

/// How many bytes of an asset a `fetch_asset` of `len` gets at most: [`MAX_ASSET_PART_BYTES`]
/// for 0 (the daemon's choice) and for any larger length.
#[must_use]
pub fn asset_part_len(len: u32) -> usize {
    match usize::try_from(len) {
        Ok(0) | Err(_) => MAX_ASSET_PART_BYTES,
        Ok(len) => len.min(MAX_ASSET_PART_BYTES),
    }
}

/// A part of an asset (`fetch_asset`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPart {
    /// The asset.
    pub asset: AssetId,
    /// Where `data` starts in it.
    pub offset: u64,
    /// The bytes: at most [`MAX_ASSET_PART_BYTES`], at least one while any remain.
    pub data: Vec<u8>,
    /// The asset's whole size: at most [`MAX_ASSET_BYTES`].
    pub size: u64,
}

impl From<&AssetPart> for pb::AssetPart {
    fn from(part: &AssetPart) -> Self {
        pb::AssetPart {
            asset: part.asset.to_wire(),
            offset: part.offset,
            data: part.data.clone(),
            size: part.size,
        }
    }
}

/// Checked: the bounds of a part and of an asset, the part within the asset, and not empty
/// before the asset's end.
impl TryFrom<pb::AssetPart> for AssetPart {
    type Error = ConvertError;

    fn try_from(part: pb::AssetPart) -> Result<Self, ConvertError> {
        let len = u64::try_from(part.data.len()).unwrap_or(u64::MAX);
        let fits = part.data.len() <= MAX_ASSET_PART_BYTES
            && part.size <= MAX_ASSET_BYTES
            && part.offset.checked_add(len).is_some_and(|end| end <= part.size)
            && (len > 0 || part.offset == part.size);
        if !fits {
            return Err(ConvertError::OutOfRange("asset_part"));
        }
        Ok(AssetPart {
            asset: id("asset", &part.asset)?,
            offset: part.offset,
            data: part.data,
            size: part.size,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Profiles on demand (spec §10.6, F-040; since 2.3)
// ---------------------------------------------------------------------------------------------

/// Most profiles one detection reports as added, and as changed *(tunable)*.
pub const MAX_DETECTED_PROFILES: usize = 1_024;

/// What a detection of profiles changed (`detect_profiles`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DetectedProfiles {
    /// New profiles.
    pub added: Vec<ProfileId>,
    /// Detected profiles whose launch changed.
    pub changed: Vec<ProfileId>,
}

impl From<&DetectedProfiles> for pb::ProfilesDetected {
    fn from(detected: &DetectedProfiles) -> Self {
        pb::ProfilesDetected {
            added: detected.added.iter().map(|id| id.to_wire()).collect(),
            changed: detected.changed.iter().map(|id| id.to_wire()).collect(),
        }
    }
}

impl TryFrom<pb::ProfilesDetected> for DetectedProfiles {
    type Error = ConvertError;

    fn try_from(detected: pb::ProfilesDetected) -> Result<Self, ConvertError> {
        if detected.added.len() > MAX_DETECTED_PROFILES
            || detected.changed.len() > MAX_DETECTED_PROFILES
        {
            return Err(ConvertError::OutOfRange("profiles"));
        }
        Ok(DetectedProfiles {
            added: ids("added", &detected.added)?,
            changed: ids("changed", &detected.changed)?,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The workbench stream (spec §7.3 "Subscriptions"; since 2.3)
// ---------------------------------------------------------------------------------------------

/// The events a daemon keeps for subscribers that resume *(tunable)*: at least this many.
pub const WORKBENCH_EVENTS_KEPT: usize = 4_096;

/// One change of the workbench, as a `workbench_event` carries it: a record created or changed
/// (sent whole), or deleted.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkbenchChange {
    /// A workspace was created or changed.
    Workspace(Workspace),
    /// A workspace was deleted.
    WorkspaceDeleted(WorkspaceId),
    /// A view was created or changed (closed and reopened included).
    View(View),
    /// A view was deleted (an archived view after its time, spec §3.10).
    ViewDeleted(ViewId),
    /// A surface was created or changed.
    Surface(Surface),
    /// A surface was deleted.
    SurfaceDeleted(SurfaceId),
    /// A profile was created or changed.
    Profile(Profile),
    /// A profile was deleted.
    ProfileDeleted(ProfileId),
    /// The default profile changed; `None`: no default.
    DefaultProfile(Option<ProfileId>),
    /// A workspace's settings changed.
    Settings(WorkspaceSettings),
}

/// A `workbench_event`: the change and its sequence number (+1 per event, per daemon instance).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkbenchEvent {
    /// Its place in the stream, from 1.
    pub seq: u64,
    /// The change.
    pub change: WorkbenchChange,
}

impl TryFrom<&WorkbenchEvent> for pb::WorkbenchEvent {
    type Error = ConvertError;

    fn try_from(event: &WorkbenchEvent) -> Result<Self, ConvertError> {
        use pb::workbench_event::Event;
        let wire = match &event.change {
            WorkbenchChange::Workspace(workspace) => Event::Workspace(workspace.try_into()?),
            WorkbenchChange::WorkspaceDeleted(id) => Event::WorkspaceDeleted(id.to_wire()),
            WorkbenchChange::View(view) => Event::View(view.into()),
            WorkbenchChange::ViewDeleted(id) => Event::ViewDeleted(id.to_wire()),
            WorkbenchChange::Surface(surface) => Event::Surface(surface.into()),
            WorkbenchChange::SurfaceDeleted(id) => Event::SurfaceDeleted(id.to_wire()),
            WorkbenchChange::Profile(profile) => Event::Profile(profile.try_into()?),
            WorkbenchChange::ProfileDeleted(id) => Event::ProfileDeleted(id.to_wire()),
            WorkbenchChange::DefaultProfile(id) => Event::DefaultProfile(optional_id_bytes(*id)),
            WorkbenchChange::Settings(settings) => Event::WorkspaceSettings(settings.into()),
        };
        Ok(pb::WorkbenchEvent { seq: event.seq, event: Some(wire) })
    }
}

/// Checked: every record as its own conversion checks it; sequence numbers count from 1.
impl TryFrom<pb::WorkbenchEvent> for WorkbenchEvent {
    type Error = ConvertError;

    fn try_from(event: pb::WorkbenchEvent) -> Result<Self, ConvertError> {
        use pb::workbench_event::Event;
        if event.seq == 0 {
            return Err(ConvertError::OutOfRange("seq"));
        }
        let change = match event.event.ok_or(ConvertError::Missing("event"))? {
            Event::Workspace(workspace) => WorkbenchChange::Workspace(workspace.try_into()?),
            Event::WorkspaceDeleted(ws) => WorkbenchChange::WorkspaceDeleted(id("workspace", &ws)?),
            Event::View(view) => WorkbenchChange::View(view.try_into()?),
            Event::ViewDeleted(view) => WorkbenchChange::ViewDeleted(id("view", &view)?),
            Event::Surface(surface) => WorkbenchChange::Surface(surface.try_into()?),
            Event::SurfaceDeleted(sf) => WorkbenchChange::SurfaceDeleted(id("surface", &sf)?),
            Event::Profile(profile) => WorkbenchChange::Profile(profile.try_into()?),
            Event::ProfileDeleted(pf) => WorkbenchChange::ProfileDeleted(id("profile", &pf)?),
            Event::DefaultProfile(pf) => {
                WorkbenchChange::DefaultProfile(optional_id("default_profile", &pf)?)
            }
            Event::WorkspaceSettings(settings) => WorkbenchChange::Settings(settings.try_into()?),
        };
        Ok(WorkbenchEvent { seq: event.seq, change })
    }
}

// ---------------------------------------------------------------------------------------------
// Kernel session status and the typing indicator (spec §4.6, §7.3; since 2.3)
// ---------------------------------------------------------------------------------------------

/// How long a pane shows that another client typed into its kernel session (spec §4.6 "in the
/// last 10 s", *tunable*).
pub const TYPING_INDICATOR: Duration = Duration::from_secs(10);

/// How often, at most, the daemon reports input of one connection to a kernel session again
/// *(tunable)*: often enough for [`TYPING_INDICATOR`], seldom enough that typing does not flood
/// the kernel session subscribers.
pub const INPUT_REPORT_INTERVAL: Duration = Duration::from_secs(2);

// The indicator never goes out between two reports of steady typing.
const _: () = assert!(INPUT_REPORT_INTERVAL.as_secs() * 2 < TYPING_INDICATOR.as_secs());

/// The last input to a kernel session, as one connection is told about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LastInput {
    /// When the daemon accepted it.
    pub at: Timestamp,
    /// It came on this connection.
    pub here: bool,
}

impl LastInput {
    /// When the indicator for this input ends: [`TYPING_INDICATOR`] after it, plus
    /// [`INPUT_REPORT_INTERVAL`], since the daemon reports steady typing only that often and
    /// the last key can be that much younger than the last report. So the indicator shows at
    /// least 10 s after the last key, and at most 12 s.
    #[must_use]
    pub fn indicator_ends(&self) -> Timestamp {
        let window = TYPING_INDICATOR.saturating_add(INPUT_REPORT_INTERVAL);
        Timestamp(self.at.0.saturating_add(u64::try_from(window.as_millis()).unwrap_or(u64::MAX)))
    }

    /// Whether a pane shows "another client typed here" at `now` (spec §4.6): the input is
    /// another connection's, and `now` is before [`Self::indicator_ends`].
    #[must_use]
    pub fn another_client_typed(&self, now: Timestamp) -> bool {
        !self.here && now < self.indicator_ends()
    }
}

/// A `kernel_session_changed` stream message: the session's status and (2.3) its last input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSessionChange {
    /// The kernel session.
    pub info: KernelSessionInfo,
    /// The last input the daemon accepted for it since it started; `None`: none (or a daemon
    /// of 2.2).
    pub last_input: Option<LastInput>,
}

impl TryFrom<&KernelSessionChange> for pb::KernelSessionChanged {
    type Error = ConvertError;

    fn try_from(change: &KernelSessionChange) -> Result<Self, ConvertError> {
        Ok(pb::KernelSessionChanged {
            kernel_session: Some((&change.info).try_into()?),
            last_input_at_ms: change.last_input.map(|input| input.at.0),
            last_input_here: change.last_input.is_some_and(|input| input.here),
        })
    }
}

impl TryFrom<pb::KernelSessionChanged> for KernelSessionChange {
    type Error = ConvertError;

    fn try_from(changed: pb::KernelSessionChanged) -> Result<Self, ConvertError> {
        let info = changed.kernel_session.ok_or(ConvertError::Missing("kernel_session"))?;
        let last_input = changed
            .last_input_at_ms
            .map(|at| LastInput { at: Timestamp(at), here: changed.last_input_here });
        Ok(KernelSessionChange { info: info.try_into()?, last_input })
    }
}

// ---------------------------------------------------------------------------------------------
// Paths and links (spec §13.4; since 2.3)
// ---------------------------------------------------------------------------------------------

/// How long the daemon waits for a session host's answer about a path or a link *(tunable)*.
pub const PATH_DEADLINE: Duration = Duration::from_secs(2);

/// A `translate_path` request: `path` in environment `to`, after checking that the path is
/// absolute ([`EnvPath::check_absolute`]).
pub fn translate_path_request(
    path: &EnvPath,
    to: &ExecEnv,
) -> Result<pb::TranslatePath, ConvertError> {
    crate::host::absolute(path)?;
    Ok(pb::TranslatePath { path: Some(path.try_into()?), to: Some(to.into()) })
}

/// A `translate_path` request from the wire, checked: a valid, absolute path
/// ([`EnvPath::check_absolute`]: never a relative or option-like one) and a valid environment.
pub fn translate_path_query(
    request: &pb::TranslatePath,
) -> Result<(EnvPath, ExecEnv), ConvertError> {
    let path: EnvPath = request.path.clone().ok_or(ConvertError::Missing("path"))?.try_into()?;
    crate::host::absolute(&path)?;
    let to = request.to.clone().ok_or(ConvertError::Missing("to"))?.try_into()?;
    Ok((path, to))
}

/// Whether `uri` is one `resolve_link` takes: 1 to [`MAX_LINK_URI_BYTES`] bytes without control
/// characters, of scheme `file` (case does not matter).
#[must_use]
pub fn is_file_uri(uri: &str) -> bool {
    !uri.is_empty()
        && uri.len() <= MAX_LINK_URI_BYTES
        && !has_control_chars(uri)
        && uri.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
}

/// A `resolve_link` request after checking the URI ([`is_file_uri`]).
pub fn resolve_link_request(
    kernel_session: KernelSessionId,
    uri: &str,
) -> Result<pb::ResolveLink, ConvertError> {
    if !is_file_uri(uri) {
        return Err(ConvertError::Invalid { field: "uri", reason: "not a file URI".into() });
    }
    Ok(pb::ResolveLink { kernel_session: kernel_session.to_wire(), uri: uri.to_owned() })
}

/// A `resolve_link` request from the wire, checked: its kernel session and a file URI.
pub fn resolve_link_query(
    request: &pb::ResolveLink,
) -> Result<(KernelSessionId, String), ConvertError> {
    if !is_file_uri(&request.uri) {
        return Err(ConvertError::Invalid { field: "uri", reason: "not a file URI".into() });
    }
    Ok((id("kernel_session", &request.kernel_session)?, request.uri.clone()))
}

/// Where a link leads: the path in the kernel's environment and where the host opens it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLink {
    /// The path in the kernel's environment.
    pub path: EnvPath,
    /// The same file as the host opens it: a local file of this machine
    /// ([`ResolvedLink::validate`]).
    pub host_path: EnvPath,
}

impl ResolvedLink {
    /// Checks what a click on the link would open (spec §12.2 "Links": `file` links of local
    /// kernels open without confirmation): valid paths; `host_path` a local file of this machine,
    /// as decoded from the URI ([`EnvPath::check_local_file`]): never a network or device path
    /// (`\\server\…`, `//server/…`, mixed separators, `\\?\UNC\…`, `\\.\…`, `\\?\…`), and
    /// `\\wsl.localhost\<distro>\…` or `\\wsl$\<distro>\…` only for the distribution `path` is in;
    /// for a host path, `host_path` is `path` itself. The daemon, the session host, the
    /// stand-in, and the client check it alike.
    pub fn validate(&self) -> Result<(), ConvertError> {
        let invalid = |reason: String| ConvertError::Invalid { field: "resolved_link", reason };
        self.path.validate().map_err(|e| invalid(e.to_string()))?;
        let own = match &self.path {
            EnvPath::Wsl { distro, .. } => Some(distro.as_str()),
            EnvPath::Host(_) => None,
        };
        self.host_path.check_local_file(own).map_err(|e| invalid(e.to_string()))?;
        if matches!(self.path, EnvPath::Host(_)) && self.path != self.host_path {
            return Err(invalid("a host kernel's file is opened where it is".into()));
        }
        Ok(())
    }

    /// [`ResolvedLink::validate`], and `path` in `kernel`, the environment of the kernel session
    /// that printed the link: what the daemon checks before it answers (an agent's answer for
    /// another distribution is refused).
    pub fn check_for(&self, kernel: &ExecEnv) -> Result<(), ConvertError> {
        self.validate()?;
        if self.path.exec_env() != *kernel {
            return Err(ConvertError::Invalid {
                field: "resolved_link",
                reason: "a path of another environment".into(),
            });
        }
        Ok(())
    }
}

/// Checked ([`ResolvedLink::validate`]): a link that is not a local file is never encoded.
impl TryFrom<&ResolvedLink> for pb::ResolvedLink {
    type Error = ConvertError;

    fn try_from(link: &ResolvedLink) -> Result<Self, ConvertError> {
        link.validate()?;
        Ok(pb::ResolvedLink {
            path: Some((&link.path).try_into()?),
            host_path: Some((&link.host_path).try_into()?),
        })
    }
}

/// Checked ([`ResolvedLink::validate`]), again by the client: defence in depth against a daemon
/// or host of another build.
impl TryFrom<pb::ResolvedLink> for ResolvedLink {
    type Error = ConvertError;

    fn try_from(link: pb::ResolvedLink) -> Result<Self, ConvertError> {
        let path = link.path.ok_or(ConvertError::Missing("path"))?.try_into()?;
        let host_path = link.host_path.ok_or(ConvertError::Missing("host_path"))?.try_into()?;
        let link = ResolvedLink { path, host_path };
        link.validate()?;
        Ok(link)
    }
}

// ---------------------------------------------------------------------------------------------
// Daemon control (spec §6.8; since 2.3)
// ---------------------------------------------------------------------------------------------

/// A `stop_daemon` request: `force` ends the live kernels, `hand_over` (2.3) leaves them to the
/// next daemon; not both.
pub fn stop_daemon_request(force: bool, hand_over: bool) -> Result<pb::StopDaemon, ConvertError> {
    if force && hand_over {
        return Err(ConvertError::Invalid {
            field: "stop_daemon",
            reason: "force and hand_over together".into(),
        });
    }
    Ok(pb::StopDaemon { force, hand_over })
}

// ---------------------------------------------------------------------------------------------
// Document synchronization (spec §7.4 kind 1)
// ---------------------------------------------------------------------------------------------

/// Whether a subscriber that negotiated `negotiated` takes typed output items (2.3): the item
/// changes of deltas and the `items` of snapshot pages.
#[must_use]
pub fn takes_items(negotiated: ProtocolVersion) -> bool {
    negotiated >= V2_3
}

/// A delta as a subscriber that does not take items ([`takes_items`]) gets it: without its item
/// changes, which such a reader could not decode (an unknown change makes a delta invalid). Every
/// item change comes with its target's record in the same delta
/// (`console_domain::document::Document::apply`), so what remains is never empty and keeps the
/// sequence number.
#[must_use]
pub fn without_items(delta: &pb::DocumentDelta) -> pb::DocumentDelta {
    use crate::common::pb::document_change::Change;
    let mut delta = delta.clone();
    delta.changes.retain(|change| {
        !matches!(change.change, Some(Change::ItemAdded(_) | Change::ItemRemoved(_)))
    });
    delta
}

/// A stream message as a connection that negotiated `negotiated` gets it (client.md "Versions"),
/// the one place every stream message goes through: `None` for one of a later version
/// ([`stream_introduced_in`]: the daemon does not send it); for a connection that takes no items
/// ([`takes_items`]) a delta without its item changes ([`without_items`]) and a snapshot page
/// without its `items` (a page that held only items reaches it empty, keeping the pages'
/// numbers); otherwise the message as it is. Answers pass unchanged.
#[must_use]
pub fn stream_message_for(
    message: &Answer,
    negotiated: ProtocolVersion,
) -> Option<Cow<'_, Answer>> {
    if stream_introduced_in(message).is_some_and(|introduced| negotiated < introduced) {
        return None;
    }
    if takes_items(negotiated) {
        return Some(Cow::Borrowed(message));
    }
    Some(match message {
        Answer::Delta(delta) => Cow::Owned(Answer::Delta(without_items(delta))),
        Answer::SnapshotPage(page) => Cow::Owned(Answer::SnapshotPage(pb::DocumentSnapshotPage {
            items: Vec::new(),
            ..page.clone()
        })),
        _ => Cow::Borrowed(message),
    })
}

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
        items: Vec::new(),
    };
    let mut pages = vec![blank(0)];
    let mut size = 0usize;
    let mut fits = |pages: &mut Vec<pb::DocumentSnapshotPage>, len: usize| {
        let last = pages.len() - 1;
        let empty = pages[last].cells.is_empty()
            && pages[last].runs.is_empty()
            && pages[last].items.is_empty();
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
    for item in &snapshot.items {
        let item = crate::common::pb::OutputItem::from(item);
        fits(&mut pages, item.encoded_len() + 8);
        if let Some(page) = pages.last_mut() {
            page.items.push(item);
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
            items: Vec::new(),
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
        for item in page.items {
            snapshot.items.push(item.try_into()?);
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
