//! Backend-neutral VT screen interface (spec §5.5, §5.6 "Active storage", §5.7, §12).
//!
//! Everything in this module is Console's own vocabulary. No type of a VT library appears here
//! or anywhere else in the public API, so the library chosen in ADR-103 can be replaced and UI
//! crates never see VT-library internals (spec §12).

use std::fmt;

use crate::parse::ParserDialect;

/// Smallest supported screen width in cells. Smaller requests are raised to this value.
pub const MIN_COLS: u16 = 2;

/// Smallest supported screen height in rows. Smaller requests are raised to this value.
pub const MIN_ROWS: u16 = 1;

/// Largest supported screen width in cells. Larger requests are lowered to this value.
pub const MAX_COLS: u16 = 1000;

/// Largest supported screen height in rows. Larger requests are lowered to this value.
pub const MAX_ROWS: u16 = 500;

/// Number of scrolled rows waiting to be taken at which [`VtScreen::feed`] stops consuming
/// input (spec §5.6, §6.4).
pub const MAX_PENDING_ROWS: usize = 4096;

/// Bytes of output (text and style runs of scrolled rows, see [`Row::output_bytes`]) waiting
/// to be taken at which [`VtScreen::feed`] and the emulator adapter stop consuming input. The
/// session host holds at most 8 MB of unacknowledged output (spec §10.3); this bound is a
/// quarter of it, so that what one call adds beyond it still fits.
pub const MAX_PENDING_BYTES: usize = 2 * 1024 * 1024;

/// Largest piece of input that [`VtScreen::feed`] processes between two checks of
/// [`MAX_PENDING_ROWS`]. A piece also ends before every `ESC`.
pub const FEED_PIECE: usize = 1024;

/// The size a screen really gets for a requested size.
pub(crate) fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(MIN_COLS, MAX_COLS), rows.clamp(MIN_ROWS, MAX_ROWS))
}

/// Length of the next piece of `bytes` for [`VtScreen::feed`]: it ends before the next `ESC`
/// after its first byte and is at most [`FEED_PIECE`] bytes long. Every escape sequence
/// therefore starts a piece, and a piece holds at most one.
pub(crate) fn next_piece(bytes: &[u8]) -> usize {
    let limit = bytes.len().min(FEED_PIECE);
    if limit <= 1 {
        return limit;
    }
    memchr::memchr(0x1b, &bytes[1..limit]).map_or(limit, |offset| offset + 1)
}

/// Options for a new screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenOptions {
    /// Accept the kitty keyboard protocol sequences (`CSI > u`, `CSI < u`, `CSI = u`,
    /// `CSI ? u`; spec §5.7). When off, they are ignored and the query is not answered.
    pub kitty_keyboard: bool,
}

impl Default for ScreenOptions {
    fn default() -> Self {
        Self { kitty_keyboard: true }
    }
}

/// A screen could not be created.
#[derive(Debug, thiserror::Error)]
pub enum ScreenError {
    /// The VT backend refused or failed to allocate the screen.
    #[error("VT backend could not create a {cols}x{rows} screen: {reason}")]
    Backend {
        /// Requested width in cells.
        cols: u16,
        /// Requested height in rows.
        rows: u16,
        /// Backend-specific reason, for logs.
        reason: String,
    },
}

/// Shape of the text cursor (DECSCUSR).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    /// Block cursor.
    #[default]
    Block,
    /// Underline cursor.
    Underline,
    /// Vertical bar cursor.
    Bar,
}

/// Cursor of a screen (spec §5.5 item 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorState {
    /// Zero-based row, counted from the top of the screen.
    pub row: u16,
    /// Zero-based column.
    pub col: u16,
    /// Whether the cursor is shown (DECTCEM).
    pub visible: bool,
    /// Cursor shape.
    pub shape: CursorShape,
    /// Whether the cursor blinks.
    pub blinking: bool,
    /// The cursor sits on the last column and the next printed character wraps first.
    pub pending_wrap: bool,
}

/// Mouse reporting mode requested by the program (spec §5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseTracking {
    /// No mouse reporting.
    #[default]
    Off,
    /// X10 compatibility mode: presses only (DECSET 9).
    X10,
    /// Presses and releases (DECSET 1000).
    Click,
    /// Presses, releases, and motion while a button is held (DECSET 1002).
    Drag,
    /// All motion (DECSET 1003).
    Motion,
}

/// Mouse report encoding (spec §5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseEncoding {
    /// Classic X10 byte encoding.
    #[default]
    Legacy,
    /// UTF-8 extended coordinates (DECSET 1005).
    Utf8,
    /// SGR encoding (DECSET 1006).
    Sgr,
}

/// Terminal modes that input encoding ([`crate::input`]), routing, and the daemon need (spec
/// §5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modes {
    /// The alternate screen is active (DECSET 1049/1047/47).
    pub alt_screen: bool,
    /// Bracketed paste (DECSET 2004).
    pub bracketed_paste: bool,
    /// Mouse reporting mode.
    pub mouse_tracking: MouseTracking,
    /// Mouse report encoding.
    pub mouse_encoding: MouseEncoding,
    /// Focus in/out reports (DECSET 1004).
    pub focus_events: bool,
    /// Alternate scroll (DECSET 1007): with mouse tracking off, the wheel on the alternate
    /// screen sends cursor keys.
    pub alternate_scroll: bool,
    /// Application cursor keys (DECCKM).
    pub app_cursor: bool,
    /// Application keypad (DECKPAM).
    pub app_keypad: bool,
    /// Backarrow key mode (DECBKM, DECSET 67): Backspace sends BS instead of DEL.
    pub backarrow_sends_bs: bool,
    /// Active kitty keyboard protocol flags (bits 1, 2, 4, 8, 16), the top of the program's
    /// flag stack; 0 means legacy encoding.
    pub kitty_keyboard: u8,
    /// xterm `modifyOtherKeys` level (XTMODKEYS `CSI > 4 ; Pv m`): 0 off, 1 or 2; higher
    /// levels act as 2. Followed by the emulator adapter ([`crate::Emulator::modes`]); a
    /// [`VtScreen`] reports 0.
    pub modify_other_keys: u8,
    /// win32-input-mode (DECSET 9001), which ConPTY's console host requests. Followed by the
    /// emulator adapter ([`crate::Emulator::modes`]); a [`VtScreen`] reports false.
    pub win32_input: bool,
    /// A synchronized update (DEC 2026) is open: the daemon holds deltas until it ends or its
    /// timeout expires (spec §5.5 item 7).
    pub synchronized_update: bool,
}

/// A cell colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Color {
    /// The theme's default foreground or background.
    #[default]
    Default,
    /// Palette index: 0–15 are the ANSI colours, 16–255 the 256-colour palette.
    Indexed(u8),
    /// 24-bit colour.
    Rgb(u8, u8, u8),
}

/// Text attributes of a style run, as a bit set.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Attrs(u16);

impl Attrs {
    /// SGR 1.
    pub const BOLD: Attrs = Attrs(1);
    /// SGR 2.
    pub const DIM: Attrs = Attrs(1 << 1);
    /// SGR 3.
    pub const ITALIC: Attrs = Attrs(1 << 2);
    /// SGR 4.
    pub const UNDERLINE: Attrs = Attrs(1 << 3);
    /// SGR 21 or 4:2.
    pub const DOUBLE_UNDERLINE: Attrs = Attrs(1 << 4);
    /// SGR 4:3.
    pub const CURLY_UNDERLINE: Attrs = Attrs(1 << 5);
    /// SGR 4:4.
    pub const DOTTED_UNDERLINE: Attrs = Attrs(1 << 6);
    /// SGR 4:5.
    pub const DASHED_UNDERLINE: Attrs = Attrs(1 << 7);
    /// SGR 7.
    pub const INVERSE: Attrs = Attrs(1 << 8);
    /// SGR 8.
    pub const HIDDEN: Attrs = Attrs(1 << 9);
    /// SGR 9.
    pub const STRIKEOUT: Attrs = Attrs(1 << 10);

    const NAMES: [(Attrs, &'static str); 11] = [
        (Attrs::BOLD, "BOLD"),
        (Attrs::DIM, "DIM"),
        (Attrs::ITALIC, "ITALIC"),
        (Attrs::UNDERLINE, "UNDERLINE"),
        (Attrs::DOUBLE_UNDERLINE, "DOUBLE_UNDERLINE"),
        (Attrs::CURLY_UNDERLINE, "CURLY_UNDERLINE"),
        (Attrs::DOTTED_UNDERLINE, "DOTTED_UNDERLINE"),
        (Attrs::DASHED_UNDERLINE, "DASHED_UNDERLINE"),
        (Attrs::INVERSE, "INVERSE"),
        (Attrs::HIDDEN, "HIDDEN"),
        (Attrs::STRIKEOUT, "STRIKEOUT"),
    ];

    /// No attribute.
    pub const fn empty() -> Attrs {
        Attrs(0)
    }

    /// Whether no attribute is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether every attribute of `other` is set.
    pub const fn contains(self, other: Attrs) -> bool {
        self.0 & other.0 == other.0
    }

    /// Adds the attributes of `other`.
    pub fn insert(&mut self, other: Attrs) {
        self.0 |= other.0;
    }

    /// The union of both sets.
    pub const fn union(self, other: Attrs) -> Attrs {
        Attrs(self.0 | other.0)
    }

    /// Raw bits, for serialisation.
    pub const fn bits(self) -> u16 {
        self.0
    }
}

impl fmt::Debug for Attrs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> =
            Self::NAMES.iter().filter(|(flag, _)| self.contains(*flag)).map(|(_, n)| *n).collect();
        write!(f, "Attrs({})", names.join("|"))
    }
}

/// Visual style of a run of cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Style {
    /// Foreground colour.
    pub fg: Color,
    /// Background colour.
    pub bg: Color,
    /// Text attributes.
    pub attrs: Attrs,
}

/// A run of cells of one row that share a style (spec §5.6: style runs keyed by byte offset).
///
/// A run is either a sequence of clusters that are one `char` each, or exactly one cluster of
/// several `char`s (a base character with combining marks). Columns can therefore be derived
/// without a width table: every cluster of the run covers two cells if `wide`, else one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyleRun {
    /// Byte offset of the run in [`Row::text`].
    pub start: u32,
    /// Length of the run in bytes.
    pub len: u32,
    /// Number of cells the run covers.
    pub cells: u16,
    /// Every cluster of the run is double-width.
    pub wide: bool,
    /// Style of the run.
    pub style: Style,
}

/// One row of a screen, or one harvested history row (spec §5.5 items 1 and 6, §5.6).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    /// Text of the row. Trailing blank cells are trimmed unless the row is soft-wrapped.
    pub text: String,
    /// Style runs covering `text` completely, in order.
    pub runs: Vec<StyleRun>,
    /// Soft-wrap flag: the logical line continues on the next row.
    pub wrapped: bool,
}

impl Row {
    /// Number of cells the row's text covers.
    pub fn cells(&self) -> usize {
        self.runs.iter().map(|run| usize::from(run.cells)).sum()
    }

    /// Text and style of each run.
    pub fn styled(&self) -> impl Iterator<Item = (&str, Style)> + '_ {
        self.runs.iter().map(|run| {
            let start = run.start as usize;
            (&self.text[start..start + run.len as usize], run.style)
        })
    }

    /// Bytes the row's output holds: its text and its style runs ([`MAX_PENDING_BYTES`]).
    pub fn output_bytes(&self) -> usize {
        self.text.len() + self.runs.len() * std::mem::size_of::<StyleRun>()
    }
}

/// Builds a [`Row`] cluster by cluster and keeps the run rules documented on [`StyleRun`].
pub(crate) struct RowBuilder {
    row: Row,
    /// The last run is one cluster with combining marks; nothing may be appended to it.
    sealed: bool,
}

impl RowBuilder {
    pub(crate) fn new(wrapped: bool, capacity: usize) -> Self {
        let row = Row { text: String::with_capacity(capacity), runs: Vec::new(), wrapped };
        Self { row, sealed: false }
    }

    /// Appends one cluster: a base character with its combining marks, one or two cells wide.
    pub(crate) fn push(&mut self, base: char, marks: &[char], wide: bool, style: Style) {
        let start = self.row.text.len();
        self.row.text.push(base);
        self.row.text.extend(marks);
        // A row holds at most `u16::MAX` cells of a few bounded characters each, so offsets
        // fit `u32`.
        let len = (self.row.text.len() - start) as u32;
        let cells = if wide { 2 } else { 1 };
        match self.row.runs.last_mut() {
            Some(run)
                if !self.sealed && marks.is_empty() && run.style == style && run.wide == wide =>
            {
                run.len += len;
                run.cells += cells;
            }
            _ => self.row.runs.push(StyleRun { start: start as u32, len, cells, wide, style }),
        }
        self.sealed = !marks.is_empty();
    }

    /// Appends clusters that are one `char` and one cell each, all in `style`: `fill` appends
    /// the chars to the row's text and returns how many it appended.
    pub(crate) fn push_plain(&mut self, style: Style, fill: impl FnOnce(&mut String) -> u16) {
        let start = self.row.text.len();
        let cells = fill(&mut self.row.text);
        if cells == 0 {
            return;
        }
        // A row holds at most `u16::MAX` cells of a few bytes each, so offsets fit `u32`.
        let len = (self.row.text.len() - start) as u32;
        match self.row.runs.last_mut() {
            Some(run) if !self.sealed && run.style == style && !run.wide => {
                run.len += len;
                run.cells += cells;
            }
            _ => {
                self.row.runs.push(StyleRun { start: start as u32, len, cells, wide: false, style })
            }
        }
        self.sealed = false;
    }

    pub(crate) fn finish(self) -> Row {
        self.row
    }
}

/// Rows that left the top of a screen since the last harvest (spec §5.5 items 1 and 4).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scrolled {
    /// The program cleared the scrollback (ED 3) since the last harvest: every row harvested
    /// from this screen earlier is to be discarded. `rows` holds only rows scrolled off after
    /// the clear.
    pub cleared: bool,
    /// Scrolled-off rows, oldest first. They are immutable from now on.
    pub rows: Vec<Row>,
}

/// One VT screen instance: an active block region or the alt-screen context of a session
/// (spec §5.1, §5.5, §5.7).
///
/// # Contract
///
/// * A new screen is blank, has the requested size (limited to [`MIN_COLS`]..=[`MAX_COLS`]
///   by [`MIN_ROWS`]..=[`MAX_ROWS`]), and has its cursor at row 0, column 0 (spec §5.5
///   item 1). Cursor addressing cannot leave the screen (item 2).
/// * `feed` accepts any bytes, in any split, and never panics. The result does not depend on
///   how the stream is split into calls (spec §5.3). Pathological input does not cause
///   unbounded allocation (spec §5.6): see [`feed`](VtScreen::feed) for the bound on rows.
/// * Rows that scroll off the top of the primary screen are handed out by
///   [`take_scrolled_rows`](VtScreen::take_scrolled_rows) exactly once, in order, with their
///   soft-wrap flags and styles. After a `feed` or `resize` call returns, the screen keeps no
///   scrollback of its own. The alternate screen never produces scrolled rows.
/// * Replies to queries are collected and handed out by
///   [`take_replies`](VtScreen::take_replies). The screen writes nowhere itself. It never
///   answers a query with text the program could set, in particular not title reports
///   (`CSI 21 t`, `CSI 20 t`) and not clipboard reads (spec §13.2).
pub trait VtScreen {
    /// Whose escape-sequence parser the library uses: whether 8-bit C1 controls act inside
    /// sequences, and how `CSI … J` reads its parameters. The emulator adapter follows it when
    /// it looks for erases, so that it marks exactly the erases the library performs.
    const PARSER: ParserDialect;

    /// Creates a blank screen with the cursor at the top left.
    fn new(cols: u16, rows: u16, options: ScreenOptions) -> Result<Self, ScreenError>
    where
        Self: Sized;

    /// Processes the next bytes of the VT stream and returns how many of them were consumed.
    ///
    /// The input is processed in pieces. A piece ends before the next `ESC` and is at most
    /// [`FEED_PIECE`] bytes long. Before every piece but the first, the call returns if
    /// [`MAX_PENDING_ROWS`] or more scrolled rows, or [`MAX_PENDING_BYTES`] or more bytes of
    /// them, are waiting. The caller then takes the rows and the replies and calls again with
    /// the rest (spec §6.4):
    ///
    /// ```
    /// # use console_terminal::{DefaultScreen, ScreenOptions, VtScreen};
    /// # let mut screen = DefaultScreen::new(80, 24, ScreenOptions::default())?;
    /// # let pty_bytes = b"one\r\ntwo\r\n";
    /// let mut rest: &[u8] = pty_bytes;
    /// while !rest.is_empty() {
    ///     let used = screen.feed(rest);
    ///     rest = &rest[used..];
    ///     let scrolled = screen.take_scrolled_rows(); // becomes block history
    ///     let replies = screen.take_replies(); // goes back to the PTY
    /// #   let _ = (scrolled, replies);
    /// }
    /// # Ok::<(), console_terminal::ScreenError>(())
    /// ```
    ///
    /// It also returns right after a sequence with which the library erased the primary screen
    /// by itself ([`take_display_erased`](VtScreen::take_display_erased)). A call with non-empty
    /// input always consumes something.
    ///
    /// **Bound.** With that loop, at most `MAX_PENDING_ROWS - 1` rows plus the rows of one
    /// piece are ever waiting. One piece scrolls at most [`FEED_PIECE`] rows with its text,
    /// plus what its one escape sequence can scroll: the screen height (`CSI n S`, ED 2) or
    /// `131,070 / cols + 1` rows (`CSI 65535 b` repeating a double-width character). Each row
    /// holds at most `cols` cells. A backend may read rows from its library in batches; the
    /// rows of one batch can then come on top of the byte bound (the libghostty-vt backend
    /// documents its batch).
    #[must_use = "bytes that were not consumed must be fed again after taking the scrolled rows"]
    fn feed(&mut self, bytes: &[u8]) -> usize;

    /// Feeds all of `bytes` without taking rows in between. For tests and short writes: the
    /// number of waiting rows is then limited only by the input.
    fn feed_all(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let used = self.feed(bytes);
            bytes = &bytes[used..];
        }
    }

    /// Changes the screen size. The primary screen reflows by the backend's rules; the
    /// alternate screen is not reflowed (spec §5.5 item 6). Rows pushed off the top become
    /// scrolled rows.
    fn resize(&mut self, cols: u16, rows: u16);

    /// Current size as `(cols, rows)`.
    fn size(&self) -> (u16, u16);

    /// Cursor position and appearance.
    fn cursor(&self) -> CursorState;

    /// Current terminal modes.
    fn modes(&self) -> Modes;

    /// Row `row` of the visible screen (0 is the top). Out-of-range rows are empty.
    fn row(&self, row: u16) -> Row;

    /// Takes the rows that scrolled off the top since the last call (spec §5.5 item 1).
    fn take_scrolled_rows(&mut self) -> Scrolled;

    /// Takes the bytes to write back to the PTY: answers to DA, DSR, CPR, DECRQM, and keyboard
    /// queries. Call it after every `feed`.
    fn take_replies(&mut self) -> Vec<u8>;

    /// Ends an open synchronized update, for the daemon's 150 ms timeout (spec §5.5 item 7).
    fn end_synchronized_update(&mut self);

    /// Takes whether the library erased the primary screen as part of another operation since
    /// the last call: DECCOLM (`CSI ? 3 h`/`l` where the library carries it out). `feed` returns
    /// right after such a sequence, so that the caller can mark the erase at its position.
    fn take_display_erased(&mut self) -> bool {
        false
    }
}
