//! Live screens and output lines as what the grid paints (spec §3.5, §3.8, §7.4 kinds 2 and 3,
//! §8.2).
//!
//! A live-screen row is [`StyledText`], and a row of wrapped finished output is a
//! `console_text::Row`: text with style runs measured in bytes. The grid places clusters on
//! columns and needs its style runs in cells. The conversion measures the clusters with the
//! grid's own width function ([`clusters`](super::clusters), which is `console-text`'s), so a
//! row is painted on exactly the columns the grid assigns its clusters to.

use console_domain::output::{Color, Style, StyleFlags, StyledText, Underline};
use console_domain::screen::{Cursor, CursorShape as ScreenCursorShape, Screen};

use super::batch::clusters;
use super::snapshot::{
    CellAttrs, CellColor, CursorShape, GridCursor, GridRow, GridSnapshot, StyleRun,
};

/// A colour of the document model as a grid colour.
#[must_use]
pub fn cell_color(color: Color) -> CellColor {
    match color {
        Color::Default => CellColor::Default,
        Color::Indexed(index) => CellColor::Indexed(index),
        Color::Rgb(r, g, b) => CellColor::Rgb(r, g, b),
    }
}

/// The grid attributes of a style. Every underline style is drawn as a single underline;
/// blinking and overlining are not drawn.
#[must_use]
pub fn cell_attrs(style: &Style) -> CellAttrs {
    let flags = style.flags;
    CellAttrs {
        bold: flags.contains(StyleFlags::BOLD),
        italic: flags.contains(StyleFlags::ITALIC),
        underline: style.underline != Underline::None,
        strikethrough: flags.contains(StyleFlags::STRIKETHROUGH),
        inverse: flags.contains(StyleFlags::INVERSE),
        dim: flags.contains(StyleFlags::DIM),
        hidden: flags.contains(StyleFlags::HIDDEN),
    }
}

/// One row of styled text as a grid row (spec §7.4: "the same `StyledText` carries a line of
/// finished output and a row of a live screen").
///
/// Each cluster takes the style of the run its first byte is in; neighbouring clusters with
/// the same style share one grid run. Bytes after the last style run have the default style
/// and need no run. `soft_wrapped` is the row's wrap flag.
#[must_use]
pub fn grid_row(text: &StyledText, soft_wrapped: bool) -> GridRow {
    // The end of each style run, in bytes, with its style.
    let ends = text.styles().iter().scan(0usize, |end, run| {
        *end += run.len as usize;
        Some((*end, run.style))
    });
    styled_row(text.text(), ends, soft_wrapped)
}

/// One row of wrapped finished output as a grid row (spec §3.8: finished output is laid out at
/// the pane's width; `console-text` wraps it with the emulator's cell widths, spec §8.2).
#[must_use]
pub fn wrapped_row(row: &console_text::Row<'_>) -> GridRow {
    let ends = row.styles.iter().map(|span| (span.bytes.end, span.style));
    styled_row(row.text, ends, row.soft_wrapped)
}

/// A row of `source` whose style runs end at the given byte offsets, as a grid row.
fn styled_row(
    source: &str,
    ends: impl Iterator<Item = (usize, Style)>,
    soft_wrapped: bool,
) -> GridRow {
    let mut styles = ends;
    let mut current = styles.next();
    let mut runs: Vec<StyleRun> = Vec::new();
    for cluster in clusters(source) {
        while current.is_some_and(|(end, _)| cluster.bytes.start >= end) {
            current = styles.next();
        }
        let Some((_, style)) = current else { break };
        let run = StyleRun {
            cells: cluster.cells,
            fg: cell_color(style.fg),
            bg: cell_color(style.bg),
            attrs: cell_attrs(&style),
            hyperlink: 0,
        };
        match runs.last_mut() {
            Some(last) if same_style(last, &run) => {
                last.cells = last.cells.saturating_add(run.cells)
            }
            _ => runs.push(run),
        }
    }
    // Trailing runs in the default style paint nothing and add nothing.
    while runs.last().is_some_and(|run| same_style(run, &StyleRun::default())) {
        runs.pop();
    }
    GridRow { text: source.to_owned(), runs, soft_wrapped }
}

/// Whether two runs have the same colours and attributes.
fn same_style(a: &StyleRun, b: &StyleRun) -> bool {
    a.fg == b.fg && a.bg == b.bg && a.attrs == b.attrs && a.hyperlink == b.hyperlink
}

/// The cursor of a live screen as the grid draws it. A screen without keyboard focus shows an
/// outlined block, whatever shape the program chose (focus is shown by shape, not by colour).
#[must_use]
pub fn grid_cursor(cursor: Cursor, focused: bool) -> GridCursor {
    let shape = if !focused {
        CursorShape::HollowBlock
    } else {
        match cursor.shape {
            ScreenCursorShape::Block => CursorShape::Block,
            ScreenCursorShape::Underline => CursorShape::Underline,
            ScreenCursorShape::Bar => CursorShape::Bar,
        }
    };
    GridCursor { col: cursor.col, row: usize::from(cursor.row), shape, visible: cursor.visible }
}

/// How many rows of a live screen a cell in the document shows (spec §3.5): the rows up to the
/// last one that holds text or the cursor, so a program that printed three lines takes three
/// rows, not the whole terminal. A full-screen program fills the pane instead
/// ([`Screen::alternate`]) and shows every row.
#[must_use]
pub fn used_rows(screen: &Screen) -> usize {
    let last_text = screen.rows().iter().rposition(|row| !row.text.text().trim_end().is_empty());
    let cursor = screen.cursor().visible.then_some(usize::from(screen.cursor().row));
    match (last_text, cursor) {
        (None, None) => 0,
        (a, b) => a.max(b).map_or(0, |last| last + 1),
    }
}

/// The first `rows` rows of a live screen as a grid snapshot (spec §3.5, §5.4), at the
/// terminal's width, with the cursor. `revision` must change whenever a row does: the
/// accessibility text of the region is cached by it.
#[must_use]
pub fn screen_snapshot(screen: &Screen, rows: usize, focused: bool, revision: u64) -> GridSnapshot {
    let shown = &screen.rows()[..rows.min(screen.rows().len())];
    let cursor = grid_cursor(screen.cursor(), focused);
    GridSnapshot {
        cols: screen.size().cols(),
        rows: shown.iter().map(|row| grid_row(&row.text, row.wrapped)).collect(),
        cursor: (cursor.row < shown.len()).then_some(cursor),
        revision,
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::RunId;
    use console_domain::kernel::TerminalSize;
    use console_domain::output::StyleRun as TextRun;
    use console_domain::screen::{ScreenModes, ScreenRow, ScreenUpdate};

    use super::*;

    fn styled(text: &str, runs: &[(u32, Style)]) -> StyledText {
        let runs = runs.iter().map(|(len, style)| TextRun { len: *len, style: *style }).collect();
        StyledText::new(text.to_owned(), runs, Vec::new()).expect("valid styled text")
    }

    fn red() -> Style {
        Style { fg: Color::Indexed(1), ..Style::default() }
    }

    fn bold() -> Style {
        Style { flags: StyleFlags::BOLD, ..Style::default() }
    }

    #[test]
    fn plain_text_needs_no_runs() {
        let row = grid_row(&StyledText::plain("hello").unwrap(), false);
        assert_eq!(row, GridRow::plain("hello"));
        let row = grid_row(&styled("hello", &[(5, Style::default())]), true);
        assert_eq!(row.runs, Vec::new(), "a run in the default style is no run");
        assert!(row.soft_wrapped);
    }

    #[test]
    fn byte_runs_become_cell_runs() {
        // "日本" is 6 bytes and 4 cells; "ok" 2 bytes and 2 cells.
        let row = grid_row(&styled("日本ok", &[(6, red()), (2, bold())]), false);
        assert_eq!(
            row.runs,
            vec![
                StyleRun { cells: 4, fg: CellColor::Indexed(1), ..StyleRun::default() },
                StyleRun {
                    cells: 2,
                    attrs: CellAttrs { bold: true, ..CellAttrs::default() },
                    ..StyleRun::default()
                },
            ]
        );
        assert_eq!(row.mismatch(6), None, "the runs fit the row's columns");
    }

    #[test]
    fn neighbouring_runs_of_one_style_are_merged_and_the_rest_is_default() {
        let row = grid_row(&styled("abcdef", &[(2, red()), (2, red()), (1, bold())]), false);
        assert_eq!(row.runs.len(), 2);
        assert_eq!(row.runs[0].cells, 4);
        assert_eq!(row.runs[1].cells, 1);
        // "f" has no run: default style.
    }

    #[test]
    fn a_cluster_takes_the_style_of_its_first_byte() {
        // "e" + combining acute (3 bytes, one cluster, one cell); the run boundary falls inside
        // the cluster.
        let row = grid_row(&styled("e\u{301}x", &[(1, red()), (3, bold())]), false);
        assert_eq!(
            row.runs[0],
            StyleRun { cells: 1, fg: CellColor::Indexed(1), ..StyleRun::default() }
        );
        assert_eq!(row.runs[1].cells, 1, "only `x` is bold");
    }

    #[test]
    fn attributes_and_colours_map_one_to_one() {
        let style = Style {
            fg: Color::Rgb(1, 2, 3),
            bg: Color::Indexed(200),
            underline_color: Color::Default,
            underline: Underline::Curly,
            flags: StyleFlags::BOLD
                | StyleFlags::DIM
                | StyleFlags::ITALIC
                | StyleFlags::INVERSE
                | StyleFlags::HIDDEN
                | StyleFlags::STRIKETHROUGH
                | StyleFlags::BLINK,
        };
        assert_eq!(cell_color(style.fg), CellColor::Rgb(1, 2, 3));
        assert_eq!(cell_color(style.bg), CellColor::Indexed(200));
        assert_eq!(
            cell_attrs(&style),
            CellAttrs {
                bold: true,
                italic: true,
                underline: true,
                strikethrough: true,
                inverse: true,
                dim: true,
                hidden: true,
            }
        );
        assert_eq!(cell_attrs(&Style::default()), CellAttrs::default());
    }

    fn screen(rows: &[(u16, &str)], cursor: Cursor) -> Screen {
        let size = TerminalSize::new(20, 6).unwrap();
        let mut screen = Screen::new(size);
        screen
            .apply(&ScreenUpdate {
                run: RunId::new(),
                reset: true,
                size,
                alternate: false,
                cursor,
                modes: ScreenModes::default(),
                title: None,
                cwd: None,
                rows: rows
                    .iter()
                    .map(|(index, text)| {
                        (
                            *index,
                            ScreenRow { text: StyledText::plain(*text).unwrap(), wrapped: false },
                        )
                    })
                    .collect(),
                more: false,
            })
            .expect("a valid update");
        screen
    }

    #[test]
    fn a_screen_in_the_document_shows_its_used_rows() {
        let hidden = Cursor { col: 0, row: 0, visible: false, ..Cursor::default() };
        assert_eq!(used_rows(&screen(&[], hidden)), 0, "nothing printed yet");
        assert_eq!(used_rows(&screen(&[(0, "a"), (2, "b")], hidden)), 3);
        assert_eq!(used_rows(&screen(&[(0, "a"), (2, "   ")], hidden)), 1, "blanks are not text");
        let below = Cursor { col: 0, row: 4, visible: true, ..Cursor::default() };
        assert_eq!(used_rows(&screen(&[(0, "a")], below)), 5, "the cursor's row is shown");
    }

    #[test]
    fn a_snapshot_has_the_terminal_width_and_the_cursor_in_its_shape() {
        let cursor = Cursor {
            col: 3,
            row: 1,
            visible: true,
            shape: ScreenCursorShape::Bar,
            blinking: false,
        };
        let screen = screen(&[(0, "$ ls"), (1, "a  b")], cursor);
        let focused = screen_snapshot(&screen, 2, true, 9);
        assert_eq!(focused.cols, 20);
        assert_eq!(focused.rows.len(), 2);
        assert_eq!(focused.rows[1].text, "a  b");
        assert_eq!(focused.revision, 9);
        assert_eq!(
            focused.cursor,
            Some(GridCursor { col: 3, row: 1, shape: CursorShape::Bar, visible: true })
        );

        let unfocused = screen_snapshot(&screen, 6, false, 9);
        assert_eq!(unfocused.rows.len(), 6);
        assert_eq!(unfocused.cursor.map(|c| c.shape), Some(CursorShape::HollowBlock));

        // A cursor below the rows shown is not drawn.
        assert_eq!(screen_snapshot(&screen, 1, true, 9).cursor, None);
        // More rows than the screen has are the screen's rows.
        assert_eq!(screen_snapshot(&screen, 99, true, 9).rows.len(), 6);
    }
}
