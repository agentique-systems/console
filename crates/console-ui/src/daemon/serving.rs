//! The link of a real connection (spec §7.3–§7.6): it lists the workbench, carries the window's
//! [`DaemonRequest`]s to the daemon through `console-client`'s typed API, and turns what arrives
//! on the connection's event stream into [`DaemonEvent`]s.
//!
//! `console-client` is blocking, so a connection has four threads, none of which polls:
//!
//! * **events** blocks in the client's event receiver and decodes each stream message
//!   ([`StreamMessage::decode`]); it assembles the pages of a document snapshot.
//! * **requests** blocks in the window's request queue and performs each request in order;
//!   answers that carry something (fetched lines, completions, history, drafts) and failures
//!   become events.
//! * **input** performs input events and resizes, in order, on their own thread, so that a key
//!   never waits behind a fetch or a history page (spec §4.6). Input is numbered on the
//!   connection's own stream by the client library (client protocol 2.1). The later parts of a
//!   paste are sent again after the daemon's `BUSY`, and so is any input refused because another
//!   window's paste is open (`PASTE_RETRY_PAUSES`): the input after it waits in the queue, so the
//!   window's keys arrive in order, each once, after the paste.
//! * **workbench** performs workspace, view, layout, surface, and kernel operations and lists
//!   the workbench, in order, on their own thread: deleting a surface waits until its kernel has
//!   ended (seconds), and no fetch or subscription waits behind it.
//! * **rich** fetches typed output items and image assets (spec §9.1, §9.5), in order, on their
//!   own thread: an image of up to 100 MB comes in many parts, and no line fetch waits behind
//!   it. An image's first part is checked before the rest is asked for
//!   ([`crate::rich::image::check_header`]).
//!
//! When the window drops the link and the request queue, the request threads end and drop their
//! clients, the connection closes, and the events thread ends with it. Nothing here stops the
//! daemon or ends anything in it on its own (spec §3.10).
//!
//! # The workbench (spec §2.2, §18 Scenario A)
//!
//! A GUI's first connection to a daemon without a workspace makes the daemon create the default
//! one: a workspace, its view, one pane, a notebook surface, and that surface's kernel. The link
//! lists everything ([`list_workbench`]) before it says anything else, so the first event of a
//! connection is [`DaemonEvent::Workbench`].
//!
//! # Subscriptions the link keeps itself
//!
//! Kernel session status is subscribed when the connection opens; if the daemon ever ends that
//! subscription, the link ends the connection and the window connects again, which subscribes
//! everything afresh. The workbench stream (client protocol 2.3) is subscribed too, where the
//! daemon has it, before the workbench is listed, so that no change falls between the two: what
//! other clients change reaches the window as [`DaemonEvent::WorkbenchChanged`]. When the daemon
//! ends that stream (this window fell behind), the window subscribes again from the last event
//! it applied ([`DaemonEvent::WorkbenchEnded`], [`DaemonRequest::SubscribeWorkbench`]), and lists
//! the workbench again when the daemon no longer keeps the events after it.

use std::collections::HashMap;
use std::sync::{Arc, mpsc};

use console_client::{
    Answer, Client, ClientError, ClientEvent, DisconnectReason, EventReceiver, PASTE_RETRY_PAUSES,
    Request, StreamMessage, Subscription,
};
use console_domain::document::NewCell;
use console_domain::ids::{AssetId, CellId, DocumentId, KernelSessionId, RunId};
use console_domain::input::InputEvent;
use console_domain::kernel::KernelSessionInfo;
use console_domain::limits::MAX_ASSET_BYTES;
use console_domain::output::OutputSource;
use console_protocol::client::{
    KernelSessionChange, Reply, SnapshotAssembler, WorkbenchChange, pb,
};
use console_protocol::common::convert::id;
use console_protocol::common::{ErrorCode, ErrorReason, WireId, pb as common_pb};

use crate::notebook::OutputCopy;
use crate::rich::image::{HEADER_BYTES, ImageRefusal, check_header};
use crate::rich::recognize::MAX_RECOGNIZED_BYTES;
use crate::rich::store::Cancel;

use super::link::{
    Connected, DaemonEvent, DaemonIdentity, DaemonRequest, Link, LinkFuture, OutputLines,
    RequestError, RequestKind, WorkbenchOp, WorkbenchReply, WorkbenchState,
};

/// Events the link holds for the window at most before its threads wait (spec §6.5): the
/// window's own queue is behind it.
const EVENT_QUEUE: usize = 1024;

/// Requests the input thread holds at most before the request thread waits.
const INPUT_QUEUE: usize = 4096;

/// Workbench requests the workbench thread holds at most before the request thread waits.
const WORKBENCH_QUEUE: usize = 256;

/// Item and image fetches the rich thread holds at most before the request thread waits.
const RICH_QUEUE: usize = 1024;

/// An event for the window, or why the connection ended.
type Sent = Result<DaemonEvent, String>;

/// How the workbench of a connection is listed: [`list_workbench`], or a fixed one in tests.
pub(super) type ListWorkbench =
    Arc<dyn Fn(&Client) -> Result<WorkbenchState, ClientError> + Send + Sync>;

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

/// Wraps a connected client: lists the workbench, subscribes kernel status, and starts the
/// connection's threads. Blocking: runs on the connect helper thread.
///
/// # Errors
///
/// A text when the workbench cannot be listed, kernel status cannot be subscribed, or a thread
/// cannot be started; the worker then connects again later.
pub(super) fn attach(client: Client, list: ListWorkbench) -> Result<Connected, String> {
    let info = client.daemon();
    let daemon =
        DaemonIdentity { version: info.version.clone(), instance: info.instance.to_bytes() };
    // The receiver exists before any subscription: nothing that follows one is missed.
    let source = client.events();
    // Subscribed before the listing: a change made meanwhile arrives after the listing, and
    // applies to it or changes nothing. A daemon of 2.2 or earlier has no workbench stream: the
    // client refuses the request without sending it, and the window lists the workbench after
    // its own operations only.
    if let Err(error) = client.subscribe_workbench(None) {
        tracing::debug!(%error, "the workbench stream is not available");
    }
    let workbench = list(&client).map_err(|error| format!("cannot list the workbench: {error}"))?;
    client
        .subscribe_kernel_sessions()
        .map_err(|error| format!("cannot subscribe to kernel status: {error}"))?;

    let (sink, events) = async_channel::bounded(EVENT_QUEUE);
    // The first event of every connection; the queue is empty.
    let _ = sink.try_send(Ok(DaemonEvent::Workbench(Box::new(workbench))));
    let (requests, incoming) = async_channel::bounded(super::worker::MESSAGE_QUEUE);
    let (input, input_queue) = mpsc::sync_channel(INPUT_QUEUE);
    let (workbench_ops, workbench_queue) = mpsc::sync_channel(WORKBENCH_QUEUE);
    let (rich, rich_queue) = mpsc::sync_channel(RICH_QUEUE);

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
    let (workbench_client, workbench_sink) = (client.clone(), sink.clone());
    spawn(
        "console-ui-workbench",
        Box::new(move || {
            while let Ok(request) = workbench_queue.recv() {
                for event in perform_workbench(&workbench_client, &list, request) {
                    if workbench_sink.send_blocking(Ok(event)).is_err() {
                        return;
                    }
                }
            }
        }),
    )?;
    let (rich_client, rich_sink) = (client.clone(), sink.clone());
    spawn(
        "console-ui-rich",
        Box::new(move || {
            while let Ok(request) = rich_queue.recv() {
                if let Some(event) = perform(&rich_client, request)
                    && rich_sink.send_blocking(Ok(event)).is_err()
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
                let queued = match request {
                    DaemonRequest::Input { .. } | DaemonRequest::Resize { .. } => {
                        input.send(request).map_err(drop)
                    }
                    DaemonRequest::Refresh
                    | DaemonRequest::Workbench { .. }
                    | DaemonRequest::SubscribeWorkbench { .. } => {
                        workbench_ops.send(request).map_err(drop)
                    }
                    // Never waits for the rich thread: a fetch it has no room for is handed
                    // back (not a failure), and the pane asks again after its retry delay.
                    DaemonRequest::FetchItem(_)
                    | DaemonRequest::FetchImage { .. }
                    | DaemonRequest::FetchText { .. } => match rich.try_send(request) {
                        Ok(()) => Ok(()),
                        Err(mpsc::TrySendError::Full(request)) => sink
                            .send_blocking(Ok(DaemonEvent::NoRoom(Box::new(request))))
                            .map_err(drop),
                        Err(mpsc::TrySendError::Disconnected(_)) => Err(()),
                    },
                    request => {
                        if let Some(event) = perform(&request_client, request)
                            && sink.send_blocking(Ok(event)).is_err()
                        {
                            break;
                        }
                        Ok(())
                    }
                };
                if queued.is_err() {
                    break;
                }
            }
        }),
    )?;
    Ok(Connected { daemon, link: Box::new(ServingLink { _client: client, events }), requests })
}

/// The error of a failed request, as the window sees it.
fn request_error(error: &ClientError) -> RequestError {
    RequestError { code: error.code(), message: error.to_string() }
}

/// Performs one workbench request; the events it produces, in order: the answer, then the
/// workbench listed again when the operation calls for it ([`WorkbenchOp::refreshes_after`]).
fn perform_workbench(
    client: &Client,
    list: &ListWorkbench,
    request: DaemonRequest,
) -> Vec<DaemonEvent> {
    let mut events = Vec::new();
    let refresh = match request {
        DaemonRequest::Refresh => true,
        // Client.md "The workbench stream": the events after `resume_after` when the daemon
        // still keeps them, otherwise the whole workbench again.
        DaemonRequest::SubscribeWorkbench { resume_after } => {
            match client.subscribe_workbench(resume_after) {
                Ok(reply) => !reply.resumed,
                Err(error) => {
                    tracing::debug!(%error, "the workbench stream could not be subscribed again");
                    true
                }
            }
        }
        DaemonRequest::Workbench { id, op } => {
            let result = workbench_op(client, &op).map_err(|error| request_error(&error));
            let refresh = op.refreshes_after(result.is_ok());
            events.push(DaemonEvent::Answered { id, result });
            refresh
        }
        _ => false,
    };
    if refresh {
        events.push(match list(client) {
            Ok(workbench) => DaemonEvent::Workbench(Box::new(workbench)),
            Err(error) => {
                DaemonEvent::Failed { request: RequestKind::Workbench, error: error.to_string() }
            }
        });
    }
    events
}

/// Carries out one workbench operation through the client's typed requests.
fn workbench_op(client: &Client, op: &WorkbenchOp) -> Result<WorkbenchReply, ClientError> {
    Ok(match op {
        WorkbenchOp::CreateWorkspace { name } => {
            WorkbenchReply::Workspace(client.create_workspace(name)?)
        }
        WorkbenchOp::RenameWorkspace { workspace, revision, name } => {
            WorkbenchReply::Workspace(client.rename_workspace(*workspace, *revision, name)?)
        }
        WorkbenchOp::DeleteWorkspace { workspace, revision, end_kernels } => {
            client.delete_workspace(*workspace, *revision, end_kernels)?;
            WorkbenchReply::Done
        }
        WorkbenchOp::CreateView { workspace, name, layout } => {
            WorkbenchReply::View(client.create_view(*workspace, name, layout.as_ref())?)
        }
        WorkbenchOp::RenameView { view, revision, name } => {
            WorkbenchReply::View(client.rename_view(*view, *revision, name)?)
        }
        WorkbenchOp::CloseView { view, revision, end_kernels } => {
            WorkbenchReply::View(client.close_view(*view, *revision, end_kernels)?)
        }
        WorkbenchOp::ReopenView { view, revision } => {
            WorkbenchReply::View(client.reopen_view(*view, *revision)?)
        }
        WorkbenchOp::ApplyLayout { view, revision, layout } => {
            WorkbenchReply::View(client.apply_layout(*view, *revision, layout.as_ref())?)
        }
        WorkbenchOp::CreateSurface { profile, title } => {
            WorkbenchReply::Surface(client.create_surface(*profile, title)?)
        }
        WorkbenchOp::DeleteSurface { surface, revision, end_kernel } => {
            client.delete_surface(*surface, *revision, *end_kernel)?;
            WorkbenchReply::Done
        }
        WorkbenchOp::StartKernel { surface, size } => {
            WorkbenchReply::Kernel(Box::new(client.start_kernel(*surface, *size)?))
        }
        WorkbenchOp::RestartKernel { surface, size } => {
            WorkbenchReply::Kernel(Box::new(client.restart_kernel(*surface, *size)?))
        }
        WorkbenchOp::EndKernel { kernel } => {
            client.end_kernel(*kernel)?;
            WorkbenchReply::Done
        }
        WorkbenchOp::ImportRunbook { title, profile, cells } => {
            WorkbenchReply::Surface(client.import_runbook(title, *profile, cells.clone())?)
        }
        WorkbenchOp::RunCells { document, cells } => {
            WorkbenchReply::Runs(client.run_cells(*document, cells, false)?)
        }
        WorkbenchOp::GetWorkspaceSettings { workspace } => {
            WorkbenchReply::Settings(client.get_workspace_settings(*workspace)?)
        }
        WorkbenchOp::SetWorkspaceSettings { workspace, revision, clipboard } => {
            WorkbenchReply::Settings(
                client.set_workspace_settings(*workspace, *revision, *clipboard)?,
            )
        }
    })
}

/// Performs one request; what the window must hear about it, if anything.
fn perform(client: &Client, request: DaemonRequest) -> Option<DaemonEvent> {
    let failed = |request: RequestKind, error: ClientError| {
        Some(DaemonEvent::Failed { request, error: error.to_string() })
    };
    match request {
        // Carried by the workbench thread.
        DaemonRequest::Refresh
        | DaemonRequest::Workbench { .. }
        | DaemonRequest::SubscribeWorkbench { .. } => None,
        DaemonRequest::GetPaneDraft { view, pane } => match client.get_pane_draft(view, pane) {
            Ok(draft) => Some(DaemonEvent::PaneDraft { view, pane, draft }),
            Err(error) => failed(RequestKind::PaneDraft(pane), error),
        },
        DaemonRequest::SubscribeDocument { document, resume_after } => {
            // What follows arrives on the event stream: snapshot pages, or the deltas after
            // `resume_after`.
            client
                .subscribe_document(document, resume_after)
                .err()
                .and_then(|error| failed(RequestKind::SubscribeDocument(document), error))
        }
        DaemonRequest::UnsubscribeDocument(document) => {
            if let Err(error) = client.unsubscribe_document(document) {
                tracing::debug!(%error, "unsubscribing a document failed");
            }
            None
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
        DaemonRequest::InsertCell { document, after, content } => {
            let content = match content {
                NewCell::Command(text) => pb::insert_cell::Content::Command(text),
                NewCell::Markdown(text) => pb::insert_cell::Content::Markdown(text),
            };
            let insert = pb::InsertCell {
                document: document.to_wire(),
                after: after.map(WireId::to_wire).unwrap_or_default(),
                content: Some(content),
            };
            client
                .request(Request::InsertCell(insert))
                .err()
                .and_then(|error| failed(RequestKind::Document, error))
        }
        DaemonRequest::EditCell { document, cell, revision, text } => {
            edit_cell(client, document, cell, revision, text)
                .err()
                .and_then(|error| failed(RequestKind::Document, error))
        }
        DaemonRequest::EditAndRun { document, cell, revision, text } => {
            let edited = edit_cell(client, document, cell, revision, text);
            let ran = edited.and_then(|revision| {
                let run = pb::RunCell {
                    document: document.to_wire(),
                    cell: cell.to_wire(),
                    expected_revision: revision,
                };
                client.request(Request::RunCell(run))
            });
            ran.err().and_then(|error| failed(RequestKind::Document, error))
        }
        DaemonRequest::MoveCell { document, cell, after } => {
            let moved = pb::MoveCell {
                document: document.to_wire(),
                cell: cell.to_wire(),
                after: after.map(WireId::to_wire).unwrap_or_default(),
            };
            client
                .request(Request::MoveCell(moved))
                .err()
                .and_then(|error| failed(RequestKind::Document, error))
        }
        DaemonRequest::DeleteCell { document, cell, revision } => {
            let delete = pb::DeleteCell {
                document: document.to_wire(),
                cell: cell.to_wire(),
                expected_revision: revision,
            };
            client
                .request(Request::DeleteCell(delete))
                .err()
                .and_then(|error| failed(RequestKind::Document, error))
        }
        DaemonRequest::CancelRun { document, run } => {
            let cancel = pb::CancelRun { document: document.to_wire(), run: run.to_wire() };
            client
                .request(Request::CancelRun(cancel))
                .err()
                .and_then(|error| failed(RequestKind::Document, error))
        }
        DaemonRequest::SetRunMarks { document, run, marks } => client
            .set_run_marks(document, run, marks)
            .err()
            .and_then(|error| failed(RequestKind::Document, error)),
        DaemonRequest::ClearRunOutput(run) => {
            let clear =
                pb::ClearOutput { scope: Some(pb::clear_output::Scope::Run(run.to_wire())) };
            client
                .request(Request::ClearOutput(clear))
                .err()
                .and_then(|error| failed(RequestKind::Document, error))
        }
        DaemonRequest::Submit { document, text } => client
            .submit_command(document, &text)
            .err()
            .and_then(|error| failed(RequestKind::Submit(document), error)),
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
        // The reply writes nothing (client.md "Clipboard"): the settlement that follows does.
        DaemonRequest::DecideClipboard { kernel, allow } => {
            if let Err(error) = client.decide_clipboard(kernel, allow) {
                tracing::debug!(%error, "a clipboard answer was refused");
            }
            None
        }
        DaemonRequest::Search { id, request } => match client.search(&request) {
            Ok(page) => Some(DaemonEvent::SearchResults { id, page }),
            Err(error) if error.code() == Some(ErrorCode::Busy) => {
                Some(DaemonEvent::SearchBusy { id })
            }
            Err(error) => failed(RequestKind::Search(id), error),
        },
        DaemonRequest::FetchItem(item) => match client.fetch_item(item) {
            Ok(content) => Some(DaemonEvent::ItemContent(content)),
            Err(error) => failed(RequestKind::Item(item), error),
        },
        // The pane that asked is gone: nothing is fetched, and nobody listens.
        DaemonRequest::FetchImage { cancel, .. } | DaemonRequest::FetchText { cancel, .. }
            if cancel.is_cancelled() =>
        {
            None
        }
        DaemonRequest::FetchImage { item, asset, size, cancel } => {
            Some(DaemonEvent::Image { item, bytes: fetch_image(client, asset, size, &cancel) })
        }
        DaemonRequest::FetchText { source, first_line, end, cancel } => {
            let text = fetch_text(client, source, first_line, end, &cancel);
            Some(DaemonEvent::Text { source, text })
        }
        DaemonRequest::TranslatePath { id, path, to } => {
            let result = client.translate_path(&path, &to).map_err(|error| error.to_string());
            Some(DaemonEvent::PathTranslated { id, result })
        }
        DaemonRequest::ResolveLink { id, kernel, uri } => {
            let result = client.resolve_link(kernel, &uri).map_err(|error| error.to_string());
            Some(DaemonEvent::LinkResolved { id, result })
        }
    }
}

/// Lines `first..end` of `source` as one text, a page at a time, joined as a copy of the
/// output joins them; `None` when a page fails or comes back empty, the text grows past
/// [`MAX_RECOGNIZED_BYTES`], or the pane that asked is gone.
fn fetch_text(
    client: &Client,
    source: OutputSource,
    first: u64,
    end: u64,
    cancel: &Cancel,
) -> Option<String> {
    let mut copy = OutputCopy::new(source, first, end);
    while !copy.is_done() {
        if cancel.is_cancelled() {
            return None;
        }
        let page = match client.fetch_output(source, copy.next, copy.page()) {
            Ok(page) => page,
            Err(error) => {
                tracing::debug!(%error, "an output could not be fetched to recognize it");
                return None;
            }
        };
        if page.lines.is_empty() || !copy.append(page.first_line, &page.lines) {
            return None;
        }
        if copy.text.len() as u64 > MAX_RECOGNIZED_BYTES {
            return None;
        }
    }
    (!copy.cut).then_some(copy.text)
}

/// An image asset, whole: its first part is checked first ([`check_header`]: an image over
/// the pixel quota is refused before the rest is asked for), then the rest is fetched in parts,
/// into one buffer that is handed on as it is. Never more than the size the descriptor gave (at
/// most 100 MB, spec §9.1); stops when the pane that asked is gone.
fn fetch_image(
    client: &Client,
    asset: AssetId,
    size: u64,
    cancel: &Cancel,
) -> Result<Arc<Vec<u8>>, ImageRefusal> {
    if size == 0 || size > MAX_ASSET_BYTES {
        return Err(ImageRefusal::Unavailable);
    }
    let unavailable = |error: ClientError| {
        tracing::debug!(%error, "an image asset could not be fetched");
        ImageRefusal::Unavailable
    };
    let first = client.fetch_asset(asset, 0, HEADER_BYTES).map_err(unavailable)?;
    if first.size != size || first.data.is_empty() {
        return Err(ImageRefusal::Unavailable);
    }
    check_header(&first.data)?;
    let mut bytes = Vec::with_capacity(usize::try_from(size).map_err(|_| ImageRefusal::TooLarge)?);
    bytes.extend_from_slice(&first.data);
    while (bytes.len() as u64) < size {
        if cancel.is_cancelled() {
            return Err(ImageRefusal::Unavailable);
        }
        let part = client.fetch_asset(asset, bytes.len() as u64, 0).map_err(unavailable)?;
        if part.data.is_empty() || part.size != size {
            return Err(ImageRefusal::Unavailable);
        }
        let room = usize::try_from(size).unwrap_or(usize::MAX) - bytes.len();
        bytes.extend_from_slice(&part.data[..part.data.len().min(room)]);
    }
    Ok(Arc::new(bytes))
}

/// Edits a cell at `revision` (`edit_cell`); the cell's revision after the edit.
fn edit_cell(
    client: &Client,
    document: DocumentId,
    cell: CellId,
    revision: u64,
    text: String,
) -> Result<u64, ClientError> {
    let edit = pb::EditCell {
        document: document.to_wire(),
        cell: cell.to_wire(),
        expected_revision: revision,
        text,
    };
    match client.request(Request::EditCell(edit))? {
        Answer::Cell(cell) => Ok(cell.revision),
        _ => Err(ClientError::UnexpectedReply { expected: Reply::Cell }),
    }
}

/// Sends one input event (client.md "Paste"). Sent again after a pause, a few times
/// ([`PASTE_RETRY_PAUSES`], under 3 s in all):
///
/// * a later part of a paste that the daemon refuses with `BUSY` (the session's input is backed
///   up), so that the open paste completes;
/// * any input refused because another client's paste is open on the session
///   ([`ErrorReason::PasteOpen`], client protocol 2.3), so that a key typed in one window while
///   another window pastes is not lost. A refused input got no number in the session's input
///   order, so nothing arrives twice; the input after it waits behind it on this thread.
///
/// Anything else is sent once: a `BUSY` without that reason (the run is not running) is final.
fn input(client: &Client, run: RunId, event: &InputEvent) -> Result<(), ClientError> {
    let continues_paste = matches!(event, InputEvent::Paste(part) if !part.first);
    let mut pauses = PASTE_RETRY_PAUSES.iter();
    loop {
        match client.input(run, event) {
            Ok(_) => return Ok(()),
            Err(error)
                if error.code() == Some(ErrorCode::Busy)
                    && (continues_paste || error.reason() == Some(ErrorReason::PasteOpen)) =>
            {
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
    // The last workbench event passed on, of this connection's daemon.
    let mut workbench_seq: Option<u64> = None;
    let mut statuses = Statuses::default();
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
            // The session's status, then its last input (client 2.3, spec §4.6).
            Translated::Kernel(change) => {
                let KernelSessionChange { info, last_input } = *change;
                let kernel = info.id;
                if statuses.changes(&info)
                    && sink.send_blocking(Ok(DaemonEvent::Kernel(info))).is_err()
                {
                    return;
                }
                match last_input {
                    Some(input) => DaemonEvent::LastInput { kernel, input },
                    None => continue,
                }
            }
            Translated::Workbench { seq, change } => {
                workbench_seq = Some(seq);
                DaemonEvent::WorkbenchChanged(change)
            }
            Translated::WorkbenchEnded => DaemonEvent::WorkbenchEnded(workbench_seq),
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

/// The most kernel session statuses [`Statuses`] remembers *(tunable)*; past it, a status is
/// passed on even when unchanged.
const MAX_STATUSES: usize = 4096;

/// The kernel session statuses passed on to the window, so that only changes are: the daemon
/// sends a session's status unchanged to say who typed last (client protocol 2.3, spec §4.6),
/// and only the panes of that session need to hear that, not the whole window.
#[derive(Debug, Default)]
struct Statuses(HashMap<KernelSessionId, KernelSessionInfo>);

impl Statuses {
    /// Whether `info` changes what the window was told of its session; remembers it.
    fn changes(&mut self, info: &KernelSessionInfo) -> bool {
        if self.0.get(&info.id) == Some(info) {
            return false;
        }
        if info.state.is_final() {
            // Nothing is typed into an ended session: nothing to remember.
            self.0.remove(&info.id);
        } else if self.0.len() < MAX_STATUSES || self.0.contains_key(&info.id) {
            self.0.insert(info.id, info.clone());
        }
        true
    }
}

/// What one stream message means for the window.
#[derive(Debug, PartialEq)]
enum Translated {
    Event(Box<DaemonEvent>),
    /// A kernel session's status, with its last input when the daemon reports one.
    Kernel(Box<KernelSessionChange>),
    /// A workbench change and its place in the stream.
    Workbench {
        seq: u64,
        change: Box<WorkbenchChange>,
    },
    /// The daemon ended the workbench stream.
    WorkbenchEnded,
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
        StreamMessage::KernelSession(change) => Translated::Kernel(change),
        StreamMessage::Workbench(event) => {
            Translated::Workbench { seq: event.seq, change: Box::new(event.change) }
        }
        // A client protocol 2.3 message the window does not subscribe to.
        StreamMessage::KernelSessionRemoved(_) => Translated::Nothing,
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
            // Fell behind: the window subscribes again from the last event it applied.
            Subscription::Workbench => Translated::WorkbenchEnded,
        },
        // OSC 52 writes (spec §12.2): the window writes them or asks (`crate::clipboard`).
        StreamMessage::Clipboard(request) => {
            Translated::Event(Box::new(DaemonEvent::Clipboard(request)))
        }
        StreamMessage::ClipboardSettled(settled) => {
            Translated::Event(Box::new(DaemonEvent::ClipboardSettled(settled)))
        }
    }
}

/// Lists the whole workbench (spec §7.3 "Queries"): every workspace with its views, open and
/// closed, every surface, and every profile.
///
/// # Errors
///
/// When a request fails or an answer does not decode.
pub(super) fn list_workbench(client: &Client) -> Result<WorkbenchState, ClientError> {
    let workspaces = client.list_workspaces()?;
    let mut views = Vec::new();
    for workspace in &workspaces {
        views.extend(client.list_views(workspace.id)?);
    }
    Ok(WorkbenchState {
        workspaces,
        views,
        surfaces: client.list_surfaces()?,
        profiles: client.list_profiles()?,
    })
}

#[cfg(test)]
#[path = "serving_tests.rs"]
mod tests;
