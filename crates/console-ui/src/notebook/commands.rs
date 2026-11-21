//! The notebook pane's commands (spec §3.4, §3.5, §8.3, F-018): actions on the running program
//! and on the notebook's last command, reachable from the command palette.
//!
//! The pane handles each only while it applies, so the palette lists it only then: the
//! running program's while a live cell takes keys, *Interrupt* while a command runs, the last
//! command's while there is one (*Run again* once it finished and the kernel takes runs; *Copy
//! the last output* once it finished with output).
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
