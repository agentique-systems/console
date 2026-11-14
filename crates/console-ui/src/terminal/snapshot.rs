//! The presentation snapshot of one terminal region (spec §7.2, §5.5 item 1, §5.7).
//!
//! These are plain data types with no GPUI in them. The daemon side (through the protocol and
//! the presentation models of a later work package) produces them; [`terminal_grid`] paints
//! them. Nothing here is a VT-library type (spec §12).
//!
//! [`terminal_grid`]: super::terminal_grid

/// Colour of a cell (spec §5.7: 16 ANSI colours, the 256-colour palette, 24-bit colour).
///
/// The theme resolves it to a concrete colour with [`resolve_color`](super::resolve_color).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CellColor {
    /// The theme's default foreground or background, depending on where the colour is used.
    #[default]
    Default,
    /// An entry of the xterm 256-colour palette: `0..=15` come from the theme, `16..=231` are
    /// the 6×6×6 colour cube and `232..=255` the grey ramp.
    Indexed(u8),
    /// A 24-bit colour: red, green, blue.
    Rgb(u8, u8, u8),
}

/// Character attributes of a cell, as set by SGR (spec §5.7, §8.1 item 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CellAttrs {
    /// SGR 1: bold weight.
    pub bold: bool,
    /// SGR 3: italic style.
    pub italic: bool,
    /// SGR 4: single underline.
    pub underline: bool,
    /// SGR 9: struck through.
    pub strikethrough: bool,
    /// SGR 7: foreground and background are swapped after they are resolved.
    pub inverse: bool,
    /// SGR 2: the foreground is drawn fainter.
    pub dim: bool,
    /// SGR 8: the text is not drawn; the background still is.
    pub hidden: bool,
}

/// A run of cells that share one style. `cells` is the width in grid columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StyleRun {
    /// Width of the run in grid columns. A wide cluster counts two.
    pub cells: u16,
    /// Foreground colour.
    pub fg: CellColor,
    /// Background colour.
    pub bg: CellColor,
    /// Character attributes.
    pub attrs: CellAttrs,
}

impl StyleRun {
    /// A run of `cells` columns in the default style.
    #[must_use]
    pub fn plain(cells: u16) -> Self {
        Self { cells, ..Self::default() }
    }
}

/// One grid row: its text and the style runs that cover it.
///
/// `text` holds the grapheme clusters of the row in column order. A wide cluster takes two
/// columns and every other cluster one; there is no placeholder for the second column of a wide
/// cluster. Blank cells are spaces. The text may end before the last column.
///
/// `runs` cover the row from column 0. They may extend past the text (a coloured background
/// behind erased cells) and may end before it (the rest is drawn in the default style).
///
/// The column of a cluster is derived by [`clusters`](super::clusters); the producer must count
/// columns the same way. [`GridRow::mismatch`] reports a row that does not fit its grid.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct GridRow {
    /// The grapheme clusters of the row, in column order.
    pub text: String,
    /// The style runs covering the row, from column 0.
    pub runs: Vec<StyleRun>,
    /// Whether the row continues on the next row without a line break (spec §5.6).
    pub soft_wrapped: bool,
}

impl GridRow {
    /// A row of `text` in the default style.
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self { text: text.into(), runs: Vec::new(), soft_wrapped: false }
    }
}

/// Shape of the cursor (spec §5.7 "cursor").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CursorShape {
    /// A filled cell; the cluster under it is drawn in the theme's cursor-text colour.
    #[default]
    Block,
    /// A vertical bar at the left edge of the cell.
    Bar,
    /// A horizontal bar at the bottom of the cell.
    Underline,
    /// The outline of the cell: the region does not have keyboard focus. Focus is shown by
    /// shape, not by colour (spec §7.5).
    HollowBlock,
}

/// The cursor of a terminal region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GridCursor {
    /// Column of the cursor, from 0.
    pub col: u16,
    /// Row of the cursor: an index into [`GridSnapshot::rows`].
    pub row: u16,
    /// Shape of the cursor.
    pub shape: CursorShape,
    /// Whether the cursor is drawn at all (DECTCEM, or the "off" phase of a blink).
    pub visible: bool,
}

/// Everything needed to paint one terminal region (spec §7.2 "presentation models").
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GridSnapshot {
    /// Width of the grid in columns. Cells at or beyond it are not painted.
    pub cols: u16,
    /// The rows, top to bottom.
    pub rows: Vec<GridRow>,
    /// The cursor, if the region has one.
    pub cursor: Option<GridCursor>,
    /// Revision of the region this snapshot was taken at (spec §7.2: revision keys).
    pub revision: u64,
}

/// The text of a region from `first_row` on, as assistive technology reads it (spec §7.5:
/// "each block … and its output text"; "the alt screen exposes the current screen text").
///
/// Trailing blanks of a row are dropped, rows are separated by a line feed, and a soft-wrapped
/// row is joined to the next one without a break, so a wrapped line is read as one line.
#[must_use]
pub fn region_text(snapshot: &GridSnapshot, first_row: usize) -> String {
    let rows = snapshot.rows.get(first_row..).unwrap_or_default();
    let mut text = String::with_capacity(rows.iter().map(|row| row.text.len() + 1).sum());
    for (index, row) in rows.iter().enumerate() {
        let is_last = index + 1 == rows.len();
        if row.soft_wrapped && !is_last {
            text.push_str(&row.text);
        } else {
            text.push_str(row.text.trim_end_matches(' '));
            if !is_last {
                text.push('\n');
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(rows: Vec<GridRow>) -> GridSnapshot {
        GridSnapshot { cols: 10, rows, cursor: None, revision: 1 }
    }

    #[test]
    fn region_text_joins_rows_and_drops_trailing_blanks() {
        let snapshot =
            snapshot(vec![GridRow::plain("$ ls   "), GridRow::plain(""), GridRow::plain("a  b")]);
        assert_eq!(region_text(&snapshot, 0), "$ ls\n\na  b");
    }

    #[test]
    fn region_text_joins_soft_wrapped_rows_without_a_break() {
        let wrapped = GridRow { soft_wrapped: true, ..GridRow::plain("0123456789") };
        let snapshot = snapshot(vec![wrapped, GridRow::plain("abc  "), GridRow::plain("next")]);
        assert_eq!(region_text(&snapshot, 0), "0123456789abc\nnext");
    }

    #[test]
    fn region_text_starts_at_first_row_and_tolerates_a_row_past_the_end() {
        let snapshot = snapshot(vec![GridRow::plain("one"), GridRow::plain("two")]);
        assert_eq!(region_text(&snapshot, 1), "two");
        assert_eq!(region_text(&snapshot, 2), "");
        assert_eq!(region_text(&snapshot, 99), "");
    }

    #[test]
    fn region_text_keeps_unicode_clusters_intact() {
        let snapshot = snapshot(vec![GridRow::plain("日本 e\u{301} 👨‍👩‍👧 שלום")]);
        assert_eq!(region_text(&snapshot, 0), "日本 e\u{301} 👨‍👩‍👧 שלום");
    }
}
