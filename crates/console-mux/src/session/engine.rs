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

    fn evict(&mut self, block: BlockId) -> Result<Vec<BlockEntry>, DocumentError> {
        SessionEngine::evict(self, block)
    }
}
