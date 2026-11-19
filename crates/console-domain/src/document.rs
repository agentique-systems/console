//! Documents: the ordered cells of a surface and their runs (spec §2.1–§2.3, §3.6, §4.5), and
//! the snapshot-plus-deltas form in which clients receive them (spec §7.4 kind 1).
//!
//! The daemon changes a [`Document`] only through its operations ([`Document::insert_cell`],
//! [`Document::run_cell`], [`Document::start_run`], …). Each operation checks its preconditions,
//! then produces a [`Delta`]: an ordered list of [`DocumentChange`]s with the next per-document
//! sequence number. The daemon applies that delta to itself with [`Document::apply`], the same
//! function a client's replica uses, so a replica that installs a [`Snapshot`] at sequence `k`
//! and applies the deltas `k+1, k+2, …` in order holds exactly the daemon's document.
//!
//! Rules enforced on every delta, from the daemon or not:
//!
//! * sequence numbers increase by exactly 1 per delta, starting at 1;
//! * a cell's kind never changes, and its revision increases on every content change;
//! * a run first appears `Queued`; its cell, kernel session, text, and origin never change;
//! * when a run starts, its execution number is greater than every other execution number of its
//!   kernel session, and no other run of that kernel session is `Running` (spec §3.6);
//! * a finished run never changes again, except that its output lines may be removed
//!   (spec P-06, §10.3);
//! * a command cell lists exactly the runs whose `cell` is that cell.
//!
//! When [`Document::apply`] fails, the document may hold part of the delta: a replica discards
//! itself and resubscribes. Daemon operations check everything first, so the deltas they build
//! always apply.

use std::collections::{BTreeMap, BTreeSet};

use crate::env::EnvPath;
use crate::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use crate::kernel::LostReason;
use crate::limits::{MAX_CELL_TEXT_BYTES, MAX_RUNS_PER_CELL};
use crate::output::{OutputSize, OutputSource};
use crate::run::{Run, RunError, RunOrigin, RunStatus};
use crate::time::Timestamp;

/// A command cell: command text for the surface's kernel, plus its runs (spec §2.3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandCell {
    /// The command text. Editable until the first run; afterwards it is the text of the most
    /// recently submitted run.
    pub text: String,
    /// The edited text for the next run, once the cell has runs (spec §3.6 "Edit and run").
    pub draft: Option<String>,
    /// The cell's runs, oldest first (its run history, spec §3.6).
    pub runs: Vec<RunId>,
}

/// Terminal output that belongs to no run: a burst of background output (spec §4.5 rule 2), or
/// a kernel's startup output (spec §4.4 item 7). Its lines are fetched with
/// [`OutputSource::Cell`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputCell {
    /// The kernel session that produced the output (spec §9.1 provenance).
    pub kernel_session: KernelSessionId,
    /// When the first byte arrived.
    pub started_at: Timestamp,
    /// Size of the output.
    pub output: OutputSize,
    /// No further line will be appended.
    pub sealed: bool,
}

/// A notice of Console's own (spec §2.3 `System`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemNotice {
    /// "Kernel restarted": this new kernel session now serves the surface (spec §3.10, §6.6).
    KernelRestarted {
        /// The new kernel session.
        kernel_session: KernelSessionId,
    },
    /// "Session ended — system restart / engine stopped / WSL stopped" (spec §10.4).
    SessionEnded {
        /// The kernel session that ended.
        kernel_session: KernelSessionId,
        /// Why it ended.
        reason: LostReason,
    },
    /// "Kernel startup output", shown collapsed (spec §4.4 item 7).
    StartupOutput(OutputCell),
}

/// What a cell holds (spec §2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellKind {
    /// Command text and its runs.
    Command(CommandCell),
    /// Notes; always editable, never executable.
    Markdown {
        /// Markdown source.
        source: String,
    },
    /// Output not tied to a command.
    Output(OutputCell),
    /// A notice of Console's own.
    System(SystemNotice),
}

/// One unit of a document (spec §2.1, §2.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell {
    /// Identity.
    pub id: CellId,
    /// Content.
    pub kind: CellKind,
    /// Bumped by every content change; the concurrency token of edits (spec §7.3). Moving a
    /// cell does not change it.
    pub revision: u64,
}

/// Content for a cell a client inserts (spec §3.6 "Insert anywhere").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewCell {
    /// A command cell with no runs.
    Command(String),
    /// A Markdown cell.
    Markdown(String),
}

/// One change inside a [`Delta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentChange {
    /// A cell was inserted after `after` (`None`: at the start).
    CellInserted {
        /// The cell that now precedes it.
        after: Option<CellId>,
        /// The new cell.
        cell: Cell,
    },
    /// A cell's content changed (with a higher revision).
    CellUpdated(Cell),
    /// A cell moved after `after` (`None`: to the start). Its runs are unchanged (spec §3.6).
    CellMoved {
        /// The cell that moved.
        cell: CellId,
        /// The cell that now precedes it.
        after: Option<CellId>,
    },
    /// A cell was deleted, with its runs.
    CellDeleted(CellId),
    /// A run was created or changed.
    RunUpdated(Run),
    /// A run that never started was withdrawn from the queue.
    RunRemoved(RunId),
}

/// The changes of one document transaction, with its sequence number (spec §7.4 kind 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    /// The document.
    pub document: DocumentId,
    /// Per-document sequence number: 1 for the first delta, then +1 for each.
    pub seq: u64,
    /// The changes, applied in order.
    pub changes: Vec<DocumentChange>,
}

/// A document's complete metadata at one sequence number (spec §7.4 kind 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The document.
    pub document: DocumentId,
    /// The surface that owns it.
    pub surface: SurfaceId,
    /// The sequence number of the last delta it includes; 0 for a new document.
    pub seq: u64,
    /// The cells, in document order.
    pub cells: Vec<Cell>,
    /// Every run of every command cell.
    pub runs: Vec<Run>,
}

/// A document operation or delta that cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DocumentError {
    /// The caller's revision is not the cell's current one (spec §7.3 `StaleRevision`).
    #[error("stale revision: expected {expected}, cell is at {actual}")]
    StaleRevision {
        /// Revision the caller based its edit on.
        expected: u64,
        /// The cell's current revision.
        actual: u64,
    },
    /// No such cell.
    #[error("cell {0} is not in this document")]
    CellNotFound(CellId),
    /// No such run.
    #[error("run {0} is not in this document")]
    RunNotFound(RunId),
    /// A cell with this ID exists already.
    #[error("cell {0} already exists")]
    DuplicateCell(CellId),
    /// A run with this ID exists already.
    #[error("run {0} already exists")]
    DuplicateRun(RunId),
    /// The cell cannot be changed this way: output and system cells are not editable, and only
    /// command cells run.
    #[error("cell {0} cannot be changed this way")]
    WrongCellKind(CellId),
    /// The run's status does not allow the operation.
    #[error("run {run} is {status:?}")]
    WrongRunStatus {
        /// The run.
        run: RunId,
        /// Its status.
        status: RunStatus,
    },
    /// The run would break the order of execution of its kernel session: its number is not
    /// greater than every earlier one, or another run of that kernel session is running
    /// (spec §3.6).
    #[error("run {0} breaks its kernel session's order of execution")]
    ExecutionOrder(RunId),
    /// The command cell lists [`MAX_RUNS_PER_CELL`] runs already.
    #[error("cell {0} has the most runs a cell can list")]
    TooManyRuns(CellId),
    /// A finished run would change (spec P-06).
    #[error("run {0} is finished and cannot change")]
    FinishedRun(RunId),
    /// The run record is inconsistent.
    #[error("run {run}: {error}")]
    InvalidRun {
        /// The run.
        run: RunId,
        /// What is wrong.
        error: RunError,
    },
    /// A cell's content is invalid.
    #[error("cell {cell}: {reason}")]
    InvalidCell {
        /// The cell.
        cell: CellId,
        /// What is wrong.
        reason: &'static str,
    },
    /// An output size went down, or a sealed output grew.
    #[error("output of {0:?} cannot change this way")]
    OutputChange(OutputSource),
    /// The delta is for another document.
    #[error("delta is for another document")]
    WrongDocument,
    /// The delta's sequence number is not the next one (spec §7.4: a gap means resubscribe).
    #[error("expected delta {expected}, got {got}")]
    OutOfSequence {
        /// The next sequence number.
        expected: u64,
        /// The one received.
        got: u64,
    },
    /// The delta or snapshot breaks a rule of the module documentation.
    #[error("inconsistent document: {0}")]
    Inconsistent(&'static str),
}

type Result<T, E = DocumentError> = std::result::Result<T, E>;

fn check_text(cell: CellId, text: &str) -> Result<()> {
    if text.len() > MAX_CELL_TEXT_BYTES {
        return Err(DocumentError::InvalidCell { cell, reason: "text is too long" });
    }
    if text.contains('\0') {
        return Err(DocumentError::InvalidCell { cell, reason: "text contains NUL" });
    }
    Ok(())
}

impl Cell {
    /// Checks the cell on its own: revision at least 1; texts at most [`MAX_CELL_TEXT_BYTES`]
    /// without NUL; a draft only once the cell has runs, and different from the text; no run
    /// listed twice; valid output sizes.
    pub fn validate(&self) -> Result<()> {
        let invalid = |reason| Err(DocumentError::InvalidCell { cell: self.id, reason });
        if self.revision == 0 {
            return invalid("revision 0");
        }
        match &self.kind {
            CellKind::Command(command) => {
                check_text(self.id, &command.text)?;
                if let Some(draft) = &command.draft {
                    check_text(self.id, draft)?;
                    if command.runs.is_empty() || *draft == command.text {
                        return invalid("draft without runs, or equal to the text");
                    }
                }
                let unique: BTreeSet<_> = command.runs.iter().collect();
                if unique.len() != command.runs.len() {
                    return invalid("a run is listed twice");
                }
                if command.runs.len() > MAX_RUNS_PER_CELL {
                    return invalid("too many runs");
                }
            }
            CellKind::Markdown { source } => check_text(self.id, source)?,
            CellKind::Output(output) | CellKind::System(SystemNotice::StartupOutput(output)) => {
                if !output.output.is_valid() {
                    return invalid("invalid output size");
                }
            }
            CellKind::System(_) => {}
        }
        Ok(())
    }

    /// The output this cell holds itself (`Output` cells and startup output).
    #[must_use]
    pub fn output(&self) -> Option<&OutputCell> {
        match &self.kind {
            CellKind::Output(output) | CellKind::System(SystemNotice::StartupOutput(output)) => {
                Some(output)
            }
            _ => None,
        }
    }

    fn output_mut(&mut self) -> Option<&mut OutputCell> {
        match &mut self.kind {
            CellKind::Output(output) | CellKind::System(SystemNotice::StartupOutput(output)) => {
                Some(output)
            }
            _ => None,
        }
    }

    fn same_kind(&self, other: &Cell) -> bool {
        match (&self.kind, &other.kind) {
            (CellKind::Command(_), CellKind::Command(_))
            | (CellKind::Markdown { .. }, CellKind::Markdown { .. })
            | (CellKind::Output(_), CellKind::Output(_))
            | (
                CellKind::System(SystemNotice::StartupOutput(_)),
                CellKind::System(SystemNotice::StartupOutput(_)),
            ) => true,
            // Other notices never change once inserted.
            _ => false,
        }
    }
}

fn check_output_change(source: OutputSource, old: &OutputCell, new: &OutputCell) -> Result<()> {
    let fixed = old.kernel_session == new.kernel_session && old.started_at == new.started_at;
    let size_ok = if old.sealed {
        new.sealed && old.output.only_removes(&new.output)
    } else {
        old.output.can_become(&new.output)
    };
    if fixed && size_ok { Ok(()) } else { Err(DocumentError::OutputChange(source)) }
}

/// The ordered cells of one surface and their runs (spec §2.1 "Document").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    id: DocumentId,
    surface: SurfaceId,
    cells: Vec<Cell>,
    runs: BTreeMap<RunId, Run>,
    seq: u64,
}

#[derive(Default)]
struct Touched {
    cells: BTreeSet<CellId>,
    runs: BTreeSet<RunId>,
}

impl Document {
    /// An empty document of `surface` at sequence 0.
    #[must_use]
    pub fn new(id: DocumentId, surface: SurfaceId) -> Self {
        Self { id, surface, cells: Vec::new(), runs: BTreeMap::new(), seq: 0 }
    }

    /// Identity.
    #[must_use]
    pub fn id(&self) -> DocumentId {
        self.id
    }

    /// The surface that owns this document (spec §2.2).
    #[must_use]
    pub fn surface(&self) -> SurfaceId {
        self.surface
    }

    /// The sequence number of the last applied delta.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The cells, in document order.
    #[must_use]
    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    /// A cell by ID.
    #[must_use]
    pub fn cell(&self, id: CellId) -> Option<&Cell> {
        self.cells.iter().find(|c| c.id == id)
    }

    /// A run by ID.
    #[must_use]
    pub fn run(&self, id: RunId) -> Option<&Run> {
        self.runs.get(&id)
    }

    /// Every run, ordered by ID (which is creation order).
    pub fn runs(&self) -> impl Iterator<Item = &Run> {
        self.runs.values()
    }

    /// The complete metadata at the current sequence number.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            document: self.id,
            surface: self.surface,
            seq: self.seq,
            cells: self.cells.clone(),
            runs: self.runs.values().cloned().collect(),
        }
    }

    /// Installs a snapshot after checking every rule of the module documentation.
    pub fn from_snapshot(snapshot: Snapshot) -> Result<Document> {
        let broken = DocumentError::Inconsistent("a cell and its runs disagree");
        let mut document = Document::new(snapshot.document, snapshot.surface);
        document.seq = snapshot.seq;
        let mut cells = BTreeSet::new();
        // Which cell lists each run: a run listed twice, or by no cell, is inconsistent.
        let mut listed: BTreeMap<RunId, CellId> = BTreeMap::new();
        for cell in &snapshot.cells {
            cell.validate()?;
            if !cells.insert(cell.id) {
                return Err(DocumentError::DuplicateCell(cell.id));
            }
            if let CellKind::Command(command) = &cell.kind {
                for run in &command.runs {
                    if listed.insert(*run, cell.id).is_some() {
                        return Err(broken);
                    }
                }
            }
        }
        document.cells = snapshot.cells;
        let mut numbers = BTreeSet::new();
        let mut running = BTreeSet::new();
        for run in snapshot.runs {
            run.validate().map_err(|error| DocumentError::InvalidRun { run: run.id, error })?;
            if listed.get(&run.id) != Some(&run.cell) {
                return Err(broken);
            }
            if let Some(n) = run.execution_number
                && !numbers.insert((run.kernel_session, n))
            {
                return Err(DocumentError::ExecutionOrder(run.id));
            }
            if run.status == RunStatus::Running && !running.insert(run.kernel_session) {
                return Err(DocumentError::ExecutionOrder(run.id));
            }
            if let Some(old) = document.runs.insert(run.id, run) {
                return Err(DocumentError::DuplicateRun(old.id));
            }
        }
        if document.runs.len() != listed.len() {
            return Err(broken);
        }
        Ok(document)
    }

    /// Applies the next delta (spec §7.4: in order, no gaps). On error a replica must discard
    /// this document and resubscribe.
    pub fn apply(&mut self, delta: &Delta) -> Result<()> {
        if delta.document != self.id {
            return Err(DocumentError::WrongDocument);
        }
        let expected = self.seq + 1;
        if delta.seq != expected {
            return Err(DocumentError::OutOfSequence { expected, got: delta.seq });
        }
        if delta.changes.is_empty() {
            return Err(DocumentError::Inconsistent("empty delta"));
        }
        let mut touched = Touched::default();
        for change in &delta.changes {
            self.apply_change(change, &mut touched)?;
        }
        self.check_references(&touched)?;
        self.seq = delta.seq;
        Ok(())
    }

    fn index(&self, id: CellId) -> Result<usize> {
        self.cells.iter().position(|c| c.id == id).ok_or(DocumentError::CellNotFound(id))
    }

    fn position_after(&self, after: Option<CellId>) -> Result<usize> {
        match after {
            None => Ok(0),
            Some(id) => Ok(self.index(id)? + 1),
        }
    }

    fn apply_change(&mut self, change: &DocumentChange, touched: &mut Touched) -> Result<()> {
        match change {
            DocumentChange::CellInserted { after, cell } => {
                if self.index(cell.id).is_ok() {
                    return Err(DocumentError::DuplicateCell(cell.id));
                }
                let at = self.position_after(*after)?;
                cell.validate()?;
                self.cells.insert(at, cell.clone());
                touched.cells.insert(cell.id);
            }
            DocumentChange::CellUpdated(cell) => {
                let at = self.index(cell.id)?;
                let old = &self.cells[at];
                if !old.same_kind(cell) {
                    return Err(DocumentError::WrongCellKind(cell.id));
                }
                if cell.revision <= old.revision {
                    return Err(DocumentError::Inconsistent("cell revision did not increase"));
                }
                cell.validate()?;
                if let (Some(before), Some(after)) = (old.output(), cell.output()) {
                    check_output_change(OutputSource::Cell(cell.id), before, after)?;
                }
                self.cells[at] = cell.clone();
                touched.cells.insert(cell.id);
            }
            DocumentChange::CellMoved { cell, after } => {
                if *after == Some(*cell) {
                    return Err(DocumentError::Inconsistent("cell moved after itself"));
                }
                if let Some(anchor) = after {
                    self.index(*anchor)?;
                }
                let moved = self.cells.remove(self.index(*cell)?);
                let at = self.position_after(*after)?;
                self.cells.insert(at, moved);
            }
            DocumentChange::CellDeleted(id) => {
                let at = self.index(*id)?;
                if let CellKind::Command(command) = &self.cells[at].kind {
                    for run in &command.runs {
                        if let Some(active) = self.runs.get(run).filter(|r| !r.is_finished()) {
                            return Err(DocumentError::WrongRunStatus {
                                run: active.id,
                                status: active.status,
                            });
                        }
                    }
                    for run in &command.runs {
                        self.runs.remove(run);
                    }
                }
                self.cells.remove(at);
            }
            DocumentChange::RunUpdated(run) => {
                run.validate().map_err(|error| DocumentError::InvalidRun { run: run.id, error })?;
                match self.runs.get(&run.id) {
                    None if run.status == RunStatus::Queued => {}
                    None => {
                        return Err(DocumentError::Inconsistent("a run must first appear queued"));
                    }
                    Some(old) => self.check_transition(old, run)?,
                }
                self.runs.insert(run.id, run.clone());
                touched.runs.insert(run.id);
            }
            DocumentChange::RunRemoved(id) => {
                let old = self.runs.get(id).ok_or(DocumentError::RunNotFound(*id))?;
                if old.status != RunStatus::Queued {
                    return Err(DocumentError::WrongRunStatus { run: *id, status: old.status });
                }
                touched.cells.insert(old.cell);
                self.runs.remove(id);
            }
        }
        Ok(())
    }

    fn check_transition(&self, old: &Run, new: &Run) -> Result<()> {
        let identity = old.cell == new.cell
            && old.kernel_session == new.kernel_session
            && old.submitted_text == new.submitted_text
            && old.origin == new.origin;
        if !identity {
            return Err(DocumentError::Inconsistent(
                "a run's cell, kernel, text, or origin changed",
            ));
        }
        if old.is_finished() {
            let same_apart_from_output = Run { output: old.output, ..new.clone() } == *old;
            if same_apart_from_output && old.output.only_removes(&new.output) {
                return Ok(());
            }
            return Err(DocumentError::FinishedRun(old.id));
        }
        if new.status == RunStatus::Queued {
            return if new == old {
                Ok(())
            } else {
                Err(DocumentError::Inconsistent("a run went back to queued"))
            };
        }
        if old.status == RunStatus::Running {
            let started_same = old.execution_number == new.execution_number
                && old.started_at == new.started_at
                && old.cwd_before == new.cwd_before
                && old.verified == new.verified
                && old.type_ahead_discarded == new.type_ahead_discarded;
            if !started_same || (old.interactive && !new.interactive) {
                return Err(DocumentError::Inconsistent("a started run's start changed"));
            }
            if !old.output.can_become(&new.output) {
                return Err(DocumentError::OutputChange(OutputSource::Run(old.id)));
            }
            return Ok(());
        }
        // Queued → Running or finished.
        if let Some(number) = new.execution_number {
            let in_order = self
                .runs
                .values()
                .filter(|r| r.kernel_session == new.kernel_session && r.id != new.id)
                .all(|r| {
                    r.execution_number.is_none_or(|n| n < number)
                        && (new.status != RunStatus::Running || r.status != RunStatus::Running)
                });
            if !in_order {
                return Err(DocumentError::ExecutionOrder(new.id));
            }
        }
        Ok(())
    }

    /// A command cell lists exactly the runs whose `cell` is that cell: checked for the cells
    /// and runs a delta touched.
    fn check_references(&self, touched: &Touched) -> Result<()> {
        let broken = Err(DocumentError::Inconsistent("a cell and its runs disagree"));
        for id in &touched.cells {
            let Some(CellKind::Command(command)) = self.cell(*id).map(|c| &c.kind) else {
                continue;
            };
            if command.runs.iter().any(|run| self.runs.get(run).is_none_or(|r| r.cell != *id)) {
                return broken;
            }
            if self.runs.values().filter(|r| r.cell == *id).count() != command.runs.len() {
                return broken;
            }
        }
        for id in &touched.runs {
            let Some(run) = self.runs.get(id) else { continue };
            let listed = self.cell(run.cell).is_some_and(|cell| {
                matches!(&cell.kind, CellKind::Command(command) if command.runs.contains(id))
            });
            if !listed {
                return broken;
            }
        }
        Ok(())
    }

    fn commit(&mut self, changes: Vec<DocumentChange>) -> Result<Delta> {
        let delta = Delta { document: self.id, seq: self.seq + 1, changes };
        self.apply(&delta)?;
        Ok(delta)
    }

    fn cell_at_revision(&self, id: CellId, expected_revision: u64) -> Result<&Cell> {
        let cell = self.cell(id).ok_or(DocumentError::CellNotFound(id))?;
        if cell.revision != expected_revision {
            return Err(DocumentError::StaleRevision {
                expected: expected_revision,
                actual: cell.revision,
            });
        }
        Ok(cell)
    }

    fn existing_run(&self, id: RunId) -> Result<&Run> {
        self.runs.get(&id).ok_or(DocumentError::RunNotFound(id))
    }

    /// Inserts a command or Markdown cell after `after` (`None`: at the start) (spec §3.6
    /// "Insert anywhere").
    pub fn insert_cell(
        &mut self,
        id: CellId,
        after: Option<CellId>,
        content: NewCell,
    ) -> Result<Delta> {
        let kind = match content {
            NewCell::Command(text) => {
                CellKind::Command(CommandCell { text, draft: None, runs: Vec::new() })
            }
            NewCell::Markdown(source) => CellKind::Markdown { source },
        };
        self.commit(vec![DocumentChange::CellInserted {
            after,
            cell: Cell { id, kind, revision: 1 },
        }])
    }

    /// Edits a cell at `expected_revision` (spec §2.3, §3.6): a command cell's text until its
    /// first run, its draft afterwards; a Markdown cell's source. Output and system cells are
    /// not editable.
    pub fn edit_cell(&mut self, id: CellId, expected_revision: u64, text: String) -> Result<Delta> {
        let mut cell = self.cell_at_revision(id, expected_revision)?.clone();
        match &mut cell.kind {
            CellKind::Command(command) if command.runs.is_empty() => command.text = text,
            CellKind::Command(command) => {
                command.draft = (text != command.text).then_some(text);
            }
            CellKind::Markdown { source } => *source = text,
            CellKind::Output(_) | CellKind::System(_) => {
                return Err(DocumentError::WrongCellKind(id));
            }
        }
        cell.revision += 1;
        self.commit(vec![DocumentChange::CellUpdated(cell)])
    }

    /// Moves a cell after `after` (`None`: to the start). Never changes or re-executes a run
    /// (spec §3.6).
    pub fn move_cell(&mut self, id: CellId, after: Option<CellId>) -> Result<Delta> {
        self.commit(vec![DocumentChange::CellMoved { cell: id, after }])
    }

    /// Deletes a cell at `expected_revision`, with its runs. Refused while one of its runs is
    /// queued or running.
    pub fn delete_cell(&mut self, id: CellId, expected_revision: u64) -> Result<Delta> {
        self.cell_at_revision(id, expected_revision)?;
        self.commit(vec![DocumentChange::CellDeleted(id)])
    }

    /// Appends a command cell for `text` and queues its first run (spec §3.2: submitting the
    /// input editor appends a command cell and runs it).
    pub fn append_command(
        &mut self,
        cell: CellId,
        run: RunId,
        kernel_session: KernelSessionId,
        text: String,
        origin: RunOrigin,
    ) -> Result<Delta> {
        if self.runs.contains_key(&run) {
            return Err(DocumentError::DuplicateRun(run));
        }
        let queued = Run::queued(run, cell, kernel_session, text.clone(), origin)
            .map_err(|error| DocumentError::InvalidRun { run, error })?;
        let kind = CellKind::Command(CommandCell { text, draft: None, runs: vec![run] });
        let after = self.cells.last().map(|c| c.id);
        self.commit(vec![
            DocumentChange::CellInserted { after, cell: Cell { id: cell, kind, revision: 1 } },
            DocumentChange::RunUpdated(queued),
        ])
    }

    /// Queues a new run of a command cell at `expected_revision` (spec §3.6 "Run again", "Edit
    /// and run"): the draft if there is one, otherwise the cell's text. The run keeps that exact
    /// text; the cell's text becomes it and the draft is cleared.
    pub fn run_cell(
        &mut self,
        id: CellId,
        expected_revision: u64,
        run: RunId,
        kernel_session: KernelSessionId,
        origin: RunOrigin,
    ) -> Result<Delta> {
        if self.runs.contains_key(&run) {
            return Err(DocumentError::DuplicateRun(run));
        }
        let mut cell = self.cell_at_revision(id, expected_revision)?.clone();
        let CellKind::Command(command) = &mut cell.kind else {
            return Err(DocumentError::WrongCellKind(id));
        };
        if command.runs.len() >= MAX_RUNS_PER_CELL {
            return Err(DocumentError::TooManyRuns(id));
        }
        if let Some(draft) = command.draft.take() {
            command.text = draft;
        }
        command.runs.push(run);
        let queued = Run::queued(run, id, kernel_session, command.text.clone(), origin)
            .map_err(|error| DocumentError::InvalidRun { run, error })?;
        cell.revision += 1;
        self.commit(vec![DocumentChange::CellUpdated(cell), DocumentChange::RunUpdated(queued)])
    }

    /// Withdraws a queued run that never started (spec §3.6 queue operations, §3.6 "No hidden
    /// replay": a run whose kernel ended before it started is withdrawn, never re-executed).
    pub fn remove_run(&mut self, id: RunId) -> Result<Delta> {
        let run = self.existing_run(id)?;
        if run.status != RunStatus::Queued {
            return Err(DocumentError::WrongRunStatus { run: id, status: run.status });
        }
        let mut cell = self.cell(run.cell).ok_or(DocumentError::CellNotFound(run.cell))?.clone();
        if let CellKind::Command(command) = &mut cell.kind {
            command.runs.retain(|r| *r != id);
            if command.runs.is_empty() {
                command.draft = None;
            }
        }
        cell.revision += 1;
        self.commit(vec![DocumentChange::CellUpdated(cell), DocumentChange::RunRemoved(id)])
    }

    /// The kernel reported that a queued run started, with this execution number (from
    /// [`crate::kernel::KernelSession::run_started`]), its working directory, whether its
    /// boundaries are verified (spec §4.9), and the bytes of type-ahead discarded before it
    /// (spec §4.4 item 4).
    pub fn start_run(
        &mut self,
        id: RunId,
        execution_number: u64,
        at: Timestamp,
        cwd_before: Option<EnvPath>,
        verified: bool,
        type_ahead_discarded: u64,
    ) -> Result<Delta> {
        let run = self.existing_run(id)?;
        if run.status != RunStatus::Queued {
            return Err(DocumentError::WrongRunStatus { run: id, status: run.status });
        }
        let started = Run {
            status: RunStatus::Running,
            execution_number: Some(execution_number),
            started_at: Some(at),
            cwd_before,
            verified,
            type_ahead_discarded,
            ..run.clone()
        };
        self.commit(vec![DocumentChange::RunUpdated(started)])
    }

    /// A run ended with `status` (spec §3.4, §4.5). A run that never started can only end as
    /// `Interrupted`. Its output size must be final already. An end time before the start time
    /// (the session host's and the daemon's clocks may differ) is recorded as the start time.
    pub fn finish_run(
        &mut self,
        id: RunId,
        status: RunStatus,
        at: Timestamp,
        cwd_after: Option<EnvPath>,
        interactive: bool,
    ) -> Result<Delta> {
        let run = self.existing_run(id)?;
        if run.is_finished() || !status.is_finished() {
            return Err(DocumentError::WrongRunStatus { run: id, status: run.status });
        }
        let at = run.started_at.map_or(at, |started| at.max(started));
        let ended = Run {
            status,
            ended_at: Some(at),
            cwd_after,
            interactive: run.interactive || interactive,
            ..run.clone()
        };
        self.commit(vec![DocumentChange::RunUpdated(ended)])
    }

    /// New lines were appended to an unfinished output stream (spec §7.4: "metadata deltas
    /// tell clients when a run's line count grew").
    pub fn grow_output(&mut self, source: OutputSource, size: OutputSize) -> Result<Delta> {
        self.change_output(source, |old, finished| {
            (!finished && old.can_become(&size)).then_some(size)
        })
    }

    /// Removes the lines below `first_line` of a stream, by retention or an explicit clear
    /// (spec §3.10 "Clear output", §10.3). The only change a finished stream allows.
    pub fn remove_output(&mut self, source: OutputSource, first_line: u64) -> Result<Delta> {
        self.change_output(source, |old, _| {
            let next = OutputSize { first_line, ..*old };
            old.only_removes(&next).then_some(next)
        })
    }

    fn change_output(
        &mut self,
        source: OutputSource,
        next: impl FnOnce(&OutputSize, bool) -> Option<OutputSize>,
    ) -> Result<Delta> {
        let refused = DocumentError::OutputChange(source);
        let change = match source {
            OutputSource::Run(id) => {
                let run = self.existing_run(id)?;
                if run.status == RunStatus::Queued {
                    return Err(refused);
                }
                let output = next(&run.output, run.is_finished()).ok_or(refused)?;
                DocumentChange::RunUpdated(Run { output, ..run.clone() })
            }
            OutputSource::Cell(id) => {
                let mut cell = self.cell(id).ok_or(DocumentError::CellNotFound(id))?.clone();
                let held = cell.output_mut().ok_or(DocumentError::WrongCellKind(id))?;
                held.output = next(&held.output, held.sealed).ok_or(refused)?;
                cell.revision += 1;
                DocumentChange::CellUpdated(cell)
            }
        };
        self.commit(vec![change])
    }

    /// Appends an `Output` cell for a new burst of background output (spec §4.5 rule 2).
    pub fn append_output_cell(
        &mut self,
        id: CellId,
        kernel_session: KernelSessionId,
        at: Timestamp,
    ) -> Result<Delta> {
        let output = OutputCell {
            kernel_session,
            started_at: at,
            output: OutputSize::default(),
            sealed: false,
        };
        self.append(Cell { id, kind: CellKind::Output(output), revision: 1 })
    }

    /// Appends a `System` cell (spec §2.3).
    pub fn append_notice(&mut self, id: CellId, notice: SystemNotice) -> Result<Delta> {
        self.append(Cell { id, kind: CellKind::System(notice), revision: 1 })
    }

    fn append(&mut self, cell: Cell) -> Result<Delta> {
        let after = self.cells.last().map(|c| c.id);
        self.commit(vec![DocumentChange::CellInserted { after, cell }])
    }

    /// Seals an output cell: no further line will be appended (a burst ended, spec §4.5 rule 2;
    /// startup output ended with `Hello`, spec §4.4 item 7).
    pub fn seal_output(&mut self, id: CellId) -> Result<Delta> {
        let mut cell = self.cell(id).ok_or(DocumentError::CellNotFound(id))?.clone();
        let held = cell.output_mut().ok_or(DocumentError::WrongCellKind(id))?;
        if held.sealed {
            return Err(DocumentError::OutputChange(OutputSource::Cell(id)));
        }
        held.sealed = true;
        cell.revision += 1;
        self.commit(vec![DocumentChange::CellUpdated(cell)])
    }
}

#[cfg(test)]
#[path = "document_tests.rs"]
mod tests;
