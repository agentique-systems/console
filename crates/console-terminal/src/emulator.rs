//! The emulator adapter the session host uses (spec §5.2, §5.3, §5.5, §7.4, §12.2).
//!
//! [`Emulator`] wraps one emulator library behind [`VtScreen`] and turns what the library offers
//! into what the rest of Console needs, the same way for every library:
//!
//! * **Run output** (§5.3, §7.4 kind 2): rows leaving the top of the primary screen become
//!   immutable [`OutputLine`]s, soft-wrapped rows joined, with style runs. [`Emulator::finish_run`]
//!   appends the rows still on the screen (trailing blank rows trimmed) and clears it for the
//!   next run, whatever the program left set (§4.5 rule 1: nothing of one run reaches the next).
//! * **Clears** (§5.3): erase-display (ED 2) and clear-scrollback (ED 3) on the primary screen
//!   affect only the screen; lines already output remain, and an [`OutputEvent::Cleared`] marks
//!   the position. Rows a library would move into its scrollback because of ED 2 are not output.
//! * **Live screen** (§7.4 kind 3): [`Emulator::take_screen_update`] reports the rows that
//!   changed since the last update, the cursor, and the modes. While a synchronized update
//!   (DEC 2026) is open no update is produced; the caller ends it after its timeout with
//!   [`Emulator::end_synchronized_update`].
//! * **Replies** (§12.2): answers to queries pass through an allow-list filter (`replies.rs`).
//! * **Bounds** (§10.3): [`Emulator::feed`] stops when [`MAX_PENDING_ROWS`] rows or
//!   [`MAX_PENDING_BYTES`] bytes of output wait, and a logical line longer than
//!   [`MAX_LINE_BYTES`] is split into parts of at most that size. An OSC string longer than
//!   [`MAX_OSC_BYTES`] (§12.2) is cut, whichever introducer started it: the library gets a CAN
//!   in place of the rest, which is dropped.
//!
//! The adapter is sans-I/O and keeps no clock.

use std::mem;

use crate::parse::{BEL, CAN, ESC, Follower, ParserDialect, SUB, Step};
use crate::replies::filter_replies;
use crate::screen::{
    CursorState, MAX_PENDING_BYTES, MAX_PENDING_ROWS, Modes, MouseEncoding, MouseTracking, Row,
    ScreenError, ScreenOptions, StyleRun, VtScreen,
};

/// Longest logical line, in bytes of text, that [`Emulator`] outputs as one [`OutputLine`]. A
/// longer line is output in parts of at most this size, each but the last with
/// [`OutputLine::continues`] set. A part ends at a cluster boundary.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Longest OSC string the library is given, in bytes after its introducer (`ESC ]`, or 0x9D
/// where 8-bit controls act): spec §12.2's limit for OSC strings. The rest of a longer one is
/// dropped up to the byte that ends it, and the library gets a CAN in its place, so it never
/// holds more of one string than this (libghostty-vt would otherwise keep up to 8 MiB of some).
pub const MAX_OSC_BYTES: usize = 1 << 20;

/// Largest slice of input handed to the library in one call. Larger slices let a library
/// batch its own work; output is still bounded by [`MAX_PENDING_ROWS`].
const FEED_CHUNK: usize = 64 * 1024;

/// Leaves the alternate screen the way a program's own exit does (DECRST 1049; the one form
/// both libraries know).
const LEAVE_ALT_SCREEN: &[u8] = b"\x1b[?1049l";

/// Clears the primary screen for the next run. First it resets what an erase or the next run's
/// text depends on, none of which §5.3 lists among the state that persists: protection (DECSCA
/// 1 then 0, so that ED no longer spares cells protected with SPA), origin mode, the left and
/// right margins (DECLRMM off), the scroll region, and the active display (DECSASD 0: with the
/// status line active, libghostty-vt discards printed text). Then it homes the cursor and erases
/// from there (ED 0, which moves nothing into a scrollback). The pen persists (§5.3), so cells an
/// erase leaves keep the pen's background colour.
const CLEAR_SCREEN: &[u8] = b"\x1b[1\"q\x1b[0\"q\x1b[?6l\x1b[?69l\x1b[r\x1b[0$}\x1b[H\x1b[J";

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

    /// Splits off the front of the line: at most `max` bytes (`max` > 0), ending at a cluster
    /// boundary. A run of one-`char` clusters is split between two of them; a run that is one
    /// cluster of several `char`s goes to the rest whole, unless it comes first.
    fn split_front(&mut self, max: usize) -> OutputLine {
        let mut cut = 0;
        let mut front = Vec::new();
        let mut rest: Vec<StyleRun> = Vec::new();
        for run in mem::take(&mut self.runs) {
            let (start, end) = (run.start as usize, (run.start + run.len) as usize);
            if !rest.is_empty() || start >= max {
                rest.push(run);
                continue;
            }
            if end <= max {
                front.push(run);
                cut = end;
                continue;
            }
            // The run crosses the limit. Every cluster of it covers `per` cells.
            let per = if run.wide { 2 } else { 1 };
            if self.text[start..end].chars().count() * per == usize::from(run.cells) {
                let mut at = max;
                while !self.text.is_char_boundary(at) {
                    at -= 1;
                }
                if at > start {
                    // A run covers at most a row's cells, a `u16`.
                    let cells = (self.text[start..at].chars().count() * per) as u16;
                    front.push(StyleRun { len: (at - start) as u32, cells, ..run });
                    let len = (end - at) as u32;
                    rest.push(StyleRun { start: at as u32, len, cells: run.cells - cells, ..run });
                    cut = at;
                    continue;
                }
            }
            rest.push(run);
        }
        if cut == 0 && !rest.is_empty() {
            // One cluster longer than the limit: it is a part of its own.
            let run = rest.remove(0);
            cut = (run.start + run.len) as usize;
            front.push(run);
        }
        let tail = self.text.split_off(cut);
        let text = mem::replace(&mut self.text, tail);
        // `cut` is at most the length of the line's text.
        self.runs =
            rest.into_iter().map(|run| StyleRun { start: run.start - cut as u32, ..run }).collect();
        OutputLine { text, runs: front, continues: true }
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

/// The key-encoding modes the library does not keep, followed by the adapter at their exact
/// byte positions (spec §5.5): xterm `modifyOtherKeys` (XTMODKEYS `CSI > 4 ; Pv m`, reset by
/// `CSI > 4 n`, `CSI > m`, and RIS) and ConPTY's win32-input-mode (`CSI ? 9001 h`/`l`, which
/// the pinned console host writes when it starts and when it closes, ADR-105). Saving and
/// restoring private modes (`CSI ? … s`/`r`) does not cover win32-input-mode, and RIS leaves it
/// as it is: it is the console host's request, not the program's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct KeyModes {
    modify_other_keys: u8,
    win32_input: bool,
}

impl KeyModes {
    fn follow(&mut self, step: Step) {
        match step {
            Step::Csi(csi) => {
                if let Some(level) = csi.modify_other_keys() {
                    self.modify_other_keys = u8::try_from(level).unwrap_or(u8::MAX);
                }
                if csi.private_mode() && csi.win32_input && csi.last != b'r' {
                    self.win32_input = csi.last == b'h';
                }
            }
            // RIS: every xterm resource returns to its initial value.
            Step::Esc(b'c') => self.modify_other_keys = 0,
            _ => {}
        }
    }

    fn apply(self, modes: &mut Modes) {
        modes.modify_other_keys = self.modify_other_keys;
        modes.win32_input = self.win32_input;
    }
}

/// Where [`EraseScanner::scan`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// After the final byte of an erase: which one, and where in the scanned bytes its sequence
    /// started (0 when it began in an earlier call).
    Erase(Erase, usize),
    /// An OSC string reached [`MAX_OSC_BYTES`]: the library gets a CAN here, and the rest of
    /// the string is dropped ([`EraseScanner::drop_rest`]).
    Cut,
}

/// The first byte that ends OSC data: `ESC` (and with it ST), BEL, CAN, SUB. One vectorised
/// search for the first three, then one for SUB only in the bytes before what it found (OSC
/// data such as a long hyperlink or an OSC 52 payload is scanned a word at a time, not a byte).
fn osc_end(bytes: &[u8]) -> Option<usize> {
    let first = memchr::memchr3(ESC, BEL, CAN, bytes);
    let before = &bytes[..first.unwrap_or(bytes.len())];
    memchr::memchr(SUB, before).or(first)
}

/// Recognizes ED 2 and ED 3 (`CSI 2 J`, `CSI 3 J`) at their exact byte positions across feeds,
/// follows the [`KeyModes`] on the way, and finds OSC strings longer than [`MAX_OSC_BYTES`]
/// (spec §12.2).
///
/// Libraries do not report these, so the adapter follows the library's parser state
/// (`parse.rs`): escape sequences start anywhere, CAN and SUB cancel, C0 controls inside a
/// control sequence are executed without ending it, and 8-bit C1 controls act inside sequences
/// when the library honours them (0x9D starts an OSC there), and `CSI … J` is read with the
/// library's parameter rules ([`VtScreen::PARSER`]).
#[derive(Debug, Clone, Copy)]
struct EraseScanner {
    parse: Follower,
    dialect: ParserDialect,
    keys: KeyModes,
    /// Bytes of the OSC string being read, after its introducer.
    osc_len: usize,
    /// The rest of a cut OSC string is being dropped.
    dropping: bool,
}

impl EraseScanner {
    fn new(dialect: ParserDialect) -> Self {
        Self {
            parse: Follower::new(dialect),
            dialect,
            keys: KeyModes::default(),
            osc_len: 0,
            dropping: false,
        }
    }

    /// The parser back in the ground state; the key modes persist (spec §5.3).
    fn restart(&mut self) {
        self.parse = Follower::new(self.dialect);
        self.dropping = false;
    }

    /// Scans `bytes` up to and including the final byte of the first ED 2 or ED 3, or up to the
    /// byte at which an OSC string would grow beyond [`MAX_OSC_BYTES`]. Returns how many bytes
    /// it scanned and where it stopped, if it did. Not called while [`EraseScanner::dropping`].
    fn scan(&mut self, bytes: &[u8]) -> (usize, Option<Stop>) {
        let mut index = 0;
        let mut start = 0;
        while index < bytes.len() {
            if self.parse.in_osc() {
                // OSC data up to the byte that can end it.
                let rest = &bytes[index..];
                let data = osc_end(rest).unwrap_or(rest.len());
                let room = MAX_OSC_BYTES - self.osc_len;
                if data > room {
                    return (index + room, Some(Stop::Cut));
                }
                self.osc_len += data;
                index += data;
                if index == bytes.len() {
                    break;
                }
            } else if self.parse.passive() {
                // Text or other string payload: only ESC can start an erase or an OSC (CAN,
                // SUB, and BEL lead to a state that is the same as far as these go).
                match memchr::memchr(ESC, &bytes[index..]) {
                    Some(offset) => index += offset,
                    None => return (bytes.len(), None),
                }
            }
            let byte = bytes[index];
            index += 1;
            let step = self.parse.step(byte);
            self.keys.follow(step);
            if self.parse.in_osc() {
                // An OSC string starts here: the byte that ended the last one never leaves the
                // follower in OSC data.
                self.osc_len = 0;
            }
            match step {
                Step::Started => start = index - 1,
                Step::Csi(csi) => {
                    let erase = match csi.erase_display(self.dialect) {
                        Some(2) => Erase::Display,
                        Some(3) => Erase::Scrollback,
                        _ => continue,
                    };
                    return (index, Some(Stop::Erase(erase, start)));
                }
                _ => {}
            }
        }
        (bytes.len(), None)
    }

    /// The OSC string being read is cut where [`EraseScanner::scan`] stopped: the CAN the
    /// library gets in its place is followed, and the rest of the string is dropped from here.
    fn cut(&mut self) {
        self.parse.step(CAN);
        self.dropping = true;
    }

    /// Drops the rest of a cut OSC string from the start of `bytes`: up to an `ESC` (which
    /// starts the next sequence, as it would have ended the string), or through BEL, CAN, or
    /// SUB. Returns how many bytes it dropped.
    fn drop_rest(&mut self, bytes: &[u8]) -> usize {
        match osc_end(bytes) {
            None => bytes.len(),
            Some(at) => {
                self.dropping = false;
                if bytes[at] == ESC { at } else { at + 1 }
            }
        }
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
    /// Bytes of those rows ([`Row::output_bytes`]).
    pending_bytes: usize,
    replies: Vec<u8>,
    published: Option<Published>,
    /// Tests: how often the clear after a run needed the full-reset fallback.
    #[cfg(test)]
    hard_resets: usize,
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
        Ok(Self::with_screen(S::new(cols, rows, options)?))
    }

    /// An emulator over a library instance made elsewhere (tests measure the library's
    /// allocations through one).
    pub(crate) fn with_screen(screen: S) -> Self {
        Self {
            screen,
            erase: EraseScanner::new(S::PARSER),
            open: None,
            events: Vec::new(),
            pending_rows: 0,
            pending_bytes: 0,
            replies: Vec::new(),
            published: None,
            #[cfg(test)]
            hard_resets: 0,
        }
    }

    /// Processes the next bytes of the program's output, in order, and returns how many were
    /// consumed. It stops early only when [`MAX_PENDING_ROWS`] screen rows or
    /// [`MAX_PENDING_BYTES`] bytes of output wait to be taken; the caller takes them with
    /// [`take_output`](Self::take_output) and calls again with the rest (spec §6.5: the host
    /// stops reading the pseudoterminal instead of buffering). A call with non-empty input
    /// always consumes something. Beyond the bounds, one call adds at most what one call of the
    /// library adds ([`VtScreen::feed`]). The dropped rest of an OSC string longer than
    /// [`MAX_OSC_BYTES`] counts as consumed.
    #[must_use = "bytes that were not consumed must be fed again after taking the output"]
    pub fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut consumed = 0;
        while consumed < bytes.len() {
            if consumed > 0
                && (self.pending_rows >= MAX_PENDING_ROWS
                    || self.pending_bytes >= MAX_PENDING_BYTES)
            {
                break;
            }
            let rest = &bytes[consumed..];
            if self.erase.dropping {
                consumed += self.erase.drop_rest(rest);
                continue;
            }
            let chunk = &rest[..rest.len().min(FEED_CHUNK)];
            let before = self.erase;
            let (scanned, stop) = self.erase.scan(chunk);
            let plain = match stop {
                Some(Stop::Erase(_, start)) => start,
                _ => scanned,
            };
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
            // that left the screen before it and those that leave after it. Its final byte goes
            // alone: control characters inside the sequence (a line feed) act before the erase,
            // and the rows they scroll are output, not dropped with the erased ones.
            match stop {
                Some(Stop::Erase(erase, start)) => {
                    self.screen.feed_all(&chunk[start..scanned - 1]);
                    self.collect(None);
                    self.screen.feed_all(&chunk[scanned - 1..scanned]);
                    self.collect(Some(erase));
                }
                // Spec §12.2: the library holds no more of one OSC string than the limit.
                Some(Stop::Cut) => {
                    self.screen.feed_all(&[CAN]);
                    self.erase.cut();
                    self.collect(None);
                }
                None => {}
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
        self.pending_bytes = 0;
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
    /// A sequence the program left unfinished is cancelled, and a run that ends on the
    /// alternate screen leaves it the way the program's own exit would have. The rows on the
    /// primary screen are output (trailing blank rows trimmed); nothing of the alternate screen
    /// is. Then the screen is cleared and the cursor homed, whatever the program left set
    /// (protected cells, origin mode, margins), so that the next run starts on a blank screen
    /// and nothing of this run reaches it; terminal modes, the pen, character sets, and the
    /// keyboard stack persist.
    pub fn finish_run(&mut self) -> Vec<OutputEvent> {
        // CAN first, so that nothing fed below becomes part of an unfinished sequence.
        self.screen.feed_all(&[CAN]);
        if self.screen.modes().alt_screen {
            self.screen.feed_all(LEAVE_ALT_SCREEN);
        }
        self.collect(None);
        if !self.screen.modes().alt_screen {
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
        self.clear_screen();
        self.erase.restart();
        drop(self.screen.take_scrolled_rows());
        let raw = self.screen.take_replies();
        filter_replies(&raw, &mut self.replies);
        output
    }

    /// Clears the primary screen and homes the cursor ([`CLEAR_SCREEN`]), then checks that the
    /// screen is blank: no visible character, the cursor home, the primary screen shown.
    fn clear_screen(&mut self) {
        self.screen.feed_all(CLEAR_SCREEN);
        if self.screen_is_blank() {
            return;
        }
        // Not reached with either library (the conformance suite checks every stream for it):
        // a full reset clears the screen, and the modes Console tracks are set again. The pen,
        // the character sets, and the depth of the keyboard stack are lost in that case.
        let modes = self.screen.modes();
        self.screen.feed_all(b"\x1bc");
        self.screen.feed_all(&mode_sequences(&modes));
        #[cfg(test)]
        {
            self.hard_resets += 1;
        }
    }

    /// No visible character on the screen (cells that only show the pen's background, as an
    /// erase leaves them, are blank), the cursor home, and the primary screen shown.
    fn screen_is_blank(&self) -> bool {
        let cursor = self.screen.cursor();
        let (_, rows) = self.screen.size();
        !self.screen.modes().alt_screen
            && (cursor.row, cursor.col) == (0, 0)
            && (0..rows).all(|row| self.screen.row(row).text.bytes().all(|byte| byte == b' '))
    }

    /// How often the clear after a run needed the full-reset fallback (for tests).
    #[cfg(test)]
    pub(crate) fn hard_resets(&self) -> usize {
        self.hard_resets
    }

    /// The live screen's changes since the last update (spec §7.4 kind 3), or `None` when
    /// nothing changed or a synchronized update holds the screen (spec §5.3).
    pub fn take_screen_update(&mut self) -> Option<ScreenUpdate> {
        let modes = self.modes();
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

    /// Current terminal modes: what input encoding ([`crate::input`]) and rendering need (spec
    /// §5.5), as of the last byte fed. The library's modes, plus `modifyOtherKeys` and
    /// win32-input-mode, which the adapter follows itself. A transport's own requests count
    /// like a program's: the pinned ConPTY's start-up sequence (`CSI ? 1004 h`,
    /// `CSI ? 9001 h`), fed before any output, turns on focus reports and win32-input-mode,
    /// and its `CSI c` is answered (ADR-105, ADR-111); it prints nothing.
    pub fn modes(&self) -> Modes {
        let mut modes = self.screen.modes();
        self.erase.keys.apply(&mut modes);
        modes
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
        // An erase the library did by itself (DECCOLM) is marked like ED 2. The alternate
        // screen has no output, so an erase there marks nothing.
        let erased = self.screen.take_display_erased();
        let marked = (erase.is_some() || erased) && !self.screen.modes().alt_screen;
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
        self.pending_bytes += row.output_bytes();
        let complete = !row.wrapped;
        if self.open.is_none() && complete && row.text.len() <= MAX_LINE_BYTES {
            // A line of one row: its text and runs move into the output as they are.
            let line = OutputLine { text: row.text, runs: row.runs, continues: false };
            self.events.push(OutputEvent::Line(line));
            return;
        }
        let line = self.open.get_or_insert_with(OutputLine::default);
        line.append(row);
        // A line longer than the limit leaves in parts, each as soon as it is full.
        while line.text.len() > MAX_LINE_BYTES {
            let part = line.split_front(MAX_LINE_BYTES);
            self.events.push(OutputEvent::Line(part));
        }
        if complete && let Some(line) = self.open.take() {
            self.events.push(OutputEvent::Line(line));
        }
    }
}

/// The sequences that set the modes Console tracks again after a full reset.
fn mode_sequences(modes: &Modes) -> Vec<u8> {
    let mut on: Vec<u16> = Vec::new();
    if modes.bracketed_paste {
        on.push(2004);
    }
    match modes.mouse_tracking {
        MouseTracking::Off => {}
        MouseTracking::X10 => on.push(9),
        MouseTracking::Click => on.push(1000),
        MouseTracking::Drag => on.push(1002),
        MouseTracking::Motion => on.push(1003),
    }
    match modes.mouse_encoding {
        MouseEncoding::Legacy => {}
        MouseEncoding::Utf8 => on.push(1005),
        MouseEncoding::Sgr => on.push(1006),
    }
    if modes.focus_events {
        on.push(1004);
    }
    if modes.app_cursor {
        on.push(1);
    }
    if modes.backarrow_sends_bs {
        on.push(67);
    }
    let mut out: Vec<u8> =
        on.iter().flat_map(|mode| format!("\x1b[?{mode}h").into_bytes()).collect();
    if modes.app_keypad {
        out.extend_from_slice(b"\x1b=");
    }
    out.extend_from_slice(if modes.alternate_scroll { b"\x1b[?1007h" } else { b"\x1b[?1007l" });
    if modes.kitty_keyboard != 0 {
        out.extend_from_slice(format!("\x1b[>{}u", modes.kitty_keyboard).as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_end_finds_the_first_of_its_four_bytes() {
        let naive = |bytes: &[u8]| bytes.iter().position(|&b| matches!(b, ESC | BEL | CAN | SUB));
        let enders = [ESC, BEL, CAN, SUB];
        for len in 0..80 {
            let mut bytes: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
            assert_eq!(osc_end(&bytes), None, "{len}");
            for at in 0..len {
                for &first in &enders {
                    bytes[at] = first;
                    assert_eq!(osc_end(&bytes), Some(at), "{first:#x} at {at} of {len}");
                    for later in at + 1..len.min(at + 8) {
                        for &second in &enders {
                            let kept = bytes[later];
                            bytes[later] = second;
                            assert_eq!(osc_end(&bytes), naive(&bytes));
                            bytes[later] = kept;
                        }
                    }
                    bytes[at] = b'a' + (at % 26) as u8;
                }
            }
        }
    }

    fn scan_all(parts: &[&[u8]]) -> Vec<(usize, Erase)> {
        scan_all_with(ParserDialect::Ghostty, parts)
    }

    fn scan_all_with(dialect: ParserDialect, parts: &[&[u8]]) -> Vec<(usize, Erase)> {
        let mut scanner = EraseScanner::new(dialect);
        let mut found = Vec::new();
        let mut offset = 0;
        for part in parts {
            let mut at = 0;
            while at < part.len() {
                let (used, stop) = scanner.scan(&part[at..]);
                if let Some(Stop::Erase(erase, start)) = stop {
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
        let stream = b"a\x1b[2Jb\x1b[3Jc\x1b[J\x1b[1J\x1b[>2J\x1b[2;3J\x1b[02J";
        let expected =
            vec![(5, Erase::Display), (10, Erase::Scrollback), (stream.len(), Erase::Display)];
        assert_eq!(scan_all(&[stream]), expected);
        for cut in 0..=stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(scan_all(&[a, b]), expected, "cut at {cut}");
        }
        // The dialects' parameter rules: libghostty-vt reads `CSI ? Ps J` and one parameter;
        // vte reads the first parameter and no `?`.
        let rules = b"\x1b[3;J\x1b[?2J\x1b[3;5J\x1b[2:J";
        let ghostty = vec![(5, Erase::Scrollback), (10, Erase::Display)];
        let vte = vec![(5, Erase::Scrollback), (16, Erase::Scrollback), (21, Erase::Display)];
        assert_eq!(scan_all_with(ParserDialect::Ghostty, &[rules]), ghostty);
        assert_eq!(scan_all_with(ParserDialect::Vte, &[rules]), vte);
    }

    #[test]
    fn cancelled_or_interrupted_sequences_are_not_erases() {
        assert!(scan_all(&[b"\x1b[2\x18J\x1b[3\x1aJ\x1b[2 J\x1b[>2J\x1b[;3J"]).is_empty());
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

    #[test]
    fn eight_bit_introducers_count_where_the_library_honours_them() {
        let stream = b"a\x1b\x9b3Jb\x1b[1\x9b2Jc\x9b2J\x1b]0;\x9b2J\x07\x1b_G\x9b3J";
        let expected = vec![(5, Erase::Scrollback), (12, Erase::Display), (30, Erase::Scrollback)];
        assert_eq!(scan_all(&[stream]), expected);
        for cut in 0..=stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(scan_all(&[a, b]), expected, "cut at {cut}");
        }
        // A library that ignores 8-bit controls sees none of these erases.
        assert!(scan_all_with(ParserDialect::Vte, &[stream]).is_empty());
    }

    fn run(start: u32, text: &str, cells: u16, wide: bool) -> StyleRun {
        // Test texts are short.
        StyleRun { start, len: text.len() as u32, cells, wide, style: crate::Style::default() }
    }

    #[test]
    fn long_lines_split_at_cluster_boundaries() {
        // "abé" (one-char clusters), "中中" (wide), "e" with a combining mark (one cluster).
        let line = OutputLine {
            text: "abé中中e\u{301}".to_owned(),
            runs: vec![
                run(0, "abé", 3, false),
                run(4, "中中", 4, true),
                run(10, "e\u{301}", 1, false),
            ],
            continues: false,
        };
        for (max, front, cells) in [
            (3, "ab", 2),
            (4, "abé", 3),
            (7, "abé中", 5),
            (9, "abé中", 5),
            (11, "abé中中", 7),
            (12, "abé中中", 7),
        ] {
            let mut rest = line.clone();
            let part = rest.split_front(max);
            assert_eq!(
                (part.text.as_str(), part.cells(), part.continues),
                (front, cells, true),
                "{max}"
            );
            assert_eq!(part.text.clone() + &rest.text, line.text, "{max}");
            assert_eq!(part.cells() + rest.cells(), line.cells(), "{max}");
            for piece in [&part, &rest] {
                let mut end = 0;
                for run in &piece.runs {
                    assert_eq!(run.start as usize, end, "{max}: runs are contiguous");
                    end += run.len as usize;
                }
                assert_eq!(end, piece.text.len(), "{max}: runs cover the text");
            }
        }
        // A cluster longer than the limit is a part of its own.
        let mut cluster = OutputLine {
            text: "e\u{301}".to_owned(),
            runs: vec![run(0, "e\u{301}", 1, false)],
            continues: false,
        };
        assert_eq!(cluster.split_front(2).text, "e\u{301}");
        assert!(cluster.text.is_empty() && cluster.runs.is_empty());
    }

    /// A library that ignores ED 0, to exercise the fallback of the clear after a run.
    struct NoErase(crate::DefaultScreen);

    impl VtScreen for NoErase {
        const PARSER: ParserDialect = <crate::DefaultScreen as VtScreen>::PARSER;

        fn new(cols: u16, rows: u16, options: ScreenOptions) -> Result<Self, ScreenError> {
            Ok(Self(crate::DefaultScreen::new(cols, rows, options)?))
        }

        fn feed(&mut self, bytes: &[u8]) -> usize {
            let mut rest = bytes;
            while let Some(at) = rest.windows(3).position(|window| window == b"\x1b[J") {
                self.0.feed_all(&rest[..at]);
                rest = &rest[at + 3..];
            }
            self.0.feed_all(rest);
            bytes.len()
        }

        fn resize(&mut self, cols: u16, rows: u16) {
            self.0.resize(cols, rows);
        }

        fn size(&self) -> (u16, u16) {
            self.0.size()
        }

        fn cursor(&self) -> CursorState {
            self.0.cursor()
        }

        fn modes(&self) -> Modes {
            self.0.modes()
        }

        fn row(&self, row: u16) -> Row {
            self.0.row(row)
        }

        fn take_scrolled_rows(&mut self) -> crate::Scrolled {
            self.0.take_scrolled_rows()
        }

        fn take_replies(&mut self) -> Vec<u8> {
            self.0.take_replies()
        }

        fn end_synchronized_update(&mut self) {
            self.0.end_synchronized_update();
        }
    }

    fn emulator() -> crate::DefaultEmulator {
        crate::DefaultEmulator::new(20, 4, ScreenOptions::default()).unwrap()
    }

    /// The default library, keeping every byte it was given.
    struct Recording(crate::DefaultScreen, Vec<u8>);

    impl VtScreen for Recording {
        const PARSER: ParserDialect = <crate::DefaultScreen as VtScreen>::PARSER;

        fn new(cols: u16, rows: u16, options: ScreenOptions) -> Result<Self, ScreenError> {
            Ok(Self(crate::DefaultScreen::new(cols, rows, options)?, Vec::new()))
        }

        fn feed(&mut self, bytes: &[u8]) -> usize {
            let used = self.0.feed(bytes);
            self.1.extend_from_slice(&bytes[..used]);
            used
        }

        fn resize(&mut self, cols: u16, rows: u16) {
            self.0.resize(cols, rows);
        }

        fn size(&self) -> (u16, u16) {
            self.0.size()
        }

        fn cursor(&self) -> CursorState {
            self.0.cursor()
        }

        fn modes(&self) -> Modes {
            self.0.modes()
        }

        fn row(&self, row: u16) -> Row {
            self.0.row(row)
        }

        fn take_scrolled_rows(&mut self) -> crate::Scrolled {
            self.0.take_scrolled_rows()
        }

        fn take_replies(&mut self) -> Vec<u8> {
            self.0.take_replies()
        }

        fn end_synchronized_update(&mut self) {
            self.0.end_synchronized_update();
        }
    }

    /// Where two byte strings first differ, for a readable failure.
    fn first_difference(got: &[u8], expected: &[u8]) -> Option<usize> {
        (0..got.len().max(expected.len())).find(|&at| got.get(at) != expected.get(at))
    }

    /// Spec §12.2: of an OSC string longer than [`MAX_OSC_BYTES`] the library gets the limit,
    /// then a CAN; the rest is dropped up to the byte that ends it, whichever introducer started
    /// it (7-bit, or 0x9D after `ESC` or inside a control sequence), in any split of the stream.
    /// What follows passes unchanged, and so does a string within the limit.
    #[test]
    fn osc_strings_are_cut_at_the_limit() {
        let long = vec![b'A'; MAX_OSC_BYTES + 3000];
        let introducers: [(&[u8], &[u8]); 3] =
            [(b"\x1b]", b"5522;"), (b"\x1b\x9d", b"52;c;"), (b"\x1b[1\x9d", b"66;")];
        for (introducer, number) in introducers {
            let data = [number, &long].concat();
            for end in [&b"\x07"[..], b"\x1b\\", b"\x18", b"\x1a"] {
                let stream = [introducer, &data, end, b"after"].concat();
                // An ST's ESC starts a sequence of its own (`ESC \` alone does nothing).
                let kept_end: &[u8] = if end[0] == ESC { end } else { b"" };
                let expected =
                    [introducer, &data[..MAX_OSC_BYTES], &[CAN], kept_end, b"after"].concat();
                for piece in [stream.len(), 4096, 7777] {
                    let mut emulator =
                        Emulator::<Recording>::new(20, 4, ScreenOptions::default()).unwrap();
                    for part in stream.chunks(piece) {
                        emulator.feed_all(part);
                    }
                    let given = &emulator.screen().1;
                    assert_eq!(
                        first_difference(given, &expected),
                        None,
                        "{} … {}, pieces of {piece}",
                        introducer.escape_ascii(),
                        end.escape_ascii()
                    );
                    assert_eq!(emulator.row(0).text, "after");
                    assert!(!emulator.erase.dropping);
                }
            }
        }
        let within = [&b"\x1b]5522;"[..], &vec![b'A'; MAX_OSC_BYTES - 5], b"\x07after"].concat();
        let mut emulator = Emulator::<Recording>::new(20, 4, ScreenOptions::default()).unwrap();
        for part in within.chunks(5000) {
            emulator.feed_all(part);
        }
        assert_eq!(first_difference(&emulator.screen().1, &within), None);
        // 0x9D in the ground state is data, not an introducer.
        let mut emulator = Emulator::<Recording>::new(20, 4, ScreenOptions::default()).unwrap();
        emulator.feed_all(b"\x9d2;x\x07y");
        assert_eq!(emulator.screen().1, b"\x9d2;x\x07y");
    }

    /// Spec §5.5: the key modes the library does not keep are followed at their byte
    /// positions, in any split of the stream, and persist across runs (§5.3).
    #[test]
    fn key_modes_follow_the_stream() {
        // Pieces of a stream and the modes after each.
        let pieces: [(&[u8], (u8, bool)); 5] = [
            (b"a", (0, false)),
            (b"\x1b[?9001h", (0, true)),
            (b"\x1b[>4;2mb", (2, true)),
            (b"\x1b[?1004;9001l", (2, false)),
            (b"\x1b[>4;1m", (1, false)),
        ];
        let stream: Vec<u8> = pieces.iter().flat_map(|(bytes, _)| bytes.iter().copied()).collect();
        let mut at = 0;
        let expected: Vec<(usize, (u8, bool))> = pieces
            .iter()
            .map(|(bytes, modes)| {
                at += bytes.len();
                (at, *modes)
            })
            .collect();
        for cut in 0..=stream.len() {
            let mut emulator = emulator();
            let (a, b) = stream.split_at(cut);
            emulator.feed_all(a);
            emulator.feed_all(b);
            let modes = emulator.modes();
            assert_eq!((modes.modify_other_keys, modes.win32_input), (1, false), "cut at {cut}");
        }
        for (at, (level, win32)) in expected {
            let mut emulator = emulator();
            emulator.feed_all(&stream[..at]);
            let modes = emulator.modes();
            assert_eq!((modes.modify_other_keys, modes.win32_input), (level, win32), "at {at}");
        }
        let mut emulator = emulator();
        emulator.feed_all(b"\x1b[?9001h\x1b[>4;2m");
        drop(emulator.finish_run());
        let modes = emulator.modes();
        assert_eq!((modes.modify_other_keys, modes.win32_input), (2, true), "after the run");
        // RIS resets modifyOtherKeys; win32-input-mode is the console host's request.
        emulator.feed_all(b"\x1bc");
        let modes = emulator.modes();
        assert_eq!((modes.modify_other_keys, modes.win32_input), (0, true));
    }

    #[test]
    fn modify_other_keys_sequences() {
        for (sequence, level) in [
            (&b"\x1b[>4;2m"[..], 2),
            (b"\x1b[>4;1m", 1),
            (b"\x1b[>4;3m", 3),
            (b"\x1b[>4;2;9m", 2),
            (b"\x1b[>4;2m\x1b[>4m", 0),
            (b"\x1b[>4;2m\x1b[>4;m", 0),
            (b"\x1b[>4;2m\x1b[>m", 0),
            (b"\x1b[>4;2m\x1b[>4n", 0),
            (b"\x1b[>4;2m\x1bc", 0),
            // Other resources, other markers, and SGR leave it alone.
            (b"\x1b[>4;2m\x1b[>1;2m", 2),
            (b"\x1b[>4;2m\x1b[>0m", 2),
            (b"\x1b[>4;2m\x1b[4;0m", 2),
            (b"\x1b[>4;2m\x1b[?4m", 2),
            (b"\x1b[>4;2m\x1b[>4 m", 2),
            (b"\x1b[>4;2m\x1b[>4;0\x18m", 2),
            (b"\x1b[>4;99999m", 255),
        ] {
            let mut emulator = emulator();
            emulator.feed_all(sequence);
            assert_eq!(emulator.modes().modify_other_keys, level, "{sequence:?}");
        }
    }

    /// Alternate scroll is the library's mode 1007, on by default (libghostty-vt's default, as
    /// in most terminals; xterm's is off).
    #[test]
    fn alternate_scroll_is_mode_1007() {
        let mut emulator = emulator();
        assert!(emulator.modes().alternate_scroll);
        emulator.feed_all(b"\x1b[?1007l");
        assert!(!emulator.modes().alternate_scroll);
        drop(emulator.finish_run());
        assert!(!emulator.modes().alternate_scroll, "modes persist across runs");
        emulator.feed_all(b"\x1b[?1007h");
        assert!(emulator.modes().alternate_scroll);
    }

    #[test]
    fn the_backarrow_key_mode_follows_decset_67() {
        let mut emulator = emulator();
        assert!(!emulator.modes().backarrow_sends_bs);
        emulator.feed_all(b"[?67h");
        assert!(emulator.modes().backarrow_sends_bs);
        emulator.feed_all(b"[?67l");
        assert!(!emulator.modes().backarrow_sends_bs);
    }

    #[test]
    fn win32_input_mode_is_a_private_mode() {
        for (sequence, on) in [
            (&b"\x1b[?9001h"[..], true),
            (b"\x1b[?1004;9001h", true),
            (b"\x1b[?9001h\x1b[?9001l", false),
            (b"\x1b[9001h", false),
            (b"\x1b[?9001$p", false),
            (b"\x1b[?90010h", false),
            (b"\x1b[?9001h\x1b[?9001s\x1b[?9001l\x1b[?9001r", false),
            // An 8-bit CSI inside a sequence starts a control sequence (libghostty-vt).
            (b"\x1b\x9b?9001h", true),
        ] {
            let mut emulator = emulator();
            emulator.feed_all(sequence);
            assert_eq!(emulator.modes().win32_input, on, "{sequence:?}");
        }
    }

    /// When the clear after a run leaves something on the screen, a full reset clears it and
    /// the modes Console tracks are set again.
    #[test]
    fn a_clear_that_fails_falls_back_to_a_full_reset() {
        let mut emulator = Emulator::<NoErase>::new(10, 3, ScreenOptions::default()).unwrap();
        emulator.feed_all(b"old\r\nrows\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[?1h\x1b[>1u\x1b=");
        let modes = emulator.modes();
        let texts: Vec<String> = emulator
            .finish_run()
            .into_iter()
            .map(|event| match event {
                OutputEvent::Line(line) => line.text,
                OutputEvent::Cleared => "<cleared>".to_owned(),
            })
            .collect();
        assert_eq!(texts, ["old", "rows"]);
        assert_eq!(emulator.hard_resets(), 1);
        assert!((0..3).all(|row| emulator.row(row).text.is_empty()));
        assert_eq!(emulator.modes(), modes, "the tracked modes survive the reset");
        assert!(emulator.take_output().is_empty() && emulator.take_replies().is_empty());
    }
}
