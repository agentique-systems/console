//! The emulator adapter the session host uses (spec §5.2, §5.3, §5.5, §7.4, §12.2).
//!
//! [`Emulator`] wraps one emulator library behind [`VtScreen`] and turns what the library offers
//! into what the rest of Console needs, the same way for every library:
//!
//! * **Run output** (§5.3, §7.4 kind 2): rows leaving the top of the primary screen become
//!   immutable [`OutputLine`]s, soft-wrapped rows joined, with style runs. [`Emulator::finish_run`]
//!   appends the rows still on the screen (trailing blank rows trimmed) and clears it for the
//!   next run.
//! * **Clears** (§5.3): erase-display (ED 2) and clear-scrollback (ED 3) on the primary screen
//!   affect only the screen; lines already output remain, and an [`OutputEvent::Cleared`] marks
//!   the position. Rows a library would move into its scrollback because of ED 2 are not output.
//! * **Live screen** (§7.4 kind 3): [`Emulator::take_screen_update`] reports the rows that
//!   changed since the last update, the cursor, and the modes. While a synchronized update
//!   (DEC 2026) is open no update is produced; the caller ends it after its timeout with
//!   [`Emulator::end_synchronized_update`].
//! * **Replies** (§12.2): answers to queries pass through an allow-list filter (`replies.rs`).
//! * **Bounds** (§10.3): [`Emulator::feed`] stops when [`MAX_PENDING_ROWS`] rows of output wait,
//!   and a logical line longer than [`MAX_LINE_BYTES`] is split into parts.
//!
//! The adapter is sans-I/O and keeps no clock.

use std::mem;

use crate::replies::filter_replies;
use crate::screen::{
    CursorState, MAX_PENDING_ROWS, Modes, Row, ScreenError, ScreenOptions, StyleRun, VtScreen,
};

/// Longest logical line, in bytes of text, that [`Emulator`] outputs as one [`OutputLine`]. A
/// longer line is output in parts, each but the last with [`OutputLine::continues`] set.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Largest slice of input handed to the library in one call. Larger slices let a library
/// batch its own work; output is still bounded by [`MAX_PENDING_ROWS`].
const FEED_CHUNK: usize = 64 * 1024;

const ESC: u8 = 0x1b;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// One logical line of run output (spec §7.4 kind 2): the text of one or more screen rows that
/// were joined at their soft wraps.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OutputLine {
    /// Text of the line. Trailing blank cells of the last row are trimmed.
    pub text: String,
    /// Style runs covering `text` completely, in order (the rules of [`StyleRun`]).
    pub runs: Vec<StyleRun>,
    /// The line continues in the next [`OutputLine`]: it was longer than [`MAX_LINE_BYTES`],
    /// or a clear came before its last row left the screen.
    pub continues: bool,
}

impl OutputLine {
    /// Text and style of each run.
    pub fn styled(&self) -> impl Iterator<Item = (&str, crate::Style)> + '_ {
        self.runs.iter().map(|run| {
            let start = run.start as usize;
            (&self.text[start..start + run.len as usize], run.style)
        })
    }

    /// Number of cells the line covers.
    pub fn cells(&self) -> usize {
        self.runs.iter().map(|run| usize::from(run.cells)).sum()
    }

    fn append(&mut self, row: Row) {
        // The text of one line stays far below `u32::MAX` bytes (`MAX_LINE_BYTES`).
        let base = self.text.len() as u32;
        self.text.push_str(&row.text);
        self.runs
            .extend(row.runs.into_iter().map(|run| StyleRun { start: run.start + base, ..run }));
    }
}

/// One item of a run's output, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputEvent {
    /// A line that left the screen (or was on it when the run finished).
    Line(OutputLine),
    /// The program erased the display (ED 2) or cleared the scrollback (ED 3) here. Lines
    /// before it remain (spec §5.3, "cleared here").
    Cleared,
}

/// What changed on the visible screen since the last update (spec §7.4 kind 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenUpdate {
    /// Screen size as `(cols, rows)`.
    pub size: (u16, u16),
    /// Every row is included: the first update, or the size or the active screen changed.
    pub full: bool,
    /// Changed rows with their index from the top, in order.
    pub rows: Vec<(u16, Row)>,
    /// Cursor position and appearance.
    pub cursor: CursorState,
    /// Rendering and input modes, including whether the alternate screen is shown.
    pub modes: Modes,
}

/// What the last [`ScreenUpdate`] showed.
struct Published {
    size: (u16, u16),
    alt_screen: bool,
    rows: Vec<Row>,
    cursor: CursorState,
    modes: Modes,
}

/// Which erase a recognized `CSI Ps J` was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Erase {
    /// ED 2: erase the display.
    Display,
    /// ED 3: erase the scrollback.
    Scrollback,
}

/// State of [`EraseScanner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Ground,
    Escape,
    /// After `ESC` and an intermediate byte: the next byte other than an intermediate ends the
    /// sequence (`ESC ( [` designates a character set; the `[` does not start a CSI).
    EscapeIntermediate,
    /// In a CSI sequence: its single numeric parameter so far, or `None` once the sequence
    /// cannot be ED 2 or ED 3 any more (a prefix, a second parameter, an intermediate).
    Csi(Option<u32>),
}

/// Recognizes ED 2 and ED 3 (`CSI 2 J`, `CSI 3 J`) at their exact byte positions across feeds.
///
/// Libraries do not report these, so the adapter follows the DEC parser states that decide
/// whether `J` ends a CSI sequence: `ESC` starts an escape sequence from any state (also inside
/// strings), `[` after it starts a CSI, CAN and SUB cancel, other C0 controls inside a CSI are
/// executed without ending it. Nothing else of the stream is interpreted.
#[derive(Debug, Clone, Copy)]
struct EraseScanner {
    state: ScanState,
}

impl EraseScanner {
    fn new() -> Self {
        Self { state: ScanState::Ground }
    }

    /// Scans `bytes` up to and including the final byte of the first ED 2 or ED 3. Returns how
    /// many bytes it scanned and, if it stopped at an erase, which one and where in `bytes` its
    /// `ESC` is (0 when the sequence began in an earlier call).
    fn scan(&mut self, bytes: &[u8]) -> (usize, Option<(Erase, usize)>) {
        let mut index = 0;
        let mut start = 0;
        while index < bytes.len() {
            if self.state == ScanState::Ground {
                // In the ground state only ESC matters (CAN and SUB keep it).
                match memchr::memchr(ESC, &bytes[index..]) {
                    Some(offset) => index += offset,
                    None => return (bytes.len(), None),
                }
            }
            let byte = bytes[index];
            if byte == ESC {
                start = index;
            }
            index += 1;
            self.state = match (self.state, byte) {
                (_, ESC) => ScanState::Escape,
                (_, CAN | SUB) => ScanState::Ground,
                (ScanState::Escape, b'[') => ScanState::Csi(Some(0)),
                (ScanState::Escape | ScanState::EscapeIntermediate, 0x20..=0x2f) => {
                    ScanState::EscapeIntermediate
                }
                (ScanState::Escape | ScanState::EscapeIntermediate, _) => ScanState::Ground,
                (ScanState::Csi(param), b'0'..=b'9') => ScanState::Csi(param.and_then(|value| {
                    value.checked_mul(10).and_then(|v| v.checked_add(u32::from(byte - b'0')))
                })),
                (ScanState::Csi(param), b'J') => {
                    self.state = ScanState::Ground;
                    let erase = match param {
                        Some(2) => Some(Erase::Display),
                        Some(3) => Some(Erase::Scrollback),
                        _ => None,
                    };
                    if let Some(erase) = erase {
                        return (index, Some((erase, start)));
                    }
                    continue;
                }
                (ScanState::Csi(_), 0x20..=0x3f) => ScanState::Csi(None),
                (ScanState::Csi(_), 0x40..=0x7e) => ScanState::Ground,
                (ScanState::Csi(param), _) => ScanState::Csi(param),
                (ScanState::Ground, _) => ScanState::Ground,
            };
        }
        (bytes.len(), None)
    }
}

/// The emulator adapter: one library instance for one kernel session (spec §5.1), behind
/// Console's own types.
pub struct Emulator<S: VtScreen> {
    screen: S,
    erase: EraseScanner,
    /// The logical line whose rows are still arriving.
    open: Option<OutputLine>,
    events: Vec<OutputEvent>,
    /// Screen rows that entered `events` or `open` since the last [`Emulator::take_output`].
    pending_rows: usize,
    replies: Vec<u8>,
    published: Option<Published>,
}

impl<S: VtScreen> std::fmt::Debug for Emulator<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Emulator")
            .field("size", &self.screen.size())
            .field("events", &self.events.len())
            .finish_non_exhaustive()
    }
}

impl<S: VtScreen> Emulator<S> {
    /// Creates an emulator with a blank screen of `cols` by `rows` cells.
    pub fn new(cols: u16, rows: u16, options: ScreenOptions) -> Result<Self, ScreenError> {
        Ok(Self {
            screen: S::new(cols, rows, options)?,
            erase: EraseScanner::new(),
            open: None,
            events: Vec::new(),
            pending_rows: 0,
            replies: Vec::new(),
            published: None,
        })
    }

    /// Processes the next bytes of the program's output, in order, and returns how many were
    /// consumed. It stops early only when [`MAX_PENDING_ROWS`] screen rows of output wait to be
    /// taken; the caller takes them with [`take_output`](Self::take_output) and calls again with
    /// the rest (spec §6.5: the host stops reading the pseudoterminal instead of buffering).
    /// A call with non-empty input always consumes something.
    #[must_use = "bytes that were not consumed must be fed again after taking the output"]
    pub fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut consumed = 0;
        while consumed < bytes.len() {
            if consumed > 0 && self.pending_rows >= MAX_PENDING_ROWS {
                break;
            }
            let rest = &bytes[consumed..];
            let chunk = &rest[..rest.len().min(FEED_CHUNK)];
            let before = self.erase;
            let (scanned, erase) = self.erase.scan(chunk);
            let plain = erase.map_or(scanned, |(_, start)| start);
            // Everything before an erase goes to the library in one call; the library may stop
            // early when enough output waits.
            if plain > 0 {
                let used = self.screen.feed(&chunk[..plain]);
                self.collect(None);
                if used < plain {
                    // Scan only what the library consumed, so the scanner stays in step with it.
                    self.erase = before;
                    let _ = self.erase.scan(&chunk[..used]);
                    consumed += used;
                    continue;
                }
            }
            // An erase is fed on its own, so that its marker lands exactly between the rows
            // that left the screen before it and those that leave after it.
            if let Some((erase, start)) = erase {
                self.screen.feed_all(&chunk[start..scanned]);
                self.collect(Some(erase));
            }
            consumed += scanned;
        }
        consumed
    }

    /// Feeds all of `bytes`, however much output that produces. For tests and short writes.
    pub fn feed_all(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let used = self.feed(bytes);
            bytes = &bytes[used..];
        }
    }

    /// Takes the output produced since the last call, in order. A line whose last row is still
    /// on the screen is not part of it yet.
    pub fn take_output(&mut self) -> Vec<OutputEvent> {
        self.pending_rows = 0;
        mem::take(&mut self.events)
    }

    /// Takes the bytes to write back to the pseudoterminal: the allowed answers to the
    /// program's queries (spec §12.2).
    pub fn take_replies(&mut self) -> Vec<u8> {
        mem::take(&mut self.replies)
    }

    /// Ends the current run, or the current burst of output between runs (spec §5.3, §4.5
    /// rule 2), and returns its remaining output, complete.
    ///
    /// The rows still on the primary screen are output (trailing blank rows trimmed). Then the
    /// screen is cleared and the cursor homed, so the next run starts on a cleared screen and
    /// no row is output twice; terminal modes, the pen, and the keyboard stack persist. A
    /// sequence the program left unfinished is cancelled. When the alternate screen is shown,
    /// nothing of it is output and the primary screen is left as it is.
    pub fn finish_run(&mut self) -> Vec<OutputEvent> {
        let primary = !self.screen.modes().alt_screen;
        if primary {
            let (_, rows) = self.screen.size();
            let mut screen: Vec<Row> = (0..rows).map(|row| self.screen.row(row)).collect();
            while screen.last().is_some_and(|row| row.text.is_empty() && !row.wrapped) {
                screen.pop();
            }
            for row in screen {
                self.push_row(row);
            }
        }
        if let Some(line) = self.open.take() {
            self.events.push(OutputEvent::Line(line));
        }
        let output = self.take_output();
        // CAN cancels an unfinished sequence; ED 0 from the home position clears the screen
        // without moving anything into a scrollback.
        let reset: &[u8] = if primary { b"\x18\x1b[H\x1b[J" } else { b"\x18" };
        self.screen.feed_all(reset);
        self.erase = EraseScanner::new();
        drop(self.screen.take_scrolled_rows());
        let raw = self.screen.take_replies();
        filter_replies(&raw, &mut self.replies);
        output
    }

    /// The live screen's changes since the last update (spec §7.4 kind 3), or `None` when
    /// nothing changed or a synchronized update holds the screen (spec §5.3).
    pub fn take_screen_update(&mut self) -> Option<ScreenUpdate> {
        let modes = self.screen.modes();
        if modes.synchronized_update {
            return None;
        }
        let size = self.screen.size();
        let cursor = self.screen.cursor();
        let rows: Vec<Row> = (0..size.1).map(|row| self.screen.row(row)).collect();
        let full = self
            .published
            .as_ref()
            .is_none_or(|last| last.size != size || last.alt_screen != modes.alt_screen);
        let changed: Vec<(u16, Row)> = rows
            .iter()
            .enumerate()
            .filter(|(index, row)| {
                full || self.published.as_ref().is_some_and(|last| last.rows[*index] != **row)
            })
            // The index is below the screen height, a `u16`.
            .map(|(index, row)| (index as u16, row.clone()))
            .collect();
        let unchanged = !full
            && changed.is_empty()
            && self
                .published
                .as_ref()
                .is_some_and(|last| last.cursor == cursor && last.modes == modes);
        self.published =
            Some(Published { size, alt_screen: modes.alt_screen, rows, cursor, modes });
        (!unchanged).then_some(ScreenUpdate { size, full, rows: changed, cursor, modes })
    }

    /// Ends an open synchronized update (DEC 2026), for the caller's timeout (spec §5.3).
    pub fn end_synchronized_update(&mut self) {
        self.screen.end_synchronized_update();
    }

    /// Changes the screen size. Rows the change pushes off the top become output.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.screen.resize(cols, rows);
        self.collect(None);
    }

    /// Current size as `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        self.screen.size()
    }

    /// Cursor position and appearance.
    pub fn cursor(&self) -> CursorState {
        self.screen.cursor()
    }

    /// Current terminal modes: what input encoding and rendering need (spec §5.5).
    pub fn modes(&self) -> Modes {
        self.screen.modes()
    }

    /// Row `row` of the visible screen (0 is the top). Out-of-range rows are empty.
    pub fn row(&self, row: u16) -> Row {
        self.screen.row(row)
    }

    /// The library instance, for measurements and library-specific diagnostics.
    pub fn screen(&self) -> &S {
        &self.screen
    }

    /// The logical line whose last row has not left the screen yet (for tests).
    #[cfg(test)]
    pub(crate) fn open_line(&self) -> Option<&OutputLine> {
        self.open.as_ref()
    }

    /// Moves what the library produced for the last piece into the output and the replies.
    fn collect(&mut self, erase: Option<Erase>) {
        let scrolled = self.screen.take_scrolled_rows();
        // The alternate screen has no output, so an erase there marks nothing.
        let marked = erase.is_some() && !self.screen.modes().alt_screen;
        // Rows a library moves into its scrollback because of ED 2 were erased, not scrolled.
        if !(marked && erase == Some(Erase::Display)) {
            for row in scrolled.rows {
                self.push_row(row);
            }
        }
        if marked {
            if let Some(mut line) = self.open.take() {
                line.continues = true;
                self.events.push(OutputEvent::Line(line));
            }
            self.events.push(OutputEvent::Cleared);
        }
        let raw = self.screen.take_replies();
        if !raw.is_empty() {
            filter_replies(&raw, &mut self.replies);
        }
    }

    fn push_row(&mut self, row: Row) {
        self.pending_rows += 1;
        let wrapped = row.wrapped;
        if self.open.is_none() && !wrapped {
            // A line of one row: its text and runs move into the output as they are.
            let line = OutputLine { text: row.text, runs: row.runs, continues: false };
            self.events.push(OutputEvent::Line(line));
            return;
        }
        let line = self.open.get_or_insert_with(OutputLine::default);
        line.append(row);
        // A line is complete at its last row; a longer one than the limit is output in parts.
        let complete = !wrapped;
        if (complete || line.text.len() >= MAX_LINE_BYTES)
            && let Some(mut line) = self.open.take()
        {
            line.continues = !complete;
            self.events.push(OutputEvent::Line(line));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_all(parts: &[&[u8]]) -> Vec<(usize, Erase)> {
        let mut scanner = EraseScanner::new();
        let mut found = Vec::new();
        let mut offset = 0;
        for part in parts {
            let mut at = 0;
            while at < part.len() {
                let (used, erase) = scanner.scan(&part[at..]);
                if let Some((erase, start)) = erase {
                    found.push((offset + at + used, erase));
                    assert!(start < used, "the sequence starts inside the scanned bytes");
                }
                at += used;
            }
            offset += part.len();
        }
        found
    }

    #[test]
    fn erases_are_found_at_their_final_byte() {
        let stream = b"a\x1b[2Jb\x1b[3Jc\x1b[J\x1b[1J\x1b[?2J\x1b[2;3J\x1b[02J";
        let expected =
            vec![(5, Erase::Display), (10, Erase::Scrollback), (stream.len(), Erase::Display)];
        assert_eq!(scan_all(&[stream]), expected);
        for cut in 0..=stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(scan_all(&[a, b]), expected, "cut at {cut}");
        }
    }

    #[test]
    fn cancelled_or_interrupted_sequences_are_not_erases() {
        assert!(scan_all(&[b"\x1b[2\x18J\x1b[3\x1aJ\x1b[2 J\x1b[>2J"]).is_empty());
        // C0 controls inside a CSI are executed and do not end it.
        assert_eq!(scan_all(&[b"\x1b[2\nJ"]), vec![(5, Erase::Display)]);
        // ESC restarts: the first CSI is abandoned.
        assert_eq!(scan_all(&[b"\x1b[5\x1b[3J"]), vec![(7, Erase::Scrollback)]);
        // Inside a string, ESC still starts an escape sequence (DEC parser).
        assert_eq!(scan_all(&[b"\x1b]0;x\x1b[2J"]), vec![(9, Erase::Display)]);
        // A parameter that overflows is not 2 or 3.
        assert!(scan_all(&[b"\x1b[4294967298J"]).is_empty());
        // `[` after an intermediate ends an escape sequence; it does not start a CSI.
        assert!(scan_all(&[b"\x1b([2J", b"\x1b (", b"[3J"]).is_empty());
    }
}
