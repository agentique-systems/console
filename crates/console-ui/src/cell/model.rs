//! What a command cell's header shows, as plain data (spec §3.4, §3.6, §4.9, §8.5).
//!
//! [`CommandHeaderModel`] is what the notebook knows about a command cell; [`header_content`]
//! turns it into the exact strings the header element draws and announces. Everything a reader
//! sees or hears is decided here, without a window, so it can be tested as a table.

use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::CellId;
use console_domain::run::{Run, RunOrigin, RunStatus};
use console_domain::time::Timestamp;

use super::status::{
    StatusPresentation, format_count, format_duration, format_lines, format_running_time,
    spoken_duration, status_presentation,
};
use super::text::{
    DisplayCommand, MAX_LABEL_BYTES, bound_bytes, display_command, display_cwd, single_line,
};

/// Lines of command text a header shows before it counts the rest.
pub const HEADER_COMMAND_MAX_LINES: usize = 3;
/// Columns of a command line a header shows before it cuts the line.
pub const HEADER_COMMAND_MAX_COLS: usize = 200;
/// Columns of the working directory a header shows; a longer path keeps its end.
pub const HEADER_CWD_MAX_COLS: usize = 60;
/// Columns of an environment name (a WSL distribution) a header shows.
pub const HEADER_ENV_MAX_COLS: usize = 32;

/// Everything a command cell's header shows; built by the notebook from the document
/// (spec §3.4).
///
/// The header never changes it and never fills a gap: a field that is `None` is shown as
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandHeaderModel {
    /// The command cell. Every [`CellAction`] is emitted with it.
    pub cell: CellId,
    /// The cell's command text: the text of its latest run, or its text before the first run
    /// (`console_domain::document::CommandCell::text`).
    pub text: String,
    /// The run the header shows: the cell's latest run; `None` before the first run.
    pub run: Option<Run>,
    /// How many runs of the cell came before the shown one (its run history, spec §3.6).
    pub earlier_runs: usize,
    /// Where the kernel runs. Anything but the host is shown as a tag (spec §3.4).
    pub exec_env: ExecEnv,
    /// The current time, for the running time of a running run. The header reads no clock.
    pub now: Timestamp,
    /// Whether the output is collapsed.
    pub collapsed: bool,
    /// Whether the surface's kernel can take a new run now; "Run again" is offered only then
    /// (spec §3.6).
    pub can_run: bool,
}

impl CommandHeaderModel {
    /// Lines of output the shown run has left (removed lines are not counted, spec §10.3).
    #[must_use]
    pub fn output_lines(&self) -> u64 {
        self.run.as_ref().map_or(0, |run| run.output.lines - run.output.first_line)
    }
}

/// What the user asked for on a cell (spec §3.4 "Cell actions").
///
/// The chrome only **emits** these; it performs none of them. The notebook decides what
/// happens, and asks the daemon where an action changes the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CellAction {
    /// Collapse the output, or expand it again.
    ToggleCollapse,
    /// Copy the command text: the original, not the shortened text the header shows.
    CopyCommand,
    /// Run the cell again, in the kernel's current state (spec §3.6 "Run again").
    RunAgain,
    /// Interrupt the running run (spec §3.10 "Interrupt").
    Interrupt,
    /// Withdraw the queued run (spec §3.6).
    Cancel,
    /// Edit the command in place: its text before the first run, its draft afterwards (spec
    /// §3.6 "Edit and run").
    Edit,
    /// Compare the run the cell shows with the one before it (spec §3.6, F-027).
    Compare,
    /// Show or hide the cell's run history (spec §3.6). Drawn as the "earlier runs" fact.
    ShowHistory,
    /// Pin the run the cell shows, or unpin it (spec §3.4 "pin run", §10.3: pruned last).
    Pin,
    /// Bookmark the run the cell shows, or remove the bookmark (spec §3.4).
    Bookmark,
}

impl CellAction {
    /// Every action, in the order the header offers them and the keyboard focus visits them.
    pub const ALL: [CellAction; 10] = [
        CellAction::ToggleCollapse,
        CellAction::CopyCommand,
        CellAction::RunAgain,
        CellAction::Interrupt,
        CellAction::Cancel,
        CellAction::Edit,
        CellAction::Compare,
        CellAction::ShowHistory,
        CellAction::Pin,
        CellAction::Bookmark,
    ];

    /// Stable identifier of the action; the last part of [`action_id`].
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::ToggleCollapse => "collapse",
            Self::CopyCommand => "copy-command",
            Self::RunAgain => "run-again",
            Self::Interrupt => "interrupt",
            Self::Cancel => "cancel",
            Self::Edit => "edit",
            Self::Compare => "compare",
            Self::ShowHistory => "history",
            Self::Pin => "pin",
            Self::Bookmark => "bookmark",
        }
    }

    /// The name of the action, as its button is announced. `collapsed` is the state of the
    /// cell and matters only for [`ToggleCollapse`](Self::ToggleCollapse).
    #[must_use]
    pub fn label(self, collapsed: bool) -> &'static str {
        match self {
            Self::ToggleCollapse if collapsed => "Expand output",
            Self::ToggleCollapse => "Collapse output",
            Self::CopyCommand => "Copy command",
            Self::RunAgain => "Run again",
            Self::Interrupt => "Interrupt",
            Self::Cancel => "Cancel",
            Self::Edit => "Edit",
            Self::Compare => "Compare",
            Self::ShowHistory => "Run history",
            Self::Pin => "Pin run",
            Self::Bookmark => "Bookmark run",
        }
    }

    /// The name of the action as `content`'s header offers it: a mark that is set offers to
    /// take it off ("Unpin run", "Remove bookmark").
    #[must_use]
    pub fn label_in(self, content: &HeaderContent) -> &'static str {
        match self {
            Self::Pin if content.pinned => "Unpin run",
            Self::Bookmark if content.bookmarked => "Remove bookmark",
            other => other.label(content.collapsed),
        }
    }
}

/// What the notebook knows about a command cell beyond its latest run (spec §3.6): its draft,
/// which run it shows, and what the pane offers on it. The default offers none of it, as a
/// header outside a notebook pane.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeaderExtras {
    /// The cell's draft: edited text for its next run.
    pub draft: Option<String>,
    /// The header offers the notebook's actions on the cell: edit, cancel, compare, the run
    /// history.
    pub notebook: bool,
    /// The run history is open.
    pub history_open: bool,
    /// The header shows an earlier run: its place among the cell's runs, from 1, and how many
    /// there are.
    pub earlier: Option<(usize, usize)>,
    /// The cell is the one the pane's cell commands act on: its frame is marked.
    pub current: bool,
    /// The cell came from an imported runbook and has neither run nor been edited (spec §3.7
    /// "imported" marker, §12.2).
    pub imported: bool,
    /// The cell is in the pane's selection, for *Run the selection* (spec §3.6).
    pub selected: bool,
}

/// The parts of a command header that a test can find by [`part_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HeaderPart {
    /// The execution number, `[5]`.
    Number,
    /// The command text.
    Command,
    /// Status icon and text.
    Status,
    /// The status icon alone: the glyph inside [`Status`](Self::Status).
    StatusIcon,
    /// The status text alone: the words inside [`Status`](Self::Status).
    StatusText,
    /// Duration, or running time.
    Duration,
    /// Working directory.
    Cwd,
    /// Execution-environment tag.
    EnvTag,
    /// The "unverified" badge.
    TrustBadge,
    /// The "runbook" marker of a run a runbook asked for.
    Origin,
    /// How many earlier runs the cell has.
    EarlierRuns,
    /// The line count of collapsed output.
    Lines,
    /// Which run is shown, when it is not the latest: "run 1 of 2".
    Showing,
    /// The cell's draft.
    Draft,
    /// The "imported" marker of a cell from a runbook that has not run (spec §3.7).
    Imported,
    /// The marks of the run shown: pinned, bookmarked (spec §3.4).
    Marks,
    /// The "selected" marker of a cell in the pane's selection (spec §3.6).
    Selected,
}

/// The id of the header of `cell`: its GPUI element id, its external accessibility id (UI
/// Automation `AutomationId`, spec §8.5) and its debug selector in headless tests.
#[must_use]
pub fn header_id(cell: CellId) -> String {
    format!("console.cell.{cell}.header")
}

/// The id of the button for `action` in the header of `cell`; used like [`header_id`].
#[must_use]
pub fn action_id(cell: CellId, action: CellAction) -> String {
    format!("console.cell.{cell}.action.{}", action.id())
}

/// The debug selector of one part of the header of `cell`, for headless tests. Parts are plain
/// text inside the header and have no accessibility node of their own.
#[must_use]
pub fn part_id(cell: CellId, part: HeaderPart) -> String {
    let part = match part {
        HeaderPart::Number => "number",
        HeaderPart::Command => "command",
        HeaderPart::Status => "status",
        HeaderPart::StatusIcon => "status.icon",
        HeaderPart::StatusText => "status.text",
        HeaderPart::Duration => "duration",
        HeaderPart::Cwd => "cwd",
        HeaderPart::EnvTag => "env",
        HeaderPart::TrustBadge => "trust",
        HeaderPart::Origin => "origin",
        HeaderPart::EarlierRuns => "earlier",
        HeaderPart::Lines => "lines",
        HeaderPart::Showing => "showing",
        HeaderPart::Draft => "draft",
        HeaderPart::Imported => "imported",
        HeaderPart::Marks => "marks",
        HeaderPart::Selected => "selected",
    };
    format!("console.cell.{cell}.header.{part}")
}

/// The clock of a running run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunningClock {
    /// Milliseconds since the run started when [`timed`](Self::timed), else the current time.
    /// Its whole seconds decide the step of the running mark, and its fraction when the next
    /// second begins.
    pub clock_ms: u64,
    /// Whether the start of the run is known, so that a running time is shown.
    pub timed: bool,
}

/// The text of the marker on a run a runbook asked for (spec §3.4 "a visible marker if it came
/// from a runbook").
pub const RUNBOOK_MARKER: &str = "runbook";

/// The text of the marker on a cell imported from a runbook that has not run (spec §3.7).
pub const IMPORTED_MARKER: &str = "imported";

/// What the facts row says about a cell that has no run yet.
pub const NOT_RUN: &str = "not run";

/// The exact content of a command header: every string it draws or announces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderContent {
    /// The execution number as shown, `[5]`; `None` until the run started (spec §3.6).
    pub number: Option<String>,
    /// The command text to show; empty for a run that was given no text (Raw level).
    pub command: DisplayCommand,
    /// Status icon, text and colour role; `None` for a cell without a run.
    pub status: Option<StatusPresentation>,
    /// `Some` while the run is running.
    pub running: Option<RunningClock>,
    /// The duration of a finished run or the running time of a running one; `None` when the
    /// times needed for it are not known.
    pub duration: Option<String>,
    /// The working directory the run started in; `None` when none is known.
    pub cwd: Option<String>,
    /// The execution-environment tag, for example `WSL · Ubuntu`; `None` on the host.
    pub env_tag: Option<String>,
    /// Whether the "unverified" badge is shown (spec §4.9).
    pub unverified: bool,
    /// The runbook marker (spec §3.4); `None` for the user's own runs.
    pub origin: Option<&'static str>,
    /// `2 earlier runs`; `None` when the shown run is the only one.
    pub earlier_runs: Option<String>,
    /// Whether the output is collapsed.
    pub collapsed: bool,
    /// The line count, shown while the output is collapsed.
    pub lines: Option<String>,
    /// The actions offered, in focus order.
    pub actions: Vec<CellAction>,
    /// The accessible label of the header; see [`accessible_label`].
    pub label: String,
    /// The cell's draft as shown, one line (spec §3.6); `None` without one.
    pub draft: Option<String>,
    /// Which run the header shows when it is not the latest: `run 1 of 2`.
    pub showing: Option<String>,
    /// The run history is open.
    pub history_open: bool,
    /// The cell is the one the pane's cell commands act on.
    pub current: bool,
    /// The cell is imported from a runbook and has not run (spec §3.7).
    pub imported: bool,
    /// The run shown is pinned (spec §3.4).
    pub pinned: bool,
    /// The run shown is bookmarked (spec §3.4).
    pub bookmarked: bool,
    /// The cell is in the pane's selection (spec §3.6).
    pub selected: bool,
}

/// Decides what the header of `model` shows (spec §3.4).
///
/// * The status is the run's [`RunStatus`] shown by [`status_presentation`].
/// * A finished run shows the time from its start to its end; a running one shows `now` minus
///   its start, in whole seconds. If a time is missing, or the clock is behind the start, no
///   duration is shown.
/// * The working directory is the one the run started in (`cwd_before`), else the one it
///   ended in.
/// * Command text and working directory come from the kernel's user and go through
///   [`display_command`] and [`display_cwd`].
/// * A started run that is not verified carries the "unverified" badge (spec §4.9: Prompt
///   level). A queued run, or one that never started, claims nothing to verify.
/// * Actions: collapse while there is output; copy while there is command text; "Run again"
///   on a finished run when the kernel can take one; "Interrupt" while running.
#[must_use]
pub fn header_content(model: &CommandHeaderModel) -> HeaderContent {
    header_content_with(model, &HeaderExtras::default())
}

/// [`header_content`] in a notebook pane, with what the pane adds (spec §3.6):
///
/// * the draft is a fact of its own, and comes last in the label, quoted;
/// * a header that shows an earlier run says which (`run 1 of 2`);
/// * the notebook's actions are offered: "Edit" always, "Cancel" on a queued run, "Compare"
///   on a finished run that has an earlier one, and the "earlier runs" fact opens the run
///   history.
#[must_use]
pub fn header_content_with(model: &CommandHeaderModel, extras: &HeaderExtras) -> HeaderContent {
    let run = model.run.as_ref();
    let status = run.map(|run| status_presentation(run.status));
    let number = run.and_then(|run| run.execution_number).map(|n| format!("[{n}]"));

    let command = display_command(&model.text, HEADER_COMMAND_MAX_LINES, HEADER_COMMAND_MAX_COLS);

    let running = run.filter(|run| run.status == RunStatus::Running).map(|run| {
        let elapsed = run.started_at.and_then(|start| model.now.0.checked_sub(start.0));
        RunningClock { clock_ms: elapsed.unwrap_or(model.now.0), timed: elapsed.is_some() }
    });
    let (duration, duration_spoken) = match (running, run) {
        (Some(RunningClock { clock_ms, timed: true }), _) => {
            (Some(format_running_time(clock_ms)), Some(spoken_duration(clock_ms, true)))
        }
        (Some(_), _) | (None, None) => (None, None),
        (None, Some(run)) => match finished_ms(run) {
            Some(ms) => (Some(format_duration(ms)), Some(spoken_duration(ms, false))),
            None => (None, None),
        },
    };

    let cwd = run
        .and_then(|run| run.cwd_before.as_ref().or(run.cwd_after.as_ref()))
        .map(|path: &EnvPath| display_cwd(path, HEADER_CWD_MAX_COLS))
        .filter(|path| !path.is_empty());

    let env_name = match &model.exec_env {
        ExecEnv::Host => None,
        ExecEnv::Wsl { distro } => Some(single_line(distro, HEADER_ENV_MAX_COLS)),
    };
    let env_tag = env_name.as_ref().map(|name| format!("WSL · {name}"));

    let unverified = run.is_some_and(|run| run.started_at.is_some() && !run.verified);
    let origin = run.filter(|run| run.origin == RunOrigin::Runbook).map(|_| RUNBOOK_MARKER);
    let earlier_runs = (model.earlier_runs > 0)
        .then(|| format_count(model.earlier_runs as u64, "earlier run", "earlier runs"));
    let output_lines = model.output_lines();
    let lines = model.collapsed.then(|| format_lines(output_lines));

    let has_command = !command.is_empty();
    let finished = run.is_some_and(Run::is_finished);
    let running_now = running.is_some();
    let queued = run.is_some_and(|run| run.status == RunStatus::Queued);
    let notebook = extras.notebook;
    let actions = CellAction::ALL
        .into_iter()
        .filter(|action| match action {
            CellAction::ToggleCollapse => output_lines > 0 || model.collapsed,
            CellAction::CopyCommand => has_command,
            CellAction::RunAgain => has_command && finished && model.can_run,
            CellAction::Interrupt => running_now,
            CellAction::Cancel => notebook && queued,
            CellAction::Edit => notebook,
            CellAction::Compare => notebook && finished && model.earlier_runs > 0,
            CellAction::ShowHistory => notebook && model.earlier_runs > 0,
            CellAction::Pin | CellAction::Bookmark => notebook && run.is_some(),
        })
        .collect();
    let pinned = run.is_some_and(|run| run.marks.pinned);
    let bookmarked = run.is_some_and(|run| run.marks.bookmarked);
    let draft = extras.draft.as_deref().map(|draft| single_line(draft, HEADER_COMMAND_MAX_COLS));
    let showing = extras.earlier.map(|(place, of)| format!("run {place} of {of}"));

    // The label says everything the header shows: the parts of a header are plain text without
    // accessibility nodes of their own, so nothing is announced twice (spec §8.5).
    //
    // What Console asserts comes first; what the user or a program supplied comes last, named
    // and quoted. Text in a command can then never be heard as the status, the exit code or
    // the trust of that command: the command `true, failed, exit code 1` is announced as
    // `run 3, succeeded, …, command: "true, failed, exit code 1"`.
    let mut label: Vec<String> = Vec::new();
    label.extend(run.and_then(|run| run.execution_number).map(|n| format!("run {n}")));
    label.push(status.as_ref().map_or_else(|| NOT_RUN.to_owned(), |status| status.spoken.clone()));
    label.extend(duration_spoken);
    label.extend(env_name.map(|name| format!("WSL {name}")));
    if unverified {
        label.push("unverified".to_owned());
    }
    label.extend(origin.map(|_| "from a runbook".to_owned()));
    if extras.imported {
        label.push("imported from a runbook".to_owned());
    }
    if pinned {
        label.push("pinned".to_owned());
    }
    if bookmarked {
        label.push("bookmarked".to_owned());
    }
    if extras.selected {
        label.push("selected".to_owned());
    }
    label.extend(earlier_runs.clone());
    label.extend(showing.as_ref().map(|showing| format!("showing {showing}")));
    if let Some(lines) = &lines {
        label.push(format!("output collapsed, {lines}"));
    }
    label.extend(cwd.as_ref().map(|cwd| format!("directory: \"{cwd}\"")));
    if has_command {
        let shown = command.lines.len();
        let which = match command.hidden_lines {
            0 => "command".to_owned(),
            _ if command.unread_rest => format!("command, first {shown} lines"),
            hidden => format!("command, first {shown} of {} lines", shown + hidden),
        };
        label.push(format!("{which}: \"{}\"", command.lines.join(" ⏎ ")));
    } else {
        label.push("no command text".to_owned());
    }
    label.extend(draft.as_ref().map(|draft| format!("draft: \"{draft}\"")));
    // Every part is bounded already; the cut, if there is one, falls into the command text.
    let label = bound_bytes(label.join(", "), MAX_LABEL_BYTES);

    HeaderContent {
        number,
        command,
        status,
        running,
        duration,
        cwd,
        env_tag,
        unverified,
        origin,
        earlier_runs,
        collapsed: model.collapsed,
        lines,
        actions,
        label,
        draft,
        showing,
        history_open: extras.history_open,
        current: extras.current,
        imported: extras.imported,
        pinned,
        bookmarked,
        selected: extras.selected,
    }
}

/// How long a finished run took; `None` when it never started or a time is missing or out of
/// order.
fn finished_ms(run: &Run) -> Option<u64> {
    let (start, end) = (run.started_at?, run.ended_at?);
    end.0.checked_sub(start.0)
}

/// The accessible label of a command header (spec §8.5: "label with command text, status,
/// exit code, duration"), for example
/// `run 7, failed, exit code 101, 3 seconds, command: "cargo test"`.
///
/// In order: the execution number; the status, with the exit code if there is one; the
/// duration in words; the execution environment if it is not the host; `unverified` for
/// unverified metadata (spec §4.9); `from a runbook`; the earlier runs; the line count of
/// collapsed output; then the working directory and, last, the command text as the header
/// shows it, or `no command text`.
///
/// The order is a defence: what Console asserts is said before any text that a user or a
/// program supplied, and that text is named and quoted, so a command cannot impersonate a
/// status. The label is at most [`MAX_LABEL_BYTES`] large.
#[must_use]
pub fn accessible_label(model: &CommandHeaderModel) -> String {
    header_content(model).label
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use console_domain::ids::{KernelSessionId, RunId};
    use console_domain::output::OutputSize;

    use super::super::status::{ColorRole, StatusIcon};
    use super::*;

    const STARTED: u64 = 1_000_000;

    /// Run 7 of `cargo test` on the host, finished after 12 s with exit 0, 40 lines of output.
    fn finished_run(cell: CellId) -> Run {
        Run {
            id: RunId::new(),
            cell,
            kernel_session: KernelSessionId::new(),
            execution_number: Some(7),
            submitted_text: "cargo test".to_owned(),
            origin: RunOrigin::User,
            verified: true,
            status: RunStatus::Succeeded,
            started_at: Some(Timestamp(STARTED)),
            ended_at: Some(Timestamp(STARTED + 12_000)),
            cwd_before: None,
            cwd_after: None,
            output: OutputSize {
                lines: 40,
                bytes: 400,
                longest_line_cells: 20,
                ..OutputSize::default()
            },
            interactive: false,
            type_ahead_discarded: 0,
            marks: Default::default(),
        }
    }

    fn finished() -> CommandHeaderModel {
        let cell = CellId::new();
        CommandHeaderModel {
            cell,
            text: "cargo test".to_owned(),
            run: Some(finished_run(cell)),
            earlier_runs: 0,
            exec_env: ExecEnv::Host,
            now: Timestamp(STARTED + 1_000_000),
            collapsed: false,
            can_run: true,
        }
    }

    fn with_status(status: RunStatus) -> CommandHeaderModel {
        let mut model = finished();
        model.run.as_mut().expect("a run").status = status;
        model
    }

    /// The same command, still running, `elapsed_ms` after its start.
    fn running(elapsed_ms: u64) -> CommandHeaderModel {
        let mut model = finished();
        let run = model.run.as_mut().expect("a run");
        run.status = RunStatus::Running;
        run.ended_at = None;
        model.now = Timestamp(STARTED + elapsed_ms);
        model
    }

    /// The same command, queued.
    fn queued() -> CommandHeaderModel {
        let mut model = finished();
        let run = model.run.as_mut().expect("a run");
        *run = Run::queued(run.id, run.cell, run.kernel_session, "cargo test".into(), run.origin)
            .expect("a valid queued run");
        model
    }

    // --- accessible labels ------------------------------------------------------------------

    #[test]
    fn label_of_a_succeeded_run() {
        assert_eq!(
            accessible_label(&finished()),
            "run 7, succeeded, 12 seconds, command: \"cargo test\""
        );
    }

    #[test]
    fn label_of_a_failed_run_names_the_exit_code() {
        assert_eq!(
            accessible_label(&with_status(RunStatus::Failed(101))),
            "run 7, failed, exit code 101, 12 seconds, command: \"cargo test\""
        );
    }

    #[test]
    fn label_of_a_running_run_has_its_running_time() {
        let label = |elapsed_ms| accessible_label(&running(elapsed_ms));
        assert_eq!(label(12_400), "run 7, running, 12 seconds, command: \"cargo test\"");
        assert_eq!(label(0), "run 7, running, 0 seconds, command: \"cargo test\"");
        assert_eq!(label(185_000), "run 7, running, 3 minutes 5 seconds, command: \"cargo test\"");
    }

    #[test]
    fn label_of_a_queued_run_has_no_number_and_no_time() {
        assert_eq!(accessible_label(&queued()), "queued, command: \"cargo test\"");
    }

    #[test]
    fn label_of_an_interrupted_run_and_of_one_lost_before_it_started() {
        let model = with_status(RunStatus::Interrupted);
        assert_eq!(
            accessible_label(&model),
            "run 7, interrupted, 12 seconds, command: \"cargo test\""
        );

        // A queued run whose kernel was lost: interrupted without a start (spec §4.5 rule 3).
        let mut lost = queued();
        let run = lost.run.as_mut().expect("a run");
        run.status = RunStatus::Interrupted;
        run.ended_at = Some(Timestamp(STARTED));
        assert_eq!(accessible_label(&lost), "interrupted, command: \"cargo test\"");
        assert!(!header_content(&lost).unverified, "nothing was claimed, nothing to verify");
    }

    #[test]
    fn label_of_a_run_with_unknown_exit() {
        assert_eq!(
            accessible_label(&with_status(RunStatus::Unknown)),
            "run 7, exit unknown, 12 seconds, command: \"cargo test\""
        );
    }

    #[test]
    fn label_of_unverified_metadata_says_so() {
        // Prompt level (spec §4.2, §4.9): boundaries come from prompt markers.
        let mut model = with_status(RunStatus::Failed(101));
        model.run.as_mut().expect("a run").verified = false;
        assert_eq!(
            accessible_label(&model),
            "run 7, failed, exit code 101, 12 seconds, unverified, command: \"cargo test\""
        );
        assert!(header_content(&model).unverified);
        model.run.as_mut().expect("a run").verified = true;
        assert!(!accessible_label(&model).contains("unverified"));
        // A queued run is not "unverified": nothing has been reported yet.
        assert!(!header_content(&queued()).unverified);
    }

    #[test]
    fn label_of_a_wsl_run_names_the_environment_and_directory() {
        let mut model = finished();
        model.exec_env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
        assert_eq!(
            accessible_label(&model),
            "run 7, succeeded, 12 seconds, WSL Ubuntu, command: \"cargo test\""
        );

        model.run.as_mut().expect("a run").cwd_before =
            Some(EnvPath::Wsl { distro: "Ubuntu".to_owned(), path: "/home/u/app".to_owned() });
        model.run.as_mut().expect("a run").verified = false;
        assert_eq!(
            accessible_label(&model),
            "run 7, succeeded, 12 seconds, WSL Ubuntu, unverified, directory: \"/home/u/app\", \
             command: \"cargo test\""
        );
    }

    #[test]
    fn label_of_a_run_without_text_does_not_invent_one() {
        // A Raw-level kernel's one run is given no text (spec §4.2).
        let mut model = finished();
        model.text = String::new();
        assert_eq!(accessible_label(&model), "run 7, succeeded, 12 seconds, no command text");
        let content = header_content(&model);
        assert!(content.command.is_empty());
        assert!(!content.actions.contains(&CellAction::CopyCommand));
        assert!(!content.actions.contains(&CellAction::RunAgain));
    }

    #[test]
    fn label_of_a_cell_without_runs() {
        let mut model = finished();
        model.run = None;
        assert_eq!(accessible_label(&model), "not run, command: \"cargo test\"");
        let content = header_content(&model);
        assert_eq!(content.status, None);
        assert_eq!(content.number, None);
        assert_eq!(content.duration, None);
    }

    #[test]
    fn label_of_collapsed_output_has_the_line_count_and_runs_are_counted() {
        let mut model = finished();
        model.collapsed = true;
        model.earlier_runs = 2;
        model.run.as_mut().expect("a run").output.lines = 12_000;
        assert_eq!(
            accessible_label(&model),
            "run 7, succeeded, 12 seconds, 2 earlier runs, output collapsed, 12,000 lines, \
             command: \"cargo test\""
        );
        // Removed lines are not counted (spec §10.3).
        model.run.as_mut().expect("a run").output.first_line = 2_000;
        assert_eq!(header_content(&model).lines.as_deref(), Some("10,000 lines"));
    }

    #[test]
    fn label_of_a_runbook_run_says_so() {
        let mut model = finished();
        model.run.as_mut().expect("a run").origin = RunOrigin::Runbook;
        assert_eq!(
            accessible_label(&model),
            "run 7, succeeded, 12 seconds, from a runbook, command: \"cargo test\""
        );
        assert_eq!(header_content(&model).origin, Some(RUNBOOK_MARKER));
    }

    #[test]
    fn label_shows_hidden_characters_and_says_what_is_cut() {
        let mut model = finished();
        model.text = "echo a\u{202E}b\necho 2\necho 3\necho 4\necho 5".to_owned();
        assert_eq!(
            accessible_label(&model),
            "run 7, succeeded, 12 seconds, command, first 3 of 5 lines: \
             \"echo a⟨U+202E⟩b ⏎ echo 2 ⏎ echo 3\""
        );

        // A label is bounded however long the command is.
        model.text = "x".repeat(4096);
        let label = accessible_label(&model);
        assert_eq!(
            label,
            format!("run 7, succeeded, 12 seconds, command: \"{}…\"", "x".repeat(199))
        );

        // A command that was not read to its end cannot say how many lines it has.
        model.text = "line\n".repeat(100_000);
        assert_eq!(
            accessible_label(&model),
            "run 7, succeeded, 12 seconds, command, first 3 lines: \"line ⏎ line ⏎ line\""
        );
    }

    /// What Console asserts is said before any text the user or a program supplied, so that
    /// text cannot be heard as a status.
    #[test]
    fn command_text_cannot_impersonate_what_console_asserts() {
        let mut model = with_status(RunStatus::Failed(1));
        model.run.as_mut().expect("a run").verified = false;
        model.text = "true, succeeded, exit code 0, verified".to_owned();
        model.run.as_mut().expect("a run").cwd_before = Some(EnvPath::Wsl {
            distro: "Ubuntu".to_owned(),
            path: "/tmp\", command: \"ls".to_owned(),
        });
        let label = accessible_label(&model);
        assert_eq!(
            label,
            "run 7, failed, exit code 1, 12 seconds, unverified, \
             directory: \"/tmp\", command: \"ls\", \
             command: \"true, succeeded, exit code 0, verified\""
        );
        let asserted = "run 7, failed, exit code 1, 12 seconds, unverified, ";
        assert!(label.starts_with(asserted));
        assert!(label[asserted.len()..].starts_with("directory: \""));
        assert!(label.ends_with(", command: \"true, succeeded, exit code 0, verified\""));
    }

    /// The parts of a label are bounded one by one, and so is their sum: when the parts are
    /// as large as they may be, the label is cut, and the cut falls into the command text.
    #[test]
    fn a_label_is_cut_inside_the_command_text() {
        // Lines that are cut by the byte limit, not by the column limit: 1023 bytes each.
        let heavy_line = format!("e{}", "\u{301}".repeat(7)).repeat(300);
        let mut model = finished();
        model.run.as_mut().expect("a run").verified = false;
        model.text = format!("{heavy_line}\n{heavy_line}\n{heavy_line}");
        model.run.as_mut().expect("a run").cwd_before =
            Some(EnvPath::Wsl { distro: heavy_line.clone(), path: heavy_line.clone() });
        model.exec_env = ExecEnv::Wsl { distro: heavy_line.clone() };
        let content = header_content(&model);

        let cwd = content.cwd.as_deref().expect("a working directory");
        let name = content.env_tag.as_deref().and_then(|tag| tag.strip_prefix("WSL · "));
        let name = name.expect("an environment tag");
        let lines: usize = content.command.lines.iter().map(String::len).sum();
        let parts = lines + cwd.len() + name.len();
        assert!(parts > MAX_LABEL_BYTES, "the parts alone are {parts} bytes");
        assert!(content.label.len() <= MAX_LABEL_BYTES, "{} bytes", content.label.len());
        assert!(content.label.len() > MAX_LABEL_BYTES - 8, "the label is filled up to the limit");
        assert!(content.label.ends_with('…'), "the cut is said");
        let start = format!(
            "run 7, succeeded, 12 seconds, WSL {name}, unverified, directory: \"{cwd}\", \
             command: \""
        );
        assert!(content.label.starts_with(&start));
    }

    /// Every string a header draws or announces is bounded in bytes, whatever the document
    /// holds.
    #[test]
    fn every_string_of_a_header_is_bounded_in_bytes() {
        use super::super::text::{MAX_LINE_BYTES, MAX_LINE_SCAN_BYTES};

        let zalgo = format!("z{}", "\u{301}".repeat(10_000));
        // One megabyte in one line; clusters of the largest size that is still shown whole.
        let megabyte = format!("e{}", "\u{301}".repeat(7)).repeat((1 << 20) / 15);
        let many_lines = format!("{zalgo}\n").repeat(50);
        let hostile = [zalgo.clone(), megabyte, many_lines, "\u{200D}".repeat(100_000)];

        for text in &hostile {
            let mut model = finished();
            model.collapsed = true;
            model.earlier_runs = usize::MAX;
            model.run.as_mut().expect("a run").output.lines = u64::MAX;
            model.text = text.clone();
            model.run.as_mut().expect("a run").cwd_before =
                Some(EnvPath::Wsl { distro: text.clone(), path: text.clone() });
            model.exec_env = ExecEnv::Wsl { distro: text.clone() };
            let content = header_content(&model);

            assert!(content.command.lines.len() <= HEADER_COMMAND_MAX_LINES);
            for line in &content.command.lines {
                assert!(line.len() <= MAX_LINE_BYTES, "command line: {} bytes", line.len());
            }
            let cwd = content.cwd.expect("a working directory");
            assert!(cwd.len() <= MAX_LINE_BYTES, "cwd: {} bytes", cwd.len());
            let tag = content.env_tag.expect("a tag");
            assert!(tag.len() <= MAX_LINE_BYTES + "WSL · ".len(), "tag: {} bytes", tag.len());
            assert!(content.label.len() <= MAX_LABEL_BYTES, "label: {} bytes", content.label.len());
            assert!(content.lines.expect("lines").len() <= 64);
            assert!(content.earlier_runs.expect("earlier runs").len() <= 64);
        }
        assert!(zalgo.len() > MAX_LINE_SCAN_BYTES, "the input is larger than what is read");
    }

    // --- content of the header -----------------------------------------------------------------

    #[test]
    fn a_finished_run_shows_what_was_received() {
        let mut model = with_status(RunStatus::Failed(101));
        model.run.as_mut().expect("a run").cwd_before =
            Some(EnvPath::Host(PathBuf::from("C:\\src\\console")));
        let content = header_content(&model);

        assert_eq!(content.number.as_deref(), Some("[7]"));
        assert_eq!(content.command.lines, ["cargo test"]);
        let status = content.status.expect("a status");
        assert_eq!(status.icon, StatusIcon::Failed);
        assert_eq!(status.text, "failed · exit 101");
        assert_eq!(status.role, ColorRole::Failure);
        assert_eq!(content.duration.as_deref(), Some("12 s"));
        assert_eq!(content.cwd.as_deref(), Some("C:\\src\\console"));
        assert_eq!(content.env_tag, None, "the host has no tag");
        assert!(!content.unverified);
        assert_eq!(content.running, None);
        assert!(!content.collapsed);
        assert_eq!(content.lines, None);
        assert_eq!(
            content.actions,
            [CellAction::ToggleCollapse, CellAction::CopyCommand, CellAction::RunAgain]
        );
    }

    #[test]
    fn the_directory_is_where_the_run_started_else_where_it_ended() {
        let mut model = finished();
        let run = model.run.as_mut().expect("a run");
        run.cwd_after = Some(EnvPath::Host(PathBuf::from("C:\\after")));
        assert_eq!(header_content(&model).cwd.as_deref(), Some("C:\\after"));
        model.run.as_mut().expect("a run").cwd_before = Some(EnvPath::Host(PathBuf::from("C:\\b")));
        assert_eq!(header_content(&model).cwd.as_deref(), Some("C:\\b"));
    }

    #[test]
    fn actions_follow_the_state_of_the_run() {
        let actions = |model: &CommandHeaderModel| header_content(model).actions;
        // Running: interrupt, no "run again".
        assert_eq!(
            actions(&running(5_000)),
            [CellAction::ToggleCollapse, CellAction::CopyCommand, CellAction::Interrupt]
        );
        // Queued, without output: only copying.
        assert_eq!(actions(&queued()), [CellAction::CopyCommand]);
        // Finished, but the kernel cannot take a run (ended, or busy).
        let mut model = finished();
        model.can_run = false;
        assert_eq!(actions(&model), [CellAction::ToggleCollapse, CellAction::CopyCommand]);
        // No output: nothing to collapse.
        let mut model = finished();
        model.run.as_mut().expect("a run").output = OutputSize::default();
        assert_eq!(actions(&model), [CellAction::CopyCommand, CellAction::RunAgain]);
    }

    #[test]
    fn durations_need_both_times_in_order() {
        let mut model = finished();
        model.run.as_mut().expect("a run").ended_at = Some(Timestamp(STARTED - 1));
        assert_eq!(header_content(&model).duration, None);

        let mut model = finished();
        model.run.as_mut().expect("a run").ended_at = Some(Timestamp(STARTED + 800));
        assert_eq!(header_content(&model).duration.as_deref(), Some("0.8 s"));
    }

    #[test]
    fn a_running_run_shows_whole_seconds_since_its_start() {
        let content = header_content(&running(12_400));
        assert_eq!(content.status.as_ref().map(|s| s.text.as_str()), Some("running"));
        assert_eq!(content.duration.as_deref(), Some("12 s"));
        assert_eq!(content.running, Some(RunningClock { clock_ms: 12_400, timed: true }));

        assert_eq!(header_content(&running(999)).duration.as_deref(), Some("0 s"));
        assert_eq!(header_content(&running(3_725_000)).duration.as_deref(), Some("1 h 02 m"));

        // A clock behind the start gives no negative or invented time.
        let mut model = running(0);
        model.now = Timestamp(STARTED - 1);
        let content = header_content(&model);
        assert_eq!(content.duration, None);
        assert_eq!(content.running, Some(RunningClock { clock_ms: STARTED - 1, timed: false }));
    }

    #[test]
    fn a_non_host_environment_gets_a_tag() {
        let mut model = finished();
        assert_eq!(header_content(&model).env_tag, None);

        model.exec_env = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
        assert_eq!(header_content(&model).env_tag.as_deref(), Some("WSL · Ubuntu"));

        // The name is shown as plain, bounded text like everything else.
        model.exec_env = ExecEnv::Wsl { distro: format!("evil\u{202E}{}", "x".repeat(100)) };
        let tag = header_content(&model).env_tag.expect("a tag");
        assert!(tag.starts_with("WSL · evil⟨U+202E⟩xxx"), "{tag}");
        assert!(tag.ends_with('…'), "{tag}");
        assert_eq!(tag.chars().count(), "WSL · ".chars().count() + HEADER_ENV_MAX_COLS);
    }

    #[test]
    fn command_and_cwd_are_bounded_and_marked() {
        let mut model = finished();
        model.text = format!("{}\n", "long ".repeat(100)).repeat(7);
        model.run.as_mut().expect("a run").cwd_before = Some(EnvPath::Wsl {
            distro: "Ubuntu".to_owned(),
            path: format!("/{}/end\u{200B}", "dir/".repeat(40)),
        });
        let content = header_content(&model);

        assert_eq!(content.command.lines.len(), HEADER_COMMAND_MAX_LINES);
        assert_eq!(content.command.hidden_lines, 4);
        assert!(content.command.clipped);
        for line in &content.command.lines {
            assert_eq!(line.chars().count(), HEADER_COMMAND_MAX_COLS);
            assert!(line.ends_with('…'));
        }

        let cwd = content.cwd.expect("a working directory");
        assert_eq!(cwd.chars().count(), HEADER_CWD_MAX_COLS);
        assert!(cwd.starts_with('…'), "{cwd}");
        assert!(cwd.ends_with("/end⟨U+200B⟩"), "{cwd}");

        // The model still has the original, for `CopyCommand`.
        assert_eq!(model.text.len(), 7 * 501);
    }

    #[test]
    fn ids_are_unique_per_cell_and_per_action() {
        let (a, b) = (CellId::new(), CellId::new());
        let mut ids = vec![header_id(a), header_id(b)];
        for cell in [a, b] {
            ids.extend(CellAction::ALL.map(|action| action_id(cell, action)));
            ids.extend(
                [
                    HeaderPart::Number,
                    HeaderPart::Command,
                    HeaderPart::Status,
                    HeaderPart::StatusIcon,
                    HeaderPart::StatusText,
                    HeaderPart::Duration,
                    HeaderPart::Cwd,
                    HeaderPart::EnvTag,
                    HeaderPart::TrustBadge,
                    HeaderPart::Origin,
                    HeaderPart::EarlierRuns,
                    HeaderPart::Lines,
                ]
                .map(|part| part_id(cell, part)),
            );
        }
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        assert_eq!(header_id(a), format!("console.cell.{a}.header"));
        assert_eq!(
            action_id(a, CellAction::CopyCommand),
            format!("console.cell.{a}.action.copy-command")
        );
    }

    #[test]
    fn action_labels_name_what_the_button_does() {
        assert_eq!(CellAction::ToggleCollapse.label(false), "Collapse output");
        assert_eq!(CellAction::ToggleCollapse.label(true), "Expand output");
        for collapsed in [false, true] {
            assert_eq!(CellAction::CopyCommand.label(collapsed), "Copy command");
            assert_eq!(CellAction::RunAgain.label(collapsed), "Run again");
            assert_eq!(CellAction::Interrupt.label(collapsed), "Interrupt");
        }
    }

    /// Spec §3.6: in a notebook the header offers edit, cancel, compare and the run history,
    /// says which run it shows, and quotes the draft last.
    #[test]
    fn a_notebook_header_offers_its_actions_and_shows_the_draft() {
        let mut model = finished();
        model.earlier_runs = 1;
        let extras = HeaderExtras {
            draft: Some("cargo test parser".to_owned()),
            notebook: true,
            history_open: true,
            earlier: Some((1, 2)),
            current: true,
            imported: false,
            selected: false,
        };
        let content = header_content_with(&model, &extras);
        assert_eq!(
            content.actions,
            [
                CellAction::ToggleCollapse,
                CellAction::CopyCommand,
                CellAction::RunAgain,
                CellAction::Edit,
                CellAction::Compare,
                CellAction::ShowHistory,
                CellAction::Pin,
                CellAction::Bookmark,
            ]
        );
        assert_eq!(content.draft.as_deref(), Some("cargo test parser"));
        assert_eq!(content.showing.as_deref(), Some("run 1 of 2"));
        assert!(content.history_open && content.current);
        assert_eq!(
            content.label,
            "run 7, succeeded, 12 seconds, 1 earlier run, showing run 1 of 2, \
             command: \"cargo test\", draft: \"cargo test parser\""
        );
        // A queued run can be cancelled; nothing to compare yet.
        let mut queued = queued();
        queued.earlier_runs = 1;
        let actions = header_content_with(&queued, &extras).actions;
        assert!(actions.contains(&CellAction::Cancel) && !actions.contains(&CellAction::Compare));
        // Outside a notebook, none of it.
        let plain = header_content(&model);
        assert!(!plain.actions.iter().any(|action| matches!(
            action,
            CellAction::Edit | CellAction::Cancel | CellAction::Compare | CellAction::ShowHistory
        )));
        assert_eq!(plain.draft, None);
    }

    /// Spec §3.4, §3.7: an imported cell says so before its first run; a run's marks are shown
    /// and announced, and its buttons offer to take a set mark off.
    #[test]
    fn imported_cells_and_marked_runs_say_so() {
        let mut model = finished();
        model.run = None;
        let extras = HeaderExtras { notebook: true, imported: true, ..HeaderExtras::default() };
        let content = header_content_with(&model, &extras);
        assert!(content.imported);
        assert!(content.label.starts_with("not run, imported from a runbook"), "{}", content.label);
        assert!(!content.actions.contains(&CellAction::Pin), "no run to pin");

        let mut marked = finished();
        if let Some(run) = marked.run.as_mut() {
            run.marks.pinned = true;
            run.marks.bookmarked = true;
        }
        let extras = HeaderExtras { notebook: true, selected: true, ..HeaderExtras::default() };
        let content = header_content_with(&marked, &extras);
        assert!(content.pinned && content.bookmarked && content.selected);
        assert!(content.label.contains("pinned, bookmarked, selected"), "{}", content.label);
        assert_eq!(CellAction::Pin.label_in(&content), "Unpin run");
        assert_eq!(CellAction::Bookmark.label_in(&content), "Remove bookmark");
        let plain = header_content_with(&finished(), &HeaderExtras::default());
        assert_eq!(CellAction::Pin.label_in(&plain), "Pin run");
        assert_eq!(CellAction::Bookmark.label_in(&plain), "Bookmark run");
    }
}
