//! The store thread (spec §6.4: "Work that can block (store writes, fsync) runs off the I/O
//! threads. No lock is held across an await or across I/O.").
//!
//! The store's API is synchronous; one thread of its own owns the [`Store`] and the output
//! writers, and takes [`Job`]s from a bounded queue ([`JOB_QUEUE`]), in order. A job is a list
//! of [`Step`]s:
//!
//! * [`Step::Append`] hands a stream's lines to its writer, which holds them in memory;
//! * [`Step::Write`] writes the lines the writers of a kernel session hold to their chunk
//!   files, neither flushed nor recorded (ADR-114): they leave the daemon's memory, and the
//!   effect after it returns their output credit;
//! * [`Step::Commit`] is one transaction: it publishes every writer of the kernel session named
//!   in it (spec §10.2: the lines still in memory written, every chunk file durable, before the
//!   rows), then applies the metadata writes, then keeps the disk budgets when it published
//!   output (spec §10.3: the store removes the oldest output and the thread reports it,
//!   [`Done::Pruned`]), then records the acknowledged host sequence number, all committed
//!   together;
//! * [`Step::Effects`] hands effects back to the daemon once everything before them is
//!   durable: the reply to a mutating request, a `submit_run` for a queued run, the
//!   acknowledgement of host messages, the output credit of written lines;
//! * [`Step::Read`] runs a read against the store, in order with the writes before it.
//!
//! **Chunk files are flushed on a thread of their own** (ADR-114). A commit that publishes
//! output prepares its publications on the store thread (`console_store::Store::prepare_publish`:
//! lines written, new chunks published), hands the flush of the frames appended in place to
//! the flush thread, and writes its rows and commits once they are durable. Meanwhile the store
//! thread goes on with the steps after the commit that need only the writers' memory and their
//! chunk files' handles, where no step they would overtake depends on them
//! (`StoreThread::runs_now`): [`Step::Write`], [`Step::Append`] to a writer it has, and effects
//! that only return output credit, which means *written*, not *durable*
//! (`docs/protocols/host.md` "Flow control"). Every other step waits for the commit, in order.
//! So a kernel session's writes, and with them its credit, do not wait for a chunk file's
//! flush, and a publication records only what was written when it was prepared: nothing is
//! acknowledged before it is durable, and the acknowledged sequence number commits with the
//! lines it covers.
//!
//! While no job waits, the thread does its upkeep a bounded step at a time: a checkpoint of the
//! write-ahead log once it holds enough frames (`console_store::Store::checkpoint_if_due`), a
//! merge of the search index's segments, or indexing output for search
//! (`console_store::Store::index_output`, `IndexLimits::DEFAULT`): a job that arrives meanwhile
//! waits for one step at most. Upkeep pauses for [`INDEX_PAUSE`] after output is written or
//! published, so that output is never slowed by it (spec §1.5 M-08): while a session prints,
//! SQLite checkpoints the log inside the commit that takes it to 256 frames, which costs the
//! output less than many small checkpoints, each of which flushes the database file, and bounds
//! the first checkpoint after the output stops. A checkpoint also waits until no job came for
//! [`CHECKPOINT_PAUSE`]: it flushes the database file, and the commit after it starts the log
//! again, so one that runs while a person or a script submits command after command delays the
//! next submit's commit (spec §1.5 M-05) by both; steps of indexing flush nothing. Indexing stops for good after a step fails
//! (searches stay exact, reading what is not indexed); a checkpoint that fails is tried again
//! after the next job. The index counts against the total disk budget up to its share: a step
//! that takes the store past it is followed by a transaction that removes the oldest output,
//! reported as after a commit.
//!
//! Because the queue is in order, a reply never overtakes the commit of its change, and a run
//! is committed before its `submit_run` goes out (C-2.0 host protocol). Callers reserve a place
//! in the queue ([`StoreHandle::reserve`]) before they change the daemon's state, so a full
//! queue holds the caller back instead of losing a change.
//!
//! **Failure.** A store error ends the thread: it reports [`Done::Failed`] and takes no further
//! job. The daemon then stops (`docs/protocols/host.md` "Store failure": it never keeps a host
//! waiting for acknowledgements or credit it cannot give).

use std::collections::{HashMap, VecDeque};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use console_domain::document::Delta;
use console_domain::env::EnvPath;
use console_domain::ids::{
    AssetId, ItemId, KernelSessionId, PaneId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::Profile;
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_domain::workspace::{Pane, Surface, View, Workspace};
use console_store::output::{DurablePublication, Publication};
use console_store::{
    AssetUpload, IndexError, IndexLimits, KernelSessionRecord, NewHistoryEntry, OutputWriter,
    PendingAsset, Pruned, Store, StoreError, StoredAsset, Txn,
};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, oneshot};

use crate::notebook::{Effect, HostRequest};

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
    /// A part of a CROP asset (host 1.3), written to the asset's upload
    /// (`console_store::Store::append_asset`); the first part starts the upload, unless one goes
    /// on from a restart. A part that does not continue its upload, or that fails to be written,
    /// gives the upload up: the asset is then never recorded, and an item that names it is
    /// served without it. What was written is flushed and recorded in the next commit that
    /// acknowledges the kernel session's messages (`Txn::record_upload`), so that the upload goes
    /// on from there after a restart.
    AssetPart {
        /// The asset.
        asset: AssetId,
        /// Where the part starts.
        offset: u64,
        /// The bytes.
        data: Vec<u8>,
        /// For the first part: the asset, whose upload it starts.
        start: Option<PendingAsset>,
    },
    /// Gives up the upload of an asset (unfinished when an item named it, its session ended, it
    /// stopped arriving, or a part did not continue it): its file now, its record with the next
    /// commit.
    AssetDrop(AssetId),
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
            Step::AssetPart { asset, offset, data, .. } => f
                .debug_struct("AssetPart")
                .field("asset", asset)
                .field("offset", offset)
                .field("len", &data.len())
                .finish(),
            Step::AssetDrop(asset) => f.debug_tuple("AssetDrop").field(asset).finish(),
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
    /// [`Txn::clear_output`]: the user's clear (spec §3.10), with its reason.
    ClearOutput(OutputSource, u64),
    /// [`Txn::insert_surface_with`]: a surface with its document at sequence 0 (spec §3.7).
    InsertSurfaceWith(Surface, Box<console_domain::document::Document>),
    /// [`Txn::insert_batch`]: a run batch, after the deltas that queue its runs (spec §3.6).
    InsertBatch(Vec<RunId>, bool),
    /// [`Txn::delete_batch`]: the batch named by its first run is done.
    DeleteBatch(RunId),
    /// [`Txn::put_workspace_settings`] (spec §10.6).
    WorkspaceSettings(console_domain::workspace::WorkspaceSettings),
    /// [`Txn::set_default_profile`] (spec §10.6).
    DefaultProfile(Option<console_domain::ids::ProfileId>),
    /// [`Txn::set_profile_detected`]: the detection ID of a profile's shell (spec §10.6).
    ProfileDetected(console_domain::ids::ProfileId, String),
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
    /// [`Txn::insert_asset`]: the complete upload of this asset ([`Step::AssetPart`]) recorded.
    /// Skipped, and logged, when the upload was given up.
    InsertAsset(StoredAsset),
    /// [`Txn::delete_asset`]: an asset no item names, or one over a quota.
    DeleteAsset(AssetId),
    /// [`Txn::set_item_content`]: a typed output item's payload and whole fallback text, after
    /// the delta that adds it.
    ItemContent {
        /// The item.
        item: ItemId,
        /// Its payload, as the daemon validated it.
        payload: String,
        /// Its whole fallback text.
        fallback_text: String,
    },
}

/// What the store thread reports to the daemon.
#[derive(Debug)]
pub enum Done {
    /// Everything before these effects is durable: carry them out. Effects that only return
    /// output credit say only that the lines before them are written (module documentation).
    Effects(Vec<Effect>),
    /// A commit removed this output to keep the disk budgets (spec §10.3); it is durable.
    /// The documents say so once the hub has a place in the store's queue for the delta
    /// (`crate::notebook::Notebook::output_pruned`); fetches meanwhile already report the
    /// store's first kept line (`crate::hub` `read_lines`).
    Pruned(Vec<Pruned>),
    /// The store gave up these CROP assets (a part or a flush failed, or the asset could not be
    /// recorded): they are not in the store and `fetch_asset` cannot find them. The daemon's
    /// book ends their uploads and turns the items that name them into error items
    /// (`crate::notebook::Notebook::assets_lost`).
    AssetsLost(Vec<AssetId>),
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

/// Starts the store thread with `store`, and its flush thread. Returns the handle to queue
/// jobs, the receiver of what it reports, and the store thread, which ends once every handle is
/// dropped and the queue is empty, after the flush thread.
pub fn start(
    store: Store,
) -> std::io::Result<(StoreHandle, mpsc::UnboundedReceiver<Done>, JoinHandle<()>)> {
    let (jobs, queue) = mpsc::channel(JOB_QUEUE);
    let (done, reports) = mpsc::unbounded_channel();
    let (flushes, flush_jobs) = std::sync::mpsc::channel();
    let flusher = std::thread::Builder::new().name("store-flush".to_owned()).spawn(move || {
        flush_thread(&flush_jobs);
    })?;
    let thread = std::thread::Builder::new().name("store".to_owned()).spawn(move || {
        run(store, queue, &done, flushes);
        // The flush thread ends once the store thread dropped its sender, and takes nothing
        // the store thread still waits for.
        let _ = flusher.join();
    })?;
    Ok((StoreHandle { jobs }, reports, thread))
}

/// The writers of open streams, with the kernel session each belongs to.
type Writers = HashMap<OutputSource, (KernelSessionId, OutputWriter)>;

/// What the flush thread hands back: every publication durable, or the first failure.
type Flushed = Result<Vec<(OutputSource, DurablePublication)>, StoreError>;

/// The publications of one commit, for the flush thread.
struct FlushJob {
    publications: Vec<(OutputSource, Publication)>,
    done: oneshot::Sender<Flushed>,
}

/// The flush thread: makes the publications of one commit after another durable
/// (`console_store::output::Publication::make_durable`), until the store thread is gone.
fn flush_thread(jobs: &std::sync::mpsc::Receiver<FlushJob>) {
    for job in jobs {
        let flushed = job
            .publications
            .into_iter()
            .map(|(source, publication)| {
                publication.make_durable().map(|durable| (source, durable))
            })
            .collect();
        // The store thread may be gone after a failure; nothing waits then.
        let _ = job.done.send(flushed);
    }
}

/// How long upkeep waits after output was last written or published *(tunable)*: while a
/// session prints, the store thread is its output's (spec §1.5 M-08).
pub const INDEX_PAUSE: Duration = Duration::from_millis(250);

/// How long an idle checkpoint waits after the last job *(tunable)*: commands submitted one
/// after another (a person typing them, a runbook) never meet one (spec §1.5 M-05). Meanwhile
/// SQLite's own checkpoint at 256 frames bounds the log.
pub const CHECKPOINT_PAUSE: Duration = Duration::from_secs(2);

/// When the store thread does its upkeep while it is idle: checkpoints, and indexing output for
/// search (`console_store::Store::checkpoint_if_due`, `console_store::Store::index_output`).
#[derive(Debug)]
struct Upkeep {
    /// The write-ahead log may hold enough frames for a checkpoint: at the start, and after
    /// every job and every step of indexing.
    checkpoint: bool,
    /// Output may wait to be indexed: at the start (an older store) and after every job.
    waiting: bool,
    /// A step failed: indexing stops for the rest of the process. Searches stay exact, reading
    /// what is not indexed (lead decision: an index error never stops the daemon).
    stopped: bool,
    /// When output was last written or published.
    last_output: Option<Instant>,
    /// When the last job was taken.
    last_job: Option<Instant>,
    /// The last checkpoint failed (it was reported; the next failure in a row is not).
    checkpoint_failed: bool,
}

/// What the thread does while no job waits.
enum Idle {
    /// Checkpoint the write-ahead log if it holds enough frames.
    Checkpoint,
    /// Take a step of indexing.
    Index,
    /// Wait for a job, at most this long.
    Wait(Duration),
    /// Wait for a job.
    Sleep,
}

impl Upkeep {
    /// At the start, the log may hold frames and output may wait to be indexed (an older
    /// store).
    fn at_start() -> Self {
        Upkeep {
            checkpoint: true,
            waiting: true,
            stopped: false,
            last_output: None,
            last_job: None,
            checkpoint_failed: false,
        }
    }

    /// Upkeep waits for the pause after output, checkpoints too: each checkpoint flushes the
    /// database file whatever it copies, so while a session prints, fewer and larger ones
    /// (SQLite's, inside the commit that takes the log to 256 frames) cost its output less than
    /// many small ones. A checkpoint waits for [`CHECKPOINT_PAUSE`] after the last job as well
    /// (the module documentation); indexing goes on meanwhile.
    fn idle(&self, now: Instant) -> Idle {
        if !self.checkpoint && (!self.waiting || self.stopped) {
            return Idle::Sleep;
        }
        if let Some(since) = self.last_output.map(|at| now.saturating_duration_since(at))
            && since < INDEX_PAUSE
        {
            return Idle::Wait(INDEX_PAUSE - since);
        }
        let quiet = self.last_job.map_or(CHECKPOINT_PAUSE, |at| now.saturating_duration_since(at));
        if self.checkpoint && quiet >= CHECKPOINT_PAUSE {
            return Idle::Checkpoint;
        }
        if self.waiting && !self.stopped {
            return Idle::Index;
        }
        // Only a checkpoint is left to do: once the store has been quiet long enough.
        Idle::Wait(CHECKPOINT_PAUSE - quiet)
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

/// What waiting for a commit's chunk files came to.
enum WhileFlushing {
    /// The flush thread is done with them.
    Flushed(Flushed),
    /// A job arrived meanwhile.
    Job(Job),
    /// The queue is closed: no job arrives any more.
    Closed,
}

/// A commit whose chunk files the flush thread is making durable.
struct Flushing {
    commit: Commit,
    flushed: oneshot::Receiver<Flushed>,
    /// When the commit started, and how long its preparation took.
    started: Instant,
    prepared: Duration,
}

/// A commit that publishes output and takes longer than this is reported, with where its time
/// went *(tunable)*: a commit holds the acknowledgement of its session's output.
const SLOW_COMMIT: Duration = Duration::from_millis(100);

/// Slow commits are reported at most this often *(tunable)*.
const SLOW_COMMIT_REPORTS: Duration = Duration::from_secs(5);

/// Slow commits since the last report of them.
#[derive(Debug, Default)]
struct SlowCommits {
    reported: Option<Instant>,
    count: u32,
    /// Steps that ran while a commit's chunk files were flushed, since the last report.
    ahead: u64,
}

/// Most steps that may wait for a commit whose chunk files are flushed: beyond them the thread
/// takes no further job until the commit is done, so the queue holds callers back again
/// ([`JOB_QUEUE`]). A kernel session's lines among them are bounded by its credit window as
/// well: lines that wait return no credit.
const MAX_PARKED: usize = 4 * JOB_QUEUE;

/// The flush thread is gone (it panicked): nothing can be made durable any more.
fn flush_thread_gone() -> StoreError {
    StoreError::Invalid { what: "chunk flush", reason: "the flush thread is gone".to_owned() }
}

/// The store thread's state.
struct StoreThread<'d> {
    store: Store,
    writers: Writers,
    done: &'d mpsc::UnboundedSender<Done>,
    flushes: std::sync::mpsc::Sender<FlushJob>,
    /// The commit whose chunk files are being flushed, if any.
    flushing: Option<Flushing>,
    /// The steps that wait for it, in order (module documentation).
    parked: VecDeque<Step>,
    upkeep: Upkeep,
    slow: SlowCommits,
    /// The CROP assets being received ([`Step::AssetPart`]).
    uploads: HashMap<AssetId, AssetUpload>,
    /// Uploads given up whose records the next commit removes.
    forgotten: Vec<AssetId>,
    /// Assets the store lost (it gave their uploads up, or could not record them) that the
    /// daemon has not been told of ([`Done::AssetsLost`]).
    lost: Vec<AssetId>,
}

fn run(
    store: Store,
    mut queue: mpsc::Receiver<Job>,
    done: &mpsc::UnboundedSender<Done>,
    flushes: std::sync::mpsc::Sender<FlushJob>,
) {
    // The timer for the pause of upkeep after output, and to take jobs while a commit's chunk
    // files are flushed. Without one (it cannot be built), the thread does upkeep only right
    // after the jobs that come once the pause is over, and waits for each flush.
    let timer = tokio::runtime::Builder::new_current_thread().enable_time().build();
    if let Err(error) = &timer {
        tracing::warn!(%error, "the store thread has no timer; it indexes output only between jobs");
    }
    let timer = timer.ok();
    let mut thread = StoreThread::new(store, done, flushes);
    if let Err(error) = thread.run(&mut queue, timer.as_ref()) {
        tracing::error!(%error, "the store failed; the daemon stops");
        let _ = done.send(Done::Failed(error.to_string()));
    }
}

impl<'d> StoreThread<'d> {
    fn new(
        mut store: Store,
        done: &'d mpsc::UnboundedSender<Done>,
        flushes: std::sync::mpsc::Sender<FlushJob>,
    ) -> Self {
        // The uploads the store went on with after a restart take their next parts here.
        let uploads = store
            .take_resumed_uploads()
            .into_iter()
            .map(|upload| (upload.asset(), upload))
            .collect();
        StoreThread {
            store,
            writers: Writers::new(),
            done,
            flushes,
            flushing: None,
            parked: VecDeque::new(),
            upkeep: Upkeep::at_start(),
            slow: SlowCommits::default(),
            uploads,
            forgotten: Vec::new(),
            lost: Vec::new(),
        }
    }

    /// Takes jobs until the queue is closed and everything queued is done, or the store fails.
    fn run(
        &mut self,
        queue: &mut mpsc::Receiver<Job>,
        timer: Option<&tokio::runtime::Runtime>,
    ) -> Result<(), StoreError> {
        let mut closed = false;
        loop {
            self.run_parked()?;
            if self.flushing.is_some() {
                let take_jobs = self.parked.len() < MAX_PARKED && !closed;
                match self.while_flushing(queue, timer, take_jobs) {
                    WhileFlushing::Flushed(flushed) => self.flushed(flushed)?,
                    WhileFlushing::Job(job) => self.take(job)?,
                    WhileFlushing::Closed => closed = true,
                }
                continue;
            }
            if closed {
                return Ok(());
            }
            let job = match queue.try_recv() {
                Ok(job) => job,
                Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {
                    let limit = match self.upkeep.idle(Instant::now()) {
                        Idle::Checkpoint => {
                            self.checkpoint_step();
                            continue;
                        }
                        Idle::Index => {
                            self.index_step()?;
                            continue;
                        }
                        Idle::Wait(limit) if timer.is_some() => Some(limit),
                        Idle::Wait(_) | Idle::Sleep => None,
                    };
                    match wait(queue, timer, limit) {
                        Waited::Job(job) => job,
                        Waited::TimedOut => continue,
                        Waited::Closed => return Ok(()),
                    }
                }
            };
            self.take(job)?;
        }
    }

    /// Runs the steps that waited for a commit, in order, until one is a commit that waits in
    /// turn.
    fn run_parked(&mut self) -> Result<(), StoreError> {
        while self.flushing.is_none()
            && let Some(step) = self.parked.pop_front()
        {
            self.execute(step)?;
        }
        Ok(())
    }

    /// Takes a job: its steps run now, or wait for the commit being flushed (module
    /// documentation).
    fn take(&mut self, job: Job) -> Result<(), StoreError> {
        for step in job.steps {
            if self.runs_now(&step) {
                if self.flushing.is_some() {
                    self.slow.ahead += 1;
                }
                self.execute(step)?;
            } else {
                self.parked.push_back(step);
            }
        }
        self.upkeep.waiting = true;
        self.upkeep.checkpoint = true;
        self.upkeep.last_job = Some(Instant::now());
        Ok(())
    }

    /// Whether `step` may run now, ahead of the steps that wait for the commit being flushed
    /// (module documentation). Without such a commit every step runs in order. With one:
    ///
    /// * lines for a writer the thread has, which that commit keeps open, unless lines or a
    ///   commit wait: the commit publishes what was written when it was prepared, and a commit
    ///   that waits must publish what its plan counted, no line more;
    /// * a write, unless lines wait: it only moves lines a writer holds into its chunk file,
    ///   which every publish does first anyway, but the credit after it returns the lines
    ///   before it, so it must not overtake any of them;
    /// * effects that only return output credit, unless lines or a write wait: credit means
    ///   written (`docs/protocols/host.md` "Flow control", "Consumed"), so it follows every
    ///   line before it and the write that took them out of memory.
    ///
    /// Every other step (a commit, a read, any other effect) waits, in order.
    fn runs_now(&self, step: &Step) -> bool {
        let Some(flushing) = &self.flushing else { return self.parked.is_empty() };
        let waiting = |held: fn(&Step) -> bool| self.parked.iter().any(held);
        match step {
            Step::Append { source, .. } => {
                self.writers.contains_key(source)
                    && !flushing.commit.close.contains(source)
                    && !waiting(|step| matches!(step, Step::Append { .. } | Step::Commit(_)))
            }
            Step::Write { .. } => !waiting(|step| matches!(step, Step::Append { .. })),
            Step::Effects(effects) => {
                !effects.is_empty()
                    && effects.iter().all(|effect| {
                        matches!(effect, Effect::Host { request: HostRequest::Credit { .. }, .. })
                    })
                    && !waiting(|step| {
                        matches!(
                            step,
                            Step::Append { .. } | Step::Write { .. } | Step::AssetPart { .. }
                        )
                    })
            }
            Step::Commit(_) | Step::Read(_) | Step::AssetPart { .. } | Step::AssetDrop(_) => false,
        }
    }

    fn execute(&mut self, step: Step) -> Result<(), StoreError> {
        match step {
            Step::Append { kernel, source, first_line, lines } => {
                let writer = match self.writers.entry(source) {
                    std::collections::hash_map::Entry::Occupied(entry) => &mut entry.into_mut().1,
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        &mut entry.insert((kernel, self.store.output_writer(source)?)).1
                    }
                };
                writer.append(first_line, &lines)?;
            }
            Step::Write { kernel } => {
                for (owner, writer) in self.writers.values_mut() {
                    if *owner == kernel {
                        self.store.write_output(writer)?;
                    }
                }
                self.upkeep.last_output = Some(Instant::now());
            }
            Step::Commit(commit) => self.commit(commit)?,
            Step::Effects(effects) => {
                // The daemon may be gone already at shutdown; nothing waits then.
                let _ = self.done.send(Done::Effects(effects));
            }
            Step::Read(read) => read(&self.store),
            Step::AssetPart { asset, offset, data, start } => {
                self.asset_part(asset, offset, &data, start);
            }
            Step::AssetDrop(asset) => self.give_up(asset),
        }
        self.report_lost();
        Ok(())
    }

    /// Tells the daemon which assets the store lost since it last did ([`Done::AssetsLost`]).
    fn report_lost(&mut self) {
        if self.lost.is_empty() {
            return;
        }
        let lost = std::mem::take(&mut self.lost);
        // The daemon may be gone already at shutdown; nothing waits then.
        let _ = self.done.send(Done::AssetsLost(lost));
    }

    /// Gives up the upload of `asset` because the store could not go on with it, and notes that
    /// the daemon has to be told.
    fn lose(&mut self, asset: AssetId) {
        self.give_up(asset);
        self.lost.push(asset);
    }

    /// Writes a part of an asset to its upload, which the first part starts (`start`) unless the
    /// store went on with it after a restart. A part that does not continue its upload, or that
    /// fails, gives the upload up (module documentation of [`Step::AssetPart`]).
    fn asset_part(
        &mut self,
        asset: AssetId,
        offset: u64,
        data: &[u8],
        start: Option<PendingAsset>,
    ) {
        let upload = match (self.uploads.entry(asset), start) {
            (std::collections::hash_map::Entry::Occupied(entry), _) => entry.into_mut(),
            (std::collections::hash_map::Entry::Vacant(entry), Some(pending)) => {
                match self.store.begin_asset(pending) {
                    Ok(upload) => entry.insert(upload),
                    Err(error) => {
                        tracing::warn!(%error, "an asset could not be started");
                        self.lost.push(asset);
                        return;
                    }
                }
            }
            (std::collections::hash_map::Entry::Vacant(_), None) => return,
        };
        let written = if upload.written() == offset {
            self.store.append_asset(upload, data)
        } else {
            Err(StoreError::Invalid {
                what: "asset",
                reason: "a part that does not continue its upload".to_owned(),
            })
        };
        if let Err(error) = written {
            tracing::warn!(%error, "an asset was given up");
            self.lose(asset);
        }
    }

    /// Gives up the upload of `asset`: its file now, its record with the next commit.
    fn give_up(&mut self, asset: AssetId) {
        if let Some(upload) = self.uploads.remove(&asset) {
            upload.discard();
        }
        self.forgotten.push(asset);
    }

    /// Flushes what was written to the uploads of `kernel` (module documentation of
    /// [`Step::AssetPart`]), giving up one that cannot be flushed; returns what the commit that
    /// acknowledges the session's messages records of them.
    fn sync_uploads(&mut self, kernel: KernelSessionId) -> Vec<PendingAsset> {
        let mut synced = Vec::new();
        let mut failed = Vec::new();
        for upload in self.uploads.values_mut() {
            if upload.pending().kernel_session != kernel {
                continue;
            }
            match self.store.sync_asset(upload) {
                Ok(true) => synced.push(upload.pending().clone()),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%error, "an asset could not be flushed; it is given up");
                    failed.push(upload.asset());
                }
            }
        }
        for asset in failed {
            self.lose(asset);
        }
        synced
    }

    /// Starts a commit: prepares the publications of the kernel session it publishes, and
    /// either commits at once (nothing to flush) or hands the flush to the flush thread.
    fn commit(&mut self, commit: Commit) -> Result<(), StoreError> {
        let started = Instant::now();
        let mut publications = Vec::new();
        if let Some(kernel) = commit.publish {
            for (source, (owner, writer)) in &mut self.writers {
                if *owner == kernel
                    && let Some(publication) = self.store.prepare_publish(writer)?
                {
                    publications.push((*source, publication));
                }
            }
            self.upkeep.last_output = Some(Instant::now());
        }
        let prepared = started.elapsed();
        if publications.iter().all(|(_, publication)| publication.is_durable()) {
            let durable = publications
                .into_iter()
                .map(|(source, publication)| publication.make_durable().map(|d| (source, d)))
                .collect::<Result<_, _>>()?;
            let publishes = commit.publish.is_some();
            self.finish(commit, durable)?;
            self.timed(publishes, started, prepared, prepared);
            return Ok(());
        }
        let (done, flushed) = oneshot::channel();
        self.flushes.send(FlushJob { publications, done }).map_err(|_| flush_thread_gone())?;
        self.flushing = Some(Flushing { commit, flushed, started, prepared });
        Ok(())
    }

    /// Reports a commit of output slower than [`SLOW_COMMIT`], at most every
    /// [`SLOW_COMMIT_REPORTS`], with where its time went: preparing (lines written, new chunks
    /// published), flushing (on the flush thread), committing.
    fn timed(&mut self, publishes: bool, started: Instant, prepared: Duration, durable: Duration) {
        let total = started.elapsed();
        if !publishes || total < SLOW_COMMIT {
            return;
        }
        self.slow.count += 1;
        let now = Instant::now();
        if self
            .slow
            .reported
            .is_some_and(|at| now.saturating_duration_since(at) < SLOW_COMMIT_REPORTS)
        {
            return;
        }
        let ms = |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
        tracing::warn!(
            slow_commits = self.slow.count,
            total_ms = ms(total),
            prepare_ms = ms(prepared),
            flush_ms = ms(durable.saturating_sub(prepared)),
            commit_ms = ms(total.saturating_sub(durable)),
            steps_ahead = self.slow.ahead,
            waiting = self.parked.len(),
            "commits of output are slow"
        );
        self.slow = SlowCommits { reported: Some(now), count: 0, ahead: 0 };
    }

    /// Waits for the flush of the commit in flight, taking a job meanwhile if `take_jobs`.
    fn while_flushing(
        &mut self,
        queue: &mut mpsc::Receiver<Job>,
        timer: Option<&tokio::runtime::Runtime>,
        take_jobs: bool,
    ) -> WhileFlushing {
        let Some(flushing) = self.flushing.as_mut() else {
            return WhileFlushing::Flushed(Err(flush_thread_gone()));
        };
        let flushed = |received: Result<Flushed, oneshot::error::RecvError>| {
            WhileFlushing::Flushed(received.unwrap_or_else(|_| Err(flush_thread_gone())))
        };
        match timer {
            Some(timer) if take_jobs => timer.block_on(async {
                tokio::select! {
                    biased;
                    received = &mut flushing.flushed => flushed(received),
                    job = queue.recv() => job.map_or(WhileFlushing::Closed, WhileFlushing::Job),
                }
            }),
            _ => {
                // Waiting takes the receiver; the commit goes on in `flushed`, which polls it no
                // more.
                let (_, gone) = oneshot::channel();
                flushed(std::mem::replace(&mut flushing.flushed, gone).blocking_recv())
            }
        }
    }

    /// The flush of the commit in flight is done: the commit goes on.
    fn flushed(&mut self, flushed: Flushed) -> Result<(), StoreError> {
        let Some(Flushing { commit, started, prepared, .. }) = self.flushing.take() else {
            return Err(flush_thread_gone());
        };
        let durable = started.elapsed();
        let publishes = commit.publish.is_some();
        self.finish(commit, flushed?)?;
        self.timed(publishes, started, prepared, durable);
        Ok(())
    }

    /// Commits `commit` with its durable publications; reports the output it removed to keep
    /// the disk budgets.
    fn finish(
        &mut self,
        commit: Commit,
        durable: Vec<(OutputSource, DurablePublication)>,
    ) -> Result<(), StoreError> {
        let Commit { publish, expect, writes, acked, close } = commit;
        let mut durable: HashMap<OutputSource, DurablePublication> = durable.into_iter().collect();
        // The asset parts this commit acknowledges are flushed first and recorded with it.
        let synced = acked.map(|(kernel, _)| self.sync_uploads(kernel)).unwrap_or_default();
        let forgotten = std::mem::take(&mut self.forgotten);
        let mut txn = self.store.begin()?;
        for (source, (_, writer)) in &mut self.writers {
            let Some(publication) = durable.remove(source) else { continue };
            let size = txn.record(writer, publication)?;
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
        if !durable.is_empty() {
            return Err(StoreError::Invalid {
                what: "output publication",
                reason: "a publication of a writer the thread no longer has".to_owned(),
            });
        }
        // An upload's record is a convenience for a restart: one that cannot be written (its
        // document went) is logged, never the store's failure.
        for asset in forgotten {
            if let Err(error) = txn.forget_upload(asset) {
                tracing::warn!(%error, "the record of an asset given up could not be removed");
            }
        }
        for pending in &synced {
            if let Err(error) = txn.record_upload(pending) {
                tracing::warn!(%error, "how far an asset is could not be recorded");
            }
        }
        for write in writes {
            if let Write::InsertAsset(asset) = write {
                // An asset that cannot be recorded is lost, not the store: its item is served
                // without it (`fetch_asset` NOT_FOUND).
                // The daemon is told, so that its book ends the asset too.
                match self.uploads.remove(&asset.id) {
                    Some(upload) if upload.is_complete() => {
                        if let Err(error) = txn.insert_asset(upload, &asset) {
                            tracing::warn!(%error, "an asset could not be recorded");
                            self.lost.push(asset.id);
                        }
                    }
                    Some(upload) => {
                        tracing::warn!("an incomplete asset was not recorded");
                        upload.discard();
                        self.lost.push(asset.id);
                    }
                    None => {
                        tracing::warn!("an asset whose upload was given up was not recorded");
                        self.lost.push(asset.id);
                    }
                }
                continue;
            }
            apply(&mut txn, write)?;
        }
        // Only output that grew can take a budget past its limit.
        let pruned = if publish.is_some() { txn.enforce_budgets()? } else { Vec::new() };
        if let Some((kernel, seq)) = acked {
            refuse_missing_kernel(kernel, txn.set_acked_seq(kernel, seq))?;
        }
        txn.commit()?;
        // The assets this commit could not record, and the uploads it gave up.
        self.report_lost();
        for source in close {
            self.writers.remove(&source);
        }
        if !pruned.is_empty() {
            // The daemon may be gone already at shutdown; the removal is durable anyway.
            let _ = self.done.send(Done::Pruned(pruned));
        }
        Ok(())
    }

    /// A checkpoint of the write-ahead log while no job waits, if it holds enough frames
    /// (module documentation). One that fails never stops the daemon: it is reported, the first
    /// of a row of failures only, and tried again after the next job. The log stays as durable as
    /// before (a checkpoint copies committed pages, it commits nothing), and SQLite's own
    /// checkpoints inside commits still keep it small.
    fn checkpoint_step(&mut self) {
        match self.store.checkpoint_if_due() {
            Ok(more) => {
                self.upkeep.checkpoint = more;
                self.upkeep.checkpoint_failed = false;
            }
            Err(error) => {
                if !self.upkeep.checkpoint_failed {
                    tracing::warn!(
                        %error,
                        "a checkpoint of the store's log failed; it is tried again after the next job"
                    );
                }
                self.upkeep.checkpoint = false;
                self.upkeep.checkpoint_failed = true;
            }
        }
    }

    /// One step of indexing while no job waits (module documentation).
    fn index_step(&mut self) -> Result<(), StoreError> {
        match self.store.index_output(IndexLimits::DEFAULT) {
            Ok(more) => {
                self.upkeep.waiting = more;
                self.upkeep.checkpoint = true;
                make_room_for_index(&mut self.store, self.done)
            }
            Err(IndexError::Step(error)) => {
                tracing::warn!(
                    %error,
                    "indexing output for search failed; it stops until the daemon starts again, and searches read the output that is not indexed"
                );
                self.upkeep.stopped = true;
                Ok(())
            }
            Err(IndexError::Durability(error)) => Err(error),
        }
    }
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
        Write::ClearOutput(source, first_line) => txn.clear_output(source, first_line).map(drop),
        Write::InsertSurfaceWith(surface, document) => txn.insert_surface_with(&surface, &document),
        Write::InsertBatch(runs, continue_on_failure) => {
            txn.insert_batch(&runs, continue_on_failure)
        }
        Write::DeleteBatch(first) => txn.delete_batch(first),
        Write::WorkspaceSettings(settings) => txn.put_workspace_settings(&settings),
        Write::DefaultProfile(profile) => txn.set_default_profile(profile),
        Write::ProfileDetected(profile, detected) => txn.set_profile_detected(profile, &detected),
        Write::AddHistory(entry) => txn.add_history(&entry),
        Write::HistoryStarted(run, cwd, at) => txn.history_started(run, cwd.as_ref(), at),
        Write::HistoryFinished(run, status, at) => txn.history_finished(run, status, at),
        Write::OutputBurst(cell, burst) => txn.set_output_burst(cell, burst),
        Write::InsertAsset(_) => Err(StoreError::Invalid {
            what: "asset",
            reason: "recorded by the store thread with its upload".to_owned(),
        }),
        Write::DeleteAsset(asset) => txn.delete_asset(asset).map(drop),
        Write::ItemContent { item, payload, fallback_text } => {
            txn.set_item_content(item, &payload, &fallback_text)
        }
        Write::Operation(record, forget_before) => {
            txn.remember_operation(&record)?;
            txn.prune_operations(forget_before).map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    /// Spec §1.5 M-05, M-08: upkeep waits for the pause after output; a checkpoint also for the
    /// pause after the last job, while indexing goes on; with nothing to do the thread sleeps.
    #[test]
    fn upkeep_waits_for_output_to_pause_and_checkpoints_for_jobs_to_pause() {
        use super::{CHECKPOINT_PAUSE, INDEX_PAUSE, Idle, Upkeep};
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let mut upkeep = Upkeep::at_start();
        assert!(matches!(upkeep.idle(start), Idle::Checkpoint), "at the start: no job came");
        upkeep.last_output = Some(start);
        upkeep.last_job = Some(start);
        assert!(
            matches!(upkeep.idle(at(100)), Idle::Wait(wait) if wait == INDEX_PAUSE - (at(100) - start))
        );
        // Output paused, the last job was a moment ago: index, no checkpoint.
        assert!(matches!(upkeep.idle(at(300)), Idle::Index));
        upkeep.waiting = false;
        let left = CHECKPOINT_PAUSE - std::time::Duration::from_millis(300);
        assert!(matches!(upkeep.idle(at(300)), Idle::Wait(wait) if wait == left));
        assert!(matches!(upkeep.idle(start + CHECKPOINT_PAUSE), Idle::Checkpoint));
        upkeep.checkpoint = false;
        assert!(matches!(upkeep.idle(start + CHECKPOINT_PAUSE), Idle::Sleep));
        // Indexing stopped for good: only a checkpoint is left, after the pause.
        upkeep.checkpoint = true;
        upkeep.waiting = true;
        upkeep.stopped = true;
        assert!(matches!(upkeep.idle(at(300)), Idle::Wait(_)));
    }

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
        let (kernel, run) = seed(&mut store);
        let (handle, reports, thread) = start(store).expect("the store thread starts");
        Fixture { _dir: dir, handle, reports, thread, kernel, run }
    }

    /// Stores a surface whose kernel session runs one run; returns both.
    fn seed(store: &mut Store) -> (KernelSessionId, RunId) {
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
        (session.id(), run)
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

    /// An upload the store gives up (a part that does not continue it, as a failed write would
    /// leave it), and an asset it cannot record, are reported to the daemon, whose book would
    /// otherwise keep an asset `fetch_asset` cannot find. An upload the daemon itself drops is
    /// not.
    #[tokio::test]
    async fn assets_the_store_loses_are_reported_to_the_daemon() {
        use console_domain::ids::DocumentId;

        let mut fx = fixture();
        let kernel = fx.kernel;
        let document = DocumentId::new();
        let pending = |id| PendingAsset {
            id,
            kernel_session: kernel,
            document,
            media_type: "image/png".into(),
            size: 8,
            received: 0,
        };
        let (broken, dropped, never) = (AssetId::new(), AssetId::new(), AssetId::new());
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                // `broken` is continued at the wrong place: given up, and reported.
                Step::AssetPart {
                    asset: broken,
                    offset: 0,
                    data: vec![1, 2, 3, 4],
                    start: Some(pending(broken)),
                },
                Step::AssetPart { asset: broken, offset: 6, data: vec![5, 6], start: None },
                // `dropped` is given up by the daemon's own order: not reported.
                Step::AssetPart {
                    asset: dropped,
                    offset: 0,
                    data: vec![1, 2, 3, 4],
                    start: Some(pending(dropped)),
                },
                Step::AssetDrop(dropped),
            ],
        });
        let report = tokio::time::timeout(Duration::from_secs(30), fx.reports.recv()).await;
        assert!(
            matches!(&report, Ok(Some(Done::AssetsLost(lost))) if *lost == [broken]),
            "{report:?}"
        );
        // An asset recorded with no upload behind it (given up before) is reported too.
        let (done, durable) = oneshot::channel();
        let permit = fx.handle.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![
                Step::Commit(Commit {
                    writes: vec![Write::InsertAsset(StoredAsset {
                        id: never,
                        kernel_session: kernel,
                        document,
                        item: None,
                        media_type: "image/png".into(),
                        size: 8,
                        created_at: Timestamp(1),
                    })],
                    ..Commit::default()
                }),
                Step::Effects(vec![Effect::Notify(done)]),
            ],
        });
        let report = tokio::time::timeout(Duration::from_secs(30), fx.reports.recv()).await;
        assert!(
            matches!(&report, Ok(Some(Done::AssetsLost(lost))) if *lost == [never]),
            "{report:?}"
        );
        carry_out_next_effects(&mut fx.reports).await;
        durable.await.unwrap();
        drop(fx.handle);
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

    /// The steps for the output of the seeded run, its lines counted as the daemon counts them.
    struct RunOutput {
        kernel: KernelSessionId,
        source: OutputSource,
        counted: StreamSize,
    }

    impl RunOutput {
        fn new(kernel: KernelSessionId, run: RunId) -> Self {
            RunOutput { kernel, source: OutputSource::Run(run), counted: StreamSize::default() }
        }

        /// The next `count` lines of the run.
        fn append(&mut self, count: u64) -> Step {
            let first_line = self.counted.next_line();
            let lines: Vec<LogicalLine> =
                (first_line..first_line + count).map(|i| line(&format!("line {i}"))).collect();
            self.counted.append(first_line, &lines).unwrap();
            Step::Append { kernel: self.kernel, source: self.source, first_line, lines }
        }

        /// A commit of every line so far with acknowledged sequence number `seq`, and an effect
        /// after it.
        fn commit(&self, seq: u64) -> (Vec<Step>, oneshot::Receiver<()>) {
            let (done, durable) = oneshot::channel();
            let steps = vec![
                Step::Commit(Commit {
                    publish: Some(self.kernel),
                    expect: vec![(self.source, self.counted.size())],
                    acked: Some((self.kernel, seq)),
                    ..Commit::default()
                }),
                Step::Effects(vec![Effect::Notify(done)]),
            ];
            (steps, durable)
        }

        /// The write of the lines in memory, and their output credit after it (the daemon's
        /// `write_out`).
        fn write_and_credit(&self, credit: u64) -> [Step; 2] {
            let credit = HostRequest::Credit { credit };
            [
                Step::Write { kernel: self.kernel },
                Step::Effects(vec![Effect::Host { kernel: self.kernel, request: credit }]),
            ]
        }
    }

    /// A store thread started by the test, whose flush thread is the test: it holds each flush
    /// until the test lets it go.
    struct Held {
        _dir: tempfile::TempDir,
        handle: StoreHandle,
        reports: mpsc::UnboundedReceiver<Done>,
        flush_jobs: std::sync::mpsc::Receiver<FlushJob>,
        thread: JoinHandle<()>,
        out: RunOutput,
    }

    impl Held {
        fn new() -> Held {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
            let (kernel, run) = seed(&mut store);
            let (jobs, queue) = mpsc::channel(JOB_QUEUE);
            let (done, reports) = mpsc::unbounded_channel();
            let (flushes, flush_jobs) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || super::run(store, queue, &done, flushes));
            Held {
                _dir: dir,
                handle: StoreHandle { jobs },
                reports,
                flush_jobs,
                thread,
                out: RunOutput::new(kernel, run),
            }
        }

        async fn send(&self, steps: Vec<Step>) {
            self.handle.reserve().await.unwrap().send(Job { steps });
        }

        /// The flush the store thread handed over, held.
        fn held_flush(&self) -> FlushJob {
            self.flush_jobs
                .recv_timeout(Duration::from_secs(30))
                .expect("the commit hands its chunk files' flush over")
        }

        /// What the run holds and the acknowledged sequence number, read in order with the
        /// jobs before.
        async fn stored(&self) -> (Vec<String>, u64) {
            let (source, kernel) = (self.out.source, self.out.kernel);
            self.handle
                .read(move |store| {
                    let lines = store.read_lines(source, 0..u64::MAX).unwrap();
                    let lines = lines.lines.iter().map(|l| l.text.text().to_owned()).collect();
                    (lines, store.acked_seq(kernel).unwrap())
                })
                .await
                .unwrap()
        }
    }

    /// Lets a held flush go: the flush thread's work, done by the test.
    fn release(job: FlushJob) {
        let flushed = job
            .publications
            .into_iter()
            .map(|(source, publication)| publication.make_durable().map(|d| (source, d)))
            .collect();
        assert!(job.done.send(flushed).is_ok(), "the store thread waits for the flush");
    }

    fn texts(lines: std::ops::Range<u64>) -> Vec<String> {
        lines.map(|i| format!("line {i}")).collect()
    }

    /// ADR-114, the flush thread: while a commit's chunk files are flushed, a later write and
    /// the credit after it go ahead, but its lines are not part of that commit; a read waits
    /// for the commit, the acknowledgement follows it, and the next commit records the rest.
    #[tokio::test]
    async fn writes_and_their_credit_go_ahead_while_a_commit_waits_for_its_flush() {
        let mut held = Held::new();
        // The first commit starts a chunk: published at once, nothing to flush.
        let mut steps = vec![held.out.append(3)];
        let (commit, first) = held.out.commit(1);
        steps.extend(commit);
        held.send(steps).await;
        carry_out_next_effects(&mut held.reports).await;
        first.await.unwrap();

        // The second appends to it: its flush is handed over, and held.
        let mut steps = vec![held.out.append(3)];
        let (commit, mut second) = held.out.commit(2);
        steps.extend(commit);
        held.send(steps).await;
        let flush = held.held_flush();
        let mut steps = vec![held.out.append(3)];
        steps.extend(held.out.write_and_credit(300));
        held.send(steps).await;
        match held.reports.recv().await {
            Some(Done::Effects(effects)) => assert!(
                matches!(
                    effects[..],
                    [Effect::Host { request: HostRequest::Credit { credit: 300 }, .. }]
                ),
                "{effects:?}"
            ),
            other => panic!("expected the credit, got {other:?}"),
        }
        assert!(second.try_recv().is_err(), "not acknowledged before its commit");
        let handle = held.handle.clone();
        let (source, kernel) = (held.out.source, held.out.kernel);
        let mut read = tokio::spawn(async move {
            handle
                .read(move |store| {
                    (store.output_size(source).unwrap().lines, store.acked_seq(kernel).unwrap())
                })
                .await
                .unwrap()
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut read).await.is_err(),
            "a read waits for the commit being flushed"
        );

        release(flush);
        carry_out_next_effects(&mut held.reports).await;
        second.await.unwrap();
        assert_eq!(read.await.unwrap(), (6, 2), "the commit holds the lines prepared, no more");

        // The next commit records the lines written while the one before was flushed.
        let (steps, third) = held.out.commit(3);
        held.send(steps).await;
        release(held.held_flush());
        carry_out_next_effects(&mut held.reports).await;
        third.await.unwrap();
        assert_eq!(held.stored().await, (texts(0..9), 3));
        drop(held.handle);
        held.thread.join().unwrap();
    }

    /// A flush that fails fails the store: nothing after it is acknowledged.
    #[tokio::test]
    async fn a_flush_that_fails_fails_the_store() {
        let mut held = Held::new();
        let mut steps = vec![held.out.append(2)];
        let (commit, first) = held.out.commit(1);
        steps.extend(commit);
        held.send(steps).await;
        carry_out_next_effects(&mut held.reports).await;
        first.await.unwrap();
        let mut steps = vec![held.out.append(2)];
        let (commit, second) = held.out.commit(2);
        steps.extend(commit);
        held.send(steps).await;
        let flush = held.held_flush();
        let error = StoreError::Invalid { what: "test", reason: "the disk is gone".to_owned() };
        assert!(flush.done.send(Err(error)).is_ok());
        assert!(matches!(held.reports.recv().await, Some(Done::Failed(_))));
        assert!(held.reports.recv().await.is_none(), "the thread ended");
        assert!(second.await.is_err(), "never acknowledged");
        held.thread.join().unwrap();
    }

    /// What made the lines of [`a_write_and_its_credit_wait_behind_lines_that_wait`] wait.
    #[derive(Debug, Clone, Copy)]
    enum Waits {
        /// A commit that waits for the one being flushed.
        Commit,
        /// The commit being flushed closes their writer, so a new one takes them after it.
        NewWriter,
    }

    /// The store thread, driven by the test a step at a time, as its flush thread too: hands the
    /// flush of the commit in flight over, and runs the steps that waited for it.
    fn release_driven(
        thread: &mut StoreThread<'_>,
        flush_jobs: &std::sync::mpsc::Receiver<FlushJob>,
    ) {
        let job = flush_jobs.try_recv().expect("the commit handed its flush over");
        let flushed = job
            .publications
            .into_iter()
            .map(|(source, publication)| publication.make_durable().map(|d| (source, d)))
            .collect();
        thread.flushed(flushed).unwrap();
        thread.run_parked().unwrap();
    }

    /// What the thread reported since the last call: the effects, in order.
    fn reported_effects(reports: &mut mpsc::UnboundedReceiver<Done>) -> Vec<Effect> {
        let mut effects = Vec::new();
        while let Ok(done) = reports.try_recv() {
            match done {
                Done::Effects(more) => effects.extend(more),
                other => panic!("expected effects, got {other:?}"),
            }
        }
        effects
    }

    fn is_credit(effect: &Effect) -> bool {
        matches!(effect, Effect::Host { request: HostRequest::Credit { .. }, .. })
    }

    /// ADR-114, the flush thread: lines that wait for the commit being flushed (behind a commit
    /// that waits, or for a writer that commit closes) hold back the write after them, and with it
    /// their credit: credit means written (`docs/protocols/host.md` "Consumed"), so it comes only
    /// once the writer holds no line in memory. Lines that wait behind a commit that waits are
    /// not part of it (its plan counted them out; the store fails on a difference).
    #[test]
    fn a_write_and_its_credit_wait_behind_lines_that_wait() {
        for waits in [Waits::Commit, Waits::NewWriter] {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
            let (kernel, run) = seed(&mut store);
            let mut out = RunOutput::new(kernel, run);
            let (done, mut reports) = mpsc::unbounded_channel();
            let (flushes, flush_jobs) = std::sync::mpsc::channel();
            let mut thread = StoreThread::new(store, &done, flushes);

            // The first commit starts a chunk, published at once; the second appends to it, and
            // its flush is held.
            let mut steps = vec![out.append(3)];
            steps.extend(out.commit(1).0);
            thread.take(Job { steps }).unwrap();
            assert!(thread.flushing.is_none());
            let mut steps = vec![out.append(3)];
            let (mut commit, _) = out.commit(2);
            if let (Waits::NewWriter, Step::Commit(commit)) = (waits, &mut commit[0]) {
                commit.close.push(out.source);
            }
            steps.extend(commit);
            thread.take(Job { steps }).unwrap();
            assert!(thread.flushing.is_some(), "{waits:?}: the second commit is flushed");

            // Lines that wait, then the write and the credit the daemon plans after them.
            let mut steps = Vec::new();
            if let Waits::Commit = waits {
                // These go ahead (a writer the commit keeps open, nothing waits): the commit
                // that waits publishes them.
                steps.push(out.append(2));
                steps.extend(out.commit(3).0);
            }
            steps.push(out.append(3));
            steps.extend(out.write_and_credit(300));
            thread.take(Job { steps }).unwrap();
            let waiting: Vec<&str> = thread
                .parked
                .iter()
                .filter_map(|step| match step {
                    Step::Append { .. } => Some("append"),
                    Step::Write { .. } => Some("write"),
                    Step::Effects(effects) if effects.iter().any(is_credit) => Some("credit"),
                    _ => None,
                })
                .collect();
            assert_eq!(waiting, ["append", "write", "credit"], "{waits:?}");
            assert!(!reported_effects(&mut reports).iter().any(is_credit), "{waits:?}");

            // The flush is done: the steps that waited run in order (the commit that waited
            // hands its own flush over first).
            release_driven(&mut thread, &flush_jobs);
            if thread.flushing.is_some() {
                release_driven(&mut thread, &flush_jobs);
            }
            assert!(thread.flushing.is_none() && thread.parked.is_empty(), "{waits:?}");
            let effects = reported_effects(&mut reports);
            assert!(effects.last().is_some_and(is_credit), "{waits:?}: {effects:?}");
            for (owner, writer) in thread.writers.values() {
                assert_eq!(*owner, kernel);
                assert_eq!(writer.pending_lines(), 0, "{waits:?}: credit only once written");
            }

            // The next commit records every line.
            let (steps, _) = out.commit(4);
            thread.take(Job { steps }).unwrap();
            if thread.flushing.is_some() {
                release_driven(&mut thread, &flush_jobs);
            }
            let lines = out.counted.next_line();
            let stored = thread.store.read_lines(out.source, 0..u64::MAX).unwrap();
            let stored: Vec<String> =
                stored.lines.iter().map(|l| l.text.text().to_owned()).collect();
            assert_eq!(stored, texts(0..lines), "{waits:?}");
            assert_eq!(thread.store.acked_seq(kernel).unwrap(), 4, "{waits:?}");
        }
    }

    // --- kill during overlapped writes and commits ------------------------------------------

    const KILL_ROOT: &str = "CONSOLED_STORE_KILL_ROOT";
    const KILL_PROGRESS: &str = "CONSOLED_STORE_KILL_PROGRESS";
    const KILL_ROUNDS: u64 = 16;

    /// Line `i` of the run the kill test writes.
    fn kill_line(i: u64) -> LogicalLine {
        line(&format!("{i:010} {}", "abcdefghij".repeat(1 + (i % 7) as usize)))
    }

    /// The running run of a store that has one, and its kernel session.
    fn running_run(store: &Store) -> (RunId, KernelSessionId) {
        for surface in store.surfaces().unwrap() {
            let document = store.document(surface.document).unwrap();
            if let Some(run) = document.runs().find(|r| r.status == RunStatus::Running) {
                return (run.id, run.kernel_session);
            }
        }
        panic!("no running run");
    }

    /// The steps of a host message's lines: appended, written, and their credit returned.
    fn written(
        kernel: KernelSessionId,
        source: OutputSource,
        counted: &mut StreamSize,
    ) -> Vec<Step> {
        let first_line = counted.next_line();
        let lines: Vec<LogicalLine> = (first_line..first_line + 30).map(kill_line).collect();
        counted.append(first_line, &lines).unwrap();
        let credit = Effect::Host { kernel, request: HostRequest::Credit { credit: 1 } };
        vec![
            Step::Append { kernel, source, first_line, lines },
            Step::Write { kernel },
            Step::Effects(vec![credit]),
        ]
    }

    /// Not a test of its own: the body of the child process that
    /// `killing_the_daemon_during_overlapped_writes_and_commits_loses_nothing_acknowledged`
    /// starts. It plays the daemon: writes with the credit after them, a commit with the
    /// acknowledgement after it, and more writes while that commit's chunk files are flushed;
    /// once an acknowledgement is carried out, it appends its sequence number and the line
    /// count it covers to the progress file. Run normally it returns at once.
    #[test]
    fn helper_store_thread_under_kill() {
        let Some(root) = std::env::var_os(KILL_ROOT) else { return };
        let progress = std::env::var_os(KILL_PROGRESS).unwrap();
        let mut store = Store::open(std::path::Path::new(&root)).unwrap();
        // Small chunks and budget: kills land in rollovers and pruning too.
        store.set_open_chunk_bytes(8 * 1024);
        store.set_budgets(console_store::Budgets { surface: 64 * 1024, total: u64::MAX });
        let (run, kernel) = running_run(&store);
        let source = OutputSource::Run(run);
        let mut counted = store.stream_size(source).unwrap();
        let mut seq = store.acked_seq(kernel).unwrap();
        let (handle, mut reports, _thread) = start(store).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            // The parent kills this process; the deadline only matters if the parent dies.
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                for _ in 0..2 {
                    let steps = written(kernel, source, &mut counted);
                    handle.reserve().await.unwrap().send(Job { steps });
                }
                seq += 1;
                let (done, mut durable) = oneshot::channel();
                let mut steps = written(kernel, source, &mut counted);
                steps.push(Step::Commit(Commit {
                    publish: Some(kernel),
                    expect: vec![(source, counted.size())],
                    acked: Some((kernel, seq)),
                    ..Commit::default()
                }));
                steps.push(Step::Effects(vec![Effect::Notify(done)]));
                handle.reserve().await.unwrap().send(Job { steps });
                let lines = counted.next_line();
                // More output while the commit's chunk files are flushed.
                for _ in 0..2 {
                    let steps = written(kernel, source, &mut counted);
                    handle.reserve().await.unwrap().send(Job { steps });
                }
                while durable.try_recv().is_err() {
                    match reports.recv().await {
                        Some(Done::Effects(effects)) => {
                            for effect in effects {
                                if let Effect::Notify(done) = effect {
                                    done.send(()).unwrap();
                                }
                            }
                        }
                        Some(Done::Pruned(_)) => {}
                        other => panic!("the store thread: {other:?}"),
                    }
                }
                // Acknowledged: from here on a host would drop these lines.
                let mut file =
                    std::fs::OpenOptions::new().create(true).append(true).open(&progress).unwrap();
                std::io::Write::write_all(&mut file, format!("{seq} {lines}\n").as_bytes())
                    .unwrap();
            }
        });
    }

    /// The last acknowledgement the child reported: its sequence number and line count.
    fn reported(progress: &std::path::Path) -> Option<(u64, u64)> {
        let text = std::fs::read_to_string(progress).ok()?;
        // A line the kill cut short has no line feed yet.
        let (complete, _) = text.rsplit_once('\n')?;
        complete
            .lines()
            .filter_map(|entry| {
                let (seq, lines) = entry.split_once(' ')?;
                Some((seq.parse().ok()?, lines.parse().ok()?))
            })
            .max()
    }

    /// ADR-114, spec §10.2, §10.4: the daemon is killed at random while writes and credit go
    /// ahead of a commit whose chunk files are flushed; after every kill the store opens, no
    /// row lacks its chunk, every line kept reads back exactly, and everything acknowledged is
    /// stored, with the acknowledged sequence number that covers it.
    #[test]
    fn killing_the_daemon_during_overlapped_writes_and_commits_loses_nothing_acknowledged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let (kernel, run) = seed(&mut Store::open(&root).unwrap());
        let source = OutputSource::Run(run);
        let mut rng =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
                as u64
                | 1;
        println!("seed {rng}");
        let mut most = (0, 0);
        for round in 0..KILL_ROUNDS {
            let progress = dir.path().join(format!("progress-{round}"));
            let mut child = KillOnDrop(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "storage::tests::helper_store_thread_under_kill",
                        "--nocapture",
                        "--test-threads",
                        "1",
                    ])
                    .env(KILL_ROOT, &root)
                    .env(KILL_PROGRESS, &progress)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    // Inherited, so that a panic in the child shows up in this test's output.
                    .stderr(std::process::Stdio::inherit())
                    .spawn()
                    .unwrap(),
            );
            let started = Instant::now();
            while reported(&progress).is_none() {
                assert!(child.0.try_wait().unwrap().is_none(), "round {round}: the child exited");
                assert!(started.elapsed() < Duration::from_secs(60), "round {round}: no progress");
                std::thread::sleep(Duration::from_millis(1));
            }
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            std::thread::sleep(Duration::from_micros(rng % 120_000));
            assert!(child.0.try_wait().unwrap().is_none(), "round {round}: the child died");
            child.0.kill().unwrap();
            child.0.wait().unwrap();
            drop(child);

            let (acked, lines) = reported(&progress).expect("a reported acknowledgement");
            let store = Store::open(&root).unwrap();
            let recovery = store.recovery();
            assert_eq!(recovery.chunks_missing, 0, "round {round}: {recovery:?}");
            let stored_seq = store.acked_seq(kernel).unwrap();
            let size = store.output_size(source).unwrap();
            assert!(
                stored_seq >= acked && size.lines >= lines,
                "round {round}: acknowledged {acked} with {lines} lines, stored {stored_seq} \
                 with {}",
                size.lines
            );
            if stored_seq == acked {
                assert_eq!(size.lines, lines, "round {round}: the sequence commits with its lines");
            }
            let kept = store.read_lines(source, size.first_line..size.lines).unwrap();
            assert_eq!(kept.first, size.first_line, "round {round}");
            let expected: Vec<LogicalLine> = (size.first_line..size.lines).map(kill_line).collect();
            assert!(kept.lines == expected, "round {round}: the kept lines read back exactly");
            most = most.max((stored_seq, size.lines));
        }
        println!("{KILL_ROUNDS} kills: up to sequence number {}, {} lines", most.0, most.1);
        assert!(most.1 > 0, "nothing was ever stored, so nothing was tested");
    }

    // --- credit and acknowledgements under random timings ----------------------------------

    /// What happens next in [`credit_and_acknowledgements_hold_under_random_timings`].
    #[derive(Debug, Clone)]
    enum Op {
        /// The host sends an `output` message that took `bytes` of credit and carries `lines`
        /// lines, if its window has room for it.
        Send { bytes: u64, lines: u64 },
        /// The host's output goes on in a new stream, whose first lines need a new cell (a Full
        /// kernel: its start-up output ends with its hello, and a background burst ends after a
        /// silence; a Raw kernel's one run has no other stream).
        NewStream,
        /// The flush thread finishes the commit whose chunk files it flushes, if any.
        Flush,
        /// The daemon carries out what the store thread reported: credit and acknowledgements
        /// reach the host.
        Deliver,
        /// A second passes: output that waited is flushed (spec §10.2).
        Tick,
        /// The connection breaks and the host task reconnects: what was handled is flushed,
        /// credit not yet carried out is void, and the new connection opens a new window.
        Reconnect,
    }

    fn op() -> impl proptest::strategy::Strategy<Value = Op> {
        use proptest::prelude::*;
        prop_oneof![
            8 => (1u64..=64 * 1024, 1u64..=24).prop_map(|(bytes, lines)| Op::Send { bytes, lines }),
            1 => Just(Op::NewStream),
            4 => Just(Op::Flush),
            4 => Just(Op::Deliver),
            2 => Just(Op::Tick),
            1 => Just(Op::Reconnect),
        ]
    }

    /// The daemon's notebook planning a kernel session's output, the store thread carrying out
    /// its plans with a flush thread the test drives, and a host that sends only within the
    /// credit window (spec §10.3: 1 MB) and gets credit and acknowledgements when the daemon
    /// carries them out.
    struct CreditModel<'d> {
        thread: StoreThread<'d>,
        flush_jobs: std::sync::mpsc::Receiver<FlushJob>,
        reports: mpsc::UnboundedReceiver<Done>,
        notebook: crate::notebook::Notebook,
        kernel: KernelSessionId,
        /// The Raw kernel's run; `None` for a Full kernel.
        run: Option<RunId>,
        /// The stream the host writes now, and the lines it holds.
        stream: console_protocol::host::OutputStream,
        stream_lines: u64,
        now: crate::notebook::Now,
        /// The credit the host may still spend on this connection.
        credit: u64,
        /// This connection's messages, in order: credit taken and lines carried. Credit comes
        /// back for whole messages, in order.
        sent: Vec<(u64, u64)>,
        /// The credit reported returned on this connection.
        returned: u64,
        /// Every output message: its sequence number, the cell or run it went to, and the
        /// stream's lines through it.
        all: Vec<(u64, OutputSource, u64)>,
        seq: u64,
        /// The highest sequence number reported acknowledged.
        acked: u64,
        /// Effects reported and not carried out yet.
        pending: Vec<Effect>,
    }

    impl CreditModel<'_> {
        /// The lines of this connection's messages whose credit is not back yet, given that
        /// `credit` came back: whole messages from the first.
        fn lines_without_credit(&self, credit: u64) -> u64 {
            let (mut total, mut back) = (0, 0);
            for (bytes, lines) in &self.sent {
                if total == credit {
                    break;
                }
                total += bytes;
                back += lines;
            }
            assert_eq!(total, credit, "credit returned for whole messages only");
            self.sent.iter().map(|(_, lines)| lines).sum::<u64>() - back
        }

        /// Lines handed to the session's writers and not written to their chunk files yet:
        /// what the daemon holds of its output in memory.
        fn in_memory(&self) -> u64 {
            self.thread
                .writers
                .values()
                .filter(|(owner, _)| *owner == self.kernel)
                .map(|(_, writer)| writer.pending_lines())
                .sum()
        }

        /// Takes a plan to the store thread, and checks what it reports.
        fn take(&mut self, plan: crate::notebook::Plan) {
            self.thread.take(plan.into_job()).expect("the store takes the job");
            self.check_reports();
        }

        /// Checks every report at the moment the store thread makes it: credit comes back only
        /// for lines that are out of the daemon's memory, never more than the host spent, and an
        /// acknowledgement only for messages whose lines and sequence number are durable.
        fn check_reports(&mut self) {
            while let Ok(done) = self.reports.try_recv() {
                let effects = match done {
                    Done::Effects(effects) => effects,
                    other => panic!("unexpected {other:?}"),
                };
                for effect in effects {
                    if let Effect::Host { request, .. } = &effect {
                        if let HostRequest::Credit { credit }
                        | HostRequest::Durable { credit, .. } = request
                        {
                            self.returned += credit;
                            let spent: u64 = self.sent.iter().map(|(bytes, _)| bytes).sum();
                            assert!(self.returned <= spent, "never more credit back than spent");
                            let without = self.lines_without_credit(self.returned);
                            assert!(
                                self.in_memory() <= without,
                                "credit returned for lines still in memory: {} in memory, {} \
                                 lines of messages without their credit",
                                self.in_memory(),
                                without
                            );
                        }
                        if let HostRequest::Durable { seq, .. } = request {
                            let stored = self.thread.store.acked_seq(self.kernel).unwrap();
                            assert!(stored >= *seq, "acknowledged {seq} before it is stored");
                            for (sent_seq, source, through) in &self.all {
                                if sent_seq <= seq {
                                    let lines =
                                        self.thread.store.output_size(*source).unwrap().lines;
                                    assert!(
                                        lines >= *through,
                                        "acknowledged {seq} with lines of {sent_seq} not durable"
                                    );
                                }
                            }
                            assert!(*seq >= self.acked, "acknowledgements in order");
                            self.acked = *seq;
                        }
                    }
                    self.pending.push(effect);
                }
            }
        }

        /// Carries out what was reported, then plans a flush that became due.
        fn deliver(&mut self) {
            for effect in std::mem::take(&mut self.pending) {
                match effect {
                    Effect::Host { request: HostRequest::Credit { credit }, .. } => {
                        self.credit += credit;
                    }
                    Effect::Host { request: HostRequest::Durable { credit, .. }, .. } => {
                        self.credit += credit;
                        self.notebook.durable_carried_out(self.kernel);
                    }
                    _ => {}
                }
                assert!(
                    self.credit <= console_protocol::host::DAEMON_UNFLUSHED_BUDGET,
                    "the host's credit never exceeds the window"
                );
            }
            self.tick_if_due();
        }

        fn tick_if_due(&mut self) {
            if self.notebook.deadline(self.kernel).is_some_and(|due| due <= self.now.mono) {
                let plan = self.notebook.tick(self.kernel, self.now);
                self.take(plan);
            }
        }

        fn flush(&mut self) {
            if self.thread.flushing.is_some() {
                release_driven(&mut self.thread, &self.flush_jobs);
                self.check_reports();
            }
        }

        /// A message of the host other than output, with no credit.
        fn event(&mut self, event: console_protocol::host::HostEvent) {
            self.seq += 1;
            let plan = self.notebook.host_event(self.kernel, self.seq, event, 0, self.now);
            self.take(plan);
        }

        fn send(&mut self, bytes: u64, lines: u64) {
            use console_protocol::host::{HostEvent, OutputStream};
            if bytes > self.credit {
                return;
            }
            self.credit -= bytes;
            self.seq += 1;
            let first_line = self.stream_lines;
            self.stream_lines += lines;
            self.sent.push((bytes, lines));
            let event = HostEvent::Output {
                stream: self.stream,
                first_line,
                lines: (first_line..self.stream_lines)
                    .map(|i| line(&format!("line {i}")))
                    .collect(),
                at: Timestamp(5),
            };
            let plan = self.notebook.host_event(self.kernel, self.seq, event, bytes, self.now);
            self.take(plan);
            let source = match self.stream {
                OutputStream::Run(run) => OutputSource::Run(run),
                stream => self
                    .notebook
                    .live(self.kernel)
                    .stream_source(stream)
                    .expect("the notebook made a cell for the stream"),
            };
            self.all.push((self.seq, source, self.stream_lines));
        }

        fn new_stream(&mut self) {
            use console_protocol::host::{HostEvent, OutputStream};
            let current = self.stream;
            self.stream = match current {
                OutputStream::Run(run) => OutputStream::Run(run),
                OutputStream::Startup => {
                    self.event(HostEvent::KernelHello {
                        level: KernelLevel::Full,
                        cwd: None,
                        wsl: None,
                    });
                    OutputStream::Background(1)
                }
                OutputStream::Background(burst) => OutputStream::Background(burst + 1),
            };
            if !matches!(self.stream, OutputStream::Run(_)) {
                self.stream_lines = 0;
            }
        }

        /// The connection breaks: what was handled is flushed; the reconnected host task
        /// carries out the acknowledgements reported meanwhile (the hub does), and the credit
        /// of the old connection is void; the new connection opens a new window.
        fn reconnect(&mut self) {
            let plan = self.notebook.host_disconnected(self.kernel, self.now);
            self.take(plan);
            while self.thread.flushing.is_some() {
                self.flush();
            }
            for effect in std::mem::take(&mut self.pending) {
                if let Effect::Host { request: HostRequest::Durable { .. }, .. } = effect {
                    self.notebook.durable_carried_out(self.kernel);
                }
            }
            assert_eq!(self.in_memory(), 0, "everything handled is written at the disconnect");
            let status = console_protocol::host::HostStatus {
                kernel_session: self.kernel,
                launched: true,
                next_seq: self.seq + 1,
                size: TerminalSize::new(80, 24).unwrap(),
                run: self.run,
                last_input_seq: 0,
            };
            let plan = self.notebook.host_connected(
                self.kernel,
                &status,
                console_protocol::host::V1_2,
                self.now,
            );
            self.take(plan);
            self.credit = console_protocol::host::DAEMON_UNFLUSHED_BUDGET;
            self.sent.clear();
            self.returned = 0;
        }

        fn apply(&mut self, op: &Op) {
            match *op {
                Op::Send { bytes, lines } => self.send(bytes, lines),
                Op::NewStream => self.new_stream(),
                Op::Flush => self.flush(),
                Op::Deliver => self.deliver(),
                Op::Tick => {
                    self.now.mono += Duration::from_secs(1);
                    self.tick_if_due();
                }
                Op::Reconnect => self.reconnect(),
            }
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        /// ADR-114 and its addendum: whatever the order in which the host sends, the store
        /// thread writes and commits, the flush thread finishes, and the daemon carries out what
        /// was reported, the host's credit never exceeds the window (credit returns only for
        /// what it spent, once), credit returns only for lines out of the daemon's memory, and
        /// an acknowledgement never precedes the commit that holds its lines and sequence
        /// number. A Raw kernel's run, and a Full kernel's start-up output and background
        /// bursts, whose new cells commit with credit that was not written yet; reconnects.
        #[test]
        fn credit_and_acknowledgements_hold_under_random_timings(
            full in proptest::bool::ANY,
            ops in proptest::collection::vec(op(), 1..160),
        ) {
            credit_case(if full { KernelLevel::Full } else { KernelLevel::Raw }, &ops);
        }
    }

    fn credit_case(level: KernelLevel, ops: &[Op]) {
        use console_protocol::host::{HostEvent, HostStatus, OutputStream};

        let dir = tempfile::tempdir().expect("a temporary directory");
        let mut store = Store::open(&dir.path().join("store")).expect("the store opens");
        let launch = LaunchSpec {
            env: ExecEnv::Host,
            program: "kernel".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level,
        };
        let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
        let surface = Surface::new(SurfaceId::new(), "Shell".into(), DocumentId::new(), profile.id)
            .expect("a valid surface");
        let mut txn = store.begin().unwrap();
        txn.put_profile(&profile).unwrap();
        txn.insert_surface(&surface).unwrap();
        txn.commit().unwrap();
        let mut notebook = crate::notebook::Notebook::new(crate::notebook::Tunables::default());
        notebook.profiles.insert(profile.id, profile);
        let (surface_id, document) = (surface.id, surface.document);
        notebook.documents.insert(document, Document::new(document, surface_id));
        notebook.surfaces.insert(surface_id, surface);

        let (done, reports) = mpsc::unbounded_channel();
        let (flushes, flush_jobs) = std::sync::mpsc::channel();
        let thread = StoreThread::new(store, &done, flushes);
        let now = crate::notebook::Now::current();
        let size = TerminalSize::new(80, 24).unwrap();
        let (info, plan) = notebook.start_kernel(surface_id, size, None, now).unwrap();
        let kernel = info.id;
        let run = notebook.live(kernel).raw_run();
        let stream = match (level, run) {
            (KernelLevel::Raw, Some(run)) => OutputStream::Run(run),
            (KernelLevel::Raw, None) => panic!("a Raw kernel has its run"),
            _ => OutputStream::Startup,
        };
        let mut model = CreditModel {
            thread,
            flush_jobs,
            reports,
            notebook,
            kernel,
            run: run.filter(|_| level == KernelLevel::Raw),
            stream,
            stream_lines: 0,
            now,
            credit: console_protocol::host::DAEMON_UNFLUSHED_BUDGET,
            sent: Vec::new(),
            returned: 0,
            all: Vec::new(),
            seq: 0,
            acked: 0,
            pending: Vec::new(),
        };
        model.take(plan);
        let status = HostStatus {
            kernel_session: kernel,
            launched: false,
            next_seq: 1,
            size,
            run: None,
            last_input_seq: 0,
        };
        let plan =
            model.notebook.host_connected(kernel, &status, console_protocol::host::V1_2, now);
        model.take(plan);
        if let OutputStream::Run(run) = stream {
            model.event(HostEvent::RunStarted {
                run,
                at: Timestamp(4),
                cwd: None,
                type_ahead_discarded: 0,
            });
        }
        model.flush();
        model.deliver();

        for op in ops {
            model.apply(op);
        }
        // Everything settles: every message is durable, acknowledged, and its credit is back.
        for _ in 0..16 {
            model.flush();
            model.deliver();
            model.apply(&Op::Tick);
        }
        model.flush();
        model.deliver();
        let spent: u64 = model.sent.iter().map(|(bytes, _)| bytes).sum();
        assert_eq!(model.returned, spent, "all credit back");
        assert_eq!(model.credit, console_protocol::host::DAEMON_UNFLUSHED_BUDGET);
        assert_eq!(model.acked, model.seq, "everything acknowledged");
        for (_, source, through) in &model.all {
            assert!(model.thread.store.output_size(*source).unwrap().lines >= *through);
        }
        assert_eq!(model.in_memory(), 0);
    }

    /// Kills and reaps the child when dropped, so a failing assertion leaves nothing running.
    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
