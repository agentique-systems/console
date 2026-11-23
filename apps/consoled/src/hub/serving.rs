//! The hub's serving layer (spec §6.4 "Sync service", §4.6, §4.8, §7.4, §7.6): the requests
//! that let clients see and drive notebooks, on top of the notebook (`crate::seam`) and the
//! serving state (`crate::serving`).
//!
//! * **Subscriptions** (documents, live screens, kernel session status) go through the sync
//!   service (`console_sync`). The hub pulls a client's next stream messages after an answer,
//!   after every published change, and whenever the client's writer has made room
//!   ([`Hub::pump`]): what a client is sent never exceeds its queue's share, and a slow client
//!   gets coalesced screens or, behind what a document keeps, `unsubscribed` (`OVERRUN`).
//! * A run's screen is watched at its host while at least one client watches it; after a host
//!   (re)connection the watches are sent again (host.md: no `screen` before `watch_screen`).
//! * **Fetches and history** are reads on the store thread, in order with the writes queued
//!   before them, so a fetch sees every line whose size a delta reported. Their replies, and
//!   those of completions, are built off the hub: each reserves a frame's bytes on the client's
//!   queue when its request is handled (`crate::outlet::Outlet::reserve`), so the connection
//!   stops reading requests before their replies could overfill it.
//! * **Input** is numbered here, in one order per kernel session across clients (spec §4.6),
//!   answered at once with its number, and sent to the host at once, unless commands or input
//!   for the same kernel session still wait in plans queued on the store thread
//!   (`crate::hub::Core::host_order`): then it is queued behind the store's queue, so it never
//!   overtakes a `submit_run` or `launch` planned before it. Output of other sessions queued
//!   on the store thread never holds it back (spec §6.5, §1.5 M-08). Input is taken
//!   only while the kernel's session host is connected to this daemon: the numbering continues
//!   above what the host applied, which the daemon learns when it connects. One paste is open
//!   per kernel session (`PasteOrder`); its end is sent by the daemon when the pasting client
//!   leaves or the paste sees no part for 5 s, numbered when it is planned, like any event.
//!   Input on its way to a host is bounded (`crate::serving::InputGate`): beyond it a client
//!   gets `BUSY`.
//! * **Resize** follows the size authority (spec §7.6), debounced and clamped to 20 × 4.
//! * **Completion** (spec §4.8) asks a live, idle Full-level kernel through a host of protocol
//!   1.1 and answers within the client's deadline. Console's own completions are gathered at
//!   the same time, each bound by the same deadline: earlier commands follow the kernel's items
//!   (spec §3.3 "Console adds history-based suggestions"), and path names answer with them when
//!   the kernel is busy, cannot complete, or is late (its answer is then dropped). What they
//!   found when the deadline passes is what the reply holds, `truncated` when they were cut
//!   short (`crate::serving::paths`).
//!
//! Closing a connection ends its subscriptions and nothing else (spec §7.5).

use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionRequest, CompletionSource, Completions,
    KernelCompletion,
};
use console_domain::document::DocumentChange;
use console_domain::env::EnvPath;
use console_domain::history::{HistoryEntry, HistoryQuery, TextMatch, comes_after};
use console_domain::ids::{DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::input::{InputEvent, KeyAction, PASTE_TIMEOUT_MS, PasteRefusal};
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState, TerminalSize};
use console_domain::limits::MAX_COMPLETION_ITEMS;
use console_domain::output::{OutputSize, OutputSource};
use console_protocol::client::{self, pb, take_page};
use console_protocol::common::convert::{id, optional_id};
use console_protocol::common::{
    ErrorCode, ErrorReason, RemoteError, STREAM_TARGET_LEN, pb as common_pb,
};
use console_protocol::host::HostCommand;
use console_store::history::{HistoryPageQuery, MAX_HISTORY_PAGE};
use console_store::{
    HistoryEntry as StoredEntry, HistoryQuery as StoreQuery, Store, StoreError,
    TextMatch as StoreMatch,
};
use console_sync::fetch::{OutputPage, READ_BATCH, REPLY_LINE_BYTES, fetch_range};
use prost::Message;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::{ConnId, Hub, Next, Order, Outcome, message};
use crate::notebook::kernels::HostPhase;
use crate::notebook::{Changes, Effect, HostRequest, Notebook, Now, Plan};
use crate::ops::{Answer, Request};
use crate::outlet::ReplySlot;
use crate::serving::paths::{self, Scan, ScanSlots};
use crate::serving::{
    COMPLETION_REPLY_BYTES, FETCH_REPLY_BYTES, HISTORY_REPLY_BYTES, PUMP_BYTES, PUMP_FRAMES,
};
use crate::storage::{Permit, Step, StoreHandle};

/// History completions offered at most *(tunable)*.
const MAX_HISTORY_ITEMS: usize = 32;

/// How long a completion the kernel answered waits for Console's earlier commands, which
/// usually came long before *(tunable)*: their read is cut off after this, and the reply is
/// `truncated`.
const HISTORY_GRACE: Duration = Duration::from_millis(20);

/// The share of a completion's deadline the kernel has before Console starts gathering path
/// names too *(tunable)*: two thirds, so a kernel that answers late still leaves path items
/// in the reply.
const KERNEL_SHARE: f64 = 2.0 / 3.0;

fn now_answer(answer: Answer) -> Outcome {
    Outcome::Now(answer, Next::Continue)
}

fn refuse(error: RemoteError) -> Outcome {
    now_answer(Answer::Error(error.into()))
}

fn done() -> Outcome {
    now_answer(Answer::Done(pb::Done {}))
}

fn malformed(error: impl std::fmt::Display) -> RemoteError {
    RemoteError::new(ErrorCode::Unsupported, error.to_string())
}

fn not_found(what: &str) -> RemoteError {
    RemoteError::new(ErrorCode::NotFound, format!("no such {what}"))
}

fn busy(why: &str) -> RemoteError {
    RemoteError::new(ErrorCode::Busy, why)
}

fn internal(error: impl std::fmt::Display) -> RemoteError {
    RemoteError::new(ErrorCode::Internal, error.to_string())
}

fn u32_len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// The size a document's metadata gives an output stream now.
fn output_size(notebook: &Notebook, source: OutputSource) -> Option<OutputSize> {
    notebook.documents.values().find_map(|doc| match source {
        OutputSource::Run(run) => doc.run(run).map(|run| run.output),
        OutputSource::Cell(cell) => doc.cell(cell).and_then(|c| c.output()).map(|o| o.output),
    })
}

impl Hub {
    /// Serves the requests of the serving layer (see the module documentation); `None` for
    /// every other request, and without a notebook.
    pub(super) fn serve_clients(
        &mut self,
        conn: ConnId,
        request_id: u64,
        request: &Request,
    ) -> Option<Outcome> {
        self.core.as_ref()?;
        Some(match request {
            Request::SubscribeDocument(subscribe) => self.subscribe_document(conn, subscribe),
            Request::UnsubscribeDocument(unsubscribe) => {
                match id::<DocumentId>("document", &unsubscribe.document) {
                    Ok(document) => {
                        if let Some(core) = self.core.as_mut() {
                            core.serving.sync.unsubscribe_document(conn, document);
                        }
                        done()
                    }
                    Err(error) => refuse(malformed(error)),
                }
            }
            Request::SubscribeScreen(subscribe) => self.subscribe_screen(conn, subscribe),
            Request::UnsubscribeScreen(unsubscribe) => self.unsubscribe_screen(conn, unsubscribe),
            Request::SubscribeKernelSessions(_) => {
                let core = self.core.as_mut()?;
                let infos: Vec<KernelSessionInfo> = core.notebook.kernel_infos().collect();
                match core.serving.sync.subscribe_kernel_sessions(conn, &infos) {
                    Ok(()) => {
                        // Removals before this subscription are in what it lists, or not.
                        core.removed_kernels.remove(&conn);
                        core.kernel_subscribers.insert(conn);
                        done()
                    }
                    Err(error) => refuse(internal(error)),
                }
            }
            Request::UnsubscribeKernelSessions(_) => {
                if let Some(core) = self.core.as_mut() {
                    core.serving.sync.unsubscribe_kernel_sessions(conn);
                    core.kernel_subscribers.remove(&conn);
                    core.removed_kernels.remove(&conn);
                }
                done()
            }
            Request::FetchOutput(fetch) => self.fetch_output(conn, request_id, fetch),
            Request::Input(input) => self.input(conn, input),
            Request::Resize(resize) => self.resize(conn, resize),
            Request::Complete(complete) => self.complete(conn, request_id, complete),
            // Through a WSL2 kernel's host (module `wsl_paths`); the notebook answers for the
            // host.
            Request::TranslatePath(translate) => {
                return self.translate_path_in_wsl(conn, request_id, translate);
            }
            Request::ResolveLink(resolve) => {
                return self.resolve_link_in_wsl(conn, request_id, resolve);
            }
            Request::QueryHistory(query) => self.query_history(conn, request_id, query),
            Request::DecideClipboard(decide) => self.decide_clipboard(conn, decide),
            _ => return None,
        })
    }

    // --- stream messages ----------------------------------------------------------------------

    /// Queues the next stream messages of `conn` while its queue holds less than
    /// [`PUMP_BYTES`] and [`PUMP_FRAMES`] of them (`crate::serving`): clipboard messages whose
    /// turn has come first (module `clipboard`), then workbench events (module `workbench`),
    /// then the sync service's, then `kernel_session_removed` once the sync service has nothing
    /// more; each through `client::stream_message_for` for the client's version. Called after an
    /// answer, after published changes, and when the client's writer made room (`crate::conn`).
    /// Only this, under the hub's lock, queues stream frames, so the room it saw is still there
    /// when it queues one, whatever replies arrive meanwhile (`crate::outlet`).
    pub fn pump(&mut self, conn: ConnId) {
        let Some(outlet) = self.clients.get(&conn).cloned() else { return };
        let version = self.versions.get(&conn).copied().unwrap_or(client::V2_0);
        while outlet.stream_room(PUMP_BYTES, PUMP_FRAMES) {
            let (body, request) = match self.next_clipboard(conn, outlet.stream_frames()) {
                Some(next) => next,
                None => match self.next_workbench(conn) {
                    Some(body) => (body, None),
                    None => {
                        let Some(core) = self.core.as_mut() else { break };
                        match core.serving.sync.next(conn).or_else(|| core.next_removed(conn)) {
                            Some(body) => (body, None),
                            None => break,
                        }
                    }
                },
            };
            // Nothing of a later minor reaches a connection, and no item below 2.3 (client.md
            // "Versions"): every stream message goes through `stream_message_for`.
            let rewritten = match client::stream_message_for(&body, version) {
                None => continue,
                Some(Cow::Borrowed(_)) => None,
                Some(Cow::Owned(owned)) => Some(owned),
            };
            if !outlet.stream(message(0, rewritten.unwrap_or(body))) {
                break;
            }
            self.clipboard_queued(conn, request);
        }
    }

    fn pump_all(&mut self, conns: BTreeSet<ConnId>) {
        for conn in conns {
            self.pump(conn);
        }
    }

    /// Hands the notebook's changes to the sync service, in order: deltas to document
    /// subscribers, the end of a run to its screen's watchers, kernel session records to their
    /// subscribers, and the deletion of a document to its subscribers.
    pub(super) fn publish_to_clients(&mut self, changes: &Changes) {
        let Some(core) = self.core.as_mut() else { return };
        let serving = &mut core.serving;
        let mut woken = BTreeSet::new();
        for delta in &changes.deltas {
            let published = serving.sync.publish(delta);
            woken.extend(published.clients);
            if let Some(error) = published.dropped {
                // Its subscribers start again from a snapshot (`OVERRUN`).
                tracing::error!(%error, "a document change could not be published");
            }
            for change in &delta.changes {
                if let DocumentChange::RunUpdated(run) = change
                    && run.status.is_finished()
                {
                    woken.extend(serving.sync.run_ended(run.id));
                    for order in serving.pastes.values_mut() {
                        // The host drops input for a run that is not running; nothing to end.
                        let _ = order.run_ended(run.id);
                    }
                }
            }
        }
        for info in &changes.kernels {
            match serving.sync.kernel_session_changed(info) {
                Ok(clients) => woken.extend(clients),
                Err(error) => tracing::error!(%error, "a kernel session could not be published"),
            }
            if info.state.is_final() {
                serving.kernel_ended(info.id);
                core.clipboards.kernel_ended(info.id);
            }
        }
        for document in &changes.deleted_documents {
            // Its subscribers are told: `unsubscribed` (`DELETED`).
            woken.extend(serving.sync.document_deleted(*document));
        }
        // A deleted surface's kernel sessions leave the subscription of clients of 2.3.
        if !changes.removed_kernels.is_empty() {
            let versions = &self.versions;
            let takes = |conn: &ConnId| versions.get(conn).is_some_and(|v| *v >= client::V2_3);
            for conn in core.kernel_subscribers.iter().filter(|conn| takes(conn)) {
                core.removed_kernels
                    .entry(*conn)
                    .or_default()
                    .extend(changes.removed_kernels.iter().copied());
                woken.insert(*conn);
            }
        }
        self.pump_all(woken);
    }

    /// A live-screen update of the host of `kernel`: to the watchers of its run. One that does
    /// not apply makes the screen unknown; the host is asked for a reset.
    pub fn host_screen(
        &mut self,
        kernel: KernelSessionId,
        update: console_domain::screen::ScreenUpdate,
    ) {
        let Some(core) = self.core.as_mut() else { return };
        match core.serving.sync.screen_update(&update) {
            Ok(woken) => self.pump_all(woken.into_iter().collect()),
            Err(error) => {
                tracing::warn!(kernel_session = %kernel, %error, "a screen update does not apply; asking for a reset");
                let watch = HostCommand::WatchScreen { run: update.run, watch: true };
                self.host_request(kernel, HostRequest::Command(watch));
            }
        }
    }

    /// The watches to send again after the host of `kernel` (re)connected: one per watched run
    /// it executes (host.md "Resume after a daemon restart": no `screen` before
    /// `watch_screen`).
    pub(super) fn watches_of(&self, kernel: KernelSessionId) -> Vec<Effect> {
        let Some(core) = self.core.as_ref() else { return Vec::new() };
        core.serving
            .sync
            .watched_runs()
            .filter(|run| core.notebook.executing(*run) == Some(kernel))
            .map(|run| Effect::Host {
                kernel,
                request: HostRequest::Command(HostCommand::WatchScreen { run, watch: true }),
            })
            .collect()
    }

    /// The input order of `kernel` continues above what its host applied.
    pub(super) fn host_applied_input(&mut self, kernel: KernelSessionId, applied: u64) {
        if let Some(core) = self.core.as_mut() {
            core.serving.orders.entry(kernel).or_default().host_applied(applied);
        }
    }

    /// A client left: its subscriptions end, and it is no longer a size authority. The runs
    /// nobody watches any more are unwatched at their hosts, and its open pastes ended, at the
    /// next tick ([`Hub::serving_tick`]), behind the work queued before them: the paste end is
    /// numbered there, so it reaches the host after every event numbered before it, and until
    /// then the paste refuses other input as it did.
    pub(super) fn serving_client_left(&mut self, conn: ConnId) {
        let Some(core) = self.core.as_mut() else { return };
        core.workbench_left(conn);
        if core.serving.client_left(conn) {
            self.wake_at(Instant::now());
        }
        // A question it was the last asked client of closes (client.md "Clipboard").
        self.clipboard_client_left(conn);
    }

    /// Asks the executor for a [`Hub::serving_tick`] at `at`.
    fn wake_at(&self, at: Instant) {
        if let Some(core) = &self.core {
            let _ = core.orders.send(Order::Wake(at));
        }
    }

    /// What is due in the serving layer: the end of pastes whose client left or that saw no
    /// part for 5 s, the unwatching of runs nobody watches any more, debounced resizes, and what
    /// the workbench has due (`super::workbench`).
    /// Queued behind the work queued before it, with `permit` (`None` when the store is gone:
    /// nothing is queued then). Input is numbered here, under the hub's lock, as the plan is
    /// queued, so it takes its place after every event queued before.
    pub fn serving_tick(&mut self, permit: Option<Permit>) {
        let Some(core) = self.core.as_mut() else { return };
        let now = Now::current();
        let serving = &mut core.serving;
        let mut plan = Plan::after_queued_work();
        let mut any = false;
        let notebook = &core.notebook;
        for (kernel, request) in serving.take_left(|run| notebook.executing(run)) {
            plan.effect(Effect::Host { kernel, request });
            any = true;
        }
        let timed_out: Vec<KernelSessionId> = serving
            .paste_deadlines
            .iter()
            .filter(|(_, at)| **at <= now.mono)
            .map(|(kernel, _)| *kernel)
            .collect();
        for kernel in timed_out {
            serving.paste_deadlines.remove(&kernel);
            let Some(order) = serving.pastes.get_mut(&kernel) else { continue };
            match order.expire(now.wall) {
                Some((run, ending)) => {
                    let (kernel, request) = serving.own_input(kernel, run, ending);
                    plan.effect(Effect::Host { kernel, request });
                    any = true;
                }
                // The wall clock says not yet: look again in a second.
                None if order.open().is_some() => {
                    serving.paste_deadlines.insert(kernel, now.mono + Duration::from_secs(1));
                }
                None => {}
            }
        }
        let due: Vec<(KernelSessionId, TerminalSize)> = serving
            .sizes
            .iter_mut()
            .filter_map(|(kernel, sizes)| sizes.take_due(now.mono).map(|size| (*kernel, size)))
            .collect();
        for (kernel, size) in due {
            if let Some(resized) = core.notebook.resize_kernel(kernel, size) {
                plan.extend(resized);
                any = true;
            }
        }
        let serving_next = core.serving.deadline();
        // What the workbench has due: deletions whose kernels have ended, views archived for
        // their time (`super::workbench`).
        any |= self.workbench_due(&mut plan, now);
        let next = match (serving_next, self.workbench_deadline(now)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if any {
            self.submit(plan, permit);
        }
        if let Some(at) = next {
            self.wake_at(at);
        }
        self.after_kernel_change();
    }

    // --- documents, screens -----------------------------------------------------------------

    fn subscribe_document(&mut self, conn: ConnId, subscribe: &pb::SubscribeDocument) -> Outcome {
        let document: DocumentId = match id("document", &subscribe.document) {
            Ok(document) => document,
            Err(error) => return refuse(malformed(error)),
        };
        let Some(core) = self.core.as_mut() else { return refuse(not_found("document")) };
        let Some(doc) = core.notebook.document(document) else {
            return refuse(not_found("document"));
        };
        match core.serving.sync.subscribe_document(conn, doc, subscribe.resume_after) {
            Ok(reply) => now_answer(Answer::DocumentSubscribed(reply)),
            Err(error) => refuse(internal(error)),
        }
    }

    fn subscribe_screen(&mut self, conn: ConnId, subscribe: &pb::SubscribeScreen) -> Outcome {
        let run: RunId = match id("run", &subscribe.run) {
            Ok(run) => run,
            Err(error) => return refuse(malformed(error)),
        };
        let Some(core) = self.core.as_mut() else { return refuse(not_found("run")) };
        let Some(kernel) = core.notebook.executing(run) else {
            return refuse(RemoteError::new(ErrorCode::NotFound, "the run has no live screen"));
        };
        if !core.serving.sync.subscribe_screen(conn, run) {
            return done();
        }
        // The first watcher: the host is asked, behind the work queued before (the run's
        // `submit_run` may still be there).
        let mut plan = Plan::after_queued_work();
        let watch = HostCommand::WatchScreen { run, watch: true };
        plan.effect(Effect::Host { kernel, request: HostRequest::Command(watch) });
        Outcome::Planned(Answer::Done(pb::Done {}), plan)
    }

    fn unsubscribe_screen(&mut self, conn: ConnId, unsubscribe: &pb::UnsubscribeScreen) -> Outcome {
        let run: RunId = match id("run", &unsubscribe.run) {
            Ok(run) => run,
            Err(error) => return refuse(malformed(error)),
        };
        let Some(core) = self.core.as_mut() else { return done() };
        if !core.serving.sync.unsubscribe_screen(conn, run) {
            return done();
        }
        let Some(kernel) = core.notebook.executing(run) else { return done() };
        let mut plan = Plan::after_queued_work();
        let unwatch = HostCommand::WatchScreen { run, watch: false };
        plan.effect(Effect::Host { kernel, request: HostRequest::Command(unwatch) });
        Outcome::Planned(Answer::Done(pb::Done {}), plan)
    }

    // --- fetches and history (spec §7.4 kind 2, §3.3) ---------------------------------------

    fn fetch_output(&mut self, conn: ConnId, request_id: u64, fetch: &pb::FetchOutput) -> Outcome {
        let Some(source) = fetch.source.clone() else { return refuse(malformed("no source")) };
        let source = match OutputSource::try_from(source) {
            Ok(source) => source,
            Err(error) => return refuse(malformed(error)),
        };
        let Some(core) = self.core.as_ref() else { return refuse(not_found("output")) };
        let Some(size) = output_size(&core.notebook, source) else {
            return refuse(not_found("output"));
        };
        let range = fetch_range(fetch.first_line, fetch.max_lines, &size);
        let Some(reply) = self.reply_slot(conn, FETCH_REPLY_BYTES) else {
            return Outcome::Read(Plan::default());
        };
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            let answer = read_lines(store, source, range, size);
            let _ = reply.reply(message(request_id, answer));
        })));
        Outcome::Read(plan)
    }

    fn query_history(
        &mut self,
        conn: ConnId,
        request_id: u64,
        query: &pb::QueryHistory,
    ) -> Outcome {
        let filter = match HistoryQuery::try_from(query) {
            Ok(filter) => filter,
            Err(error) => return refuse(malformed(error)),
        };
        let after: Option<RunId> = match optional_id("after", &query.after) {
            Ok(after) => after,
            Err(error) => return refuse(malformed(error)),
        };
        let limit = usize::try_from(query.limit).unwrap_or(usize::MAX);
        let Some(reply) = self.reply_slot(conn, HISTORY_REPLY_BYTES) else {
            return Outcome::Read(Plan::default());
        };
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            let answer = match history_page(store, &filter, after, limit) {
                Ok((entries, more)) => {
                    let wire =
                        entries.iter().filter_map(|e| common_pb::HistoryEntry::try_from(e).ok());
                    let (entries, cut) = take_page(wire, 0, STREAM_TARGET_LEN);
                    Answer::History(pb::History { entries, more: more || cut })
                }
                Err(error) => Answer::Error(internal(error).into()),
            };
            let _ = reply.reply(message(request_id, answer));
        })));
        Outcome::Read(plan)
    }

    /// `bytes` reserved on the queue of `conn` for a reply built off the hub (its bound);
    /// `None` when it is not a client (any more).
    pub(super) fn reply_slot(&self, conn: ConnId, bytes: usize) -> Option<ReplySlot> {
        Some(self.clients.get(&conn)?.reserve(bytes))
    }

    // --- input and size (spec §4.6, §7.6) ---------------------------------------------------

    fn input(&mut self, conn: ConnId, input: &pb::Input) -> Outcome {
        let run: RunId = match id("run", &input.run) {
            Ok(run) => run,
            Err(error) => return refuse(malformed(error)),
        };
        let event = match input.event.clone().map(InputEvent::try_from) {
            Some(Ok(event)) => event,
            Some(Err(error)) => return refuse(malformed(error)),
            None => return refuse(malformed("no event")),
        };
        if let Err(error) = event.validate() {
            return refuse(malformed(error));
        }
        // Since 2.3 a refusal for an open paste says so, and typing is reported (client.md
        // "Errors", "Typing indicator"); never to a client of an earlier minor.
        let versions = &self.versions;
        let speaks_2_3 = |conn: &ConnId| versions.get(conn).is_some_and(|v| *v >= client::V2_3);
        let Some(core) = self.core.as_mut() else { return refuse(busy("no kernel")) };
        let Some(kernel) = core.notebook.executing(run) else {
            return refuse(busy("the run is not running"));
        };
        // Numbers continue above what the host applied, which this daemon learns when the host
        // connects to it (after a daemon restart, too): no input before that.
        let connected =
            core.notebook.kernel(kernel).is_some_and(|k| matches!(k.phase(), HostPhase::Connected));
        if !connected {
            return refuse(busy("the kernel's session host is not connected"));
        }
        let host_takes = core.notebook.kernel(kernel).is_some_and(|k| k.host_takes(&event));
        let applied = core.notebook.kernel_size(kernel);
        let now = Now::current();
        let serving = &mut core.serving;
        // Behind the commands and input still queued for this session, if any; otherwise at
        // once, whatever the store's queue holds for other sessions.
        let mut plan = if core.host_order.contains_key(&kernel) {
            Plan::after_queued_work()
        } else {
            Plan::default()
        };
        // An open paste that saw no part for 5 s ends first, in order before this event, also
        // when this event is refused.
        let mut planned = false;
        let expired = serving.pastes.entry(kernel).or_default().expire(now.wall);
        if let Some((ended, ending)) = expired {
            serving.paste_deadlines.remove(&kernel);
            let (kernel, request) = serving.own_input(kernel, ended, ending);
            plan.effect(Effect::Host { kernel, request });
            planned = true;
        }
        let refused = |error: RemoteError, plan: Plan| {
            if planned {
                Outcome::Planned(Answer::Error(error.into()), plan)
            } else {
                refuse(error)
            }
        };
        // A host below 1.2 cannot decode a key of 1.2 or later: nothing is sent and no input
        // number is used (host.md "Keys (1.2)").
        if !host_takes {
            let error = RemoteError::new(
                ErrorCode::Unsupported,
                "the kernel's session host does not take this key (host protocol below 1.2)",
            );
            return refused(error, plan);
        }
        let bytes = (common_pb::InputEvent::from(&event).encoded_len() + 64) as u64;
        let Some(ticket) = serving.gate(kernel).enter(bytes) else {
            return refused(busy("the kernel session's input is backed up"), plan);
        };
        let order = serving.pastes.entry(kernel).or_default();
        match order.admit(conn, run, &event, now.wall) {
            Ok(()) => {}
            Err(PasteRefusal::PasteOpen) => {
                // The client may send the same input again once the paste ended (client.md
                // "Paste"): it got no number in the session's input order.
                let mut error = busy("a paste is in progress on this kernel session");
                if speaks_2_3(&conn) {
                    error = error.with_reason(ErrorReason::PasteOpen);
                }
                return refused(error, plan);
            }
            Err(PasteRefusal::OutOfOrder) => {
                let error = RemoteError::new(
                    ErrorCode::Unsupported,
                    "this paste part does not continue the open paste",
                );
                return refused(error, plan);
            }
        }
        if matches!(event, InputEvent::Paste(_)) {
            if order.open().is_some() {
                let at = now.mono + Duration::from_millis(PASTE_TIMEOUT_MS);
                serving.paste_deadlines.insert(kernel, at);
                let _ = core.orders.send(Order::Wake(at));
            } else {
                serving.paste_deadlines.remove(&kernel);
            }
        }
        // Typing makes this client the size authority (spec §7.6 "keyboard input"): a key
        // pressed or repeated, text, a paste. Not a release: a window that loses the focus
        // releases the keys still held (the Alt of Alt+Tab), and that must not make it the typist.
        let typed = match &event {
            InputEvent::Key(key) => key.action != KeyAction::Release,
            InputEvent::Text(_) | InputEvent::Paste(_) => true,
            _ => false,
        };
        if typed && let Some(applied) = applied {
            let sizes = serving.sizes.entry(kernel).or_default();
            sizes.typed(conn, applied, now.mono);
            if let Some(at) = sizes.deadline() {
                let _ = core.orders.send(Order::Wake(at));
            }
        }
        let seq = serving.orders.entry(kernel).or_default().assign();
        // Spec §4.6: the kernel session's subscribers learn which client typed last (the typing
        // indicator); while the same client types, every two seconds only. Typing as for the
        // size authority: a window's focus report, a click or a key release is not.
        let mut told = BTreeSet::new();
        if typed
            && serving.sync.kernel_input(kernel, conn, now.wall.0)
            && let Some(info) = core.notebook.kernel(kernel).map(|k| k.session().info())
        {
            // An unchanged status, for the last input: only to the clients that read it.
            match core.serving.sync.kernel_input_changed(&info, speaks_2_3) {
                Ok(clients) => told.extend(clients),
                Err(error) => tracing::error!(%error, "a kernel session could not be published"),
            }
        }
        let request = HostRequest::Input { run, seq, event, ticket: Some(ticket) };
        plan.effect(Effect::Host { kernel, request });
        self.pump_all(told);
        Outcome::Planned(Answer::InputAccepted(pb::InputAccepted { seq }), plan)
    }

    fn resize(&mut self, conn: ConnId, resize: &pb::Resize) -> Outcome {
        let kernel: KernelSessionId = match id("kernel_session", &resize.kernel_session) {
            Ok(kernel) => kernel,
            Err(error) => return refuse(malformed(error)),
        };
        let Some(requested) = resize.size.as_ref() else { return refuse(malformed("no size")) };
        let requested = TerminalSize::clamped(requested.cols, requested.rows);
        let Some(core) = self.core.as_mut() else { return refuse(not_found("kernel session")) };
        let live = core.notebook.kernel(kernel).is_some_and(|k| k.session().state().is_live());
        let Some(applied) = core.notebook.kernel_size(kernel).filter(|_| live) else {
            return refuse(not_found("live kernel session"));
        };
        let sizes = core.serving.sizes.entry(kernel).or_default();
        let effective =
            sizes.request(conn, requested, resize.claim_authority, applied, Instant::now());
        if let Some(at) = sizes.deadline() {
            let _ = core.orders.send(Order::Wake(at));
        }
        now_answer(Answer::Size(effective.into()))
    }

    // --- completion (spec §4.8) ---------------------------------------------------------------

    fn complete(&mut self, conn: ConnId, request_id: u64, complete: &pb::Complete) -> Outcome {
        let surface: SurfaceId = match id("surface", &complete.surface) {
            Ok(surface) => surface,
            Err(error) => return refuse(malformed(error)),
        };
        let text = match CompletionRequest::try_from(complete) {
            Ok(text) => text,
            Err(error) => return refuse(malformed(error)),
        };
        let deadline = client::completion_deadline(complete.deadline_ms);
        let Some(core) = self.core.as_ref() else { return refuse(not_found("surface")) };
        let Some(bound) = core.notebook.surfaces.get(&surface).map(|s| s.kernel) else {
            return refuse(not_found("surface"));
        };
        let kernel = bound.and_then(|id| core.notebook.kernel(id).map(|k| (id, k)));
        let cwd = kernel.and_then(|(_, k)| k.session().cwd().cloned());
        // Never while a run is in progress (spec §4.8): the kernel is asked only when idle.
        let (host, not_asked) = match kernel {
            Some((id, k)) if k.session().level() == KernelLevel::Full => {
                match (k.session().state(), k.phase()) {
                    (KernelState::Idle, HostPhase::Connected) => {
                        (core.hosts.get(&id).cloned(), KernelCompletion::Unavailable)
                    }
                    (KernelState::Busy(_) | KernelState::Starting, _) => {
                        (None, KernelCompletion::Busy)
                    }
                    _ => (None, KernelCompletion::Unavailable),
                }
            }
            _ => (None, KernelCompletion::Unavailable),
        };
        let scans = core.serving.scans.clone();
        let asked = Asked { host, not_asked, store: core.store.clone(), cwd, scans, surface };
        let Some(reply) = self.reply_slot(conn, COMPLETION_REPLY_BYTES) else {
            return Outcome::Read(Plan::default());
        };
        tokio::spawn(answer_completion(reply, request_id, text, deadline, asked));
        Outcome::Read(Plan::default())
    }
}

/// Reads lines `range` of `source` (whose size is `size`) into one reply that fits a frame,
/// in batches (`console_sync::fetch`).
///
/// Retention may have removed lines that the document does not say are removed yet: the store
/// reports a removal after its commit, and the document's delta follows once the hub has a
/// place in the store's queue for it (`crate::storage::Done::Pruned`). The reply's size starts
/// at the store's first kept line then, so that it never claims removed lines exist.
fn read_lines(
    store: &Store,
    source: OutputSource,
    range: std::ops::Range<u64>,
    mut size: OutputSize,
) -> Answer {
    if let Ok(stored) = store.output_size(source) {
        size.first_line = size.first_line.max(stored.first_line).min(size.lines);
    }
    let mut page = OutputPage::new(source, range.start, size, REPLY_LINE_BYTES);
    let mut next = range.start;
    'reading: while next < range.end {
        let end = next.saturating_add(READ_BATCH).min(range.end);
        let read = match store.read_lines(source, next..end) {
            Ok(read) => read,
            Err(error) => return Answer::Error(internal(error).into()),
        };
        if read.lines.is_empty() {
            break;
        }
        if read.first != page.next_line() {
            // Lines were removed meanwhile (retention): the reply starts at the first kept one.
            if !page.is_empty() {
                break;
            }
            page = OutputPage::new(source, read.first, size, REPLY_LINE_BYTES);
        }
        for line in &read.lines {
            if !page.push(line) {
                break 'reading;
            }
        }
        next = read.first + read.lines.len() as u64;
    }
    Answer::OutputLines(page.into_reply())
}

/// History entries a page holds when the client lets the daemon choose *(tunable)*.
const DEFAULT_HISTORY_PAGE: usize = 100;

fn domain_entry(entry: StoredEntry) -> HistoryEntry {
    HistoryEntry {
        run: entry.run,
        text: entry.text,
        surface: entry.surface,
        workspace: entry.workspace,
        cwd: entry.cwd,
        started_at: entry.started_at,
        status: entry.status,
    }
}

/// One page of the history `query` selects (spec §3.3), newest first: entries whose run ID is
/// below `after` ([`comes_after`]: whether or not the entry `after` names still exists), at
/// most `limit` (0: [`DEFAULT_HISTORY_PAGE`]), and whether more remain. The store applies every
/// filter (`console_store::history::HistoryPageQuery`, with `HistoryQuery::matches`' rule, which
/// is checked again here).
fn history_page(
    store: &Store,
    query: &HistoryQuery,
    after: Option<RunId>,
    limit: usize,
) -> Result<(Vec<HistoryEntry>, bool), StoreError> {
    let wanted = match limit {
        0 => DEFAULT_HISTORY_PAGE,
        n => n.min(MAX_HISTORY_PAGE - 1),
    };
    let (text, ignore_case) = match &query.text {
        None => (None, false),
        Some(filter) => (
            Some(match filter.mode {
                TextMatch::Prefix => StoreMatch::Prefix(filter.text.clone()),
                TextMatch::Substring => StoreMatch::Substring(filter.text.clone()),
            }),
            filter.ignore_case,
        ),
    };
    // One more than wanted tells whether more remain.
    let found = store.history_page(&HistoryPageQuery {
        workspace: query.workspace,
        cwd: query.directory.clone(),
        text,
        ignore_case,
        after,
        limit: wanted + 1,
    })?;
    let more = found.len() > wanted;
    let page = found
        .into_iter()
        .take(wanted)
        .map(domain_entry)
        .filter(|entry| comes_after(entry.run, after) && query.matches(entry))
        .collect();
    Ok((page, more))
}

/// Whom a completion asks, and what Console's own completions need.
struct Asked {
    /// The host task of a live, idle Full-level kernel; `None`: the kernel is not asked.
    host: Option<mpsc::UnboundedSender<HostRequest>>,
    /// Why the kernel is not asked, when it is not.
    not_asked: KernelCompletion,
    store: StoreHandle,
    /// The kernel session's last working directory, for path completion.
    cwd: Option<EnvPath>,
    /// The path scans of the daemon, and the surface asked about: one scan per surface.
    scans: ScanSlots,
    surface: SurfaceId,
}

/// Answers one `complete` within its deadline (spec §4.8). The kernel is asked, and Console's
/// earlier commands are read meanwhile. When the kernel answers in time, its items are followed
/// by the earlier commands read by then (or within [`HISTORY_GRACE`]). Path names are gathered
/// only when the kernel will not answer, or has not by [`KERNEL_SHARE`] of the deadline, in the
/// time left: a late kernel's reply still has them. What Console's own completions found when
/// their time was up is what the reply holds, `truncated` when they were cut short.
async fn answer_completion(
    reply: ReplySlot,
    request_id: u64,
    text: CompletionRequest,
    deadline: Duration,
    asked: Asked,
) {
    let start = Instant::now();
    let end = start + deadline;
    let mut history_read = {
        let (store, text) = (asked.store.clone(), text.clone());
        tokio::spawn(async move { store.read(move |store| history_items(store, &text)).await })
    };
    let scan = Arc::new(Scan::default());
    let mut scanning = None;
    let kernel = match &asked.host {
        Some(host) => {
            let (reply, mut answer) = oneshot::channel();
            if host.send(HostRequest::Complete { text: text.clone(), reply }).is_err() {
                Err(KernelCompletion::Unavailable)
            } else {
                let paths_from = start + deadline.mul_f64(KERNEL_SHARE);
                let answered = match tokio::time::timeout_at(paths_from, &mut answer).await {
                    Ok(answered) => Some(answered),
                    Err(_) => {
                        // Late so far: path names from now on, while the kernel may still answer.
                        scanning = start_scan(&asked, &text, &scan);
                        tokio::time::timeout_at(end, &mut answer).await.ok()
                    }
                };
                match answered {
                    Some(Ok(reply)) if reply.completions.kernel == KernelCompletion::Answered => {
                        Ok(reply.completions)
                    }
                    Some(Ok(reply)) => Err(reply.completions.kernel),
                    // The host connection broke meanwhile.
                    Some(Err(_)) => Err(KernelCompletion::Unavailable),
                    // Late: the answer is dropped when it comes (by its `req`).
                    None => Err(KernelCompletion::TimedOut),
                }
            }
        }
        None => Err(asked.not_asked),
    };
    let completions = match kernel {
        Ok(completions) => {
            scan.stop();
            let grace = (Instant::now() + HISTORY_GRACE).min(end);
            let (history, history_cut) = history_by(&mut history_read, grace).await;
            with_history(completions, history, history_cut, &text)
        }
        Err(kernel) => {
            // The kernel will not answer: path names, in what is left of the deadline, unless
            // they are being gathered already or the surface's last scan still runs.
            if scanning.is_none() && Instant::now() < end {
                scanning = start_scan(&asked, &text, &scan);
            }
            let (history, history_cut) = history_by(&mut history_read, end).await;
            let finished = match scanning {
                Some(scanning) => match tokio::time::timeout_at(end, scanning).await {
                    Ok(Ok(finished)) => finished,
                    Ok(Err(_)) => true,
                    // It stops at its next step; what it found so far is used.
                    Err(_) => false,
                },
                // The surface's last scan still runs, or no time was left.
                None => false,
            };
            scan.stop();
            let (path_items, paths_cut) = paths::items(&text, scan.found());
            let mut items = history;
            items.extend(path_items);
            let truncated = history_cut || paths_cut || !finished;
            bounded(Completions { items, truncated, kernel })
        }
    };
    let answer = Answer::Completions((&completions).into());
    let _ = reply.reply(message(request_id, answer));
}

/// Starts the surface's path scan on a blocking thread, unless its last one still runs.
fn start_scan(
    asked: &Asked,
    text: &CompletionRequest,
    scan: &Arc<Scan>,
) -> Option<tokio::task::JoinHandle<bool>> {
    let slot = asked.scans.take(asked.surface)?;
    let (scan, text, cwd) = (Arc::clone(scan), text.clone(), asked.cwd.clone());
    Some(tokio::task::spawn_blocking(move || {
        // The surface may scan again once this one has ended, stopped or not.
        let _slot = slot;
        paths::scan(&text, cwd.as_ref(), &scan)
    }))
}
/// The earlier commands the read found by `until`, and whether it was cut off then. A read cut
/// off is abandoned: not queued yet, or answering into the void, it holds no place in the
/// store's queue for longer than its read.
async fn history_by(
    read: &mut tokio::task::JoinHandle<Result<Vec<CompletionItem>, crate::storage::StoreGone>>,
    until: Instant,
) -> (Vec<CompletionItem>, bool) {
    match tokio::time::timeout_at(until, &mut *read).await {
        Ok(Ok(Ok(items))) => (items, false),
        // The store is gone; nothing to wait for.
        Ok(Ok(Err(_)) | Err(_)) => (Vec::new(), false),
        Err(_) => {
            read.abort();
            (Vec::new(), true)
        }
    }
}

/// The kernel's completions followed by Console's earlier commands (spec §3.3 "Console adds
/// history-based suggestions"), each resulting line once: a command whose line a kernel item
/// gives already is left out. `history_cut`: the history was not read in time.
fn with_history(
    mut completions: Completions,
    history: Vec<CompletionItem>,
    history_cut: bool,
    text: &CompletionRequest,
) -> Completions {
    let lines: HashSet<String> = completions
        .items
        .iter()
        .filter_map(|item| item.apply(text).map(|(line, _)| line))
        .collect();
    completions.items.extend(
        history
            .into_iter()
            .filter(|item| item.apply(text).is_some_and(|(line, _)| !lines.contains(&line))),
    );
    completions.truncated |= history_cut;
    bounded(completions)
}

/// At most [`MAX_COMPLETION_ITEMS`] items, `truncated` when some were left out.
fn bounded(mut completions: Completions) -> Completions {
    if completions.items.len() > MAX_COMPLETION_ITEMS {
        completions.items.truncate(MAX_COMPLETION_ITEMS);
        completions.truncated = true;
    }
    completions
}

/// Earlier commands that start with the line typed so far, newest first, each once: each
/// replaces the whole line.
fn history_items(store: &Store, text: &CompletionRequest) -> Vec<CompletionItem> {
    let typed = text.before.trim_start();
    let query = StoreQuery {
        text: Some(StoreMatch::Prefix(typed.to_owned())),
        limit: MAX_HISTORY_PAGE,
        ..StoreQuery::default()
    };
    let Ok(entries) = store.history(&query) else { return Vec::new() };
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for entry in entries {
        if items.len() >= MAX_HISTORY_ITEMS {
            break;
        }
        if entry.text == text.before || !seen.insert(entry.text.clone()) {
            continue;
        }
        let item = CompletionItem {
            text: entry.text,
            replace_before: u32_len(text.before.len()),
            replace_after: u32_len(text.after.len()),
            display: None,
            description: None,
            kind: Some(CompletionKind::CommandLine),
            source: CompletionSource::History,
        };
        // A command of several lines has control characters and is not offered.
        if item.validate().is_ok() {
            items.push(item);
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str, replace_before: usize, source: CompletionSource) -> CompletionItem {
        CompletionItem {
            text: text.into(),
            replace_before: u32_len(replace_before),
            replace_after: 0,
            display: None,
            description: None,
            kind: None,
            source,
        }
    }

    #[test]
    fn earlier_commands_follow_the_kernels_items_each_line_once() {
        let text = CompletionRequest { before: "git st".into(), after: String::new() };
        let kernel = Completions {
            items: vec![item("status", 2, CompletionSource::Kernel)],
            truncated: false,
            kernel: KernelCompletion::Answered,
        };
        let history = vec![
            item("git status", 6, CompletionSource::History),
            item("git stash", 6, CompletionSource::History),
        ];
        let merged = with_history(kernel.clone(), history.clone(), false, &text);
        let texts: Vec<&str> = merged.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["status", "git stash"], "`git status` is the kernel's line already");
        assert!(!merged.truncated);
        assert_eq!(merged.kernel, KernelCompletion::Answered);
        assert!(with_history(kernel, history, true, &text).truncated, "history read too late");

        let many = Completions {
            items: (0..MAX_COMPLETION_ITEMS)
                .map(|n| item(&format!("s{n}"), 2, CompletionSource::Kernel))
                .collect(),
            truncated: false,
            kernel: KernelCompletion::Answered,
        };
        let stash = vec![item("git stash", 6, CompletionSource::History)];
        let merged = with_history(many, stash, false, &text);
        assert_eq!(merged.items.len(), MAX_COMPLETION_ITEMS);
        assert!(merged.truncated, "the bound cut the history");
    }
}
