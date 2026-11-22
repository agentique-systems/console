//! Reading metadata back: what the daemon loads at start, and a document snapshot (spec §2.2,
//! §7.4 kind 1, §10.4).
//!
//! Every value is decoded from its wire form and checked by the C-2.0 conversions and domain
//! constructors, so what comes back satisfies the domain's invariants or is reported as
//! [`StoreError::Corrupt`]. Columns are authoritative for what they hold (revisions, the bound
//! kernel session, pane state, output sizes); bodies for the rest.

use std::collections::BTreeMap;

use console_domain::document::{Document, Snapshot};
use console_domain::ids::{DocumentId, KernelSessionId, PaneId, ProfileId, RunId, WorkspaceId};
use console_domain::kernel::{KernelSessionInfo, Profile};
use console_domain::output::OutputSize;
use console_domain::time::Timestamp;
use console_domain::workspace::{ScrollAnchor, Surface, View, Workspace, WorkspaceSettings};
use console_protocol::common::pb;
use rusqlite::{Connection, OptionalExtension as _, Row};

use crate::StoreError;
use crate::codec::{cell_output_mut, clipboard_of, convert, decode, id, removal_of};

/// A stored run batch (spec §3.6; client 2.3 "Run batches"): its runs that are still stored, in
/// the order they were queued, and its rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBatch {
    /// The batch's first run, which names it (it may have been deleted with its cell since).
    pub first: RunId,
    /// Its runs still stored, in the order they were queued.
    pub runs: Vec<RunId>,
    /// Whether it runs on after a failure.
    pub continue_on_failure: bool,
}

/// Every stored workspace settings record, in workspace ID order: those that differ from the
/// defaults (spec §10.6).
pub(crate) fn workspace_settings(conn: &Connection) -> Result<Vec<WorkspaceSettings>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT workspace, revision, clipboard FROM workspace_settings ORDER BY workspace",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, [u8; 16]>(0)?, row.get::<_, u64>(1)?, row.get::<_, i64>(2)?))
    })?;
    let mut settings = Vec::new();
    for row in rows {
        let (workspace, revision, clipboard) = row?;
        settings.push(WorkspaceSettings {
            workspace: id("workspace settings", &workspace)?,
            revision,
            clipboard: clipboard_of(clipboard)?,
        });
    }
    Ok(settings)
}

/// The detection IDs of the profiles that have one, in profile ID order.
pub(crate) fn profile_detections(
    conn: &Connection,
) -> Result<Vec<(ProfileId, String)>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, detected FROM profiles WHERE detected IS NOT NULL ORDER BY id",
    )?;
    let rows = statement
        .query_map([], |row| Ok((row.get::<_, [u8; 16]>(0)?, row.get::<_, String>(1)?)))?;
    let mut detections = Vec::new();
    for row in rows {
        let (profile, detected) = row?;
        detections.push((id("profile", &profile)?, detected));
    }
    Ok(detections)
}

/// The default profile, if one is set.
pub(crate) fn default_profile(conn: &Connection) -> Result<Option<ProfileId>, StoreError> {
    let profile: Option<[u8; 16]> = conn
        .prepare_cached("SELECT profile FROM default_profile WHERE one = 1")?
        .query_row([], |row| row.get(0))
        .optional()?;
    profile.map(|profile| id("default profile", &profile)).transpose()
}

/// Every stored run batch, by its first run, with its runs in order.
pub(crate) fn run_batches(conn: &Connection) -> Result<Vec<StoredBatch>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT b.id, b.continue_on_failure, r.run FROM run_batches b \
         JOIN run_batch_runs r ON r.batch = b.id ORDER BY b.id, r.position",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, [u8; 16]>(0)?, row.get::<_, bool>(1)?, row.get::<_, [u8; 16]>(2)?))
    })?;
    let mut batches: Vec<StoredBatch> = Vec::new();
    for row in rows {
        let (first, continue_on_failure, run) = row?;
        let first: RunId = id("run batch", &first)?;
        let run: RunId = id("run batch", &run)?;
        match batches.last_mut() {
            Some(batch) if batch.first == first => batch.runs.push(run),
            _ => batches.push(StoredBatch { first, runs: vec![run], continue_on_failure }),
        }
    }
    Ok(batches)
}

/// The stored record of a kernel session (spec §2.1 "Kernel session", §6.6): what clients see
/// of it, plus what the daemon needs to restore it after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSessionRecord {
    /// Identity, surface, launch spec, level, state, size, last working directory.
    pub info: KernelSessionInfo,
    /// How many runs have started: the last execution number handed out (spec §3.6).
    pub runs_started: u64,
    /// When the kernel session was created.
    pub started_at: Timestamp,
    /// When it reached a final state; `None` exactly while it is live.
    pub ended_at: Option<Timestamp>,
}

/// The output size in the columns `lines, bytes, longest_cells, first_line, removed` from `at`.
fn output_size(row: &Row<'_>, at: usize) -> rusqlite::Result<Option<OutputSize>> {
    let lines: Option<u64> = row.get(at)?;
    Ok(match lines {
        None => None,
        Some(lines) => Some(OutputSize {
            lines,
            bytes: row.get(at + 1)?,
            longest_line_cells: row.get(at + 2)?,
            first_line: row.get(at + 3)?,
            // Not recorded for output removed before schema v7.
            removed: removal_of(row.get(at + 4)?),
        }),
    })
}

/// Every profile, in ID order.
pub(crate) fn profiles(conn: &Connection) -> Result<Vec<Profile>, StoreError> {
    let mut statement = conn.prepare_cached("SELECT body FROM profiles ORDER BY id")?;
    let bodies = statement.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
    let mut profiles = Vec::new();
    for body in bodies {
        profiles.push(convert("profile", decode::<pb::Profile>("profile", &body?)?)?);
    }
    Ok(profiles)
}

/// The views of a workspace in sidebar order.
fn view_ids(conn: &Connection, workspace: &[u8; 16]) -> Result<Vec<Vec<u8>>, StoreError> {
    let mut statement =
        conn.prepare_cached("SELECT id FROM views WHERE workspace = ?1 ORDER BY position")?;
    let ids = statement.query_map([workspace], |row| row.get::<_, Vec<u8>>(0))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

/// Every workspace, in ID order, with its views in sidebar order.
pub(crate) fn workspaces(conn: &Connection) -> Result<Vec<Workspace>, StoreError> {
    let mut statement =
        conn.prepare_cached("SELECT id, revision, body FROM workspaces ORDER BY id")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, [u8; 16]>(0)?, row.get::<_, u64>(1)?, row.get::<_, Vec<u8>>(2)?))
    })?;
    let mut workspaces = Vec::new();
    for row in rows {
        let (key, revision, body) = row?;
        let mut wire = decode::<pb::Workspace>("workspace", &body)?;
        wire.id = key.to_vec();
        wire.revision = revision;
        wire.views = view_ids(conn, &key)?;
        workspaces.push(convert("workspace", wire)?);
    }
    Ok(workspaces)
}

/// The views of `workspace` in sidebar order, open and archived, with their pane state.
pub(crate) fn views(conn: &Connection, workspace: WorkspaceId) -> Result<Vec<View>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, revision, body FROM views WHERE workspace = ?1 ORDER BY position",
    )?;
    let rows = statement.query_map([workspace.to_bytes()], |row| {
        Ok((row.get::<_, [u8; 16]>(0)?, row.get::<_, u64>(1)?, row.get::<_, Vec<u8>>(2)?))
    })?;
    let mut views = Vec::new();
    for row in rows {
        let (key, revision, body) = row?;
        let mut wire = decode::<pb::View>("view", &body)?;
        wire.id = key.to_vec();
        wire.workspace = workspace.to_bytes().to_vec();
        wire.revision = revision;
        let mut view: View = convert("view", wire)?;
        apply_pane_state(conn, &mut view)?;
        views.push(view);
    }
    Ok(views)
}

/// Sets each pane's scroll anchor and follow mode from `view_panes`, and checks that the rows
/// are exactly the panes of the layout, showing the same surfaces.
fn apply_pane_state(conn: &Connection, view: &mut View) -> Result<(), StoreError> {
    let corrupt = |reason| StoreError::corrupt("view panes", reason);
    let mut statement = conn.prepare_cached(
        "SELECT pane, surface, scroll_cell, scroll_line, follow FROM view_panes WHERE view = ?1",
    )?;
    let rows = statement.query_map([view.id.to_bytes()], |row| {
        Ok((
            row.get::<_, [u8; 16]>(0)?,
            row.get::<_, [u8; 16]>(1)?,
            row.get::<_, Option<[u8; 16]>>(2)?,
            row.get::<_, Option<u64>>(3)?,
            row.get::<_, bool>(4)?,
        ))
    })?;
    let surfaces: BTreeMap<PaneId, _> = view.panes().iter().map(|p| (p.id, p.surface)).collect();
    let mut seen = 0usize;
    for row in rows {
        let (pane, surface, scroll_cell, scroll_line, follow) = row?;
        let pane: PaneId = id("pane", &pane)?;
        if surfaces.get(&pane).map(|s| s.to_bytes()) != Some(surface) {
            return Err(corrupt("a row does not match the layout"));
        }
        let scroll = match (scroll_cell, scroll_line) {
            (Some(cell), Some(line)) => {
                Some(ScrollAnchor { cell: id("scroll anchor", &cell)?, line })
            }
            _ => None,
        };
        view.set_pane_state(pane, scroll, follow).map_err(|e| corrupt_err(&e))?;
        seen += 1;
    }
    if seen != surfaces.len() {
        return Err(corrupt("a pane of the layout has no row"));
    }
    Ok(())
}

fn corrupt_err(err: &impl std::fmt::Display) -> StoreError {
    StoreError::corrupt("view panes", err)
}

/// Every surface, in ID order.
pub(crate) fn surfaces(conn: &Connection) -> Result<Vec<Surface>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, document, profile, kernel, revision, body FROM surfaces ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, [u8; 16]>(0)?,
            row.get::<_, [u8; 16]>(1)?,
            row.get::<_, [u8; 16]>(2)?,
            row.get::<_, Option<[u8; 16]>>(3)?,
            row.get::<_, u64>(4)?,
            row.get::<_, Vec<u8>>(5)?,
        ))
    })?;
    let mut surfaces = Vec::new();
    for row in rows {
        let (key, document, profile, kernel, revision, body) = row?;
        let mut wire = decode::<pb::Surface>("surface", &body)?;
        wire.id = key.to_vec();
        wire.document = document.to_vec();
        wire.profile = profile.to_vec();
        wire.kernel = kernel.map(|k| k.to_vec()).unwrap_or_default();
        wire.revision = revision;
        surfaces.push(convert("surface", wire)?);
    }
    Ok(surfaces)
}

/// Every kernel session record, in ID order (which is creation order, spec §2.4).
pub(crate) fn kernel_sessions(conn: &Connection) -> Result<Vec<KernelSessionRecord>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, surface, live, runs_started, started_at_ms, ended_at_ms, body \
         FROM kernel_sessions ORDER BY id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, [u8; 16]>(0)?,
            row.get::<_, [u8; 16]>(1)?,
            row.get::<_, bool>(2)?,
            row.get::<_, u64>(3)?,
            row.get::<_, u64>(4)?,
            row.get::<_, Option<u64>>(5)?,
            row.get::<_, Vec<u8>>(6)?,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        let (key, surface, live, runs_started, started, ended, body) = row?;
        let mut wire = decode::<pb::KernelSessionInfo>("kernel session", &body)?;
        wire.id = key.to_vec();
        wire.surface = surface.to_vec();
        let info: KernelSessionInfo = convert("kernel session", wire)?;
        if info.state.is_live() != live {
            return Err(StoreError::corrupt("kernel session", "state and live flag disagree"));
        }
        records.push(KernelSessionRecord {
            info,
            runs_started,
            started_at: Timestamp(started),
            ended_at: ended.map(Timestamp),
        });
    }
    Ok(records)
}

/// The acknowledged `through_seq` of a kernel session's host (C-2.0 host protocol).
pub(crate) fn acked_seq(conn: &Connection, kernel: KernelSessionId) -> Result<u64, StoreError> {
    conn.prepare_cached("SELECT acked_seq FROM kernel_sessions WHERE id = ?1")?
        .query_row([kernel.to_bytes()], |row| row.get(0))
        .optional()?
        .ok_or_else(|| StoreError::not_found("kernel session", kernel))
}

/// A pane's input draft (spec §3.3); `None` when it has none.
pub(crate) fn pane_draft(conn: &Connection, pane: PaneId) -> Result<Option<String>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT draft FROM pane_drafts WHERE pane = ?1")?
        .query_row([pane.to_bytes()], |row| row.get(0))
        .optional()?)
}

/// A document with all its cells and runs, checked by [`Document::from_snapshot`]
/// (spec §7.4 kind 1). Output sizes come from the output streams.
pub(crate) fn document(conn: &Connection, document: DocumentId) -> Result<Document, StoreError> {
    let key = document.to_bytes();
    let (surface, seq): ([u8; 16], u64) = conn
        .prepare_cached("SELECT surface, seq FROM documents WHERE id = ?1")?
        .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?
        .ok_or_else(|| StoreError::not_found("document", document))?;

    let mut statement = conn.prepare_cached(
        "SELECT c.id, c.revision, c.body, s.lines, s.bytes, s.longest_cells, s.first_line, \
         s.removed FROM cells c LEFT JOIN output_streams s ON s.cell = c.id \
         WHERE c.document = ?1 ORDER BY c.position",
    )?;
    let rows = statement.query_map([key], |row| {
        Ok((
            row.get::<_, [u8; 16]>(0)?,
            row.get::<_, u64>(1)?,
            row.get::<_, Vec<u8>>(2)?,
            output_size(row, 3)?,
        ))
    })?;
    let mut cells = Vec::new();
    for row in rows {
        let (cell_key, revision, body, size) = row?;
        let mut wire = decode::<pb::Cell>("cell", &body)?;
        wire.id = cell_key.to_vec();
        wire.revision = revision;
        let mut cell = convert("cell", wire)?;
        match (cell_output_mut(&mut cell), size) {
            (Some(slot), Some(size)) => *slot = size,
            (None, None) => {}
            _ => return Err(StoreError::corrupt("cell", "output stream does not match the kind")),
        }
        cells.push(cell);
    }

    let mut statement = conn.prepare_cached(
        "SELECT r.body, r.pinned, r.bookmarked, s.lines, s.bytes, s.longest_cells, s.first_line, \
         s.removed FROM runs r JOIN cells c ON c.id = r.cell \
         LEFT JOIN output_streams s ON s.run = r.id WHERE c.document = ?1 ORDER BY r.id",
    )?;
    let rows = statement.query_map([key], |row| {
        Ok((
            row.get::<_, Vec<u8>>(0)?,
            row.get::<_, bool>(1)?,
            row.get::<_, bool>(2)?,
            output_size(row, 3)?,
        ))
    })?;
    let mut runs = Vec::new();
    for row in rows {
        let (body, pinned, bookmarked, size) = row?;
        let mut wire = decode::<pb::Run>("run", &body)?;
        let size = size.ok_or_else(|| StoreError::corrupt("run", "no output stream"))?;
        wire.output = Some(size.into());
        // The marks' columns are authoritative (schema v7).
        wire.pinned = pinned;
        wire.bookmarked = bookmarked;
        runs.push(convert("run", wire)?);
    }

    // Typed output items are not stored: a stored document has none.
    let snapshot = Snapshot {
        document,
        surface: id("document", &surface)?,
        seq,
        cells,
        runs,
        items: Vec::new(),
    };
    Document::from_snapshot(snapshot).map_err(|err| StoreError::corrupt("document", err))
}
