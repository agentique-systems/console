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
//!   (spec P-06, §10.3) and its marks set ([`crate::run::RunMarks`]);
//! * a command cell lists exactly the runs whose `cell` is that cell;
//! * a cell becomes imported only when it is inserted (a runbook import), never by an update;
//! * a typed output item ([`OutputItem`]) is attached to a started run of the document or to an
//!   `Output` cell, of the kernel session that produced it; at most [`MAX_ITEMS_PER_TARGET`] to
//!   one target, and at most [`MAX_ITEMS_PER_DOCUMENT`] and [`MAX_ITEM_BYTES_PER_DOCUMENT`] in the
//!   document; it goes when its cell is deleted, with an explicit clear of its output, or to make
//!   room for a newer item ([`Document::add_item`]).
//!
//! When [`Document::apply`] fails, the document may hold part of the delta: a replica discards
//! itself and resubscribes. Daemon operations check everything first, so the deltas they build
//! always apply.
//!
//! A document indexes its cells by ID and its runs by cell and by kernel session, in step with
//! every change, so that neither a lookup nor a delta's checks pass over every cell or run: the
//! daemon and every window apply a delta each time a line count grows, in documents of tens of
//! thousands of cells (spec §19.2 Spike S).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::env::EnvPath;
use crate::ids::{CellId, DocumentId, ItemId, KernelSessionId, RunId, SurfaceId};
use crate::item::{ItemError, OutputItem};
use crate::kernel::LostReason;
use crate::limits::{
    MAX_CELL_TEXT_BYTES, MAX_ITEM_BYTES_PER_DOCUMENT, MAX_ITEMS_PER_DOCUMENT, MAX_ITEMS_PER_TARGET,
    MAX_RUNBOOK_CELLS, MAX_RUNS_PER_CELL,
};
use crate::output::{OutputRemoval, OutputSize, OutputSource};
use crate::run::{Run, RunError, RunMarks, RunOrigin, RunStatus};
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
    /// The cell came from an imported runbook and the user has neither run nor edited it (spec
    /// §3.7 "imported" marker, §12.2): never with runs or a draft. Its first run has origin
    /// [`RunOrigin::Runbook`] and clears it; so does an edit.
    pub imported: bool,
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
    /// A typed output item was attached to a run or an `Output` cell (spec §9.1).
    ItemAdded(OutputItem),
    /// An item was removed: an explicit clear of its output (spec §3.10), or room made for a
    /// newer item ([`Document::add_item`]).
    ItemRemoved(ItemId),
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
    /// Every typed output item, in ID order.
    pub items: Vec<OutputItem>,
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
    /// No such item.
    #[error("item {0} is not in this document")]
    ItemNotFound(ItemId),
    /// An item with this ID exists already.
    #[error("item {0} already exists")]
    DuplicateItem(ItemId),
    /// An item is invalid, or its target is no run of the document and no `Output` cell.
    #[error("item {item}: {error}")]
    InvalidItem {
        /// The item.
        item: ItemId,
        /// What is wrong.
        error: ItemError,
    },
    /// The item's target holds [`MAX_ITEMS_PER_TARGET`] items already, or its document
    /// [`MAX_ITEMS_PER_DOCUMENT`] or [`MAX_ITEM_BYTES_PER_DOCUMENT`] with it
    /// ([`Document::add_item`] makes room first).
    #[error("{0:?} or its document holds the most items it can")]
    TooManyItems(OutputSource),
    /// More cells than a runbook import creates ([`MAX_RUNBOOK_CELLS`]).
    #[error("more than {MAX_RUNBOOK_CELLS} cells")]
    TooManyCells,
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
    /// without NUL; a draft only once the cell has runs, and different from the text; an
    /// imported cell without runs or draft; no run listed twice; valid output sizes.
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
                if command.imported && (!command.runs.is_empty() || command.draft.is_some()) {
                    return invalid("an imported cell that was run or edited");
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

    /// Whether the cell is an imported command cell (spec §3.7).
    #[must_use]
    pub fn imported(&self) -> bool {
        matches!(&self.kind, CellKind::Command(command) if command.imported)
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
    items: BTreeMap<ItemId, OutputItem>,
    /// How many items each target holds, so that no add scans every item.
    items_per_target: BTreeMap<OutputSource, usize>,
    /// The sum of the items' [`OutputItem::budget_bytes`].
    item_bytes: u64,
    seq: u64,
    index: Index,
}

/// What a [`Document`] derives from its cells and runs to find them without a pass over all of
/// them: kept in step with every change of either, and no part of the document's value (two
/// documents with the same cells and runs are equal, and print without it).
#[derive(Clone, Default)]
struct Index {
    /// Each cell's position in `cells`.
    positions: HashMap<CellId, usize>,
    /// How many runs name each cell as theirs.
    runs_per_cell: HashMap<CellId, usize>,
    /// The execution number of each kernel session's runs that have one, to the run. A kernel
    /// session's numbers are unique (the module documentation's rules).
    numbers: BTreeMap<(KernelSessionId, u64), RunId>,
    /// Each kernel session's running runs.
    running: BTreeMap<KernelSessionId, BTreeSet<RunId>>,
}

impl PartialEq for Index {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Index {}

impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Index")
    }
}

impl Index {
    /// The positions of `cells[from..]`, after a change at `from`.
    fn place_from(&mut self, cells: &[Cell], from: usize) {
        for (at, cell) in cells.iter().enumerate().skip(from) {
            self.positions.insert(cell.id, at);
        }
    }

    /// `run` joined the document (`true`) or left it (`false`).
    fn run(&mut self, run: &Run, joined: bool) {
        let count = self.runs_per_cell.entry(run.cell).or_default();
        if joined {
            *count += 1;
        } else {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.runs_per_cell.remove(&run.cell);
            }
        }
        if let Some(number) = run.execution_number {
            let key = (run.kernel_session, number);
            if joined {
                self.numbers.insert(key, run.id);
            } else if self.numbers.get(&key) == Some(&run.id) {
                self.numbers.remove(&key);
            }
        }
        if run.status == RunStatus::Running {
            if joined {
                self.running.entry(run.kernel_session).or_default().insert(run.id);
            } else if let Some(running) = self.running.get_mut(&run.kernel_session) {
                running.remove(&run.id);
                if running.is_empty() {
                    self.running.remove(&run.kernel_session);
                }
            }
        }
    }
}

#[derive(Default)]
struct Touched {
    cells: BTreeSet<CellId>,
    runs: BTreeSet<RunId>,
    /// The targets of the items added or removed.
    items: Vec<OutputSource>,
}

impl Document {
    /// An empty document of `surface` at sequence 0.
    #[must_use]
    pub fn new(id: DocumentId, surface: SurfaceId) -> Self {
        Self {
            id,
            surface,
            cells: Vec::new(),
            runs: BTreeMap::new(),
            items: BTreeMap::new(),
            items_per_target: BTreeMap::new(),
            item_bytes: 0,
            seq: 0,
            index: Index::default(),
        }
    }

    /// The document of an imported runbook (spec §3.7), at sequence 0: `cells` in order, command
    /// cells imported and without runs. At most [`MAX_RUNBOOK_CELLS`]; each text as for any cell.
    /// Nothing runs (spec §3.6 "No hidden replay").
    pub fn import(
        id: DocumentId,
        surface: SurfaceId,
        cells: Vec<(CellId, NewCell)>,
    ) -> Result<Document> {
        if cells.len() > MAX_RUNBOOK_CELLS {
            return Err(DocumentError::TooManyCells);
        }
        let cells = cells
            .into_iter()
            .map(|(id, content)| {
                let kind = match content {
                    NewCell::Command(text) => CellKind::Command(CommandCell {
                        text,
                        draft: None,
                        runs: Vec::new(),
                        imported: true,
                    }),
                    NewCell::Markdown(source) => CellKind::Markdown { source },
                };
                Cell { id, kind, revision: 1 }
            })
            .collect();
        Document::from_snapshot(Snapshot {
            document: id,
            surface,
            seq: 0,
            cells,
            runs: Vec::new(),
            items: Vec::new(),
        })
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

    /// A cell by ID, through the document's index (no pass over the cells).
    #[must_use]
    pub fn cell(&self, id: CellId) -> Option<&Cell> {
        self.position(id).map(|at| &self.cells[at])
    }

    /// Where cell `id` is in [`Document::cells`].
    fn position(&self, id: CellId) -> Option<usize> {
        let at = *self.index.positions.get(&id)?;
        debug_assert_eq!(self.cells.get(at).map(|c| c.id), Some(id), "the cell index is stale");
        Some(at)
    }

    /// Adds or replaces a run, and indexes it (the entries of the run it replaces go first:
    /// the two may share them).
    fn put_run(&mut self, run: Run) {
        if let Some(old) = self.runs.get(&run.id) {
            self.index.run(old, false);
        }
        self.index.run(&run, true);
        self.runs.insert(run.id, run);
    }

    /// Removes a run, and its entries of the index.
    fn take_run(&mut self, id: RunId) -> Option<Run> {
        let run = self.runs.remove(&id)?;
        self.index.run(&run, false);
        Some(run)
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

    /// An item by ID.
    #[must_use]
    pub fn item(&self, id: ItemId) -> Option<&OutputItem> {
        self.items.get(&id)
    }

    /// Every item, ordered by ID (which is creation order).
    pub fn items(&self) -> impl Iterator<Item = &OutputItem> {
        self.items.values()
    }

    /// The items attached to `target`, in creation order.
    pub fn items_of(&self, target: OutputSource) -> impl Iterator<Item = &OutputItem> {
        self.items.values().filter(move |item| item.target == target)
    }

    /// How many items `target` holds.
    #[must_use]
    pub fn item_count(&self, target: OutputSource) -> usize {
        self.items_per_target.get(&target).copied().unwrap_or(0)
    }

    /// What the document's items count against [`MAX_ITEM_BYTES_PER_DOCUMENT`]: the sum of their
    /// [`OutputItem::budget_bytes`].
    #[must_use]
    pub fn item_bytes(&self) -> u64 {
        self.item_bytes
    }

    /// The `Output` cell that takes an item `kernel_session` produced outside a run (spec §9.1
    /// "Target"; client.md "Typed output items and assets"): the document's last cell, when it
    /// is an `Output` cell of that kernel session (the cell of its latest burst of background
    /// output, or one made for items before). `None`: the daemon appends one for it
    /// ([`Document::append_item_cell`]) and attaches the item there.
    #[must_use]
    pub fn output_cell_for_item(&self, kernel_session: KernelSessionId) -> Option<CellId> {
        let last = self.cells.last()?;
        match &last.kind {
            CellKind::Output(output) if output.kernel_session == kernel_session => Some(last.id),
            _ => None,
        }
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
            items: self.items.values().cloned().collect(),
        }
    }

    /// Checks that an item can be attached here, room aside: valid, and attached to a run of this
    /// document that has started (a producer submits during a run, spec §9.1 "Target") or to an
    /// `Output` cell, of the kernel session its provenance names (a host names only runs of its
    /// own kernel session, host.md "Rich output (1.3)").
    fn check_attachable(&self, item: &OutputItem) -> Result<()> {
        let invalid = |error| DocumentError::InvalidItem { item: item.id, error };
        item.validate().map_err(invalid)?;
        let session = item.provenance.kernel_session;
        let attached = match item.target {
            OutputSource::Run(run) => self.runs.get(&run).is_some_and(|run| {
                run.status != RunStatus::Queued && run.kernel_session == session
            }),
            OutputSource::Cell(cell) => matches!(
                self.cell(cell).map(|c| &c.kind),
                Some(CellKind::Output(output)) if output.kernel_session == session
            ),
        };
        if !attached {
            return Err(invalid(ItemError::BadProvenance));
        }
        Ok(())
    }

    /// Checks that an item can be attached here ([`Document::check_attachable`]) and that there
    /// is room for it: its target and the document within their bounds with it.
    fn check_item(&self, item: &OutputItem) -> Result<()> {
        self.check_attachable(item)?;
        let full = self.item_count(item.target) >= MAX_ITEMS_PER_TARGET
            || self.items.len() >= MAX_ITEMS_PER_DOCUMENT
            || self.item_bytes.saturating_add(item.budget_bytes()) > MAX_ITEM_BYTES_PER_DOCUMENT;
        if full {
            return Err(DocumentError::TooManyItems(item.target));
        }
        Ok(())
    }

    fn insert_item(&mut self, item: OutputItem) -> Result<()> {
        if self.items.contains_key(&item.id) {
            return Err(DocumentError::DuplicateItem(item.id));
        }
        *self.items_per_target.entry(item.target).or_default() += 1;
        self.item_bytes = self.item_bytes.saturating_add(item.budget_bytes());
        self.items.insert(item.id, item);
        Ok(())
    }

    fn remove_item(&mut self, id: ItemId) -> Option<OutputItem> {
        let item = self.items.remove(&id)?;
        if let Some(count) = self.items_per_target.get_mut(&item.target) {
            *count -= 1;
            if *count == 0 {
                self.items_per_target.remove(&item.target);
            }
        }
        self.item_bytes = self.item_bytes.saturating_sub(item.budget_bytes());
        Some(item)
    }

    /// Removes the items of a deleted cell and of its runs.
    fn drop_items_of_cell(&mut self, cell: CellId, runs: &BTreeSet<RunId>) {
        let doomed: Vec<ItemId> = self
            .items
            .values()
            .filter(|item| match item.target {
                OutputSource::Cell(target) => target == cell,
                OutputSource::Run(run) => runs.contains(&run),
            })
            .map(|item| item.id)
            .collect();
        for id in doomed {
            self.remove_item(id);
        }
    }

    /// Whether `item` is attached to a pinned or bookmarked run, whose items go last.
    fn on_marked_run(&self, item: &OutputItem) -> bool {
        match item.target {
            OutputSource::Run(run) => self.runs.get(&run).is_some_and(|run| run.marks.any()),
            OutputSource::Cell(_) => false,
        }
    }

    /// The items to remove, by target and oldest first, so that `item` fits
    /// ([`Document::add_item`]): the oldest of its target while that is full; then, while the
    /// document is full, its oldest items of runs that are neither pinned nor bookmarked and of
    /// `Output` cells, then those of marked runs (spec §10.3: marked runs are pruned last).
    /// `None` when even that would not make room.
    fn room_for(&self, item: &OutputItem) -> Option<Vec<(OutputSource, Vec<ItemId>)>> {
        let over_target = (self.item_count(item.target) + 1).saturating_sub(MAX_ITEMS_PER_TARGET);
        let mut doomed: Vec<&OutputItem> = self.items_of(item.target).take(over_target).collect();
        let mut count = self.items.len() - doomed.len();
        let freed: u64 = doomed.iter().map(|old| old.budget_bytes()).sum();
        let mut bytes = self.item_bytes.saturating_sub(freed);
        let fits = |count: usize, bytes: u64| {
            count < MAX_ITEMS_PER_DOCUMENT
                && bytes.saturating_add(item.budget_bytes()) <= MAX_ITEM_BYTES_PER_DOCUMENT
        };
        let unmarked = self.items.values().filter(|old| !self.on_marked_run(old));
        for old in unmarked.chain(self.items.values().filter(|old| self.on_marked_run(old))) {
            if fits(count, bytes) {
                break;
            }
            // Few: the target's oldest, and as many as one item's bytes need.
            if doomed.iter().any(|gone| gone.id == old.id) {
                continue;
            }
            count = count.saturating_sub(1);
            bytes = bytes.saturating_sub(old.budget_bytes());
            doomed.push(old);
        }
        if !fits(count, bytes) {
            return None;
        }
        let mut by_target: Vec<(OutputSource, Vec<ItemId>)> = Vec::new();
        for old in doomed {
            match by_target.iter_mut().find(|(target, _)| *target == old.target) {
                Some((_, ids)) => ids.push(old.id),
                None => by_target.push((old.target, vec![old.id])),
            }
        }
        Some(by_target)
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
        document.index.place_from(&document.cells, 0);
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
            if document.runs.contains_key(&run.id) {
                return Err(DocumentError::DuplicateRun(run.id));
            }
            document.put_run(run);
        }
        if document.runs.len() != listed.len() {
            return Err(broken);
        }
        for item in snapshot.items {
            if document.items.contains_key(&item.id) {
                return Err(DocumentError::DuplicateItem(item.id));
            }
            document.check_item(&item)?;
            document.insert_item(item)?;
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
        self.position(id).ok_or(DocumentError::CellNotFound(id))
    }

    /// Inserts `cell` at `at` in the cells, and indexes the cells from there.
    fn insert_cell_at(&mut self, at: usize, cell: Cell) {
        self.cells.insert(at, cell);
        self.index.place_from(&self.cells, at);
    }

    /// Removes the cell at `at`, and indexes the cells from there.
    fn remove_cell_at(&mut self, at: usize) -> Cell {
        let cell = self.cells.remove(at);
        self.index.positions.remove(&cell.id);
        self.index.place_from(&self.cells, at);
        cell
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
                self.insert_cell_at(at, cell.clone());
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
                if cell.imported() && !old.imported() {
                    return Err(DocumentError::Inconsistent("a cell became imported"));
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
                let moved = self.remove_cell_at(self.index(*cell)?);
                let at = self.position_after(*after)?;
                self.insert_cell_at(at, moved);
            }
            DocumentChange::CellDeleted(id) => {
                let at = self.index(*id)?;
                let mut runs = BTreeSet::new();
                if let CellKind::Command(command) = &self.cells[at].kind {
                    for run in &command.runs {
                        if let Some(active) = self.runs.get(run).filter(|r| !r.is_finished()) {
                            return Err(DocumentError::WrongRunStatus {
                                run: active.id,
                                status: active.status,
                            });
                        }
                    }
                    runs.extend(command.runs.iter().copied());
                }
                for run in &runs {
                    self.take_run(*run);
                }
                self.drop_items_of_cell(*id, &runs);
                self.remove_cell_at(at);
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
                self.put_run(run.clone());
                touched.runs.insert(run.id);
            }
            DocumentChange::RunRemoved(id) => {
                let old = self.runs.get(id).ok_or(DocumentError::RunNotFound(*id))?;
                if old.status != RunStatus::Queued {
                    return Err(DocumentError::WrongRunStatus { run: *id, status: old.status });
                }
                touched.cells.insert(old.cell);
                self.take_run(*id);
            }
            DocumentChange::ItemAdded(item) => {
                if self.items.contains_key(&item.id) {
                    return Err(DocumentError::DuplicateItem(item.id));
                }
                self.check_item(item)?;
                touched.items.push(item.target);
                self.insert_item(item.clone())?;
            }
            DocumentChange::ItemRemoved(id) => {
                let item = self.remove_item(*id).ok_or(DocumentError::ItemNotFound(*id))?;
                touched.items.push(item.target);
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
        // Marks change on a run of any status; everything else follows the status.
        let new = &Run { marks: old.marks, ..new.clone() };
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
        // Queued → Running or finished: no other run of the kernel session has this number or a
        // later one, and no other is running when this one is.
        if let Some(number) = new.execution_number {
            let kernel = new.kernel_session;
            let later = self
                .index
                .numbers
                .range((kernel, number)..=(kernel, u64::MAX))
                .any(|(_, run)| *run != new.id);
            let another_running = new.status == RunStatus::Running
                && self.index.running.get(&kernel).is_some_and(|r| r.iter().any(|r| *r != new.id));
            if later || another_running {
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
            if self.index.runs_per_cell.get(id).copied().unwrap_or(0) != command.runs.len() {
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
        // An item change comes with its target's record, so that a delta never consists of
        // item changes alone (a reader that knows no items skips them, client.md "Versions").
        let with_target = touched.items.iter().all(|target| match target {
            OutputSource::Run(run) => touched.runs.contains(run),
            OutputSource::Cell(cell) => touched.cells.contains(cell),
        });
        if !with_target {
            return Err(DocumentError::Inconsistent("an item change without its target's record"));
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
            NewCell::Command(text) => CellKind::Command(CommandCell {
                text,
                draft: None,
                runs: Vec::new(),
                imported: false,
            }),
            NewCell::Markdown(source) => CellKind::Markdown { source },
        };
        self.commit(vec![DocumentChange::CellInserted {
            after,
            cell: Cell { id, kind, revision: 1 },
        }])
    }

    /// Edits a cell at `expected_revision` (spec §2.3, §3.6): a command cell's text until its
    /// first run, its draft afterwards; a Markdown cell's source. Output and system cells are
    /// not editable. An edit clears a command cell's imported marker (spec §3.7).
    pub fn edit_cell(&mut self, id: CellId, expected_revision: u64, text: String) -> Result<Delta> {
        let mut cell = self.cell_at_revision(id, expected_revision)?.clone();
        match &mut cell.kind {
            CellKind::Command(command) if command.runs.is_empty() => {
                command.text = text;
                command.imported = false;
            }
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
        let kind =
            CellKind::Command(CommandCell { text, draft: None, runs: vec![run], imported: false });
        let after = self.cells.last().map(|c| c.id);
        self.commit(vec![
            DocumentChange::CellInserted { after, cell: Cell { id: cell, kind, revision: 1 } },
            DocumentChange::RunUpdated(queued),
        ])
    }

    /// Queues a new run of a command cell at `expected_revision` (spec §3.6 "Run again", "Edit
    /// and run"): the draft if there is one, otherwise the cell's text. The run keeps that exact
    /// text; the cell's text becomes it and the draft is cleared. The first run of an imported
    /// cell has origin [`RunOrigin::Runbook`], whatever `origin` says, and clears the marker
    /// (spec §3.4, §3.7).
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
        let origin = if command.imported { RunOrigin::Runbook } else { origin };
        command.imported = false;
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
    /// tell clients when a run's line count grew"). `size` may also raise `first_line`, with the
    /// reason in `size.removed` (`None`: not recorded); otherwise the stream keeps the reason of
    /// its last removal, whatever `size.removed` says (a store that does not keep reasons
    /// reports sizes without one).
    pub fn grow_output(&mut self, source: OutputSource, size: OutputSize) -> Result<Delta> {
        self.change_output(source, |old, finished| {
            let removed = if size.first_line > old.first_line { size.removed } else { old.removed };
            let size = OutputSize { removed, ..size };
            (!finished && old.can_become(&size)).then_some(size)
        })
    }

    /// Removes the lines below `first_line` of a stream without recording why, as a daemon of
    /// client protocol 2.2 did: the stream's reason reads as not recorded. The only change a
    /// finished stream allows besides another removal or a clear.
    pub fn remove_output(&mut self, source: OutputSource, first_line: u64) -> Result<Delta> {
        self.remove(source, first_line, None)
    }

    /// Removes the lines below `first_line` of a stream for `reason` (spec §10.3: retention
    /// gives "earlier output removed" and "output removed by retention"). An explicit clear is
    /// [`Document::clear_output`], which removes the stream's items too.
    pub fn remove_output_by(
        &mut self,
        source: OutputSource,
        first_line: u64,
        reason: OutputRemoval,
    ) -> Result<Delta> {
        self.remove(source, first_line, Some(reason))
    }

    fn remove(
        &mut self,
        source: OutputSource,
        first_line: u64,
        removed: Option<OutputRemoval>,
    ) -> Result<Delta> {
        self.change_output(source, |old, _| {
            if first_line == old.first_line {
                return Some(*old);
            }
            let next = OutputSize { first_line, removed, ..*old };
            old.only_removes(&next).then_some(next)
        })
    }

    /// The user's clear of a stream's output (spec §3.10 "Clear output"): its lines below
    /// `first_line` (its end, for a whole clear) and every typed output item attached to it, in
    /// one delta, with the stream's record.
    pub fn clear_output(&mut self, source: OutputSource, first_line: u64) -> Result<Delta> {
        let size = self.output_size(source)?;
        let removed: Vec<ItemId> = self.items_of(source).map(|item| item.id).collect();
        if first_line <= size.first_line && removed.is_empty() {
            return Err(DocumentError::OutputChange(source));
        }
        let next = if first_line > size.first_line {
            let next = OutputSize { first_line, removed: Some(OutputRemoval::Cleared), ..size };
            if !size.only_removes(&next) {
                return Err(DocumentError::OutputChange(source));
            }
            next
        } else {
            size
        };
        let mut changes = vec![self.output_change(source, next)?];
        changes.extend(removed.into_iter().map(DocumentChange::ItemRemoved));
        self.commit(changes)
    }

    /// The size of an output stream now.
    fn output_size(&self, source: OutputSource) -> Result<OutputSize> {
        match source {
            OutputSource::Run(id) => Ok(self.existing_run(id)?.output),
            OutputSource::Cell(id) => self
                .cell(id)
                .ok_or(DocumentError::CellNotFound(id))?
                .output()
                .map(|held| held.output)
                .ok_or(DocumentError::WrongCellKind(id)),
        }
    }

    /// The change that gives a stream `size`: its run, or its cell at the next revision. With
    /// the size it has, the record of the stream's target unchanged but for a cell's revision.
    fn output_change(&self, source: OutputSource, size: OutputSize) -> Result<DocumentChange> {
        Ok(match source {
            OutputSource::Run(id) => {
                DocumentChange::RunUpdated(Run { output: size, ..self.existing_run(id)?.clone() })
            }
            OutputSource::Cell(id) => {
                let mut cell = self.cell(id).ok_or(DocumentError::CellNotFound(id))?.clone();
                let held = cell.output_mut().ok_or(DocumentError::WrongCellKind(id))?;
                held.output = size;
                cell.revision += 1;
                DocumentChange::CellUpdated(cell)
            }
        })
    }

    /// Sets the user's marks on a run of any status (spec §3.4 "pin run, bookmark"). `None` when
    /// the run has these marks already: nothing changes, no delta.
    pub fn set_run_marks(&mut self, id: RunId, marks: RunMarks) -> Result<Option<Delta>> {
        let run = self.existing_run(id)?;
        if run.marks == marks {
            return Ok(None);
        }
        let marked = Run { marks, ..run.clone() };
        self.commit(vec![DocumentChange::RunUpdated(marked)]).map(Some)
    }

    /// Attaches a typed output item to a started run or an `Output` cell of the kernel session
    /// that produced it (spec §9.1), in one delta with its target's record: the run as it is, or
    /// the cell at its next revision. An item is never refused for want of room: when its target
    /// holds [`MAX_ITEMS_PER_TARGET`] items, or the document [`MAX_ITEMS_PER_DOCUMENT`] or
    /// [`MAX_ITEM_BYTES_PER_DOCUMENT`] with it, the oldest items are removed first (the target's
    /// own; then the document's, those of runs neither pinned nor bookmarked and of `Output` cells
    /// before those of marked runs, spec §10.3), one delta per target with its record, before the
    /// delta that adds it. Returns the deltas in order; nothing changes when the item cannot be
    /// attached.
    pub fn add_item(&mut self, item: OutputItem) -> Result<Vec<Delta>> {
        if self.items.contains_key(&item.id) {
            return Err(DocumentError::DuplicateItem(item.id));
        }
        self.check_attachable(&item)?;
        let room = self.room_for(&item).ok_or(DocumentError::TooManyItems(item.target))?;
        let mut deltas = Vec::new();
        for (target, ids) in room {
            deltas.push(self.remove_items(target, ids)?);
        }
        let target = self.output_size(item.target)?;
        let record = self.output_change(item.target, target)?;
        deltas.push(self.commit(vec![record, DocumentChange::ItemAdded(item)])?);
        Ok(deltas)
    }

    /// Replaces the item with `item`'s ID by `item`, on the same target, in one delta with the
    /// target's record: the daemon's way to turn an item whose asset was lost into an error item
    /// (client.md "Typed output items and assets"). Nothing changes when there is no such item or
    /// `item` is attached elsewhere or is not valid.
    pub fn replace_item(&mut self, item: OutputItem) -> Result<Delta> {
        let old = self.items.get(&item.id).ok_or(DocumentError::ItemNotFound(item.id))?;
        if old.target != item.target {
            return Err(DocumentError::Inconsistent("an item's target changed"));
        }
        self.check_attachable(&item)?;
        let size = self.output_size(item.target)?;
        let record = self.output_change(item.target, size)?;
        self.commit(vec![
            record,
            DocumentChange::ItemRemoved(item.id),
            DocumentChange::ItemAdded(item),
        ])
    }

    /// Removes items of `target`, in one delta with the target's record.
    fn remove_items(&mut self, target: OutputSource, ids: Vec<ItemId>) -> Result<Delta> {
        let size = self.output_size(target)?;
        let mut changes = vec![self.output_change(target, size)?];
        changes.extend(ids.into_iter().map(DocumentChange::ItemRemoved));
        self.commit(changes)
    }

    /// Appends a sealed `Output` cell of `kernel_session` without lines, to take the items it
    /// produces outside a run when the document's last cell cannot
    /// ([`Document::output_cell_for_item`]).
    pub fn append_item_cell(
        &mut self,
        id: CellId,
        kernel_session: KernelSessionId,
        at: Timestamp,
    ) -> Result<Delta> {
        let output = OutputCell {
            kernel_session,
            started_at: at,
            output: OutputSize::default(),
            sealed: true,
        };
        self.append(Cell { id, kind: CellKind::Output(output), revision: 1 })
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
impl Document {
    /// Whether the index holds what a pass over the cells and runs finds now.
    fn index_is_current(&self) -> bool {
        let mut fresh = Index::default();
        fresh.place_from(&self.cells, 0);
        for run in self.runs.values() {
            fresh.run(run, true);
        }
        let index = &self.index;
        fresh.positions == index.positions
            && fresh.runs_per_cell == index.runs_per_cell
            && fresh.numbers == index.numbers
            && fresh.running == index.running
    }
}

#[cfg(test)]
#[path = "document_tests.rs"]
mod tests;
