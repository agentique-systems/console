//! One frame of a [`SessionView`]: the pane's size, the document model's plan, and the
//! elements that show it (spec §5.6, §7.2).
//!
//! # One frame, one plan
//!
//! [`SessionView::build_frame`] runs once per draw, with the pane's bounds:
//!
//! 1. The size: cell metrics and bounds give `cols × rows`; a size that two frames in a row
//!    computed is applied to the model and sent to the daemon, once
//!    ([`SizeSettle`](super::geometry::SizeSettle)).
//! 2. The plan: `DocumentView::frame(now, overdraw)`, once. Its requests go to the transport.
//! 3. The blocks of the plan, top to bottom: the header (laid out, so that its height is
//!    known before the rows are placed), the rows through the grid painter, placeholders of
//!    the same height for rows that are not in memory.
//! 4. The heights that differ from the plan's are reported to the model; the next frame's
//!    plan has them.
//!
//! Nothing here walks the document: the work is proportional to the blocks and rows of the
//! plan (spec §14.3 Spike B).

use std::cell::Cell;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use console_domain::{
    BlockId, BlockKind, BlockLifecycle, CommandMeta, ExecEnv, ExitInfo, Timestamp, Trust,
};
use console_render::document::{BlockView, RowData, SyncState, ViewLimits, VisibleRows};
use console_render::{LayoutKey, collapsed_rows};
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, Context, Pixels, SharedString, Size, Window, div,
    point, prelude::*, px, size,
};

use super::cache::{
    BlockCache, GridSlot, HeaderContext, Refresh, Region, command_chrome, error_chrome,
};
use super::chrome::{
    ALT_SCREEN_LABEL, GENERIC_LINE_HEIGHT, ROWS_LABEL, StatusKind, block_notes, chrome_box,
    generic_line, jump_button, jump_id, preedit_element, preedit_id, status_id, status_line,
    sync_text, trust_status_id, verification_lost_text,
};
use super::convert::CursorLook;
use super::element::{BuiltFrame, Piece};
use super::geometry::{Parts, Shape, SizeStep, Units, live_screen, offset, shows};
use super::options::SessionViewStats;
use super::transport::SessionRequest;
use super::view::{BLINK_INTERVAL, MIN_WAKEUP_DELAY, PREMEASURE_PER_FRAME, SessionView, Wakeup};
use crate::blocks::{
    BlockAction, CommandHeaderModel, ErrorContent, HeaderContent, collapsed_notice, command_header,
    command_header_from, error_block, error_block_from,
};
use crate::terminal::{
    CellMetrics, GridCache, GridOptions, GridSnapshot, TerminalTheme, grid_size_for, terminal_grid,
};

/// The most frames in a row that may each ask for another one **to correct a height**.
/// Corrections converge in one or two frames; the bound keeps a disagreement between this
/// code and the model from drawing forever (spec §2.4 M-07).
///
/// A frame that asks for one more to confirm a size, or to go on with first height
/// estimates, is not counted: a size needs exactly one confirming frame, and the list of
/// estimates gets shorter with every frame.
const MAX_FRAME_STREAK: u32 = 8;

/// Why a frame wants another one.
#[derive(Debug, Clone, Copy, Default)]
struct Wants {
    /// A size was seen for the first time and has to be confirmed, or blocks still wait for
    /// their first height estimate. Finite by construction; never capped.
    progress: bool,
    /// A height the frame laid out differs from the plan's. Capped by [`MAX_FRAME_STREAK`].
    correction: bool,
}

/// The size of the pane in cells, with what the model's layout depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PaneSize {
    pub cols: u16,
    pub rows: u16,
    /// The row height in layout units.
    pub row: u64,
    /// Identifies font, font size, scale factor and cell metrics.
    pub metrics_key: u64,
}

/// The layout the model was given: a settled [`PaneSize`] and the metrics it was computed
/// with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Layout {
    pub size: PaneSize,
    pub metrics: CellMetrics,
    pub units: Units,
}

/// Heights measured once per layout, in layout units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Probes {
    /// A command header with one line of command text: the estimate for a header that was
    /// never laid out.
    pub header: u64,
    /// An error block without fallback text.
    pub error: u64,
    /// The box of the collapsed-rows notice; at least one row.
    pub notice: u64,
    /// The box of a generic-output header.
    pub generic: u64,
}

/// The rows of one terminal region as the last frame showed them.
#[derive(Debug, Clone)]
pub struct FrameRows {
    /// The block row the snapshot starts at.
    pub first_row: u64,
    /// Top edge of the first row, relative to the pane's top edge.
    pub top: Pixels,
    /// What the grid painter was given. Rows that were not in memory are placeholders
    /// ([`PLACEHOLDER_MARK`](super::PLACEHOLDER_MARK)).
    pub snapshot: Arc<GridSnapshot>,
    /// How many rows of the snapshot are placeholders.
    pub missing: usize,
}

/// One block of the last frame.
#[derive(Debug, Clone)]
pub struct FrameBlock {
    /// The block.
    pub id: BlockId,
    /// Its parent, for example the command of an output region.
    pub parent: Option<BlockId>,
    /// Top edge of the block, relative to the pane's top edge; negative when the block
    /// starts above it.
    pub top: Pixels,
    /// Height of the block as it was laid out.
    pub height: Pixels,
    /// The content of the command header, when the header was on screen.
    pub header: Option<Arc<HeaderContent>>,
    /// The content of the error block shown for a kind this build cannot render, when it
    /// was on screen.
    pub error: Option<Arc<ErrorContent>>,
    /// The notes under the header ([`block_notes`](super::block_notes)), when the header or
    /// error block was on screen.
    pub notes: Vec<&'static str>,
    /// The rows on screen: every row of the block that is, or the head preview of a
    /// collapsed block.
    pub rows: Option<FrameRows>,
    /// The tail preview of a collapsed block, when it is on screen.
    pub tail: Option<FrameRows>,
    /// `Some` when the block is shown collapsed: how many rows the notice stands for.
    pub hidden_rows: Option<u64>,
}

/// What the last frame showed ([`SessionView::last_frame`]).
#[derive(Debug, Clone, Default)]
pub struct FrameRecord {
    /// The blocks of the plan that reach into the pane, top to bottom. Empty while the alt
    /// screen is shown.
    pub blocks: Vec<FrameBlock>,
    /// The alt screen, while a full-screen program runs (spec §5.7).
    pub alt_screen: Option<Arc<GridSnapshot>>,
    /// The text of the status line, when the view is not in step with the daemon.
    pub status: Option<SharedString>,
    /// The text of the line that says the session lost its verified channel, while the
    /// document model says so ([`verification_lost_text`](super::verification_lost_text)).
    pub verification_lost: Option<SharedString>,
    /// Whether the "jump to bottom" control was shown.
    pub jump_to_bottom: bool,
    /// The settled size of the pane in cells; `None` for a hidden pane or before a size has
    /// settled.
    pub size: Option<(u16, u16)>,
}

/// A height to report to the model after the plan is dropped.
struct Report {
    block: BlockId,
    revision: u64,
    height: u64,
    /// The header height the block was given without a layout. When the viewport is
    /// anchored inside the block, the scroll position moves by as much, so that the rows on
    /// screen stay where they are.
    compensate: u64,
}

/// What kind of chrome a block has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChromeKind {
    /// Rows only: a prompt, or the output region of a command.
    None,
    /// The thin line of a generic-output block.
    Line,
    /// A command header.
    Command,
    /// The error block of a kind this build cannot render, or of an unreadable block.
    Error,
}

fn chrome_kind(block: &BlockView) -> ChromeKind {
    if block.unreadable {
        return ChromeKind::Error;
    }
    match block.kind {
        Some(BlockKind::Prompt | BlockKind::TerminalOutput) => ChromeKind::None,
        Some(BlockKind::GenericOutput) => ChromeKind::Line,
        Some(BlockKind::Command) => ChromeKind::Command,
        // Rich kinds have no renderer in this build, and an unknown kind never has one:
        // both are shown as what they are (spec §8.2).
        Some(BlockKind::Text | BlockKind::Image | BlockKind::Table | BlockKind::Error) | None => {
            ChromeKind::Error
        }
    }
}

/// `y + distance`, saturating.
fn below(y: i64, distance: u64) -> i64 {
    y.saturating_add(i64::try_from(distance).unwrap_or(i64::MAX))
}

/// The space of an element that is as wide as the pane and as tall as its content.
fn full_width(width: Pixels) -> Size<AvailableSpace> {
    size(AvailableSpace::Definite(width), AvailableSpace::MinContent)
}

/// What every terminal region of a frame is painted with.
struct GridContext<'a> {
    theme: &'a Arc<TerminalTheme>,
    font: &'a gpui::Font,
    font_size: Pixels,
    layout: Layout,
    width: Pixels,
    viewport: u64,
    epoch: u64,
    look: CursorLook,
}

/// Where the terminal cursor is in the pane.
#[derive(Debug, Clone, Copy)]
struct CursorSpot {
    col: u16,
    /// Offset of the cursor's row from the pane's top edge, in layout units.
    top: i64,
    /// The program shows the cursor (DECTCEM); a blink does not change this.
    shown: bool,
}

/// The program's live screen as this frame shows it: the cell grid the terminal's mouse
/// reports name (spec §5.7). The alt screen, or the last rows of the active block
/// ([`live_screen`]).
#[derive(Debug, Clone, Copy)]
struct LiveScreen {
    /// Top edge of the screen's first row, relative to the pane's top edge, in layout units;
    /// negative when the screen starts above the pane.
    top: i64,
    cols: u16,
    rows: u16,
    /// The cursor's cell in the screen, when the screen has a cursor.
    cursor: Option<(u16, u16)>,
}

/// **The hook for mouse reports outside the alt screen** (STATUS F-63): the block row at
/// which the program's live screen starts inside `block`, as the daemon knows it.
///
/// Always `None` today: the protocol's cursor does not carry the row, and the view cannot
/// derive it ([`live_screen`]). Without it the block list has no screen for the mouse, and a
/// mouse mode reports nothing outside the alt screen. When `CursorData` carries the row
/// (contract change F-63), return it here; everything after this call is in place.
fn screen_first_row(block: &BlockView) -> Option<u64> {
    let _ = block;
    None
}

/// A terminal region placed in the pane.
struct PlacedGrid {
    element: AnyElement,
    snapshot: Arc<GridSnapshot>,
    missing: usize,
    /// The cursor, when its row is in the region.
    cursor: Option<CursorSpot>,
}

/// Where the building of terminal regions is counted.
struct Sinks<'a> {
    next_snapshot: &'a mut u64,
    stats: &'a mut SessionViewStats,
    painted: &'a mut Vec<GridCache>,
}

impl GridContext<'_> {
    /// The element of `region` with its first row `top` units below the pane's top edge, or
    /// `None` when no row of it shows.
    fn place(
        &self,
        slot: &mut GridSlot,
        region: &Region<'_>,
        top: i64,
        label: &'static str,
        sinks: Sinks<'_>,
    ) -> Option<PlacedGrid> {
        let Sinks { next_snapshot, stats, painted } = sinks;
        let rows = region.rows.end.saturating_sub(region.rows.start);
        if !shows(top, rows.saturating_mul(self.layout.size.row), self.viewport) {
            return None;
        }
        let (snapshot, refresh) = slot.update(region, next_snapshot);
        match refresh {
            Refresh::Reused | Refresh::CursorOnly => stats.snapshots_reused += 1,
            Refresh::Built(rows) => {
                stats.snapshots_built += 1;
                stats.last_rows_converted += rows as u64;
            }
        }
        painted.push(slot.cache.clone());
        let selector = slot.id.clone();
        let grid = terminal_grid(
            Arc::clone(&snapshot),
            Arc::clone(self.theme),
            GridOptions {
                id: slot.id.clone(),
                label: label.into(),
                font: self.font.clone(),
                font_size: self.font_size,
                metrics: self.layout.metrics,
                first_row: 0,
                cache: slot.cache.clone(),
            },
        );
        let element = div()
            .absolute()
            .left_0()
            .top(self.layout.units.to_px(top))
            .w(self.width)
            .debug_selector(move || selector.to_string())
            .child(grid)
            .into_any_element();
        // Where the cursor is, whether or not this frame draws it: it may be in the "off"
        // phase of a blink, or hidden by the program.
        let cursor = snapshot.cursor.map(|cursor| CursorSpot {
            col: cursor.col,
            top: below(top, (cursor.row as u64).saturating_mul(self.layout.size.row)),
            shown: region.cursor.is_some_and(|cursor| cursor.visible),
        });
        Some(PlacedGrid { element, snapshot, missing: slot.missing, cursor })
    }
}

/// True when the model shows `block` collapsed unless the user expanded it (spec §4.6): a
/// closed block above the limit, with rows left to hide. Only for such a block does the
/// collapse toggle do anything.
fn model_collapses(block: &BlockView, limits: &ViewLimits) -> bool {
    block.lifecycle.is_closed()
        && collapsed_rows(
            block.row_count,
            limits.collapse_limit_rows,
            limits.collapse_head_rows,
            limits.collapse_tail_rows,
        )
        .is_some_and(|(head, tail)| head.end < tail.start)
}

/// Rows of a block that are in memory, with their row numbers, ascending.
type Loaded<'plan, 'rows> = &'plan [(u64, &'rows RowData)];

/// The rows of `loaded` that lie in the head range of a block (rows before `head_end`) and
/// those of its tail preview.
fn split_loaded<'plan, 'rows>(
    loaded: Loaded<'plan, 'rows>,
    head_end: u64,
) -> (Loaded<'plan, 'rows>, Loaded<'plan, 'rows>) {
    loaded.split_at(loaded.partition_point(|(row, _)| *row < head_end))
}

impl SessionView {
    /// Cell metrics of the terminal font at the window's scale factor (spec §7.2 "DPI":
    /// recomputed per scale).
    fn cell_metrics(&mut self, window: &mut Window) -> CellMetrics {
        let scale = window.scale_factor();
        match self.metrics {
            Some((measured_at, metrics)) if measured_at == scale => metrics,
            _ => {
                let metrics = CellMetrics::measure(&self.font, self.font_size, window);
                self.metrics = Some((scale, metrics));
                metrics
            }
        }
    }

    /// The size of a pane of `bounds` in cells; `None` for a pane that is hidden or smaller
    /// than one cell, which shows nothing and sends nothing.
    fn pane_size(
        &self,
        bounds: Size<Pixels>,
        metrics: &CellMetrics,
        units: Units,
    ) -> Option<PaneSize> {
        let fits = bounds.width >= metrics.cell_width && bounds.height >= metrics.line_height;
        if !fits || !(metrics.cell_width > px(0.) && metrics.line_height > px(0.)) {
            return None;
        }
        // Never zero in either direction (`grid_size_for`).
        let (cols, rows) = grid_size_for(bounds, metrics);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.font.hash(&mut hasher);
        for value in [self.font_size, metrics.cell_width, metrics.line_height, metrics.baseline] {
            f32::from(value).to_bits().hash(&mut hasher);
        }
        Some(PaneSize {
            cols,
            rows,
            row: units.round(metrics.line_height).max(1),
            metrics_key: hasher.finish(),
        })
    }

    /// Applies a settled size: the model gets the width and row height, and the daemon one
    /// `Resize` (spec §5.5 item 6). The input element gets its grid with every frame.
    fn apply_size(&mut self, pane: PaneSize, metrics: CellMetrics, units: Units, cx: &App) {
        let relayout = self.layout.is_none_or(|old| {
            (old.size.cols, old.size.row, old.size.metrics_key)
                != (pane.cols, pane.row, pane.metrics_key)
        });
        if relayout {
            let key = LayoutKey { width_cols: u32::from(pane.cols), metrics: pane.metrics_key };
            self.doc.set_layout(u32::from(pane.cols), pane.row, key);
            self.epoch = self.epoch.wrapping_add(1);
            self.probes = None;
        }
        self.layout = Some(Layout { size: pane, metrics, units });
        if self.sent_size != Some((pane.cols, pane.rows)) {
            self.sent_size = Some((pane.cols, pane.rows));
            self.shared.send(SessionRequest::Resize { cols: pane.cols, rows: pane.rows }, cx);
        }
    }

    /// The heights that are measured once per layout: an ordinary command header, an error
    /// block, and the collapsed-rows notice, laid out in a pane of `pane` and thrown away.
    fn probes(
        &mut self,
        layout: Layout,
        pane: Size<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Probes {
        if let Some(probes) = self.probes {
            return probes;
        }
        let Size { width, height } = pane;
        let units = layout.units;
        let theme = &self.block_theme;
        let block = BlockId::new();
        let model = CommandHeaderModel {
            block,
            meta: CommandMeta {
                command: Some("x".to_owned()),
                cwd: None,
                started_at: Some(Timestamp(0)),
                ended_at: Some(Timestamp(0)),
                exit: Some(ExitInfo::Code(0)),
            },
            lifecycle: BlockLifecycle::Finished,
            trust: Trust::Verified,
            exec_env: ExecEnv::Host,
            now: Timestamp(0),
            collapsed: false,
            total_rows: 0,
        };
        let mut measure = |element: AnyElement| {
            let mut element =
                div().w(width).max_h(height).overflow_hidden().child(element).into_any_element();
            units.ceil(element.layout_as_root(full_width(width), window, cx).height).max(1)
        };
        let header = measure(command_header(&model, theme, |_, _, _, _| {}).into_any_element());
        let error = measure(error_block(block, "console.unknown", "", theme).into_any_element());
        let notice = measure(collapsed_notice(block, 1, theme, |_, _, _, _| {}).into_any_element());
        let probes = Probes {
            header,
            error,
            notice: notice.max(layout.size.row),
            generic: units.ceil(GENERIC_LINE_HEIGHT).max(1),
        };
        self.probes = Some(probes);
        probes
    }

    /// Gives blocks that arrived since the last frame their first height estimate.
    ///
    /// The model estimates a block that was never laid out as its rows alone. A header-only
    /// block (a command whose output is a block of its own, a command without output) then
    /// has no height, is never part of a plan, and would never be laid out; and a new block
    /// with rows would grow by its header one frame after it appeared. So a block that has
    /// a header and no chrome in the model yet is given the height of an ordinary header.
    /// Returns true when blocks are left for the next frame.
    fn premeasure(&mut self, probes: Probes, parts: Parts) -> bool {
        let from = self.premeasure.len().saturating_sub(PREMEASURE_PER_FRAME);
        // The newest blocks first: they are the ones a pane that follows output shows.
        for block in self.premeasure.drain(from..) {
            let Some(view) = self.doc.block(block) else { continue };
            let default = match chrome_kind(view) {
                ChromeKind::Command => probes.header,
                ChromeKind::Error => probes.error,
                ChromeKind::None | ChromeKind::Line => continue,
            };
            let shape = Shape { row_count: view.row_count, hidden: self.doc.hidden_rows(block) };
            let revision = view.revision;
            if let Some((height, false)) = self.doc.index().height_of(block)
                && shape.header_in(height, parts) == 0
            {
                self.doc.set_measured(block, revision, shape.height(default, parts));
            }
        }
        !self.premeasure.is_empty()
    }

    /// Builds the frame for a pane of `bounds`. Called once per draw, from the element's
    /// prepaint.
    pub(super) fn build_frame(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> BuiltFrame {
        self.stats.draws += 1;
        self.record = FrameRecord {
            blocks: std::mem::take(&mut self.record.blocks),
            ..FrameRecord::default()
        };
        self.record.blocks.clear();
        self.painted.clear();
        self.focus_within = self.root_focus.contains_focused(window, cx);
        let mut built = BuiltFrame::default();
        let mut wants = Wants::default();

        // 1. The size.
        let metrics = self.cell_metrics(window);
        let units = Units::new(window.scale_factor());
        let seen = self.pane_size(bounds.size, &metrics, units);
        match (self.size.observe(seen), seen) {
            (SizeStep::Settled { changed: true }, Some(pane)) => {
                self.apply_size(pane, metrics, units, cx);
            }
            (SizeStep::Settling, _) => wants.progress = true,
            (SizeStep::Hidden, _) => {
                // Nothing is on screen: nothing blinks, and nothing is asked for.
                self.blink = None;
                self.blink_on = true;
                return built;
            }
            (SizeStep::Settled { .. }, _) => {}
        }
        // Until a size has settled the model has no width: nothing is asked of the daemon.
        let Some(layout) = self.layout else { return self.finish(built, wants) };
        self.record.size = Some((layout.size.cols, layout.size.rows));
        let units = layout.units;
        let row = layout.size.row;
        let width = bounds.size.width;
        let viewport = units.floor(bounds.size.height);

        // 2. The plan.
        self.doc.reset_block_visits();
        self.doc.index().reset_node_visits();
        self.doc.set_viewport_height(viewport);
        if self.shared.typed.replace(false) && self.doc.alt_screen().is_none() {
            // Input went to the session while the pane showed older output: back to the
            // newest, where the echo will be (spec §7.2).
            self.doc.scroll_to_end();
        }
        let limits = *self.doc.limits();
        let probes = self.probes(layout, bounds.size, window, cx);
        let parts = Parts { row, notice: probes.notice };
        wants.progress |= self.premeasure(probes, parts);

        let now = self.now(cx);
        let wall_clock = self.wall_clock(now);
        let focused = self.input.focus_handle().is_focused(window) && window.is_window_active();
        let grids = GridContext {
            theme: &self.terminal_theme,
            font: &self.font,
            font_size: self.font_size,
            layout,
            width,
            viewport,
            epoch: self.epoch,
            look: CursorLook { focused, blink_on: self.blink_on },
        };
        let on_action = {
            let view = cx.weak_entity();
            move |block: BlockId, action: BlockAction, _: &mut Window, cx: &mut App| {
                view.update(cx, |view, cx| view.on_block_action(block, action, cx)).ok();
            }
        };
        let overdraw = (viewport / 2).max(self.max_chrome.saturating_add(row));
        self.frame_no += 1;
        self.stats.frames += 1;
        self.stats.last_chrome_built = 0;
        self.stats.last_rows_converted = 0;

        let mut rows_layer: Vec<AnyElement> = Vec::new();
        let mut chrome: Vec<Piece> = Vec::new();
        let mut reports: Vec<Report> = Vec::new();
        // The cursor, when its row is on screen.
        let mut cursor_at: Option<CursorSpot> = None;
        // The program's screen, when a row of it is in the plan.
        let mut screen: Option<LiveScreen> = None;
        let mut max_chrome = 0;

        let mut plan = self.doc.frame(now, overdraw);
        let requests = std::mem::take(&mut plan.requests);
        self.stats.last_blocks_planned = plan.visible.len() as u64;

        if let Some(alt) = plan.alt_screen {
            // 3a. The alt screen replaces the list (spec §5.7): at the PTY's size, never
            // reflowed, clipped to the pane. Only the rows that reach into the pane are read.
            let shown = u64::from(alt.rows).min(viewport.div_ceil(row));
            let loaded: Vec<(u64, &RowData)> = alt
                .grid
                .iter()
                .take(shown as usize)
                .enumerate()
                .map(|(index, row)| (index as u64, row))
                .collect();
            // A column more than the pane has: nothing beyond the pane is converted.
            let cols =
                u16::try_from(alt.cols).unwrap_or(u16::MAX).min(layout.size.cols.saturating_add(1));
            let region = Region {
                revision: self.alt_epoch,
                epoch: grids.epoch,
                rows: 0..shown,
                loaded: &loaded,
                cursor: alt.cursor,
                look: grids.look,
                cols,
            };
            if let Some(placed) = grids.place(
                &mut self.alt,
                &region,
                0,
                ALT_SCREEN_LABEL,
                Sinks {
                    next_snapshot: &mut self.next_snapshot,
                    stats: &mut self.stats,
                    painted: &mut self.painted,
                },
            ) {
                cursor_at = placed.cursor;
                self.record.alt_screen = Some(Arc::clone(&placed.snapshot));
                rows_layer.push(placed.element);
                screen = Some(LiveScreen {
                    top: 0,
                    cols: u16::try_from(alt.cols).unwrap_or(u16::MAX),
                    rows: u16::try_from(alt.rows).unwrap_or(u16::MAX),
                    cursor: alt.cursor.and_then(|cursor| {
                        Some((u16::try_from(cursor.col).ok()?, u16::try_from(cursor.row).ok()?))
                    }),
                });
            }
        } else {
            // 3b. The blocks, top to bottom from where the plan puts the first one. A block
            // whose header turns out taller or shorter than the plan assumed pushes the
            // blocks below it for this one frame; the report below corrects the plan.
            let mut y = plan.visible.first().map_or(0, |first| offset(first.top, plan.top_offset));
            for (index, visible) in plan.visible.iter().enumerate() {
                let VisibleRows { block, .. } = visible;
                let kind = chrome_kind(block);
                let shape = Shape { row_count: block.row_count, hidden: visible.hidden.clone() };
                let cache =
                    self.blocks.entry(block.id).or_insert_with(|| BlockCache::new(block.id));
                cache.seen = self.frame_no;
                cache.bring_to(block.revision, self.epoch);

                // The header height: measured, or what the model's height leaves for it, or
                // nothing yet for a header that was never laid out.
                let in_model = shape.header_in(visible.height, parts);
                let default = match kind {
                    ChromeKind::Command => probes.header,
                    ChromeKind::Error => probes.error,
                    ChromeKind::None | ChromeKind::Line => 0,
                };
                let known = match kind {
                    ChromeKind::None => Some(0),
                    ChromeKind::Line => Some(probes.generic),
                    ChromeKind::Command | ChromeKind::Error => {
                        cache.header.or((in_model > 0).then_some(in_model))
                    }
                };
                let mut header = known.unwrap_or(0);
                let mut record = FrameBlock {
                    id: block.id,
                    parent: block.parent,
                    top: units.to_px(y),
                    height: px(0.),
                    header: None,
                    error: None,
                    notes: Vec::new(),
                    rows: None,
                    tail: None,
                    hidden_rows: visible
                        .hidden
                        .as_ref()
                        .map(|hidden| hidden.end.saturating_sub(hidden.start)),
                };

                // The chrome is built only where it shows: a header that is merely in the
                // overdraw would keep its timer running (STATUS F-43). A header that was
                // never laid out belongs above the rows the model has for its block: when
                // those rows start above the pane, so does the header.
                let starts_above = visible.top < plan.top_offset;
                let header_shows = match known {
                    Some(height) => shows(y, height, viewport),
                    None => !starts_above && shows(y, default, viewport),
                };
                if header_shows {
                    let origin = bounds.origin + point(px(0.), units.to_px(y));
                    let mut chrome_body: Option<AnyElement> = None;
                    match kind {
                        ChromeKind::None => {}
                        ChromeKind::Line => chrome.push(Piece {
                            element: generic_line(
                                width,
                                units.to_px(below(0, probes.generic)),
                                &self.block_theme,
                            )
                            .into_any_element(),
                            origin,
                            space: Some(full_width(width)),
                        }),
                        ChromeKind::Command => {
                            // A command's output may be the block that follows it: the
                            // header then shows that block's collapsed state and rows.
                            let output = plan
                                .visible
                                .get(index + 1)
                                .filter(|next| next.block.parent == Some(block.id))
                                .filter(|_| visible.hidden.is_none());
                            let shown = output.unwrap_or(visible);
                            let context = HeaderContext {
                                exec_env: &self.exec_env,
                                wall_clock,
                                collapsed: shown.hidden.is_some(),
                                total_rows: shown.block.row_count,
                                collapsible: shown.hidden.is_some()
                                    || model_collapses(shown.block, &limits),
                            };
                            let (content, kept) =
                                command_chrome(&mut cache.content, block, &context);
                            self.stats.count_content(kept);
                            record.header = Some(Arc::clone(&content));
                            record.notes = block_notes(block);
                            chrome_body = Some(
                                command_header_from(
                                    block.id,
                                    content,
                                    &self.block_theme,
                                    on_action.clone(),
                                )
                                .into_any_element(),
                            );
                        }
                        ChromeKind::Error => {
                            let (content, kept) = error_chrome(&mut cache.content, block);
                            self.stats.count_content(kept);
                            chrome_body = Some(
                                error_block_from(block.id, &content, &self.block_theme)
                                    .into_any_element(),
                            );
                            record.error = Some(content);
                            record.notes = block_notes(block);
                        }
                    }
                    if let Some(body) = chrome_body {
                        {
                            let notes = &record.notes;
                            let theme = &self.block_theme;
                            let mut element = chrome_box(block.id, body, notes, theme, bounds.size)
                                .into_any_element();
                            let laid_out = element.layout_as_root(full_width(width), window, cx);
                            header = units.ceil(laid_out.height).max(1);
                            cache.header = Some(header);
                            self.stats.last_chrome_built += 1;
                            chrome.push(Piece { element, origin, space: None });
                        }
                    }
                }

                let total = shape.height(header, parts);
                if known.is_none() && header == 0 {
                    // Never laid out, and its header is not on screen: the block is drawn
                    // as the plan has it, and then given an ordinary header's height.
                    reports.push(Report {
                        block: block.id,
                        revision: block.revision,
                        height: shape.height(default, parts),
                        compensate: default,
                    });
                    wants.correction = true;
                } else if !visible.measured || visible.height != total {
                    reports.push(Report {
                        block: block.id,
                        revision: block.revision,
                        height: total,
                        compensate: 0,
                    });
                    wants.correction |= visible.height != total;
                }
                max_chrome =
                    max_chrome.max(total.saturating_sub(shape.model_rows().saturating_mul(row)));

                // The rows: the plan's ranges, which the overdraw makes a superset of what
                // shows; the painter shapes only the rows inside the pane.
                let (head_loaded, tail_loaded) = split_loaded(&visible.loaded, visible.rows.end);
                if !visible.rows.is_empty() {
                    let top = below(y, shape.head_row_top(header, parts, visible.rows.start));
                    let region = Region {
                        revision: block.revision,
                        epoch: grids.epoch,
                        rows: visible.rows.clone(),
                        loaded: head_loaded,
                        cursor: block.cursor,
                        look: grids.look,
                        cols: layout.size.cols,
                    };
                    if let Some(placed) = grids.place(
                        &mut cache.head,
                        &region,
                        top,
                        ROWS_LABEL,
                        Sinks {
                            next_snapshot: &mut self.next_snapshot,
                            stats: &mut self.stats,
                            painted: &mut self.painted,
                        },
                    ) {
                        cursor_at = placed.cursor.or(cursor_at);
                        record.rows = Some(FrameRows {
                            first_row: visible.rows.start,
                            top: units.to_px(top),
                            snapshot: placed.snapshot,
                            missing: placed.missing,
                        });
                        rows_layer.push(placed.element);
                        // The block that holds the cursor ends with the program's screen,
                        // where the daemon says it starts. A closed block, or one shown
                        // collapsed, has none.
                        if let Some(cursor) = block.cursor
                            && !block.lifecycle.is_closed()
                            && visible.hidden.is_none()
                            && let Some(first) = screen_first_row(block)
                            && let Some(live) =
                                live_screen(block.row_count, first, cursor.row, layout.size.rows)
                        {
                            let rows_down = offset(live.start, visible.rows.start);
                            let row_units = i64::try_from(row).unwrap_or(i64::MAX);
                            screen = Some(LiveScreen {
                                top: top.saturating_add(rows_down.saturating_mul(row_units)),
                                cols: layout.size.cols,
                                // At most the screen's rows (`live_screen`).
                                rows: u16::try_from(live.end - live.start).unwrap_or(u16::MAX),
                                cursor: u16::try_from(cursor.col)
                                    .ok()
                                    .zip(u16::try_from(cursor.row.saturating_sub(live.start)).ok()),
                            });
                        }
                    }
                }
                if let Some(hidden) = &visible.hidden {
                    let top = below(y, shape.notice_top(header, parts));
                    if shows(top, parts.notice, viewport) {
                        let notice = collapsed_notice(
                            block.id,
                            hidden.end.saturating_sub(hidden.start),
                            &self.block_theme,
                            on_action.clone(),
                        );
                        let boxed = div()
                            .w(width)
                            .h(units.to_px(below(0, parts.notice)))
                            .flex()
                            .flex_col()
                            .justify_center()
                            .overflow_hidden()
                            .child(notice);
                        self.stats.last_chrome_built += 1;
                        chrome.push(Piece {
                            element: boxed.into_any_element(),
                            origin: bounds.origin + point(px(0.), units.to_px(top)),
                            space: Some(full_width(width)),
                        });
                    }
                }
                if !visible.tail_rows.is_empty() {
                    let top = below(y, shape.tail_row_top(header, parts, visible.tail_rows.start));
                    let region = Region {
                        revision: block.revision,
                        epoch: grids.epoch,
                        rows: visible.tail_rows.clone(),
                        loaded: tail_loaded,
                        cursor: block.cursor,
                        look: grids.look,
                        cols: layout.size.cols,
                    };
                    if let Some(placed) = grids.place(
                        &mut cache.tail,
                        &region,
                        top,
                        ROWS_LABEL,
                        Sinks {
                            next_snapshot: &mut self.next_snapshot,
                            stats: &mut self.stats,
                            painted: &mut self.painted,
                        },
                    ) {
                        cursor_at = placed.cursor.or(cursor_at);
                        record.tail = Some(FrameRows {
                            first_row: visible.tail_rows.start,
                            top: units.to_px(top),
                            snapshot: placed.snapshot,
                            missing: placed.missing,
                        });
                        rows_layer.push(placed.element);
                    }
                }

                record.height = units.to_px(below(0, total));
                if shows(y, total, viewport) {
                    self.record.blocks.push(record);
                }
                y = below(y, total);
            }
        }
        let alt_screen = plan.alt_screen.is_some();
        drop(plan);

        // The plan's requests, in its order (spec §6.5).
        for request in requests {
            self.shared.send(SessionRequest::Document(request), cx);
        }

        // 4. Heights back to the model.
        let (anchor, following) = {
            let viewport = self.doc.viewport();
            (viewport.anchor.block, viewport.follow_output)
        };
        let mut compensate: u64 = 0;
        for report in reports {
            self.doc.set_measured(report.block, report.revision, report.height);
            if !following && anchor == Some(report.block) {
                compensate = compensate.saturating_add(report.compensate);
            }
        }
        if compensate > 0 {
            // The rows the user is reading moved down inside their block by the header it
            // was just given: the viewport follows them.
            self.doc.scroll_by(i64::try_from(compensate).unwrap_or(i64::MAX));
        }
        if max_chrome.saturating_add(row) > overdraw {
            // A chrome taller than the overdraw: the plan may have left out rows under it.
            wants.correction = true;
        }
        self.max_chrome = max_chrome;
        self.stats.last_model_block_visits = self.doc.block_visits();
        self.stats.last_index_node_visits = self.doc.index().node_visits();
        self.stats.rows_converted += self.stats.last_rows_converted;
        self.stats.model_block_visits += self.stats.last_model_block_visits;
        self.stats.index_node_visits += self.stats.last_index_node_visits;

        // The caches follow the plan. While the alt screen is shown the list's caches wait
        // for its return.
        if !alt_screen {
            let frame_no = self.frame_no;
            self.blocks.retain(|_, cache| cache.seen == frame_no);
        }
        self.stats.cache_bytes =
            self.blocks.values().map(BlockCache::bytes).sum::<usize>() + self.alt.bytes;

        // 5. The pieces, in paint and tab order: the terminal with the rows, the chrome of
        // the blocks, then the view's own controls.
        let rows_layer = div().relative().w(width).h(bounds.size.height).children(rows_layer);
        built.pieces.push(Piece {
            element: self.input.element(rows_layer).into_any_element(),
            origin: bounds.origin,
            space: Some(size(
                AvailableSpace::Definite(width),
                AvailableSpace::Definite(bounds.size.height),
            )),
        });
        built.pieces.append(&mut chrome);

        // The mouse reports into the program's screen and nowhere else (spec §5.7): the alt
        // screen, or the active block's screen down the list once its first row is known
        // (`screen_first_row`; not yet). Closed blocks, chrome, and the gap below the screen
        // are the view's, in every mouse mode.
        let cell = size(layout.metrics.cell_width, layout.metrics.line_height);
        match screen {
            Some(live) => {
                self.input.set_grid(cell, live.cols, live.rows);
                self.input.set_grid_origin(Some(point(px(0.), units.to_px(live.top))));
            }
            None => self.input.set_grid_origin(None),
        }

        // The input method's window belongs to the cursor's cell; its preedit text is drawn
        // there (spec §7.4). The cell is counted from the screen's first cell, or from the
        // pane's top-left corner when no screen is in the plan.
        let cursor_cell = match screen {
            Some(live) => live.cursor,
            None => cursor_at.and_then(|spot| {
                let row = u16::try_from(u64::try_from(spot.top).ok()? / row).ok()?;
                Some((spot.col, row))
            }),
        };
        self.input.set_cursor_cell(cursor_cell);
        if let Some(composition) = self.input.composition() {
            let (col, top) = cursor_at.map_or((0, 0), |spot| (spot.col, spot.top));
            let x = layout.metrics.cell_width * f32::from(col.min(layout.size.cols));
            built.pieces.push(Piece {
                element: preedit_element(
                    &preedit_id(self.document),
                    &composition.text,
                    &self.terminal_theme,
                )
                .into_any_element(),
                origin: bounds.origin + point(x, units.to_px(top.max(0))),
                space: Some(size(AvailableSpace::MinContent, AvailableSpace::MinContent)),
            });
        }

        // The status lines, over the last good content: where the subscription stands (spec
        // §6.5 "Reliability"), and that the session lost its verified channel, with the
        // reason, for as long as the model says so (spec §5.2, contract C-1.3).
        let state = self.doc.sync_state();
        self.was_live |= state == SyncState::Live;
        let theme = &self.block_theme;
        let sync_line = sync_text(&state, self.was_live).map(|text| {
            let kind = match state {
                SyncState::Failed { .. } => StatusKind::Failed,
                _ => StatusKind::Waiting,
            };
            let line = status_line(&status_id(self.document), &text, kind, theme);
            self.record.status = Some(text.into());
            line
        });
        let trust_line = self.doc.verification_lost().map(|reason| {
            let text = verification_lost_text(reason);
            self.record.verification_lost = Some(text.into());
            status_line(&trust_status_id(self.document), text, StatusKind::Unverified, theme)
        });
        if sync_line.is_some() || trust_line.is_some() {
            built.pieces.push(Piece {
                element: div()
                    .w(width)
                    .flex()
                    .flex_col()
                    .children(sync_line)
                    .children(trust_line)
                    .into_any_element(),
                origin: bounds.origin,
                space: Some(full_width(width)),
            });
        }

        // "Jump to bottom", while the pane does not follow output (spec §7.2).
        if !alt_screen && !self.doc.viewport().follow_output {
            let view = cx.weak_entity();
            let mut button =
                jump_button(&jump_id(self.document), &self.block_theme, move |_, cx| {
                    view.update(cx, |view, cx| view.scroll_to_bottom(cx)).ok();
                })
                .into_any_element();
            let extent = button.layout_as_root(
                size(AvailableSpace::MinContent, AvailableSpace::MinContent),
                window,
                cx,
            );
            let margin = px(8.);
            let corner = point(
                (bounds.size.width - extent.width - margin).max(px(0.)),
                (bounds.size.height - extent.height - margin).max(px(0.)),
            );
            built.pieces.push(Piece {
                element: button,
                origin: bounds.origin + corner,
                space: None,
            });
            self.record.jump_to_bottom = true;
        }

        // 6. The timers: the model's wake-up, and the blink of a cursor that is on screen
        // while the terminal has the focus (spec §2.4 M-07). The running-time tick is the
        // header's own, and runs only while a running header was built above.
        let wakeup = self.doc.next_wakeup();
        self.arm_wakeup(wakeup, now, cx);
        // The cursor's row may be in a region of which only other rows reach into the pane.
        let cursor_shows =
            cursor_at.is_some_and(|spot| spot.shown && shows(spot.top, row, viewport));
        let blinks = self.cursor_blink && focused && cursor_shows && !cx.reduce_motion();
        self.set_blinking(blinks, cx);

        // Input sent from here on changes where the pane is only when it is scrolled up.
        self.shared.at_rest.set(alt_screen || self.doc.viewport().follow_output);

        self.finish(built, wants)
    }

    /// Decides whether the frame asks for another one, and bounds the frames that do so to
    /// correct a height ([`MAX_FRAME_STREAK`]).
    fn finish(&mut self, mut built: BuiltFrame, wants: Wants) -> BuiltFrame {
        let mut correction = wants.correction;
        if correction {
            self.frame_streak = self.frame_streak.saturating_add(1);
            if self.frame_streak > MAX_FRAME_STREAK {
                tracing::debug!(frames = self.frame_streak, "the layout does not settle");
                correction = false;
            }
        } else {
            self.frame_streak = 0;
        }
        built.wants_frame = wants.progress || correction;
        if built.wants_frame {
            self.stats.self_requested_frames += 1;
        }
        built
    }

    /// Arms the one timer for the model's `next_wakeup`, or cancels it.
    fn arm_wakeup(&mut self, due: Option<Duration>, now: Duration, cx: &mut Context<Self>) {
        let armed =
            self.wakeup.as_ref().filter(|wakeup| !wakeup.fired.get()).map(|wakeup| wakeup.due);
        if armed == due {
            return;
        }
        self.wakeup = due.map(|due| {
            self.stats.wakeups_armed += 1;
            let delay = due.saturating_sub(now).max(MIN_WAKEUP_DELAY);
            let fired = Rc::new(Cell::new(false));
            let timer = cx.spawn({
                let fired = Rc::clone(&fired);
                async move |view, cx| {
                    cx.background_executor().timer(delay).await;
                    fired.set(true);
                    // The view may be gone by now; then there is nothing to draw.
                    view.update(cx, |_, cx| cx.notify()).ok();
                }
            });
            Wakeup { due, fired, _timer: timer }
        });
    }

    /// Starts or stops the cursor's blink timer. A cursor that does not blink is drawn in
    /// its "on" phase and asks for no frame.
    fn set_blinking(&mut self, blinks: bool, cx: &mut Context<Self>) {
        if !blinks {
            self.blink = None;
            self.blink_on = true;
        } else if self.blink.is_none() {
            self.blink = Some(cx.spawn(async move |view, cx| {
                loop {
                    cx.background_executor().timer(BLINK_INTERVAL).await;
                    let alive = view.update(cx, |view, cx| {
                        view.blink_on = !view.blink_on;
                        cx.notify();
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            }));
        }
    }
}
