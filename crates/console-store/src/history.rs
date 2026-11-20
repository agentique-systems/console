//! Console's own command history (spec §3.3: "every run of every surface, searchable,
//! filterable by workspace and directory"; §4.8 "Every submitted command is added to
//! Console's history").
//!
//! One entry per submitted command, written by the daemon in the transaction that queues the
//! run, and brought up to date when the run starts (its working directory) and ends (its
//! outcome). The history is bounded ([`MAX_HISTORY_ENTRIES`], [`MAX_HISTORY_BYTES`]): adding an
//! entry beyond either bound removes the oldest entries. Deleting a surface deletes its history
//! (spec §3.10); deleting a cell or a run does not.

use std::path::PathBuf;

use console_domain::env::EnvPath;
use console_domain::ids::{RunId, SurfaceId, WorkspaceId};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_protocol::common::convert::{run_status_from_wire, run_status_to_wire};
use rusqlite::{Connection, OptionalExtension as _, Row, params};

use crate::StoreError;
use crate::codec::id;

/// Most entries the history keeps *(tunable)*; the oldest go first.
pub const MAX_HISTORY_ENTRIES: u64 = 100_000;

/// Most bytes of command text the history keeps *(tunable)*; the oldest entries go first.
pub const MAX_HISTORY_BYTES: u64 = 64 * 1024 * 1024;

/// Most entries one [`HistoryQuery`] returns *(tunable)*.
pub const MAX_HISTORY_PAGE: usize = 1_000;

/// A command as it was submitted, for [`Txn::add_history`](crate::Txn::add_history).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewHistoryEntry {
    /// The run the command was queued as.
    pub run: RunId,
    /// The surface it was submitted in.
    pub surface: SurfaceId,
    /// The workspace whose view showed that surface, if one does.
    pub workspace: Option<WorkspaceId>,
    /// Exactly the text that was submitted.
    pub text: String,
    /// The kernel's working directory when it was submitted, as last reported.
    pub cwd: Option<EnvPath>,
    /// When it was submitted.
    pub submitted_at: Timestamp,
}

/// One entry of the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Position in submission order; later entries have larger IDs. The cursor of
    /// [`HistoryQuery::before`].
    pub id: u64,
    /// The run the command was queued as.
    pub run: RunId,
    /// The surface it was submitted in.
    pub surface: SurfaceId,
    /// The workspace whose view showed that surface, if one did.
    pub workspace: Option<WorkspaceId>,
    /// Exactly the text that was submitted.
    pub text: String,
    /// The working directory: the kernel's when the run started, or when it was submitted
    /// until then.
    pub cwd: Option<EnvPath>,
    /// When it was submitted.
    pub submitted_at: Timestamp,
    /// When it started.
    pub started_at: Option<Timestamp>,
    /// When it ended.
    pub ended_at: Option<Timestamp>,
    /// Its status: `Queued` until it starts, `Interrupted` for a run that was withdrawn or
    /// whose kernel ended before it started.
    pub status: RunStatus,
}

/// How a [`HistoryQuery`] matches command text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextMatch {
    /// The text starts with this.
    Prefix(String),
    /// The text contains this.
    Substring(String),
}

/// A query over the history: newest first, filtered by every condition given (spec §3.3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryQuery {
    /// Only entries submitted in this workspace.
    pub workspace: Option<WorkspaceId>,
    /// Only entries whose working directory is exactly this one.
    pub cwd: Option<EnvPath>,
    /// Only entries whose text matches.
    pub text: Option<TextMatch>,
    /// Only entries older than this ID (the last ID of the previous page).
    pub before: Option<u64>,
    /// At most this many entries; 0 or more than [`MAX_HISTORY_PAGE`] means that bound.
    pub limit: usize,
}

/// The two columns of a working directory: the distribution (NULL for a host path) and the
/// path text.
fn cwd_columns(cwd: Option<&EnvPath>) -> Result<(Option<&str>, Option<&str>), StoreError> {
    match cwd {
        None => Ok((None, None)),
        Some(EnvPath::Host(path)) => path
            .to_str()
            .map(|text| (None, Some(text)))
            .ok_or_else(|| StoreError::invalid("history", "the working directory is not UTF-8")),
        Some(EnvPath::Wsl { distro, path }) => Ok((Some(distro.as_str()), Some(path.as_str()))),
    }
}

fn cwd_from_columns(distro: Option<String>, path: Option<String>) -> Option<EnvPath> {
    match (distro, path) {
        (_, None) => None,
        (None, Some(path)) => Some(EnvPath::Host(PathBuf::from(path))),
        (Some(distro), Some(path)) => Some(EnvPath::Wsl { distro, path }),
    }
}

fn status_columns(status: RunStatus) -> (i64, i64) {
    let (status, code) = run_status_to_wire(status);
    (i64::from(status), i64::from(code))
}

fn sql_time(at: Timestamp) -> Result<i64, StoreError> {
    i64::try_from(at.0).map_err(|_| StoreError::invalid("history", "time out of range"))
}

/// Adds an entry, then removes the oldest entries while the history is beyond its bounds.
pub(crate) fn add(tx: &Connection, entry: &NewHistoryEntry) -> Result<(), StoreError> {
    if entry.text.len() > console_domain::limits::MAX_CELL_TEXT_BYTES {
        return Err(StoreError::invalid("history", "the text is too long"));
    }
    let (distro, cwd) = cwd_columns(entry.cwd.as_ref())?;
    let (status, code) = status_columns(RunStatus::Queued);
    tx.prepare_cached(
        "INSERT INTO history (run, surface, workspace, text, cwd_distro, cwd, \
         submitted_at_ms, status, exit_code) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute(params![
        entry.run.to_bytes(),
        entry.surface.to_bytes(),
        entry.workspace.map(WorkspaceId::to_bytes),
        entry.text,
        distro,
        cwd,
        sql_time(entry.submitted_at)?,
        status,
        code
    ])?;
    prune(tx, MAX_HISTORY_ENTRIES, MAX_HISTORY_BYTES)
}

/// Removes the oldest entries while there are more than `entries` or more than `bytes` of
/// text.
pub(crate) fn prune(tx: &Connection, entries: u64, bytes: u64) -> Result<(), StoreError> {
    loop {
        let (count, size): (u64, u64) = tx
            .prepare_cached("SELECT entries, bytes FROM history_size WHERE one = 1")?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        if count <= entries && size <= bytes {
            return Ok(());
        }
        // Over the count, remove the excess; over the byte bound alone, the oldest entry.
        let excess = if count > entries { count - entries } else { 1 };
        tx.prepare_cached(
            "DELETE FROM history WHERE id IN (SELECT id FROM history ORDER BY id LIMIT ?1)",
        )?
        .execute([excess])?;
    }
}

/// Records that the run started in `cwd` at `at`. An entry that was pruned is not recreated.
pub(crate) fn started(
    tx: &Connection,
    run: RunId,
    cwd: Option<&EnvPath>,
    at: Timestamp,
) -> Result<(), StoreError> {
    let (status, code) = status_columns(RunStatus::Running);
    match cwd {
        Some(cwd) => {
            let (distro, path) = cwd_columns(Some(cwd))?;
            tx.prepare_cached(
                "UPDATE history SET started_at_ms = ?2, status = ?3, exit_code = ?4, \
                 cwd_distro = ?5, cwd = ?6 WHERE run = ?1",
            )?
            .execute(params![
                run.to_bytes(),
                sql_time(at)?,
                status,
                code,
                distro,
                path
            ])?;
        }
        None => {
            tx.prepare_cached(
                "UPDATE history SET started_at_ms = ?2, status = ?3, exit_code = ?4 \
                 WHERE run = ?1",
            )?
            .execute(params![run.to_bytes(), sql_time(at)?, status, code])?;
        }
    }
    Ok(())
}

/// Records the run's final status at `at`. An entry that was pruned is not recreated.
pub(crate) fn finished(
    tx: &Connection,
    run: RunId,
    status: RunStatus,
    at: Timestamp,
) -> Result<(), StoreError> {
    if !status.is_finished() {
        return Err(StoreError::invalid("history", "not a final status"));
    }
    let (status, code) = status_columns(status);
    tx.prepare_cached(
        "UPDATE history SET ended_at_ms = ?2, status = ?3, exit_code = ?4 WHERE run = ?1",
    )?
    .execute(params![run.to_bytes(), sql_time(at)?, status, code])?;
    Ok(())
}

fn entry_from(row: &Row<'_>) -> rusqlite::Result<RawEntry> {
    Ok(RawEntry {
        id: row.get(0)?,
        run: row.get(1)?,
        surface: row.get(2)?,
        workspace: row.get(3)?,
        text: row.get(4)?,
        cwd_distro: row.get(5)?,
        cwd: row.get(6)?,
        submitted: row.get(7)?,
        started: row.get(8)?,
        ended: row.get(9)?,
        status: row.get(10)?,
        exit_code: row.get(11)?,
    })
}

/// A row as read, before its values are checked.
struct RawEntry {
    id: u64,
    run: [u8; 16],
    surface: [u8; 16],
    workspace: Option<[u8; 16]>,
    text: String,
    cwd_distro: Option<String>,
    cwd: Option<String>,
    submitted: u64,
    started: Option<u64>,
    ended: Option<u64>,
    status: i32,
    exit_code: i32,
}

impl RawEntry {
    fn check(self) -> Result<HistoryEntry, StoreError> {
        let status = run_status_from_wire(self.status, self.exit_code)
            .map_err(|err| StoreError::corrupt("history", err))?;
        Ok(HistoryEntry {
            id: self.id,
            run: id("history", &self.run)?,
            surface: id("history", &self.surface)?,
            workspace: self.workspace.map(|w| id("history", &w)).transpose()?,
            text: self.text,
            cwd: cwd_from_columns(self.cwd_distro, self.cwd),
            submitted_at: Timestamp(self.submitted),
            started_at: self.started.map(Timestamp),
            ended_at: self.ended.map(Timestamp),
            status,
        })
    }
}

/// The entries `query` selects, newest first.
pub(crate) fn query(
    conn: &Connection,
    query: &HistoryQuery,
) -> Result<Vec<HistoryEntry>, StoreError> {
    let limit = match query.limit {
        0 => MAX_HISTORY_PAGE,
        n => n.min(MAX_HISTORY_PAGE),
    };
    let (distro, cwd) = cwd_columns(query.cwd.as_ref())?;
    let (prefix, substring) = match &query.text {
        None => (None, None),
        Some(TextMatch::Prefix(text)) => (Some(text.as_str()), None),
        Some(TextMatch::Substring(text)) => (None, Some(text.as_str())),
    };
    let before = query.before.map(|id| i64::try_from(id).unwrap_or(i64::MAX));
    // Text is compared exactly: `substr` and `instr` take no wildcards, so a query never needs
    // escaping. Every condition is skipped when its parameter is NULL.
    let mut statement = conn.prepare_cached(
        "SELECT id, run, surface, workspace, text, cwd_distro, cwd, submitted_at_ms, \
         started_at_ms, ended_at_ms, status, exit_code FROM history \
         WHERE (?1 IS NULL OR workspace = ?1) \
           AND (?2 IS NULL OR (cwd = ?2 AND cwd_distro IS ?3)) \
           AND (?4 IS NULL OR substr(text, 1, length(?4)) = ?4) \
           AND (?5 IS NULL OR instr(text, ?5) > 0) \
           AND (?6 IS NULL OR id < ?6) \
         ORDER BY id DESC LIMIT ?7",
    )?;
    let rows = statement.query_map(
        params![
            query.workspace.map(WorkspaceId::to_bytes),
            cwd,
            distro,
            prefix,
            substring,
            before,
            limit as i64
        ],
        entry_from,
    )?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?.check()?);
    }
    Ok(entries)
}

/// The entry of `run`, if the history still holds it.
pub(crate) fn entry(conn: &Connection, run: RunId) -> Result<Option<HistoryEntry>, StoreError> {
    conn.prepare_cached(
        "SELECT id, run, surface, workspace, text, cwd_distro, cwd, submitted_at_ms, \
         started_at_ms, ended_at_ms, status, exit_code FROM history WHERE run = ?1",
    )?
    .query_row([run.to_bytes()], entry_from)
    .optional()?
    .map(RawEntry::check)
    .transpose()
}

/// One page of the history for a client's query (client protocol `query_history`, spec §3.3):
/// newest first by run ID, every filter applied by SQLite, so that a filtered page never needs a
/// scan of the whole history outside it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryPageQuery {
    /// Only entries submitted in this workspace.
    pub workspace: Option<WorkspaceId>,
    /// Only entries whose working directory is exactly this one.
    pub cwd: Option<EnvPath>,
    /// Only entries whose text matches.
    pub text: Option<TextMatch>,
    /// Compare the text ignoring the case of ASCII letters; every other character matches only
    /// itself (`console_domain::history::TextFilter::matches`).
    pub ignore_case: bool,
    /// Only entries whose run ID is lower than this one in ID order (the order of submission),
    /// whether or not its own entry still exists (`console_domain::history::comes_after`).
    pub after: Option<RunId>,
    /// At most this many entries; 0 or more than [`MAX_HISTORY_PAGE`] means that bound.
    pub limit: usize,
}

/// The entries of one [`HistoryPageQuery`] page, newest first.
pub(crate) fn page(
    conn: &Connection,
    query: &HistoryPageQuery,
) -> Result<Vec<HistoryEntry>, StoreError> {
    let limit = match query.limit {
        0 => MAX_HISTORY_PAGE,
        n => n.min(MAX_HISTORY_PAGE),
    };
    let (distro, cwd) = cwd_columns(query.cwd.as_ref())?;
    let (prefix, substring) = match &query.text {
        None => (None, None),
        Some(TextMatch::Prefix(text)) => (Some(text.as_str()), None),
        Some(TextMatch::Substring(text)) => (None, Some(text.as_str())),
    };
    // Text is compared with `substr` and `instr`, which take no wildcards, so a filter needs no
    // escaping and has no length limit (a `LIKE` pattern has one). Without case, both sides go
    // through SQLite's built-in `lower`, which folds ASCII letters only (this build has no ICU):
    // the rule of `TextFilter::matches`. `lower` keeps the length in characters, so the prefix
    // comparison stays exact. Every condition is skipped when its parameter is NULL. Run IDs
    // compare as bytes, which is their order (UUIDv7); `run` is UNIQUE and so indexed.
    let mut statement = conn.prepare_cached(
        "SELECT id, run, surface, workspace, text, cwd_distro, cwd, submitted_at_ms, \
         started_at_ms, ended_at_ms, status, exit_code FROM history \
         WHERE (?1 IS NULL OR workspace = ?1) \
           AND (?2 IS NULL OR (cwd = ?2 AND cwd_distro IS ?3)) \
           AND (?4 IS NULL OR CASE WHEN ?6 \
                THEN lower(substr(text, 1, length(?4))) = lower(?4) \
                ELSE substr(text, 1, length(?4)) = ?4 END) \
           AND (?5 IS NULL OR CASE WHEN ?6 \
                THEN instr(lower(text), lower(?5)) > 0 \
                ELSE instr(text, ?5) > 0 END) \
           AND (?7 IS NULL OR run < ?7) \
         ORDER BY run DESC LIMIT ?8",
    )?;
    let rows = statement.query_map(
        params![
            query.workspace.map(WorkspaceId::to_bytes),
            cwd,
            distro,
            prefix,
            substring,
            query.ignore_case,
            query.after.map(RunId::to_bytes),
            limit as i64
        ],
        entry_from,
    )?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?.check()?);
    }
    Ok(entries)
}
