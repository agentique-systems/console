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
//!   before them, so a fetch sees every line whose size a delta reported.
//! * **Input** is numbered here, in one order per kernel session across clients (spec §4.6),
//!   answered at once with its number, and queued behind the work already queued on the store
//!   thread, so it never overtakes a `submit_run` or `launch` planned before it. One paste is
//!   open per kernel session (`PasteOrder`); its end is sent by the daemon when the pasting
//!   client leaves or the paste sees no part for 5 s. Input on its way to a host is bounded
//!   (`crate::serving::InputGate`): beyond it a client gets `BUSY`.
//! * **Resize** follows the size authority (spec §7.6), debounced and clamped to 20 × 4.
//! * **Completion** (spec §4.8) asks a live, idle Full-level kernel through a host of protocol
//!   1.1 and answers within the client's deadline; Console's own history and path completions
//!   answer when the kernel is busy, cannot complete, or is late (whose answer is dropped).
//!
//! Closing a connection ends its subscriptions and nothing else (spec §7.5).

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionRequest, CompletionSource, Completions,
    KernelCompletion,
};
use console_domain::document::DocumentChange;
use console_domain::env::EnvPath;
use console_domain::history::{HistoryEntry, HistoryQuery, TextMatch};
use console_domain::ids::{DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::input::{InputEvent, PASTE_TIMEOUT_MS, PasteRefusal};
use console_domain::kernel::{KernelLevel, KernelSessionInfo, KernelState, TerminalSize};
use console_domain::output::{OutputSize, OutputSource};
use console_protocol::client::{self, pb, take_page};
use console_protocol::common::convert::{id, optional_id};
use console_protocol::common::{ErrorCode, RemoteError, STREAM_TARGET_LEN, pb as common_pb};
use console_protocol::host::HostCommand;
use console_store::history::MAX_HISTORY_PAGE;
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
use crate::outlet::Outlet;
use crate::serving::{PUMP_BYTES, PUMP_FRAMES};
use crate::storage::{Permit, Step, StoreHandle};

/// History completions offered at most *(tunable)*.
const MAX_HISTORY_ITEMS: usize = 32;

/// Directory entries looked at for one path completion at most *(tunable)*.
const MAX_SCANNED_ENTRIES: usize = 4096;

/// Path completions offered at most *(tunable)*.
const MAX_PATH_ITEMS: usize = 256;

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
                let Some(core) = self.core.as_mut() else { return None };
                let infos: Vec<KernelSessionInfo> = core.notebook.kernel_infos().collect();
                match core.serving.sync.subscribe_kernel_sessions(conn, &infos) {
                    Ok(()) => done(),
                    Err(error) => refuse(internal(error)),
                }
            }
            Request::UnsubscribeKernelSessions(_) => {
                if let Some(core) = self.core.as_mut() {
                    core.serving.sync.unsubscribe_kernel_sessions(conn);
                }
                done()
            }
            Request::FetchOutput(fetch) => self.fetch_output(conn, request_id, fetch),
            Request::Input(input) => self.input(conn, input),
            Request::Resize(resize) => self.resize(conn, resize),
            Request::Complete(complete) => self.complete(conn, request_id, complete),
            Request::QueryHistory(query) => self.query_history(conn, request_id, query),
            _ => return None,
        })
    }

    // --- stream messages ----------------------------------------------------------------------

    /// Queues the next stream messages of `conn` while its queue holds less than
    /// [`PUMP_BYTES`] and [`PUMP_FRAMES`] (`crate::serving`). Called after an answer, after
    /// published changes, and when the client's writer made room (`crate::conn`).
    pub fn pump(&mut self, conn: ConnId) {
        let Some(outlet) = self.clients.get(&conn).cloned() else { return };
        let Some(core) = self.core.as_mut() else { return };
        while outlet.queued_bytes() < PUMP_BYTES
            && outlet.backlog().is_some_and(|frames| frames < PUMP_FRAMES)
        {
            let Some(body) = core.serving.sync.next(conn) else { break };
            if !outlet.stream(message(0, body)) {
                break;
            }
        }
    }

    fn pump_all(&mut self, conns: BTreeSet<ConnId>) {
        for conn in conns {
            self.pump(conn);
        }
    }

    /// Hands the notebook's changes to the sync service, in order: deltas to document
    /// subscribers, the end of a run to its screen's watchers, kernel session records to their
    /// subscribers.
    pub(super) fn publish_to_clients(&mut self, changes: &Changes) {
        let Some(core) = self.core.as_mut() else { return };
        let serving = &mut core.serving;
        let mut woken = BTreeSet::new();
        for delta in &changes.deltas {
            match serving.sync.publish(delta) {
                Ok(clients) => woken.extend(clients),
                Err(error) => tracing::error!(%error, "a document change could not be published"),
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

    /// A client left: its subscriptions end; runs nobody watches any more are unwatched at their
    /// hosts, its open paste is ended, and it is no longer a size authority. Those requests
    /// travel behind the work queued before them, at the next tick.
    pub(super) fn serving_client_left(&mut self, conn: ConnId) {
        let Some(core) = self.core.as_mut() else { return };
        let serving = &mut core.serving;
        let mut outbox = Vec::new();
        for run in serving.sync.client_left(conn) {
            if let Some(kernel) = core.notebook.executing(run) {
                let unwatch = HostCommand::WatchScreen { run, watch: false };
                outbox.push((kernel, HostRequest::Command(unwatch)));
            }
        }
        let kernels: Vec<KernelSessionId> = serving.pastes.keys().copied().collect();
        for kernel in kernels {
            let ended = serving.pastes.get_mut(&kernel).and_then(|order| order.client_gone(conn));
            if let Some((run, ending)) = ended {
                serving.paste_deadlines.remove(&kernel);
                outbox.push(serving.own_input(kernel, run, ending));
            }
        }
        for sizes in serving.sizes.values_mut() {
            sizes.left(conn);
        }
        if !outbox.is_empty() {
            serving.outbox.extend(outbox);
            self.wake_at(Instant::now());
        }
    }

    /// Asks the executor for a [`Hub::serving_tick`] at `at`.
    fn wake_at(&self, at: Instant) {
        if let Some(core) = &self.core {
            let _ = core.orders.send(Order::Wake(at));
        }
    }

    /// What is due in the serving layer: the end of pastes that saw no part for 5 s, the host
    /// requests kept for this tick, and debounced resizes. Queued behind the work queued
    /// before it, with `permit` (`None` when the store is gone: nothing is queued then).
    pub fn serving_tick(&mut self, permit: Option<Permit>) {
        let Some(core) = self.core.as_mut() else { return };
        let now = Now::current();
        let serving = &mut core.serving;
        let mut plan = Plan::after_queued_work();
        let mut any = false;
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
        for (kernel, request) in serving.outbox.drain(..) {
            plan.effect(Effect::Host { kernel, request });
            any = true;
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
        let next = core.serving.deadline();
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
        let Some(outlet) = self.clients.get(&conn).cloned() else {
            return Outcome::Read(Plan::default());
        };
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            let answer = read_lines(store, source, range, size);
            let _ = outlet.reply(message(request_id, answer));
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
        let Some(outlet) = self.clients.get(&conn).cloned() else {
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
            let _ = outlet.reply(message(request_id, answer));
        })));
        Outcome::Read(plan)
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
        let Some(core) = self.core.as_mut() else { return refuse(busy("no kernel")) };
        let Some(kernel) = core.notebook.executing(run) else {
            return refuse(busy("the run is not running"));
        };
        let applied = core.notebook.kernel_size(kernel);
        let now = Now::current();
        let serving = &mut core.serving;
        // An open paste that saw no part for 5 s ends first, in order before this event, also
        // when this event is refused.
        let mut plan = Plan::after_queued_work();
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
        let bytes = (common_pb::InputEvent::from(&event).encoded_len() + 64) as u64;
        let Some(ticket) = serving.gate(kernel).enter(bytes) else {
            return refused(busy("the kernel session's input is backed up"), plan);
        };
        let order = serving.pastes.entry(kernel).or_default();
        match order.admit(conn, run, &event, now.wall) {
            Ok(()) => {}
            Err(PasteRefusal::PasteOpen) => {
                return refused(busy("a paste is in progress on this kernel session"), plan);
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
        // Keyboard input makes this client the size authority (spec §7.6).
        if matches!(event, InputEvent::Key(_) | InputEvent::Text(_) | InputEvent::Paste(_))
            && let Some(applied) = applied
        {
            let sizes = serving.sizes.entry(kernel).or_default();
            sizes.typed(conn, applied, now.mono);
            if let Some(at) = sizes.deadline() {
                let _ = core.orders.send(Order::Wake(at));
            }
        }
        let seq = serving.orders.entry(kernel).or_default().assign();
        let request = HostRequest::Input { run, seq, event, ticket: Some(ticket) };
        plan.effect(Effect::Host { kernel, request });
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
        let Some(outlet) = self.clients.get(&conn).cloned() else {
            return Outcome::Read(Plan::default());
        };
        let asked = Asked { host, not_asked, store: core.store.clone(), cwd };
        tokio::spawn(answer_completion(outlet, request_id, text, deadline, asked));
        Outcome::Read(Plan::default())
    }
}

/// Reads lines `range` of `source` (whose size is `size`) into one reply that fits a frame,
/// in batches (`console_sync::fetch`).
fn read_lines(
    store: &Store,
    source: OutputSource,
    range: std::ops::Range<u64>,
    size: OutputSize,
) -> Answer {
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

/// One page of the history `query` selects (spec §3.3), newest first, after the entry of run
/// `after`, at most `limit` entries (0: [`DEFAULT_HISTORY_PAGE`]), and whether more remain.
/// The store compares text exactly; a text filter that ignores case is applied here, with
/// `HistoryQuery::matches`, which defines what a query selects.
fn history_page(
    store: &Store,
    query: &HistoryQuery,
    after: Option<RunId>,
    limit: usize,
) -> Result<(Vec<HistoryEntry>, bool), StoreError> {
    let wanted = match limit {
        0 => DEFAULT_HISTORY_PAGE,
        n => n.min(MAX_HISTORY_PAGE),
    };
    let mut before = match after {
        None => None,
        Some(run) => match store.history_entry(run)? {
            Some(entry) => Some(entry.id),
            // Pruned meanwhile: nothing is older that the client has not seen.
            None => return Ok((Vec::new(), false)),
        },
    };
    let text =
        query.text.as_ref().filter(|filter| !filter.ignore_case).map(|filter| match filter.mode {
            TextMatch::Prefix => StoreMatch::Prefix(filter.text.clone()),
            TextMatch::Substring => StoreMatch::Substring(filter.text.clone()),
        });
    let mut page = Vec::new();
    loop {
        let batch = store.history(&StoreQuery {
            workspace: query.workspace,
            cwd: query.directory.clone(),
            text: text.clone(),
            before,
            limit: MAX_HISTORY_PAGE,
        })?;
        let exhausted = batch.len() < MAX_HISTORY_PAGE;
        for entry in batch {
            before = Some(entry.id);
            let entry = domain_entry(entry);
            if !query.matches(&entry) {
                continue;
            }
            if page.len() == wanted {
                return Ok((page, true));
            }
            page.push(entry);
        }
        if exhausted {
            return Ok((page, false));
        }
    }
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
}

/// Answers one `complete` within its deadline (spec §4.8): the kernel's completions when it
/// answers in time, otherwise Console's own (computed meanwhile, within the same deadline).
async fn answer_completion(
    outlet: std::sync::Arc<Outlet>,
    request_id: u64,
    text: CompletionRequest,
    deadline: Duration,
    asked: Asked,
) {
    let end = Instant::now() + deadline;
    let own = tokio::spawn(own_completions(asked.store, text.clone(), asked.cwd));
    let kernel = match asked.host {
        Some(host) => {
            let (reply, answer) = oneshot::channel();
            if host.send(HostRequest::Complete { text, reply }).is_err() {
                Err(KernelCompletion::Unavailable)
            } else {
                match tokio::time::timeout_at(end, answer).await {
                    Ok(Ok(reply)) => Ok(reply.completions),
                    // The host connection broke meanwhile.
                    Ok(Err(_)) => Err(KernelCompletion::Unavailable),
                    // Late: the answer is dropped when it comes (by its `req`).
                    Err(_) => Err(KernelCompletion::TimedOut),
                }
            }
        }
        None => Err(asked.not_asked),
    };
    let completions = match kernel {
        Ok(completions) if completions.kernel == KernelCompletion::Answered => completions,
        Ok(completions) => own_answer(own, end, completions.kernel).await,
        Err(kernel) => own_answer(own, end, kernel).await,
    };
    let answer = Answer::Completions((&completions).into());
    let _ = outlet.reply(message(request_id, answer));
}

async fn own_answer(
    own: tokio::task::JoinHandle<Vec<CompletionItem>>,
    end: Instant,
    kernel: KernelCompletion,
) -> Completions {
    let items = match tokio::time::timeout_at(end, own).await {
        Ok(Ok(items)) => items,
        _ => Vec::new(),
    };
    Completions { items, truncated: false, kernel }
}

/// Console's own completions (spec §4.8): earlier commands that start with the text before the
/// cursor, and names in the directory of the word being typed.
async fn own_completions(
    store: StoreHandle,
    text: CompletionRequest,
    cwd: Option<EnvPath>,
) -> Vec<CompletionItem> {
    let for_history = text.clone();
    let history = store.read(move |store| history_items(store, &for_history));
    let paths = tokio::task::spawn_blocking(move || path_items(&text, cwd.as_ref()));
    let (history, paths) = tokio::join!(history, paths);
    let mut items = history.unwrap_or_default();
    items.extend(paths.unwrap_or_default());
    items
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

/// Names in the directory of the word before the cursor that start with what is typed of it,
/// read as the user from the kernel's last working directory (spec §4.8). Paths of a WSL
/// distribution are not read from the host.
fn path_items(text: &CompletionRequest, cwd: Option<&EnvPath>) -> Vec<CompletionItem> {
    let Some(EnvPath::Host(cwd)) = cwd else { return Vec::new() };
    let word = text.before.rsplit(char::is_whitespace).next().unwrap_or_default();
    let cut = word.rfind(['/', '\\']).map_or(0, |at| at + 1);
    let (dir, typed) = word.split_at(cut);
    let base: PathBuf =
        if Path::new(dir).is_absolute() { PathBuf::from(dir) } else { cwd.join(dir) };
    let Ok(entries) = std::fs::read_dir(&base) else { return Vec::new() };
    let separator = if dir.contains('\\') {
        '\\'
    } else if dir.contains('/') {
        '/'
    } else {
        std::path::MAIN_SEPARATOR
    };
    let mut names: Vec<(String, bool)> = entries
        .take(MAX_SCANNED_ENTRIES)
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let matches =
                name.get(..typed.len()).is_some_and(|head| head.eq_ignore_ascii_case(typed));
            // Hidden names only when asked for.
            if !matches || (typed.is_empty() && name.starts_with('.')) {
                return None;
            }
            let directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
            Some((name, directory))
        })
        .collect();
    names.sort();
    names
        .into_iter()
        .take(MAX_PATH_ITEMS)
        .map(|(name, directory)| CompletionItem {
            text: if directory {
                format!("{dir}{name}{separator}")
            } else {
                format!("{dir}{name}")
            },
            replace_before: u32_len(word.len()),
            replace_after: 0,
            display: None,
            description: None,
            kind: Some(if directory { CompletionKind::Directory } else { CompletionKind::File }),
            source: CompletionSource::Path,
        })
        .filter(|item| item.validate().is_ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_completion_offers_the_names_that_continue_the_word() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::create_dir(dir.path().join("src").join("bin")).unwrap();
        std::fs::write(dir.path().join("Setup.ps1"), "").unwrap();
        std::fs::write(dir.path().join("server.log"), "").unwrap();
        std::fs::write(dir.path().join(".hidden"), "").unwrap();
        let cwd = EnvPath::Host(dir.path().to_path_buf());
        let request =
            |before: &str| CompletionRequest { before: before.into(), after: String::new() };

        let items = path_items(&request("cat se"), Some(&cwd));
        let texts: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["Setup.ps1", "server.log"], "ASCII case is ignored");
        assert!(items.iter().all(|i| i.replace_before == 2 && i.source == CompletionSource::Path));

        let items = path_items(&request("cd s"), Some(&cwd));
        let dir_item = items.iter().find(|i| i.kind == Some(CompletionKind::Directory)).unwrap();
        assert_eq!(dir_item.text, format!("src{}", std::path::MAIN_SEPARATOR));

        let items = path_items(&request("ls src/b"), Some(&cwd));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "src/bin/");
        assert_eq!(items[0].replace_before, 5);
        let applied = items[0].apply(&request("ls src/b")).unwrap();
        assert_eq!(applied.0, "ls src/bin/");

        let all = path_items(&request("ls "), Some(&cwd));
        assert!(all.iter().all(|i| !i.text.starts_with('.')), "hidden names only when asked");
        assert_eq!(path_items(&request("ls ."), Some(&cwd)).len(), 1);
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home".into() };
        assert!(path_items(&request("ls "), Some(&wsl)).is_empty());
        assert!(path_items(&request("ls "), None).is_empty());
    }
}
