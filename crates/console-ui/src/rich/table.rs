//! A `console.table` item as the window shows it (spec §9.1): its columns from the payload's
//! schema, its rows one row of text high each, sorted by a column on the user's request, and
//! copied as tab-separated text. GPUI-free.
//!
//! * **Text is text.** A cell's value is shown as the text it is ([`TableView::cell_text`]):
//!   never interpreted, with characters that are invisible or reorder text made visible
//!   ([`markdown::visible`]), tabs and line breaks as spaces, cut to its column's width with a
//!   `…`.
//! * **Bounded.** The payload is the daemon's canonical one, at most 1 MB with its fallback
//!   text (spec §9.1), read once off the window's thread ([`TableView::from_payload`]); column
//!   widths are measured on the first [`WIDTH_SAMPLE_ROWS`] rows and capped at
//!   [`MAX_COLUMN_COLS`]. Only the rows in view are laid out, by the caller.
//! * **Sorting** ([`TableView::sorted_order`]) orders numbers by value, booleans `false` before
//!   `true`, and text by its case-folded characters; empty cells come last both ways, and equal
//!   cells keep their order. Picking a column cycles ascending, descending, none ([`next_sort`]).

use std::cmp::Ordering;

use console_crop::table::{Cell, Column, ColumnType, Table};
use console_domain::search::fold_case;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::markdown;

/// The widest a column is drawn, in terminal columns *(tunable)*; longer text is cut with `…`.
pub const MAX_COLUMN_COLS: usize = 40;

/// The narrowest a column is drawn, in terminal columns: room for a sort mark.
pub const MIN_COLUMN_COLS: usize = 3;

/// Rows measured for the column widths *(tunable)*: a table of a megabyte is not measured
/// whole on every load.
pub const WIDTH_SAMPLE_ROWS: usize = 10_000;

/// The most bytes of a cell's text shown and given to assistive technology *(tunable)*: a cell
/// of megabytes costs no more than this in a frame. Sorting and copying see the whole cell.
pub const MAX_CELL_TEXT_BYTES: usize = 1024;

/// The way a column is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SortDirection {
    /// Smallest first.
    Ascending,
    /// Largest first.
    Descending,
}

/// How a table is sorted: by one column, one way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sort {
    /// The column, from 0.
    pub column: usize,
    /// Which way.
    pub direction: SortDirection,
}

/// The sort after the user picks `column` (a click on its header, or Enter on it): ascending
/// first, then descending, then the producer's order again.
#[must_use]
pub fn next_sort(current: Option<Sort>, column: usize) -> Option<Sort> {
    match current {
        Some(Sort { column: at, direction: SortDirection::Ascending }) if at == column => {
            Some(Sort { column, direction: SortDirection::Descending })
        }
        Some(Sort { column: at, direction: SortDirection::Descending }) if at == column => None,
        _ => Some(Sort { column, direction: SortDirection::Ascending }),
    }
}

/// A table item, read (module documentation).
#[derive(Debug, Clone, PartialEq)]
pub struct TableView {
    columns: Vec<Column>,
    /// The width each column is drawn at, in terminal columns.
    widths: Vec<usize>,
    rows: Vec<Vec<Cell>>,
    /// What it takes in memory, about.
    bytes: usize,
}

impl TableView {
    /// A table from the daemon's canonical `console.table` payload; otherwise why not (never
    /// any of its content).
    pub fn from_payload(payload: &str) -> Result<TableView, String> {
        let value: serde_json::Value =
            serde_json::from_str(payload).map_err(|_| "the table is not valid JSON".to_owned())?;
        Ok(TableView::from_table(Table::from_payload(&value)?))
    }

    /// A table as `console-crop` read it, with its columns measured.
    #[must_use]
    pub fn from_table(table: Table) -> TableView {
        let widths = table
            .columns
            .iter()
            .enumerate()
            .map(|(n, column)| {
                let header = UnicodeWidthStr::width(markdown::visible(&column.name).as_str()) + 2;
                let widest = table
                    .rows
                    .iter()
                    .take(WIDTH_SAMPLE_ROWS)
                    .filter_map(|row| row.get(n))
                    .map(|cell| UnicodeWidthStr::width(display(cell).as_str()))
                    .max()
                    .unwrap_or(0);
                header.max(widest).clamp(MIN_COLUMN_COLS, MAX_COLUMN_COLS)
            })
            .collect();
        let text = |cell: &Cell| match cell {
            Cell::String(text) => text.len(),
            _ => 0,
        };
        let cells: usize = table.rows.iter().map(|row| row.iter().map(text).sum::<usize>()).sum();
        let bytes = cells
            .saturating_add(
                table.rows.len().saturating_mul(table.columns.len()) * size_of::<Cell>(),
            )
            .saturating_add(table.columns.iter().map(|c| c.name.len() + size_of::<Column>()).sum());
        TableView { columns: table.columns, widths, rows: table.rows, bytes }
    }

    /// What the table takes in memory, about: its cells and their text.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The number of columns: at least 1.
    #[must_use]
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// The number of rows.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// The width column `column` is drawn at, in terminal columns.
    #[must_use]
    pub fn width(&self, column: usize) -> usize {
        self.widths.get(column).copied().unwrap_or(MIN_COLUMN_COLS)
    }

    /// Whether column `column` holds numbers (drawn aligned to the right).
    #[must_use]
    pub fn is_numeric(&self, column: usize) -> bool {
        self.columns.get(column).is_some_and(|c| c.ty == ColumnType::Number)
    }

    /// The name of column `column` as it is shown, whole (for a screen reader).
    #[must_use]
    pub fn header_text(&self, column: usize) -> String {
        self.columns.get(column).map(|c| one_line(&c.name)).unwrap_or_default()
    }

    /// The value of row `row` (in the producer's order), column `column`, as it is shown,
    /// whole: empty for an empty cell.
    #[must_use]
    pub fn cell_text(&self, row: usize, column: usize) -> String {
        self.rows.get(row).and_then(|cells| cells.get(column)).map(display).unwrap_or_default()
    }

    /// The rows in the order `sort` gives, as indexes into the producer's order; `None` keeps
    /// the producer's order. Equal cells keep their order; empty cells come last.
    #[must_use]
    pub fn sorted_order(&self, sort: Option<Sort>) -> Vec<u32> {
        let mut order: Vec<u32> =
            (0..self.rows.len()).map(|n| u32::try_from(n).unwrap_or(u32::MAX)).collect();
        let Some(sort) = sort.filter(|sort| sort.column < self.columns.len()) else {
            return order;
        };
        let null = Cell::Null;
        let cell = |row: u32| {
            self.rows.get(row as usize).and_then(|cells| cells.get(sort.column)).unwrap_or(&null)
        };
        order.sort_by(|a, b| compare(cell(*a), cell(*b), sort.direction));
        order
    }

    /// The table as tab-separated text, rows in `order` (the producer's order for `None`): the
    /// header line, then one line per row, the way its fallback text and a copy are written
    /// (spec §9.1). Tabs and line breaks in cells are spaces.
    #[must_use]
    pub fn tsv(&self, order: Option<&[u32]>) -> String {
        self.tsv_within(order, usize::MAX).text
    }

    /// The table as [`Self::tsv`] writes it, as many whole rows as fit in `limit` bytes.
    #[must_use]
    pub fn tsv_within(&self, order: Option<&[u32]>, limit: usize) -> Copied {
        let names: Vec<String> =
            self.columns.iter().map(|column| Cell::String(column.name.clone()).text()).collect();
        let mut text = names.join("\t");
        let mut rows = 0;
        let mut cut = false;
        let mut line = |cells: &Vec<Cell>| {
            if cut {
                return;
            }
            let cells: Vec<String> = cells.iter().map(Cell::text).collect();
            let line = cells.join("\t");
            if text.len().saturating_add(1).saturating_add(line.len()) > limit {
                cut = true;
                return;
            }
            text.push('\n');
            text.push_str(&line);
            rows += 1;
        };
        match order {
            Some(order) => {
                order.iter().filter_map(|n| self.rows.get(*n as usize)).for_each(&mut line)
            }
            None => self.rows.iter().for_each(&mut line),
        }
        Copied { text, rows, cut }
    }
}

/// A table copied as text ([`TableView::tsv_within`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    /// The header line and the rows, tab-separated.
    pub text: String,
    /// The rows in it.
    pub rows: usize,
    /// Rows were left out to stay within the limit.
    pub cut: bool,
}

/// How two cells of one column compare for a sort (module documentation).
fn compare(a: &Cell, b: &Cell, direction: SortDirection) -> Ordering {
    let ordered = |ordering: Ordering| match direction {
        SortDirection::Ascending => ordering,
        SortDirection::Descending => ordering.reverse(),
    };
    match (a, b) {
        (Cell::Null, Cell::Null) => Ordering::Equal,
        (Cell::Null, _) => Ordering::Greater,
        (_, Cell::Null) => Ordering::Less,
        (Cell::Number(x), Cell::Number(y)) => ordered(x.total_cmp(y)),
        (Cell::Boolean(x), Cell::Boolean(y)) => ordered(x.cmp(y)),
        (Cell::String(x), Cell::String(y)) => {
            ordered(x.chars().map(fold_case).cmp(y.chars().map(fold_case)).then_with(|| x.cmp(y)))
        }
        // A column holds one type; anything else keeps its order.
        _ => Ordering::Equal,
    }
}

/// A cell's value as text on one row.
fn display(cell: &Cell) -> String {
    match cell {
        // At most [`MAX_CELL_TEXT_BYTES`] of it, cut at a character boundary.
        Cell::String(text) if text.len() > MAX_CELL_TEXT_BYTES => {
            let mut end = MAX_CELL_TEXT_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}…", one_line(&text[..end]))
        }
        cell => one_line(&cell.text()),
    }
}

/// `text` on one row: hidden characters made visible, line breaks and tabs as spaces.
fn one_line(text: &str) -> String {
    markdown::visible(text).replace(['\n', '\r'], " ")
}

/// `text` cut to at most `cols` terminal columns, with `…` where it was cut.
#[must_use]
pub fn fit(text: &str, cols: usize) -> String {
    if UnicodeWidthStr::width(text) <= cols {
        return text.to_owned();
    }
    let room = cols.saturating_sub(1);
    let mut kept = String::new();
    let mut width = 0;
    for grapheme in text.graphemes(true) {
        let w = UnicodeWidthStr::width(grapheme);
        if width + w > room {
            break;
        }
        width += w;
        kept.push_str(grapheme);
    }
    kept.push('…');
    kept
}

#[cfg(test)]
mod tests {
    use console_crop::table::read_delimited;
    use proptest::prelude::*;

    use super::*;

    fn table(csv: &str) -> TableView {
        TableView::from_table(read_delimited(csv, ',').unwrap())
    }

    #[test]
    fn the_scenario_j_table_reads_and_sorts() {
        let view = TableView::from_payload(
            r#"{"columns":[{"name":"name","type":"string"},{"name":"duration_ms","type":"number"}],"rows":[["parse",12.4],["render",8.1]]}"#,
        )
        .unwrap();
        assert_eq!((view.column_count(), view.row_count()), (2, 2));
        assert_eq!(view.header_text(1), "duration_ms");
        assert_eq!(view.cell_text(0, 1), "12.4");
        assert!(view.is_numeric(1) && !view.is_numeric(0));
        let by_duration = Sort { column: 1, direction: SortDirection::Ascending };
        assert_eq!(view.sorted_order(Some(by_duration)), vec![1, 0]);
        let down = Sort { column: 0, direction: SortDirection::Descending };
        assert_eq!(view.sorted_order(Some(down)), vec![1, 0]);
        assert_eq!(view.sorted_order(None), vec![0, 1]);
        assert_eq!(view.tsv(None), "name\tduration_ms\nparse\t12.4\nrender\t8.1");
        assert_eq!(view.tsv(Some(&[1, 0])), "name\tduration_ms\nrender\t8.1\nparse\t12.4");
    }

    #[test]
    fn a_payload_that_is_no_table_is_refused_without_its_content() {
        for payload in ["", "not json", "[]", r#"{"columns":[],"rows":[]}"#] {
            let error = TableView::from_payload(payload).unwrap_err();
            assert!(!error.contains("not json"), "{error}");
        }
    }

    #[test]
    fn picking_a_column_cycles_ascending_descending_none() {
        let up = next_sort(None, 2);
        assert_eq!(up, Some(Sort { column: 2, direction: SortDirection::Ascending }));
        let down = next_sort(up, 2);
        assert_eq!(down, Some(Sort { column: 2, direction: SortDirection::Descending }));
        assert_eq!(next_sort(down, 2), None);
        assert_eq!(
            next_sort(down, 0),
            Some(Sort { column: 0, direction: SortDirection::Ascending })
        );
    }

    #[test]
    fn numbers_sort_by_value_text_by_folded_case_and_empty_cells_last() {
        let view = table("n,t\n10,b\n9,A\n,c\n-1,a\n");
        let n = |direction| view.sorted_order(Some(Sort { column: 0, direction }));
        assert_eq!(n(SortDirection::Ascending), vec![3, 1, 0, 2]);
        assert_eq!(n(SortDirection::Descending), vec![0, 1, 3, 2], "empty last both ways");
        let t = view.sorted_order(Some(Sort { column: 1, direction: SortDirection::Ascending }));
        assert_eq!(t, vec![1, 3, 0, 2], "A and a fold alike, then by their bytes: A < a");
    }

    #[test]
    fn cells_are_text_with_hidden_characters_shown() {
        let view = table("x\n\"a\u{202E}b\"\n\"two\nlines\"\n");
        assert_eq!(view.cell_text(0, 0), "a⟨U+202E⟩b");
        assert_eq!(view.cell_text(1, 0), "two lines");
        assert_eq!(view.cell_text(9, 0), "", "past the end: nothing");
    }

    /// A cell of megabytes is shown (and named) by its first [`MAX_CELL_TEXT_BYTES`]; a copy is
    /// cut at whole rows within its limit and says so.
    #[test]
    fn huge_cells_are_shown_bounded_and_copies_are_cut() {
        let big = "x".repeat(10 * MAX_CELL_TEXT_BYTES);
        let view = table(&format!("a,b\n{big},1\nshort,2\n"));
        assert!(view.cell_text(0, 0).len() <= MAX_CELL_TEXT_BYTES + "…".len());
        assert!(view.bytes() >= big.len());
        let whole = view.tsv_within(None, usize::MAX);
        assert_eq!((whole.rows, whole.cut), (2, false));
        assert_eq!(whole.text, view.tsv(None));
        let cut = view.tsv_within(Some(&[1, 0]), 100);
        assert_eq!((cut.text.as_str(), cut.rows, cut.cut), ("a\tb\nshort\t2", 1, true));
    }

    #[test]
    fn text_is_cut_to_its_column() {
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("abc", 3), "abc");
        assert_eq!(fit("日本語", 4), "日…");
        assert_eq!(fit("x", 0), "…");
    }

    proptest! {
        /// Random tables (sizes, unicode, empty cells): reading, measuring, sorting every
        /// column both ways, and copying never panic, and a sort is a permutation.
        #[test]
        fn random_tables_never_panic(
            rows in proptest::collection::vec(
                proptest::collection::vec(
                    prop_oneof![
                        Just(String::new()),
                        "[0-9]{1,4}",
                        "-?[0-9]{1,3}\\.[0-9]{1,2}",
                        "(true|false)",
                        "\\PC{0,12}",
                    ],
                    0..6,
                ),
                0..30,
            ),
        ) {
            let csv: String = rows
                .iter()
                .map(|row| {
                    row.iter().map(|cell| format!("\"{}\"", cell.replace('"', "\"\""))).collect::<Vec<_>>().join(",")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let Ok(table) = read_delimited(&csv, ',') else { return Ok(()) };
            let view = TableView::from_table(table);
            for column in 0..view.column_count() {
                prop_assert!((MIN_COLUMN_COLS..=MAX_COLUMN_COLS).contains(&view.width(column)));
                for direction in [SortDirection::Ascending, SortDirection::Descending] {
                    let mut order = view.sorted_order(Some(Sort { column, direction }));
                    let tsv = view.tsv(Some(&order));
                    // One line per row after the names; a last row of empty cells is an empty
                    // last line, which `lines()` would not count.
                    prop_assert_eq!(tsv.split('\n').count(), view.row_count() + 1);
                    order.sort_unstable();
                    let all: Vec<u32> = (0..view.row_count() as u32).collect();
                    prop_assert_eq!(order, all);
                }
                for row in 0..view.row_count() {
                    let text = view.cell_text(row, column);
                    prop_assert!(!text.contains('\n'));
                    let cut = fit(&text, view.width(column));
                    prop_assert!(UnicodeWidthStr::width(cut.as_str()) <= view.width(column).max(1));
                }
            }
        }
    }
}
