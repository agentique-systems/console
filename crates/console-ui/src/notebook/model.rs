//! The notebook of one pane, without a window (spec §2.2, §3.2, §3.4, §3.5, §7.4, §8.2).
//!
//! [`NotebookModel`] is a projection of daemon state plus the window's own view state (which
//! cells are collapsed). It applies what the daemon says ([`DaemonEvent`]) and answers, after
//! each change, what to ask the daemon next ([`DaemonRequest`]): the document subscription,
//! the live screens of running runs, and the output lines the pane shows. It performs no I/O
//! and reads no clock, so every rule here is tested without GPUI.
//!
//! # What is shown and asked for
//!
//! * The document comes as a snapshot, then deltas in sequence (spec §7.4 kind 1). A delta that
//!   does not apply, or a new daemon instance, discards the document and subscribes again
//!   (`console_domain::document`); the same instance resumes after the last sequence number.
//! * A running run's live screen is subscribed while it runs (spec §3.5); the daemon ends the
//!   subscription when the run finishes, and the run's output is then lines to fetch.
//! * Output lines are fetched, never pushed (spec §7.4 kind 2): the head and tail of collapsed
//!   output, and the last [`EXPANDED_LINES`] lines of expanded output, in pieces of at most
//!   [`FETCH_LINES`], one fetch in flight per stream. Fetched lines are immutable and kept by
//!   `(source, index)`.
//! * Output beyond [`AUTO_COLLAPSE_LINES`](crate::cell::AUTO_COLLAPSE_LINES) starts collapsed
//!   (spec §3.4), and so does kernel startup output (spec §4.4 item 7); the user's own choice
//!   replaces the default.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use console_domain::document::{Cell, CellKind, CommandCell, Document, OutputCell, SystemNotice};
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::kernel::{KernelLevel, KernelSessionInfo};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::{Run, RunStatus};
use console_domain::screen::{Screen, ScreenUpdate};

use crate::cell::{
    CollapsedPreview, PREVIEW_HEAD_LINES, PREVIEW_TAIL_LINES, collapsed_preview,
    collapses_automatically,
};
use crate::daemon::{DaemonEvent, DaemonRequest, OutputLines, Placement, RequestKind};

/// Lines of expanded output the pane shows: the last ones. Older lines of a longer output are
/// one "show all" away in a later step of the view (spec §3.4, §8.2 virtualisation); search,
/// copy and export never depend on what is shown.
pub const EXPANDED_LINES: u64 = 5_000;

/// The most lines one fetch asks for (spec §7.4: the daemon may answer fewer, to fit a frame).
pub const FETCH_LINES: u32 = 500;

/// A live screen as the pane holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveScreen {
    /// The screen.
    pub screen: Screen,
    /// Increases with every completed change; the grid caches by it.
    pub revision: u64,
    /// A change arrived in parts (`ScreenUpdate::more`) and its last part is still missing:
    /// the screen is not shown changed until it arrives (spec §7.4 kind 3).
    partial: bool,
}

/// The output of a command run or an output cell, as the pane shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputView {
    /// The stream.
    pub source: OutputSource,
    /// The lines the stream still has (`first_line..lines`, spec §10.3).
    pub kept: Range<u64>,
    /// Whether the output is collapsed.
    pub collapsed: bool,
    /// Head and tail of collapsed output; `None` when every shown line fits.
    pub preview: Option<CollapsedPreview>,
    /// The ranges of lines to show, in order: the head and the tail of collapsed output, or
    /// one range.
    pub shown: Vec<Range<u64>>,
}

/// What one cell of the document shows (spec §2.3, §3.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellView<'a> {
    /// A command cell, its latest run, the run's output, and its live screen while it runs.
    Command {
        /// The cell.
        cell: &'a Cell,
        /// Its content.
        command: &'a CommandCell,
        /// Its latest run.
        run: Option<&'a Run>,
        /// The latest run's output, once it has started.
        output: Option<OutputView>,
        /// The live screen of the latest run, while it runs.
        live: Option<&'a LiveScreen>,
    },
    /// An `Output` cell: a burst of background output (spec §4.5 rule 2).
    BackgroundOutput {
        /// The cell.
        cell: &'a Cell,
        /// Its content.
        output: &'a OutputCell,
        /// Its lines.
        lines: OutputView,
    },
    /// A `System` cell (spec §2.3).
    System {
        /// The cell.
        cell: &'a Cell,
        /// What it says.
        notice: &'a SystemNotice,
        /// The lines of kernel startup output.
        lines: Option<OutputView>,
    },
    /// A Markdown cell, shown as its source text.
    Markdown {
        /// The cell.
        cell: &'a Cell,
        /// The source.
        source: &'a str,
    },
}

/// What the pane asked for on the open connection.
#[derive(Debug, Default)]
struct Asked {
    /// The document whose subscription was asked for.
    document: Option<DocumentId>,
    /// Runs whose live screens are subscribed.
    screens: BTreeSet<RunId>,
    /// The fetch in flight per stream.
    fetching: BTreeMap<OutputSource, u64>,
    /// Streams whose last fetch failed, at the size they had then: not asked again until the
    /// stream changes.
    failed: BTreeMap<OutputSource, OutputSize>,
}

/// The notebook of one pane: what the daemon said, and what the pane asked for.
#[derive(Debug, Default)]
pub struct NotebookModel {
    placement: Option<Placement>,
    /// The kernel sessions of the placed surface, by ID.
    kernels: BTreeMap<KernelSessionId, KernelSessionInfo>,
    document: Option<Document>,
    screens: BTreeMap<RunId, LiveScreen>,
    lines: BTreeMap<OutputSource, BTreeMap<u64, LogicalLine>>,
    /// Increases whenever lines of a stream are added; the grid caches by it.
    line_revisions: BTreeMap<OutputSource, u64>,
    /// The user's own choice per cell; absent: the default (spec §3.4).
    collapsed: BTreeMap<CellId, bool>,
    /// The daemon process the document's sequence numbers belong to (spec §7.2).
    instance: Option<[u8; 16]>,
    /// `None` while there is no connection.
    asked: Option<Asked>,
}

impl NotebookModel {
    /// An empty notebook: nothing placed, nothing asked.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A connection to daemon process `instance` is open. Another instance than before voids
    /// the document's sequence numbers and the live screens (spec §7.2); fetched lines stay,
    /// because a line never changes. Nothing is asked until the placement arrives.
    pub fn connected(&mut self, instance: [u8; 16]) {
        if self.instance != Some(instance) {
            self.document = None;
            self.screens.clear();
        }
        self.instance = Some(instance);
        self.asked = Some(Asked::default());
    }

    /// The connection ended. What is shown stays until the next connection says otherwise.
    pub fn disconnected(&mut self) {
        self.asked = None;
        for screen in self.screens.values_mut() {
            screen.partial = false;
        }
    }

    /// Applies what the daemon said, and returns what to ask next.
    pub fn apply(&mut self, event: DaemonEvent) -> Vec<DaemonRequest> {
        let mut requests = Vec::new();
        match event {
            DaemonEvent::Placement(placement) => self.place(placement),
            DaemonEvent::Kernel(info) => {
                if self.surface() == Some(info.surface) {
                    self.kernels.insert(info.id, info);
                }
            }
            DaemonEvent::Snapshot(snapshot) => {
                let ours = self.placement.as_ref().map(|p| p.surface.document);
                if ours == Some(snapshot.document) {
                    match Document::from_snapshot(snapshot) {
                        Ok(document) => self.document = Some(document),
                        Err(error) => {
                            tracing::warn!(%error, "the document snapshot is inconsistent");
                            self.resubscribe();
                        }
                    }
                }
            }
            DaemonEvent::Delta(delta) => {
                if let Some(document) = self.document.as_mut().filter(|d| d.id() == delta.document)
                    && let Err(error) = document.apply(&delta)
                {
                    tracing::warn!(%error, "a document delta does not apply; subscribing again");
                    self.document = None;
                    self.resubscribe();
                }
            }
            DaemonEvent::DocumentEnded(document) => {
                if let Some(asked) = self.asked.as_mut().filter(|a| a.document == Some(document)) {
                    asked.document = None;
                }
            }
            DaemonEvent::Screen(update) => requests.extend(self.apply_screen(&update)),
            DaemonEvent::ScreenEnded(run) => {
                if let Some(asked) = self.asked.as_mut() {
                    asked.screens.remove(&run);
                }
                self.screens.remove(&run);
            }
            DaemonEvent::Lines(lines) => self.store_lines(lines),
            DaemonEvent::Failed { request, error } => {
                // The daemon's messages carry no terminal output and no command text
                // (`docs/protocols/client.md` "Errors"); still, debug level only.
                tracing::debug!(?request, %error, "a request failed");
                // A failed subscription is not asked for again on this connection; a stream
                // whose fetch failed is not asked again until it changes.
                if let RequestKind::Fetch(source) = request {
                    let size = self.document.as_ref().and_then(|d| size_of(d, source));
                    if let Some(asked) = self.asked.as_mut() {
                        asked.fetching.remove(&source);
                        if let Some(size) = size {
                            asked.failed.insert(source, size);
                        }
                    }
                }
            }
        }
        requests.extend(self.requests());
        requests
    }

    /// Collapses or expands the output of `cell` (spec §3.4), and returns what to fetch for it.
    pub fn toggle_collapsed(&mut self, cell: CellId) -> Vec<DaemonRequest> {
        let now = self.is_collapsed(cell);
        self.collapsed.insert(cell, !now);
        self.requests()
    }

    /// Where the shown surface is placed.
    #[must_use]
    pub fn placement(&self) -> Option<&Placement> {
        self.placement.as_ref()
    }

    /// The document, once its snapshot has arrived.
    #[must_use]
    pub fn document(&self) -> Option<&Document> {
        self.document.as_ref()
    }

    /// The kernel session the surface shows: its live one, else the most recent one
    /// (spec §2.2: a surface binds at most one live kernel session).
    #[must_use]
    pub fn kernel(&self) -> Option<&KernelSessionInfo> {
        self.kernels
            .values()
            .rev()
            .find(|info| info.state.is_live())
            .or_else(|| self.kernels.values().next_back())
    }

    /// Whether the surface's kernel takes new runs now: it is live and not Raw level, where the
    /// whole session is one live cell (spec §4.2). A busy kernel queues them (spec §3.6).
    #[must_use]
    pub fn can_run(&self) -> bool {
        self.kernel().is_some_and(|info| info.state.is_live() && info.level != KernelLevel::Raw)
    }

    /// Where the kernel runs (spec §3.4: the header shows it when it is not the host).
    #[must_use]
    pub fn exec_env(&self) -> ExecEnv {
        self.kernel().map_or(ExecEnv::Host, |info| info.launch.env.clone())
    }

    /// The live screen of `run`, if it is held.
    #[must_use]
    pub fn screen(&self, run: RunId) -> Option<&LiveScreen> {
        self.screens.get(&run)
    }

    /// The running run whose program uses the alternate screen: its cell fills the pane
    /// (spec §3.5, §5.4).
    #[must_use]
    pub fn full_screen_run(&self) -> Option<RunId> {
        let document = self.document.as_ref()?;
        document
            .runs()
            .filter(|run| run.status == RunStatus::Running)
            .find(|run| self.screens.get(&run.id).is_some_and(|live| live.screen.alternate()))
            .map(|run| run.id)
    }

    /// Whether `cell`'s output is collapsed: the user's choice, else the default (spec §3.4,
    /// §4.4 item 7).
    #[must_use]
    pub fn is_collapsed(&self, cell: CellId) -> bool {
        if let Some(choice) = self.collapsed.get(&cell) {
            return *choice;
        }
        let Some(cell) = self.document.as_ref().and_then(|d| d.cell(cell)) else { return false };
        match &cell.kind {
            CellKind::System(SystemNotice::StartupOutput(_)) => true,
            CellKind::Output(output) => collapses_automatically(kept(output.output)),
            CellKind::Command(command) => latest_run(self.document.as_ref(), command)
                .is_some_and(|run| collapses_automatically(kept(run.output))),
            _ => false,
        }
    }

    /// The fetched lines of `source` in `range`, from its start up to the first one that has
    /// not arrived yet.
    pub fn lines(
        &self,
        source: OutputSource,
        range: Range<u64>,
    ) -> impl Iterator<Item = &LogicalLine> + '_ {
        let cached = self.lines.get(&source);
        range.map_while(move |index| cached.and_then(|lines| lines.get(&index)))
    }

    /// Increases whenever lines of `source` arrive.
    #[must_use]
    pub fn line_revision(&self, source: OutputSource) -> u64 {
        self.line_revisions.get(&source).copied().unwrap_or(0)
    }

    /// The cells of the document, in order, with what each shows.
    pub fn cells(&self) -> impl Iterator<Item = CellView<'_>> + '_ {
        let document = self.document.as_ref();
        document.into_iter().flat_map(|d| d.cells()).map(move |cell| self.view(cell))
    }

    fn view<'a>(&'a self, cell: &'a Cell) -> CellView<'a> {
        let collapsed = self.is_collapsed(cell.id);
        match &cell.kind {
            CellKind::Command(command) => {
                let run = latest_run(self.document.as_ref(), command);
                let output = run
                    .filter(|run| !run.never_started())
                    .map(|run| output_view(OutputSource::Run(run.id), run.output, collapsed));
                let live = run
                    .filter(|run| run.status == RunStatus::Running)
                    .and_then(|run| self.screens.get(&run.id));
                CellView::Command { cell, command, run, output, live }
            }
            CellKind::Output(output) => CellView::BackgroundOutput {
                cell,
                output,
                lines: output_view(OutputSource::Cell(cell.id), output.output, collapsed),
            },
            CellKind::System(notice) => {
                let lines = match notice {
                    SystemNotice::StartupOutput(output) => {
                        Some(output_view(OutputSource::Cell(cell.id), output.output, collapsed))
                    }
                    _ => None,
                };
                CellView::System { cell, notice, lines }
            }
            CellKind::Markdown { source } => CellView::Markdown { cell, source },
        }
    }

    fn surface(&self) -> Option<SurfaceId> {
        self.placement.as_ref().map(|placement| placement.surface.id)
    }

    fn place(&mut self, placement: Option<Placement>) {
        let same_surface = self.surface() == placement.as_ref().map(|p| p.surface.id);
        if !same_surface {
            self.document = None;
            self.kernels.clear();
            self.screens.clear();
            self.lines.clear();
            self.line_revisions.clear();
            self.collapsed.clear();
        }
        self.placement = placement;
    }

    /// Asks for a new snapshot of the document on the next [`Self::requests`].
    fn resubscribe(&mut self) {
        if let Some(asked) = self.asked.as_mut() {
            asked.document = None;
        }
    }

    fn apply_screen(&mut self, update: &ScreenUpdate) -> Vec<DaemonRequest> {
        let subscribed = self.asked.as_ref().is_some_and(|a| a.screens.contains(&update.run));
        if !subscribed {
            return Vec::new();
        }
        if !self.screens.contains_key(&update.run) {
            // An update without a reset for a screen that is not held cannot apply.
            if !update.reset {
                return self.resubscribe_screen(update.run);
            }
            let blank =
                LiveScreen { screen: Screen::new(update.size), revision: 0, partial: false };
            self.screens.insert(update.run, blank);
        }
        let Some(live) = self.screens.get_mut(&update.run) else { return Vec::new() };
        match live.screen.apply(update) {
            Ok(()) => {
                live.partial = update.more;
                if !update.more {
                    live.revision += 1;
                }
                Vec::new()
            }
            Err(error) => {
                tracing::debug!(%error, "a live-screen update does not apply; subscribing again");
                self.resubscribe_screen(update.run)
            }
        }
    }

    fn resubscribe_screen(&mut self, run: RunId) -> Vec<DaemonRequest> {
        self.screens.remove(&run);
        if let Some(asked) = self.asked.as_mut() {
            asked.screens.remove(&run);
        }
        vec![DaemonRequest::UnsubscribeScreen(run)]
    }

    fn store_lines(&mut self, fetched: OutputLines) {
        let OutputLines { source, first_line, lines, size: _ } = fetched;
        // One fetch is in flight per stream, so this is its answer, whatever line it starts
        // at (the daemon starts at the first line still kept).
        if let Some(asked) = self.asked.as_mut() {
            asked.fetching.remove(&source);
        }
        if lines.is_empty() {
            // Nothing to show from there: not asked again until the stream changes, so that a
            // stream whose lines were removed meanwhile is not asked for in a loop.
            let size = self.document.as_ref().and_then(|d| size_of(d, source));
            if let (Some(asked), Some(size)) = (self.asked.as_mut(), size) {
                asked.failed.insert(source, size);
            }
            return;
        }
        let cached = self.lines.entry(source).or_default();
        for (index, line) in (first_line..).zip(lines) {
            cached.insert(index, line);
        }
        *self.line_revisions.entry(source).or_default() += 1;
    }

    /// What to ask the daemon now, given what was asked on this connection.
    fn requests(&mut self) -> Vec<DaemonRequest> {
        // Taken out while the cells are looked at, and put back below.
        let Some(mut asked) = self.asked.take() else { return Vec::new() };
        let mut requests = Vec::new();

        // The document (spec §7.4 kind 1).
        if let Some(placement) = &self.placement
            && asked.document != Some(placement.surface.document)
        {
            let resume_after = self
                .document
                .as_ref()
                .filter(|d| d.id() == placement.surface.document)
                .map(Document::seq);
            requests.push(DaemonRequest::SubscribeDocument {
                document: placement.surface.document,
                resume_after,
            });
        }

        // Live screens of running runs (spec §3.5, §7.4 kind 3).
        let running: BTreeSet<RunId> = self
            .document
            .iter()
            .flat_map(|d| d.runs())
            .filter(|run| run.status == RunStatus::Running)
            .map(|run| run.id)
            .collect();
        // A run that stopped running leaves the set without a request: the daemon ends its
        // screen subscription itself when the run finishes (`client.md` "unsubscribed").
        for run in running.difference(&asked.screens) {
            requests.push(DaemonRequest::SubscribeScreen(*run));
        }

        // Output lines (spec §7.4 kind 2).
        let views: Vec<OutputView> = self
            .cells()
            .filter_map(|view| match view {
                CellView::Command { output, .. } => output,
                CellView::BackgroundOutput { lines, .. } => Some(lines),
                CellView::System { lines, .. } => lines,
                CellView::Markdown { .. } => None,
            })
            .collect();
        let mut fetches = Vec::new();
        for view in &views {
            if asked.fetching.contains_key(&view.source) {
                continue;
            }
            let size = self.document.as_ref().and_then(|d| size_of(d, view.source));
            if size.is_some() && asked.failed.get(&view.source) == size.as_ref() {
                continue;
            }
            if let Some(missing) = self.first_missing(view) {
                let wanted = (missing.end - missing.start).min(u64::from(FETCH_LINES));
                let max_lines = u32::try_from(wanted).unwrap_or(FETCH_LINES);
                fetches.push((view.source, missing.start, max_lines));
            }
        }

        if let Some(placement) = &self.placement {
            asked.document = Some(placement.surface.document);
        }
        for (source, first_line, max_lines) in fetches {
            asked.fetching.insert(source, first_line);
            asked.failed.remove(&source);
            requests.push(DaemonRequest::Fetch { source, first_line, max_lines });
        }
        // Screens of runs that no longer run are not shown.
        self.screens.retain(|run, _| running.contains(run));
        asked.screens = running;
        self.asked = Some(asked);
        requests
    }

    /// The first range of lines `view` shows that has not been fetched.
    fn first_missing(&self, view: &OutputView) -> Option<Range<u64>> {
        let cached = self.lines.get(&view.source);
        for range in view.shown.iter().filter(|range| !range.is_empty()) {
            // Walk the cached lines of the range until the first gap.
            let mut next = range.start;
            let mut after_gap = None;
            for index in
                cached.into_iter().flat_map(|lines| lines.range(range.clone())).map(|(i, _)| *i)
            {
                if index != next {
                    after_gap = Some(index);
                    break;
                }
                next += 1;
            }
            if next < range.end {
                return Some(next..after_gap.unwrap_or(range.end));
            }
        }
        None
    }
}

/// The lines of a stream that are kept.
fn kept(size: OutputSize) -> u64 {
    size.lines - size.first_line
}

/// The latest run of a command cell.
fn latest_run<'a>(document: Option<&'a Document>, command: &CommandCell) -> Option<&'a Run> {
    document.and_then(|d| command.runs.last().and_then(|run| d.run(*run)))
}

/// The size of a stream, from the document.
fn size_of(document: &Document, source: OutputSource) -> Option<OutputSize> {
    match source {
        OutputSource::Run(run) => document.run(run).map(|run| run.output),
        OutputSource::Cell(cell) => document.cell(cell).and_then(Cell::output).map(|o| o.output),
    }
}

/// What the pane shows of a stream of `size`:
///
/// * collapsed output longer than its previews: the head and the tail (spec §3.4);
/// * collapsed output that fits its previews: nothing; the heading says how many lines it
///   has (spec §4.4 item 7: kernel startup output "collapsed");
/// * expanded output: the last [`EXPANDED_LINES`] lines.
fn output_view(source: OutputSource, size: OutputSize, collapsed: bool) -> OutputView {
    let kept = size.first_line..size.lines;
    let preview = collapsed
        .then(|| collapsed_preview(kept.clone(), PREVIEW_HEAD_LINES, PREVIEW_TAIL_LINES))
        .flatten();
    let shown = match &preview {
        Some(preview) => vec![preview.head.clone(), preview.tail.clone()],
        None if collapsed => Vec::new(),
        None => vec![kept.start.max(kept.end.saturating_sub(EXPANDED_LINES))..kept.end],
    };
    OutputView { source, kept, collapsed, preview, shown }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
