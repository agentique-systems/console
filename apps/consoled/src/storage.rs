//! The store thread (spec §6.4: "Work that can block (store writes, fsync) runs off the I/O
//! threads. No lock is held across an await or across I/O.").
//!
//! The store's API is synchronous; one thread of its own owns the [`Store`] and the output
//! writers, and takes [`Job`]s from a bounded queue ([`JOB_QUEUE`]), strictly in order. A job is
//! a list of [`Step`]s:
//!
//! * [`Step::Append`] hands a stream's lines to its writer, which holds them in memory;
//! * [`Step::Write`] writes the lines the writers of a kernel session hold to their chunk
//!   files, neither flushed nor recorded (ADR-114): they leave the daemon's memory, and the
//!   effect after it returns their output credit;
//! * [`Step::Commit`] is one transaction: it publishes every writer of the kernel session named
//!   in it (spec §10.2: the lines still in memory written, every chunk file flushed, before the
//!   rows), then applies the metadata writes, then keeps
//!   the disk budgets when it published output (spec §10.3: the store removes the oldest output
//!   and the thread reports it, [`Done::Pruned`]), then records the acknowledged host sequence
//!   number, all committed together;
//! * [`Step::Effects`] hands effects back to the daemon once everything before them is
//!   durable: the reply to a mutating request, a `submit_run` for a queued run, the
//!   acknowledgement of host messages, the output credit of written lines;
//! * [`Step::Read`] runs a read against the store, in order with the writes before it.
//!
//! While no job waits, the thread indexes output for search a bounded step at a time
//! (`console_store::Store::index_output`, `IndexLimits::DEFAULT`): a job that arrives meanwhile
//! waits for one step at most. Indexing pauses for [`INDEX_PAUSE`] after output is written or
//! published, so that output is never slowed by indexing it (spec §1.5 M-08), and stops for good
//! after a step fails (searches stay exact, reading what is not indexed). The index counts
//! against the total disk budget up to its share: a step that takes the store past it is
//! followed by a transaction that removes the oldest output, reported as after a commit.
//!
//! Because the queue is in order, a reply never overtakes the commit of its change, and a run
//! is committed before its `submit_run` goes out (C-2.0 host protocol). Callers reserve a place
//! in the queue ([`StoreHandle::reserve`]) before they change the daemon's state, so a full
//! queue holds the caller back instead of losing a change.
//!
//! **Failure.** A store error ends the thread: it reports [`Done::Failed`] and takes no further
//! job. The daemon then stops (`docs/protocols/host.md` "Store failure": it never keeps a host
//! waiting for acknowledgements or credit it cannot give).

use std::collections::HashMap;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use console_domain::document::Delta;
use console_domain::env::EnvPath;
use console_domain::ids::{KernelSessionId, PaneId, RunId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::Profile;
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_domain::workspace::{Pane, Surface, View, Workspace};
use console_store::{
    IndexError, IndexLimits, KernelSessionRecord, NewHistoryEntry, OutputWriter, Pruned, Store,
    StoreError, Txn,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;

use crate::notebook::Effect;

/// Jobs that may wait for the store thread *(tunable)*. A job is bounded (a request fits a
/// frame; a kernel session's output is bounded by the credit window it was granted), so the
/// queue is too.
pub const JOB_QUEUE: usize = 64;

/// A place in the store's queue, reserved before the daemon's state changes.
pub type Permit = mpsc::OwnedPermit<Job>;

/// One unit of work for the store thread: its steps run in order, and after the steps of every
/// earlier job.
#[derive(Default)]
pub struct Job {
    /// The steps.
    pub steps: Vec<Step>,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job").field("steps", &self.steps.len()).finish()
    }
}

impl Job {
    /// Whether the job has nothing to do.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// One step of a [`Job`] (see the module documentation).
pub enum Step {
    /// Lines for a stream of `kernel`, the first of which is line `first_line`. Lines the
    /// stream already holds are skipped (a host resends after a reconnect).
    Append {
        /// The kernel session whose host sent them.
        kernel: KernelSessionId,
        /// The stream.
        source: OutputSource,
        /// Index of the first line.
        first_line: u64,
        /// The lines.
        lines: Vec<LogicalLine>,
    },
    /// Write the lines every writer of this kernel session holds in memory to their chunk
    /// files, unflushed and unrecorded (`console_store::Store::write_output`); the next
    /// commit that publishes the session's writers makes them durable.
    Write {
        /// The kernel session.
        kernel: KernelSessionId,
    },
    /// One transaction.
    Commit(Commit),
    /// Effects to carry out once everything before them is durable.
    Effects(Vec<Effect>),
    /// A read, in order with the writes before it. It reports its own result.
    Read(Box<dyn FnOnce(&Store) + Send>),
}

impl std::fmt::Debug for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Step::Append { kernel, source, first_line, lines } => f
                .debug_struct("Append")
                .field("kernel", kernel)
                .field("source", source)
                .field("first_line", first_line)
                .field("lines", &lines.len())
                .finish(),
            Step::Write { kernel } => f.debug_struct("Write").field("kernel", kernel).finish(),
            Step::Commit(commit) => f.debug_tuple("Commit").field(commit).finish(),
            Step::Effects(effects) => f.debug_tuple("Effects").field(&effects.len()).finish(),
            Step::Read(_) => f.write_str("Read"),
        }
    }
}

/// One transaction (spec §6.4 "revisioned transactions", §10.2).
#[derive(Debug, Default)]
pub struct Commit {
    /// Publish every writer of this kernel session that holds lines no row records yet (in
    /// memory or written), before the writes: a run's lines are published before the delta
    /// that finishes it, and every writer of the session before its acknowledged sequence
    /// number (C-2.0 host protocol).
    pub publish: Option<KernelSessionId>,
    /// The sizes the published streams have afterwards, as the daemon counted them
    /// (`console_store::StreamSize`). A difference is a defect and fails the store.
    pub expect: Vec<(OutputSource, OutputSize)>,
    /// The metadata writes, in order.
    pub writes: Vec<Write>,
    /// The host messages of a kernel session through this sequence number are stored.
    pub acked: Option<(KernelSessionId, u64)>,
    /// Streams that take no more lines after this commit: their writers are dropped.
    pub close: Vec<OutputSource>,
}

impl Commit {
    /// Whether the commit writes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.publish.is_none() && self.writes.is_empty() && self.acked.is_none()
    }
}

/// One metadata write of a [`Commit`]: one operation of [`Txn`].
#[derive(Debug)]
pub enum Write {
    /// [`Txn::put_profile`].
    Profile(Profile),
    /// [`Txn::insert_workspace`].
    InsertWorkspace(Workspace),
    /// [`Txn::update_workspace`] at the given expected revision.
    UpdateWorkspace(Workspace, u64),
    /// [`Txn::delete_workspace`] at the given expected revision.
    DeleteWorkspace(WorkspaceId, u64),
    /// [`Txn::insert_view`].
    InsertView(View),
    /// [`Txn::update_view`] at the given expected revision.
    UpdateView(View, u64),
    /// [`Txn::delete_view`] at the given expected revision.
    DeleteView(ViewId, u64),
    /// [`Txn::insert_surface`].
    InsertSurface(Surface),
    /// [`Txn::update_surface`] at the given expected revision.
    UpdateSurface(Surface, u64),
    /// [`Txn::delete_surface`] at the given expected revision.
    DeleteSurface(SurfaceId, u64),
    /// [`Txn::mark_surface_deleting`]: the surface goes once its kernels have ended.
    SurfaceDeleting(SurfaceId),
    /// [`Txn::insert_kernel_session`].
    InsertKernel(KernelSessionRecord),
    /// [`Txn::update_kernel_session`].
    UpdateKernel(KernelSessionRecord),
    /// [`Txn::apply_delta`].
    Delta(Delta),
    /// [`Txn::set_pane_state`].
    PaneState(ViewId, Pane),
    /// [`Txn::set_pane_draft`].
    PaneDraft(PaneId, String),
    /// [`Txn::remove_output`].
    RemoveOutput(OutputSource, u64),
    /// [`Txn::add_history`].
    AddHistory(NewHistoryEntry),
    /// [`Txn::history_started`].
    HistoryStarted(RunId, Option<EnvPath>, Timestamp),
    /// [`Txn::history_finished`].
    HistoryFinished(RunId, RunStatus, Timestamp),
    /// [`Txn::remember_operation`], then [`Txn::prune_operations`] before the given time: the
    /// operation ID of a mutating request with its answer, in the transaction of its change
    /// (spec §7.5, ADR-112).
    Operation(console_store::OperationRecord, Timestamp),
    /// [`Txn::set_output_burst`]: the burst number of a new output cell (spec §4.5 rule 2).
    OutputBurst(console_domain::ids::CellId, u64),
}

/// What the store thread reports to the daemon.
#[derive(Debug)]
pub enum Done {
    /// Everything before these effects is durable: carry them out.
    Effects(Vec<Effect>),
    /// A commit removed this output to keep the disk budgets (spec §10.3); it is durable.
    /// The documents say so once the hub has a place in the store's queue for the delta
    /// (`crate::notebook::Notebook::output_pruned`); fetches meanwhile already report the
    /// store's first kept line (`crate::hub` `read_lines`).
    Pruned(Vec<Pruned>),
    /// The store failed; the thread took no further job. The text names the failure, never
    /// stored content (spec §12.2).
    Failed(String),
}

/// The daemon's side of the store thread: the queue's sending end.
#[derive(Debug, Clone)]
pub struct StoreHandle {
    jobs: mpsc::Sender<Job>,
}

/// The store thread is gone (it failed, or the daemon is stopping).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the store thread is gone")]
pub struct StoreGone;

impl StoreHandle {
    /// Reserves a place in the queue, waiting while it is full.
    pub async fn reserve(&self) -> Result<Permit, StoreGone> {
        self.jobs.clone().reserve_owned().await.map_err(|_| StoreGone)
    }

    /// Runs `read` on the store thread, after every job queued before it, and returns what it
    /// returns (the line reads and history queries of the daemon's serving layer).
    pub async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Store) -> T + Send + 'static,
    ) -> Result<T, StoreGone> {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let permit = self.reserve().await?;
        permit.send(Job {
            steps: vec![Step::Read(Box::new(move |store| {
                let _ = reply.send(read(store));
            }))],
        });
        answer.await.map_err(|_| StoreGone)
    }
}

/// Starts the store thread with `store`. Returns the handle to queue jobs, the receiver of what
/// it reports, and the thread, which ends once every handle is dropped and the queue is empty.
pub fn start(
    store: Store,
) -> std::io::Result<(StoreHandle, mpsc::UnboundedReceiver<Done>, JoinHandle<()>)> {
    let (jobs, queue) = mpsc::channel(JOB_QUEUE);
    let (done, reports) = mpsc::unbounded_channel();
    let thread = std::thread::Builder::new()
        .name("store".to_owned())
        .spawn(move || run(store, queue, &done))?;
    Ok((StoreHandle { jobs }, reports, thread))
}

/// The writers of open streams, with the kernel session each belongs to.
type Writers = HashMap<OutputSource, (KernelSessionId, OutputWriter)>;

/// How long indexing for search waits after output was last written or published *(tunable)*:
/// while a session prints, the store thread is its output's (spec §1.5 M-08).
pub const INDEX_PAUSE: Duration = Duration::from_millis(250);

/// When the store thread indexes output for search (`console_store::Store::index_output`).
#[derive(Debug)]
struct Indexing {
    /// Output may wait to be indexed: at the start (an older store) and after every job.
    waiting: bool,
    /// A step failed: indexing stops for the rest of the process. Searches stay exact, reading
    /// what is not indexed (lead decision: an index error never stops the daemon).
    stopped: bool,
    /// When output was last written or published.
    last_output: Option<Instant>,
}

/// What the thread does while no job waits.
enum Idle {
    /// Take a step of indexing.
    Index,
    /// Wait for a job, at most this long.
    Wait(Duration),
    /// Wait for a job.
    Sleep,
}

impl Indexing {
    fn idle(&self, now: Instant) -> Idle {
        if !self.waiting || self.stopped {
            return Idle::Sleep;
        }
        match self.last_output.map(|at| now.saturating_duration_since(at)) {
            Some(since) if since < INDEX_PAUSE => Idle::Wait(INDEX_PAUSE - since),
            _ => Idle::Index,
        }
    }
}

/// What waiting for a job came to.
enum Waited {
    Job(Job),
    TimedOut,
    Closed,
}

/// Waits for the next job, at most `limit` when one is given and the thread has a timer.
fn wait(
    queue: &mut mpsc::Receiver<Job>,
    timer: Option<&tokio::runtime::Runtime>,
    limit: Option<Duration>,
) -> Waited {
    let received = match (timer, limit) {
        (Some(timer), Some(limit)) => {
            // The timeout is made inside the runtime: its timer needs the runtime's time driver
            // when it is created, not only when it is polled.
            match timer.block_on(async { tokio::time::timeout(limit, queue.recv()).await }) {
                Ok(job) => job,
                Err(_) => return Waited::TimedOut,
            }
        }
        (Some(timer), None) => timer.block_on(queue.recv()),
        (None, _) => queue.blocking_recv(),
    };
    received.map_or(Waited::Closed, Waited::Job)
}

fn run(mut store: Store, mut queue: mpsc::Receiver<Job>, done: &mpsc::UnboundedSender<Done>) {
    let failed = |error: StoreError| {
        tracing::error!(%error, "the store failed; the daemon stops");
        let _ = done.send(Done::Failed(error.to_string()));
    };
    // The timer for the pause of indexing after output. Without one (it cannot be built), the
    // thread indexes only right after the jobs that come once the pause is over.
    let timer = tokio::runtime::Builder::new_current_thread().enable_time().build();
    if let Err(error) = &timer {
        tracing::warn!(%error, "the store thread has no timer; it indexes output only between jobs");
    }
    let timer = timer.ok();
    let mut writers = Writers::new();
    let mut indexing = Indexing { waiting: true, stopped: false, last_output: None };
    loop {
        let job = match queue.try_recv() {
            Ok(job) => job,
            Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => {
                let limit = match indexing.idle(Instant::now()) {
                    Idle::Index => {
                        match store.index_output(IndexLimits::DEFAULT) {
                            Ok(more) => {
                                indexing.waiting = more;
                                if let Err(error) = make_room_for_index(&mut store, done) {
                                    return failed(error);
                                }
                            }
                            Err(IndexError::Step(error)) => {
                                tracing::warn!(
                                    %error,
                                    "indexing output for search failed; it stops until the daemon starts again, and searches read the output that is not indexed"
                                );
                                indexing.stopped = true;
                            }
                            Err(IndexError::Durability(error)) => return failed(error),
                        }
                        continue;
                    }
                    Idle::Wait(limit) if timer.is_some() => Some(limit),
                    Idle::Wait(_) | Idle::Sleep => None,
                };
                match wait(&mut queue, timer.as_ref(), limit) {
                    Waited::Job(job) => job,
                    Waited::TimedOut => continue,
                    Waited::Closed => return,
                }
            }
        };
        let output = job.steps.iter().any(|step| {
            matches!(step, Step::Write { .. } | Step::Commit(Commit { publish: Some(_), .. }))
        });
        for step in job.steps {
            if let Err(error) = execute(&mut store, &mut writers, step, done) {
                return failed(error);
            }
        }
        if output {
            indexing.last_output = Some(Instant::now());
        }
        indexing.waiting = true;
    }
}

fn execute(
    store: &mut Store,
    writers: &mut Writers,
    step: Step,
    done: &mpsc::UnboundedSender<Done>,
) -> Result<(), StoreError> {
    match step {
        Step::Append { kernel, source, first_line, lines } => {
            let writer = match writers.entry(source) {
                std::collections::hash_map::Entry::Occupied(entry) => &mut entry.into_mut().1,
                std::collections::hash_map::Entry::Vacant(entry) => {
                    &mut entry.insert((kernel, store.output_writer(source)?)).1
                }
            };
            writer.append(first_line, &lines)?;
        }
        Step::Write { kernel } => {
            for (owner, writer) in writers.values_mut() {
                if *owner == kernel {
                    store.write_output(writer)?;
                }
            }
        }
        Step::Commit(commit) => {
            let pruned = commit_one(store, writers, commit)?;
            if !pruned.is_empty() {
                // The daemon may be gone already at shutdown; the removal is durable anyway.
                let _ = done.send(Done::Pruned(pruned));
            }
        }
        Step::Effects(effects) => {
            // The daemon may be gone already at shutdown; nothing waits then.
            let _ = done.send(Done::Effects(effects));
        }
        Step::Read(read) => read(store),
    }
    Ok(())
}

/// After a step of indexing: the index counts against the total budget (up to its share), so
/// a step can take the store past it; the oldest output is then removed in a transaction of
/// its own, durable as after a publish, and the daemon is told as after a commit.
fn make_room_for_index(
    store: &mut Store,
    done: &mpsc::UnboundedSender<Done>,
) -> Result<(), StoreError> {
    if !store.over_total_budget()? {
        return Ok(());
    }
    let mut txn = store.begin()?;
    let pruned = txn.enforce_budgets()?;
    txn.commit()?;
    if !pruned.is_empty() {
        // The daemon may be gone already at shutdown; the removal is durable anyway.
        let _ = done.send(Done::Pruned(pruned));
    }
    Ok(())
}

/// Runs one commit; returns the output it removed to keep the disk budgets.
fn commit_one(
    store: &mut Store,
    writers: &mut Writers,
    commit: Commit,
) -> Result<Vec<Pruned>, StoreError> {
    let Commit { publish, expect, writes, acked, close } = commit;
    let mut txn = store.begin()?;
    if let Some(kernel) = publish {
        for (source, (owner, writer)) in writers.iter_mut() {
            if *owner != kernel || !writer.unpublished() {
                continue;
            }
            let size = txn.publish(writer)?;
            if let Some((_, counted)) = expect.iter().find(|(expected, _)| expected == source) {
                let same = size.lines == counted.lines
                    && size.bytes == counted.bytes
                    && size.longest_line_cells == counted.longest_line_cells;
                if !same {
                    return Err(StoreError::Invalid {
                        what: "output size",
                        reason: format!(
                            "{source:?}: published {size:?}, the daemon counted {counted:?}"
                        ),
                    });
                }
            }
        }
    }
    for write in writes {
        apply(&mut txn, write)?;
    }
    // Only output that grew can take a budget past its limit.
    let pruned = if publish.is_some() { txn.enforce_budgets()? } else { Vec::new() };
    if let Some((kernel, seq)) = acked {
        refuse_missing_kernel(kernel, txn.set_acked_seq(kernel, seq))?;
    }
    txn.commit()?;
    for source in close {
        writers.remove(&source);
    }
    Ok(pruned)
}

/// A write for a kernel session the store does not hold (one the daemon has not stored yet, or
/// dropped) is a defect of the daemon, not of the store: that one write is refused, logged, and
/// left out of the transaction (each operation of a `Txn` is atomic), and everything else goes on.
/// It never stops the daemon.
fn refuse_missing_kernel(
    kernel: KernelSessionId,
    written: Result<(), StoreError>,
) -> Result<(), StoreError> {
    match written {
        Err(StoreError::NotFound { what: "kernel session", .. }) => {
            tracing::error!(kernel_session = %kernel, "a write for a kernel session the store does not hold was refused");
            Ok(())
        }
        other => other,
    }
}

fn apply(txn: &mut Txn<'_>, write: Write) -> Result<(), StoreError> {
    match write {
        Write::Profile(profile) => txn.put_profile(&profile),
        Write::InsertWorkspace(workspace) => txn.insert_workspace(&workspace),
        Write::UpdateWorkspace(workspace, expected) => txn.update_workspace(&workspace, expected),
        Write::DeleteWorkspace(workspace, expected) => txn.delete_workspace(workspace, expected),
        Write::InsertView(view) => txn.insert_view(&view),
        Write::UpdateView(view, expected) => txn.update_view(&view, expected),
        Write::DeleteView(view, expected) => txn.delete_view(view, expected),
        Write::InsertSurface(surface) => txn.insert_surface(&surface),
        Write::UpdateSurface(surface, expected) => txn.update_surface(&surface, expected),
        Write::DeleteSurface(surface, expected) => txn.delete_surface(surface, expected),
        Write::SurfaceDeleting(surface) => txn.mark_surface_deleting(surface),
        Write::InsertKernel(record) => txn.insert_kernel_session(&record),
        Write::UpdateKernel(record) => {
            refuse_missing_kernel(record.info.id, txn.update_kernel_session(&record))
        }
        Write::Delta(delta) => txn.apply_delta(&delta),
        Write::PaneState(view, pane) => txn.set_pane_state(view, &pane),
        Write::PaneDraft(pane, draft) => txn.set_pane_draft(pane, &draft),
        Write::RemoveOutput(source, first_line) => txn.remove_output(source, first_line).map(drop),
        Write::AddHistory(entry) => txn.add_history(&entry),
        Write::HistoryStarted(run, cwd, at) => txn.history_started(run, cwd.as_ref(), at),
        Write::HistoryFinished(run, status, at) => txn.history_finished(run, status, at),
        Write::OutputBurst(cell, burst) => txn.set_output_burst(cell, burst),
        Write::Operation(record, forget_before) => {
            txn.remember_operation(&record)?;
            txn.prune_operations(forget_before).map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::document::Document;
    use console_domain::env::ExecEnv;
    use console_domain::ids::{CellId, DocumentId, ProfileId, SurfaceId};
    use console_domain::kernel::{
        KernelEvent, KernelLevel, KernelSession, LaunchSpec, TerminalSize,
    };
    use console_domain::output::StyledText;
    use console_domain::run::RunOrigin;
    use console_domain::workspace::Surface;
    use console_store::StreamSize;
    use tokio::sync::oneshot;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        handle: StoreHandle,
        reports: mpsc::UnboundedReceiver<Done>,
        thread: JoinHandle<()>,
        kernel: KernelSessionId,
        run: RunId,
    }

    fn line(text: &str) -> LogicalLine {
        LogicalLine::segment(
            StyledText::plain(text).expect("plain text"),
            text.chars().count() as u32,
            false,
        )
    }

    /// A store with a surface whose kernel session runs one run, behind its thread.
    fn fixture() -> Fixture {
        fixture_with(console_store::Budgets::default())
    }

    /// [`fixture`] with these disk budgets.
    fn fixture_with(budgets: console_store::Budgets) -> Fixture {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
        store.set_budgets(budgets);
        let launch = LaunchSpec {
            env: ExecEnv::Host,
            program: "kernel".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        };
        let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
        let mut surface =
            Surface::new(SurfaceId::new(), "Shell".into(), DocumentId::new(), profile.id).unwrap();
        let mut session = KernelSession::new(
            KernelSessionId::new(),
            surface.id,
            profile.launch.clone(),
            TerminalSize::new(80, 24).unwrap(),
        )
        .unwrap();
        session.apply(KernelEvent::Hello(KernelLevel::Full)).unwrap();
        let record = |session: &KernelSession| KernelSessionRecord {
            info: session.info(),
            runs_started: session.runs_started(),
            started_at: Timestamp(1),
            ended_at: None,
        };
        let mut document = Document::new(surface.document, surface.id);
        let (cell, run) = (CellId::new(), RunId::new());
        let queued = document
            .append_command(cell, run, session.id(), "echo".into(), RunOrigin::User)
            .unwrap();
        session.submit(run).unwrap();
        session.dispatch();
        let number = session.run_started(run).unwrap();
        let started = document.start_run(run, number, Timestamp(2), None, true, 0).unwrap();
        let mut txn = store.begin().unwrap();
        txn.put_profile(&profile).unwrap();
        txn.insert_surface(&surface).unwrap();
        txn.insert_kernel_session(&record(&session)).unwrap();
        let expected = surface.revision;
        surface.kernel = Some(session.id());
        surface.revision += 1;
        txn.update_surface(&surface, expected).unwrap();
        txn.apply_delta(&queued).unwrap();
        txn.apply_delta(&started).unwrap();
        txn.update_kernel_session(&record(&session)).unwrap();
        txn.commit().unwrap();
        let (handle, reports, thread) = start(store).expect("the store thread starts");
        Fixture { _dir: dir, handle, reports, thread, kernel: session.id(), run }
    }

    /// Lines handed to a writer are published by the next commit of their kernel session,
    /// before its writes and with its acknowledged sequence number; effects follow the commit,
    /// and a read queued after it sees the lines.
    #[tokio::test]
    async fn a_commit_publishes_the_lines_before_and_effects_follow_it() {
        let mut fx = fixture();
        let (kernel, source) = (fx.kernel, OutputSource::Run(fx.run));
        let lines = vec![line("one"), line("three")];
        let mut counted = StreamSize::default();
        counted.append(0, &lines).unwrap();
        let (done, durable) = oneshot::channel();
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                Step::Append { kernel, source, first_line: 0, lines },
                Step::Commit(Commit {
                    publish: Some(kernel),
                    expect: vec![(source, counted.size())],
                    acked: Some((kernel, 7)),
                    ..Commit::default()
                }),
                Step::Effects(vec![Effect::Notify(done)]),
            ],
        });
        match fx.reports.recv().await {
            Some(Done::Effects(effects)) => {
                for effect in effects {
                    if let Effect::Notify(done) = effect {
                        done.send(()).unwrap();
                    }
                }
            }
            other => panic!("expected the effects, got {other:?}"),
        }
        durable.await.unwrap();
        let (lines, acked) = fx
            .handle
            .read(move |store| {
                let lines = store.read_lines(source, 0..10).unwrap();
                (
                    lines.lines.iter().map(|l| l.text.text().to_owned()).collect::<Vec<_>>(),
                    store.acked_seq(kernel).unwrap(),
                )
            })
            .await
            .unwrap();
        assert_eq!(lines, ["one", "three"]);
        assert_eq!(acked, 7);
        drop(fx.handle);
        fx.thread.join().unwrap();
    }

    /// Waits for the next effects the store thread reports and wakes whoever waits for them.
    async fn carry_out_next_effects(reports: &mut mpsc::UnboundedReceiver<Done>) {
        match reports.recv().await {
            Some(Done::Effects(effects)) => {
                for effect in effects {
                    if let Effect::Notify(done) = effect {
                        done.send(()).unwrap();
                    }
                }
            }
            other => panic!("expected effects, got {other:?}"),
        }
    }

    /// ADR-114: a write takes the lines out of memory into their chunk file, and the effects
    /// after it (the output credit) come back at once, but nothing is durable, readable, or
    /// acknowledged until the next commit that publishes the session's writers records them.
    #[tokio::test]
    async fn a_write_takes_lines_out_of_memory_and_only_the_next_commit_records_them() {
        let mut fx = fixture();
        let (kernel, source) = (fx.kernel, OutputSource::Run(fx.run));
        let lines = vec![line("one"), line("two")];
        let mut counted = StreamSize::default();
        counted.append(0, &lines).unwrap();
        let (written, credit) = oneshot::channel();
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                Step::Append { kernel, source, first_line: 0, lines },
                Step::Write { kernel },
                Step::Effects(vec![Effect::Notify(written)]),
            ],
        });
        carry_out_next_effects(&mut fx.reports).await;
        credit.await.unwrap();
        let (size, acked) = fx
            .handle
            .read(move |store| {
                (store.output_size(source).unwrap(), store.acked_seq(kernel).unwrap())
            })
            .await
            .unwrap();
        assert_eq!((size.lines, acked), (0, 0), "written is neither durable nor acknowledged");

        let (done, durable) = oneshot::channel();
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                Step::Commit(Commit {
                    publish: Some(kernel),
                    expect: vec![(source, counted.size())],
                    acked: Some((kernel, 3)),
                    ..Commit::default()
                }),
                Step::Effects(vec![Effect::Notify(done)]),
            ],
        });
        carry_out_next_effects(&mut fx.reports).await;
        durable.await.unwrap();
        let (lines, acked) = fx
            .handle
            .read(move |store| {
                let lines = store.read_lines(source, 0..10).unwrap();
                (
                    lines.lines.iter().map(|l| l.text.text().to_owned()).collect::<Vec<_>>(),
                    store.acked_seq(kernel).unwrap(),
                )
            })
            .await
            .unwrap();
        assert_eq!(lines, ["one", "two"]);
        assert_eq!(acked, 3);
        drop(fx.handle);
        fx.thread.join().unwrap();
    }

    /// A record or an acknowledgement for a kernel session the store does not hold (one not
    /// stored yet, or dropped) is refused on its own: the rest of the commit is durable, its
    /// effects follow, and the thread takes the next job. It never stops the daemon.
    #[tokio::test]
    async fn a_write_for_a_kernel_session_the_store_does_not_hold_is_refused_alone() {
        let mut fx = fixture();
        let stranger = KernelSession::new(
            KernelSessionId::new(),
            SurfaceId::new(),
            LaunchSpec {
                env: ExecEnv::Host,
                program: "kernel".into(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Full,
            },
            TerminalSize::new(80, 24).unwrap(),
        )
        .unwrap();
        let record = KernelSessionRecord {
            info: stranger.info(),
            runs_started: 0,
            started_at: Timestamp(1),
            ended_at: None,
        };
        let kernel = fx.kernel;
        let (done, durable) = oneshot::channel();
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                Step::Commit(Commit {
                    writes: vec![Write::UpdateKernel(record)],
                    acked: Some((kernel, 5)),
                    ..Commit::default()
                }),
                Step::Commit(Commit { acked: Some((stranger.id(), 9)), ..Commit::default() }),
                Step::Effects(vec![Effect::Notify(done)]),
            ],
        });
        carry_out_next_effects(&mut fx.reports).await;
        durable.await.unwrap();
        let acked = fx.handle.read(move |store| store.acked_seq(kernel).unwrap()).await.unwrap();
        assert_eq!(acked, 5, "the rest of the commit is durable");
        drop(fx.handle);
        fx.thread.join().unwrap();
    }

    /// A published size that differs from the daemon's count is a defect: the store thread
    /// reports a failure and takes no further job.
    #[tokio::test]
    async fn a_size_the_daemon_counted_wrong_fails_the_store() {
        let mut fx = fixture();
        let (kernel, source) = (fx.kernel, OutputSource::Run(fx.run));
        let wrong = OutputSize { lines: 5, ..OutputSize::default() };
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                Step::Append { kernel, source, first_line: 0, lines: vec![line("x")] },
                Step::Commit(Commit {
                    publish: Some(kernel),
                    expect: vec![(source, wrong)],
                    ..Commit::default()
                }),
            ],
        });
        assert!(matches!(fx.reports.recv().await, Some(Done::Failed(_))));
        assert!(fx.reports.recv().await.is_none(), "the thread ended");
        assert!(fx.handle.reserve().await.is_err());
        fx.thread.join().unwrap();
    }

    /// Spec §10.3: a commit that takes a surface past its budget removes the oldest output in
    /// the same transaction, and the thread reports the removal once it is committed, before
    /// the effects queued after that commit (the documents learn it later, through a plan of
    /// their own).
    #[tokio::test]
    async fn a_commit_past_the_budget_removes_the_oldest_output_and_says_so() {
        let budget = 16 * 1024;
        let mut fx = fixture_with(console_store::Budgets { surface: budget, total: u64::MAX });
        let (kernel, source) = (fx.kernel, OutputSource::Run(fx.run));
        let mut counted = StreamSize::default();
        let mut pruned_to = 0;
        for round in 0..8u64 {
            let first_line = counted.next_line();
            let lines: Vec<LogicalLine> = (0..100)
                .map(|i| line(&format!("round {round} line {i} {}", "x".repeat(40))))
                .collect();
            counted.append(first_line, &lines).unwrap();
            let (done, durable) = oneshot::channel();
            let permit = fx.handle.reserve().await.unwrap();
            permit.send(Job {
                steps: vec![
                    Step::Append { kernel, source, first_line, lines },
                    Step::Commit(Commit {
                        publish: Some(kernel),
                        expect: vec![(source, counted.size())],
                        ..Commit::default()
                    }),
                    Step::Effects(vec![Effect::Notify(done)]),
                ],
            });
            loop {
                match fx.reports.recv().await {
                    Some(Done::Pruned(pruned)) => {
                        assert_eq!(pruned.len(), 1);
                        assert_eq!(pruned[0].source, source);
                        assert!(pruned[0].first_line > pruned_to);
                        pruned_to = pruned[0].first_line;
                    }
                    Some(Done::Effects(effects)) => {
                        for effect in effects {
                            if let Effect::Notify(done) = effect {
                                done.send(()).unwrap();
                            }
                        }
                        break;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            durable.await.unwrap();
        }
        assert!(pruned_to > 0, "the running run lost its oldest lines");
        let (size, held) = fx
            .handle
            .read(move |store| {
                (store.output_size(source).unwrap(), store.output_disk_bytes(None).unwrap())
            })
            .await
            .unwrap();
        assert_eq!((size.first_line, size.lines), (pruned_to, counted.next_line()));
        assert!(held <= budget, "{held} bytes held");
        drop(fx.handle);
        fx.thread.join().unwrap();
    }

    /// M2-05 round 2, decision 2: the search index counts with the chunk files against the
    /// total budget, up to its share. Output that fits the budget alone takes the store past it
    /// once the idle thread indexes it: the oldest output is then removed in a transaction of
    /// its own, and the thread says so as after a commit.
    #[tokio::test]
    async fn indexing_past_the_total_budget_removes_the_oldest_output_and_says_so() {
        // 200 lines of 1,000 hexadecimal digits: about 200 KB of chunk files, within the
        // budget; every piece of 64 KiB holds all 4,096 trigrams of hexadecimal digits, which
        // the index counts at more than its share of 45,000 bytes.
        let total = 225_000;
        let mut fx = fixture_with(console_store::Budgets { surface: u64::MAX, total });
        let (kernel, source) = (fx.kernel, OutputSource::Run(fx.run));
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut digit = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from_digit((state % 16) as u32, 16).expect("a hexadecimal digit")
        };
        let lines: Vec<LogicalLine> =
            (0..200).map(|_| line(&(0..1_000).map(|_| digit()).collect::<String>())).collect();
        let mut counted = StreamSize::default();
        counted.append(0, &lines).unwrap();
        let (done, durable) = oneshot::channel();
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                Step::Append { kernel, source, first_line: 0, lines },
                Step::Commit(Commit {
                    publish: Some(kernel),
                    expect: vec![(source, counted.size())],
                    ..Commit::default()
                }),
                Step::Effects(vec![Effect::Notify(done)]),
            ],
        });
        // The commit removes nothing: the chunk files alone are within the budget.
        carry_out_next_effects(&mut fx.reports).await;
        durable.await.unwrap();
        let report = tokio::time::timeout(Duration::from_secs(30), fx.reports.recv())
            .await
            .expect("the idle thread indexes the output and removes the oldest");
        match report {
            Some(Done::Pruned(pruned)) => {
                assert_eq!(pruned.len(), 1);
                assert_eq!(pruned[0].source, source);
                assert!(pruned[0].first_line > 0, "{pruned:?}");
            }
            other => panic!("expected a removal, got {other:?}"),
        }
        let over = fx.handle.read(|store| store.over_total_budget().unwrap()).await.unwrap();
        assert!(!over, "within the budget again");
        drop(fx.handle);
        fx.thread.join().unwrap();
    }
}
