//! The link of a real connection (spec §7.3–§7.6): it finds where the window's surface is
//! placed, carries the window's [`DaemonRequest`]s to the daemon through `console-client`'s typed
//! API, and turns what arrives on the connection's event stream into [`DaemonEvent`]s.
//!
//! `console-client` is blocking, so a connection has three threads, none of which polls:
//!
//! * **events** blocks in the client's event receiver and decodes each stream message
//!   ([`StreamMessage::decode`]); it assembles the pages of a document snapshot.
//! * **requests** blocks in the window's request queue and performs each request in order;
//!   answers that carry something (fetched lines, completions, history) and failures become
//!   events.
//! * **input** performs input events and resizes, in order, on their own thread, so that a key
//!   never waits behind a fetch or a history page (spec §4.6). Input is numbered on the
//!   connection's own stream by the client library (client protocol 2.1), and the later parts of
//!   a paste are sent again after the daemon's `BUSY` (`PASTE_RETRY_PAUSES`).
//!
//! When the window drops the link and the request queue, the request threads end and drop their
//! clients, the connection closes, and the events thread ends with it. Nothing here stops the
//! daemon or ends anything in it (spec §3.10).
//!
//! # Where the surface is (spec §2.2, §18 Scenario A)
//!
//! A GUI's first connection to a daemon without a workspace makes the daemon create the default
//! one: a workspace, its view, one pane, a notebook surface, and that surface's kernel. The link
//! shows the first pane of the first open view of the first workspace (IDs are UUIDv7, so the
//! first is the oldest), with the pane's draft, scroll anchor, and follow mode.
//!
//! # Subscriptions the link keeps itself
//!
//! Kernel session status is subscribed when the connection opens; if the daemon ever ends that
//! subscription, the link ends the connection and the window connects again, which subscribes
//! everything afresh.

use std::sync::mpsc;

use console_client::{
    Answer, Client, ClientError, ClientEvent, DisconnectReason, EventReceiver, PASTE_RETRY_PAUSES,
    Request, StreamMessage, Subscription,
};
use console_domain::ids::{DocumentId, RunId, SurfaceId, ViewId};
use console_domain::input::InputEvent;
use console_domain::workspace::{Pane, Surface, View, Workspace};
use console_protocol::client::{SnapshotAssembler, pb};
use console_protocol::common::convert::id;
use console_protocol::common::{ConvertError, ErrorCode, WireId, pb as common_pb};

use super::link::{
    Connected, DaemonEvent, DaemonIdentity, DaemonRequest, Link, LinkFuture, OutputLines,
    Placement, RequestKind,
};

/// Events the link holds for the window at most before its threads wait (spec §6.5): the
/// window's own queue is behind it.
const EVENT_QUEUE: usize = 1024;

/// Requests the input thread holds at most before the request thread waits.
const INPUT_QUEUE: usize = 4096;

/// An event for the window, or why the connection ended.
type Sent = Result<DaemonEvent, String>;

/// How the placement of a connection is found: [`find_placement`], or a fixed one in tests.
pub(super) type FindPlacement =
    Box<dyn FnOnce(&Client) -> Result<Option<Placement>, ClientError> + Send>;

/// One connection, wrapped for the connection worker.
pub(super) struct ServingLink {
    /// Held for as long as the connection is wanted.
    _client: Client,
    events: async_channel::Receiver<Sent>,
}

impl Link for ServingLink {
    fn next(&mut self) -> LinkFuture<'_, Result<DaemonEvent, String>> {
        Box::pin(async move {
            match self.events.recv().await {
                Ok(sent) => sent,
                Err(_) => Err("the connection's threads ended".to_owned()),
            }
        })
    }
}

/// Wraps a connected client: finds the placement, subscribes kernel status, and starts the
/// connection's threads. Blocking: runs on the connect helper thread.
///
/// # Errors
///
/// A text when the placement cannot be read, kernel status cannot be subscribed, or a thread
/// cannot be started; the worker then connects again later.
pub(super) fn attach(client: Client, find: FindPlacement) -> Result<Connected, String> {
    let info = client.daemon();
    let daemon =
        DaemonIdentity { version: info.version.clone(), instance: info.instance.to_bytes() };
    // The receiver exists before any subscription: nothing that follows one is missed.
    let source = client.events();
    let placement =
        find(&client).map_err(|error| format!("cannot find the notebook to show: {error}"))?;
    client
        .subscribe_kernel_sessions()
        .map_err(|error| format!("cannot subscribe to kernel status: {error}"))?;

    let (sink, events) = async_channel::bounded(EVENT_QUEUE);
    // The first event of every connection (`DaemonEvent::Placement`); the queue is empty.
    let _ = sink.try_send(Ok(DaemonEvent::Placement(placement)));
    let (requests, incoming) = async_channel::bounded(super::worker::MESSAGE_QUEUE);
    let (input, input_queue) = mpsc::sync_channel(INPUT_QUEUE);

    let spawn = |name: &str, work: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(work)
            .map(drop)
            .map_err(|error| format!("cannot start the {name} thread: {error}"))
    };
    let events_sink = sink.clone();
    spawn("console-ui-events", Box::new(move || pump_events(&source, &events_sink)))?;
    let (input_client, input_sink) = (client.clone(), sink.clone());
    spawn(
        "console-ui-input",
        Box::new(move || {
            while let Ok(request) = input_queue.recv() {
                if let Some(event) = perform(&input_client, request)
                    && input_sink.send_blocking(Ok(event)).is_err()
                {
                    break;
                }
            }
        }),
    )?;
    let request_client = client.clone();
    spawn(
        "console-ui-requests",
        Box::new(move || {
            while let Ok(request) = incoming.recv_blocking() {
                if matches!(request, DaemonRequest::Input { .. } | DaemonRequest::Resize { .. }) {
                    if input.send(request).is_err() {
                        break;
                    }
                    continue;
                }
                if let Some(event) = perform(&request_client, request)
                    && sink.send_blocking(Ok(event)).is_err()
                {
                    break;
                }
            }
        }),
    )?;
    Ok(Connected { daemon, link: Box::new(ServingLink { _client: client, events }), requests })
}

/// Performs one request; what the window must hear about it, if anything.
fn perform(client: &Client, request: DaemonRequest) -> Option<DaemonEvent> {
    let failed = |request: RequestKind, error: ClientError| {
        Some(DaemonEvent::Failed { request, error: error.to_string() })
    };
    match request {
        DaemonRequest::SubscribeDocument { document, resume_after } => {
            // What follows arrives on the event stream: snapshot pages, or the deltas after
            // `resume_after`.
            client
                .subscribe_document(document, resume_after)
                .err()
                .and_then(|error| failed(RequestKind::SubscribeDocument(document), error))
        }
        DaemonRequest::SubscribeScreen(run) => client
            .subscribe_screen(run)
            .err()
            .and_then(|error| failed(RequestKind::SubscribeScreen(run), error)),
        DaemonRequest::UnsubscribeScreen(run) => {
            if let Err(error) = client.unsubscribe_screen(run) {
                tracing::debug!(%error, "unsubscribing a screen failed");
            }
            None
        }
        DaemonRequest::Fetch { source, first_line, max_lines } => {
            match client.fetch_output(source, first_line, max_lines) {
                Ok(lines) => Some(DaemonEvent::Lines(OutputLines {
                    source: lines.source,
                    first_line: lines.first_line,
                    lines: lines.lines,
                    size: lines.size,
                })),
                Err(error) => failed(RequestKind::Fetch { source, first_line }, error),
            }
        }
        DaemonRequest::RunAgain { document, cell, revision } => {
            let run = pb::RunCell {
                document: document.to_wire(),
                cell: cell.to_wire(),
                expected_revision: revision,
            };
            client
                .request(Request::RunCell(run))
                .err()
                .and_then(|e| failed(RequestKind::Document, e))
        }
        DaemonRequest::Interrupt { document, run } => client
            .interrupt_run(document, run)
            .err()
            .and_then(|error| failed(RequestKind::Document, error)),
        DaemonRequest::Submit { document, text } => client
            .submit_command(document, &text)
            .err()
            .and_then(|error| failed(RequestKind::Submit, error)),
        DaemonRequest::Input { run, event } => {
            input(client, run, &event).err().and_then(|e| failed(RequestKind::Input(run), e))
        }
        DaemonRequest::SetPaneState { view, pane, scroll, follow, draft } => {
            let state = pb::SetPaneState {
                view: view.to_wire(),
                pane: pane.to_wire(),
                scroll: scroll
                    .map(|at| common_pb::ScrollAnchor { cell: at.cell.to_wire(), line: at.line }),
                follow,
                draft,
            };
            client
                .request(Request::SetPaneState(state))
                .err()
                .and_then(|error| failed(RequestKind::PaneState, error))
        }
        DaemonRequest::Resize { kernel, size, claim } => {
            if let Err(error) = client.resize(kernel, size, claim) {
                tracing::debug!(%error, "a resize was refused");
            }
            None
        }
        DaemonRequest::Complete { id, surface, request } => {
            // The daemon's default deadline (spec §4.8).
            match client.complete(surface, &request, 0) {
                Ok(completions) => Some(DaemonEvent::Completions { id, completions }),
                Err(error) => failed(RequestKind::Complete(id), error),
            }
        }
        DaemonRequest::QueryHistory { id, query, after, limit } => {
            match client.query_history(&query, after, limit) {
                Ok(page) => {
                    Some(DaemonEvent::History { id, entries: page.entries, more: page.more })
                }
                Err(error) => failed(RequestKind::History(id), error),
            }
        }
    }
}

/// Sends one input event. A later part of a paste that the daemon refuses with `BUSY` (the
/// session's input is backed up) is sent again after a pause, so that the open paste completes
/// (client.md "Paste"); anything else is sent once.
fn input(client: &Client, run: RunId, event: &InputEvent) -> Result<(), ClientError> {
    let continues_paste = matches!(event, InputEvent::Paste(part) if !part.first);
    let mut pauses = PASTE_RETRY_PAUSES.iter();
    loop {
        match client.input(run, event) {
            Ok(_) => return Ok(()),
            Err(error) if continues_paste && error.code() == Some(ErrorCode::Busy) => {
                match pauses.next() {
                    Some(pause) => std::thread::sleep(*pause),
                    None => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// Reads the connection's events until it ends, decoding stream messages into
/// [`DaemonEvent`]s, and says why it ended. Blocks in the receiver: no polling.
fn pump_events(source: &EventReceiver, sink: &async_channel::Sender<Sent>) {
    let mut snapshot = SnapshotAssembler::new();
    let reason = loop {
        let answer = match source.recv() {
            Ok(ClientEvent::Stream(answer)) => answer,
            Ok(ClientEvent::Disconnected(reason)) => {
                break match reason {
                    DisconnectReason::Remote => "the daemon closed the connection".to_owned(),
                    DisconnectReason::Local => "the connection was closed".to_owned(),
                    DisconnectReason::Error(error) => error,
                };
            }
            // The client closed this receiver because it fell too far behind.
            Err(_) => break "the event stream fell behind and was closed".to_owned(),
        };
        let event = match translate(*answer, &mut snapshot) {
            Translated::Event(event) => *event,
            Translated::Nothing => continue,
            Translated::End(reason) => break reason,
        };
        if sink.send_blocking(Ok(event)).is_err() {
            // The window is gone.
            return;
        }
    };
    // Fails only once the window is gone.
    let _ = sink.send_blocking(Err(reason));
}

/// What one stream message means for the window.
#[derive(Debug, PartialEq)]
enum Translated {
    Event(Box<DaemonEvent>),
    Nothing,
    /// The connection must end (and the window connect again).
    End(String),
}

/// Turns one stream message into what the window hears.
fn translate(answer: Answer, snapshot: &mut SnapshotAssembler) -> Translated {
    let message = match StreamMessage::decode(answer) {
        Ok(message) => message,
        Err(error) => {
            // A screen waits for its next reset, and an update that does not apply makes the
            // window subscribe again; a broken delta or page is caught where it is used.
            tracing::debug!(%error, "a stream message does not decode");
            return Translated::Nothing;
        }
    };
    match message {
        StreamMessage::SnapshotPage(page) => {
            let document: Option<DocumentId> = id("document", &page.document).ok();
            if page.page == 0 {
                // A new snapshot: whatever an earlier subscription left is void.
                *snapshot = SnapshotAssembler::new();
            }
            match snapshot.push(page) {
                Ok(Some(whole)) => Translated::Event(Box::new(DaemonEvent::Snapshot(whole))),
                Ok(None) => Translated::Nothing,
                Err(error) => {
                    tracing::debug!(%error, "a snapshot page does not fit; subscribing again");
                    *snapshot = SnapshotAssembler::new();
                    document.map_or(Translated::Nothing, |document| {
                        Translated::Event(Box::new(DaemonEvent::DocumentEnded(document)))
                    })
                }
            }
        }
        StreamMessage::Delta(delta) => Translated::Event(Box::new(DaemonEvent::Delta(delta))),
        StreamMessage::Screen(update) => Translated::Event(Box::new(DaemonEvent::Screen(update))),
        StreamMessage::KernelSession(info) => {
            Translated::Event(Box::new(DaemonEvent::Kernel(*info)))
        }
        StreamMessage::Unsubscribed(ended) => match ended.subscription {
            // Fell behind or deleted: the window subscribes again, resuming (M1-07).
            Subscription::Document(document) => {
                Translated::Event(Box::new(DaemonEvent::DocumentEnded(document)))
            }
            // Finished, or fell behind: the window watches again while the run runs.
            Subscription::Screen(run) => Translated::Event(Box::new(DaemonEvent::ScreenEnded(run))),
            Subscription::KernelSessions => {
                Translated::End("the daemon ended the kernel status subscription".to_owned())
            }
        },
        // OSC 52 writes need the GUI's prompt (spec §12.2): until it exists nothing is written,
        // and an asking write stays unanswered, so the kernel session stays undecided.
        StreamMessage::Clipboard(_) | StreamMessage::ClipboardSettled(_) => Translated::Nothing,
    }
}

/// Finds the pane the window shows: the first pane of the first open view of the first
/// workspace, its surface, and its draft. `None` when the daemon holds no such pane.
///
/// # Errors
///
/// When a request fails or an answer does not decode.
pub(super) fn find_placement(client: &Client) -> Result<Option<Placement>, ClientError> {
    let malformed = ClientError::Malformed;
    let workspaces = list(|after| {
        let request = Request::ListWorkspaces(pb::ListWorkspaces { after, limit: 0 });
        match client.request(request)? {
            Answer::Workspaces(page) => Ok((page.workspaces, page.more)),
            _ => Err(unexpected()),
        }
    })?;
    let Some(workspace) = workspaces.into_iter().next() else { return Ok(None) };
    let workspace = Workspace::try_from(workspace).map_err(malformed)?;
    let views = list(|after| {
        let request = Request::ListViews(pb::ListViews {
            workspace: workspace.id.to_wire(),
            after,
            limit: 0,
        });
        match client.request(request)? {
            Answer::Views(page) => Ok((page.views, page.more)),
            _ => Err(unexpected()),
        }
    })?;
    let views: Vec<View> =
        views.into_iter().map(View::try_from).collect::<Result<_, _>>().map_err(malformed)?;
    let Some((view, pane)) = first_pane(&workspace, &views) else { return Ok(None) };
    let Some(surface) = surface(client, pane.surface)? else { return Ok(None) };
    let request =
        Request::GetPaneDraft(pb::GetPaneDraft { view: view.to_wire(), pane: pane.id.to_wire() });
    let draft = match client.request(request)? {
        Answer::PaneDraft(draft) => draft.draft,
        _ => return Err(unexpected()),
    };
    Ok(Some(Placement {
        view,
        pane: pane.id,
        surface,
        draft,
        scroll: pane.scroll,
        follow: pane.follow,
    }))
}

/// The first pane of the first open view, in the workspace's order of views.
fn first_pane(workspace: &Workspace, views: &[View]) -> Option<(ViewId, Pane)> {
    let open = |id: &ViewId| views.iter().find(|view| view.id == *id && view.archived_at.is_none());
    workspace.views.iter().filter_map(open).find_map(|view| {
        let pane = view.layout.as_ref()?.panes().into_iter().next()?.clone();
        Some((view.id, pane))
    })
}

/// The surface with this ID, if the daemon holds it.
fn surface(client: &Client, id: SurfaceId) -> Result<Option<Surface>, ClientError> {
    let surfaces = list(|after| {
        let request = Request::ListSurfaces(pb::ListSurfaces { after, limit: 0 });
        match client.request(request)? {
            Answer::Surfaces(page) => Ok((page.surfaces, page.more)),
            _ => Err(unexpected()),
        }
    })?;
    surfaces
        .into_iter()
        .map(Surface::try_from)
        .find(|surface| surface.as_ref().is_ok_and(|surface| surface.id == id))
        .transpose()
        .map_err(ClientError::Malformed)
}

/// Every item of a paged list (client.md "Lists are paged"): `page(after)` returns one page
/// and whether more follow; `after` is the wire ID of the last item received.
fn list<T: HasWireId>(
    mut page: impl FnMut(Vec<u8>) -> Result<(Vec<T>, bool), ClientError>,
) -> Result<Vec<T>, ClientError> {
    let mut items = Vec::new();
    let mut after = Vec::new();
    // Bounded: a daemon that says `more` for ever does not keep the window here.
    for _ in 0..MAX_PAGES {
        let (mut got, more) = page(after.clone())?;
        let last = got.last().map(|item| item.wire_id().to_vec());
        items.append(&mut got);
        match last {
            Some(last) if more => after = last,
            _ => return Ok(items),
        }
    }
    Ok(items)
}

/// Pages of one list read at most.
const MAX_PAGES: usize = 64;

/// A listed item and its wire ID (the `after` of the next page).
trait HasWireId {
    fn wire_id(&self) -> &[u8];
}

impl HasWireId for common_pb::Workspace {
    fn wire_id(&self) -> &[u8] {
        &self.id
    }
}

impl HasWireId for common_pb::View {
    fn wire_id(&self) -> &[u8] {
        &self.id
    }
}

impl HasWireId for common_pb::Surface {
    fn wire_id(&self) -> &[u8] {
        &self.id
    }
}

fn unexpected() -> ClientError {
    ClientError::Malformed(ConvertError::Invalid {
        field: "answer",
        reason: "not the answer to this request".into(),
    })
}

#[cfg(test)]
#[path = "serving_tests.rs"]
mod tests;
