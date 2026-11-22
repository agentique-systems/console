//! Headless tests of the terminal grid element (spec §7.2, §5.6, §7.5, §2.4 M-07).
//!
//! They follow the pattern of `root_view.rs`: a GPUI app on the test platform, no OS window and
//! no GPU. The test platform has a placeholder text system (every character is 0.6 em wide), so
//! these tests assert layout, caching and repaint behaviour; batching, colours and Unicode
//! columns are asserted on the pure helpers in `src/terminal`, and pixels in the real run of
//! `examples/grid_demo.rs` (see `docs/progress/spikes/M1-05-grid.md`).

use std::sync::Arc;
use std::time::Duration;

use console_ui::terminal::{
    A11Y_REFRESH_INTERVAL, CellAttrs, CellColor, CellMetrics, CursorShape, GridCache, GridCursor,
    GridOptions, GridRow, GridSnapshot, GridStats, REGION_TEXT_MAX_BYTES, REGION_TEXT_MAX_ROWS,
    REGION_TEXT_TRUNCATED, StyleRun, TerminalTheme, default_terminal_font, grid_size_for,
    region_text, terminal_grid, text_runs,
};
use gpui::accesskit::Node;
use gpui::{
    Bounds, Context, Element, ElementId, Font, IntoElement, Pixels, Render, Role, TestAppContext,
    VisualTestContext, Window, WindowHandle, div, prelude::*, px, size,
};

const FONT_SIZE: Pixels = px(10.);
const GRID_SELECTOR: &str = "test.grid";
const GRID_ID: &str = "test.terminal";

/// A view that shows one terminal region at the top of the window, as a pane will.
struct GridView {
    snapshot: Arc<GridSnapshot>,
    theme: Arc<TerminalTheme>,
    font: Font,
    first_row: usize,
    cache: GridCache,
    /// Metrics measured in the last render.
    metrics: Option<CellMetrics>,
    /// The grid that fits the window, computed in the last render.
    fitted: (u16, u16),
    renders: u64,
    /// Test control: the view asks for an animation frame on every render, as an animating
    /// view would. The grid itself never does.
    animate: bool,
}

impl GridView {
    fn new(snapshot: GridSnapshot, cx: &mut Context<Self>) -> Self {
        Self {
            snapshot: Arc::new(snapshot),
            theme: Arc::new(TerminalTheme::dark()),
            font: default_terminal_font(cx),
            first_row: 0,
            cache: GridCache::new(),
            metrics: None,
            fitted: (0, 0),
            renders: 0,
            animate: false,
        }
    }
}

impl Render for GridView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = CellMetrics::measure(&self.font, FONT_SIZE, window);
        self.metrics = Some(metrics);
        self.fitted = grid_size_for(window.viewport_size(), &metrics);
        self.renders += 1;
        if self.animate {
            window.request_animation_frame();
        }

        let grid = terminal_grid(
            Arc::clone(&self.snapshot),
            Arc::clone(&self.theme),
            GridOptions {
                id: GRID_ID.into(),
                label: "Terminal output".into(),
                font: self.font.clone(),
                font_size: FONT_SIZE,
                metrics,
                first_row: self.first_row,
                cache: self.cache.clone(),
            },
        );
        // The wrapper has no size of its own: its bounds are the bounds of the grid.
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_none().debug_selector(|| GRID_SELECTOR.to_owned()).child(grid))
    }
}

/// A snapshot of `rows` different rows of plain text, `cols` wide.
fn numbered_snapshot(cols: u16, rows: usize) -> GridSnapshot {
    GridSnapshot {
        cols,
        rows: (0..rows)
            .map(|index| GridRow::plain(format!("row {index:04} of plain text")))
            .collect(),
        cursor: None,
        revision: 1,
    }
}

fn open(
    cx: &mut TestAppContext,
    snapshot: GridSnapshot,
) -> (WindowHandle<GridView>, VisualTestContext) {
    let window = cx.add_window(|_window, cx| GridView::new(snapshot, cx));
    let cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    (window, cx)
}

fn stats(window: WindowHandle<GridView>, cx: &VisualTestContext) -> GridStats {
    window.read_with(cx, |view, _| view.cache.stats()).unwrap()
}

fn metrics(window: WindowHandle<GridView>, cx: &VisualTestContext) -> CellMetrics {
    window.read_with(cx, |view, _| view.metrics).unwrap().expect("the view was rendered")
}

fn grid_bounds(cx: &mut VisualTestContext) -> Bounds<Pixels> {
    cx.debug_bounds(GRID_SELECTOR).expect("the grid was painted")
}

/// Replaces the snapshot of the view, as a new revision from the daemon would.
fn set_snapshot(
    window: WindowHandle<GridView>,
    cx: &mut VisualTestContext,
    change: impl FnOnce(&mut GridSnapshot),
) {
    window
        .update(cx, |view, _, cx| {
            let mut snapshot = (*view.snapshot).clone();
            change(&mut snapshot);
            snapshot.revision += 1;
            view.snapshot = Arc::new(snapshot);
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
}

// --- layout -------------------------------------------------------------------------------------

#[gpui::test]
fn grid_lays_out_to_rows_times_line_height(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, numbered_snapshot(80, 24));
    let metrics = metrics(window, &cx);
    let viewport = cx.update(|window, _| window.viewport_size());

    // The test text system: 0.6 em advance, 1.025 em ascent, 0.275 em descent.
    assert_eq!(metrics.cell_width, px(6.));
    assert_eq!(metrics.line_height, px(13.));

    let bounds = grid_bounds(&mut cx);
    assert_eq!(bounds.size.height, metrics.line_height * 24usize);
    assert_eq!(bounds.size.width, viewport.width, "a region is as wide as its pane");
    assert_eq!(bounds.origin, gpui::point(px(0.), px(0.)));
    let stats = stats(window, &cx);
    assert_eq!(stats.last_painted_rows, 0..24);
    // A row of plain text is one shaped line and no rectangle, and with a font whose advance
    // is the cell width every glyph is on its cell after `force_width`.
    assert_eq!(stats.last_text_pieces, 24);
    assert_eq!(stats.last_background_quads, 0);
    assert_eq!(stats.regridded_runs, 0);
}

#[gpui::test]
fn grid_height_follows_the_number_of_rows(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, numbered_snapshot(80, 24));
    let line_height = metrics(window, &cx).line_height;

    set_snapshot(window, &mut cx, |snapshot| snapshot.rows.truncate(7));
    assert_eq!(grid_bounds(&mut cx).size.height, line_height * 7usize);

    set_snapshot(window, &mut cx, |snapshot| snapshot.rows.clear());
    assert_eq!(grid_bounds(&mut cx).size.height, px(0.));
    assert_eq!(stats(window, &cx).last_painted_rows, 0..0);
}

#[gpui::test]
fn first_row_skips_the_rows_before_it(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, numbered_snapshot(80, 24));
    let line_height = metrics(window, &cx).line_height;
    let shaped_before = stats(window, &cx).rows_shaped;

    window
        .update(&mut cx, |view, _, cx| {
            view.first_row = 10;
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();

    assert_eq!(grid_bounds(&mut cx).size.height, line_height * 14usize);
    let stats = stats(window, &cx);
    assert_eq!(stats.last_painted_rows, 10..24);
    assert_eq!(stats.rows_shaped, shaped_before, "the rows were already shaped; they only moved");

    // A first row past the end paints nothing and does not panic.
    window
        .update(&mut cx, |view, _, cx| {
            view.first_row = 99;
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(grid_bounds(&mut cx).size.height, px(0.));
}

#[gpui::test]
fn resizing_the_window_changes_the_computed_grid_size(cx: &mut TestAppContext) {
    let (window, cx) = open(cx, numbered_snapshot(80, 24));
    let metrics = metrics(window, &cx);
    let fitted = |cx: &VisualTestContext| window.read_with(cx, |view, _| view.fitted).unwrap();

    // 80×24 cells exactly.
    cx.simulate_resize(size(metrics.cell_width * 80usize, metrics.line_height * 24usize));
    cx.run_until_parked();
    assert_eq!(fitted(&cx), (80, 24));

    // Half a cell more in each direction does not add a column or a row.
    cx.simulate_resize(size(
        metrics.cell_width * 80usize + px(3.),
        metrics.line_height * 24usize + px(6.),
    ));
    cx.run_until_parked();
    assert_eq!(fitted(&cx), (80, 24));

    cx.simulate_resize(size(metrics.cell_width * 132usize, metrics.line_height * 43usize));
    cx.run_until_parked();
    assert_eq!(fitted(&cx), (132, 43));

    cx.simulate_resize(size(px(2.), px(2.)));
    cx.run_until_parked();
    assert_eq!(fitted(&cx), (1, 1), "a grid is never zero-sized");
}

// --- caching (spec §7.2) ------------------------------------------------------------------------

#[gpui::test]
fn changing_one_row_reshapes_only_that_row(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, numbered_snapshot(80, 24));
    let first = stats(window, &cx);
    assert_eq!(first.rows_shaped, 24, "every row is shaped once for the first frame");
    assert_eq!(first.paints, 1);

    set_snapshot(window, &mut cx, |snapshot| snapshot.rows[5].text.push_str(" changed"));
    let second = stats(window, &cx);
    assert_eq!(second.paints, 2);
    assert_eq!(second.rows_shaped, 25, "only the changed row is shaped again");
    assert_eq!(second.rows_reused, first.rows_reused + 23);

    // A style change is a row change too.
    set_snapshot(window, &mut cx, |snapshot| {
        snapshot.rows[7].runs = vec![StyleRun {
            cells: 3,
            fg: CellColor::Indexed(1),
            bg: CellColor::Rgb(0, 0, 80),
            attrs: CellAttrs { bold: true, underline: true, ..CellAttrs::default() },
            hyperlink: 0,
        }];
    });
    assert_eq!(stats(window, &cx).rows_shaped, 26);
}

#[gpui::test]
fn rows_that_scroll_keep_their_shaping(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, numbered_snapshot(80, 24));
    let shaped = stats(window, &cx).rows_shaped;

    // The screen scrolls up by one line: 23 rows move, one new row appears at the bottom.
    set_snapshot(window, &mut cx, |snapshot| {
        snapshot.rows.remove(0);
        snapshot.rows.push(GridRow::plain("a new line at the bottom"));
    });
    assert_eq!(stats(window, &cx).rows_shaped, shaped + 1);
}

#[gpui::test]
fn identical_rows_are_shaped_once(cx: &mut TestAppContext) {
    let blank =
        GridSnapshot { cols: 80, rows: vec![GridRow::plain(""); 24], cursor: None, revision: 1 };
    let (window, cx) = open(cx, blank);
    let stats = stats(window, &cx);
    assert_eq!(stats.rows_shaped, 1);
    assert_eq!(stats.rows_reused, 23);
}

#[gpui::test]
fn moving_the_cursor_reshapes_no_row(cx: &mut TestAppContext) {
    let mut snapshot = numbered_snapshot(80, 24);
    let cursor = GridCursor { col: 0, row: 0, shape: CursorShape::Block, visible: true };
    snapshot.cursor = Some(cursor);
    let (window, mut cx) = open(cx, snapshot);
    let shaped = stats(window, &cx).rows_shaped;

    let positions = [(4, 0), (79, 23), (200, 23), (3, 200)];
    let shapes =
        [CursorShape::Block, CursorShape::Bar, CursorShape::Underline, CursorShape::HollowBlock];
    for ((col, row), shape) in positions.into_iter().zip(shapes) {
        set_snapshot(window, &mut cx, |snapshot| {
            snapshot.cursor = Some(GridCursor { col, row, shape, visible: true });
        });
    }
    set_snapshot(window, &mut cx, |snapshot| {
        snapshot.cursor = Some(GridCursor { visible: false, ..cursor });
    });

    let stats = stats(window, &cx);
    assert_eq!(stats.rows_shaped, shaped, "the cursor is not part of a row");
    assert_eq!(stats.paints, 6, "every cursor change is painted");
}

#[gpui::test]
fn a_new_theme_reshapes_every_row(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, numbered_snapshot(80, 24));
    assert_eq!(stats(window, &cx).rows_shaped, 24);

    // The same colours behind a new `Arc`: nothing to do.
    window
        .update(&mut cx, |view, _, cx| {
            view.theme = Arc::new(TerminalTheme::dark());
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(stats(window, &cx).rows_shaped, 24);

    window
        .update(&mut cx, |view, _, cx| {
            let mut theme = TerminalTheme::dark();
            theme.foreground = theme.ansi[2];
            view.theme = Arc::new(theme);
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(stats(window, &cx).rows_shaped, 48);
}

// --- virtualization (spec §5.6) -----------------------------------------------------------------

#[gpui::test]
fn only_rows_inside_the_visible_bounds_are_shaped_and_painted(cx: &mut TestAppContext) {
    let (window, mut cx) = open(cx, numbered_snapshot(80, 5000));
    let metrics = metrics(window, &cx);
    let viewport = cx.update(|window, _| window.viewport_size());

    // The element is as tall as all its rows …
    assert_eq!(grid_bounds(&mut cx).size.height, metrics.line_height * 5000usize);
    // … but only the rows in the window were shaped: the last one may be partly visible.
    let visible = (viewport.height / metrics.line_height).ceil() as usize;
    assert!(visible < 200, "the test window shows {visible} rows");
    let before = stats(window, &cx);
    assert_eq!(before.last_painted_rows, 0..visible);
    assert_eq!(before.rows_shaped, visible as u64);

    // A smaller window shows fewer rows; none of them is new.
    cx.simulate_resize(size(px(600.), metrics.line_height * 10usize));
    cx.run_until_parked();
    let after = stats(window, &cx);
    assert_eq!(after.last_painted_rows, 0..10);
    assert_eq!(after.rows_shaped, before.rows_shaped);
}

// --- idle behaviour (spec §2.4 M-07) ------------------------------------------------------------

/// Delivers the window's pending next-frame callbacks, as the platform does on its next frame,
/// and returns how many there were.
///
/// The test platform has no frame loop: a frame asked for with `Window::on_next_frame` or
/// `Window::request_animation_frame` is never delivered by itself, so `run_until_parked` and
/// the render and paint counters cannot see it. The pending callbacks are the request.
fn deliver_next_frame(cx: &mut VisualTestContext) -> usize {
    cx.update(|window, cx| window.simulate_next_frame(cx))
}

/// Spec §2.4 M-07: with no change the grid asks for no frame and is not painted again.
///
/// What this test observes on the test platform:
///
/// * a frame request (`on_next_frame`, `request_animation_frame`): a pending next-frame
///   callback, counted by [`deliver_next_frame`];
/// * a view notification or a window refresh: another render and paint;
/// * a timer: it fires when the clock is advanced, and would do one of the two above.
///
/// What it cannot observe: the real platform's frame source. The pinned GPUI wakes the UI
/// thread on every compositor frame on Windows whether or not anything changed; that was
/// measured in the real run (`docs/progress/spikes/M1-05-grid.md`, "Idle").
#[gpui::test]
fn an_unchanged_grid_requests_no_frame_and_is_not_painted_again(cx: &mut TestAppContext) {
    let mut snapshot = numbered_snapshot(80, 24);
    snapshot.cursor = Some(GridCursor { col: 2, row: 3, shape: CursorShape::Block, visible: true });
    let (window, mut cx) = open(cx, snapshot);
    let renders = |cx: &VisualTestContext| window.read_with(cx, |view, _| view.renders).unwrap();
    assert_eq!((stats(window, &cx).paints, renders(&cx)), (1, 1));
    assert_eq!(deliver_next_frame(&mut cx), 0, "painting the grid asked for a frame");

    // Five seconds pass with no change: no timer fires, no frame is asked for, nothing is
    // rendered or painted.
    for _ in 0..50 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(deliver_next_frame(&mut cx), 0, "the idle grid asked for a frame");
    }
    assert_eq!((stats(window, &cx).paints, renders(&cx)), (1, 1));

    // Control: the harness does repaint when something changes, still without a frame request.
    set_snapshot(window, &mut cx, |snapshot| snapshot.rows[0].text.push('!'));
    assert_eq!((stats(window, &cx).paints, renders(&cx)), (2, 2));
    assert_eq!(deliver_next_frame(&mut cx), 0);

    // Control: a frame request is visible to this test. The view (not the grid) asks for an
    // animation frame; the request is counted, and delivering it renders the view again.
    window
        .update(&mut cx, |view, _, cx| {
            view.animate = true;
            cx.notify();
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!((stats(window, &cx).paints, renders(&cx)), (3, 3));
    assert_eq!(deliver_next_frame(&mut cx), 1, "the view's frame request must be observable");
    cx.run_until_parked();
    assert_eq!((stats(window, &cx).paints, renders(&cx)), (4, 4));
}

// --- cursor at the edge of the grid (spec §5.7) -------------------------------------------------

/// A wide cluster in the last two representable columns ends at column 65536, which does not
/// fit in `u16`. Painting a cursor on it must not overflow (a panic in debug builds).
#[gpui::test]
fn a_cursor_on_a_wide_cluster_at_the_last_column_is_painted(cx: &mut TestAppContext) {
    let mut snapshot = numbered_snapshot(u16::MAX, 3);
    // 65534 blanks, then a wide cluster: one cell more than the grid has.
    snapshot.rows[0] = GridRow::plain(format!("{}日", " ".repeat(65_534)));
    let cursor = |col, shape| Some(GridCursor { col, row: 0, shape, visible: true });
    snapshot.cursor = cursor(65_534, CursorShape::Block);
    let (window, mut cx) = open(cx, snapshot);
    assert_eq!(stats(window, &cx).paints, 1);

    let moves = [
        (u16::MAX, CursorShape::Block),
        (65_534, CursorShape::HollowBlock),
        (65_533, CursorShape::Bar),
        (u16::MAX, CursorShape::Underline),
    ];
    for (col, shape) in moves {
        set_snapshot(window, &mut cx, |snapshot| snapshot.cursor = cursor(col, shape));
    }
    assert_eq!(stats(window, &cx).paints, 5);
}

// --- accessibility (spec §7.5) ------------------------------------------------------------------

/// The grid element for `snapshot`, outside any window, with a cache of its own.
fn grid_element(snapshot: GridSnapshot, first_row: usize) -> impl Element {
    grid_element_with(snapshot, first_row, GridCache::new())
}

/// The grid element for `snapshot`, outside any window. A view builds a new element on every
/// render and hands each the same cache.
fn grid_element_with(snapshot: GridSnapshot, first_row: usize, cache: GridCache) -> impl Element {
    let metrics = CellMetrics { cell_width: px(6.), line_height: px(13.), baseline: px(10.) };
    terminal_grid(
        Arc::new(snapshot),
        Arc::new(TerminalTheme::dark()),
        GridOptions {
            id: GRID_ID.into(),
            label: "Terminal output".into(),
            font: gpui::font("Consolas"),
            font_size: FONT_SIZE,
            metrics,
            first_row,
            cache,
        },
    )
}

/// The AccessKit node GPUI builds for an element: it needs an id and a role (see `root.rs`).
fn node_of(element: &impl Element) -> (ElementId, Node) {
    let id = element.id().expect("the grid has an id, or it is left out of the tree");
    let role = element.a11y_role().expect("the grid has a role, or it is left out of the tree");
    let mut node = Node::new(role);
    element.write_a11y_info(&mut node);
    (id, node)
}

#[test]
fn the_region_is_one_named_node_that_carries_its_text() {
    let mut snapshot = numbered_snapshot(80, 3);
    snapshot.rows[1] = GridRow {
        text: "wrapped line, first half ".to_owned(),
        runs: vec![StyleRun { cells: 7, fg: CellColor::Indexed(2), ..StyleRun::default() }],
        soft_wrapped: true,
    };
    let expected = "row 0000 of plain text\nwrapped line, first half row 0002 of plain text";
    assert_eq!(region_text(&snapshot, 0), expected);

    let (id, node) = node_of(&grid_element(snapshot.clone(), 0));
    assert_eq!(id, ElementId::from(GRID_ID));
    assert_eq!(node.role(), Role::Terminal);
    // AccessKit names every node except a `Label` by its label (M0-07): the name is short,
    // and the text of the region is the value, as one string and not a node per cell.
    assert_eq!(node.label(), Some("Terminal output"));
    assert_eq!(node.value(), Some(expected));
    assert_eq!(node.author_id(), Some(GRID_ID), "the id is exposed outside the process");
    assert!(node.children().is_empty());

    // Rows before `first_row` are not on screen and not in the value.
    let (_, node) = node_of(&grid_element(snapshot, 2));
    assert_eq!(node.value(), Some("row 0002 of plain text"));
}

/// GPUI asks an element for its accessibility node on every frame while assistive technology
/// is connected. The text must not be assembled again each time.
#[test]
fn the_accessibility_text_is_built_once_per_revision() {
    let cache = GridCache::new();
    let snapshot = numbered_snapshot(80, 3);
    let value_of = |snapshot: &GridSnapshot, first_row: usize| {
        let element = grid_element_with(snapshot.clone(), first_row, cache.clone());
        node_of(&element).1.value().map(str::to_owned)
    };

    // Many frames of one revision: one build.
    for _ in 0..10 {
        assert_eq!(value_of(&snapshot, 0), Some(region_text(&snapshot, 0)));
    }
    assert_eq!(cache.stats().region_text_builds, 1);

    // Another first row is another text, once the refresh interval has passed (within it, a
    // region that keeps changing keeps its last text: the unit tests of `element.rs`).
    std::thread::sleep(A11Y_REFRESH_INTERVAL);
    let from_row_1 = "row 0001 of plain text\nrow 0002 of plain text";
    assert_eq!(value_of(&snapshot, 1).as_deref(), Some(from_row_1));
    assert_eq!(cache.stats().region_text_builds, 2);

    // A new revision is read again.
    std::thread::sleep(A11Y_REFRESH_INTERVAL);
    let mut next = snapshot.clone();
    next.rows[2].text.push_str(" changed");
    next.revision += 1;
    for _ in 0..10 {
        let value = value_of(&next, 0).expect("a value");
        assert!(value.ends_with("row 0002 of plain text changed"), "{value}");
    }
    assert_eq!(cache.stats().region_text_builds, 3);
}

#[test]
fn the_accessibility_text_is_bounded() {
    // Far more rows than a screen has, each as wide as the grid.
    let mut snapshot = numbered_snapshot(200, 20_000);
    for row in &mut snapshot.rows {
        row.text = format!("{:<200}|", row.text);
    }
    let (_, node) = node_of(&grid_element(snapshot, 0));
    let value = node.value().expect("a value");
    let mark = format!("\n{REGION_TEXT_TRUNCATED}");
    let body = value.strip_suffix(&mark).expect("a cut text says so");
    assert!(body.len() <= REGION_TEXT_MAX_BYTES, "{} bytes", body.len());
    assert!(body.lines().count() <= REGION_TEXT_MAX_ROWS);
    assert!(body.lines().all(|line| line.len() == 201), "rows are taken whole");
    assert!(body.starts_with("row 0000 of plain text"));
}

/// AT-SPI reads a region's text only through text runs (spec §8.5, Orca): one per line, each
/// with its line break but the last, and a length per character that adds up to its text.
#[test]
fn the_text_runs_are_the_lines_of_the_region_text() {
    let runs = text_runs("ab\ncé👍🏽\n\nz");
    let texts: Vec<&str> = runs.iter().map(|run| &*run.text).collect();
    assert_eq!(texts, ["ab\n", "cé👍🏽\n", "\n", "z"]);
    for run in &runs {
        let sum: usize = run.lengths.iter().map(|length| usize::from(*length)).sum();
        assert_eq!(sum, run.text.len(), "{:?}", run.text);
    }
    // One length per grapheme: the emoji with its skin tone is one character.
    assert_eq!(&*runs[1].lengths, &[1, 2, 8, 1]);
    // An empty text is one empty run, so the node still reads as text.
    let empty = text_runs("");
    assert_eq!(empty.len(), 1);
    assert!(empty[0].text.is_empty() && empty[0].lengths.is_empty());
    // A line break after a carriage return is one character with it.
    let crlf = text_runs("a\r\nb");
    assert_eq!(&*crlf[0].text, "a\r\n");
    assert_eq!(&*crlf[0].lengths, &[1, 2]);
    // A grapheme longer than 255 bytes is counted by its chars.
    let long = format!("e{}", "\u{301}".repeat(200));
    let runs = text_runs(&long);
    assert_eq!(runs[0].lengths.len(), 201);
}
