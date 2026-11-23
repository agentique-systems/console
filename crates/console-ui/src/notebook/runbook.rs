//! Runbooks in a notebook pane (spec §3.6, §3.7, F-026), without GPUI: which cells a run batch
//! runs, how it ended, what an export writes, and which runs are bookmarked.
//!
//! * **A batch** ([`batch_cells`]): *Run all* takes every command cell, *Run from here* the
//!   current cell and the command cells after it, *Run the selection* the selected ones, in
//!   document order. Each is taken at its current revision with the text it runs (its draft if
//!   it has one, else its text): exactly what the confirmation lists runs (client.md "Run
//!   batches": another revision is refused). A cell whose run is in progress, or without text,
//!   is left out. Nothing runs until the user confirms.
//! * **Where it stopped** ([`BatchWatch`]): the daemon withdraws the rest of a batch when a run
//!   of it fails or is interrupted; the pane watches the batch's runs and says where it
//!   stopped, or that every command ran.
//! * **Export** ([`export_cells`]): Markdown cells as written and command cells by their text
//!   (`console_client::runbook::export` writes them).

use std::collections::BTreeSet;

use console_client::runbook::ExportCell;
use console_domain::document::{CellKind, Document};
use console_domain::ids::{CellId, RunId, SurfaceId};
use console_domain::run::{Run, RunStatus};

use crate::workbench::BatchKind;

use super::runs::run_title;

/// A run batch a pane asks the window to confirm (spec §3.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunBatch {
    /// What the user chose.
    pub kind: BatchKind,
    /// The surface whose kernel runs it.
    pub surface: SurfaceId,
    /// Its document.
    pub document: console_domain::ids::DocumentId,
    /// Each cell, at the revision the confirmation shows, with the text it runs.
    pub cells: Vec<(CellId, u64, String)>,
    /// A cell of the batch came from an imported runbook and has not run.
    pub imported: bool,
}

/// The cells `kind` runs (see the module documentation): `current` is the current cell (for
/// [`BatchKind::FromHere`]), `selected` the selection (for [`BatchKind::Selection`]).
#[must_use]
pub fn batch_cells(
    document: &Document,
    kind: BatchKind,
    current: Option<CellId>,
    selected: &BTreeSet<CellId>,
) -> Vec<(CellId, u64, String)> {
    let cells = document.cells();
    let start = match kind {
        BatchKind::FromHere => match current.and_then(|c| cells.iter().position(|x| x.id == c)) {
            Some(at) => at,
            None => return Vec::new(),
        },
        BatchKind::All | BatchKind::Selection => 0,
    };
    cells[start..]
        .iter()
        .filter(|cell| kind != BatchKind::Selection || selected.contains(&cell.id))
        .filter_map(|cell| {
            let CellKind::Command(command) = &cell.kind else { return None };
            let in_progress = command
                .runs
                .last()
                .and_then(|run| document.run(*run))
                .is_some_and(|run| !run.is_finished());
            let text = command.draft.as_deref().unwrap_or(&command.text);
            (!in_progress && !text.trim().is_empty())
                .then(|| (cell.id, cell.revision, text.to_owned()))
        })
        .collect()
}

/// Whether a cell of `cells` is imported (spec §3.7).
#[must_use]
pub fn any_imported(document: &Document, cells: &[(CellId, u64, String)]) -> bool {
    cells.iter().any(|(cell, _, _)| document.cell(*cell).is_some_and(|c| c.imported()))
}

/// How a confirmed batch ended (see [`BatchWatch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchOutcome {
    /// Every command of the batch ran without failing.
    Done {
        /// How many ran.
        ran: usize,
    },
    /// The batch stopped at a run that failed or was interrupted.
    Stopped {
        /// The cell of that run.
        cell: CellId,
        /// Its place in the batch, from 1.
        place: usize,
        /// How it ended.
        status: RunStatus,
        /// The commands of the batch that did not run.
        left: usize,
    },
}

impl BatchOutcome {
    /// What the pane says about it.
    #[must_use]
    pub fn text(&self, kind: BatchKind, total: usize) -> String {
        match self {
            Self::Done { ran } => {
                let noun = if *ran == 1 { "command" } else { "commands" };
                format!("{}: {ran} {noun} ran.", kind.name())
            }
            Self::Stopped { place, status, left, .. } => {
                let why = match status {
                    RunStatus::Failed(code) => format!("it failed with exit code {code}"),
                    RunStatus::Interrupted => "it was interrupted".to_owned(),
                    _ => "it ended".to_owned(),
                };
                let rest = match left {
                    0 => String::new(),
                    1 => " 1 command did not run.".to_owned(),
                    n => format!(" {n} commands did not run."),
                };
                format!("{} stopped at command {place} of {total}: {why}.{rest}", kind.name())
            }
        }
    }
}

/// A confirmed batch the pane watches until it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchWatch {
    /// What the user chose.
    pub kind: BatchKind,
    /// Each cell of the batch and the latest run it had before the batch.
    cells: Vec<(CellId, Option<RunId>)>,
}

impl BatchWatch {
    /// A watch of `batch` in `document` as it is when the batch is sent.
    #[must_use]
    pub fn new(batch: &RunBatch, document: &Document) -> Self {
        let before = |cell: CellId| match document.cell(cell).map(|c| &c.kind) {
            Some(CellKind::Command(command)) => command.runs.last().copied(),
            _ => None,
        };
        let cells = batch.cells.iter().map(|(cell, _, _)| (*cell, before(*cell))).collect();
        Self { kind: batch.kind, cells }
    }

    /// How many commands the batch has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Whether the batch has no command.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// The batch's run of `cell`: its latest run, when it is not the one it had before.
    fn run_of<'a>(document: &'a Document, cell: CellId, before: Option<RunId>) -> Option<&'a Run> {
        let CellKind::Command(command) = &document.cell(cell)?.kind else { return None };
        let latest = *command.runs.last()?;
        (Some(latest) != before).then(|| document.run(latest)).flatten()
    }

    /// How the batch ended, once it has: `None` while a run of it is queued or running, or
    /// before the daemon queued it.
    #[must_use]
    pub fn outcome(&self, document: &Document) -> Option<BatchOutcome> {
        let mut ran = 0;
        for (index, (cell, before)) in self.cells.iter().enumerate() {
            let run = Self::run_of(document, *cell, *before)?;
            if !run.is_finished() {
                return None;
            }
            match run.status {
                RunStatus::Failed(_) | RunStatus::Interrupted => {
                    return Some(BatchOutcome::Stopped {
                        cell: *cell,
                        place: index + 1,
                        status: run.status,
                        left: self.cells.len() - index - 1,
                    });
                }
                _ => ran += 1,
            }
        }
        Some(BatchOutcome::Done { ran })
    }
}

/// The cells of `document` as an export writes them: Markdown cells as written, command cells
/// by their text (what ran last, never a draft); output and system cells are left out.
#[must_use]
pub fn export_cells(document: &Document) -> Vec<ExportCell> {
    document
        .cells()
        .iter()
        .filter_map(|cell| match &cell.kind {
            CellKind::Markdown { source } => Some(ExportCell::Markdown(source.clone())),
            CellKind::Command(command) => {
                Some(ExportCell::Command { text: command.text.clone(), output: None })
            }
            CellKind::Output(_) | CellKind::System(_) => None,
        })
        .collect()
}

/// The bookmarked runs of `document`, in document order, each with what a list shows of it:
/// `[3] cargo test · ✗ failed · exit 101`.
#[must_use]
pub fn bookmarked_runs(document: &Document) -> Vec<(RunId, String)> {
    document
        .cells()
        .iter()
        .filter_map(|cell| match &cell.kind {
            CellKind::Command(command) => Some(command.runs.iter()),
            _ => None,
        })
        .flatten()
        .filter_map(|run| document.run(*run))
        .filter(|run| run.marks.bookmarked)
        .map(|run| (run.id, run_title(run)))
        .collect()
}

#[cfg(test)]
mod tests {
    use console_domain::document::NewCell;
    use console_domain::ids::{DocumentId, KernelSessionId};
    use console_domain::run::RunOrigin;
    use console_domain::time::Timestamp;

    use super::*;

    fn imported() -> Document {
        let cells = vec![
            NewCell::Markdown("# Deploy".to_owned()),
            NewCell::Command("Get-Date".to_owned()),
            NewCell::Command("exit 3".to_owned()),
            NewCell::Markdown("notes".to_owned()),
            NewCell::Command("Write-Output never".to_owned()),
        ];
        let cells = cells.into_iter().map(|cell| (CellId::new(), cell)).collect();
        Document::import(DocumentId::new(), SurfaceId::new(), cells).unwrap()
    }

    fn texts(cells: &[(CellId, u64, String)]) -> Vec<&str> {
        cells.iter().map(|(_, _, text)| text.as_str()).collect()
    }

    fn command(document: &Document, index: usize) -> CellId {
        document.cells()[index].id
    }

    /// Spec §18 Scenario I: Run all lists the three commands, in order.
    #[test]
    fn run_all_takes_every_command_in_order_and_from_here_the_rest() {
        let document = imported();
        let none = BTreeSet::new();
        let all = batch_cells(&document, BatchKind::All, None, &none);
        assert_eq!(texts(&all), ["Get-Date", "exit 3", "Write-Output never"]);
        assert!(any_imported(&document, &all));
        let from = batch_cells(&document, BatchKind::FromHere, Some(command(&document, 2)), &none);
        assert_eq!(texts(&from), ["exit 3", "Write-Output never"]);
        // From a note: the commands after it.
        let from = batch_cells(&document, BatchKind::FromHere, Some(command(&document, 3)), &none);
        assert_eq!(texts(&from), ["Write-Output never"]);
        assert!(batch_cells(&document, BatchKind::FromHere, None, &none).is_empty());
        let selected = BTreeSet::from([command(&document, 4), command(&document, 1)]);
        let picked = batch_cells(&document, BatchKind::Selection, None, &selected);
        assert_eq!(texts(&picked), ["Get-Date", "Write-Output never"], "document order");
        // Each at its revision: what the confirmation shows is what runs.
        assert!(all.iter().all(|(cell, revision, _)| {
            document.cell(*cell).is_some_and(|c| c.revision == *revision)
        }));
    }

    #[test]
    fn a_batch_says_where_it_stopped() {
        let mut document = imported();
        let none = BTreeSet::new();
        let cells = batch_cells(&document, BatchKind::All, None, &none);
        let batch = RunBatch {
            kind: BatchKind::All,
            surface: document.surface(),
            document: document.id(),
            cells: cells.clone(),
            imported: true,
        };
        let watch = BatchWatch::new(&batch, &document);
        assert_eq!(watch.len(), 3);
        assert_eq!(watch.outcome(&document), None, "nothing queued yet");
        let kernel = KernelSessionId::new();
        let mut runs = Vec::new();
        for (cell, revision, _) in &cells {
            let run = RunId::new();
            document.run_cell(*cell, *revision, run, kernel, RunOrigin::Runbook).unwrap();
            runs.push(run);
        }
        assert_eq!(watch.outcome(&document), None, "queued");
        document.start_run(runs[0], 1, Timestamp(1), None, true, 0).unwrap();
        document.finish_run(runs[0], RunStatus::Succeeded, Timestamp(2), None, false).unwrap();
        document.start_run(runs[1], 2, Timestamp(3), None, true, 0).unwrap();
        assert_eq!(watch.outcome(&document), None, "running");
        document.finish_run(runs[1], RunStatus::Failed(3), Timestamp(4), None, false).unwrap();
        document.remove_run(runs[2]).unwrap();
        let outcome = watch.outcome(&document).unwrap();
        assert_eq!(
            outcome,
            BatchOutcome::Stopped {
                cell: cells[1].0,
                place: 2,
                status: RunStatus::Failed(3),
                left: 1
            }
        );
        assert_eq!(
            outcome.text(BatchKind::All, 3),
            "Run all stopped at command 2 of 3: it failed with exit code 3. 1 command did not run."
        );
        assert_eq!(
            BatchOutcome::Done { ran: 3 }.text(BatchKind::All, 3),
            "Run all: 3 commands ran."
        );
    }

    #[test]
    fn an_export_takes_notes_and_commands_and_bookmarks_are_listed() {
        let document = imported();
        let cells = export_cells(&document);
        assert_eq!(cells.len(), 5);
        assert_eq!(cells[0], ExportCell::Markdown("# Deploy".to_owned()));
        assert_eq!(cells[1], ExportCell::Command { text: "Get-Date".to_owned(), output: None });
        assert!(bookmarked_runs(&document).is_empty());
    }
}
