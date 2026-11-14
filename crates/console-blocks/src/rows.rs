//! Row storage contract between the session engine and block history (spec §5.5, §5.6).
//!
//! A block's content is its **history** — rows that scrolled off the top of its screen, plus
//! the screen itself once the block is closed — and, while it is active, the live screen held
//! by the VT adapter. The session engine appends rows to a [`RowStore`]; the store serves
//! them back at any client width (spec §5.5 item 6: finished blocks reflow per client).
//!
//! This module is the seam between two work packages: the engine (`engine`) is generic over
//! `RowStore`, and the compact, reflowing implementation (`history`) replaces
//! [`SimpleRowStore`], which keeps rows exactly as produced and does not reflow.

pub use console_terminal::{Attrs, Color, Row, Style, StyleRun};

/// Storage for the immutable rows of one block.
pub trait RowStore {
    /// Appends rows in order. `cols` is the screen width they were produced at; a row with
    /// `wrapped == true` continues on the next row of the same logical line.
    fn append(&mut self, cols: u16, rows: Vec<Row>);

    /// Ends the content appended so far: a logical line left open by a soft-wrapped last row
    /// is closed, so a later append starts a new line. The session engine calls it when the
    /// block closes and whenever the screen whose rows were handed over is discarded (a clear,
    /// a region change). A store may also use the call to release scratch memory. Appending
    /// after `seal` stays valid. The default does nothing.
    fn seal(&mut self) {}

    /// Drops everything (ED 3 during a command clears that block's history, spec §5.5 item 4).
    fn clear(&mut self);

    /// Number of logical lines stored (a soft-wrapped run of rows is one line).
    fn line_count(&self) -> u64;

    /// Number of rows the content occupies when laid out `cols` columns wide.
    fn row_count(&mut self, cols: u16) -> u64;

    /// Rows `[first, first + max)` of the content laid out `cols` columns wide. Returns fewer
    /// rows at the end of the content and none past it.
    fn rows(&mut self, cols: u16, first: u64, max: u32) -> Vec<Row>;

    /// Approximate heap bytes held, for the per-session memory budget (spec §5.6).
    fn bytes(&self) -> usize;
}

/// The simplest [`RowStore`]: keeps rows exactly as they were produced.
///
/// It does **not** reflow: `row_count` and `rows` ignore the requested width and answer at the
/// width the rows were produced at. [`RowStore::seal`] clears the soft-wrap flag of the last row. It exists so the session engine can be built and tested
/// before the reflowing history lands; it is not used in the product.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SimpleRowStore {
    rows: Vec<Row>,
    bytes: usize,
}

impl SimpleRowStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// All rows, as produced.
    #[must_use]
    pub fn as_slice(&self) -> &[Row] {
        &self.rows
    }
}

fn row_bytes(row: &Row) -> usize {
    row.text.capacity() + row.runs.capacity() * std::mem::size_of::<StyleRun>()
}

impl RowStore for SimpleRowStore {
    fn append(&mut self, _cols: u16, rows: Vec<Row>) {
        self.bytes += rows.iter().map(row_bytes).sum::<usize>();
        self.rows.extend(rows);
    }

    fn seal(&mut self) {
        // The only state a line can be left open in is a soft-wrapped last row.
        if let Some(last) = self.rows.last_mut() {
            last.wrapped = false;
        }
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.bytes = 0;
    }

    fn line_count(&self) -> u64 {
        // A logical line ends at every row that is not soft-wrapped. A trailing wrapped row
        // (the line is still open) counts as a line of its own.
        let closed = self.rows.iter().filter(|row| !row.wrapped).count();
        let open = usize::from(self.rows.last().is_some_and(|row| row.wrapped));
        (closed + open) as u64
    }

    fn row_count(&mut self, _cols: u16) -> u64 {
        self.rows.len() as u64
    }

    fn rows(&mut self, _cols: u16, first: u64, max: u32) -> Vec<Row> {
        let Ok(first) = usize::try_from(first) else {
            return Vec::new();
        };
        self.rows.iter().skip(first).take(max as usize).cloned().collect()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(text: &str, wrapped: bool) -> Row {
        let cells = u16::try_from(text.len()).unwrap();
        Row {
            text: text.to_owned(),
            runs: vec![StyleRun {
                start: 0,
                len: u32::from(cells),
                cells,
                wide: false,
                style: Style::default(),
            }],
            wrapped,
        }
    }

    #[test]
    fn rows_come_back_in_order_and_ranges_are_clamped() {
        let mut store = SimpleRowStore::new();
        store.append(80, vec![row("a", false), row("b", false)]);
        store.append(80, vec![row("c", false)]);
        assert_eq!(store.row_count(80), 3);
        let texts = |rows: Vec<Row>| rows.into_iter().map(|r| r.text).collect::<Vec<_>>();
        assert_eq!(texts(store.rows(80, 0, 10)), ["a", "b", "c"]);
        assert_eq!(texts(store.rows(80, 1, 1)), ["b"]);
        assert_eq!(texts(store.rows(80, 2, 5)), ["c"]);
        assert!(store.rows(80, 3, 5).is_empty());
        assert!(store.rows(80, u64::MAX, 5).is_empty());
        assert!(store.rows(80, 0, 0).is_empty());
    }

    #[test]
    fn soft_wrapped_rows_form_one_logical_line() {
        let mut store = SimpleRowStore::new();
        assert_eq!(store.line_count(), 0);
        store.append(4, vec![row("abcd", true), row("ef", false), row("gh", false)]);
        assert_eq!(store.line_count(), 2);
        // A line that is still open at the end counts.
        store.append(4, vec![row("ijkl", true)]);
        assert_eq!(store.line_count(), 3);
    }

    #[test]
    fn seal_closes_an_open_line_and_later_appends_start_a_new_one() {
        let mut store = SimpleRowStore::new();
        store.append(4, vec![row("abcd", true)]);
        assert_eq!(store.line_count(), 1);
        store.seal();
        store.append(4, vec![row("ef", false)]);
        assert_eq!(store.line_count(), 2, "the sealed line does not continue into `ef`");
        assert!(!store.as_slice()[0].wrapped);
        // Sealing twice, or sealing an empty store, changes nothing.
        store.seal();
        store.seal();
        assert_eq!(store.line_count(), 2);
        let mut empty = SimpleRowStore::new();
        empty.seal();
        assert_eq!(empty.row_count(80), 0);
    }

    #[test]
    fn clear_drops_rows_and_accounting() {
        let mut store = SimpleRowStore::new();
        store.append(80, vec![row("hello", false)]);
        assert!(store.bytes() > 0);
        store.clear();
        assert_eq!(store.row_count(80), 0);
        assert_eq!(store.line_count(), 0);
        assert_eq!(store.bytes(), 0);
    }
}
