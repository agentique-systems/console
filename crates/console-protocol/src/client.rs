//! The client ↔ daemon protocol (spec §7): versions, the rules every request follows, and the
//! wire forms of document synchronization (spec §7.4).
//!
//! The schema is `proto/console/client/v1/client.proto` ([`pb`]); its comments name the reply
//! of every request. Every request gets exactly one answer: that reply or an error (spec §7.5).
//! Mutating requests carry an [`OperationId`] and are applied at most once within
//! [`IDEMPOTENCY_WINDOW`], across reconnects.

use std::time::Duration;

use console_domain::document::{Delta, Snapshot};
use console_domain::ids::ViewId;
use console_domain::workspace::{LayoutError, LayoutNode};
use prost::Message;

use crate::common::convert::{ConvertError, WireId, id};
use crate::common::error::{ErrorCode, RemoteError};
use crate::common::handshake::ClientKind;
use crate::version::ProtocolVersion;

/// Generated types of package `console.client.v1`.
pub use crate::wire::console::client::v1 as pb;

use pb::client_message::Body as Request;
use pb::server_message::Body as Answer;

/// The client protocol version this build implements. Major 2 follows the earlier `console.v1`
/// protocol (major 1), so that either side of such a mismatch refuses the handshake.
pub const CURRENT: ProtocolVersion = ProtocolVersion::new(2, 0);

/// Versions a daemon of this build serves.
pub const DAEMON_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// Versions a client of this build speaks. The GUI supports the current and the previous major
/// (spec §6.8); 2 is the first major of this protocol, so there is no previous one yet.
pub const CLIENT_SUPPORTED: &[ProtocolVersion] = &[CURRENT];

/// The client kinds the daemon's client endpoint accepts (spec §7.2).
pub const ACCEPTED_KINDS: &[ClientKind] = &[ClientKind::Gui, ClientKind::Cli, ClientKind::Crop];

/// How long the daemon remembers an operation ID: 5 minutes *(tunable)* (spec §7.5).
pub const IDEMPOTENCY_WINDOW: Duration = Duration::from_secs(5 * 60);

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
        Answer::Error(_)
        | Answer::HelloAck(_)
        | Answer::SnapshotPage(_)
        | Answer::Delta(_)
        | Answer::Screen(_)
        | Answer::KernelSessionChanged(_)
        | Answer::Unsubscribed(_) => return None,
    })
}

/// True when `answer` is a valid answer to `request`: its reply kind or an error (spec §7.5).
#[must_use]
pub fn answers(request: &Request, answer: &Answer) -> bool {
    matches!(answer, Answer::Error(_))
        || (reply_kind(answer).is_some() && reply_kind(answer) == expected_reply(request))
}

/// True for requests that change daemon state and therefore carry an operation ID (spec
/// §7.5): everything except the handshake, queries, subscriptions, and fetches.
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
            | Request::SubscribeDocument(_)
            | Request::UnsubscribeDocument(_)
            | Request::SubscribeScreen(_)
            | Request::UnsubscribeScreen(_)
            | Request::SubscribeKernelSessions(_)
            | Request::UnsubscribeKernelSessions(_)
            | Request::FetchOutput(_)
            | Request::DaemonStatus(_)
    )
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

/// Checks a request after the handshake: a non-zero request ID, a body other than `hello`, and
/// an operation ID exactly on mutating requests. Returns the operation ID, if any.
pub fn check_request(message: &pb::ClientMessage) -> Result<Option<OperationId>, RemoteError> {
    let unsupported = |why: &str| Err(RemoteError::new(ErrorCode::Unsupported, why));
    if message.request_id == 0 {
        return unsupported("request id 0");
    }
    let Some(body) = &message.body else { return unsupported("request without a body") };
    if matches!(body, Request::Hello(_)) {
        return unsupported("hello after the handshake");
    }
    match (is_mutating(body), message.operation_id.len()) {
        (true, 16) => {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&message.operation_id);
            Ok(Some(OperationId::from_bytes(bytes)))
        }
        (true, _) => unsupported("a mutating request needs a 16-byte operation id"),
        (false, 0) => Ok(None),
        (false, _) => unsupported("only mutating requests carry an operation id"),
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
