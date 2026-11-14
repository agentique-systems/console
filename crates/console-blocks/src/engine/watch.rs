//! Position-exact watcher for the VT sequences the session engine must act on (spec §5.3).
//!
//! The VT adapter applies bytes to a screen but does not say *where* in the stream the
//! alternate screen was entered, a full clear happened, or a title was set. The engine needs
//! those positions: bytes before an alt-screen switch belong to a block and bytes after it do
//! not (spec §5.7), and a full clear is a segmentation input (spec §5.4, §5.5 item 4).
//!
//! The [`Watcher`] is a second, much smaller parser that runs over the same bytes as the
//! screen. It follows the state machine of the VT parser (Paul Williams' DEC ANSI parser with
//! the `vte` crate's rules: 7-bit introducers only, OSC ends at `BEL`, at most two
//! intermediates and 32 parameters) and reports:
//!
//! * the final byte of DECSET/DECRST 47, 1047, 1049, of ED 2 and ED 3, and of RIS, so the
//!   engine can act exactly before that byte reaches the screen;
//! * title changes (OSC 0, OSC 2, `CSI 22 t`, `CSI 23 t`);
//! * for every scanned range: whether a `BEL` rang, whether a byte *touched* the grid,
//!   whether a byte can *draw*, and how much work the sequences in it cost the screen.
//!
//! **Silent, touching, drawing.** Classification is by effect:
//!
//! * a *drawing* byte can write a character cell: a printable character, REP, DECALN;
//!   (an erase or a scroll can leave cells that show, too, when the pen has a background
//!   colour; the watcher only knows whether the pen *may* have one, see
//!   [`Watcher::pen_background_may_show`], and the engine then asks the screen)
//! * a *touching* byte changes the grid or the cursor: every drawing byte, the C0 controls
//!   BS, HT, LF, VT, FF, CR, cursor movement, erasing, scrolling, DECSTBM, restoring the
//!   cursor (`ESC 8`, `CSI u`, `CSI ? 1048 l`), origin mode (`CSI ? 6 h/l`, which homes the
//!   cursor), column mode (`CSI ? 3 h/l`, which erases), and every sequence this module
//!   does not know;
//! * everything else is *silent*: other mode switches, SGR, queries, cursor style, keypad
//!   and keyboard modes, charset selection, saving the cursor, tab stops, OSC and other
//!   string sequences, and the remaining C0 controls.
//!
//! The engine opens a block region with the first drawing byte and cleans the grid after
//! touching bytes (see the module documentation of `engine`). The classification depends
//! on the byte stream alone, never on how it is split into calls.
//!
//! Whether the watcher and the screen agree is checked while the engine runs: the engine
//! compares the screen's alt-screen flag and its "history cleared" flag with what the watcher
//! announced and reports a difference as a diagnostic.

use memchr::memchr;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// Bytes of an OSC string kept for the title; the rest of a longer string is ignored.
pub const MAX_TITLE_BYTES: usize = 4096;

/// Longest title kept, in characters (spec §8.1: titles are length-limited).
pub(crate) const MAX_TITLE_CHARS: usize = 1024;

/// Depth of the title stack (`CSI 22 t`); a further push drops the oldest entry.
pub(crate) const MAX_TITLE_STACK: usize = 16;

/// Parameters of one control sequence that the VT parser keeps; a sequence with more is
/// ignored as a whole.
const MAX_PARAMS: u8 = 32;

/// A sequence the engine acts on before its final byte reaches the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Special {
    /// DECSET or DECRST with 47, 1047, or 1049 among its parameters (spec §5.7).
    AltSwitch,
    /// ED 2 (`scrollback: false`) or ED 3 (`scrollback: true`); spec §5.5 item 4.
    Clear {
        /// `true` for ED 3.
        scrollback: bool,
    },
    /// RIS (`ESC c`): a full reset.
    Reset,
}

/// Why a scan stopped before the end of its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The last scanned byte is the final byte of this sequence.
    Special(Special),
    /// The last scanned byte completed a sequence that changed the title.
    TitleChanged,
}

/// Extra places at which [`Watcher::scan`] stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct StopAt {
    /// Stop as soon as the parser is between sequences and between characters.
    pub safe: bool,
    /// Stop right after the first touching byte that comes while the pen may have a
    /// background colour ([`Scan::probe`]).
    pub touch: bool,
    /// Stop right after the first drawing byte.
    pub draw: bool,
}

/// Result of one [`Watcher::scan`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Scan {
    /// Number of bytes scanned; at least one for non-empty input.
    pub len: usize,
    /// Set when the scan stopped at a sequence; its final byte is the last scanned byte.
    pub stop: Option<Stop>,
    /// A byte that changes the grid or moves the cursor was scanned (for a
    /// [`Stop::Special`]: before its final byte).
    pub touch: bool,
    /// A byte that can write a character cell was scanned: a printable character, REP, or
    /// DECALN. Implies `touch`.
    pub draw: bool,
    /// A `BEL` was executed (not one that ends an OSC string).
    pub bell: bool,
    /// The scan was asked to stop at touching bytes and did: its last byte touched the grid
    /// while the pen may have had a background colour, so it may have left cells that show.
    pub probe: bool,
    /// Sequences scanned whose cost grows with the whole grid: erase in display, insert and
    /// delete line, scroll up and down, DECALN, column mode.
    pub heavy: u16,
    /// Sequences and controls scanned whose cost grows with one row: erase in line, insert,
    /// delete, and erase character, reverse index, tabs, and unknown sequences.
    pub line_ops: u16,
    /// Characters that REP sequences asked to repeat.
    pub units: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum State {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    Osc,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsPassthrough,
    DcsIgnore,
    SosPmApc,
}

/// Intermediates and parameters of the sequence being read.
#[derive(Debug, Clone, Copy, Default)]
struct Sequence {
    intermediates: [u8; 2],
    intermediate_len: u8,
    /// The sequence has more intermediates or parameters than the VT parser keeps.
    ignoring: bool,
    /// The value being read.
    current: u16,
    /// Values read so far, parameters and sub-parameters.
    count: u8,
    /// The value being read is a parameter, not a sub-parameter.
    is_param: bool,
    /// Parameters read so far.
    params: u8,
    first_param: u16,
    /// A parameter is 47, 1047, or 1049.
    alt_screen: bool,
    /// A parameter is 3 (column mode) or 6 (origin mode).
    column_mode: bool,
    origin_mode: bool,
    /// A parameter is 1048 (save or restore the cursor).
    saved_cursor: bool,
    /// A value is one that, in an SGR sequence, can select a background colour: 40–48 or
    /// 100–107. A colour index after `38;5;` counts too, which errs on the safe side.
    background: bool,
}

impl Sequence {
    fn reset(&mut self) {
        *self = Sequence { is_param: true, ..Sequence::default() };
    }

    fn collect(&mut self, byte: u8) {
        if self.intermediate_len == 2 {
            self.ignoring = true;
        } else {
            self.intermediates[usize::from(self.intermediate_len)] = byte;
            self.intermediate_len += 1;
        }
    }

    fn digit(&mut self, byte: u8) {
        if self.count == MAX_PARAMS {
            self.ignoring = true;
        } else {
            self.current = self.current.saturating_mul(10).saturating_add(u16::from(byte - b'0'));
        }
    }

    /// Ends the value being read. `next_is_param` is false after `:`.
    fn end_value(&mut self, next_is_param: bool) {
        if self.count == MAX_PARAMS {
            self.ignoring = true;
        } else {
            if self.is_param {
                if self.params == 0 {
                    self.first_param = self.current;
                }
                match self.current {
                    47 | 1047 | 1049 => self.alt_screen = true,
                    3 => self.column_mode = true,
                    6 => self.origin_mode = true,
                    1048 => self.saved_cursor = true,
                    _ => {}
                }
                self.params += 1;
            }
            if matches!(self.current, 40..=48 | 100..=107) {
                self.background = true;
            }
            self.count += 1;
            self.current = 0;
        }
        self.is_param = next_is_param;
    }

    fn intermediates(&self) -> &[u8] {
        &self.intermediates[..usize::from(self.intermediate_len)]
    }

    /// The first parameter, or `default` when it is absent or zero.
    fn first_or(&self, default: u16) -> u16 {
        if self.first_param == 0 { default } else { self.first_param }
    }
}

/// C0 controls that move the cursor: BS, HT, LF, VT, FF, CR.
fn moving_control(byte: u8) -> bool {
    (0x08..=0x0d).contains(&byte)
}

/// A byte that prints when the parser is between sequences.
fn printable(byte: u8) -> bool {
    byte >= 0x20 && byte != 0x7f
}

fn touching(byte: u8) -> bool {
    printable(byte) || moving_control(byte)
}

/// Decodes and sanitises a title (spec §8.1): UTF-8 with replacement, no control characters,
/// trimmed, at most [`MAX_TITLE_CHARS`] characters. An empty title is no title.
fn clean_title(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let title: String =
        text.trim().chars().filter(|c| !c.is_control()).take(MAX_TITLE_CHARS).collect();
    (!title.is_empty()).then_some(title)
}

/// The watcher; see the module documentation.
#[derive(Debug, Default)]
pub(crate) struct Watcher {
    state: State,
    sequence: Sequence,
    /// The first bytes of the OSC string being read.
    osc: Vec<u8>,
    /// The last three bytes of the stream, to tell whether it ends inside a character.
    tail: [u8; 3],
    title: Option<String>,
    title_stack: Vec<Option<String>>,
    /// The pen may have a background colour: an SGR sequence may have set one, or a saved
    /// pen was restored, since the last `SGR 0` on its own or full reset.
    pen_background: bool,
    /// Take SGR sequences through the state machine like everything else. For the test
    /// that compares the two ways.
    stepwise_sgr: bool,
}

impl Watcher {
    /// The session title: the last one set with OSC 0 or OSC 2, sanitised (spec §8.1).
    pub(crate) fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Forgets the title and the title stack (RIS). Returns whether a title was set.
    pub(crate) fn reset_title(&mut self) -> bool {
        self.title_stack.clear();
        self.title.take().is_some()
    }

    /// The stream was cut with a `CAN` that the watcher did not see: back to the ground state.
    pub(crate) fn cancel(&mut self) {
        self.state = State::Ground;
        self.tail = [0; 3];
    }

    /// Whether the pen may have a background colour. While it may, an erase, an insert, or a
    /// scroll can leave cells that show although nothing was printed; only the screen knows.
    /// Never `false` when the pen has one (checked against the screen by a property test).
    pub(crate) fn pen_background_may_show(&self) -> bool {
        self.pen_background
    }

    /// Whether the stream so far ends between sequences and between characters, so that
    /// bytes of the engine's own can be put into it.
    pub(crate) fn at_safe_point(&self) -> bool {
        self.state == State::Ground && !self.ends_inside_character()
    }

    /// Heap bytes held.
    pub(crate) fn bytes(&self) -> usize {
        self.osc.capacity()
            + self.title.as_ref().map_or(0, String::capacity)
            + self.title_stack.iter().flatten().map(String::capacity).sum::<usize>()
    }

    /// Whether the last bytes start a UTF-8 character without completing it. This is the rule
    /// by which the VT adapter holds bytes back until the character is whole.
    fn ends_inside_character(&self) -> bool {
        for back in 1..=3 {
            let byte = self.tail[3 - back];
            if byte < 0x80 {
                return false;
            }
            if byte >= 0xc0 {
                let needed = match byte {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    _ => 2,
                };
                return needed > back;
            }
        }
        false
    }

    fn note(&mut self, consumed: &[u8]) {
        match consumed {
            [.., a, b, c] => self.tail = [*a, *b, *c],
            short => {
                for &byte in short {
                    self.tail = [self.tail[1], self.tail[2], byte];
                }
            }
        }
    }

    /// Scans `bytes` up to the next [`Stop`], the first place asked for in `stop_at`, or the
    /// end. The state survives any split of the stream into calls.
    pub(crate) fn scan(&mut self, bytes: &[u8], stop_at: StopAt) -> Scan {
        let mut out = Scan::default();
        let mut pos = 0;
        let mut noted = 0;
        while pos < bytes.len() {
            if self.state == State::Ground {
                let rest = &bytes[pos..];
                let run = memchr(ESC, rest).unwrap_or(rest.len());
                if run == 0 {
                    // Coloured output is one SGR sequence after another: those are taken
                    // whole, without walking the state machine byte by byte.
                    if !stop_at.safe
                        && !self.stepwise_sgr
                        && let Some(len) = self.whole_sgr(rest)
                    {
                        pos += len;
                        continue;
                    }
                    self.sequence.reset();
                    self.state = State::Escape;
                    pos += 1;
                } else {
                    let mut text = &rest[..if stop_at.safe { 1 } else { run }];
                    if stop_at.touch
                        && self.pen_background
                        && let Some(first) = text.iter().position(|&b| touching(b))
                    {
                        text = &text[..=first];
                        out.probe = true;
                    }
                    if stop_at.draw
                        && !out.draw
                        && let Some(first) = text.iter().position(|&b| printable(b))
                    {
                        text = &text[..=first];
                    }
                    if let [byte] = *text {
                        // One character between two sequences, as in densely styled output.
                        if printable(byte) {
                            out.touch = true;
                            out.draw = true;
                        } else {
                            Self::execute(byte, &mut out);
                        }
                    } else {
                        out.bell |= memchr(BEL, text).is_some();
                        out.touch |= text.iter().any(|&b| touching(b));
                        out.draw |= text.iter().any(|&b| printable(b));
                        // A tab walks to the next tab stop, at most across the row.
                        let tabs = memchr::memchr_iter(b'\t', text).count();
                        out.line_ops =
                            out.line_ops.saturating_add(u16::try_from(tabs).unwrap_or(u16::MAX));
                    }
                    pos += text.len();
                }
            } else {
                let byte = bytes[pos];
                pos += 1;
                let touched_before = std::mem::replace(&mut out.touch, false);
                let stop = self.step(byte, &mut out);
                let touched_now = out.touch;
                out.touch |= touched_before;
                if let Some(stop) = stop {
                    out.stop = Some(stop);
                    break;
                }
                if stop_at.touch && touched_now && self.pen_background {
                    out.probe = true;
                }
            }
            if (stop_at.draw && out.draw) || out.probe {
                break;
            }
            if stop_at.safe {
                self.note(&bytes[noted..pos]);
                noted = pos;
                if self.at_safe_point() {
                    break;
                }
            }
        }
        self.note(&bytes[noted..pos]);
        out.len = pos;
        out
    }

    /// Handles a complete, plain SGR sequence (`ESC [ parameters m`) at the start of `bytes`
    /// in one go and returns its length. `None` for anything else: the state machine takes
    /// it then. The effect is exactly what the state machine does with the same bytes (a
    /// property test compares the two): SGR is silent, and only the pen-background flag
    /// can change.
    fn whole_sgr(&mut self, bytes: &[u8]) -> Option<usize> {
        if bytes.len() < 3 || bytes[1] != b'[' {
            return None;
        }
        let mut values = 1;
        let mut current: u16 = 0;
        let mut first = 0;
        let mut background = false;
        // A plain loop: this runs for every sequence of coloured output.
        let mut at = 2;
        while at < bytes.len() {
            let byte = bytes[at];
            at += 1;
            match byte {
                b'0'..=b'9' => {
                    current = current.saturating_mul(10).saturating_add(u16::from(byte - b'0'));
                }
                b';' | b':' | b'm' => {
                    background |= matches!(current, 40..=48 | 100..=107);
                    if values == 1 {
                        first = current;
                    }
                    if byte == b'm' {
                        if values == 1 && first == 0 {
                            self.pen_background = false;
                        } else if background {
                            self.pen_background = true;
                        }
                        return Some(at);
                    }
                    if values == MAX_PARAMS {
                        // One value too many: the VT parser ignores the whole sequence.
                        return None;
                    }
                    values += 1;
                    current = 0;
                }
                _ => return None,
            }
        }
        None
    }

    /// A C0 control that the parser executes in the middle of a sequence.
    fn execute(byte: u8, out: &mut Scan) {
        if byte == BEL {
            out.bell = true;
        } else if moving_control(byte) {
            out.touch = true;
            if byte == b'\t' {
                out.line_ops = out.line_ops.saturating_add(1);
            }
        }
    }

    /// `CAN`, `SUB`, and `ESC` act the same in every state but the ground and OSC states.
    /// Returns whether `byte` was one of them.
    fn anywhere(&mut self, byte: u8) -> bool {
        match byte {
            CAN | SUB => self.state = State::Ground,
            ESC => {
                self.sequence.reset();
                self.state = State::Escape;
            }
            _ => return false,
        }
        true
    }

    /// Advances over one byte outside the ground state.
    fn step(&mut self, byte: u8, out: &mut Scan) -> Option<Stop> {
        match self.state {
            // Handled by `scan`.
            State::Ground => {}
            State::Escape => match byte {
                CAN | SUB => self.state = State::Ground,
                // A further ESC keeps the state and what was collected (nothing).
                ESC => {}
                0x00..=0x1f => Self::execute(byte, out),
                0x20..=0x2f => {
                    self.sequence.collect(byte);
                    self.state = State::EscapeIntermediate;
                }
                b'P' => {
                    self.sequence.reset();
                    self.state = State::DcsEntry;
                }
                b'X' | b'^' | b'_' => self.state = State::SosPmApc,
                b'[' => {
                    self.sequence.reset();
                    self.state = State::CsiEntry;
                }
                b']' => {
                    self.osc.clear();
                    self.state = State::Osc;
                }
                0x30..=0x7e => {
                    self.state = State::Ground;
                    return self.esc_dispatch(byte, out);
                }
                // DEL and bytes from 0x80 are ignored.
                _ => {}
            },
            State::EscapeIntermediate => {
                if !self.anywhere(byte) {
                    match byte {
                        0x00..=0x1f => Self::execute(byte, out),
                        0x20..=0x2f => self.sequence.collect(byte),
                        0x30..=0x7e => {
                            self.state = State::Ground;
                            return self.esc_dispatch(byte, out);
                        }
                        _ => {}
                    }
                }
            }
            State::CsiEntry | State::CsiParam => {
                if !self.anywhere(byte) {
                    let entry = self.state == State::CsiEntry;
                    match byte {
                        0x00..=0x1f => Self::execute(byte, out),
                        0x20..=0x2f => {
                            self.sequence.collect(byte);
                            self.state = State::CsiIntermediate;
                        }
                        b'0'..=b'9' => {
                            self.sequence.digit(byte);
                            self.state = State::CsiParam;
                        }
                        b':' => {
                            self.sequence.end_value(false);
                            self.state = State::CsiParam;
                        }
                        b';' => {
                            self.sequence.end_value(true);
                            self.state = State::CsiParam;
                        }
                        // A private marker is only valid right after the introducer.
                        0x3c..=0x3f if entry => {
                            self.sequence.collect(byte);
                            self.state = State::CsiParam;
                        }
                        0x3c..=0x3f => self.state = State::CsiIgnore,
                        0x40..=0x7e => {
                            self.state = State::Ground;
                            return self.csi_dispatch(byte, out);
                        }
                        _ => {}
                    }
                }
            }
            State::CsiIntermediate => {
                if !self.anywhere(byte) {
                    match byte {
                        0x00..=0x1f => Self::execute(byte, out),
                        0x20..=0x2f => self.sequence.collect(byte),
                        0x30..=0x3f => self.state = State::CsiIgnore,
                        0x40..=0x7e => {
                            self.state = State::Ground;
                            return self.csi_dispatch(byte, out);
                        }
                        _ => {}
                    }
                }
            }
            State::CsiIgnore => {
                if !self.anywhere(byte) {
                    match byte {
                        0x00..=0x1f => Self::execute(byte, out),
                        0x40..=0x7e => {
                            self.state = State::Ground;
                            // The VT parser drops the sequence; unknown to this module.
                            out.touch = true;
                        }
                        _ => {}
                    }
                }
            }
            State::Osc => match byte {
                BEL | CAN | SUB => {
                    self.state = State::Ground;
                    return self.osc_end();
                }
                ESC => {
                    self.sequence.reset();
                    self.state = State::Escape;
                    return self.osc_end();
                }
                0x00..=0x1f => {}
                _ => {
                    if self.osc.len() < MAX_TITLE_BYTES {
                        self.osc.push(byte);
                    }
                }
            },
            State::DcsEntry | State::DcsParam => {
                if !self.anywhere(byte) {
                    match byte {
                        0x20..=0x2f => self.state = State::DcsIntermediate,
                        0x30..=0x3b => self.state = State::DcsParam,
                        0x3c..=0x3f if self.state == State::DcsEntry => {
                            self.state = State::DcsParam;
                        }
                        0x3c..=0x3f => self.state = State::DcsIgnore,
                        0x40..=0x7e => self.state = State::DcsPassthrough,
                        _ => {}
                    }
                }
            }
            State::DcsIntermediate => {
                if !self.anywhere(byte) {
                    match byte {
                        0x30..=0x3f => self.state = State::DcsIgnore,
                        0x40..=0x7e => self.state = State::DcsPassthrough,
                        _ => {}
                    }
                }
            }
            State::DcsPassthrough => {
                // The one 8-bit control the VT parser knows: ST ends the passthrough.
                if !self.anywhere(byte) && byte == 0x9c {
                    self.state = State::Ground;
                }
            }
            State::DcsIgnore | State::SosPmApc => {
                self.anywhere(byte);
            }
        }
        None
    }

    fn esc_dispatch(&mut self, byte: u8, out: &mut Scan) -> Option<Stop> {
        match (byte, self.sequence.intermediates()) {
            (b'c', []) => {
                self.pen_background = false;
                return Some(Stop::Special(Special::Reset));
            }
            // DECRC brings back a saved pen.
            (b'8', []) => {
                out.touch = true;
                self.pen_background = true;
            }
            // DECALN fills the screen.
            (b'8', [b'#']) => {
                out.touch = true;
                out.draw = true;
                out.heavy = out.heavy.saturating_add(1);
            }
            // Keypad modes, string terminator, save cursor, identify terminal, set tab stop.
            (b'=' | b'>' | b'\\' | b'7' | b'Z' | b'H', []) => {}
            // Character set designation.
            (b'B' | b'0', [b'(' | b')' | b'*' | b'+']) => {}
            // Reverse index can scroll the region down.
            (b'M', []) => {
                out.touch = true;
                out.line_ops = out.line_ops.saturating_add(1);
            }
            // Index, next line, restore cursor, and whatever else there is.
            _ => out.touch = true,
        }
        None
    }

    fn csi_dispatch(&mut self, byte: u8, out: &mut Scan) -> Option<Stop> {
        self.sequence.end_value(true);
        let sequence = self.sequence;
        if sequence.ignoring {
            // The VT parser drops the sequence; unknown to this module, so it counts as
            // touching.
            out.touch = true;
            return None;
        }
        match (byte, sequence.intermediates()) {
            (b'h' | b'l', [b'?']) => {
                if sequence.alt_screen {
                    // Leaving with 1049 restores the cursor, and with it a pen.
                    self.pen_background = true;
                    return Some(Stop::Special(Special::AltSwitch));
                }
                // Column mode erases the screen; origin mode homes the cursor, set or reset;
                // DECRST 1048 restores the cursor.
                if sequence.column_mode {
                    out.touch = true;
                    out.heavy = out.heavy.saturating_add(1);
                }
                if sequence.origin_mode || (byte == b'l' && sequence.saved_cursor) {
                    out.touch = true;
                }
                if byte == b'l' && sequence.saved_cursor {
                    self.pen_background = true;
                }
            }
            (b'J', []) => match sequence.first_param {
                2 => return Some(Stop::Special(Special::Clear { scrollback: false })),
                3 => return Some(Stop::Special(Special::Clear { scrollback: true })),
                _ => {
                    out.touch = true;
                    out.heavy = out.heavy.saturating_add(1);
                }
            },
            (b't', []) => match sequence.first_or(1) {
                22 => {
                    if self.title_stack.len() == MAX_TITLE_STACK {
                        self.title_stack.remove(0);
                    }
                    self.title_stack.push(self.title.clone());
                }
                23 => {
                    if let Some(title) = self.title_stack.pop()
                        && title != self.title
                    {
                        self.title = title;
                        return Some(Stop::TitleChanged);
                    }
                }
                _ => {}
            },
            // REP repeats the last printed character.
            (b'b', []) => {
                out.touch = true;
                out.draw = true;
                out.units = out.units.saturating_add(u32::from(sequence.first_or(1)));
            }
            // Insert and delete line, scroll up and down: the whole region moves.
            (b'L' | b'M' | b'S' | b'T', []) => {
                out.touch = true;
                out.heavy = out.heavy.saturating_add(1);
            }
            // Erase in line, insert, delete, and erase character: one row.
            (b'K' | b'@' | b'P' | b'X', []) => {
                out.touch = true;
                out.line_ops = out.line_ops.saturating_add(1);
            }
            // Tabs forward and backward walk to a tab stop, at most across the row.
            (b'I' | b'Z', []) => {
                out.touch = true;
                out.line_ops = out.line_ops.saturating_add(1);
            }
            // `CSI u` brings back a saved pen.
            (b'u', []) => {
                out.touch = true;
                self.pen_background = true;
            }
            // Cursor movement and the scroll region: constant cost.
            (
                b'A' | b'B' | b'C' | b'D' | b'E' | b'F' | b'G' | b'H' | b'a' | b'd' | b'e' | b'f'
                | b'`' | b'r',
                [],
            ) => out.touch = true,
            // SGR: `CSI m` and `CSI 0 m` reset the pen; other parameters may give it a
            // background colour.
            (b'm', []) => {
                if sequence.count == 1 && sequence.first_param == 0 {
                    self.pen_background = false;
                } else if sequence.background {
                    self.pen_background = true;
                }
            }
            // ANSI modes, key-modifier options, status and attribute queries.
            (b'h' | b'l', []) | (b'm' | b'n' | b'c', _) => {}
            // Mode queries, cursor style, kitty keyboard protocol, save cursor, tab stops.
            (b'p', [b'$'] | [b'?', b'$'])
            | (b'q', [b' '])
            | (b'u', [b'?' | b'=' | b'>' | b'<'])
            | (b's' | b'g', [])
            | (b'W', [b'?']) => {}
            _ => {
                out.touch = true;
                out.line_ops = out.line_ops.saturating_add(1);
            }
        }
        None
    }

    fn osc_end(&mut self) -> Option<Stop> {
        let separator = self.osc.iter().position(|&b| b == b';')?;
        if !matches!(&self.osc[..separator], b"0" | b"2") {
            return None;
        }
        let title = clean_title(&self.osc[separator + 1..]);
        if title == self.title {
            return None;
        }
        self.title = title;
        Some(Stop::TitleChanged)
    }
}

#[cfg(test)]
mod tests {
    use console_terminal::{AlacrittyScreen, ScreenOptions, VtScreen};
    use proptest::strategy::Strategy as _;

    use super::*;

    /// Sets two modes that only a full reset clears with a single byte: application keypad
    /// (an escape sequence) and bracketed paste (a private mode).
    const ARM: &[u8] = b"\x1b=\x1b[?2004h";

    /// Number of rows from the top through the last one that shows a glyph.
    fn glyph_rows(screen: &AlacrittyScreen) -> usize {
        let rows = screen.size().1;
        (0..rows)
            .rev()
            .find(|&row| !screen.row(row).text.trim().is_empty())
            .map_or(0, |row| usize::from(row) + 1)
    }

    /// The differential check: feeds `bytes` to the watcher and to the VT screen one byte at
    /// a time and compares, at every byte, what the watcher announced with what the screen
    /// did. `Err` describes the first disagreement. Takes any input, so it can serve as the
    /// body of a fuzz target as it is.
    ///
    /// What the screen shows of each event through its public interface:
    ///
    /// * alt-screen switch: its alt-screen mode changes with that byte;
    /// * ED 3: it reports its history cleared with that byte (primary grid only);
    /// * RIS: both armed modes go off with one byte, the cursor is home, the grid is blank;
    /// * ED 2 on the primary grid: the byte is `J`, every glyph is gone, and the rows that
    ///   held them left the grid (this VT library moves erased rows into its history).
    ///
    /// It also checks the classification that row storage and cleaning rest on: as long as
    /// the watcher has seen no drawing byte, and no touching byte or erase while the pen may
    /// have had a background colour, every cell of the screen is blank, and so is every row
    /// that scrolled off.
    fn check_against_screen(bytes: &[u8]) -> Result<(), String> {
        let mut watcher = Watcher::default();
        let mut screen =
            AlacrittyScreen::new(12, 4, ScreenOptions::default()).map_err(|e| e.to_string())?;
        // Whether, by what the watcher saw, a cell may show something.
        let mut may_show = false;
        for (at, &byte) in bytes.iter().enumerate() {
            let pen_before = watcher.pen_background_may_show();
            let scan = watcher.scan(&[byte], StopAt::default());
            let special = match scan.stop {
                Some(Stop::Special(special)) => Some(special),
                _ => None,
            };
            let before = screen.modes();
            let glyphs_before = glyph_rows(&screen);
            if screen.feed(&[byte]) != 1 {
                return Err(format!("byte {at}: the screen did not consume it"));
            }
            let scrolled = screen.take_scrolled_rows();
            let _ = screen.take_replies();
            let after = screen.modes();
            let glyphs_after = glyph_rows(&screen);
            let cursor = screen.cursor();
            let fail = |what: &str| {
                Err(format!("byte {at} ({byte:#04x}): {what}, but the watcher saw {special:?}"))
            };

            if after.alt_screen != before.alt_screen
                && !matches!(special, Some(Special::AltSwitch | Special::Reset))
            {
                return fail("the screen changed grids");
            }

            let ed3 = special == Some(Special::Clear { scrollback: true });
            if scrolled.cleared && !ed3 {
                return fail("the screen cleared its history");
            }
            if ed3 && !before.alt_screen && !scrolled.cleared {
                return fail("the screen did not clear its history");
            }

            let armed = before.app_keypad && before.bracketed_paste;
            let disarmed = !after.app_keypad && !after.bracketed_paste;
            if special == Some(Special::Reset) {
                let reset = disarmed
                    && !after.alt_screen
                    && (cursor.row, cursor.col) == (0, 0)
                    && glyphs_after == 0;
                if !reset {
                    return fail("the screen was not reset");
                }
            } else if armed && disarmed {
                return fail("the screen was reset");
            }

            if special == Some(Special::Clear { scrollback: false }) {
                if byte != b'J' || glyphs_after != 0 {
                    return fail("the screen was not erased");
                }
                if !before.alt_screen && scrolled.rows.len() < glyphs_before {
                    return fail("the erased rows did not leave the grid");
                }
            } else if byte == b'J'
                && special.is_none()
                && !before.alt_screen
                && glyphs_before > 0
                && glyphs_after == 0
                && !scrolled.rows.is_empty()
            {
                return fail("the screen erased its grid and moved the rows out (ED 2)");
            }

            if special == Some(Special::Reset) {
                // Blank grid, default pen.
                may_show = false;
            } else if scan.draw
                || (scan.touch && watcher.pen_background_may_show())
                || (special.is_some() && pen_before)
            {
                may_show = true;
            }
            if !may_show {
                let rows = screen.size().1;
                let shows = (0..rows).any(|row| !screen.row(row).runs.is_empty())
                    || scrolled.rows.iter().any(|row| !row.runs.is_empty());
                if shows {
                    return Err(format!(
                        "byte {at} ({byte:#04x}): a cell shows although the watcher saw nothing \
                         draw (touch {}, pen background may show {})",
                        scan.touch,
                        watcher.pen_background_may_show()
                    ));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn the_differential_check_sees_each_event_on_the_screen() {
        // The check itself must notice when the watcher misses something: streams where the
        // screen acts and a watcher that is blind to it (scanning other bytes) disagree.
        let agree = |bytes: &[u8]| check_against_screen(&[ARM, bytes].concat());
        for stream in [
            &b"text\r\nmore\x1b[2J\x1b[3J"[..],
            b"a\x1b[?1049hb\x1b[?1049l\x1b[?47h\x1b[?47l\x1b[?1047h\x1bc",
            b"abc\x1bc\x1b=\x1b[?2004hdef\x1b[H\x1b[J",
            b"\x1b[41mcolour\r\n\x1b[2J\x1b[?2004;1049h\x1b[2J\x1b[3J\x1b[?1049l",
            b"x\r\n\r\n\r\nJ\r\nJ\x1b[9S\x1b[;2J",
            // Nothing drawn: cursor movement, default-background erases, scrolling, tabs.
            b"\r\n\t\x1b[5;5H\x1b[K\x1b[J\x1b[2J\x1b[3S\x1b[2L\x1b[4@\n\n\n\n\n\x1b[7m\x1b[K\x1b[4X",
            // A background colour set and reset before anything is erased.
            b"\x1b[41m\x1b[m\x1b[K\x1b[44m\x1b[0m\x1b[2J\n\n\n\n\n",
        ] {
            assert_eq!(agree(stream), Ok(()), "{stream:?}");
        }
        // The check has teeth: a watcher that believed the pen had no background colour
        // would be contradicted by a screen that shows a painted row.
        let mut watcher = Watcher::default();
        scan_all(&mut watcher, b"\x1b[44m");
        assert!(watcher.pen_background_may_show());
        let mut screen = AlacrittyScreen::new(12, 4, ScreenOptions::default()).expect("a screen");
        screen.feed_all(b"\x1b[44m\x1b[K");
        assert!(!screen.row(0).runs.is_empty(), "an erase with a background colour shows");
        // Sequences that only look like these events, and events behind string introducers.
        for stream in [
            &b"ab\x1b[1049h\x1b[;2J"[..],
            b"ab\x1b[?1049$h\x1b[2 J\x1b[>2J",
            b"ab\x1b]0;\x1b[2J\x07\x1bP\x1b[2J\x1b\\",
        ] {
            assert_eq!(agree(stream), Ok(()), "{stream:?}");
        }
    }

    /// Pieces of streams for the differential property: introducers, parameters with
    /// sub-parameters and over-long lists, intermediates, final bytes, C1 controls as bytes
    /// and as UTF-8, and string sequences with every way to end them.
    fn differential_fragment() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        use proptest::prelude::*;
        let pieces: Vec<&'static [u8]> = vec![
            b"\x1b",
            b"\x1b[",
            b"\x1b[?",
            b"\x1b]",
            b"\x1bP",
            b"\x1b_",
            b"\x1b^",
            b"\x1bX",
            b"\x1b\\",
            b"\x07",
            b"\x18",
            b"\x1a",
            b"\x9c",
            b"\x9b",
            b"\x90",
            b"\x9d",
            b"\xc2\x9b",
            b"\xc2\x9c",
            b"\xc2\x90",
            b"c",
            b"J",
            b"h",
            b"l",
            b"m",
            b"S",
            b"H",
            b"?",
            b";",
            b":",
            b"$",
            b" ",
            b">",
            b"0",
            b"2",
            b"3",
            b"6",
            b"47",
            b"1047",
            b"1049",
            b"2004",
            b"65535",
            b"99999",
            b"\r\n",
            b"text",
            b"J\r\n",
            b"0123456789ab",
            b"\xc3\xa9",
            b"\xe4\xb8\xad",
            b"\x7f",
            b"\x00",
            b"\x1b=",
            b"\x1b[?2004h",
            b"\x1b=\x1b[?2004h",
            b"\x1b[?1049h",
            b"\x1b[?1049l",
            b"\x1b[?47h",
            b"\x1b[?1047l",
            b"\x1b[2J",
            b"\x1b[3J",
            b"\x1b[J",
            b"\x1bc",
            b"\x1b[41m",
            b"\x1b[H",
            b"\x1b[5S",
            b"\x1b]0;title",
            b"\x1bP1$r",
            b"\x1b[2:5J",
            b"\x1b[3;9J",
            b"\x1b[?1049:1h",
            b"\x1b[?1;1049h",
            b"\x1b(",
            b"\x1b#",
            b"\x1b\x07c",
            b"\x1b[\n2J",
        ];
        let params = (
            any::<bool>(),
            proptest::collection::vec(
                (
                    proptest::sample::select(vec![
                        0u32, 1, 2, 3, 6, 47, 1047, 1048, 1049, 2004, 70_000,
                    ]),
                    proptest::sample::select(vec![";", ":"]),
                ),
                0..40,
            ),
            proptest::sample::select(vec!["", "$", " ", "?"]),
            proptest::sample::select(vec!["J", "h", "l", "c", "m", "S", "b", "t", "\x18", "\x1b"]),
        )
            .prop_map(|(private, values, intermediate, last)| {
                let mut out = b"\x1b[".to_vec();
                if private {
                    out.push(b'?');
                }
                for (value, separator) in values {
                    out.extend(format!("{value}{separator}").into_bytes());
                }
                out.extend(intermediate.as_bytes());
                out.extend(last.as_bytes());
                out
            });
        prop_oneof![
            8 => proptest::sample::select(pieces).prop_map(<[u8]>::to_vec),
            2 => params,
            2 => proptest::collection::vec(any::<u8>(), 1..5),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 2000,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// The watcher and the VT screen agree on the position of every alt-screen switch,
        /// ED 2, ED 3, and RIS, for arbitrary bytes.
        #[test]
        fn the_watcher_agrees_with_the_screen(
            parts in proptest::collection::vec(differential_fragment(), 0..40),
        ) {
            let stream = [ARM.to_vec(), parts.concat()].concat();
            let outcome = check_against_screen(&stream);
            proptest::prop_assert_eq!(outcome, Ok(()));
        }
    }

    /// Scans `bytes` to the end and returns every stop with the offset of its final byte,
    /// plus the flags of all scans together.
    fn scan_all(watcher: &mut Watcher, bytes: &[u8]) -> (Vec<(usize, Stop)>, Scan) {
        let mut stops = Vec::new();
        let mut total = Scan::default();
        let mut pos = 0;
        while pos < bytes.len() {
            let scan = watcher.scan(&bytes[pos..], StopAt::default());
            assert!(scan.len > 0, "a scan of non-empty input makes progress");
            pos += scan.len;
            total.touch |= scan.touch;
            total.draw |= scan.draw;
            total.bell |= scan.bell;
            total.heavy += scan.heavy;
            total.line_ops += scan.line_ops;
            total.units += scan.units;
            if let Some(stop) = scan.stop {
                stops.push((pos - 1, stop));
            }
        }
        total.len = pos;
        (stops, total)
    }

    fn stops(bytes: &[u8]) -> Vec<(usize, Stop)> {
        scan_all(&mut Watcher::default(), bytes).0
    }

    fn flags(bytes: &[u8]) -> (bool, bool, bool) {
        let (_, scan) = scan_all(&mut Watcher::default(), bytes);
        (scan.touch, scan.draw, scan.bell)
    }

    /// (grid-wide sequences, row-wide sequences, repeated characters) of `bytes`.
    fn costs(bytes: &[u8]) -> (u16, u16, u32) {
        let (_, scan) = scan_all(&mut Watcher::default(), bytes);
        (scan.heavy, scan.line_ops, scan.units)
    }

    const ALT: Stop = Stop::Special(Special::AltSwitch);
    const ED2: Stop = Stop::Special(Special::Clear { scrollback: false });
    const ED3: Stop = Stop::Special(Special::Clear { scrollback: true });
    const RIS: Stop = Stop::Special(Special::Reset);

    #[test]
    fn alt_screen_switches_are_found_at_their_final_byte() {
        assert_eq!(stops(b"ab\x1b[?1049hcd"), [(9, ALT)]);
        assert_eq!(stops(b"\x1b[?1049l"), [(7, ALT)]);
        assert_eq!(stops(b"\x1b[?47h\x1b[?1047l"), [(5, ALT), (13, ALT)]);
        // Among other parameters, with sub-parameters, and with leading zeros.
        assert_eq!(stops(b"\x1b[?25;1049;2004h"), [(15, ALT)]);
        assert_eq!(stops(b"\x1b[?01049h"), [(8, ALT)]);
        assert_eq!(stops(b"\x1b[?1049:7h"), [(9, ALT)]);
        // C0 controls inside the sequence are executed and do not end it.
        assert_eq!(stops(b"\x1b[?10\r\n49h"), [(9, ALT)]);
    }

    #[test]
    fn sequences_that_only_look_like_alt_screen_switches_are_not_reported() {
        for bytes in [
            &b"\x1b[1049h"[..],    // not private
            b"\x1b[?1049$h",       // an intermediate
            b"\x1b[?7:1049h",      // 1049 is a sub-parameter
            b"\x1b[?1049\x18h",    // cancelled
            b"\x1b[?1049\x1bh",    // restarted by ESC
            b"\x1b]0;[?1049h\x07", // inside an OSC string
        ] {
            let found: Vec<_> = stops(bytes).into_iter().filter(|(_, stop)| *stop == ALT).collect();
            assert_eq!(found, [], "{bytes:?}");
        }
        // An ESC ends an OSC string, so the sequence after it counts.
        assert_eq!(stops(b"\x1b]0;\x1b[?1049h"), [(11, ALT)]);
        // More than 32 values: the VT parser ignores the whole sequence.
        let mut long = b"\x1b[?1049".to_vec();
        long.extend(b";1".repeat(32));
        long.push(b'h');
        assert_eq!(stops(&long), []);
        let mut fits = b"\x1b[?1049".to_vec();
        fits.extend(b";1".repeat(31));
        fits.push(b'h');
        assert_eq!(stops(&fits), [(fits.len() - 1, ALT)]);
        // Inside string sequences nothing is interpreted.
        assert_eq!(stops(b"\x1bP1$r\x1b[?1049h"), [(12, ALT)], "the ESC ends the DCS");
        assert_eq!(stops(b"\x1bP1$r[?1049h\x1b\\"), []);
        assert_eq!(stops(b"\x1b^[?1049h\x1b\\\x1bX\x1b[2J"), [(16, ED2)]);
    }

    #[test]
    fn full_clears_and_resets_are_found() {
        assert_eq!(stops(b"\x1b[H\x1b[2J\x1b[3J"), [(6, ED2), (10, ED3)]);
        assert_eq!(stops(b"\x1b[2;5J"), [(5, ED2)], "only the first parameter counts");
        assert_eq!(stops(b"\x1b[J\x1b[0J\x1b[1J\x1b[4J\x1b[?2J\x1b[2 J"), []);
        assert_eq!(stops(b"\x1bc"), [(1, RIS)]);
        assert_eq!(stops(b"\x1b\x1bc"), [(2, RIS)]);
        assert_eq!(stops(b"\x1b(c\x1b#c"), [], "with an intermediate it is not RIS");
        assert_eq!(stops(b"\x1b(\x1bc"), [(3, RIS)]);
    }

    #[test]
    fn titles_are_sanitised_bounded_and_stacked() {
        let mut watcher = Watcher::default();
        let (found, _) = scan_all(&mut watcher, b"\x1b]0;  build: ok\x07x\x1b]2;two\x1b\\");
        assert_eq!(found, [(15, Stop::TitleChanged), (24, Stop::TitleChanged)]);
        assert_eq!(watcher.title(), Some("two"));

        // The same title again is no change; OSC 1 and other numbers are not titles.
        let (found, _) = scan_all(&mut watcher, b"\x1b]2;two\x07\x1b]1;icon\x07\x1b]4;1;red\x07");
        assert_eq!(found, []);

        // Control characters are removed, invalid UTF-8 is replaced, length is limited.
        scan_all(&mut watcher, b"\x1b]2;a\x01b\xffc\x07");
        assert_eq!(watcher.title(), Some("ab\u{fffd}c"));
        let mut long = b"\x1b]0;".to_vec();
        long.extend(std::iter::repeat_n(b'x', 3 * MAX_TITLE_BYTES));
        long.push(BEL);
        scan_all(&mut watcher, &long);
        assert_eq!(watcher.title().map(str::len), Some(MAX_TITLE_CHARS));
        assert!(watcher.bytes() <= 2 * MAX_TITLE_BYTES + MAX_TITLE_CHARS * 4);

        // Push, change, pop.
        scan_all(&mut watcher, b"\x1b]0;shell\x07\x1b[22;0t\x1b]0;editor\x07");
        assert_eq!(watcher.title(), Some("editor"));
        let (found, _) = scan_all(&mut watcher, b"\x1b[23;0t");
        assert_eq!(found, [(6, Stop::TitleChanged)]);
        assert_eq!(watcher.title(), Some("shell"));
        assert_eq!(scan_all(&mut watcher, b"\x1b[23t").0, [], "an empty stack changes nothing");

        // The stack is bounded.
        for _ in 0..10 * MAX_TITLE_STACK {
            scan_all(&mut watcher, b"\x1b[22t");
        }
        assert_eq!(watcher.title_stack.len(), MAX_TITLE_STACK);

        // An empty title is no title, and RIS forgets everything.
        scan_all(&mut watcher, b"\x1b]0;\x07");
        assert_eq!(watcher.title(), None);
        scan_all(&mut watcher, b"\x1b]0;again\x07");
        assert!(watcher.reset_title());
        assert_eq!(watcher.title(), None);
        assert!(watcher.title_stack.is_empty());
    }

    #[test]
    fn bytes_are_classified_by_their_effect() {
        // (touch, draw, bell)
        for silent in [
            &b"\x1b[?2004h\x1b[?25l\x1b[4h"[..],
            b"\x1b[0;1;38;2;1;2;3m\x1b[m",
            b"\x1b]0;title\x07\x1b]8;;http://x\x1b\\",
            b"\x1b=\x1b>\x1b(B\x1b)0\x1b7\x1bH",
            b"\x1b[6n\x1b[c\x1b[>c\x1b[?2026$p\x1b[4$p",
            b"\x1b[2 q\x1b[>5u\x1b[<u\x1b[=1;1u\x1b[?u\x1b[s\x1b[22t\x1b[?5W",
            b"\x1bP+q544e\x1b\\\x1b^pm\x1b\\",
            b"\x00\x0e\x0f\x18\x1a\x7f",
            // Saving the cursor changes nothing that shows.
            b"\x1b[?1048h",
        ] {
            assert_eq!(flags(silent), (false, false, false), "{silent:?}");
        }
        assert_eq!(flags(b"\x07"), (false, false, true));
        assert_eq!(flags(b"\x1b]0;t\x07"), (false, false, false), "BEL ends the OSC");
        assert_eq!(flags(b"\x1b[\x07m"), (false, false, true), "BEL inside a CSI rings");
        for touching in [
            &b"\r"[..],
            b"\n",
            b"\x08",
            b"\t",
            b"\x1b[H",
            b"\x1b[5A",
            b"\x1b[K",
            b"\x1b[J",
            b"\x1b[1J",
            b"\x1b8",
            b"\x1bM",
            b"\x1bD",
            b"\x1b[r",
            b"\x1b[u",
            b"\x1b[3S",
            // A CR inside a CSI moves the cursor.
            b"\x1b[3\rm",
            // Restoring the cursor moves it; origin mode homes it, set or reset; column mode
            // erases the screen.
            b"\x1b[?1048l",
            b"\x1b[?6h",
            b"\x1b[?6l",
            b"\x1b[?25;6h",
            b"\x1b[?3h",
            b"\x1b[?3l",
            // Unknown and ignored sequences.
            b"\x1b[5y",
            b"\x1b[1<m",
        ] {
            assert_eq!(flags(touching), (true, false, false), "{touching:?}");
        }
        for draws in [&b"x"[..], b" ", "\u{e9}".as_bytes(), b"\xff", b"\x1b[5b", b"\x1b#8"] {
            assert_eq!(flags(draws), (true, true, false), "{draws:?}");
        }
    }

    #[test]
    fn the_pen_background_flag_is_never_wrongly_off() {
        let flag = |bytes: &[u8]| {
            let mut watcher = Watcher::default();
            scan_all(&mut watcher, bytes);
            watcher.pen_background_may_show()
        };
        assert!(!flag(b"text\x1b[1;31m\x1b[39m\x1b[4:3m"), "foreground and attributes only");
        for sets in [
            &b"\x1b[41m"[..],
            b"\x1b[1;44;33m",
            b"\x1b[48;5;17m",
            b"\x1b[48:2::1:2:3m",
            b"\x1b[103m",
            b"\x1b[0;45m",
            // A saved pen comes back: with DECRC, `CSI u`, DECRST 1048, or the alt screen.
            b"\x1b8",
            b"\x1b[u",
            b"\x1b[?1048l",
            b"\x1b[?1049l",
        ] {
            assert!(flag(sets), "{sets:?}");
        }
        for resets in [&b"\x1b[41m\x1b[m"[..], b"\x1b[41m\x1b[0m", b"\x1b[41m\x1bc"] {
            assert!(!flag(resets), "{resets:?}");
        }
        // Only a reset on its own turns it off: anything else might leave a colour.
        for keeps in [&b"\x1b[41m\x1b[49m"[..], b"\x1b[41m\x1b[0;1m", b"\x1b[41m\x1b[;m"] {
            assert!(flag(keeps), "{keeps:?}");
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 3000,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// SGR sequences taken whole have exactly the effect they have when the state machine
        /// walks them: same flags, same pen background, same state.
        #[test]
        fn sgr_sequences_taken_whole_equal_the_state_machine(
            parts in proptest::collection::vec(
                proptest::prop_oneof![
                    6 => (
                        proptest::collection::vec(
                            (
                                proptest::prop_oneof![
                                    proptest::sample::select(vec![0u32, 1, 31, 38, 39, 40, 44, 48, 49, 100, 107, 108, 70_000]).prop_map(Some),
                                    proptest::strategy::Just(None),
                                ],
                                proptest::sample::select(vec![";", ":"]),
                            ),
                            0..36,
                        ),
                        proptest::sample::select(vec!["m", "K", " m", "?m", "\rm", ""]),
                    )
                        .prop_map(|(values, last)| {
                            let mut out = b"\x1b[".to_vec();
                            let count = values.len();
                            for (index, (value, separator)) in values.into_iter().enumerate() {
                                if let Some(value) = value {
                                    out.extend(value.to_string().into_bytes());
                                }
                                if index + 1 < count {
                                    out.extend(separator.as_bytes());
                                }
                            }
                            out.extend(last.as_bytes());
                            out
                        }),
                    2 => proptest::sample::select(vec![
                        &b"text\r\n"[..], b"\x1b[K", b"\x1b", b"\x1b[", b"\x1b]0;t\x07", b"\x18", b"\x1bc",
                    ])
                    .prop_map(<[u8]>::to_vec),
                ],
                0..12,
            ),
            cut in proptest::prelude::any::<usize>(),
        ) {
            let stream: Vec<u8> = parts.concat();
            let cut = cut % (stream.len() + 1);
            let mut whole = Watcher::default();
            let mut stepwise = Watcher { stepwise_sgr: true, ..Watcher::default() };
            for piece in [&stream[..cut], &stream[cut..]] {
                let (stops, flags) = scan_all(&mut whole, piece);
                let (expected_stops, expected) = scan_all(&mut stepwise, piece);
                proptest::prop_assert_eq!(stops, expected_stops);
                proptest::prop_assert_eq!(
                    (flags.touch, flags.draw, flags.bell, flags.heavy, flags.line_ops, flags.units),
                    (expected.touch, expected.draw, expected.bell, expected.heavy, expected.line_ops, expected.units)
                );
                proptest::prop_assert_eq!(
                    whole.pen_background_may_show(),
                    stepwise.pen_background_may_show()
                );
                proptest::prop_assert_eq!(whole.state, stepwise.state);
                proptest::prop_assert_eq!(whole.at_safe_point(), stepwise.at_safe_point());
            }
        }
    }

    #[test]
    fn sequences_report_what_they_cost_the_screen() {
        // (grid-wide, row-wide, repeated characters)
        assert_eq!(costs(b"plain text\r\n\x1b[31m\x1b[5;5H"), (0, 0, 0));
        assert_eq!(costs(b"\x1b[J\x1b[1J\x1b[5S\x1b[2L\x1b[M\x1b[T\x1b#8\x1b[?3h"), (8, 0, 0));
        assert_eq!(costs(b"\x1b[K\x1b[5X\x1b[P\x1b[@\x1bM\x1b[5y"), (0, 6, 0));
        assert_eq!(costs(b"x\x1b[b\x1b[500b\x1b[0b"), (0, 0, 502));
        assert_eq!(costs(b"\x1b[65535b\x1b[99999b"), (0, 0, 131_070));
        // Tabs walk to a tab stop, at most across the row.
        assert_eq!(costs(b"a\tb\t\t\x1b[3I\x1b[Z\x1b[\tm"), (0, 6, 0));
    }

    #[test]
    fn a_scan_stops_where_it_is_asked_to() {
        let mut watcher = Watcher::default();
        let draw = StopAt { draw: true, ..StopAt::default() };
        let scan = watcher.scan(b"\x1b[?25l\x1b[m\r\n\x1b[Hxy", draw);
        assert_eq!((scan.len, scan.touch, scan.draw), (15, true, true));
        let scan = watcher.scan(b"y\x1b[31m\x1b[4bz", draw);
        assert_eq!((scan.len, scan.draw), (1, true));
        let scan = watcher.scan(b"\x1b[31m\x1b[4bz", draw);
        assert_eq!((scan.len, scan.draw, scan.units), (9, true, 4), "REP draws");
        let touch = StopAt { touch: true, ..StopAt::default() };
        // With the default pen a touching byte cannot paint: no stop.
        let scan = watcher.scan(b"\r\n\x1b[K\x1b[41m\x00\x1b[K\r\n", touch);
        assert_eq!((scan.len, scan.touch, scan.probe), (14, true, true), "after the second erase");
        let scan = watcher.scan(b"\x07\r\n", touch);
        assert_eq!((scan.len, scan.probe), (2, true), "after the first control that moves");
        let scan = watcher.scan(b"\x1b[m\r\n\x1b[K", touch);
        assert_eq!((scan.len, scan.touch, scan.probe), (8, true, false), "the pen was reset");

        // A safe point is between sequences and between characters.
        let safe = StopAt { safe: true, ..StopAt::default() };
        let mut watcher = Watcher::default();
        assert!(watcher.at_safe_point());
        assert_eq!(watcher.scan(b"\x1b[3", StopAt::default()).len, 3);
        assert!(!watcher.at_safe_point());
        assert_eq!(watcher.scan(b"1mxyz", safe).len, 2);
        assert!(watcher.at_safe_point());
        assert_eq!(watcher.scan(b"a\xe4\xb8", StopAt::default()).len, 3);
        assert!(!watcher.at_safe_point());
        assert_eq!(watcher.scan(b"\xadbc", safe).len, 1);
        assert!(watcher.at_safe_point());
        watcher.scan(b"\x1b]0;x", StopAt::default());
        watcher.cancel();
        assert!(watcher.at_safe_point());
    }

    /// Indicative only: dev profile, shared machine. Run with `--no-capture` to see the figure.
    #[test]
    fn scan_speed_is_measured() {
        let line = b"The quick brown fox jumps over the lazy dog 0123456789 abcdefghij\r\n";
        let text = line.repeat(2 * 1024 * 1024 / line.len());
        let mut watcher = Watcher::default();
        let start = std::time::Instant::now();
        let mut scanned = 0;
        for piece in text.chunks(1024) {
            let mut rest = piece;
            while !rest.is_empty() {
                let scan = watcher.scan(rest, StopAt::default());
                assert_eq!(scan.stop, None);
                scanned += scan.len;
                rest = &rest[scan.len..];
            }
        }
        let seconds = start.elapsed().as_secs_f64().max(1e-9);
        assert_eq!(scanned, text.len());
        println!(
            "watcher alone: {:.0} MiB/s of plain text in 1,024-byte slices",
            text.len() as f64 / (1024.0 * 1024.0) / seconds
        );
    }

    proptest::proptest! {
        /// Stops and titles do not depend on how the stream is split (spec §5.3).
        #[test]
        fn scanning_is_independent_of_splits(
            parts in proptest::collection::vec(
                proptest::prop_oneof![
                    proptest::strategy::Just(b"\x1b[?1049h".to_vec()),
                    proptest::strategy::Just(b"\x1b[?47l".to_vec()),
                    proptest::strategy::Just(b"\x1b[2J".to_vec()),
                    proptest::strategy::Just(b"\x1b[3J".to_vec()),
                    proptest::strategy::Just(b"\x1bc".to_vec()),
                    proptest::strategy::Just(b"\x1b]0;t\xc3\xa9\x07".to_vec()),
                    proptest::strategy::Just(b"\x1b]2;u\x1b\\".to_vec()),
                    proptest::strategy::Just(b"\x1b[22t".to_vec()),
                    proptest::strategy::Just(b"\x1b[23t".to_vec()),
                    proptest::strategy::Just(b"\x1bP".to_vec()),
                    proptest::strategy::Just(b"\x18".to_vec()),
                    proptest::collection::vec(proptest::prelude::any::<u8>(), 0..6),
                ],
                0..12,
            ),
            cuts in proptest::collection::vec(proptest::prelude::any::<usize>(), 0..6),
        ) {
            let stream: Vec<u8> = parts.concat();
            let mut whole = Watcher::default();
            let (expected, expected_flags) = scan_all(&mut whole, &stream);

            let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % (stream.len() + 1)).collect();
            cuts.push(stream.len());
            cuts.sort_unstable();
            let mut split = Watcher::default();
            let mut found = Vec::new();
            let mut flags = Scan::default();
            let mut start = 0;
            for cut in cuts {
                let (stops, scan) = scan_all(&mut split, &stream[start..cut]);
                found.extend(stops.into_iter().map(|(at, stop)| (at + start, stop)));
                flags.touch |= scan.touch;
                flags.draw |= scan.draw;
                flags.bell |= scan.bell;
                flags.heavy += scan.heavy;
                flags.line_ops += scan.line_ops;
                flags.units += scan.units;
                start = cut;
            }
            proptest::prop_assert_eq!(found, expected);
            proptest::prop_assert_eq!(split.title(), whole.title());
            proptest::prop_assert_eq!(
                (flags.touch, flags.draw, flags.bell),
                (expected_flags.touch, expected_flags.draw, expected_flags.bell)
            );
            proptest::prop_assert_eq!(
                (flags.heavy, flags.line_ops, flags.units),
                (expected_flags.heavy, expected_flags.line_ops, expected_flags.units)
            );
            proptest::prop_assert_eq!(split.at_safe_point(), whole.at_safe_point());
        }
    }
}
