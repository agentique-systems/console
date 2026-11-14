//! Benchmarks for block history (work package M1-12, spec §2.4 M-08, §5.6, §14.3 Spike B,
//! §20 question 4).
//!
//! Run with `pwsh scripts/cargo-slot.ps1 bench -p console-blocks`. The whole run is sized to
//! stay well inside the 300 s time box. Numbers taken on a shared machine are indicative.
//!
//! - `append/*`: rows of 80 cells appended to an empty history; throughput is text bytes.
//!   `plain` is unstyled ASCII, `styled` has eight styled runs per row, `wrapped` joins four
//!   rows into each logical line.
//! - `fetch/*`: 100 rows from the middle of a 1,000,000-line block. `cached` asks at a width
//!   whose row index exists; `uncached` asks at a width whose index was evicted, so every
//!   call builds the index for all lines first; `cached_narrow` reflows the 80-cell lines to
//!   40 columns.
//! - `row_count/after_append`: 100 lines appended to the 1,000,000-line block, then
//!   `row_count` at a cached width.
//!
//! The memory of the 1,000,000-line block is printed once, with bytes per line, for
//! comparison with the 32 MiB in-memory budget per session (spec §5.6).

use std::hint::black_box;
use std::time::Duration;

use console_blocks::history::{BlockHistory, HistoryLimits};
use console_blocks::rows::{Attrs, Color, Row, RowStore, Style, StyleRun};
use criterion::{BatchSize, Criterion, Throughput};

/// Width the benchmark rows are produced at.
const COLS: u16 = 80;
/// Lines of the large block (spec §14.3 Spike B: 1M lines).
const BIG_LINES: u64 = 1_000_000;
/// Rows per append benchmark iteration: 4 MB of text.
const APPEND_ROWS: usize = 50_000;

/// An 80-cell row of unstyled ASCII that differs per `n`.
fn plain_row(n: u64, wrapped: bool) -> Row {
    let mut text = format!("{n:>10} | the quick brown fox jumps over the lazy dog | ");
    while text.len() < usize::from(COLS) {
        text.push(char::from(b'a' + (text.len() as u64 + n).rem_euclid(26) as u8));
    }
    text.truncate(usize::from(COLS));
    let run = StyleRun { start: 0, len: 80, cells: COLS, wide: false, style: Style::default() };
    Row { text, runs: vec![run], wrapped }
}

/// The same text in eight runs of ten cells with alternating styles, as `ls --color` or a
/// compiler diagnostic produces.
fn styled_row(n: u64) -> Row {
    let mut row = plain_row(n, false);
    row.runs = (0..8u32)
        .map(|part| {
            let style = Style {
                fg: Color::Indexed(1 + ((n + u64::from(part)) % 6) as u8),
                bg: Color::Default,
                attrs: if part % 2 == 0 { Attrs::BOLD } else { Attrs::empty() },
            };
            StyleRun { start: part * 10, len: 10, cells: 10, wide: false, style }
        })
        .collect();
    row
}

fn rows_of(count: usize, make: impl Fn(u64) -> Row) -> Vec<Row> {
    (0..count as u64).map(make).collect()
}

fn append(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("append");
    group.sample_size(10).measurement_time(Duration::from_secs(3));
    group.throughput(Throughput::Bytes(APPEND_ROWS as u64 * u64::from(COLS)));
    let inputs: [(&str, Vec<Row>); 3] = [
        ("plain", rows_of(APPEND_ROWS, |n| plain_row(n, false))),
        ("styled", rows_of(APPEND_ROWS, styled_row)),
        ("wrapped", rows_of(APPEND_ROWS, |n| plain_row(n, n % 4 != 3))),
    ];
    for (name, rows) in &inputs {
        group.bench_function(*name, |bench| {
            bench.iter_batched(
                || rows.clone(),
                |rows| {
                    let mut history = BlockHistory::default();
                    history.append(COLS, rows);
                    black_box(history.line_count())
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

/// A block of `BIG_LINES` plain lines of 80 cells.
fn big_block(limits: HistoryLimits) -> BlockHistory {
    let mut history = BlockHistory::new(limits);
    let mut next = 0u64;
    while next < BIG_LINES {
        let batch = (next..(next + 4096).min(BIG_LINES)).map(|n| plain_row(n, false)).collect();
        history.append(COLS, batch);
        next += 4096;
    }
    history
}

fn report_memory(history: &BlockHistory, what: &str) {
    let memory = history.memory();
    let lines = history.line_count() as f64;
    println!(
        "memory [{what}]: {} lines, text {} B, style {} B, index {} B, total {} B = {:.2} B/line \
         ({:.2} B/line beyond the text; {:.1} MiB against a 32 MiB session budget)",
        history.line_count(),
        memory.text_bytes,
        memory.style_bytes,
        memory.index_bytes,
        memory.total(),
        memory.total() as f64 / lines,
        (memory.total() as f64 - lines * f64::from(COLS)) / lines,
        memory.total() as f64 / (1024.0 * 1024.0),
    );
}

fn fetch(criterion: &mut Criterion) {
    let mut history = big_block(HistoryLimits::default());
    report_memory(&history, "1M plain lines of 80 cells, no width cached");
    let rows_80 = history.row_count(80);
    let rows_40 = history.row_count(40);
    report_memory(&history, "the same with two widths cached");

    let mut group = criterion.benchmark_group("fetch");
    group.sample_size(20).measurement_time(Duration::from_secs(2));
    group.bench_function("cached_100_rows_mid", |bench| {
        bench.iter(|| black_box(history.rows(80, rows_80 / 2, 100)));
    });
    group.bench_function("cached_narrow_100_rows_mid", |bench| {
        bench.iter(|| black_box(history.rows(40, rows_40 / 2, 100)));
    });
    group.finish();

    let mut group = criterion.benchmark_group("row_count");
    group.sample_size(10).measurement_time(Duration::from_secs(2));
    let mut next = BIG_LINES;
    group.bench_function("after_append_100_lines", |bench| {
        bench.iter_batched(
            || {
                let rows: Vec<Row> = (next..next + 100).map(|n| plain_row(n, false)).collect();
                next += 100;
                rows
            },
            |rows| {
                history.append(COLS, rows);
                black_box(history.row_count(80))
            },
            BatchSize::SmallInput,
        );
    });
    group.finish();
    drop(history);

    // One cached width: asking at two widths in turn evicts the other every time, so each
    // call builds the row index over all lines before it fetches.
    let limits = HistoryLimits { wrap_cache_widths: 1, ..HistoryLimits::default() };
    let mut history = big_block(limits);
    let mut group = criterion.benchmark_group("fetch");
    group.sample_size(10).measurement_time(Duration::from_secs(4));
    let mut turn = 0u16;
    group.bench_function("uncached_100_rows_mid", |bench| {
        bench.iter(|| {
            turn ^= 1;
            black_box(history.rows(100 + turn, BIG_LINES / 2, 100))
        });
    });
    group.finish();
}

fn config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(300))
        .measurement_time(Duration::from_secs(1))
        .sample_size(20)
}

fn main() {
    let mut criterion = config().configure_from_args();
    append(&mut criterion);
    fetch(&mut criterion);
    criterion.final_summary();
}
