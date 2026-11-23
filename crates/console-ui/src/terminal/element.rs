//! The terminal grid element: paints a [`GridSnapshot`] on the cell grid (spec §8.2).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::accesskit;
use gpui::{
    A11ySubtreeBuilder, App, BorderStyle, Bounds, ContentMask, Element, ElementId, Font, FontStyle,
    FontWeight, GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, PaintQuad,
    Pixels, Point, Rgba, Role, ShapedLine, SharedString, StrikethroughStyle, Style, TextAlign,
    TextRun, UnderlineStyle, Window, fill, outline, point, px, relative, size,
};

use unicode_segmentation::UnicodeSegmentation as _;

use super::batch::{GridCluster, PaintRun, Placement, TextPaint, batch_row, clusters};
use super::metrics::CellMetrics;
use super::snapshot::{CursorShape, GridRow, GridSnapshot, region_text};
use super::theme::{TerminalTheme, resolve_color, resolve_colors};

/// How a terminal region is painted: identity, font, metrics, first row, and the shaping cache.
#[derive(Clone)]
pub struct GridOptions {
    /// Stable identifier of the region. It is the GPUI element id and the id exposed to
    /// assistive technology (UI Automation `AutomationId`, `AXIdentifier`, AT-SPI
    /// `AccessibleId`); it must be unique among the element's siblings (spec §8.5).
    pub id: SharedString,
    /// Accessible name of the region, for example "Terminal output" (spec §8.5).
    pub label: SharedString,
    /// The terminal font; see [`default_terminal_font`](super::default_terminal_font).
    pub font: Font,
    /// Font size in logical pixels.
    pub font_size: Pixels,
    /// Cell metrics measured for `font` at `font_size` in the window the element is in.
    pub metrics: CellMetrics,
    /// Index of the first snapshot row to paint; rows before it are skipped (spec §8.2
    /// "only visible rows inside large blocks"). The element is as tall as the rows from here.
    pub first_row: usize,
    /// The shaping cache of this region. Keep one per region, for as long as the region is
    /// shown, and pass a clone on every render.
    pub cache: GridCache,
}

/// Counters of a [`GridCache`], for tests and measurements.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GridStats {
    /// Rows that had to be shaped, since the cache was created.
    pub rows_shaped: u64,
    /// Rows that were painted from the cache without shaping.
    pub rows_reused: u64,
    /// Number of times the element was painted.
    pub paints: u64,
    /// The snapshot rows the last paint covered: the rows inside the visible bounds.
    pub last_painted_rows: Range<usize>,
    /// Time the last prepaint took: cache lookups, and shaping of the rows that changed.
    pub last_prepaint: Duration,
    /// Time the last paint took: emitting quads and glyphs into the GPUI scene.
    pub last_paint: Duration,
    /// Background rectangles the last paint emitted.
    pub last_background_quads: usize,
    /// Shaped pieces of text the last paint emitted: one per run of grid-safe text, one per
    /// cluster that is placed alone.
    pub last_text_pieces: usize,
    /// Times a run shaped with `force_width` had a glyph off its cell and was shaped again
    /// cluster by cluster, since the cache was created. Not zero means a fallback font is
    /// in play for characters the grid expects the terminal font to cover.
    pub regridded_runs: u64,
    /// Times the accessibility text of the region was built. It is built once per snapshot
    /// revision and first row, not once per frame.
    pub region_text_builds: u64,
}

/// The per-row cache of shaped text of one terminal region (spec §8.2: "glyph shaping … and
/// text runs are cached").
///
/// A row is looked up by its content (text, style runs), under one *context*: theme, font, font
/// size, cell metrics and grid width. So a row that did not change is not shaped again when
/// another row changes, when the cursor moves, or when the rows scroll by a line. A change of
/// the context discards everything. Rows that were not painted in the last two frames are
/// dropped, which bounds the cache by the number of visible rows.
///
/// The handle is cheap to clone; clones share one cache. It is not `Send`: it lives on the UI
/// thread with the view that owns the region.
#[derive(Clone, Default)]
pub struct GridCache(Rc<RefCell<CacheInner>>);

impl GridCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The counters of this cache.
    #[must_use]
    pub fn stats(&self) -> GridStats {
        self.0.borrow().stats.clone()
    }

    /// The accessibility text of `snapshot` from `first_row` on ([`region_text`], which is
    /// bounded) at the time `now`, built once per snapshot revision and first row, and while
    /// they keep changing at most once per [`A11Y_REFRESH_INTERVAL`] (the text of the last
    /// build meanwhile).
    fn region_text_at(&self, snapshot: &GridSnapshot, first_row: usize, now: Instant) -> Arc<str> {
        let mut cache = self.0.borrow_mut();
        if let Some(cached) = &cache.region_text {
            let current = cached.revision == snapshot.revision && cached.first_row == first_row;
            if current || now.saturating_duration_since(cached.built_at) < A11Y_REFRESH_INTERVAL {
                return Arc::clone(&cached.text);
            }
        }
        let text: Arc<str> = region_text(snapshot, first_row).into();
        cache.stats.region_text_builds += 1;
        cache.region_text = Some(CachedRegionText {
            revision: snapshot.revision,
            first_row,
            text: Arc::clone(&text),
            runs: None,
            built_at: now,
        });
        text
    }

    /// The accessibility text of `snapshot` from `first_row` on as text runs, one per line
    /// ([`text_runs`]), made with the text ([`Self::region_text_at`]): asked at the same `now`,
    /// the runs are always those of the value.
    fn region_runs_at(
        &self,
        snapshot: &GridSnapshot,
        first_row: usize,
        now: Instant,
    ) -> Arc<[A11yTextRun]> {
        let text = self.region_text_at(snapshot, first_row, now);
        let mut cache = self.0.borrow_mut();
        match cache.region_text.as_mut() {
            Some(cached) => Arc::clone(cached.runs.get_or_insert_with(|| text_runs(&text).into())),
            None => text_runs(&text).into(),
        }
    }

    /// When the accessibility text is behind `snapshot` (it was held back while output
    /// streamed): how long until it may be built again. `None` when it is current, or was
    /// never asked for.
    fn a11y_refresh_due(
        &self,
        snapshot: &GridSnapshot,
        first_row: usize,
        now: Instant,
    ) -> Option<Duration> {
        let cache = self.0.borrow();
        let cached = cache.region_text.as_ref()?;
        let current = cached.revision == snapshot.revision && cached.first_row == first_row;
        (!current).then(|| {
            A11Y_REFRESH_INTERVAL.saturating_sub(now.saturating_duration_since(cached.built_at))
        })
    }

    /// The trailing refresh: once `due` has passed, the view that drew the region draws again,
    /// so the accessibility text catches up with output that settled. One at a time.
    fn schedule_a11y_refresh(&self, due: Duration, window: &Window, cx: &App) {
        {
            let mut cache = self.0.borrow_mut();
            if cache.a11y_refresh_scheduled {
                return;
            }
            cache.a11y_refresh_scheduled = true;
        }
        let this = self.clone();
        let view = window.current_view();
        window
            .spawn(cx, async move |cx| {
                cx.background_executor().timer(due).await;
                this.0.borrow_mut().a11y_refresh_scheduled = false;
                let _ = cx.update(|_, cx| cx.notify(view));
            })
            .detach();
    }
}

/// The accessibility text of the last snapshot a cache was asked about.
struct CachedRegionText {
    revision: u64,
    first_row: usize,
    text: Arc<str>,
    /// The text as text runs, made the first time they are asked for.
    runs: Option<Arc<[A11yTextRun]>>,
    /// When the text was built.
    built_at: Instant,
}

/// How often a region's accessibility text follows a snapshot that keeps changing (spec §8.5,
/// §1.5 M-03): at most once per interval while output streams, and once more when it settles
/// (the trailing refresh). Assistive technology reads a screen, not every frame of it: building
/// the text, its runs, and the platform adapter's text change events on every frame of a flood
/// costs the window its frames (Linux desktop runs, Scenario H). *(tunable)*
pub const A11Y_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

/// One line of a region's accessibility text as an AccessKit text run: the line with its line
/// break (none after the last line), and the byte length of each of its characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct A11yTextRun {
    /// The line's text, ending with `\n` unless it is the last line.
    pub text: Box<str>,
    /// The byte length of each character of `text`: one per grapheme, one per `char` of a
    /// grapheme longer than 255 bytes (AccessKit counts lengths in a byte each); the line
    /// break (`\n`, or `\r\n`) counts as one character.
    pub lengths: Box<[u8]>,
}

/// A region's accessibility text as text runs, one per line (spec §8.5: output text exposed
/// to every platform's assistive technology). AT-SPI gives a `Terminal` node its Text
/// interface only when it has text runs: without them Orca finds the region but cannot read
/// it. There is always at least one run, empty for an empty text.
#[must_use]
pub fn text_runs(text: &str) -> Vec<A11yTextRun> {
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines.len() - 1;
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let mut lengths = Vec::new();
            for grapheme in line.graphemes(true) {
                match u8::try_from(grapheme.len()) {
                    Ok(length) => lengths.push(length),
                    // A char is at most 4 bytes.
                    Err(_) => lengths.extend(grapheme.chars().map(|c| c.len_utf8() as u8)),
                }
            }
            let mut value = (*line).to_owned();
            if index < last {
                value.push('\n');
                // "\r\n" is one character (one grapheme), as a reader moves over it.
                if line.ends_with('\r') {
                    lengths.pop();
                    lengths.push(2);
                } else {
                    lengths.push(1);
                }
            }
            A11yTextRun { text: value.into(), lengths: lengths.into() }
        })
        .collect()
}

/// What the shaped rows of a cache depend on, besides the rows themselves.
#[derive(Clone, PartialEq)]
struct CacheContext {
    theme: Arc<TerminalTheme>,
    font: Font,
    font_size: Pixels,
    metrics: CellMetrics,
    cols: u16,
}

#[derive(Default)]
struct CacheInner {
    context: Option<CacheContext>,
    /// Rows painted in the frame being built.
    current: HashMap<GridRow, Rc<ShapedRow>>,
    /// Rows painted in the frame before it.
    previous: HashMap<GridRow, Rc<ShapedRow>>,
    region_text: Option<CachedRegionText>,
    /// A trailing refresh of the accessibility text is on its way.
    a11y_refresh_scheduled: bool,
    stats: GridStats,
}

impl CacheInner {
    /// Starts a frame: rows of the last frame become reusable, older ones are dropped, and
    /// everything is dropped if the context changed.
    fn begin_frame(&mut self, context: &CacheContext) {
        if self.context.as_ref() == Some(context) {
            self.previous = std::mem::take(&mut self.current);
        } else {
            self.context = Some(context.clone());
            self.current.clear();
            self.previous.clear();
        }
    }

    /// The shaped form of `row`, from the cache or made by `shape`.
    fn row(&mut self, row: &GridRow, shape: impl FnOnce() -> ShapedRow) -> Rc<ShapedRow> {
        // Most rows were on screen in the last frame, so look there first.
        if let Some((key, shaped)) = self.previous.remove_entry(row) {
            self.stats.rows_reused += 1;
            self.current.insert(key, Rc::clone(&shaped));
            return shaped;
        }
        // A row equal to one already painted in this frame (blank rows) shares its shaping.
        if let Some(shaped) = self.current.get(row) {
            self.stats.rows_reused += 1;
            return Rc::clone(shaped);
        }
        self.stats.rows_shaped += 1;
        let shaped = Rc::new(shape());
        self.stats.regridded_runs += u64::from(shaped.regridded_runs);
        self.current.insert(row.clone(), Rc::clone(&shaped));
        shaped
    }
}

/// A row ready to paint: rectangles and shaped text, positioned in cells.
struct ShapedRow {
    backgrounds: Vec<Background>,
    lines: Vec<PlacedLine>,
    /// Runs of this row that failed the grid check; see [`GridStats::regridded_runs`].
    regridded_runs: u32,
}

/// A background rectangle of a row.
struct Background {
    col: u16,
    cells: u16,
    color: Hsla,
}

/// A piece of shaped text and where it goes in its row.
struct PlacedLine {
    /// Column the piece starts at.
    col: u16,
    /// Extra offset to the right, to centre a cluster that is narrower than its cells.
    dx: Pixels,
    /// Vertical offset that puts the baseline of this piece on the baseline of the grid. Text
    /// from a fallback font has its own ascent and descent, and would otherwise sit higher or
    /// lower than its neighbours.
    dy: Pixels,
    line: ShapedLine,
}

/// Creates the terminal grid element (spec §3.5, §5.1, §8.2).
///
/// It paints the rows of `snapshot` from `opts.first_row` on, at `opts.metrics`:
///
/// * The element is as wide as its parent and `rows × line_height` high. Only rows inside the
///   visible bounds (the content mask) are shaped and painted.
/// * Column `c` starts at `c × cell_width`, whichever font a glyph comes from. Runs of simple
///   single-cell characters are shaped together with `force_width`; every other cluster (wide,
///   combining, emoji sequence, right-to-left, fallback symbol) is shaped alone and placed at
///   its own column. A wide cluster takes two cells. All text shares one baseline.
/// * Backgrounds are merged rectangles; cells with the default background paint nothing, so
///   the parent supplies the region's background.
/// * The cursor is drawn last. A block cursor redraws the cluster under it in the theme's
///   cursor-text colour. The element has no timer: blinking is done by the owner, which
///   toggles [`GridCursor::visible`](super::GridCursor::visible). With an unchanged snapshot
///   the element asks for no frames (spec §1.5 M-09).
/// * Accessibility (spec §8.5): one node with the `Terminal` role, named `opts.label`, whose
///   value is the text of the region ([`region_text`]), with that text as one text run per
///   line ([`text_runs`]) below it, which AT-SPI needs to read it. There is no node per cell.
///
/// The element is a projection of daemon state: it holds no PTY and no process, and dropping
/// it ends nothing (spec §3.10).
#[must_use]
pub fn terminal_grid(
    snapshot: Arc<GridSnapshot>,
    theme: Arc<TerminalTheme>,
    opts: GridOptions,
) -> TerminalGrid {
    TerminalGrid { snapshot, theme, opts, made_at: Instant::now() }
}

/// The element made by [`terminal_grid`].
pub struct TerminalGrid {
    snapshot: Arc<GridSnapshot>,
    theme: Arc<TerminalTheme>,
    opts: GridOptions,
    /// When the element was made for its frame: the one time its accessibility value and text
    /// runs are refreshed at ([`A11Y_REFRESH_INTERVAL`]), so they are always the same text.
    made_at: Instant,
}

impl TerminalGrid {
    /// Number of rows the element lays out: the snapshot rows from `first_row` on.
    fn row_count(&self) -> usize {
        self.snapshot.rows.len().saturating_sub(self.opts.first_row)
    }
}

/// What [`TerminalGrid`] computed in prepaint for one frame.
pub struct GridPrepaint {
    /// Painted rows, as offsets from `first_row`.
    rows: Range<usize>,
    shaped: Vec<Rc<ShapedRow>>,
    cursor: Option<CursorPaint>,
}

/// The cursor of one frame: its quad and, for a block cursor, the cluster drawn over it.
struct CursorPaint {
    quad: PaintQuad,
    glyph: Option<(Pixels, Pixels, ShapedLine)>,
}

impl IntoElement for TerminalGrid {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalGrid {
    type RequestLayoutState = ();
    type PrepaintState = GridPrepaint;

    fn id(&self) -> Option<ElementId> {
        Some(ElementId::from(self.opts.id.clone()))
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = (self.opts.metrics.line_height * self.row_count()).into();
        // The height is the content: a flex parent must not squeeze rows together.
        style.flex_shrink = 0.;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let started = Instant::now();
        let metrics = self.opts.metrics;
        let mask = window.content_mask().bounds;
        let rows = visible_rows(bounds, mask, metrics.line_height, self.row_count());
        let context = CacheContext {
            theme: Arc::clone(&self.theme),
            font: self.opts.font.clone(),
            font_size: self.opts.font_size,
            metrics,
            cols: self.snapshot.cols,
        };

        // `rows` is empty when `first_row` is past the end, so the range is inside the snapshot.
        let painted = self.opts.first_row + rows.start..self.opts.first_row + rows.end;
        let mut cache = self.opts.cache.0.borrow_mut();
        cache.begin_frame(&context);
        #[cfg(feature = "profile")]
        let shaped_before = cache.stats.rows_shaped;
        let shaped: Vec<Rc<ShapedRow>> = self
            .snapshot
            .rows
            .get(painted.clone())
            .unwrap_or_default()
            .iter()
            .map(|row| cache.row(row, || shape_row(row, &context, window)))
            .collect();
        cache.stats.last_painted_rows = painted;
        #[cfg(feature = "profile")]
        crate::profile::rows_shaped(
            usize::try_from(cache.stats.rows_shaped - shaped_before).unwrap_or(usize::MAX),
        );
        drop(cache);

        let cursor = self.cursor(&rows, bounds, &context, window);
        self.opts.cache.0.borrow_mut().stats.last_prepaint = started.elapsed();
        GridPrepaint { rows, shaped, cursor }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let started = Instant::now();
        // Output that stops changing while its accessibility text was held back gets one more
        // frame, so the text catches up ([`A11Y_REFRESH_INTERVAL`]).
        if window.is_a11y_active()
            && let Some(due) =
                self.opts.cache.a11y_refresh_due(&self.snapshot, self.opts.first_row, started)
        {
            self.opts.cache.schedule_a11y_refresh(due, window, cx);
        }
        let metrics = self.opts.metrics;
        let row_top = |index: usize| bounds.top() + metrics.line_height * index;
        let col_left = |col: u16| bounds.left() + metrics.cell_width * usize::from(col);

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // All rectangles first, so that a glyph that overhangs its cell is not cut off by
            // the background of the next row.
            for (index, row) in prepaint.rows.clone().zip(&prepaint.shaped) {
                for background in &row.backgrounds {
                    let origin = point(col_left(background.col), row_top(index));
                    let extent = size(
                        metrics.cell_width * usize::from(background.cells),
                        metrics.line_height,
                    );
                    window.paint_quad(fill(Bounds::new(origin, extent), background.color));
                }
            }
            for (index, row) in prepaint.rows.clone().zip(&prepaint.shaped) {
                for placed in &row.lines {
                    let origin =
                        point(col_left(placed.col) + placed.dx, row_top(index) + placed.dy);
                    paint_line(&placed.line, origin, metrics.line_height, window, cx);
                }
            }
            if let Some(CursorPaint { quad, glyph }) = prepaint.cursor.take() {
                // Only a block cursor has a glyph, and its quad is the cell itself.
                let cell_origin = quad.bounds.origin;
                window.paint_quad(quad);
                if let Some((dx, dy, line)) = glyph {
                    let origin = cell_origin + point(dx, dy);
                    paint_line(&line, origin, metrics.line_height, window, cx);
                }
            }
        });

        let mut cache = self.opts.cache.0.borrow_mut();
        cache.stats.paints += 1;
        cache.stats.last_background_quads =
            prepaint.shaped.iter().map(|row| row.backgrounds.len()).sum();
        cache.stats.last_text_pieces = prepaint.shaped.iter().map(|row| row.lines.len()).sum();
        cache.stats.last_paint = started.elapsed();
    }

    fn a11y_role(&self) -> Option<Role> {
        Some(Role::Terminal)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        // A node that is not a `Label` is named by its label; its text is its value.
        node.set_author_id(self.opts.id.to_string());
        node.set_label(self.opts.label.to_string());
        // GPUI asks for this on every frame while assistive technology is connected. The text
        // is bounded and cached by snapshot revision; what remains per frame is one copy of it.
        let text =
            self.opts.cache.region_text_at(&self.snapshot, self.opts.first_row, self.made_at);
        node.set_value(&*text);
    }

    fn a11y_synthetic_children(
        &mut self,
        _prepaint: &mut Self::PrepaintState,
        builder: &mut A11ySubtreeBuilder,
    ) {
        // The same text as text runs, one per line, for the platforms that read text through
        // them (AT-SPI's Text interface; UI Automation's Text pattern). Cached like the value.
        let runs =
            self.opts.cache.region_runs_at(&self.snapshot, self.opts.first_row, self.made_at);
        for (index, run) in runs.iter().enumerate() {
            let mut node = accesskit::Node::new(Role::TextRun);
            node.set_value(run.text.clone());
            node.set_character_lengths(run.lengths.clone());
            let id = builder.synthetic_node_id(("line", index));
            builder.push_child(id, node);
        }
    }
}

impl TerminalGrid {
    /// The cursor to paint this frame, if it is visible and on a painted row.
    fn cursor(
        &self,
        painted: &Range<usize>,
        bounds: Bounds<Pixels>,
        context: &CacheContext,
        window: &Window,
    ) -> Option<CursorPaint> {
        let cursor = self.snapshot.cursor.filter(|cursor| cursor.visible)?;
        let index = cursor.row.checked_sub(self.opts.first_row)?;
        if !painted.contains(&index) {
            return None;
        }
        let row = self.snapshot.rows.get(cursor.row)?;
        let col = cursor.col.min(self.snapshot.cols.checked_sub(1)?);

        // The cursor covers the whole cluster it is on: both cells of a wide one.
        let cluster = cluster_at(&row.text, col);
        let (start, cells) = cluster.as_ref().map_or((col, 1), |c| (c.col, c.cells));
        let cells = cells.min(self.snapshot.cols - start);

        let metrics = context.metrics;
        let cell = Bounds::new(
            point(
                bounds.left() + metrics.cell_width * usize::from(start),
                bounds.top() + metrics.line_height * index,
            ),
            size(metrics.cell_width * usize::from(cells), metrics.line_height),
        );
        let quad = cursor_quad(cursor.shape, cell, resolve_hsla(self.theme.cursor));

        // Under a block cursor the cluster is drawn again, in the cursor-text colour. The run
        // that holds the cluster gives its weight and style; blank and hidden cells have no
        // run and so nothing to redraw.
        let glyph = match cluster {
            Some(cluster) if cursor.shape == CursorShape::Block => {
                batch_row(row, self.snapshot.cols).into_iter().find_map(|run| match run {
                    PaintRun::Text(text)
                        if text.bytes.start <= cluster.bytes.start
                            && cluster.bytes.end <= text.bytes.end =>
                    {
                        let color = resolve_hsla(self.theme.cursor_text);
                        let mut run = text_run(&text, cluster.text.len(), color, context);
                        run.underline = None;
                        run.strikethrough = None;
                        let placed =
                            shape_cluster(cluster.text, start, cells, run, context, window);
                        Some((placed.dx, placed.dy, placed.line))
                    }
                    _ => None,
                })
            }
            _ => None,
        };
        Some(CursorPaint { quad, glyph })
    }
}

/// The cluster of `text` that covers column `col`, if the text reaches that far.
fn cluster_at(text: &str, col: u16) -> Option<GridCluster<'_>> {
    clusters(text)
        .take_while(|cluster| cluster.col <= col)
        // In `u32`: a wide cluster at column 65534 ends at column 65536.
        .find(|cluster| u32::from(col) < u32::from(cluster.col) + u32::from(cluster.cells))
}

/// A theme colour in the colour type GPUI paints with.
fn resolve_hsla(color: Rgba) -> Hsla {
    color.into()
}

/// Paints one shaped piece of text. A glyph that cannot be rasterized is skipped.
fn paint_line(
    line: &ShapedLine,
    origin: Point<Pixels>,
    line_height: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    if let Err(error) = line.paint(origin, line_height, TextAlign::Left, None, window, cx) {
        // Debug level: a failing glyph fails again on every frame.
        tracing::debug!(%error, "failed to paint a run of terminal text");
    }
}

/// The rows of an element at `bounds` that lie inside `mask`, as indices `0..row_count`
/// (spec §8.2: "only visible rows within large cells are laid out and rendered").
fn visible_rows(
    bounds: Bounds<Pixels>,
    mask: Bounds<Pixels>,
    line_height: Pixels,
    row_count: usize,
) -> Range<usize> {
    let visible = bounds.intersect(&mask);
    if visible.is_empty() || line_height <= px(0.) {
        return 0..0;
    }
    // Both casts saturate; the operands are not negative because `visible` is inside `bounds`.
    let first = ((visible.top() - bounds.top()) / line_height).floor() as usize;
    let end = ((visible.bottom() - bounds.top()) / line_height).ceil() as usize;
    first.min(row_count)..end.min(row_count)
}

/// The quad of a cursor of `shape` on the cell (or two cells) at `cell` (spec §5.1).
fn cursor_quad(shape: CursorShape, cell: Bounds<Pixels>, color: Hsla) -> PaintQuad {
    /// Thickness of the bar and underline cursors.
    const STROKE: Pixels = px(2.);
    match shape {
        CursorShape::Block => fill(cell, color),
        CursorShape::HollowBlock => outline(cell, color, BorderStyle::Solid),
        CursorShape::Bar => fill(Bounds::new(cell.origin, size(STROKE, cell.size.height)), color),
        CursorShape::Underline => fill(
            Bounds::new(point(cell.left(), cell.bottom() - STROKE), size(cell.size.width, STROKE)),
            color,
        ),
    }
}

/// Shapes one row: resolves its colours and shapes its text (spec §8.2).
fn shape_row(row: &GridRow, context: &CacheContext, window: &Window) -> ShapedRow {
    let mut shaped = ShapedRow { backgrounds: Vec::new(), lines: Vec::new(), regridded_runs: 0 };
    // Adjacent `Grid` runs are shaped in one call, so a row of plain text is one shaped line
    // however many colours it has.
    let mut group: Vec<TextPaint> = Vec::new();

    for run in batch_row(row, context.cols) {
        match run {
            PaintRun::Background(background) => shaped.backgrounds.push(Background {
                col: background.col,
                cells: background.cells,
                color: resolve_hsla(resolve_color(
                    background.color,
                    &context.theme,
                    background.is_fg,
                )),
            }),
            PaintRun::Text(text) => {
                let joins = text.placement == Placement::Grid
                    && group.last().is_some_and(|last| last.col + last.cells == text.col);
                if !joins {
                    shaped.regridded_runs +=
                        shape_group(&row.text, &group, context, window, &mut shaped.lines);
                    group.clear();
                }
                match text.placement {
                    Placement::Grid => group.push(text),
                    Placement::Cluster => {
                        let cluster = &row.text[text.bytes.clone()];
                        let run = styled_run(&text, cluster.len(), context);
                        shaped.lines.push(shape_cluster(
                            cluster, text.col, text.cells, run, context, window,
                        ));
                    }
                }
            }
        }
    }
    shaped.regridded_runs += shape_group(&row.text, &group, context, window, &mut shaped.lines);
    shaped
}

/// Shapes a group of adjacent [`Placement::Grid`] runs in one call, with `force_width`.
///
/// `force_width` puts the n-th base glyph on the n-th cell. That is only right if every
/// character produced exactly one glyph of at least half a cell: a fallback font can break
/// this. So the result is checked ([`glyphs_on_grid`]), and if any glyph is off its cell, every
/// cluster of the group is shaped alone and placed at its own column instead.
///
/// Returns 1 if the group failed the check, else 0.
fn shape_group(
    row_text: &str,
    group: &[TextPaint],
    context: &CacheContext,
    window: &Window,
    out: &mut Vec<PlacedLine>,
) -> u32 {
    let (Some(first), Some(last)) = (group.first(), group.last()) else {
        return 0;
    };
    let text = &row_text[first.bytes.start..last.bytes.end];
    let runs: Vec<TextRun> =
        group.iter().map(|run| styled_run(run, run.bytes.len(), context)).collect();
    let cell_width = context.metrics.cell_width;
    let line = window.text_system().shape_line(
        SharedString::new(text),
        context.font_size,
        &runs,
        Some(cell_width),
    );

    let glyphs = line
        .runs
        .iter()
        .flat_map(|run| run.glyphs.iter().map(|glyph| (glyph.index, glyph.position.x)));
    if glyphs_on_grid(text, glyphs, cell_width) {
        let dy = baseline_shift(&line, &context.metrics);
        out.push(PlacedLine { col: first.col, dx: px(0.), dy, line });
        return 0;
    }

    for run in group {
        for cluster in clusters(&row_text[run.bytes.clone()]) {
            if cluster.text == " " && !run.attrs.underline && !run.attrs.strikethrough {
                continue;
            }
            let text_run = styled_run(run, cluster.text.len(), context);
            out.push(shape_cluster(
                cluster.text,
                run.col + cluster.col,
                cluster.cells,
                text_run,
                context,
                window,
            ));
        }
    }
    1
}

/// Whether every glyph of a shaped [`Placement::Grid`] group sits on the cell of its
/// character, within one pixel (the tolerance `force_width` itself uses).
///
/// `text` is the text of the group: one character per cell. `glyphs` are the byte index and x
/// position of each glyph.
fn glyphs_on_grid(
    text: &str,
    glyphs: impl IntoIterator<Item = (usize, Pixels)>,
    cell_width: Pixels,
) -> bool {
    // Byte offset → cell. For ASCII they are the same number.
    let cell_of_byte: Option<Vec<u32>> = (!text.is_ascii()).then(|| {
        let mut cells = vec![0; text.len() + 1];
        for (cell, (offset, _)) in text.char_indices().enumerate() {
            cells[offset] = cell as u32;
        }
        cells
    });
    glyphs.into_iter().all(|(index, x)| {
        let cell = match &cell_of_byte {
            Some(cells) => cells.get(index).copied().unwrap_or(u32::MAX),
            None => index as u32,
        };
        (x - cell_width * cell as f32).abs() <= px(1.)
    })
}

/// Shapes one cluster by itself and places it at `col`, centred if it is narrower than its
/// `cells`. Used for everything `force_width` cannot be trusted with.
fn shape_cluster(
    cluster: &str,
    col: u16,
    cells: u16,
    run: TextRun,
    context: &CacheContext,
    window: &Window,
) -> PlacedLine {
    let line = window.text_system().shape_line(
        SharedString::new(cluster),
        context.font_size,
        &[run],
        None,
    );
    let spare = context.metrics.cell_width * usize::from(cells) - line.width();
    let dx = if spare > px(0.) { spare / 2. } else { px(0.) };
    let dy = baseline_shift(&line, &context.metrics);
    PlacedLine { col, dx, dy, line }
}

/// How far down a shaped line must be painted for its baseline to be on the grid's baseline.
///
/// GPUI centres a line in the line height by its own ascent and descent, which differ between
/// the terminal font and fallback fonts.
fn baseline_shift(line: &ShapedLine, metrics: &CellMetrics) -> Pixels {
    let padding_top = (metrics.line_height - line.ascent - line.descent) / 2.;
    metrics.baseline - (padding_top + line.ascent)
}

/// The GPUI text run of a batched run, `len` bytes long, in its resolved foreground colour.
fn styled_run(run: &TextPaint, len: usize, context: &CacheContext) -> TextRun {
    let color = resolve_hsla(resolve_colors(run.fg, run.bg, run.attrs, &context.theme).fg);
    text_run(run, len, color, context)
}

/// The GPUI text run of a batched run in `color`: weight and style from `bold` and `italic`,
/// a one-pixel line for `underline` and `strikethrough` (spec §5.1).
fn text_run(run: &TextPaint, len: usize, color: Hsla, context: &CacheContext) -> TextRun {
    let mut font = context.font.clone();
    if run.attrs.bold {
        font.weight = FontWeight::BOLD;
    }
    if run.attrs.italic {
        font.style = FontStyle::Italic;
    }
    TextRun {
        len,
        font,
        color,
        background_color: None,
        underline: run.attrs.underline.then_some(UnderlineStyle {
            thickness: px(1.),
            color: Some(color),
            wavy: false,
        }),
        strikethrough: run
            .attrs
            .strikethrough
            .then_some(StrikethroughStyle { thickness: px(1.), color: Some(color) }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
    }

    // --- accessibility text while output streams (spec §8.5, M-03) --------------------------

    fn snapshot_at(revision: u64, text: &str) -> GridSnapshot {
        GridSnapshot {
            cols: 80,
            rows: vec![GridRow::plain(text.to_owned())],
            cursor: None,
            revision,
        }
    }

    /// A region whose snapshot changes every frame has its accessibility text built at most once
    /// per interval; meanwhile the last text stands and a trailing refresh is due; once the
    /// interval has passed the newest text is built, and then nothing more is due.
    #[test]
    fn streaming_output_refreshes_its_accessibility_text_once_per_interval() {
        let cache = GridCache::new();
        let start = Instant::now();
        let first = cache.region_text_at(&snapshot_at(1, "one"), 0, start);
        assert_eq!(&*first, "one");
        assert_eq!(cache.a11y_refresh_due(&snapshot_at(1, "one"), 0, start), None);

        // Frames of streaming output within the interval: the text of the last build.
        for (step, revision) in (2..20).enumerate() {
            let at = start + Duration::from_millis(10 * step as u64);
            let snapshot = snapshot_at(revision, &format!("line {revision}"));
            assert_eq!(&*cache.region_text_at(&snapshot, 0, at), "one");
            let due = cache.a11y_refresh_due(&snapshot, 0, at).expect("a refresh is due");
            assert!(due <= A11Y_REFRESH_INTERVAL);
        }
        assert_eq!(cache.stats().region_text_builds, 1);

        // The output settled; the interval passed: the trailing refresh builds the last text.
        let later = start + A11Y_REFRESH_INTERVAL;
        let last = snapshot_at(19, "line 19");
        assert_eq!(cache.a11y_refresh_due(&last, 0, later), Some(Duration::ZERO));
        assert_eq!(&*cache.region_text_at(&last, 0, later), "line 19");
        assert_eq!(cache.a11y_refresh_due(&last, 0, later), None);
        assert_eq!(cache.stats().region_text_builds, 2);

        // The value and the runs asked at one time are one text, also at the deadline.
        let next = snapshot_at(20, "line 20");
        let deadline = later + A11Y_REFRESH_INTERVAL;
        let just_before = deadline - Duration::from_millis(1);
        assert_eq!(&*cache.region_text_at(&next, 0, just_before), "line 19");
        assert_eq!(&*cache.region_runs_at(&next, 0, just_before)[0].text, "line 19");
        assert_eq!(&*cache.region_runs_at(&next, 0, deadline)[0].text, "line 20");
        assert_eq!(&*cache.region_text_at(&next, 0, deadline), "line 20");

        // A scroll counts as a change too: held back within the interval, built after it.
        let later = deadline;
        let last = next;
        let soon = later + Duration::from_millis(1);
        assert_eq!(&*cache.region_text_at(&last, 1, soon), "line 20");
        let after = later + A11Y_REFRESH_INTERVAL;
        assert_eq!(&*cache.region_text_at(&last, 1, after), "");
    }

    // --- visible rows (spec §8.2) -----------------------------------------------------------

    #[test]
    fn all_rows_are_visible_when_the_element_is_inside_the_mask() {
        let rows =
            visible_rows(bounds(0., 0., 800., 240.), bounds(0., 0., 1000., 1000.), px(10.), 24);
        assert_eq!(rows, 0..24);
    }

    #[test]
    fn rows_below_the_mask_are_not_visible() {
        // 500 rows of 10 px in a 95 px viewport: rows 0..=9 (the tenth is half visible).
        let rows =
            visible_rows(bounds(0., 0., 800., 5000.), bounds(0., 0., 800., 95.), px(10.), 500);
        assert_eq!(rows, 0..10);
    }

    #[test]
    fn rows_above_the_mask_are_not_visible() {
        // The element is scrolled up by 123 px: row 12 is the first one (partly) visible.
        let rows =
            visible_rows(bounds(0., -123., 800., 5000.), bounds(0., 0., 800., 100.), px(10.), 500);
        assert_eq!(rows, 12..23);
    }

    #[test]
    fn nothing_is_visible_outside_the_mask_or_without_rows() {
        let mask = bounds(0., 0., 800., 100.);
        assert_eq!(visible_rows(bounds(0., 200., 800., 240.), mask, px(10.), 24), 0..0);
        assert_eq!(visible_rows(bounds(900., 0., 800., 240.), mask, px(10.), 24), 0..0);
        assert_eq!(visible_rows(bounds(0., 0., 800., 0.), mask, px(10.), 0), 0..0);
        assert_eq!(visible_rows(bounds(0., 0., 800., 240.), mask, px(0.), 24), 0..0);
    }

    #[test]
    fn visible_rows_never_exceed_the_row_count() {
        // The element is taller than its rows (a stale layout): the range is clamped.
        let rows = visible_rows(bounds(0., 0., 800., 500.), bounds(0., 0., 800., 500.), px(10.), 3);
        assert_eq!(rows, 0..3);
    }

    // --- grid check for `force_width` groups (spec §8.2 "cell-grid alignment") ----------------

    #[test]
    fn glyphs_on_their_cells_pass() {
        let glyphs = [(0, px(0.)), (1, px(8.)), (2, px(16.)), (3, px(24.))];
        assert!(glyphs_on_grid("abcd", glyphs, px(8.)));
        // Within the one-pixel tolerance `force_width` leaves alone.
        let glyphs = [(0, px(0.4)), (1, px(7.2)), (2, px(16.9))];
        assert!(glyphs_on_grid("abc", glyphs, px(8.)));
        assert!(glyphs_on_grid("", [], px(8.)));
    }

    #[test]
    fn a_missing_glyph_does_not_fail_the_check() {
        // The space has no glyph; the others are still on their cells.
        assert!(glyphs_on_grid("a b", [(0, px(0.)), (2, px(16.))], px(8.)));
    }

    #[test]
    fn a_glyph_off_its_cell_fails() {
        // A narrow fallback glyph: `force_width` took the next glyph for a combining mark and
        // left it right behind, so everything after is one cell early.
        let glyphs = [(0, px(0.)), (1, px(8.)), (2, px(11.)), (3, px(16.))];
        assert!(!glyphs_on_grid("abcd", glyphs, px(8.)));
        // One character shaped into two glyphs, the second advanced into the next cell.
        let glyphs = [(0, px(0.)), (0, px(8.)), (1, px(16.))];
        assert!(!glyphs_on_grid("ab", glyphs, px(8.)));
    }

    #[test]
    fn multi_byte_characters_are_checked_by_cell_not_by_byte() {
        // "é─я": byte offsets 0, 2, 5; cells 0, 1, 2.
        let text = "é─я";
        assert!(glyphs_on_grid(text, [(0, px(0.)), (2, px(8.)), (5, px(16.))], px(8.)));
        assert!(!glyphs_on_grid(text, [(0, px(0.)), (2, px(16.)), (5, px(40.))], px(8.)));
        // An index outside the text cannot be on the grid.
        assert!(!glyphs_on_grid(text, [(99, px(0.))], px(8.)));
    }

    // --- cursor (spec §5.1) -----------------------------------------------------------------------

    #[test]
    fn the_cluster_under_a_column_covers_both_cells_of_a_wide_cluster() {
        let found =
            |text: &'static str, col| cluster_at(text, col).map(|c| (c.col, c.cells, c.text));
        assert_eq!(found("a日b", 0), Some((0, 1, "a")));
        assert_eq!(found("a日b", 1), Some((1, 2, "日")));
        assert_eq!(found("a日b", 2), Some((1, 2, "日")), "the second cell of a wide cluster");
        assert_eq!(found("a日b", 3), Some((3, 1, "b")));
        assert_eq!(found("a日b", 4), None, "past the end of the text");
        assert_eq!(found("", 0), None);
    }

    #[test]
    fn a_wide_cluster_at_the_last_representable_column_does_not_overflow() {
        // 65534 blanks, then a wide cluster in columns 65534 and 65535: its end, 65536, does
        // not fit in `u16`. This used to overflow (a panic in debug builds).
        let text = format!("{}日", " ".repeat(65_534));
        let cluster = cluster_at(&text, 65_534).expect("the wide cluster");
        assert_eq!((cluster.col, cluster.cells, cluster.text), (65_534, 2, "日"));
        assert_eq!(cluster_at(&text, u16::MAX).map(|c| c.col), Some(65_534));
        assert_eq!(cluster_at(&text, 65_533).map(|c| c.text), Some(" "));
    }

    #[test]
    fn cursor_shapes_have_distinct_geometry() {
        let cell = bounds(80., 34., 8., 17.);
        let color = resolve_hsla(TerminalTheme::dark().cursor);

        let block = cursor_quad(CursorShape::Block, cell, color);
        assert_eq!(block.bounds, cell);
        assert_eq!(block.border_widths.top, px(0.));

        // Focus is shown by shape, not by colour alone (spec §8.5): the hollow block is an
        // outline of the same cell, in the same colour.
        let hollow = cursor_quad(CursorShape::HollowBlock, cell, color);
        assert_eq!(hollow.bounds, cell);
        assert_eq!(hollow.border_widths.top, px(1.));
        assert_eq!(hollow.border_color, color);

        let bar = cursor_quad(CursorShape::Bar, cell, color);
        assert_eq!(bar.bounds, bounds(80., 34., 2., 17.));

        let underline = cursor_quad(CursorShape::Underline, cell, color);
        assert_eq!(underline.bounds, bounds(80., 49., 8., 2.));
    }

    // --- cache -------------------------------------------------------------------------------------

    fn context(cols: u16) -> CacheContext {
        CacheContext {
            theme: Arc::new(TerminalTheme::dark()),
            font: gpui::font("Consolas"),
            font_size: px(14.),
            metrics: CellMetrics { cell_width: px(8.), line_height: px(17.), baseline: px(13.) },
            cols,
        }
    }

    fn empty_row() -> ShapedRow {
        ShapedRow { backgrounds: Vec::new(), lines: Vec::new(), regridded_runs: 0 }
    }

    #[test]
    fn cache_shapes_a_row_once_while_it_stays_on_screen() {
        let mut cache = CacheInner::default();
        let context = context(80);
        let (a, b) = (GridRow::plain("a"), GridRow::plain("b"));

        cache.begin_frame(&context);
        cache.row(&a, empty_row);
        cache.row(&b, empty_row);
        assert_eq!((cache.stats.rows_shaped, cache.stats.rows_reused), (2, 0));

        for _ in 0..3 {
            cache.begin_frame(&context);
            cache.row(&a, || panic!("row a is cached"));
            cache.row(&b, || panic!("row b is cached"));
        }
        assert_eq!((cache.stats.rows_shaped, cache.stats.rows_reused), (2, 6));
    }

    #[test]
    fn cache_shares_identical_rows_within_a_frame() {
        let mut cache = CacheInner::default();
        cache.begin_frame(&context(80));
        let blank = GridRow::plain("");
        let first = cache.row(&blank, empty_row);
        let second = cache.row(&blank, || panic!("the blank row is already shaped"));
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!((cache.stats.rows_shaped, cache.stats.rows_reused), (1, 1));
    }

    #[test]
    fn cache_drops_rows_that_left_the_screen_for_a_frame() {
        let mut cache = CacheInner::default();
        let context = context(80);
        let (a, b) = (GridRow::plain("a"), GridRow::plain("b"));

        cache.begin_frame(&context);
        cache.row(&a, empty_row);
        cache.begin_frame(&context);
        cache.row(&b, empty_row);
        // `a` was painted one frame ago: still there.
        cache.begin_frame(&context);
        cache.row(&b, || panic!("row b is cached"));
        assert_eq!(cache.current.len() + cache.previous.len(), 1, "the cache is bounded");
        // `a` was not painted for two frames: shaped again.
        cache.begin_frame(&context);
        cache.row(&a, empty_row);
        assert_eq!(cache.stats.rows_shaped, 3);
    }

    #[test]
    fn cache_is_discarded_when_the_context_changes() {
        let mut cache = CacheInner::default();
        let row = GridRow::plain("a");
        cache.begin_frame(&context(80));
        cache.row(&row, empty_row);

        // An equal theme behind another `Arc` is the same context.
        cache.begin_frame(&context(80));
        cache.row(&row, || panic!("an equal context keeps the cache"));

        let mut narrower = context(80);
        narrower.cols = 40;
        let mut bigger = context(80);
        bigger.font_size = px(16.);
        let mut other_metrics = context(80);
        other_metrics.metrics.cell_width = px(9.);
        let mut other_theme = TerminalTheme::dark();
        other_theme.foreground = other_theme.cursor;
        let mut recolored = context(80);
        recolored.theme = Arc::new(other_theme);
        let mut other_font = context(80);
        other_font.font = gpui::font("Cascadia Mono");

        let mut shaped = 1;
        for changed in [narrower, bigger, other_metrics, recolored, other_font] {
            cache.begin_frame(&changed);
            cache.row(&row, empty_row);
            shaped += 1;
            assert_eq!(cache.stats.rows_shaped, shaped);
        }
    }
}
