//! The store: one SQLite database, output chunk files, and a content-addressed blob directory
//! (spec §10.1).

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};

use console_domain::document::Document;
use console_domain::ids::{
    AssetId, CellId, DocumentId, ItemId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId,
    WorkspaceId,
};
use console_domain::kernel::Profile;
use console_domain::output::{OutputSize, OutputSource};
use console_domain::search::{SearchPage, SearchPosition, SearchQuery};
use console_domain::workspace::{Surface, View, Workspace, WorkspaceSettings};
use console_platform::fs::{
    RetryPolicy, create_private_dir_all, create_private_file, is_private, is_wsl_share,
    long_path_safe, publish_atomic, remove_file_retrying, retry_transient,
};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};

use crate::history::{self, HistoryEntry, HistoryQuery};
use crate::items::{self, AssetBytes, AssetUpload, PendingAsset, StoredAsset};
use crate::migrate::{MIGRATIONS, MigrationReport, migrate, unix_millis};
use crate::output::{
    self, Budgets, CHUNK_CACHE_BYTES, ChunkCache, LineRange, OutputWriter, StreamSize,
};
use crate::read::{self, KernelSessionRecord, StoredBatch};
use crate::search::{self, IndexError, IndexLimits, SearchWork};
use crate::txn::Txn;
use crate::{BlobId, Corruption, StoreError, db};
use sha2::Sha256;

/// Directory of the metadata database and the files SQLite creates next to it.
const DB_DIR: &str = "db";
/// File name of the metadata database under `db/`.
const DB_FILE: &str = "console.db";
/// Directory of published blobs, sharded by the first byte of the id.
const BLOBS_DIR: &str = "blobs";
/// Directory under `blobs/` and `output/` for files that are still being written.
const TEMP_DIR: &str = "tmp";
/// Directory under `blobs/` of the files of assets being received, made with the first one.
const UPLOADS_DIR: &str = "uploads";
/// Directory of output chunk files, sharded by the last byte of the run or cell ID.
const OUTPUT_DIR: &str = "output";
/// Directory of pre-migration database copies.
const BACKUPS_DIR: &str = "backups";
/// How many ids [`RecoveryReport::missing_sample`] holds at most.
const MISSING_SAMPLE: usize = 16;
/// Frames of the write-ahead log at which [`Store::checkpoint_if_due`] checkpoints
/// *(tunable)*: about 128 KiB of pages. A checkpoint writes each page it copies to its place in
/// the database file and flushes the file, so its cost grows with the pages it copies (up to
/// about 0.5 ms a page on the reference builder's volume, `docs/progress/bench.md`), and idle
/// indexing writes the log without waiting for the disk, so the checkpoint after it flushes the
/// log too. What it starts from is bounded by SQLite's own checkpoints inside commits
/// (`db::WAL_AUTOCHECKPOINT`).
pub(crate) const CHECKPOINT_FRAMES: u64 = 32;

/// The directories of a store, all absolute and long-path safe.
#[derive(Debug)]
pub(crate) struct Paths {
    pub(crate) root: PathBuf,
    pub(crate) db_dir: PathBuf,
    pub(crate) blobs: PathBuf,
    pub(crate) blob_temp: PathBuf,
    pub(crate) uploads: PathBuf,
    pub(crate) output: PathBuf,
    pub(crate) output_temp: PathBuf,
    pub(crate) backups: PathBuf,
}

/// What [`Store::open`] cleaned up (spec §10.2: "orphaned chunks are collected at startup").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Unfinished temporary files removed: a writer stopped before the rename.
    pub temps_removed: usize,
    /// Published blob files without a row removed: a writer stopped between publishing the
    /// file and committing the row, or between deleting the row and removing the file.
    pub orphans_removed: usize,
    /// Chunk files without a row removed: a transaction published a chunk and did not commit,
    /// or committed the deletion of output and stopped before removing its files.
    pub chunk_orphans_removed: usize,
    /// Files that should have been removed but could not be (for example still held by a
    /// scanner after all retries). They are harmless and are retried at the next open.
    pub leftover: usize,
    /// Number of blob rows whose file does not exist. The store never produces this state
    /// (spec §10.2); a non-zero count means files were removed from outside or a backup was
    /// restored that predates a deletion. Reading such a blob returns
    /// [`StoreError::BlobMissing`].
    pub missing: usize,
    /// The first few ids counted in `missing` (at most 16), for diagnostics. Bounded so that
    /// a store that lost all its files does not make `open` hold every id in memory.
    pub missing_sample: Vec<BlobId>,
    /// Chunk rows whose file does not exist. The store never produces this state (spec
    /// §10.2: "metadata never points to a missing chunk"); a non-zero count means files were
    /// removed from outside. Reading those lines returns [`StoreError::ChunkMissing`].
    pub chunks_missing: usize,
    /// Chunk files cut back to what their rows record: lines a writer wrote after its last
    /// commit before the process ended (never acknowledged; the session host resends them).
    pub tails_truncated: usize,
}

/// Points at which a test can stop an operation, as if the process had died there.
///
/// Not exported from the crate; `pub` only because the test-only `StoreError::Failpoint`
/// variant carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failpoint {
    /// `put_blob`: the temporary file is written, the rename has not happened.
    BeforeRename,
    /// `put_blob`: the file is published, the row is not committed.
    AfterPublish,
    /// `delete_blob`: the row deletion is committed, the file is still there.
    AfterRowDelete,
    /// `Store::write_output`, or the writing step of a publish (`Store::prepare_publish`,
    /// `Txn::publish`): a frame is appended in place to an open chunk, unflushed and unrecorded.
    ChunkAppended,
    /// A publish's first step: a new chunk's temporary file is written, the rename has not
    /// happened.
    ChunkBeforeRename,
    /// A publish's first step: a new chunk is under its final name, not opened again for
    /// appends, its rows not written.
    ChunkAfterRename,
    /// A publish's first step: opening a chunk again after its publish fails, as when a scanner
    /// holds it past every retry. Not a stop: the publish goes on without it.
    ChunkReopenFails,
    /// A publish's first step: lines written to a chunk that was removed since are read back
    /// and written to a new chunk under a temporary name, which is not published yet.
    ChunkReclaimed,
    /// `Txn::record` or `Txn::publish`: the chunk files are durable (published or flushed),
    /// their rows are not written.
    ChunkAfterPublish,
    /// `Txn::commit`: every row is written, the commit has not happened.
    BeforeCommit,
    /// `Txn::commit`: committed, the files of deleted output are still there.
    AfterCommit,
    /// A `Txn` operation failed and rolling back its savepoint fails too.
    UndoFails,
    /// `Store::index_output`: a piece is indexed or the index's segments are merged, the step's
    /// transaction is not committed.
    IndexStep,
}

/// The failpoint a test armed, if any; in other builds it never fires.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Failpoints {
    #[cfg(test)]
    pub(crate) armed: Option<Failpoint>,
}

impl Failpoints {
    /// Stops the operation at `at` when a test armed that failpoint; otherwise does nothing.
    pub(crate) fn check(self, at: Failpoint) -> Result<(), StoreError> {
        #[cfg(test)]
        if self.armed == Some(at) {
            return Err(StoreError::Failpoint(at));
        }
        let _ = at;
        Ok(())
    }
}

/// The durable store (spec §10.1): metadata in SQLite (WAL), output lines in chunk files with
/// a line index, assets as content-addressed files, and the rule that a row never refers to a
/// file that is not there (spec §10.2).
///
/// `Store` is `Send` but not `Sync`: it owns one connection and is used from one thread at a
/// time. Its methods block on file and database I/O, and may sleep briefly while retrying a
/// file that a scanner holds (spec §10.2); the daemon calls it off its I/O threads (spec §6.4).
///
/// A store has one owner. A second [`Store::open`] on the same root, from this or any other
/// process, fails with [`StoreError::Busy`] until the first is dropped.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
    paths: Paths,
    migration: MigrationReport,
    recovery: RecoveryReport,
    temp_counter: u64,
    failpoints: Failpoints,
    budgets: Budgets,
    /// The size below which a chunk takes more frames ([`output::OPEN_CHUNK_BYTES`]; smaller
    /// in tests, so that they reach new chunks quickly).
    open_chunk_bytes: u64,
    /// Recently read chunk files (spec §10.3 "shared cache"), used by [`Store::read_lines`].
    cache: RefCell<ChunkCache>,
    /// Segments the search index gained since a merge step last found nothing to do
    /// ([`Store::index_output`]).
    unmerged_segments: u32,
    /// The last merge step merged something: there may be more (at open: a merge an earlier
    /// process left unfinished).
    merging: bool,
    /// The uploads [`Store::open`] went on with, until the daemon takes them.
    resumed: Vec<AssetUpload>,
}

impl Store {
    /// Opens or creates the store under `root`: creates private directories, backs up and
    /// migrates the database, then removes temporary files and orphaned chunks and blobs, and
    /// counts rows whose file is missing (spec §10.2).
    ///
    /// Everything is kept in four subdirectories that the store creates user-only (spec
    /// §10.5): `db/`, `output/`, `blobs/`, and `backups/`. `root` itself is created user-only
    /// when it is missing and is otherwise left as it is, so its permissions do not matter: no
    /// file is ever created directly in it. If one of the subdirectories already exists and
    /// is accessible to anyone else, `open` fails with [`StoreError::NotPrivate`]; it neither
    /// repairs nor uses such a directory.
    ///
    /// The root is validated before anything is created: a root on the `\\wsl.localhost\`
    /// share, given directly or through a relative path, is refused with
    /// [`StoreError::WslLocation`] (spec §13.4), and a root that is not valid Unicode with
    /// [`StoreError::NonUnicodePath`].
    ///
    /// Fails with [`StoreError::Busy`] if another owner has the store open, and with
    /// [`StoreError::SchemaTooNew`] if the database was written by a newer build; in both
    /// cases the database and the files are left exactly as they were.
    pub fn open(root: &Path) -> Result<Store, StoreError> {
        let root = checked_root(root)?;
        let paths = Paths {
            db_dir: root.join(DB_DIR),
            blobs: root.join(BLOBS_DIR),
            blob_temp: root.join(BLOBS_DIR).join(TEMP_DIR),
            uploads: root.join(BLOBS_DIR).join(UPLOADS_DIR),
            output: root.join(OUTPUT_DIR),
            output_temp: root.join(OUTPUT_DIR).join(TEMP_DIR),
            backups: root.join(BACKUPS_DIR),
            root,
        };
        create_private_dir_all(&paths.root)?;
        for dir in [
            &paths.db_dir,
            &paths.blobs,
            &paths.blob_temp,
            &paths.output,
            &paths.output_temp,
            &paths.backups,
        ] {
            ensure_private_dir(dir)?;
        }

        let db_path = paths.db_dir.join(DB_FILE);
        if !db_path.exists() {
            // An empty file is a valid empty database. Creating it here makes it user-only
            // on unix, where SQLite would create it with the default mode and then gives its
            // write-ahead log and journal the mode of the database. On Windows those side
            // files inherit the DACL of `db/`, which is why the database has a directory of
            // its own.
            match create_private_file(&db_path) {
                Ok(file) => drop(file),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
        let supported = MIGRATIONS.last().map_or(0, |last| last.version);
        let mut conn = db::open_database(&db_path, supported)?;
        let migration = migrate(&mut conn, &paths.backups, MIGRATIONS)?;
        search::open_index(&mut conn)?;

        let mut store = Store {
            conn,
            paths,
            migration,
            recovery: RecoveryReport::default(),
            temp_counter: 0,
            failpoints: Failpoints::default(),
            budgets: Budgets::default(),
            open_chunk_bytes: output::OPEN_CHUNK_BYTES as u64,
            cache: RefCell::new(ChunkCache::new(CHUNK_CACHE_BYTES)),
            unmerged_segments: 0,
            merging: true,
            resumed: Vec::new(),
        };
        store.recovery = store.recover()?;
        store.resumed = store.resume_uploads()?;
        let recovery = &store.recovery;
        if recovery.missing == 0 && recovery.chunks_missing == 0 {
            tracing::debug!(
                temps_removed = recovery.temps_removed,
                orphans_removed = recovery.orphans_removed,
                chunk_orphans_removed = recovery.chunk_orphans_removed,
                tails_truncated = recovery.tails_truncated,
                leftover = recovery.leftover,
                "store opened"
            );
        } else {
            tracing::warn!(
                missing = recovery.missing,
                chunks_missing = recovery.chunks_missing,
                "store opened with rows whose files are missing"
            );
        }
        Ok(store)
    }

    /// The schema version of the open database (spec §10.2).
    pub fn schema_version(&self) -> Result<u32, StoreError> {
        db::schema_version(&self.conn)
    }

    /// The store root as an absolute path (`\\?\`-prefixed on Windows).
    pub fn root(&self) -> &Path {
        &self.paths.root
    }

    /// What the migration step of [`Store::open`] did.
    pub fn migration(&self) -> &MigrationReport {
        &self.migration
    }

    /// What the cleanup step of [`Store::open`] found and removed.
    pub fn recovery(&self) -> &RecoveryReport {
        &self.recovery
    }

    /// Starts a metadata transaction (see [`Txn`]). Dropping it without
    /// [`Txn::commit`] rolls it back.
    pub fn begin(&mut self) -> Result<Txn<'_>, StoreError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Ok(Txn::new(tx, &self.paths, self.failpoints, self.budgets))
    }

    /// The disk budgets that [`Txn::enforce_budgets`] keeps (spec §10.3); [`Budgets::DEFAULT`]
    /// until changed.
    pub fn budgets(&self) -> Budgets {
        self.budgets
    }

    /// Changes the disk budgets for transactions begun from now on (spec §10.3 *tunable*).
    pub fn set_budgets(&mut self, budgets: Budgets) {
        self.budgets = budgets;
    }

    /// The bytes of chunk files that the output of `document` holds, or the output of the
    /// whole store when `None`: what the budgets count (spec §10.3).
    pub fn output_disk_bytes(&self, document: Option<DocumentId>) -> Result<u64, StoreError> {
        output::disk_bytes(&self.conn, document)
    }

    /// Changes how many bytes of chunk files [`Store::read_lines`] keeps cached
    /// ([`CHUNK_CACHE_BYTES`] until changed; spec §10.3 *tunable*).
    pub fn set_chunk_cache_bytes(&mut self, bytes: usize) {
        self.cache.get_mut().set_budget(bytes);
    }

    /// Bytes of chunk files the read cache holds now.
    pub fn chunk_cache_held(&self) -> usize {
        self.cache.borrow().held()
    }

    /// Sets the size below which the chunks of writers created from now on take more frames
    /// ([`output::OPEN_CHUNK_BYTES`] until changed, *tunable*). For crash tests: a few KiB, so
    /// that a few lines start new chunks and a kill can land in a rollover or a rename.
    #[doc(hidden)]
    pub fn set_open_chunk_bytes(&mut self, bytes: u64) {
        self.open_chunk_bytes = bytes;
    }

    /// Every profile, in ID order.
    pub fn profiles(&self) -> Result<Vec<Profile>, StoreError> {
        read::profiles(&self.conn)
    }

    /// Every workspace, in ID order, with its views in sidebar order.
    pub fn workspaces(&self) -> Result<Vec<Workspace>, StoreError> {
        read::workspaces(&self.conn)
    }

    /// The views of a workspace in sidebar order, open and archived, with their panes' scroll
    /// anchors and follow modes.
    pub fn views(&self, workspace: WorkspaceId) -> Result<Vec<View>, StoreError> {
        read::views(&self.conn, workspace)
    }

    /// Every surface, in ID order (spec §2.2: surfaces are not owned by workspaces).
    pub fn surfaces(&self) -> Result<Vec<Surface>, StoreError> {
        read::surfaces(&self.conn)
    }

    /// The surfaces being deleted, in ID order: each goes once its kernels have ended
    /// ([`Txn::mark_surface_deleting`](crate::Txn::mark_surface_deleting), spec §3.10).
    pub fn deleting_surfaces(&self) -> Result<Vec<SurfaceId>, StoreError> {
        let mut statement =
            self.conn.prepare_cached("SELECT surface FROM surface_deletions ORDER BY surface")?;
        let rows = statement.query_map([], |row| row.get::<_, [u8; 16]>(0))?;
        let mut surfaces = Vec::new();
        for row in rows {
            let bytes = row?;
            let id = SurfaceId::from_bytes(&bytes)
                .map_err(|err| StoreError::invalid("surface deletion", err))?;
            surfaces.push(id);
        }
        Ok(surfaces)
    }

    /// Every kernel session record, in creation order.
    pub fn kernel_sessions(&self) -> Result<Vec<KernelSessionRecord>, StoreError> {
        read::kernel_sessions(&self.conn)
    }

    /// The settings of the workspaces whose settings differ from the defaults, in workspace ID
    /// order (spec §10.6; [`Txn::put_workspace_settings`](crate::Txn::put_workspace_settings)).
    /// A workspace without a record has the defaults at revision 0.
    pub fn workspace_settings(&self) -> Result<Vec<WorkspaceSettings>, StoreError> {
        read::workspace_settings(&self.conn)
    }

    /// The detection IDs of the detected profiles (`host:pwsh`), by profile, in profile ID order
    /// ([`Txn::set_profile_detected`](crate::Txn::set_profile_detected)).
    pub fn profile_detections(&self) -> Result<Vec<(ProfileId, String)>, StoreError> {
        read::profile_detections(&self.conn)
    }

    /// The default profile, if one is set (spec §10.6).
    pub fn default_profile(&self) -> Result<Option<ProfileId>, StoreError> {
        read::default_profile(&self.conn)
    }

    /// The stored run batches, each with its runs still stored in the order they were queued
    /// ([`Txn::insert_batch`](crate::Txn::insert_batch)).
    pub fn run_batches(&self) -> Result<Vec<StoredBatch>, StoreError> {
        read::run_batches(&self.conn)
    }

    /// The burst number of an output cell's stream; `None` when it has none (startup output,
    /// or a cell stored before schema version 3).
    pub fn output_burst(&self, cell: CellId) -> Result<Option<u64>, StoreError> {
        crate::output::burst(&self.conn, cell)
    }

    /// The host protocol's acknowledged `through_seq` of a kernel session: everything up to
    /// it is in this store (C-2.0 host protocol, spec §10.4).
    pub fn acked_seq(&self, kernel: KernelSessionId) -> Result<u64, StoreError> {
        read::acked_seq(&self.conn, kernel)
    }

    /// A pane's input draft; `None` when it has none.
    pub fn pane_draft(&self, pane: PaneId) -> Result<Option<String>, StoreError> {
        read::pane_draft(&self.conn, pane)
    }

    /// A document with its cells in order and all its runs, checked as a snapshot
    /// (`Document::from_snapshot`) at the stored sequence number (spec §7.4 kind 1).
    pub fn document(&self, id: DocumentId) -> Result<Document, StoreError> {
        read::document(&self.conn, id)
    }

    /// The stored size of an output stream (spec §7.4).
    pub fn output_size(&self, source: OutputSource) -> Result<OutputSize, StoreError> {
        output::size(&self.conn, source)
    }

    /// The stored size of an output stream with the width of its open logical line: where a
    /// daemon that continues the stream starts counting ([`StreamSize`]).
    pub fn stream_size(&self, source: OutputSource) -> Result<StreamSize, StoreError> {
        output::stream_size(&self.conn, source)
    }

    /// Console's command history, newest first, filtered by `query` (spec §3.3).
    pub fn history(&self, query: &HistoryQuery) -> Result<Vec<HistoryEntry>, StoreError> {
        history::query(&self.conn, query)
    }

    /// One page of the history for a client's query, every filter applied by SQLite
    /// ([`history::HistoryPageQuery`]), newest first.
    pub fn history_page(
        &self,
        query: &history::HistoryPageQuery,
    ) -> Result<Vec<HistoryEntry>, StoreError> {
        history::page(&self.conn, query)
    }

    /// The operations answered at `since` or later, oldest first: what a daemon that starts
    /// remembers of the idempotency window (spec §7.5, [`crate::operations`]).
    pub fn operations(
        &self,
        since: console_domain::time::Timestamp,
    ) -> Result<Vec<crate::OperationRecord>, StoreError> {
        crate::operations::load(&self.conn, since)
    }

    /// The history entry of `run`, if the history still holds it.
    pub fn history_entry(&self, run: RunId) -> Result<Option<HistoryEntry>, StoreError> {
        history::entry(&self.conn, run)
    }

    /// A writer that appends to the stream of a stored run or output-holding cell (spec
    /// §10.2). Refused with [`StoreError::OutputClosed`] once the stream is sealed.
    pub fn output_writer(&self, source: OutputSource) -> Result<OutputWriter, StoreError> {
        output::writer(&self.conn, source, self.open_chunk_bytes)
    }

    /// Writes the lines `writer` holds in memory to its stream's chunk file, neither flushed
    /// nor recorded (spec §10.2, ADR-114; the write path in [`crate::output`]): they leave
    /// memory now and become durable with the next [`Txn::publish`] of the same writer that
    /// commits. The daemon returns their output credit after this and acknowledges them only
    /// after that commit. A crash before it loses nothing that was acknowledged.
    pub fn write_output(&self, writer: &mut OutputWriter) -> Result<(), StoreError> {
        writer.write(&self.paths.output_temp, self.failpoints)
    }

    /// Step 1 of a publish (the write path in [`crate::output`]): writes the lines `writer`
    /// holds in memory, publishes every chunk it started since the last commit under its final
    /// name (durable), and returns the publication of every line it has written: `None` when
    /// every line it holds is recorded already. Then
    /// [`Publication::make_durable`](crate::output::Publication::make_durable) flushes the
    /// frames appended in place, on any thread, and [`Txn::record`] records the result. The
    /// writer may take and write more lines meanwhile; the publication records only those
    /// written now.
    ///
    /// Refused with [`StoreError::OutputClosed`] and [`StoreError::StaleWriter`] as
    /// [`Txn::publish`] is. On any error what the writer wrote, flushed, or published stays so
    /// (as after a crash), and its next publication records it.
    pub fn prepare_publish(
        &self,
        writer: &mut OutputWriter,
    ) -> Result<Option<output::Publication>, StoreError> {
        output::prepare(
            &self.conn,
            &self.paths.output,
            &self.paths.output_temp,
            self.failpoints,
            writer,
        )
    }

    /// Reads the lines of `range` that the stream still holds (spec §7.4 kind 2: fetched by
    /// range, never pushed). The range is clipped to the kept lines; only the chunks that
    /// overlap it are read, through a cache of recently read chunk files bounded in bytes
    /// (spec §10.3, [`Store::set_chunk_cache_bytes`]). The caller bounds the range: the result
    /// holds every line of it.
    pub fn read_lines(
        &self,
        source: OutputSource,
        range: Range<u64>,
    ) -> Result<LineRange, StoreError> {
        let mut cache = self.cache.borrow_mut();
        output::read_lines(&self.conn, &self.paths.output, &mut cache, source, range)
    }

    /// One page of a search of output (spec §3.8, F-019; client.md "Search"): the matches of
    /// `query` in the lines the streams of `sources` still hold (each source with the cell its
    /// matches are in), after `after`, in the order of [`SearchPosition`], at most
    /// [`page_limit`](console_domain::search::page_limit)`(limit)`. It reads the chunk files
    /// the search index points it to, outside the read cache, and finds exactly what a search
    /// of each whole logical line finds. Removed output is never read (spec §10.5); a source
    /// without a stream is passed over. The page ends early, with `next`, once it has cost
    /// `work`. An invalid query is [`StoreError::Invalid`].
    pub fn search(
        &self,
        query: &SearchQuery,
        sources: &[(CellId, OutputSource)],
        after: Option<SearchPosition>,
        limit: u32,
        work: SearchWork,
    ) -> Result<SearchPage, StoreError> {
        search::search(&self.conn, &self.paths.output, query, sources, after, limit, work)
    }

    /// One step of indexing output for search (`crate::search`): pieces of the newest output
    /// that waits, within `limits`, in one transaction committed without waiting for the disk
    /// (`synchronous = NORMAL`; a crash may lose it, which leaves its output waiting). The
    /// index is kept within its share of the total budget
    /// ([`INDEX_SHARE_PERCENT`](crate::INDEX_SHARE_PERCENT)): the oldest output is left out of
    /// it, and indexed again once there is room. Returns whether more waits. The daemon calls
    /// it while it is idle; searches are exact whether or not what they read is indexed, only
    /// slower without. A step may take the store past its total budget, which counts the
    /// index: see [`Store::over_total_budget`].
    ///
    /// A failed step is rolled back ([`IndexError::Step`]): the caller stops indexing. Only a
    /// connection that cannot return to full durability afterwards ([`IndexError::Durability`])
    /// is a failure of the store.
    ///
    /// Each step that indexes writes a new segment of the full-text index; segments are merged
    /// in steps of their own (`crate::search`): once enough segments wait to be merged, and for
    /// as long as there is merge work, a step merges at most a bounded number of pages instead
    /// of indexing, so that no level of the index grows to a merge of all its segments at once.
    /// Either way a step's cost is bounded, by `limits` or by that number of pages.
    pub fn index_output(&mut self, limits: IndexLimits) -> Result<bool, IndexError> {
        if self.merge_due() {
            let merged = self.without_waiting_for_the_disk(|store| {
                search::merge_step(&mut store.conn, store.failpoints)
            })?;
            self.merging = merged;
            if merged {
                return Ok(true);
            }
            self.unmerged_segments = 0;
        }
        let total = self.budgets.total;
        let step = self.without_waiting_for_the_disk(|store| {
            search::index_step(
                &mut store.conn,
                &store.paths.output,
                store.cache.get_mut(),
                limits,
                total,
                store.failpoints,
            )
        })?;
        if step.is_some() {
            self.unmerged_segments += 1;
        }
        Ok(step.unwrap_or(false) || self.merge_due())
    }

    /// Whether a merge step is due: a merge goes on, or enough new segments wait for one
    /// (`search::MERGE_AFTER_SEGMENTS`: FTS5 merges no fewer).
    fn merge_due(&self) -> bool {
        self.merging || self.unmerged_segments >= search::MERGE_AFTER_SEGMENTS
    }

    /// Runs `step` with `synchronous = NORMAL`, then sets the connection back to `FULL`.
    fn without_waiting_for_the_disk<T>(
        &mut self,
        step: impl FnOnce(&mut Self) -> Result<T, StoreError>,
    ) -> Result<T, IndexError> {
        self.conn
            .pragma_update(None, "synchronous", "NORMAL")
            .map_err(|error| IndexError::Step(error.into()))?;
        let stepped = step(self);
        let restored = self.conn.pragma_update(None, "synchronous", "FULL");
        match (stepped, restored) {
            (_, Err(error)) => Err(IndexError::Durability(error.into())),
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), Ok(())) => Err(IndexError::Step(error)),
        }
    }

    /// Checkpoints the write-ahead log when it holds `CHECKPOINT_FRAMES` (32) frames or more
    /// that are not in the database file yet: copies them there, flushes it, and lets the next
    /// commit start the log again (`PRAGMA wal_checkpoint(PASSIVE)`). Returns whether it did.
    ///
    /// The daemon calls it while it is idle, so that a checkpoint is a step of its own, apart
    /// from the steps of indexing. The threshold only says when one is worth it: it copies
    /// every frame the log holds, so what bounds its cost is how far the log grew before. The
    /// daemon calls it after every step of indexing, so there it copies fewer than 32 frames
    /// and one step's; while the store is not idle (a session prints), SQLite checkpoints inside
    /// the commit that takes the log to 256 frames (`db::WAL_AUTOCHECKPOINT`), so the first
    /// checkpoint after that copies fewer than 256 frames and one commit's. A checkpoint changes
    /// no data: one that fails leaves the log as it was, as durable, for the next.
    pub fn checkpoint_if_due(&mut self) -> Result<bool, StoreError> {
        if self.wal_frames()? < CHECKPOINT_FRAMES {
            return Ok(false);
        }
        // The store's connection holds the database exclusively, so a passive checkpoint
        // copies every frame; one that copied fewer would only leave them for the next.
        self.conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
        Ok(true)
    }

    /// Frames of the write-ahead log not checkpointed into the database file yet: what the next
    /// [`Store::checkpoint_if_due`] weighs. For reports and tests.
    pub fn wal_frames(&self) -> Result<u64, StoreError> {
        let (log, checkpointed): (i64, i64) =
            self.conn.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
                Ok((row.get(1)?, row.get(2)?))
            })?;
        Ok(u64::try_from(log - checkpointed).unwrap_or(0))
    }

    /// Whether the store holds more than its total budget for output: its chunk files and its
    /// search index, up to the index's share (spec §10.3; `crate::search`, "Disk"). Indexing
    /// ([`Store::index_output`]) can take it there: the caller then removes the oldest output
    /// with [`Txn::enforce_budgets`](crate::Txn::enforce_budgets), durably, as after a publish.
    /// Two indexed reads.
    pub fn over_total_budget(&self) -> Result<bool, StoreError> {
        Ok(output::held(&self.conn, self.budgets.total)? > self.budgets.total)
    }

    /// What the search index takes in the database, measured page by page (`dbstat`). It reads
    /// every page of the index: for reports and tests.
    pub fn search_index_disk_bytes(&self) -> Result<u64, StoreError> {
        search::index_disk_bytes(&self.conn)
    }

    /// What the search index is counted at against the total budget (an estimate per indexed
    /// row, kept with the rows; `crate::search`, "Disk").
    pub fn search_index_bytes(&self) -> Result<u64, StoreError> {
        search::index_estimate_bytes(&self.conn)
    }

    /// Publishes `bytes` as a content-addressed file, then records it in the same call:
    /// file first, row second (spec §10.2). Idempotent for identical content.
    ///
    /// When this returns `Ok`, both the file and the row are on stable storage. If it fails
    /// or the process dies part-way, the worst outcome is a file without a row, which the
    /// next [`Store::open`] removes.
    pub fn put_blob(&mut self, bytes: &[u8]) -> Result<BlobId, StoreError> {
        let id = BlobId::of(bytes);
        let path = self.blob_path(&id);
        let recorded = self.blob_len(&id)?;
        if let Some(size) = recorded {
            // Identical content is already recorded, so its file is in place, unless something
            // outside the store removed or truncated it. In that case publish it again.
            match std::fs::metadata(&path) {
                Ok(meta) if meta.len() == size => return Ok(id),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::io("stat", &path, err)),
            }
            tracing::warn!(blob = %id, "recorded blob file was missing or truncated; rewriting");
        }

        if let Some(shard) = path.parent() {
            create_private_dir_all(shard)?;
        }
        let temp = self.next_temp_path();
        if let Err(err) = write_new_file(&temp, bytes) {
            // Best effort; the original error is the one worth reporting.
            let _ = remove_file_retrying(&temp);
            return Err(err);
        }
        self.failpoints.check(Failpoint::BeforeRename)?;
        if let Err(err) = publish_atomic(&temp, &path) {
            let _ = remove_file_retrying(&temp);
            return Err(err.into());
        }
        self.failpoints.check(Failpoint::AfterPublish)?;

        if recorded.is_none() {
            // `synchronous = FULL`: the row is durable when this returns. The size fits: a
            // slice never exceeds `isize::MAX` bytes.
            self.conn.execute(
                "INSERT INTO blobs (id, size, created_at_ms) VALUES (?1, ?2, ?3)",
                (id.as_bytes().as_slice(), bytes.len() as i64, unix_millis()),
            )?;
        }
        Ok(id)
    }

    /// Reads a blob back. `Ok(None)` means no such blob is recorded.
    ///
    /// The file's size is compared with the recorded length before anything is read, and at
    /// most the recorded number of bytes is read, so a file that was swapped for a larger one
    /// costs no memory. The bytes are then checked against the id itself: the result is
    /// always exactly what was stored. A recorded blob whose file is gone is
    /// [`StoreError::BlobMissing`]; a file that does not match is [`StoreError::BlobCorrupt`].
    pub fn get_blob(&self, id: &BlobId) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(size) = self.blob_len(id)? else {
            return Ok(None);
        };
        let path = self.blob_path(id);
        let opened = retry_transient(&RetryPolicy::DEFAULT, || {
            let file = File::open(&path)?;
            let len = file.metadata()?.len();
            Ok((file, len))
        });
        let (file, on_disk) = match opened {
            Ok(opened) => opened,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::BlobMissing { id: *id });
            }
            Err(err) => return Err(StoreError::io("open", &path, err)),
        };
        let wrong_length = |actual: u64| StoreError::BlobCorrupt {
            id: *id,
            reason: Corruption::Length { expected: size, actual },
        };
        if on_disk != size {
            return Err(wrong_length(on_disk));
        }
        let capacity = usize::try_from(size)
            .map_err(|_| StoreError::io("read", &path, io::ErrorKind::FileTooLarge.into()))?;
        let mut bytes = Vec::with_capacity(capacity);
        file.take(size)
            .read_to_end(&mut bytes)
            .map_err(|err| StoreError::io("read", &path, err))?;
        if bytes.len() as u64 != size {
            // The file shrank between the size check and the read.
            return Err(wrong_length(bytes.len() as u64));
        }
        if BlobId::of(&bytes) != *id {
            return Err(StoreError::BlobCorrupt { id: *id, reason: Corruption::Hash });
        }
        Ok(Some(bytes))
    }

    /// The recorded size of a blob in bytes, or `None` if it is not recorded. Does not touch
    /// the file.
    pub fn blob_len(&self, id: &BlobId) -> Result<Option<u64>, StoreError> {
        let size: Option<i64> = self
            .conn
            .prepare_cached("SELECT size FROM blobs WHERE id = ?1")?
            .query_row([id.as_bytes().as_slice()], |row| row.get(0))
            .optional()?;
        // The schema's CHECK keeps sizes non-negative.
        Ok(size.map(|size| size.max(0) as u64))
    }

    /// Deletes a blob: row first, file second (spec §10.2). Returns whether a row existed.
    ///
    /// The row deletion is durable before the file is touched, so a crash in between leaves
    /// an unreferenced file for the next [`Store::open`] to remove, never a row without its
    /// file. The file is removed even when no row existed, which makes a failed delete safe
    /// to repeat. An error means the row is gone but the file could not be removed.
    pub fn delete_blob(&mut self, id: &BlobId) -> Result<bool, StoreError> {
        let deleted =
            self.conn.execute("DELETE FROM blobs WHERE id = ?1", [id.as_bytes().as_slice()])?;
        self.failpoints.check(Failpoint::AfterRowDelete)?;
        remove_file_retrying(&self.blob_path(id))?;
        Ok(deleted > 0)
    }

    /// `blobs/<first byte as 2 hex>/<64 hex>`.
    fn blob_path(&self, id: &BlobId) -> PathBuf {
        let hex = id.to_hex();
        self.paths.blobs.join(&hex[..2]).join(hex)
    }

    fn next_temp_path(&mut self) -> PathBuf {
        self.temp_counter += 1;
        // The store has one owner and empties this directory at open, so the process id and a
        // counter are unique; the clock guards against a file the sweep could not remove.
        self.paths.blob_temp.join(format!(
            "{:x}-{:x}-{:x}.tmp",
            std::process::id(),
            self.temp_counter,
            unix_millis()
        ))
    }

    /// Startup cleanup (spec §10.2): removes unfinished temporary files, and published chunk
    /// and blob files that no row refers to; counts rows whose file is missing.
    ///
    /// Safe because the store has a single owner: nothing else can be between "file
    /// published" and "row committed" while this runs.
    fn recover(&self) -> Result<RecoveryReport, StoreError> {
        let mut report = RecoveryReport::default();
        let paths = &self.paths;

        // Everything in the temp directories belongs to a writer that no longer exists.
        for temp in [&paths.blob_temp, &paths.output_temp] {
            for entry in read_dir(temp)? {
                remove_garbage(&entry, &mut report.temps_removed, &mut report.leftover);
            }
        }
        // So does an unfinished backup, and an unfinished restore.
        for entry in read_dir(&paths.backups)? {
            let name = entry.file_name().and_then(|name| name.to_str()).unwrap_or_default();
            if name.starts_with("console-v") && name.ends_with(".db.tmp") {
                remove_garbage(&entry, &mut report.temps_removed, &mut report.leftover);
            }
        }
        let unfinished_restore = paths.db_dir.join(format!("{DB_FILE}.restore.tmp"));
        if unfinished_restore.exists() {
            remove_garbage(&unfinished_restore, &mut report.temps_removed, &mut report.leftover);
        }

        self.recover_chunks(&mut report)?;
        report.tails_truncated = output::truncate_tails(&self.conn, &self.paths.output)?;
        self.recover_blobs(&mut report)?;
        Ok(report)
    }

    /// Goes on with the uploads `asset_uploads` records for live kernel sessions (module
    /// [`crate::items`]): each file cut back to its recorded bytes and hashed again. A row of a
    /// session no longer live, or whose file is missing or shorter, goes with its file; a file
    /// without its row goes.
    fn resume_uploads(&mut self) -> Result<Vec<AssetUpload>, StoreError> {
        let recorded = items::uploads(&self.conn)?;
        let mut resumed = Vec::new();
        let mut gone = Vec::new();
        for (pending, live) in recorded {
            let path = self.paths.uploads.join(items::upload_name(pending.id));
            if !live {
                gone.push(pending.id);
                continue;
            }
            let id = pending.id;
            match items::reopen_upload(path, pending) {
                Ok(upload) => resumed.push(upload),
                Err(error) => {
                    tracing::warn!(%error, "an unfinished asset could not be resumed; it is given up");
                    gone.push(id);
                }
            }
        }
        if !gone.is_empty() {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for asset in &gone {
                items::forget_upload(&tx, *asset)?;
            }
            tx.commit()?;
        }
        if self.paths.uploads.is_dir() {
            let kept: HashSet<String> =
                resumed.iter().map(|upload| items::upload_name(upload.asset())).collect();
            for file in read_dir(&self.paths.uploads)? {
                let name = file.file_name().and_then(OsStr::to_str).unwrap_or_default();
                if !kept.contains(name) {
                    remove_garbage(
                        &file,
                        &mut self.recovery.temps_removed,
                        &mut self.recovery.leftover,
                    );
                }
            }
        }
        Ok(resumed)
    }

    /// Removes chunk files without a row and counts chunk rows without a file.
    ///
    /// One pass over the shard directories looks up each file's row (an indexed query, so
    /// memory is bounded by one directory listing). Every row has a distinct file name, so
    /// when the files that have a row are as many as the rows, no row lacks its file; only
    /// otherwise are the rows walked to count the missing ones.
    fn recover_chunks(&self, report: &mut RecoveryReport) -> Result<(), StoreError> {
        let lookup = |column: &str| {
            self.conn.prepare(&format!(
                "SELECT 1 FROM output_chunks c JOIN output_streams s ON s.id = c.stream \
                 WHERE s.{column} = ?1 AND c.seq = ?2"
            ))
        };
        let (mut run_has_row, mut cell_has_row) = (lookup("run")?, lookup("cell")?);
        let mut matched = 0u64;
        for shard in read_dir(&self.paths.output)? {
            let Some(shard_name) = shard.file_name().and_then(OsStr::to_str) else { continue };
            if shard_name == TEMP_DIR || !shard.is_dir() {
                continue;
            }
            for file in read_dir(&shard)? {
                let parsed = file
                    .file_name()
                    .and_then(OsStr::to_str)
                    .and_then(output::parse_file_name)
                    .filter(|(source, _)| output::shard_of(*source) == shard_name);
                let Some((source, seq)) = parsed else {
                    tracing::debug!(file = %file.display(), "ignoring unknown file in output store");
                    continue;
                };
                let has_row = match source {
                    OutputSource::Run(_) => &mut run_has_row,
                    OutputSource::Cell(_) => &mut cell_has_row,
                };
                let found = has_row
                    .query_row(params![output::source_key(source), seq], |_| Ok(()))
                    .optional()?
                    .is_some();
                if found {
                    matched += 1;
                } else {
                    remove_garbage(&file, &mut report.chunk_orphans_removed, &mut report.leftover);
                }
            }
        }
        let rows: u64 =
            self.conn.query_row("SELECT count(*) FROM output_chunks", [], |row| row.get(0))?;
        if matched != rows {
            let mut statement = self.conn.prepare(
                "SELECT s.run, s.cell, c.seq FROM output_chunks c \
                 JOIN output_streams s ON s.id = c.stream",
            )?;
            let mut all = statement.query([])?;
            while let Some(row) = all.next()? {
                let run: Option<[u8; 16]> = row.get(0)?;
                let cell: Option<[u8; 16]> = row.get(1)?;
                let seq: u64 = row.get(2)?;
                let source = match (run, cell) {
                    (Some(run), _) => console_domain::ids::RunId::from_bytes(&run)
                        .map(OutputSource::Run)
                        .map_err(|e| StoreError::corrupt("output stream", e))?,
                    (None, Some(cell)) => console_domain::ids::CellId::from_bytes(&cell)
                        .map(OutputSource::Cell)
                        .map_err(|e| StoreError::corrupt("output stream", e))?,
                    (None, None) => return Err(StoreError::corrupt("output stream", "no source")),
                };
                if !output::chunk_path(&self.paths.output, source, seq).is_file() {
                    report.chunks_missing += 1;
                }
            }
        }
        Ok(())
    }

    /// Removes blob files without a row and counts blob rows without a file.
    ///
    /// Files and rows are compared one shard at a time, so memory is bounded by the largest
    /// shard: one directory listing and one set of ids, about 1/256 of the blobs because
    /// SHA-256 spreads ids evenly over the 256 shards. Nothing proportional to the whole
    /// store is held.
    fn recover_blobs(&self, report: &mut RecoveryReport) -> Result<(), StoreError> {
        let blobs = &self.paths.blobs;
        // At most 256 shard directories, `tmp`, and whatever the store did not create.
        let existing: HashSet<OsString> = read_dir(blobs)?
            .iter()
            .filter_map(|entry| entry.file_name())
            .map(OsStr::to_os_string)
            .collect();
        // Rows of one shard, in key order. BLOBs compare bytewise with a shorter prefix
        // first, so the one-byte bounds select exactly the ids that start with that byte.
        let mut rows_of_shard =
            self.conn.prepare("SELECT id FROM blobs WHERE id >= ?1 AND id < ?2")?;
        for first in 0..=u8::MAX {
            let shard_name = format!("{first:02x}");
            let shard = blobs.join(&shard_name);

            // Files of this shard that are named like one of its blobs.
            let mut on_disk: HashSet<BlobId> = HashSet::new();
            if existing.contains(OsStr::new(&shard_name)) && shard.is_dir() {
                for file in read_dir(&shard)? {
                    let id = file
                        .file_name()
                        .and_then(|name| name.to_str())
                        .filter(|name| name.starts_with(&shard_name))
                        .and_then(|name| name.parse::<BlobId>().ok());
                    match id {
                        Some(id) => {
                            on_disk.insert(id);
                        }
                        None => {
                            tracing::debug!(file = %file.display(), "ignoring unknown file in blob store");
                        }
                    }
                }
            }

            // Every row of the shard takes its file out of the set, or is missing one.
            let lower = [first];
            // Above every 32-byte id that starts with 0xff.
            let upper = match first.checked_add(1) {
                Some(next) => vec![next],
                None => vec![u8::MAX; BlobId::LEN + 1],
            };
            let mut rows = rows_of_shard.query((lower.as_slice(), upper.as_slice()))?;
            while let Some(row) = rows.next()? {
                let id = BlobId::from_bytes(row.get::<_, [u8; BlobId::LEN]>(0)?);
                if !on_disk.remove(&id) {
                    report.missing += 1;
                    if report.missing_sample.len() < MISSING_SAMPLE {
                        report.missing_sample.push(id);
                    }
                }
            }
            // What is left has no row: orphans.
            for id in on_disk {
                let orphan = self.blob_path(&id);
                remove_garbage(&orphan, &mut report.orphans_removed, &mut report.leftover);
            }
        }
        Ok(())
    }
}

/// Typed output items and their assets (schema v8, [`crate::items`]).
impl Store {
    /// Starts receiving the asset `pending` names (nothing received yet): its upload file, which
    /// [`Store::append_asset`] fills and [`Txn::insert_asset`](crate::Txn::insert_asset)
    /// publishes, or [`AssetUpload::discard`] removes. A file left of an earlier upload of the
    /// same ID is replaced.
    pub fn begin_asset(&mut self, pending: PendingAsset) -> Result<AssetUpload, StoreError> {
        ensure_private_dir(&self.paths.uploads)?;
        let path = self.paths.uploads.join(items::upload_name(pending.id));
        remove_file_retrying(&path)?;
        let file = create_private_file(&path)?;
        Ok(AssetUpload {
            pending: PendingAsset { received: 0, ..pending },
            written: 0,
            path,
            file: Some(file),
            hasher: <Sha256 as sha2::Digest>::new(),
        })
    }

    /// Writes the next part of an upload. Refused when it would go past the asset's size.
    pub fn append_asset(&self, upload: &mut AssetUpload, data: &[u8]) -> Result<(), StoreError> {
        let end = upload.written.saturating_add(data.len() as u64);
        if end > upload.pending.size {
            return Err(StoreError::invalid("asset", "a part past the asset's size"));
        }
        let Some(file) = upload.file.as_mut() else {
            return Err(StoreError::invalid("asset", "the upload is closed"));
        };
        file.write_all(data).map_err(|err| StoreError::io("write", &upload.path, err))?;
        sha2::Digest::update(&mut upload.hasher, data);
        upload.written = end;
        Ok(())
    }

    /// Flushes what was written to an upload, so that [`Txn::record_upload`](crate::Txn::record_upload)
    /// may record it. Returns whether there was anything to flush.
    pub fn sync_asset(&self, upload: &mut AssetUpload) -> Result<bool, StoreError> {
        if upload.is_synced() {
            return Ok(false);
        }
        let Some(file) = upload.file.as_ref() else {
            return Err(StoreError::invalid("asset", "the upload is closed"));
        };
        file.sync_data().map_err(|err| StoreError::io("flush", &upload.path, err))?;
        upload.pending.received = upload.written;
        Ok(true)
    }

    /// What [`Store::open`] went on with of the uploads it found ([`crate::items`]), until
    /// [`Store::take_resumed_uploads`] hands them over.
    pub fn resumed_uploads(&self) -> Vec<PendingAsset> {
        self.resumed.iter().map(|upload| upload.pending.clone()).collect()
    }

    /// The uploads [`Store::open`] went on with, for the one who receives their next parts.
    pub fn take_resumed_uploads(&mut self) -> Vec<AssetUpload> {
        std::mem::take(&mut self.resumed)
    }

    /// The bytes of every item's content (payload and whole fallback text), with its document:
    /// what counts against the asset quotas of documents (client.md "Asset quotas").
    pub fn item_sizes(&self) -> Result<Vec<(ItemId, DocumentId, u64)>, StoreError> {
        items::item_sizes(&self.conn)
    }

    /// An item's payload and whole fallback text; `None` for an item the store does not hold.
    pub fn item_content(&self, item: ItemId) -> Result<Option<(String, String)>, StoreError> {
        items::item_content(&self.conn, item)
    }

    /// Up to `max` bytes of `asset` from `offset` (fewer at its end), with its size; `None` for
    /// an asset the store does not hold (never recorded, or removed for a quota).
    pub fn read_asset(
        &self,
        asset: AssetId,
        offset: u64,
        max: usize,
    ) -> Result<Option<AssetBytes>, StoreError> {
        items::read_asset(&self.conn, &self.paths, asset, offset, max)
    }

    /// Every asset the store holds.
    pub fn assets(&self) -> Result<Vec<StoredAsset>, StoreError> {
        items::assets(&self.conn)
    }
}

/// Makes `root` absolute and checks everything that can be checked without creating
/// anything: not inside WSL (spec §13.4), and valid Unicode, which SQLite needs.
///
/// The WSL check runs on the absolute path, so a relative root resolved against a current
/// directory on the `\\wsl.localhost\` share is caught too. Making a path absolute only
/// consults the process's current directory; it does not access the path.
fn checked_root(root: &Path) -> Result<PathBuf, StoreError> {
    // One absolute, long-path-safe root, so every derived path works beyond MAX_PATH.
    let absolute = long_path_safe(root)?;
    if is_wsl_share(&absolute) {
        return Err(StoreError::WslLocation { path: absolute });
    }
    if absolute.to_str().is_none() {
        return Err(StoreError::NonUnicodePath { path: absolute });
    }
    Ok(absolute)
}

/// Creates `dir` user-only, or verifies that it already is (spec §10.5). A directory that
/// exists and is accessible to others is refused: the store neither repairs nor uses it.
fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    create_private_dir_all(dir)?;
    if is_private(dir)? { Ok(()) } else { Err(StoreError::NotPrivate { path: dir.to_path_buf() }) }
}

/// Creates `path` as a new user-only file containing `bytes`. Flushing is left to
/// `publish_atomic`, which does it once, right before the rename.
fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let mut file = create_private_file(path)?;
    file.write_all(bytes).map_err(|err| StoreError::io("write", path, err))
}

/// Lists the entries of `dir` as full paths.
fn read_dir(dir: &Path) -> Result<Vec<PathBuf>, StoreError> {
    let list = || -> io::Result<Vec<PathBuf>> {
        std::fs::read_dir(dir)?.map(|entry| entry.map(|entry| entry.path())).collect()
    };
    list().map_err(|err| StoreError::io("list", dir, err))
}

/// Removes a file nobody refers to. Failing to remove garbage is not an error: the file is
/// harmless, is counted in `leftover`, and is tried again at the next open.
fn remove_garbage(path: &Path, removed: &mut usize, leftover: &mut usize) {
    match remove_file_retrying(path) {
        Ok(()) => *removed += 1,
        Err(err) => {
            *leftover += 1;
            tracing::warn!(error = %err, "could not remove unreferenced file; will retry at next open");
        }
    }
}

#[cfg(test)]
impl Store {
    /// Arms a failpoint for the operations that follow (tests only).
    pub(crate) fn arm(&mut self, at: Option<Failpoint>) {
        self.failpoints.armed = at;
    }

    /// The store's connection, for tests that look at its tables (tests only).
    pub(crate) fn conn_for_tests(&self) -> &Connection {
        &self.conn
    }

    /// A step of indexing that never merges first, as the store indexed before merges became
    /// steps of their own (tests only, to compare).
    pub(crate) fn index_pieces_only(&mut self, limits: IndexLimits) -> Result<bool, IndexError> {
        let total = self.budgets.total;
        let step = self.without_waiting_for_the_disk(|store| {
            search::index_step(
                &mut store.conn,
                &store.paths.output,
                store.cache.get_mut(),
                limits,
                total,
                store.failpoints,
            )
        })?;
        Ok(step.unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    //! Failpoint tests for the decisive invariant (spec §10.2): at no point of `put_blob` or
    //! `delete_blob` does a row exist without its file, and whatever a stopped operation
    //! leaves behind is removed by the next `open`.

    use super::*;
    use tempfile::TempDir;

    fn new_store() -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store")).unwrap();
        (dir, store)
    }

    fn root_of(dir: &TempDir) -> PathBuf {
        dir.path().join("store")
    }

    /// Every regular file below `dir`, as full paths.
    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files_under(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    /// Asserts, with a connection of its own, that every row's file exists and matches its
    /// size and hash. Returns the recorded ids. The store must be closed.
    fn assert_no_dangling_rows(root: &Path) -> Vec<BlobId> {
        let conn = Connection::open(root.join(DB_DIR).join(DB_FILE)).unwrap();
        let mut statement = conn.prepare("SELECT id, size FROM blobs").unwrap();
        let rows: Vec<([u8; 32], i64)> = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows.into_iter()
            .map(|(digest, size)| {
                let id = BlobId::from_bytes(digest);
                let hex = id.to_hex();
                let path = root.join(BLOBS_DIR).join(&hex[..2]).join(&hex);
                let bytes = std::fs::read(&path)
                    .unwrap_or_else(|err| panic!("row {id} has no readable file: {err}"));
                assert_eq!(bytes.len() as i64, size, "row {id} size differs from its file");
                assert_eq!(BlobId::of(&bytes), id, "row {id} content differs from its hash");
                id
            })
            .collect()
    }

    fn stop_at(store: &mut Store, at: Failpoint, op: impl FnOnce(&mut Store) -> StoreError) {
        store.arm(Some(at));
        let err = op(store);
        assert!(matches!(err, StoreError::Failpoint(hit) if hit == at), "unexpected: {err}");
    }

    #[test]
    fn the_root_is_validated_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = dir.path().join("not").join("created");
        let checked = checked_root(&wanted).unwrap();
        assert!(checked.is_absolute() && checked.ends_with(Path::new("not").join("created")));
        assert!(!dir.path().join("not").exists(), "validation must not touch the disk");

        // A relative root is resolved first, so the checks see where it really points.
        let relative = checked_root(Path::new("relative-root")).unwrap();
        assert!(relative.is_absolute() && relative.ends_with("relative-root"));
        assert!(!Path::new("relative-root").exists());
    }

    #[test]
    fn store_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Store>();
    }

    #[test]
    fn crash_before_rename_leaves_only_a_temp_file_which_open_removes() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let kept = store.put_blob(b"already stored").unwrap();
        stop_at(&mut store, Failpoint::BeforeRename, |s| s.put_blob(b"never renamed").unwrap_err());
        drop(store);

        let lost = BlobId::of(b"never renamed");
        let temps = files_under(&root.join(BLOBS_DIR).join(TEMP_DIR));
        assert_eq!(temps.len(), 1, "the unfinished write should be in blobs/tmp: {temps:?}");
        assert_eq!(std::fs::read(&temps[0]).unwrap(), b"never renamed");
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().temps_removed, 1);
        assert_eq!(store.recovery().orphans_removed, 0);
        assert!(store.recovery().missing == 0);
        assert!(files_under(&root.join(BLOBS_DIR).join(TEMP_DIR)).is_empty());
        assert_eq!(store.get_blob(&lost).unwrap(), None);
        assert_eq!(store.get_blob(&kept).unwrap().unwrap(), b"already stored");
        drop(store);
        assert_eq!(assert_no_dangling_rows(&root), [kept]);
    }

    #[test]
    fn crash_after_publish_before_commit_leaves_an_orphan_which_open_removes() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let kept = store.put_blob(b"already stored").unwrap();
        stop_at(&mut store, Failpoint::AfterPublish, |s| {
            s.put_blob(b"file but no row").unwrap_err()
        });
        let orphan = BlobId::of(b"file but no row");
        let orphan_path = store.blob_path(&orphan);
        drop(store);

        // The file is fully published under its final name, and no row mentions it.
        assert_eq!(std::fs::read(&orphan_path).unwrap(), b"file but no row");
        assert!(files_under(&root.join(BLOBS_DIR).join(TEMP_DIR)).is_empty());
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().orphans_removed, 1);
        assert_eq!(store.recovery().temps_removed, 0);
        assert!(store.recovery().missing == 0);
        assert!(!orphan_path.exists(), "the orphan should have been collected");
        assert_eq!(store.get_blob(&orphan).unwrap(), None);
        assert_eq!(store.get_blob(&kept).unwrap().unwrap(), b"already stored");
        drop(store);
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        // A clean reopen has nothing left to do.
        assert_eq!(*Store::open(&root).unwrap().recovery(), RecoveryReport::default());
    }

    #[test]
    fn crash_after_row_delete_leaves_an_orphan_never_a_dangling_row() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let kept = store.put_blob(b"stays").unwrap();
        let doomed = store.put_blob(b"row goes first").unwrap();
        let doomed_path = store.blob_path(&doomed);
        stop_at(&mut store, Failpoint::AfterRowDelete, |s| s.delete_blob(&doomed).unwrap_err());
        drop(store);

        assert!(doomed_path.exists(), "the file outlives its row at this point");
        assert_eq!(assert_no_dangling_rows(&root), [kept]);

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().orphans_removed, 1);
        assert!(store.recovery().missing == 0);
        assert!(!doomed_path.exists());
        drop(store);
        assert_eq!(assert_no_dangling_rows(&root), [kept]);
    }

    #[test]
    fn a_stopped_operation_can_be_repeated_on_the_same_store() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        for at in [Failpoint::BeforeRename, Failpoint::AfterPublish] {
            stop_at(&mut store, at, |s| s.put_blob(b"second time lucky").unwrap_err());
            store.arm(None);
            let id = store.put_blob(b"second time lucky").unwrap();
            assert_eq!(store.get_blob(&id).unwrap().unwrap(), b"second time lucky");
            assert!(store.delete_blob(&id).unwrap());
        }
        let id = store.put_blob(b"delete twice").unwrap();
        stop_at(&mut store, Failpoint::AfterRowDelete, |s| s.delete_blob(&id).unwrap_err());
        store.arm(None);
        // The row is already gone, so this reports `false`, and still removes the file.
        assert!(!store.delete_blob(&id).unwrap());
        assert!(!store.blob_path(&id).exists());
        drop(store);
        assert!(assert_no_dangling_rows(&root).is_empty());
    }

    #[test]
    fn failpoints_do_nothing_unless_armed() {
        let (_dir, mut store) = new_store();
        let id = store.put_blob(b"plain").unwrap();
        assert!(store.delete_blob(&id).unwrap());
    }

    #[test]
    fn unfinished_backup_and_restore_files_are_removed_at_open() {
        let (dir, store) = new_store();
        let root = root_of(&dir);
        drop(store);
        let stale_backup = root.join(BACKUPS_DIR).join("console-v1-20200101T000000Z.db.tmp");
        let stale_restore = root.join(DB_DIR).join("console.db.restore.tmp");
        std::fs::write(&stale_backup, b"partial").unwrap();
        std::fs::write(&stale_restore, b"partial").unwrap();

        let store = Store::open(&root).unwrap();
        assert_eq!(store.recovery().temps_removed, 2);
        assert!(!stale_backup.exists());
        assert!(!stale_restore.exists());
    }

    #[test]
    fn unknown_files_in_the_blob_and_output_directories_are_left_alone() {
        let (dir, mut store) = new_store();
        let root = root_of(&dir);
        let id = store.put_blob(b"real blob").unwrap();
        let shard = store.blob_path(&id).parent().unwrap().to_path_buf();
        drop(store);
        let stranger = shard.join("notes.txt");
        let misplaced = root.join(BLOBS_DIR).join("readme");
        let output_shard = root.join(OUTPUT_DIR).join("ab");
        std::fs::create_dir_all(&output_shard).unwrap();
        let output_stranger = output_shard.join("notes.txt");
        let output_misplaced = root.join(OUTPUT_DIR).join("readme");
        for file in [&stranger, &misplaced, &output_stranger, &output_misplaced] {
            std::fs::write(file, b"not ours").unwrap();
        }

        let store = Store::open(&root).unwrap();
        assert_eq!(*store.recovery(), RecoveryReport::default());
        for file in [&stranger, &misplaced, &output_stranger, &output_misplaced] {
            assert!(file.exists(), "{} was removed", file.display());
        }
        assert_eq!(store.get_blob(&id).unwrap().unwrap(), b"real blob");
    }
}
