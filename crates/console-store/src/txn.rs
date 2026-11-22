//! Metadata transactions (spec §6.4 "revisioned transactions", §10.2 "Metadata changes are
//! transactions with a schema version and revisions").
//!
//! A [`Txn`] is one SQLite transaction (`BEGIN IMMEDIATE`; the store holds the database
//! exclusively). Everything done through it commits together or not at all: a document change,
//! the kernel session record it implies, published output lines, and the host protocol's
//! acknowledged `through_seq` that covers them. Dropping a `Txn` without
//! [`commit`](Txn::commit) rolls it back.
//!
//! # A failed operation leaves nothing behind
//!
//! Each public operation runs inside its own SQLite savepoint. If it fails, for any reason (a
//! stale revision, a refused constraint halfway through a delta, an I/O error), everything it
//! wrote is rolled back to the savepoint and the chunk files it scheduled for removal are
//! forgotten, so the transaction holds exactly the operations that succeeded and may go on or
//! commit. If even the rollback to the savepoint fails (SQLite may have abandoned the whole
//! transaction after an I/O error), the transaction is marked failed: every later operation
//! and [`commit`](Txn::commit) are refused with [`StoreError::TxnFailed`], and dropping it
//! rolls everything back. A chunk file that a failed [`publish`](Txn::publish) already put in
//! place is left as a crash would leave it (see [`crate::output`]): an orphan, or an open chunk
//! with frames after the prefix its row records; the writer records them at its next publish.
//!
//! # Ordering against files (spec §10.2)
//!
//! * Chunk files are made durable before [`Txn::publish`] or [`Txn::record`] writes the rows
//!   that reference them (a new one published, frames appended in place flushed), and so
//!   before those rows are committed.
//! * Chunk files of deleted output are removed by [`Txn::commit`], after the commit.
//!
//! So a crash at any point leaves at worst files that no row references, which
//! [`Store::open`](crate::Store::open) removes; never a row that references a missing file.

use std::collections::BTreeSet;
use std::path::PathBuf;

use console_domain::document::{Delta, Document, DocumentChange};
use console_domain::env::EnvPath;
use console_domain::ids::{
    AssetId, CellId, DocumentId, ItemId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId,
    ViewId, WorkspaceId,
};
use console_domain::kernel::Profile;
use console_domain::output::{OutputRemoval, OutputSize, OutputSource};
use console_domain::run::{Run, RunStatus};
use console_domain::time::Timestamp;
use console_domain::workspace::{
    Pane, Surface, View, Workspace, WorkspaceSettings, validate_draft,
};
use console_platform::fs::{create_private_dir_all, publish_atomic, remove_file_retrying};
use console_protocol::common::pb;
use rusqlite::{OptionalExtension as _, Transaction, params};

use crate::codec::{
    cell_body, cell_kind, clipboard_code, encode, removal_code, run_body, run_status,
};
use crate::history::{self, NewHistoryEntry};
use crate::items::{self, AssetUpload, PendingAsset, StoredAsset};
use crate::output::{self, Budgets, OutputWriter, Pruned, Staged};
use crate::read::KernelSessionRecord;
use crate::store::{Failpoint, Failpoints, Paths};
use crate::{BlobId, StoreError};

/// Where a moved cell waits while the others close and open the gap (see [`Txn::shift`]).
const PARKED: i64 = i64::MIN;

/// What a committed transaction did besides writing its rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Committed {
    /// Chunk files of deleted output that were removed after the commit.
    pub files_removed: usize,
    /// Chunk files that could not be removed (for example held by a scanner after all
    /// retries). No row references them; the next [`Store::open`](crate::Store::open) collects
    /// them.
    pub leftover: usize,
}

/// One metadata transaction (module documentation). Created by
/// [`Store::begin`](crate::Store::begin).
pub struct Txn<'s> {
    tx: Transaction<'s>,
    paths: &'s Paths,
    failpoints: Failpoints,
    budgets: Budgets,
    staged: Vec<(&'s mut OutputWriter, Staged)>,
    removals: Vec<PathBuf>,
    /// An operation failed and could not be undone: nothing may be committed.
    failed: bool,
}

impl std::fmt::Debug for Txn<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Txn")
            .field("staged", &self.staged.len())
            .field("removals", &self.removals.len())
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

/// Converts a domain count to an SQLite integer.
fn sql_int(what: &'static str, value: u64) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::invalid(what, "number out of range"))
}

impl<'s> Txn<'s> {
    pub(crate) fn new(
        tx: Transaction<'s>,
        paths: &'s Paths,
        failpoints: Failpoints,
        budgets: Budgets,
    ) -> Self {
        Txn {
            tx,
            paths,
            failpoints,
            budgets,
            staged: Vec::new(),
            removals: Vec::new(),
            failed: false,
        }
    }

    /// Runs one public operation inside a savepoint (module documentation): on success the
    /// savepoint is released into the transaction; on error everything the operation did is
    /// undone and the error is returned.
    fn atomically<T>(
        &mut self,
        op: impl FnOnce(&mut Self) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        const SAVEPOINT: &str = "SAVEPOINT store_op";
        if self.failed {
            return Err(StoreError::TxnFailed);
        }
        self.tx.execute_batch(SAVEPOINT)?;
        let removals = self.removals.len();
        let staged = self.staged.len();
        match op(self) {
            Ok(value) => match self.tx.execute_batch("RELEASE store_op") {
                Ok(()) => Ok(value),
                Err(err) => {
                    self.failed = true;
                    Err(err.into())
                }
            },
            Err(err) => {
                self.removals.truncate(removals);
                debug_assert_eq!(self.staged.len(), staged, "a failed publish stages nothing");
                let undone =
                    self.failpoints.check(Failpoint::UndoFails).map_err(drop).and_then(|()| {
                        self.tx
                            .execute_batch("ROLLBACK TO store_op; RELEASE store_op")
                            .map_err(drop)
                    });
                if undone.is_err() {
                    self.failed = true;
                }
                Err(err)
            }
        }
    }

    /// Commits: the rows become durable (`synchronous = FULL`), the writers that published
    /// in this transaction take their lines as durable, and then the chunk files of deleted
    /// output are removed.
    ///
    /// Refused with [`StoreError::TxnFailed`] if an operation failed and could not be undone
    /// (module documentation); the transaction is then rolled back. On error nothing was
    /// committed (the writers are unchanged), except when the error comes from a test
    /// failpoint placed after the commit.
    pub fn commit(mut self) -> Result<Committed, StoreError> {
        if self.failed {
            return Err(StoreError::TxnFailed);
        }
        // Blobs whose last asset went in this transaction (schema v8): rows now, files after.
        items::collect_blob_garbage(&self.tx, self.paths, &mut self.removals)?;
        let Txn { tx, failpoints, staged, removals, .. } = self;
        failpoints.check(Failpoint::BeforeCommit)?;
        tx.commit()?;
        for (writer, staged) in staged {
            writer.commit(staged);
        }
        failpoints.check(Failpoint::AfterCommit)?;
        let mut committed = Committed::default();
        for file in removals {
            match remove_file_retrying(&file) {
                Ok(()) => committed.files_removed += 1,
                Err(err) => {
                    committed.leftover += 1;
                    tracing::warn!(error = %err, "could not remove deleted output; the next open collects it");
                }
            }
        }
        Ok(committed)
    }

    // -----------------------------------------------------------------------------------------
    // Revisions
    // -----------------------------------------------------------------------------------------

    /// Checks that `table` holds `id` at `expected`: [`StoreError::NotFound`] or
    /// [`StoreError::Stale`] otherwise (spec §3.9, §7.3).
    fn check_revision(
        &self,
        table: &'static str,
        what: &'static str,
        id: [u8; 16],
        shown: impl std::fmt::Display,
        expected: u64,
    ) -> Result<(), StoreError> {
        let actual: Option<u64> = self
            .tx
            .prepare_cached(&format!("SELECT revision FROM {table} WHERE id = ?1"))?
            .query_row([id], |row| row.get(0))
            .optional()?;
        match actual {
            None => Err(StoreError::not_found(what, shown)),
            Some(actual) if actual != expected => Err(StoreError::Stale { expected, actual }),
            Some(_) => Ok(()),
        }
    }

    fn check_increase(what: &'static str, expected: u64, new: u64) -> Result<(), StoreError> {
        if new > expected {
            Ok(())
        } else {
            Err(StoreError::invalid(what, "the revision must increase"))
        }
    }

    // -----------------------------------------------------------------------------------------
    // Profiles
    // -----------------------------------------------------------------------------------------

    /// Stores a profile, replacing the one with the same ID (spec §10.6: profiles are
    /// detected again on demand). Checked with [`Profile::validate`].
    pub fn put_profile(&mut self, profile: &Profile) -> Result<(), StoreError> {
        self.atomically(|txn| txn.put_profile_op(profile))
    }

    fn put_profile_op(&mut self, profile: &Profile) -> Result<(), StoreError> {
        profile.validate().map_err(|err| StoreError::invalid("profile", err))?;
        let body = encode::<_, pb::Profile>("profile", profile)?;
        self.tx
            .prepare_cached(
                "INSERT INTO profiles (id, body) VALUES (?1, ?2) \
                 ON CONFLICT (id) DO UPDATE SET body = excluded.body",
            )?
            .execute(params![profile.id.to_bytes(), body])?;
        Ok(())
    }

    /// Deletes a profile. Refused with [`StoreError::Constraint`] while a surface was created
    /// from it. Returns whether it existed.
    pub fn delete_profile(&mut self, id: ProfileId) -> Result<bool, StoreError> {
        self.atomically(|txn| txn.delete_profile_op(id))
    }

    fn delete_profile_op(&mut self, id: ProfileId) -> Result<bool, StoreError> {
        let deleted = self
            .tx
            .prepare_cached("DELETE FROM profiles WHERE id = ?1")?
            .execute([id.to_bytes()])?;
        Ok(deleted > 0)
    }

    /// Records the ID detection gave a stored profile's shell (`host:pwsh`; spec §10.6 "detected
    /// on demand"), by which a later detection finds the profile again: 1 to 256 bytes, and one
    /// profile per ID ([`StoreError::Constraint`] otherwise).
    pub fn set_profile_detected(
        &mut self,
        profile: ProfileId,
        detected: &str,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| {
            if detected.is_empty() || detected.len() > 256 {
                return Err(StoreError::invalid("profile", "a detection ID of 1 to 256 bytes"));
            }
            let updated = txn
                .tx
                .prepare_cached("UPDATE profiles SET detected = ?2 WHERE id = ?1")?
                .execute(params![profile.to_bytes(), detected])?;
            if updated == 0 {
                return Err(StoreError::not_found("profile", profile));
            }
            Ok(())
        })
    }

    /// Makes `profile` the default (spec §10.6 "any profile can be made the default"), or
    /// leaves none. The profile must be stored; a default profile cannot be deleted
    /// ([`StoreError::Constraint`]).
    pub fn set_default_profile(&mut self, profile: Option<ProfileId>) -> Result<(), StoreError> {
        self.atomically(|txn| match profile {
            Some(profile) => {
                txn.tx
                    .prepare_cached(
                        "INSERT INTO default_profile (one, profile) VALUES (1, ?1) \
                         ON CONFLICT (one) DO UPDATE SET profile = excluded.profile",
                    )?
                    .execute([profile.to_bytes()])?;
                Ok(())
            }
            None => {
                txn.tx.prepare_cached("DELETE FROM default_profile")?.execute([])?;
                Ok(())
            }
        })
    }

    /// Stores a workspace's changed settings (spec §10.6, client 2.3 "Workspace settings"): at
    /// revision 1 the first change from the defaults, later each at the stored revision plus 1
    /// ([`StoreError::Stale`] otherwise). The workspace must be stored; its settings go with it.
    pub fn put_workspace_settings(
        &mut self,
        settings: &WorkspaceSettings,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.put_workspace_settings_op(settings))
    }

    fn put_workspace_settings_op(
        &mut self,
        settings: &WorkspaceSettings,
    ) -> Result<(), StoreError> {
        let key = settings.workspace.to_bytes();
        let stored: u64 = self
            .tx
            .prepare_cached("SELECT revision FROM workspace_settings WHERE workspace = ?1")?
            .query_row([key], |row| row.get(0))
            .optional()?
            .unwrap_or(0);
        let expected = settings.revision.saturating_sub(1);
        if settings.revision == 0 || stored != expected {
            return Err(StoreError::Stale { expected, actual: stored });
        }
        self.tx
            .prepare_cached(
                "INSERT INTO workspace_settings (workspace, revision, clipboard) \
                 VALUES (?1, ?2, ?3) ON CONFLICT (workspace) DO UPDATE SET \
                 revision = excluded.revision, clipboard = excluded.clipboard",
            )?
            .execute(params![
                key,
                sql_int("workspace settings", settings.revision)?,
                clipboard_code(settings.clipboard)
            ])?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Workspaces and views
    // -----------------------------------------------------------------------------------------

    /// Stores a new workspace. Its views are added with [`Txn::insert_view`], so
    /// `workspace.views` must be empty.
    pub fn insert_workspace(&mut self, workspace: &Workspace) -> Result<(), StoreError> {
        self.atomically(|txn| txn.insert_workspace_op(workspace))
    }

    fn insert_workspace_op(&mut self, workspace: &Workspace) -> Result<(), StoreError> {
        workspace.validate().map_err(|err| StoreError::invalid("workspace", err))?;
        if !workspace.views.is_empty() {
            return Err(StoreError::invalid("workspace", "views are added with insert_view"));
        }
        let body = workspace_body(workspace)?;
        self.tx
            .prepare_cached("INSERT INTO workspaces (id, revision, body) VALUES (?1, ?2, ?3)")?
            .execute(params![
                workspace.id.to_bytes(),
                sql_int("workspace", workspace.revision)?,
                body
            ])?;
        Ok(())
    }

    /// Stores a changed workspace at `expected_revision` (rename, view order): stale is
    /// [`StoreError::Stale`]. `workspace.views` must list exactly the workspace's stored
    /// views; their order becomes the sidebar order.
    pub fn update_workspace(
        &mut self,
        workspace: &Workspace,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.update_workspace_op(workspace, expected_revision))
    }

    fn update_workspace_op(
        &mut self,
        workspace: &Workspace,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        workspace.validate().map_err(|err| StoreError::invalid("workspace", err))?;
        let key = workspace.id.to_bytes();
        self.check_revision("workspaces", "workspace", key, workspace.id, expected_revision)?;
        Self::check_increase("workspace", expected_revision, workspace.revision)?;
        let stored: BTreeSet<[u8; 16]> = self
            .tx
            .prepare_cached("SELECT id FROM views WHERE workspace = ?1")?
            .query_map([key], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let listed: BTreeSet<[u8; 16]> = workspace.views.iter().map(|v| v.to_bytes()).collect();
        if stored != listed {
            return Err(StoreError::invalid("workspace", "views differ from the stored views"));
        }
        for (position, view) in workspace.views.iter().enumerate() {
            self.tx
                .prepare_cached("UPDATE views SET position = ?2 WHERE id = ?1")?
                .execute(params![view.to_bytes(), position as i64])?;
        }
        self.tx
            .prepare_cached("UPDATE workspaces SET revision = ?2, body = ?3 WHERE id = ?1")?
            .execute(params![
                key,
                sql_int("workspace", workspace.revision)?,
                workspace_body(workspace)?
            ])?;
        Ok(())
    }

    /// Deletes a workspace at `expected_revision`, with its views, their panes, and the drafts
    /// of panes no other view holds (spec §3.10 "Delete workspace"). Surfaces are not part of a
    /// workspace and are left as they are, possibly unplaced (spec §2.2).
    pub fn delete_workspace(
        &mut self,
        id: WorkspaceId,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.delete_workspace_op(id, expected_revision))
    }

    fn delete_workspace_op(
        &mut self,
        id: WorkspaceId,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        self.check_revision("workspaces", "workspace", id.to_bytes(), id, expected_revision)?;
        self.tx.prepare_cached("DELETE FROM workspaces WHERE id = ?1")?.execute([id.to_bytes()])?;
        Ok(())
    }

    /// Stores a new view at the end of its workspace's sidebar order, with its panes. Every
    /// pane must show a stored surface.
    pub fn insert_view(&mut self, view: &View) -> Result<(), StoreError> {
        self.atomically(|txn| txn.insert_view_op(view))
    }

    fn insert_view_op(&mut self, view: &View) -> Result<(), StoreError> {
        check_view(view)?;
        let workspace = view.workspace.to_bytes();
        self.tx
            .prepare_cached(
                "INSERT INTO views (id, workspace, position, revision, body) \
                 VALUES (?1, ?2, (SELECT coalesce(max(position) + 1, 0) FROM views \
                 WHERE workspace = ?2), ?3, ?4)",
            )?
            .execute(params![
                view.id.to_bytes(),
                workspace,
                sql_int("view", view.revision)?,
                encode::<_, pb::View>("view", view)?
            ])?;
        self.write_panes(view)
    }

    /// Stores a changed view at `expected_revision`: a layout transaction, a rename, a close
    /// (archive), or a reopen (spec §3.9, §3.10). Panes that left the view lose their rows,
    /// and their drafts too once no view holds them (`workspace::orphaned_panes`). Pane state
    /// is written as `view` holds it.
    pub fn update_view(&mut self, view: &View, expected_revision: u64) -> Result<(), StoreError> {
        self.atomically(|txn| txn.update_view_op(view, expected_revision))
    }

    fn update_view_op(&mut self, view: &View, expected_revision: u64) -> Result<(), StoreError> {
        check_view(view)?;
        let key = view.id.to_bytes();
        self.check_revision("views", "view", key, view.id, expected_revision)?;
        Self::check_increase("view", expected_revision, view.revision)?;
        let workspace: [u8; 16] = self
            .tx
            .prepare_cached("SELECT workspace FROM views WHERE id = ?1")?
            .query_row([key], |row| row.get(0))?;
        if workspace != view.workspace.to_bytes() {
            return Err(StoreError::invalid("view", "a view never changes workspace"));
        }
        self.tx
            .prepare_cached("UPDATE views SET revision = ?2, body = ?3 WHERE id = ?1")?
            .execute(params![
                key,
                sql_int("view", view.revision)?,
                encode::<_, pb::View>("view", view)?
            ])?;
        self.write_panes(view)
    }

    /// Replaces the `view_panes` rows of `view` with its panes: removed panes first (the
    /// draft trigger sees the remaining views), then an upsert of the current ones.
    fn write_panes(&mut self, view: &View) -> Result<(), StoreError> {
        let key = view.id.to_bytes();
        let current: BTreeSet<[u8; 16]> = view.panes().iter().map(|p| p.id.to_bytes()).collect();
        let stored: Vec<[u8; 16]> = self
            .tx
            .prepare_cached("SELECT pane FROM view_panes WHERE view = ?1")?
            .query_map([key], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for pane in stored.iter().filter(|pane| !current.contains(*pane)) {
            self.tx
                .prepare_cached("DELETE FROM view_panes WHERE view = ?1 AND pane = ?2")?
                .execute(params![key, pane])?;
        }
        for pane in view.panes() {
            let (cell, line) = scroll_columns(pane)?;
            self.tx
                .prepare_cached(
                    "INSERT INTO view_panes (view, pane, surface, scroll_cell, scroll_line, follow) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (view, pane) DO UPDATE SET \
                     surface = excluded.surface, scroll_cell = excluded.scroll_cell, \
                     scroll_line = excluded.scroll_line, follow = excluded.follow",
                )?
                .execute(params![
                    key,
                    pane.id.to_bytes(),
                    pane.surface.to_bytes(),
                    cell,
                    line,
                    pane.follow
                ])?;
        }
        Ok(())
    }

    /// Records a pane's scroll anchor and follow mode (spec §2.1 "Pane"). Not a layout
    /// transaction: no revision is checked or changed, last writer wins (C-2.0
    /// `set_pane_state`). The pane must be in `view`, showing `pane.surface`.
    pub fn set_pane_state(&mut self, view: ViewId, pane: &Pane) -> Result<(), StoreError> {
        self.atomically(|txn| txn.set_pane_state_op(view, pane))
    }

    fn set_pane_state_op(&mut self, view: ViewId, pane: &Pane) -> Result<(), StoreError> {
        let (cell, line) = scroll_columns(pane)?;
        let updated = self
            .tx
            .prepare_cached(
                "UPDATE view_panes SET scroll_cell = ?4, scroll_line = ?5, follow = ?6 \
                 WHERE view = ?1 AND pane = ?2 AND surface = ?3",
            )?
            .execute(params![
                view.to_bytes(),
                pane.id.to_bytes(),
                pane.surface.to_bytes(),
                cell,
                line,
                pane.follow
            ])?;
        if updated == 0 {
            return Err(StoreError::not_found("pane", pane.id));
        }
        Ok(())
    }

    /// Deletes a view at `expected_revision` with its panes; drafts of panes that no other
    /// view holds go with them (spec §3.10: an archived view is deleted after 7 days).
    pub fn delete_view(&mut self, id: ViewId, expected_revision: u64) -> Result<(), StoreError> {
        self.atomically(|txn| txn.delete_view_op(id, expected_revision))
    }

    fn delete_view_op(&mut self, id: ViewId, expected_revision: u64) -> Result<(), StoreError> {
        self.check_revision("views", "view", id.to_bytes(), id, expected_revision)?;
        self.tx.prepare_cached("DELETE FROM views WHERE id = ?1")?.execute([id.to_bytes()])?;
        Ok(())
    }

    /// Stores a pane's input draft (spec §3.3), a record of its own of up to 256 KiB; an
    /// empty draft deletes it. The pane must be in some view, open or closed.
    pub fn set_pane_draft(&mut self, pane: PaneId, draft: &str) -> Result<(), StoreError> {
        self.atomically(|txn| txn.set_pane_draft_op(pane, draft))
    }

    fn set_pane_draft_op(&mut self, pane: PaneId, draft: &str) -> Result<(), StoreError> {
        validate_draft(draft).map_err(|err| StoreError::invalid("draft", err))?;
        let held = self
            .tx
            .prepare_cached("SELECT 1 FROM view_panes WHERE pane = ?1 LIMIT 1")?
            .query_row([pane.to_bytes()], |_| Ok(()))
            .optional()?
            .is_some();
        if !held {
            return Err(StoreError::not_found("pane", pane));
        }
        if draft.is_empty() {
            self.tx
                .prepare_cached("DELETE FROM pane_drafts WHERE pane = ?1")?
                .execute([pane.to_bytes()])?;
        } else {
            self.tx
                .prepare_cached(
                    "INSERT INTO pane_drafts (pane, draft) VALUES (?1, ?2) \
                     ON CONFLICT (pane) DO UPDATE SET draft = excluded.draft",
                )?
                .execute(params![pane.to_bytes(), draft])?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Surfaces and kernel sessions
    // -----------------------------------------------------------------------------------------

    /// Stores a new surface and its empty document (spec §2.2: a surface owns its document).
    /// Its profile must be stored; a bound kernel session must be stored in this transaction
    /// too, for this surface.
    pub fn insert_surface(&mut self, surface: &Surface) -> Result<(), StoreError> {
        self.atomically(|txn| txn.insert_surface_op(surface))
    }

    fn insert_surface_op(&mut self, surface: &Surface) -> Result<(), StoreError> {
        check_name("surface", &surface.title)?;
        self.tx
            .prepare_cached(
                "INSERT INTO surfaces (id, document, profile, kernel, revision, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                surface.id.to_bytes(),
                surface.document.to_bytes(),
                surface.profile.to_bytes(),
                surface.kernel.map(KernelSessionId::to_bytes),
                sql_int("surface", surface.revision)?,
                encode::<_, pb::Surface>("surface", surface)?
            ])?;
        self.tx
            .prepare_cached("INSERT INTO documents (id, surface, seq) VALUES (?1, ?2, 0)")?
            .execute(params![surface.document.to_bytes(), surface.id.to_bytes()])?;
        Ok(())
    }

    /// Stores a new surface with its document as it is at sequence 0, with its cells (spec
    /// §3.7: an imported runbook, `Document::import`): command and Markdown cells, without runs
    /// or output. All of it or nothing.
    pub fn insert_surface_with(
        &mut self,
        surface: &Surface,
        document: &Document,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| {
            if document.id() != surface.document || document.surface() != surface.id {
                return Err(StoreError::invalid("document", "not the surface's document"));
            }
            if document.seq() != 0 || document.runs().next().is_some() {
                return Err(StoreError::invalid("document", "a new document has no runs"));
            }
            txn.insert_surface_op(surface)?;
            for (position, cell) in document.cells().iter().enumerate() {
                cell.validate().map_err(|err| StoreError::invalid("cell", err))?;
                if cell.output().is_some() {
                    return Err(StoreError::invalid("cell", "a new document holds no output"));
                }
                txn.tx
                    .prepare_cached(
                        "INSERT INTO cells (id, document, position, kind, revision, body) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?
                    .execute(params![
                        cell.id.to_bytes(),
                        surface.document.to_bytes(),
                        position as i64,
                        cell_kind(cell),
                        sql_int("cell", cell.revision)?,
                        cell_body(cell)
                    ])?;
            }
            Ok(())
        })
    }

    /// Stores a changed surface at `expected_revision`: a rename, or a newly bound kernel
    /// session (spec §2.2, §6.6). Its document and profile never change.
    pub fn update_surface(
        &mut self,
        surface: &Surface,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.update_surface_op(surface, expected_revision))
    }

    fn update_surface_op(
        &mut self,
        surface: &Surface,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        check_name("surface", &surface.title)?;
        let key = surface.id.to_bytes();
        self.check_revision("surfaces", "surface", key, surface.id, expected_revision)?;
        Self::check_increase("surface", expected_revision, surface.revision)?;
        let (document, profile): ([u8; 16], [u8; 16]) = self
            .tx
            .prepare_cached("SELECT document, profile FROM surfaces WHERE id = ?1")?
            .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))?;
        if document != surface.document.to_bytes() || profile != surface.profile.to_bytes() {
            return Err(StoreError::invalid("surface", "document and profile never change"));
        }
        self.tx
            .prepare_cached(
                "UPDATE surfaces SET kernel = ?2, revision = ?3, body = ?4 WHERE id = ?1",
            )?
            .execute(params![
                key,
                surface.kernel.map(KernelSessionId::to_bytes),
                sql_int("surface", surface.revision)?,
                encode::<_, pb::Surface>("surface", surface)?
            ])?;
        Ok(())
    }

    /// Deletes a surface at `expected_revision` with its document, cells, runs, output, and
    /// kernel session records (spec §3.10 "Delete surface"): rows now, chunk files after the
    /// commit. Refused with [`StoreError::Constraint`] while its kernel session is live, or
    /// while a pane of any view, open or closed, shows it.
    pub fn delete_surface(
        &mut self,
        id: SurfaceId,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.delete_surface_op(id, expected_revision))
    }

    fn delete_surface_op(
        &mut self,
        id: SurfaceId,
        expected_revision: u64,
    ) -> Result<(), StoreError> {
        let key = id.to_bytes();
        self.check_revision("surfaces", "surface", key, id, expected_revision)?;
        let document: [u8; 16] = self
            .tx
            .prepare_cached("SELECT document FROM surfaces WHERE id = ?1")?
            .query_row([key], |row| row.get(0))?;
        let files = output::files_where(
            &self.tx,
            &self.paths.output,
            "s.run IN (SELECT r.id FROM runs r JOIN cells c ON c.id = r.cell \
             WHERE c.document = ?1) OR s.cell IN (SELECT id FROM cells WHERE document = ?1)",
            document,
        )?;
        self.tx.prepare_cached("DELETE FROM surfaces WHERE id = ?1")?.execute([key])?;
        self.removals.extend(files);
        Ok(())
    }

    /// Marks a surface as being deleted (spec §3.10 "Delete surface"): it goes once its kernels
    /// have ended, also after a restart of the daemon ([`Store::deleting_surfaces`]). Marking it
    /// again changes nothing; the mark goes with the surface ([`Txn::delete_surface`]).
    ///
    /// [`Store::deleting_surfaces`]: crate::Store::deleting_surfaces
    pub fn mark_surface_deleting(&mut self, surface: SurfaceId) -> Result<(), StoreError> {
        self.atomically(|txn| txn.mark_surface_deleting_op(surface))
    }

    fn mark_surface_deleting_op(&mut self, surface: SurfaceId) -> Result<(), StoreError> {
        let exists = self
            .tx
            .prepare_cached("SELECT 1 FROM surfaces WHERE id = ?1")?
            .query_row([surface.to_bytes()], |_| Ok(()))
            .optional()?
            .is_some();
        if !exists {
            return Err(StoreError::not_found("surface", surface));
        }
        self.tx
            .prepare_cached("INSERT OR IGNORE INTO surface_deletions (surface) VALUES (?1)")?
            .execute([surface.to_bytes()])?;
        Ok(())
    }

    /// Stores a new kernel session record (spec §6.6). It must belong to a stored surface; a
    /// surface has at most one live kernel session ([`StoreError::Constraint`] otherwise).
    pub fn insert_kernel_session(
        &mut self,
        record: &KernelSessionRecord,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.insert_kernel_session_op(record))
    }

    fn insert_kernel_session_op(&mut self, record: &KernelSessionRecord) -> Result<(), StoreError> {
        let body = kernel_body(record)?;
        self.tx
            .prepare_cached(
                "INSERT INTO kernel_sessions \
                 (id, surface, live, runs_started, started_at_ms, ended_at_ms, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![
                record.info.id.to_bytes(),
                record.info.surface.to_bytes(),
                record.info.state.is_live(),
                sql_int("kernel session", record.runs_started)?,
                sql_int("kernel session", record.started_at.0)?,
                record.ended_at.map(|t| sql_int("kernel session", t.0)).transpose()?,
                body
            ])?;
        Ok(())
    }

    /// Stores a kernel session's new state, size, working directory, and run count. A final
    /// record never changes and a count never goes down ([`StoreError::Constraint`]).
    pub fn update_kernel_session(
        &mut self,
        record: &KernelSessionRecord,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.update_kernel_session_op(record))
    }

    fn update_kernel_session_op(&mut self, record: &KernelSessionRecord) -> Result<(), StoreError> {
        let body = kernel_body(record)?;
        let updated = self
            .tx
            .prepare_cached(
                "UPDATE kernel_sessions SET live = ?3, runs_started = ?4, started_at_ms = ?5, \
                 ended_at_ms = ?6, body = ?7 WHERE id = ?1 AND surface = ?2",
            )?
            .execute(params![
                record.info.id.to_bytes(),
                record.info.surface.to_bytes(),
                record.info.state.is_live(),
                sql_int("kernel session", record.runs_started)?,
                sql_int("kernel session", record.started_at.0)?,
                record.ended_at.map(|t| sql_int("kernel session", t.0)).transpose()?,
                body
            ])?;
        if updated == 0 {
            return Err(StoreError::not_found("kernel session", record.info.id));
        }
        Ok(())
    }

    /// Records the burst number of an output cell's stream (spec §4.5 rule 2), so that a
    /// daemon that restarts knows which burst the cell holds. A cell keeps its number:
    /// another one is refused.
    pub fn set_output_burst(&mut self, cell: CellId, burst: u64) -> Result<(), StoreError> {
        self.atomically(|txn| crate::output::set_burst(&txn.tx, cell, burst))
    }

    /// Records that the daemon acknowledges the kernel session host's reliable messages
    /// through `through_seq` (C-2.0 host protocol): in this transaction, with the data they
    /// carried. It never goes down ([`StoreError::Constraint`]).
    pub fn set_acked_seq(
        &mut self,
        kernel: KernelSessionId,
        through_seq: u64,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| txn.set_acked_seq_op(kernel, through_seq))
    }

    fn set_acked_seq_op(
        &mut self,
        kernel: KernelSessionId,
        through_seq: u64,
    ) -> Result<(), StoreError> {
        let updated = self
            .tx
            .prepare_cached("UPDATE kernel_sessions SET acked_seq = ?2 WHERE id = ?1")?
            .execute(params![kernel.to_bytes(), sql_int("acked sequence", through_seq)?])?;
        if updated == 0 {
            return Err(StoreError::not_found("kernel session", kernel));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Documents
    // -----------------------------------------------------------------------------------------

    /// Stores one document delta (spec §7.4 kind 1), as produced by the domain's `Document`
    /// operations. Its sequence number must be the stored one plus 1 ([`StoreError::Stale`]
    /// otherwise): the per-document sequence is the revision of a document.
    ///
    /// A queued run is stored with the change that created it, so a daemon that commits this
    /// before it hands the run to a kernel never loses a run the kernel may execute (C-2.0
    /// host protocol). Output sizes in the delta are ignored: the output streams hold them.
    pub fn apply_delta(&mut self, delta: &Delta) -> Result<(), StoreError> {
        self.atomically(|txn| txn.apply_delta_op(delta))
    }

    fn apply_delta_op(&mut self, delta: &Delta) -> Result<(), StoreError> {
        let document = delta.document.to_bytes();
        let stored: u64 = self
            .tx
            .prepare_cached("SELECT seq FROM documents WHERE id = ?1")?
            .query_row([document], |row| row.get(0))
            .optional()?
            .ok_or_else(|| StoreError::not_found("document", delta.document))?;
        if delta.seq != stored + 1 {
            return Err(StoreError::Stale {
                expected: delta.seq.saturating_sub(1),
                actual: stored,
            });
        }
        for change in &delta.changes {
            self.apply_change(delta.document, change)?;
        }
        self.tx
            .prepare_cached("UPDATE documents SET seq = ?2 WHERE id = ?1")?
            .execute(params![document, sql_int("document", delta.seq)?])?;
        Ok(())
    }

    fn apply_change(
        &mut self,
        document: DocumentId,
        change: &DocumentChange,
    ) -> Result<(), StoreError> {
        match change {
            DocumentChange::CellInserted { after, cell } => {
                cell.validate().map_err(|err| StoreError::invalid("cell", err))?;
                let at = self.position_after(document, *after)?;
                self.shift(document, at, 1, None)?;
                self.tx
                    .prepare_cached(
                        "INSERT INTO cells (id, document, position, kind, revision, body) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?
                    .execute(params![
                        cell.id.to_bytes(),
                        document.to_bytes(),
                        at,
                        cell_kind(cell),
                        sql_int("cell", cell.revision)?,
                        cell_body(cell)
                    ])?;
                if let Some(output) = cell.output() {
                    output::create_stream(
                        &self.tx,
                        OutputSource::Cell(cell.id),
                        document,
                        output.sealed,
                    )?;
                }
            }
            DocumentChange::CellUpdated(cell) => {
                cell.validate().map_err(|err| StoreError::invalid("cell", err))?;
                self.cell_position(document, cell.id)?;
                self.tx
                    .prepare_cached(
                        "UPDATE cells SET kind = ?2, revision = ?3, body = ?4 WHERE id = ?1",
                    )?
                    .execute(params![
                        cell.id.to_bytes(),
                        cell_kind(cell),
                        sql_int("cell", cell.revision)?,
                        cell_body(cell)
                    ])?;
                if cell.output().is_some_and(|output| output.sealed) {
                    output::seal(&self.tx, OutputSource::Cell(cell.id))?;
                }
            }
            DocumentChange::CellMoved { cell, after } => {
                if *after == Some(*cell) {
                    return Err(StoreError::invalid("cell move", "a cell cannot follow itself"));
                }
                let from = self.cell_position(document, *cell)?;
                if let Some(anchor) = after {
                    self.cell_position(document, *anchor)?;
                }
                self.set_position(*cell, PARKED)?;
                self.shift(document, from + 1, -1, Some(*cell))?;
                let to = self.position_after(document, *after)?;
                self.shift(document, to, 1, Some(*cell))?;
                self.set_position(*cell, to)?;
            }
            DocumentChange::CellDeleted(cell) => {
                let at = self.cell_position(document, *cell)?;
                let files = output::files_where(
                    &self.tx,
                    &self.paths.output,
                    "s.run IN (SELECT id FROM runs WHERE cell = ?1) OR s.cell = ?1",
                    cell.to_bytes(),
                )?;
                self.tx
                    .prepare_cached("DELETE FROM cells WHERE id = ?1")?
                    .execute([cell.to_bytes()])?;
                self.shift(document, at + 1, -1, None)?;
                self.removals.extend(files);
            }
            DocumentChange::RunUpdated(run) => self.put_run(document, run)?,
            DocumentChange::RunRemoved(run) => {
                self.run_in_document(document, *run)?;
                let files = output::files_where(
                    &self.tx,
                    &self.paths.output,
                    "s.run = ?1",
                    run.to_bytes(),
                )?;
                self.tx
                    .prepare_cached("DELETE FROM runs WHERE id = ?1")?
                    .execute([run.to_bytes()])?;
                self.removals.extend(files);
            }
            // Typed output items (schema v8): the descriptor, and the assets it names go with it.
            DocumentChange::ItemAdded(item) => items::insert_item(&self.tx, document, item)?,
            DocumentChange::ItemRemoved(item) => items::remove_item(&self.tx, document, *item)?,
        }
        Ok(())
    }

    /// Inserts a new run (and its empty output stream), or stores a run's new state. A
    /// finished run that changed only its output is left alone; any other change to it is
    /// refused by the database (spec P-06).
    fn put_run(&mut self, document: DocumentId, run: &Run) -> Result<(), StoreError> {
        run.validate().map_err(|err| StoreError::invalid("run", err))?;
        self.cell_position(document, run.cell)?;
        let body = run_body(run)?;
        let key = run.id.to_bytes();
        let stored: Option<Vec<u8>> = self
            .tx
            .prepare_cached("SELECT body FROM runs WHERE id = ?1")?
            .query_row([key], |row| row.get(0))
            .optional()?;
        let execution_number =
            run.execution_number.map(|n| sql_int("execution number", n)).transpose()?;
        match stored {
            Some(stored) if stored == body => {}
            Some(_) => {
                self.tx
                    .prepare_cached(
                        "UPDATE runs SET cell = ?2, kernel_session = ?3, execution_number = ?4, \
                         status = ?5, body = ?6 WHERE id = ?1",
                    )?
                    .execute(params![
                        key,
                        run.cell.to_bytes(),
                        run.kernel_session.to_bytes(),
                        execution_number,
                        run_status(run),
                        body
                    ])?;
            }
            None => {
                self.tx
                    .prepare_cached(
                        "INSERT INTO runs (id, cell, kernel_session, execution_number, status, body) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?
                    .execute(params![
                        key,
                        run.cell.to_bytes(),
                        run.kernel_session.to_bytes(),
                        execution_number,
                        run_status(run),
                        body
                    ])?;
                output::create_stream(
                    &self.tx,
                    OutputSource::Run(run.id),
                    document,
                    run.is_finished(),
                )?;
            }
        }
        if run.is_finished() {
            output::seal(&self.tx, OutputSource::Run(run.id))?;
        }
        self.put_marks(run)
    }

    /// Stores a run's marks when they changed (spec §3.4 "pin run, bookmark"), the one change a
    /// finished run allows besides losing output, and marks its output as kept by retention
    /// while either is set (spec §10.3: marked runs are pruned last).
    fn put_marks(&mut self, run: &Run) -> Result<(), StoreError> {
        let updated = self
            .tx
            .prepare_cached(
                "UPDATE runs SET pinned = ?2, bookmarked = ?3 \
                 WHERE id = ?1 AND (pinned <> ?2 OR bookmarked <> ?3)",
            )?
            .execute(params![run.id.to_bytes(), run.marks.pinned, run.marks.bookmarked])?;
        if updated > 0 {
            output::set_kept(&self.tx, OutputSource::Run(run.id), run.marks.any())?;
        }
        Ok(())
    }

    /// Stores a run batch (spec §3.6 run all, run from here, run selection; client 2.3 "Run
    /// batches"): its runs in the order they were queued, named by the first, and its rule. The
    /// runs must be stored (in this transaction: after the deltas that queue them), each in at
    /// most one batch. The batch is kept until [`Txn::delete_batch`], or until its last run is
    /// deleted with its cell.
    pub fn insert_batch(
        &mut self,
        runs: &[RunId],
        continue_on_failure: bool,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| {
            let Some(first) = runs.first() else {
                return Err(StoreError::invalid("run batch", "a batch holds at least one run"));
            };
            txn.tx
                .prepare_cached(
                    "INSERT INTO run_batches (id, continue_on_failure) VALUES (?1, ?2)",
                )?
                .execute(params![first.to_bytes(), continue_on_failure])?;
            for (position, run) in runs.iter().enumerate() {
                txn.tx
                    .prepare_cached(
                        "INSERT INTO run_batch_runs (run, batch, position) VALUES (?1, ?2, ?3)",
                    )?
                    .execute(params![run.to_bytes(), first.to_bytes(), position as i64])?;
            }
            Ok(())
        })
    }

    /// Deletes the batch named by its first run `first`: none of its runs is queued or running
    /// any more. Deleting one that is gone changes nothing.
    pub fn delete_batch(&mut self, first: RunId) -> Result<(), StoreError> {
        self.atomically(|txn| {
            txn.tx
                .prepare_cached("DELETE FROM run_batches WHERE id = ?1")?
                .execute([first.to_bytes()])?;
            Ok(())
        })
    }

    fn cell_position(&self, document: DocumentId, cell: CellId) -> Result<i64, StoreError> {
        self.tx
            .prepare_cached("SELECT position FROM cells WHERE id = ?1 AND document = ?2")?
            .query_row(params![cell.to_bytes(), document.to_bytes()], |row| row.get(0))
            .optional()?
            .ok_or_else(|| StoreError::not_found("cell", cell))
    }

    fn run_in_document(&self, document: DocumentId, run: RunId) -> Result<(), StoreError> {
        self.tx
            .prepare_cached(
                "SELECT 1 FROM runs r JOIN cells c ON c.id = r.cell \
                 WHERE r.id = ?1 AND c.document = ?2",
            )?
            .query_row(params![run.to_bytes(), document.to_bytes()], |_| Ok(()))
            .optional()?
            .ok_or_else(|| StoreError::not_found("run", run))
    }

    /// The position a cell inserted after `after` takes (`None`: the start).
    fn position_after(
        &self,
        document: DocumentId,
        after: Option<CellId>,
    ) -> Result<i64, StoreError> {
        match after {
            None => Ok(0),
            Some(anchor) => Ok(self.cell_position(document, anchor)? + 1),
        }
    }

    fn set_position(&self, cell: CellId, position: i64) -> Result<(), StoreError> {
        self.tx
            .prepare_cached("UPDATE cells SET position = ?2 WHERE id = ?1")?
            .execute(params![cell.to_bytes(), position])?;
        Ok(())
    }

    /// Moves every cell of `document` at `from` or later by `delta` (±1), except `except`.
    ///
    /// Positions are unique per document (`UNIQUE (document, position)`), which SQLite checks
    /// row by row, so the shift runs in two passes through negative positions: first
    /// `p → -(p + delta) - 1`, then `q → -q - 1`. Neither pass can collide with another row.
    fn shift(
        &self,
        document: DocumentId,
        from: i64,
        delta: i64,
        except: Option<CellId>,
    ) -> Result<(), StoreError> {
        let document = document.to_bytes();
        let except = except.map(CellId::to_bytes);
        self.tx
            .prepare_cached(
                "UPDATE cells SET position = -(position + ?3) - 1 \
                 WHERE document = ?1 AND position >= ?2 AND id IS NOT ?4",
            )?
            .execute(params![document, from, delta, except])?;
        self.tx
            .prepare_cached(
                "UPDATE cells SET position = -position - 1 \
                 WHERE document = ?1 AND position < 0 AND position <> ?2 AND id IS NOT ?3",
            )?
            .execute(params![document, PARKED, except])?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Output
    // -----------------------------------------------------------------------------------------

    /// Publishes every line of the writer that no row records yet (spec §10.2; see the write
    /// path in [`crate::output`]): the lines still in memory are written, every chunk file
    /// written since the last commit is durable when this returns (a new chunk published under
    /// its final name, frames appended in place flushed), and the rows are part of this
    /// transaction. Returns the stream's size as it will be once committed; the writer takes
    /// it as durable at [`commit`](Self::commit). Lines below `size.lines` may then be
    /// acknowledged to the session host. The three steps of the write path at once:
    /// [`Store::prepare_publish`](crate::Store::prepare_publish),
    /// [`Publication::make_durable`](crate::output::Publication::make_durable), and
    /// [`Txn::record`].
    ///
    /// Refused with [`StoreError::OutputClosed`] unless the stream's run is running or its
    /// cell is unsealed, and with [`StoreError::StaleWriter`] if another writer published to
    /// the stream since this one was created.
    ///
    /// On any error nothing of the publish is in the transaction. What the writer already
    /// wrote, flushed, or put under its final name stays so (on disk it is a temporary file, an
    /// orphan, or frames after a recorded prefix, as after a crash), and the writer knows it:
    /// a retry with the same writer, in this transaction or a new one, records it.
    pub fn publish(&mut self, writer: &'s mut OutputWriter) -> Result<OutputSize, StoreError> {
        self.atomically(move |txn| {
            let prepared = output::prepare(
                &txn.tx,
                &txn.paths.output,
                &txn.paths.output_temp,
                txn.failpoints,
                writer,
            )?;
            match prepared {
                None => Ok(writer.durable()),
                Some(publication) => txn.record_op(writer, publication.make_durable()?),
            }
        })
    }

    /// Records a publication of `writer` whose chunk files are durable (step 3 of the write
    /// path in [`crate::output`]): its chunks' rows and the stream's size are part of this
    /// transaction, and the writer takes the lines as durable at [`commit`](Self::commit).
    /// Returns the stream's size as it will be once committed, which covers exactly the lines
    /// written when the publication was prepared; lines the writer took or wrote since wait for
    /// its next publication. Lines below `size.lines` may be acknowledged to the session host
    /// once this transaction commits.
    ///
    /// Every byte a row records is checked to be durable under its chunk's final name first;
    /// a publication that is not the last one prepared for the writer is refused
    /// ([`StoreError::Invalid`]), as are a stale writer and a closed stream, as for
    /// [`publish`](Self::publish). On any error nothing of it is in the transaction, and a new
    /// publication of the same writer records its lines.
    pub fn record(
        &mut self,
        writer: &'s mut OutputWriter,
        publication: output::DurablePublication,
    ) -> Result<OutputSize, StoreError> {
        self.atomically(move |txn| txn.record_op(writer, publication))
    }

    fn record_op(
        &mut self,
        writer: &'s mut OutputWriter,
        publication: output::DurablePublication,
    ) -> Result<OutputSize, StoreError> {
        let staged = output::record(&self.tx, self.failpoints, writer, publication)?;
        let size = staged.size();
        self.staged.push((writer, staged));
        Ok(size)
    }

    /// Removes the lines of `source` below `first_line` (spec §3.10 "Clear output" with
    /// `first_line` = its line count, §10.3 retention): the rows of the chunks entirely below
    /// it now, their files after the commit (spec §10.5: in the same operation). Returns the
    /// new size.
    pub fn remove_output(
        &mut self,
        source: OutputSource,
        first_line: u64,
    ) -> Result<OutputSize, StoreError> {
        self.atomically(|txn| txn.remove_output_op(source, first_line))
    }

    fn remove_output_op(
        &mut self,
        source: OutputSource,
        first_line: u64,
    ) -> Result<OutputSize, StoreError> {
        let (size, files) = output::remove(&self.tx, &self.paths.output, source, first_line)?;
        self.removals.extend(files);
        Ok(size)
    }

    /// The user's clear of a stream's output below `first_line` (spec §3.10 "Clear output"):
    /// [`Txn::remove_output`], recording the clear as the reason (client 2.3
    /// `OutputSize.removed`). Returns the new size.
    pub fn clear_output(
        &mut self,
        source: OutputSource,
        first_line: u64,
    ) -> Result<OutputSize, StoreError> {
        self.atomically(|txn| {
            let size = txn.remove_output_op(source, first_line)?;
            txn.record_removal(source, OutputRemoval::Cleared)?;
            Ok(OutputSize {
                removed: (size.first_line > 0).then_some(OutputRemoval::Cleared),
                ..size
            })
        })
    }

    /// Records why the lines of `source` below its first line were removed, when any were.
    fn record_removal(
        &self,
        source: OutputSource,
        reason: OutputRemoval,
    ) -> Result<(), StoreError> {
        let (column, key) = match source {
            OutputSource::Run(run) => ("run", run.to_bytes()),
            OutputSource::Cell(cell) => ("cell", cell.to_bytes()),
        };
        self.tx
            .prepare_cached(&format!(
                "UPDATE output_streams SET removed = ?2 WHERE {column} = ?1 AND first_line > 0"
            ))?
            .execute(params![key, removal_code(Some(reason))])?;
        Ok(())
    }

    /// Brings output within the store's [`Budgets`] (spec §10.3; see
    /// [`Store::set_budgets`](crate::Store::set_budgets)): while a surface holds more than its
    /// budget, or the store more than the total (chunk files, and the search index up to its
    /// share: [`Store::over_total_budget`](crate::Store::over_total_budget)), the oldest output
    /// is removed, a chunk at a
    /// time, down to 15/16 of the budget; output marked kept ([`Txn::set_output_kept`]) goes
    /// last, and a running run loses its oldest lines while it runs. Rows go now, files after
    /// the commit, as for [`Txn::remove_output`]; at most
    /// [`MAX_PRUNED_CHUNKS`](crate::output::MAX_PRUNED_CHUNKS) chunks per call, so a larger
    /// excess goes down over the next calls.
    ///
    /// Returns what was removed, one entry per stream: the daemon tells its clients through a
    /// document delta (`Document::remove_output`), which the store needs no part of (output
    /// sizes in deltas are ignored, [`Txn::apply_delta`]). Call it after the publishes and
    /// writes of a transaction; it costs three indexed reads when every budget holds.
    pub fn enforce_budgets(&mut self) -> Result<Vec<Pruned>, StoreError> {
        let budgets = self.budgets;
        self.atomically(|txn| {
            let (pruned, files) = output::enforce(&txn.tx, &txn.paths.output, budgets)?;
            txn.removals.extend(files);
            for removed in &pruned {
                txn.record_removal(removed.source, OutputRemoval::Retention)?;
            }
            Ok(pruned)
        })
    }

    /// Marks the output of a run or an output cell as kept or not: the output of a pinned or
    /// bookmarked run, which retention removes last (spec §10.3).
    pub fn set_output_kept(&mut self, source: OutputSource, kept: bool) -> Result<(), StoreError> {
        self.atomically(|txn| output::set_kept(&txn.tx, source, kept))
    }

    // -----------------------------------------------------------------------------------------
    // Console history (spec §3.3)
    // -----------------------------------------------------------------------------------------

    /// Adds a submitted command to Console's history (spec §3.3, §4.8), with the status
    /// `Queued`, then removes the oldest entries beyond the history's bounds
    /// ([`crate::history::MAX_HISTORY_ENTRIES`], [`crate::history::MAX_HISTORY_BYTES`]). Its
    /// surface must be stored.
    pub fn add_history(&mut self, entry: &NewHistoryEntry) -> Result<(), StoreError> {
        self.atomically(|txn| history::add(&txn.tx, entry))
    }

    /// Records that a run started at `at`, in `cwd` when the kernel reported one. Changes
    /// nothing when the history no longer holds the run.
    pub fn history_started(
        &mut self,
        run: RunId,
        cwd: Option<&EnvPath>,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| history::started(&txn.tx, run, cwd, at))
    }

    /// Removes the oldest history entries while there are more than `max_entries` of them or
    /// more than `max_bytes` of command text (a retention setting, spec §10.5).
    /// [`Txn::add_history`] keeps the store's own bounds by itself.
    pub fn prune_history(&mut self, max_entries: u64, max_bytes: u64) -> Result<(), StoreError> {
        self.atomically(|txn| history::prune(&txn.tx, max_entries, max_bytes))
    }

    /// Records the operation ID of a mutating request with its answer, in the transaction
    /// that makes the request's change durable (spec §7.5, [`crate::operations`]). An ID that
    /// is recorded already is replaced.
    pub fn remember_operation(
        &mut self,
        record: &crate::OperationRecord,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| crate::operations::remember(&txn.tx, record))
    }

    /// Forgets the operations answered before `before` (the end of the idempotency window).
    /// Returns how many.
    pub fn prune_operations(&mut self, before: Timestamp) -> Result<u64, StoreError> {
        self.atomically(|txn| crate::operations::prune(&txn.tx, before))
    }

    /// Records a run's final status at `at`. Changes nothing when the history no longer holds
    /// the run.
    pub fn history_finished(
        &mut self,
        run: RunId,
        status: RunStatus,
        at: Timestamp,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| history::finished(&txn.tx, run, status, at))
    }
}

fn check_name(what: &'static str, name: &str) -> Result<(), StoreError> {
    if console_domain::kernel::is_valid_name(name) {
        Ok(())
    } else {
        Err(StoreError::invalid(what, "the name is too long or has control characters"))
    }
}

fn check_view(view: &View) -> Result<(), StoreError> {
    check_name("view", &view.name)?;
    if let Some(layout) = &view.layout {
        layout.validate().map_err(|err| StoreError::invalid("view", err))?;
    }
    Ok(())
}

/// Typed output items and their assets (schema v8, [`crate::items`]).
impl Txn<'_> {
    /// Records a complete asset (spec §10.1 "content-addressed files"): its bytes become the
    /// blob of their SHA-256, published from the upload's file unless that content is stored
    /// already, then the asset's row; file first, row second (spec §10.2). Refused for an upload
    /// that is not complete.
    pub fn insert_asset(
        &mut self,
        upload: AssetUpload,
        asset: &StoredAsset,
    ) -> Result<(), StoreError> {
        let AssetUpload { pending, written, path: temp, file, hasher } = upload;
        let size = pending.size;
        // The file is closed before it is renamed.
        drop(file);
        if written != size || asset.size != size {
            let _ = remove_file_retrying(&temp);
            return Err(StoreError::invalid("asset", "the upload is not complete"));
        }
        let blob = BlobId::from_bytes(sha2::Digest::finalize(hasher).into());
        let path = items::blob_path(self.paths, &blob);
        let stored = match items::blob_size(&self.tx, &blob)? {
            Some(recorded) => std::fs::metadata(&path).is_ok_and(|meta| meta.len() == recorded),
            None => false,
        };
        if stored {
            let _ = remove_file_retrying(&temp);
        } else {
            if let Some(shard) = path.parent() {
                create_private_dir_all(shard)?;
            }
            if let Err(err) = publish_atomic(&temp, &path) {
                let _ = remove_file_retrying(&temp);
                return Err(err.into());
            }
        }
        self.atomically(|txn| {
            items::record_asset(&txn.tx, asset, &blob)?;
            items::forget_upload(&txn.tx, asset.id)
        })
    }

    /// Records how far an upload is: its `received` bytes, which [`Store::sync_asset`] made
    /// durable before (module `items`).
    ///
    /// [`Store::sync_asset`]: crate::Store::sync_asset
    pub fn record_upload(&mut self, pending: &PendingAsset) -> Result<(), StoreError> {
        self.atomically(|txn| items::record_upload(&txn.tx, pending))
    }

    /// Removes the record of an upload given up (its file goes with
    /// [`AssetUpload::discard`]).
    pub fn forget_upload(&mut self, asset: AssetId) -> Result<(), StoreError> {
        self.atomically(|txn| items::forget_upload(&txn.tx, asset))
    }

    /// Removes an asset that no item names, or whose bytes go for a quota (its item keeps its
    /// descriptor). Returns whether it was recorded. Its blob goes with its last asset.
    pub fn delete_asset(&mut self, asset: AssetId) -> Result<bool, StoreError> {
        self.atomically(|txn| {
            Ok(txn
                .tx
                .prepare_cached("DELETE FROM assets WHERE id = ?1")?
                .execute([asset.to_bytes()])?
                > 0)
        })
    }

    /// Stores an item's content: the payload the daemon validated and its whole fallback text.
    /// After the delta that adds the item.
    pub fn set_item_content(
        &mut self,
        item: ItemId,
        payload: &str,
        fallback_text: &str,
    ) -> Result<(), StoreError> {
        self.atomically(|txn| {
            let updated = txn
                .tx
                .prepare_cached("UPDATE items SET payload = ?2, fallback = ?3 WHERE id = ?1")?
                .execute(params![item.to_bytes(), payload, fallback_text])?;
            if updated == 0 {
                return Err(StoreError::not_found("item", item));
            }
            Ok(())
        })
    }
}

fn workspace_body(workspace: &Workspace) -> Result<Vec<u8>, StoreError> {
    let stored = Workspace { views: Vec::new(), ..workspace.clone() };
    encode::<_, pb::Workspace>("workspace", &stored)
}

fn kernel_body(record: &KernelSessionRecord) -> Result<Vec<u8>, StoreError> {
    let info = &record.info;
    info.launch.validate().map_err(|err| StoreError::invalid("kernel session", err))?;
    if record.ended_at.is_some() != info.state.is_final() {
        return Err(StoreError::invalid("kernel session", "an end time exactly when final"));
    }
    encode::<_, pb::KernelSessionInfo>("kernel session", info)
}

fn scroll_columns(pane: &Pane) -> Result<(Option<[u8; 16]>, Option<i64>), StoreError> {
    match pane.scroll {
        None => Ok((None, None)),
        Some(anchor) => {
            Ok((Some(anchor.cell.to_bytes()), Some(sql_int("scroll anchor", anchor.line)?)))
        }
    }
}

#[cfg(test)]
#[path = "txn_tests.rs"]
mod tests;
