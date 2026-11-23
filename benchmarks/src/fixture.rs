//! Store fixtures for Spike S (spec §19.2: 10,000 cells and 1,000,000 output lines in one
//! surface): a notebook of finished command cells written straight into a daemon's store, as
//! the daemon itself would have stored them, before that daemon starts (feature `fixture`).
//!
//! Why a fixture and not a kernel: 10,000 commands through a real kernel take minutes of
//! submit-to-idle round trips, and what Spike S measures on such a notebook (the window's
//! frames while it scrolls, M-06; the latency of fetching distant history) starts where the
//! store holds the document and its output. The output goes through the store's own write path
//! (output writer, chunk files published durably, rows, size deltas), so the daemon serves it
//! exactly as output it ingested. What a real kernel adds (ingestion, M-08; memory under load,
//! M-10) is measured through the real daemon and session hosts instead
//! (`benchmarks/tests/scale.rs`, `benchmarks/tests/flood.rs`).
//!
//! The fixture's kernel session is left live in the store with no session host: a daemon that
//! starts on it finds no host to reconnect to and ends it with a "Session ended" notice (spec
//! §10.4), as after a reboot. That notice is one more cell.

use std::path::Path;

use console_domain::document::{Document, DocumentError};
use console_domain::env::ExecEnv;
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::{
    KernelError, KernelEvent, KernelLevel, KernelSession, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSource, StyledText, TextError};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::time::Timestamp;
use console_domain::workspace::{EditError, LayoutNode, Pane, Surface, View, Workspace};
use console_store::{KernelSessionRecord, OutputWriter, Store, StoreError};

/// Cells written per pair of transactions: the runs started, then their output published and
/// the runs finished.
const BATCH: usize = 250;

/// Characters of each output line: a row of a 100-column pane.
pub const LINE_CHARS: usize = 79;

/// Why a fixture could not be written.
#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    /// The store refused something.
    #[error("store: {0}")]
    Store(#[from] StoreError),
    /// The document refused a change.
    #[error("document: {0}")]
    Document(#[from] DocumentError),
    /// The kernel session's state machine refused a step.
    #[error("kernel session: {0}")]
    Kernel(#[from] KernelError),
    /// A workspace, view, or surface was refused.
    #[error("workbench: {0}")]
    Workbench(#[from] EditError),
    /// A line of text was refused.
    #[error("text: {0}")]
    Text(#[from] TextError),
}

/// A notebook to write: `cells` command cells, each with one finished run of `lines_per_cell`
/// lines.
#[derive(Debug, Clone)]
pub struct Notebook {
    /// The workspace's name; its one view is named after it too.
    pub name: String,
    /// Command cells.
    pub cells: usize,
    /// Output lines of each cell's run.
    pub lines_per_cell: u64,
}

/// What [`write_notebook`] wrote.
#[derive(Debug, Clone)]
pub struct Written {
    /// The workspace, its view, and the surface the view's one pane shows.
    pub workspace: WorkspaceId,
    /// The view.
    pub view: ViewId,
    /// The surface.
    pub surface: SurfaceId,
    /// The surface's document.
    pub document: DocumentId,
    /// The kernel session the runs ran in (live in the store, without a host).
    pub kernel: KernelSessionId,
    /// The cells' runs in document order, oldest first.
    pub runs: Vec<RunId>,
    /// Output lines written in all.
    pub lines: u64,
    /// Output bytes written in all (the lines' text and newlines).
    pub bytes: u64,
}

/// The text of output line `line` of cell `cell`: its numbers, then filler to
/// [`LINE_CHARS`] characters.
#[must_use]
pub fn line_text(cell: usize, line: u64) -> String {
    let mut text = format!("cell {cell:05} line {line:04} ");
    let filler = "abcdefghijklmnopqrstuvwxyz0123456789";
    while text.len() < LINE_CHARS {
        let room = LINE_CHARS - text.len();
        text.push_str(&filler[..room.min(filler.len())]);
    }
    text
}

/// The command of cell `cell`.
#[must_use]
pub fn command_text(cell: usize) -> String {
    format!("cat part-{cell:05}.log")
}

/// Writes `notebook` into the store at `root` (a store no daemon has open): a profile, a
/// surface and its kernel session, a workspace whose one view shows the surface, and the
/// document's cells with their runs and output (spec §10.2 write path). `at` is the time of
/// the first run, in ms since the Unix epoch; each run takes one millisecond after it.
///
/// # Errors
///
/// What the store, the document, or the kernel session refused.
pub fn write_notebook(root: &Path, notebook: &Notebook, at: u64) -> Result<Written, FixtureError> {
    let mut store = Store::open(root)?;
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "scale-fixture".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let profile =
        Profile { id: ProfileId::new(), name: format!("{} kernel", notebook.name), launch };
    let mut surface =
        Surface::new(SurfaceId::new(), notebook.name.clone(), DocumentId::new(), profile.id)?;
    let mut kernel = KernelSession::new(
        KernelSessionId::new(),
        surface.id,
        profile.launch.clone(),
        TerminalSize::new(120, 40)?,
    )?;
    kernel.apply(KernelEvent::Hello(KernelLevel::Full))?;
    let workspace = Workspace::new(WorkspaceId::new(), notebook.name.clone(), Vec::new())?;
    let view = View::new(
        ViewId::new(),
        workspace.id,
        notebook.name.clone(),
        Some(LayoutNode::single(Pane::new(surface.id))),
    )?;
    let record = |kernel: &KernelSession| KernelSessionRecord {
        info: kernel.info(),
        runs_started: kernel.runs_started(),
        started_at: Timestamp(at),
        ended_at: None,
    };
    let mut txn = store.begin()?;
    txn.put_profile(&profile)?;
    txn.insert_surface(&surface)?;
    txn.insert_kernel_session(&record(&kernel))?;
    let before = surface.revision;
    surface.bind_kernel(&kernel, None)?;
    txn.update_surface(&surface, before)?;
    txn.insert_workspace(&workspace)?;
    txn.insert_view(&view)?;
    txn.commit()?;

    let mut document = Document::new(surface.document, surface.id);
    let mut runs = Vec::with_capacity(notebook.cells);
    let mut bytes = 0u64;
    let mut first = 0usize;
    while first < notebook.cells {
        let end = (first + BATCH).min(notebook.cells);
        // The cells and their runs, queued (each run's output stream exists from here on).
        let mut batch = Vec::with_capacity(end - first);
        let mut txn = store.begin()?;
        for cell in first..end {
            let (cell_id, run) = (CellId::new(), RunId::new());
            let queued = document.append_command(
                cell_id,
                run,
                kernel.id(),
                command_text(cell),
                RunOrigin::User,
            )?;
            txn.apply_delta(&queued)?;
            kernel.submit(run)?;
            batch.push((cell, run));
        }
        txn.update_kernel_session(&record(&kernel))?;
        txn.commit()?;

        // Their output, written to chunk files as the daemon writes a run's lines.
        let mut writers: Vec<OutputWriter> = Vec::with_capacity(batch.len());
        for (cell, run) in &batch {
            let lines = (0..notebook.lines_per_cell)
                .map(|line| {
                    let text = line_text(*cell, line);
                    bytes += text.len() as u64 + 1;
                    Ok(LogicalLine::segment(StyledText::plain(text)?, LINE_CHARS as u32, false))
                })
                .collect::<Result<Vec<_>, FixtureError>>()?;
            let mut writer = store.output_writer(OutputSource::Run(*run))?;
            writer.append(0, &lines)?;
            store.write_output(&mut writer)?;
            writers.push(writer);
        }

        // One run after the other (spec §3.6: one executes at a time): started, its output
        // published, finished.
        let mut txn = store.begin()?;
        for ((cell, run), writer) in batch.iter().zip(writers.iter_mut()) {
            let (cell, run) = (*cell as u64, *run);
            let _ = kernel.dispatch();
            let number = kernel.run_started(run)?;
            txn.apply_delta(&document.start_run(
                run,
                number,
                Timestamp(at + cell),
                None,
                true,
                0,
            )?)?;
            let size = txn.publish(writer)?;
            txn.apply_delta(&document.grow_output(OutputSource::Run(run), size)?)?;
            let ended = Timestamp(at + cell + 1);
            txn.apply_delta(&document.finish_run(
                run,
                RunStatus::Succeeded,
                ended,
                None,
                false,
            )?)?;
            kernel.run_finished(run)?;
        }
        txn.update_kernel_session(&record(&kernel))?;
        txn.commit()?;
        runs.extend(batch.iter().map(|(_, run)| *run));
        first = end;
    }
    Ok(Written {
        workspace: workspace.id,
        view: view.id,
        surface: surface.id,
        document: surface.document,
        kernel: kernel.id(),
        runs,
        lines: notebook.lines_per_cell * notebook.cells as u64,
        bytes,
    })
}
