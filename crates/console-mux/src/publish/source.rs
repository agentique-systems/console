//! [`DocumentSource`]: what the publisher reads from a session, and its implementations for
//! the session engine and for the session runtime's view of it.

use std::path::PathBuf;

use console_blocks::engine::SessionEngine;
use console_blocks::{Document, RowStore};
use console_domain::{
    BlockId, BlockKind, BlockLifecycle, CommandMeta, EnvPath, ExecEnv, Timestamp, Trust,
};
use console_terminal::{CursorState, Row, VtScreen};

use crate::session::EngineAccess;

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
    /// Trust of the boundary that opened it, as the document says now: it is read whenever a
    /// message is built, because verification can be withdrawn without a new revision.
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

/// The cursor of the block that owns the screen, as a [`DocumentSource`] reports it (spec
/// §5.7, §7.4; contract C-1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceCursor {
    /// The block that holds it: the region that owns the screen.
    pub block: BlockId,
    /// Its row in that block, at the PTY width.
    pub row: u64,
    /// The row of the block, at the PTY width, at which the live screen begins (ADR-022's
    /// region origin; `Cursor.screen_first_row`). `None` when the source cannot say.
    pub screen_first_row: Option<u64>,
    /// Its state on the screen.
    pub state: CursorState,
}

impl SourceCursor {
    /// An engine's cursor (`cursor`) and the first row of its live screen
    /// (`screen_first_row`), read in the same call.
    fn read(
        cursor: Option<(BlockId, u64, CursorState)>,
        screen_first_row: Option<u64>,
    ) -> Option<Self> {
        cursor.map(|(block, row, state)| Self { block, row, screen_first_row, state })
    }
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
/// cursor, and the alt screen. [`EngineSource`] implements it for the session engine,
/// [`AccessSource`] for what the session runtime hands its sink; tests script their own.
///
/// What the publisher relies on:
///
/// * blocks are added at the end only, and removed only by the caller, who then reports it
///   with [`Publisher::on_blocks_removed`](super::Publisher::on_blocks_removed);
/// * a closed block never changes but for its trust label, and [`BlockFacts::revision`]
///   grows when a block closes;
/// * `block_count`, `block_id_at`, `position_of`, and `block_lifecycle` cost O(1).
pub trait DocumentSource {
    /// Number of blocks.
    fn block_count(&self) -> usize;

    /// The block at `position` in document order.
    fn block_id_at(&self, position: usize) -> Option<BlockId>;

    /// The position of a block in document order; `None` when it is not in the document.
    /// Positions shift when blocks are removed: the publisher keeps none across calls.
    fn position_of(&self, id: BlockId) -> Option<usize>;

    /// Lifecycle of a block; `None` when it is not in the document.
    fn block_lifecycle(&self, id: BlockId) -> Option<BlockLifecycle>;

    /// Metadata of a block; `None` when it is not in the document.
    fn block(&self, id: BlockId) -> Option<BlockFacts>;

    /// Rows `[first, first + max)` of a block laid out `cols` wide (its live screen, if it
    /// has one, at the PTY width). `None` when the block is not in the document.
    fn rows(&mut self, id: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>>;

    /// Number of rows [`rows`](Self::rows) can return for the block at `cols`.
    fn row_count(&mut self, id: BlockId, cols: u16) -> Option<u64>;

    /// The cursor: its block, its row in that block at the PTY width, where that block's live
    /// screen begins, and its state. `None` while the alt screen is shown and while no block
    /// owns the screen.
    fn cursor(&mut self) -> Option<SourceCursor>;

    /// The alt screen, while it is active.
    fn alt_screen(&self) -> Option<AltScreenFacts>;

    /// PTY size as `(cols, rows)`.
    fn pty_size(&self) -> (u16, u16);

    /// A synchronized update (DEC 2026) is open: the rows of open blocks are in the middle of
    /// a change that has not been reported yet (spec §5.5 item 7).
    fn synchronized_update(&self) -> bool;
}

/// The metadata of a block of `document`. `line_count` comes from the block's history, which
/// the document does not hold.
fn facts(document: &Document, env: &ExecEnv, id: BlockId, line_count: u64) -> Option<BlockFacts> {
    let entry = document.get(id)?;
    let envelope = &entry.envelope;
    let command = entry.command.as_ref().map(|record| {
        // Working directories travel tagged with the session's environment (spec §11.3).
        let cwd = record.cwd.as_ref().map(|cwd| match env {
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
        line_count,
        command,
    })
}

fn id_at(document: &Document, position: usize) -> Option<BlockId> {
    // The iterator is a slice iterator: `nth` is O(1).
    document.blocks().nth(position).map(|entry| entry.envelope.id)
}

/// [`DocumentSource`] for a [`SessionEngine`]. It borrows the engine for one publisher call:
///
/// ```text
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
        id_at(self.engine.document(), position)
    }

    fn position_of(&self, id: BlockId) -> Option<usize> {
        self.engine.document().position_of(id)
    }

    fn block_lifecycle(&self, id: BlockId) -> Option<BlockLifecycle> {
        self.engine.document().get(id).map(|entry| entry.envelope.lifecycle)
    }

    fn block(&self, id: BlockId) -> Option<BlockFacts> {
        let line_count = self.engine.store(id).map_or(0, RowStore::line_count);
        facts(self.engine.document(), self.env, id, line_count)
    }

    fn rows(&mut self, id: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        self.engine.rows(id, cols, first, max)
    }

    fn row_count(&mut self, id: BlockId, cols: u16) -> Option<u64> {
        self.engine.row_count(id, cols)
    }

    fn cursor(&mut self) -> Option<SourceCursor> {
        let first = self.engine.screen_first_row();
        SourceCursor::read(self.engine.cursor(), first)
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

/// [`DocumentSource`] over the session runtime's [`EngineAccess`]: what
/// `SessionSink::on_engine` and `SessionHandle::with_engine` hand out (spec §6.2).
///
/// ```text
/// fn on_engine(&mut self, engine: &mut dyn EngineAccess, events: &[EngineEvent], now: Timestamp) {
///     let mut source = AccessSource::new(engine, &self.env);
///     self.publisher.on_engine_events(&mut source, events, now, &mut self.out);
/// }
/// ```
///
/// Everything is as with [`EngineSource`]: [`BlockFacts::line_count`] comes from
/// [`EngineAccess::line_count`], 0 for a block without history.
pub struct AccessSource<'a> {
    engine: &'a mut dyn EngineAccess,
    env: &'a ExecEnv,
}

impl<'a> AccessSource<'a> {
    /// Wraps the runtime's engine access. `env` is the session's execution environment.
    pub fn new(engine: &'a mut dyn EngineAccess, env: &'a ExecEnv) -> Self {
        Self { engine, env }
    }
}

impl std::fmt::Debug for AccessSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessSource")
            .field("blocks", &self.engine.document().len())
            .finish_non_exhaustive()
    }
}

impl DocumentSource for AccessSource<'_> {
    fn block_count(&self) -> usize {
        self.engine.document().len()
    }

    fn block_id_at(&self, position: usize) -> Option<BlockId> {
        id_at(self.engine.document(), position)
    }

    fn position_of(&self, id: BlockId) -> Option<usize> {
        self.engine.document().position_of(id)
    }

    fn block_lifecycle(&self, id: BlockId) -> Option<BlockLifecycle> {
        self.engine.document().get(id).map(|entry| entry.envelope.lifecycle)
    }

    fn block(&self, id: BlockId) -> Option<BlockFacts> {
        let line_count = self.engine.line_count(id).unwrap_or(0);
        facts(self.engine.document(), self.env, id, line_count)
    }

    fn rows(&mut self, id: BlockId, cols: u16, first: u64, max: u32) -> Option<Vec<Row>> {
        self.engine.rows(id, cols, first, max)
    }

    fn row_count(&mut self, id: BlockId, cols: u16) -> Option<u64> {
        self.engine.row_count(id, cols)
    }

    fn cursor(&mut self) -> Option<SourceCursor> {
        let first = self.engine.screen_first_row();
        SourceCursor::read(self.engine.cursor(), first)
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

#[cfg(test)]
mod tests {
    use console_blocks::BlockHistory;
    use console_blocks::EngineConfig;
    use console_blocks::engine::RejectAll;
    use console_domain::{DocumentId, TerminalSessionId};
    use console_terminal::DefaultScreen;

    use super::*;

    /// `AccessSource` reports the line counts of block histories as `EngineSource` does
    /// (spec §5.6: heights are estimated from line counts before content is fetched).
    #[test]
    fn access_source_reports_line_counts_like_the_engine_source() {
        let config = EngineConfig { cols: 20, rows: 5, ..EngineConfig::default() };
        let mut engine: SessionEngine<DefaultScreen, BlockHistory> = SessionEngine::new(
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
        let env = ExecEnv::Host;
        let ids: Vec<BlockId> = engine.document().blocks().map(|entry| entry.envelope.id).collect();
        let direct: Vec<u64> = {
            let source = EngineSource::new(&mut engine, &env);
            ids.iter().map(|id| source.block(*id).expect("a block").line_count).collect()
        };
        let access: &mut dyn EngineAccess = &mut engine;
        let source = AccessSource::new(access, &env);
        let through_access: Vec<u64> =
            ids.iter().map(|id| source.block(*id).expect("a block").line_count).collect();
        assert_eq!(through_access, direct);
        assert!(direct.iter().any(|lines| *lines >= 30), "{direct:?}");
    }
}
