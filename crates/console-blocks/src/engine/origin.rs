//! Tests of [`SessionEngine::screen_first_row`] against the VT screen (contract C-1.6,
//! ADR-022's region origin, spec §5.7, §7.4).

use console_domain::{BlockId, DocumentId, TerminalSessionId, Timestamp};
use console_terminal::{AlacrittyScreen, VtScreen};
use proptest::prelude::*;

use super::{EngineConfig, RejectAll, SessionEngine};
use crate::BlockHistory;

type Engine = SessionEngine<AlacrittyScreen, BlockHistory>;

const NOW: Timestamp = Timestamp(1_000);

fn engine(cols: u16, rows: u16) -> Engine {
    let config = EngineConfig { cols, rows, ..EngineConfig::default() };
    SessionEngine::new(
        TerminalSessionId::new(),
        DocumentId::new(),
        config,
        Box::new(RejectAll),
        BlockId::new,
    )
    .expect("a screen")
}

fn feed(engine: &mut Engine, bytes: impl AsRef<[u8]>) {
    let (mut events, mut replies) = (Vec::new(), Vec::new());
    let mut rest = bytes.as_ref();
    while !rest.is_empty() {
        let used = engine.feed(rest, NOW, &mut events, &mut replies);
        assert!(used > 0, "feed makes progress");
        rest = &rest[used..];
    }
}

fn resize(engine: &mut Engine, cols: u16, rows: u16) {
    engine.resize(cols, rows, NOW, &mut Vec::new());
}

/// An open-channel marker (OSC 133).
fn o(body: &str) -> String {
    format!("\x1b]133;{body}\x07")
}

/// The start of a command's output: a prompt, the command line, and its output region.
fn command() -> String {
    [o("A"), "$ ".to_owned(), o("B"), "run\r\n".to_owned(), o("C")].concat()
}

fn lines(range: std::ops::Range<usize>) -> String {
    range.map(|n| format!("line {n}\r\n")).collect()
}

/// What the engine says about the live screen, checked against the VT screen: the first row
/// is there exactly when the cursor is, it is not past the cursor's row, the cursor's row is
/// the first row plus the screen cursor's row, and from the first row on the block's rows are
/// the screen's rows from the top, down to the last one the block shows (the rest of the
/// screen is blank). Returns the block, the first row, and the cursor's row.
fn agrees(engine: &mut Engine) -> Option<(BlockId, u64, u64)> {
    let first = engine.screen_first_row();
    let cursor = engine.cursor();
    assert_eq!(first.is_some(), cursor.is_some(), "{first:?} {cursor:?}");
    let ((block, row, state), first) = (cursor?, first?);
    assert!(first <= row, "first row {first} past the cursor's row {row}");
    assert_eq!(row - first, u64::from(state.row), "the cursor's row is the screen's row");
    let (cols, screen_rows) = engine.size();
    let count = engine.row_count(block, cols).expect("the block exists");
    assert!(count > row, "the cursor's row {row} is a row of the block ({count})");
    assert!(count - first <= u64::from(screen_rows), "{count} rows from {first}");
    let live = engine.rows(block, cols, first, u32::MAX).expect("the block exists");
    assert_eq!(live.len() as u64, count - first);
    let screen = engine.inner.screen();
    for (at, live_row) in live.iter().enumerate() {
        let at = u16::try_from(at).expect("below the screen height");
        assert_eq!(*live_row, screen.row(at), "block row {first} + {at}");
    }
    for at in u16::try_from(live.len()).expect("below the screen height")..screen_rows {
        assert!(screen.row(at).runs.is_empty(), "screen row {at} below the block is blank");
    }
    Some((block, first, row))
}

fn texts(engine: &mut Engine, block: BlockId) -> Vec<String> {
    let cols = engine.size().0;
    let rows = engine.rows(block, cols, 0, u32::MAX).expect("the block exists");
    rows.into_iter().map(|row| row.text).collect()
}

#[test]
fn a_fresh_screen_begins_at_the_blocks_first_row() {
    let mut engine = engine(40, 24);
    assert_eq!(engine.screen_first_row(), None, "no block owns the screen");
    feed(&mut engine, "a\r\nb\r\nc");
    let (_, first, row) = agrees(&mut engine).expect("a cursor");
    assert_eq!((first, row), (0, 2));
}

#[test]
fn a_full_screen_begins_after_the_rows_that_scrolled_off() {
    let mut engine = engine(40, 10);
    feed(&mut engine, lines(0..30));
    let (block, first, row) = agrees(&mut engine).expect("a cursor");
    // 30 lines and the cursor's empty row: 31 rows, of which the screen shows the last 10.
    assert_eq!((first, row), (21, 30));
    let texts = texts(&mut engine, block);
    assert_eq!(texts[20], "line 20");
    assert_eq!(texts[21], "line 21", "the screen's top row");
}

#[test]
fn blank_rows_at_the_bottom_do_not_move_the_first_row() {
    // An erase below the cursor, and a menu that closed: the screen keeps its origin.
    let mut engine = engine(40, 10);
    feed(&mut engine, lines(0..30));
    feed(&mut engine, "\x1b[4;1H\x1b[J");
    let (block, first, row) = agrees(&mut engine).expect("a cursor");
    assert_eq!((first, row), (21, 24));
    assert_eq!(engine.row_count(block, 40), Some(25), "the block ends at the cursor's row");
    // A completion menu below the prompt line opens and closes again.
    feed(&mut engine, "prompt\r\n  menu 1\r\n  menu 2\x1b[2A\r\x1b[6C\x1b[J");
    let (_, first, row) = agrees(&mut engine).expect("a cursor");
    assert_eq!((first, row), (21, 24));
}

#[test]
fn a_clear_keeps_the_history_and_the_screen_begins_after_it() {
    // A command block that is shorter than the screen after a clear but has history: an
    // estimate from the row count and the screen height says 0; the history says 7.
    let mut engine = engine(40, 24);
    feed(&mut engine, command());
    feed(&mut engine, lines(0..30));
    let (block, first, _) = agrees(&mut engine).expect("a cursor");
    assert_eq!(first, 7);
    feed(&mut engine, "\x1b[H\x1b[2J");
    let (after, first, row) = agrees(&mut engine).expect("a cursor");
    assert_eq!((after, first, row), (block, 7, 7), "ED 2 keeps the block and its history");
    assert_eq!(engine.row_count(block, 40), Some(8), "shorter than the screen");
    feed(&mut engine, "menu\r\n> item");
    let (_, first, row) = agrees(&mut engine).expect("a cursor");
    assert_eq!((first, row), (7, 8));
    assert_eq!(texts(&mut engine, block)[7..], ["menu", "> item"]);
    // ED 3 empties the history and leaves the screen: it begins at the block's first row.
    feed(&mut engine, "\x1b[3J");
    let (_, first, row) = agrees(&mut engine).expect("a cursor");
    assert_eq!((first, row), (0, 1));
    assert_eq!(texts(&mut engine, block), ["menu", "> item"]);
}

#[test]
fn a_resize_keeps_the_screen_after_the_history_at_the_new_width() {
    let mut engine = engine(40, 10);
    feed(&mut engine, command());
    feed(&mut engine, lines(0..30));
    feed(&mut engine, "a long line that wraps at twenty columns");
    agrees(&mut engine).expect("a cursor");
    // Narrower: the history is laid out again, and long lines wrap on the screen.
    resize(&mut engine, 20, 10);
    let (block, first, _) = agrees(&mut engine).expect("a cursor");
    let history = texts(&mut engine, block)[..usize::try_from(first).expect("small")].to_vec();
    assert!(history.iter().any(|text| text == "line 0"), "{history:?}");
    // Shorter: rows leave the top of the screen for the history.
    resize(&mut engine, 20, 4);
    let (_, shorter, _) = agrees(&mut engine).expect("a cursor");
    assert!(shorter > first, "{shorter} after {first}");
    // Taller and wider again.
    resize(&mut engine, 50, 30);
    agrees(&mut engine).expect("a cursor");
    feed(&mut engine, "\r\nmore\r\n");
    agrees(&mut engine).expect("a cursor");
}

#[test]
fn there_is_no_first_row_while_the_alt_screen_is_shown() {
    let mut engine = engine(40, 10);
    feed(&mut engine, command());
    feed(&mut engine, lines(0..15));
    let before = agrees(&mut engine).expect("a cursor");
    feed(&mut engine, "\x1b[?1049hfull screen");
    assert_eq!((engine.screen_first_row(), engine.cursor()), (None, None));
    feed(&mut engine, "\x1b[?1049l");
    assert_eq!(agrees(&mut engine), Some(before), "the screen is back where it was");
}

/// One step of a session for the property test.
#[derive(Debug, Clone)]
enum Step {
    Text(String),
    Newline,
    Goto(u16, u16),
    Erase(u8),
    EraseLine,
    Scroll(bool, u8),
    Region(u16, u16),
    Marker(&'static str),
    Alt(bool),
    Reset,
    Resize(u16, u16),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => "[a-z ]{0,50}".prop_map(Step::Text),
        4 => Just(Step::Newline),
        2 => (1u16..14, 1u16..45).prop_map(|(row, col)| Step::Goto(row, col)),
        2 => (0u8..4).prop_map(Step::Erase),
        1 => Just(Step::EraseLine),
        1 => (any::<bool>(), 1u8..4).prop_map(|(up, n)| Step::Scroll(up, n)),
        1 => (1u16..6, 2u16..12).prop_map(|(top, bottom)| Step::Region(top, bottom)),
        2 => prop::sample::select(vec!["A", "B", "C", "D;0"]).prop_map(Step::Marker),
        1 => any::<bool>().prop_map(Step::Alt),
        1 => Just(Step::Reset),
        1 => (5u16..40, 2u16..12).prop_map(|(cols, rows)| Step::Resize(cols, rows)),
    ]
}

fn apply(engine: &mut Engine, step: &Step) {
    match step {
        Step::Text(text) => feed(engine, text),
        Step::Newline => feed(engine, "\r\n"),
        Step::Goto(row, col) => feed(engine, format!("\x1b[{row};{col}H")),
        Step::Erase(n) => feed(engine, format!("\x1b[{n}J")),
        Step::EraseLine => feed(engine, "\x1b[K"),
        Step::Scroll(up, n) => feed(engine, format!("\x1b[{n}{}", if *up { 'S' } else { 'T' })),
        Step::Region(top, bottom) => feed(engine, format!("\x1b[{top};{bottom}r")),
        Step::Marker(body) => feed(engine, o(body)),
        Step::Alt(on) => feed(engine, if *on { "\x1b[?1049h" } else { "\x1b[?1049l" }),
        Step::Reset => feed(engine, "\x1bc"),
        Step::Resize(cols, rows) => resize(engine, *cols, *rows),
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

    /// Whatever the program does (output, cursor moves, erases, scroll regions, markers, the
    /// alt screen, resets, resizes), the first row and the cursor agree with the VT screen.
    #[test]
    fn the_first_row_agrees_with_the_screen(steps in prop::collection::vec(step(), 1..40)) {
        let mut engine = engine(20, 6);
        for step in &steps {
            apply(&mut engine, step);
            agrees(&mut engine);
        }
    }
}
