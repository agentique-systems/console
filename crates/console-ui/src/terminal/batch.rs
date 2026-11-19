//! From a grid row to what is painted: clusters on columns, merged text runs and merged
//! background rectangles (spec §8.2 "glyph shaping, cluster measurement, and text runs are cached").
//!
//! Everything here is a pure function of the row, so it is tested without a window.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;

use super::snapshot::{CellAttrs, CellColor, GridRow, StyleRun};

/// One grapheme cluster of a row and the cells it occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GridCluster<'a> {
    /// Column of the first cell of the cluster.
    pub col: u16,
    /// Number of cells the cluster occupies: 2 for a wide cluster, otherwise 1.
    pub cells: u16,
    /// Byte range of the cluster in the row text.
    pub bytes: Range<usize>,
    /// The cluster itself.
    pub text: &'a str,
}

/// Number of cells a grapheme cluster occupies: 0, 1 or 2 (spec §8.2 "one Unicode width and
/// grapheme function shared with the emulator adapter").
///
/// This is `console_text::cluster_cells`, the width the emulator and the wrapping of finished
/// output use: CJK ideographs, emoji and emoji sequences joined by ZWJ are wide; a base
/// character with combining marks is as wide as its base; a lone zero-width cluster takes no
/// cell. A control character, which a row from the daemon never holds, takes one cell, so that
/// a malformed row cannot make clusters overlap.
#[must_use]
pub fn cluster_cells(cluster: &str) -> u16 {
    if cluster.chars().any(char::is_control) { 1 } else { console_text::cluster_cells(cluster) }
}

/// Splits a row text into extended grapheme clusters and assigns each its column.
///
/// Combining marks and ZWJ sequences stay in one cluster. Clusters keep their logical order:
/// right-to-left text is **not** reordered, each cluster sits in the cell the terminal put it
/// in. The iterator ends before a cluster whose column does not fit in `u16`.
pub fn clusters(text: &str) -> impl Iterator<Item = GridCluster<'_>> {
    let mut next_col: u32 = 0;
    text.grapheme_indices(true).map_while(move |(start, cluster)| {
        let col = u16::try_from(next_col).ok()?;
        let cells = cluster_cells(cluster);
        next_col += u32::from(cells);
        Some(GridCluster { col, cells, bytes: start..start + cluster.len(), text: cluster })
    })
}

/// How the glyphs of a text run are put on the cell grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Every cluster of the run is a single character, one cell wide, left-to-right, from a
    /// range a monospace terminal font covers (printable ASCII, Latin, Greek, Cyrillic, box
    /// drawing, block elements). The run is shaped in one call with GPUI's `force_width`,
    /// which puts the n-th glyph on the n-th cell.
    Grid,
    /// A single cluster that needs its own shaping call: wide, made of several code points,
    /// right-to-left, or a symbol likely to come from a fallback font. It is placed at its own
    /// column, so nothing it does can move its neighbours.
    Cluster,
}

/// A run of text to shape and paint in one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextPaint {
    /// Column of the first cell.
    pub col: u16,
    /// Width in cells.
    pub cells: u16,
    /// Byte range of the run in the row text.
    pub bytes: Range<usize>,
    /// Foreground colour, before `inverse`.
    pub fg: CellColor,
    /// Background colour, before `inverse`.
    pub bg: CellColor,
    /// Character attributes.
    pub attrs: CellAttrs,
    /// How the glyphs are placed.
    pub placement: Placement,
}

/// A filled rectangle behind a run of cells.
///
/// The colour is `resolve_color(color, theme, is_fg)`: for `inverse` cells the rectangle shows
/// the cells' *foreground* colour, so `is_fg` is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundPaint {
    /// Column of the first cell.
    pub col: u16,
    /// Width in cells.
    pub cells: u16,
    /// The cell colour the rectangle is filled with.
    pub color: CellColor,
    /// Whether `color` resolves as a foreground (true for `inverse` cells).
    pub is_fg: bool,
}

/// One paint operation of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaintRun {
    /// A background rectangle. All of a row's rectangles come before its text.
    Background(BackgroundPaint),
    /// A text run.
    Text(TextPaint),
}

/// The style of a cell: what a [`StyleRun`] says apart from its length.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Style {
    fg: CellColor,
    bg: CellColor,
    attrs: CellAttrs,
}

/// Walks the style runs of a row by increasing column.
struct StyleCursor<'a> {
    runs: std::slice::Iter<'a, StyleRun>,
    current: Style,
    /// First column after the current run.
    end: u32,
}

impl<'a> StyleCursor<'a> {
    fn new(runs: &'a [StyleRun]) -> Self {
        Self { runs: runs.iter(), current: Style::default(), end: 0 }
    }

    /// The style at `col`, which must not decrease between calls. Columns the runs do not
    /// cover have the default style.
    fn at(&mut self, col: u16) -> Style {
        while u32::from(col) >= self.end {
            match self.runs.next() {
                Some(run) => {
                    self.current = Style { fg: run.fg, bg: run.bg, attrs: run.attrs };
                    self.end += u32::from(run.cells);
                }
                None => return Style::default(),
            }
        }
        self.current
    }
}

/// Whether a cluster can be part of a [`Placement::Grid`] run.
fn is_grid_safe(cluster: &str) -> bool {
    let mut chars = cluster.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    // U+00AD (soft hyphen) is left out: fonts may shape it to nothing.
    matches!(
        c,
        ' '..='~'
            | '\u{a1}'..='\u{ac}'
            | '\u{ae}'..='\u{24f}'
            | '\u{370}'..='\u{3ff}'
            | '\u{400}'..='\u{4ff}'
            | '\u{2500}'..='\u{259f}'
    ) && cluster_cells(cluster) == 1
}

/// Turns a row into paint operations: merged background rectangles, then merged text runs
/// (spec §8.2).
///
/// * **Backgrounds** follow the style runs. Adjacent cells with the same background merge
///   into one rectangle; cells with the default background (and not `inverse`) produce none.
/// * **Text** is split into runs of one style. Adjacent [`Placement::Grid`] clusters of equal
///   style merge; every other cluster is a run of its own. A wide cluster counts two cells.
///   `hidden` text and runs of blanks produce no text run, and the row's trailing blanks are
///   dropped unless they are underlined or struck through. A row shorter than `cols` is never
///   padded.
///
/// # Rows that do not fit
///
/// The snapshot comes from another process, so a row that contradicts its grid must not bring
/// the UI down, in debug builds either. This function therefore **never panics and has no
/// debug assertion**; it clamps:
///
/// * clusters and run cells at or beyond `cols` are dropped (a wide cluster that would
///   straddle the last column is dropped whole);
/// * text the runs do not cover is painted in the default style;
/// * a wide cluster that straddles two runs takes the style of its first cell;
/// * control characters occupy their cell and paint nothing.
///
/// [`GridRow::mismatch`] reports these cases. Producers assert on it:
/// `debug_assert_eq!(row.mismatch(cols), None)`.
#[must_use]
pub fn batch_row(row: &GridRow, cols: u16) -> Vec<PaintRun> {
    let mut runs: Vec<PaintRun> = Vec::new();
    push_backgrounds(&row.runs, cols, &mut runs);

    let mut text: Vec<TextPaint> = Vec::new();
    let mut styles = StyleCursor::new(&row.runs);
    for cluster in clusters(&row.text) {
        if u32::from(cluster.col) + u32::from(cluster.cells) > u32::from(cols) {
            break;
        }
        let style = styles.at(cluster.col);
        if style.attrs.hidden || cluster.text.chars().any(char::is_control) {
            continue;
        }
        let placement =
            if is_grid_safe(cluster.text) { Placement::Grid } else { Placement::Cluster };
        match text.last_mut() {
            Some(last)
                if placement == Placement::Grid
                    && last.placement == Placement::Grid
                    && last.col + last.cells == cluster.col
                    && (Style { fg: last.fg, bg: last.bg, attrs: last.attrs }) == style =>
            {
                last.cells += cluster.cells;
                last.bytes.end = cluster.bytes.end;
            }
            _ => text.push(TextPaint {
                col: cluster.col,
                cells: cluster.cells,
                bytes: cluster.bytes,
                fg: style.fg,
                bg: style.bg,
                attrs: style.attrs,
                placement,
            }),
        }
    }

    // Blanks paint nothing unless a line is drawn through or under them.
    let draws_blanks = |run: &TextPaint| run.attrs.underline || run.attrs.strikethrough;
    text.retain(|run| {
        draws_blanks(run) || !row.text[run.bytes.clone()].trim_matches(' ').is_empty()
    });
    if let Some(last) = text.last_mut()
        && last.placement == Placement::Grid
        && !draws_blanks(last)
    {
        // A Grid run has one byte and one cell per blank, and `retain` left a non-blank in it.
        let run_text = &row.text[last.bytes.clone()];
        let blanks = run_text.len() - run_text.trim_end_matches(' ').len();
        last.bytes.end -= blanks;
        last.cells = last.cells.saturating_sub(u16::try_from(blanks).unwrap_or(u16::MAX));
    }

    runs.extend(text.into_iter().map(PaintRun::Text));
    runs
}

/// Appends the merged background rectangles of `style_runs`, clamped to `cols`.
fn push_backgrounds(style_runs: &[StyleRun], cols: u16, out: &mut Vec<PaintRun>) {
    let mut col: u16 = 0;
    let mut open: Option<BackgroundPaint> = None;
    for run in style_runs {
        let cells = run.cells.min(cols - col);
        if cells == 0 {
            if col == cols {
                break;
            }
            continue;
        }
        let fill = if run.attrs.inverse {
            Some((run.fg, true))
        } else {
            (run.bg != CellColor::Default).then_some((run.bg, false))
        };
        match (&mut open, fill) {
            (Some(rect), Some((color, is_fg))) if rect.color == color && rect.is_fg == is_fg => {
                rect.cells += cells;
            }
            (_, fill) => {
                out.extend(open.take().map(PaintRun::Background));
                open = fill.map(|(color, is_fg)| BackgroundPaint { col, cells, color, is_fg });
            }
        }
        col += cells;
    }
    out.extend(open.map(PaintRun::Background));
}

/// Why a row does not fit its grid; see [`GridRow::mismatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowMismatch {
    /// The text needs `columns` columns, more than the grid has.
    TextTooWide {
        /// Columns the text occupies.
        columns: u32,
    },
    /// The style runs cover `columns` columns, more than the grid has.
    RunsTooWide {
        /// Columns the runs cover.
        columns: u32,
    },
    /// A style run begins at the second cell of the wide cluster at `col`.
    RunSplitsCluster {
        /// Column of the first cell of the cluster.
        col: u16,
    },
    /// The text has a control character at `col`.
    ControlCharacter {
        /// Column of the control character.
        col: u16,
    },
}

impl GridRow {
    /// Checks that the row fits a grid of `cols` columns, and returns the first problem.
    ///
    /// [`batch_row`] paints a mismatched row anyway (clamped). This check is for producers and
    /// tests: `debug_assert_eq!(row.mismatch(cols), None)`.
    #[must_use]
    pub fn mismatch(&self, cols: u16) -> Option<RowMismatch> {
        let text_columns: u32 =
            self.text.graphemes(true).map(|cluster| u32::from(cluster_cells(cluster))).sum();
        if text_columns > u32::from(cols) {
            return Some(RowMismatch::TextTooWide { columns: text_columns });
        }
        let run_columns: u32 = self.runs.iter().map(|run| u32::from(run.cells)).sum();
        if run_columns > u32::from(cols) {
            return Some(RowMismatch::RunsTooWide { columns: run_columns });
        }

        let mut boundaries = self.runs.iter().scan(0u32, |end, run| {
            *end += u32::from(run.cells);
            Some(*end)
        });
        let mut boundary = boundaries.next();
        for cluster in clusters(&self.text) {
            if cluster.text.chars().any(char::is_control) {
                return Some(RowMismatch::ControlCharacter { col: cluster.col });
            }
            while boundary.is_some_and(|end| end <= u32::from(cluster.col)) {
                boundary = boundaries.next();
            }
            if cluster.cells == 2 && boundary == Some(u32::from(cluster.col) + 1) {
                return Some(RowMismatch::RunSplitsCluster { col: cluster.col });
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: CellColor = CellColor::Indexed(1);
    const BLUE: CellColor = CellColor::Rgb(0, 0, 255);

    fn run(cells: u16, fg: CellColor, bg: CellColor) -> StyleRun {
        StyleRun { cells, fg, bg, attrs: CellAttrs::default(), hyperlink: 0 }
    }

    fn row(text: &str, runs: Vec<StyleRun>) -> GridRow {
        GridRow { text: text.to_owned(), runs, soft_wrapped: false }
    }

    fn texts(runs: &[PaintRun]) -> Vec<&TextPaint> {
        runs.iter()
            .filter_map(|run| match run {
                PaintRun::Text(text) => Some(text),
                PaintRun::Background(_) => None,
            })
            .collect()
    }

    fn backgrounds(runs: &[PaintRun]) -> Vec<BackgroundPaint> {
        runs.iter()
            .filter_map(|run| match run {
                PaintRun::Background(background) => Some(*background),
                PaintRun::Text(_) => None,
            })
            .collect()
    }

    /// `(column, cells, text)` of every text run.
    fn spans<'a>(row: &'a GridRow, runs: &[PaintRun]) -> Vec<(u16, u16, &'a str)> {
        texts(runs).iter().map(|run| (run.col, run.cells, &row.text[run.bytes.clone()])).collect()
    }

    /// `(column, cells)` of every cluster.
    fn columns(text: &str) -> Vec<(u16, u16)> {
        clusters(text).map(|cluster| (cluster.col, cluster.cells)).collect()
    }

    // --- batch_row: merging and splitting ---------------------------------------------------

    #[test]
    fn adjacent_equal_styles_merge_into_one_text_run() {
        let row = row(
            "hello world",
            vec![run(5, RED, CellColor::Default), run(6, RED, CellColor::Default)],
        );
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 11, "hello world")]);
        assert_eq!(texts(&runs)[0].fg, RED);
        assert_eq!(texts(&runs)[0].placement, Placement::Grid);
        assert_eq!(row.mismatch(80), None);
    }

    #[test]
    fn text_runs_split_at_style_changes() {
        let bold = CellAttrs { bold: true, ..CellAttrs::default() };
        let row = row(
            "abcdefgh",
            vec![
                run(2, RED, CellColor::Default),
                run(2, BLUE, CellColor::Default),
                StyleRun { cells: 2, fg: BLUE, bg: CellColor::Default, attrs: bold, hyperlink: 0 },
                run(2, BLUE, RED),
            ],
        );
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 2, "ab"), (2, 2, "cd"), (4, 2, "ef"), (6, 2, "gh")]);
        let texts = texts(&runs);
        assert_eq!(texts[0].fg, RED);
        assert_eq!(texts[1].fg, BLUE);
        assert!(texts[2].attrs.bold && !texts[1].attrs.bold);
        assert_eq!(texts[3].bg, RED);
    }

    #[test]
    fn a_hyperlink_does_not_split_what_is_painted() {
        // Links are carried in the snapshot and not drawn yet, so they do not cut text runs
        // or rectangles.
        let linked = StyleRun { cells: 4, fg: RED, bg: BLUE, hyperlink: 9, ..StyleRun::default() };
        let row = row("see docs here", vec![run(4, RED, BLUE), linked, run(5, RED, BLUE)]);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 13, "see docs here")]);
        assert_eq!(
            backgrounds(&runs),
            [BackgroundPaint { col: 0, cells: 13, color: BLUE, is_fg: false }]
        );
    }

    #[test]
    fn a_short_row_is_not_padded_with_text() {
        let row = row("ab", vec![run(2, RED, CellColor::Default)]);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 2, "ab")]);
        assert_eq!(backgrounds(&runs), []);

        let empty = GridRow::default();
        assert_eq!(batch_row(&empty, 80), []);
    }

    #[test]
    fn trailing_blanks_are_not_shaped_but_leading_and_inner_blanks_are_kept() {
        let row = row("  ls  -la      ", vec![]);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 9, "  ls  -la")]);

        let blank = GridRow::plain("        ");
        assert_eq!(batch_row(&blank, 80), []);
    }

    #[test]
    fn blank_runs_are_dropped_unless_a_line_is_drawn_on_them() {
        let underline = CellAttrs { underline: true, ..CellAttrs::default() };
        let strike = CellAttrs { strikethrough: true, ..CellAttrs::default() };
        let row = row(
            "a      b   ",
            vec![
                run(1, RED, CellColor::Default),
                run(2, BLUE, CellColor::Default),
                StyleRun { cells: 2, attrs: underline, ..StyleRun::default() },
                run(2, BLUE, CellColor::Default),
                run(1, RED, CellColor::Default),
                StyleRun { cells: 3, attrs: strike, ..StyleRun::default() },
            ],
        );
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 1, "a"), (3, 2, "  "), (7, 1, "b"), (8, 3, "   ")]);
    }

    #[test]
    fn hidden_text_is_not_painted_but_keeps_its_background() {
        let hidden = CellAttrs { hidden: true, ..CellAttrs::default() };
        let row = row(
            "abSECRETcd",
            vec![
                StyleRun::plain(2),
                StyleRun { cells: 6, fg: RED, bg: BLUE, attrs: hidden, hyperlink: 0 },
                StyleRun::plain(2),
            ],
        );
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 2, "ab"), (8, 2, "cd")]);
        assert_eq!(
            backgrounds(&runs),
            [BackgroundPaint { col: 2, cells: 6, color: BLUE, is_fg: false }]
        );
    }

    // --- batch_row: backgrounds ---------------------------------------------------------------

    #[test]
    fn background_rectangles_merge_and_skip_the_default_background() {
        let bold = CellAttrs { bold: true, ..CellAttrs::default() };
        let row = row(
            "0123456789",
            vec![
                run(2, RED, CellColor::Default),
                run(2, RED, BLUE),
                // Same background, other foreground and attributes: one rectangle.
                StyleRun { cells: 3, fg: CellColor::Default, bg: BLUE, attrs: bold, hyperlink: 0 },
                run(1, RED, CellColor::Default),
                run(2, RED, RED),
            ],
        );
        let runs = batch_row(&row, 80);
        assert_eq!(
            backgrounds(&runs),
            [
                BackgroundPaint { col: 2, cells: 5, color: BLUE, is_fg: false },
                BackgroundPaint { col: 8, cells: 2, color: RED, is_fg: false },
            ]
        );
        // Rectangles come before text, so text is painted over them.
        let first_text = runs.iter().position(|run| matches!(run, PaintRun::Text(_))).unwrap();
        assert!(runs[..first_text].iter().all(|run| matches!(run, PaintRun::Background(_))));
        assert!(runs[first_text..].iter().all(|run| matches!(run, PaintRun::Text(_))));
    }

    #[test]
    fn equal_backgrounds_that_are_not_adjacent_do_not_merge() {
        let row = row("abc", vec![run(1, RED, BLUE), StyleRun::plain(1), run(1, RED, BLUE)]);
        assert_eq!(
            backgrounds(&batch_row(&row, 80)),
            [
                BackgroundPaint { col: 0, cells: 1, color: BLUE, is_fg: false },
                BackgroundPaint { col: 2, cells: 1, color: BLUE, is_fg: false },
            ]
        );
    }

    #[test]
    fn inverse_cells_get_a_rectangle_in_their_foreground_color() {
        let inverse = CellAttrs { inverse: true, ..CellAttrs::default() };
        let row = row(
            "abcd",
            vec![
                StyleRun {
                    cells: 2,
                    fg: CellColor::Default,
                    bg: CellColor::Default,
                    attrs: inverse,
                    hyperlink: 0,
                },
                StyleRun { cells: 2, fg: RED, bg: BLUE, attrs: inverse, hyperlink: 0 },
            ],
        );
        assert_eq!(
            backgrounds(&batch_row(&row, 80)),
            [
                BackgroundPaint { col: 0, cells: 2, color: CellColor::Default, is_fg: true },
                BackgroundPaint { col: 2, cells: 2, color: RED, is_fg: true },
            ]
        );
    }

    #[test]
    fn backgrounds_may_extend_past_the_text() {
        let row = row("ab", vec![run(10, CellColor::Default, BLUE)]);
        let runs = batch_row(&row, 80);
        assert_eq!(
            backgrounds(&runs),
            [BackgroundPaint { col: 0, cells: 10, color: BLUE, is_fg: false }]
        );
        assert_eq!(spans(&row, &runs), [(0, 2, "ab")]);
        assert_eq!(row.mismatch(80), None, "erased cells with a background are a valid row");
    }

    // --- batch_row: rows that do not fit --------------------------------------------------------

    #[test]
    fn text_and_runs_beyond_the_grid_are_clamped() {
        let row = row("0123456789", vec![run(4, RED, BLUE), run(600, RED, RED)]);
        let runs = batch_row(&row, 6);
        assert_eq!(spans(&row, &runs), [(0, 4, "0123"), (4, 2, "45")]);
        assert_eq!(
            backgrounds(&runs),
            [
                BackgroundPaint { col: 0, cells: 4, color: BLUE, is_fg: false },
                BackgroundPaint { col: 4, cells: 2, color: RED, is_fg: false },
            ]
        );
        assert_eq!(row.mismatch(6), Some(RowMismatch::TextTooWide { columns: 10 }));
        assert_eq!(row.mismatch(10), Some(RowMismatch::RunsTooWide { columns: 604 }));
    }

    #[test]
    fn run_cell_counts_that_overflow_u16_do_not_panic() {
        let row =
            row("ab", vec![run(u16::MAX, RED, BLUE), run(u16::MAX, RED, RED), run(9, RED, BLUE)]);
        let runs = batch_row(&row, u16::MAX);
        assert_eq!(
            backgrounds(&runs),
            [BackgroundPaint { col: 0, cells: u16::MAX, color: BLUE, is_fg: false }]
        );
        assert_eq!(spans(&row, &runs), [(0, 2, "ab")]);
    }

    #[test]
    fn text_the_runs_do_not_cover_is_painted_in_the_default_style() {
        let row = row("abcdef", vec![run(2, RED, BLUE)]);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 2, "ab"), (2, 4, "cdef")]);
        assert_eq!(texts(&runs)[1].fg, CellColor::Default);
        assert_eq!(texts(&runs)[1].bg, CellColor::Default);
        assert_eq!(
            backgrounds(&runs),
            [BackgroundPaint { col: 0, cells: 2, color: BLUE, is_fg: false }]
        );
    }

    #[test]
    fn zero_width_grid_and_zero_cell_runs_are_handled() {
        let row = row("abc", vec![run(0, RED, BLUE), run(3, RED, BLUE), run(0, BLUE, RED)]);
        assert_eq!(batch_row(&row, 0), []);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 3, "abc")]);
        assert_eq!(
            backgrounds(&runs),
            [BackgroundPaint { col: 0, cells: 3, color: BLUE, is_fg: false }]
        );
    }

    #[test]
    fn a_wide_cluster_at_the_last_column_is_dropped_whole() {
        let row = GridRow::plain("ab日");
        assert_eq!(spans(&row, &batch_row(&row, 3)), [(0, 2, "ab")]);
        assert_eq!(spans(&row, &batch_row(&row, 4)), [(0, 2, "ab"), (2, 2, "日")]);
        assert_eq!(row.mismatch(3), Some(RowMismatch::TextTooWide { columns: 4 }));
    }

    #[test]
    fn a_wide_cluster_split_by_a_run_takes_the_style_of_its_first_cell() {
        let row =
            row("a日b", vec![run(2, RED, CellColor::Default), run(2, BLUE, CellColor::Default)]);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 1, "a"), (1, 2, "日"), (3, 1, "b")]);
        assert_eq!(texts(&runs)[1].fg, RED);
        assert_eq!(texts(&runs)[2].fg, BLUE);
        assert_eq!(row.mismatch(80), Some(RowMismatch::RunSplitsCluster { col: 1 }));
    }

    #[test]
    fn control_characters_take_a_cell_and_paint_nothing() {
        let row = GridRow::plain("a\tb\nc\u{1b}[0m");
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 1, "a"), (2, 1, "b"), (4, 1, "c"), (6, 3, "[0m")]);
        assert_eq!(row.mismatch(80), Some(RowMismatch::ControlCharacter { col: 1 }));
    }

    // --- Unicode fixtures (spec §8.2) ------------------------------------------------------------------

    #[test]
    fn ascii_is_one_cell_per_character_in_one_grid_run() {
        let text = "The quick brown fox, 0123456789 ~!@#$%^&*()";
        assert_eq!(columns(text), (0..43).map(|col| (col, 1)).collect::<Vec<_>>());
        let row = GridRow::plain(text);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 43, text)]);
        assert_eq!(texts(&runs)[0].placement, Placement::Grid);
    }

    #[test]
    fn box_drawing_is_one_cell_per_character_in_one_grid_run() {
        let text = "┌─┬─┐│ ├┼┤█▓▒░╭╯";
        assert_eq!(columns(text), (0..16).map(|col| (col, 1)).collect::<Vec<_>>());
        let row = GridRow::plain(text);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 16, text)]);
        assert_eq!(texts(&runs)[0].placement, Placement::Grid);
    }

    #[test]
    fn latin_greek_and_cyrillic_letters_share_a_grid_run() {
        let text = "naïve ñandú Ωμέγα Привет";
        let row = GridRow::plain(text);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), [(0, 24, text)]);
        assert_eq!(texts(&runs)[0].placement, Placement::Grid);
    }

    #[test]
    fn cjk_wide_characters_take_two_cells_each() {
        let text = "a日本語b";
        assert_eq!(columns(text), [(0, 1), (1, 2), (3, 2), (5, 2), (7, 1)]);
        let row = GridRow::plain(text);
        let runs = batch_row(&row, 80);
        assert_eq!(
            spans(&row, &runs),
            [(0, 1, "a"), (1, 2, "日"), (3, 2, "本"), (5, 2, "語"), (7, 1, "b")]
        );
        let placements: Vec<_> = texts(&runs).iter().map(|run| run.placement).collect();
        assert_eq!(
            placements,
            [
                Placement::Grid,
                Placement::Cluster,
                Placement::Cluster,
                Placement::Cluster,
                Placement::Grid
            ]
        );
        assert_eq!(row.mismatch(8), None);
        assert_eq!(row.mismatch(7), Some(RowMismatch::TextTooWide { columns: 8 }));
    }

    #[test]
    fn fullwidth_forms_and_hangul_are_wide() {
        assert_eq!(columns("Ａ한ｶ"), [(0, 2), (2, 2), (4, 1)]);
    }

    #[test]
    fn combining_marks_stay_in_the_cell_of_their_base() {
        // "e" + U+0301, "a" + U+0308 + U+0304, Thai consonant + vowel sign + tone mark.
        let text = "e\u{301}xa\u{308}\u{304}y\u{e01}\u{e35}\u{e49}z";
        let clusters: Vec<_> = clusters(text).map(|c| (c.col, c.cells, c.text)).collect();
        assert_eq!(
            clusters,
            [
                (0, 1, "e\u{301}"),
                (1, 1, "x"),
                (2, 1, "a\u{308}\u{304}"),
                (3, 1, "y"),
                (4, 1, "\u{e01}\u{e35}\u{e49}"),
                (5, 1, "z"),
            ]
        );
        let row = GridRow::plain(text);
        let runs = batch_row(&row, 80);
        let placed: Vec<_> = texts(&runs).iter().map(|run| (run.col, run.placement)).collect();
        assert_eq!(
            placed,
            [
                (0, Placement::Cluster),
                (1, Placement::Grid),
                (2, Placement::Cluster),
                (3, Placement::Grid),
                (4, Placement::Cluster),
                (5, Placement::Grid),
            ]
        );
    }

    /// Man, ZWJ, woman, ZWJ, girl: one family emoji.
    const FAMILY: &str = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    /// Regional indicators S and E: the flag of Sweden.
    const FLAG: &str = "\u{1f1f8}\u{1f1ea}";
    /// Thumbs up with a skin-tone modifier.
    const THUMBS_UP: &str = "\u{1f44d}\u{1f3fd}";
    /// Heavy black heart with the emoji variation selector.
    const HEART: &str = "\u{2764}\u{fe0f}";

    #[test]
    fn emoji_zwj_sequences_are_one_wide_cluster() {
        let text = format!("a{FAMILY}b{FLAG}{THUMBS_UP}{HEART}c");
        let expected = [
            (0, 1, "a"),
            (1, 2, FAMILY),
            (3, 1, "b"),
            (4, 2, FLAG),
            (6, 2, THUMBS_UP),
            (8, 2, HEART),
            (10, 1, "c"),
        ];
        let found: Vec<_> = clusters(&text).map(|c| (c.col, c.cells, c.text)).collect();
        assert_eq!(found, expected);

        let row = GridRow::plain(text);
        let runs = batch_row(&row, 80);
        assert_eq!(spans(&row, &runs), expected);
        let placements: Vec<_> = texts(&runs).iter().map(|run| run.placement).collect();
        assert_eq!(
            placements,
            [
                Placement::Grid,
                Placement::Cluster,
                Placement::Grid,
                Placement::Cluster,
                Placement::Cluster,
                Placement::Cluster,
                Placement::Grid
            ]
        );
    }

    #[test]
    fn rtl_text_stays_in_logical_order_on_the_grid() {
        // Hebrew "shalom" (shin, lamed, vav, final mem) and Arabic "salam" (seen, lam, alef,
        // meem) between Latin letters, written as escapes so that no editor reorders this
        // source. The terminal put each letter in a cell in the order it was written; the
        // grid does not reorder them.
        let text = "a \u{5e9}\u{5dc}\u{5d5}\u{5dd} \u{633}\u{644}\u{627}\u{645} b";
        let found: Vec<_> = clusters(text).map(|c| (c.col, c.text)).collect();
        assert_eq!(
            found,
            [
                (0, "a"),
                (1, " "),
                (2, "\u{5e9}"),
                (3, "\u{5dc}"),
                (4, "\u{5d5}"),
                (5, "\u{5dd}"),
                (6, " "),
                (7, "\u{633}"),
                (8, "\u{644}"),
                (9, "\u{627}"),
                (10, "\u{645}"),
                (11, " "),
                (12, "b"),
            ]
        );
        let row = GridRow::plain(text);
        let runs = batch_row(&row, 80);
        // Every right-to-left letter is shaped alone, so no bidi run can form and reorder.
        assert_eq!(
            spans(&row, &runs),
            [
                (0, 2, "a "),
                (2, 1, "\u{5e9}"),
                (3, 1, "\u{5dc}"),
                (4, 1, "\u{5d5}"),
                (5, 1, "\u{5dd}"),
                (7, 1, "\u{633}"),
                (8, 1, "\u{644}"),
                (9, 1, "\u{627}"),
                (10, 1, "\u{645}"),
                (11, 2, " b"),
            ]
        );
        for run in texts(&runs) {
            let rtl =
                row.text[run.bytes.clone()].chars().any(|c| ('\u{590}'..='\u{6ff}').contains(&c));
            assert_eq!(run.placement == Placement::Cluster, rtl, "run at column {}", run.col);
        }
    }

    #[test]
    fn symbols_outside_the_grid_safe_ranges_are_placed_alone() {
        // Arrow, check mark, braille, Powerline private-use glyph: likely fallback fonts.
        let row = GridRow::plain("a→✓⣿\u{e0b0}b");
        let runs = batch_row(&row, 80);
        let placed: Vec<_> =
            texts(&runs).iter().map(|run| (run.col, run.cells, run.placement)).collect();
        assert_eq!(
            placed,
            [
                (0, 1, Placement::Grid),
                (1, 1, Placement::Cluster),
                (2, 1, Placement::Cluster),
                (3, 1, Placement::Cluster),
                (4, 1, Placement::Cluster),
                (5, 1, Placement::Grid),
            ]
        );
    }

    #[test]
    fn cluster_columns_stop_before_they_overflow() {
        let text = "日".repeat(40_000);
        let last = clusters(&text).last().unwrap();
        assert_eq!(last.col, 65_534);
        assert_eq!(clusters(&text).count(), 32_768);
    }

    // --- property: batching preserves the grid -------------------------------------------------

    /// For any row built from the fixture alphabet with arbitrary run lengths, every text run
    /// starts at the column of its first cluster, covers exactly the cells of its clusters, and
    /// runs and rectangles are ordered, disjoint and inside the grid.
    #[test]
    fn batching_never_moves_a_cluster_off_its_column() {
        const ALPHABET: [&str; 12] =
            ["a", " ", "─", "日", "e\u{301}", FAMILY, "\u{5e9}", "→", "Z", "я", "\t", FLAG];
        // A small deterministic generator (xorshift): no extra dependency for one test.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };

        for _ in 0..500 {
            let text: String =
                (0..next(40)).map(|_| ALPHABET[next(ALPHABET.len() as u64) as usize]).collect();
            let runs: Vec<StyleRun> = (0..next(8))
                .map(|_| StyleRun {
                    cells: next(12) as u16,
                    fg: CellColor::Indexed(next(3) as u8),
                    bg: if next(2) == 0 {
                        CellColor::Default
                    } else {
                        CellColor::Indexed(next(3) as u8)
                    },
                    attrs: CellAttrs {
                        inverse: next(5) == 0,
                        hidden: next(7) == 0,
                        underline: next(5) == 0,
                        ..CellAttrs::default()
                    },
                    hyperlink: next(2) as u32,
                })
                .collect();
            let cols = next(50) as u16;
            let row = GridRow { text, runs, soft_wrapped: false };
            let painted = batch_row(&row, cols);

            let by_start: std::collections::HashMap<usize, GridCluster<'_>> =
                clusters(&row.text).map(|cluster| (cluster.bytes.start, cluster)).collect();
            let mut text_end = 0u16;
            for run in texts(&painted) {
                let first = &by_start[&run.bytes.start];
                assert_eq!(run.col, first.col, "{row:?}");
                let cells: u16 = clusters(&row.text)
                    .filter(|c| c.bytes.start >= run.bytes.start && c.bytes.end <= run.bytes.end)
                    .map(|c| c.cells)
                    .sum();
                assert_eq!(run.cells, cells, "{row:?}");
                assert!(run.cells > 0 && run.col >= text_end, "{row:?}");
                text_end = run.col + run.cells;
                assert!(text_end <= cols, "{row:?}");
                assert!(!run.attrs.hidden, "{row:?}");
                assert!(row.text.is_char_boundary(run.bytes.start), "{row:?}");
                assert!(row.text.is_char_boundary(run.bytes.end), "{row:?}");
            }
            let mut rect_end = 0u16;
            for rect in backgrounds(&painted) {
                assert!(rect.cells > 0 && rect.col >= rect_end, "{row:?}");
                rect_end = rect.col + rect.cells;
                assert!(rect_end <= cols, "{row:?}");
            }
        }
    }
}
