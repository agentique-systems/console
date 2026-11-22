//! OSC 52 clipboard writes (spec §5.6, §12.2; `docs/protocols/client.md` "Clipboard",
//! `docs/protocols/host.md` "Clipboard (1.2)").
//!
//! The daemon is the one authority. It keeps, per kernel session and in memory only, a
//! [`ClipboardSession`] (the verdict, at most one open question, at most one write held behind
//! it), the clients its open question went to, and the one client that writes. It decides from
//! its own setting for the kernel session's surface (`Notebook::clipboard_policy`: the strictest
//! of the settings of the workspaces that show it, client 2.3 "Workspace settings"; a workspace
//! with default settings, and a surface no workspace shows, has the daemon's `--clipboard`, Ask or
//! Deny, default Ask; the daemon's Deny is a floor) and the user's answer, never from anything a
//! session host says. A host is told a verdict at every connection, and the daemon keeps a state
//! for its session from then on. A change of
//! that setting (a settings change, a layout transaction, a view's close or reopen, a workspace's
//! deletion) is applied to every session with a state at once ("Settle on a setting change",
//! [`Hub::reapply_clipboard_policies`]). A daemon that restarts holds no verdict and asks again,
//! as does a restarted kernel (a new kernel session).
//!
//! * **Who is asked:** every client of client protocol 2.2 subscribed to the document of the
//!   kernel session's surface when the question opens. A 2.0 or 2.1 client never gets a
//!   clipboard message. With nobody to ask, a write is dropped and the session stays undecided;
//!   when every asked client is gone without answering, the question closes the same way.
//!   Either way the host is told undecided, so its next write may ask.
//! * **The answer** (`decide_clipboard`): only an answer to the open question counts, the first
//!   one; every asked client then gets `clipboard_settled` and closes its question, and the
//!   host hears the verdict.
//! * **One writer per machine:** an allow makes the client that answered the writer of the
//!   kernel session. Only it gets the session's writes (requests without `ask`): first the
//!   newest of the question's write and the write held behind it, then every later one. The
//!   other clients only close their questions. When the writer leaves, the session is undecided
//!   again and its next write asks again. (Under the setting Allow the writer is the
//!   longest-connected 2.2 client that shows the surface.)
//! * **Bounded per client:** a client's clipboard messages wait here until its queue has room
//!   (`Hub::pump` takes them before its other stream messages). Per kernel session at most one
//!   request and one settlement wait, a newer one replacing the one waiting in its place, and a
//!   request waits until the client's writer task has taken the one before it. So of a kernel
//!   session at most two writes are on their way to the writer, one in its queue and one
//!   waiting here: a program that writes in a loop floods neither the daemon nor a client.
//!
//! The text passes through and is never stored or logged.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use console_domain::clipboard::{
    ClipboardAction, ClipboardPolicy, ClipboardRequest, ClipboardSession, ClipboardVerdict,
    ClipboardWrite,
};
use console_domain::ids::{KernelSessionId, SurfaceId};
use console_protocol::client::{self, ClipboardSettled, pb};
use console_protocol::common::convert::id;
use console_protocol::common::{ErrorCode, RemoteError};

use super::{ConnId, Hub, Next, Outcome};
use crate::notebook::HostRequest;
use crate::ops::Answer;

/// A clipboard stream message waiting for room in a client's queue.
#[derive(Debug)]
struct Waiting {
    kernel: KernelSessionId,
    /// `clipboard_request` (true) or `clipboard_settled`.
    request: bool,
    body: Answer,
}

/// What the daemon keeps for one client's clipboard messages.
#[derive(Debug, Default)]
struct ClientMessages {
    /// Messages not in the client's queue yet, in order.
    waiting: VecDeque<Waiting>,
    /// Stream frames queued for the client since this record exists (by `Hub::pump`, the only
    /// place that queues stream frames).
    queued: u64,
    /// Per kernel session, the count of `queued` its last request was queued at: until the
    /// client's writer task has taken that many of them, it is in the client's queue.
    in_queue: HashMap<KernelSessionId, u64>,
}

/// One kernel session's writes (see the module documentation).
#[derive(Debug, Default)]
struct KernelClipboard {
    /// The verdict, the open question, and the newest write held while it is open.
    session: ClipboardSession,
    /// The setting last applied to the session (the strictest of the workspaces that show its
    /// surface): a change of it is applied with `ClipboardSession::policy_changed`.
    policy: ClipboardPolicy,
    /// The clients the open question went to.
    asked: BTreeSet<ConnId>,
    /// The one client that gets the session's writes.
    writer: Option<ConnId>,
}

/// The daemon's state for OSC 52 writes (see the module documentation).
#[derive(Debug, Default)]
pub struct Clipboards {
    kernels: HashMap<KernelSessionId, KernelClipboard>,
    clients: HashMap<ConnId, ClientMessages>,
}

impl Clipboards {
    /// The verdict in effect for `kernel` under the setting `policy`: the setting's when it
    /// decides (Allow, Deny), the session's under Ask (Undecided before any answer).
    fn verdict(&self, kernel: KernelSessionId, policy: ClipboardPolicy) -> ClipboardVerdict {
        match policy {
            ClipboardPolicy::Allow => ClipboardVerdict::Allow,
            ClipboardPolicy::Deny => ClipboardVerdict::Deny,
            ClipboardPolicy::Ask => self
                .kernels
                .get(&kernel)
                .map_or(ClipboardVerdict::Undecided, |k| k.session.verdict()),
        }
    }

    /// Whether the daemon keeps a state for `kernel` (tests).
    #[cfg(test)]
    pub(super) fn holds(&self, kernel: KernelSessionId) -> bool {
        self.kernels.contains_key(&kernel)
    }

    /// Queues `body` for `conn`; a waiting message of the same kind and kernel session is
    /// replaced in its place.
    fn push(&mut self, conn: ConnId, kernel: KernelSessionId, request: bool, body: Answer) {
        let messages = self.clients.entry(conn).or_default();
        match messages.waiting.iter_mut().find(|w| w.kernel == kernel && w.request == request) {
            Some(waiting) => waiting.body = body,
            None => messages.waiting.push_back(Waiting { kernel, request, body }),
        }
    }

    /// The next clipboard message for `conn` whose turn it is, given the stream frames its
    /// queue holds now, and the kernel session of a request (for [`Clipboards::queued`]). A
    /// request waits while the one before it of its kernel session is in the client's queue,
    /// and a settlement never overtakes a request of its kernel session that waits.
    fn next(
        &mut self,
        conn: ConnId,
        stream_frames: usize,
    ) -> Option<(Answer, Option<KernelSessionId>)> {
        let messages = self.clients.get_mut(&conn)?;
        let taken = messages.queued.saturating_sub(stream_frames as u64);
        messages.in_queue.retain(|_, at| *at > taken);
        let mut blocked = HashSet::new();
        let index = messages.waiting.iter().position(|waiting| {
            if blocked.contains(&waiting.kernel) {
                return false;
            }
            if waiting.request && messages.in_queue.contains_key(&waiting.kernel) {
                blocked.insert(waiting.kernel);
                return false;
            }
            true
        })?;
        let waiting = messages.waiting.remove(index)?;
        Some((waiting.body, waiting.request.then_some(waiting.kernel)))
    }

    /// `kernel` ended: its verdict ends with it (a restarted kernel is a new kernel session,
    /// which asks again).
    pub(super) fn kernel_ended(&mut self, kernel: KernelSessionId) {
        self.kernels.remove(&kernel);
    }

    /// `Hub::pump` queued a stream frame for `conn`: a clipboard request of `request`'s kernel
    /// session, or anything else.
    fn queued(&mut self, conn: ConnId, request: Option<KernelSessionId>) {
        if let Some(messages) = self.clients.get_mut(&conn) {
            messages.queued += 1;
            if let Some(kernel) = request {
                messages.in_queue.insert(kernel, messages.queued);
            }
        }
    }

    /// `conn` left: its waiting messages go; what it wrote or was asked for closes. Returns
    /// what to do for each kernel session it concerned.
    fn client_left(&mut self, conn: ConnId) -> Vec<(KernelSessionId, Vec<ClipboardAction>)> {
        self.clients.remove(&conn);
        let mut closed = Vec::new();
        for (kernel, state) in &mut self.kernels {
            if state.writer == Some(conn) {
                state.writer = None;
                if state.policy == ClipboardPolicy::Ask {
                    // The allow was this client's: the session asks again.
                    *state = KernelClipboard { policy: state.policy, ..KernelClipboard::default() };
                    closed
                        .push((*kernel, vec![ClipboardAction::TellHost(state.session.verdict())]));
                    continue;
                }
            }
            if state.asked.remove(&conn) && state.asked.is_empty() {
                closed.push((*kernel, state.session.abandon()));
            }
        }
        closed
    }
}

impl Hub {
    /// The verdict the host of `kernel` hears when its connection is resumed (host.md
    /// "Clipboard (1.2)": on every connection, Undecided when there is none).
    ///
    /// From then on the daemon keeps a state for the live kernel session, with the setting the
    /// verdict came from, so that a later change of the setting reaches its host
    /// ([`Hub::reapply_clipboard_policies`]): a host told Deny at its connection drops every
    /// write, so no write would ever make one.
    #[must_use]
    pub fn clipboard_host_verdict(&mut self, kernel: KernelSessionId) -> ClipboardVerdict {
        let policy = self.clipboard_policy_of(kernel);
        let Some(core) = self.core.as_mut() else { return ClipboardVerdict::Undecided };
        let live = core.notebook.kernel(kernel).is_some_and(|k| k.session().state().is_live());
        if live {
            let created = !core.clipboards.kernels.contains_key(&kernel);
            let state = core.clipboards.kernels.entry(kernel).or_default();
            let actions = if created {
                // The host hears the setting's verdict now: nothing else to tell.
                state.policy = policy;
                let _ = state.session.policy_changed(policy);
                Vec::new()
            } else if state.policy != policy {
                state.policy = policy;
                state.session.policy_changed(policy)
            } else {
                Vec::new()
            };
            self.clipboard_actions(kernel, actions);
        }
        let Some(core) = self.core.as_ref() else { return ClipboardVerdict::Undecided };
        core.clipboards.verdict(kernel, policy)
    }

    /// The clipboard setting for the kernel session `kernel` now: the strictest of the settings
    /// of the workspaces that show its surface (`Notebook::clipboard_policy`).
    fn clipboard_policy_of(&self, kernel: KernelSessionId) -> ClipboardPolicy {
        let Some(core) = self.core.as_ref() else { return ClipboardPolicy::default() };
        match core.notebook.kernel(kernel).map(|live| live.session().surface()) {
            Some(surface) => core.notebook.clipboard_policy(surface),
            None => core.notebook.clipboard_default,
        }
    }

    /// Applies the clipboard setting now in effect to every kernel session the daemon keeps a
    /// clipboard state for, where it changed (client.md "Workspace settings": a settings change,
    /// a layout transaction, a view's close or reopen, or a workspace's deletion): an open
    /// question the new setting decides is settled as an answer would settle it, and the host is
    /// told a changed verdict. Called under the lock of the change, before any later request.
    pub(super) fn reapply_clipboard_policies(&mut self) {
        let Some(core) = self.core.as_ref() else { return };
        let kernels: Vec<KernelSessionId> = core.clipboards.kernels.keys().copied().collect();
        for kernel in kernels {
            let policy = self.clipboard_policy_of(kernel);
            let Some(core) = self.core.as_mut() else { return };
            let Some(state) = core.clipboards.kernels.get_mut(&kernel) else { continue };
            if state.policy == policy {
                continue;
            }
            state.policy = policy;
            let actions = state.session.policy_changed(policy);
            self.clipboard_actions(kernel, actions);
        }
    }

    /// The host of `kernel` reported an OSC 52 write: decided by the setting, by the session's
    /// verdict, or asked about. A write of a kernel session that is not live (it ended
    /// meanwhile) is dropped, and no state is made for it.
    pub fn host_clipboard(&mut self, kernel: KernelSessionId, write: ClipboardWrite) {
        let Some((_, clients)) = self.clipboard_clients(kernel) else {
            tracing::debug!(kernel_session = %kernel, "a clipboard write of a kernel session that is not live was dropped");
            return;
        };
        let policy = self.clipboard_policy_of(kernel);
        let Some(core) = self.core.as_mut() else { return };
        let state = core.clipboards.kernels.entry(kernel).or_default();
        state.policy = policy;
        let actions = state.session.write(policy, write, !clients.is_empty());
        self.clipboard_actions(kernel, actions);
    }

    /// `decide_clipboard` (client protocol 2.2) of `conn`: the user's answer to the open
    /// question about `kernel`'s writes. An allow that counts makes `conn` the session's
    /// writer. Answered with the verdict in effect; `NOT_FOUND` for a kernel session that is
    /// not live.
    pub(super) fn decide_clipboard(
        &mut self,
        conn: ConnId,
        decide: &pb::DecideClipboard,
    ) -> Outcome {
        let refuse = |error: RemoteError| Outcome::Now(Answer::Error(error.into()), Next::Continue);
        let kernel: KernelSessionId = match id("kernel_session", &decide.kernel_session) {
            Ok(kernel) => kernel,
            Err(error) => {
                return refuse(RemoteError::new(ErrorCode::Unsupported, error.to_string()));
            }
        };
        let policy = self.clipboard_policy_of(kernel);
        let Some(core) = self.core.as_mut() else {
            return refuse(RemoteError::new(ErrorCode::NotFound, "no such kernel session"));
        };
        let live = core.notebook.kernel(kernel).is_some_and(|k| k.session().state().is_live());
        if !live {
            return refuse(RemoteError::new(ErrorCode::NotFound, "no such live kernel session"));
        }
        let actions = match core.clipboards.kernels.get_mut(&kernel) {
            Some(state) => {
                // The session delivers the newest of the question's write and the one held
                // behind it (`ClipboardSession::answer`).
                let (verdict, actions) = state.session.answer(decide.allow);
                if verdict == ClipboardVerdict::Allow && !actions.is_empty() {
                    state.writer = Some(conn);
                }
                actions
            }
            None => Vec::new(),
        };
        let verdict = core.clipboards.verdict(kernel, policy);
        self.clipboard_actions(kernel, actions);
        let settled = ClipboardSettled { kernel_session: kernel, verdict };
        Outcome::Now(Answer::ClipboardDecided((&settled).into()), Next::Continue)
    }

    /// `conn` left: its waiting messages go; a session it was the writer of is undecided again
    /// (its next write asks again), and a question whose every asked client is gone closes
    /// (the host may ask again).
    pub(super) fn clipboard_client_left(&mut self, conn: ConnId) {
        let Some(core) = self.core.as_mut() else { return };
        for (kernel, actions) in core.clipboards.client_left(conn) {
            self.clipboard_actions(kernel, actions);
        }
    }

    /// The surface of the live kernel session `kernel` and the clients a question about it
    /// goes to: those of client protocol 2.2 subscribed to the surface's document, in
    /// connection order. `None` when the kernel session is not live.
    fn clipboard_clients(&self, kernel: KernelSessionId) -> Option<(SurfaceId, Vec<ConnId>)> {
        let core = self.core.as_ref()?;
        let session = core.notebook.kernel(kernel)?.session();
        if !session.state().is_live() {
            return None;
        }
        let surface = session.surface();
        let document = core.notebook.surfaces.get(&surface).map(|surface| surface.document);
        let subscribers =
            document.map(|d| core.serving.sync.document_subscribers(d)).unwrap_or_default();
        let speaks = |conn: &ConnId| self.versions.get(conn).is_some_and(|v| *v >= client::V2_2);
        let mut clients: Vec<ConnId> = subscribers.into_iter().filter(speaks).collect();
        clients.sort_unstable();
        Some((surface, clients))
    }

    /// Carries out what a kernel session's [`ClipboardSession`] says, in order (client.md
    /// "Clipboard"), and pulls the stream of every client it queued something for.
    fn clipboard_actions(&mut self, kernel: KernelSessionId, actions: Vec<ClipboardAction>) {
        if actions.is_empty() {
            return;
        }
        let (surface, clients) = self.clipboard_clients(kernel).unwrap_or_default();
        let mut woken = BTreeSet::new();
        for action in actions {
            let Some(core) = self.core.as_mut() else { return };
            let clipboards = &mut core.clipboards;
            let request = |write: ClipboardWrite, ask: bool| {
                let request = ClipboardRequest { kernel_session: kernel, surface, write, ask };
                Answer::ClipboardRequest((&request).into())
            };
            match action {
                ClipboardAction::Deliver(write) => {
                    let state = clipboards.kernels.entry(kernel).or_default();
                    // The one writer: the client that allowed; under the setting Allow the
                    // longest-connected client that shows the surface.
                    if state.writer.is_none() {
                        state.writer = clients.first().copied();
                    }
                    if let Some(writer) = state.writer {
                        clipboards.push(writer, kernel, true, request(write, false));
                        woken.insert(writer);
                    }
                }
                ClipboardAction::Ask(write) => {
                    for conn in &clients {
                        clipboards.push(*conn, kernel, true, request(write.clone(), true));
                        woken.insert(*conn);
                    }
                    let state = clipboards.kernels.entry(kernel).or_default();
                    state.asked = clients.iter().copied().collect();
                }
                ClipboardAction::Settle(verdict) => {
                    let asked = clipboards
                        .kernels
                        .get_mut(&kernel)
                        .map(|state| std::mem::take(&mut state.asked))
                        .unwrap_or_default();
                    let settled = ClipboardSettled { kernel_session: kernel, verdict };
                    for conn in asked {
                        clipboards.push(
                            conn,
                            kernel,
                            false,
                            Answer::ClipboardSettled((&settled).into()),
                        );
                        woken.insert(conn);
                    }
                }
                ClipboardAction::TellHost(verdict) => {
                    if !self.host_request(kernel, HostRequest::Clipboard(verdict)) {
                        tracing::debug!(kernel_session = %kernel, "no host task for a clipboard verdict");
                    }
                }
            }
        }
        for conn in woken {
            self.pump(conn);
        }
    }

    /// The next clipboard message for `conn`, if its turn has come (see [`Clipboards`]); for
    /// `Hub::pump`, which queues it and reports it with [`Hub::clipboard_queued`].
    pub(super) fn next_clipboard(
        &mut self,
        conn: ConnId,
        stream_frames: usize,
    ) -> Option<(Answer, Option<KernelSessionId>)> {
        self.core.as_mut()?.clipboards.next(conn, stream_frames)
    }

    /// `Hub::pump` queued a stream frame for `conn`; `request` names the kernel session of a
    /// clipboard request.
    pub(super) fn clipboard_queued(&mut self, conn: ConnId, request: Option<KernelSessionId>) {
        if let Some(core) = self.core.as_mut() {
            core.clipboards.queued(conn, request);
        }
    }
}
