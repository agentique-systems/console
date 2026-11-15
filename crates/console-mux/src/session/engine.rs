//! What code outside the session worker may do with a session's engine (spec §5.3, §5.6).

use console_blocks::engine::EngineMemory;
use console_blocks::{
    BlockEntry, BlockHistory, Document, DocumentError, Labeled, RowStore, SegState, SessionEngine,
};
use console_domain::BlockId;
use console_terminal::{CursorState, DefaultScreen, Modes, Row, VtScreen};

/// The engine of a session: the default VT backend with the compact per-block history
/// (ADR-011, spec §5.6).
pub(crate) type Engine = SessionEngine<DefaultScreen, BlockHistory>;

/// Access to a session's engine from the session's worker thread: everything a reader needs,
/// and eviction (spec §5.3, §5.6).
///
/// The methods are those of [`SessionEngine`] with the same meaning. What is **not** here is
/// what only the worker may call, because each has a duty attached that the worker carries
/// (ADR-022 "Duties of the session worker"): `feed`, `resize`, `tick`, and `session_ended`.
pub trait EngineAccess {
    /// The session's block document.
    fn document(&self) -> &Document;
    /// The revision of the last engine event.
    fn revision(&self) -> u64;
    /// Rows `[first, first + max)` of a block, laid out `cols` wide where the block is history.
    fn rows(&mut self, block: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>>;
    /// Number of rows [`rows`](Self::rows) can return for `block` at `cols`.
    fn row_count(&mut self, block: BlockId, cols: u16) -> Option<u64>;
    /// The cursor of the region that owns the screen.
    fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)>;
    /// The row of the cursor's block, at the PTY width, at which the live screen begins
    /// (spec §5.7, §7.4; ADR-022's region origin). `None` exactly when
    /// [`cursor`](Self::cursor) is.
    fn screen_first_row(&mut self) -> Option<u64>;
    /// The rows of the alt screen while it is active (spec §5.7).
    fn alt_screen_rows(&self) -> Option<Vec<Row>>;
    /// The cursor of the alt screen while it is active.
    fn alt_screen_cursor(&self) -> Option<CursorState>;
    /// The terminal modes input encoding needs (spec §5.7).
    fn modes(&self) -> Modes;
    /// The session title (spec §8.1).
    fn title(&self) -> Option<&str>;
    /// The innermost shell's working directory as it reported it, with its trust label.
    fn cwd(&self) -> Option<Labeled<&str>>;
    /// The segmentation state (spec §5.4).
    fn segmentation(&self) -> SegState;
    /// Current PTY size as `(cols, rows)`.
    fn size(&self) -> (u16, u16);
    /// Memory held, for the session budget (spec §5.6).
    fn memory(&self) -> EngineMemory;
    /// Logical lines of a block's history (spec §5.6: "a block's height before its content is
    /// fetched is estimated from line counts"). `None` when the block has no history: it is
    /// not in the document, or nothing of it has left the screen yet.
    fn line_count(&self, block: BlockId) -> Option<u64>;
    /// Removes a closed block, its descendants, and their histories (spec §5.6 budgets).
    fn evict(&mut self, block: BlockId) -> Result<Vec<BlockEntry>, DocumentError>;
}

impl<V: VtScreen, S: RowStore + Default> EngineAccess for SessionEngine<V, S> {
    fn document(&self) -> &Document {
        SessionEngine::document(self)
    }

    fn revision(&self) -> u64 {
        SessionEngine::revision(self)
    }

    fn rows(&mut self, block: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        SessionEngine::rows(self, block, cols, first, max)
    }

    fn row_count(&mut self, block: BlockId, cols: u16) -> Option<u64> {
        SessionEngine::row_count(self, block, cols)
    }

    fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)> {
        SessionEngine::cursor(self)
    }

    fn screen_first_row(&mut self) -> Option<u64> {
        SessionEngine::screen_first_row(self)
    }

    fn alt_screen_rows(&self) -> Option<Vec<Row>> {
        SessionEngine::alt_screen_rows(self)
    }

    fn alt_screen_cursor(&self) -> Option<CursorState> {
        SessionEngine::alt_screen_cursor(self)
    }

    fn modes(&self) -> Modes {
        SessionEngine::modes(self)
    }

    fn title(&self) -> Option<&str> {
        SessionEngine::title(self)
    }

    fn cwd(&self) -> Option<Labeled<&str>> {
        SessionEngine::cwd(self)
    }

    fn segmentation(&self) -> SegState {
        SessionEngine::segmentation(self)
    }

    fn size(&self) -> (u16, u16) {
        SessionEngine::size(self)
    }

    fn memory(&self) -> EngineMemory {
        SessionEngine::memory(self)
    }

    fn line_count(&self, block: BlockId) -> Option<u64> {
        SessionEngine::store(self, block).map(RowStore::line_count)
    }

    fn evict(&mut self, block: BlockId) -> Result<Vec<BlockEntry>, DocumentError> {
        SessionEngine::evict(self, block)
    }
}

#[cfg(test)]
mod tests {
    use console_blocks::EngineConfig;
    use console_blocks::engine::RejectAll;
    use console_domain::{DocumentId, TerminalSessionId, Timestamp};

    use super::*;

    /// `line_count` is the history's line count of the block, as the engine's own accessor
    /// gives it, and `None` for a block that has none (spec §5.6).
    #[test]
    fn line_count_reports_the_history_of_a_block() {
        let config = EngineConfig { cols: 20, rows: 5, ..EngineConfig::default() };
        let mut engine = Engine::new(
            TerminalSessionId::new(),
            DocumentId::new(),
            config,
            Box::new(RejectAll),
            BlockId::new,
        )
        .expect("an engine");
        let (mut events, mut replies) = (Vec::new(), Vec::new());
        let output: String = (0..40).map(|n| format!("line {n}\r\n")).collect();
        let mut fed = 0;
        while fed < output.len() {
            fed += engine.feed(&output.as_bytes()[fed..], Timestamp(1), &mut events, &mut replies);
        }
        let blocks: Vec<BlockId> =
            engine.document().blocks().map(|entry| entry.envelope.id).collect();
        assert!(!blocks.is_empty());

        let access: &dyn EngineAccess = &engine;
        let counts: Vec<Option<u64>> = blocks.iter().map(|id| access.line_count(*id)).collect();
        let direct: Vec<Option<u64>> =
            blocks.iter().map(|id| engine.store(*id).map(RowStore::line_count)).collect();
        assert_eq!(counts, direct);
        // Forty lines on a screen of five rows: most of them are history by now.
        assert!(counts.iter().flatten().any(|lines| *lines >= 30), "{counts:?}");
        assert_eq!(access.line_count(BlockId::new()), None);
    }
}
