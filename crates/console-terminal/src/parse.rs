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
//!   and DCS data they are payload. `alacritty_terminal`'s parser (vte 0.15) ignores 8-bit
//!   controls everywhere, so following them is a switch ([`Follower::new`]).

pub(crate) const ESC: u8 = 0x1b;
pub(crate) const CAN: u8 = 0x18;
pub(crate) const SUB: u8 = 0x1a;
const BEL: u8 = 0x07;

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
    /// A control sequence: its private marker and single numeric parameter so far.
    Csi {
        marker: Option<u8>,
        param: Option<u32>,
        started: bool,
    },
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

/// A control sequence that ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Csi {
    /// The final byte.
    pub(crate) last: u8,
    /// The private marker (`<`, `=`, `>`, `?`) the parameters started with, if any.
    pub(crate) marker: Option<u8>,
    /// The only parameter when the sequence had one plain number and no intermediate (no
    /// number is 0), else `None`.
    pub(crate) param: Option<u32>,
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
    /// A follower in the ground state. `c1`: the library acts on 8-bit C1 controls inside
    /// sequences and strings.
    pub(crate) fn new(c1: bool) -> Self {
        Self { state: State::Ground, c1 }
    }

    /// In the ground state: the next byte is text or a C0 control unless it is `ESC`.
    #[cfg(any(test, feature = "ghostty"))]
    #[inline]
    pub(crate) fn at_ground(&self) -> bool {
        self.state == State::Ground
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
                    0x9b => State::Csi { marker: None, param: Some(0), started: false },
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
                    self.state = State::Csi { marker: None, param: Some(0), started: false };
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
            State::Csi { marker, param, started } => {
                let (marker, param) = match byte {
                    b'0'..=b'9' => (
                        marker,
                        param.and_then(|value| {
                            value.checked_mul(10)?.checked_add(u32::from(byte - b'0'))
                        }),
                    ),
                    0x3c..=0x3f if !started => (Some(byte), param),
                    0x40..=0x7e => {
                        self.state = State::Ground;
                        return Step::Csi(Csi { last: byte, marker, param });
                    }
                    // Another parameter, a sub-parameter, a late marker, an intermediate.
                    0x20..=0x3f => (marker, None),
                    // C0 controls are executed; DEL and other high bytes are ignored.
                    _ => return Step::None,
                };
                self.state = State::Csi { marker, param, started: true };
                Step::None
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(c1: bool, bytes: &[u8]) -> Vec<(usize, Step)> {
        let mut follower = Follower::new(c1);
        bytes
            .iter()
            .enumerate()
            .map(|(index, &byte)| (index, follower.step(byte)))
            .filter(|(_, step)| *step != Step::None)
            .collect()
    }

    fn csi(last: u8, marker: Option<u8>, param: Option<u32>) -> Step {
        Step::Csi(Csi { last, marker, param })
    }

    #[test]
    fn control_sequences_are_followed() {
        assert_eq!(
            steps(true, b"a\x1b[2Jb\x1b[?1049h\x1b[1;2r\x1b[02J\x1bc"),
            vec![
                (1, Step::Started),
                (4, csi(b'J', None, Some(2))),
                (6, Step::Started),
                (13, csi(b'h', Some(b'?'), Some(1049))),
                (14, Step::Started),
                (19, csi(b'r', None, None)),
                (20, Step::Started),
                (24, csi(b'J', None, Some(2))),
                (25, Step::Started),
                (26, Step::Esc(b'c')),
            ]
        );
        // A late marker or an intermediate leaves no single parameter; CAN cancels.
        assert_eq!(steps(true, b"\x1b[2?J")[1], (4, csi(b'J', None, None)));
        assert_eq!(steps(true, b"\x1b[2 J")[1], (4, csi(b'J', None, None)));
        assert_eq!(steps(true, b"\x1b[2\x18J"), vec![(0, Step::Started)]);
        assert_eq!(steps(true, b"\x1b[4294967298J")[1].1, csi(b'J', None, None));
    }

    #[test]
    fn eight_bit_controls_act_only_inside_sequences() {
        // ESC 0x9B starts a control sequence; so does 0x9B inside one.
        assert_eq!(steps(true, b"\x1b\x9b3J")[2], (3, csi(b'J', None, Some(3))));
        assert_eq!(steps(true, b"\x1b[1\x9b2J")[2], (5, csi(b'J', None, Some(2))));
        // Inside an APC string 0x9B ends it and starts a control sequence.
        assert_eq!(steps(true, b"\x1b_G\x9b2J")[2], (5, csi(b'J', None, Some(2))));
        // In the ground state and inside OSC or DCS data they are data.
        assert!(steps(true, b"\x9b2J").is_empty());
        assert_eq!(steps(true, b"\x1b]0;\x9b2J"), vec![(0, Step::Started)]);
        assert_eq!(steps(true, b"\x1bPq\x9b2J"), vec![(0, Step::Started)]);
        // A DCS header still honours them.
        assert_eq!(steps(true, b"\x1bP1\x9b2J")[2], (5, csi(b'J', None, Some(2))));
        // Without the switch they are ignored everywhere.
        assert_eq!(steps(false, b"\x1b\x9b3J"), vec![(0, Step::Started), (2, Step::Esc(b'3'))]);
        assert_eq!(steps(false, b"\x1b_G\x9b2J"), vec![(0, Step::Started)]);
    }

    #[test]
    fn strings_end_at_their_terminators() {
        let mut follower = Follower::new(true);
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
}
