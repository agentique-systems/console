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

impl CellAttrs {
    /// The attributes of a wire bit set (`StyleRun.attrs` in `console/v1/session.proto`):
    /// 1 bold, 2 italic, 4 underline, 8 strikethrough, 16 inverse, 32 dim, 64 hidden. Bits
    /// this version does not know are ignored.
    #[must_use]
    pub fn from_bits(bits: u32) -> Self {
        Self {
            bold: bits & 1 != 0,
            italic: bits & 2 != 0,
            underline: bits & 4 != 0,
            strikethrough: bits & 8 != 0,
            inverse: bits & 16 != 0,
            dim: bits & 32 != 0,
            hidden: bits & 64 != 0,
        }
    }

    /// The wire bit set of these attributes; the inverse of [`CellAttrs::from_bits`].
    #[must_use]
    pub fn bits(self) -> u32 {
        u32::from(self.bold)
            | u32::from(self.italic) << 1
            | u32::from(self.underline) << 2
            | u32::from(self.strikethrough) << 3
            | u32::from(self.inverse) << 4
            | u32::from(self.dim) << 5
            | u32::from(self.hidden) << 6
    }
}

/// A run of cells that share one style. `cells` is the width in grid columns.
///
/// It carries everything the wire `StyleRun` of `console/v1/session.proto` does, so a run
/// converts without loss: an absent wire colour is [`CellColor::Default`], and the attribute
/// bit set is [`CellAttrs::from_bits`].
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
    /// 0 for none; otherwise the id of the run's hyperlink in the block's hyperlink table
    /// (OSC 8, spec §8.1 item 1). The grid carries it and does not draw links yet.
    pub hyperlink: u32,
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
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GridRow {
    /// The grapheme clusters of the row, in column order.
    pub text: String,
    /// The style runs covering the row, from column 0.
    pub runs: Vec<StyleRun>,
    /// Whether the row continues on the next row without a line break (spec §5.6).
    pub soft_wrapped: bool,
}

impl std::hash::Hash for GridRow {
    /// Hashes the text and the number of runs, not every run. Equal rows still hash equally;
    /// rows that differ only in style share a hash and are told apart by `==`. The shaping
    /// cache looks every visible row up on every frame, and a row can have a run per cell.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
        self.runs.len().hash(state);
    }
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
    /// Row of the cursor: an index into [`GridSnapshot::rows`]. (The wire cursor has a `u64`
    /// row in the row space of the document; the converter subtracts the first row of the
    /// snapshot.)
    pub row: usize,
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
    /// Revision of the region this snapshot was taken at (spec §7.2: revision keys). Two
    /// snapshots of one region with the same revision must have the same rows: the
    /// accessibility text of a region is cached by it.
    pub revision: u64,
}

/// The most rows [`region_text`] reads.
pub const REGION_TEXT_MAX_ROWS: usize = 500;
/// The most bytes of row text [`region_text`] returns: 64 KiB.
pub const REGION_TEXT_MAX_BYTES: usize = 64 * 1024;
/// The last line of a [`region_text`] that left rows out.
pub const REGION_TEXT_TRUNCATED: &str = "…";

/// The text of a region from `first_row` on, as assistive technology reads it (spec §7.5:
/// "each block … and its output text"; "the alt screen exposes the current screen text").
///
/// Trailing blanks of a row are dropped, rows are separated by a line feed, and a soft-wrapped
/// row is joined to the next one without a break, so a wrapped line is read as one line.
///
/// # Bound
///
/// The text is one string handed to the platform's accessibility API, so it is bounded: at
/// most [`REGION_TEXT_MAX_ROWS`] rows and [`REGION_TEXT_MAX_BYTES`] bytes of row text. Rows are
/// taken whole from `first_row` until one of the bounds is reached (a first row that is longer
/// than the byte bound by itself is cut at a character boundary). If anything was left out,
/// the text ends with a line that holds only [`REGION_TEXT_TRUNCATED`]. A screen of any
/// realistic size fits: 500 rows of 128 ASCII columns are 64 KiB.
#[must_use]
pub fn region_text(snapshot: &GridSnapshot, first_row: usize) -> String {
    let rows = snapshot.rows.get(first_row..).unwrap_or_default();
    let mut truncated = rows.len() > REGION_TEXT_MAX_ROWS;
    let mut text = String::new();
    // The break owed before the next row: none after a soft-wrapped row.
    let mut separator = "";
    for row in rows.iter().take(REGION_TEXT_MAX_ROWS) {
        let line =
            if row.soft_wrapped { row.text.as_str() } else { row.text.trim_end_matches(' ') };
        if text.len() + separator.len() + line.len() > REGION_TEXT_MAX_BYTES {
            truncated = true;
            if text.is_empty() {
                let mut end = REGION_TEXT_MAX_BYTES;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                text.push_str(&line[..end]);
            }
            break;
        }
        text.push_str(separator);
        text.push_str(line);
        separator = if row.soft_wrapped { "" } else { "\n" };
    }
    // The last row read is the end of the text, soft-wrapped or not.
    text.truncate(text.trim_end_matches(' ').len());
    if truncated {
        text.push('\n');
        text.push_str(REGION_TEXT_TRUNCATED);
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
    fn attribute_bits_match_the_wire_contract() {
        // `StyleRun.attrs` in console/v1/session.proto.
        let one = |bits: u32| CellAttrs::from_bits(bits);
        assert_eq!(one(0), CellAttrs::default());
        assert_eq!(one(1), CellAttrs { bold: true, ..CellAttrs::default() });
        assert_eq!(one(2), CellAttrs { italic: true, ..CellAttrs::default() });
        assert_eq!(one(4), CellAttrs { underline: true, ..CellAttrs::default() });
        assert_eq!(one(8), CellAttrs { strikethrough: true, ..CellAttrs::default() });
        assert_eq!(one(16), CellAttrs { inverse: true, ..CellAttrs::default() });
        assert_eq!(one(32), CellAttrs { dim: true, ..CellAttrs::default() });
        assert_eq!(one(64), CellAttrs { hidden: true, ..CellAttrs::default() });
        for bits in 0..128 {
            assert_eq!(CellAttrs::from_bits(bits).bits(), bits, "round trip of {bits:#09b}");
        }
        // Bits of a newer protocol version are ignored, not misread.
        assert_eq!(CellAttrs::from_bits(0xffff_ff80), CellAttrs::default());
        assert_eq!(CellAttrs::from_bits(128 | 5).bits(), 5);
    }

    #[test]
    fn rows_that_differ_only_in_style_are_different_rows() {
        use std::collections::HashMap;

        let styled = |fg: u8, hyperlink: u32| GridRow {
            runs: vec![StyleRun {
                cells: 3,
                fg: CellColor::Indexed(fg),
                hyperlink,
                ..StyleRun::default()
            }],
            ..GridRow::plain("abc")
        };
        let (red, blue, linked) = (styled(1, 0), styled(4, 0), styled(4, 7));
        let wrapped = GridRow { soft_wrapped: true, ..blue.clone() };
        // They share a hash (the hash covers the text), and a map still keeps them apart.
        let mut map = HashMap::new();
        for (index, row) in [&red, &blue, &linked, &wrapped].into_iter().enumerate() {
            assert_eq!(map.insert(row.clone(), index), None);
        }
        assert_eq!(map.len(), 4);
        assert_eq!(map[&red], 0);
        assert_eq!(map[&blue], 1);
        assert_eq!(map[&linked], 2);
        assert_eq!(map[&wrapped], 3);
        assert_eq!(map.get(&GridRow::plain("abc")), None);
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
    fn region_text_reads_at_most_the_row_bound() {
        let numbered = |count: usize| {
            snapshot((0..count).map(|index| GridRow::plain(format!("row {index}"))).collect())
        };
        // Exactly at the bound: everything, and no mark.
        let text = region_text(&numbered(REGION_TEXT_MAX_ROWS), 0);
        assert_eq!(text.lines().count(), REGION_TEXT_MAX_ROWS);
        assert!(text.ends_with("row 499"));

        // One row more: the first 500 rows, then the mark.
        let text = region_text(&numbered(REGION_TEXT_MAX_ROWS + 1), 0);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), REGION_TEXT_MAX_ROWS + 1);
        assert_eq!(lines[REGION_TEXT_MAX_ROWS - 1], "row 499");
        assert_eq!(lines[REGION_TEXT_MAX_ROWS], REGION_TEXT_TRUNCATED);

        // The bound counts from `first_row`.
        let text = region_text(&numbered(100_000), 99_000);
        assert!(text.starts_with("row 99000\n"));
        assert!(text.ends_with(&format!("row 99499\n{REGION_TEXT_TRUNCATED}")));
    }

    #[test]
    fn region_text_returns_at_most_the_byte_bound() {
        // 100 rows of 1000 bytes: 65 rows and their 64 breaks fit in 64 KiB, 66 do not.
        let wide = snapshot((0..100).map(|_| GridRow::plain("x".repeat(1000))).collect());
        let text = region_text(&wide, 0);
        let mark = format!("\n{REGION_TEXT_TRUNCATED}");
        let body = text.strip_suffix(&mark).expect("a truncated text ends with the mark");
        assert_eq!(body.lines().count(), 65);
        assert!(body.len() <= REGION_TEXT_MAX_BYTES);
        assert!(body.lines().all(|line| line.len() == 1000), "rows are taken whole");

        // Exactly the bound in one row: not truncated.
        let exact = snapshot(vec![GridRow::plain("y".repeat(REGION_TEXT_MAX_BYTES))]);
        assert_eq!(region_text(&exact, 0).len(), REGION_TEXT_MAX_BYTES);
    }

    #[test]
    fn region_text_cuts_an_oversized_first_row_at_a_character_boundary() {
        // 30,000 three-byte characters: 90,000 bytes. 65,536 is not a multiple of three.
        let huge = snapshot(vec![GridRow::plain("日".repeat(30_000)), GridRow::plain("next")]);
        let text = region_text(&huge, 0);
        let body = text.strip_suffix(&format!("\n{REGION_TEXT_TRUNCATED}")).expect("the mark");
        assert_eq!(body.len(), 65_535);
        assert!(body.chars().all(|c| c == '日'));
    }

    #[test]
    fn region_text_keeps_unicode_clusters_intact() {
        let snapshot = snapshot(vec![GridRow::plain("日本 e\u{301} 👨‍👩‍👧 שלום")]);
        assert_eq!(region_text(&snapshot, 0), "日本 e\u{301} 👨‍👩‍👧 שלום");
    }
}
