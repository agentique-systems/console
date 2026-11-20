//! A stand-in daemon that serves one notebook surface the way `consoled` does (spec §7.3,
//! §7.4), for tests of clients such as the GUI.
//!
//! The test owns the state: it changes the document ([`NotebookDaemon::change`]), appends
//! output lines, updates live screens and kernel session status, and sets the answers of
//! completion and history; subscribed clients receive the deltas, screen updates, and status
//! as stream messages. `search` is answered from the document and the lines appended, with
//! `console_domain::search`; OSC 52 writes ([`NotebookDaemon::clipboard_write`]) and
//! `decide_clipboard` as the daemon handles them under the default setting, with
//! `console_domain::clipboard::ClipboardSession`. Requests are checked as the daemon checks them
//! (`console_protocol::client::check_request`) and recorded ([`NotebookDaemon::requests`]).
//!
//! It is a model of the protocol, not of the daemon: it never coalesces or holds back stream
//! messages, keeps every delta for `resume_after`, treats every client as the size authority,
//! and accepts input for any running run of its document.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use console_domain::clipboard::{
    ClipboardAction, ClipboardPolicy, ClipboardRequest, ClipboardSession, ClipboardVerdict,
    ClipboardWrite,
};
use console_domain::completion::{CompletionRequest, Completions, KernelCompletion};
use console_domain::document::{Cell, CellKind, Delta, Document, DocumentChange, DocumentError};
use console_domain::history::{HistoryEntry, HistoryQuery};
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelSessionInfo, TerminalSize};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::screen::{Screen, ScreenError, ScreenUpdate};
use console_domain::search::{
    SearchPage, SearchPosition, SearchRequest, SearchScope, comes_after, page_limit,
};
use console_platform::ipc::{Connection, FrameReader, Listener};
use console_protocol::client::{
    self, ACCEPTED_KINDS, CURRENT, ClipboardSettled, DAEMON_SUPPORTED, pb,
};
use console_protocol::common::convert::{id, optional_id};
use console_protocol::common::handshake::{ClientKind, DaemonInstanceId, accept_hello, hello_ack};
use console_protocol::common::{
    ConvertError, ErrorCode, RemoteError, STREAM_TARGET_LEN, WireId, codec, pb as common_pb,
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section leaves the state consistent.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refuse(code: ErrorCode, why: &str) -> RemoteError {
    RemoteError::new(code, why)
}

fn unsupported(why: &str) -> RemoteError {
    refuse(ErrorCode::Unsupported, why)
}

fn document_error(error: &DocumentError) -> RemoteError {
    let code = match error {
        DocumentError::StaleRevision { .. } => ErrorCode::StaleRevision,
        DocumentError::CellNotFound(_) | DocumentError::RunNotFound(_) => ErrorCode::NotFound,
        DocumentError::TooManyRuns(_) => ErrorCode::QuotaExceeded,
        _ => ErrorCode::Busy,
    };
    refuse(code, "the document refuses the change")
}

/// One connection.
struct Peer {
    frames: mpsc::UnboundedSender<pb::ServerMessage>,
    close: Arc<Notify>,
    /// The client protocol version it negotiated, once its handshake is done.
    version: Option<ProtocolVersion>,
}

/// A kernel session's OSC 52 writes: the daemon's state, the clients its open question went
/// to, the question's write, and the one client that writes (client.md "Clipboard").
#[derive(Default)]
struct Clipboard {
    session: ClipboardSession,
    asked: BTreeSet<u64>,
    question: Option<ClipboardWrite>,
    writer: Option<u64>,
}

/// Everything the stand-in holds.
struct State {
    channel: Channel,
    instance: DaemonInstanceId,
    document: Document,
    kernel: KernelSessionId,
    /// Every delta, from sequence number 1.
    deltas: Vec<Delta>,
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
    document_subscribers: BTreeSet<u64>,
    screen_watchers: BTreeMap<RunId, BTreeSet<u64>>,
    kernel_subscribers: BTreeSet<u64>,
    /// The OSC 52 writes of each kernel session (client.md "Clipboard").
    clipboards: BTreeMap<KernelSessionId, Clipboard>,
    /// The surface is ephemeral: searches of it are answered unsearchable.
    ephemeral: bool,
}

impl State {
    fn send(&self, peer: u64, message: pb::ServerMessage) {
        if let Some(peer) = self.peers.get(&peer) {
            let _ = peer.frames.send(message);
        }
    }

    fn push(&self, peers: impl IntoIterator<Item = u64>, body: &Answer) {
        for peer in peers {
            self.send(peer, frame(0, body.clone()));
        }
    }

    fn publish(&mut self, delta: Delta) {
        if let Ok(wire) = pb::DocumentDelta::try_from(&delta) {
            self.push(self.document_subscribers.clone(), &Answer::Delta(wire));
        }
        self.deltas.push(delta);
    }

    fn leave(&mut self, peer: u64) {
        self.peers.remove(&peer);
        self.document_subscribers.remove(&peer);
        self.kernel_subscribers.remove(&peer);
        for watchers in self.screen_watchers.values_mut() {
            watchers.remove(&peer);
        }
        // The writer's allow leaves with it: the session asks again. A question whose every
        // asked client is gone closes (the host would be told).
        for clipboard in self.clipboards.values_mut() {
            if clipboard.writer == Some(peer) {
                *clipboard = Clipboard::default();
            } else if clipboard.asked.remove(&peer) && clipboard.asked.is_empty() {
                clipboard.question = None;
                clipboard.session.abandon();
            }
        }
    }

    /// The document's subscribers that speak client protocol 2.2 or later: the clients a
    /// clipboard write may go to.
    fn clipboard_clients(&self) -> BTreeSet<u64> {
        let speaks = |peer: &u64| {
            self.peers.get(peer).and_then(|p| p.version).is_some_and(|v| v >= client::V2_2)
        };
        self.document_subscribers.iter().copied().filter(speaks).collect()
    }

    /// Carries out what the daemon's clipboard state says for `kernel`: questions go to the 2.2
    /// subscribers, a question's settlement only to the clients it asked, writes only to the
    /// one writer (under the setting Allow, the first 2.2 subscriber). Nothing goes to a host
    /// (the stand-in has none).
    fn clipboard_actions(&mut self, kernel: KernelSessionId, actions: Vec<ClipboardAction>) {
        let surface = self.document.surface();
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
                    self.push(asked.clone(), &request(write.clone(), true));
                    let state = self.clipboards.entry(kernel).or_default();
                    state.asked = asked;
                    state.question = Some(write);
                }
                ClipboardAction::Settle(verdict) => {
                    let state = self.clipboards.entry(kernel).or_default();
                    state.question = None;
                    let asked = std::mem::take(&mut state.asked);
                    let settled = ClipboardSettled { kernel_session: kernel, verdict };
                    self.push(asked, &Answer::ClipboardSettled((&settled).into()));
                }
                ClipboardAction::TellHost(_) => {}
            }
        }
    }

    fn output_size(&self, source: OutputSource) -> Option<OutputSize> {
        match source {
            OutputSource::Run(run) => self.document.run(run).map(|r| r.output),
            OutputSource::Cell(cell) => {
                self.document.cell(cell).and_then(|c| c.output()).map(|o| o.output)
            }
        }
    }

    /// One page of a search (client.md "Search"): every match in the lines still kept of the
    /// output streams in scope, in the order of [`SearchPosition`], cut at the page's limit.
    fn search(&self, request: &SearchRequest) -> Result<SearchPage, RemoteError> {
        let cells: Vec<&Cell> = match request.scope {
            SearchScope::Cell(cell) => {
                vec![
                    self.document
                        .cell(cell)
                        .ok_or_else(|| refuse(ErrorCode::NotFound, "no such cell"))?,
                ]
            }
            SearchScope::Surface(surface) if surface == self.document.surface() => {
                self.document.cells().iter().collect()
            }
            SearchScope::Surface(_) => return Err(refuse(ErrorCode::NotFound, "no such surface")),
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

    /// Handles one frame of `peer`: its answer, then the stream messages it starts.
    fn handle(&mut self, peer: u64, message: pb::ClientMessage) {
        let request_id = message.request_id;
        if let Some(Request::Hello(hello)) = &message.body {
            let answer = match accept_hello(hello, DAEMON_SUPPORTED, ACCEPTED_KINDS) {
                Ok(accepted) => {
                    if let Some(entry) = self.peers.get_mut(&peer) {
                        entry.version = Some(accepted.negotiated);
                    }
                    Answer::HelloAck(hello_ack(
                        &accepted,
                        "fake",
                        &[],
                        &self.channel,
                        self.instance,
                    ))
                }
                Err(error) => Answer::Error(unsupported(&error.to_string()).into()),
            };
            self.send(peer, frame(request_id, answer));
            return;
        }
        if let Err(error) = client::check_request(&message, CURRENT) {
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

    /// The answer to one checked request; `streams` gets what follows it for this peer.
    fn answer(
        &mut self,
        peer: u64,
        body: Request,
        streams: &mut Vec<Answer>,
    ) -> Result<Answer, RemoteError> {
        let malformed = |error: ConvertError| unsupported(&error.to_string());
        let done = Answer::Done(pb::Done {});
        Ok(match body {
            Request::SubscribeDocument(subscribe) => {
                let document: DocumentId =
                    id("document", &subscribe.document).map_err(malformed)?;
                if document != self.document.id() {
                    return Err(refuse(ErrorCode::NotFound, "no such document"));
                }
                self.document_subscribers.insert(peer);
                let seq = self.document.seq();
                match subscribe.resume_after.filter(|after| *after <= seq) {
                    Some(after) => {
                        for delta in self.deltas.iter().filter(|d| d.seq > after) {
                            let wire = pb::DocumentDelta::try_from(delta).map_err(malformed)?;
                            streams.push(Answer::Delta(wire));
                        }
                        Answer::DocumentSubscribed(pb::DocumentSubscribed {
                            snapshot: false,
                            seq: after,
                        })
                    }
                    None => {
                        let pages =
                            client::snapshot_pages(&self.document.snapshot(), STREAM_TARGET_LEN)
                                .map_err(malformed)?;
                        streams.extend(pages.into_iter().map(Answer::SnapshotPage));
                        Answer::DocumentSubscribed(pb::DocumentSubscribed { snapshot: true, seq })
                    }
                }
            }
            Request::UnsubscribeDocument(_) => {
                self.document_subscribers.remove(&peer);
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
                let delta = self
                    .document
                    .append_command(
                        CellId::new(),
                        RunId::new(),
                        self.kernel,
                        submit.text,
                        RunOrigin::User,
                    )
                    .map_err(|e| document_error(&e))?;
                let run = delta.changes.iter().find_map(|change| match change {
                    DocumentChange::RunUpdated(run) => Some(run.clone()),
                    _ => None,
                });
                self.publish(delta);
                let run = run.ok_or_else(|| refuse(ErrorCode::Internal, "no run"))?;
                Answer::Run(common_pb::Run::try_from(&run).map_err(malformed)?)
            }
            Request::InterruptRun(_) => done,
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
                    let info = common_pb::KernelSessionInfo::try_from(info).map_err(malformed)?;
                    streams.push(Answer::KernelSessionChanged(pb::KernelSessionChanged {
                        kernel_session: Some(info),
                    }));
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
                InputEvent::try_from(event).map_err(malformed)?;
                if self.document.run(run).is_none_or(|r| r.status != RunStatus::Running) {
                    return Err(refuse(ErrorCode::Busy, "the run is not running"));
                }
                if self.busy_inputs.pop_front() == Some(true) {
                    return Err(refuse(ErrorCode::Busy, "the input is backed up"));
                }
                self.input_seq += 1;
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
                let (verdict, mut actions) = state.session.answer(decide.allow);
                if verdict == ClipboardVerdict::Allow && !actions.is_empty() {
                    // One writer per machine: the client that allowed.
                    state.writer = Some(peer);
                    let held = actions.iter().any(|a| matches!(a, ClipboardAction::Deliver(_)));
                    if let Some(asked) = state.question.take().filter(|_| !held) {
                        actions.insert(0, ClipboardAction::Deliver(asked));
                    }
                }
                self.clipboard_actions(kernel, actions);
                let settled = ClipboardSettled { kernel_session: kernel, verdict };
                Answer::ClipboardDecided((&settled).into())
            }
            Request::Search(search) => {
                let request = SearchRequest::try_from(&search).map_err(malformed)?;
                Answer::SearchResults((&self.search(&request)?).into())
            }
            Request::DaemonStatus(_) => Answer::DaemonStatus(pb::DaemonStatusReply {
                daemon_version: "fake".into(),
                channel: self.channel.as_str().to_owned(),
                instance_id: self.instance.to_bytes().to_vec(),
                uptime_ms: 1,
                clients: u32::try_from(self.peers.len()).unwrap_or(u32::MAX),
                kernel_sessions: 1,
            }),
            _ => return Err(unsupported("the stand-in daemon does not serve this request")),
        })
    }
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

/// A stand-in daemon that serves one notebook surface; see the module documentation. Dropping
/// it stops it and closes every connection.
pub struct NotebookDaemon {
    channel: Channel,
    state: Arc<Mutex<State>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NotebookDaemon {
    /// Serves a new, empty document of a new surface, with a kernel session for submitted
    /// commands, on a channel of its own (`tag` names it), as a new daemon instance.
    #[must_use]
    pub fn start(tag: &str) -> NotebookDaemon {
        let channel = unique_channel(tag);
        let state = Arc::new(Mutex::new(State {
            channel: channel.clone(),
            instance: DaemonInstanceId::new(),
            document: Document::new(DocumentId::new(), SurfaceId::new()),
            kernel: KernelSessionId::new(),
            deltas: Vec::new(),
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
            document_subscribers: BTreeSet::new(),
            screen_watchers: BTreeMap::new(),
            kernel_subscribers: BTreeSet::new(),
            clipboards: BTreeMap::new(),
            ephemeral: false,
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

    /// The document as it is now.
    #[must_use]
    pub fn document(&self) -> Document {
        lock(&self.state).document.clone()
    }

    /// The kernel session that runs submitted commands.
    #[must_use]
    pub fn kernel_session(&self) -> KernelSessionId {
        lock(&self.state).kernel
    }

    /// Changes the document with one of its operations and sends the delta to every
    /// subscriber.
    pub fn change(
        &self,
        operation: impl FnOnce(&mut Document) -> Result<Delta, DocumentError>,
    ) -> Result<Delta, DocumentError> {
        let mut state = lock(&self.state);
        let delta = operation(&mut state.document)?;
        state.publish(delta.clone());
        Ok(delta)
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
        };
        let delta = state.document.grow_output(source, size)?;
        state.lines.entry(source).or_default().extend(lines);
        state.publish(delta.clone());
        Ok(delta)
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
    /// status.
    pub fn kernel_session_changed(&self, info: KernelSessionInfo) {
        let mut state = lock(&self.state);
        if let Ok(wire) = common_pb::KernelSessionInfo::try_from(&info) {
            let changed = pb::KernelSessionChanged { kernel_session: Some(wire) };
            state.push(state.kernel_subscribers.clone(), &Answer::KernelSessionChanged(changed));
        }
        state.kernel_sessions.insert(info.id, info);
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
    /// under the default setting, Ask (client.md "Clipboard", `ClipboardSession`). The first
    /// write asks the subscribers of client protocol 2.2; later ones wait or follow the verdict.
    pub fn clipboard_write(&self, kernel_session: KernelSessionId, write: ClipboardWrite) {
        let mut state = lock(&self.state);
        let can_ask = !state.clipboard_clients().is_empty();
        let actions = state.clipboards.entry(kernel_session).or_default().session.write(
            ClipboardPolicy::Ask,
            write,
            can_ask,
        );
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

    /// Every input event received, with its run, in order.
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
