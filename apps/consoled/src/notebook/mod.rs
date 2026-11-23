//! The daemon's authority over structure and history (spec §2.2, §6.2, §6.4): the registries
//! of workspaces, views, surfaces, documents, profiles, and kernel sessions, the kernel manager's
//! state machines (spec §6.6), and the document service that turns client requests and host
//! events into document changes (spec §3.6, §4.5).
//!
//! **Sans I/O.** A [`Notebook`] changes in memory and says what must become durable and what
//! must happen afterwards as a [`Plan`]: store writes, lines for output writers, and
//! [`Effect`]s. The caller queues the plan on the store thread (`crate::storage`) with a place
//! it reserved first; the effects run once everything before them is committed. So the memory
//! is ahead of the store by at most the queued jobs, and a store failure stops the daemon
//! (`docs/protocols/host.md` "Store failure").
//!
//! **Order rules** (C-2.0 host protocol, the store's documentation):
//!
//! * a queued run is committed before its `submit_run` goes out (the `submit_run` is an effect
//!   after the commit);
//! * a run's lines are published before the delta that finishes it, and every writer of a
//!   kernel session before its acknowledged sequence number (every commit for a kernel session
//!   publishes all its writers first, then its writes, then the sequence number);
//! * host messages are acknowledged only after that commit; the output credit of their lines
//!   returns once the lines are written to their chunk files, which may be before it
//!   (ADR-114).
//!
//! The kernel manager is in [`kernels`], the client requests in [`requests`], workspaces, views,
//! layouts, surfaces, and the lifecycle rules in [`workbench`], run batches in `batches`, and
//! the first-run workspace and profiles detected on demand in [`first_run`]. What the serving
//! layer builds on is in `crate::seam`.

mod batches;
pub mod first_run;
pub mod items;
pub mod kernels;
pub mod requests;
mod retention;
pub mod serving;
pub mod workbench;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use console_domain::batch::RunBatch;
use console_domain::clipboard::ClipboardPolicy;
use console_domain::document::{Delta, Document, DocumentError};
use console_domain::ids::{
    DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelSessionInfo, Profile, TerminalSize};
use console_domain::time::Timestamp;
use console_domain::workspace::{Surface, View, Workspace, WorkspaceSettings, placements};
use console_protocol::client::pb;
use console_protocol::common::{ErrorCode, RemoteError};
use console_protocol::host::HostCommand;
use console_store::{KernelSessionRecord, Store, StoreError};
use tokio::sync::oneshot;

use crate::outlet::Outlet;
use crate::storage::{Commit, Job, Step, Write};

pub use kernels::{HostFailure, Kernel, KernelEntry};

/// The daemon's tunables of the kernel manager and the document service (spec *(tunable)*).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tunables {
    /// Each step of ending a kernel waits this long before the next (spec §6.7: 5 s).
    pub end_step: Duration,
    /// Unflushed output is published at least this often (spec §10.2: 1 s).
    pub flush_interval: Duration,
    /// Unflushed output of a kernel session is published once it reaches this many bytes of
    /// host messages (spec §10.2: 256 KB).
    pub flush_bytes: u64,
    /// The terminal size of a kernel started without a client's size (first run, spec
    /// Scenario A); the client's pane resizes it.
    pub default_size: TerminalSize,
    /// How long a closed view is archived, reopenable, before it is deleted (spec §3.10: 7 days).
    pub view_archive: Duration,
    /// The quotas of stored CROP assets (client.md "Asset quotas", `items`).
    pub asset_quotas: items::AssetQuotas,
    /// How long an upload of a CROP asset may receive no part before it is given up (`items`:
    /// 60 s).
    pub upload_idle: Duration,
}

impl Default for Tunables {
    fn default() -> Self {
        Self {
            end_step: Duration::from_secs(5),
            flush_interval: console_store::output::FLUSH_INTERVAL,
            flush_bytes: console_store::output::FLUSH_BYTES,
            default_size: TerminalSize::clamped(80, 24),
            view_archive: Duration::from_secs(7 * 24 * 60 * 60),
            asset_quotas: items::AssetQuotas::default(),
            upload_idle: items::UPLOAD_IDLE,
        }
    }
}

/// The two clocks of the daemon: wall-clock time stamps what the document records, the
/// monotonic clock times flushes and escalation steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    /// Wall-clock time.
    pub wall: Timestamp,
    /// Monotonic time.
    pub mono: tokio::time::Instant,
}

impl Now {
    /// The current time on both clocks.
    #[must_use]
    pub fn current() -> Self {
        let since =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        Self {
            wall: Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
            mono: tokio::time::Instant::now(),
        }
    }
}

/// A request to the task that serves a kernel session's host connection
/// (`crate::hosts::supervisor`).
#[derive(Debug)]
pub enum HostRequest {
    /// A command for the host.
    Command(HostCommand),
    /// The host's reliable messages through `seq` are durable: acknowledge them and return
    /// `credit` bytes of output credit (spec §10.2: acknowledge after flush).
    Durable {
        /// The last durable sequence number.
        seq: u64,
        /// Output credit to return.
        credit: u64,
    },
    /// The lines of `output` messages worth `credit` bytes are written to their chunk files and
    /// out of the daemon's memory, not yet durable: return the credit, acknowledge nothing
    /// (`docs/protocols/host.md` "Flow control", ADR-114).
    Credit {
        /// Output credit to return.
        credit: u64,
    },
    /// An input event for `run` with its place in the session's input order (spec §4.6), which
    /// the serving layer assigned (`crate::serving::InputOrder`). The host task sends it once the
    /// host's input credit allows, in order; it is lost with a broken connection (the host never
    /// got it, and the number is not reused). The ticket holds its place in the session's
    /// `crate::serving::InputGate` until then.
    Input {
        /// The run the event is meant for.
        run: console_domain::ids::RunId,
        /// Its sequence number.
        seq: u64,
        /// The event.
        event: InputEvent,
        /// Its place in the input gate; `None` for the hub's own events (the end of a paste).
        ticket: Option<crate::serving::InputTicket>,
    },
    /// A question for the kernel's completion system (host protocol 1.1 `complete`, spec §4.8).
    /// The answer goes to `reply`: the host's, or `unavailable` from a 1.0 host. Dropped with a
    /// broken connection, which the asker sees as no answer.
    Complete {
        /// The input editor's text around the cursor.
        text: console_domain::completion::CompletionRequest,
        /// Where the answer goes.
        reply: oneshot::Sender<console_protocol::host::CompletionReply>,
    },
    /// The daemon's verdict on the kernel session's OSC 52 writes changed, or a write was
    /// dropped with nobody to ask (host 1.2 `clipboard_decision`; `crate::hub` module
    /// `clipboard`). Not ordered with commands or input; dropped with a broken connection (the
    /// next one hears the verdict when it resumes).
    Clipboard(console_domain::clipboard::ClipboardVerdict),
    /// A question about a path in another environment, or the file a `file:` URI names (host
    /// protocol 1.3 `translate_path`, `resolve_link`; spec §13.4), which a WSL2 kernel's host
    /// answers through its agent. The answer goes to `reply`: the host's, UNAVAILABLE from a
    /// host below 1.3, or `None` while [`console_protocol::host::MAX_PATH_QUESTIONS`] questions
    /// are outstanding on the connection (`BUSY` for the client). Dropped with a broken
    /// connection, which the asker sees as no answer.
    Path {
        /// The question.
        question: PathQuestion,
        /// Where the answer goes.
        reply: oneshot::Sender<Option<PathResolution>>,
    },
}

/// A path or link question for a session host ([`HostRequest::Path`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathQuestion {
    /// The path `path` in environment `to` (`translate_path`).
    Translate {
        /// An absolute path.
        path: console_domain::env::EnvPath,
        /// The environment wanted.
        to: console_domain::env::ExecEnv,
    },
    /// The file the `file:` URI `uri` names (`resolve_link`).
    Resolve(String),
}

/// A session host's answer to a [`PathQuestion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathResolution {
    /// To `Translate`.
    Path(console_protocol::host::Resolution<console_domain::env::EnvPath>),
    /// To `Resolve`.
    Link(console_protocol::host::Resolution<console_protocol::client::ResolvedLink>),
}

/// Something to do once everything planned before it is durable.
#[derive(Debug)]
pub enum Effect {
    /// Send this answer to a client.
    Reply {
        /// The client's queue.
        outlet: Arc<Outlet>,
        /// The answer.
        frame: Box<pb::ServerMessage>,
    },
    /// A request for the host task of a kernel session.
    Host {
        /// The kernel session.
        kernel: KernelSessionId,
        /// The request.
        request: HostRequest,
    },
    /// Start the host task of a new kernel session: start its session host and connect.
    StartHost(KernelSessionId),
    /// Wake whoever waits for everything queued before this to be durable.
    Notify(oneshot::Sender<()>),
    /// The ordered requests (commands and input) that a plan queued on the store thread had
    /// for the hosts of these kernel sessions, one entry per request, were carried out
    /// (`crate::hub::Hub::submit`): input to them need not wait for the store's queue any more.
    HostOrderDone(Vec<KernelSessionId>),
    /// The commit before this holds these changes of workspaces, views, surfaces, profiles,
    /// settings, or the default profile, and is durable: they become workbench events (client
    /// 2.3, `crate::hub` module `workbench`).
    Workbench(Vec<console_protocol::client::WorkbenchChange>),
}

/// What an operation of the [`Notebook`] needs done: store steps in order, effects after them
/// (see the module documentation).
#[derive(Debug, Default)]
pub struct Plan {
    steps: Vec<Step>,
}

impl Plan {
    /// A plan whose effects follow everything queued on the store thread before it: a request
    /// for a host that must not overtake an earlier one still waiting for its commit (an
    /// interrupt behind the `submit_run` of its run).
    #[must_use]
    pub fn after_queued_work() -> Self {
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(|_| {})));
        plan
    }

    /// Adds `write` to the last commit of the plan, the one with the change a request made,
    /// or to a new commit at the end when the plan has none.
    pub fn write_with_last_commit(&mut self, write: Write) {
        let last = self.steps.iter_mut().rev().find_map(|step| match step {
            Step::Commit(commit) => Some(commit),
            _ => None,
        });
        match last {
            Some(commit) => commit.writes.push(write),
            None => self.write(write),
        }
    }

    /// Whether the plan holds nothing at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Whether the plan writes or reads the store (otherwise its effects need not wait for it).
    #[must_use]
    pub fn needs_store(&self) -> bool {
        self.steps.iter().any(|step| !matches!(step, Step::Effects(_)))
    }

    /// The commit that writes go into: the last step when it is a commit, else a new one.
    pub fn commit(&mut self) -> &mut Commit {
        if !matches!(self.steps.last(), Some(Step::Commit(_))) {
            self.steps.push(Step::Commit(Commit::default()));
        }
        match self.steps.last_mut() {
            Some(Step::Commit(commit)) => commit,
            // Pushed just above.
            _ => unreachable!("the last step is a commit"),
        }
    }

    /// Adds a write to the current commit.
    pub fn write(&mut self, write: Write) {
        self.commit().writes.push(write);
    }

    /// Adds a step after everything planned so far.
    pub fn step(&mut self, step: Step) {
        self.steps.push(step);
    }

    /// Adds an effect after everything planned so far.
    pub fn effect(&mut self, effect: Effect) {
        if let Some(Step::Effects(effects)) = self.steps.last_mut() {
            effects.push(effect);
        } else {
            self.steps.push(Step::Effects(vec![effect]));
        }
    }

    /// Puts the effect `effect_of` gives a commit right after that commit, before anything
    /// planned after it.
    pub fn after_commits(&mut self, mut effect_of: impl FnMut(&Commit) -> Option<Effect>) {
        let mut steps = Vec::with_capacity(self.steps.len());
        for step in std::mem::take(&mut self.steps) {
            let effect = match &step {
                Step::Commit(commit) => effect_of(commit),
                _ => None,
            };
            steps.push(step);
            if let Some(effect) = effect {
                steps.push(Step::Effects(vec![effect]));
            }
        }
        self.steps = steps;
    }

    /// Appends another plan.
    pub fn extend(&mut self, other: Plan) {
        for step in other.steps {
            match step {
                Step::Effects(effects) => {
                    for effect in effects {
                        self.effect(effect);
                    }
                }
                step => self.steps.push(step),
            }
        }
    }

    /// The effects of a plan that does not need the store, to be carried out at once.
    #[must_use]
    pub fn into_effects(self) -> Vec<Effect> {
        self.steps
            .into_iter()
            .flat_map(|step| match step {
                Step::Effects(effects) => effects,
                _ => Vec::new(),
            })
            .collect()
    }

    /// The plan as one job for the store thread.
    #[must_use]
    pub fn into_job(self) -> Job {
        Job { steps: self.steps.into_iter().filter(|s| !is_empty_commit(s)).collect() }
    }

    /// The kernel sessions whose hosts this plan sends ordered requests (commands or input),
    /// one entry per request: what input to those sessions must not overtake (spec §4.6).
    #[must_use]
    pub fn ordered_host_requests(&self) -> Vec<KernelSessionId> {
        self.steps
            .iter()
            .flat_map(|step| match step {
                Step::Effects(effects) => effects.as_slice(),
                _ => &[],
            })
            .filter_map(|effect| match effect {
                Effect::Host {
                    kernel,
                    request: HostRequest::Command(_) | HostRequest::Input { .. },
                } => Some(*kernel),
                _ => None,
            })
            .collect()
    }

    /// The steps, for tests.
    #[must_use]
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }
}

fn is_empty_commit(step: &Step) -> bool {
    matches!(step, Step::Commit(commit) if commit.is_empty())
}

/// What changed since the hub last took it ([`Notebook::take_changes`]): every document delta
/// in the order it was applied (per document, sequence numbers increase by exactly 1), every
/// new record of a kernel session, and the documents deleted with their surfaces. The serving
/// layer publishes them (`crate::seam`).
#[derive(Debug, Default)]
pub struct Changes {
    /// The document deltas, in order.
    pub deltas: Vec<Arc<Delta>>,
    /// The kernel session records, in order.
    pub kernels: Vec<KernelSessionInfo>,
    /// Documents deleted with their surfaces, after their last delta (spec §3.10).
    pub deleted_documents: Vec<DocumentId>,
    /// Kernel sessions whose records the daemon no longer holds: those of a deleted surface,
    /// after their end (client 2.3 `kernel_session_removed`).
    pub removed_kernels: Vec<KernelSessionId>,
}

impl Changes {
    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty()
            && self.kernels.is_empty()
            && self.deleted_documents.is_empty()
            && self.removed_kernels.is_empty()
    }
}

/// A run batch the daemon keeps while a run of it is queued or running (spec §3.6; client 2.3
/// "Run batches"): its rule (`console_domain::batch`), the document of its runs, and the run that
/// names it in the store (its first).
#[derive(Debug, Clone)]
pub(crate) struct Batch {
    pub(crate) document: DocumentId,
    pub(crate) rule: RunBatch,
}
/// The daemon's registries and documents (see the module documentation).
#[derive(Debug)]
pub struct Notebook {
    pub(crate) tunables: Tunables,
    pub(crate) profiles: BTreeMap<ProfileId, Profile>,
    pub(crate) workspaces: BTreeMap<WorkspaceId, Workspace>,
    pub(crate) views: BTreeMap<ViewId, View>,
    pub(crate) surfaces: BTreeMap<SurfaceId, Surface>,
    pub(crate) documents: BTreeMap<DocumentId, Document>,
    pub(crate) kernels: BTreeMap<KernelSessionId, KernelEntry>,
    /// Surfaces whose deletion waits for their kernels' end (`workbench`, spec §3.10).
    pub(crate) deleting: BTreeSet<SurfaceId>,
    /// The settings of the workspaces whose settings differ from the defaults (spec §10.6).
    pub(crate) settings: BTreeMap<WorkspaceId, WorkspaceSettings>,
    /// The clipboard setting of a workspace whose settings are the defaults: the daemon's
    /// `--clipboard` (Ask unless set; spec §12.2).
    pub(crate) clipboard_default: ClipboardPolicy,
    /// The profile that opens by default (spec §10.6).
    pub(crate) default_profile: Option<ProfileId>,
    /// The detection ID of each detected profile's shell (`host:pwsh`), by which detection on
    /// demand finds it again (`first_run`).
    pub(crate) detected: BTreeMap<ProfileId, String>,
    /// The run batches with a run queued or running, by their first run (`requests`).
    pub(crate) batches: BTreeMap<RunId, Batch>,
    /// The assets of typed output items (`items`, spec §9.5, §10.1).
    pub(crate) assets: items::AssetBook,
    /// Changes not yet taken by the hub.
    changes: Changes,
}

/// A store failure while loading (spec §10.4: the daemon reads the store at start).
pub type LoadError = StoreError;

impl Notebook {
    /// An empty notebook.
    #[must_use]
    pub fn new(tunables: Tunables) -> Self {
        Self {
            tunables,
            profiles: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            views: BTreeMap::new(),
            surfaces: BTreeMap::new(),
            documents: BTreeMap::new(),
            kernels: BTreeMap::new(),
            deleting: BTreeSet::new(),
            settings: BTreeMap::new(),
            clipboard_default: ClipboardPolicy::default(),
            default_profile: None,
            detected: BTreeMap::new(),
            batches: BTreeMap::new(),
            assets: items::AssetBook::default(),
            changes: Changes::default(),
        }
    }

    /// The settings of `workspace`: as stored, or the defaults at revision 0 (with the daemon's
    /// clipboard setting).
    #[must_use]
    pub fn settings_of(&self, workspace: WorkspaceId) -> WorkspaceSettings {
        self.settings.get(&workspace).copied().unwrap_or(WorkspaceSettings {
            clipboard: self.clipboard_default,
            ..WorkspaceSettings::defaults(workspace)
        })
    }

    /// The clipboard setting for `surface` (spec §12.2): the strictest of the settings of the
    /// workspaces whose open views show it; the daemon's own when none shows it. The daemon's
    /// Deny (`--clipboard deny`) is a floor: then every write is dropped, whatever a workspace
    /// says.
    #[must_use]
    pub fn clipboard_policy(&self, surface: SurfaceId) -> ClipboardPolicy {
        if self.clipboard_default == ClipboardPolicy::Deny {
            return ClipboardPolicy::Deny;
        }
        let placed = placements(self.views.values());
        let Some(places) = placed.get(&surface) else { return self.clipboard_default };
        let workspaces: BTreeSet<WorkspaceId> = places
            .iter()
            .filter_map(|(view, _)| self.views.get(view))
            .filter(|view| view.archived_at.is_none())
            .map(|view| view.workspace)
            .collect();
        if workspaces.is_empty() {
            return self.clipboard_default;
        }
        ClipboardPolicy::strictest(workspaces.into_iter().map(|w| self.settings_of(w).clipboard))
    }

    /// The default profile (spec §10.6), if one is set.
    #[must_use]
    pub fn default_profile(&self) -> Option<ProfileId> {
        self.default_profile
    }

    /// Everything the store holds (spec §10.4 "the new daemon reads the store"). Kernel sessions
    /// that the store records as live are returned too: the caller finds their hosts and
    /// reconnects, or records them as lost ([`Notebook::adopt_live`],
    /// [`Notebook::lost_at_start`]).
    pub fn load(
        store: &Store,
        tunables: Tunables,
    ) -> Result<(Notebook, Vec<KernelSessionRecord>), LoadError> {
        let mut notebook = Notebook::new(tunables);
        for profile in store.profiles()? {
            notebook.profiles.insert(profile.id, profile);
        }
        for workspace in store.workspaces()? {
            for view in store.views(workspace.id)? {
                notebook.views.insert(view.id, view);
            }
            notebook.workspaces.insert(workspace.id, workspace);
        }
        for surface in store.surfaces()? {
            let document = store.document(surface.document)?;
            notebook.documents.insert(document.id(), document);
            notebook.surfaces.insert(surface.id, surface);
        }
        // Deletions that wait for their kernels' end go on (`workbench`, spec §3.10).
        notebook.deleting = store.deleting_surfaces()?.into_iter().collect();
        for settings in store.workspace_settings()? {
            notebook.settings.insert(settings.workspace, settings);
        }
        notebook.default_profile = store.default_profile()?;
        notebook.detected = store.profile_detections()?.into_iter().collect();
        notebook.assets = items::AssetBook::load(
            store.assets()?,
            store.resumed_uploads(),
            store.item_sizes()?,
            tokio::time::Instant::now(),
        );
        // A batch keeps its rule across a restart (client 2.3 "Run batches"); one with no run
        // left to stop is done.
        for stored in store.run_batches()? {
            let document = stored.runs.first().and_then(|run| {
                notebook
                    .documents
                    .iter()
                    .find(|(_, doc)| doc.run(*run).is_some())
                    .map(|(id, _)| *id)
            });
            let Some(document) = document else { continue };
            match RunBatch::new(stored.runs, stored.continue_on_failure) {
                Ok(rule) => {
                    notebook.batches.insert(stored.first, Batch { document, rule });
                }
                Err(error) => tracing::warn!(%error, "a stored run batch is not kept"),
            }
        }
        let mut live = Vec::new();
        for record in store.kernel_sessions()? {
            if record.info.state.is_live() {
                // Restored for a reconnect to its host (`crate::seam::resume_at_start`), or
                // kept as recorded when that is not possible.
                let id = record.info.id;
                let restored = store.acked_seq(id).map_err(|e| e.to_string()).and_then(|acked| {
                    notebook.restore_kernel(
                        &record,
                        acked,
                        |source| store.stream_size(source).map_err(|e| e.to_string()),
                        |cell| store.output_burst(cell).map_err(|e| e.to_string()),
                    )
                });
                if let Err(error) = restored {
                    tracing::warn!(kernel_session = %id, %error, "a live kernel session cannot be restored");
                    notebook.keep_stored(record.clone());
                }
                live.push(record);
            } else {
                notebook.kernels.insert(record.info.id, KernelEntry::Stored(Box::new(record)));
            }
        }
        Ok((notebook, live))
    }

    /// The tunables.
    #[must_use]
    pub fn tunables(&self) -> &Tunables {
        &self.tunables
    }

    /// Takes the changes since the last call, in order. The hub takes them after every
    /// operation, under the same lock, so a document seen through [`Notebook::document`] is
    /// always at the sequence number of the last delta taken.
    pub fn take_changes(&mut self) -> Changes {
        std::mem::take(&mut self.changes)
    }

    /// A document, for snapshots.
    #[must_use]
    pub fn document(&self, id: DocumentId) -> Option<&Document> {
        self.documents.get(&id)
    }

    /// Every workspace, in ID order.
    pub fn workspaces(&self) -> impl Iterator<Item = &Workspace> {
        self.workspaces.values()
    }

    /// A view.
    #[must_use]
    pub fn view(&self, id: ViewId) -> Option<&View> {
        self.views.get(&id)
    }

    /// The views of a workspace in sidebar order.
    #[must_use]
    pub fn views_of(&self, workspace: WorkspaceId) -> Vec<&View> {
        let Some(workspace) = self.workspaces.get(&workspace) else { return Vec::new() };
        workspace.views.iter().filter_map(|id| self.views.get(id)).collect()
    }

    /// Every surface, in ID order.
    pub fn surfaces(&self) -> impl Iterator<Item = &Surface> {
        self.surfaces.values()
    }

    /// Every profile, in ID order.
    pub fn profiles(&self) -> impl Iterator<Item = &Profile> {
        self.profiles.values()
    }

    /// Every kernel session the daemon holds, in ID order (which is creation order).
    pub fn kernel_infos(&self) -> impl Iterator<Item = KernelSessionInfo> + '_ {
        self.kernels.values().map(KernelEntry::info)
    }

    /// The number of kernel sessions that are live (or about to start, for a restart).
    #[must_use]
    pub fn live_kernels(&self) -> usize {
        self.kernels.values().filter(|entry| entry.is_live()).count()
    }

    /// The live kernel sessions this daemon serves: started by it or reconnected, not those
    /// kept as the store records them (`Notebook::keep_stored`).
    #[must_use]
    pub fn served_kernels(&self) -> usize {
        self.kernels
            .values()
            .filter(|entry| matches!(entry, KernelEntry::Live(kernel) if kernel.session().state().is_live()))
            .count()
    }

    /// The IDs of the live kernel sessions.
    #[must_use]
    pub fn live_kernel_ids(&self) -> Vec<KernelSessionId> {
        self.kernels.iter().filter(|(_, entry)| entry.is_live()).map(|(id, _)| *id).collect()
    }

    /// The workspace whose open view shows `surface`, if one does: the workspace a command
    /// submitted there is recorded under in the history (spec §3.3).
    #[must_use]
    pub fn workspace_of(&self, surface: SurfaceId) -> Option<WorkspaceId> {
        let placed = placements(self.views.values());
        let (view, _) = placed.get(&surface)?.first()?;
        self.views.get(view).map(|view| view.workspace)
    }

    /// Applies a document operation in memory, publishes its delta, and plans its write.
    fn change_document(
        &mut self,
        plan: &mut Plan,
        document: DocumentId,
        op: impl FnOnce(&mut Document) -> Result<Delta, DocumentError>,
    ) -> Result<(), DocumentError> {
        let doc = self.documents.get_mut(&document).ok_or(DocumentError::WrongDocument)?;
        let delta = op(doc)?;
        self.changes.deltas.push(Arc::new(delta.clone()));
        plan.write(Write::Delta(delta));
        Ok(())
    }

    /// Publishes a kernel session's record to the feed.
    fn publish_kernel(&mut self, info: KernelSessionInfo) {
        self.changes.kernels.push(info);
    }
}

/// The typed error of a document operation that was refused (spec §7.3).
#[must_use]
pub fn document_error(error: &DocumentError) -> RemoteError {
    let code = match error {
        DocumentError::StaleRevision { .. } => ErrorCode::StaleRevision,
        DocumentError::CellNotFound(_)
        | DocumentError::RunNotFound(_)
        | DocumentError::ItemNotFound(_) => ErrorCode::NotFound,
        DocumentError::WrongRunStatus { .. } | DocumentError::OutputChange(_) => ErrorCode::Busy,
        DocumentError::TooManyRuns(_)
        | DocumentError::TooManyItems(_)
        | DocumentError::TooManyCells => ErrorCode::QuotaExceeded,
        DocumentError::WrongCellKind(_)
        | DocumentError::InvalidCell { .. }
        | DocumentError::InvalidRun { .. }
        | DocumentError::InvalidItem { .. } => ErrorCode::Unsupported,
        DocumentError::DuplicateCell(_)
        | DocumentError::DuplicateRun(_)
        | DocumentError::DuplicateItem(_)
        | DocumentError::ExecutionOrder(_)
        | DocumentError::FinishedRun(_)
        | DocumentError::WrongDocument
        | DocumentError::OutOfSequence { .. }
        | DocumentError::Inconsistent(_) => ErrorCode::Internal,
    };
    RemoteError::new(code, error.to_string())
}

#[cfg(test)]
mod tests;
