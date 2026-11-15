//! Terminal sessions and their documents behind the protocol (spec §6.2–§6.5; contract C-1.5).
//!
//! [`Sessions`] is the hub's part that knows sessions: one `SessionRuntime` per daemon, a
//! record per session, the session limit, the retention of ended sessions, and the
//! idempotency keys of mutating requests. Like the rest of the hub it does no I/O and never
//! waits: every call into a session only queues something for the session's own threads
//! (`console_mux::session`, "Threads").
//!
//! # Threads
//!
//! * The daemon's runtime thread runs the hub, and so every method here, under the hub's
//!   lock. Nothing here calls the engine or the publisher, and nothing blocks.
//! * Each session's worker thread runs its engine and its [`DocSink`], which owns the
//!   session's publisher. Document requests reach the publisher as engine calls
//!   ([`DocPort`]), so the publisher is only ever touched on that thread.
//! * A worker talks to clients through their [`Outlet`]s and to the hub through the
//!   [`EventQueue`]; it never takes the hub's lock. The pump task (`server`) takes the queue
//!   on the runtime thread and hands it to [`Sessions::apply_events`].
//! * The one blocking call, `SessionRuntime::shutdown`, is made after the runtime has
//!   stopped serving ([`Sessions::finish`]).
//!
//! # Bounds
//!
//! At most [`SessionSettings::max_live`] sessions run at once (more is `QUOTA_EXCEEDED`), and
//! at most [`SessionSettings::max_ended`] ended sessions are kept for their history; the
//! oldest ended session is removed first. Every session's document is bounded by
//! `SessionLimits::memory_budget_bytes` (256 MiB until disk retention exists, M2): at the
//! ceiling the oldest closed blocks are evicted ([`DocSink`]).

mod doc;
mod events;
mod ops;
mod wire;

#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
pub(crate) use tests::test_sessions;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use console_blocks::EngineConfig;
use console_domain::{DocumentId, EnvPath, ExecEnv, LaunchSpec, SessionState, TerminalSessionId};
use console_mux::publish::PublisherLimits;
use console_mux::session::{
    ClientId, PtyHost, RuntimeOptions, SessionConfig, SessionError, SessionHandle, SessionInfo,
    SessionLimits, SessionRuntime, SessionVerification, StartOptions, spawn_session_with,
};
use console_protocol::{RemoteError, pb};
use console_terminal::Modes;

pub use doc::{DocCore, DocPort, DocRequest, DocSink, StateSink};

/// How often a session's failed sink is replaced before its document is given up.
pub const MAX_REATTACH: u32 = 3;
pub use events::EventQueue;
pub use ops::{Check, OpKind, OperationLog, Outcome};
pub use wire::session_info;

use crate::outlet::Outlet;

/// The settings of a daemon's sessions. Everything here is *(tunable)*.
#[derive(Debug, Clone)]
pub struct SessionSettings {
    /// The per-user, versioned directory the shell integration's files are written to
    /// (ADR-008 decision 5).
    pub integration_dir: PathBuf,
    /// The bounds of every session (spec §6.3, §6.4, §4.5).
    pub limits: SessionLimits,
    /// The engine settings of every session.
    pub engine: EngineConfig,
    /// The bounds of every session's publisher (spec §5.6, §6.4).
    pub publisher: PublisherLimits,
    /// Sessions that may run (`Creating`, `Running`, `Terminating`) at the same time.
    pub max_live: usize,
    /// Ended sessions (`Exited`, `Failed`, `Lost`) kept for their history.
    pub max_ended: usize,
}

/// The whole shutdown has to fit into the 5 s that Windows gives a console process to close
/// (`CLOSE_GRACE`); this is what is planned of it, with half a second to spare: the graceful
/// end ([`crate::SESSION_STOP_GRACE`]), then the forced end and at most the rest of the
/// budget for terminals that something else holds ([`Sessions::finish`]).
pub const SHUTDOWN_BUDGET: Duration = Duration::from_millis(4500);

impl SessionSettings {
    /// The defaults, with the integration files below `integration_dir`. A shell that exits
    /// by itself keeps the runtime's drain grace (5 s): output of a background job can
    /// legitimately trail; only the shutdown waits less ([`Sessions::finish`]).
    pub fn new(integration_dir: PathBuf) -> SessionSettings {
        SessionSettings {
            integration_dir,
            limits: SessionLimits::default(),
            engine: EngineConfig::default(),
            publisher: PublisherLimits::default(),
            max_live: 64,
            max_ended: 32,
        }
    }
}

/// A `SessionError` as the wire error that answers the request.
pub(crate) fn session_error(error: &SessionError) -> RemoteError {
    match error {
        SessionError::Removed => RemoteError::not_found("the session was removed"),
        SessionError::InputQueueFull { .. } | SessionError::Busy => {
            RemoteError::new(pb::ErrorCode::QuotaExceeded, error.to_string())
        }
        SessionError::InputTooLarge { .. } | SessionError::NotRunning { .. } => {
            RemoteError::invalid_request(error.to_string())
        }
        SessionError::RuntimeClosed => RemoteError::unsupported(error.to_string()),
        _ => RemoteError::internal(error.to_string()),
    }
}

/// A session as the hub keeps it.
#[derive(Debug)]
struct Record {
    handle: SessionHandle,
    port: DocPort,
    launch: LaunchSpec,
    /// The last state the hub has passed on: what `SessionList`, `SessionSubscribe`, and a
    /// repeated create report, so that a client never sees a state older than one it was
    /// sent (events that are still queued are newer).
    info: SessionInfo,
    /// How often a new sink was attached because the last one panicked.
    reattached: u32,
}

/// The sessions of one daemon. See the module documentation.
pub struct Sessions {
    runtime: Arc<SessionRuntime>,
    settings: SessionSettings,
    records: BTreeMap<TerminalSessionId, Record>,
    documents: HashMap<DocumentId, TerminalSessionId>,
    /// Ended sessions, oldest first.
    ended: VecDeque<TerminalSessionId>,
    events: Arc<EventQueue>,
    ops: OperationLog,
    /// Connections that follow `SessionEvent`s.
    watchers: BTreeSet<u64>,
    /// Test seam: handed to every sink created from now on (`DocSink::fault`).
    #[cfg(test)]
    pub(crate) sink_fault: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Test seam: handed to every sink created from now on (`DocSink::attach_fault`).
    #[cfg(test)]
    pub(crate) attach_fault: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sessions")
            .field("sessions", &self.records.len())
            .field("live", &self.live_count())
            .field("watchers", &self.watchers.len())
            .finish_non_exhaustive()
    }
}

/// A launch spec the daemon starts, or why it does not.
fn check_launch(launch: &LaunchSpec) -> Result<(), RemoteError> {
    if launch.env != ExecEnv::Host {
        return Err(RemoteError::unsupported("WSL sessions are not supported by this daemon yet"));
    }
    if !Path::new(&launch.program).is_absolute() {
        return Err(RemoteError::invalid_request("the program must be an absolute path"));
    }
    match &launch.cwd {
        None => Ok(()),
        Some(EnvPath::Host(path)) if path.is_absolute() => Ok(()),
        Some(EnvPath::Host(_)) => {
            Err(RemoteError::invalid_request("the working directory must be an absolute path"))
        }
        Some(EnvPath::Wsl { .. }) => {
            Err(RemoteError::unsupported("a WSL working directory needs a WSL session"))
        }
    }
}

fn clamp_u16(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

/// The id named by a request.
fn session_id(bytes: &[u8]) -> Result<TerminalSessionId, RemoteError> {
    Ok(TerminalSessionId::from_bytes(bytes)?)
}

impl Sessions {
    /// A daemon's sessions, over `options` (the pseudoterminal, the login environment, the
    /// verifier).
    pub fn new(options: RuntimeOptions, settings: SessionSettings) -> Sessions {
        Sessions {
            runtime: Arc::new(SessionRuntime::new(options)),
            settings,
            records: BTreeMap::new(),
            documents: HashMap::new(),
            ended: VecDeque::new(),
            events: Arc::new(EventQueue::default()),
            ops: OperationLog::default(),
            watchers: BTreeSet::new(),
            #[cfg(test)]
            sink_fault: None,
            #[cfg(test)]
            attach_fault: None,
        }
    }

    /// The production wiring: the platform's pseudoterminal, the user's login environment,
    /// and the shell-integration verifier (`console_mux::session`). Without the pinned
    /// ConPTY every session fails with `PTY_UNAVAILABLE`, and the daemon says why once.
    pub fn native(settings: SessionSettings) -> Sessions {
        use console_mux::session::{NativePty, ShellAuth};
        use console_platform::procenv::{LoginEnv, LoginEnvOptions};
        let pty: Arc<dyn PtyHost> = match NativePty::native_default() {
            Ok(pty) => Arc::new(pty),
            Err(error) => {
                tracing::warn!(error = %crate::logging::sanitized(&error), "no pseudoterminal: sessions will fail");
                Arc::new(NoPty)
            }
        };
        let options = RuntimeOptions::new(
            pty,
            Arc::new(LoginEnv::new(LoginEnvOptions::default())),
            Arc::new(ShellAuth),
        );
        Sessions::new(options, settings)
    }

    /// The queue the session workers report their state to.
    pub fn events(&self) -> Arc<EventQueue> {
        Arc::clone(&self.events)
    }

    /// The settings in effect.
    pub fn settings(&self) -> &SessionSettings {
        &self.settings
    }

    /// Sessions that may still have a process: `Creating`, `Running`, `Terminating`.
    pub fn live_count(&self) -> usize {
        self.records.values().filter(|record| !record.info.state.is_terminal()).count()
    }

    /// Every session the daemon keeps.
    pub fn count(&self) -> usize {
        self.records.len()
    }

    /// The session runtime, for the shutdown and for tests.
    pub fn runtime(&self) -> Arc<SessionRuntime> {
        Arc::clone(&self.runtime)
    }

    /// The handle of a session, for tests and diagnostics.
    pub fn handle(&self, id: TerminalSessionId) -> Option<SessionHandle> {
        self.records.get(&id).map(|record| record.handle.clone())
    }

    fn record(&self, id: TerminalSessionId) -> Result<&Record, RemoteError> {
        self.records.get(&id).ok_or_else(|| RemoteError::not_found(format!("no session {id}")))
    }

    fn wire(record: &Record) -> pb::SessionInfo {
        session_info(&record.info, &record.launch)
    }

    /// Every session as the hub last passed it on.
    pub fn list(&self) -> Vec<pb::SessionInfo> {
        self.records.values().map(Self::wire).collect()
    }

    // --- requests --------------------------------------------------------------------

    /// `SessionCreate` (spec §6.2, §6.6): validates the launch spec, enforces the limit, and
    /// starts the session; the reply is its state, `CREATING`.
    pub fn create(
        &mut self,
        conn: u64,
        key: &[u8],
        request: &pb::SessionCreateRequest,
    ) -> Result<pb::SessionInfo, RemoteError> {
        let fresh = match self.ops.check(conn, key, OpKind::Create, None)? {
            Check::Repeat(Outcome::Created(id)) => return Ok(Self::wire(self.record(id)?)),
            Check::Repeat(_) => return Err(RemoteError::internal("operation log inconsistent")),
            Check::NoKey => None,
            Check::New(key) => Some(key),
        };
        let launch: LaunchSpec = request
            .launch
            .clone()
            .ok_or_else(|| RemoteError::invalid_request("`launch` is required"))?
            .into();
        check_launch(&launch)?;
        if self.live_count() >= self.settings.max_live {
            return Err(RemoteError::new(
                pb::ErrorCode::QuotaExceeded,
                format!("at most {} sessions may run at the same time", self.settings.max_live),
            ));
        }
        let limits = self.settings.limits;
        let config = SessionConfig {
            id: TerminalSessionId::new(),
            document: DocumentId::new(),
            launch: launch.clone(),
            size: (clamp_u16(request.cols), clamp_u16(request.rows)),
            integration_dir: self.settings.integration_dir.clone(),
            limits,
            engine: self.settings.engine,
        };
        let info = SessionInfo {
            id: config.id,
            document: config.document,
            state: SessionState::Creating,
            failure: None,
            launch: None,
            pid: None,
            size: limits.clamp_size(config.size),
            title: None,
            cwd: None,
            modes: Modes::default(),
            verification: SessionVerification::Unavailable,
            output_incomplete: false,
            terminal_held: false,
            processes_at_end: None,
            memory_limited: false,
            sink_failed: false,
        };
        let (id, document) = (config.id, config.document);
        let core = Arc::new(Mutex::new(DocCore::new(
            document,
            launch.env.clone(),
            self.settings.publisher,
        )));
        #[allow(unused_mut)] // set only in tests
        let mut sink = DocSink::new(id, Arc::clone(&core), Arc::clone(&self.events));
        #[cfg(test)]
        {
            sink.fault = self.sink_fault.clone();
            sink.attach_fault = self.attach_fault.clone();
        }
        let options = StartOptions { shell_integration: !request.disable_shell_integration };
        let handle = spawn_session_with(config, options, Box::new(sink), &self.runtime)
            .map_err(|error| session_error(&error))?;
        let port = DocPort::new(handle.clone(), core);
        tracing::info!(session = %id, %document, integration = options.shell_integration, "session requested");
        self.records.insert(id, Record { handle, port, launch, info, reattached: 0 });
        self.documents.insert(document, id);
        if let Some(key) = fresh {
            self.ops.remember(conn, key, OpKind::Create, None, Outcome::Created(id));
        }
        self.record(id).map(Self::wire)
    }

    /// `SessionInput` (spec §6.3): one input of `conn`, in the session's single order. A full
    /// input queue is `QUOTA_EXCEEDED`; nothing is ever dropped.
    pub fn input(
        &mut self,
        conn: u64,
        key: &[u8],
        request: &pb::SessionInputRequest,
    ) -> Result<u64, RemoteError> {
        let id = session_id(&request.session_id)?;
        let fresh = match self.ops.check(conn, key, OpKind::Input, Some(id))? {
            Check::Repeat(Outcome::Input(seq)) => return Ok(seq),
            Check::Repeat(_) => return Err(RemoteError::internal("operation log inconsistent")),
            Check::NoKey => None,
            Check::New(key) => Some(key),
        };
        let record = self.record(id)?;
        let seq = record
            .handle
            .input(ClientId(conn), request.data.clone())
            .map_err(|error| session_error(&error))?
            .0;
        if let Some(key) = fresh {
            self.ops.remember(conn, key, OpKind::Input, Some(id), Outcome::Input(seq));
        }
        Ok(seq)
    }

    /// `SessionResize` (spec §6.3): the size in effect afterwards. A client without the size
    /// authority changes nothing and is told the session's size.
    pub fn resize(
        &mut self,
        conn: u64,
        request: &pb::SessionResizeRequest,
    ) -> Result<(u32, u32), RemoteError> {
        let id = session_id(&request.session_id)?;
        let record = self.record(id)?;
        let size = (clamp_u16(request.cols), clamp_u16(request.rows));
        match record.handle.resize(ClientId(conn), size.0, size.1) {
            Ok(()) => {
                let (cols, rows) = self.settings.limits.clamp_size(size);
                Ok((u32::from(cols), u32::from(rows)))
            }
            Err(SessionError::NotSizeAuthority) => {
                let (cols, rows) = record.handle.info().size;
                Ok((u32::from(cols), u32::from(rows)))
            }
            Err(error) => Err(session_error(&error)),
        }
    }

    /// `SessionTerminate` (spec §4.5): graceful, then forced after the grace; or forced at
    /// once. A session that has ended already is not an error.
    pub fn terminate(
        &mut self,
        conn: u64,
        key: &[u8],
        request: &pb::SessionTerminateRequest,
    ) -> Result<(), RemoteError> {
        let id = session_id(&request.session_id)?;
        let fresh = match self.ops.check(conn, key, OpKind::Terminate, Some(id))? {
            Check::Repeat(_) => return Ok(()),
            Check::NoKey => None,
            Check::New(key) => Some(key),
        };
        let record = self.record(id)?;
        match record.handle.terminate(request.force) {
            Ok(()) | Err(SessionError::NotRunning { .. }) => {}
            Err(error) => return Err(session_error(&error)),
        }
        tracing::info!(session = %id, force = request.force, "termination requested");
        if let Some(key) = fresh {
            self.ops.remember(conn, key, OpKind::Terminate, Some(id), Outcome::Terminated);
        }
        Ok(())
    }

    /// `SessionSubscribe`: `conn` follows every session's events from now on.
    pub fn watch(&mut self, conn: u64) -> Vec<pb::SessionInfo> {
        self.watchers.insert(conn);
        self.list()
    }

    /// The session whose document a request names.
    pub fn port(&self, document: &[u8]) -> Result<(DocumentId, DocPort), RemoteError> {
        let document = DocumentId::from_bytes(document)?;
        let id = self
            .documents
            .get(&document)
            .ok_or_else(|| RemoteError::not_found(format!("no document {document}")))?;
        Ok((document, self.record(*id)?.port.clone()))
    }

    /// A document request of the client behind `outlet`; its reply comes from the session's
    /// worker. `Err` when it could not be handed over; the caller answers then.
    pub fn document(
        &self,
        outlet: &Arc<Outlet>,
        request_id: u64,
        document: &[u8],
        request: DocRequest,
    ) -> Result<(), RemoteError> {
        let (document, port) = self.port(document)?;
        let subscribe = matches!(request, DocRequest::Subscribe(_));
        let unsubscribe = matches!(request, DocRequest::Unsubscribe);
        port.request(outlet, request_id, request)?;
        if subscribe {
            outlet.add_document(document, port);
        } else if unsubscribe {
            outlet.remove_document(document);
        }
        Ok(())
    }

    // --- clients, events, and the end -------------------------------------------------

    /// A client is gone: it follows nothing any more and is no session's size authority
    /// (spec §6.3). Its sessions are not touched (spec §4.5).
    pub fn client_left(&mut self, outlet: &Outlet) {
        let conn = outlet.conn();
        self.watchers.remove(&conn);
        for port in outlet.take_documents() {
            port.unsubscribe_gone(conn);
        }
        for record in self.records.values() {
            record.handle.detach(ClientId(conn));
        }
    }

    /// Takes the session states the workers reported, passes them on to the watchers, and
    /// removes the oldest ended sessions beyond [`SessionSettings::max_ended`]. `send`
    /// queues a stream frame for a connection.
    pub fn apply_events(&mut self, mut send: impl FnMut(u64, pb::ServerFrame)) {
        for id in self.events.take_lost() {
            self.reattach(id);
        }
        for info in self.events.take() {
            let Some(record) = self.records.get_mut(&info.id) else { continue };
            if record.info.state != info.state {
                tracing::info!(
                    session = %info.id,
                    state = ?info.state,
                    pid = info.pid,
                    launch = ?info.launch,
                    failure = ?info.failure,
                    "session state"
                );
                if info.state.is_terminal() {
                    self.ended.push_back(info.id);
                }
            }
            record.info = info;
            let body = pb::server_frame::Body::SessionEvent(pb::SessionEvent {
                session: Some(Self::wire(record)),
            });
            let frame = pb::ServerFrame { request_id: 0, body: Some(body) };
            for conn in &self.watchers {
                send(*conn, frame.clone());
            }
        }
        while self.ended.len() > self.settings.max_ended {
            let Some(id) = self.ended.pop_front() else { break };
            if let Some(record) = self.records.remove(&id) {
                self.documents.remove(&record.info.document);
                // Ended, so the removal is allowed; its history goes with it.
                let _ = record.handle.remove();
                tracing::info!(session = %id, "ended session removed (retention)");
            }
        }
    }

    /// A session's sink panicked and was retired by the runtime (`DocSink`): a new one is
    /// attached over the same document, with a new publisher (its subscribers start again
    /// with a snapshot), so that the hub hears the session's state again.
    ///
    /// At most [`MAX_REATTACH`] times per session: a sink that keeps failing (its
    /// resynchronisation too) would otherwise disconnect every subscriber again and again.
    /// After that the document is given up (its requests are refused with `INTERNAL`), and a
    /// sink that only reports the session's state ([`StateSink`], which cannot fail) keeps
    /// the hub informed: the live count, the end, a stop without force.
    fn reattach(&mut self, id: TerminalSessionId) {
        let Some(record) = self.records.get_mut(&id) else { return };
        record.reattached += 1;
        if record.reattached > MAX_REATTACH {
            record.port.fail();
            let sink = StateSink::new(Arc::clone(&self.events));
            if record.handle.attach_sink(Box::new(sink)).is_ok() {
                tracing::error!(
                    session = %id,
                    attempts = MAX_REATTACH,
                    "the session's sink keeps failing; its document is given up, its state is still reported"
                );
            }
            return;
        }
        #[allow(unused_mut)] // set only in tests
        let mut sink = DocSink::new(id, record.port.core(), Arc::clone(&self.events));
        #[cfg(test)]
        {
            sink.fault = self.sink_fault.clone();
            sink.attach_fault = self.attach_fault.clone();
        }
        match record.handle.attach_sink(Box::new(sink)) {
            Ok(()) => {
                tracing::warn!(session = %id, "the session's sink failed; a new one was attached")
            }
            Err(error) => {
                tracing::debug!(session = %id, %error, "no new sink: the session is gone")
            }
        }
    }

    /// The daemon stops: every session that may still have a process is asked to end
    /// gracefully (spec §4.5, §6.6). [`finish`](Self::finish) forces what is left.
    pub fn terminate_all(&self) {
        for (id, record) in &self.records {
            if !record.handle.info().state.is_terminal() && record.handle.terminate(false).is_ok() {
                tracing::info!(session = %id, "ending the session: the daemon stops");
            }
        }
    }

    /// Ends the sessions when the daemon stops (spec §4.5, §6.1, §6.6). Blocks: call it after
    /// the runtime has stopped serving.
    ///
    /// Waits until every session has ended gracefully or `forced_at` has passed; then ends
    /// what is left by force and joins every session thread (`SessionRuntime::shutdown`, on a
    /// thread of its own). Where something outside a session holds its terminal, the runtime
    /// would wait the session's whole drain grace (5 s) for the end of the output; this waits
    /// only until `end_by`, which is the short wait of the shutdown path. Whatever happens,
    /// this returns by `end_by`. `true` when every session thread was joined; `false` when
    /// `end_by` came first: the processes of the sessions are ended already (forced end), and
    /// the threads that are left only wait for a terminal that something else holds; they end
    /// with the process.
    pub fn finish(runtime: Arc<SessionRuntime>, forced_at: Instant, end_by: Instant) -> bool {
        let running = || {
            runtime.sessions().iter().filter(|session| !session.info().state.is_terminal()).count()
        };
        // Short, and only during the shutdown: the runtime has no wait of its own.
        while running() > 0 && Instant::now() < forced_at {
            std::thread::sleep(Duration::from_millis(20));
        }
        let left = running();
        if left > 0 {
            tracing::warn!(sessions = left, "sessions did not end in time; ending them by force");
        }
        let (done, finished) = std::sync::mpsc::channel();
        let shutting = Arc::clone(&runtime);
        let spawned =
            std::thread::Builder::new().name("session-shutdown".to_owned()).spawn(move || {
                shutting.shutdown();
                let _ = done.send(());
            });
        if spawned.is_err() {
            // No thread to spare, and `shutdown` could outlast the budget here. Every session
            // is ended by force instead (that does not block), and what is left is waited for
            // until `end_by` only: a session's processes are gone with its forced end, and
            // its threads end with the process (on Windows the Job Objects close with it).
            tracing::warn!("no thread for the session shutdown; ending the sessions by force");
            for session in runtime.sessions() {
                let _ = session.terminate(true);
            }
            while running() > 0 && Instant::now() < end_by {
                std::thread::sleep(Duration::from_millis(20));
            }
            return false;
        }
        let left = end_by.saturating_duration_since(Instant::now());
        match finished.recv_timeout(left) {
            Ok(()) => true,
            Err(_) => {
                tracing::warn!(
                    "the session shutdown did not finish within its budget; exiting anyway"
                );
                false
            }
        }
    }
}

/// A pseudoterminal host for a machine without one: every session fails with
/// `PTY_UNAVAILABLE`.
#[derive(Debug, Clone, Copy)]
struct NoPty;

impl PtyHost for NoPty {
    fn spawn(
        &self,
        _spec: &console_pty::SpawnSpec,
    ) -> Result<console_mux::session::SpawnedPty, console_pty::PtyError> {
        Err(console_pty::PtyError::BackendUnavailable("no pseudoterminal on this machine".into()))
    }
}
