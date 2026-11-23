//! The kernel manager (spec §6.4, §6.6): one state machine per kernel session, the session
//! host's events turned into document changes (spec §4.4, §4.5), the queue of runs (spec
//! §3.6), and ending, restarting, and losing kernels (spec §3.10, §6.7, §10.4).
//!
//! ```text
//! Starting ──fail──▶ Failed(reason)
//!    └──Hello──▶ Idle ⇄ Busy(run) ── any number of runs
//!                  ├── kernel exited ─────────────────▶ Ended(status)
//!                  ├── end requested ─▶ Ending ───────▶ Ended(status)
//!                  └── host or PTY lost ──────────────▶ Lost(reason)
//! ```
//!
//! The state machine is `console_domain::kernel::KernelSession`; this module feeds it. Per
//! kernel session it also keeps the output streams that are open (their sizes counted with
//! `console_store::StreamSize`, so document deltas can carry the size a flush makes durable),
//! the host messages handled and stored, and the escalation of an end request (§6.7: graceful,
//! then forced after 5 s *(tunable)*).
//!
//! **Flushes** (spec §10.2): output is published every [`super::Tunables::flush_interval`] or
//! once [`super::Tunables::flush_bytes`] of host messages wait, but at most one acknowledgement
//! of a session is on its way at a time: output that reaches the flush size while the commit
//! before it is still queued on the store thread waits for it and goes with the next flush,
//! which then carries more (group commit, ADR-113). Each commit costs the store a flush of its
//! files and of its log whatever it carries, so a flood is written in fewer, larger commits
//! instead of queueing one commit per 256 KB.
//!
//! **Credit and acknowledgement are separate** (ADR-114, `docs/protocols/host.md` "Flow
//! control"): every [`WRITE_BYTES`] of host messages (every full `output` message), and
//! before every flush, their lines are written to their chunk files (`Step::Write`) and their
//! output credit returns once that is done; the acknowledgement follows the commit that makes
//! them durable, as before. So the credit window (1 MB, spec §10.3) bounds the lines in the
//! daemon's memory, not the lines waiting for a commit: those are in their chunk files, and the
//! host keeps them unacknowledged within its 8 MB. Credit that comes back per message rather
//! than per flush size keeps a flooding host from waiting for it (spec §1.5 M-08; ADR-114,
//! "Addendum").

use std::collections::{BTreeSet, HashMap};

use console_domain::document::{CellKind, OutputCell, SystemNotice};
use console_domain::env::EnvPath;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::kernel::{
    Applied, FailureReason, KernelEvent, KernelExit, KernelLevel, KernelSession, KernelSessionInfo,
    KernelState, LaunchSpec, LostReason, TerminalSize, Termination,
};
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use console_protocol::ProtocolVersion;
use console_protocol::common::{ErrorCode, RemoteError};
use console_protocol::host::{
    self, CropMessage, CropReceipt, HostCommand, HostEvent, HostStatus, OutputStream,
};
use console_store::{KernelSessionRecord, StreamSize};
use tokio::time::Instant;

use super::{Effect, HostRequest, Notebook, Now, Plan};
use crate::storage::{Step, Write};

/// One kernel session as the daemon holds it.
#[derive(Debug)]
pub enum KernelEntry {
    /// Started or reconnected by this daemon: its state machine and its host connection.
    Live(Box<Kernel>),
    /// Final when the daemon started: only its record.
    Stored(Box<KernelSessionRecord>),
}

impl KernelEntry {
    /// What clients see of it.
    #[must_use]
    pub fn info(&self) -> KernelSessionInfo {
        match self {
            KernelEntry::Live(kernel) => kernel.session.info(),
            KernelEntry::Stored(record) => record.info.clone(),
        }
    }

    /// Whether it is live, or a restart's successor that is about to start.
    #[must_use]
    pub fn is_live(&self) -> bool {
        match self {
            KernelEntry::Live(kernel) => kernel.session.state().is_live(),
            KernelEntry::Stored(record) => record.info.state.is_live(),
        }
    }
}

/// Where a kernel session's host connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPhase {
    /// A restart's successor: it starts when its predecessor has ended, and is not stored
    /// before that (a surface binds at most one live kernel session, spec §2.2).
    Deferred,
    /// Restored from the store at the daemon's start; its host is not looked for yet (its
    /// registration could not be read, `crate::seam::resume_at_start`). Nothing but its end
    /// can be done to it until then.
    Waiting,
    /// Its host task starts the session host and connects.
    Connecting,
    /// Connected: commands reach the host.
    Connected,
    /// The host connection is over: the host exited after the end of its session, or was
    /// lost.
    Gone,
}

/// The next step of ending a kernel (spec §6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndStep {
    /// Kill the kernel's containment.
    Kill,
    /// Stop waiting for the host: the session is lost.
    GiveUp,
}

/// The end of a kernel, checked and computed, not carried out yet
/// ([`Notebook::prepare_ends`], [`Notebook::carry_out_ends`]).
#[derive(Debug)]
pub(super) enum PreparedEnd {
    /// It is ending or has ended already: nothing to do.
    Nothing,
    /// A restart's successor that never started: dropped, with this final state.
    Drop {
        /// The successor.
        id: KernelSessionId,
        /// Its state machine, failed.
        session: KernelSession,
    },
    /// Ended: its state machine with the end requested; its host is told when `connected`.
    End {
        /// The kernel session.
        id: KernelSessionId,
        /// Its state machine, ending.
        session: KernelSession,
        /// Whether its host is connected (else the end goes out when it connects).
        connected: bool,
    },
}

/// Why a kernel session's host could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFailure {
    /// The session host could not be started or never listened (spec §6.6 `Failed`).
    NotStarted,
    /// The connection to a running host ended before the end of its session, and it does not
    /// listen any more (spec §6.8 "Session host crash: that kernel session is Lost").
    Lost,
}

/// Once a kernel session's `output` messages whose lines are still in the daemon's memory add
/// up to this many bytes, the lines are written to their chunk files and their output credit
/// returns (ADR-114, "Addendum") *(tunable)*: half a full message
/// ([`console_protocol::common::STREAM_TARGET_LEN`]), so every full message of a flood is
/// written, and its credit returned, as it arrives, while short interactive output stays in
/// memory until its flush (spec §10.2: 1 s or 256 KB) and is written once.
pub const WRITE_BYTES: u64 = console_protocol::common::STREAM_TARGET_LEN as u64 / 2;

/// The output of a kernel session that is not flushed yet (spec §10.2).
#[derive(Debug, Default)]
struct OutputBook {
    /// The size of every stream of the session that takes lines, as the lines handed to the
    /// store's writers make it.
    streams: HashMap<OutputSource, StreamSize>,
    /// Streams with lines that are not published yet.
    dirty: BTreeSet<OutputSource>,
    /// Credit of the host's `output` messages whose lines are not written to their chunk files
    /// yet: in the daemon's memory, within the credit window. Returned once they are written,
    /// by a write or by the flush that publishes them.
    credit: u64,
    /// Bytes of the host's `output` messages since the last flush, written or not: what the
    /// next flush makes durable.
    unflushed: u64,
    /// When the oldest unflushed output arrived.
    since: Option<Instant>,
    /// Acknowledgements planned for the session's host and not carried out yet: the commits
    /// they follow are still queued on the store thread (`Notebook::durable_carried_out`).
    acks_queued: u32,
}

impl OutputBook {
    /// Whether the output waiting has reached `flush_bytes` and no acknowledgement is on its
    /// way: it is flushed now.
    fn full(&self, flush_bytes: u64) -> bool {
        self.since.is_some() && self.unflushed >= flush_bytes && self.acks_queued == 0
    }
}

/// A kernel session started or reconnected by this daemon.
#[derive(Debug)]
pub struct Kernel {
    session: KernelSession,
    started_at: Timestamp,
    ended_at: Option<Timestamp>,
    /// The one run of a Raw-level kernel (spec §4.2).
    raw_run: Option<RunId>,
    phase: HostPhase,
    /// The last reliable host message handled.
    routed: u64,
    /// No run is handed to the kernel before the host's messages up to here are handled
    /// (`docs/protocols/host.md` "Resume after a daemon restart").
    catch_up: Option<u64>,
    /// The run the host held when it was last connected to (`HostStatus::run`).
    host_run: Option<RunId>,
    /// The host protocol version of the last connection to its host.
    host_version: Option<ProtocolVersion>,
    /// Restored from the store and not connected to its host yet: the daemon before this one
    /// may have handed the first queued run over (the store records starts, not hand-overs).
    handed_unknown: bool,
    output: OutputBook,
    /// The `System` cell of the startup output while it takes lines (spec §4.4 item 7).
    startup: Option<CellId>,
    /// The `Output` cell of the current burst of background output (spec §4.5 rule 2).
    /// The burst number is unknown for a cell restored from the store (a daemon restart): the
    /// next burst the host reports continues that cell.
    burst: Option<(Option<u64>, CellId)>,
    /// The next step of an end request and when it is due.
    ending: Option<(EndStep, Instant)>,
    /// A restart: the kernel session that starts once this one has ended.
    successor: Option<KernelSessionId>,
}

impl Kernel {
    fn new(session: KernelSession, started_at: Timestamp, phase: HostPhase) -> Self {
        Self {
            session,
            started_at,
            ended_at: None,
            raw_run: None,
            phase,
            routed: 0,
            catch_up: None,
            host_run: None,
            host_version: None,
            handed_unknown: false,
            output: OutputBook::default(),
            startup: None,
            burst: None,
            ending: None,
            successor: None,
        }
    }

    /// The state machine.
    #[must_use]
    pub fn session(&self) -> &KernelSession {
        &self.session
    }

    /// The state machine, to queue and withdraw runs (spec §3.6).
    pub(crate) fn session_mut(&mut self) -> &mut KernelSession {
        &mut self.session
    }

    /// The one run of a Raw-level kernel (spec §4.2).
    #[must_use]
    pub fn raw_run(&self) -> Option<RunId> {
        self.raw_run
    }

    /// Where the lines of `stream` go now, for tests: its run, or the cell of its start-up
    /// output or of its current background burst.
    #[cfg(test)]
    pub(crate) fn stream_source(&self, stream: OutputStream) -> Option<OutputSource> {
        match stream {
            OutputStream::Run(run) => Some(OutputSource::Run(run)),
            OutputStream::Startup => self.startup.map(OutputSource::Cell),
            OutputStream::Background(burst) => match self.burst {
                Some((Some(current), cell)) if current == burst => Some(OutputSource::Cell(cell)),
                _ => None,
            },
        }
    }

    /// Where its host connection is.
    #[must_use]
    pub fn phase(&self) -> HostPhase {
        self.phase
    }

    /// Whether its host takes `event` (`host::supports_input`): a host below 1.2 cannot decode
    /// a key of 1.2 or later. False while no host connection was made.
    #[must_use]
    pub fn host_takes(&self, event: &console_domain::input::InputEvent) -> bool {
        self.host_version.is_some_and(|version| host::supports_input(version, event))
    }

    /// The record the store keeps.
    #[must_use]
    pub fn record(&self) -> KernelSessionRecord {
        KernelSessionRecord {
            info: self.session.info(),
            runs_started: self.session.runs_started(),
            started_at: self.started_at,
            ended_at: self.ended_at,
        }
    }
}

fn busy(why: &str) -> RemoteError {
    RemoteError::new(ErrorCode::Busy, why)
}

fn not_found(what: &str) -> RemoteError {
    RemoteError::new(ErrorCode::NotFound, format!("no such {what}"))
}

fn internal(error: impl std::fmt::Display) -> RemoteError {
    RemoteError::new(ErrorCode::Internal, error.to_string())
}

/// A kernel session the store records as live whose host runs but was not reconnected after
/// the daemon's start (`crate::seam::resume_at_start`): nothing can be done to it yet.
fn unreconnected() -> RemoteError {
    busy("the kernel session's host is from before the daemon's start and is not reconnected yet")
}

/// What the `launch` of a kernel session carries.
/// The `launch` of a kernel on a connection that negotiated `negotiated`: a Raw launch names
/// its one run, a Full or Prompt launch its fallback run where the host carries the fallback
/// (`host::supports_fallback`; a 1.0 host never falls back).
fn launch_command(kernel: &Kernel, negotiated: ProtocolVersion) -> Option<HostCommand> {
    let session = &kernel.session;
    let run = kernel.raw_run.or(session.fallback_run());
    match host::launch_command(session.launch().clone(), session.size(), run, negotiated) {
        Ok(command) => Some(command),
        Err(error) => {
            tracing::warn!(kernel_session = %session.id(), %error, "no launch for the kernel");
            None
        }
    }
}

/// The host holds `held`, which the session has queued: the daemon before this one handed it
/// over. It executes; the rest of the queue keeps its order.
fn adopt_held_run(kernel: &mut Kernel, held: RunId) {
    let session = &kernel.session;
    if session.state().run().is_some() || !session.queued().any(|run| run == held) {
        return;
    }
    if session.queued().next() != Some(held) {
        let rest: Vec<RunId> = session.queued().filter(|run| *run != held).collect();
        let reordered = KernelSession::restore(
            session.info(),
            session.runs_started(),
            false,
            std::iter::once(held).chain(rest),
        );
        match reordered {
            Ok(session) => kernel.session = session,
            Err(error) => {
                tracing::warn!(%held, %error, "the run the host holds cannot be put first");
                return;
            }
        }
    }
    let _ = kernel.session.dispatch();
}

impl Notebook {
    /// A session restored at the daemon's start whose host is not looked for yet (its
    /// registration could not be read): it can be ended (the end reaches the host once it is
    /// found, as for a host that is reconnecting), and nothing else can be done to it until it
    /// is.
    pub fn await_host(&mut self, id: KernelSessionId) {
        if let Some(kernel) = self.kernel_mut(id)
            && kernel.phase == HostPhase::Connecting
            && kernel.handed_unknown
        {
            kernel.phase = HostPhase::Waiting;
        }
    }

    /// A restored session's host task is about to look for its host.
    pub fn reconnecting(&mut self, id: KernelSessionId) {
        if let Some(kernel) = self.kernel_mut(id)
            && kernel.phase == HostPhase::Waiting
        {
            kernel.phase = HostPhase::Connecting;
        }
    }

    /// Whether `run` is queued in a session not reconnected since the daemon's start, with no
    /// run in progress: the daemon before this one may have handed it over (the order of the
    /// queue across daemon instances is not known for sure), so it cannot be withdrawn until
    /// the host says which run it holds.
    #[must_use]
    pub fn may_be_handed_over(&self, kernel: KernelSessionId, run: RunId) -> bool {
        self.kernel(kernel).is_some_and(|k| {
            k.handed_unknown
                && k.session.state().run().is_none()
                && k.session.queued().any(|queued| queued == run)
        })
    }

    /// Whether the session waits for its registration to be read: nothing but its end can be
    /// done to it until then.
    #[must_use]
    pub fn waits_for_host(&self, kernel: KernelSessionId) -> bool {
        self.kernel(kernel).is_some_and(|k| k.phase == HostPhase::Waiting)
    }

    fn kernel_mut(&mut self, id: KernelSessionId) -> Option<&mut Kernel> {
        match self.kernels.get_mut(&id) {
            Some(KernelEntry::Live(kernel)) => Some(kernel),
            _ => None,
        }
    }

    /// A live kernel session's state machine and host phase.
    #[must_use]
    pub fn kernel(&self, id: KernelSessionId) -> Option<&Kernel> {
        match self.kernels.get(&id) {
            Some(KernelEntry::Live(kernel)) => Some(kernel),
            _ => None,
        }
    }

    fn document_of_surface(&self, surface: SurfaceId) -> Option<DocumentId> {
        self.surfaces.get(&surface).map(|surface| surface.document)
    }

    pub(super) fn document_of_kernel(&self, id: KernelSessionId) -> Option<DocumentId> {
        let surface = self.kernel(id)?.session.surface();
        self.document_of_surface(surface)
    }

    /// Plans the write of a kernel session's record and publishes it.
    fn write_kernel(&mut self, plan: &mut Plan, id: KernelSessionId, insert: bool) {
        let Some(record) = self.kernel(id).map(Kernel::record) else { return };
        self.publish_kernel(record.info.clone());
        plan.write(if insert { Write::InsertKernel(record) } else { Write::UpdateKernel(record) });
    }

    // --- start, restart, end ----------------------------------------------------------------

    /// `start_kernel` (spec §3.10, §6.6): a new kernel session for a surface whose kernel is
    /// absent or has ended. After an earlier kernel session it is a restart (§10.4): the same
    /// launch spec in the last reported working directory, a `System` cell "Kernel restarted",
    /// execution numbers from 1 again. `cwd` replaces the working directory.
    pub fn start_kernel(
        &mut self,
        surface: SurfaceId,
        size: TerminalSize,
        cwd: Option<EnvPath>,
        now: Now,
    ) -> Result<(KernelSessionInfo, Plan), RemoteError> {
        let current = self.surfaces.get(&surface).ok_or_else(|| not_found("surface"))?.kernel;
        if self.deleting.contains(&surface) {
            return Err(busy("the surface is being deleted"));
        }
        if let Some(current) = current
            && self.kernels.get(&current).is_some_and(KernelEntry::is_live)
        {
            return Err(busy("the surface has a live kernel"));
        }
        if self.document_of_surface(surface).is_none() {
            return Err(internal("the surface has no document"));
        }
        let session = self.new_session(surface, current, size, cwd)?;
        let id = session.id();
        let info = session.info();
        self.kernels.insert(
            id,
            KernelEntry::Live(Box::new(Kernel::new(session, now.wall, HostPhase::Connecting))),
        );
        let mut plan = Plan::default();
        self.begin_session(id, current.is_some(), &mut plan);
        Ok((info, plan))
    }

    /// The new kernel session of `surface` after `previous`, from the surface's profile or
    /// as a restart of `previous` (spec §10.4), in `cwd` when one is given.
    fn new_session(
        &self,
        surface: SurfaceId,
        previous: Option<KernelSessionId>,
        size: TerminalSize,
        cwd: Option<EnvPath>,
    ) -> Result<KernelSession, RemoteError> {
        let mut launch = match previous.and_then(|id| self.kernels.get(&id)) {
            Some(previous) => {
                let info = previous.info();
                let mut launch = info.launch;
                if info.cwd.is_some() {
                    launch.cwd = info.cwd;
                }
                launch
            }
            None => {
                let profile = self.surfaces.get(&surface).map(|s| s.profile);
                let profile = profile
                    .and_then(|id| self.profiles.get(&id))
                    .ok_or_else(|| not_found("profile"))?;
                profile.launch.clone()
            }
        };
        if cwd.is_some() {
            launch.cwd = cwd;
        }
        let level = launch.level;
        let session = KernelSession::new(KernelSessionId::new(), surface, launch, size)
            .map_err(|e| RemoteError::new(ErrorCode::Unsupported, e.to_string()))?;
        // The run a Full or Prompt kernel becomes if its integration does not come up (spec
        // §4.2): recorded with the session before its launch names it.
        if level == KernelLevel::Raw {
            Ok(session)
        } else {
            session.with_fallback_run(RunId::new()).map_err(internal)
        }
    }

    /// Stores a kernel session that is to start now, binds it to its surface, and plans the
    /// start of its host. A Raw-level kernel gets its one run here: a command cell without
    /// text (spec §4.2, §6.6). The caller checked the surface and its document; nothing here
    /// stops half-way, so what is changed is always planned (a refusal that cannot happen is
    /// logged).
    fn begin_session(&mut self, id: KernelSessionId, restarted: bool, plan: &mut Plan) {
        let Some((surface_id, level)) =
            self.kernel(id).map(|k| (k.session.surface(), k.session.level()))
        else {
            return;
        };
        let Some(document) = self.document_of_surface(surface_id) else { return };
        // The record first: runs and notices refer to it.
        self.write_kernel(plan, id, true);
        if let Some(surface) = self.surfaces.get_mut(&surface_id) {
            let expected = surface.revision;
            surface.kernel = Some(id);
            surface.revision += 1;
            plan.write(Write::UpdateSurface(surface.clone(), expected));
        }
        if restarted {
            let notice = SystemNotice::KernelRestarted { kernel_session: id };
            if let Err(error) =
                self.change_document(plan, document, |doc| doc.append_notice(CellId::new(), notice))
            {
                tracing::warn!(kernel_session = %id, %error, "the restart notice was refused");
            }
        }
        if level == KernelLevel::Raw {
            let (cell, run) = (CellId::new(), RunId::new());
            let appended = self.change_document(plan, document, |doc| {
                doc.append_command(cell, run, id, String::new(), RunOrigin::User)
            });
            // Queued now, handed over with the `launch` (`Notebook::host_connected`): the kernel
            // is `Starting` until its host has it.
            match appended {
                Ok(()) => {
                    if let Some(kernel) = self.kernel_mut(id)
                        && kernel.session.submit(run).is_ok()
                    {
                        kernel.raw_run = Some(run);
                    }
                }
                Err(error) => {
                    tracing::warn!(kernel_session = %id, %error, "the Raw run was refused")
                }
            }
        }
        if let Some(kernel) = self.kernel_mut(id) {
            kernel.phase = HostPhase::Connecting;
        }
        plan.effect(Effect::StartHost(id));
    }
    /// `restart_kernel` (spec §3.10): ends the surface's live kernel, if any, and starts a new
    /// kernel session on the same surface once it has ended. Answers the new session.
    pub fn restart_kernel(
        &mut self,
        surface: SurfaceId,
        size: TerminalSize,
        now: Now,
    ) -> Result<(KernelSessionInfo, Plan), RemoteError> {
        let current = self.surfaces.get(&surface).ok_or_else(|| not_found("surface"))?.kernel;
        if self.deleting.contains(&surface) {
            return Err(busy("the surface is being deleted"));
        }
        let live = current.filter(|id| self.kernels.get(id).is_some_and(KernelEntry::is_live));
        let Some(current) = live else {
            return self.start_kernel(surface, size, None, now);
        };
        match self.kernel(current) {
            None => return Err(unreconnected()),
            Some(kernel) if kernel.phase == HostPhase::Waiting => return Err(unreconnected()),
            Some(kernel) if kernel.successor.is_some() => {
                return Err(busy("the kernel is already restarting"));
            }
            Some(_) => {}
        }
        let successor = self.new_session(surface, Some(current), size, None)?;
        let id = successor.id();
        let info = successor.info();
        // Ends the current kernel first: nothing below can fail any more.
        let plan = self.end_kernel(current, now)?;
        self.kernels.insert(
            id,
            KernelEntry::Live(Box::new(Kernel::new(successor, now.wall, HostPhase::Deferred))),
        );
        match self.kernel_mut(current) {
            // It may have ended at once (it had not been launched): start the successor now.
            Some(kernel) if kernel.session.state().is_live() => kernel.successor = Some(id),
            _ => {
                let mut plan = plan;
                self.publish_kernel(info.clone());
                self.start_successor(id, &mut plan, now);
                return Ok((info, plan));
            }
        }
        self.publish_kernel(info.clone());
        Ok((info, plan))
    }

    /// `end_kernel` (spec §3.10, §6.7): asks the kernel to end gracefully, then forcibly after
    /// [`super::Tunables::end_step`]. Ending a kernel that has ended already changes nothing.
    /// The end is recorded before the host is told; a host that is not connected (it is
    /// reconnecting, or waits to be found after the daemon's start) is told once it is. A
    /// restart that waits for this kernel's end is called off; ending a restart's successor
    /// that waits so drops it (it was never stored), and the restart with it.
    pub fn end_kernel(&mut self, id: KernelSessionId, now: Now) -> Result<Plan, RemoteError> {
        let ends = self.prepare_ends(&[id])?;
        let mut plan = Plan::default();
        let mut effects = Vec::new();
        self.carry_out_ends(ends, &mut plan, &mut effects, now);
        for effect in effects {
            plan.effect(effect);
        }
        Ok(plan)
    }

    /// The end of `id`, checked against its state and computed on a copy of its state machine:
    /// nothing changes here, and [`Notebook::carry_out_ends`] cannot fail. `BUSY` for a session
    /// this daemon cannot end yet (its host is from before the daemon's start and not
    /// reconnected), `NOT_FOUND` for an unknown one.
    fn prepare_end(&self, id: KernelSessionId) -> Result<PreparedEnd, RemoteError> {
        let Some(kernel) = self.kernel(id) else {
            return match self.kernels.get(&id) {
                Some(entry) if entry.is_live() => Err(unreconnected()),
                Some(_) => Ok(PreparedEnd::Nothing),
                None => Err(not_found("kernel session")),
            };
        };
        if !matches!(
            kernel.session.state(),
            KernelState::Starting | KernelState::Idle | KernelState::Busy(_)
        ) {
            return Ok(PreparedEnd::Nothing);
        }
        // A session waiting for its registration to be read is ended like a reconnecting one:
        // the end is recorded now and its host is told once it is found (M2-07).
        let mut session = kernel.session.clone();
        if kernel.phase == HostPhase::Deferred {
            // A restart's successor that never started is dropped: it was never stored.
            session.apply(KernelEvent::SpawnFailed(FailureReason::Other)).map_err(internal)?;
            return Ok(PreparedEnd::Drop { id, session });
        }
        session.apply(KernelEvent::EndRequested).map_err(internal)?;
        Ok(PreparedEnd::End { id, session, connected: kernel.phase == HostPhase::Connected })
    }

    /// The ends of `kernels` that a lifecycle action ends because the user chose them (spec
    /// §3.10 "Close view", "Delete workspace", "Delete surface"), every one checked before
    /// anything changes ([`Notebook::prepare_end`]). A restart that waits for one of them is
    /// called off: its successor, never stored, is dropped first, so the end can never start it.
    ///
    /// # Errors
    ///
    /// The first refusal; nothing changed then.
    pub(super) fn prepare_ends(
        &self,
        kernels: &[KernelSessionId],
    ) -> Result<Vec<PreparedEnd>, RemoteError> {
        let mut ends = Vec::new();
        for id in kernels {
            if let Some(successor) = self.kernel(*id).and_then(|kernel| kernel.successor) {
                ends.push(self.prepare_end(successor)?);
            }
            ends.push(self.prepare_end(*id)?);
        }
        Ok(ends)
    }

    /// Carries out prepared ends: each ended kernel's record goes into the current commit of
    /// `plan` (all of them into one, with whatever the caller writes next), and the requests that
    /// tell their hosts go to `effects`, for the caller to plan after that commit. Cannot fail.
    pub(super) fn carry_out_ends(
        &mut self,
        ends: Vec<PreparedEnd>,
        plan: &mut Plan,
        effects: &mut Vec<Effect>,
        now: Now,
    ) {
        let step = self.tunables.end_step;
        for end in ends {
            match end {
                PreparedEnd::Nothing => {}
                PreparedEnd::Drop { id, session } => {
                    let info = session.info();
                    self.kernels.remove(&id);
                    self.unlink_successor(id);
                    self.publish_kernel(info);
                }
                PreparedEnd::End { id, session, connected } => {
                    let Some(kernel) = self.kernel_mut(id) else { continue };
                    kernel.session = session;
                    if connected {
                        kernel.ending = Some((EndStep::Kill, now.mono + step));
                    }
                    self.write_kernel(plan, id, false);
                    if connected {
                        effects.push(Effect::Host {
                            kernel: id,
                            request: HostRequest::Command(HostCommand::Terminate),
                        });
                    }
                }
            }
        }
    }
    /// The live kernel session a restart replaces with `kernel`, while `kernel` waits for its
    /// end (it is not bound to its surface yet): a lifecycle action that names `kernel` names the
    /// surface's kernel, and ends it with its restart called off.
    #[must_use]
    pub fn restarting_from(&self, kernel: KernelSessionId) -> Option<KernelSessionId> {
        self.kernels.iter().find_map(|(id, entry)| match entry {
            KernelEntry::Live(live) if live.successor == Some(kernel) => Some(*id),
            _ => None,
        })
    }

    /// Forgets a deferred successor in its predecessor.
    fn unlink_successor(&mut self, successor: KernelSessionId) {
        for entry in self.kernels.values_mut() {
            if let KernelEntry::Live(kernel) = entry
                && kernel.successor == Some(successor)
            {
                kernel.successor = None;
            }
        }
    }

    // --- queue (spec §3.6) ------------------------------------------------------------------

    /// Hands the next queued run to an idle kernel: `submit_run` after everything planned so
    /// far is durable (the run's queued state included).
    pub(super) fn dispatch(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let Some(document) = self.document_of_kernel(id) else { return };
        let Some(kernel) = self.kernel_mut(id) else { return };
        if kernel.phase != HostPhase::Connected || kernel.catch_up.is_some() {
            return;
        }
        let Some(run) = kernel.session.dispatch() else { return };
        let text = self
            .documents
            .get(&document)
            .and_then(|doc| doc.run(run))
            .map(|run| run.submitted_text.clone())
            .unwrap_or_default();
        plan.effect(Effect::Host {
            kernel: id,
            request: HostRequest::Command(HostCommand::SubmitRun { run, text }),
        });
    }

    // --- the host ---------------------------------------------------------------------------

    /// The host task connected and read the host's status (`docs/protocols/host.md`
    /// "Connection"). A fresh host gets `launch`, or the end of its session if an end was
    /// requested meanwhile; after a reconnect, runs wait until the host's resent messages are
    /// handled.
    pub fn host_connected(
        &mut self,
        id: KernelSessionId,
        status: &HostStatus,
        negotiated: ProtocolVersion,
        now: Now,
    ) -> Plan {
        let mut plan = Plan::default();
        let step = self.tunables.end_step;
        let Some(kernel) = self.kernel_mut(id) else { return plan };
        kernel.phase = HostPhase::Connected;
        kernel.host_run = status.run;
        kernel.host_version = Some(negotiated);
        // The host says which run it holds: one the daemon before handed over executes,
        // whatever this daemon's order of its queue.
        if let Some(held) = status.run.filter(|_| status.launched) {
            adopt_held_run(kernel, held);
        }
        kernel.handed_unknown = false;
        let resent = status.next_seq.saturating_sub(1);
        kernel.catch_up = (resent > kernel.routed).then_some(resent);
        let ending = matches!(kernel.session.state(), KernelState::Ending(_));
        if ending && !status.launched {
            // Ended before its kernel was launched: the host ends the session without one,
            // and so does the daemon (recorded first, then the host is told).
            let exited = kernel.session.apply(KernelEvent::Exited(KernelExit::Unknown));
            if let Ok(Applied::Ended(termination)) = exited {
                self.terminate(id, termination, now.wall, None, &mut plan, now);
            }
            let terminate = HostRequest::Command(HostCommand::Terminate);
            plan.effect(Effect::Host { kernel: id, request: terminate });
            return plan;
        }
        let command = if !status.launched {
            // A Raw kernel's one run is handed over with its launch.
            if kernel.raw_run.is_some() {
                kernel.session.dispatch();
            }
            launch_command(kernel, negotiated)
        } else if ending {
            Some(HostCommand::Terminate)
        } else {
            None
        };
        if ending {
            kernel.ending = Some((EndStep::Kill, now.mono + step));
        }
        if let Some(command) = command {
            plan.effect(Effect::Host { kernel: id, request: HostRequest::Command(command) });
        }
        if kernel.catch_up.is_none() {
            self.resume_runs(id, &mut plan);
        }
        plan
    }

    /// After a (re)connection, once the host's resent messages are handled: a run that was
    /// handed over before and that the host does not hold (its `submit_run` was lost with the
    /// connection) is handed over again, and an idle kernel gets the next queued run. A
    /// repetition of the run the host holds would be ignored by the host (host.md "Resume
    /// after a daemon restart"); another run while it holds one would be a protocol error, so
    /// that is never sent.
    fn resume_runs(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let Some(kernel) = self.kernel(id) else { return };
        // A kernel that is ending gets no run: its host was told to end the session. A Raw
        // kernel's run, a fallback run included, is the host's own: never handed over.
        let pending = match kernel.session.state() {
            KernelState::Busy(run) if Some(run) != kernel.raw_run => Some(run),
            KernelState::Busy(_) | KernelState::Ending(_) => return,
            _ => None,
        };
        let held = kernel.host_run;
        let Some(run) = pending else {
            self.dispatch(id, plan);
            return;
        };
        let Some(queued) = self
            .document_of_kernel(id)
            .and_then(|doc| self.documents.get(&doc))
            .and_then(|doc| doc.run(run))
            .filter(|run| run.started_at.is_none())
        else {
            return;
        };
        match held {
            None => {
                let text = queued.submitted_text.clone();
                plan.effect(Effect::Host {
                    kernel: id,
                    request: HostRequest::Command(HostCommand::SubmitRun { run, text }),
                });
            }
            Some(held) if held == run => {}
            Some(held) => tracing::warn!(
                kernel_session = %id,
                %run,
                %held,
                "the host holds another run than the one handed over; waiting for its end"
            ),
        }
    }

    /// The host task lost its connection before the end of the session. Everything handled
    /// so far is flushed, so that a reconnect resumes from what is stored.
    pub fn host_disconnected(&mut self, id: KernelSessionId, now: Now) -> Plan {
        let mut plan = Plan::default();
        if let Some(kernel) = self.kernel_mut(id) {
            kernel.phase = HostPhase::Connecting;
        }
        self.flush(id, &mut plan, now);
        plan
    }

    /// The last host message stored for `id`: where a host connection resumes.
    #[must_use]
    pub fn stored_seq(&self, id: KernelSessionId) -> u64 {
        self.kernel(id).map_or(0, |kernel| kernel.routed)
    }

    /// The host could not be used ([`HostFailure`]). The session fails or is lost; its run in
    /// progress ends Interrupted (spec §4.5 rule 3).
    pub fn host_failed(&mut self, id: KernelSessionId, failure: HostFailure, now: Now) -> Plan {
        let mut plan = Plan::default();
        let Some(kernel) = self.kernel_mut(id) else { return plan };
        kernel.phase = HostPhase::Gone;
        if kernel.session.state().is_final() {
            return plan;
        }
        let event = match failure {
            HostFailure::NotStarted => KernelEvent::SpawnFailed(FailureReason::HostUnavailable),
            HostFailure::Lost => KernelEvent::Lost(LostReason::HostLost),
        };
        let event = match kernel.session.apply(event) {
            Ok(Applied::Ended(termination)) => Some((termination, event)),
            Ok(Applied::Continued | Applied::FellBack { .. }) => None,
            // A kernel that got going cannot fail to spawn: it is lost.
            Err(_) => match kernel.session.apply(KernelEvent::Lost(LostReason::HostLost)) {
                Ok(Applied::Ended(termination)) => {
                    Some((termination, KernelEvent::Lost(LostReason::HostLost)))
                }
                _ => None,
            },
        };
        if let Some((termination, event)) = event {
            let lost = match event {
                KernelEvent::Lost(reason) => Some(reason),
                _ => None,
            };
            self.flush_writes(id, &mut plan);
            self.terminate(id, termination, now.wall, lost, &mut plan, now);
        }
        plan
    }

    /// The host connection ended normally: the session ended and the host exited after its
    /// last message was acknowledged.
    pub fn host_closed(&mut self, id: KernelSessionId) {
        if let Some(kernel) = self.kernel_mut(id) {
            kernel.phase = HostPhase::Gone;
        }
    }

    /// When the host task has to call [`Notebook::tick`] next: a flush, an escalation step, or
    /// giving up an upload of a CROP asset that receives nothing more (module `items`).
    #[must_use]
    pub fn deadline(&self, id: KernelSessionId) -> Option<Instant> {
        let kernel = self.kernel(id)?;
        let flush = if kernel.output.full(self.tunables.flush_bytes) {
            // Due now: the oldest output's arrival is in the past.
            kernel.output.since
        } else {
            kernel.output.since.map(|since| since + self.tunables.flush_interval)
        };
        let end = kernel.ending.map(|(_, at)| at);
        let uploads = self.assets.idle_deadline(id, self.tunables.upload_idle);
        [flush, end, uploads].into_iter().flatten().min()
    }

    /// Lets time pass for `id`: flushes output that waited [`super::Tunables::flush_interval`],
    /// takes the next step of an end request (spec §6.7), and gives up the uploads that received
    /// nothing for [`super::Tunables::upload_idle`].
    pub fn tick(&mut self, id: KernelSessionId, now: Now) -> Plan {
        let mut plan = Plan::default();
        let idle = self.tunables.upload_idle;
        if self.assets.idle_deadline(id, idle).is_some_and(|at| now.mono >= at) {
            self.expire_uploads(Some(id), &mut plan, now);
        }
        let interval = self.tunables.flush_interval;
        let step = self.tunables.end_step;
        let flush_bytes = self.tunables.flush_bytes;
        let Some(kernel) = self.kernel_mut(id) else { return plan };
        let flush_due = kernel.output.since.is_some_and(|since| now.mono >= since + interval)
            || kernel.output.full(flush_bytes);
        let end_due = kernel.ending.filter(|(_, at)| now.mono >= *at).map(|(next, _)| next);
        if flush_due {
            self.flush(id, &mut plan, now);
        }
        let Some(next) = end_due else { return plan };
        let Some(kernel) = self.kernel_mut(id) else { return plan };
        if kernel.session.state().is_final() {
            kernel.ending = None;
            return plan;
        }
        match next {
            EndStep::Kill => {
                tracing::info!(kernel_session = %id, "the kernel did not end gracefully: killing it");
                kernel.ending = Some((EndStep::GiveUp, now.mono + step));
                plan.effect(Effect::Host {
                    kernel: id,
                    request: HostRequest::Command(HostCommand::Kill),
                });
            }
            EndStep::GiveUp => {
                tracing::warn!(kernel_session = %id, "the host did not report the end of a killed kernel");
                kernel.ending = None;
                plan.extend(self.host_failed(id, HostFailure::Lost, now));
            }
        }
        plan
    }

    /// One reliable message of a kernel session's host (spec §6.2 "run events, output
    /// lines"). `credit` is the output credit it took, returned once its lines are written to
    /// their chunk files; the message is acknowledged once they are flushed.
    pub fn host_event(
        &mut self,
        id: KernelSessionId,
        seq: u64,
        event: HostEvent,
        credit: u64,
        now: Now,
    ) -> Plan {
        let mut plan = Plan::default();
        let flush_bytes = self.tunables.flush_bytes;
        let Some(kernel) = self.kernel_mut(id) else {
            tracing::warn!(kernel_session = %id, seq, "a host message for an unknown kernel session");
            return plan;
        };
        let previous = kernel.routed;
        kernel.routed = seq;
        if let HostEvent::Output { stream, first_line, lines, at } = event {
            self.output(id, previous, stream, first_line, lines, at, &mut plan, now);
            let Some(kernel) = self.kernel_mut(id) else { return plan };
            kernel.output.credit += credit;
            kernel.output.unflushed += credit;
            kernel.output.since.get_or_insert(now.mono);
            if kernel.output.full(flush_bytes) {
                self.flush(id, &mut plan, now);
            } else if kernel.output.credit >= WRITE_BYTES.min(flush_bytes) {
                self.write_out(id, &mut plan);
            }
        } else {
            self.flush_writes(id, &mut plan);
            self.event(id, event, &mut plan, now);
            self.durable(id, &mut plan);
            self.dispatch(id, &mut plan);
        }
        self.caught_up(id, seq, &mut plan);
        plan
    }

    /// One reliable CROP message of a kernel session's host (host 1.3; host.md "Rich output
    /// (1.3)", module `items`), as the daemon read it again (`CropReceipt`). An asset part is
    /// written to its upload and its credit returns once written; it is acknowledged with the
    /// next flush, like output. An item is attached and acknowledged once its commit is durable.
    /// A message found invalid is dropped and acknowledged all the same: no producer wedges its
    /// session.
    pub fn host_crop(
        &mut self,
        id: KernelSessionId,
        seq: u64,
        receipt: CropReceipt,
        credit: u64,
        now: Now,
    ) -> Plan {
        let mut plan = Plan::default();
        let flush_bytes = self.tunables.flush_bytes;
        let Some(kernel) = self.kernel_mut(id) else {
            tracing::warn!(kernel_session = %id, seq, "a host message for an unknown kernel session");
            return plan;
        };
        kernel.routed = seq;
        match receipt {
            CropReceipt::Store(CropMessage::AssetPart(part)) => {
                self.asset_part(id, part, &mut plan, now);
                // Written by the step before it: the credit returns (host.md "Flow control").
                plan.effect(Effect::Host { kernel: id, request: HostRequest::Credit { credit } });
                let Some(kernel) = self.kernel_mut(id) else { return plan };
                kernel.output.unflushed += credit;
                kernel.output.since.get_or_insert(now.mono);
                if kernel.output.full(flush_bytes) {
                    self.flush(id, &mut plan, now);
                }
            }
            CropReceipt::Store(CropMessage::Item(item)) => {
                self.flush_writes(id, &mut plan);
                self.attach_item(id, item, &mut plan);
                if let Some(kernel) = self.kernel_mut(id) {
                    kernel.output.credit += credit;
                }
                self.durable(id, &mut plan);
            }
            CropReceipt::Drop(error) => {
                tracing::warn!(kernel_session = %id, seq, %error, "an invalid CROP message was dropped");
                if let Some(kernel) = self.kernel_mut(id) {
                    kernel.output.credit += credit;
                }
                self.flush_writes(id, &mut plan);
                self.durable(id, &mut plan);
            }
        }
        self.caught_up(id, seq, &mut plan);
        plan
    }

    /// Once the host's resent messages are handled, runs may be handed over again
    /// ([`Notebook::resume_runs`]).
    fn caught_up(&mut self, id: KernelSessionId, seq: u64, plan: &mut Plan) {
        let Some(kernel) = self.kernel_mut(id) else { return };
        if kernel.catch_up.is_none_or(|target| seq < target) {
            return;
        }
        kernel.catch_up = None;
        self.resume_runs(id, plan);
    }
    /// Plans the growth of every stream with unflushed lines, and the publication of the
    /// session's writers, in the current commit.
    fn flush_writes(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let Some(document) = self.document_of_kernel(id) else { return };
        let Some(kernel) = self.kernel_mut(id) else { return };
        let dirty: Vec<(OutputSource, StreamSize)> = std::mem::take(&mut kernel.output.dirty)
            .into_iter()
            .filter_map(|source| kernel.output.streams.get(&source).map(|size| (source, *size)))
            .collect();
        kernel.output.since = None;
        kernel.output.unflushed = 0;
        let commit = plan.commit();
        commit.publish = Some(id);
        for (source, size) in &dirty {
            commit.expect.push((*source, size.size()));
        }
        for (source, size) in dirty {
            let grown =
                self.change_document(plan, document, |doc| doc.grow_output(source, size.size()));
            if let Err(error) = grown {
                tracing::warn!(kernel_session = %id, ?source, %error, "an output size was refused");
            }
        }
    }

    /// Plans the acknowledgement of every host message handled so far, with the output credit
    /// of the flushed lines, after the current commit.
    fn durable(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let Some(kernel) = self.kernel_mut(id) else { return };
        let seq = kernel.routed;
        let credit = std::mem::take(&mut kernel.output.credit);
        kernel.output.acks_queued += 1;
        plan.commit().acked = Some((id, seq));
        plan.effect(Effect::Host { kernel: id, request: HostRequest::Durable { seq, credit } });
    }

    /// An acknowledgement planned for the host of `id` is carried out: the commit before it is
    /// durable. When it was the last one on its way and the output that waited meanwhile has
    /// reached the flush size, [`Notebook::deadline`] says the flush is due now; the host task
    /// that receives the acknowledgement asks for its next deadline right after.
    pub fn durable_carried_out(&mut self, id: KernelSessionId) {
        if let Some(kernel) = self.kernel_mut(id) {
            kernel.output.acks_queued = kernel.output.acks_queued.saturating_sub(1);
        }
    }

    /// Writes the lines of `id` that are in memory to their chunk files and returns their
    /// output credit once that is done, ahead of the commit that makes them durable (ADR-114).
    fn write_out(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let Some(kernel) = self.kernel_mut(id) else { return };
        let credit = std::mem::take(&mut kernel.output.credit);
        if credit == 0 {
            return;
        }
        plan.step(Step::Write { kernel: id });
        plan.effect(Effect::Host { kernel: id, request: HostRequest::Credit { credit } });
    }

    /// Publishes the unflushed lines of `id` and acknowledges what they came with: their credit
    /// returns once they are written, before the commit, and the acknowledgement after it.
    pub(super) fn flush(&mut self, id: KernelSessionId, plan: &mut Plan, _now: Now) {
        self.write_out(id, plan);
        self.flush_writes(id, plan);
        self.durable(id, plan);
    }

    /// Lines of an output stream (spec §4.5): a run's own, startup output (§4.4 item 7), or a
    /// burst of background output (§4.5 rule 2). The cell that holds startup or background
    /// output is created with its first lines; the cell of an earlier burst is sealed then.
    #[allow(clippy::too_many_arguments, reason = "one host message, spelled out")]
    fn output(
        &mut self,
        id: KernelSessionId,
        previous: u64,
        stream: OutputStream,
        first_line: u64,
        lines: Vec<LogicalLine>,
        at: Timestamp,
        plan: &mut Plan,
        now: Now,
    ) {
        let Some(document) = self.document_of_kernel(id) else { return };
        let source = match stream {
            OutputStream::Run(run) => Some(OutputSource::Run(run)),
            OutputStream::Startup => self.startup_cell(id, document, previous, at, plan),
            OutputStream::Background(burst) => {
                self.burst_cell(id, document, previous, burst, first_line, at, plan, now)
            }
        };
        let Some(kernel) = self.kernel_mut(id) else { return };
        let Some(source) = source.filter(|source| kernel.output.streams.contains_key(source))
        else {
            tracing::warn!(kernel_session = %id, ?stream, "lines for a stream that takes none; ignored");
            return;
        };
        let size =
            kernel.output.streams.get_mut(&source).map(|size| size.append(first_line, &lines));
        match size {
            Some(Ok(0)) => {}
            Some(Ok(_)) => {
                kernel.output.dirty.insert(source);
                plan.step(Step::Append { kernel: id, source, first_line, lines });
            }
            Some(Err(error)) => {
                tracing::warn!(kernel_session = %id, ?source, %error, "lines out of order; ignored");
            }
            None => {}
        }
    }

    /// The startup output cell, created with the first startup lines while the kernel starts.
    fn startup_cell(
        &mut self,
        id: KernelSessionId,
        document: DocumentId,
        previous: u64,
        at: Timestamp,
        plan: &mut Plan,
    ) -> Option<OutputSource> {
        let kernel = self.kernel(id)?;
        if let Some(cell) = kernel.startup {
            return Some(OutputSource::Cell(cell));
        }
        if kernel.session.state() != KernelState::Starting {
            return None;
        }
        let cell = CellId::new();
        let output = OutputCell {
            kernel_session: id,
            started_at: at,
            output: Default::default(),
            sealed: false,
        };
        self.structural(id, previous, plan);
        let notice = SystemNotice::StartupOutput(output);
        self.change_document(plan, document, |doc| doc.append_notice(cell, notice)).ok()?;
        let kernel = self.kernel_mut(id)?;
        kernel.startup = Some(cell);
        kernel.output.streams.insert(OutputSource::Cell(cell), StreamSize::default());
        Some(OutputSource::Cell(cell))
    }

    /// The cell of background burst `burst`: a new `Output` cell when the burst is new, with
    /// the cell of the burst before it sealed.
    #[allow(clippy::too_many_arguments, reason = "one host message, spelled out")]
    fn burst_cell(
        &mut self,
        id: KernelSessionId,
        document: DocumentId,
        previous: u64,
        burst: u64,
        first_line: u64,
        at: Timestamp,
        plan: &mut Plan,
        _now: Now,
    ) -> Option<OutputSource> {
        let current = self.kernel(id)?.burst;
        match current {
            Some((Some(n), cell)) if n == burst => return Some(OutputSource::Cell(cell)),
            Some((Some(n), _)) if n > burst => return None,
            Some((None, cell)) => {
                // A cell stored before burst numbers were (schema v2): lines that go on where
                // its lines end are its burst's; anything else is another burst.
                let kernel = self.kernel_mut(id)?;
                let source = OutputSource::Cell(cell);
                let lines = kernel.output.streams.get(&source).map_or(0, |s| s.size().lines);
                if lines > 0 && first_line == lines {
                    kernel.burst = Some((Some(burst), cell));
                    plan.write(Write::OutputBurst(cell, burst));
                    return Some(source);
                }
            }
            _ => {}
        }
        self.structural(id, previous, plan);
        if let Some((_, old)) = current {
            self.seal(id, document, old, plan);
        }
        let cell = CellId::new();
        self.change_document(plan, document, |doc| doc.append_output_cell(cell, id, at)).ok()?;
        // Stored with the cell, so that a restarted daemon knows the burst it holds.
        plan.write(Write::OutputBurst(cell, burst));
        let kernel = self.kernel_mut(id)?;
        kernel.burst = Some((Some(burst), cell));
        kernel.output.streams.insert(OutputSource::Cell(cell), StreamSize::default());
        Some(OutputSource::Cell(cell))
    }

    /// Opens a commit for a change of the document's structure that the next lines need (a
    /// new cell to hold them): it publishes what is unflushed and acknowledges the host
    /// messages before the current one (`previous`), whose lines it covers.
    fn structural(&mut self, id: KernelSessionId, previous: u64, plan: &mut Plan) {
        self.flush_writes(id, plan);
        let Some(kernel) = self.kernel_mut(id) else { return };
        let credit = std::mem::take(&mut kernel.output.credit);
        kernel.output.acks_queued += 1;
        plan.commit().acked = Some((id, previous));
        plan.effect(Effect::Host {
            kernel: id,
            request: HostRequest::Durable { seq: previous, credit },
        });
        // The next writes start a new commit, after the acknowledgement.
        plan.commit();
    }

    /// Seals an output cell: its lines were published in the current commit (spec §4.4 item
    /// 7, §4.5 rule 2).
    fn seal(&mut self, id: KernelSessionId, document: DocumentId, cell: CellId, plan: &mut Plan) {
        let source = OutputSource::Cell(cell);
        if let Some(kernel) = self.kernel_mut(id) {
            kernel.output.streams.remove(&source);
            kernel.output.dirty.remove(&source);
        }
        if let Err(error) = self.change_document(plan, document, |doc| doc.seal_output(cell)) {
            tracing::warn!(kernel_session = %id, %error, "an output cell could not be sealed");
        }
        plan.commit().close.push(source);
    }

    /// A Full or Prompt kernel whose integration did not come up fell back to Raw
    /// (`kernel_hello` RAW, spec §4.2): the runs queued meanwhile end Interrupted without
    /// starting (spec §3.6 "No hidden replay"), and the kernel is its fallback run from now on,
    /// which the host started itself (it reports `run_started`, never `run_finished`: the run
    /// ends with the session). Its cell is a command cell without text.
    fn fall_back_to_raw(
        &mut self,
        id: KernelSessionId,
        document: DocumentId,
        withdrawn: Vec<RunId>,
        plan: &mut Plan,
        now: Now,
    ) {
        for run in withdrawn {
            let ended = self.change_document(plan, document, |doc| {
                doc.finish_run(run, RunStatus::Interrupted, now.wall, None, false)
            });
            if let Err(error) = ended {
                tracing::warn!(kernel_session = %id, %error, "a queued run of a fallback did not end");
            }
            plan.write(Write::HistoryFinished(run, RunStatus::Interrupted, now.wall));
        }
        self.settle_batches(plan);
        let Some(run) = self.kernel(id).and_then(|kernel| kernel.session.fallback_run()) else {
            return;
        };
        let appended = self.change_document(plan, document, |doc| {
            doc.append_command(CellId::new(), run, id, String::new(), RunOrigin::User)
        });
        if let Err(error) = appended {
            tracing::warn!(kernel_session = %id, %error, "the cell of the fallback run was refused");
        }
        if let Some(kernel) = self.kernel_mut(id) {
            kernel.raw_run = Some(run);
        }
    }

    /// A reliable message other than output, after the unflushed lines were planned.
    fn event(&mut self, id: KernelSessionId, event: HostEvent, plan: &mut Plan, now: Now) {
        let Some(document) = self.document_of_kernel(id) else { return };
        match event {
            HostEvent::KernelHello { level, cwd, wsl } => {
                let Some(kernel) = self.kernel_mut(id) else { return };
                let applied = match kernel.session.apply(KernelEvent::Hello(level)) {
                    Ok(applied) => applied,
                    Err(error) => {
                        tracing::warn!(kernel_session = %id, %error, "a hello was refused");
                        return;
                    }
                };
                if let Some(cwd) = cwd {
                    let _ = kernel.session.set_cwd(cwd);
                }
                // How a WSL2 kernel runs reaches clients with its state (spec §6.10: "the
                // surface shows that it is in fallback mode").
                if let Some(wsl) = wsl
                    && let Err(error) = kernel.session.set_wsl(wsl)
                {
                    tracing::warn!(kernel_session = %id, %error, "WSL2 facts were refused");
                }
                if let Some(cell) = kernel.startup.take() {
                    self.seal(id, document, cell, plan);
                }
                if let Applied::FellBack { withdrawn } = applied {
                    self.fall_back_to_raw(id, document, withdrawn, plan, now);
                }
                self.write_kernel(plan, id, false);
            }
            HostEvent::RunStarted { run, at, cwd, type_ahead_discarded } => {
                let Some(kernel) = self.kernel_mut(id) else { return };
                // A host only starts a run it was handed. The next queued run starting means
                // it was handed over by the daemon before this one, whose hand-over the store
                // does not record (a daemon restart, spec §10.4): it executes.
                if kernel.session.state().run().is_none()
                    && kernel.session.queued().next() == Some(run)
                {
                    let _ = kernel.session.dispatch();
                }
                let number = match kernel.session.run_started(run) {
                    Ok(number) => number,
                    Err(error) => {
                        tracing::warn!(kernel_session = %id, %error, "a run start was refused");
                        return;
                    }
                };
                let verified = kernel.session.level().verifies_runs();
                if let Some(cwd) = &cwd {
                    let _ = kernel.session.set_cwd(cwd.clone());
                }
                kernel.output.streams.insert(OutputSource::Run(run), StreamSize::default());
                let started = cwd.clone();
                if let Err(error) = self.change_document(plan, document, |doc| {
                    doc.start_run(run, number, at, started, verified, type_ahead_discarded)
                }) {
                    tracing::warn!(kernel_session = %id, %error, "a run start was refused");
                }
                self.write_kernel(plan, id, false);
                plan.write(Write::HistoryStarted(run, cwd, at));
            }
            HostEvent::RunFinished { run, at, status, cwd, interactive } => {
                let Some(kernel) = self.kernel_mut(id) else { return };
                if let Err(error) = kernel.session.run_finished(run) {
                    tracing::warn!(kernel_session = %id, %error, "a run end was refused");
                    return;
                }
                if let Some(cwd) = &cwd {
                    let _ = kernel.session.set_cwd(cwd.clone());
                }
                if kernel.host_run == Some(run) {
                    kernel.host_run = None;
                }
                kernel.output.streams.remove(&OutputSource::Run(run));
                if let Err(error) = self.change_document(plan, document, |doc| {
                    doc.finish_run(run, status, at, cwd, interactive)
                }) {
                    tracing::warn!(kernel_session = %id, %error, "a run end was refused");
                }
                plan.commit().close.push(OutputSource::Run(run));
                self.write_kernel(plan, id, false);
                plan.write(Write::HistoryFinished(run, status, at));
                // Before the next run is handed over (`host_event` dispatches after this).
                self.batch_run_ended(id, run, status, plan, now);
            }
            HostEvent::KernelExited { exit, at } => {
                self.final_event(id, KernelEvent::Exited(exit), at, plan, now);
            }
            // "Session ended — WSL stopped" with *Restart kernel* (spec §6.8, §18 Scenario P).
            HostEvent::KernelLost { reason, at } => {
                self.final_event(id, KernelEvent::Lost(reason), at, plan, now);
            }
            HostEvent::SpawnFailed(reason) => {
                self.final_event(id, KernelEvent::SpawnFailed(reason), now.wall, plan, now);
            }
            HostEvent::Output { .. } => {}
        }
    }

    fn final_event(
        &mut self,
        id: KernelSessionId,
        event: KernelEvent,
        at: Timestamp,
        plan: &mut Plan,
        now: Now,
    ) {
        let Some(kernel) = self.kernel_mut(id) else { return };
        // A lost session gets its "Session ended" notice (spec §10.4).
        let lost = match event {
            KernelEvent::Lost(reason) => Some(reason),
            _ => None,
        };
        match kernel.session.apply(event) {
            Ok(Applied::Ended(termination)) => self.terminate(id, termination, at, lost, plan, now),
            Ok(Applied::Continued | Applied::FellBack { .. }) => {}
            Err(error) => tracing::warn!(kernel_session = %id, %error, "a final event was refused"),
        }
    }

    /// The session reached a final state (spec §6.6): its run in progress ends (Interrupted,
    /// or Unknown for a Raw kernel's run that ended with its kernel, spec §3.4, §4.5 rule 3),
    /// queued runs are withdrawn and never re-executed (spec §3.6 "No hidden replay"), open
    /// output cells are sealed, and a restart's successor starts.
    fn terminate(
        &mut self,
        id: KernelSessionId,
        termination: Termination,
        at: Timestamp,
        lost: Option<LostReason>,
        plan: &mut Plan,
        now: Now,
    ) {
        let Some(document) = self.document_of_kernel(id) else { return };
        let Some(kernel) = self.kernel_mut(id) else { return };
        kernel.ended_at = Some(at.max(kernel.started_at));
        kernel.ending = None;
        let raw = kernel.raw_run;
        // The first queued run of a session not reconnected since the daemon's start may have
        // been handed over: it ends Interrupted (spec §4.5 rule 3), it is not withdrawn.
        let handed = (kernel.handed_unknown && termination.run_in_progress.is_none())
            .then(|| termination.never_started.first().copied())
            .flatten();
        let open: Vec<CellId> =
            kernel.startup.take().into_iter().chain(kernel.burst.take().map(|(_, c)| c)).collect();
        let successor = kernel.successor.take();
        if let Some(run) = termination.run_in_progress {
            let started = self
                .documents
                .get(&document)
                .and_then(|doc| doc.run(run))
                .is_some_and(|run| run.started_at.is_some());
            let status = if started && raw == Some(run) && lost.is_none() {
                RunStatus::Unknown
            } else {
                RunStatus::Interrupted
            };
            if let Some(kernel) = self.kernel_mut(id) {
                kernel.output.streams.remove(&OutputSource::Run(run));
            }
            if let Err(error) = self
                .change_document(plan, document, |doc| doc.finish_run(run, status, at, None, false))
            {
                tracing::warn!(kernel_session = %id, %error, "the run in progress could not end");
            }
            plan.commit().close.push(OutputSource::Run(run));
            plan.write(Write::HistoryFinished(run, status, at));
        }
        for run in termination.never_started {
            // A Raw kernel's one run is the session itself: it ends with it, never started.
            let ended = if raw == Some(run) || handed == Some(run) {
                self.change_document(plan, document, |doc| {
                    doc.finish_run(run, RunStatus::Interrupted, at, None, false)
                })
            } else {
                self.change_document(plan, document, |doc| doc.remove_run(run))
            };
            if let Err(error) = ended {
                tracing::warn!(kernel_session = %id, %error, "a queued run could not be withdrawn");
            }
            plan.write(Write::HistoryFinished(run, RunStatus::Interrupted, at));
        }
        for cell in open {
            self.seal(id, document, cell, plan);
        }
        if let Some(kernel) = self.kernel_mut(id) {
            for source in std::mem::take(&mut kernel.output.streams).into_keys() {
                plan.commit().close.push(source);
            }
        }
        if let Some(reason) = lost {
            let notice = SystemNotice::SessionEnded { kernel_session: id, reason };
            if let Err(error) =
                self.change_document(plan, document, |doc| doc.append_notice(CellId::new(), notice))
            {
                tracing::warn!(kernel_session = %id, %error, "the notice of a lost session failed");
            }
        }
        self.write_kernel(plan, id, false);
        // The assets no item names go with the session (module `items`).
        self.session_assets_end(id, plan);
        // Its queued runs are withdrawn: the batches they belonged to are done.
        self.settle_batches(plan);
        if let Some(successor) = successor {
            self.start_successor(successor, plan, now);
        }
    }

    /// Starts a restart's successor once its predecessor has ended (spec §3.10 "Restart
    /// kernel").
    fn start_successor(&mut self, id: KernelSessionId, plan: &mut Plan, now: Now) {
        let Some(kernel) = self.kernel_mut(id) else { return };
        if kernel.phase != HostPhase::Deferred || kernel.session.state().is_final() {
            return;
        }
        kernel.started_at = now.wall;
        self.begin_session(id, true, plan);
    }

    // --- the store at start (spec §10.4) ----------------------------------------------------

    /// A kernel session the store records as live whose host is gone: it is lost (spec §6.8,
    /// §10.4). Its run in progress ends Interrupted, its queued runs are withdrawn, and its
    /// surface shows "Session ended" with *Restart kernel*.
    ///
    /// `boot` is when the system booted: after the session started, the session ended with
    /// the system ("system restart"); before, with the engine ("engine stopped"); unknown,
    /// its host was lost.
    pub fn lost_at_start(
        &mut self,
        record: KernelSessionRecord,
        boot: Option<Timestamp>,
        now: Now,
    ) -> Plan {
        let mut plan = Plan::default();
        let id = record.info.id;
        let reason = match boot {
            Some(boot) if boot > record.started_at => LostReason::SystemRestart,
            Some(_) => LostReason::EngineStopped,
            None => LostReason::HostLost,
        };
        // Restored at load: it may have changed since (runs queued or withdrawn while it
        // waited), so it ends from what it is now, not from the record read at load.
        if let Some(kernel) = self.kernel_mut(id) {
            kernel.phase = HostPhase::Gone;
            match kernel.session.apply(KernelEvent::Lost(reason)) {
                Ok(Applied::Ended(termination)) => {
                    self.flush_writes(id, &mut plan);
                    self.terminate(id, termination, now.wall, Some(reason), &mut plan, now);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(kernel_session = %id, %error, "a lost session was refused")
                }
            }
            // It has no host task: only its record is kept, as when one ends.
            self.host_task_ended(id);
            return plan;
        }
        let document = self.document_of_surface(record.info.surface);
        if let Some(document) = document {
            let runs: Vec<(RunId, bool)> = self
                .documents
                .get(&document)
                .map(|doc| {
                    doc.runs()
                        .filter(|run| run.kernel_session == id && !run.is_finished())
                        .map(|run| (run.id, run.started_at.is_some()))
                        .collect()
                })
                .unwrap_or_default();
            // A Raw kernel's one run ends with it; so does the run in progress, and the first
            // queued one, which may have been handed over (the store records starts, not
            // hand-overs; spec §4.5 rule 3). Other queued runs are withdrawn.
            let raw = record.info.level == KernelLevel::Raw;
            let handed =
                record.info.state.run().or_else(|| runs.iter().find(|(_, s)| !s).map(|(r, _)| *r));
            for (run, started) in runs {
                let result = self.change_document(&mut plan, document, |doc| {
                    if started || raw || handed == Some(run) {
                        doc.finish_run(run, RunStatus::Interrupted, now.wall, None, false)
                    } else {
                        doc.remove_run(run)
                    }
                });
                if let Err(error) = result {
                    tracing::warn!(kernel_session = %id, %error, "a run of a lost session");
                }
                plan.write(Write::HistoryFinished(run, RunStatus::Interrupted, now.wall));
            }
            self.settle_batches(&mut plan);
            let open: Vec<CellId> = self
                .documents
                .get(&document)
                .map(|doc| {
                    doc.cells()
                        .iter()
                        .filter(|cell| {
                            cell.output().is_some_and(|o| o.kernel_session == id && !o.sealed)
                        })
                        .map(|cell| cell.id)
                        .collect()
                })
                .unwrap_or_default();
            for cell in open {
                let _ = self.change_document(&mut plan, document, |doc| doc.seal_output(cell));
            }
            let notice = SystemNotice::SessionEnded { kernel_session: id, reason };
            let _ = self.change_document(&mut plan, document, |doc| {
                doc.append_notice(CellId::new(), notice)
            });
        }
        // Its uploads that the store went on with go with it.
        self.session_assets_end(id, &mut plan);
        let mut info = record.info.clone();
        info.state = KernelState::Lost(reason);
        let ended = KernelSessionRecord {
            info: info.clone(),
            ended_at: Some(now.wall.max(record.started_at)),
            ..record
        };
        self.publish_kernel(info);
        plan.write(Write::UpdateKernel(ended.clone()));
        self.kernels.insert(id, KernelEntry::Stored(Box::new(ended)));
        plan
    }

    /// Rebuilds a live kernel session the store records, for a reconnect to its host after a
    /// daemon restart (spec §10.4): its state machine (`KernelSession::restore`, with its
    /// queue from the document), the last host message stored (`acked`, where the host
    /// resumes), and the streams that still take lines at their stored sizes (`size`, read
    /// from the store): the run in progress once started, and the startup and burst cells
    /// that are not sealed. A restart that was waiting for the session's end is not restored:
    /// its successor was never stored (ADR-112).
    ///
    /// # Errors
    ///
    /// When the record and the document do not agree, or a size cannot be read; the caller
    /// keeps the session as recorded then (`Notebook::keep_stored`).
    pub fn restore_kernel(
        &mut self,
        record: &KernelSessionRecord,
        acked: u64,
        mut size: impl FnMut(OutputSource) -> Result<StreamSize, String>,
        mut burst: impl FnMut(CellId) -> Result<Option<u64>, String>,
    ) -> Result<(), String> {
        let id = record.info.id;
        let document = self.document_of_surface(record.info.surface).ok_or("no document")?;
        let doc = self.documents.get(&document).ok_or("no document")?;
        let current = record.info.state.run();
        let current_started =
            current.and_then(|run| doc.run(run)).is_some_and(|run| run.started_at.is_some());
        // Run IDs are time-ordered: their order is the order of submission.
        let queued: Vec<RunId> = doc
            .runs()
            .filter(|run| run.kernel_session == id && run.status == RunStatus::Queued)
            .map(|run| run.id)
            .filter(|run| Some(*run) != current)
            .collect();
        // A Raw kernel's one run; for one that fell back to Raw, its fallback run.
        let raw_run = if record.info.launch.level == KernelLevel::Raw {
            doc.runs().find(|run| run.kernel_session == id).map(|run| run.id)
        } else if record.info.level == KernelLevel::Raw {
            record.info.fallback_run
        } else {
            None
        };
        let open: Vec<(CellId, bool)> = doc
            .cells()
            .iter()
            .filter(|cell| cell.output().is_some_and(|o| o.kernel_session == id && !o.sealed))
            .map(|cell| (cell.id, matches!(cell.kind, CellKind::System(_))))
            .collect();
        let session = KernelSession::restore(
            record.info.clone(),
            record.runs_started,
            current_started,
            queued,
        )
        .map_err(|error| error.to_string())?;
        let mut kernel = Kernel::new(session, record.started_at, HostPhase::Connecting);
        kernel.routed = acked;
        kernel.raw_run = raw_run;
        kernel.handed_unknown = true;
        if let Some(run) = current.filter(|_| current_started) {
            let source = OutputSource::Run(run);
            kernel.output.streams.insert(source, size(source)?);
        }
        for (cell, startup) in open {
            let source = OutputSource::Cell(cell);
            kernel.output.streams.insert(source, size(source)?);
            if startup {
                kernel.startup = Some(cell);
            } else {
                // Its burst, as stored: the next burst gets a cell of its own.
                kernel.burst = Some((burst(cell)?, cell));
            }
        }
        self.kernels.insert(id, KernelEntry::Live(Box::new(kernel)));
        Ok(())
    }

    /// Keeps a kernel session as the store records it, without a state machine (a live one
    /// whose host is not reconnected, `crate::seam::resume_at_start`).
    pub fn keep_stored(&mut self, record: KernelSessionRecord) {
        self.kernels.insert(record.info.id, KernelEntry::Stored(Box::new(record)));
    }

    /// The host task of `id` ended. A final session's entry keeps only its record.
    pub fn host_task_ended(&mut self, id: KernelSessionId) {
        let record = match self.kernels.get(&id) {
            Some(KernelEntry::Live(kernel)) if kernel.session.state().is_final() => kernel.record(),
            _ => return,
        };
        self.kernels.insert(id, KernelEntry::Stored(Box::new(record)));
    }

    /// Whether `id` waits for its predecessor (a restart) and has no host task yet.
    #[must_use]
    pub fn is_deferred(&self, id: KernelSessionId) -> bool {
        self.kernel(id).is_some_and(|kernel| kernel.phase == HostPhase::Deferred)
    }

    /// The level and launch spec of a kernel session, for its host task.
    #[must_use]
    pub fn launch_of(&self, id: KernelSessionId) -> Option<(KernelLevel, LaunchSpec)> {
        let kernel = self.kernel(id)?;
        Some((kernel.session.level(), kernel.session.launch().clone()))
    }

    /// The kernel session that executes `run` now, if any: where input and screen requests for
    /// a live run go (spec §3.5, §4.6).
    #[must_use]
    pub fn executing(&self, run: RunId) -> Option<KernelSessionId> {
        self.kernels.iter().find_map(|(id, entry)| match entry {
            KernelEntry::Live(kernel) if kernel.session.state().run() == Some(run) => Some(*id),
            _ => None,
        })
    }

    /// Whether `cell` holds output that still takes lines (startup output or the current
    /// background burst of a live kernel).
    #[must_use]
    pub fn takes_lines(&self, cell: CellId) -> bool {
        self.kernels.values().any(|entry| match entry {
            KernelEntry::Live(kernel) => {
                kernel.startup == Some(cell) || kernel.burst.is_some_and(|(_, c)| c == cell)
            }
            KernelEntry::Stored(_) => false,
        })
    }

    /// Whether a cell holds output itself.
    #[must_use]
    pub fn holds_output(&self, document: DocumentId, cell: CellId) -> bool {
        self.documents.get(&document).and_then(|doc| doc.cell(cell)).is_some_and(|cell| {
            matches!(
                cell.kind,
                CellKind::Output(_) | CellKind::System(SystemNotice::StartupOutput(_))
            )
        })
    }

    /// Retention removed the lines of `source` below `first_line` (spec §10.3): a stream that
    /// still takes lines counts from there, so that the sizes its next flush puts in the
    /// document keep the removed lines removed.
    pub(super) fn stream_pruned(&mut self, source: OutputSource, first_line: u64) {
        for entry in self.kernels.values_mut() {
            if let KernelEntry::Live(kernel) = entry
                && let Some(size) = kernel.output.streams.get_mut(&source)
            {
                let first_line = first_line.max(size.size().first_line);
                *size = size.with_first_line(first_line);
            }
        }
    }

    /// The size a kernel session counts for a stream that takes lines, for tests.
    #[cfg(test)]
    pub(crate) fn counted(&self, id: KernelSessionId, source: OutputSource) -> Option<StreamSize> {
        self.kernel(id)?.output.streams.get(&source).copied()
    }

    /// Shares a kernel session's state for tests.
    #[cfg(test)]
    pub(crate) fn live(&self, id: KernelSessionId) -> &Kernel {
        self.kernel(id).expect("a live kernel session")
    }
}
