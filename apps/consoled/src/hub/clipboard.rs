//! OSC 52 clipboard writes (spec §5.6, §12.2; `docs/protocols/client.md` "Clipboard",
//! `docs/protocols/host.md` "Clipboard (1.2)").
//!
//! The daemon is the one authority. It keeps, per kernel session and in memory only, a
//! [`ClipboardSession`] (the verdict, at most one open question, at most one write held behind
//! it) and the clients its open question went to. It decides from its own setting
//! ([`Clipboards::policy`], the daemon's `--clipboard`, default Ask: every workspace has it until
//! workspace settings exist) and the user's answer, never from anything a session host says. A
//! daemon that restarts holds no verdict and asks again, as does a restarted kernel (a new
//! kernel session).
//!
//! * **Who is asked, and who gets a write:** every client of client protocol 2.2 subscribed to
//!   the document of the kernel session's surface when it happens. A 2.0 or 2.1 client never
//!   gets a clipboard message. With nobody to ask, a write is dropped and the session stays
//!   undecided; when every asked client is gone without answering, the question closes the same
//!   way. Either way the host is told undecided, so its next write may ask.
//! * **The answer** (`decide_clipboard`): only an answer to the open question counts, the first
//!   one; every asked client then gets `clipboard_settled` (after the held write, on an allow),
//!   and the host hears the verdict.
//! * **Bounded per client:** a client's clipboard messages wait here until its queue has room
//!   (`Hub::pump` takes them before its other stream messages). Per kernel session at most one
//!   request and one settlement wait, a newer one replacing the one waiting in its place, and a
//!   request waits until the client's writer has taken the one before it. So after an allow at
//!   most one write of a kernel session is in a client's queue and at most one waits here: a
//!   program that writes in a loop floods neither the daemon nor a client.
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
    /// client's writer has taken that many of them, it is in the client's queue.
    in_queue: HashMap<KernelSessionId, u64>,
}

/// One kernel session's writes: the daemon's state and the clients its open question went to.
#[derive(Debug, Default)]
struct KernelClipboard {
    session: ClipboardSession,
    asked: BTreeSet<ConnId>,
}

/// The daemon's state for OSC 52 writes (see the module documentation).
#[derive(Debug, Default)]
pub struct Clipboards {
    policy: ClipboardPolicy,
    kernels: HashMap<KernelSessionId, KernelClipboard>,
    clients: HashMap<ConnId, ClientMessages>,
}

impl Clipboards {
    /// No kernel session asked anything yet; the setting is `policy`.
    #[must_use]
    pub fn new(policy: ClipboardPolicy) -> Self {
        Self { policy, ..Self::default() }
    }

    /// The daemon's setting for every workspace (spec §12.2 "per-workspace setting"; until
    /// workspace settings exist every workspace has the daemon's), so for every surface
    /// ([`ClipboardPolicy::strictest`] of equal settings).
    #[must_use]
    pub fn policy(&self) -> ClipboardPolicy {
        self.policy
    }

    /// The verdict in effect for `kernel`: the setting's when it decides (Allow, Deny), the
    /// session's under Ask (Undecided before any answer).
    fn verdict(&self, kernel: KernelSessionId) -> ClipboardVerdict {
        match self.policy {
            ClipboardPolicy::Allow => ClipboardVerdict::Allow,
            ClipboardPolicy::Deny => ClipboardVerdict::Deny,
            ClipboardPolicy::Ask => self
                .kernels
                .get(&kernel)
                .map_or(ClipboardVerdict::Undecided, |k| k.session.verdict()),
        }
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
    /// and a settlement never overtakes a request of its kernel session.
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
}

impl Hub {
    /// The verdict the host of `kernel` hears when its connection is resumed (host.md
    /// "Clipboard (1.2)": on every connection, Undecided when there is none).
    #[must_use]
    pub fn clipboard_host_verdict(&self, kernel: KernelSessionId) -> ClipboardVerdict {
        self.core
            .as_ref()
            .map_or(ClipboardVerdict::Undecided, |core| core.clipboards.verdict(kernel))
    }

    /// The host of `kernel` reported an OSC 52 write: decided by the setting, by the session's
    /// verdict, or asked about.
    pub fn host_clipboard(&mut self, kernel: KernelSessionId, write: ClipboardWrite) {
        let Some((_, clients)) = self.clipboard_clients(kernel) else {
            tracing::debug!(kernel_session = %kernel, "a clipboard write of a kernel session that is not live was dropped");
            return;
        };
        let Some(core) = self.core.as_mut() else { return };
        let policy = core.clipboards.policy;
        let state = core.clipboards.kernels.entry(kernel).or_default();
        let actions = state.session.write(policy, write, !clients.is_empty());
        self.clipboard_actions(kernel, actions);
    }

    /// `decide_clipboard` (client protocol 2.2): the user's answer to the open question about
    /// `kernel`'s writes. Answered with the verdict in effect; `NOT_FOUND` for a kernel session
    /// that is not live.
    pub(super) fn decide_clipboard(&mut self, decide: &pb::DecideClipboard) -> Outcome {
        let refuse = |error: RemoteError| Outcome::Now(Answer::Error(error.into()), Next::Continue);
        let kernel: KernelSessionId = match id("kernel_session", &decide.kernel_session) {
            Ok(kernel) => kernel,
            Err(error) => {
                return refuse(RemoteError::new(ErrorCode::Unsupported, error.to_string()));
            }
        };
        let Some(core) = self.core.as_mut() else {
            return refuse(RemoteError::new(ErrorCode::NotFound, "no such kernel session"));
        };
        let live = core.notebook.kernel(kernel).is_some_and(|k| k.session().state().is_live());
        if !live {
            return refuse(RemoteError::new(ErrorCode::NotFound, "no such live kernel session"));
        }
        let actions = match core.clipboards.kernels.get_mut(&kernel) {
            Some(state) => state.session.answer(decide.allow).1,
            None => Vec::new(),
        };
        let verdict = core.clipboards.verdict(kernel);
        self.clipboard_actions(kernel, actions);
        let settled = ClipboardSettled { kernel_session: kernel, verdict };
        Outcome::Now(Answer::ClipboardDecided((&settled).into()), Next::Continue)
    }

    /// `conn` left: its waiting messages go, and a question whose every asked client is gone
    /// closes (the host may ask again).
    pub(super) fn clipboard_client_left(&mut self, conn: ConnId) {
        let Some(core) = self.core.as_mut() else { return };
        core.clipboards.clients.remove(&conn);
        let mut closed = Vec::new();
        for (kernel, state) in &mut core.clipboards.kernels {
            if state.asked.remove(&conn) && state.asked.is_empty() {
                closed.push((*kernel, state.session.abandon()));
            }
        }
        for (kernel, actions) in closed {
            self.clipboard_actions(kernel, actions);
        }
    }

    /// The surface of the live kernel session `kernel` and the clients a write of it goes to:
    /// those of client protocol 2.2 subscribed to the surface's document. `None` when the
    /// kernel session is not live.
    fn clipboard_clients(&self, kernel: KernelSessionId) -> Option<(SurfaceId, Vec<ConnId>)> {
        let core = self.core.as_ref()?;
        let surface = core.notebook.kernel(kernel)?.session().surface();
        let document = core.notebook.surfaces.get(&surface).map(|surface| surface.document);
        let subscribers =
            document.map(|d| core.serving.sync.document_subscribers(d)).unwrap_or_default();
        let speaks = |conn: &ConnId| self.versions.get(conn).is_some_and(|v| *v >= client::V2_2);
        Some((surface, subscribers.into_iter().filter(speaks).collect()))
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
                    for conn in &clients {
                        clipboards.push(*conn, kernel, true, request(write.clone(), false));
                        woken.insert(*conn);
                    }
                }
                ClipboardAction::Ask(write) => {
                    for conn in &clients {
                        clipboards.push(*conn, kernel, true, request(write.clone(), true));
                        woken.insert(*conn);
                    }
                    clipboards.kernels.entry(kernel).or_default().asked =
                        clients.iter().copied().collect();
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
