//! Real-run harness for the terminal grid element (WP M1-05; spec §7.2, §2.4 M-04 and M-07).
//!
//! It opens one window with a grid of mixed content and measures it on the real renderer:
//!
//! ```text
//! grid_demo --mode bench --cols 80  --rows 24 --frames 600
//! grid_demo --mode bench --cols 200 --rows 60 --frames 600
//! grid_demo --mode idle  --cols 80  --rows 24 --seconds 8
//! ```
//!
//! * `bench`: one row and the cursor change on every frame, and the view asks for the next
//!   animation frame, so the window repaints at the display refresh rate. After a warm-up the
//!   time between frames and the time to build a frame are recorded for `--frames` frames.
//! * `idle`: the content is static and the cursor does not blink. The paint counter is read
//!   one second after start and again `--seconds` later; it must not have moved.
//!
//! Both modes print `RESULT …` lines and quit by themselves. `grid_demo_measure.ps1` runs
//! them, samples CPU and memory from outside, and takes the screenshot.
//!
//! # The machine is in use by a person
//!
//! The demo must not interrupt whoever is at the machine (`docs/progress/wp/COMMON.md`):
//!
//! * The window opens **without the keyboard focus**, and the demo never activates itself.
//!   `--focus yes` is the only way to get a focused window, for a person who runs it by hand.
//! * The window opens **off the primary display** when a second display exists.
//!   `--display N` picks the N-th display instead.
//!
//! An unfocused window is not throttled here: the demo switches GPUI's frame-rate limit for
//! inactive windows off, or it would measure that limit.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use console_ui::terminal::{
    CellAttrs, CellColor, CellMetrics, CursorShape, DEFAULT_FONT_FAMILIES, GridCache, GridCursor,
    GridOptions, GridRow, GridSnapshot, GridStats, StyleRun, TerminalTheme, cluster_cells,
    clusters, grid_size_for, pick_family, terminal_font, terminal_grid,
};
use gpui::{
    App, AppContext as _, Bounds, Context, DisplayId, Font, IntoElement, Pixels, Render, Size,
    Subscription, TitlebarOptions, Window, WindowBounds, WindowOptions, canvas, div, prelude::*,
    px, size,
};

/// Frames drawn before recording starts: glyph atlas and caches are warm by then.
const WARMUP_FRAMES: u64 = 120;
/// The M-04 targets (spec §2.4): p95 of the frame time, and the longest frame allowed.
const M04_P95_MS: f64 = 16.7;
const M04_MAX_MS: f64 = 50.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Bench,
    Idle,
}

#[derive(Debug, Clone, Copy)]
struct Args {
    mode: Mode,
    cols: u16,
    rows: u16,
    font_size: f32,
    frames: usize,
    seconds: u64,
    /// Index of the display to open the window on. `None`: a display that is not the primary
    /// one if there is one (see [`choose_display`]).
    display: Option<usize>,
    /// Whether the window takes the keyboard focus when it opens. Off unless asked for.
    focus: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            mode: Mode::Idle,
            cols: 80,
            rows: 24,
            font_size: 13.,
            frames: 600,
            seconds: 8,
            display: None,
            focus: false,
        }
    }
}

fn parse_args(input: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = Args::default();
    let mut input = input.into_iter();
    while let Some(flag) = input.next() {
        let value = input.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let invalid = || format!("invalid value for {flag}: {value}");
        match flag.as_str() {
            "--mode" => {
                args.mode = match value.as_str() {
                    "bench" => Mode::Bench,
                    "idle" => Mode::Idle,
                    _ => return Err(invalid()),
                }
            }
            "--cols" => args.cols = value.parse().map_err(|_| invalid())?,
            "--rows" => args.rows = value.parse().map_err(|_| invalid())?,
            "--font-size" => args.font_size = value.parse().map_err(|_| invalid())?,
            "--frames" => args.frames = value.parse().map_err(|_| invalid())?,
            "--seconds" => args.seconds = value.parse().map_err(|_| invalid())?,
            "--display" => args.display = Some(value.parse().map_err(|_| invalid())?),
            "--focus" => {
                args.focus = match value.as_str() {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(invalid()),
                }
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if args.cols == 0
        || args.rows == 0
        || args.frames == 0
        || args.font_size.is_nan()
        || args.font_size <= 0.
    {
        return Err("cols, rows, frames and font-size must be positive".to_owned());
    }
    Ok(args)
}

/// The display to open the window on: the requested one, else the first display that is not
/// the primary one. `None` leaves the choice to GPUI, which uses the primary display; that
/// happens only when no other display exists or the requested index does not.
fn choose_display<Id: Copy + PartialEq>(
    requested: Option<usize>,
    displays: &[Id],
    primary: Option<Id>,
) -> Option<Id> {
    match requested {
        Some(index) => displays.get(index).copied(),
        None => displays.iter().copied().find(|display| Some(*display) != primary),
    }
}

/// The options the demo window is opened with. It never asks for the focus unless
/// `args.focus` is set.
fn window_options(
    args: &Args,
    display: Option<DisplayId>,
    content: Size<Pixels>,
    cx: &App,
) -> WindowOptions {
    let defaults = WindowOptions::default();
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(display, content, cx))),
        display_id: display,
        titlebar: Some(TitlebarOptions {
            title: Some(format!("grid_demo {}x{}", args.cols, args.rows).into()),
            ..Default::default()
        }),
        focus: args.focus,
        // GPUI limits an inactive window to about 30 frames per second. A measurement that
        // does not take the focus must not measure that limit.
        inactive_frame_interval: if args.focus { defaults.inactive_frame_interval } else { None },
        ..defaults
    }
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("grid_demo: {error}");
            std::process::exit(2);
        }
    };

    gpui_platform::application().run(move |cx: &mut App| {
        let family = pick_family(DEFAULT_FONT_FAMILIES, &cx.text_system().all_font_names());
        let font = terminal_font(family);

        // Size the window for the grid. The view measures again in the window; the two agree
        // when the scale factor is 1, and `RESULT` reports what was really painted.
        let font_size = px(args.font_size);
        let text_system = cx.text_system();
        let font_id = text_system.resolve_font(&font);
        let metrics = CellMetrics::from_font(
            text_system.em_advance(font_id, font_size).unwrap_or(font_size * 0.6),
            text_system.ascent(font_id, font_size),
            text_system.descent(font_id, font_size),
            1.,
        );
        let content = size(
            (metrics.cell_width * usize::from(args.cols)).ceil(),
            metrics.line_height * usize::from(args.rows),
        );

        let displays: Vec<DisplayId> = cx.displays().iter().map(|display| display.id()).collect();
        let primary = cx.primary_display().map(|display| display.id());
        let display = choose_display(args.display, &displays, primary);
        let options = window_options(&args, display, content, cx);
        let opened = cx.open_window(options, |window, cx| {
            cx.new(|cx| DemoView::new(args, font, family.to_owned(), window, cx))
        });
        // The application is never activated here: that would take the focus from whoever is
        // using the machine. `--focus yes` only lets the new window have it.
        if let Err(error) = opened {
            eprintln!("grid_demo: cannot open a window: {error}");
            cx.quit();
        }
    });
}

struct DemoView {
    args: Args,
    theme: Arc<TerminalTheme>,
    font: Font,
    family: String,
    cache: GridCache,
    /// The static part of the screen.
    rows: Vec<GridRow>,
    frame: u64,
    last_render: Option<Instant>,
    /// Time between the starts of two consecutive frames, in milliseconds.
    intervals: Vec<f64>,
    /// Time from the start of `render` to the end of the grid's paint, in milliseconds.
    build_times: Rc<RefCell<Vec<f64>>>,
    /// Time of the grid's prepaint and paint in each recorded frame, in milliseconds.
    prepaint_times: Rc<RefCell<Vec<f64>>>,
    paint_times: Rc<RefCell<Vec<f64>>>,
    stats_at_start: Option<GridStats>,
    finished: bool,
    idle_timer_started: bool,
    renders: u64,
    /// Times the window was activated or deactivated. GPUI redraws a window when that
    /// happens, so the idle check reports these next to its repaints.
    activation_changes: u64,
    _activation: Subscription,
}

impl DemoView {
    fn new(
        args: Args,
        font: Font,
        family: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rows = (0..args.rows).map(|row| mixed_row(usize::from(row), args.cols)).collect();
        let activation =
            cx.observe_window_activation(window, |view, _, _| view.activation_changes += 1);
        Self {
            args,
            theme: Arc::new(TerminalTheme::dark()),
            font,
            family,
            cache: GridCache::new(),
            rows,
            frame: 0,
            last_render: None,
            intervals: Vec::with_capacity(args.frames),
            build_times: Rc::new(RefCell::new(Vec::with_capacity(args.frames))),
            prepaint_times: Rc::new(RefCell::new(Vec::with_capacity(args.frames))),
            paint_times: Rc::new(RefCell::new(Vec::with_capacity(args.frames))),
            stats_at_start: None,
            finished: false,
            idle_timer_started: false,
            renders: 0,
            activation_changes: 0,
            _activation: activation,
        }
    }

    /// The snapshot of this frame: the static rows, one row that changes with the frame
    /// counter, and the cursor on it.
    fn snapshot(&self) -> GridSnapshot {
        let mut rows = self.rows.clone();
        let live = rows.len().saturating_sub(2);
        let mut cursor_col = 0;
        if self.args.mode == Mode::Bench {
            let (row, end) = live_row(self.frame, self.args.cols);
            rows[live] = row;
            cursor_col = end;
        }
        GridSnapshot {
            cols: self.args.cols,
            rows,
            cursor: Some(GridCursor {
                col: cursor_col,
                row: live,
                shape: CursorShape::Block,
                visible: true,
            }),
            revision: self.frame,
        }
    }

    fn describe(&self, window: &Window, metrics: &CellMetrics) -> String {
        let viewport = window.viewport_size();
        let (cols, rows) = grid_size_for(viewport, metrics);
        format!(
            "cols={} rows={} font=\"{}\" font_size={} cell={}x{} scale={} viewport={}x{} \
             fits={}x{} window_x={} focused={}",
            self.args.cols,
            self.args.rows,
            self.family,
            self.args.font_size,
            f32::from(metrics.cell_width),
            f32::from(metrics.line_height),
            window.scale_factor(),
            f32::from(viewport.width),
            f32::from(viewport.height),
            cols,
            rows,
            f32::from(window.bounds().origin.x),
            window.is_window_active(),
        )
    }

    fn report_bench(&self, window: &Window, metrics: &CellMetrics) {
        let stats = self.cache.stats();
        let start = self.stats_at_start.clone().unwrap_or_default();
        let frames = self.intervals.len() as f64;
        println!(
            "RESULT mode=bench {} frames={} painted_rows={:?} activation_changes={}",
            self.describe(window, metrics),
            frames,
            stats.last_painted_rows,
            self.activation_changes
        );

        let (p50, p95, max) = percentiles(&self.intervals);
        let over_p95_target = self.intervals.iter().filter(|ms| **ms > M04_P95_MS).count();
        let over_max_target = self.intervals.iter().filter(|ms| **ms > M04_MAX_MS).count();
        // A frame that took more than one and a half periods missed a refresh.
        let late = self.intervals.iter().filter(|ms| **ms > 1.5 * p50).count();
        println!(
            "RESULT frame_interval_ms p50={p50:.2} p95={p95:.2} max={max:.2} \
             frames_over_16.7ms={over_p95_target} frames_over_50ms={over_max_target} \
             frames_over_1.5_periods={late}"
        );
        let (p50, p95, max) = percentiles(&self.build_times.borrow());
        println!("RESULT frame_build_ms p50={p50:.3} p95={p95:.3} max={max:.3}");
        let (p50, p95, max) = percentiles(&self.prepaint_times.borrow());
        println!("RESULT grid_prepaint_ms p50={p50:.3} p95={p95:.3} max={max:.3}");
        let (p50, p95, max) = percentiles(&self.paint_times.borrow());
        println!("RESULT grid_paint_ms p50={p50:.3} p95={p95:.3} max={max:.3}");
        println!(
            "RESULT scene background_quads={} text_pieces={} regridded_runs={}",
            stats.last_background_quads, stats.last_text_pieces, stats.regridded_runs
        );
        let paints = stats.paints - start.paints;
        println!(
            "RESULT rows_shaped_per_paint={:.2} rows_reused_per_paint={:.2} paints={paints}",
            (stats.rows_shaped - start.rows_shaped) as f64 / paints.max(1) as f64,
            (stats.rows_reused - start.rows_reused) as f64 / paints.max(1) as f64,
        );
    }
}

impl Render for DemoView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        self.renders += 1;
        let metrics = CellMetrics::measure(&self.font, px(self.args.font_size), window);
        let recording = self.args.mode == Mode::Bench && self.frame >= WARMUP_FRAMES;

        match self.args.mode {
            Mode::Bench if !self.finished => {
                if self.frame == WARMUP_FRAMES {
                    self.stats_at_start = Some(self.cache.stats());
                }
                if recording && let Some(last) = self.last_render {
                    self.intervals.push(millis(now - last));
                }
                self.last_render = Some(now);
                self.frame += 1;
                if self.intervals.len() >= self.args.frames {
                    self.finished = true;
                    self.report_bench(window, &metrics);
                    cx.defer(|cx| cx.quit());
                } else {
                    window.request_animation_frame();
                }
            }
            Mode::Idle if !self.idle_timer_started => {
                self.idle_timer_started = true;
                let seconds = self.args.seconds;
                let description = self.describe(window, &metrics);
                cx.spawn(async move |this, cx| {
                    // Let the first frames settle, then watch an idle window.
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let sample = |view: &mut DemoView, _: &mut Context<DemoView>| {
                        (view.cache.stats(), view.renders, view.activation_changes)
                    };
                    let before = this.update(cx, sample);
                    cx.background_executor().timer(Duration::from_secs(seconds)).await;
                    let after = this.update(cx, sample);
                    if let (Ok((stats_before, renders_before, active_before)), Ok(after)) =
                        (before, after)
                    {
                        let (stats, renders, active) = after;
                        println!(
                            "RESULT mode=idle {description} seconds={seconds} painted_rows={:?}",
                            stats.last_painted_rows
                        );
                        println!(
                            "RESULT idle repaints_while_idle={} renders_while_idle={} \
                             activation_changes_while_idle={} paints_total={}",
                            stats.paints - stats_before.paints,
                            renders - renders_before,
                            active - active_before,
                            stats.paints
                        );
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }
            _ => {}
        }

        let grid = terminal_grid(
            Arc::new(self.snapshot()),
            Arc::clone(&self.theme),
            GridOptions {
                id: "grid-demo.screen".into(),
                label: "Terminal output".into(),
                font: self.font.clone(),
                font_size: px(self.args.font_size),
                metrics,
                first_row: 0,
                cache: self.cache.clone(),
            },
        );
        // Painted after the grid: the time from the start of `render` to here is the time the
        // UI thread needs to build the frame (GPUI's own scene submission comes after it).
        let build_times = Rc::clone(&self.build_times);
        let prepaint_times = Rc::clone(&self.prepaint_times);
        let paint_times = Rc::clone(&self.paint_times);
        let cache = self.cache.clone();
        let stopwatch = canvas(
            |_, _, _| (),
            move |_, (), _, _| {
                if recording {
                    build_times.borrow_mut().push(millis(now.elapsed()));
                    let stats = cache.stats();
                    prepaint_times.borrow_mut().push(millis(stats.last_prepaint));
                    paint_times.borrow_mut().push(millis(stats.last_paint));
                }
            },
        )
        .w(px(0.))
        .h(px(0.));

        div().size_full().flex().flex_col().bg(self.theme.background).child(grid).child(stopwatch)
    }
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

/// `(p50, p95, max)` of `samples`, by the nearest-rank method.
fn percentiles(samples: &[f64]) -> (f64, f64, f64) {
    if samples.is_empty() {
        return (f64::NAN, f64::NAN, f64::NAN);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank =
        |p: f64| sorted[((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1];
    (rank(0.50), rank(0.95), sorted[sorted.len() - 1])
}

// --- content ------------------------------------------------------------------------------------

/// Builds a row cell by cell, so that text and style runs always agree with the grid.
struct RowBuilder {
    row: GridRow,
    cols: u16,
    used: u16,
}

impl RowBuilder {
    fn new(cols: u16) -> Self {
        Self { row: GridRow::default(), cols, used: 0 }
    }

    /// Appends `text` in one style, as far as it fits.
    fn push(&mut self, text: &str, fg: CellColor, bg: CellColor, attrs: CellAttrs) -> &mut Self {
        let mut cells = 0;
        for cluster in clusters(text) {
            let end = u32::from(self.used) + u32::from(cells) + u32::from(cluster.cells);
            if end > u32::from(self.cols) {
                break;
            }
            self.row.text.push_str(cluster.text);
            cells += cluster.cells;
        }
        if cells > 0 {
            self.row.runs.push(StyleRun { cells, fg, bg, attrs, hyperlink: 0 });
            self.used += cells;
        }
        self
    }

    fn plain(&mut self, text: &str) -> &mut Self {
        self.push(text, CellColor::Default, CellColor::Default, CellAttrs::default())
    }

    fn fg(&mut self, text: &str, fg: CellColor) -> &mut Self {
        self.push(text, fg, CellColor::Default, CellAttrs::default())
    }

    fn attrs(&mut self, text: &str, attrs: CellAttrs) -> &mut Self {
        self.push(text, CellColor::Default, CellColor::Default, attrs)
    }

    /// Repeats `text` until the row is full.
    fn fill(&mut self, text: &str) -> &mut Self {
        let width: u16 = clusters(text).map(|cluster| cluster.cells).sum();
        while width > 0 && u32::from(self.used) + u32::from(width) <= u32::from(self.cols) {
            self.plain(text);
        }
        self
    }

    fn remaining(&self) -> u16 {
        self.cols - self.used
    }

    fn finish(&mut self) -> GridRow {
        let row = std::mem::take(&mut self.row);
        debug_assert_eq!(row.mismatch(self.cols), None, "the demo builds valid rows");
        row
    }
}

const RED: CellColor = CellColor::Indexed(1);
const GREEN: CellColor = CellColor::Indexed(2);
const YELLOW: CellColor = CellColor::Indexed(3);
const BLUE: CellColor = CellColor::Indexed(4);
const MAGENTA: CellColor = CellColor::Indexed(5);
const CYAN: CellColor = CellColor::Indexed(6);

/// Row `index` of the static screen: ten kinds of content, repeated down the screen.
fn mixed_row(index: usize, cols: u16) -> GridRow {
    let mut row = RowBuilder::new(cols);
    let plain = CellAttrs::default();
    match index % 10 {
        // A prompt and a command.
        0 => row
            .fg("philip@console", GREEN)
            .plain(":")
            .fg("~/src/console", BLUE)
            .fg(" (main)", MAGENTA)
            .plain(&format!(" $ cargo nextest run -p console-ui  # line {index}"))
            .finish(),
        // Plain ASCII, as a directory listing.
        1 => row
            .plain(&format!("-rw-r--r-- 1 philip staff {:>7} Nov 14 10:{:02} ", index * 4099, index % 60))
            .fg(&format!("terminal_{index:03}.rs"), CYAN)
            .finish(),
        // The 256-colour palette as backgrounds: every cell its own rectangle.
        2 => {
            let mut color = (index * 7 % 240) as u8;
            while row.remaining() > 0 {
                let fg = CellColor::Indexed(if color.is_multiple_of(2) { 15 } else { 0 });
                row.push(&format!("{}", color % 10), fg, CellColor::Indexed(16 + color % 240), plain);
                color = color.wrapping_add(1);
            }
            row.finish()
        }
        // A 24-bit gradient.
        3 => {
            let cols_f = f32::from(cols.max(1));
            for col in 0..cols {
                let t = f32::from(col) / cols_f;
                let bg = CellColor::Rgb((255. * t) as u8, (160. * (1. - t)) as u8, 200);
                row.push("▄", CellColor::Rgb(30, (255. * t) as u8, 90), bg, plain);
            }
            row.finish()
        }
        // A box-drawing table.
        4 => {
            row.plain("┌──────────┬──────────┐ ├─ ");
            row.fg(&format!("block {index:>4}"), YELLOW).plain(" ─┤ ");
            row.fill("░▒▓█▓▒").finish()
        }
        // CJK: wide characters between narrow ones.
        5 => row
            .fg("日本語のテキスト", YELLOW)
            .plain(" mixed with ASCII, 中文字符 and 한국어 텍스트, ")
            .fill("表示幅 2 ")
            .finish(),
        // Emoji sequences, combining marks, right-to-left letters, fallback symbols.
        6 => row
            .plain("emoji \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} \u{1f1f8}\u{1f1ea} ")
            .plain("\u{1f44d}\u{1f3fd} \u{2764}\u{fe0f} \u{1f680}  combining e\u{301} a\u{308} n\u{303} ")
            .plain("\u{e01}\u{e35}\u{e49}  rtl \u{5e9}\u{5dc}\u{5d5}\u{5dd} ")
            .plain("\u{633}\u{644}\u{627}\u{645}  symbols → ✓ ✗ ⣿ λ ∑ ≠")
            .finish(),
        // Every attribute.
        7 => row
            .attrs("bold", CellAttrs { bold: true, ..plain })
            .plain(" ")
            .attrs("italic", CellAttrs { italic: true, ..plain })
            .plain(" ")
            .attrs("underline", CellAttrs { underline: true, ..plain })
            .plain(" ")
            .attrs("strike", CellAttrs { strikethrough: true, ..plain })
            .plain(" ")
            .attrs("dim", CellAttrs { dim: true, ..plain })
            .plain(" ")
            .attrs("inverse", CellAttrs { inverse: true, ..plain })
            .plain(" [")
            .attrs("hidden", CellAttrs { hidden: true, ..plain })
            .plain("] ")
            .push("bold italic red on blue", RED, BLUE, CellAttrs { bold: true, italic: true, ..plain })
            .plain(" ")
            .push("error:", RED, CellColor::Default, CellAttrs { bold: true, underline: true, ..plain })
            .plain(" exit status 1")
            .finish(),
        // A full line of text in many colours: many style runs in one shaped line.
        8 => {
            let words = ["the", "quick", "brown", "fox", "jumps", "over", "the", "lazy", "dog"];
            let mut word = index;
            while row.remaining() > 0 {
                row.fg(words[word % words.len()], CellColor::Indexed((1 + word % 14) as u8)).plain(" ");
                word += 1;
            }
            row.finish()
        }
        // A blank row.
        _ => row.finish(),
    }
}

/// The row that changes on every frame, and the column after its text (for the cursor).
fn live_row(frame: u64, cols: u16) -> (GridRow, u16) {
    const SPINNER: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
    let mut row = RowBuilder::new(cols);
    row.fg(SPINNER[(frame % 8) as usize], CYAN)
        .plain(" frame ")
        .fg(&format!("{frame:>6}"), YELLOW)
        .plain("  ");
    // A progress bar that moves, so the changed cells are spread over the row.
    let width = row.remaining().saturating_sub(2);
    let filled = (frame % u64::from(width.max(1))) as u16;
    row.push(&"█".repeat(usize::from(filled)), GREEN, CellColor::Default, CellAttrs::default());
    let end = cols - row.remaining();
    debug_assert_eq!(cluster_cells("█"), 1);
    (row.finish(), end.min(cols - 1))
}

#[cfg(test)]
mod tests {
    //! The demo must not disturb the person at the machine (`docs/progress/wp/COMMON.md`).
    //! These tests pin that without opening a window: `Cargo.toml` sets `test = true` for this
    //! example, so they run with the crate's other tests.

    use gpui::TestAppContext;

    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse_args(list.iter().map(|argument| (*argument).to_owned()))
    }

    #[test]
    fn the_window_takes_the_focus_only_when_asked() {
        assert!(!Args::default().focus);
        assert!(!args(&[]).unwrap().focus);
        assert!(!args(&["--mode", "bench", "--cols", "200", "--rows", "60"]).unwrap().focus);
        assert!(!args(&["--focus", "no"]).unwrap().focus);
        assert!(args(&["--focus", "yes"]).unwrap().focus);
        assert!(args(&["--focus", "maybe"]).is_err());
        assert!(args(&["--focus"]).is_err());
    }

    #[test]
    fn the_window_avoids_the_primary_display_when_there_is_another() {
        // Displays are numbers here; `7` is the primary one.
        assert_eq!(choose_display(None, &[7, 9], Some(7)), Some(9));
        assert_eq!(choose_display(None, &[9, 7], Some(7)), Some(9));
        assert_eq!(choose_display(None, &[7, 9, 11], Some(9)), Some(7));
        // One display: there is nothing to avoid, and GPUI uses the primary display.
        assert_eq!(choose_display(None, &[7], Some(7)), None);
        assert_eq!(choose_display::<u32>(None, &[], None), None);
        // An explicit `--display N` wins, the primary display included.
        assert_eq!(choose_display(Some(0), &[7, 9], Some(7)), Some(7));
        assert_eq!(choose_display(Some(1), &[7, 9], Some(7)), Some(9));
        assert_eq!(choose_display(Some(5), &[7, 9], Some(7)), None);
        assert_eq!(args(&["--display", "1"]).unwrap().display, Some(1));
        assert_eq!(args(&[]).unwrap().display, None);
    }

    #[gpui::test]
    fn window_options_ask_for_the_focus_only_when_asked(cx: &mut TestAppContext) {
        let content = size(px(610.), px(384.));

        let quiet = cx.update(|cx| window_options(&Args::default(), None, content, cx));
        assert!(!quiet.focus, "the default window must not take the focus");
        assert_eq!(quiet.inactive_frame_interval, None, "or the bench measures GPUI's limit");

        let asked = Args { focus: true, ..Args::default() };
        let focused = cx.update(|cx| window_options(&asked, None, content, cx));
        assert!(focused.focus);
        assert_eq!(
            focused.inactive_frame_interval,
            WindowOptions::default().inactive_frame_interval
        );
    }

    /// The demo never activates the application, whatever its arguments: activating would
    /// pull the window to the foreground. A call cannot be observed without a real window,
    /// so this reads the source.
    #[test]
    fn the_demo_never_activates_the_application() {
        let source = include_str!("grid_demo.rs");
        // Built at run time, so that this test does not contain what it looks for.
        for call in [["cx.acti", "vate("].concat(), [".activate_", "window("].concat()] {
            assert!(!source.contains(&call), "grid_demo must not call `{call}..)`");
        }
    }

    #[test]
    fn the_demo_content_fits_its_grid() {
        for cols in [1u16, 2, 3, 7, 80, 200] {
            for index in 0..20 {
                assert_eq!(mixed_row(index, cols).mismatch(cols), None, "row {index}, {cols} cols");
            }
            for frame in [0u64, 1, 7, 599, 100_000] {
                let (row, cursor) = live_row(frame, cols);
                assert_eq!(row.mismatch(cols), None, "live row, frame {frame}, {cols} cols");
                assert!(cursor < cols);
            }
        }
    }
}
