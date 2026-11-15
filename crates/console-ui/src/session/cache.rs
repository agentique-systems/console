//! What a [`SessionView`](super::SessionView) keeps between frames for the blocks on screen
//! (spec §7.2: "stable block IDs and revision keys prevent rebuilding unchanged subtrees").
//!
//! One [`BlockCache`] exists per block of the last frame's plan and is dropped when the
//! block leaves it, so the caches are bounded by what is on screen, never by the document
//! (spec §5.6).

use std::ops::Range;
use std::sync::Arc;

use console_domain::{BlockId, CommandMeta, ExecEnv, Timestamp};
use console_render::document::{BlockView, CursorData, RowData};
use gpui::SharedString;

use super::convert::{CursorLook, grid_cursor, grid_row, placeholder_row};
use crate::blocks::{
    BlockAction, CommandHeaderModel, ErrorContent, HeaderContent, error_content, header_content,
};
use crate::terminal::{GridCache, GridRow, GridSnapshot};

/// The most rows one grid snapshot holds. A pane shows far fewer; the bound keeps a
/// nonsensical viewport from allocating without limit.
pub(super) const MAX_SNAPSHOT_ROWS: u64 = 4096;

/// The debug selector and accessibility id of the rows of `block` (its head preview, when
/// the block is collapsed).
#[must_use]
pub fn rows_id(block: BlockId) -> String {
    format!("console.block.{block}.rows")
}

/// The debug selector and accessibility id of the tail preview of a collapsed `block`.
#[must_use]
pub fn tail_rows_id(block: BlockId) -> String {
    format!("console.block.{block}.rows.tail")
}

/// What a snapshot was built from. Rows of one block revision never change, so two equal
/// keys mean equal rows.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SnapshotKey {
    /// The block revision, or the alt screen's change counter.
    revision: u64,
    /// Counts layout changes: a new width has other rows under the same revision.
    epoch: u64,
    /// The rows the snapshot covers.
    rows: Range<u64>,
    /// How many of them were in memory, and a checksum of which.
    loaded: (usize, u64),
    cols: u16,
}

/// A checksum of the row numbers in `loaded`, so that "the same number of rows" is not
/// mistaken for "the same rows".
fn loaded_signature<T>(loaded: &[(u64, T)]) -> (usize, u64) {
    let sum = loaded.iter().fold(0u64, |sum, (row, _)| {
        sum.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(row.wrapping_add(1))
    });
    (loaded.len(), sum)
}

/// What a snapshot is built from ([`GridSlot::update`]).
#[derive(Debug, Clone)]
pub(super) struct Region<'a> {
    /// The block revision, or the alt screen's change counter.
    pub revision: u64,
    /// The view's count of layout changes.
    pub epoch: u64,
    /// The rows to show, in the row space of `loaded` and `cursor`.
    pub rows: Range<u64>,
    /// The rows of `rows` that are in memory, ascending by row number.
    pub loaded: &'a [(u64, &'a RowData)],
    /// The cursor of the block or screen, if it holds one.
    pub cursor: Option<CursorData>,
    /// How the cursor is drawn.
    pub look: CursorLook,
    /// Width of the grid in columns.
    pub cols: u16,
}

/// What a [`GridSlot::update`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refresh {
    /// The snapshot of the last frame was handed out again.
    Reused,
    /// Only the cursor changed: the rows were copied, none was converted.
    CursorOnly,
    /// The snapshot was built; this many rows were converted or filled with placeholders.
    Built(usize),
}

/// One terminal region on screen: its snapshot and the painter's shaping cache.
pub(super) struct GridSlot {
    /// Element id, accessibility id and debug selector of the region.
    pub id: SharedString,
    key: Option<SnapshotKey>,
    snapshot: Option<Arc<GridSnapshot>>,
    /// The shaping cache of the region (one per region, as the painter asks).
    pub cache: GridCache,
    /// Rows of the snapshot that are placeholders.
    pub missing: usize,
    /// Bytes the snapshot holds.
    pub bytes: usize,
}

impl GridSlot {
    pub(super) fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            key: None,
            snapshot: None,
            cache: GridCache::new(),
            missing: 0,
            bytes: 0,
        }
    }

    /// The snapshot of `region`: its loaded rows converted, the others as placeholders of
    /// the same height. Reuses the last snapshot when nothing it was built from changed.
    ///
    /// `next_revision` is the view's counter of built snapshots: a snapshot's `revision`
    /// changes exactly when its rows do, which is what the painter caches the accessibility
    /// text by.
    pub(super) fn update(
        &mut self,
        region: &Region<'_>,
        next_revision: &mut u64,
    ) -> (Arc<GridSnapshot>, Refresh) {
        let Region { revision, epoch, loaded, cols, .. } = *region;
        let end = region.rows.end.min(region.rows.start.saturating_add(MAX_SNAPSHOT_ROWS));
        let rows = region.rows.start..end.max(region.rows.start);
        // In range: at most `MAX_SNAPSHOT_ROWS`.
        let len = (rows.end - rows.start) as usize;
        let cursor =
            region.cursor.and_then(|cursor| grid_cursor(cursor, rows.start, len, region.look));
        let key = SnapshotKey {
            revision,
            epoch,
            rows: rows.clone(),
            loaded: loaded_signature(loaded),
            cols,
        };

        if let (Some(snapshot), true) = (&self.snapshot, self.key.as_ref() == Some(&key)) {
            if snapshot.cursor == cursor {
                return (Arc::clone(snapshot), Refresh::Reused);
            }
            // The same rows under another cursor (it moved, blinked, or the focus changed):
            // the revision stands, so the accessibility text is not built again.
            let snapshot = Arc::new(GridSnapshot { cursor, ..GridSnapshot::clone(snapshot) });
            self.snapshot = Some(Arc::clone(&snapshot));
            return (snapshot, Refresh::CursorOnly);
        }

        let mut grid_rows: Vec<GridRow> = Vec::with_capacity(len);
        let mut bytes = len * size_of::<GridRow>();
        let mut missing = 0;
        let mut loaded = loaded.iter().peekable();
        for row in rows.clone() {
            // The caller hands over rows of this range; anything before `row` is skipped.
            while loaded.next_if(|(number, _)| *number < row).is_some() {}
            match loaded.next_if(|(number, _)| *number == row) {
                Some((_, data)) => {
                    let (grid_row, row_bytes) = grid_row(data, cols);
                    bytes += row_bytes;
                    grid_rows.push(grid_row);
                }
                None => {
                    missing += 1;
                    grid_rows.push(placeholder_row());
                }
            }
        }
        *next_revision = next_revision.wrapping_add(1);
        let snapshot =
            Arc::new(GridSnapshot { cols, rows: grid_rows, cursor, revision: *next_revision });
        self.key = Some(key);
        self.snapshot = Some(Arc::clone(&snapshot));
        self.missing = missing;
        self.bytes = bytes;
        (snapshot, Refresh::Built(len))
    }
}

/// What a command header shows besides the block's own metadata.
#[derive(Debug, Clone, Copy)]
pub(super) struct HeaderContext<'a> {
    /// Where the session runs.
    pub exec_env: &'a ExecEnv,
    /// The wall-clock time, in milliseconds since the epoch; a running command shows its
    /// running time against it.
    pub wall_clock: u64,
    /// Whether the output is shown collapsed.
    pub collapsed: bool,
    /// The rows of the output.
    pub total_rows: u64,
    /// Whether collapsing does anything for this block (`VisibleRows::collapsible`, or the
    /// block is shown collapsed). An action that does nothing is not offered.
    pub collapsible: bool,
}

/// The content of a command header, with everything it was derived from.
#[derive(Debug, Clone)]
pub(super) struct CommandChrome {
    /// What the header draws and announces.
    pub content: Arc<HeaderContent>,
    /// The model the content was derived from.
    model: CommandHeaderModel,
    /// The collapse toggle is offered.
    collapsible: bool,
}

impl CommandChrome {
    /// Derives the content of the header of `block` (spec §4.6). The actions are what the
    /// view can stand behind: a command that was cut is not the command that ran, so the
    /// header neither copies nor reruns it and says so
    /// ([`CommandHeaderModel::command_truncated`]); a toggle that would change nothing is
    /// not there.
    fn derive(block: &BlockView, context: &HeaderContext<'_>) -> Self {
        let model = CommandHeaderModel {
            block: block.id,
            // Absent metadata stays absent: the header shows "exit unknown" and no command.
            meta: block.command.as_deref().cloned().unwrap_or_default(),
            lifecycle: block.lifecycle,
            trust: block.trust,
            exec_env: context.exec_env.clone(),
            now: Timestamp(context.wall_clock),
            collapsed: context.collapsed,
            total_rows: context.total_rows,
            command_truncated: block.truncated.command,
        };
        let collapsible = context.collapsible;
        let mut content = header_content(&model);
        if !collapsible {
            content.actions.retain(|action| *action != BlockAction::ToggleCollapse);
        }
        Self { content: Arc::new(content), model, collapsible }
    }

    /// True when deriving the content again would give the same content: every input but
    /// the clock is equal. The clock matters only while the command runs, and a running
    /// command's content is never kept.
    ///
    /// The model is taken apart without `..`: a field added to it does not compile here
    /// until it is compared, so no input of a header can be forgotten (a block's trust can
    /// change without its revision changing, contract C-1.3).
    fn derived_from(&self, block: &BlockView, context: &HeaderContext<'_>) -> bool {
        let CommandHeaderModel {
            block: id,
            meta,
            lifecycle,
            trust,
            exec_env,
            now: _,
            collapsed,
            total_rows,
            command_truncated,
        } = &self.model;
        let same_meta = match block.command.as_deref() {
            Some(current) => meta == current,
            None => *meta == CommandMeta::default(),
        };
        *id == block.id
            && same_meta
            && *lifecycle == block.lifecycle
            && *trust == block.trust
            && exec_env == context.exec_env
            && *collapsed == context.collapsed
            && *total_rows == context.total_rows
            && *command_truncated == block.truncated.command
            && self.collapsible == context.collapsible
    }

    /// Bytes of text the content holds.
    fn bytes(&self) -> usize {
        let content = &self.content;
        let optional = [&content.duration, &content.cwd, &content.env_tag, &content.rows];
        content.command.lines.iter().map(String::len).sum::<usize>()
            + content.status.text.len()
            + content.status.spoken.len()
            + content.label.len()
            + optional.into_iter().flatten().map(String::len).sum::<usize>()
    }
}

/// The content of a block's chrome, derived from its metadata.
#[derive(Debug, Clone)]
pub(super) enum ChromeContent {
    /// A command header.
    Command(CommandChrome),
    /// An error block, and the kind id and fallback text it was derived from.
    Error {
        /// What the error block draws and announces.
        content: Arc<ErrorContent>,
        /// The kind id of the block when the content was derived.
        kind_id: String,
        /// The fallback text as the model held it when the content was derived.
        fallback: Option<String>,
    },
}

impl ChromeContent {
    /// Bytes of text the content holds.
    fn bytes(&self) -> usize {
        match self {
            Self::Command(chrome) => chrome.bytes(),
            Self::Error { content, kind_id, fallback } => {
                kind_id.len()
                    + fallback.as_ref().map_or(0, String::len)
                    + content.title.len()
                    + content.label.len()
                    + content.text.lines.iter().map(String::len).sum::<usize>()
                    + content.spoken_text.as_ref().map_or(0, String::len)
            }
        }
    }
}

/// The content of the command header of `block`, and whether it was kept from an earlier
/// frame.
///
/// Content is kept for a **closed** block while everything it was derived from is equal
/// ([`CommandChrome::derived_from`]). A running command's content holds its running time,
/// so it is derived on every frame (STATUS F-43).
pub(super) fn command_chrome(
    kept: &mut Option<ChromeContent>,
    block: &BlockView,
    context: &HeaderContext<'_>,
) -> (Arc<HeaderContent>, bool) {
    if let Some(ChromeContent::Command(chrome)) = kept
        && block.lifecycle.is_closed()
        && chrome.derived_from(block, context)
    {
        return (Arc::clone(&chrome.content), true);
    }
    let chrome = CommandChrome::derive(block, context);
    let content = Arc::clone(&chrome.content);
    *kept = Some(ChromeContent::Command(chrome));
    (content, false)
}

/// The content of the error block shown for `block`, and whether it was kept from an earlier
/// frame. Its inputs are the kind id and the block's fallback text as the model holds it
/// (`DocumentView::fallback_text`, contract C-1.5, spec §8.2), compared on every frame: the
/// text can change without the revision.
///
/// The fallback text is the producer's: before it is shown, [`visible_fallback_text`]
/// removes what would reorder or hide text (spec §13.2).
pub(super) fn error_chrome(
    kept: &mut Option<ChromeContent>,
    block: &BlockView,
    fallback_text: Option<&str>,
) -> (Arc<ErrorContent>, bool) {
    if let Some(ChromeContent::Error { content, kind_id, fallback }) = kept
        && *kind_id == block.kind_id
        && fallback.as_deref() == fallback_text
    {
        return (Arc::clone(content), true);
    }
    let shown = fallback_text.map(visible_fallback_text).unwrap_or_default();
    let content = Arc::new(error_content(&block.kind_id, &shown));
    *kept = Some(ChromeContent::Error {
        content: Arc::clone(&content),
        kind_id: block.kind_id.to_string(),
        fallback: fallback_text.map(str::to_owned),
    });
    (content, false)
}

/// True for a character that changes the order or the visibility of other text without
/// being seen itself: the bidirectional embeddings, overrides and isolates (U+202A–U+202E,
/// U+2066–U+2069) and marks (U+200E, U+200F, U+061C); invisible separators and operators
/// (U+200B, U+2060–U+2064, U+FEFF, U+180E, U+00AD); and control characters other than line
/// feed and tab. Zero-width joiners (U+200C, U+200D) stay: scripts and emoji need them.
fn is_hidden_control(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
            | '\u{200B}'
            | '\u{2060}'..='\u{2064}'
            | '\u{FEFF}'
            | '\u{180E}'
            | '\u{00AD}'
    ) || (c.is_control() && c != '\n' && c != '\t')
}

/// A block's fallback text as the error block shows it (spec §13.2, §8.2): the producer's
/// text without [`is_hidden_control`] characters, so that what is shown is what the text
/// says, in the order it says it. The chrome then bounds it and makes what is left of hidden
/// characters visible.
pub(super) fn visible_fallback_text(text: &str) -> String {
    text.chars().filter(|c| !is_hidden_control(*c)).collect()
}

/// Everything kept for one block on screen.
pub(super) struct BlockCache {
    /// The block revision the contents below belong to.
    pub revision: u64,
    /// The layout epoch they belong to.
    pub epoch: u64,
    /// Header or error content; `None` until it is derived, and after the block changed.
    pub content: Option<ChromeContent>,
    /// The header height measured by the last layout of the header, in layout units.
    pub header: Option<u64>,
    /// The rows, or the head preview of a collapsed block.
    pub head: GridSlot,
    /// The tail preview of a collapsed block.
    pub tail: GridSlot,
    /// The frame that last used this entry.
    pub seen: u64,
}

impl BlockCache {
    pub(super) fn new(block: BlockId) -> Self {
        Self {
            revision: 0,
            epoch: 0,
            content: None,
            header: None,
            head: GridSlot::new(rows_id(block)),
            tail: GridSlot::new(tail_rows_id(block)),
            seen: 0,
        }
    }

    /// Brings the entry to `revision` and `epoch`: what was derived for another revision or
    /// measured for another layout is dropped.
    pub(super) fn bring_to(&mut self, revision: u64, epoch: u64) {
        if self.revision != revision {
            self.content = None;
        }
        if self.revision != revision || self.epoch != epoch {
            self.header = None;
            self.revision = revision;
            self.epoch = epoch;
        }
    }

    /// Bytes the entry holds: its row snapshots and the text of its header or error content.
    pub(super) fn bytes(&self) -> usize {
        self.head.bytes + self.tail.bytes + self.content.as_ref().map_or(0, ChromeContent::bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use console_domain::{BlockKind, BlockLifecycle, EnvPath, ExitInfo, Trust};
    use console_render::document::{CursorShapeData, Truncated};

    use super::*;
    use crate::blocks::COMMAND_CUT_LABEL;
    use crate::terminal::CursorShape;

    const LOOK: CursorLook = CursorLook { focused: true, blink_on: true };

    fn row(text: &str) -> RowData {
        RowData { text: text.to_owned(), runs: Vec::new(), soft_wrapped: false }
    }

    fn region<'a>(revision: u64, rows: Range<u64>, loaded: &'a [(u64, &'a RowData)]) -> Region<'a> {
        Region { revision, epoch: 0, rows, loaded, cursor: None, look: LOOK, cols: 80 }
    }

    fn texts(snapshot: &GridSnapshot) -> Vec<&str> {
        snapshot.rows.iter().map(|row| row.text.as_str()).collect()
    }

    #[test]
    fn rows_that_are_not_loaded_are_placeholders_of_the_same_count() {
        let (a, c) = (row("a"), row("c"));
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (snapshot, refresh) =
            slot.update(&region(1, 10..14, &[(10, &a), (12, &c)]), &mut revision);
        assert_eq!(refresh, Refresh::Built(4));
        assert_eq!(texts(&snapshot), ["a", "⋯", "c", "⋯"]);
        assert_eq!((slot.missing, snapshot.cols, snapshot.revision), (2, 80, 1));
        assert!(slot.bytes > 0);
    }

    #[test]
    fn an_unchanged_region_reuses_its_snapshot() {
        let a = row("a");
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (first, _) = slot.update(&region(1, 0..2, &[(0, &a)]), &mut revision);
        let (second, refresh) = slot.update(&region(1, 0..2, &[(0, &a)]), &mut revision);
        assert_eq!(refresh, Refresh::Reused);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(revision, 1, "no new snapshot revision");
    }

    #[test]
    fn every_input_of_a_snapshot_invalidates_it() {
        let (a, b) = (row("a"), row("b"));
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        slot.update(&region(1, 0..2, &[(0, &a)]), &mut revision);
        let mut built = |slot: &mut GridSlot, region: Region<'_>| {
            let before = revision;
            let (_, refresh) = slot.update(&region, &mut revision);
            assert!(matches!(refresh, Refresh::Built(_)), "{refresh:?} for {region:?}");
            assert_eq!(revision, before + 1, "a new snapshot has a new revision");
        };
        // A row arrived.
        built(&mut slot, region(1, 0..2, &[(0, &a), (1, &b)]));
        // The same number of rows, but other rows.
        built(&mut slot, region(1, 0..2, &[(0, &a)]));
        built(&mut slot, region(1, 0..2, &[(1, &b)]));
        // Another block revision, layout, range, width.
        built(&mut slot, region(2, 0..2, &[(1, &b)]));
        built(&mut slot, Region { epoch: 1, ..region(2, 0..2, &[(1, &b)]) });
        built(&mut slot, Region { epoch: 1, ..region(2, 1..3, &[(1, &b)]) });
        built(&mut slot, Region { epoch: 1, cols: 40, ..region(2, 1..3, &[(1, &b)]) });
    }

    #[test]
    fn a_cursor_change_copies_the_rows_and_keeps_the_revision() {
        let a = row("a");
        let cursor = CursorData {
            col: 0,
            row: 0,
            shape: CursorShapeData::Block,
            visible: true,
            screen_first_row: None,
        };
        let loaded = [(0, &a)];
        let with = |look| Region { cursor: Some(cursor), look, ..region(1, 0..1, &loaded) };
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (on, _) = slot.update(&with(LOOK), &mut revision);
        assert_eq!(on.cursor.map(|c| (c.shape, c.visible)), Some((CursorShape::Block, true)));

        let off = CursorLook { focused: true, blink_on: false };
        let (blinked, refresh) = slot.update(&with(off), &mut revision);
        assert_eq!(refresh, Refresh::CursorOnly);
        assert_eq!(blinked.cursor.map(|c| c.visible), Some(false));
        assert_eq!((blinked.revision, &blinked.rows), (on.revision, &on.rows));
        assert_eq!(revision, 1);

        // And the next frame with the same cursor reuses that copy.
        let (again, refresh) = slot.update(&with(off), &mut revision);
        assert_eq!(refresh, Refresh::Reused);
        assert!(Arc::ptr_eq(&again, &blinked));
    }

    #[test]
    fn a_snapshot_never_holds_more_rows_than_the_bound() {
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let (snapshot, refresh) = slot.update(&region(1, 5..u64::MAX, &[]), &mut revision);
        assert_eq!(refresh, Refresh::Built(MAX_SNAPSHOT_ROWS as usize));
        assert_eq!(snapshot.rows.len() as u64, MAX_SNAPSHOT_ROWS);
        assert_eq!(slot.missing as u64, MAX_SNAPSHOT_ROWS);
        // A range that runs backwards is empty.
        let backwards = Range { start: 9, end: 3 };
        let (snapshot, _) = slot.update(&region(1, backwards, &[]), &mut revision);
        assert!(snapshot.rows.is_empty());
    }

    #[test]
    fn rows_outside_the_range_are_ignored() {
        // The caller hands over rows of the range only; a row before or after it must not
        // shift the others.
        let (a, b, c) = (row("a"), row("b"), row("c"));
        let mut slot = GridSlot::new("rows");
        let mut revision = 0;
        let loaded = [(3, &a), (5, &b), (9, &c)];
        let (snapshot, _) = slot.update(&region(1, 5..7, &loaded), &mut revision);
        assert_eq!(texts(&snapshot), ["b", "⋯"]);
    }

    #[test]
    fn a_new_revision_drops_content_and_a_new_layout_drops_the_measurement() {
        let mut cache = BlockCache::new(BlockId::new());
        cache.bring_to(3, 1);
        cache.header = Some(40);
        cache.content = Some(ChromeContent::Error {
            content: Arc::new(error_content("k", "")),
            kind_id: "k".to_owned(),
            fallback: None,
        });

        cache.bring_to(3, 1);
        assert!(cache.header.is_some() && cache.content.is_some(), "nothing changed");

        cache.bring_to(3, 2);
        assert!(cache.header.is_none(), "measured for another width");
        assert!(cache.content.is_some(), "the content does not depend on the width");

        cache.header = Some(40);
        cache.bring_to(4, 2);
        assert!(cache.header.is_none() && cache.content.is_none());
    }

    // --- header content and its inputs (spec §5.2, §13.1; contract C-1.3) ------------------------

    /// A finished, verified `cargo test` at revision 7.
    fn command_block() -> BlockView {
        BlockView {
            id: BlockId::new(),
            parent: None,
            kind: Some(BlockKind::Command),
            kind_id: Cow::Borrowed(BlockKind::Command.id()),
            schema_version: 1,
            trust: Trust::Verified,
            lifecycle: BlockLifecycle::Finished,
            created_at: Timestamp(1_000),
            updated_at: Timestamp(3_000),
            revision: 7,
            line_count: 3,
            row_count: 3,
            command: Some(Box::new(CommandMeta {
                command: Some("cargo test".to_owned()),
                cwd: None,
                started_at: Some(Timestamp(1_000)),
                ended_at: Some(Timestamp(3_000)),
                exit: Some(ExitInfo::Code(0)),
            })),
            cursor: None,
            truncated: Truncated::default(),
            unreadable: false,
        }
    }

    const HOST: ExecEnv = ExecEnv::Host;

    fn context() -> HeaderContext<'static> {
        HeaderContext {
            exec_env: &HOST,
            wall_clock: 9_000,
            collapsed: false,
            total_rows: 3,
            collapsible: false,
        }
    }

    #[test]
    fn a_closed_header_is_kept_while_everything_it_shows_is_the_same() {
        let block = command_block();
        let mut kept = None;
        let (first, reused) = command_chrome(&mut kept, &block, &context());
        assert!(!reused);
        assert!(!first.unverified);
        // The clock is no input of a closed command's header.
        let later = HeaderContext { wall_clock: 99_000, ..context() };
        let (second, reused) = command_chrome(&mut kept, &block, &later);
        assert!(reused);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn a_trust_downgrade_at_the_same_revision_is_shown_at_once() {
        // Contract C-1.3: `verification_lost` changes the trust of closed blocks and leaves
        // their revisions alone. So does a snapshot that replaces a block at its revision.
        let mut block = command_block();
        let mut kept = None;
        let (verified, _) = command_chrome(&mut kept, &block, &context());
        assert!(!verified.unverified);

        block.trust = Trust::Unverified;
        let (downgraded, reused) = command_chrome(&mut kept, &block, &context());
        assert!(!reused, "the kept content says \"verified\"");
        assert!(downgraded.unverified);
        assert!(downgraded.label.contains("unverified"), "{}", downgraded.label);
        // And that content is kept in its turn.
        assert!(command_chrome(&mut kept, &block, &context()).1);
    }

    #[test]
    fn every_input_of_a_header_makes_it_new_at_the_same_revision() {
        let wsl = ExecEnv::Wsl { distro: "Ubuntu".to_owned() };
        type Change = (&'static str, fn(&mut BlockView), fn(&mut HeaderContext<'_>));
        fn same_block(_: &mut BlockView) {}
        fn same_context(_: &mut HeaderContext<'_>) {}
        let changes: [Change; 12] = [
            ("trust", |block| block.trust = Trust::Unverified, same_context),
            ("lifecycle", |block| block.lifecycle = BlockLifecycle::Interrupted, same_context),
            (
                "command text",
                |block| block.command.as_deref_mut().unwrap().command = Some("rm -rf /".to_owned()),
                same_context,
            ),
            (
                "exit status",
                |block| block.command.as_deref_mut().unwrap().exit = Some(ExitInfo::Code(1)),
                same_context,
            ),
            (
                "end time",
                |block| block.command.as_deref_mut().unwrap().ended_at = Some(Timestamp(8_000)),
                same_context,
            ),
            (
                "working directory",
                |block| {
                    block.command.as_deref_mut().unwrap().cwd =
                        Some(EnvPath::Host(std::path::PathBuf::from("/srv")));
                },
                same_context,
            ),
            ("no metadata", |block| block.command = None, same_context),
            ("cut command", |block| block.truncated.command = true, same_context),
            ("collapsed", same_block, |context| context.collapsed = true),
            ("row count", same_block, |context| context.total_rows = 4),
            ("collapsible", same_block, |context| context.collapsible = true),
            ("block", |block| block.id = BlockId::new(), same_context),
        ];
        for (what, change_block, change_context) in changes {
            let mut block = command_block();
            let mut kept = None;
            let (before, _) = command_chrome(&mut kept, &block, &context());
            let mut changed = context();
            change_block(&mut block);
            change_context(&mut changed);
            // The revision is the same throughout.
            assert_eq!(block.revision, 7);
            let (after, reused) = command_chrome(&mut kept, &block, &changed);
            assert!(!reused, "{what}: stale content was kept");
            assert!(!Arc::ptr_eq(&before, &after), "{what}");
        }

        // The execution environment is the session's, not the block's.
        let block = command_block();
        let mut kept = None;
        command_chrome(&mut kept, &block, &context());
        let elsewhere = HeaderContext { exec_env: &wsl, ..context() };
        let (content, reused) = command_chrome(&mut kept, &block, &elsewhere);
        assert!(!reused);
        assert_eq!(content.env_tag.as_deref(), Some("WSL · Ubuntu"));
    }

    #[test]
    fn a_running_header_is_derived_on_every_frame() {
        let mut block = command_block();
        block.lifecycle = BlockLifecycle::Active;
        let running = block.command.as_deref_mut().unwrap();
        (running.ended_at, running.exit) = (None, None);
        let mut kept = None;
        let (first, _) = command_chrome(&mut kept, &block, &context());
        assert_eq!(first.duration.as_deref(), Some("8 s"));
        let later = HeaderContext { wall_clock: 12_000, ..context() };
        let (second, reused) = command_chrome(&mut kept, &block, &later);
        assert!(!reused, "the running time is content");
        assert_eq!(second.duration.as_deref(), Some("11 s"));
    }

    #[test]
    fn a_header_offers_only_what_the_view_can_stand_behind() {
        let offered = |block: &BlockView, context: &HeaderContext<'_>| {
            command_chrome(&mut None, block, context).0.actions.clone()
        };
        let mut block = command_block();
        // A block the model does not collapse has no collapse toggle.
        assert_eq!(
            offered(&block, &context()),
            [
                BlockAction::CopyCommand,
                BlockAction::CopyOutput,
                BlockAction::Rerun,
                BlockAction::Bookmark,
                BlockAction::Export
            ]
        );
        let collapsible = HeaderContext { collapsible: true, ..context() };
        assert_eq!(offered(&block, &collapsible), BlockAction::ALL);

        // A command that was cut is not the command that ran: no copy, no rerun.
        let whole_label = command_chrome(&mut None, &block, &context()).0.label.clone();
        assert!(!whole_label.contains(COMMAND_CUT_LABEL), "{whole_label}");
        block.truncated.command = true;
        assert_eq!(
            offered(&block, &collapsible),
            [
                BlockAction::ToggleCollapse,
                BlockAction::CopyOutput,
                BlockAction::Bookmark,
                BlockAction::Export
            ]
        );
        // The header says so in its accessible label (WP M1-22).
        let (cut, _) = command_chrome(&mut None, &block, &context());
        assert!(cut.label.contains(COMMAND_CUT_LABEL), "{}", cut.label);
    }

    #[test]
    fn an_error_block_follows_the_kind_id() {
        let mut block = command_block();
        block.kind = None;
        block.kind_id = Cow::Borrowed("console.chart");
        let mut kept = None;
        let (first, reused) = error_chrome(&mut kept, &block, None);
        assert!(!reused);
        assert_eq!(first.title, "Unsupported content · console.chart");
        assert!(first.text.is_empty() && first.spoken_text.is_none());
        let (second, reused) = error_chrome(&mut kept, &block, None);
        assert!(reused && Arc::ptr_eq(&first, &second));

        block.kind_id = Cow::Borrowed("console.plot");
        let (third, reused) = error_chrome(&mut kept, &block, None);
        assert!(!reused);
        assert_eq!(third.title, "Unsupported content · console.plot");
        // A header kept for the block is not an error block.
        command_chrome(&mut kept, &block, &context());
        assert!(!error_chrome(&mut kept, &block, None).1);
    }

    /// Contract C-1.5, spec §8.2: the error block shows the block's fallback text, follows it
    /// when it changes without the revision, and shows nothing that reorders or hides text
    /// (spec §13.2).
    #[test]
    fn an_error_block_shows_the_fallback_text_without_hidden_controls() {
        let mut block = command_block();
        block.kind = None;
        block.kind_id = Cow::Borrowed("console.chart");
        let mut kept = None;
        let (shown, reused) = error_chrome(&mut kept, &block, Some("Revenue: 12\nCost: 7"));
        assert!(!reused);
        assert_eq!(shown.text.lines, ["Revenue: 12", "Cost: 7"]);
        assert_eq!(shown.spoken_text.as_deref(), Some("Revenue: 12\nCost: 7"));
        let (again, reused) = error_chrome(&mut kept, &block, Some("Revenue: 12\nCost: 7"));
        assert!(reused && Arc::ptr_eq(&shown, &again));
        let (changed, reused) = error_chrome(&mut kept, &block, Some("Revenue: 13"));
        assert!(!reused, "the text changed without the revision");
        assert_eq!(changed.text.lines, ["Revenue: 13"]);
        let (gone, _) = error_chrome(&mut kept, &block, None);
        assert!(gone.text.is_empty());

        // Bidi overrides and isolates, marks, invisible separators and controls are taken
        // out before the text is shown: "txt.exe" stays "txt.exe", nothing hides.
        let hostile = "invoice\u{202E}exe.txt\u{202C} a\u{2066}b\u{2069}c \u{200B}\u{2060}\u{FEFF}\
                       x\u{200E}\u{200F}\u{061C}y\u{00AD}z\u{1B}[31m\u{7}\u{85}";
        let (clean, _) = error_chrome(&mut kept, &block, Some(hostile));
        assert_eq!(clean.text.lines, ["invoiceexe.txt abc xyz[31m"]);
        // Joiners stay: they belong to the text.
        assert_eq!(
            visible_fallback_text("👩\u{200D}💻 a\u{200C}b\tc"),
            "👩\u{200D}💻 a\u{200C}b\tc"
        );
        for c in ['\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}'] {
            assert_eq!(visible_fallback_text(&format!("a{c}b")), "ab", "{c:?}");
        }
        for c in ['\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}'] {
            assert_eq!(visible_fallback_text(&format!("a{c}b")), "ab", "{c:?}");
        }
    }

    #[test]
    fn the_bytes_of_an_entry_count_its_snapshots_and_its_content() {
        let mut cache = BlockCache::new(BlockId::new());
        assert_eq!(cache.bytes(), 0);
        let block = command_block();
        let (content, _) = command_chrome(&mut cache.content, &block, &context());
        let text = cache.bytes();
        assert!(text >= content.label.len() + "cargo test".len(), "{text} bytes");

        let a = row("some output");
        let mut revision = 0;
        cache.head.update(&region(1, 0..1, &[(0, &a)]), &mut revision);
        assert!(cache.bytes() >= text + "some output".len());
    }
}
