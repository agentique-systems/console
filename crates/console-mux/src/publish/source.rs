//! [`DocumentSource`]: what the publisher reads from a session, and its implementation for
//! the session engine.

use std::path::PathBuf;

use console_blocks::RowStore;
use console_blocks::engine::SessionEngine;
use console_domain::{
    BlockId, BlockKind, BlockLifecycle, CommandMeta, EnvPath, ExecEnv, Timestamp, Trust,
};
use console_terminal::{CursorState, Row, VtScreen};

/// Metadata of one block, as the publisher needs it for a `BlockInfo` (spec §5.2 "Block
/// envelope").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockFacts {
    /// Stable identity.
    pub id: BlockId,
    /// Parent block.
    pub parent: Option<BlockId>,
    /// What the block is.
    pub kind: BlockKind,
    /// Version of the payload schema.
    pub schema_version: u32,
    /// Trust of the boundary that opened it.
    pub trust: Trust,
    /// Lifecycle state.
    pub lifecycle: BlockLifecycle,
    /// When the block was opened.
    pub created_at: Timestamp,
    /// When the block last changed.
    pub updated_at: Timestamp,
    /// The source's own revision counter of the block. It must grow when the block closes.
    pub revision: u64,
    /// Logical lines of the block's history (spec §5.6). The live screen of the active block
    /// is not counted; its rows are in the row count.
    pub line_count: u64,
    /// Execution metadata; `Some` for command blocks.
    pub command: Option<CommandMeta>,
}

/// The alt screen while it is active (spec §5.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltScreenFacts {
    /// Width in cells.
    pub cols: u16,
    /// Every row, top to bottom.
    pub rows: Vec<Row>,
    /// The cursor.
    pub cursor: Option<CursorState>,
}

/// Read access to one session's document (spec §5.3): the block list, rows at any width, the
/// cursor, and the alt screen. [`EngineSource`] implements it for the session engine; tests
/// script their own.
///
/// What the publisher relies on:
///
/// * blocks are added at the end only, and removed only by the caller, who then reports it
///   with [`Publisher::on_blocks_removed`](super::Publisher::on_blocks_removed);
/// * a closed block never changes, and [`BlockFacts::revision`] grows when a block closes;
/// * `block_count`, `block_id_at`, and `block_lifecycle` cost O(1).
pub trait DocumentSource {
    /// Number of blocks.
    fn block_count(&self) -> usize;

    /// The block at `position` in document order.
    fn block_id_at(&self, position: usize) -> Option<BlockId>;

    /// Lifecycle of a block; `None` when it is not in the document.
    fn block_lifecycle(&self, id: BlockId) -> Option<BlockLifecycle>;

    /// Metadata of a block; `None` when it is not in the document.
    fn block(&self, id: BlockId) -> Option<BlockFacts>;

    /// Rows `[first, first + max)` of a block laid out `cols` wide (its live screen, if it
    /// has one, at the PTY width). `None` when the block is not in the document.
    fn rows(&mut self, id: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>>;

    /// Number of rows [`rows`](Self::rows) can return for the block at `cols`.
    fn row_count(&mut self, id: BlockId, cols: u16) -> Option<u64>;

    /// The cursor: its block, its row in that block at the PTY width, and its state. `None`
    /// while the alt screen is shown and while no block owns the screen.
    fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)>;

    /// The alt screen, while it is active.
    fn alt_screen(&self) -> Option<AltScreenFacts>;

    /// PTY size as `(cols, rows)`.
    fn pty_size(&self) -> (u16, u16);

    /// A synchronized update (DEC 2026) is open: the rows of open blocks are in the middle of
    /// a change that has not been reported yet (spec §5.5 item 7).
    fn synchronized_update(&self) -> bool;
}

/// [`DocumentSource`] for a [`SessionEngine`]. It borrows the engine for one publisher call:
///
/// ```ignore
/// publisher.on_engine_events(&mut EngineSource::new(&mut engine, &env), &events, now, &mut out);
/// ```
pub struct EngineSource<'a, V: VtScreen, S: RowStore + Default> {
    engine: &'a mut SessionEngine<V, S>,
    env: &'a ExecEnv,
}

impl<'a, V: VtScreen, S: RowStore + Default> EngineSource<'a, V, S> {
    /// Wraps `engine`. `env` is the session's execution environment: working directories
    /// travel tagged with it (spec §11.3).
    pub fn new(engine: &'a mut SessionEngine<V, S>, env: &'a ExecEnv) -> Self {
        Self { engine, env }
    }
}

impl<V: VtScreen, S: RowStore + Default> std::fmt::Debug for EngineSource<'_, V, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineSource").field("engine", &self.engine).finish_non_exhaustive()
    }
}

impl<V: VtScreen, S: RowStore + Default> DocumentSource for EngineSource<'_, V, S> {
    fn block_count(&self) -> usize {
        self.engine.document().len()
    }

    fn block_id_at(&self, position: usize) -> Option<BlockId> {
        // The iterator is a slice iterator: `nth` is O(1).
        self.engine.document().blocks().nth(position).map(|entry| entry.envelope.id)
    }

    fn block_lifecycle(&self, id: BlockId) -> Option<BlockLifecycle> {
        self.engine.document().get(id).map(|entry| entry.envelope.lifecycle)
    }

    fn block(&self, id: BlockId) -> Option<BlockFacts> {
        let entry = self.engine.document().get(id)?;
        let envelope = &entry.envelope;
        let command = entry.command.as_ref().map(|record| {
            let cwd = record.cwd.as_ref().map(|cwd| match self.env {
                ExecEnv::Host => EnvPath::Host(PathBuf::from(&cwd.value)),
                ExecEnv::Wsl { distro } => {
                    EnvPath::Wsl { distro: distro.clone(), path: cwd.value.clone() }
                }
            });
            record.to_meta(cwd)
        });
        Some(BlockFacts {
            id: envelope.id,
            parent: envelope.parent,
            kind: envelope.kind,
            schema_version: envelope.schema_version,
            trust: envelope.trust,
            lifecycle: envelope.lifecycle,
            created_at: envelope.created_at,
            updated_at: envelope.updated_at,
            revision: envelope.revision,
            line_count: self.engine.store(id).map_or(0, RowStore::line_count),
            command,
        })
    }

    fn rows(&mut self, id: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        self.engine.rows(id, cols, first, max)
    }

    fn row_count(&mut self, id: BlockId, cols: u16) -> Option<u64> {
        self.engine.row_count(id, cols)
    }

    fn cursor(&mut self) -> Option<(BlockId, u64, CursorState)> {
        self.engine.cursor()
    }

    fn alt_screen(&self) -> Option<AltScreenFacts> {
        let rows = self.engine.alt_screen_rows()?;
        Some(AltScreenFacts {
            cols: self.engine.size().0,
            rows,
            cursor: self.engine.alt_screen_cursor(),
        })
    }

    fn pty_size(&self) -> (u16, u16) {
        self.engine.size()
    }

    fn synchronized_update(&self) -> bool {
        self.engine.modes().synchronized_update
    }
}
