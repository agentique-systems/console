//! Behaviour and property tests for `console_blocks::history` (work package M1-12; spec
//! §5.5 item 6, §5.6, §6.3).
//!
//! Every expectation comes from [`reference`], a wrapper that lays out one cluster at a time
//! and builds rows the way the VT adapter does. The implementation works on runs with
//! integer arithmetic, so the two share no logic.

use console_blocks::history::{
    BlockHistory, CHUNK_MAX_LINES, CHUNK_TARGET_BYTES, HistoryLimits, INDEX_STRIDE,
    MAX_CACHED_WIDTHS, MAX_LINE_BYTES, MIN_WRAP_COLS,
};
use console_blocks::rows::{Attrs, Color, Row, RowStore, Style, StyleRun};
use proptest::prelude::*;

// ---------------------------------------------------------------------------------------
// Reference model
// ---------------------------------------------------------------------------------------

/// One cluster: a base character with its combining marks, one or two cells wide.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cluster {
    text: String,
    wide: bool,
    style: Style,
}

impl Cluster {
    fn cells(&self) -> u32 {
        if self.wide { 2 } else { 1 }
    }
}

/// A logical line. `open` means the content continues without a line break.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    clusters: Vec<Cluster>,
    open: bool,
}

impl Line {
    fn text(&self) -> String {
        self.clusters.iter().map(|cluster| cluster.text.as_str()).collect()
    }

    fn cells(&self) -> u32 {
        self.clusters.iter().map(Cluster::cells).sum()
    }
}

/// Builds a row cluster by cluster with the run rules of `console_terminal::StyleRun`.
#[derive(Default)]
struct Builder {
    row: Row,
    sealed: bool,
}

impl Builder {
    fn push(&mut self, cluster: &Cluster) {
        let start = self.row.text.len() as u32;
        self.row.text.push_str(&cluster.text);
        let len = cluster.text.len() as u32;
        let cells = cluster.cells() as u16;
        let single = cluster.text.chars().count() == 1;
        match self.row.runs.last_mut() {
            Some(run)
                if !self.sealed
                    && single
                    && run.style == cluster.style
                    && run.wide == cluster.wide =>
            {
                run.len += len;
                run.cells += cells;
            }
            _ => self.row.runs.push(StyleRun {
                start,
                len,
                cells,
                wide: cluster.wide,
                style: cluster.style,
            }),
        }
        self.sealed = !single;
    }

    fn finish(mut self, wrapped: bool) -> Row {
        self.row.wrapped = wrapped;
        self.row
    }
}

/// A row paired with the clusters it holds.
type ProducedRow = (Row, Vec<Cluster>);

/// One append: the width the rows were produced at, and the rows.
type Append = (u16, Vec<ProducedRow>);

/// Rows of one line at `cols` columns, each paired with the clusters it holds.
fn wrap_line(line: &Line, cols: u16) -> Vec<ProducedRow> {
    let cols = u32::from(cols);
    let mut rows = Vec::new();
    let mut builder = Builder::default();
    let mut held = Vec::new();
    let mut col = 0;
    for cluster in &line.clusters {
        if col + cluster.cells() > cols {
            rows.push((std::mem::take(&mut builder).finish(true), std::mem::take(&mut held)));
            col = 0;
        }
        builder.push(cluster);
        held.push(cluster.clone());
        col += cluster.cells();
    }
    rows.push((builder.finish(line.open), held));
    rows
}

/// The rows of `lines` at `cols` columns.
fn reference(lines: &[Line], cols: u16) -> Vec<Row> {
    lines.iter().flat_map(|line| wrap_line(line, cols)).map(|(row, _)| row).collect()
}

/// The lines a history holds after rows were appended: a soft-wrapped row joins the next.
#[derive(Default)]
struct Model {
    lines: Vec<Line>,
}

impl Model {
    fn append(&mut self, wrapped: bool, clusters: &[Cluster]) {
        match self.lines.last_mut() {
            Some(line) if line.open => {
                line.clusters.extend_from_slice(clusters);
                line.open = wrapped;
            }
            _ => self.lines.push(Line { clusters: clusters.to_vec(), open: wrapped }),
        }
    }

    /// A seal ends the open line where it is.
    fn seal(&mut self) {
        if let Some(line) = self.lines.last_mut() {
            line.open = false;
        }
    }

    fn is_open(&self) -> bool {
        self.lines.last().is_some_and(|line| line.open)
    }
}

/// Cuts lines the way the line-length limit does: a cluster that would make a line longer
/// than `max` bytes starts a new line, and the cut line continues.
fn cut_lines(lines: &[Line], max: usize) -> Vec<Line> {
    let mut out = Vec::new();
    for line in lines {
        let mut current = Vec::new();
        let mut used = 0;
        for cluster in &line.clusters {
            if used > 0 && used + cluster.text.len() > max {
                out.push(Line { clusters: std::mem::take(&mut current), open: true });
                used = 0;
            }
            used += cluster.text.len();
            current.push(cluster.clone());
        }
        out.push(Line { clusters: current, open: line.open });
    }
    out
}

// ---------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------

const RED: Style = Style { fg: Color::Indexed(1), bg: Color::Default, attrs: Attrs::empty() };
const BOLD_ON_BLUE: Style = Style { fg: Color::Default, bg: Color::Indexed(4), attrs: Attrs::BOLD };
const RGB_UNDERLINE: Style =
    Style { fg: Color::Rgb(10, 200, 30), bg: Color::Default, attrs: Attrs::UNDERLINE };

fn plain() -> Style {
    Style::default()
}

fn is_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}')
}

fn is_wide(c: char) -> bool {
    matches!(c, '\u{1100}'..='\u{115f}' | '\u{2e80}'..='\u{9fff}' | '\u{ac00}'..='\u{d7a3}' | '\u{1f300}'..='\u{1faff}')
}

/// Clusters of `text` in one style. Marks attach to the character before them; CJK, Hangul,
/// and emoji are double-width.
fn clusters(text: &str, style: Style) -> Vec<Cluster> {
    let mut out: Vec<Cluster> = Vec::new();
    for c in text.chars() {
        match out.last_mut() {
            Some(last) if is_mark(c) => last.text.push(c),
            _ => out.push(Cluster { text: c.to_string(), wide: is_wide(c), style }),
        }
    }
    out
}

fn line(text: &str) -> Line {
    Line { clusters: clusters(text, plain()), open: false }
}

fn styled_line(parts: &[(&str, Style)]) -> Line {
    let clusters = parts.iter().flat_map(|(text, style)| clusters(text, *style)).collect();
    Line { clusters, open: false }
}

/// The rows a screen `cols` wide produces for `lines`.
fn produce(lines: &[Line], cols: u16) -> Vec<Row> {
    reference(lines, cols)
}

fn history_of(lines: &[Line], cols: u16) -> BlockHistory {
    let mut history = BlockHistory::default();
    history.append(cols, produce(lines, cols));
    history
}

fn all_rows(history: &mut BlockHistory, cols: u16) -> Vec<Row> {
    history.rows(cols, 0, u32::MAX)
}

/// Texts of the logical lines that `rows` form when joined by their soft-wrap flags.
fn joined(rows: &[Row]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut pending = false;
    for row in rows {
        current.push_str(&row.text);
        pending = row.wrapped;
        if !row.wrapped {
            lines.push(std::mem::take(&mut current));
        }
    }
    if pending {
        lines.push(current);
    }
    lines
}

/// Checks the invariants every returned row must satisfy.
fn assert_well_formed(rows: &[Row], cols: u16) {
    for row in rows {
        assert!(row.cells() <= usize::from(cols), "row wider than {cols}: {row:?}");
        let mut at = 0u32;
        for run in &row.runs {
            assert_eq!(run.start, at, "runs are contiguous: {row:?}");
            assert!(run.len > 0 && run.cells > 0, "no empty run: {row:?}");
            let text = row
                .text
                .get(run.start as usize..(run.start + run.len) as usize)
                .unwrap_or_else(|| panic!("run offsets are char boundaries: {row:?}"));
            let chars = text.chars().count();
            let width = if run.wide { 2 } else { 1 };
            assert!(
                usize::from(run.cells) == chars * width || usize::from(run.cells) == width,
                "run cells match its clusters: {row:?}"
            );
            at += run.len;
        }
        assert_eq!(at as usize, row.text.len(), "runs cover the text: {row:?}");
    }
}

fn ascii_row(text: &str, wrapped: bool) -> Row {
    let runs = if text.is_empty() {
        Vec::new()
    } else {
        vec![StyleRun {
            start: 0,
            len: text.len() as u32,
            cells: text.len() as u16,
            wide: false,
            style: plain(),
        }]
    };
    Row { text: text.to_owned(), runs, wrapped }
}

// ---------------------------------------------------------------------------------------
// 1. Join and re-split
// ---------------------------------------------------------------------------------------

#[test]
fn rows_come_back_identical_at_the_width_they_were_produced_at() {
    let lines = [
        line("the quick brown fox jumps over the lazy dog"),
        line(""),
        line("0123456789"),
        line("short"),
        styled_line(&[
            ("error", RED),
            (": something failed in ", plain()),
            ("main.rs", BOLD_ON_BLUE),
        ]),
        line("漢字 mixed with ASCII and 한글 text"),
    ];
    for cols in [2u16, 3, 7, 10, 11, 80] {
        let produced = produce(&lines, cols);
        let mut history = BlockHistory::default();
        history.append(cols, produced.clone());
        assert_eq!(all_rows(&mut history, cols), produced, "cols {cols}");
        assert_eq!(history.row_count(cols), produced.len() as u64);
        assert_eq!(history.line_count(), lines.len() as u64);
    }
}

#[test]
fn narrower_and_wider_widths_keep_each_lines_text() {
    let lines = [
        line("the quick brown fox jumps over the lazy dog"),
        line(""),
        styled_line(&[
            ("warning", RGB_UNDERLINE),
            (": 漢字漢字漢字 and e\u{301}te\u{301}", plain()),
        ]),
        line("x"),
    ];
    let texts: Vec<String> = lines.iter().map(Line::text).collect();
    let mut history = history_of(&lines, 20);
    for cols in [2u16, 5, 13, 19, 20, 21, 47, 200, 1000, u16::MAX] {
        let rows = all_rows(&mut history, cols);
        assert_well_formed(&rows, cols);
        assert_eq!(joined(&rows), texts, "cols {cols}");
        assert_eq!(rows, reference(&lines, cols), "cols {cols}");
        assert_eq!(history.row_count(cols), rows.len() as u64);
    }
}

#[test]
fn two_clients_of_different_widths_each_see_their_own_wrapping() {
    // Spec §6.3: finished blocks reflow to each client's own width.
    let lines = [line("abcdefghijklmnopqrstuvwxyz"), line("0123456789")];
    let mut history = history_of(&lines, 26);
    let narrow = |history: &mut BlockHistory| {
        all_rows(history, 10).into_iter().map(|row| row.text).collect::<Vec<_>>()
    };
    let wide = |history: &mut BlockHistory| {
        all_rows(history, 40).into_iter().map(|row| row.text).collect::<Vec<_>>()
    };
    for _ in 0..3 {
        assert_eq!(narrow(&mut history), ["abcdefghij", "klmnopqrst", "uvwxyz", "0123456789"]);
        assert_eq!(wide(&mut history), ["abcdefghijklmnopqrstuvwxyz", "0123456789"]);
    }
    assert_eq!(history.ops().index_builds, 2, "each width keeps its index");
}

#[test]
fn a_line_can_stay_open_and_continue_in_the_next_append() {
    let mut history = BlockHistory::default();
    history.append(4, vec![ascii_row("abcd", true)]);
    assert_eq!(history.line_count(), 1, "an open line counts");
    // The content continues, so the last row is soft-wrapped at every width.
    assert_eq!(all_rows(&mut history, 4), [ascii_row("abcd", true)]);
    assert_eq!(all_rows(&mut history, 3), [ascii_row("abc", true), ascii_row("d", true)]);
    assert_eq!(history.line_widths(0, 10), [4]);

    history.append(4, vec![ascii_row("efgh", true), ascii_row("ij", false)]);
    assert_eq!(history.line_count(), 1);
    assert_eq!(
        all_rows(&mut history, 4),
        [ascii_row("abcd", true), ascii_row("efgh", true), ascii_row("ij", false)]
    );
    assert_eq!(all_rows(&mut history, 80), [ascii_row("abcdefghij", false)]);
    assert_eq!(history.line_widths(0, 10), [10]);

    history.append(4, vec![ascii_row("next", false)]);
    assert_eq!(history.line_count(), 2);
    assert_eq!(
        all_rows(&mut history, 80),
        [ascii_row("abcdefghij", false), ascii_row("next", false)]
    );
}

#[test]
fn a_wrapped_row_followed_by_a_row_trimmed_to_nothing_loses_the_empty_row() {
    // "abcd" then a blank that wrapped and was trimmed: the screen had two rows; the logical
    // line is four cells, which is one row at width 4 (documented difference).
    let mut history = BlockHistory::default();
    history.append(4, vec![ascii_row("abcd", true), ascii_row("", false)]);
    assert_eq!(history.line_count(), 1);
    assert_eq!(all_rows(&mut history, 4), [ascii_row("abcd", false)]);
}

/// Everything a real screen `cols` wide shows for `bytes`, as the engine harvests it: the
/// rows that scrolled off, then the rows above the cursor.
fn screen_rows(cols: u16, bytes: &[u8]) -> Vec<Row> {
    use console_terminal::{AlacrittyScreen, ScreenOptions, VtScreen};
    let mut screen =
        AlacrittyScreen::new(cols, 4, ScreenOptions::default()).expect("a screen can be created");
    screen.feed_all(bytes);
    let mut rows = screen.take_scrolled_rows().rows;
    rows.extend((0..screen.cursor().row).map(|row| screen.row(row)));
    rows
}

#[test]
fn rows_of_a_real_screen_reflow_to_what_a_screen_of_the_other_width_shows() {
    // The VT adapter's rows are the real input: styled, with double-width characters that
    // do not fit the last column, and with combining marks. History produced at one width
    // and reflowed to another must equal what a screen of that width shows for the same
    // bytes (spec §5.5 item 6, §6.3).
    let bytes = "\x1b[31merror\x1b[0m: the quick brown fox jumps over the lazy dog\r\n\
        \r\n\
        漢字漢字漢字漢字 mixed 한글 with ASCII and 😀😀😀 emoji\r\n\
        \x1b[1;44mbold on blue\x1b[0m e\u{301}galite\u{301} fraternite\u{301} a\u{308}\u{304}b\r\n\
        x漢x漢x漢x漢x漢x漢x漢x漢x漢x漢x漢x漢x\r\n\
        0123456789\r\n\
        \x1b[4;38;2;10;200;30munderlined rgb text that wraps a few times over\x1b[0m!\r\n"
        .as_bytes();
    let widths = [2u16, 3, 7, 10, 11, 20, 33, 80];
    for produced_at in widths {
        let produced = screen_rows(produced_at, bytes);
        assert!(produced.len() >= 7);
        let mut history = BlockHistory::default();
        // In two appends, cut inside the first wrapped line where there is one.
        let (head, tail) = produced.split_at(1);
        history.append(produced_at, head.to_vec());
        history.append(produced_at, tail.to_vec());
        assert_eq!(history.ops().rows_repaired, 0, "the adapter's rows follow the contract");
        assert_eq!(history.line_count(), 7);
        assert_eq!(all_rows(&mut history, produced_at), produced, "at its own width {produced_at}");
        for cols in widths {
            let expected = screen_rows(cols, bytes);
            assert_eq!(
                all_rows(&mut history, cols),
                expected,
                "produced at {produced_at}, shown at {cols}"
            );
            assert_eq!(history.row_count(cols), expected.len() as u64);
        }
    }
}

// ---------------------------------------------------------------------------------------
// 2. Style runs
// ---------------------------------------------------------------------------------------

#[test]
fn style_runs_are_split_and_merged_across_reflow() {
    let lines = [styled_line(&[("aaaaaaaaaa", RED), ("bb", plain()), ("cccccc", BOLD_ON_BLUE)])];
    let mut history = history_of(&lines, 4);

    // Produced at 4 columns the red run is cut into three rows; at 18 it is one run again.
    let wide = all_rows(&mut history, 18);
    assert_eq!(wide.len(), 1);
    let styled: Vec<(&str, Style)> = wide[0].styled().collect();
    assert_eq!(styled, [("aaaaaaaaaa", RED), ("bb", plain()), ("cccccc", BOLD_ON_BLUE)]);
    assert_eq!(wide[0].runs.iter().map(|run| run.cells).collect::<Vec<_>>(), [10, 2, 6]);

    // At 7 columns the runs are split at the row boundaries, with offsets per row.
    let narrow = all_rows(&mut history, 7);
    assert_well_formed(&narrow, 7);
    let styled: Vec<Vec<(&str, Style)>> = narrow.iter().map(|row| row.styled().collect()).collect();
    assert_eq!(
        styled,
        [
            vec![("aaaaaaa", RED)],
            vec![("aaa", RED), ("bb", plain()), ("cc", BOLD_ON_BLUE)],
            vec![("cccc", BOLD_ON_BLUE)],
        ]
    );
    assert_eq!(narrow[1].runs[1].start, 3);
    assert_eq!(narrow[1].runs[2].start, 5);
    assert_eq!(narrow.iter().map(|row| row.wrapped).collect::<Vec<_>>(), [true, true, false]);
}

#[test]
fn run_offsets_are_char_boundaries_in_multibyte_text() {
    let lines = [styled_line(&[("éèêëēėę", RED), ("漢字漢字", plain()), ("жжжжж", BOLD_ON_BLUE)])];
    let mut history = history_of(&lines, 9);
    for cols in 2..=24 {
        let rows = all_rows(&mut history, cols);
        assert_well_formed(&rows, cols);
        assert_eq!(rows, reference(&lines, cols), "cols {cols}");
    }
}

#[test]
fn a_multi_char_cluster_stays_one_run() {
    // "e" + acute is one cell; the thumbs-up with a skin tone is one double-width cluster.
    let lines = [line("abe\u{301}cd👍\u{1f3fd}ef")];
    let mut history = history_of(&lines, 80);
    for cols in 2..=12 {
        let rows = all_rows(&mut history, cols);
        assert_well_formed(&rows, cols);
        assert_eq!(rows, reference(&lines, cols), "cols {cols}");
        let runs: Vec<(&str, u16, bool)> = rows
            .iter()
            .flat_map(|row| {
                row.runs.iter().map(|run| {
                    let text = &row.text[run.start as usize..(run.start + run.len) as usize];
                    (text, run.cells, run.wide)
                })
            })
            .collect();
        assert!(runs.contains(&("e\u{301}", 1, false)), "cols {cols}: {runs:?}");
        assert!(runs.contains(&("👍\u{1f3fd}", 2, true)), "cols {cols}: {runs:?}");
    }
}

#[test]
fn equal_styles_in_adjacent_rows_merge_but_clusters_do_not() {
    // Two rows that end and start with the same style become one run when joined; a cluster
    // with a mark between them keeps the runs apart.
    let lines = [line("abcd"), line("abe\u{301}e\u{301}cd")];
    let mut history = history_of(&lines, 2);
    let rows = all_rows(&mut history, 80);
    assert_eq!(rows[0].runs.len(), 1);
    let texts: Vec<&str> = rows[1].styled().map(|(text, _)| text).collect();
    assert_eq!(texts, ["ab", "e\u{301}", "e\u{301}", "cd"]);
}

// ---------------------------------------------------------------------------------------
// 3. Wide characters, combining marks, empty and exact lines
// ---------------------------------------------------------------------------------------

#[test]
fn a_wide_cluster_that_does_not_fit_starts_the_next_row() {
    let lines = [line("ab漢c😀d")];
    let mut history = history_of(&lines, 80);

    let rows = all_rows(&mut history, 3);
    let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
    // "ab" leaves one cell, too small for the wide cluster: the row ends one cell early.
    assert_eq!(texts, ["ab", "漢c", "😀d"]);
    assert_eq!(rows.iter().map(Row::cells).collect::<Vec<_>>(), [2, 3, 3]);
    assert_eq!(rows.iter().map(|row| row.wrapped).collect::<Vec<_>>(), [true, true, false]);

    let rows = all_rows(&mut history, 4);
    let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts, ["ab漢", "c😀d"]);
    assert_eq!(history.row_count(3), 3);
    assert_eq!(history.row_count(4), 2);
}

#[test]
fn a_line_of_only_wide_clusters_at_odd_widths() {
    let lines = [line("漢字漢字漢字漢")];
    let mut history = history_of(&lines, 14);
    for (cols, per_row) in
        [(2u16, 1usize), (3, 1), (4, 2), (5, 2), (7, 3), (13, 6), (14, 7), (15, 7)]
    {
        let rows = all_rows(&mut history, cols);
        assert_well_formed(&rows, cols);
        assert_eq!(rows.len(), 7usize.div_ceil(per_row), "cols {cols}");
        assert_eq!(history.row_count(cols), rows.len() as u64, "cols {cols}");
        for row in &rows[..rows.len() - 1] {
            assert_eq!(row.cells(), per_row * 2, "cols {cols}");
            assert_eq!(row.runs.len(), 1);
            assert!(row.runs[0].wide && row.wrapped);
        }
        assert_eq!(rows, reference(&lines, cols), "cols {cols}");
    }
}

#[test]
fn combining_marks_stay_with_their_base_and_take_no_cell() {
    let lines = [line("e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}")];
    let mut history = history_of(&lines, 80);
    let rows = all_rows(&mut history, 2);
    let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts, ["e\u{301}e\u{301}", "e\u{301}e\u{301}", "e\u{301}"]);
    assert_eq!(rows.iter().map(Row::cells).collect::<Vec<_>>(), [2, 2, 1]);
    assert_eq!(history.line_widths(0, 1), [5]);
}

#[test]
fn an_empty_line_is_one_empty_row() {
    let lines = [line("a"), line(""), line(""), line("b")];
    let mut history = history_of(&lines, 80);
    for cols in [2u16, 80] {
        let rows = all_rows(&mut history, cols);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1], Row::default());
        assert_eq!(rows[2], Row::default());
        assert_eq!(history.row_count(cols), 4);
    }
    assert_eq!(history.line_widths(0, 10), [1, 0, 0, 1]);
}

#[test]
fn a_line_of_exactly_cols_cells_has_no_spurious_row() {
    let lines = [line("0123456789"), line("漢字漢字漢"), line("01234567890123456789")];
    let mut history = history_of(&lines, 10);
    let rows = all_rows(&mut history, 10);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows.iter().map(|row| row.wrapped).collect::<Vec<_>>(), [false, false, true, false]);
    assert_eq!(history.row_count(10), 4);
    assert_eq!(history.row_count(20), 3);
    assert_eq!(history.row_count(5), 2 + 3 + 4);
}

#[test]
fn widths_below_the_minimum_are_raised_to_it() {
    assert_eq!(MIN_WRAP_COLS, 2);
    let lines = [line("ab漢c"), line(""), line("😀😀")];
    let mut history = history_of(&lines, 80);
    let at_two = all_rows(&mut history, 2);
    assert_well_formed(&at_two, 2);
    assert_eq!(at_two, reference(&lines, 2));
    for cols in [0u16, 1] {
        assert_eq!(all_rows(&mut history, cols), at_two, "cols {cols}");
        assert_eq!(history.row_count(cols), at_two.len() as u64);
        assert_eq!(history.rows(cols, 1, 2), at_two[1..3]);
    }
    // 0, 1, and 2 are one width: one index.
    assert_eq!(history.ops().index_builds, 1);
}

// ---------------------------------------------------------------------------------------
// Fetch ranges
// ---------------------------------------------------------------------------------------

#[test]
fn ranges_are_clamped_like_the_contract_says() {
    let lines = [line("abcdefgh"), line("ij")];
    let mut history = history_of(&lines, 80);
    let all = all_rows(&mut history, 3);
    assert_eq!(all.len(), 4);
    assert_eq!(history.rows(3, 1, 2), all[1..3]);
    assert_eq!(history.rows(3, 3, 5), all[3..]);
    assert!(history.rows(3, 4, 5).is_empty());
    assert!(history.rows(3, u64::MAX, 5).is_empty());
    assert!(history.rows(3, 0, 0).is_empty());
    let mut empty = BlockHistory::default();
    assert!(empty.rows(80, 0, 10).is_empty());
    assert_eq!(empty.row_count(80), 0);
    assert_eq!(empty.line_count(), 0);
    assert!(empty.line_widths(0, 10).is_empty());
    assert_eq!(empty.bytes(), 0, "an empty history holds no heap memory");
}

// ---------------------------------------------------------------------------------------
// Malformed rows
// ---------------------------------------------------------------------------------------

#[test]
fn rows_that_break_the_run_contract_are_repaired_not_rejected() {
    let run = |start, len, cells, wide| StyleRun { start, len, cells, wide, style: RED };
    let bad = [
        // Runs do not cover the text.
        Row { text: "abcdef".into(), runs: vec![run(0, 3, 3, false)], wrapped: false },
        // No runs at all.
        Row { text: "abc".into(), runs: Vec::new(), wrapped: false },
        // A gap between runs.
        Row {
            text: "abcdef".into(),
            runs: vec![run(0, 2, 2, false), run(3, 3, 3, false)],
            wrapped: false,
        },
        // A run past the end.
        Row { text: "abc".into(), runs: vec![run(0, 9, 9, false)], wrapped: false },
        // A run that ends inside a character.
        Row { text: "é".into(), runs: vec![run(0, 1, 1, false)], wrapped: false },
        // Cells that match neither reading of the run.
        Row { text: "abc".into(), runs: vec![run(0, 3, 2, false)], wrapped: false },
        // An empty run that claims cells.
        Row { text: "".into(), runs: vec![run(0, 0, 4, false)], wrapped: false },
        // Offsets that overflow.
        Row { text: "abc".into(), runs: vec![run(u32::MAX, u32::MAX, 1, false)], wrapped: false },
        // A "cluster" far longer than any cluster.
        Row { text: "x".repeat(5000), runs: vec![run(0, 5000, 1, false)], wrapped: false },
    ];
    let mut history = BlockHistory::default();
    history.append(80, bad.to_vec());
    assert_eq!(history.ops().rows_repaired, bad.len() as u64);
    assert_eq!(history.line_count(), bad.len() as u64);
    for cols in [2u16, 3, 80] {
        let rows = all_rows(&mut history, cols);
        assert_well_formed(&rows, cols);
        let texts: Vec<String> = bad.iter().map(|row| row.text.clone()).collect();
        assert_eq!(joined(&rows), texts, "the text survives; cols {cols}");
        assert!(rows.iter().flat_map(|row| &row.runs).all(|run| run.style == plain()));
    }
    // One cell per `char`.
    assert_eq!(history.line_widths(0, 5), [6, 3, 6, 3, 1]);
}

#[test]
fn empty_runs_and_one_wide_multi_char_cluster_are_accepted() {
    let row = Row {
        text: "a👍\u{1f3fd}".into(),
        runs: vec![
            StyleRun { start: 0, len: 0, cells: 0, wide: false, style: RED },
            StyleRun { start: 0, len: 1, cells: 1, wide: false, style: plain() },
            StyleRun { start: 1, len: 8, cells: 2, wide: true, style: plain() },
        ],
        wrapped: false,
    };
    let mut history = BlockHistory::default();
    history.append(80, vec![row]);
    assert_eq!(history.ops().rows_repaired, 0);
    assert_eq!(all_rows(&mut history, 80), reference(&[line("a👍\u{1f3fd}")], 80));
    assert_eq!(history.line_widths(0, 1), [3]);
}

// ---------------------------------------------------------------------------------------
// 6. Incremental index
// ---------------------------------------------------------------------------------------

fn numbered_rows(range: std::ops::Range<u64>) -> Vec<Row> {
    range
        .map(|n| ascii_row(&format!("line {n:>6} {}", "x".repeat((n % 150) as usize)), false))
        .collect()
}

#[test]
fn row_count_at_a_cached_width_measures_only_the_appended_lines() {
    let mut history = BlockHistory::default();
    history.append(200, numbered_rows(0..1000));
    assert_eq!(history.ops().lines_indexed, 0, "appending builds no index");

    let first = history.row_count(80);
    assert_eq!(history.ops().index_builds, 1);
    assert_eq!(history.ops().lines_indexed, 1000);

    // Asking again costs nothing.
    assert_eq!(history.row_count(80), first);
    assert_eq!(history.rows(80, first / 2, 20).len(), 20);
    assert_eq!(history.ops().lines_indexed, 1000);

    // Ten more lines: ten more measurements, not 1010.
    history.append(200, numbered_rows(1000..1010));
    let second = history.row_count(80);
    assert!(second > first);
    assert_eq!(history.ops().lines_indexed, 1010);
    assert_eq!(history.ops().index_builds, 1);

    // An open line is measured from where the last call stopped, and not through the index.
    history.append(200, vec![ascii_row(&"y".repeat(200), true)]);
    assert_eq!(history.row_count(80), second + 3);
    history.append(200, vec![ascii_row(&"y".repeat(200), true)]);
    assert_eq!(history.row_count(80), second + 5);
    assert_eq!(history.ops().lines_indexed, 1010);
    history.append(200, vec![ascii_row("end", false)]);
    assert_eq!(history.row_count(80), second + 6);
    assert_eq!(history.ops().lines_indexed, 1011);
}

#[test]
fn an_evicted_width_is_rebuilt_and_gives_the_same_answers() {
    let limits = HistoryLimits { wrap_cache_widths: 4, ..HistoryLimits::default() };
    let mut history = BlockHistory::new(limits);
    history.append(200, numbered_rows(0..500));
    let count = history.row_count(80);
    let window = history.rows(80, count / 3, 40);
    let all = all_rows(&mut history, 80);
    assert_eq!(history.ops().index_builds, 1);

    // Four other widths push 80 out of the cache.
    for cols in [81u16, 82, 83, 84] {
        history.row_count(cols);
    }
    assert_eq!(history.ops().index_builds, 5);
    assert_eq!(history.ops().lines_indexed, 5 * 500);
    let index_bytes = history.memory().index_bytes;

    assert_eq!(history.row_count(80), count);
    assert_eq!(history.ops().index_builds, 6, "80 was evicted and is rebuilt");
    assert_eq!(history.ops().lines_indexed, 6 * 500);
    assert_eq!(history.rows(80, count / 3, 40), window);
    assert_eq!(all_rows(&mut history, 80), all);
    assert_eq!(history.ops().index_builds, 6);
    // The cache holds four indexes of equal size before and after: memory does not grow.
    assert_eq!(history.memory().index_bytes, index_bytes);

    // The most recently used widths are the ones that stay: 82, 83, 84, 80.
    history.row_count(84);
    history.row_count(82);
    assert_eq!(history.ops().index_builds, 6);
    history.row_count(81);
    assert_eq!(history.ops().index_builds, 7);
}

#[test]
fn a_fetch_walks_at_most_one_stride_of_lines() {
    let mut history = BlockHistory::default();
    for start in (0..100_000u64).step_by(5000) {
        history.append(200, numbered_rows(start..start + 5000));
    }
    let total = history.row_count(80);
    let before = history.ops();
    let reference_rows = history.rows(80, total / 2, 100);
    let after = history.ops();
    assert_eq!(reference_rows.len(), 100);
    assert_eq!(after.rows_emitted - before.rows_emitted, 100);
    assert_eq!(after.lines_indexed, before.lines_indexed, "no line is measured again");
    assert!(
        after.lines_scanned - before.lines_scanned <= u64::from(INDEX_STRIDE),
        "walked {} lines",
        after.lines_scanned - before.lines_scanned
    );
    assert_eq!(after.bytes_scanned, before.bytes_scanned, "ASCII needs no scan");
    assert!(after.run_steps - before.run_steps <= 2, "the seek is O(1) in a plain line");

    // The rows are the right ones: compare with a walk from the top.
    let mut uncached = BlockHistory::default();
    uncached.append(200, numbered_rows(0..100_000));
    let all = all_rows(&mut uncached, 80);
    assert_eq!(all.len() as u64, total);
    let mid = (total / 2) as usize;
    assert_eq!(reference_rows, all[mid..mid + 100]);
}

// ---------------------------------------------------------------------------------------
// 7. Over-long lines
// ---------------------------------------------------------------------------------------

#[test]
fn an_over_long_line_is_cut_at_the_limit_with_soft_breaks() {
    let limits = HistoryLimits { max_line_bytes: 16, ..HistoryLimits::default() };
    let text: String = (0..50u8).map(|n| char::from(b'a' + n % 26)).collect();
    let mut history = BlockHistory::new(limits);
    // Fed as rows of 7 cells, so the cuts fall inside rows.
    history.append(7, produce(&[line(&text)], 7));
    assert_eq!(history.line_count(), 4);
    assert_eq!(history.line_widths(0, 10), [16, 16, 16, 2]);
    assert_eq!(history.ops().forced_breaks, 3);

    let rows = all_rows(&mut history, 80);
    let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts, [&text[..16], &text[16..32], &text[32..48], &text[48..]]);
    // A cut is a soft break: joining by the flags gives the original line back.
    assert_eq!(rows.iter().map(|row| row.wrapped).collect::<Vec<_>>(), [true, true, true, false]);
    assert_eq!(joined(&rows), std::slice::from_ref(&text));

    let rows = all_rows(&mut history, 5);
    assert_well_formed(&rows, 5);
    assert_eq!(joined(&rows), [text]);
    assert_eq!(history.row_count(5), 4 + 4 + 4 + 1);
}

#[test]
fn a_cut_never_splits_a_character_or_a_cluster() {
    let limits = HistoryLimits { max_line_bytes: 16, ..HistoryLimits::default() };
    // 3-byte characters: five fit in 16 bytes. Then clusters of 3 bytes with a mark.
    let lines = [
        line("漢字漢字漢字漢字漢字漢字"),
        line("e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}"),
    ];
    let mut history = BlockHistory::new(limits);
    history.append(9, produce(&lines, 9));
    assert_eq!(history.line_widths(0, 10), [10, 10, 4, 5, 2]);
    for cols in [2u16, 3, 9, 80] {
        let rows = all_rows(&mut history, cols);
        assert_well_formed(&rows, cols);
        assert_eq!(rows, reference(&cut_lines(&lines, 16), cols), "cols {cols}");
        assert_eq!(joined(&rows), [lines[0].text(), lines[1].text()]);
    }
}

#[test]
fn a_line_exactly_at_the_limit_is_not_cut_and_gets_no_empty_tail() {
    let limits = HistoryLimits { max_line_bytes: 8, ..HistoryLimits::default() };
    let mut history = BlockHistory::new(limits);
    history.append(4, vec![ascii_row("abcd", true), ascii_row("efgh", false)]);
    history.append(4, vec![ascii_row("abcd", true), ascii_row("efgh", true)]);
    history.append(4, vec![ascii_row("", false)]);
    assert_eq!(history.line_count(), 2);
    assert_eq!(history.ops().forced_breaks, 0);
    assert_eq!(
        all_rows(&mut history, 80),
        [ascii_row("abcdefgh", false), ascii_row("abcdefgh", false)]
    );
}

#[test]
fn a_cluster_longer_than_the_limit_is_a_line_of_its_own() {
    let limits = HistoryLimits { max_line_bytes: 2, ..HistoryLimits::default() };
    let lines = [line("a漢e\u{301}\u{302}b")];
    let mut history = BlockHistory::new(limits);
    history.append(80, produce(&lines, 80));
    assert_eq!(history.line_widths(0, 10), [1, 2, 1, 1]);
    let rows = all_rows(&mut history, 80);
    assert_eq!(rows, reference(&cut_lines(&lines, 2), 80));
    assert_eq!(joined(&rows), [lines[0].text()]);
}

#[test]
fn limits_are_clamped() {
    let history = BlockHistory::new(HistoryLimits { max_line_bytes: 0, wrap_cache_widths: 0 });
    assert_eq!(history.limits(), HistoryLimits { max_line_bytes: 1, wrap_cache_widths: 1 });
    let history = BlockHistory::new(HistoryLimits {
        max_line_bytes: usize::MAX,
        wrap_cache_widths: usize::MAX,
    });
    assert_eq!(
        history.limits(),
        HistoryLimits { max_line_bytes: MAX_LINE_BYTES, wrap_cache_widths: MAX_CACHED_WIDTHS }
    );
    let default = BlockHistory::default().limits();
    assert_eq!(default, HistoryLimits { max_line_bytes: 1024 * 1024, wrap_cache_widths: 4 });

    // With one cached width everything still works; every change of width rebuilds.
    let mut history = BlockHistory::new(HistoryLimits { max_line_bytes: 0, wrap_cache_widths: 0 });
    history.append(80, produce(&[line("abc")], 80));
    assert_eq!(history.line_count(), 3);
    assert_eq!(history.row_count(80), 3);
    assert_eq!(history.row_count(2), 3);
    assert_eq!(history.row_count(80), 3);
    assert_eq!(history.ops().index_builds, 3);
}

// ---------------------------------------------------------------------------------------
// 8. line_widths, clear, bytes, compact
// ---------------------------------------------------------------------------------------

#[test]
fn line_widths_agree_with_the_reference() {
    let lines: Vec<Line> = (0..300u32)
        .map(|n| match n % 4 {
            0 => line(&"a".repeat((n % 97) as usize)),
            1 => line(&"漢".repeat((n % 13) as usize)),
            2 => styled_line(&[("ab", RED), ("e\u{301}", plain()), ("😀", BOLD_ON_BLUE)]),
            _ => line(""),
        })
        .collect();
    let expected: Vec<u32> = lines.iter().map(Line::cells).collect();
    let mut history = BlockHistory::default();
    for chunk in produce(&lines, 11).chunks(17) {
        history.append(11, chunk.to_vec());
    }
    assert_eq!(history.line_count(), 300);
    assert_eq!(history.line_widths(0, u32::MAX), expected);
    assert_eq!(history.line_widths(0, 300), expected);
    assert_eq!(history.line_widths(120, 7), expected[120..127]);
    assert_eq!(history.line_widths(298, 7), expected[298..]);
    assert!(history.line_widths(300, 7).is_empty());
    assert!(history.line_widths(u64::MAX, 7).is_empty());
    assert!(history.line_widths(0, 0).is_empty());
}

#[test]
fn clear_resets_everything() {
    let lines = [line("abcdefghij"), styled_line(&[("red", RED)])];
    let mut history = history_of(&lines, 4);
    history.append(4, vec![ascii_row("open", true)]);
    assert_eq!(history.row_count(4), 5);
    assert!(history.bytes() > 0);

    history.clear();
    assert_eq!(history.line_count(), 0);
    assert_eq!(history.row_count(4), 0);
    assert!(history.rows(4, 0, 10).is_empty());
    assert!(history.line_widths(0, 10).is_empty());
    assert_eq!(history.memory().text_bytes, 0);
    assert_eq!(history.memory().style_bytes, 0);

    // The open line is gone too: new rows start a new line, and old indexes are not reused.
    history.append(4, vec![ascii_row("new", false)]);
    assert_eq!(history.line_count(), 1);
    assert_eq!(all_rows(&mut history, 4), [ascii_row("new", false)]);
    assert_eq!(history.row_count(4), 1);

    // ED 3 clears; the block goes on (spec §5.5 item 4).
    history.clear();
    history.append(4, produce(&lines, 4));
    assert_eq!(all_rows(&mut history, 4), reference(&lines, 4));
}

#[test]
fn bytes_tracks_growth_and_is_the_sum_of_the_memory_parts() {
    let mut history = BlockHistory::default();
    assert_eq!(history.bytes(), 0);
    let mut text = 0;
    let mut lines = 0;
    for round in 0..50u64 {
        let rows = numbered_rows(round * 200..(round + 1) * 200);
        text += rows.iter().map(|row| row.text.len()).sum::<usize>();
        lines += rows.len();
        history.append(200, rows);
        let now = history.bytes();
        let memory = history.memory();
        assert_eq!(now, memory.total());
        // Capacities: at least what is stored, at most twice that while a chunk grows.
        assert!(memory.text_bytes >= text, "all text is accounted for");
        assert!(memory.index_bytes >= 4 * lines, "the line index is accounted for");
        assert!(now <= 2 * (text + 4 * lines) + 4096, "{memory:?} for {text} bytes of text");
    }
    let before = history.bytes();
    history.row_count(80);
    assert!(history.bytes() > before, "a row index is accounted for");
}

#[test]
fn plain_ascii_lines_cost_their_text_plus_four_bytes() {
    let mut history = BlockHistory::default();
    let lines = 20_000u64;
    let mut text = 0usize;
    for start in (0..lines).step_by(1000) {
        let rows: Vec<Row> =
            (start..start + 1000).map(|n| ascii_row(&format!("{n:<80}"), false)).collect();
        text += rows.iter().map(|row| row.text.len()).sum::<usize>();
        history.append(80, rows);
    }
    history.compact();
    let memory = history.memory();
    assert_eq!(text, 80 * lines as usize);
    assert!(
        (text..=text + text / 64).contains(&memory.text_bytes),
        "text is stored once, with no slack after compaction: {memory:?}"
    );
    assert_eq!(memory.style_bytes, 0, "unstyled ASCII lines store no runs");
    let per_line = memory.index_bytes as f64 / lines as f64;
    assert!((4.0..4.2).contains(&per_line), "index bytes per line: {per_line}");

    // A cached width adds 16 bytes per `INDEX_STRIDE` lines.
    history.row_count(80);
    history.compact();
    let with_index = history.memory().index_bytes - memory.index_bytes;
    assert!(with_index as u64 <= 16 * (lines / u64::from(INDEX_STRIDE) + 1) + 1024, "{with_index}");
}

#[test]
fn styled_lines_store_their_runs_once() {
    let lines: Vec<Line> = (0..1000)
        .map(|_| styled_line(&[("error", RED), (": text ", plain()), ("file.rs", BOLD_ON_BLUE)]))
        .collect();
    // Produced at 4 columns, the three runs of a line arrive cut into five rows; they are
    // stored as three runs of 12 bytes plus 12 bytes for the line.
    let mut history = history_of(&lines, 4);
    history.compact();
    let memory = history.memory();
    let per_line = memory.style_bytes as f64 / 1000.0;
    assert!((48.0..50.0).contains(&per_line), "style bytes per line: {per_line}");
}

#[test]
fn compact_changes_no_answer_and_appending_still_works() {
    let lines = [line("abcdefghij"), styled_line(&[("red", RED), ("漢字", plain())])];
    let mut history = history_of(&lines, 6);
    history.append(6, vec![ascii_row("open..", true)]);
    let before = all_rows(&mut history, 5);
    let bytes = history.bytes();
    history.compact();
    assert!(history.bytes() <= bytes);
    assert_eq!(all_rows(&mut history, 5), before);
    history.append(6, vec![ascii_row("closed", false)]);
    let rows = all_rows(&mut history, 80);
    assert_eq!(rows.last().map(|row| row.text.as_str()), Some("open..closed"));
    assert_eq!(history.line_count(), 3);
}

#[test]
fn chunks_fill_and_lines_keep_their_order_across_them() {
    // More lines than one chunk takes, and more text than one chunk takes.
    let count = CHUNK_MAX_LINES as u64 * 2 + 10;
    let mut history = BlockHistory::default();
    history.append(200, (0..count).map(|n| ascii_row(&n.to_string(), false)).collect());
    history.append(200, numbered_rows(0..2000));
    assert_eq!(history.line_count(), count + 2000);
    let rows = history.rows(200, count - 2, 4);
    let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts[0], (count - 2).to_string());
    assert_eq!(texts[1], (count - 1).to_string());
    assert_eq!(texts[2], numbered_rows(0..1)[0].text);
    assert_eq!(texts[3], numbered_rows(1..2)[0].text);
    assert_eq!(history.line_widths(CHUNK_MAX_LINES as u64 - 1, 2), [4, 4]);
    let expected: Vec<Row> = numbered_rows(0..2000);
    assert_eq!(history.rows(200, count, 2000), expected);
}

#[test]
fn debug_output_never_shows_content() {
    let mut history = history_of(&[line("secret-token-123")], 80);
    history.row_count(80);
    let debug = format!("{history:?}");
    assert!(!debug.contains("secret"), "{debug}");
    assert!(debug.contains("lines: 1"), "{debug}");
}

/// A line whose shape depends on `n`: styled, double-width, with clusters, plain, or empty.
fn varied_line(n: u64) -> Line {
    match n % 5 {
        0 => styled_line(&[
            (&format!("error {n}"), RED),
            (": something failed in ", plain()),
            (&format!("file{n}.rs"), BOLD_ON_BLUE),
        ]),
        1 => line(&format!("漢字{n}漢字 wide 한글 and 😀 at line {n}")),
        2 => styled_line(&[
            (&format!("{n} e\u{301}te\u{301} "), RGB_UNDERLINE),
            ("👍\u{1f3fd}", plain()),
            ("漢漢漢", RED),
        ]),
        3 => line(&format!("plain ascii line number {n}")),
        _ => line(""),
    }
}

#[test]
fn styled_and_wide_lines_read_back_from_later_and_sealed_chunks() {
    // About 400 KiB of text: several chunks filled by size, all but the last one sealed
    // when the next began. The rows are sealed now and then, also inside a wrapped line.
    let lines: Vec<Line> = (0..12_000).map(varied_line).collect();
    let produced: Vec<ProducedRow> = lines.iter().flat_map(|line| wrap_line(line, 13)).collect();
    let mut model = Model::default();
    let mut history = BlockHistory::default();
    for (index, batch) in produced.chunks(97).enumerate() {
        for (row, clusters) in batch {
            model.append(row.wrapped, clusters);
        }
        history.append(13, batch.iter().map(|(row, _)| row.clone()).collect());
        if index % 40 == 39 {
            history.seal();
            model.seal();
        }
    }
    history.seal();
    model.seal();
    assert!(model.lines.len() > lines.len(), "some seals fell inside a wrapped line");
    assert_eq!(history.line_count(), model.lines.len() as u64);
    assert!(history.memory().text_bytes > 4 * CHUNK_TARGET_BYTES, "{:?}", history.memory());
    assert!(history.memory().style_bytes > 0);

    for cols in [13u16, 5, 40] {
        let expected = reference(&model.lines, cols);
        let total = expected.len();
        assert_eq!(history.row_count(cols), total as u64, "cols {cols}");
        // Windows in the first chunk, deep in later ones, and at the very end.
        for first in [0, total / 3, total / 2, total * 9 / 10, total - 50] {
            let end = (first + 200).min(total);
            assert_eq!(
                history.rows(cols, first as u64, 200),
                expected[first..end],
                "cols {cols}, rows from {first}"
            );
        }
        assert_eq!(all_rows(&mut history, cols), expected, "cols {cols}");
    }
    let widths: Vec<u32> = model.lines.iter().map(Line::cells).collect();
    assert_eq!(history.line_widths(0, u32::MAX), widths);
    let middle = widths.len() / 2;
    assert_eq!(history.line_widths(middle as u64, 100), widths[middle..middle + 100]);

    // Chunks filled by line count: short styled lines, more than two chunks of them.
    let short: Vec<Line> = (0..CHUNK_MAX_LINES as u64 * 2 + 500)
        .map(|n| match n % 3 {
            0 => styled_line(&[("a", RED), ("漢", plain())]),
            1 => styled_line(&[("e\u{301}", BOLD_ON_BLUE)]),
            _ => line("😀"),
        })
        .collect();
    let mut history = history_of(&short, 80);
    assert!(history.memory().text_bytes < CHUNK_TARGET_BYTES * 3 / 2, "filled by lines, not text");
    for cols in [2u16, 80] {
        let expected = reference(&short, cols);
        for first in [CHUNK_MAX_LINES - 2, CHUNK_MAX_LINES * 2 - 2, expected.len() - 10] {
            let end = (first + 20).min(expected.len());
            assert_eq!(history.rows(cols, first as u64, 20), expected[first..end], "cols {cols}");
        }
        assert_eq!(all_rows(&mut history, cols), expected, "cols {cols}");
    }
    let widths: Vec<u32> = short.iter().map(Line::cells).collect();
    let at = CHUNK_MAX_LINES - 3;
    assert_eq!(history.line_widths(at as u64, 6), widths[at..at + 6]);
}

// ---------------------------------------------------------------------------------------
// Seal
// ---------------------------------------------------------------------------------------

#[test]
fn seal_closes_an_open_line_and_the_next_append_starts_a_new_line() {
    let first = styled_line(&[("ab漢字", RED), ("cdefgh", plain())]);
    let second = line("ijklmnopq e\u{301}");
    // At 4 columns the first line ends in a full row; the screen marked it as continuing.
    let head = produce(&[Line { open: true, ..first.clone() }], 4);
    assert!(head.last().is_some_and(|row| row.wrapped && row.cells() == 4));
    let tail = produce(std::slice::from_ref(&second), 4);
    let mut cleared = head.clone();
    if let Some(last) = cleared.last_mut() {
        last.wrapped = false;
    }
    let widths = [2u16, 3, 4, 5, 9, 80];

    let mut history = BlockHistory::default();
    history.append(4, head);
    assert_eq!(history.line_count(), 1);
    assert!(all_rows(&mut history, 4).last().is_some_and(|row| row.wrapped), "open: continues");

    history.seal();
    assert_eq!(history.line_count(), 1);
    assert_eq!(all_rows(&mut history, 4), cleared, "the same rows, the last flag cleared");
    for cols in widths {
        let rows = all_rows(&mut history, cols);
        assert_eq!(rows, reference(std::slice::from_ref(&first), cols), "cols {cols}");
        assert!(rows.last().is_some_and(|row| !row.wrapped), "a sealed line ends; cols {cols}");
    }

    history.append(4, tail.clone());
    assert_eq!(history.line_count(), 2, "the sealed line does not continue into the next rows");
    assert_eq!(history.line_widths(0, 10), [first.cells(), second.cells()]);

    // The same as a history that was fed those rows with the last flag cleared.
    let mut unsealed = BlockHistory::default();
    unsealed.append(4, cleared.into_iter().chain(tail).collect());
    let lines = [first, second];
    for cols in widths {
        let rows = all_rows(&mut history, cols);
        assert_eq!(rows, reference(&lines, cols), "cols {cols}");
        assert_eq!(rows, all_rows(&mut unsealed, cols), "cols {cols}");
        assert_eq!(history.row_count(cols), rows.len() as u64);
    }
}

#[test]
fn sealing_twice_or_sealing_an_empty_history_changes_nothing() {
    let mut history = BlockHistory::default();
    history.seal();
    history.seal();
    assert_eq!(history.line_count(), 0);
    assert_eq!(history.row_count(80), 0);
    assert!(history.rows(80, 0, 10).is_empty());
    assert_eq!(history.bytes(), 0, "sealing an empty history allocates nothing");

    history.append(4, vec![ascii_row("abcd", true)]);
    history.seal();
    let once = (history.line_count(), all_rows(&mut history, 3), history.line_widths(0, 10));
    history.seal();
    history.seal();
    assert_eq!((history.line_count(), all_rows(&mut history, 3), history.line_widths(0, 10)), once);
    assert_eq!(once.1, [ascii_row("abc", true), ascii_row("d", false)]);

    // After a line that ended by itself a seal adds no empty line.
    history.append(4, vec![ascii_row("x", false)]);
    history.seal();
    assert_eq!(history.line_count(), 2);

    // An open line without content is an empty line once sealed.
    history.append(4, vec![ascii_row("", true)]);
    history.seal();
    assert_eq!(history.line_count(), 3);
    history.append(4, vec![ascii_row("y", false)]);
    let texts: Vec<String> = all_rows(&mut history, 80).into_iter().map(|row| row.text).collect();
    assert_eq!(texts, ["abcd", "x", "", "y"]);
    assert_eq!(history.rows(80, 2, 1), [Row::default()]);
}

#[test]
fn seal_keeps_cached_widths_consistent() {
    let closed = [line("0123456789"), styled_line(&[("漢字漢字漢", RED), ("abc", plain())])];
    let open =
        styled_line(&[("x漢x漢x漢x漢x漢", BOLD_ON_BLUE), ("tail of the open line", plain())]);
    let mut history = BlockHistory::default();
    history.append(6, produce(&closed, 6));
    history.append(6, produce(&[Line { open: true, ..open.clone() }], 6));

    // Four widths: all stay cached. Each has measured the open line and remembers a row
    // start inside it from a fetch of its last rows.
    let widths = [3u16, 4, 7, 80];
    let before = widths.map(|cols| {
        let count = history.row_count(cols);
        let rows = all_rows(&mut history, cols);
        assert_eq!(rows.len() as u64, count);
        assert_eq!(history.rows(cols, count.saturating_sub(2), 2), rows[rows.len().max(2) - 2..]);
        rows
    });
    let ops_before = history.ops();

    history.seal();
    let mut lines = closed.to_vec();
    lines.push(open);
    for (cols, old) in widths.into_iter().zip(before) {
        assert_eq!(history.row_count(cols), old.len() as u64, "a seal adds no row; cols {cols}");
        let rows = all_rows(&mut history, cols);
        assert_eq!(rows, reference(&lines, cols), "cols {cols}");
        // Only the flag of the last row differs from before the seal.
        let mut expected = old;
        if let Some(last) = expected.last_mut() {
            assert!(last.wrapped);
            last.wrapped = false;
        }
        assert_eq!(rows, expected, "cols {cols}");
        for first in 0..rows.len() {
            let end = (first + 3).min(rows.len());
            assert_eq!(history.rows(cols, first as u64, 3), rows[first..end], "cols {cols}");
        }
    }
    let ops = history.ops();
    assert_eq!(ops.index_builds, ops_before.index_builds, "no width was rebuilt");
    assert_eq!(
        ops.lines_indexed - ops_before.lines_indexed,
        widths.len() as u64,
        "each cached width takes the sealed line into its index once"
    );

    // Appending after the seal: a new line at every cached width.
    lines.push(line("after the seal 漢字"));
    history.append(6, produce(&lines[3..], 6));
    for cols in widths {
        let rows = all_rows(&mut history, cols);
        assert_eq!(rows, reference(&lines, cols), "cols {cols}");
        assert_eq!(history.row_count(cols), rows.len() as u64);
    }
    assert_eq!(history.ops().index_builds, ops_before.index_builds);
}

// ---------------------------------------------------------------------------------------
// 4 and 5. Property tests
// ---------------------------------------------------------------------------------------

fn style_strategy() -> impl Strategy<Value = Style> {
    prop::sample::select(vec![plain(), plain(), RED, BOLD_ON_BLUE, RGB_UNDERLINE])
}

/// Text and width of one cluster: ASCII, other one-cell characters, double-width
/// characters, and clusters with marks of both widths.
fn cluster_strategy() -> impl Strategy<Value = (String, bool)> {
    prop_oneof![
        6 => (0x20u8..0x7f).prop_map(|byte| (char::from(byte).to_string(), false)),
        2 => prop::sample::select(vec!["é", "ж", "ß", "→", "ñ"]).prop_map(|s| (s.to_owned(), false)),
        2 => prop::sample::select(vec!["漢", "字", "😀", "한", "語"]).prop_map(|s| (s.to_owned(), true)),
        1 => prop::sample::select(vec!["e\u{301}", "a\u{308}\u{304}", "n\u{303}"])
            .prop_map(|s| (s.to_owned(), false)),
        1 => prop::sample::select(vec!["👍\u{1f3fd}", "❤\u{fe0f}", "漢\u{301}"])
            .prop_map(|s| (s.to_owned(), true)),
    ]
}

fn line_strategy() -> impl Strategy<Value = Line> {
    prop::collection::vec(
        (style_strategy(), prop::collection::vec(cluster_strategy(), 0..40)),
        0..6,
    )
    .prop_map(|segments| {
        let clusters = segments
            .into_iter()
            .flat_map(|(style, clusters)| {
                clusters.into_iter().map(move |(text, wide)| Cluster { text, wide, style })
            })
            .collect();
        Line { clusters, open: false }
    })
}

/// A session's worth of input: lines, the width each was produced at (a resize changes it),
/// whether the last line is still open, how the rows are cut into appends, and after which
/// appends the history is sealed (a seal inside a soft-wrapped line splits it).
#[derive(Debug, Clone)]
struct Scenario {
    lines: Vec<Line>,
    widths: Vec<u16>,
    batches: Vec<usize>,
    seals: Vec<bool>,
}

fn scenario_strategy(max_lines: usize) -> impl Strategy<Value = Scenario> {
    (
        prop::collection::vec(line_strategy(), 0..max_lines),
        prop::collection::vec(2u16..=200, 1..4),
        any::<bool>(),
        prop::collection::vec(1usize..9, 1..12),
        prop::collection::vec(prop::bool::weighted(0.3), 1..8),
    )
        .prop_map(|(mut lines, widths, open_last, batches, seals)| {
            if let Some(last) = lines.last_mut() {
                last.open = open_last;
            }
            Scenario { lines, widths, batches, seals }
        })
}

impl Scenario {
    /// Whether the history is sealed after append number `index`.
    fn seals_after(&self, index: usize) -> bool {
        self.seals[index % self.seals.len()]
    }

    /// Appends everything to `history` and seals where the scenario says so. Returns the
    /// lines the history must hold, and the rows as they were fed, with the soft-wrap flag
    /// cleared on each row that was the last one when the history was sealed.
    fn feed(&self, history: &mut BlockHistory) -> (Model, Vec<Row>) {
        let mut model = Model::default();
        let mut fed: Vec<Row> = Vec::new();
        for (index, (cols, batch)) in self.appends().into_iter().enumerate() {
            for (row, clusters) in &batch {
                model.append(row.wrapped, clusters);
                fed.push(row.clone());
            }
            history.append(cols, batch.into_iter().map(|(row, _)| row).collect());
            if self.seals_after(index) {
                history.seal();
                model.seal();
                if let Some(last) = fed.last_mut() {
                    last.wrapped = false;
                }
            }
        }
        (model, fed)
    }

    /// The appends, in order.
    fn appends(&self) -> Vec<Append> {
        let mut produced = Vec::new();
        for (index, line) in self.lines.iter().enumerate() {
            let cols = self.widths[index % self.widths.len()];
            produced.extend(wrap_line(line, cols).into_iter().map(|row| (cols, row)));
        }
        let mut appends: Vec<Append> = Vec::new();
        let mut sizes = self.batches.iter().cycle();
        let mut room = 0;
        for (cols, row) in produced {
            if room == 0 {
                room = *sizes.next().unwrap_or(&1);
                appends.push((cols, Vec::new()));
            }
            if let Some((_, batch)) = appends.last_mut() {
                batch.push(row);
            }
            room -= 1;
        }
        appends
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    /// Required test 4: for arbitrary lines, arbitrary append batching, and seals at
    /// arbitrary points, the rows at every width in 2..=200 equal the reference wrapper's,
    /// and so does the row count.
    #[test]
    fn every_width_matches_the_reference(scenario in scenario_strategy(10)) {
        let mut history = BlockHistory::default();
        let (model, fed) = scenario.feed(&mut history);
        prop_assert_eq!(history.line_count(), model.lines.len() as u64);
        let widths: Vec<u32> = model.lines.iter().map(Line::cells).collect();
        prop_assert_eq!(history.line_widths(0, u32::MAX), widths);
        for cols in 2u16..=200 {
            let expected = reference(&model.lines, cols);
            prop_assert_eq!(history.row_count(cols), expected.len() as u64, "cols {}", cols);
            let rows = all_rows(&mut history, cols);
            prop_assert_eq!(&rows, &expected, "cols {}", cols);
        }
        // Rows produced at one width come back identical at that width; a seal only clears
        // the soft-wrap flag of the row that was last.
        if let [cols] = scenario.widths[..] {
            prop_assert_eq!(all_rows(&mut history, cols), fed);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    /// Required test 5: any window equals the same slice of the full reflow, and earlier rows
    /// never change across appends (only the last row of a line that is still open can grow).
    #[test]
    fn windows_are_slices_and_earlier_rows_never_change(
        scenario in scenario_strategy(14),
        widths in prop::collection::vec(2u16..=200, 1..4),
        windows in prop::collection::vec((0u64..2000, 0u32..60), 1..6),
        cache in 1usize..4,
    ) {
        let limits = HistoryLimits { wrap_cache_widths: cache, ..HistoryLimits::default() };
        let mut history = BlockHistory::new(limits);
        let mut model = Model::default();
        let mut previous: Vec<(Vec<Row>, bool)> = widths.iter().map(|_| (Vec::new(), false)).collect();
        for (index, (cols, batch)) in scenario.appends().into_iter().enumerate() {
            for (row, clusters) in &batch {
                model.append(row.wrapped, clusters);
            }
            history.append(cols, batch.into_iter().map(|(row, _)| row).collect());
            // A seal closes the open line: its last row keeps its text and stops continuing.
            if scenario.seals_after(index) {
                history.seal();
                model.seal();
            }
            prop_assert_eq!(history.line_count(), model.lines.len() as u64);

            for (&cols, (before, was_open)) in widths.iter().zip(&mut previous) {
                let full = all_rows(&mut history, cols);
                prop_assert_eq!(&full, &reference(&model.lines, cols), "cols {}", cols);
                prop_assert_eq!(history.row_count(cols), full.len() as u64);

                // Earlier rows never change.
                let stable = if *was_open { before.len().saturating_sub(1) } else { before.len() };
                prop_assert_eq!(&full[..stable], &before[..stable], "cols {}", cols);
                if let (true, Some(old)) = (*was_open, before.last()) {
                    let new = &full[before.len() - 1];
                    prop_assert!(new.text.starts_with(&old.text), "an open row only grows");
                    prop_assert!(old.wrapped, "the last row of an open line continues");
                }

                for &(first, max) in &windows {
                    let first = first % (full.len() as u64 + 2);
                    let start = (first as usize).min(full.len());
                    let end = (start + max as usize).min(full.len());
                    prop_assert_eq!(history.rows(cols, first, max), &full[start..end]);
                }
                *before = full;
                *was_open = model.is_open();
            }
        }
    }

    /// The line-length limit: cuts fall where a cluster-by-cluster cut puts them, at every
    /// batching, and joining rows by their flags gives the uncut text.
    #[test]
    fn cut_lines_match_the_reference(
        scenario in scenario_strategy(6),
        max_line_bytes in 1usize..48,
        cols in 2u16..=60,
    ) {
        let limits = HistoryLimits { max_line_bytes, ..HistoryLimits::default() };
        let mut history = BlockHistory::new(limits);
        let (model, _) = scenario.feed(&mut history);
        let cut = cut_lines(&model.lines, max_line_bytes);
        prop_assert_eq!(history.line_count(), cut.len() as u64);
        let rows = all_rows(&mut history, cols);
        prop_assert_eq!(&rows, &reference(&cut, cols));
        prop_assert_eq!(history.row_count(cols), rows.len() as u64);
        prop_assert_eq!(joined(&rows), joined(&reference(&model.lines, cols)));
        let widths: Vec<u32> = cut.iter().map(Line::cells).collect();
        prop_assert_eq!(history.line_widths(0, u32::MAX), widths);
    }

    /// Spec §5.6: rows of any shape, valid or not, never panic, never lose text, and always
    /// come back well-formed.
    #[test]
    fn arbitrary_rows_never_panic_and_keep_their_text(
        rows in prop::collection::vec(
            (
                "\\PC{0,24}",
                prop::collection::vec((0u32..30, 0u32..30, 0u16..40, any::<bool>()), 0..5),
                any::<bool>(),
                any::<bool>(),
            ),
            0..20,
        ),
        max_line_bytes in 1usize..64,
        cols in 0u16..40,
    ) {
        let limits = HistoryLimits { max_line_bytes, ..HistoryLimits::default() };
        let mut history = BlockHistory::new(limits);
        let mut expected = String::new();
        for (text, runs, contiguous, wrapped) in rows {
            let mut at = 0;
            let runs = runs
                .into_iter()
                .map(|(start, len, cells, wide)| {
                    // Half of the rows get runs that at least follow each other.
                    let start = if contiguous { at } else { start };
                    at = start + len;
                    StyleRun { start, len, cells, wide, style: RED }
                })
                .collect();
            expected.push_str(&text);
            history.append(cols, vec![Row { text, runs, wrapped }]);
        }
        let shown = cols.max(MIN_WRAP_COLS);
        let rows = all_rows(&mut history, cols);
        assert_well_formed(&rows, shown);
        let text: String = rows.iter().map(|row| row.text.as_str()).collect();
        prop_assert_eq!(text, expected);
        prop_assert_eq!(history.row_count(cols), rows.len() as u64);
        let widths = history.line_widths(0, u32::MAX);
        prop_assert_eq!(widths.len() as u64, history.line_count());
        let cells: usize = rows.iter().map(Row::cells).sum();
        prop_assert_eq!(cells as u64, widths.iter().map(|w| u64::from(*w)).sum::<u64>());
    }
}
