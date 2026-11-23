//! The notebook pane's commands (spec §3.4, §3.5, §3.6, §3.7, §8.3, F-018, F-024, F-025,
//! F-027): actions on the running program, on the notebook's last command, and on the
//! **current cell**, reachable from the command palette.
//!
//! The pane handles each only while it applies, so the palette lists it only then: the
//! running program's while a live cell takes keys, *Interrupt* while a command runs, the last
//! command's while there is one (*Run again* once it finished and the kernel takes runs; *Copy
//! the last output* once it finished with output).
//!
//! The current cell is the cell whose header last had the keyboard focus in the pane; the
//! pane's input editor, find field or live cell taking the focus ends it. *Go to the previous
//! cell* and *Go to the next cell* move the focus from cell to cell (from the input editor to
//! the last cell, and from the last cell back to the editor). The cell commands act on the
//! current cell, never on another: run it again (its draft if it has one), edit it in place,
//! cancel its queued run, clear the output it shows, show its run history, compare its runs,
//! move it, delete it. Inserting works without a current cell too: at the end of the notebook.
//!
//! *Copy the last output* copies the whole output of the last command's latest run, lines no
//! client has loaded included (spec §3.4 "Search, copy, and export always see the full
//! output"): the pane asks the daemon for it a page at a time ([`COPY_PAGE_LINES`]), up to
//! [`COPY_MAX_BYTES`] of text, and says what it copied.

use console_domain::output::{LogicalLine, OutputSource};
use gpui::actions;

actions!(
    notebook,
    [
        /// Gives the keyboard to the running program's live cell.
        FocusRunningProgram,
        /// Gives the keyboard to the input editor.
        FocusEditor,
        /// Interrupts the running command.
        InterruptRun,
        /// Sends one Escape key to the running program (spec §3.5, §8.3).
        SendEscape,
        /// The next key goes to the running program, even one the window reserves (spec §8.3).
        SendNextKey,
        /// Runs the notebook's last command again in the kernel's current state (spec §3.6).
        RunLastAgain,
        /// Copies the text of the notebook's last command.
        CopyLastCommand,
        /// Copies the whole output of the notebook's last command.
        CopyLastOutput,
        /// Collapses or expands the output of the notebook's last command.
        ToggleLastOutput,
        /// Scrolls to the start of the cell at the top of the pane, or of the cell before it
        /// when the pane shows that one from its start (spec §8.2).
        GoToCellStart,
        /// Scrolls to the end of the cell at the top of the pane, or of the next cell whose end
        /// is below the pane (spec §8.2); at the end of the notebook the pane follows output.
        GoToCellEnd,
        /// Scrolls to the start of the notebook.
        GoToNotebookStart,
        /// Scrolls to the end of the notebook and follows output (spec §8.2 "Follow mode").
        GoToNotebookEnd,
        /// Gives the keyboard to the cell above the current one; from the input editor, to the
        /// last cell (spec §8.5).
        FocusPreviousCell,
        /// Gives the keyboard to the cell below the current one; below the last cell, to the
        /// input editor.
        FocusNextCell,
        /// Runs the current command cell again in the kernel's current state: its draft if it
        /// has one, else its text (spec §3.6 "Run again", "Edit and run").
        RunCell,
        /// Edits the current cell in place: a command's text, or its draft once it has runs; a
        /// Markdown cell's source (spec §3.6, §3.7).
        EditCell,
        /// Withdraws the current cell's queued run (spec §3.6).
        CancelCellRun,
        /// Deletes the output of the run the current cell shows (spec §3.10 "Clear output").
        ClearCellOutput,
        /// Shows or hides the current cell's run history (spec §3.6).
        ShowRunHistory,
        /// Compares the run the current cell shows with the run before it, side by side and
        /// as a diff (spec §3.6 "Compare runs", F-027).
        CompareRuns,
        /// Closes the comparison of two runs.
        CloseComparison,
        /// Inserts a command cell above the current cell (spec §3.6 "Insert anywhere").
        InsertCommandAbove,
        /// Inserts a command cell below the current cell, or at the end of the notebook.
        InsertCommandBelow,
        /// Inserts a Markdown cell above the current cell (spec §3.7).
        InsertMarkdownAbove,
        /// Inserts a Markdown cell below the current cell, or at the end of the notebook.
        InsertMarkdownBelow,
        /// Moves the current cell above the cell before it (spec §3.6: moving never changes or
        /// re-executes a run).
        MoveCellUp,
        /// Moves the current cell below the cell after it.
        MoveCellDown,
        /// Deletes the current cell; asks first when it has runs (spec §3.4).
        DeleteCell,
        /// Runs every command cell, in order, after the window listed them and the user
        /// confirmed; stops at the first failure (spec §3.6, F-026).
        RunAll,
        /// Runs the current cell and every command cell after it, after confirming.
        RunFromHere,
        /// Runs the selected command cells, in document order, after confirming.
        RunSelection,
        /// Adds the current cell to the selection, or takes it out (spec §3.6).
        SelectCell,
        /// Pins the run the current cell shows, or unpins it (spec §3.4, §10.3).
        PinRun,
        /// Bookmarks the run the current cell shows, or removes the bookmark (spec §3.4).
        BookmarkRun,
    ]
);

/// How many lines *Copy the last output* asks for at a time *(tunable)*.
pub const COPY_PAGE_LINES: u32 = 4096;

/// The most text *Copy the last output* copies *(tunable)*; longer output is cut there and the
/// notice says so.
pub const COPY_MAX_BYTES: usize = 16 * 1024 * 1024;

/// A copy of an output stream in progress: the text so far and the next line to ask for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputCopy {
    /// The stream.
    pub source: OutputSource,
    /// The next line to append.
    pub next: u64,
    /// The stream's end when the copy began.
    pub end: u64,
    /// The text so far.
    pub text: String,
    /// Lines copied.
    pub lines: u64,
    /// The last line appended continues on the next one (no line break yet).
    pub continues: bool,
    /// The text reached [`COPY_MAX_BYTES`].
    pub cut: bool,
}

impl OutputCopy {
    /// A copy of lines `first..end` of `source`.
    #[must_use]
    pub fn new(source: OutputSource, first: u64, end: u64) -> Self {
        Self {
            source,
            next: first,
            end,
            text: String::new(),
            lines: 0,
            continues: false,
            cut: false,
        }
    }

    /// Whether it has all it asked for, or as much as it copies.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.cut || self.next >= self.end
    }

    /// How many lines to ask for next.
    #[must_use]
    pub fn page(&self) -> u32 {
        u32::try_from(self.end.saturating_sub(self.next)).unwrap_or(u32::MAX).min(COPY_PAGE_LINES)
    }

    /// Appends `lines`, which start at line `first` of the stream: only when they continue the
    /// copy. Marker lines are not text (spec §5.3); a segment that continues gets no line break.
    /// Returns whether they were taken.
    pub fn append(&mut self, first: u64, lines: &[LogicalLine]) -> bool {
        if first != self.next || lines.is_empty() || self.is_done() {
            return false;
        }
        for line in lines {
            self.next += 1;
            if line.is_marker() {
                continue;
            }
            let text = line.text.text();
            if self.text.len() + text.len() + 1 > COPY_MAX_BYTES {
                self.cut = true;
                break;
            }
            if !self.text.is_empty() && !self.continues {
                self.text.push('\n');
            }
            self.text.push_str(text);
            self.continues = line.continues;
            self.lines += 1;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::RunId;
    use console_domain::output::StyledText;

    use super::*;

    fn line(text: &str, continues: bool) -> LogicalLine {
        LogicalLine::segment(StyledText::plain(text).unwrap(), text.len() as u32, continues)
    }

    #[test]
    fn a_copy_joins_lines_and_segments_and_skips_markers() {
        let source = OutputSource::Run(RunId::new());
        let mut copy = OutputCopy::new(source, 2, 6);
        assert_eq!(copy.page(), 4);
        assert!(!copy.append(0, &[line("before", false)]), "not where the copy stands");
        assert!(copy.append(2, &[line("one ", true), line("piece", false)]));
        assert_eq!(copy.next, 4);
        assert!(!copy.is_done());
        assert!(copy.append(4, &[LogicalLine::cleared(), line("two", false)]));
        assert!(copy.is_done());
        assert_eq!(copy.text, "one piece\ntwo");
        assert_eq!(copy.lines, 3);
        assert!(!copy.append(6, &[line("after", false)]), "nothing after its end");
    }

    #[test]
    fn a_page_is_bounded() {
        let copy = OutputCopy::new(OutputSource::Run(RunId::new()), 0, 1 << 40);
        assert_eq!(copy.page(), COPY_PAGE_LINES);
    }
}
