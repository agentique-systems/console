//! A stand-in daemon that serves notebook surfaces the way `consoled` does (spec §7.3, §7.4),
//! for tests of clients such as the GUI.
//!
//! The test owns the state: it changes a document ([`NotebookDaemon::change`]), appends output
//! lines, updates live screens and kernel session status, ends runs ([`NotebookDaemon::finish_run`],
//! which follows the rule of run batches), attaches typed output items, and sets the answers of
//! completion, history, and profile detection; subscribed clients receive the deltas, screen
//! updates, status, and workbench events as stream messages. `search` is answered from the
//! documents, the lines appended, and the items' fallback texts, with `console_domain::search`;
//! OSC 52 writes ([`NotebookDaemon::clipboard_write`]) and `decide_clipboard` as the daemon
//! handles them under the workspace's clipboard setting, with
//! `console_domain::clipboard::ClipboardSession`. Requests are checked as the daemon checks them,
//! against each connection's negotiated version (`console_protocol::client::check_request`), and
//! recorded ([`NotebookDaemon::requests`]).
//!
//! It serves every request of client protocol 2.3 with simple in-memory behaviour, so that GUI
//! work can build on the contract before the daemon serves it: run marks and batches (stop at
//! the first failure, `console_domain::batch`), runbook import (a new surface and document),
//! item contents and assets, the one workspace's settings with Settle, the workbench stream,
//! profiles with detection and a default, paths and links (by fixed rules: `C:\x` is
//! `/mnt/c/x` in a distribution, and a distribution's `/x` is `\\wsl.localhost\<distro>\x`; the
//! daemon asks the distribution's agent instead), the typing indicator's data, the build, and
//! `hand_over`. Besides the document operations of 2.0 (insert, edit, move, delete, run, cancel,
//! clear). It serves no workspace, view, or kernel operation.
//!
//! Every stream message goes through `console_protocol::client::stream_message_for` on its way
//! to a connection, as the daemon's must: nothing of a later minor reaches an earlier client,
//! and a subscriber of 2.2 or earlier gets deltas and snapshot pages without items. Item
//! contents go with their items (a clear, a deleted cell, room made for newer items).
//!
//! It is a model of the protocol, not of the daemon: it never coalesces or holds back stream
//! messages, keeps every delta and workbench event for `resume_after` (it cannot tell a
//! sequence number of another daemon instance: a client drops `resume_after` when the instance
//! changed), treats every client as the size authority, and accepts input for any running run
//! of its documents.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use console_domain::batch::RunBatch;
use console_domain::clipboard::{
    ClipboardAction, ClipboardRequest, ClipboardSession, ClipboardVerdict, ClipboardWrite,
};
use console_domain::completion::{CompletionRequest, Completions, KernelCompletion};
use console_domain::document::{
    Cell, CellKind, Delta, Document, DocumentChange, DocumentError, NewCell,
};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::{HistoryEntry, HistoryQuery};
use console_domain::ids::{
    AssetId, CellId, DocumentId, ItemId, KernelSessionId, ProfileId, RunId, SurfaceId, WorkspaceId,
};
use console_domain::input::{InputEvent, KeyAction, PasteOrder, PasteRefusal};
use console_domain::item::OutputItem;
use console_domain::kernel::{KernelLevel, KernelSessionInfo, LaunchSpec, Profile, TerminalSize};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::{RunMarks, RunOrigin, RunStatus};
use console_domain::screen::{Screen, ScreenError, ScreenUpdate};
use console_domain::search::{
    SearchPage, SearchPosition, SearchRequest, SearchScope, comes_after, page_limit,
};
use console_domain::time::Timestamp;
use console_domain::workspace::{Surface, Workspace, WorkspaceSettings};
use console_platform::ipc::{Connection, FrameReader, Listener};
use console_protocol::client::{
    self, ACCEPTED_KINDS, AssetPart, CURRENT, ClipboardSettled, DAEMON_SUPPORTED, DetectedProfiles,
    INPUT_REPORT_INTERVAL, ItemContent, KernelSessionChange, LastInput, ResolvedLink,
    RunCellsRequest, RunbookImport, WorkbenchChange, WorkbenchEvent, asset_part_len, pb,
    resolve_link_query, translate_path_query,
};
use console_protocol::common::convert::{clipboard_policy_from_wire, id, optional_id};
use console_protocol::common::handshake::{
    ClientKind, DaemonBuild, DaemonInstanceId, accept_hello, hello_ack, set_build,
};
use console_protocol::common::{
    ConvertError, ErrorCode, ErrorReason, RemoteError, STREAM_TARGET_LEN, WireId, codec,
    pb as common_pb,
};
use console_protocol::{Channel, ProtocolVersion};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, mpsc};

use super::{STEP, encode, frame, unique_channel};
use crate::client::{Answer, Request};
use crate::{Client, ClientError, ClientOptions};

/// Lines a `fetch_output` with `max_lines` 0 gets.
const DEFAULT_FETCH_LINES: usize = 1024;

/// History entries a `query_history` with `limit` 0 gets.
const DEFAULT_HISTORY_PAGE: usize = 100;

/// The build the stand-in says it runs from.
const BUILD: &str = "fake-build";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section leaves the state consistent.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refuse(code: ErrorCode, why: &str) -> RemoteError {
    RemoteError::new(code, why)
}

/// Whether `event` is typing (client.md "Typing indicator"): a key pressed or repeated, text, a
/// paste; not a key release, a focus report, or a mouse event.
fn typing(event: &InputEvent) -> bool {
    match event {
        InputEvent::Key(key) => key.action != KeyAction::Release,
        InputEvent::Text(_) | InputEvent::Paste(_) => true,
        _ => false,
    }
}

fn unsupported(why: &str) -> RemoteError {
    refuse(ErrorCode::Unsupported, why)
}

fn not_found(what: &str) -> RemoteError {
    refuse(ErrorCode::NotFound, &format!("no such {what}"))
}

fn document_error(error: &DocumentError) -> RemoteError {
    let code = match error {
        DocumentError::StaleRevision { .. } => ErrorCode::StaleRevision,
        DocumentError::CellNotFound(_)
        | DocumentError::RunNotFound(_)
        | DocumentError::ItemNotFound(_) => ErrorCode::NotFound,
        DocumentError::TooManyRuns(_) | DocumentError::TooManyItems(_) => ErrorCode::QuotaExceeded,
        DocumentError::WrongCellKind(_) | DocumentError::InvalidCell { .. } => {
            ErrorCode::Unsupported
        }
        _ => ErrorCode::Busy,
    };
    refuse(code, "the document refuses the change")
}

/// The wall clock, for times the stand-in reports.
fn now() -> Timestamp {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    Timestamp(u64::try_from(ms).unwrap_or(u64::MAX))
}

/// One connection.
struct Peer {
    frames: mpsc::UnboundedSender<pb::ServerMessage>,
    close: Arc<Notify>,
    /// The client protocol version it negotiated, once its handshake is done.
    version: Option<ProtocolVersion>,
}

/// A kernel session's OSC 52 writes: the daemon's state (which keeps the question's write), the
/// clients its open question went to, and the one client that writes (client.md "Clipboard").
#[derive(Default)]
struct Clipboard {
    session: ClipboardSession,
    asked: BTreeSet<u64>,
    writer: Option<u64>,
}

/// A document the stand-in serves, with every delta from sequence number 1 and its
/// subscribers.
struct Hosted {
    document: Document,
    deltas: Vec<Delta>,
    subscribers: BTreeSet<u64>,
}

/// The last input to a kernel session: when, on which connection, and when it was last reported.
struct InputSeen {
    at: Timestamp,
    peer: u64,
    reported: Instant,
}

/// Everything the stand-in holds.
struct State {
    channel: Channel,
    instance: DaemonInstanceId,
    /// The document of the first surface.
    primary: DocumentId,
    documents: BTreeMap<DocumentId, Hosted>,
    kernel: KernelSessionId,
    lines: BTreeMap<OutputSource, Vec<LogicalLine>>,
    screens: BTreeMap<RunId, Screen>,
    kernel_sessions: BTreeMap<KernelSessionId, KernelSessionInfo>,
    completions: Completions,
    history: Vec<HistoryEntry>,
    input_seq: u64,
    /// How the next inputs are answered, in turn: `true` refuses one with `BUSY`.
    busy_inputs: std::collections::VecDeque<bool>,
    requests: Vec<pb::ClientMessage>,
    peers: BTreeMap<u64, Peer>,
    next_peer: u64,
    screen_watchers: BTreeMap<RunId, BTreeSet<u64>>,
    kernel_subscribers: BTreeSet<u64>,
    /// The OSC 52 writes of each kernel session (client.md "Clipboard").
    clipboards: BTreeMap<KernelSessionId, Clipboard>,
    /// The surface is ephemeral: searches of it are answered unsearchable.
    ephemeral: bool,
    // Client protocol 2.3.
    workspace: Workspace,
    settings: WorkspaceSettings,
    surfaces: BTreeMap<SurfaceId, Surface>,
    profiles: BTreeMap<ProfileId, Profile>,
    default_profile: Option<ProfileId>,
    /// What the next `detect_profiles` finds.
    detected: Vec<Profile>,
    /// Every workbench event, from sequence number 1.
    workbench_events: Vec<WorkbenchEvent>,
    workbench_subscribers: BTreeSet<u64>,
    batches: Vec<RunBatch>,
    items: BTreeMap<ItemId, ItemContent>,
    assets: BTreeMap<AssetId, Vec<u8>>,
    inputs_seen: BTreeMap<KernelSessionId, InputSeen>,
    /// The open paste of each kernel session (client.md "Paste").
    pastes: BTreeMap<KernelSessionId, PasteOrder<u64>>,
    /// Every input event accepted, with its run, in order.
    accepted: Vec<(RunId, InputEvent)>,
}

impl State {
    /// Sends `message` to `peer`: a stream message as that connection may get it
    /// ([`client::stream_message_for`]), or not at all.
    fn send(&self, peer: u64, mut message: pb::ServerMessage) {
        let version = self.version(peer);
        if message.request_id == 0
            && let Some(body) = &message.body
        {
            let sent = client::stream_message_for(body, version).map(std::borrow::Cow::into_owned);
            match sent {
                None => return,
                Some(body) => message.body = Some(body),
            }
        }
        if let Some(peer) = self.peers.get(&peer) {
            let _ = peer.frames.send(message);
        }
    }

    fn push(&self, peers: impl IntoIterator<Item = u64>, body: &Answer) {
        for peer in peers {
            self.send(peer, frame(0, body.clone()));
        }
    }

    fn version(&self, peer: u64) -> ProtocolVersion {
        self.peers.get(&peer).and_then(|p| p.version).unwrap_or(CURRENT)
    }

    fn primary(&self) -> &Document {
        &self.hosted(self.primary).document
    }

    fn hosted(&self, document: DocumentId) -> &Hosted {
        // The primary document is never removed, and every other ID comes from the map.
        self.documents.get(&document).unwrap_or_else(|| &self.documents[&self.primary])
    }

    fn document(&self, document: DocumentId) -> Result<&Document, RemoteError> {
        self.documents.get(&document).map(|h| &h.document).ok_or_else(|| not_found("document"))
    }

    /// Applies one document operation and publishes its delta.
    fn change(
        &mut self,
        document: DocumentId,
        operation: impl FnOnce(&mut Document) -> Result<Delta, DocumentError>,
    ) -> Result<Delta, DocumentError> {
        let mut deltas =
            self.change_all(document, |doc| operation(doc).map(|delta| vec![delta]))?;
        deltas.pop().ok_or(DocumentError::Inconsistent("no delta"))
    }

    /// Applies one document operation that makes several deltas and publishes them in order.
    fn change_all(
        &mut self,
        document: DocumentId,
        operation: impl FnOnce(&mut Document) -> Result<Vec<Delta>, DocumentError>,
    ) -> Result<Vec<Delta>, DocumentError> {
        let hosted = self.documents.get_mut(&document).ok_or(DocumentError::WrongDocument)?;
        let deltas = operation(&mut hosted.document)?;
        for delta in &deltas {
            self.publish(document, delta.clone());
        }
        // An item's content goes with it (client.md: `fetch_item` is NOT_FOUND once removed).
        let documents = &self.documents;
        self.items.retain(|item, _| documents.values().any(|h| h.document.item(*item).is_some()));
        Ok(deltas)
    }

    /// Sends a delta to the document's subscribers ([`State::send`] strips its item changes for
    /// one of 2.2 or earlier) and keeps it for `resume_after`.
    fn publish(&mut self, document: DocumentId, delta: Delta) {
        let Some(hosted) = self.documents.get(&document) else { return };
        if let Ok(wire) = pb::DocumentDelta::try_from(&delta) {
            for peer in &hosted.subscribers {
                self.send(*peer, frame(0, Answer::Delta(wire.clone())));
            }
        }
        if let Some(hosted) = self.documents.get_mut(&document) {
            hosted.deltas.push(delta);
        }
    }

    /// The document that holds `run`.
    fn document_of_run(&self, run: RunId) -> Option<DocumentId> {
        self.documents.iter().find_map(|(id, hosted)| hosted.document.run(run).map(|_| *id))
    }

    /// The document that holds `item`.
    fn document_of_item(&self, item: ItemId) -> Option<DocumentId> {
        self.documents.iter().find_map(|(id, hosted)| hosted.document.item(item).map(|_| *id))
    }

    fn leave(&mut self, peer: u64) {
        self.peers.remove(&peer);
        for hosted in self.documents.values_mut() {
            hosted.subscribers.remove(&peer);
        }
        self.kernel_subscribers.remove(&peer);
        self.workbench_subscribers.remove(&peer);
        for watchers in self.screen_watchers.values_mut() {
            watchers.remove(&peer);
        }
        // The writer's allow leaves with it: the session asks again. A question whose every
        // asked client is gone closes (the host would be told).
        for clipboard in self.clipboards.values_mut() {
            if clipboard.writer == Some(peer) {
                *clipboard = Clipboard::default();
            } else if clipboard.asked.remove(&peer) && clipboard.asked.is_empty() {
                clipboard.session.abandon();
            }
        }
    }

    /// The primary document's subscribers that speak client protocol 2.2 or later: the clients a
    /// clipboard write may go to.
    fn clipboard_clients(&self) -> BTreeSet<u64> {
        let speaks = |peer: &u64| self.version(*peer) >= client::V2_2;
        self.hosted(self.primary).subscribers.iter().copied().filter(speaks).collect()
    }

    /// Carries out what the daemon's clipboard state says for `kernel`: questions go to the 2.2
    /// subscribers, a question's settlement only to the clients it asked, writes only to the
    /// one writer (the client that allowed; under the setting Allow, the longest-connected 2.2
    /// subscriber, as the daemon chooses). Nothing goes to a host (the stand-in has none).
    fn clipboard_actions(&mut self, kernel: KernelSessionId, actions: Vec<ClipboardAction>) {
        let surface = self.primary().surface();
        let request = |write: ClipboardWrite, ask: bool| {
            Answer::ClipboardRequest(
                (&ClipboardRequest { kernel_session: kernel, surface, write, ask }).into(),
            )
        };
        for action in actions {
            match action {
                ClipboardAction::Deliver(write) => {
                    let first = self.clipboard_clients().into_iter().next();
                    let state = self.clipboards.entry(kernel).or_default();
                    if state.writer.is_none() {
                        state.writer = first;
                    }
                    let writer = state.writer;
                    self.push(writer, &request(write, false));
                }
                ClipboardAction::Ask(write) => {
                    let asked = self.clipboard_clients();
                    self.push(asked.clone(), &request(write, true));
                    self.clipboards.entry(kernel).or_default().asked = asked;
                }
                ClipboardAction::Settle(verdict) => {
                    let state = self.clipboards.entry(kernel).or_default();
                    let asked = std::mem::take(&mut state.asked);
                    let settled = ClipboardSettled { kernel_session: kernel, verdict };
                    self.push(asked, &Answer::ClipboardSettled((&settled).into()));
                }
                ClipboardAction::TellHost(_) => {}
            }
        }
    }

    fn output_size(&self, source: OutputSource) -> Option<OutputSize> {
        self.documents.values().find_map(|hosted| match source {
            OutputSource::Run(run) => hosted.document.run(run).map(|r| r.output),
            OutputSource::Cell(cell) => {
                hosted.document.cell(cell).and_then(|c| c.output()).map(|o| o.output)
            }
        })
    }

    /// The cell an item belongs to: its run's cell, or its `Output` cell.
    fn item_cell(document: &Document, item: &OutputItem) -> Option<CellId> {
        match item.target {
            OutputSource::Run(run) => document.run(run).map(|run| run.cell),
            OutputSource::Cell(cell) => Some(cell),
        }
    }

    /// One page of a search (client.md "Search"): every match in the lines still kept of the
    /// output streams in scope, or in an item's fallback text, in the order of
    /// [`SearchPosition`], cut at the page's limit.
    fn search(&self, request: &SearchRequest) -> Result<SearchPage, RemoteError> {
        let primary = self.primary();
        if let SearchScope::Item(item) = request.scope {
            let document = self.document_of_item(item).ok_or_else(|| not_found("item"))?;
            let document = &self.hosted(document).document;
            let descriptor = document.item(item).ok_or_else(|| not_found("item"))?;
            let cell = Self::item_cell(document, descriptor).ok_or_else(|| not_found("item"))?;
            let text = self.items.get(&item).map_or("", |content| content.fallback_text.as_str());
            let after = request.after.as_ref();
            return Ok(request.query.item_page(
                cell,
                descriptor.target,
                text,
                after,
                request.limit,
            ));
        }
        let cells: Vec<&Cell> = match request.scope {
            SearchScope::Cell(cell) => {
                vec![
                    primary
                        .cell(cell)
                        .ok_or_else(|| refuse(ErrorCode::NotFound, "no such cell"))?,
                ]
            }
            SearchScope::Surface(surface) if surface == primary.surface() => {
                primary.cells().iter().collect()
            }
            SearchScope::Surface(_) | SearchScope::Item(_) => {
                return Err(refuse(ErrorCode::NotFound, "no such surface"));
            }
        };
        if self.ephemeral {
            return Ok(SearchPage::unsearchable());
        }
        let mut sources: Vec<(CellId, OutputSource)> = Vec::new();
        for cell in cells {
            match &cell.kind {
                CellKind::Command(command) => {
                    sources
                        .extend(command.runs.iter().map(|run| (cell.id, OutputSource::Run(*run))));
                }
                _ if cell.output().is_some() => {
                    sources.push((cell.id, OutputSource::Cell(cell.id)))
                }
                _ => {}
            }
        }
        sources.sort_by_key(|(_, source)| SearchPosition { source: *source, line: 0, offset: 0 });
        let mut matches = Vec::new();
        for (cell, source) in sources {
            let Some(size) = self.output_size(source) else { continue };
            let held = self.lines.get(&source).map_or(&[][..], Vec::as_slice);
            let first = usize::try_from(size.first_line).unwrap_or(usize::MAX).min(held.len());
            let found = request.query.find_in_output(cell, source, size.first_line, &held[first..]);
            matches
                .extend(found.into_iter().filter(|m| comes_after(&m.at, request.after.as_ref())));
        }
        let limit = page_limit(request.limit);
        let next = (matches.len() > limit).then(|| matches[limit - 1].at);
        matches.truncate(limit);
        Ok(SearchPage { matches, next, unsearchable: false })
    }

    /// Records a workbench change and sends it to the subscribers.
    fn workbench(&mut self, change: WorkbenchChange) {
        let seq = self.workbench_events.len() as u64 + 1;
        let event = WorkbenchEvent { seq, change };
        if let Ok(wire) = pb::WorkbenchEvent::try_from(&event) {
            self.push(self.workbench_subscribers.clone(), &Answer::WorkbenchEvent(wire));
        }
        self.workbench_events.push(event);
    }

    /// A kernel session's status as one subscriber is told it: with the last input, and whether
    /// that subscriber typed it.
    fn kernel_change(&self, info: &KernelSessionInfo, peer: u64) -> Option<Answer> {
        let last_input = self
            .inputs_seen
            .get(&info.id)
            .map(|seen| LastInput { at: seen.at, here: seen.peer == peer });
        let change = KernelSessionChange { info: info.clone(), last_input };
        let wire = pb::KernelSessionChanged::try_from(&change).ok()?;
        Some(Answer::KernelSessionChanged(wire))
    }

    /// Tells the kernel session subscribers about `info`, each with its own view of the input.
    fn kernel_changed(&self, info: &KernelSessionInfo) {
        for peer in &self.kernel_subscribers {
            if let Some(body) = self.kernel_change(info, *peer) {
                self.send(*peer, frame(0, body));
            }
        }
    }

    /// Records typing of `peer` into the kernel session of `run` (a key pressed or repeated,
    /// text, a paste: client.md "Typing indicator"), and reports it when the typing connection
    /// changed or the last report is older than [`INPUT_REPORT_INTERVAL`].
    fn input_seen(&mut self, peer: u64, run: RunId) {
        let Some(kernel) = self
            .document_of_run(run)
            .and_then(|doc| self.hosted(doc).document.run(run))
            .map(|run| run.kernel_session)
        else {
            return;
        };
        let report = self.inputs_seen.get(&kernel).is_none_or(|seen| {
            seen.peer != peer || seen.reported.elapsed() >= INPUT_REPORT_INTERVAL
        });
        let reported = if report {
            Instant::now()
        } else {
            self.inputs_seen.get(&kernel).map_or_else(Instant::now, |seen| seen.reported)
        };
        self.inputs_seen.insert(kernel, InputSeen { at: now(), peer, reported });
        // The status unchanged, for its last input: to the subscribers of 2.3 only.
        if report && let Some(info) = self.kernel_sessions.get(&kernel).cloned() {
            for subscriber in &self.kernel_subscribers {
                if self.version(*subscriber) >= client::V2_3
                    && let Some(body) = self.kernel_change(&info, *subscriber)
                {
                    self.send(*subscriber, frame(0, body));
                }
            }
        }
    }

    /// The runs of batches to withdraw now that `run` ended with `status`.
    fn batch_finished(&mut self, run: RunId, status: RunStatus) -> Vec<RunId> {
        self.batches.iter_mut().flat_map(|batch| batch.finished(run, status)).collect()
    }

    /// Handles one frame of `peer`: its answer, then the stream messages it starts.
    fn handle(&mut self, peer: u64, message: pb::ClientMessage) {
        let request_id = message.request_id;
        if let Some(Request::Hello(hello)) = &message.body {
            let answer = match accept_hello(hello, DAEMON_SUPPORTED, ACCEPTED_KINDS) {
                Ok(accepted) => {
                    if let Some(entry) = self.peers.get_mut(&peer) {
                        entry.version = Some(accepted.negotiated);
                    }
                    let mut ack = hello_ack(&accepted, "fake", &[], &self.channel, self.instance);
                    set_build(&mut ack, Some(&Self::build()));
                    Answer::HelloAck(ack)
                }
                Err(error) => Answer::Error(unsupported(&error.to_string()).into()),
            };
            self.send(peer, frame(request_id, answer));
            return;
        }
        if let Err(error) = client::check_request(&message, self.version(peer)) {
            self.send(peer, frame(request_id, Answer::Error(error.into())));
            return;
        }
        self.requests.push(message.clone());
        let Some(body) = message.body else { return };
        let mut streams = Vec::new();
        let answer =
            self.answer(peer, body, &mut streams).unwrap_or_else(|e| Answer::Error(e.into()));
        self.send(peer, frame(request_id, answer));
        for body in streams {
            self.send(peer, frame(0, body));
        }
    }

    fn build() -> DaemonBuild {
        DaemonBuild { installed: Timestamp(1_700_000_000_000), name: BUILD.to_owned() }
    }

    /// The answer to one checked request; `streams` gets what follows it for this peer.
    #[allow(clippy::too_many_lines)] // One arm per request, each short.
    fn answer(
        &mut self,
        peer: u64,
        body: Request,
        streams: &mut Vec<Answer>,
    ) -> Result<Answer, RemoteError> {
        let malformed = |error: ConvertError| unsupported(&error.to_string());
        let done = Answer::Done(pb::Done {});
        let doc_error = |error: DocumentError| document_error(&error);
        Ok(match body {
            Request::SubscribeDocument(subscribe) => {
                let document: DocumentId =
                    id("document", &subscribe.document).map_err(malformed)?;
                let hosted =
                    self.documents.get_mut(&document).ok_or_else(|| not_found("document"))?;
                hosted.subscribers.insert(peer);
                let seq = hosted.document.seq();
                // `send` strips items for a subscriber of 2.2 or earlier.
                match subscribe.resume_after.filter(|after| *after <= seq) {
                    Some(after) => {
                        for delta in hosted.deltas.iter().filter(|d| d.seq > after) {
                            let wire = pb::DocumentDelta::try_from(delta).map_err(malformed)?;
                            streams.push(Answer::Delta(wire));
                        }
                        Answer::DocumentSubscribed(pb::DocumentSubscribed {
                            snapshot: false,
                            seq: after,
                        })
                    }
                    None => {
                        let snapshot = hosted.document.snapshot();
                        let pages = client::snapshot_pages(&snapshot, STREAM_TARGET_LEN)
                            .map_err(malformed)?;
                        streams.extend(pages.into_iter().map(Answer::SnapshotPage));
                        Answer::DocumentSubscribed(pb::DocumentSubscribed { snapshot: true, seq })
                    }
                }
            }
            Request::UnsubscribeDocument(unsubscribe) => {
                let document: DocumentId =
                    id("document", &unsubscribe.document).map_err(malformed)?;
                if let Some(hosted) = self.documents.get_mut(&document) {
                    hosted.subscribers.remove(&peer);
                }
                done
            }
            Request::FetchOutput(fetch) => {
                let source = fetch.source.ok_or_else(|| unsupported("no source"))?;
                let source = OutputSource::try_from(source).map_err(malformed)?;
                let size = self
                    .output_size(source)
                    .ok_or_else(|| refuse(ErrorCode::NotFound, "no such output"))?;
                let held = self.lines.get(&source).map_or(&[][..], Vec::as_slice);
                let start = fetch.first_line.max(size.first_line).min(size.lines);
                let count = match fetch.max_lines {
                    0 => DEFAULT_FETCH_LINES,
                    n => usize::try_from(n).unwrap_or(usize::MAX),
                };
                let first = usize::try_from(start).unwrap_or(usize::MAX);
                let lines =
                    held.iter().skip(first).take(count).map(common_pb::Line::from).collect();
                Answer::OutputLines(pb::OutputLines {
                    source: Some(source.into()),
                    first_line: start,
                    lines,
                    size: Some(size.into()),
                })
            }
            Request::SubmitCommand(submit) => {
                let document: DocumentId = id("document", &submit.document).map_err(malformed)?;
                let kernel = self.kernel;
                let delta = self
                    .change(document, |doc| {
                        doc.append_command(
                            CellId::new(),
                            RunId::new(),
                            kernel,
                            submit.text,
                            RunOrigin::User,
                        )
                    })
                    .map_err(doc_error)?;
                let run = delta.changes.iter().find_map(|change| match change {
                    DocumentChange::RunUpdated(run) => Some(run.clone()),
                    _ => None,
                });
                let run = run.ok_or_else(|| refuse(ErrorCode::Internal, "no run"))?;
                Answer::Run(common_pb::Run::try_from(&run).map_err(malformed)?)
            }
            Request::InsertCell(insert) => {
                use pb::insert_cell::Content;
                let document: DocumentId = id("document", &insert.document).map_err(malformed)?;
                let after: Option<CellId> =
                    optional_id("after", &insert.after).map_err(malformed)?;
                let content = match insert.content.ok_or_else(|| unsupported("no content"))? {
                    Content::Command(text) => NewCell::Command(text),
                    Content::Markdown(source) => NewCell::Markdown(source),
                };
                let cell = CellId::new();
                self.change(document, |doc| doc.insert_cell(cell, after, content))
                    .map_err(doc_error)?;
                self.cell_answer(document, cell)?
            }
            Request::EditCell(edit) => {
                let document: DocumentId = id("document", &edit.document).map_err(malformed)?;
                let cell: CellId = id("cell", &edit.cell).map_err(malformed)?;
                self.change(document, |doc| doc.edit_cell(cell, edit.expected_revision, edit.text))
                    .map_err(doc_error)?;
                self.cell_answer(document, cell)?
            }
            Request::MoveCell(moved) => {
                let document: DocumentId = id("document", &moved.document).map_err(malformed)?;
                let cell: CellId = id("cell", &moved.cell).map_err(malformed)?;
                let after: Option<CellId> =
                    optional_id("after", &moved.after).map_err(malformed)?;
                self.change(document, |doc| doc.move_cell(cell, after)).map_err(doc_error)?;
                done
            }
            Request::DeleteCell(delete) => {
                let document: DocumentId = id("document", &delete.document).map_err(malformed)?;
                let cell: CellId = id("cell", &delete.cell).map_err(malformed)?;
                self.change(document, |doc| doc.delete_cell(cell, delete.expected_revision))
                    .map_err(doc_error)?;
                done
            }
            Request::RunCell(run_cell) => {
                let document: DocumentId = id("document", &run_cell.document).map_err(malformed)?;
                let cell: CellId = id("cell", &run_cell.cell).map_err(malformed)?;
                let (run, kernel) = (RunId::new(), self.kernel);
                let revision = run_cell.expected_revision;
                self.change(document, |doc| {
                    doc.run_cell(cell, revision, run, kernel, RunOrigin::User)
                })
                .map_err(doc_error)?;
                self.run_answer(document, run)?
            }
            Request::CancelRun(cancel) => {
                let document: DocumentId = id("document", &cancel.document).map_err(malformed)?;
                let run: RunId = id("run", &cancel.run).map_err(malformed)?;
                self.change(document, |doc| doc.remove_run(run)).map_err(doc_error)?;
                done
            }
            Request::ClearOutput(clear) => {
                use pb::clear_output::Scope;
                let sources: Vec<(DocumentId, OutputSource)> =
                    match clear.scope.ok_or_else(|| unsupported("no scope"))? {
                        Scope::Run(run) => {
                            let run: RunId = id("run", &run).map_err(malformed)?;
                            let document =
                                self.document_of_run(run).ok_or_else(|| not_found("run"))?;
                            vec![(document, OutputSource::Run(run))]
                        }
                        Scope::Cell(cell) => {
                            let cell: CellId = id("cell", &cell).map_err(malformed)?;
                            let (document, held) = self
                                .documents
                                .iter()
                                .find_map(|(id, hosted)| {
                                    hosted.document.cell(cell).map(|c| (*id, c.clone()))
                                })
                                .ok_or_else(|| not_found("cell"))?;
                            match &held.kind {
                                CellKind::Command(command) => command
                                    .runs
                                    .iter()
                                    .map(|run| (document, OutputSource::Run(*run)))
                                    .collect(),
                                _ => vec![(document, OutputSource::Cell(cell))],
                            }
                        }
                        Scope::Surface(_) | Scope::Workspace(_) => {
                            return Err(unsupported("the stand-in clears runs and cells only"));
                        }
                    };
                for (document, source) in sources {
                    let Some(size) = self.output_size(source) else { continue };
                    // Nothing to clear is no error: the clear covers what there is.
                    let _ = self.change(document, |doc| doc.clear_output(source, size.lines));
                }
                done
            }
            Request::InterruptRun(_) => done,
            Request::SetRunMarks(marks) => {
                let document: DocumentId = id("document", &marks.document).map_err(malformed)?;
                let run: RunId = id("run", &marks.run).map_err(malformed)?;
                let wanted = RunMarks { pinned: marks.pinned, bookmarked: marks.bookmarked };
                let hosted =
                    self.documents.get_mut(&document).ok_or_else(|| not_found("document"))?;
                let delta = hosted.document.set_run_marks(run, wanted).map_err(doc_error)?;
                if let Some(delta) = delta {
                    self.publish(document, delta);
                }
                self.run_answer(document, run)?
            }
            Request::RunCells(batch) => {
                let batch = RunCellsRequest::try_from(&batch).map_err(malformed)?;
                self.run_cells(&batch)?
            }
            Request::ImportRunbook(import) => {
                let import = RunbookImport::try_from(&import).map_err(malformed)?;
                if !self.profiles.contains_key(&import.profile) {
                    return Err(not_found("profile"));
                }
                let (surface, document) = (SurfaceId::new(), DocumentId::new());
                let cells = import.cells.into_iter().map(|cell| (CellId::new(), cell)).collect();
                let imported = Document::import(document, surface, cells).map_err(doc_error)?;
                let record = Surface::new(surface, import.title, document, import.profile)
                    .map_err(|e| unsupported(&e.to_string()))?;
                self.documents.insert(
                    document,
                    Hosted { document: imported, deltas: Vec::new(), subscribers: BTreeSet::new() },
                );
                self.surfaces.insert(surface, record.clone());
                self.workbench(WorkbenchChange::Surface(record.clone()));
                Answer::Surface((&record).into())
            }
            Request::FetchItem(fetch) => {
                let item: ItemId = id("item", &fetch.item).map_err(malformed)?;
                let content = self.items.get(&item).ok_or_else(|| not_found("item"))?;
                Answer::ItemContent(content.into())
            }
            Request::FetchAsset(fetch) => {
                let asset: AssetId = id("asset", &fetch.asset).map_err(malformed)?;
                let bytes = self.assets.get(&asset).ok_or_else(|| not_found("asset"))?;
                let size = bytes.len() as u64;
                if fetch.offset > size {
                    return Err(unsupported("an offset beyond the asset"));
                }
                let start = usize::try_from(fetch.offset).unwrap_or(usize::MAX);
                let end = start.saturating_add(asset_part_len(fetch.len)).min(bytes.len());
                let part = AssetPart {
                    asset,
                    offset: fetch.offset,
                    data: bytes[start..end].to_vec(),
                    size,
                };
                Answer::AssetPart((&part).into())
            }
            Request::GetWorkspaceSettings(get) => {
                let workspace: WorkspaceId = id("workspace", &get.workspace).map_err(malformed)?;
                if workspace != self.workspace.id {
                    return Err(not_found("workspace"));
                }
                Answer::WorkspaceSettings((&self.settings).into())
            }
            Request::SetWorkspaceSettings(set) => {
                let workspace: WorkspaceId = id("workspace", &set.workspace).map_err(malformed)?;
                if workspace != self.workspace.id {
                    return Err(not_found("workspace"));
                }
                let policy = clipboard_policy_from_wire(set.clipboard).map_err(malformed)?;
                self.settings
                    .set(set.expected_revision, policy)
                    .map_err(|e| refuse(ErrorCode::StaleRevision, &e.to_string()))?;
                // Settle on a setting change: every open question the setting decides.
                let kernels: Vec<KernelSessionId> = self.clipboards.keys().copied().collect();
                for kernel in kernels {
                    let actions =
                        self.clipboards.entry(kernel).or_default().session.policy_changed(policy);
                    self.clipboard_actions(kernel, actions);
                }
                let settings = self.settings;
                self.workbench(WorkbenchChange::Settings(settings));
                Answer::WorkspaceSettings((&settings).into())
            }
            Request::SubscribeWorkbench(subscribe) => {
                self.workbench_subscribers.insert(peer);
                let seq = self.workbench_events.len() as u64;
                match subscribe.resume_after.filter(|after| *after <= seq) {
                    Some(after) => {
                        for event in self.workbench_events.iter().filter(|e| e.seq > after) {
                            let wire = pb::WorkbenchEvent::try_from(event).map_err(malformed)?;
                            streams.push(Answer::WorkbenchEvent(wire));
                        }
                        Answer::WorkbenchSubscribed(pb::WorkbenchSubscribed {
                            resumed: true,
                            seq: after,
                        })
                    }
                    None => {
                        Answer::WorkbenchSubscribed(pb::WorkbenchSubscribed { resumed: false, seq })
                    }
                }
            }
            Request::UnsubscribeWorkbench(_) => {
                self.workbench_subscribers.remove(&peer);
                done
            }
            Request::ListWorkspaces(_) => Answer::Workspaces(pb::Workspaces {
                workspaces: vec![
                    common_pb::Workspace::try_from(&self.workspace).map_err(malformed)?,
                ],
                more: false,
            }),
            Request::ListViews(_) => Answer::Views(pb::Views { views: Vec::new(), more: false }),
            Request::ListSurfaces(_) => Answer::Surfaces(pb::Surfaces {
                surfaces: self.surfaces.values().map(Into::into).collect(),
                more: false,
            }),
            Request::ListProfiles(_) => Answer::Profiles(pb::Profiles {
                profiles: self
                    .profiles
                    .values()
                    .map(common_pb::Profile::try_from)
                    .collect::<Result<_, _>>()
                    .map_err(malformed)?,
                more: false,
                default_profile: self.default_profile.map(|p| p.to_wire()).unwrap_or_default(),
            }),
            Request::ListKernelSessions(_) => Answer::KernelSessions(pb::KernelSessions {
                kernel_sessions: self
                    .kernel_sessions
                    .values()
                    .map(common_pb::KernelSessionInfo::try_from)
                    .collect::<Result<_, _>>()
                    .map_err(malformed)?,
                more: false,
            }),
            Request::DetectProfiles(_) => {
                let mut detected = DetectedProfiles::default();
                for profile in self.detected.clone() {
                    match self.profiles.get(&profile.id) {
                        Some(known) if *known == profile => continue,
                        Some(_) => detected.changed.push(profile.id),
                        None => detected.added.push(profile.id),
                    }
                    self.profiles.insert(profile.id, profile.clone());
                    self.workbench(WorkbenchChange::Profile(profile));
                }
                Answer::ProfilesDetected((&detected).into())
            }
            Request::SetDefaultProfile(set) => {
                let profile: ProfileId = id("profile", &set.profile).map_err(malformed)?;
                if !self.profiles.contains_key(&profile) {
                    return Err(not_found("profile"));
                }
                if self.default_profile != Some(profile) {
                    self.default_profile = Some(profile);
                    self.workbench(WorkbenchChange::DefaultProfile(Some(profile)));
                }
                done
            }
            Request::TranslatePath(translate) => {
                let (path, to) = translate_path_query(&translate).map_err(malformed)?;
                let path = translate_by_rule(&path, &to)
                    .ok_or_else(|| unsupported("no form in that environment"))?;
                let path = common_pb::EnvPath::try_from(&path).map_err(malformed)?;
                Answer::TranslatedPath(pb::TranslatedPath { path: Some(path) })
            }
            Request::ResolveLink(resolve) => {
                let (kernel, uri) = resolve_link_query(&resolve).map_err(malformed)?;
                let env = if kernel == self.kernel {
                    ExecEnv::Host
                } else {
                    let info = self
                        .kernel_sessions
                        .get(&kernel)
                        .ok_or_else(|| not_found("kernel session"))?;
                    info.launch.env.clone()
                };
                let link =
                    resolve_by_rule(&uri, &env).ok_or_else(|| unsupported("not a local file"))?;
                Answer::ResolvedLink(pb::ResolvedLink::try_from(&link).map_err(malformed)?)
            }
            Request::SubscribeScreen(subscribe) => {
                let run: RunId = id("run", &subscribe.run).map_err(malformed)?;
                let screen = self
                    .screens
                    .get(&run)
                    .ok_or_else(|| refuse(ErrorCode::NotFound, "the run has no live screen"))?;
                streams.push(Answer::Screen((&screen.reset_update(run)).into()));
                self.screen_watchers.entry(run).or_default().insert(peer);
                done
            }
            Request::UnsubscribeScreen(unsubscribe) => {
                let run: RunId = id("run", &unsubscribe.run).map_err(malformed)?;
                if let Some(watchers) = self.screen_watchers.get_mut(&run) {
                    watchers.remove(&peer);
                }
                done
            }
            Request::SubscribeKernelSessions(_) => {
                self.kernel_subscribers.insert(peer);
                for info in self.kernel_sessions.values() {
                    if let Some(body) = self.kernel_change(info, peer) {
                        streams.push(body);
                    }
                }
                done
            }
            Request::UnsubscribeKernelSessions(_) => {
                self.kernel_subscribers.remove(&peer);
                done
            }
            Request::Input(input) => {
                let run: RunId = id("run", &input.run).map_err(malformed)?;
                let event = input.event.ok_or_else(|| unsupported("no event"))?;
                let event = InputEvent::try_from(event).map_err(malformed)?;
                let kernel = self
                    .document_of_run(run)
                    .and_then(|doc| self.hosted(doc).document.run(run))
                    .filter(|r| r.status == RunStatus::Running)
                    .map(|r| r.kernel_session);
                let Some(kernel) = kernel else {
                    return Err(refuse(ErrorCode::Busy, "the run is not running"));
                };
                if self.busy_inputs.pop_front() == Some(true) {
                    return Err(refuse(ErrorCode::Busy, "the input is backed up"));
                }
                // One paste open per kernel session; other input meanwhile is `BUSY`, with its
                // reason on a connection of 2.3 (client.md "Paste", "Errors").
                let reasons = self.version(peer) >= client::V2_3;
                let order = self.pastes.entry(kernel).or_default();
                // A paste that saw no part for 5 s ends first (the daemon writes its end).
                let _ = order.expire(now());
                match order.admit(peer, run, &event, now()) {
                    Ok(()) => {}
                    Err(PasteRefusal::PasteOpen) => {
                        let error = refuse(ErrorCode::Busy, "a paste is in progress");
                        return Err(if reasons {
                            error.with_reason(ErrorReason::PasteOpen)
                        } else {
                            error
                        });
                    }
                    Err(PasteRefusal::OutOfOrder) => {
                        return Err(unsupported(
                            "this paste part does not continue the open paste",
                        ));
                    }
                }
                self.input_seq += 1;
                if typing(&event) {
                    self.input_seen(peer, run);
                }
                self.accepted.push((run, event));
                Answer::InputAccepted(pb::InputAccepted { seq: self.input_seq })
            }
            Request::Resize(resize) => {
                let size = resize.size.ok_or_else(|| unsupported("no size"))?;
                Answer::Size(TerminalSize::clamped(size.cols, size.rows).into())
            }
            Request::Complete(complete) => {
                CompletionRequest::try_from(&complete).map_err(malformed)?;
                Answer::Completions((&self.completions).into())
            }
            Request::QueryHistory(query) => {
                let filter = HistoryQuery::try_from(&query).map_err(malformed)?;
                let after: Option<RunId> = optional_id("after", &query.after).map_err(malformed)?;
                let limit = match query.limit {
                    0 => DEFAULT_HISTORY_PAGE,
                    n => usize::try_from(n).unwrap_or(usize::MAX),
                };
                let mut matching: Vec<&HistoryEntry> =
                    self.history.iter().filter(|entry| filter.matches(entry)).collect();
                matching.sort_by_key(|entry| std::cmp::Reverse(entry.run));
                let mut rest = matching
                    .into_iter()
                    .filter(|entry| after.is_none_or(|after| entry.run < after));
                let entries = rest
                    .by_ref()
                    .take(limit)
                    .map(common_pb::HistoryEntry::try_from)
                    .collect::<Result<_, _>>()
                    .map_err(malformed)?;
                Answer::History(pb::History { entries, more: rest.next().is_some() })
            }
            Request::DecideClipboard(decide) => {
                let kernel: KernelSessionId =
                    id("kernel_session", &decide.kernel_session).map_err(malformed)?;
                if kernel != self.kernel && !self.kernel_sessions.contains_key(&kernel) {
                    return Err(refuse(ErrorCode::NotFound, "no such kernel session"));
                }
                let state = self.clipboards.entry(kernel).or_default();
                let (verdict, actions) = state.session.answer(decide.allow);
                if verdict == ClipboardVerdict::Allow && !actions.is_empty() {
                    // One writer per machine: the client that allowed. The session delivers the
                    // newest of the question's write and the one held behind it.
                    state.writer = Some(peer);
                }
                self.clipboard_actions(kernel, actions);
                let settled = ClipboardSettled { kernel_session: kernel, verdict };
                Answer::ClipboardDecided((&settled).into())
            }
            Request::Search(search) => {
                let request = SearchRequest::try_from(&search).map_err(malformed)?;
                let page = self.search(&request)?;
                Answer::SearchResults(client::search_results(&page, &request.scope))
            }
            Request::DaemonStatus(_) => {
                let build = Self::build();
                Answer::DaemonStatus(pb::DaemonStatusReply {
                    daemon_version: "fake".into(),
                    channel: self.channel.as_str().to_owned(),
                    instance_id: self.instance.to_bytes().to_vec(),
                    uptime_ms: 1,
                    clients: u32::try_from(self.peers.len()).unwrap_or(u32::MAX),
                    kernel_sessions: 1,
                    build: build.name,
                    build_installed_ms: build.installed.0,
                })
            }
            Request::StopDaemon(stop) if stop.hand_over => {
                // The stand-in keeps serving: a test sees the answer a hand-over gets.
                Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() })
            }
            _ => return Err(unsupported("the stand-in daemon does not serve this request")),
        })
    }

    /// The answer that reports a cell after its change.
    fn cell_answer(&self, document: DocumentId, cell: CellId) -> Result<Answer, RemoteError> {
        let cell = self.document(document)?.cell(cell).ok_or_else(|| not_found("cell"))?;
        Ok(Answer::Cell(cell.into()))
    }

    /// The answer that reports a run after its change.
    fn run_answer(&self, document: DocumentId, run: RunId) -> Result<Answer, RemoteError> {
        let run = self.document(document)?.run(run).ok_or_else(|| not_found("run"))?;
        let wire = common_pb::Run::try_from(run).map_err(|e| unsupported(&e.to_string()))?;
        Ok(Answer::Run(wire))
    }

    /// `run_cells` (client.md "Run batches"): checked whole on a copy first, so that a refused
    /// batch changes nothing; then one delta per cell, and the batch is kept for its rule.
    fn run_cells(&mut self, batch: &RunCellsRequest) -> Result<Answer, RemoteError> {
        let kernel = self.kernel;
        let runs: Vec<RunId> = batch.cells.iter().map(|_| RunId::new()).collect();
        let mut trial = self.document(batch.document)?.clone();
        for ((cell, revision), run) in batch.cells.iter().zip(&runs) {
            trial
                .run_cell(*cell, *revision, *run, kernel, RunOrigin::User)
                .map_err(|e| document_error(&e))?;
        }
        for ((cell, revision), run) in batch.cells.iter().zip(&runs) {
            self.change(batch.document, |doc| {
                doc.run_cell(*cell, *revision, *run, kernel, RunOrigin::User)
            })
            .map_err(|e| document_error(&e))?;
        }
        let rule = RunBatch::new(runs.clone(), batch.continue_on_failure)
            .map_err(|e| unsupported(&e.to_string()))?;
        self.batches.push(rule);
        Ok(Answer::RunsQueued(pb::RunsQueued { runs: runs.iter().map(|r| r.to_wire()).collect() }))
    }
}

/// The stand-in's fixed rules for a path in another environment (the daemon asks the
/// distribution's agent instead, client.md "Paths and links"): host to host and within one
/// distribution the path itself; a Windows drive path `X:\a\b` is `/mnt/x/a/b` in a
/// distribution; a distribution's `/a/b` is `\\wsl.localhost\<distro>\a\b` on the host.
fn translate_by_rule(path: &EnvPath, to: &ExecEnv) -> Option<EnvPath> {
    match (path, to) {
        (EnvPath::Host(_), ExecEnv::Host) => Some(path.clone()),
        (EnvPath::Host(host), ExecEnv::Wsl { distro }) => {
            let text = host.to_str()?;
            let mut chars = text.chars();
            let (drive, colon) = (chars.next()?, chars.next()?);
            if !drive.is_ascii_alphabetic() || colon != ':' {
                return None;
            }
            let rest = text[2..].replace('\\', "/");
            let path = format!("/mnt/{}{rest}", drive.to_ascii_lowercase());
            Some(EnvPath::Wsl { distro: distro.clone(), path })
        }
        (EnvPath::Wsl { distro, path }, ExecEnv::Host) => {
            let windows = path.replace('/', "\\");
            Some(EnvPath::Host(PathBuf::from(format!("\\\\wsl.localhost\\{distro}{windows}"))))
        }
        (EnvPath::Wsl { distro, .. }, ExecEnv::Wsl { distro: to }) if distro == to => {
            Some(path.clone())
        }
        (EnvPath::Wsl { .. }, ExecEnv::Wsl { .. }) => None,
    }
}

/// The stand-in's fixed rules for a `file:` URI of a kernel in `env`: a local host (empty or
/// `localhost`), the path percent-decoded; a drive path loses the slash before its drive. What it
/// finds must then be a local file, as the daemon's answer must ([`ResolvedLink::check_for`]):
/// never a network or device path, however the URI spells it (`file:////server/share`,
/// `file:///%5C%5Cserver%5Cshare`).
fn resolve_by_rule(uri: &str, env: &ExecEnv) -> Option<ResolvedLink> {
    let rest = uri.get(5..)?.strip_prefix("//")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let path = percent_decode(path)?;
    let link = match env {
        ExecEnv::Host => {
            let bytes = path.as_bytes();
            let drive = bytes.len() >= 3 && bytes[0] == b'/' && bytes[2] == b':';
            let host_path =
                EnvPath::Host(PathBuf::from(if drive { &path[1..] } else { path.as_str() }));
            ResolvedLink { path: host_path.clone(), host_path }
        }
        ExecEnv::Wsl { distro } => {
            let path = EnvPath::Wsl { distro: distro.clone(), path };
            let host_path = translate_by_rule(&path, &ExecEnv::Host)?;
            ResolvedLink { path, host_path }
        }
    };
    link.check_for(env).ok()?;
    Some(link)
}

/// `%XX` escapes decoded; `None` for a broken escape or text that is not UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

/// Serves one connection until it ends or the test closes it.
async fn serve_peer(connection: Connection, state: Arc<Mutex<State>>) {
    let (read_half, mut write_half) = tokio::io::split(connection);
    let (frames, mut queue) = mpsc::unbounded_channel::<pb::ServerMessage>();
    let close = Arc::new(Notify::new());
    let peer = {
        let mut state = lock(&state);
        let peer = state.next_peer;
        state.next_peer += 1;
        state.peers.insert(peer, Peer { frames, close: Arc::clone(&close), version: None });
        peer
    };
    let writer = tokio::spawn(async move {
        while let Some(message) = queue.recv().await {
            if write_half.write_all(&encode(&message)).await.is_err() {
                break;
            }
        }
    });
    let mut reader = FrameReader::new(read_half, codec());
    loop {
        tokio::select! {
            frame = reader.read::<pb::ClientMessage>() => match frame {
                Ok(Some(frame)) => lock(&state).handle(peer, frame),
                _ => break,
            },
            () = close.notified() => break,
        }
    }
    // The writer ends once it has written what is queued: its sender is gone with the peer.
    lock(&state).leave(peer);
    drop(reader);
    let _ = writer.await;
}

/// A stand-in daemon that serves notebook surfaces; see the module documentation. Dropping it
/// stops it and closes every connection.
pub struct NotebookDaemon {
    channel: Channel,
    state: Arc<Mutex<State>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NotebookDaemon {
    /// Serves a new, empty document of a new surface, with a kernel session for submitted
    /// commands, on a channel of its own (`tag` names it), as a new daemon instance. The
    /// workbench holds one workspace with default settings, that surface, and one profile, the
    /// default.
    #[must_use]
    pub fn start(tag: &str) -> NotebookDaemon {
        let channel = unique_channel(tag);
        let (primary, surface_id) = (DocumentId::new(), SurfaceId::new());
        let profile = Profile {
            id: ProfileId::new(),
            name: "Shell".to_owned(),
            launch: LaunchSpec {
                env: ExecEnv::Host,
                program: "sh".to_owned(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Full,
            },
        };
        // Fixed, valid names: these constructors cannot fail.
        let surface = Surface::new(surface_id, "Notebook".to_owned(), primary, profile.id)
            .expect("a valid surface");
        let workspace =
            Workspace::new(WorkspaceId::new(), "Workspace".to_owned(), Vec::new()).expect("valid");
        let hosted = Hosted {
            document: Document::new(primary, surface_id),
            deltas: Vec::new(),
            subscribers: BTreeSet::new(),
        };
        let state = Arc::new(Mutex::new(State {
            channel: channel.clone(),
            instance: DaemonInstanceId::new(),
            primary,
            documents: BTreeMap::from([(primary, hosted)]),
            kernel: KernelSessionId::new(),
            lines: BTreeMap::new(),
            screens: BTreeMap::new(),
            kernel_sessions: BTreeMap::new(),
            completions: Completions {
                items: Vec::new(),
                truncated: false,
                kernel: KernelCompletion::Unavailable,
            },
            history: Vec::new(),
            input_seq: 0,
            busy_inputs: std::collections::VecDeque::new(),
            requests: Vec::new(),
            peers: BTreeMap::new(),
            next_peer: 1,
            screen_watchers: BTreeMap::new(),
            kernel_subscribers: BTreeSet::new(),
            clipboards: BTreeMap::new(),
            ephemeral: false,
            settings: WorkspaceSettings::defaults(workspace.id),
            workspace,
            surfaces: BTreeMap::from([(surface_id, surface)]),
            default_profile: Some(profile.id),
            profiles: BTreeMap::from([(profile.id, profile)]),
            detected: Vec::new(),
            workbench_events: Vec::new(),
            workbench_subscribers: BTreeSet::new(),
            batches: Vec::new(),
            items: BTreeMap::new(),
            assets: BTreeMap::new(),
            inputs_seen: BTreeMap::new(),
            pastes: BTreeMap::new(),
            accepted: Vec::new(),
        }));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (ready, bound) = std::sync::mpsc::channel();
        let serving = (channel.clone(), Arc::clone(&state));
        let thread = std::thread::spawn(move || {
            let (channel, state) = serving;
            let runtime =
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let mut listener = Listener::bind(&channel).expect("bind");
                ready.send(()).unwrap();
                tokio::spawn(async move {
                    while let Ok(connection) = listener.accept().await {
                        tokio::spawn(serve_peer(connection, Arc::clone(&state)));
                    }
                });
                let _ = stopped.await;
            });
        });
        bound.recv_timeout(STEP).expect("the stand-in daemon did not bind");
        NotebookDaemon { channel, state, stop: Some(stop), thread: Some(thread) }
    }

    /// The channel it serves.
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// Its daemon instance ID (spec §7.2).
    #[must_use]
    pub fn instance(&self) -> DaemonInstanceId {
        lock(&self.state).instance
    }

    /// Options for a GUI client of it that never starts a daemon.
    #[must_use]
    pub fn options(&self) -> ClientOptions {
        ClientOptions::new(self.channel.clone(), ClientKind::Gui)
    }

    /// A new connection to it.
    pub fn connect(&self) -> Result<Client, ClientError> {
        Client::connect(&self.options())
    }

    /// The first surface's document as it is now.
    #[must_use]
    pub fn document(&self) -> Document {
        lock(&self.state).primary().clone()
    }

    /// A document as it is now: the first surface's, or an imported runbook's.
    #[must_use]
    pub fn document_of(&self, document: DocumentId) -> Option<Document> {
        lock(&self.state).documents.get(&document).map(|hosted| hosted.document.clone())
    }

    /// The kernel session that runs submitted commands.
    #[must_use]
    pub fn kernel_session(&self) -> KernelSessionId {
        lock(&self.state).kernel
    }

    /// The one workspace.
    #[must_use]
    pub fn workspace(&self) -> Workspace {
        lock(&self.state).workspace.clone()
    }

    /// The workspace's settings.
    #[must_use]
    pub fn settings(&self) -> WorkspaceSettings {
        lock(&self.state).settings
    }

    /// Every surface: the first one and those of imported runbooks.
    #[must_use]
    pub fn surfaces(&self) -> Vec<Surface> {
        lock(&self.state).surfaces.values().cloned().collect()
    }

    /// Every profile, and the default.
    #[must_use]
    pub fn profiles(&self) -> (Vec<Profile>, Option<ProfileId>) {
        let state = lock(&self.state);
        (state.profiles.values().cloned().collect(), state.default_profile)
    }

    /// Changes the first surface's document with one of its operations and sends the delta to
    /// every subscriber.
    pub fn change(
        &self,
        operation: impl FnOnce(&mut Document) -> Result<Delta, DocumentError>,
    ) -> Result<Delta, DocumentError> {
        let mut state = lock(&self.state);
        let primary = state.primary;
        state.change(primary, operation)
    }

    /// [`NotebookDaemon::change`] for another document.
    pub fn change_document(
        &self,
        document: DocumentId,
        operation: impl FnOnce(&mut Document) -> Result<Delta, DocumentError>,
    ) -> Result<Delta, DocumentError> {
        lock(&self.state).change(document, operation)
    }

    /// Ends a run the way the kernel would: started (if it was queued) with the next execution
    /// number, then finished with `status`. Batches follow their rule (client.md "Run
    /// batches"): when it stops one, its later runs that never started are withdrawn, each with
    /// a delta. Returns the runs withdrawn.
    pub fn finish_run(&self, run: RunId, status: RunStatus) -> Result<Vec<RunId>, DocumentError> {
        let mut state = lock(&self.state);
        let document = state.document_of_run(run).ok_or(DocumentError::RunNotFound(run))?;
        let at = now();
        let held = &state.hosted(document).document;
        let queued =
            held.run(run).filter(|r| r.status == RunStatus::Queued).map(|r| r.kernel_session);
        if let Some(kernel) = queued {
            // The next execution number of its kernel session (spec §3.6).
            let number = held
                .runs()
                .filter(|r| r.kernel_session == kernel)
                .filter_map(|r| r.execution_number)
                .max()
                .unwrap_or(0)
                + 1;
            state.change(document, |doc| doc.start_run(run, number, at, None, true, 0))?;
        }
        state.change(document, |doc| doc.finish_run(run, status, at, None, false))?;
        let mut withdrawn = Vec::new();
        for later in state.batch_finished(run, status) {
            let queued = state
                .hosted(document)
                .document
                .run(later)
                .is_some_and(|r| r.status == RunStatus::Queued);
            if queued {
                state.change(document, |doc| doc.remove_run(later))?;
                withdrawn.push(later);
            }
        }
        Ok(withdrawn)
    }

    /// Appends lines to the output of a running run or an unsealed output cell: the lines
    /// become fetchable and the grown size goes to every subscriber as a delta.
    pub fn append_output(
        &self,
        source: OutputSource,
        lines: Vec<LogicalLine>,
    ) -> Result<Delta, DocumentError> {
        let mut state = lock(&self.state);
        let old = state.output_size(source).ok_or(DocumentError::OutputChange(source))?;
        let size = OutputSize {
            lines: old.lines + lines.len() as u64,
            bytes: old.bytes + lines.iter().map(|l| l.text.text().len() as u64).sum::<u64>(),
            longest_line_cells: lines
                .iter()
                .map(|l| u64::from(l.cells))
                .fold(old.longest_line_cells, u64::max),
            first_line: old.first_line,
            removed: old.removed,
        };
        let document = match source {
            OutputSource::Run(run) => state.document_of_run(run),
            OutputSource::Cell(cell) => state
                .documents
                .iter()
                .find_map(|(id, hosted)| hosted.document.cell(cell).map(|_| *id)),
        }
        .ok_or(DocumentError::OutputChange(source))?;
        let delta = state.change(document, |doc| doc.grow_output(source, size))?;
        state.lines.entry(source).or_default().extend(lines);
        Ok(delta)
    }

    /// Attaches a typed output item to a started run or an `Output` cell of the kernel session
    /// its provenance names (client protocol 2.3): the descriptor goes to the subscribers as a
    /// delta, after those that made room for it by removing the oldest items
    /// (`Document::add_item`), whose contents go too; `content` is what `fetch_item` and an item
    /// search answer from. Returns the deltas in order.
    pub fn add_item(
        &self,
        item: OutputItem,
        content: ItemContent,
    ) -> Result<Vec<Delta>, DocumentError> {
        let mut state = lock(&self.state);
        let document = match item.target {
            OutputSource::Run(run) => state.document_of_run(run),
            OutputSource::Cell(cell) => state
                .documents
                .iter()
                .find_map(|(id, hosted)| hosted.document.cell(cell).map(|_| *id)),
        }
        .ok_or(DocumentError::OutputChange(item.target))?;
        let id = item.id;
        let deltas = state.change_all(document, |doc| doc.add_item(item))?;
        state.items.insert(id, content);
        Ok(deltas)
    }

    /// Stores an asset's bytes for `fetch_asset`.
    pub fn add_asset(&self, asset: AssetId, bytes: Vec<u8>) {
        lock(&self.state).assets.insert(asset, bytes);
    }

    /// What the next `detect_profiles` finds: new profiles are added, known ones with another
    /// launch are changed.
    pub fn set_detected_profiles(&self, profiles: Vec<Profile>) {
        lock(&self.state).detected = profiles;
    }

    /// Applies a session host's screen update to a run's live screen (a reset creates it) and
    /// sends it to the run's watchers as it is.
    pub fn screen(&self, update: &ScreenUpdate) -> Result<(), ScreenError> {
        let mut state = lock(&self.state);
        let screen = state.screens.entry(update.run).or_insert_with(|| Screen::new(update.size));
        if update.reset {
            *screen = Screen::new(update.size);
        }
        screen.apply(update)?;
        let watchers = state.screen_watchers.get(&update.run).cloned().unwrap_or_default();
        state.push(watchers, &Answer::Screen(update.into()));
        Ok(())
    }

    /// The run is no longer live: its watchers get `unsubscribed` (`FINISHED`).
    pub fn end_screen(&self, run: RunId) {
        let mut state = lock(&self.state);
        state.screens.remove(&run);
        let watchers = state.screen_watchers.remove(&run).unwrap_or_default();
        let notice = pb::Unsubscribed {
            target: Some(pb::unsubscribed::Target::ScreenRun(run.to_wire())),
            reason: pb::UnsubscribedReason::Finished.into(),
        };
        state.push(watchers, &Answer::Unsubscribed(notice));
    }

    /// Adds or changes a kernel session and sends it to the subscribers of kernel session
    /// status, each with its own view of the last input.
    pub fn kernel_session_changed(&self, info: KernelSessionInfo) {
        let mut state = lock(&self.state);
        state.kernel_changed(&info);
        state.kernel_sessions.insert(info.id, info);
    }

    /// The daemon no longer holds a kernel session (a deleted surface's): the subscribers of
    /// client protocol 2.3 get `kernel_session_removed`.
    pub fn remove_kernel_session(&self, kernel_session: KernelSessionId) {
        let mut state = lock(&self.state);
        state.kernel_sessions.remove(&kernel_session);
        state.inputs_seen.remove(&kernel_session);
        let removed = Answer::KernelSessionRemoved(pb::KernelSessionRemoved {
            kernel_session: kernel_session.to_wire(),
        });
        // `send` keeps it from subscribers below 2.3.
        state.push(state.kernel_subscribers.clone(), &removed);
    }

    /// The answer to every `complete` from now on.
    pub fn set_completions(&self, completions: Completions) {
        lock(&self.state).completions = completions;
    }

    /// How the next inputs to a running run are answered, in turn: `true` refuses one with
    /// `BUSY` (the session's input is backed up), `false` accepts it. Then every one is
    /// accepted again.
    pub fn busy_inputs(&self, answers: &[bool]) {
        lock(&self.state).busy_inputs.extend(answers.iter().copied());
    }

    /// A program of `kernel_session` asked to write the clipboard: handled as the daemon does
    /// under the workspace's setting (default Ask; client.md "Clipboard", `ClipboardSession`).
    /// The first write asks the subscribers of client protocol 2.2; later ones wait or follow
    /// the verdict.
    pub fn clipboard_write(&self, kernel_session: KernelSessionId, write: ClipboardWrite) {
        let mut state = lock(&self.state);
        let can_ask = !state.clipboard_clients().is_empty();
        let policy = state.settings.clipboard;
        let actions = state
            .clipboards
            .entry(kernel_session)
            .or_default()
            .session
            .write(policy, write, can_ask);
        state.clipboard_actions(kernel_session, actions);
    }

    /// The verdict on `kernel_session`'s OSC 52 writes.
    #[must_use]
    pub fn clipboard_verdict(&self, kernel_session: KernelSessionId) -> ClipboardVerdict {
        let state = lock(&self.state);
        state
            .clipboards
            .get(&kernel_session)
            .map_or_else(ClipboardVerdict::default, |c| c.session.verdict())
    }

    /// Makes the surface ephemeral (spec §10.5) or not: a search of it is then answered
    /// unsearchable.
    pub fn set_ephemeral(&self, ephemeral: bool) {
        lock(&self.state).ephemeral = ephemeral;
    }

    /// Adds an entry to the history that `query_history` answers from.
    pub fn add_history(&self, entry: HistoryEntry) {
        lock(&self.state).history.push(entry);
    }

    /// Every request received after a handshake, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<pb::ClientMessage> {
        lock(&self.state).requests.clone()
    }

    /// Every input event accepted (refused ones left out), with its run, in order.
    #[must_use]
    pub fn accepted_inputs(&self) -> Vec<(RunId, InputEvent)> {
        lock(&self.state).accepted.clone()
    }

    /// Every input event received, refused ones too, with its run, in order.
    #[must_use]
    pub fn inputs(&self) -> Vec<(RunId, InputEvent)> {
        lock(&self.state)
            .requests
            .iter()
            .filter_map(|message| match &message.body {
                Some(Request::Input(input)) => Some((
                    RunId::from_wire(&input.run).ok()?,
                    InputEvent::try_from(input.event.clone()?).ok()?,
                )),
                _ => None,
            })
            .collect()
    }

    /// Closes every connection, as a daemon that went away would; the clients see
    /// `Disconnected`. The state stays, so a client that connects again can resume.
    pub fn disconnect_all(&self) {
        for peer in lock(&self.state).peers.values() {
            peer.close.notify_one();
        }
    }
}

impl Drop for NotebookDaemon {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
