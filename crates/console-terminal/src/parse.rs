//! Follows the parser state of a VT stream just far enough to find, at their exact byte
//! positions, the sequences Console acts on itself: erases (the emulator adapter) and sequences
//! that can change the libghostty-vt scrollback, active screen, or size (that backend).
//!
//! The states and transitions are those of the DEC parser (vt100.net) as libghostty-vt 1.0.1
//! implements them (`src/terminal/parse_table.zig` of the pinned source):
//!
//! * In the ground state the libraries decode UTF-8. Bytes 0x80–0x9F are UTF-8 data there; a
//!   C1 control decoded from UTF-8 is ignored.
//! * `ESC` starts an escape sequence from any state; CAN and SUB return to ground. C0 controls
//!   inside a sequence are executed without ending it.
//! * Inside an escape sequence, a control sequence, a DCS header, or an SOS/PM/APC string, an
//!   8-bit C1 control acts like its 7-bit form: 0x9B starts a control sequence, 0x90 a DCS, 0x9D
//!   an OSC, 0x98/0x9E/0x9F an SOS/PM/APC string, and the others end the sequence. Inside OSC
//!   and DCS data they are payload.
//!
//! The vte 0.15 parser differs in two ways that matter here, so the
//! follower takes the library's [`ParserDialect`]: it ignores 8-bit controls everywhere, and it
//! reads parameters differently (see [`Csi::erase_display`]).

/// Whose escape-sequence parser a library uses, so that the emulator adapter finds the erases
/// exactly as the library reads them ([`crate::VtScreen::PARSER`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParserDialect {
    /// libghostty-vt 1.0.1: the DEC state table with 8-bit C1 controls acting inside
    /// sequences and SOS/PM/APC strings; `CSI … J` takes exactly one parameter (a trailing `;`
    /// adds none), no `:` separator, and an optional `?` (selective erase).
    Ghostty,
    /// vte 0.15: 8-bit controls ignored; `CSI … J` takes the first
    /// parameter and ignores the rest; `CSI ? … J` is not an erase.
    Vte,
}

impl ParserDialect {
    /// Whether 8-bit C1 controls act inside sequences and strings.
    pub fn eight_bit_controls(self) -> bool {
        self == Self::Ghostty
    }
}

pub(crate) const ESC: u8 = 0x1b;
pub(crate) const CAN: u8 = 0x18;
pub(crate) const SUB: u8 = 0x1a;
pub(crate) const BEL: u8 = 0x07;

/// Whether `byte` is an 8-bit C1 control.
#[inline]
pub(crate) fn is_c1(byte: u8) -> bool {
    (0x80..=0x9f).contains(&byte)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    /// After `ESC` and an intermediate byte (`ESC ( [` designates a character set).
    EscapeIntermediate,
    /// A control sequence, as far as it was read.
    Csi(Csi),
    /// A DCS before its final byte.
    DcsHeader {
        intermediate: bool,
        params: bool,
    },
    /// OSC (`osc`) or DCS data: payload until a terminator.
    Payload {
        osc: bool,
    },
    /// An SOS, PM, or APC string.
    String,
}

/// A control sequence: what the libraries' dispatch rules need of it. While the sequence is
/// open, `last` is 0 and `count` does not include the parameter being read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Csi {
    /// The final byte.
    pub(crate) last: u8,
    /// The private marker (`<`, `=`, `>`, `?`) the parameters started with, if any.
    pub(crate) marker: Option<u8>,
    /// The digits before the first `;` or `:`, saturating at `u16::MAX` as both libraries do.
    pub(crate) first: u16,
    /// The digits between the first and the second separator, saturating.
    pub(crate) second: u16,
    /// Mode 9001 (win32-input-mode) came among the parameters.
    pub(crate) win32_input: bool,
    /// Parameters as libghostty-vt counts them: every separator ends one, and digits after the
    /// last separator make one more.
    pub(crate) count: u8,
    /// A `:` separator came.
    pub(crate) colon: bool,
    /// An intermediate byte (0x20–0x2F) came.
    pub(crate) intermediate: bool,
    /// Both parsers drop the sequence: a marker after the start, or a parameter byte after an
    /// intermediate.
    pub(crate) ignored: bool,
    /// A separator came.
    separated: bool,
    /// The parameter being read, saturating.
    value: u16,
    /// Mode 40 came among the parameters so far.
    forty: bool,
    /// Mode 3 came before any 40, or after one (DECCOLM, see [`Csi::deccolm_runs`]).
    three_before_forty: bool,
    three_after_forty: bool,
    /// Digits came since the last separator (or the start).
    digits: bool,
    /// A parameter, marker, or intermediate byte came.
    started: bool,
}

impl Csi {
    /// The `Ps` of the erase in display this sequence is when `dialect` reads it (`CSI Ps J`,
    /// with libghostty-vt also `CSI ? Ps J`), or `None` when it is no erase.
    pub(crate) fn erase_display(&self, dialect: ParserDialect) -> Option<u16> {
        if self.last != b'J' || self.ignored || self.intermediate {
            return None;
        }
        match dialect {
            ParserDialect::Ghostty => {
                if self.colon || !matches!(self.marker, None | Some(b'?')) {
                    return None;
                }
                match self.count {
                    0 => Some(0),
                    1 => Some(self.first),
                    _ => None,
                }
            }
            ParserDialect::Vte => self.marker.is_none().then_some(self.first),
        }
    }

    /// A private mode set, reset, or restore (`CSI ? Pm h`, `l`, `r`) that both parsers carry
    /// out.
    pub(crate) fn private_mode(&self) -> bool {
        self.marker == Some(b'?')
            && matches!(self.last, b'h' | b'l' | b'r')
            && !self.ignored
            && !self.intermediate
    }

    /// Whether this private mode sequence makes libghostty-vt carry out DECCOLM, which resizes
    /// and erases the screen: mode 3 among the parameters while mode 40 allows it. Modes are
    /// set in parameter order; `allowed_before` and `allowed_after` are mode 40 before and after
    /// the sequence (after a restore, mode 40 has its restored value).
    pub(crate) fn deccolm_runs(&self, allowed_before: bool, allowed_after: bool) -> bool {
        if !self.private_mode() {
            return false;
        }
        let after_forty = match self.last {
            b'h' => true,
            b'l' => false,
            _ => allowed_after,
        };
        (self.three_before_forty && allowed_before) || (self.three_after_forty && after_forty)
    }

    /// The xterm `modifyOtherKeys` level this sequence sets (XTMODKEYS `CSI > 4 ; Pv m`, and
    /// `CSI > 4 n`, which disables it), or `None` when it is not about `modifyOtherKeys`. A
    /// missing value and `CSI > m` (every resource) set the initial value 0 (xterm ctlseqs,
    /// "XTMODKEYS" and "XTMODKEYS disable").
    pub(crate) fn modify_other_keys(&self) -> Option<u16> {
        if self.marker != Some(b'>') || self.ignored || self.intermediate || self.colon {
            return None;
        }
        match (self.last, self.count, self.first) {
            (b'm', 0, _) => Some(0),
            (b'm', 1, 4) => Some(0),
            (b'm', _, 4) => Some(self.second),
            (b'n', 1.., 4) => Some(0),
            _ => None,
        }
    }

    /// Ends the parameter being read: notes modes 3, 40, and 9001.
    #[inline]
    fn end_parameter(&mut self) {
        match self.value {
            40 => self.forty = true,
            3 if self.forty => self.three_after_forty = true,
            3 => self.three_before_forty = true,
            9001 => self.win32_input = true,
            _ => {}
        }
        self.value = 0;
    }

    /// Takes one byte of an open sequence; returns the finished sequence at its final byte.
    #[inline]
    fn take(&mut self, byte: u8) -> Option<Csi> {
        match byte {
            b'0'..=b'9' => {
                self.ignored |= self.intermediate;
                let digit = u16::from(byte - b'0');
                if !self.separated {
                    self.first = self.first.saturating_mul(10).saturating_add(digit);
                } else if self.count == 1 {
                    self.second = self.second.saturating_mul(10).saturating_add(digit);
                }
                self.value = self.value.saturating_mul(10).saturating_add(digit);
                self.digits = true;
            }
            b';' | b':' => {
                self.ignored |= self.intermediate;
                self.end_parameter();
                self.count = self.count.saturating_add(1);
                self.colon |= byte == b':';
                self.separated = true;
                self.digits = false;
            }
            0x3c..=0x3f => {
                if self.started {
                    self.ignored = true;
                } else {
                    self.marker = Some(byte);
                }
            }
            0x20..=0x2f => self.intermediate = true,
            0x40..=0x7e => {
                self.last = byte;
                if self.digits {
                    self.end_parameter();
                    self.count = self.count.saturating_add(1);
                }
                return Some(*self);
            }
            // C0 controls are executed; DEL and other high bytes are ignored.
            _ => return None,
        }
        self.started = true;
        None
    }
}

/// What one byte did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing that matters here.
    None,
    /// A sequence or string started at this byte (`ESC` or an 8-bit introducer).
    Started,
    /// A control sequence ended at this byte.
    Csi(Csi),
    /// An escape sequence without intermediates ended at this byte (`ESC c` is RIS).
    Esc(u8),
}

/// The parser state of one stream; see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Follower {
    state: State,
    c1: bool,
}

impl Follower {
    /// A follower in the ground state for a library with `dialect`.
    pub(crate) fn new(dialect: ParserDialect) -> Self {
        Self { state: State::Ground, c1: dialect.eight_bit_controls() }
    }

    /// In the ground state: the next byte is text or a C0 control unless it is `ESC`.
    #[inline]
    pub(crate) fn at_ground(&self) -> bool {
        self.state == State::Ground
    }

    /// In OSC data (after `ESC ]`, or 0x9D where 8-bit controls act): only `ESC`, BEL, CAN, and
    /// SUB end it.
    #[inline]
    pub(crate) fn in_osc(&self) -> bool {
        self.state == State::Payload { osc: true }
    }

    /// Only `ESC`, CAN, SUB, and BEL can change what follows: text, or string payload in which
    /// 8-bit controls are data.
    #[inline]
    pub(crate) fn passive(&self) -> bool {
        match self.state {
            State::Ground | State::Payload { .. } => true,
            State::String => !self.c1,
            _ => false,
        }
    }

    /// Advances over one byte. Called for every byte of a sequence from other modules, so it
    /// is offered for inlining across codegen units.
    #[inline]
    pub(crate) fn step(&mut self, byte: u8) -> Step {
        match byte {
            ESC => {
                self.state = State::Escape;
                return Step::Started;
            }
            CAN | SUB => {
                self.state = State::Ground;
                return Step::None;
            }
            _ => {}
        }
        match self.state {
            State::Ground => Step::None,
            State::Payload { osc } => {
                if osc && byte == BEL {
                    self.state = State::Ground;
                }
                Step::None
            }
            _ if self.c1 && is_c1(byte) => {
                self.state = match byte {
                    0x9b => State::Csi(Csi::default()),
                    0x90 => State::DcsHeader { intermediate: false, params: false },
                    0x9d => State::Payload { osc: true },
                    0x98 | 0x9e | 0x9f => State::String,
                    _ => {
                        self.state = State::Ground;
                        return Step::None;
                    }
                };
                Step::Started
            }
            State::String => Step::None,
            State::Escape => match byte {
                b'[' => {
                    self.state = State::Csi(Csi::default());
                    Step::None
                }
                b']' => {
                    self.state = State::Payload { osc: true };
                    Step::None
                }
                b'P' => {
                    self.state = State::DcsHeader { intermediate: false, params: false };
                    Step::None
                }
                b'X' | b'^' | b'_' => {
                    self.state = State::String;
                    Step::None
                }
                0x20..=0x2f => {
                    self.state = State::EscapeIntermediate;
                    Step::None
                }
                0x30..=0x7e => {
                    self.state = State::Ground;
                    Step::Esc(byte)
                }
                _ => Step::None,
            },
            State::EscapeIntermediate => {
                if (0x30..=0x7e).contains(&byte) {
                    self.state = State::Ground;
                }
                Step::None
            }
            State::Csi(ref mut csi) => match csi.take(byte) {
                Some(done) => {
                    self.state = State::Ground;
                    Step::Csi(done)
                }
                None => Step::None,
            },
            State::DcsHeader { intermediate, params } => {
                self.state = match byte {
                    0x40..=0x7e => State::Payload { osc: false },
                    0x20..=0x2f => State::DcsHeader { intermediate: true, params },
                    // An ignored DCS: its bytes are payload as well.
                    0x30..=0x3f if intermediate || byte == b':' => State::Payload { osc: false },
                    0x3c..=0x3f if params => State::Payload { osc: false },
                    0x30..=0x3f => State::DcsHeader { intermediate, params: true },
                    _ => return Step::None,
                };
                Step::None
            }
        }
    }
}

/// Where the text after the escape sequence a piece starts with begins: the first byte at which
/// `parse` is back in the ground state (and that is not `ESC`), or the end of the piece.
#[cfg(test)]
pub(crate) fn text_start(parse: &mut Follower, piece: &[u8]) -> usize {
    for (index, &byte) in piece.iter().enumerate() {
        if parse.at_ground() && byte != ESC {
            return index;
        }
        parse.step(byte);
    }
    piece.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GHOSTTY: ParserDialect = ParserDialect::Ghostty;
    const VTE: ParserDialect = ParserDialect::Vte;

    fn steps(dialect: ParserDialect, bytes: &[u8]) -> Vec<(usize, Step)> {
        let mut follower = Follower::new(dialect);
        bytes
            .iter()
            .enumerate()
            .map(|(index, &byte)| (index, follower.step(byte)))
            .filter(|(_, step)| *step != Step::None)
            .collect()
    }

    /// Index of the final byte, final byte, marker, and the erase libghostty-vt and vte read.
    type Found = (usize, u8, Option<u8>, Option<u16>, Option<u16>);

    /// The control sequences in `bytes`.
    fn sequences(bytes: &[u8]) -> Vec<Found> {
        let mut found = Vec::new();
        for (dialect, column) in [(GHOSTTY, 0), (VTE, 1)] {
            for (index, step) in steps(dialect, bytes) {
                if let Step::Csi(csi) = step {
                    let erase = csi.erase_display(dialect);
                    if column == 0 {
                        found.push((index, csi.last, csi.marker, erase, None));
                    } else if let Some(entry) = found.iter_mut().find(|entry| entry.0 == index) {
                        entry.4 = erase;
                    }
                }
            }
        }
        found
    }

    #[test]
    fn control_sequences_are_followed() {
        assert_eq!(
            steps(GHOSTTY, b"a\x1b[2Jb\x1b[?1049h\x1bc")
                .into_iter()
                .map(|(index, step)| match step {
                    Step::Csi(csi) => (index, Some((csi.last, csi.marker))),
                    _ => (index, None),
                })
                .collect::<Vec<_>>(),
            vec![
                (1, None),
                (4, Some((b'J', None))),
                (6, None),
                (13, Some((b'h', Some(b'?')))),
                (14, None),
                (15, None)
            ]
        );
        assert_eq!(steps(GHOSTTY, b"\x1b[2\x18J"), vec![(0, Step::Started)], "CAN cancels");
        assert_eq!(steps(GHOSTTY, b"\x1bc")[1], (1, Step::Esc(b'c')));
    }

    /// The parameter rules of the two libraries (libghostty-vt `Parser.zig` and `stream.zig`;
    /// vte `lib.rs` and `ansi.rs`).
    #[test]
    fn erases_follow_each_librarys_parameter_rules() {
        for (bytes, ghostty, vte) in [
            (&b"\x1b[J"[..], Some(0), Some(0)),
            (b"\x1b[2J", Some(2), Some(2)),
            (b"\x1b[02J", Some(2), Some(2)),
            (b"\x1b[3;J", Some(3), Some(3)),
            (b"\x1b[2;J", Some(2), Some(2)),
            (b"\x1b[;2J", None, Some(0)),
            (b"\x1b[3;5J", None, Some(3)),
            (b"\x1b[2:5J", None, Some(2)),
            (b"\x1b[?2J", Some(2), None),
            (b"\x1b[?3J", Some(3), None),
            (b"\x1b[>2J", None, None),
            (b"\x1b[2?J", None, None),
            (b"\x1b[2 J", None, None),
            (b"\x1b[ 2J", None, None),
            (b"\x1b[2\n\nJ", Some(2), Some(2)),
            (b"\x1b[4294967298J", Some(u16::MAX), Some(u16::MAX)),
        ] {
            let found = sequences(bytes);
            assert_eq!(found.len(), 1, "{bytes:?}");
            assert_eq!((found[0].3, found[0].4), (ghostty, vte), "{bytes:?}");
        }
    }

    #[test]
    fn eight_bit_controls_act_only_inside_sequences() {
        // ESC 0x9B starts a control sequence; so does 0x9B inside one.
        assert_eq!(sequences(b"\x1b\x9b3J"), vec![(3, b'J', None, Some(3), None)]);
        // vte ignores the 0x9B and reads `CSI 12 J`.
        assert_eq!(sequences(b"\x1b[1\x9b2J"), vec![(5, b'J', None, Some(2), Some(12))]);
        // Inside an APC string 0x9B ends it and starts a control sequence.
        assert_eq!(sequences(b"\x1b_G\x9b2J"), vec![(5, b'J', None, Some(2), None)]);
        // In the ground state and inside OSC or DCS data they are data.
        assert!(sequences(b"\x9b2J").is_empty());
        assert!(sequences(b"\x1b]0;\x9b2J").is_empty());
        assert!(sequences(b"\x1bPq\x9b2J").is_empty());
        // A DCS header still honours them.
        assert_eq!(sequences(b"\x1bP1\x9b2J"), vec![(5, b'J', None, Some(2), None)]);
        // Without them (vte) these are other sequences or text.
        assert_eq!(steps(VTE, b"\x1b\x9b3J"), vec![(0, Step::Started), (2, Step::Esc(b'3'))]);
        assert_eq!(steps(VTE, b"\x1b_G\x9b2J"), vec![(0, Step::Started)]);
    }

    #[test]
    fn strings_end_at_their_terminators() {
        let mut follower = Follower::new(GHOSTTY);
        for &byte in b"\x1b]0;title\x07" {
            follower.step(byte);
        }
        assert!(follower.at_ground());
        for &byte in b"\x1bPq#0\x07" {
            follower.step(byte);
        }
        assert!(!follower.at_ground() && follower.passive(), "BEL does not end DCS data");
        follower.step(CAN);
        assert!(follower.at_ground());
    }

    #[test]
    fn the_text_after_a_sequence_starts_where_the_parser_is_back_in_ground() {
        let start = |piece: &[u8]| text_start(&mut Follower::new(GHOSTTY), piece);
        assert_eq!(start(b"\x1b[?3htext"), 5);
        assert_eq!(start(b"\x1b[?3h"), 5);
        assert_eq!(start(b"\x1b[?3"), 4);
        assert_eq!(start(b"text"), 0);
        assert_eq!(start(b"\x1b]0;t\x07x"), 6);
    }
}
