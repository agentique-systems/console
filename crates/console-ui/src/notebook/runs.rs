//! A command cell's run history and the comparison of two of its runs (spec §3.6 "Run again",
//! "Compare runs", F-024, F-027), without GPUI.
//!
//! * **The run history** lists a cell's runs, the latest first ([`history_rows`]): execution
//!   number, status in words and icon, duration, start time, and the exact text each ran. A row
//!   shows that run's output in the cell ([`super::NotebookModel::show_run`]).
//! * **A comparison** fetches the whole output of both runs a page at a time ([`RunText`]), up
//!   to the bounds of the diff ([`DiffLimits`], spec §10.3), and compares them line by line off
//!   the window's thread ([`compare`]): side by side, aligned, and as a diff.

use std::sync::Arc;

use console_document_view::{Diff, DiffLimits, DiffOp, SideBySideRow, diff_lines, side_by_side};
use console_domain::ids::RunId;
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::run::Run;

use super::text::local_time;
use crate::cell::{format_duration, spoken_duration, status_presentation};
use crate::daemon::display_line;

/// The most runs the history lists, the latest first *(tunable)*.
pub const HISTORY_ROWS: usize = 50;

/// Columns of a run's text a history row shows.
const HISTORY_TEXT_COLS: usize = 80;

/// How many lines a comparison asks for at a time *(tunable)*.
pub const COMPARE_PAGE_LINES: u32 = 4096;

/// One row of a cell's run history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    /// The run.
    pub run: RunId,
    /// What the row shows.
    pub face: String,
    /// Its accessible label: what Console asserts first, the run's text last and quoted.
    pub label: String,
    /// The cell shows this run.
    pub shown: bool,
    /// It is the cell's latest run.
    pub latest: bool,
}

/// The rows of the run history of a cell whose runs are `runs`, oldest first, while it shows
/// run `shown`: at most [`HISTORY_ROWS`], the latest first, and how many older runs are not
/// listed.
#[must_use]
pub fn history_rows(runs: &[&Run], shown: Option<RunId>) -> (Vec<HistoryRow>, usize) {
    let latest = runs.last().map(|run| run.id);
    let rows = runs
        .iter()
        .rev()
        .take(HISTORY_ROWS)
        .map(|run| history_row(run, Some(run.id) == latest, Some(run.id) == shown))
        .collect();
    (rows, runs.len().saturating_sub(HISTORY_ROWS))
}

/// One row of the run history: `[3] ✗ failed · exit 101 · 2.1 s · 21:04:12 · cargo test`.
#[must_use]
pub fn history_row(run: &Run, latest: bool, shown: bool) -> HistoryRow {
    let status = status_presentation(run.status);
    let number = run.execution_number.map(|n| format!("[{n}]"));
    let duration = match (run.started_at, run.ended_at) {
        (Some(start), Some(end)) => end.0.checked_sub(start.0),
        _ => None,
    };
    let started = run.started_at.map(local_time);
    let text = display_line(&run.submitted_text, HISTORY_TEXT_COLS);

    let mut face = Vec::new();
    face.extend(number);
    face.push(format!("{} {}", status.icon.glyph(), status.text));
    face.extend(duration.map(format_duration));
    face.extend(started.clone());
    if latest {
        face.push("latest".to_owned());
    }
    if shown {
        face.push("shown".to_owned());
    }
    face.push(text.clone());

    let mut label = Vec::new();
    label.extend(run.execution_number.map(|n| format!("run {n}")));
    label.push(status.spoken.clone());
    label.extend(duration.map(|ms| spoken_duration(ms, false)));
    label.extend(started.map(|at| format!("started {at}")));
    if latest {
        label.push("latest".to_owned());
    }
    if shown {
        label.push("shown".to_owned());
    }
    label.push(format!("command: \"{text}\""));
    HistoryRow { run: run.id, face: face.join(" · "), label: label.join(", "), shown, latest }
}

/// The two runs a comparison of a cell's run `shown` takes: the run before it and it, or, for
/// its first run, it and the run after it. Both must have started and finished: a comparison
/// compares whole outputs.
#[must_use]
pub fn compare_pair(runs: &[&Run], shown: RunId) -> Option<(RunId, RunId)> {
    let at = runs.iter().position(|run| run.id == shown)?;
    let (old, new) = match at {
        0 => (runs.first()?, runs.get(1)?),
        at => (runs.get(at - 1)?, runs.get(at)?),
    };
    let ready = |run: &Run| run.is_finished() && !run.never_started();
    (ready(old) && ready(new)).then_some((old.id, new.id))
}

/// What a comparison calls a run: `[3] cargo test · ✗ failed · exit 101`.
#[must_use]
pub fn run_title(run: &Run) -> String {
    let status = status_presentation(run.status);
    let number = run.execution_number.map_or_else(String::new, |n| format!("[{n}] "));
    let text = display_line(&run.submitted_text, HISTORY_TEXT_COLS);
    format!("{number}{text} · {} {}", status.icon.glyph(), status.text)
}

/// The output of one run as text, fetched a page at a time up to the limits of a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunText {
    /// The run.
    pub run: RunId,
    /// The next line to ask for.
    pub next: u64,
    /// The output's end when the fetching began.
    pub end: u64,
    /// The logical lines so far, without styles; markers are not text (spec §5.3).
    pub lines: Vec<String>,
    /// Their bytes, line breaks counted.
    pub bytes: usize,
    /// The limits were reached: the rest of the output is not fetched.
    pub cut: bool,
    /// A fetch failed: the comparison cannot be made.
    pub failed: bool,
    /// The last segment taken continues on the next one.
    continues: bool,
}

impl RunText {
    /// The text of lines `first..end` of `run`'s output, still to be fetched.
    #[must_use]
    pub fn new(run: RunId, first: u64, end: u64) -> Self {
        Self {
            run,
            next: first,
            end,
            lines: Vec::new(),
            bytes: 0,
            cut: false,
            failed: false,
            continues: false,
        }
    }

    /// The stream it fetches.
    #[must_use]
    pub fn source(&self) -> OutputSource {
        OutputSource::Run(self.run)
    }

    /// Whether nothing more is to be fetched.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.failed || self.cut || self.next >= self.end
    }

    /// How many lines to ask for next.
    #[must_use]
    pub fn page(&self) -> u32 {
        u32::try_from(self.end.saturating_sub(self.next))
            .unwrap_or(u32::MAX)
            .min(COMPARE_PAGE_LINES)
    }

    /// Takes `lines`, which start at line `first` of the stream, when they continue the text:
    /// segments that continue are joined, markers skipped, and the text stops at `limits`.
    /// No lines where more were means the rest was removed meanwhile: the text ends there.
    /// Returns whether they were taken.
    pub fn append(&mut self, first: u64, lines: &[LogicalLine], limits: DiffLimits) -> bool {
        if first != self.next || self.is_done() {
            return false;
        }
        if lines.is_empty() {
            self.end = self.next;
            return true;
        }
        for line in lines {
            self.next += 1;
            if line.is_marker() {
                continue;
            }
            let text = line.text.text();
            match self.lines.last_mut() {
                Some(last) if self.continues => last.push_str(text),
                _ => {
                    if self.lines.len() >= limits.max_lines {
                        self.cut = true;
                        break;
                    }
                    self.lines.push(text.to_owned());
                    self.bytes = self.bytes.saturating_add(1);
                }
            }
            self.bytes = self.bytes.saturating_add(text.len());
            self.continues = line.continues;
            if self.bytes > limits.max_bytes {
                self.cut = true;
                break;
            }
        }
        true
    }
}

/// Two outputs compared ([`compare`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compared {
    /// The first run's lines.
    pub old: Vec<String>,
    /// The second run's lines.
    pub new: Vec<String>,
    /// Their diff.
    pub diff: Diff,
    /// The rows of the side-by-side view.
    pub rows: Vec<SideBySideRow>,
}

/// Compares two outputs within `limits`. Slow on large outputs (bounded by the limits): run it
/// off the window's thread.
#[must_use]
pub fn compare(old: Vec<String>, new: Vec<String>, limits: DiffLimits) -> Compared {
    let diff = diff_lines(&old, &new, limits);
    let rows = side_by_side(&diff);
    Compared { old, new, diff, rows }
}

/// One row of the diff view: its mark (`' '`, `-`, `+`) and its line.
#[must_use]
pub fn unified_rows(compared: &Compared) -> Vec<(char, usize)> {
    let diff = &compared.diff;
    if diff.too_different {
        let (old, new) = diff.compared;
        return (0..old).map(|i| ('-', i)).chain((0..new).map(|i| ('+', i))).collect();
    }
    diff.ops
        .iter()
        .map(|op| match *op {
            DiffOp::Same { old, .. } => (' ', old),
            DiffOp::Removed { old } => ('-', old),
            DiffOp::Added { new } => ('+', new),
        })
        .collect()
}

/// What the comparison says about itself (spec §10.3: what is not compared is said).
#[must_use]
pub fn summary(compared: &Compared, cut: bool, limits: DiffLimits) -> String {
    let diff = &compared.diff;
    let mut text = if diff.is_same() {
        format!("The outputs are the same ({}).", crate::cell::format_lines(diff.compared.0 as u64))
    } else if diff.too_different {
        format!(
            "The outputs differ in more than {} lines: shown line beside line, not aligned.",
            limits.max_edits
        )
    } else {
        format!(
            "{} only in the first run, {} only in the second.",
            crate::cell::format_lines(diff.removed as u64),
            crate::cell::format_lines(diff.added as u64)
        )
    };
    if cut || diff.cut {
        text.push_str(&format!(
            " Only the first {} lines ({} MiB) of each output are compared.",
            crate::cell::format_number(limits.max_lines as u64),
            limits.max_bytes >> 20
        ));
    }
    text
}

/// A comparison in progress or done, as a pane holds it.
pub struct Comparison {
    /// The cell whose runs are compared.
    pub cell: console_domain::ids::CellId,
    /// The first run's text.
    pub old: RunText,
    /// The second run's text.
    pub new: RunText,
    /// What the first run is called.
    pub old_title: String,
    /// What the second run is called.
    pub new_title: String,
    /// The result, once both texts are here and compared.
    pub result: Option<Arc<Compared>>,
    /// The diff view rather than the side-by-side one.
    pub unified: bool,
    /// The first row shown.
    pub top: usize,
}

impl Comparison {
    /// Whether one of the texts could not be fetched.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.old.failed || self.new.failed
    }

    /// The rows of the view shown.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.result.as_ref().map_or(0, |result| {
            if self.unified { unified_rows(result).len() } else { result.rows.len() }
        })
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::{CellId, KernelSessionId};
    use console_domain::output::{OutputSize, StyledText};
    use console_domain::run::{RunOrigin, RunStatus};
    use console_domain::time::Timestamp;

    use super::*;

    fn run(number: u64, text: &str, status: RunStatus) -> Run {
        Run {
            id: RunId::new(),
            cell: CellId::new(),
            kernel_session: KernelSessionId::new(),
            execution_number: Some(number),
            submitted_text: text.to_owned(),
            origin: RunOrigin::User,
            verified: true,
            status,
            started_at: Some(Timestamp(1_000)),
            ended_at: Some(Timestamp(3_100)),
            cwd_before: None,
            cwd_after: None,
            output: OutputSize::default(),
            interactive: false,
            type_ahead_discarded: 0,
            marks: Default::default(),
        }
    }

    fn segment(text: &str, continues: bool) -> LogicalLine {
        LogicalLine::segment(StyledText::plain(text).unwrap(), text.len() as u32, continues)
    }

    /// Spec §3.6 (Scenario B): the history lists every run, latest first, with its number,
    /// status, duration, time and the exact text it ran.
    #[test]
    fn the_history_lists_the_runs_latest_first() {
        let first = run(3, "cargo test", RunStatus::Failed(101));
        let second = run(5, "cargo test parser", RunStatus::Succeeded);
        let (rows, unlisted) = history_rows(&[&first, &second], Some(first.id));
        assert_eq!(unlisted, 0);
        let at = local_time(Timestamp(1_000));
        assert_eq!(
            rows[0].face,
            format!("[5] · ✓ succeeded · 2.1 s · {at} · latest · cargo test parser")
        );
        assert_eq!(
            rows[1].face,
            format!("[3] · ✗ failed · exit 101 · 2.1 s · {at} · shown · cargo test")
        );
        assert_eq!(
            rows[1].label,
            format!(
                "run 3, failed, exit code 101, 2.1 seconds, started {at}, shown, command: \"cargo test\""
            )
        );
        assert!(rows[0].latest && !rows[0].shown && rows[1].shown && !rows[1].latest);
    }

    #[test]
    fn a_long_history_is_bounded() {
        let runs: Vec<Run> = (1..=120).map(|n| run(n, "make", RunStatus::Succeeded)).collect();
        let refs: Vec<&Run> = runs.iter().collect();
        let (rows, unlisted) = history_rows(&refs, None);
        assert_eq!(rows.len(), HISTORY_ROWS);
        assert_eq!(unlisted, 120 - HISTORY_ROWS);
        assert!(rows[0].face.starts_with("[120]"));
    }

    #[test]
    fn a_comparison_takes_the_run_before_the_shown_one() {
        let a = run(1, "cargo test", RunStatus::Failed(101));
        let b = run(2, "cargo test parser", RunStatus::Succeeded);
        let mut c = run(3, "cargo test", RunStatus::Running);
        c.ended_at = None;
        let runs = [&a, &b, &c];
        assert_eq!(compare_pair(&runs, b.id), Some((a.id, b.id)));
        assert_eq!(compare_pair(&runs, a.id), Some((a.id, b.id)));
        assert_eq!(compare_pair(&runs, c.id), None, "a running run has no whole output");
        assert_eq!(compare_pair(&runs[..1], a.id), None);
        assert_eq!(run_title(&a), "[1] cargo test · ✗ failed · exit 101");
    }

    #[test]
    fn a_run_text_joins_segments_skips_markers_and_stops_at_the_limits() {
        let limits = DiffLimits::default();
        let mut text = RunText::new(RunId::new(), 2, 7);
        assert_eq!(text.page(), 5);
        assert!(!text.append(0, &[segment("before", false)], limits), "not where it stands");
        let lines = [
            segment("one ", true),
            segment("piece", false),
            LogicalLine::cleared(),
            segment("two", false),
        ];
        assert!(text.append(2, &lines, limits));
        assert_eq!(text.lines, ["one piece", "two"]);
        assert!(!text.is_done());
        assert!(text.append(6, &[segment("three", false)], limits));
        assert!(text.is_done());
        assert_eq!(text.lines, ["one piece", "two", "three"]);

        // Fewer lines than there were: the rest was removed meanwhile, the text ends.
        let mut text = RunText::new(RunId::new(), 0, 10);
        assert!(text.append(0, &[], limits));
        assert!(text.is_done() && !text.cut);

        // At the limits it stops and says so.
        let small = DiffLimits { max_lines: 2, ..DiffLimits::default() };
        let mut text = RunText::new(RunId::new(), 0, 10);
        let many: Vec<LogicalLine> = (0..10).map(|i| segment(&format!("l{i}"), false)).collect();
        assert!(text.append(0, &many, small));
        assert!(text.cut && text.is_done());
        assert_eq!(text.lines.len(), 2);
    }

    /// Scenario B: the failing run and the passing one, compared.
    #[test]
    fn two_test_runs_compared() {
        let old: Vec<String> =
            ["running 3 tests", "test tests::adds ... FAILED", "test tests::parser ... ok"]
                .map(str::to_owned)
                .to_vec();
        let new: Vec<String> =
            ["running 1 test", "test tests::parser ... ok"].map(str::to_owned).to_vec();
        let limits = DiffLimits::default();
        let compared = compare(old, new, limits);
        assert_eq!((compared.diff.removed, compared.diff.added), (2, 1));
        assert_eq!(
            summary(&compared, false, limits),
            "2 lines only in the first run, 1 line only in the second."
        );
        let marks: String = unified_rows(&compared).iter().map(|(mark, _)| *mark).collect();
        assert_eq!(marks.chars().filter(|m| *m == ' ').count(), 1);
        assert_eq!(marks.chars().filter(|m| *m == '-').count(), 2);
        assert!(summary(&compared, true, limits).ends_with("of each output are compared."));
        let same = compare(vec!["a".into()], vec!["a".into()], limits);
        assert_eq!(summary(&same, false, limits), "The outputs are the same (1 line).");
    }
}
