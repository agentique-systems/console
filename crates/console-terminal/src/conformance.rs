//! Conformance suite of the emulator adapter (spec §15.1 "Emulator conformance", §19.2 Spike V).
//!
//! Every case drives an [`Emulator`] over one library through the adapter API only, so both
//! libraries are measured on exactly the same suite. A case returns `Err` with a reason when
//! the result deviates from the expected terminal behaviour. A library lists the cases it is
//! known to fail together with the reason; its tests assert that exactly those fail, so a
//! regression and an unexpected fix are both noticed. The `summary` test prints the pass/fail
//! table per library (`--no-capture`), which `docs/progress/spikes/V.md` records.

use proptest::prelude::*;

use crate::emulator::{Emulator, MAX_LINE_BYTES, OutputEvent, OutputLine};
use crate::parse::ParserDialect;
use crate::screen::{
    Attrs, Color, CursorShape, FEED_PIECE, MAX_COLS, MAX_PENDING_ROWS, MAX_ROWS, MIN_COLS,
    MIN_ROWS, Modes, MouseEncoding, MouseTracking, Row, ScreenOptions, Style, StyleRun, VtScreen,
};

pub(crate) type CaseResult = Result<(), String>;

macro_rules! ensure {
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            return Err(format!($($arg)+));
        }
    };
}

macro_rules! ensure_eq {
    ($left:expr, $right:expr, $($arg:tt)+) => {{
        let left = &$left;
        let right = &$right;
        if left != right {
            return Err(format!("{}: got {:?}, expected {:?}", format!($($arg)+), left, right));
        }
    }};
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn screen<S: VtScreen>(cols: u16, rows: u16) -> Result<Emulator<S>, String> {
    Emulator::new(cols, rows, ScreenOptions::default()).map_err(|error| error.to_string())
}

fn fed<S: VtScreen>(cols: u16, rows: u16, input: &str) -> Result<Emulator<S>, String> {
    let mut s = screen::<S>(cols, rows)?;
    s.feed_all(input.as_bytes());
    Ok(s)
}

fn rows_of<S: VtScreen>(s: &Emulator<S>) -> Vec<Row> {
    (0..s.size().1).map(|row| s.row(row)).collect()
}

fn texts<S: VtScreen>(s: &Emulator<S>) -> Vec<String> {
    rows_of(s).into_iter().map(|row| row.text).collect()
}

fn pos<S: VtScreen>(s: &Emulator<S>) -> (u16, u16) {
    let cursor = s.cursor();
    (cursor.row, cursor.col)
}

fn replies<S: VtScreen>(s: &mut Emulator<S>) -> String {
    String::from_utf8_lossy(&s.take_replies()).into_owned()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// The output events as text: a line's text (with `+` appended when it continues), and
/// `<cleared>` for a clear marker.
fn shape_of(events: &[OutputEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            OutputEvent::Line(line) if line.continues => format!("{}+", line.text),
            OutputEvent::Line(line) => line.text.clone(),
            OutputEvent::Cleared => "<cleared>".to_owned(),
        })
        .collect()
}

/// Takes the output and returns its shape (see [`shape_of`]).
fn output<S: VtScreen>(s: &mut Emulator<S>) -> Vec<String> {
    shape_of(&s.take_output())
}

fn lines_of(events: Vec<OutputEvent>) -> Vec<OutputLine> {
    events
        .into_iter()
        .filter_map(|event| match event {
            OutputEvent::Line(line) => Some(line),
            OutputEvent::Cleared => None,
        })
        .collect()
}

/// `(text, soft-wrapped)` of rows, without trailing empty rows.
fn shape(rows: &[Row]) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> =
        rows.iter().map(|row| (row.text.clone(), row.wrapped)).collect();
    while out.last().is_some_and(|(text, wrapped)| text.is_empty() && !wrapped) {
        out.pop();
    }
    out
}

/// Logical lines of rows: soft-wrapped rows are joined with the row that follows them.
fn logical(rows: &[Row]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut open = false;
    for row in rows {
        current.push_str(&row.text);
        open = row.wrapped;
        if !row.wrapped {
            lines.push(std::mem::take(&mut current));
        }
    }
    if open {
        lines.push(current);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// Every logical line of the run so far: `taken` (the output taken earlier, extended with the
/// output waiting now), then the line still arriving, joined with the rows on the screen.
fn document<S: VtScreen>(s: &mut Emulator<S>, taken: &mut Vec<String>) -> Vec<String> {
    taken.extend(lines_of(s.take_output()).into_iter().map(|line| line.text));
    let mut rows: Vec<Row> = s
        .open_line()
        .map(|line| Row { text: line.text.clone(), runs: Vec::new(), wrapped: true })
        .into_iter()
        .collect();
    rows.extend(rows_of(s));
    let mut all = taken.clone();
    all.extend(logical(&rows));
    all
}

fn styled(row: &Row) -> Vec<(String, Style)> {
    row.styled().map(|(text, style)| (text.to_owned(), style)).collect()
}

fn styled_line(line: &OutputLine) -> Vec<(String, Style)> {
    line.styled().map(|(text, style)| (text.to_owned(), style)).collect()
}

fn fg(color: Color) -> Style {
    Style { fg: color, ..Style::default() }
}

fn attrs(attrs: Attrs) -> Style {
    Style { attrs, ..Style::default() }
}

/// Checks the structural rules of a row that every library must keep.
fn check_row(row: &Row, cols: u16) -> CaseResult {
    check_runs(&row.text, &row.runs, &format!("{row:?}"))?;
    ensure!(row.cells() <= usize::from(cols), "row wider than the screen: {row:?}");
    Ok(())
}

/// Runs start where the previous one ended, cover the text, and are either single-char
/// clusters or one cluster.
fn check_runs(text: &str, runs: &[crate::StyleRun], what: &str) -> CaseResult {
    let mut offset = 0;
    for run in runs {
        ensure_eq!(run.start, offset, "run start in {what}");
        ensure!(run.len > 0 && run.cells > 0, "empty run in {what}");
        offset += run.len;
        let part = text
            .get(run.start as usize..(run.start + run.len) as usize)
            .ok_or_else(|| format!("run outside the text in {what}"))?;
        let clusters = usize::from(run.cells) / if run.wide { 2 } else { 1 };
        ensure!(
            clusters == part.chars().count() || clusters == 1,
            "run is neither single-char clusters nor one cluster in {what}"
        );
    }
    ensure_eq!(offset as usize, text.len(), "runs cover the text of {what}");
    Ok(())
}

fn numbered_rows<S: VtScreen>(cols: u16, rows: u16) -> Result<Emulator<S>, String> {
    let mut s = screen::<S>(cols, rows)?;
    for row in 0..rows {
        s.feed_all(format!("\x1b[{};1HL{row}", row + 1).as_bytes());
    }
    Ok(s)
}

// ---------------------------------------------------------------------------------------------
// Screen cases (spec §5.2, §15.2)
// ---------------------------------------------------------------------------------------------

/// A new emulator: requested size, cursor at (0, 0), blank, default modes, no output.
pub(crate) fn fresh_screen<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(80, 24)?;
    ensure_eq!(s.size(), (80, 24), "size");
    ensure_eq!(pos(&s), (0, 0), "cursor");
    ensure!(s.cursor().visible, "cursor is visible");
    ensure!(!s.cursor().pending_wrap, "no pending wrap");
    ensure!(rows_of(&s).iter().all(|row| *row == Row::default()), "all rows are blank");
    ensure_eq!(s.modes(), Modes::default(), "modes");
    ensure_eq!(replies(&mut s), "", "replies");
    ensure!(s.take_output().is_empty(), "no output");
    ensure_eq!(s.row(24), Row::default(), "row below the screen");

    let tiny = screen::<S>(0, 0)?;
    ensure_eq!(tiny.size(), (MIN_COLS, MIN_ROWS), "size is raised to the minimum");
    Ok(())
}

/// Absolute and relative cursor addressing stays inside the screen.
pub(crate) fn cursor_addressing<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(20, 10)?;
    let mut step = |input: &str, expected: (u16, u16)| -> CaseResult {
        s.feed_all(input.as_bytes());
        ensure_eq!(pos(&s), expected, "after {input:?}");
        Ok(())
    };
    step("\x1b[5;10H", (4, 9))?;
    step("\x1b[999;999H", (9, 19))?;
    step("\x1b[H", (0, 0))?;
    step("\x1b[3B", (3, 0))?;
    step("\x1b[5C", (3, 5))?;
    step("\x1b[2A", (1, 5))?;
    step("\x1b[3D", (1, 2))?;
    step("\x1b[99A", (0, 2))?;
    step("\x1b[99D", (0, 0))?;
    step("\x1b[99B", (9, 0))?;
    step("\x1b[99C", (9, 19))?;
    step("\x1b[7G", (9, 6))?;
    step("\x1b[4d", (3, 6))?;
    step("\x1b[2;3f", (1, 2))?;
    step("\x1b[2E", (3, 0))?;
    step("\x1b[5C\x1b[1F", (2, 0))?;
    step("abc\x08", (2, 2))?;
    step("\r", (2, 0))?;
    step("\n", (3, 0))?;
    Ok(())
}

/// Cursor position reports and device status reports are answered, in order, once.
pub(crate) fn cursor_position_report<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 10, "\x1b[5;10H\x1b[6n")?;
    ensure_eq!(replies(&mut s), "\x1b[5;10R", "CPR");
    ensure_eq!(replies(&mut s), "", "replies are handed out once");
    s.feed_all(b"\x1b[5n");
    ensure_eq!(replies(&mut s), "\x1b[0n", "DSR 5");
    s.feed_all(b"\x1b[H\x1b[6n\x1b[2;2H\x1b[6n");
    ensure_eq!(replies(&mut s), "\x1b[1;1R\x1b[2;2R", "replies keep their order");
    s.feed_all(b"\x1b[6");
    ensure_eq!(replies(&mut s), "", "incomplete query");
    s.feed_all(b"n");
    ensure_eq!(replies(&mut s), "\x1b[2;2R", "query completed by the next feed");
    Ok(())
}

/// Spec §15.2: DA1 and DA2 are answered.
pub(crate) fn device_attributes<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 5, "\x1b[c")?;
    let da1 = replies(&mut s);
    ensure!(da1.starts_with("\x1b[?") && da1.ends_with('c'), "DA1 reply {da1:?}");
    s.feed_all(b"\x1b[>c");
    let da2 = replies(&mut s);
    ensure!(da2.starts_with("\x1b[>") && da2.ends_with('c'), "DA2 reply {da2:?}");
    Ok(())
}

/// Spec §12.2, §15.2: the replies that carry no program-set text are answered: DA1, DA2,
/// DECRQM, CPR, DSR, the kitty keyboard query, and XTVERSION.
pub(crate) fn replies_that_are_answered<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 5, "\x1b[?2004h\x1b[?2004$p\x1b[?2004l\x1b[?2004$p")?;
    ensure_eq!(replies(&mut s), "\x1b[?2004;1$y\x1b[?2004;2$y", "DECRQM 2004");
    s.feed_all(b"\x1b[?u");
    ensure_eq!(replies(&mut s), "\x1b[?0u", "kitty keyboard query");
    s.feed_all(b"\x1b[>q");
    let version = replies(&mut s);
    ensure!(
        version.starts_with("\x1bP>|") && version.ends_with("\x1b\\") && version.len() > 6,
        "XTVERSION reply {version:?}"
    );
    Ok(())
}

/// Scroll regions; a region below row 0 scrolls nothing into the output.
pub(crate) fn scroll_regions<S: VtScreen>() -> CaseResult {
    let mut s = numbered_rows::<S>(10, 6)?;
    s.feed_all(b"\x1b[2;4r");
    ensure_eq!(pos(&s), (0, 0), "DECSTBM homes the cursor");

    s.feed_all(b"\x1b[4;1H\n");
    ensure_eq!(texts(&s), strings(&["L0", "L2", "L3", "", "L4", "L5"]), "LF at region bottom");
    ensure_eq!(pos(&s), (3, 0), "cursor stays at the region bottom");

    s.feed_all(b"\x1b[2;1H\x1bM");
    ensure_eq!(texts(&s), strings(&["L0", "", "L2", "L3", "L4", "L5"]), "RI at region top");

    s.feed_all(b"\x1b[2S");
    ensure_eq!(texts(&s), strings(&["L0", "L3", "", "", "L4", "L5"]), "SU inside the region");
    s.feed_all(b"\x1b[1T");
    ensure_eq!(texts(&s), strings(&["L0", "", "L3", "", "L4", "L5"]), "SD inside the region");

    ensure!(s.take_output().is_empty(), "a region below row 0 scrolls nothing off");

    s.feed_all(b"\x1b[r\x1b[6;1H\n");
    ensure_eq!(texts(&s), strings(&["", "L3", "", "L4", "L5", ""]), "LF with the full region");
    ensure_eq!(output(&mut s), strings(&["L0"]), "the row that left the screen");
    Ok(())
}

/// DECOM: cursor addressing relative to the scroll region.
pub(crate) fn origin_mode<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 6, "\x1b[2;4r\x1b[?6h")?;
    ensure_eq!(pos(&s), (1, 0), "DECOM homes to the region top");
    s.feed_all(b"\x1b[2;3H");
    ensure_eq!(pos(&s), (2, 2), "CUP is relative to the region");
    s.feed_all(b"\x1b[99;1H");
    ensure_eq!(pos(&s), (3, 0), "CUP cannot leave the region");
    s.feed_all(b"\x1b[?6l\x1b[1;1H");
    ensure_eq!(pos(&s), (0, 0), "absolute addressing after DECOM reset");
    Ok(())
}

/// DECOM: the cursor position report is relative to the scroll region, as in xterm.
pub(crate) fn origin_mode_cursor_report<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 6, "\x1b[2;4r\x1b[?6h\x1b[2;3H\x1b[6n")?;
    ensure_eq!(replies(&mut s), "\x1b[2;3R", "CPR in origin mode");
    Ok(())
}

/// Erase and edit operations (EL, ECH, DCH, ICH, ED 0/1, IL, DL).
pub(crate) fn erase_operations<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 4, "abcdefgh\x1b[1;4H\x1b[K")?;
    ensure_eq!(s.row(0).text, "abc", "EL 0");
    s.feed_all(b"\x1b[2;1Habcdefgh\x1b[2;4H\x1b[1K");
    ensure_eq!(s.row(1).text, "    efgh", "EL 1");
    s.feed_all(b"\x1b[3;1Hxyz\x1b[2K");
    ensure_eq!(s.row(2).text, "", "EL 2");
    s.feed_all(b"\x1b[4;1Habcdefgh\x1b[4;3H\x1b[2X");
    ensure_eq!(s.row(3).text, "ab  efgh", "ECH");
    ensure_eq!(pos(&s), (3, 2), "ECH does not move the cursor");
    s.feed_all(b"\x1b[4;1H\x1b[2P");
    ensure_eq!(s.row(3).text, "  efgh", "DCH");
    s.feed_all(b"\x1b[3@");
    ensure_eq!(s.row(3).text, "     efgh", "ICH");

    let mut s = numbered_rows::<S>(10, 4)?;
    s.feed_all(b"\x1b[2;2H\x1b[J");
    ensure_eq!(texts(&s), strings(&["L0", "L", "", ""]), "ED 0");

    let mut s = numbered_rows::<S>(10, 4)?;
    s.feed_all(b"\x1b[3;1H\x1b[1J");
    ensure_eq!(texts(&s), strings(&["", "", " 2", "L3"]), "ED 1");

    let mut s = numbered_rows::<S>(10, 4)?;
    s.feed_all(b"\x1b[2;1H\x1b[L");
    ensure_eq!(texts(&s), strings(&["L0", "", "L1", "L2"]), "IL");
    s.feed_all(b"\x1b[M");
    ensure_eq!(texts(&s), strings(&["L0", "L1", "L2", ""]), "DL");
    ensure!(s.take_output().is_empty(), "IL and DL produce no output");
    Ok(())
}

/// ED 1 with the cursor on the second row erases the first row too.
pub(crate) fn erase_above_from_second_row<S: VtScreen>() -> CaseResult {
    let mut s = numbered_rows::<S>(10, 4)?;
    s.feed_all(b"\x1b[2;1H\x1b[1J");
    ensure_eq!(texts(&s), strings(&["", " 1", "L2", "L3"]), "ED 1 on the second row");
    Ok(())
}

/// IRM: insert mode shifts the rest of the line.
pub(crate) fn insert_mode<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(10, 2, "abc\x1b[1;1H\x1b[4hX\x1b[4lY")?;
    ensure_eq!(s.row(0).text, "XYbc", "IRM");
    Ok(())
}

/// ED 2 clears the screen and leaves the cursor where it is.
pub(crate) fn erase_display_clears_screen<S: VtScreen>() -> CaseResult {
    let mut s = numbered_rows::<S>(10, 4)?;
    s.feed_all(b"\x1b[2;3H\x1b[2J");
    ensure_eq!(texts(&s), strings(&["", "", "", ""]), "ED 2");
    ensure_eq!(pos(&s), (1, 2), "ED 2 does not move the cursor");
    Ok(())
}

/// Auto-wrap sets the soft-wrap flag; hard line ends do not.
pub(crate) fn autowrap_and_soft_wrap_flags<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(10, 4, "abcdefghijklmnopqrstuvwxy")?;
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![
            ("abcdefghij".to_owned(), true),
            ("klmnopqrst".to_owned(), true),
            ("uvwxy".to_owned(), false)
        ],
        "25 characters on 10 columns"
    );
    ensure_eq!(pos(&s), (2, 5), "cursor after wrapping");

    let s = fed::<S>(10, 4, "ab\r\ncd")?;
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![("ab".to_owned(), false), ("cd".to_owned(), false)],
        "hard line end"
    );

    let mut s = fed::<S>(10, 4, "0123456789")?;
    ensure_eq!(pos(&s), (0, 9), "cursor stays on the last column");
    ensure!(s.cursor().pending_wrap, "wrap is pending");
    ensure!(!s.row(0).wrapped, "a full row is not soft-wrapped yet");
    s.feed_all(b"\r\nx");
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![("0123456789".to_owned(), false), ("x".to_owned(), false)],
        "full row followed by a hard line end"
    );

    let s = fed::<S>(10, 4, "abcdefgh  xy")?;
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![("abcdefgh  ".to_owned(), true), ("xy".to_owned(), false)],
        "spaces before the wrap"
    );
    ensure_eq!(logical(&rows_of(&s)), strings(&["abcdefgh  xy"]), "logical line");

    let s = fed::<S>(10, 4, "\x1b[?7labcdefghijklmno")?;
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![("abcdefghio".to_owned(), false)],
        "no wrap with DECAWM off"
    );
    ensure_eq!(pos(&s).0, 0, "cursor row with DECAWM off");
    Ok(())
}

/// Reflow on resize (narrow, wide, narrow): the logical lines of output plus screen never
/// change, the cursor follows its line, rows stay well-formed.
pub(crate) fn reflow_on_resize<S: VtScreen>() -> CaseResult {
    let long = "0123456789abcdefghijklmnopqrst";
    let mut s = fed::<S>(20, 6, &format!("{long}\r\ntail"))?;
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![
            ("0123456789abcdefghij".to_owned(), true),
            ("klmnopqrst".to_owned(), false),
            ("tail".to_owned(), false)
        ],
        "20 columns"
    );
    let mut taken = Vec::new();
    for cols in [10u16, 40, 15, 7, 30] {
        s.resize(cols, 6);
        ensure_eq!(s.size(), (cols, 6), "size");
        for row in rows_of(&s) {
            check_row(&row, cols)?;
        }
        ensure_eq!(
            document(&mut s, &mut taken),
            strings(&[long, "tail"]),
            "logical lines at {cols} columns"
        );
        let cursor = s.cursor();
        ensure_eq!(s.row(cursor.row).text, "tail", "the cursor follows its line at {cols} columns");
        ensure_eq!(cursor.col, 4, "cursor column at {cols} columns");
        for row in rows_of(&s) {
            ensure!(
                !row.wrapped || row.cells() == usize::from(cols),
                "a soft-wrapped row is not full at {cols} columns: {row:?}"
            );
        }
    }
    Ok(())
}

/// Reflow quality: narrowing a screen that has blank rows to spare keeps every row on the
/// screen (nothing becomes output), so that widening restores the original rows.
pub(crate) fn reflow_keeps_rows_on_screen<S: VtScreen>() -> CaseResult {
    let long = "0123456789abcdefghijklmnopqrst";
    let mut s = fed::<S>(20, 6, &format!("{long}\r\ntail"))?;
    s.resize(10, 6);
    let out = s.take_output();
    ensure!(
        out.is_empty() && s.open_line().is_none(),
        "narrowing moved rows off the screen although 2 rows were blank (output {:?}, line in \
         progress {:?})",
        shape_of(&out),
        s.open_line().map(|line| line.text.clone())
    );
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![
            ("0123456789".to_owned(), true),
            ("abcdefghij".to_owned(), true),
            ("klmnopqrst".to_owned(), false),
            ("tail".to_owned(), false)
        ],
        "narrowed to 10 columns"
    );
    s.resize(40, 6);
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![(long.to_owned(), false), ("tail".to_owned(), false)],
        "widened to 40 columns"
    );
    Ok(())
}

/// Rows pushed off the top by a reflow keep their soft-wrap flags, so logical lines survive
/// any sequence of resizes although output is immutable.
pub(crate) fn reflow_keeps_logical_lines_across_output<S: VtScreen>() -> CaseResult {
    let lines: Vec<String> = (0..5u8)
        .map(|index| {
            let letter = char::from(b'a' + index);
            format!("{index}{}", letter.to_string().repeat(29))
        })
        .collect();
    let mut s = fed::<S>(20, 3, &lines.join("\r\n"))?;
    let mut taken = Vec::new();
    for (cols, rows) in [(10, 3), (40, 3), (7, 3), (33, 5), (20, 2)] {
        s.resize(cols, rows);
        ensure_eq!(s.size(), (cols, rows), "size");
        ensure_eq!(document(&mut s, &mut taken), lines, "logical lines at {cols}x{rows}");
        for row in rows_of(&s) {
            check_row(&row, cols)?;
        }
    }
    Ok(())
}

/// East Asian wide characters take two cells and wrap as a unit.
pub(crate) fn wide_characters<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(10, 3, "a中b")?;
    let row = s.row(0);
    ensure_eq!(row.text, "a中b", "text");
    ensure_eq!(pos(&s), (0, 4), "cursor after a wide character");
    ensure_eq!(row.cells(), 4, "cells");
    check_row(&row, 10)?;
    let wide: Vec<&str> = row
        .runs
        .iter()
        .filter(|run| run.wide)
        .map(|run| &row.text[run.start as usize..(run.start + run.len) as usize])
        .collect();
    ensure_eq!(wide, vec!["中"], "wide runs");

    let s = fed::<S>(10, 3, "xxxxxxxxx中")?;
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![("xxxxxxxxx".to_owned(), true), ("中".to_owned(), false)],
        "wide character at the right edge"
    );
    ensure_eq!(pos(&s), (1, 2), "cursor after the wrapped wide character");
    ensure_eq!(logical(&rows_of(&s)), strings(&["xxxxxxxxx中"]), "logical line");
    Ok(())
}

/// Erasing or overwriting one half of a wide character blanks the other half (xterm).
pub(crate) fn wide_character_halves<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(4, 1, "中\x08\x1b[Xab")?;
    check_row(&s.row(0), 4)?;
    ensure_eq!(s.row(0).text, " ab", "second half erased, then overwritten");
    let s = fed::<S>(4, 1, "中\rx")?;
    check_row(&s.row(0), 4)?;
    ensure_eq!(s.row(0).text, "x", "first half overwritten");
    let s = fed::<S>(4, 1, "中\x08y")?;
    check_row(&s.row(0), 4)?;
    ensure_eq!(s.row(0).text, " y", "second half overwritten");
    Ok(())
}

/// A multi-byte character split between two feeds is neither lost nor costs its neighbours.
pub(crate) fn utf8_split_across_feeds<S: VtScreen>() -> CaseResult {
    for text in
        ["éaé", "aé中👨x", "中a中a中", "👨a👨a", "x\u{301}é\u{301}é", "éa\u{ff}é", "é\u{80} é"]
    {
        let whole = fed::<S>(20, 2, text)?;
        let bytes = text.as_bytes();
        for first in 0..=bytes.len() {
            for second in first..=bytes.len() {
                let mut s = screen::<S>(20, 2)?;
                s.feed_all(&bytes[..first]);
                s.feed_all(&bytes[first..second]);
                s.feed_all(&bytes[second..]);
                ensure_eq!(
                    s.row(0).text,
                    whole.row(0).text,
                    "{text:?} split at {first} and {second}"
                );
                ensure_eq!(
                    pos(&s),
                    pos(&whole),
                    "cursor for {text:?} split at {first} and {second}"
                );
            }
        }
    }
    let s = fed::<S>(20, 2, "éaé")?;
    ensure_eq!(s.row(0).text, "éaé", "text");
    Ok(())
}

/// Combining marks attach to the previous cell.
pub(crate) fn combining_marks<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(10, 3, "e\u{301}x")?;
    let row = s.row(0);
    ensure_eq!(row.text, "e\u{301}x", "text");
    ensure_eq!(pos(&s), (0, 2), "a combining mark takes no cell");
    ensure_eq!(row.cells(), 2, "cells");
    check_row(&row, 10)?;
    Ok(())
}

/// Spec §5.7 (grapheme clustering), §15.2: an emoji ZWJ sequence is one two-cell cluster.
pub(crate) fn emoji_zwj_width<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(20, 3, "👨\u{200d}👩\u{200d}👧x")?;
    ensure_eq!(pos(&s), (0, 3), "cursor after a ZWJ family emoji and one letter");
    ensure_eq!(s.row(0).cells(), 3, "cells");
    ensure_eq!(s.row(0).text, "👨\u{200d}👩\u{200d}👧x", "text");
    Ok(())
}

/// 16-colour SGR.
pub(crate) fn sgr_16_colors<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(20, 2, "\x1b[31mr\x1b[42mg\x1b[91;102mb\x1b[39;49mn\x1b[0m")?;
    let row = s.row(0);
    check_row(&row, 20)?;
    ensure_eq!(
        styled(&row),
        vec![
            ("r".to_owned(), fg(Color::Indexed(1))),
            (
                "g".to_owned(),
                Style { fg: Color::Indexed(1), bg: Color::Indexed(2), ..fg(Color::Default) }
            ),
            (
                "b".to_owned(),
                Style { fg: Color::Indexed(9), bg: Color::Indexed(10), ..fg(Color::Default) }
            ),
            ("n".to_owned(), Style::default()),
        ],
        "styled runs"
    );
    Ok(())
}

/// 256-colour and 24-bit SGR.
pub(crate) fn sgr_256_and_truecolor<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(
        20,
        2,
        "\x1b[38;5;196mA\x1b[48;5;21mB\x1b[0m\x1b[38;2;1;2;3mC\x1b[48;2;4;5;6mD\x1b[m",
    )?;
    let row = s.row(0);
    check_row(&row, 20)?;
    let truecolor = Color::Rgb(1, 2, 3);
    ensure_eq!(
        styled(&row),
        vec![
            ("A".to_owned(), fg(Color::Indexed(196))),
            ("B".to_owned(), Style { bg: Color::Indexed(21), ..fg(Color::Indexed(196)) }),
            ("C".to_owned(), fg(truecolor)),
            ("D".to_owned(), Style { bg: Color::Rgb(4, 5, 6), ..fg(truecolor) }),
        ],
        "styled runs"
    );
    Ok(())
}

/// SGR attributes.
pub(crate) fn sgr_attributes<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(
        20,
        2,
        "\x1b[1mb\x1b[22;2md\x1b[22;3mi\x1b[23;4mu\x1b[24;7mv\x1b[27;9ms\x1b[29;8mh\x1b[0mn\x1b[1;3mx",
    )?;
    let row = s.row(0);
    check_row(&row, 20)?;
    ensure_eq!(
        styled(&row),
        vec![
            ("b".to_owned(), attrs(Attrs::BOLD)),
            ("d".to_owned(), attrs(Attrs::DIM)),
            ("i".to_owned(), attrs(Attrs::ITALIC)),
            ("u".to_owned(), attrs(Attrs::UNDERLINE)),
            ("v".to_owned(), attrs(Attrs::INVERSE)),
            ("s".to_owned(), attrs(Attrs::STRIKEOUT)),
            ("h".to_owned(), attrs(Attrs::HIDDEN)),
            ("n".to_owned(), Style::default()),
            ("x".to_owned(), attrs(Attrs::BOLD.union(Attrs::ITALIC))),
        ],
        "styled runs"
    );
    Ok(())
}

/// SGR with colon sub-parameters (ITU T.416 form) and underline styles.
pub(crate) fn sgr_colon_subparameters<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(20, 2, "\x1b[38:2::10:20:30mA\x1b[0m\x1b[38:5:99mB\x1b[0m\x1b[4:3mC\x1b[0m")?;
    ensure_eq!(
        styled(&s.row(0)),
        vec![
            ("A".to_owned(), fg(Color::Rgb(10, 20, 30))),
            ("B".to_owned(), fg(Color::Indexed(99))),
            ("C".to_owned(), attrs(Attrs::CURLY_UNDERLINE)),
        ],
        "styled runs"
    );
    Ok(())
}

/// Spec §5.4: DECSET 1049 switches to a blank alternate screen and back; the alternate screen
/// produces no output however much it scrolls.
pub(crate) fn alt_screen_1049<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 4, "main1\r\nmain2")?;
    s.feed_all(b"\x1b[?1049h");
    ensure!(s.modes().alt_screen, "alt screen flag");
    ensure_eq!(texts(&s), strings(&["", "", "", ""]), "the alternate screen starts blank");
    s.feed_all(b"\x1b[HALT");
    ensure_eq!(s.row(0).text, "ALT", "text on the alternate screen");
    for _ in 0..20 {
        s.feed_all(b"x\r\n");
    }
    s.feed_all(b"\x1b[2J\x1b[3J");
    ensure!(s.take_output().is_empty(), "the alternate screen has no output, and no clears");
    s.feed_all(b"\x1b[?1049l");
    ensure!(!s.modes().alt_screen, "alt screen flag after leaving");
    ensure_eq!(texts(&s), strings(&["main1", "main2", "", ""]), "main screen is preserved");
    ensure_eq!(pos(&s), (1, 5), "cursor is restored");
    ensure!(s.take_output().is_empty(), "nothing left the main screen");

    s.feed_all(b"\x1b[?1049h");
    ensure_eq!(texts(&s), strings(&["", "", "", ""]), "the alternate screen is cleared on entry");
    Ok(())
}

/// Spec §5.4: the older alternate-screen modes 47 and 1047.
pub(crate) fn alt_screen_47_and_1047<S: VtScreen>() -> CaseResult {
    for mode in [47, 1047] {
        let mut s = fed::<S>(10, 3, "main")?;
        s.feed_all(format!("\x1b[?{mode}h").as_bytes());
        ensure!(s.modes().alt_screen, "mode {mode}: alt screen flag");
        ensure_eq!(s.row(0).text, "", "mode {mode}: blank alternate screen");
        s.feed_all(b"\x1b[HALT");
        ensure_eq!(s.row(0).text, "ALT", "mode {mode}: text on the alternate screen");
        s.feed_all(format!("\x1b[?{mode}l").as_bytes());
        ensure!(!s.modes().alt_screen, "mode {mode}: flag after leaving");
        ensure_eq!(s.row(0).text, "main", "mode {mode}: main screen is preserved");
    }
    Ok(())
}

/// DEC 2026 state: tracked, can be ended by the caller's timeout, no byte lost.
pub(crate) fn synchronized_update<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(20, 3)?;
    s.feed_all(b"\x1b[?2026h");
    ensure!(s.modes().synchronized_update, "BSU sets the mode");
    s.feed_all(b"abc");
    s.feed_all(b"\x1b[?2026l");
    ensure!(!s.modes().synchronized_update, "ESU resets the mode");
    ensure_eq!(s.row(0).text, "abc", "text fed during the update");

    s.feed_all(b"\x1b[?20");
    ensure!(!s.modes().synchronized_update, "incomplete BSU");
    s.feed_all(b"26h");
    ensure!(s.modes().synchronized_update, "BSU split over two feeds");
    s.feed_all(b"def\x1b[6n");
    s.end_synchronized_update();
    ensure!(!s.modes().synchronized_update, "the timeout ends the update");
    ensure_eq!(s.row(0).text, "abcdef", "text fed before the timeout");
    ensure_eq!(replies(&mut s), "\x1b[1;7R", "a query inside an update is answered");
    s.feed_all(b"\x1b[?2026l");
    ensure!(!s.modes().synchronized_update, "a late ESU is harmless");

    s.feed_all(b"\x1b[?2026h\x1b[?2026");
    ensure!(s.modes().synchronized_update, "BSU before a split ESU");
    s.feed_all(b"l");
    ensure!(!s.modes().synchronized_update, "ESU split over two feeds");
    Ok(())
}

/// Spec §5.3: screen updates are held while a synchronized update is open and released by its
/// end or by the caller's timeout.
pub(crate) fn synchronized_update_holds_screen<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 3, "one")?;
    ensure!(s.take_screen_update().is_some_and(|u| u.full), "the first update is full");
    s.feed_all(b"\x1b[?2026h\x1b[Htwo");
    ensure!(s.take_screen_update().is_none(), "held during the update");
    s.feed_all(b"\x1b[2;1Hthree");
    ensure!(s.take_screen_update().is_none(), "still held");
    s.feed_all(b"\x1b[?2026l");
    let update = s.take_screen_update().ok_or("no update after ESU")?;
    ensure_eq!(
        update.rows.iter().map(|(index, row)| (*index, row.text.clone())).collect::<Vec<_>>(),
        vec![(0, "two".to_owned()), (1, "three".to_owned())],
        "the update after ESU has every change"
    );
    s.feed_all(b"\x1b[?2026h\x1b[3;1Hfour");
    ensure!(s.take_screen_update().is_none(), "held again");
    s.end_synchronized_update();
    let update = s.take_screen_update().ok_or("no update after the timeout")?;
    ensure_eq!(update.rows.len(), 1, "one changed row after the timeout");
    Ok(())
}

/// Spec §7.4 kind 3: an update carries only the rows that changed; a cursor move alone is an
/// update without rows; a resize or a screen switch is a full update.
pub(crate) fn screen_updates_carry_changed_rows<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 4, "a\r\nb\r\nc")?;
    let first = s.take_screen_update().ok_or("no first update")?;
    ensure!(first.full && first.rows.len() == 4, "first update: {first:?}");
    ensure!(s.take_screen_update().is_none(), "nothing changed");
    s.feed_all(b"\x1b[2;1HB");
    let update = s.take_screen_update().ok_or("no update after a change")?;
    ensure!(!update.full, "a partial update");
    ensure_eq!(
        update.rows.iter().map(|(index, row)| (*index, row.text.clone())).collect::<Vec<_>>(),
        vec![(1, "B".to_owned())],
        "changed rows"
    );
    ensure_eq!((update.cursor.row, update.cursor.col), (1, 1), "cursor");
    s.feed_all(b"\x1b[4;5H");
    let update = s.take_screen_update().ok_or("no update after a cursor move")?;
    ensure!(
        update.rows.is_empty() && (update.cursor.row, update.cursor.col) == (3, 4),
        "{update:?}"
    );
    s.feed_all(b"\x1b[?2004h");
    let update = s.take_screen_update().ok_or("no update after a mode change")?;
    ensure!(update.rows.is_empty() && update.modes.bracketed_paste, "{update:?}");
    s.resize(12, 4);
    ensure!(s.take_screen_update().is_some_and(|u| u.full && u.size == (12, 4)), "resize");
    s.feed_all(b"\x1b[?1049h");
    ensure!(s.take_screen_update().is_some_and(|u| u.full && u.modes.alt_screen), "alt screen");
    Ok(())
}

/// DECRQM for mode 2026: programs detect synchronized output by querying it.
pub(crate) fn synchronized_update_query<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 3, "\x1b[?2026$p")?;
    ensure_eq!(replies(&mut s), "\x1b[?2026;2$y", "DECRQM while reset");
    s.feed_all(b"\x1b[?2026h\x1b[?2026$p");
    ensure_eq!(replies(&mut s), "\x1b[?2026;1$y", "DECRQM while set");
    Ok(())
}

/// Spec §5.5: bracketed paste, focus events, application cursor and keypad modes.
pub(crate) fn input_mode_flags<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(20, 3)?;
    let mut step = |input: &str, check: fn(&Modes) -> bool, what: &str| -> CaseResult {
        s.feed_all(input.as_bytes());
        ensure!(check(&s.modes()), "{what} after {input:?}: {:?}", s.modes());
        Ok(())
    };
    step("\x1b[?2004h", |m| m.bracketed_paste, "bracketed paste on")?;
    step("\x1b[?2004l", |m| !m.bracketed_paste, "bracketed paste off")?;
    step("\x1b[?1004h", |m| m.focus_events, "focus events on")?;
    step("\x1b[?1004l", |m| !m.focus_events, "focus events off")?;
    step("\x1b[?1h", |m| m.app_cursor, "application cursor keys on")?;
    step("\x1b[?1l", |m| !m.app_cursor, "application cursor keys off")?;
    step("\x1b=", |m| m.app_keypad, "application keypad on")?;
    step("\x1b>", |m| !m.app_keypad, "application keypad off")?;
    step("\x1b[?1;2004h", |m| m.app_cursor && m.bracketed_paste, "two modes in one sequence")?;
    step("\x1b[?1;2004l", |m| *m == Modes::default(), "all modes off again")?;
    Ok(())
}

/// Spec §5.5: mouse tracking modes 1000/1002/1003 and encodings 1005/1006 (xterm semantics:
/// resetting the active tracking mode turns tracking off).
pub(crate) fn mouse_modes<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(20, 3)?;
    let mut step = |input: &str, tracking: MouseTracking, encoding: MouseEncoding| -> CaseResult {
        s.feed_all(input.as_bytes());
        let modes = s.modes();
        ensure_eq!(
            (modes.mouse_tracking, modes.mouse_encoding),
            (tracking, encoding),
            "after {input:?}"
        );
        Ok(())
    };
    step("\x1b[?1000h", MouseTracking::Click, MouseEncoding::Legacy)?;
    step("\x1b[?1006h", MouseTracking::Click, MouseEncoding::Sgr)?;
    step("\x1b[?1002h", MouseTracking::Drag, MouseEncoding::Sgr)?;
    step("\x1b[?1003h", MouseTracking::Motion, MouseEncoding::Sgr)?;
    step("\x1b[?1003l", MouseTracking::Off, MouseEncoding::Sgr)?;
    step("\x1b[?1006l", MouseTracking::Off, MouseEncoding::Legacy)?;
    step("\x1b[?1005h", MouseTracking::Off, MouseEncoding::Utf8)?;
    step("\x1b[?1005l\x1b[?1000h\x1b[?1000l", MouseTracking::Off, MouseEncoding::Legacy)?;
    Ok(())
}

/// Spec §5.5: X10 mouse mode (DECSET 9).
pub(crate) fn mouse_x10_mode<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 3, "\x1b[?9h")?;
    ensure_eq!(s.modes().mouse_tracking, MouseTracking::X10, "DECSET 9");
    s.feed_all(b"\x1b[?9l");
    ensure_eq!(s.modes().mouse_tracking, MouseTracking::Off, "DECRST 9");
    Ok(())
}

/// Cursor visibility (DECTCEM) and shape (DECSCUSR).
pub(crate) fn cursor_style<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 3, "\x1b[?25l")?;
    ensure!(!s.cursor().visible, "DECTCEM reset hides the cursor");
    s.feed_all(b"\x1b[?25h");
    ensure!(s.cursor().visible, "DECTCEM set shows the cursor");
    s.feed_all(b"\x1b[5 q");
    ensure_eq!((s.cursor().shape, s.cursor().blinking), (CursorShape::Bar, true), "DECSCUSR 5");
    s.feed_all(b"\x1b[4 q");
    ensure_eq!(
        (s.cursor().shape, s.cursor().blinking),
        (CursorShape::Underline, false),
        "DECSCUSR 4"
    );
    s.feed_all(b"\x1b[2 q");
    ensure_eq!((s.cursor().shape, s.cursor().blinking), (CursorShape::Block, false), "DECSCUSR 2");
    Ok(())
}

/// Spec §5.5: kitty keyboard protocol flags: push, pop, set, and query.
pub(crate) fn kitty_keyboard_flags<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 3, "\x1b[?u")?;
    ensure_eq!(s.modes().kitty_keyboard, 0, "initial flags");
    ensure_eq!(replies(&mut s), "\x1b[?0u", "query with no flags");
    let mut step = |input: &str, expected: u8| -> CaseResult {
        s.feed_all(input.as_bytes());
        ensure_eq!(s.modes().kitty_keyboard, expected, "flags after {input:?}");
        Ok(())
    };
    step("\x1b[>1u", 1)?;
    step("\x1b[>5u", 5)?;
    step("\x1b[<u", 1)?;
    step("\x1b[=3;1u", 3)?;
    step("\x1b[=4;2u", 7)?;
    step("\x1b[=1;3u", 6)?;
    s.feed_all(b"\x1b[?u");
    ensure_eq!(replies(&mut s), "\x1b[?6u", "query");
    s.feed_all(b"\x1b[<9u");
    ensure_eq!(s.modes().kitty_keyboard, 0, "popping more than was pushed");
    Ok(())
}

/// Kitty keyboard protocol: the main and the alternate screen have separate stacks.
pub(crate) fn kitty_keyboard_per_screen_stack<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 3, "\x1b[>1u\x1b[?1049h")?;
    ensure_eq!(s.modes().kitty_keyboard, 0, "the alternate screen starts with no flags");
    s.feed_all(b"\x1b[>2u");
    ensure_eq!(s.modes().kitty_keyboard, 2, "flags pushed on the alternate screen");
    s.feed_all(b"\x1b[?1049l");
    ensure_eq!(s.modes().kitty_keyboard, 1, "the main screen's flags come back");
    Ok(())
}

/// A program cannot crash or bloat the emulator by pushing keyboard modes forever.
pub(crate) fn kitty_keyboard_stack_overflow<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(20, 3)?;
    for _ in 0..10_000 {
        s.feed_all(b"\x1b[>1u");
    }
    ensure_eq!(s.modes().kitty_keyboard, 1, "flags after 10,000 pushes");
    for _ in 0..10_000 {
        s.feed_all(b"\x1b[<u");
    }
    ensure_eq!(s.modes().kitty_keyboard, 0, "flags after 10,000 pops");
    s.feed_all(b"\x1b[>3u");
    ensure_eq!(s.modes().kitty_keyboard, 3, "the stack still works");
    Ok(())
}

/// Tab stops: default stops, HTS, TBC, CHT, CBT.
pub(crate) fn tabs<S: VtScreen>() -> CaseResult {
    let s = fed::<S>(40, 3, "a\tb")?;
    ensure_eq!(pos(&s), (0, 9), "cursor after a tab and a letter");
    ensure_eq!(s.row(0).text, "a       b", "text across a tab");

    let mut s = fed::<S>(40, 3, "\x1b[5G\x1bH\r\tX")?;
    ensure_eq!(s.row(0).text, "    X", "custom tab stop (HTS)");
    s.feed_all(b"\tY");
    ensure_eq!(s.row(0).text, "    X   Y", "default tab stop after a custom one");
    s.feed_all(b"\x1b[Z");
    ensure_eq!(pos(&s), (0, 8), "CBT");
    s.feed_all(b"\x1b[2I");
    ensure_eq!(pos(&s), (0, 24), "CHT 2");
    s.feed_all(b"\x1b[3g\r\t");
    ensure_eq!(pos(&s), (0, 39), "a tab with no stops goes to the last column");
    Ok(())
}

/// DECSC/DECRC and the CSI s/u forms.
pub(crate) fn save_and_restore_cursor<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 5, "\x1b[3;4H\x1b7\x1b[H\x1b8")?;
    ensure_eq!(pos(&s), (2, 3), "DECSC/DECRC");
    s.feed_all(b"\x1b[2;2H\x1b[s\x1b[H\x1b[u");
    ensure_eq!(pos(&s), (1, 1), "CSI s / CSI u");
    Ok(())
}

/// RIS returns the screen to its initial state.
pub(crate) fn full_reset<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(20, 3, "text\x1b[?2004h\x1b[?1h\x1b[?1000h\x1b[2;3r\x1b[31m\x1bc")?;
    ensure_eq!(pos(&s), (0, 0), "cursor after RIS");
    ensure_eq!(texts(&s), strings(&["", "", ""]), "screen after RIS");
    ensure_eq!(s.modes(), Modes::default(), "modes after RIS");
    s.feed_all(b"x");
    ensure_eq!(styled(&s.row(0)), vec![("x".to_owned(), Style::default())], "style after RIS");
    Ok(())
}

/// Resizing: the size changes, the cursor stays inside, rows pushed off the top become output,
/// and a taller screen does not pull output back.
pub(crate) fn resize_basics<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(20, 5)?;
    s.resize(30, 8);
    ensure_eq!(s.size(), (30, 8), "size after resize");
    s.resize(0, 0);
    ensure_eq!(s.size(), (MIN_COLS, MIN_ROWS), "size is raised to the minimum");
    ensure_eq!(pos(&s), (0, 0), "cursor on the smallest screen");

    let mut s = fed::<S>(10, 5, "l0\r\nl1\r\nl2\r\nl3\r\nl4")?;
    s.resize(10, 3);
    ensure_eq!(output(&mut s), strings(&["l0", "l1"]), "output of a shorter screen");
    ensure_eq!(texts(&s), strings(&["l2", "l3", "l4"]), "rows on the shorter screen");
    ensure_eq!(pos(&s), (2, 2), "cursor on the shorter screen");

    s.resize(10, 5);
    ensure_eq!(
        shape(&rows_of(&s)),
        vec![("l2".to_owned(), false), ("l3".to_owned(), false), ("l4".to_owned(), false)],
        "rows on the taller screen"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Run output cases (spec §5.3, §7.4 kind 2)
// ---------------------------------------------------------------------------------------------

/// Spec §5.3: rows leaving the top become output lines in order, exactly once, with soft
/// wraps joined and styles kept, whatever the feed sizes.
pub(crate) fn output_lines_in_order<S: VtScreen>() -> CaseResult {
    let input: String = (0..100).map(|line| format!("L{line:03}\r\n")).collect();
    let expected: Vec<String> = (0..96).map(|line| format!("L{line:03}")).collect();

    let mut s = fed::<S>(12, 5, &input)?;
    ensure_eq!(output(&mut s), expected, "output lines");
    ensure!(s.take_output().is_empty(), "lines are handed out once");
    ensure_eq!(texts(&s), strings(&["L096", "L097", "L098", "L099", ""]), "rows on the screen");

    let mut s = screen::<S>(12, 5)?;
    let mut taken = Vec::new();
    for chunk in input.as_bytes().chunks(7) {
        s.feed_all(chunk);
        taken.extend(output(&mut s));
    }
    ensure_eq!(taken, expected, "output lines with small feeds");

    let mut s = fed::<S>(10, 3, "abcdefghijklmnopqrstuvwxy\r\n\x1b[31mred\x1b[0m\r\n\r\n\r\n\r\n")?;
    let lines = lines_of(s.take_output());
    ensure!(lines.len() >= 2, "two lines left the screen, got {}", lines.len());
    ensure_eq!(lines[0].text, "abcdefghijklmnopqrstuvwxy", "a soft-wrapped line is one line");
    ensure!(!lines[0].continues, "the joined line is complete");
    ensure_eq!(lines[0].cells(), 25, "cells of the joined line");
    ensure_eq!(styled_line(&lines[1]), vec![("red".to_owned(), fg(Color::Indexed(1)))], "styles");
    for line in &lines {
        check_runs(&line.text, &line.runs, &format!("{line:?}"))?;
    }
    Ok(())
}

/// Spec §5.3: a line whose rows only partly left the screen is not output until its last row
/// has; style runs cross the soft wraps unchanged; wide characters and grapheme clusters keep
/// their cells.
pub(crate) fn wrapped_line_leaves_as_one_line<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 2, "\x1b[1mbold-and-\x1b[0mplain-and-\x1b[32m中文e\u{301}x\x1b[0m")?;
    // Three rows on a two-row screen: the first row left, the line is not complete yet.
    ensure!(s.take_output().is_empty(), "nothing is output while the line continues on screen");
    ensure!(s.open_line().is_some(), "the first row is held");
    s.feed_all(b"\r\n\r\n");
    let lines = lines_of(s.take_output());
    ensure_eq!(lines.len(), 1, "one logical line");
    let line = &lines[0];
    ensure_eq!(line.text, "bold-and-plain-and-中文e\u{301}x", "joined text");
    // 25 cells: the padding cell before the wide character that did not fit at the end of the
    // second row is not part of the text.
    ensure_eq!(line.cells(), 25, "cells");
    let green = fg(Color::Indexed(2));
    ensure_eq!(
        styled_line(line).into_iter().fold(
            Vec::<(String, Style)>::new(),
            |mut merged, (text, style)| {
                match merged.last_mut() {
                    Some((last, last_style)) if *last_style == style => last.push_str(&text),
                    _ => merged.push((text, style)),
                }
                merged
            }
        ),
        vec![
            ("bold-and-".to_owned(), attrs(Attrs::BOLD)),
            ("plain-and-".to_owned(), Style::default()),
            ("中文e\u{301}x".to_owned(), green),
        ],
        "styles across the wraps"
    );
    check_runs(&line.text, &line.runs, "the joined line")?;
    Ok(())
}

/// Spec §5.3: erase-display during a run affects only the screen. Lines already output remain,
/// a clear marker records the position, and the erased rows are not output.
pub(crate) fn erase_display_during_run<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(10, 3)?;
    for line in 0..6 {
        s.feed_all(format!("l{line}\r\n").as_bytes());
    }
    ensure_eq!(output(&mut s), strings(&["l0", "l1", "l2", "l3"]), "output before ED 2");
    ensure_eq!(texts(&s), strings(&["l4", "l5", ""]), "screen before ED 2");
    s.feed_all(b"\x1b[2J");
    ensure_eq!(output(&mut s), strings(&["<cleared>"]), "ED 2 records a clear and outputs nothing");
    ensure_eq!(texts(&s), strings(&["", "", ""]), "screen after ED 2");
    ensure_eq!(pos(&s), (2, 0), "cursor after ED 2");
    s.feed_all(b"\x1b[Hm0\r\nm1\r\nm2\r\nm3\r\n");
    ensure_eq!(output(&mut s), strings(&["m0", "m1"]), "output after ED 2");
    let finished = shape_of(&s.finish_run());
    ensure_eq!(finished, strings(&["m2", "m3"]), "rows on the screen at the end of the run");
    Ok(())
}

/// Spec §5.3: clear-scrollback during a run does not take back lines already output; it records
/// a clear marker and leaves the screen alone. A line that was leaving the screen when the
/// clear came is output in parts around the marker.
pub(crate) fn clear_scrollback_during_run<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(10, 3)?;
    for line in 0..10 {
        s.feed_all(format!("l{line}\r\n").as_bytes());
    }
    ensure_eq!(
        output(&mut s),
        strings(&["l0", "l1", "l2", "l3", "l4", "l5", "l6", "l7"]),
        "output before ED 3"
    );
    s.feed_all(b"m0\r\nm1\r\nm2\r\n\x1b[3J");
    ensure_eq!(output(&mut s), strings(&["l8", "l9", "m0", "<cleared>"]), "ED 3 is a marker");
    ensure_eq!(texts(&s), strings(&["m1", "m2", ""]), "ED 3 leaves the screen alone");
    s.feed_all(b"n\r\n");
    ensure_eq!(output(&mut s), strings(&["m1"]), "output after ED 3");

    let mut s = fed::<S>(4, 2, "abcdefgh")?;
    s.feed_all(b"\r\n\x1b[3J\r\n");
    ensure_eq!(
        output(&mut s),
        strings(&["abcd+", "<cleared>", "efgh"]),
        "a line that was leaving the screen is split at the marker"
    );
    Ok(())
}

/// Spec §5.3: at the end of a run the rows still on the screen are output, trailing blank rows
/// trimmed, soft wraps joined; nothing is output twice.
pub(crate) fn finish_run_outputs_the_screen<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 6, "a\r\nb\r\n\r\n0123456789abc\r\n")?;
    ensure!(s.take_output().is_empty(), "nothing left the screen");
    ensure_eq!(
        shape_of(&s.finish_run()),
        strings(&["a", "b", "", "0123456789abc"]),
        "screen rows as lines"
    );
    ensure!(s.finish_run().is_empty(), "finishing twice outputs nothing more");

    let mut s = fed::<S>(10, 2, "x\r\n0123456789ab")?;
    ensure_eq!(output(&mut s), strings(&["x"]), "the first line left");
    ensure_eq!(shape_of(&s.finish_run()), strings(&["0123456789ab"]), "the line still arriving");
    Ok(())
}

/// Spec §5.3: after a run the screen is cleared and the cursor homed, so the next run starts on
/// a cleared screen; modes, the pen, and the keyboard stack persist; an unfinished sequence of
/// the previous program is cancelled.
pub(crate) fn finish_run_clears_and_keeps_modes<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 3, "old\r\nrows\x1b[?2004h\x1b[>1u\x1b[1m\x1b[3")?;
    ensure_eq!(shape_of(&s.finish_run()), strings(&["old", "rows"]), "output of the run");
    ensure_eq!(texts(&s), strings(&["", "", ""]), "cleared screen");
    ensure_eq!(pos(&s), (0, 0), "cursor home");
    ensure!(s.take_output().is_empty(), "the old rows are not output again");
    ensure!(s.modes().bracketed_paste, "bracketed paste persists");
    ensure_eq!(s.modes().kitty_keyboard, 1, "keyboard flags persist");
    s.feed_all(b"1mx");
    ensure_eq!(styled(&s.row(0)), vec![("1mx".to_owned(), attrs(Attrs::BOLD))], "pen persists");
    ensure_eq!(replies(&mut s), "", "no replies");
    for _ in 0..5 {
        s.feed_all(b"\r\n");
    }
    ensure_eq!(output(&mut s), strings(&["1mx", "", ""]), "only the new rows leave the screen");
    Ok(())
}

/// Spec §5.3, §4.5 rule 1: cells the program protected (SPA/EPA, DECSCA) are cleared after the
/// run like any other, so they never reach the next run's output.
pub(crate) fn finish_run_clears_protected_cells<S: VtScreen>() -> CaseResult {
    // DECSCA first: ED spares SPA-protected cells only while SPA was the last protection used.
    let mut s = fed::<S>(10, 3, "\x1b[1\"qdec\x1b[0\"q\r\n\x1bVsecret\x1bW")?;
    ensure_eq!(shape_of(&s.finish_run()), strings(&["dec", "secret"]), "output of the run");
    ensure_eq!(s.hard_resets(), 0, "the clear needed a full reset");
    ensure_eq!(texts(&s), strings(&["", "", ""]), "cleared screen");
    s.feed_all(b"next");
    ensure_eq!(shape_of(&s.finish_run()), strings(&["next"]), "output of the next run");
    Ok(())
}

/// Spec §5.3, §4.5 rule 1: origin mode with a scroll region below the top row does not keep the
/// rows above the region from being cleared after the run.
pub(crate) fn finish_run_resets_origin_mode<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 4, "top\r\n\x1b[2;4r\x1b[?6hin")?;
    ensure_eq!(shape_of(&s.finish_run()), strings(&["top", "in"]), "output of the run");
    ensure_eq!(s.hard_resets(), 0, "the clear needed a full reset");
    ensure_eq!(texts(&s), strings(&["", "", "", ""]), "cleared screen");
    ensure_eq!(pos(&s), (0, 0), "cursor home");
    s.feed_all(b"next\r\n");
    ensure_eq!(shape_of(&s.finish_run()), strings(&["next"]), "output of the next run");
    Ok(())
}

/// Spec §5.3, §5.4: a run that ends on the alternate screen leaves it; its primary rows are
/// output with it, nothing of the alternate screen is, and none of it reaches the next run.
pub(crate) fn finish_run_leaves_the_alternate_screen<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 3, "before\r\n\x1b[?1049hfull screen")?;
    ensure!(s.modes().alt_screen, "the run is on the alternate screen");
    ensure_eq!(shape_of(&s.finish_run()), strings(&["before"]), "output of the run");
    ensure!(!s.modes().alt_screen, "back on the primary screen");
    ensure_eq!(s.hard_resets(), 0, "the clear needed a full reset");
    ensure_eq!(texts(&s), strings(&["", "", ""]), "cleared screen");
    s.feed_all(b"next\r\n\x1b[?1049hx\x1b[?1049l");
    ensure_eq!(shape_of(&s.finish_run()), strings(&["next"]), "output of the next run");
    Ok(())
}

/// Spec §5.3: an erase introduced by an 8-bit control inside a sequence (`ESC 0x9B 2 J`) is
/// recorded exactly when the library performs it, after the rows that left the screen before.
pub(crate) fn eight_bit_erases_are_recorded<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 3, "l0\r\nl1\r\nl2\r\nl3\r\n")?;
    ensure_eq!(output(&mut s), strings(&["l0", "l1"]), "output before the erase");
    s.feed_all(b"\x1b\x9b2J");
    let erased = texts(&s).iter().all(String::is_empty);
    ensure_eq!(
        erased,
        S::PARSER.eight_bit_controls(),
        "the library erases exactly when it says so"
    );
    let expected: &[&str] = if erased { &["<cleared>"] } else { &[] };
    ensure_eq!(output(&mut s), strings(expected), "a clear marker exactly when it erased");

    // 0x9B inside a control sequence starts a new one: ED 3.
    let mut s = screen::<S>(10, 3)?;
    s.feed_all(b"l0\r\nl1\r\nl2\r\nl3\r\n\x1b[1\x9b3Jx");
    let expected: &[&str] =
        if S::PARSER.eight_bit_controls() { &["l0", "l1", "<cleared>"] } else { &["l0", "l1"] };
    ensure_eq!(output(&mut s), strings(expected), "ED 3 after the rows that left before it");
    Ok(())
}

/// Spec §5.3, §4.5 rule 1: a run that leaves the status line active (DECSASD 1, after which
/// libghostty-vt discards printed text) does not blank the runs after it.
pub(crate) fn finish_run_returns_to_the_main_display<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 3, "out\x1b[1$}")?;
    ensure_eq!(shape_of(&s.finish_run()), strings(&["out"]), "output of the run");
    s.feed_all(b"next");
    ensure_eq!(shape_of(&s.finish_run()), strings(&["next"]), "output of the next run");
    Ok(())
}

/// Spec §5.3: control characters inside an erase sequence (`ESC [ 2 LF LF J`) act before the
/// erase. The rows they scroll off are output, then the marker.
pub(crate) fn controls_inside_an_erase_keep_their_rows<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 3, "l0\r\nl1\r\nl2")?;
    ensure!(s.take_output().is_empty(), "nothing left the screen yet");
    s.feed_all(b"\x1b[2\n\nJ");
    ensure_eq!(output(&mut s), strings(&["l0", "l1", "<cleared>"]), "rows, then the marker");
    ensure_eq!(texts(&s), strings(&["", "", ""]), "the screen is erased");
    Ok(())
}

/// Spec §5.3: a clear marker is recorded exactly for the erases the library performs, read with
/// its own parameter rules (`CSI 2;J`, `CSI ?2J`, `CSI 2;5J`, `CSI 2:J`, ...).
pub(crate) fn erase_markers_follow_the_librarys_parameter_rules<S: VtScreen>() -> CaseResult {
    for sequence in ["\x1b[2;J", "\x1b[?2J", "\x1b[2;5J", "\x1b[;2J", "\x1b[2:J", "\x1b[02J"] {
        let mut s = fed::<S>(10, 3, "l0\r\nl1\r\nl2")?;
        drop(s.take_output());
        s.feed_all(sequence.as_bytes());
        let erased = texts(&s).iter().all(String::is_empty);
        let expected: &[&str] = if erased { &["<cleared>"] } else { &[] };
        ensure_eq!(output(&mut s), strings(expected), "{sequence:?} (erased: {erased})");
    }
    // ED 3 leaves the screen alone; the marker follows the library's rule.
    for (sequence, ghostty, vte) in
        [("\x1b[3;J", true, true), ("\x1b[?3J", true, false), ("\x1b[3;5J", false, true)]
    {
        let mut s = fed::<S>(10, 3, "l0")?;
        s.feed_all(sequence.as_bytes());
        let marked = if S::PARSER == ParserDialect::Ghostty { ghostty } else { vte };
        let expected: &[&str] = if marked { &["<cleared>"] } else { &[] };
        ensure_eq!(output(&mut s), strings(expected), "{sequence:?}");
    }
    Ok(())
}

/// Spec §5.3: the erase DECCOLM performs (`CSI ? 3 h` with mode 40 set) is marked like ED 2,
/// after the rows that left before it and before the rows of the text after it.
pub(crate) fn deccolm_erase_is_marked<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(10, 3, "l0\r\nl1\r\nl2\r\nl3\r\n")?;
    ensure_eq!(output(&mut s), strings(&["l0", "l1"]), "output before DECCOLM");
    s.feed_all(b"\x1b[?40h\x1b[?3hm0\r\nm1\r\nm2\r\nm3\r\n");
    ensure_eq!(
        output(&mut s),
        strings(&["<cleared>", "m0", "m1"]),
        "the marker, then the rows after it"
    );
    Ok(())
}

/// Spec §7.6: the size belongs to the pane. A program cannot change it (DECCOLM with mode 40
/// set): the screen keeps its width, and text wraps at it.
pub(crate) fn program_cannot_change_the_size<S: VtScreen>() -> CaseResult {
    for switch in ["\x1b[?40h\x1b[?3h", "\x1b[?40h\x1b[?3l", "\x1b[?40h\x1b[?3h\x1b[?3;40r"] {
        // The text comes in the same write as the switch.
        let s = fed::<S>(60, 4, &format!("before\r\n{switch}\r{}", "x".repeat(100)))?;
        ensure_eq!(s.size(), (60, 4), "{switch:?}: size");
        let rows = rows_of(&s);
        for row in &rows {
            check_row(row, 60)?;
        }
        let wrapped = rows.iter().position(|row| row.wrapped).ok_or("no row wrapped")?;
        ensure_eq!(rows[wrapped].text, "x".repeat(60), "{switch:?}: the row that wrapped");
        ensure_eq!(rows[wrapped + 1].text, "x".repeat(40), "{switch:?}: the rest of the line");
    }
    Ok(())
}

/// Spec §10.3: a line of one row longer than `MAX_LINE_BYTES` (a wide screen of clusters) is
/// output in parts too; the parts end at cluster boundaries and concatenate to the row.
pub(crate) fn long_rows_are_output_in_parts<S: VtScreen>() -> CaseResult {
    // 97 bytes per cell (3-byte marks), 32 marks: the most `alacritty_terminal` keeps.
    let cell = format!("e{}", "\u{20d7}".repeat(32));
    let row = cell.repeat(usize::from(MAX_COLS));
    let mut s = screen::<S>(MAX_COLS, 2)?;
    s.feed_all(format!("{row}\r\n\r\n").as_bytes());
    let lines = lines_of(s.take_output());
    ensure_eq!(lines.len(), 2, "parts of the row");
    ensure!(lines[0].continues && !lines[1].continues, "the first part continues");
    for line in &lines {
        ensure!(line.text.len() <= MAX_LINE_BYTES, "a part of {} bytes", line.text.len());
        ensure!(line.text.len() % cell.len() == 0, "a part ends inside a cluster");
        check_runs(&line.text, &line.runs, "a part")?;
    }
    ensure!(lines[0].text.clone() + &lines[1].text == row, "the parts concatenate to the row");
    ensure_eq!(lines[0].cells() + lines[1].cells(), usize::from(MAX_COLS), "cells of the parts");
    Ok(())
}

/// Spec §10.3: the output waiting after one feed call stays within the session host's 8 MB
/// budget even when every row is large: a repeat fills a row of 1,000 four-byte characters
/// from ten bytes of input. No line is lost.
pub(crate) fn pending_output_is_bounded_by_bytes<S: VtScreen>() -> CaseResult {
    const LINES: usize = 3000;
    const BUDGET: usize = 8 * 1024 * 1024;
    let input = "\u{1d400}\x1b[999b\r\n".repeat(LINES);
    let expected = "\u{1d400}".repeat(usize::from(MAX_COLS));
    let mut s = screen::<S>(MAX_COLS, 24)?;
    let mut rest = input.as_bytes();
    let (mut calls, mut lines) = (0, 0);
    while !rest.is_empty() {
        let used = s.feed(rest);
        ensure!(used > 0, "feed made no progress");
        rest = &rest[used..];
        calls += 1;
        let taken = lines_of(s.take_output());
        let bytes: usize = taken
            .iter()
            .map(|line| line.text.len() + line.runs.len() * std::mem::size_of::<StyleRun>())
            .sum();
        ensure!(bytes <= BUDGET, "{bytes} bytes of output waited after one feed call");
        for line in &taken {
            ensure!(line.text == expected, "line {lines} is {} bytes", line.text.len());
            lines += 1;
        }
    }
    ensure!(calls > 1, "the whole input was consumed in one call");
    ensure_eq!(lines, LINES - 23, "lines that left the screen");
    Ok(())
}

/// Spec §10.3: a logical line longer than `MAX_LINE_BYTES` is output in parts; the parts
/// concatenate to the line.
pub(crate) fn long_lines_are_output_in_parts<S: VtScreen>() -> CaseResult {
    let text: String =
        (0..(MAX_LINE_BYTES * 2 + 1234)).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
    let mut s = screen::<S>(80, 24)?;
    s.feed_all(text.as_bytes());
    let mut events = s.take_output();
    events.extend(s.finish_run());
    let lines = lines_of(events);
    ensure!(lines.len() >= 3, "{} parts", lines.len());
    ensure!(lines[..lines.len() - 1].iter().all(|line| line.continues), "parts continue");
    ensure!(!lines[lines.len() - 1].continues, "the last part ends the line");
    ensure!(lines.iter().all(|line| line.text.len() <= MAX_LINE_BYTES), "parts are bounded");
    let joined: String = lines.iter().map(|line| line.text.as_str()).collect();
    ensure!(joined == text, "the parts concatenate to the line");
    Ok(())
}

/// Spec §5.3, §6.5: no line is lost or reordered under sustained output, whether the caller
/// takes output often or once.
pub(crate) fn no_line_lost_in_100k_lines<S: VtScreen>() -> CaseResult {
    const LINES: usize = 100_000;
    let input: String = (0..LINES).map(|line| format!("line {line:06}\r\n")).collect();
    let check = |lines: &[String], what: &str| -> CaseResult {
        ensure_eq!(lines.len(), LINES - 23, "{what}: number of output lines");
        for (index, line) in lines.iter().enumerate() {
            if *line != format!("line {index:06}") {
                return Err(format!("{what}: line {index} is {line:?}"));
            }
        }
        Ok(())
    };
    let mut s = screen::<S>(80, 24)?;
    let mut taken = Vec::new();
    for chunk in input.as_bytes().chunks(16 * 1024) {
        s.feed_all(chunk);
        taken.extend(output(&mut s));
    }
    check(&taken, "take after every 16 KiB")?;
    ensure_eq!(s.row(22).text, format!("line {:06}", LINES - 1), "last line on the screen");

    let mut s = screen::<S>(80, 24)?;
    s.feed_all(input.as_bytes());
    check(&output(&mut s), "one feed, one take")?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Security cases (spec §12.2)
// ---------------------------------------------------------------------------------------------

/// Title reports stay unanswered.
pub(crate) fn no_reply_to_title_report<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(40, 3, "\x1b]2;$(touch /tmp/pwned)\x07\x1b]1;icon;rm -rf\x1b\\")?;
    s.feed_all(b"\x1b[21t");
    ensure_eq!(replies(&mut s), "", "CSI 21 t (report window title)");
    s.feed_all(b"\x1b[20t");
    ensure_eq!(replies(&mut s), "", "CSI 20 t (report icon label)");
    s.feed_all(b"\x1b[22;0t\x1b]2;other\x07\x1b[23;0t\x1b[21t");
    ensure_eq!(replies(&mut s), "", "CSI 21 t after a title push and pop");
    Ok(())
}

/// Clipboard reads (OSC 52 query) and ENQ answerback stay unanswered.
pub(crate) fn no_reply_to_clipboard_read<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(40, 3, "\x1b]52;c;c2VjcmV0\x07\x1b]52;c;?\x07\x1b]52;p;?\x1b\\\x05")?;
    ensure_eq!(replies(&mut s), "", "OSC 52 query and ENQ");
    Ok(())
}

/// A colour the program set is not reported back when it asks for it.
pub(crate) fn no_reply_to_color_query_after_set<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(40, 3, "\x1b]4;1;rgb:12/34/56\x07\x1b]4;1;?\x07")?;
    ensure_eq!(replies(&mut s), "", "OSC 4 query after OSC 4 set");
    s.feed_all(b"\x1b]10;#123456\x07\x1b]10;?\x07");
    ensure_eq!(replies(&mut s), "", "OSC 10 query after OSC 10 set");
    s.feed_all(b"\x1b]11;rgb:00/00/00\x1b\\\x1b]11;?\x1b\\\x1b]12;red\x07\x1b]12;?\x07");
    ensure_eq!(replies(&mut s), "", "OSC 11 and OSC 12 queries after a set");
    Ok(())
}

/// DECRQSS would report state the program set (SGR, margins, cursor style).
pub(crate) fn no_reply_to_decrqss<S: VtScreen>() -> CaseResult {
    let mut s = fed::<S>(40, 6, "\x1b[1;38;2;1;2;3m\x1b[2;4r\x1b[5 q")?;
    s.feed_all(b"\x1bP$qm\x1b\\");
    ensure_eq!(replies(&mut s), "", "DECRQSS for SGR");
    s.feed_all(b"\x1bP$qr\x1b\\\x1bP$q q\x1b\\");
    ensure_eq!(replies(&mut s), "", "DECRQSS for DECSTBM and DECSCUSR");
    Ok(())
}

/// XTGETTCAP replies echo the capability names the program sent; they are not answered.
pub(crate) fn no_reply_to_xtgettcap<S: VtScreen>() -> CaseResult {
    let mut s =
        fed::<S>(40, 3, "\x1bP+q544e\x1b\\\x1bP+q436f\x1b\\\x1bP+q524742;6b63757531\x1b\\")?;
    ensure_eq!(replies(&mut s), "", "XTGETTCAP for TN, Co, RGB, kcuu1");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Robustness cases (spec §5.2, §10.3, §12.2 limits)
// ---------------------------------------------------------------------------------------------

/// Sizes are limited, `feed` stops when enough output waits, and the number of waiting rows
/// stays within the documented bound.
pub(crate) fn feed_is_bounded<S: VtScreen>() -> CaseResult {
    let huge = screen::<S>(u16::MAX, u16::MAX)?;
    ensure_eq!(huge.size(), (MAX_COLS, MAX_ROWS), "size is lowered to the maximum");
    drop(huge);
    let mut s = screen::<S>(80, 24)?;
    s.resize(u16::MAX, 30);
    ensure_eq!(s.size(), (MAX_COLS, 30), "resize is lowered to the maximum");
    s.resize(80, 24);
    drop(s.take_output());

    // `CSI 9999 S` scrolls a whole screen with seven bytes; 10,000 of them in one buffer.
    let flood = b"\x1b[9999S".repeat(10_000);
    let bound = MAX_PENDING_ROWS + FEED_PIECE + 24;
    let mut rest: &[u8] = &flood;
    let mut calls = 0;
    let mut total = 0;
    while !rest.is_empty() {
        let used = s.feed(rest);
        ensure!(used > 0, "feed made no progress");
        rest = &rest[used..];
        let lines = s.take_output().len();
        ensure!(lines <= bound, "{lines} lines were waiting after one feed call, bound {bound}");
        total += lines;
        calls += 1;
    }
    ensure!(
        calls > 1 || total < MAX_PENDING_ROWS,
        "feed consumed the whole flood in one call although {total} lines were output"
    );

    // `CSI 65535 b` repeats a double-width character: the worst a single piece can do.
    let mut s = screen::<S>(80, 24)?;
    let repeat = "中\x1b[65535b".as_bytes();
    let used = s.feed(repeat);
    ensure_eq!(used, repeat.len(), "one short write is consumed in one call");
    let lines = s.take_output().len();
    let bound = MAX_PENDING_ROWS + FEED_PIECE + 131_070 / 80 + 1;
    ensure!(lines <= bound, "{lines} lines from one REP, bound {bound}");

    // Without taking output, every call still consumes something.
    let mut s = screen::<S>(80, 24)?;
    let mut flood = Vec::new();
    for _ in 0..(MAX_PENDING_ROWS + 100) {
        flood.extend_from_slice(b"line\x1b[0m\x1bE");
    }
    flood.extend_from_slice(&b"x\x1b[m".repeat(4));
    let mut rest: &[u8] = &flood;
    while !rest.is_empty() {
        let used = s.feed(rest);
        ensure!(used > 0, "feed made no progress with output waiting");
        rest = &rest[used..];
    }
    ensure_eq!(s.take_output().len(), MAX_PENDING_ROWS + 100 - 23, "all lines arrive");
    Ok(())
}

/// Pathological combining-mark floods do not grow a cell without bound.
pub(crate) fn bounded_combining_marks<S: VtScreen>() -> CaseResult {
    let mut input = String::from("a");
    input.extend(std::iter::repeat_n('\u{301}', 100_000));
    let s = fed::<S>(10, 2, &input)?;
    let chars = s.row(0).text.chars().count();
    ensure!(chars <= 65, "one cell holds {chars} characters");
    ensure_eq!(pos(&s), (0, 1), "cursor after the flood");
    Ok(())
}

/// An unterminated or oversized string sequence neither hides the output after its terminator
/// nor breaks the screen.
pub(crate) fn oversized_osc_is_survivable<S: VtScreen>() -> CaseResult {
    let mut s = screen::<S>(20, 3)?;
    s.feed_all(b"\x1b]0;");
    let block = [b'x'; 64 * 1024];
    for _ in 0..64 {
        s.feed_all(&block);
    }
    s.feed_all(b"\x07after");
    ensure_eq!(s.row(0).text, "after", "text after a 4 MiB OSC string");
    ensure_eq!(replies(&mut s), "", "no reply");
    Ok(())
}

/// The result does not depend on how the stream is split into feeds.
pub(crate) fn split_invariance<S: VtScreen>() -> CaseResult {
    let mut stream = String::new();
    stream.push_str("plain text\r\n\x1b[1;31mbold red\x1b[0m\r\n");
    stream.push_str("wide 中文 and e\u{301} marks\r\n");
    stream.push_str("\x1b[6n\x1b[5;3Hmoved\x1b[K\x1b[2;4r\x1b[4;1H\n\n\x1b[r");
    stream.push_str(&"long line that wraps around the right edge of the screen ".repeat(3));
    stream.push_str("\r\n\x1b[?1049halt\x1b[?1049l\x1b[?2004h\x1b[>1u\x1b[38;2;1;2;3mrgb\x1b[m");
    for line in 0..40 {
        stream.push_str(&format!("\x1b[3{}mline {line}\x1b[0m\r\n", line % 8));
        if line == 20 {
            stream.push_str("\x1b[3J");
        }
    }
    stream.push_str("\x1b[c\x1b]2;title\x07tail\x1b[6n\x1b[2Jend");
    let bytes = stream.as_bytes();

    let whole = observe::<S>(24, 8, &[bytes])?;
    for size in [1, 2, 3, 7, 64] {
        let parts: Vec<&[u8]> = bytes.chunks(size).collect();
        let split = observe::<S>(24, 8, &parts)?;
        ensure!(split == whole, "feeding {size} bytes at a time changes the result");
    }
    Ok(())
}

/// Everything observable about an emulator after a stream, taking output after every feed.
#[derive(Debug, PartialEq)]
struct Observation {
    rows: Vec<Row>,
    output: Vec<OutputEvent>,
    cursor: crate::CursorState,
    modes: Modes,
    replies: Vec<u8>,
}

fn observe<S: VtScreen>(cols: u16, rows: u16, parts: &[&[u8]]) -> Result<Observation, String> {
    let mut s = screen::<S>(cols, rows)?;
    let mut output = Vec::new();
    let mut replies = Vec::new();
    for part in parts {
        s.feed_all(part);
        output.extend(s.take_output());
        replies.extend(s.take_replies());
    }
    let (now_cols, now_rows) = s.size();
    ensure_eq!((now_cols, now_rows), (cols, rows), "size never changes by itself");
    let cursor = s.cursor();
    ensure!(cursor.row < rows && cursor.col < cols, "cursor outside the screen: {cursor:?}");
    let rows = rows_of(&s);
    for row in &rows {
        check_row(row, cols)?;
    }
    for event in &output {
        if let OutputEvent::Line(line) = event {
            check_runs(&line.text, &line.runs, &format!("{line:?}"))?;
        }
    }
    output.extend(s.finish_run());
    // Spec §4.5 rule 1: nothing of this stream can reach the next run.
    ensure_eq!(s.hard_resets(), 0, "the clear after the run needed a full reset");
    ensure!(!s.modes().alt_screen, "the alternate screen is shown after the run");
    ensure_eq!(pos(&s), (0, 0), "cursor after the run");
    let left = texts(&s);
    ensure!(
        left.iter().all(|row| row.bytes().all(|byte| byte == b' ')),
        "left after the run: {left:?}"
    );
    Ok(Observation { rows, output, cursor, modes: s.modes(), replies })
}

// ---------------------------------------------------------------------------------------------
// Property test bodies (spec §15.1: fuzz-like VT input)
// ---------------------------------------------------------------------------------------------

/// Streams made of text, control characters, well-formed and broken escape sequences.
pub(crate) fn vt_stream() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(vt_fragment(), 0..60).prop_map(|parts| parts.concat())
}

/// One piece of a random VT stream.
fn vt_fragment() -> impl Strategy<Value = Vec<u8>> {
    let csi_final = prop::sample::select(b"ABCDEFGHJKLMPSTXZ@`abcdefghilmnpqrstu".to_vec());
    let csi = (
        prop::sample::select(vec!["", "?", ">", "<", "="]),
        proptest::collection::vec(0u16..70, 0..4),
        prop::sample::select(vec!["", " ", "$"]),
        csi_final,
    )
        .prop_map(|(prefix, params, intermediate, last)| {
            let params: Vec<String> = params.iter().map(u16::to_string).collect();
            let mut sequence =
                format!("\x1b[{prefix}{}{intermediate}", params.join(";")).into_bytes();
            sequence.push(last);
            sequence
        });
    let mode = (
        prop::sample::select(vec![
            1u16, 3, 4, 6, 7, 9, 25, 40, 47, 69, 1000, 1002, 1003, 1004, 1006, 1047, 1048, 1049,
            2004, 2026,
        ]),
        any::<bool>(),
    )
        .prop_map(|(mode, set)| {
            format!("\x1b[?{mode}{}", if set { 'h' } else { 'l' }).into_bytes()
        });
    prop_oneof![
        6 => "[ -~]{0,30}".prop_map(String::into_bytes),
        3 => Just(b"\r\n".to_vec()),
        2 => Just(b"\n".to_vec()),
        1 => Just(b"\r".to_vec()),
        1 => Just(b"\t".to_vec()),
        1 => Just(b"\x08".to_vec()),
        5 => csi,
        3 => mode,
        2 => prop::sample::select(vec!["\x1b7", "\x1b8", "\x1bM", "\x1bD", "\x1bE", "\x1bc", "\x1bH", "\x1b=", "\x1b>", "\x1b#8"])
            .prop_map(|sequence| sequence.as_bytes().to_vec()),
        2 => prop::sample::select(vec![
            "\x1b]0;title\x07", "\x1b]2;t\x1b\\", "\x1b]8;;http://x\x1b\\", "\x1b]8;;\x1b\\",
            "\x1b]52;c;?\x07", "\x1b]11;?\x07", "\x1b]4;1;?\x07", "\x1bP$qm\x1b\\", "\x1b_G\x1b\\",
            "\x1b[2J", "\x1b[3J", "\x1bP+q544e\x1b\\", "\x1b[>q",
        ])
        .prop_map(|sequence| sequence.as_bytes().to_vec()),
        2 => prop::sample::select(vec!["中", "é", "e\u{301}", "👨\u{200d}👩", "\u{fe0f}", "한", "ａ"])
            .prop_map(|text| text.as_bytes().to_vec()),
        // 8-bit controls, mode save and restore, protection (SPA/EPA, DECSCA), origin mode and
        // margins, DECCOLM.
        3 => prop::sample::select(vec![
            &b"\x9b"[..], b"\x90", b"\x9d", b"\x9f", b"\x9c", b"\x85", b"\x1b\x9b2J",
            b"\x1b\x9b3J", b"\x1b[1\x9b2J", b"\x1b_G\x9b3J", b"\x1b\x9b?1049h",
            b"\x1b[?1049s", b"\x1b[?1049r", b"\x1b[?47;6r", b"\x1b[?3;6;40r", b"\x1bV", b"\x1bW",
            b"\x1b[1\"q", b"\x1b[0\"q", b"\x1b[?2J", b"\x1b[?6h", b"\x1b[2;5r", b"\x1b[3;8s",
            b"\x1b[?40h\x1b[?3h", b"\x1b[?40h\x1b[?3l",
            // The status line (DECSASD), erases with control characters and the libraries'
            // parameter rules.
            b"\x1b[1$}", b"\x1b[0$}", b"\x1b[2\n\nJ", b"\x1b[3;J", b"\x1b[2;J", b"\x1b[?3J",
            b"\x1b[2:J", b"\x1b[3;5J", b"\x1b[;2J",
        ])
        .prop_map(<[u8]>::to_vec),
        2 => proptest::collection::vec(any::<u8>(), 0..8),
        1 => Just(b"\x1b".to_vec()),
        1 => Just(b"\x1b[".to_vec()),
        1 => Just(b"\x1b]".to_vec()),
    ]
}

/// Any stream: no panic, the cursor stays inside, rows and lines stay well-formed, and any
/// split of the stream gives the same screen, output, and replies.
pub(crate) fn check_random_stream<S: VtScreen>(
    cols: u16,
    rows: u16,
    data: &[u8],
    cuts: &[usize],
) -> Result<(), TestCaseError> {
    let whole = observe::<S>(cols, rows, &[data]).map_err(TestCaseError::fail)?;
    let mut points: Vec<usize> = cuts.iter().map(|cut| cut % (data.len() + 1)).collect();
    points.sort_unstable();
    let mut parts = Vec::new();
    let mut start = 0;
    for point in points {
        parts.push(&data[start..point]);
        start = point;
    }
    parts.push(&data[start..]);
    let split = observe::<S>(cols, rows, &parts).map_err(TestCaseError::fail)?;
    prop_assert_eq!(split, whole);
    Ok(())
}

/// Streams of VT fragments mixed with the sequences the marker scanner removes.
#[cfg(feature = "alacritty")]
fn marked_stream() -> impl Strategy<Value = Vec<u8>> {
    let marker = prop_oneof![
        8 => prop::sample::select(vec![
            "\x1b]133;A\x07", "\x1b]133;B\x1b\\", "\x1b]133;C;aid=7\x07", "\x1b]133;D;0\x07",
            "\x1b]133;D\x1b\\", "\x1b]7;file://host/tmp\x07", "\x1b]7711;00ff;P\x1b\\",
            "\x1b]7711;00ff;X;bHM\x07", "\x1b_Gf=100,a=T;AAAA\x1b\\", "\x1b_G\x1b\\",
        ])
        .prop_map(|sequence| sequence.as_bytes().to_vec()),
        3 => prop::sample::select(vec![
            "\x1b]133;", "\x1b]133;A", "\x1b]7;file://h", "\x1b]7711;00", "\x1b_G", "\x1b]133",
            "\x1b]133;A\x1b", "\x1b]7;x\x18", "\x1b_Ga\x1a",
        ])
        .prop_map(|sequence| sequence.as_bytes().to_vec()),
        1 => prop::sample::select(vec!["\x07", "\x1b\\", "\x1b[1m", "\x18", ""]).prop_map(|end| {
            let mut sequence = b"\x1b]133;D;".to_vec();
            sequence.extend(std::iter::repeat_n(b'9', 5000));
            sequence.extend_from_slice(end.as_bytes());
            sequence
        }),
    ];
    proptest::collection::vec(prop_oneof![3 => vt_fragment(), 2 => marker], 0..40)
        .prop_map(|parts| parts.concat())
}

/// Removing markers must not change what the emulator shows: a stream fed through the marker
/// scanner gives the same observation as the raw stream (`alacritty_terminal` ignores the
/// marker sequences, so the raw stream is the reference). This holds because the scanner puts
/// a CAN where it removed a sequence.
#[cfg(feature = "alacritty")]
fn check_scanner_is_transparent(
    cols: u16,
    rows: u16,
    data: &[u8],
    cuts: &[usize],
) -> Result<(), TestCaseError> {
    use crate::scanner::{Chunk, MarkerScanner};

    let raw =
        observe::<crate::AlacrittyScreen>(cols, rows, &[data]).map_err(TestCaseError::fail)?;
    let mut points: Vec<usize> = cuts.iter().map(|cut| cut % (data.len() + 1)).collect();
    points.push(data.len());
    points.sort_unstable();
    let mut scanner = MarkerScanner::default();
    let mut vt: Vec<Vec<u8>> = Vec::new();
    let mut start = 0;
    for point in points {
        for chunk in scanner.feed(&data[start..point]) {
            if let Chunk::Vt(bytes) = chunk {
                vt.push(bytes.to_vec());
            }
        }
        start = point;
    }
    vt.push(scanner.finish().vt);
    let parts: Vec<&[u8]> = vt.iter().map(Vec::as_slice).collect();
    let scanned =
        observe::<crate::AlacrittyScreen>(cols, rows, &parts).map_err(TestCaseError::fail)?;
    prop_assert_eq!(scanned, raw);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

/// A case a library is known to fail, and why.
pub(crate) type KnownGap = (&'static str, &'static str);

/// A conformance case: its name and its function for one library.
pub(crate) type Case = (&'static str, fn() -> CaseResult);

/// Asserts that `result` matches what is documented for the library.
pub(crate) fn check(name: &str, result: CaseResult, gaps: &[KnownGap]) {
    let gap = gaps.iter().find(|(case, _)| *case == name);
    match (result, gap) {
        (Ok(()), None) => {}
        (Err(error), Some((_, reason))) => eprintln!("KNOWN GAP {name}: {reason} [{error}]"),
        (Err(error), None) => panic!("conformance case `{name}` failed: {error}"),
        (Ok(()), Some(_)) => {
            panic!("conformance case `{name}` passes but is listed as a known gap: remove it")
        }
    }
}

/// Behaviour that differs between libraries without one answer being wrong. Recorded in the
/// spike report next to the pass/fail table; nothing is asserted.
pub(crate) fn probes<S: VtScreen>() -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    let mut reply = |name: &'static str, query: &str| {
        let answer = match fed::<S>(80, 24, query) {
            Ok(mut s) => format!("{:?}", replies(&mut s)),
            Err(error) => format!("error: {error}"),
        };
        out.push((name, answer));
    };
    reply("DA1 reply (CSI c)", "\x1b[c");
    reply("DA2 reply (CSI > c)", "\x1b[>c");
    reply("XTVERSION reply (CSI > q)", "\x1b[>q");
    reply("DECRQM 2027 grapheme clustering (CSI ? 2027 $ p)", "\x1b[?2027$p");
    reply("size in characters (CSI 18 t)", "\x1b[18t");
    reply("OSC 11 background colour query (filtered)", "\x1b]11;?\x07");

    // What the library itself does, before the adapter's rules (spec §5.3, §12.2).
    let raw = |query: &[u8]| match S::new(80, 24, ScreenOptions::default()) {
        Ok(mut s) => {
            s.feed_all(query);
            format!("{:?}", String::from_utf8_lossy(&s.take_replies()))
        }
        Err(error) => format!("error: {error}"),
    };
    out.push(("library reply to DECRQSS SGR before the filter", raw(b"\x1b[1m\x1bP$qm\x1b\\")));
    out.push(("library reply to XTGETTCAP TN before the filter", raw(b"\x1bP+q544e\x1b\\")));
    out.push((
        "library reply to OSC 4 query after a set, before the filter",
        raw(b"\x1b]4;1;rgb:12/34/56\x07\x1b]4;1;?\x07"),
    ));
    let ed2 = match S::new(10, 4, ScreenOptions::default()) {
        Ok(mut s) => {
            s.feed_all(b"r0\r\nr1\r\nr2\r\nr3\x1b[2J");
            format!("{} rows", s.take_scrolled_rows().rows.len())
        }
        Err(error) => format!("error: {error}"),
    };
    out.push(("rows the library moves to its scrollback on ED 2 (the adapter drops them)", ed2));

    for (name, text) in [
        ("cells of a ZWJ family emoji", "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}"),
        ("cells of U+2764 U+FE0F (emoji presentation)", "\u{2764}\u{fe0f}"),
        ("cells of a flag (two regional indicators)", "\u{1f1e9}\u{1f1ea}"),
        ("cells of U+00AD soft hyphen", "\u{ad}"),
    ] {
        if let Ok(s) = fed::<S>(20, 2, text) {
            out.push((name, pos(&s).1.to_string()));
        }
    }
    out
}

/// Prints the pass/fail table of a library (run with `--no-capture` to see it).
pub(crate) fn print_summary(library: &str, cases: &[Case], probes: &[(&str, String)]) {
    let mut passed = 0;
    println!("conformance summary for {library}");
    for (name, case) in cases {
        match case() {
            Ok(()) => {
                passed += 1;
                println!("  PASS  {name}");
            }
            Err(error) => println!("  FAIL  {name}: {error}"),
        }
    }
    println!("conformance result for {library}: {passed} of {} cases pass", cases.len());
    for (name, value) in probes {
        println!("  PROBE {name}: {value}");
    }
}

/// Calls `$callback!` with the given arguments followed by the names of all cases.
macro_rules! with_cases {
    ($callback:ident ! ($($args:tt)*)) => {
        $callback! {
            ($($args)*)
            fresh_screen,
            cursor_addressing,
            cursor_position_report,
            device_attributes,
            replies_that_are_answered,
            scroll_regions,
            origin_mode,
            origin_mode_cursor_report,
            erase_operations,
            erase_above_from_second_row,
            insert_mode,
            erase_display_clears_screen,
            autowrap_and_soft_wrap_flags,
            reflow_on_resize,
            reflow_keeps_rows_on_screen,
            reflow_keeps_logical_lines_across_output,
            wide_characters,
            wide_character_halves,
            utf8_split_across_feeds,
            combining_marks,
            emoji_zwj_width,
            sgr_16_colors,
            sgr_256_and_truecolor,
            sgr_attributes,
            sgr_colon_subparameters,
            alt_screen_1049,
            alt_screen_47_and_1047,
            synchronized_update,
            synchronized_update_holds_screen,
            screen_updates_carry_changed_rows,
            synchronized_update_query,
            input_mode_flags,
            mouse_modes,
            mouse_x10_mode,
            cursor_style,
            kitty_keyboard_flags,
            kitty_keyboard_per_screen_stack,
            kitty_keyboard_stack_overflow,
            tabs,
            save_and_restore_cursor,
            full_reset,
            resize_basics,
            output_lines_in_order,
            wrapped_line_leaves_as_one_line,
            erase_display_during_run,
            clear_scrollback_during_run,
            finish_run_outputs_the_screen,
            finish_run_clears_and_keeps_modes,
            finish_run_clears_protected_cells,
            finish_run_resets_origin_mode,
            finish_run_leaves_the_alternate_screen,
            finish_run_returns_to_the_main_display,
            eight_bit_erases_are_recorded,
            controls_inside_an_erase_keep_their_rows,
            erase_markers_follow_the_librarys_parameter_rules,
            deccolm_erase_is_marked,
            program_cannot_change_the_size,
            long_lines_are_output_in_parts,
            long_rows_are_output_in_parts,
            pending_output_is_bounded_by_bytes,
            no_line_lost_in_100k_lines,
            no_reply_to_title_report,
            no_reply_to_clipboard_read,
            no_reply_to_color_query_after_set,
            no_reply_to_decrqss,
            no_reply_to_xtgettcap,
            feed_is_bounded,
            bounded_combining_marks,
            oversized_osc_is_survivable,
            split_invariance,
        }
    };
}

/// Expands to one test per conformance case, a summary test, and the property test.
macro_rules! library_tests {
    (($screen:ty, $gaps:expr) $($case:ident),* $(,)?) => {
        use proptest::prelude::*;

        $(
            #[test]
            fn $case() {
                super::check(stringify!($case), super::$case::<$screen>(), $gaps);
            }
        )*

        #[test]
        fn summary() {
            super::print_summary(
                stringify!($screen),
                &[$((stringify!($case), super::$case::<$screen> as fn() -> super::CaseResult)),*],
                &super::probes::<$screen>(),
            );
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

            #[test]
            fn random_streams_are_safe_and_split_invariant(
                data in super::vt_stream(),
                cuts in proptest::collection::vec(any::<usize>(), 0..6),
                cols in 2u16..40,
                rows in 1u16..12,
            ) {
                super::check_random_stream::<$screen>(cols, rows, &data, &cuts)?;
            }
        }
    };
}

/// Cases `alacritty_terminal` 0.26 fails behind the adapter, with the reason.
#[cfg(feature = "alacritty")]
const ALACRITTY_GAPS: &[KnownGap] = &[
    (
        "emoji_zwj_width",
        "no grapheme clustering (mode 2027): every emoji of a ZWJ sequence takes its own two cells",
    ),
    (
        "origin_mode_cursor_report",
        "CPR reports the absolute row in origin mode; xterm reports it relative to the scroll region",
    ),
    (
        "reflow_keeps_rows_on_screen",
        "narrowing scrolls rows into the scrollback even when blank rows are free below the cursor",
    ),
    ("replies_that_are_answered", "XTVERSION (CSI > q) is not implemented"),
];

#[cfg(feature = "alacritty")]
mod alacritty {
    with_cases!(library_tests!(crate::AlacrittyScreen, super::ALACRITTY_GAPS));

    proptest! {
        #![proptest_config(ProptestConfig { cases: 600, ..ProptestConfig::default() })]

        #[test]
        fn scanner_does_not_change_the_screen(
            data in super::marked_stream(),
            cuts in proptest::collection::vec(any::<usize>(), 0..4),
            cols in 2u16..40,
            rows in 1u16..12,
        ) {
            super::check_scanner_is_transparent(cols, rows, &data, &cuts)?;
        }
    }

    /// Streams where a marker cuts an escape sequence or a character.
    #[test]
    fn scanner_cut_examples() {
        for stream in [
            &b"\x1b\x1b]133;A\x07c after"[..],
            b"\x1b[3\x1b]133;A\x071mtext",
            b"\xe4\xb8\x1b]133;A\x07\xad",
            b"\x1b]0;title\x1b]7;file://h/p\x07 rest",
            b"\x1bP$q\x1b_G\x1b\\m\x1b[6n",
        ] {
            for cols in [2, 3, 20] {
                super::check_scanner_is_transparent(cols, 4, stream, &[]).unwrap();
                super::check_scanner_is_transparent(cols, 4, stream, &[1, 2, 5, 9]).unwrap();
            }
        }
    }
}

/// Cases libghostty-vt 1.0.1 fails behind the adapter, with the reason.
#[cfg(feature = "ghostty")]
const GHOSTTY_GAPS: &[KnownGap] = &[(
    "mouse_modes",
    "modes 1000/1002/1003 are independent bits: resetting 1003 leaves 1002 on (xterm: off)",
)];

#[cfg(feature = "ghostty")]
mod ghostty {
    with_cases!(library_tests!(crate::GhosttyScreen, super::GHOSTTY_GAPS));

    /// The case the property test found on Linux arm64 (one terminal read a stale row after
    /// DECCOLM went to 132 columns and back): the same stream twice gives the same observation.
    #[test]
    fn a_size_round_trip_reads_the_same_twice() {
        let data: &[u8] = b"\n\x1b7\n\x1b]0;title\x07 a0a\r\n\x1b]2;t\x1b\\\x1b[? A\n\x1b[?25l\n\
            \x1b[?10 Aa0 A0 AA0 A00 A\n\n0 aaAa  0  aA   aaa Ae\xcc\x810aaAA0 00A0 0 a0aAA\
            \x1b[?40h\x1b[?3h  aA aA  0\x1b[? A";
        for _ in 0..8 {
            super::check_random_stream::<crate::GhosttyScreen>(2, 1, data, &[]).unwrap();
        }
    }

    /// Found by the property test on Windows: text in the same write as DECCOLM was printed at
    /// 132 columns before the backend put the size back, and differently when a split put the
    /// text into the next write.
    #[test]
    fn text_after_deccolm_does_not_depend_on_the_split() {
        let data: &[u8] = b"\n\r\n\x1b[?40h\x1b[?3h00a 0A0 AaAa A0 AAaa A0A0a00AAe\xcc\x81\n\t\n\
            \x1b7\x1b[2J\n\x00\x1b[?25l\x1b[?10A\r\n\x1b[?1lA0  0  A000A aAA A a\x1b[?1000laAAa a0\
            \x1b[?4lA0aaa 00  AAa\x1b[?10 A\n\n";
        for cut in [14, 15, 20] {
            super::check_random_stream::<crate::GhosttyScreen>(2, 1, data, &[cut]).unwrap();
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

        /// The visible rows the backend converts incrementally (only rows the library marks
        /// as changed) equal a full conversion after any stream.
        #[test]
        fn incremental_rows_equal_a_full_read(
            data in super::vt_stream(),
            cuts in proptest::collection::vec(any::<usize>(), 0..6),
            cols in 2u16..40,
            rows in 1u16..12,
        ) {
            use crate::screen::VtScreen;
            let mut screen = crate::GhosttyScreen::new(cols, rows, Default::default()).unwrap();
            let mut points: Vec<usize> = cuts.iter().map(|cut| cut % (data.len() + 1)).collect();
            points.push(data.len());
            points.sort_unstable();
            let mut start = 0;
            for point in points {
                screen.feed_all(&data[start..point]);
                start = point;
                let incremental: Vec<_> = (0..screen.size().1).map(|row| screen.row(row)).collect();
                prop_assert_eq!(incremental, screen.reread_rows());
            }
        }
    }
}
