//! libghostty-vt backend of [`VtScreen`], through the `ghostty-vt` binding (ADR-011).
//!
//! This backend exists for the comparison in ADR-011 and is off by default. It is a thin
//! adapter: the library already offers what Console had to add around `alacritty_terminal`
//! (title reports off by default, no input buffering during DEC 2026, bounded strings), with
//! these differences:
//!
//! * The library has no way to hand out scrollback rows. The adapter reads them through grid
//!   references after every piece of input and then erases the library's scrollback by setting
//!   its byte limit to zero and back.
//! * The library does not report ED 3 or RIS, so [`Scrolled::cleared`] is never set.
//! * A terminal handle is neither `Send` nor `Sync`.
//! * [`ScreenOptions::kitty_keyboard`] is ignored; the protocol is always on.

use std::cell::RefCell;
use std::fmt;
use std::mem;

use ghostty_vt::render::{CursorVisualStyle, RenderState};
use ghostty_vt::screen::{CellContentTag, CellWide, Screen};
use ghostty_vt::style::{Style as GhosttyStyle, StyleColor, Underline};
use ghostty_vt::terminal::{
    ClipboardWritePolicy, Event, Mode, Options, Point, PointCoordinate, Terminal,
};

use crate::screen::{
    Attrs, Color, CursorShape, CursorState, MIN_COLS, MIN_ROWS, Modes, MouseEncoding,
    MouseTracking, Row, RowBuilder, ScreenError, ScreenOptions, Scrolled, Style, VtScreen,
};

/// Scrollback budget of the library. It only has to hold the rows that scroll off while one
/// piece of input is processed; they are harvested right after.
const SCROLLBACK_BYTES: usize = 256 * 1024 * 1024;

/// Input is passed to the library in pieces of this size, with a harvest after each, so that
/// the scrollback budget cannot be exceeded between harvests.
const FEED_PIECE: usize = 4096;

/// Cell size passed to the library on resize. Console has no pixel geometry in the daemon;
/// pixel size reports are turned off.
const CELL_PIXELS: (u32, u32) = (8, 16);

/// Where a row is read from.
#[derive(Clone, Copy)]
enum RowAt {
    /// Row of the active screen.
    Active(u16),
    /// Row of the scrollback, 0 being the oldest.
    History(u32),
}

/// A [`VtScreen`] backed by libghostty-vt 1.0.1 (ADR-011). Not `Send`.
pub struct GhosttyScreen {
    term: Terminal,
    /// Render state, used only to read the cursor shape.
    render: RefCell<RenderState>,
    cols: u16,
    rows: u16,
    replies: Vec<u8>,
    scrolled: Vec<Row>,
}

impl fmt::Debug for GhosttyScreen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GhosttyScreen")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

fn convert_color(color: StyleColor) -> Color {
    match color {
        StyleColor::None => Color::Default,
        StyleColor::Palette(index) => Color::Indexed(index.0),
        StyleColor::Rgb(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn convert_style(style: GhosttyStyle) -> Style {
    let mut attrs = Attrs::empty();
    for (set, attr) in [
        (style.bold, Attrs::BOLD),
        (style.faint, Attrs::DIM),
        (style.italic, Attrs::ITALIC),
        (style.inverse, Attrs::INVERSE),
        (style.invisible, Attrs::HIDDEN),
        (style.strikethrough, Attrs::STRIKEOUT),
    ] {
        if set {
            attrs.insert(attr);
        }
    }
    match style.underline {
        Underline::Single => attrs.insert(Attrs::UNDERLINE),
        Underline::Double => attrs.insert(Attrs::DOUBLE_UNDERLINE),
        Underline::Curly => attrs.insert(Attrs::CURLY_UNDERLINE),
        Underline::Dotted => attrs.insert(Attrs::DOTTED_UNDERLINE),
        Underline::Dashed => attrs.insert(Attrs::DASHED_UNDERLINE),
        // `Underline` is non-exhaustive; an unknown style is shown as none.
        _ => {}
    }
    Style { fg: convert_color(style.fg_color), bg: convert_color(style.bg_color), attrs }
}

/// One cell of a row, read from the library.
struct CellInfo {
    base: char,
    /// Range of the cell's combining characters in the row's scratch buffer.
    marks: std::ops::Range<usize>,
    wide: bool,
    style: Style,
    blank: bool,
}

impl GhosttyScreen {
    fn point(at: RowAt, x: u16) -> Point {
        match at {
            RowAt::Active(y) => Point::Active(PointCoordinate { x, y: u32::from(y) }),
            RowAt::History(y) => Point::History(PointCoordinate { x, y }),
        }
    }

    /// Reads one row. A cell the library cannot resolve is read as blank.
    fn read_row(&self, at: RowAt) -> Row {
        let wrapped = self
            .term
            .grid_ref(Self::point(at, 0))
            .and_then(|grid| grid.row())
            .and_then(|row| row.is_wrapped())
            .unwrap_or(false);

        let mut cells: Vec<CellInfo> = Vec::with_capacity(usize::from(self.cols));
        let mut marks: Vec<char> = Vec::new();
        for x in 0..self.cols {
            let blank_cell = CellInfo {
                base: ' ',
                marks: 0..0,
                wide: false,
                style: Style::default(),
                blank: true,
            };
            let Ok(grid) = self.term.grid_ref(Self::point(at, x)) else {
                cells.push(blank_cell);
                continue;
            };
            let Ok(cell) = grid.cell() else {
                cells.push(blank_cell);
                continue;
            };
            let wide = match cell.wide() {
                // Spacers are the second half of a wide character or padding before one.
                Ok(CellWide::SpacerTail | CellWide::SpacerHead) => continue,
                Ok(CellWide::Wide) => true,
                _ => false,
            };
            let tag = cell.content_tag().unwrap_or(CellContentTag::Codepoint);
            let mut style = if cell.has_styling().unwrap_or(false) {
                grid.style().map(convert_style).unwrap_or_default()
            } else {
                Style::default()
            };
            let mark_start = marks.len();
            let base = match tag {
                CellContentTag::Codepoint => match cell.codepoint() {
                    Ok(0) | Err(_) => ' ',
                    Ok(codepoint) => {
                        char::from_u32(codepoint).unwrap_or(char::REPLACEMENT_CHARACTER)
                    }
                },
                CellContentTag::CodepointGrapheme => {
                    let mut buffer = ['\0'; 16];
                    let cluster: Vec<char> = match grid.graphemes(&mut buffer) {
                        Ok(len) => buffer[..len.min(buffer.len())].to_vec(),
                        Err(ghostty_vt::Error::OutOfSpace { required }) => {
                            let mut large = vec!['\0'; required];
                            let len = grid.graphemes(&mut large).unwrap_or(0);
                            large.truncate(len);
                            large
                        }
                        Err(_) => Vec::new(),
                    };
                    match cluster.split_first() {
                        Some((base, rest)) => {
                            marks.extend_from_slice(rest);
                            *base
                        }
                        None => ' ',
                    }
                }
                CellContentTag::BgColorPalette => {
                    if let Ok(index) = cell.bg_color_palette() {
                        style.bg = Color::Indexed(index.0);
                    }
                    ' '
                }
                CellContentTag::BgColorRgb => {
                    if let Ok(rgb) = cell.bg_color_rgb() {
                        style.bg = Color::Rgb(rgb.r, rgb.g, rgb.b);
                    }
                    ' '
                }
            };
            let visible = Attrs::INVERSE
                .union(Attrs::UNDERLINE)
                .union(Attrs::DOUBLE_UNDERLINE)
                .union(Attrs::CURLY_UNDERLINE)
                .union(Attrs::DOTTED_UNDERLINE)
                .union(Attrs::DASHED_UNDERLINE)
                .union(Attrs::STRIKEOUT);
            let blank = base == ' '
                && marks.len() == mark_start
                && !wide
                && style.bg == Color::Default
                && style.attrs.bits() & visible.bits() == 0;
            cells.push(CellInfo { base, marks: mark_start..marks.len(), wide, style, blank });
        }

        let end = if wrapped {
            cells.len()
        } else {
            cells.iter().rposition(|cell| !cell.blank).map_or(0, |last| last + 1)
        };
        let mut out = RowBuilder::new(wrapped, end);
        for cell in &cells[..end] {
            out.push(cell.base, &marks[cell.marks.clone()], cell.wide, cell.style);
        }
        out.finish()
    }

    /// Moves the library's scrollback rows into `self.scrolled`, oldest first.
    fn harvest(&mut self) {
        let count = self.term.scrollback_rows().unwrap_or(0);
        if count == 0 {
            return;
        }
        self.scrolled.reserve(count);
        for y in 0..count {
            // The scrollback budget keeps the row count far below `u32::MAX`.
            let row = self.read_row(RowAt::History(y as u32));
            self.scrolled.push(row);
        }
        // A byte limit of zero erases the retained history; then scrollback is enabled again.
        // Both calls only fail for an invalid handle, which `self.term` is not.
        let _ = self.term.set_scrollback_max_bytes(Some(0));
        let _ = self.term.set_scrollback_max_bytes(Some(SCROLLBACK_BYTES));
    }

    fn mode(&self, mode: Mode) -> bool {
        self.term.mode(mode).unwrap_or(false)
    }
}

impl VtScreen for GhosttyScreen {
    fn new(cols: u16, rows: u16, _options: ScreenOptions) -> Result<Self, ScreenError> {
        let cols = cols.max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        let fail = |error: ghostty_vt::Error| ScreenError::Backend {
            cols,
            rows,
            reason: error.to_string(),
        };
        let mut term = Terminal::new(Options { cols, rows, max_scrollback: SCROLLBACK_BYTES })
            .map_err(fail)?;
        // Spec §13.2: nothing the program can set is ever reported back.
        term.set_title_report(false).map_err(fail)?;
        term.set_enquiry_response(None);
        term.set_clipboard_write_policy(ClipboardWritePolicy::Deny);
        term.set_size_reports(false);
        // Harvested rows are immutable history; a taller screen must not pull them back.
        term.set_resize_pull_scrollback(false).map_err(fail)?;
        let render = RenderState::new().map_err(fail)?;
        Ok(Self {
            term,
            render: RefCell::new(render),
            cols,
            rows,
            replies: Vec::new(),
            scrolled: Vec::new(),
        })
    }

    fn feed(&mut self, bytes: &[u8]) {
        let mut rest = bytes;
        while !rest.is_empty() {
            // A piece ends before the next ESC (or at the size limit). Every escape sequence
            // therefore starts a piece, and the rows that scrolled off before it are harvested
            // before it can switch screens or clear the scrollback. That makes the harvest
            // independent of how the stream is split into feeds.
            let limit = rest.len().min(FEED_PIECE);
            let end = memchr::memchr(0x1b, &rest[1..limit]).map_or(limit, |offset| offset + 1);
            let (piece, tail) = rest.split_at(end);
            rest = tail;
            self.term.vt_write(piece);
            if self.term.has_events() {
                for event in self.term.events() {
                    if let Event::PtyWrite(data) = event {
                        self.replies.extend_from_slice(&data);
                    }
                }
            }
            self.harvest();
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        if self.term.resize(cols, rows, CELL_PIXELS.0, CELL_PIXELS.1).is_ok() {
            self.cols = cols;
            self.rows = rows;
        }
        for event in self.term.events() {
            if let Event::PtyWrite(data) = event {
                self.replies.extend_from_slice(&data);
            }
        }
        self.harvest();
    }

    fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    fn cursor(&self) -> CursorState {
        let (shape, blinking) = {
            let mut render = self.render.borrow_mut();
            match render.update(&self.term).and_then(|snapshot| snapshot.cursor()) {
                Ok(cursor) => {
                    let shape = match cursor.visual_style {
                        CursorVisualStyle::Bar => CursorShape::Bar,
                        CursorVisualStyle::Underline => CursorShape::Underline,
                        _ => CursorShape::Block,
                    };
                    (shape, cursor.blinking)
                }
                Err(_) => (CursorShape::Block, false),
            }
        };
        CursorState {
            row: self.term.cursor_y().unwrap_or(0),
            col: self.term.cursor_x().unwrap_or(0),
            visible: self.term.is_cursor_visible().unwrap_or(true),
            shape,
            blinking,
            pending_wrap: self.term.is_cursor_pending_wrap().unwrap_or(false),
        }
    }

    fn modes(&self) -> Modes {
        // The mode bits stay set independently; whether tracking is on at all follows xterm
        // (resetting any of the modes turns it off) and is reported separately.
        let mouse_tracking = if !self.term.is_mouse_tracking().unwrap_or(false) {
            MouseTracking::Off
        } else if self.mode(Mode::ANY_MOUSE) {
            MouseTracking::Motion
        } else if self.mode(Mode::BUTTON_MOUSE) {
            MouseTracking::Drag
        } else if self.mode(Mode::NORMAL_MOUSE) {
            MouseTracking::Click
        } else if self.mode(Mode::X10_MOUSE) {
            MouseTracking::X10
        } else {
            MouseTracking::Off
        };
        let mouse_encoding = if self.mode(Mode::SGR_MOUSE) {
            MouseEncoding::Sgr
        } else if self.mode(Mode::UTF8_MOUSE) {
            MouseEncoding::Utf8
        } else {
            MouseEncoding::Legacy
        };
        Modes {
            alt_screen: matches!(self.term.active_screen(), Ok(Screen::Alternate)),
            bracketed_paste: self.mode(Mode::BRACKETED_PASTE),
            mouse_tracking,
            mouse_encoding,
            focus_events: self.mode(Mode::FOCUS_EVENT),
            app_cursor: self.mode(Mode::DECCKM),
            app_keypad: self.mode(Mode::KEYPAD_KEYS),
            kitty_keyboard: self.term.kitty_keyboard_flags().map_or(0, |flags| flags.bits()),
            synchronized_update: self.mode(Mode::SYNC_OUTPUT),
        }
    }

    fn row(&self, row: u16) -> Row {
        if row >= self.rows {
            return Row::default();
        }
        self.read_row(RowAt::Active(row))
    }

    fn take_scrolled_rows(&mut self) -> Scrolled {
        Scrolled { cleared: false, rows: mem::take(&mut self.scrolled) }
    }

    fn take_replies(&mut self) -> Vec<u8> {
        mem::take(&mut self.replies)
    }

    fn end_synchronized_update(&mut self) {
        // Fails only for an invalid handle, which `self.term` is not.
        let _ = self.term.set_mode(Mode::SYNC_OUTPUT, false);
    }
}
