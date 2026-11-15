//! A copy of a session's block document for assertions (spec §5.2, §5.4): every block with
//! its envelope, its command record with the trust of each field, and its rows.
//!
//! The copy is taken on the session's worker thread in one engine call, so it is one
//! consistent state. Rows are read at the PTY width, which is the width the engine holds an
//! open block at.

use std::fmt::Write as _;

use console_blocks::{AltScreen, SegPhase, SegState};
use console_domain::{BlockId, BlockKind, BlockLifecycle, ExitInfo, Trust};
use console_mux::session::EngineAccess;

/// A value with the trust of the marker that carried it (spec §5.4 rule 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Labelled<T> {
    /// The value.
    pub value: T,
    /// Its label.
    pub trust: Trust,
}

/// One row of a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowView {
    /// The row's text, trailing blanks trimmed.
    pub text: String,
    /// The logical line continues on the next row (spec §5.5 item 6).
    pub wrapped: bool,
}

/// One block of the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockView {
    /// The block.
    pub id: BlockId,
    /// Its kind.
    pub kind: BlockKind,
    /// Its parent.
    pub parent: Option<BlockId>,
    /// The label of its boundaries.
    pub trust: Trust,
    /// Whether it is still open.
    pub lifecycle: BlockLifecycle,
    /// The command line, for a command block that was told one.
    pub text: Option<Labelled<String>>,
    /// The command line is not the whole line.
    pub text_lossy: bool,
    /// The working directory the command started in.
    pub cwd: Option<Labelled<String>>,
    /// How the command ended.
    pub exit: Option<Labelled<ExitInfo>>,
    /// Bytes routed to the block.
    pub output_bytes: u64,
    /// The block ended with the cursor away from column 0 (spec §5.5 item 3).
    pub ends_without_newline: bool,
    /// The rows, when the copy was taken with rows.
    pub rows: Vec<RowView>,
}

impl BlockView {
    /// The texts of the rows.
    pub fn texts(&self) -> Vec<&str> {
        self.rows.iter().map(|row| row.text.as_str()).collect()
    }

    /// The logical lines: rows joined where the soft-wrap flag says so.
    pub fn logical_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut open: Option<String> = None;
        for row in &self.rows {
            let mut line = open.take().unwrap_or_default();
            line.push_str(&row.text);
            if row.wrapped {
                open = Some(line);
            } else {
                lines.push(line);
            }
        }
        lines.extend(open);
        lines
    }

    /// Whether the block can no longer change.
    pub fn is_closed(&self) -> bool {
        self.lifecycle.is_closed()
    }

    /// Whether some row has exactly this text.
    pub fn has_row(&self, text: &str) -> bool {
        self.rows.iter().any(|row| row.text == text)
    }
}

/// The document and what goes with it, at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocView {
    /// The blocks in document order.
    pub blocks: Vec<BlockView>,
    /// The segmentation state (spec §5.4).
    pub seg: SegState,
    /// The alt-screen context while it is active (spec §5.7).
    pub alt: Option<AltScreen>,
    /// The rows of the alt screen while it is active.
    pub alt_rows: Option<Vec<String>>,
    /// PTY size as `(cols, rows)`.
    pub size: (u16, u16),
    /// The engine's revision.
    pub revision: u64,
    /// The block the cursor is in.
    pub cursor_block: Option<BlockId>,
    /// The working directory the innermost shell reported.
    pub cwd: Option<Labelled<String>>,
    /// Whether the rows were copied.
    pub with_rows: bool,
}

/// Most rows of one block a copy holds; no case of the suite comes near it.
const MAX_ROWS: u32 = 20_000;

/// Copies the document. Runs on the session's worker thread.
pub fn snapshot(engine: &mut dyn EngineAccess, with_rows: bool) -> DocView {
    let size = engine.size();
    let entries: Vec<_> = engine.document().blocks().cloned().collect();
    let mut blocks = Vec::with_capacity(entries.len());
    for entry in entries {
        let rows = if with_rows {
            engine
                .rows(entry.envelope.id, size.0, 0, MAX_ROWS)
                .unwrap_or_default()
                .into_iter()
                .map(|row| RowView { text: row.text, wrapped: row.wrapped })
                .collect()
        } else {
            Vec::new()
        };
        let record = entry.command.as_ref();
        blocks.push(BlockView {
            id: entry.envelope.id,
            kind: entry.envelope.kind,
            parent: entry.envelope.parent,
            trust: entry.envelope.trust,
            lifecycle: entry.envelope.lifecycle,
            text: record
                .and_then(|record| record.command.as_ref())
                .map(|text| Labelled { value: text.value.clone(), trust: text.trust }),
            text_lossy: record.is_some_and(|record| record.command_lossy),
            cwd: record
                .and_then(|record| record.cwd.as_ref())
                .map(|cwd| Labelled { value: cwd.value.clone(), trust: cwd.trust }),
            exit: record
                .and_then(|record| record.exit)
                .map(|exit| Labelled { value: exit.value, trust: exit.trust }),
            output_bytes: entry.output_bytes,
            ends_without_newline: entry.ends_without_newline,
            rows,
        });
    }
    DocView {
        blocks,
        seg: engine.segmentation(),
        alt: engine.document().alt_screen(),
        alt_rows: engine.alt_screen_rows().map(|rows| rows.into_iter().map(|r| r.text).collect()),
        size,
        revision: engine.revision(),
        cursor_block: engine.cursor().map(|(block, ..)| block),
        cwd: engine.cwd().map(|cwd| Labelled { value: cwd.value.to_owned(), trust: cwd.trust }),
        with_rows,
    }
}

impl DocView {
    /// The block with this id.
    pub fn get(&self, id: BlockId) -> Option<&BlockView> {
        self.blocks.iter().find(|block| block.id == id)
    }

    /// The position of a block in document order.
    pub fn position(&self, id: BlockId) -> Option<usize> {
        self.blocks.iter().position(|block| block.id == id)
    }

    /// The blocks without a parent, in order.
    pub fn top_level(&self) -> impl Iterator<Item = &BlockView> {
        self.blocks.iter().filter(|block| block.parent.is_none())
    }

    /// Number of prompt blocks without a parent: the prompts of the session's own shell.
    pub fn prompts(&self) -> usize {
        self.top_level().filter(|block| block.kind == BlockKind::Prompt).count()
    }

    /// The command blocks without a parent, in order.
    pub fn commands(&self) -> Vec<&BlockView> {
        self.top_level().filter(|block| block.kind == BlockKind::Command).collect()
    }

    /// The children of a block, in order.
    pub fn children(&self, parent: BlockId) -> Vec<&BlockView> {
        self.blocks.iter().filter(|block| block.parent == Some(parent)).collect()
    }

    /// Every block below `ancestor`, at any depth, in document order.
    pub fn descendants(&self, ancestor: BlockId) -> Vec<&BlockView> {
        self.blocks.iter().filter(|block| self.is_below(block, ancestor)).collect()
    }

    fn is_below(&self, block: &BlockView, ancestor: BlockId) -> bool {
        let mut parent = block.parent;
        // A document is a forest; the bound only guards against a broken one.
        for _ in 0..=self.blocks.len() {
            match parent {
                Some(id) if id == ancestor => return true,
                Some(id) => parent = self.get(id).and_then(|block| block.parent),
                None => return false,
            }
        }
        false
    }

    /// The output region of a command: its `TerminalOutput` child.
    pub fn output_of(&self, command: BlockId) -> Option<&BlockView> {
        self.children(command).into_iter().find(|block| block.kind == BlockKind::TerminalOutput)
    }

    /// The last prompt block without a parent.
    pub fn last_prompt(&self) -> Option<&BlockView> {
        self.top_level().filter(|block| block.kind == BlockKind::Prompt).last()
    }

    /// Every `(block, row text)` whose text satisfies `wanted`.
    pub fn rows_where(&self, wanted: impl Fn(&str) -> bool) -> Vec<(&BlockView, &str)> {
        let mut found = Vec::new();
        for block in &self.blocks {
            for row in &block.rows {
                if wanted(&row.text) {
                    found.push((block, row.text.as_str()));
                }
            }
        }
        found
    }

    /// Whether the shell waits for input, as far as the markers say (spec §5.4 states): a
    /// shell that reports its input start is in `Input`; a prompt-level shell (ADR-021 §2) has
    /// its command block open from the input start on. Used to know when to type, never as an
    /// assertion.
    pub fn at_prompt(&self) -> bool {
        !self.seg.alt_screen && matches!(self.seg.phase, SegPhase::Input | SegPhase::Executing)
    }

    /// The document as text, for the evidence of a failed row: one line per block and at most
    /// `max_rows` rows of each.
    pub fn dump(&self, max_rows: usize) -> String {
        let mut text = String::new();
        let _ = write!(
            text,
            "segmentation: {:?} depth {} alt_screen {}; size {}x{}; revision {}",
            self.seg.phase,
            self.seg.depth,
            self.seg.alt_screen,
            self.size.0,
            self.size.1,
            self.revision
        );
        match self.cursor_block.and_then(|block| self.position(block)) {
            Some(position) => {
                let _ = writeln!(text, "; cursor #{position}");
            }
            None => text.push('\n'),
        }
        for (index, block) in self.blocks.iter().enumerate() {
            let parent = block
                .parent
                .and_then(|parent| self.position(parent))
                .map_or_else(String::new, |position| format!(" parent=#{position}"));
            let _ = write!(
                text,
                "#{index} {:?} {:?} {:?}{parent} bytes={}",
                block.kind, block.lifecycle, block.trust, block.output_bytes
            );
            if block.ends_without_newline {
                text.push_str(" ends_without_newline");
            }
            if let Some(command) = &block.text {
                let _ = write!(text, " text={:?}/{:?}", command.value, command.trust);
            }
            if let Some(exit) = &block.exit {
                let _ = write!(text, " exit={:?}/{:?}", exit.value, exit.trust);
            }
            text.push('\n');
            if self.with_rows {
                let skipped = block.rows.len().saturating_sub(max_rows);
                for row in block.rows.iter().skip(skipped) {
                    let wrap = if row.wrapped { "+" } else { " " };
                    let _ = writeln!(text, "     |{wrap}{}", row.text);
                }
                if skipped > 0 {
                    let _ = writeln!(text, "     ({skipped} earlier rows not shown)");
                }
            }
        }
        if let Some(rows) = &self.alt_rows {
            let _ = writeln!(text, "alt screen ({} rows):", rows.len());
            for row in rows.iter().filter(|row| !row.trim().is_empty()).take(max_rows) {
                let _ = writeln!(text, "     |{row}");
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(kind: BlockKind, parent: Option<BlockId>) -> BlockView {
        BlockView {
            id: BlockId::new(),
            kind,
            parent,
            trust: Trust::Unverified,
            lifecycle: BlockLifecycle::Finished,
            text: None,
            text_lossy: false,
            cwd: None,
            exit: None,
            output_bytes: 0,
            ends_without_newline: false,
            rows: Vec::new(),
        }
    }

    fn row(text: &str, wrapped: bool) -> RowView {
        RowView { text: text.to_owned(), wrapped }
    }

    #[test]
    fn logical_lines_join_soft_wrapped_rows() {
        let mut output = block(BlockKind::TerminalOutput, None);
        output.rows = vec![row("ab", true), row("cd", true), row("e", false), row("f", false)];
        assert_eq!(output.logical_lines(), ["abcde", "f"]);
        // A wrapped last row is a line that is still open: it is kept.
        output.rows = vec![row("x", false), row("yz", true)];
        assert_eq!(output.logical_lines(), ["x", "yz"]);
    }

    #[test]
    fn descendants_follow_the_parent_chain() {
        let command = block(BlockKind::Command, None);
        let output = block(BlockKind::TerminalOutput, Some(command.id));
        let inner = block(BlockKind::Command, Some(command.id));
        let inner_output = block(BlockKind::TerminalOutput, Some(inner.id));
        let prompt = block(BlockKind::Prompt, None);
        let ids = (command.id, inner.id, inner_output.id, output.id);
        let doc = DocView {
            blocks: vec![command, output, inner, inner_output, prompt],
            seg: SegState { phase: SegPhase::Input, alt_screen: false, depth: 1 },
            alt: None,
            alt_rows: None,
            size: (80, 24),
            revision: 1,
            cursor_block: None,
            cwd: None,
            with_rows: true,
        };
        let below: Vec<BlockId> = doc.descendants(ids.0).into_iter().map(|b| b.id).collect();
        assert_eq!(below, [ids.3, ids.1, ids.2]);
        assert_eq!(doc.output_of(ids.0).map(|block| block.id), Some(ids.3));
        assert_eq!((doc.prompts(), doc.commands().len()), (1, 1));
        assert!(doc.at_prompt());
    }
}
