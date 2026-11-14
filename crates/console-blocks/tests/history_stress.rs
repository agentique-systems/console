//! Pathological inputs for `console_blocks::history` (work package M1-12, required test 7;
//! spec §5.6: "Binary or pathological output MUST NOT cause unbounded allocation", §2.4
//! M-08, §14.3 Spike B).
//!
//! Every test states a memory bound and checks work with the operation counters of
//! [`HistoryOps`], never with a clock.

use console_blocks::history::{BlockHistory, HistoryLimits, HistoryOps, INDEX_STRIDE};
use console_blocks::rows::{Color, Row, RowStore, Style, StyleRun};

const MIB: usize = 1024 * 1024;

fn ascii_row(text: String, wrapped: bool) -> Row {
    let len = text.len() as u32;
    let runs = if len == 0 {
        Vec::new()
    } else {
        vec![StyleRun { start: 0, len, cells: len as u16, wide: false, style: Style::default() }]
    };
    Row { text, runs, wrapped }
}

/// The byte at offset `at` of the endless test text.
fn pattern(at: u64) -> u8 {
    b'a' + (at % 26) as u8
}

fn pattern_text(from: u64, len: usize) -> String {
    (from..from + len as u64).map(|at| char::from(pattern(at))).collect()
}

fn delta(after: HistoryOps, before: HistoryOps) -> HistoryOps {
    HistoryOps {
        rows_appended: after.rows_appended - before.rows_appended,
        rows_repaired: after.rows_repaired - before.rows_repaired,
        pieces_appended: after.pieces_appended - before.pieces_appended,
        forced_breaks: after.forced_breaks - before.forced_breaks,
        index_builds: after.index_builds - before.index_builds,
        lines_indexed: after.lines_indexed - before.lines_indexed,
        lines_scanned: after.lines_scanned - before.lines_scanned,
        run_steps: after.run_steps - before.run_steps,
        bytes_scanned: after.bytes_scanned - before.bytes_scanned,
        rows_emitted: after.rows_emitted - before.rows_emitted,
    }
}

/// A 64 MiB line without a line break, fed as soft-wrapped rows of 1000 cells.
///
/// Bound: the text, plus at most 2 MiB for the one chunk that is still growing, plus 64 KiB.
/// Work: one stored piece per row plus one per cut; indexing measures 65 lines; a fetch from
/// the middle touches a constant number of lines and runs.
#[test]
fn a_64_mib_line_fed_in_pieces_is_cut_and_stays_bounded() {
    const ROW: usize = 1000;
    const ROWS: usize = 67_109; // 67,109,000 bytes: just over 64 MiB.
    let total = ROW * ROWS;
    assert!(total >= 64 * MIB);

    let mut history = BlockHistory::default();
    let mut at = 0u64;
    let mut fed = 0;
    while fed < ROWS {
        let count = (ROWS - fed).min(64);
        let batch = (0..count)
            .map(|_| {
                let row = ascii_row(pattern_text(at, ROW), true);
                at += ROW as u64;
                row
            })
            .collect();
        history.append(1000, batch);
        fed += count;
    }

    // 64 full lines of 1 MiB and an open rest of 136 bytes.
    let lines = total.div_ceil(MIB);
    assert_eq!(lines, 65);
    assert_eq!(history.line_count(), lines as u64);
    let ops = history.ops();
    assert_eq!(ops.forced_breaks, 64);
    assert_eq!(ops.rows_appended, ROWS as u64);
    assert!(ops.pieces_appended <= ROWS as u64 + ops.forced_breaks, "{ops:?}");
    assert_eq!(ops.rows_repaired, 0);
    let widths = history.line_widths(0, 100);
    assert_eq!(widths.len(), 65);
    assert!(widths[..64].iter().all(|width| *width as usize == MIB));
    assert_eq!(widths[64] as usize, total - 64 * MIB);

    let memory = history.memory();
    assert!(memory.text_bytes >= total);
    assert!(
        memory.total() <= total + 2 * MIB + 64 * 1024,
        "memory {memory:?} for {total} bytes of text"
    );
    // Only the open line keeps its one run until it is closed.
    assert!(memory.style_bytes <= 64, "unstyled ASCII stores no runs, however long the line");

    // Row count at 80 columns: every full line is 13,108 rows, the rest is 2.
    let before = history.ops();
    let rows_per_line = (MIB as u64).div_ceil(80);
    let expected = 64 * rows_per_line + ((total - 64 * MIB) as u64).div_ceil(80);
    assert_eq!(history.row_count(80), expected);
    let cost = delta(history.ops(), before);
    assert_eq!(cost.lines_indexed, 64, "the 64 closed lines are measured once");
    assert!(cost.run_steps <= 2, "{cost:?}");
    assert_eq!(cost.bytes_scanned, 0);

    // 100 rows from the middle of line 32: the right bytes, found without walking the line.
    let before = history.ops();
    let first = 32 * rows_per_line + rows_per_line / 2;
    let rows = history.rows(80, first, 100);
    let cost = delta(history.ops(), before);
    assert_eq!(rows.len(), 100);
    let offset = 32 * MIB as u64 + (rows_per_line / 2) * 80;
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.text, pattern_text(offset + index as u64 * 80, 80), "row {index}");
        assert!(row.wrapped);
        assert_eq!(row.cells(), 80);
    }
    assert_eq!(cost.lines_indexed, 0);
    assert!(cost.lines_scanned <= u64::from(INDEX_STRIDE) + 1, "{cost:?}");
    assert!(cost.run_steps <= 2, "the seek inside an ASCII line is arithmetic: {cost:?}");
    assert_eq!(cost.bytes_scanned, 0);
    assert_eq!(cost.rows_emitted, 100);

    // The cut between two lines is a soft break: the last row of a cut line is short and
    // still marked as continuing.
    let last_of_line = history.rows(80, rows_per_line - 1, 2);
    assert_eq!(last_of_line[0].text.len(), MIB % 80);
    assert!(last_of_line[0].wrapped);
    assert_eq!(last_of_line[1].text, pattern_text(MIB as u64, 80));

    // Closing the line and compacting leaves the text and four bytes per line of index.
    history.append(1000, vec![ascii_row(String::new(), false)]);
    assert_eq!(history.line_count(), 65);
    history.compact();
    let memory = history.memory();
    assert!(memory.total() <= total + 64 * 1024, "{memory:?}");
}

/// Paging through a 1 MiB line of two-byte characters: finding a row inside a non-ASCII run
/// scans text, and each width remembers where its last fetch stopped, so the scans add up to
/// the length of the line, not to its square.
#[test]
fn paging_through_a_long_non_ascii_line_scans_it_once() {
    const CHARS: usize = 500_000;
    let mut history = BlockHistory::default();
    let mut fed = 0;
    while fed < CHARS {
        let batch = (0..50)
            .map(|_| {
                let text = "é".repeat(1000);
                let run = StyleRun {
                    start: 0,
                    len: 2000,
                    cells: 1000,
                    wide: false,
                    style: Style::default(),
                };
                Row { text, runs: vec![run], wrapped: true }
            })
            .collect();
        history.append(1000, batch);
        fed += 50_000;
    }
    history.append(1000, vec![Row::default()]);
    assert_eq!(history.line_count(), 1);
    assert_eq!(history.line_widths(0, 1), [CHARS as u32]);
    let bytes = 2 * CHARS;
    assert!(history.bytes() <= 2 * bytes + 64 * 1024, "{:?}", history.memory());

    let total = history.row_count(80);
    assert_eq!(total, (CHARS as u64).div_ceil(80));
    let before = history.ops();
    let mut first = 0;
    let mut seen = 0;
    while first < total {
        let rows = history.rows(80, first, 100);
        assert!(!rows.is_empty(), "row {first} of {total} exists");
        assert!(rows.iter().all(|row| row.text.chars().all(|c| c == 'é')));
        seen += rows.iter().map(Row::cells).sum::<usize>();
        first += rows.len() as u64;
    }
    assert_eq!(seen, CHARS);
    let cost = delta(history.ops(), before);
    assert_eq!(cost.rows_emitted, total);
    // Each row scans its own 160 bytes once; nothing is scanned again to find a window.
    assert!(cost.bytes_scanned <= bytes as u64, "{cost:?}");
    assert!(cost.run_steps <= total, "{cost:?}");

    // A fetch from the middle without a remembered position costs one scan of half the line.
    let mut fresh = BlockHistory::default();
    fresh.append(1000, history.rows(1000, 0, u32::MAX));
    let before = fresh.ops();
    assert_eq!(fresh.rows(80, total / 2, 10).len(), 10);
    let cost = delta(fresh.ops(), before);
    assert!(cost.bytes_scanned <= bytes as u64 / 2 + 2000, "{cost:?}");
}

/// A million empty lines. Bound: 4.5 bytes per line without a row index, 5.5 with one.
#[test]
fn a_million_empty_lines_cost_four_bytes_each() {
    const LINES: u64 = 1_000_000;
    let mut history = BlockHistory::default();
    for _ in 0..100 {
        history.append(80, vec![Row::default(); 10_000]);
    }
    assert_eq!(history.line_count(), LINES);
    let memory = history.memory();
    assert_eq!(memory.text_bytes, 0);
    assert_eq!(memory.style_bytes, 0);
    assert!(memory.total() as u64 <= LINES * 9 / 2, "{memory:?}");
    assert_eq!(history.ops().pieces_appended, 0);

    let before = history.ops();
    assert_eq!(history.row_count(80), LINES);
    assert_eq!(history.row_count(80), LINES);
    let cost = delta(history.ops(), before);
    assert_eq!(cost.lines_indexed, LINES, "each line is measured once");
    assert_eq!(cost.run_steps, 0);
    assert!(history.bytes() as u64 <= LINES * 11 / 2, "{:?}", history.memory());

    let before = history.ops();
    let rows = history.rows(80, LINES / 2, 10);
    assert_eq!(rows, vec![Row::default(); 10]);
    assert_eq!(history.rows(80, LINES - 3, 10).len(), 3);
    let cost = delta(history.ops(), before);
    assert!(cost.lines_scanned <= 2 * u64::from(INDEX_STRIDE), "{cost:?}");
    assert_eq!(cost.lines_indexed, 0);
    assert_eq!(history.line_widths(LINES - 2, 10), [0, 0]);
}

/// A million one-cell lines. Bound: 5.5 bytes per line (one of text, four of index, slack of
/// the growing chunk) without a row index, 6.5 with one.
#[test]
fn a_million_one_cell_lines_cost_five_bytes_each() {
    const LINES: u64 = 1_000_000;
    let mut history = BlockHistory::default();
    let mut next = 0u64;
    while next < LINES {
        let batch =
            (next..next + 10_000).map(|n| ascii_row(char::from(pattern(n)).to_string(), false));
        history.append(80, batch.collect());
        next += 10_000;
    }
    assert_eq!(history.line_count(), LINES);
    let memory = history.memory();
    assert!(memory.style_bytes <= 64, "{memory:?}");
    assert!(memory.total() as u64 <= LINES * 11 / 2, "{memory:?}");
    assert_eq!(history.ops().pieces_appended, LINES);

    // Two widths: each measures every line once, in O(1) per line.
    let before = history.ops();
    assert_eq!(history.row_count(80), LINES);
    assert_eq!(history.row_count(2), LINES);
    let cost = delta(history.ops(), before);
    assert_eq!(cost.lines_indexed, 2 * LINES);
    assert_eq!(cost.run_steps, 0);
    assert!(history.bytes() as u64 <= LINES * 15 / 2, "{:?}", history.memory());

    let before = history.ops();
    for first in [0, 1, LINES / 3, LINES / 2, LINES - 100] {
        let rows = history.rows(2, first, 100);
        assert_eq!(rows.len(), 100);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.text.as_bytes(), [pattern(first + index as u64)]);
            assert!(!row.wrapped);
        }
    }
    let cost = delta(history.ops(), before);
    assert_eq!(cost.rows_emitted, 500);
    assert!(cost.lines_scanned <= 5 * u64::from(INDEX_STRIDE), "{cost:?}");
    assert_eq!(cost.lines_indexed, 0);
}

/// One long open line in which every cell has its own style and every other cluster is
/// double-width, with the row count asked after every append.
///
/// Bound: 100 bytes per cluster (12 for the run, the interned style and its map entry with
/// their growth slack, the text). Work: the open line is measured incrementally, so all row
/// counts together visit each run a constant number of times.
#[test]
fn a_line_of_single_cell_styles_is_bounded_and_measured_incrementally() {
    const APPENDS: usize = 400;
    const PER_ROW: usize = 250; // clusters per appended row: 125 narrow, 125 wide
    let limits = HistoryLimits { max_line_bytes: 8 * MIB, ..HistoryLimits::default() };
    let mut history = BlockHistory::new(limits);
    let mut styles = 0u32;
    let mut input_bytes = 0usize;
    let mut last = 0;
    for _ in 0..APPENDS {
        let mut text = String::new();
        let mut runs = Vec::new();
        for index in 0..PER_ROW {
            let wide = index % 2 == 1;
            let piece = if wide { "漢" } else { "x" };
            styles += 1;
            let [r, g, b, _] = styles.to_le_bytes();
            runs.push(StyleRun {
                start: text.len() as u32,
                len: piece.len() as u32,
                cells: if wide { 2 } else { 1 },
                wide,
                style: Style { fg: Color::Rgb(r, g, b), ..Style::default() },
            });
            text.push_str(piece);
        }
        input_bytes += text.len() + runs.len() * std::mem::size_of::<StyleRun>();
        history.append(375, vec![Row { text, runs, wrapped: true }]);
        let count = history.row_count(80);
        assert!(count >= last, "the open line only grows");
        last = count;
    }
    let clusters = (APPENDS * PER_ROW) as u64;
    assert_eq!(history.line_count(), 1);
    assert_eq!(history.line_widths(0, 1), [(clusters / 2 * 3) as u32]);

    let memory = history.memory();
    assert!(memory.total() as u64 <= clusters * 100, "{memory:?} for {clusters} clusters");
    assert!(memory.total() <= 4 * input_bytes, "{memory:?} for {input_bytes} input bytes");

    let ops = history.ops();
    assert_eq!(ops.pieces_appended, clusters);
    assert_eq!(ops.lines_indexed, 0, "an open line is not in the index");
    assert!(ops.run_steps <= clusters + 2 * APPENDS as u64, "row counts are incremental: {ops:?}");

    // 80 columns hold 26 pairs of a narrow and a wide cluster (78 cells) and then a narrow
    // one (79); the wide one after it starts the next row.
    let rows = history.rows(80, 0, 3);
    assert_eq!(rows[0].cells(), 79);
    assert_eq!(rows[0].runs.len(), 53);
    assert!(rows[1].runs[0].wide);
    assert!(rows.iter().all(|row| row.wrapped));

    // Following the end of the growing line: each fetch resumes from the previous one.
    let before = history.ops();
    let total = history.row_count(80);
    let mut first = total - 500;
    while first < total {
        let rows = history.rows(80, first, 50);
        assert!(!rows.is_empty(), "row {first} of {total} exists");
        first += rows.len() as u64;
    }
    let cost = delta(history.ops(), before);
    assert_eq!(cost.rows_emitted, 500);
    // One seek from the start of the line, then resumed: far less than ten seeks.
    assert!(cost.run_steps <= clusters + 2 * 500 * 80, "{cost:?}");

    // Closing the line indexes it once, at the cost of its runs.
    history.append(375, vec![Row::default()]);
    let before = history.ops();
    assert_eq!(history.row_count(80), total);
    let cost = delta(history.ops(), before);
    assert_eq!(cost.lines_indexed, 1);
    assert!(cost.run_steps <= clusters + 1, "{cost:?}");
}

/// A seal after every row, as a program that clears the screen in a loop causes, with every
/// third row soft-wrapped so that the seal has a line to close.
///
/// Bound: the text, 4 bytes per line, and 5 % of the text for chunk headers (a seal retires
/// a chunk from 4 KiB on instead of shrinking and growing it again and again).
#[test]
fn sealing_after_every_row_stays_tight_and_correct() {
    const ROWS: u64 = 20_000;
    let len = |n: u64| 20 + (n % 100) as usize;
    let mut history = BlockHistory::default();
    let mut text = 0usize;
    for n in 0..ROWS {
        text += len(n);
        history.append(120, vec![ascii_row(pattern_text(n, len(n)), n % 3 == 0)]);
        history.seal();
    }
    assert_eq!(history.line_count(), ROWS, "every seal ends a line");
    let memory = history.memory();
    assert!(memory.text_bytes >= text);
    assert!(
        memory.total() <= text + 4 * ROWS as usize + text / 20,
        "{memory:?} for {text} bytes of text in {ROWS} lines"
    );

    assert_eq!(history.row_count(120), ROWS);
    let rows = history.rows(120, 0, u32::MAX);
    assert_eq!(rows.len() as u64, ROWS);
    for (n, row) in rows.iter().enumerate() {
        assert_eq!(row.text, pattern_text(n as u64, len(n as u64)), "row {n}");
        assert!(!row.wrapped, "a sealed line ends; row {n}");
    }
    let before = history.ops();
    assert_eq!(history.rows(120, ROWS / 2, 100).len(), 100);
    let cost = delta(history.ops(), before);
    assert!(cost.lines_scanned <= u64::from(INDEX_STRIDE), "{cost:?}");
}

/// Many widths asked in turn: the cache is bounded, so memory does not grow with the number
/// of widths ever asked for.
#[test]
fn asking_for_every_width_keeps_the_index_memory_bounded() {
    let mut history = BlockHistory::default();
    let rows = (0..50_000u64).map(|n| ascii_row(pattern_text(n, (n % 200) as usize), false));
    history.append(200, rows.collect());
    history.row_count(80);
    for cols in 2u16..=5 {
        history.row_count(cols);
    }
    let bound = history.memory().index_bytes;
    for cols in 0..=1000u16 {
        history.row_count(cols);
        assert!(history.memory().index_bytes <= bound, "cols {cols}");
    }
    // 0, 1, and 2 are one width, and 2..=5 were cached: 6..=1000 are new.
    assert_eq!(history.ops().index_builds, 1 + 4 + 995);
}
