//! Rows of the document model as rows of the grid painter (spec §7.2 "presentation models").
//!
//! Everything a row holds comes from another process (spec §13.1): the conversion copies no
//! more than fits in the grid, interprets nothing, and cannot panic.

use console_render::document::{ColorData, CursorData, CursorShapeData, RowData, RunData};

use crate::terminal::{CellAttrs, CellColor, CursorShape, GridCursor, GridRow, StyleRun, clusters};

/// What a row that is not in memory yet shows: one mark in the first column, so that a row
/// that is still loading is not mistaken for a blank line of output. The row has the height
/// of every other row, so nothing moves when the content arrives (spec §7.5 "reserves space
/// to avoid layout jumps").
pub const PLACEHOLDER_MARK: &str = "⋯";

/// The row painted in place of a row that has not been loaded.
#[must_use]
pub fn placeholder_row() -> GridRow {
    GridRow {
        text: PLACEHOLDER_MARK.to_owned(),
        runs: vec![StyleRun {
            cells: 1,
            attrs: CellAttrs { dim: true, ..CellAttrs::default() },
            ..StyleRun::default()
        }],
        soft_wrapped: false,
    }
}

fn color(color: ColorData) -> CellColor {
    match color {
        ColorData::Default => CellColor::Default,
        ColorData::Indexed(index) => CellColor::Indexed(index),
        ColorData::Rgb(r, g, b) => CellColor::Rgb(r, g, b),
    }
}

fn run(run: &RunData, cells: u16) -> StyleRun {
    StyleRun {
        cells,
        fg: color(run.fg),
        bg: color(run.bg),
        attrs: CellAttrs::from_bits(run.attrs),
        hyperlink: run.hyperlink,
    }
}

/// The length in bytes of the part of `text` that lies in the first `cols` columns. A wide
/// cluster that would straddle the last column is left out, as the painter would drop it.
fn clipped_len(text: &str, cols: u16) -> usize {
    // ASCII: one column per byte at most, so a short row is taken whole without a scan.
    if text.len() <= usize::from(cols) && text.is_ascii() {
        return text.len();
    }
    let mut end = 0;
    for cluster in clusters(text) {
        if u32::from(cluster.col) + u32::from(cluster.cells) > u32::from(cols) {
            break;
        }
        end = cluster.bytes.end;
    }
    end
}

/// Converts one row of the model for a grid of `cols` columns (spec §5.5 item 6: reflow is
/// the daemon's job).
///
/// A row wider than the grid is **clipped, never wrapped**: text and style runs beyond
/// column `cols` are not copied, so a hostile row of any width costs at most `cols` cells
/// here. Returns the row and the number of bytes it holds.
#[must_use]
pub fn grid_row(row: &RowData, cols: u16) -> (GridRow, usize) {
    let end = clipped_len(&row.text, cols);
    let text = row.text[..end].to_owned();

    let mut runs = Vec::with_capacity(row.runs.len().min(usize::from(cols)));
    let mut covered: u32 = 0;
    for source in &row.runs {
        if covered >= u32::from(cols) {
            break;
        }
        // In range: the difference is at most `cols`.
        let cells = u32::from(source.cells).min(u32::from(cols) - covered) as u16;
        covered += u32::from(cells);
        if cells > 0 {
            runs.push(run(source, cells));
        }
    }
    let bytes = text.capacity() + runs.capacity() * size_of::<StyleRun>();
    // A row that was cut is not a soft wrap of what follows it.
    (GridRow { text, runs, soft_wrapped: row.soft_wrapped && end == row.text.len() }, bytes)
}

/// How the cursor is drawn this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorLook {
    /// The terminal has the keyboard focus. Without it the cursor is a hollow block: focus
    /// is shown by shape, not by colour (spec §7.5).
    pub focused: bool,
    /// False in the "off" phase of a blink.
    pub blink_on: bool,
}

/// The cursor of the model as the grid paints it, for a snapshot whose first row is row
/// `first_row` of the cursor's row space and that has `rows` rows. `None` when the cursor
/// is not on one of those rows.
#[must_use]
pub fn grid_cursor(
    cursor: CursorData,
    first_row: u64,
    rows: usize,
    look: CursorLook,
) -> Option<GridCursor> {
    let row = usize::try_from(cursor.row.checked_sub(first_row)?).ok()?;
    if row >= rows {
        return None;
    }
    let shape = match cursor.shape {
        _ if !look.focused => CursorShape::HollowBlock,
        CursorShapeData::Block => CursorShape::Block,
        CursorShapeData::Bar => CursorShape::Bar,
        CursorShapeData::Underline => CursorShape::Underline,
    };
    Some(GridCursor {
        col: u16::try_from(cursor.col).unwrap_or(u16::MAX),
        row,
        shape,
        // The model decides whether there is a cursor (DECTCEM); the blink only hides it.
        visible: cursor.visible && (look.blink_on || !look.focused),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(text: &str, runs: Vec<RunData>) -> RowData {
        RowData { text: text.to_owned(), runs, soft_wrapped: false }
    }

    fn plain(cells: u16) -> RunData {
        RunData { cells, fg: ColorData::Default, bg: ColorData::Default, attrs: 0, hyperlink: 0 }
    }

    #[test]
    fn a_row_converts_without_loss() {
        let source = RowData {
            text: "ab日c".to_owned(),
            runs: vec![
                RunData {
                    cells: 2,
                    fg: ColorData::Indexed(2),
                    bg: ColorData::Rgb(1, 2, 3),
                    attrs: 1 | 4,
                    hyperlink: 7,
                },
                plain(3),
            ],
            soft_wrapped: true,
        };
        let (row, bytes) = grid_row(&source, 80);
        assert_eq!(row.text, "ab日c");
        assert!(row.soft_wrapped);
        assert_eq!(row.runs.len(), 2);
        assert_eq!(row.runs[0].cells, 2);
        assert_eq!(row.runs[0].fg, CellColor::Indexed(2));
        assert_eq!(row.runs[0].bg, CellColor::Rgb(1, 2, 3));
        assert!(row.runs[0].attrs.bold && row.runs[0].attrs.underline);
        assert_eq!(row.runs[0].hyperlink, 7);
        assert_eq!(row.runs[1], StyleRun::plain(3));
        assert!(bytes >= row.text.len());
    }

    #[test]
    fn a_row_wider_than_the_grid_is_clipped_not_wrapped() {
        // 1,000 columns of text and a run per cell, in a grid of 80.
        let source = data(&"x".repeat(1000), (0..1000).map(|_| plain(1)).collect());
        let (row, bytes) = grid_row(&source, 80);
        assert_eq!(row.text.len(), 80);
        assert_eq!(row.runs.len(), 80);
        assert!(!row.soft_wrapped);
        assert!(bytes < 4096, "a clipped row costs what the grid holds: {bytes}");

        // A cut row is not a soft wrap, whatever the daemon said.
        let wrapped = RowData { soft_wrapped: true, ..source };
        assert!(!grid_row(&wrapped, 80).0.soft_wrapped);
    }

    #[test]
    fn wide_clusters_are_cut_whole() {
        // Columns: a=0, 日=1..3, 本=3..5. A grid of 4 columns has no room for 本.
        let source = data("a日本", vec![plain(5)]);
        let (row, _) = grid_row(&source, 4);
        assert_eq!(row.text, "a日");
        assert_eq!(row.runs, vec![StyleRun::plain(4)]);
        let (row, _) = grid_row(&source, 5);
        assert_eq!(row.text, "a日本");
    }

    #[test]
    fn runs_are_clamped_to_the_grid() {
        // One run claims 65,535 cells, the next one more: the grid has 10.
        let source = data("abc", vec![plain(u16::MAX), plain(u16::MAX)]);
        let (row, _) = grid_row(&source, 10);
        assert_eq!(row.runs, vec![StyleRun::plain(10)]);
        // Runs of no cells are dropped.
        let (row, _) = grid_row(&data("abc", vec![plain(0), plain(2)]), 10);
        assert_eq!(row.runs, vec![StyleRun::plain(2)]);
        // A grid without columns holds nothing.
        let (row, _) = grid_row(&source, 0);
        assert_eq!((row.text.as_str(), row.runs.len()), ("", 0));
    }

    #[test]
    fn hostile_text_is_kept_as_text() {
        // Bidirectional controls, zero-width characters and an escape: nothing is
        // interpreted, nothing panics, and the row stays inside the grid.
        let text = "\u{202e}evil\u{202c}\u{200b}\u{200d}\u{feff}\u{1b}[31m\u{0}";
        let (row, _) = grid_row(&data(text, vec![plain(40)]), 8);
        assert!(text.starts_with(&row.text));
        let columns: u32 = clusters(&row.text).map(|cluster| u32::from(cluster.cells)).sum();
        assert!(columns <= 8, "{columns} columns in a grid of 8");
    }

    #[test]
    fn the_placeholder_is_one_marked_cell() {
        let row = placeholder_row();
        assert_eq!(row.text, PLACEHOLDER_MARK);
        assert_eq!(row.runs.len(), 1);
        assert!(row.runs[0].attrs.dim);
    }

    #[test]
    fn the_cursor_is_placed_in_the_snapshot_that_holds_its_row() {
        let cursor = CursorData {
            col: 3,
            row: 12,
            shape: CursorShapeData::Bar,
            visible: true,
            screen_first_row: None,
        };
        let focused = CursorLook { focused: true, blink_on: true };

        let placed = grid_cursor(cursor, 10, 5, focused).expect("row 12 is the third of five");
        assert_eq!((placed.col, placed.row), (3, 2));
        assert_eq!(placed.shape, CursorShape::Bar);
        assert!(placed.visible);

        assert_eq!(grid_cursor(cursor, 13, 5, focused), None, "the snapshot starts below");
        assert_eq!(grid_cursor(cursor, 0, 12, focused), None, "the snapshot ends above");
        assert_eq!(grid_cursor(cursor, 0, 0, focused), None);

        // A column beyond the grid's range is clamped; the painter clamps it to the grid.
        let far = CursorData { col: u32::MAX, ..cursor };
        assert_eq!(grid_cursor(far, 10, 5, focused).map(|c| c.col), Some(u16::MAX));
    }

    #[test]
    fn focus_and_blink_change_the_shape_and_visibility_only() {
        let cursor = CursorData {
            col: 0,
            row: 0,
            shape: CursorShapeData::Underline,
            visible: true,
            screen_first_row: None,
        };
        let look = |focused, blink_on| {
            grid_cursor(cursor, 0, 1, CursorLook { focused, blink_on }).expect("on row 0")
        };
        assert_eq!(look(true, true).shape, CursorShape::Underline);
        assert!(look(true, true).visible);
        assert!(!look(true, false).visible, "the off phase of a blink");
        // Without the focus: a hollow block that never blinks.
        assert_eq!(look(false, true).shape, CursorShape::HollowBlock);
        assert!(look(false, false).visible);

        // A cursor the program hid stays hidden.
        let hidden = CursorData { visible: false, ..cursor };
        for (focused, blink_on) in [(true, true), (true, false), (false, true)] {
            let placed = grid_cursor(hidden, 0, 1, CursorLook { focused, blink_on });
            assert_eq!(placed.map(|c| c.visible), Some(false));
        }
    }
}
