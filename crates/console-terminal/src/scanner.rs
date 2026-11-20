//! Position-exact marker pre-scanner (spec §5.3, §5.4 rules 4–5, §6.4).
//!
//! Neither VT-library candidate reports OSC 133, OSC 7, the private OSC 7711, or APC at the byte
//! position where it occurred (ADR-103). The [`MarkerScanner`] therefore sits in front of the VT
//! library and splits a PTY byte stream into plain VT bytes and [`Marker`]s, in stream order.
//!
//! # Rules
//!
//! * Only 7-bit introducers are recognised: `ESC ]` (OSC) and `ESC _` (APC). An `ESC` always
//!   starts a new sequence, whatever came before it, exactly as in a VT parser.
//! * An OSC is terminated by `BEL` or `ST` (`ESC \`); an APC only by `ST`.
//! * **Only complete, terminated sequences within the payload limit become markers.** An
//!   intercepted sequence that is cut short by `CAN`, `SUB`, or an `ESC` that does not start `ST`
//!   is not a marker: its bytes are handed to the VT stream unchanged, where the VT parser
//!   discards them the way any terminal would.
//! * A payload over the limit is dropped up to its terminator and reported once as
//!   [`Marker::Oversized`]. At most the largest limit plus [`SCAN_OVERHEAD`] bytes are ever
//!   buffered ([`MarkerScanner::max_buffered`]). An OSC number may have a limit of its own
//!   ([`MarkerScanner::with_osc_limit`]: an OSC 52 clipboard write is longer than a marker).
//! * OSC payloads are decoded as UTF-8 with replacement and stripped of control characters
//!   (§5.4 rule 5). APC payloads are returned as raw bytes.
//! * Every input byte ends up in exactly one place: a [`Chunk::Vt`] slice, a marker, or the
//!   dropped count of a [`Marker::Oversized`]. Nothing is reordered (§5.3 invariants).
//! * **The cut is neutral.** In place of every removed sequence the VT stream gets one `CAN`
//!   (0x18), yielded as its own chunk right before the marker. The `ESC` of the removed
//!   sequence would have cancelled whatever escape sequence or character the VT parser was in
//!   the middle of; the `CAN` does the same. Without it the bytes on both sides of the cut
//!   could join into a sequence that was never in the stream: `ESC`, a marker, `c` would be a
//!   full reset. The `CAN` goes to the screen that was active before the marker.

use std::cell::OnceCell;
use std::mem;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// The `CAN` that takes the place of a removed sequence in the VT stream.
const CUT: &[u8] = &[CAN];

/// A lone `ESC` that was held back at the end of a feed and turned out to be VT data.
const LONE_ESC: &[u8] = &[ESC];

/// Number of the Console-private OSC (ADR-102): `ESC ] 7711 ; <nonce> ; <verb> [; <arg>]… ST`.
/// It is always intercepted and reported as [`Marker::Osc`]; the session controller checks the
/// nonce, the scanner does not.
pub const CONSOLE_OSC: u32 = 7711;

/// Longest OSC number the scanner reads (`u32::MAX` has ten digits).
const MAX_OSC_DIGITS: u8 = 10;

/// Bytes the scanner may hold beyond the payload limit: `ESC ]`, ten digits, `;`, and one `ESC`
/// that may start `ST`.
pub const SCAN_OVERHEAD: usize = 16;

/// Capacity the buffer of held bytes keeps once a sequence is done. A longer sequence (an OSC
/// with a limit of its own) gives its memory back when it ends (spec §10.3).
const HOLD_KEEP: usize = 16 * 1024;

/// Size limits of the scanner (spec §5.4 rule 5: 4 KiB, tunable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanLimits {
    /// Largest OSC payload in bytes (everything after `ESC ] <number> ;`). Default: 4096.
    pub max_osc_payload: usize,
    /// Largest APC payload in bytes. Default: 8192, which fits one kitty-graphics chunk
    /// (4096 bytes of base64 plus its control data; spec §8.1).
    pub max_apc_payload: usize,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self { max_osc_payload: 4096, max_apc_payload: 8192 }
    }
}

/// Kind letter of an OSC 133 semantic-prompt marker (spec §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Osc133Kind {
    /// `A`: prompt start.
    PromptStart,
    /// `B`: prompt end, command input starts.
    InputStart,
    /// `C`: command output starts.
    OutputStart,
    /// `D`: command finished, optionally with an exit code.
    CommandEnd,
    /// Any other kind letter of the semantic-prompts proposal (`I`, `L`, `N`, `P`, …).
    Other(char),
}

/// Which kind of sequence a [`Marker::Oversized`] report refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkerSource {
    /// An OSC with this number.
    Osc(u32),
    /// An APC string.
    Apc,
}

/// A sequence taken out of the PTY stream at its exact byte position (spec §5.3).
///
/// Markers are presentation-only and untrusted (spec §5.4 rules 1–2); the scanner validates
/// their shape, not their meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marker {
    /// OSC 133 semantic-prompt marker. `params` is the text after `133;<kind>;`, for example
    /// `0;aid=4711` for `OSC 133;D;0;aid=4711`.
    Osc133 {
        /// Kind letter.
        kind: Osc133Kind,
        /// `;`-separated parameters after the kind letter, possibly empty.
        params: String,
    },
    /// OSC 7 working-directory report.
    Osc7 {
        /// The reported URI, normally `file://host/path`. Not validated.
        uri: String,
    },
    /// Another intercepted OSC: the Console-private OSC [`CONSOLE_OSC`], a number registered
    /// with [`MarkerScanner::with_extra_osc`], or an OSC 133 whose payload has no valid kind
    /// letter.
    Osc {
        /// OSC number.
        number: u32,
        /// Text after `<number>;`.
        payload: String,
    },
    /// APC string, for example a kitty-graphics command (spec §8.1). Raw bytes.
    Apc {
        /// Bytes between `ESC _` and `ST`.
        payload: Vec<u8>,
    },
    /// An intercepted sequence whose payload exceeded the limit. It was dropped, not buffered.
    Oversized {
        /// What was dropped.
        source: MarkerSource,
        /// Number of stream bytes dropped, from the introducer through the terminator.
        dropped: usize,
    },
}

impl Marker {
    /// Exit code of an `OSC 133;D;<code>` marker, if one was sent (spec §5.4 rule 6: never
    /// inferred).
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Marker::Osc133 { kind: Osc133Kind::CommandEnd, params } => {
                let first = params.split(';').next()?;
                first.parse().ok()
            }
            _ => None,
        }
    }

    /// Value of a `key=value` parameter of an OSC 133 marker, for example `aid` (spec §5.4
    /// rule 3).
    pub fn param(&self, key: &str) -> Option<&str> {
        match self {
            Marker::Osc133 { params, .. } => params.split(';').find_map(|field| {
                let (name, value) = field.split_once('=')?;
                (name == key).then_some(value)
            }),
            _ => None,
        }
    }
}

/// One piece of a scanned PTY stream, in stream order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk<'a> {
    /// Bytes for the VT library. Chunk boundaries carry no meaning.
    Vt(&'a [u8]),
    /// A marker that occurred exactly here in the stream. The chunk before it is always a
    /// `Vt` chunk holding the single `CAN` that stands in for the removed sequence.
    Marker(Marker),
}

/// What is left in a scanner at the end of its stream; see [`MarkerScanner::finish`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tail {
    /// Bytes for the VT stream: those of an unterminated sequence, or, when `oversized` is
    /// set, the `CAN` that stands in for the dropped sequence (followed by an `ESC` if the
    /// stream ended with one).
    pub vt: Vec<u8>,
    /// Report for an oversized sequence that was still being dropped.
    pub oversized: Option<Marker>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Plain VT bytes.
    Ground,
    /// `ESC` seen.
    Esc,
    /// `ESC ]` seen; reading the OSC number.
    OscNum { value: u32, digits: u8 },
    /// In the payload of an intercepted OSC. `len` counts payload bytes; `esc` is set when the
    /// last byte was an `ESC` that may start `ST`.
    Osc { number: u32, len: usize, esc: bool },
    /// In an APC payload.
    Apc { len: usize, esc: bool },
    /// Dropping an oversized sequence up to its terminator.
    Discard { source: MarkerSource, dropped: usize, esc: bool },
}

/// Splits a PTY byte stream at exact byte positions into plain VT bytes and markers.
///
/// Sans-I/O and allocation-bounded: the scanner keeps at most [`MarkerScanner::max_buffered`]
/// bytes between feeds, and its state survives any split of the stream into feeds (spec §5.3,
/// §5.4 rule 5, §6.4).
///
/// OSC 133, OSC 7, the Console-private OSC 7711 (ADR-102), and APC are always intercepted;
/// further OSC numbers (OSC 9 for the `9;9` working directory of `cmd.exe`) are added with
/// [`MarkerScanner::with_extra_osc`], or with a payload limit of their own with
/// [`MarkerScanner::with_osc_limit`]. Every other sequence passes through byte for byte. The
/// only byte the scanner adds is one `CAN` in place of each removed sequence.
#[derive(Debug)]
pub struct MarkerScanner {
    limits: ScanLimits,
    extra_osc: Vec<u32>,
    /// OSC numbers with a payload limit other than `limits.max_osc_payload`.
    osc_limits: Vec<(u32, usize)>,
    state: State,
    /// Raw bytes of a pending sequence that started in an earlier feed.
    hold: Vec<u8>,
    /// Held bytes that turned out to be VT data, lent to the chunks of the current feed.
    flushed: OnceCell<Vec<u8>>,
}

impl MarkerScanner {
    /// Creates a scanner that intercepts OSC 133, OSC 7, OSC 7711, and APC.
    pub fn new(limits: ScanLimits) -> Self {
        Self {
            limits,
            extra_osc: Vec::new(),
            osc_limits: Vec::new(),
            state: State::Ground,
            hold: Vec::new(),
            flushed: OnceCell::new(),
        }
    }

    /// Also intercepts the given OSC numbers and reports them as [`Marker::Osc`].
    pub fn with_extra_osc(mut self, numbers: &[u32]) -> Self {
        self.extra_osc.extend_from_slice(numbers);
        self
    }

    /// Also intercepts OSC `number`, with a payload limit of `max_payload` bytes instead of
    /// [`ScanLimits::max_osc_payload`]. The scanner then holds up to that many bytes of one such
    /// sequence that spans feeds ([`MarkerScanner::max_buffered`]).
    pub fn with_osc_limit(mut self, number: u32, max_payload: usize) -> Self {
        if !self.extra_osc.contains(&number) {
            self.extra_osc.push(number);
        }
        self.osc_limits.retain(|(known, _)| *known != number);
        self.osc_limits.push((number, max_payload));
        self
    }

    /// The most bytes the scanner holds between feeds: the largest payload limit plus
    /// [`SCAN_OVERHEAD`].
    pub fn max_buffered(&self) -> usize {
        let longest = self.osc_limits.iter().map(|(_, limit)| *limit).max().unwrap_or(0);
        self.limits.max_osc_payload.max(self.limits.max_apc_payload).max(longest) + SCAN_OVERHEAD
    }

    /// Scans the next piece of the stream.
    ///
    /// The returned iterator yields the chunks of `bytes` in stream order. It must be drained:
    /// chunks that are not pulled are lost (the scanner still advances past `bytes` when the
    /// iterator is dropped, so its state stays consistent).
    pub fn feed<'a>(&'a mut self, bytes: &'a [u8]) -> Feed<'a> {
        // Bytes lent to the previous feed are no longer referenced.
        self.flushed = OnceCell::new();
        Feed {
            bound: self.max_buffered(),
            limits: self.limits,
            extra_osc: &self.extra_osc,
            osc_limits: &self.osc_limits,
            state: &mut self.state,
            hold: &mut self.hold,
            flushed: &self.flushed,
            input: bytes,
            pos: 0,
            vt_start: 0,
            seq_start: 0,
            queued: [None, None],
            done: false,
        }
    }

    /// Number of bytes currently held back for an unfinished sequence.
    pub fn buffered(&self) -> usize {
        self.hold.len()
    }

    /// Ends the stream (PTY closed) and resets the scanner.
    ///
    /// Bytes of an unterminated sequence are returned as VT data, so that no byte is lost
    /// (spec §5.3). An oversized sequence that never ended is reported.
    pub fn finish(&mut self) -> Tail {
        let state = mem::replace(&mut self.state, State::Ground);
        let mut vt = mem::take(&mut self.hold);
        let oversized = match state {
            State::Discard { source, dropped, esc } => {
                vt.push(CAN);
                if esc {
                    // The trailing ESC was not part of the dropped sequence yet.
                    vt.push(ESC);
                }
                Some(Marker::Oversized { source, dropped })
            }
            _ => None,
        };
        Tail { vt, oversized }
    }
}

impl Default for MarkerScanner {
    fn default() -> Self {
        Self::new(ScanLimits::default())
    }
}

/// Iterator over the chunks of one [`MarkerScanner::feed`] call.
#[must_use = "the chunks of a feed must be drained, otherwise terminal bytes are lost"]
#[derive(Debug)]
pub struct Feed<'a> {
    /// [`MarkerScanner::max_buffered`]: the held bytes never take more memory than this.
    bound: usize,
    limits: ScanLimits,
    extra_osc: &'a [u32],
    osc_limits: &'a [(u32, usize)],
    state: &'a mut State,
    hold: &'a mut Vec<u8>,
    flushed: &'a OnceCell<Vec<u8>>,
    input: &'a [u8],
    /// Next unread byte of `input`.
    pos: usize,
    /// Start of the VT bytes of `input` that have not been yielded yet.
    vt_start: usize,
    /// Start of the pending sequence within `input` (0 when it began in an earlier feed).
    seq_start: usize,
    /// Chunks to yield, in this order, before scanning continues.
    queued: [Option<Chunk<'a>>; 2],
    done: bool,
}

impl<'a> Feed<'a> {
    fn intercepted(&self, number: u32) -> bool {
        number == 133 || number == 7 || number == CONSOLE_OSC || self.extra_osc.contains(&number)
    }

    fn osc_limit(&self, number: u32) -> usize {
        self.osc_limits
            .iter()
            .find(|(known, _)| *known == number)
            .map_or(self.limits.max_osc_payload, |(_, limit)| *limit)
    }

    /// Appends `bytes` to the held bytes. The buffer grows as a vector does, but never beyond
    /// the scanner's bound, which the held bytes never exceed: a sequence at its limit takes no
    /// more memory than the limit.
    fn hold_extend(&mut self, bytes: &[u8]) {
        let needed = self.hold.len() + bytes.len();
        if needed > self.hold.capacity() {
            let target = (self.hold.capacity() * 2).max(needed).min(self.bound.max(needed));
            self.hold.reserve_exact(target - self.hold.len());
        }
        self.hold.extend_from_slice(bytes);
    }

    /// Empties the held bytes; memory beyond [`HOLD_KEEP`] is given back.
    fn release_hold(&mut self) {
        self.hold.clear();
        if self.hold.capacity() > HOLD_KEEP {
            self.hold.shrink_to(HOLD_KEEP);
        }
    }

    /// Hands held bytes from earlier feeds to the VT stream. With `keep_trailing_esc`, the
    /// last held byte is an `ESC` that starts a new sequence and stays held.
    fn carry_to_vt(&mut self, keep_trailing_esc: bool) -> Option<Chunk<'a>> {
        if keep_trailing_esc {
            self.hold.pop();
        }
        let chunk = if self.hold.is_empty() {
            None
        } else if self.hold.as_slice() == LONE_ESC {
            self.hold.clear();
            Some(Chunk::Vt(LONE_ESC))
        } else {
            // Invariant: more than a lone ESC is held only for a sequence carried over from the
            // previous feed. It is resolved at most once per feed (afterwards at most a lone
            // ESC is held), and `feed` starts with an empty cell, so the cell is empty here.
            debug_assert!(self.flushed.get().is_none());
            let cell: &'a OnceCell<Vec<u8>> = self.flushed;
            let hold = &mut *self.hold;
            let lent = cell.get_or_init(|| mem::take(hold));
            self.hold.clear();
            Some(Chunk::Vt(lent.as_slice()))
        };
        if keep_trailing_esc {
            self.hold.push(ESC);
        }
        chunk
    }

    /// The pending sequence is not a marker. The byte at `pos` has not been consumed and is
    /// scanned again from the ground state.
    fn abort(&mut self) -> Option<Chunk<'a>> {
        *self.state = State::Ground;
        // Bytes of the sequence inside `input` stay in the VT run that starts at `vt_start`.
        self.carry_to_vt(false)
    }

    /// The pending sequence was cut short by an `ESC` (the byte before `pos`) that does not
    /// start `ST`. Everything before that `ESC` is VT data; the `ESC` starts a new sequence.
    fn abort_at_esc(&mut self) -> Option<Chunk<'a>> {
        *self.state = State::Esc;
        if self.pos == 0 {
            // The ESC is the last held byte.
            self.carry_to_vt(true)
        } else {
            self.seq_start = self.pos - 1;
            self.carry_to_vt(false)
        }
    }

    /// Yields `before`, then the `CAN` that stands in for the removed sequence, then `marker`.
    fn emit_marker(&mut self, before: &'a [u8], marker: Marker) -> Chunk<'a> {
        let marker = Chunk::Marker(marker);
        if before.is_empty() {
            self.queued = [Some(marker), None];
            Chunk::Vt(CUT)
        } else {
            self.queued = [Some(Chunk::Vt(CUT)), Some(marker)];
            Chunk::Vt(before)
        }
    }

    /// The pending sequence ends at `self.pos` (terminator consumed) and becomes `marker`.
    fn complete(&mut self, build: impl FnOnce(&[u8]) -> Marker) -> Chunk<'a> {
        let end = self.pos;
        let (before, marker) = if self.hold.is_empty() {
            (&self.input[self.vt_start..self.seq_start], build(&self.input[self.seq_start..end]))
        } else {
            let input = self.input;
            self.hold_extend(&input[..end]);
            let marker = build(self.hold.as_slice());
            self.release_hold();
            (&self.input[..0], marker)
        };
        self.vt_start = end;
        *self.state = State::Ground;
        self.emit_marker(before, marker)
    }

    /// The payload exceeded its limit at `self.pos`: drop what was read and keep dropping.
    fn overflow(&mut self, source: MarkerSource) -> Option<Chunk<'a>> {
        let dropped = self.hold.len() + (self.pos - self.seq_start);
        let before = &self.input[self.vt_start..self.seq_start];
        self.release_hold();
        self.vt_start = self.pos;
        *self.state = State::Discard { source, dropped, esc: false };
        (!before.is_empty()).then_some(Chunk::Vt(before))
    }

    /// The dropped sequence ended at `self.pos`.
    fn end_discard(&mut self, source: MarkerSource, dropped: usize) -> Chunk<'a> {
        self.vt_start = self.pos;
        *self.state = State::Ground;
        self.emit_marker(&[], Marker::Oversized { source, dropped })
    }

    /// End of `input`: yield the remaining VT run and keep an unfinished sequence for later.
    fn end_of_input(&mut self) -> Option<Chunk<'a>> {
        self.done = true;
        let len = self.input.len();
        let before = match *self.state {
            State::Ground => &self.input[self.vt_start..],
            State::Discard { .. } => &self.input[len..],
            State::Esc | State::OscNum { .. } | State::Osc { .. } | State::Apc { .. } => {
                let input = self.input;
                self.hold_extend(&input[self.seq_start..]);
                &input[self.vt_start..self.seq_start]
            }
        };
        self.vt_start = len;
        (!before.is_empty()).then_some(Chunk::Vt(before))
    }

    /// Scans a string payload (OSC or APC) from `pos`. Returns the chunk to yield, if any.
    fn scan_payload(&mut self, source: MarkerSource, len: usize, esc: bool) -> Option<Chunk<'a>> {
        let (limit, bel_terminates) = match source {
            MarkerSource::Osc(number) => (self.osc_limit(number), true),
            MarkerSource::Apc => (self.limits.max_apc_payload, false),
        };
        let set = |state: &mut State, len: usize, esc: bool| {
            *state = match source {
                MarkerSource::Osc(number) => State::Osc { number, len, esc },
                MarkerSource::Apc => State::Apc { len, esc },
            };
        };

        if esc {
            if self.input[self.pos] == b'\\' {
                self.pos += 1;
                return Some(self.complete(|raw| build_marker(source, raw)));
            }
            return self.abort_at_esc();
        }

        let rest = &self.input[self.pos..];
        let stop = rest
            .iter()
            .position(|&b| b == ESC || b == CAN || b == SUB || (bel_terminates && b == BEL));
        let take = stop.unwrap_or(rest.len());
        if len + take > limit {
            return self.overflow(source);
        }
        self.pos += take;
        match stop.map(|_| self.input[self.pos]) {
            None => {
                set(self.state, len + take, false);
                None
            }
            Some(ESC) => {
                self.pos += 1;
                set(self.state, len + take, true);
                None
            }
            Some(BEL) => {
                self.pos += 1;
                Some(self.complete(|raw| build_marker(source, raw)))
            }
            // CAN or SUB: not a marker. The control byte itself stays in the VT stream.
            Some(_) => self.abort(),
        }
    }

    /// Drops bytes of an oversized sequence from `pos`. Returns the chunk to yield, if any.
    fn scan_discard(
        &mut self,
        source: MarkerSource,
        mut dropped: usize,
        esc: bool,
    ) -> Option<Chunk<'a>> {
        if esc {
            if self.input[self.pos] == b'\\' {
                self.pos += 1;
                return Some(self.end_discard(source, dropped + 2));
            }
            // The ESC starts a new sequence; it is not part of the dropped one.
            let first = self.emit_marker(&[], Marker::Oversized { source, dropped });
            *self.state = State::Esc;
            if self.pos == 0 {
                self.hold.push(ESC);
                self.seq_start = 0;
                self.vt_start = 0;
            } else {
                self.seq_start = self.pos - 1;
                self.vt_start = self.pos - 1;
            }
            return Some(first);
        }

        let bel_terminates = matches!(source, MarkerSource::Osc(_));
        let rest = &self.input[self.pos..];
        let stop = rest
            .iter()
            .position(|&b| b == ESC || b == CAN || b == SUB || (bel_terminates && b == BEL));
        let take = stop.unwrap_or(rest.len());
        dropped += take;
        self.pos += take;
        match stop.map(|_| self.input[self.pos]) {
            None => {
                *self.state = State::Discard { source, dropped, esc: false };
                None
            }
            Some(ESC) => {
                self.pos += 1;
                *self.state = State::Discard { source, dropped, esc: true };
                None
            }
            // BEL, CAN, or SUB ends the dropped sequence and is dropped with it.
            Some(_) => {
                self.pos += 1;
                Some(self.end_discard(source, dropped + 1))
            }
        }
    }
}

impl<'a> Iterator for Feed<'a> {
    type Item = Chunk<'a>;

    fn next(&mut self) -> Option<Chunk<'a>> {
        if let Some(chunk) = self.queued[0].take().or_else(|| self.queued[1].take()) {
            return Some(chunk);
        }
        if self.done {
            return None;
        }
        loop {
            if self.pos >= self.input.len() {
                return self.end_of_input();
            }
            let yielded = match *self.state {
                State::Ground => {
                    match memchr::memchr(ESC, &self.input[self.pos..]) {
                        None => self.pos = self.input.len(),
                        Some(offset) => {
                            self.seq_start = self.pos + offset;
                            self.pos = self.seq_start + 1;
                            *self.state = State::Esc;
                        }
                    }
                    None
                }
                State::Esc => match self.input[self.pos] {
                    b']' => {
                        self.pos += 1;
                        *self.state = State::OscNum { value: 0, digits: 0 };
                        None
                    }
                    b'_' => {
                        self.pos += 1;
                        *self.state = State::Apc { len: 0, esc: false };
                        None
                    }
                    _ => self.abort(),
                },
                State::OscNum { value, digits } => {
                    let byte = self.input[self.pos];
                    let wanted = digits > 0 && self.intercepted(value);
                    match byte {
                        b'0'..=b'9' if digits < MAX_OSC_DIGITS => {
                            let digit = u32::from(byte - b'0');
                            match value.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                                Some(value) => {
                                    self.pos += 1;
                                    *self.state = State::OscNum { value, digits: digits + 1 };
                                    None
                                }
                                None => self.abort(),
                            }
                        }
                        b';' if wanted => {
                            self.pos += 1;
                            *self.state = State::Osc { number: value, len: 0, esc: false };
                            None
                        }
                        BEL if wanted => {
                            self.pos += 1;
                            Some(self.complete(|raw| build_marker(MarkerSource::Osc(value), raw)))
                        }
                        ESC if wanted => {
                            self.pos += 1;
                            *self.state = State::Osc { number: value, len: 0, esc: true };
                            None
                        }
                        _ => self.abort(),
                    }
                }
                State::Osc { number, len, esc } => {
                    self.scan_payload(MarkerSource::Osc(number), len, esc)
                }
                State::Apc { len, esc } => self.scan_payload(MarkerSource::Apc, len, esc),
                State::Discard { source, dropped, esc } => self.scan_discard(source, dropped, esc),
            };
            if yielded.is_some() {
                return yielded;
            }
        }
    }
}

impl Drop for Feed<'_> {
    fn drop(&mut self) {
        // Keep the scanner consistent with the stream position even if the caller stopped early.
        while self.next().is_some() {}
    }
}

/// Builds the marker for a complete raw sequence (`introducer payload terminator`).
fn build_marker(source: MarkerSource, raw: &[u8]) -> Marker {
    // Strip the terminator: BEL or ESC \.
    let body = match raw {
        [body @ .., ESC, b'\\'] => body,
        [body @ .., BEL] => body,
        body => body,
    };
    match source {
        MarkerSource::Apc => Marker::Apc { payload: body.get(2..).unwrap_or_default().to_vec() },
        MarkerSource::Osc(number) => {
            // ESC ] digits [; payload]
            let digits = body.iter().skip(2).take_while(|b| b.is_ascii_digit()).count();
            let payload = clean_text(body.get(2 + digits + 1..).unwrap_or_default());
            match number {
                133 => osc133(payload),
                7 => Marker::Osc7 { uri: payload },
                number => Marker::Osc { number, payload },
            }
        }
    }
}

/// UTF-8 with replacement, control characters removed (spec §5.4 rule 5).
fn clean_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).chars().filter(|c| !c.is_control()).collect()
}

fn osc133(payload: String) -> Marker {
    let mut chars = payload.chars();
    let kind = match chars.next() {
        Some('A') => Osc133Kind::PromptStart,
        Some('B') => Osc133Kind::InputStart,
        Some('C') => Osc133Kind::OutputStart,
        Some('D') => Osc133Kind::CommandEnd,
        Some(other) if other.is_ascii_alphabetic() => Osc133Kind::Other(other),
        _ => return Marker::Osc { number: 133, payload },
    };
    let rest = chars.as_str();
    let params = match rest.strip_prefix(';') {
        Some(params) => params.to_owned(),
        None if rest.is_empty() => String::new(),
        None => return Marker::Osc { number: 133, payload },
    };
    Marker::Osc133 { kind, params }
}

#[cfg(test)]
mod tests;
