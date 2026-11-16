//! `alacritty_terminal` backend of [`VtScreen`] (ADR-011).
//!
//! The library provides the grid, the VT state machine, and reflow. This module adds what
//! Console needs on top (spec §5.5, §5.6, §13.2):
//!
//! * **Harvesting.** Rows that the library moves into its scrollback are converted to Console
//!   rows and removed from the library right away, so every screen stays as small as its
//!   visible area.
//! * **Synchronized updates.** The library's parser would buffer up to 2 MiB of input during a
//!   DEC 2026 update and replay it at the end. Console applies bytes immediately and only
//!   reports the mode, so that the daemon holds deltas instead (spec §5.5 item 7).
//! * **Bounds.** The library has no limit on OSC length, zero-width characters per cell, title
//!   length, or hyperlink length, and its kitty keyboard stack panics when it overflows. The
//!   limits below make pathological output safe (spec §5.6).
//! * **Split characters.** The library's parser loses a character when a multi-byte UTF-8
//!   character is split between two calls and certain bytes follow. The adapter only passes
//!   whole characters on and carries an incomplete one over to the next feed (spec §5.3).
//! * **Gaps.** DECSET 47/1047/1048, X10 mouse mode, the DECRQM answer for mode 2026, the
//!   kitty keyboard query after `CSI = u`, and ED 1 on the second row.
//!
//! All of this is done by a [`Handler`] proxy between the library's parser and its terminal.
//! When `alacritty_terminal` or `vte` is upgraded, compare `vte::ansi::Handler` with the proxy:
//! a method that is new in the trait must be added to it, or the terminal never sees it.

use std::fmt;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Row as GridRow};
use alacritty_terminal::index::Line;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::cursor_icon::CursorIcon;
use alacritty_terminal::vte::ansi::{
    self, Attr, CharsetIndex, ClearMode, CursorShape as VteCursorShape, CursorStyle, Handler,
    Hyperlink, KeyboardModes, KeyboardModesApplyBehavior, LineClearMode, Mode, ModifyOtherKeys,
    NamedColor, NamedPrivateMode, PrivateMode, Processor, Rgb, ScpCharPath, ScpUpdateMode,
    StandardCharset, TabulationClearMode, Timeout,
};
use unicode_width::UnicodeWidthChar;

use crate::parse::{Follower, ParserDialect, text_start};
use crate::screen::{
    Attrs, Color, CursorShape, CursorState, MAX_PENDING_BYTES, MAX_PENDING_ROWS, Modes,
    MouseEncoding, MouseTracking, Row, RowBuilder, ScreenError, ScreenOptions, Scrolled, Style,
    VtScreen, clamp_size, next_piece,
};

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// Scrollback cap handed to the library. It is never reached: rows are harvested at
/// [`HARVEST_HIGH_WATER`] and after every feed, and the library allocates history lazily.
const HISTORY_LIMIT: usize = 1 << 24;

/// Rows of library scrollback at which the proxy harvests in the middle of a feed. One parser
/// action scrolls at most one screen height, so the library never holds more than this plus
/// one screen of history, whatever the input is.
const HARVEST_HIGH_WATER: usize = 1024;

/// Longest OSC string passed to the library; the rest of a longer one is dropped up to its
/// terminator. The library's OSC buffer has no limit of its own.
const MAX_OSC_BYTES: usize = 1 << 20;

/// Longest title kept, in characters (spec §8.1: titles are length-limited).
const MAX_TITLE_CHARS: usize = 1024;

/// Longest OSC 8 hyperlink URI kept; longer links are ignored.
const MAX_HYPERLINK_BYTES: usize = 4096;

/// Longest OSC 8 hyperlink id kept.
const MAX_HYPERLINK_ID_BYTES: usize = 256;

/// Zero-width characters kept per cell; further ones are dropped.
const MAX_ZEROWIDTH: usize = 32;

/// Depth of the kitty keyboard stack at which further pushes are ignored. The library's own
/// limit is 4096, and reaching it panics (it removes an entry from the wrong stack).
const KEYBOARD_STACK_LIMIT: u16 = 4095;

/// Query replies collected from the library, shared with its event listener.
#[derive(Clone, Default)]
struct Replies(Arc<Mutex<Vec<u8>>>);

impl Replies {
    fn push(&self, bytes: &[u8]) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).extend_from_slice(bytes);
    }

    fn take(&self) -> Vec<u8> {
        mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl EventListener for Replies {
    fn send_event(&self, event: Event) {
        // Only direct answers are collected. Colour and clipboard requests would echo data the
        // program can set; they stay unanswered until a policy exists (spec §13.2).
        if let Event::PtyWrite(text) = event {
            self.push(text.as_bytes());
        }
    }
}

/// Screen size in the library's terms.
struct Dims {
    cols: usize,
    rows: usize,
}

impl Dims {
    fn new(cols: u16, rows: u16) -> Self {
        let (cols, rows) = clamp_size(cols, rows);
        Self { cols: usize::from(cols), rows: usize::from(rows) }
    }
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Turns off the parser's own handling of synchronized updates: it never reports a pending
/// update, so the parser never buffers input.
#[derive(Default)]
struct NoSyncBuffer;

impl Timeout for NoSyncBuffer {
    fn set_timeout(&mut self, _duration: Duration) {}

    fn clear_timeout(&mut self) {}

    fn pending_timeout(&self) -> bool {
        false
    }
}

/// Where the library's parser is with respect to OSC strings.
#[derive(Clone, Copy, Default)]
enum GuardState {
    /// Not in an escape sequence start or an OSC string.
    #[default]
    Other,
    /// After `ESC`.
    Esc,
    /// In an OSC string that is this many bytes long.
    Osc(usize),
}

/// Limits the length of OSC strings that reach the library's parser.
#[derive(Default)]
struct OscGuard {
    state: GuardState,
}

impl OscGuard {
    /// Passes `bytes` to `sink`, without the part of any OSC string beyond [`MAX_OSC_BYTES`].
    fn filter(&mut self, bytes: &[u8], mut sink: impl FnMut(&[u8])) {
        let mut start = 0;
        let mut pos = 0;
        while pos < bytes.len() {
            match self.state {
                GuardState::Other => match memchr::memchr(ESC, &bytes[pos..]) {
                    Some(offset) => {
                        pos += offset + 1;
                        self.state = GuardState::Esc;
                    }
                    None => pos = bytes.len(),
                },
                GuardState::Esc => {
                    // The parser leaves its escape state on CAN, SUB, and the printable
                    // bytes 0x20..=0x7E. It stays in it over every other byte: C0 controls,
                    // another ESC, DEL, and all bytes from 0x80.
                    self.state = match bytes[pos] {
                        b']' => GuardState::Osc(0),
                        CAN | SUB | 0x20..=0x7e => GuardState::Other,
                        _ => GuardState::Esc,
                    };
                    pos += 1;
                }
                GuardState::Osc(len) => {
                    let rest = &bytes[pos..];
                    let stop = rest.iter().position(|&b| matches!(b, BEL | ESC | CAN | SUB));
                    let take = stop.unwrap_or(rest.len());
                    let allowed = MAX_OSC_BYTES.saturating_sub(len).min(take);
                    if allowed < take {
                        sink(&bytes[start..pos + allowed]);
                        start = pos + take;
                    }
                    pos += take;
                    self.state = match stop.map(|_| bytes[pos]) {
                        None => GuardState::Osc(len + allowed),
                        Some(ESC) => GuardState::Esc,
                        Some(_) => GuardState::Other,
                    };
                    if stop.is_some() {
                        pos += 1;
                    }
                }
            }
        }
        if start < bytes.len() {
            sink(&bytes[start..]);
        }
    }
}

/// Number of bytes at the end of `bytes` that start a UTF-8 character without completing it.
/// Bytes that can never become a character are sometimes included too; that only delays them.
fn incomplete_utf8_suffix(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte < 0x80 {
            return 0;
        }
        if byte >= 0xc0 {
            let needed = match byte {
                0xf0.. => 4,
                0xe0.. => 3,
                _ => 2,
            };
            return if needed > back { back } else { 0 };
        }
    }
    0
}

/// Bytes of a UTF-8 character that was cut off by the end of a feed.
#[derive(Default)]
struct Utf8Carry {
    bytes: [u8; 3],
    len: usize,
}

/// Adapter state next to the library's terminal.
struct Ext {
    replies: Replies,
    /// Harvested rows that have not been taken yet.
    scrolled: Pending,
    /// ED 3 arrived since the last harvest was taken.
    cleared: bool,
    /// A synchronized update is open.
    sync: bool,
    /// X10 mouse mode (DECSET 9), which the library does not know.
    x10_mouse: bool,
    /// DECCOLM cleared the primary screen since the last `take_display_erased`.
    display_erased: bool,
    kitty_keyboard: bool,
    /// Depth of the kitty keyboard stack of the primary and of the alternate screen.
    keyboard_depth: [u16; 2],
}

/// Moves the library's scrollback rows into `out`, oldest first.
/// Harvested rows that have not been taken yet, and the bytes they hold.
#[derive(Default)]
struct Pending {
    rows: Vec<Row>,
    bytes: usize,
}

impl Pending {
    fn push(&mut self, row: Row) {
        self.bytes += row.output_bytes();
        self.rows.push(row);
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.bytes = 0;
    }

    /// [`MAX_PENDING_ROWS`] rows or [`MAX_PENDING_BYTES`] bytes wait.
    fn full(&self) -> bool {
        self.rows.len() >= MAX_PENDING_ROWS || self.bytes >= MAX_PENDING_BYTES
    }

    fn take(&mut self) -> Vec<Row> {
        self.bytes = 0;
        mem::take(&mut self.rows)
    }
}

fn harvest(term: &mut Term<Replies>, out: &mut Pending) {
    let history = term.grid().history_size();
    if history == 0 {
        return;
    }
    out.rows.reserve(history);
    let grid = term.grid();
    // History lines have negative indices; the oldest is the most negative. The count fits an
    // i32 because the library is capped at HISTORY_LIMIT (2^24) lines.
    for line in (1..=history as i32).rev() {
        out.push(convert_row(&grid[Line(-line)]));
    }
    term.grid_mut().clear_history();
}

fn convert_color(color: ansi::Color) -> Color {
    match color {
        ansi::Color::Named(named) => match named as usize {
            // The cast is exact: the arm only matches 0..=15.
            index @ 0..=15 => Color::Indexed(index as u8),
            _ => Color::Default,
        },
        ansi::Color::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        ansi::Color::Indexed(index) => Color::Indexed(index),
    }
}

fn convert_style(cell: &Cell) -> Style {
    const MAP: [(Flags, Attrs); 11] = [
        (Flags::BOLD, Attrs::BOLD),
        (Flags::DIM, Attrs::DIM),
        (Flags::ITALIC, Attrs::ITALIC),
        (Flags::UNDERLINE, Attrs::UNDERLINE),
        (Flags::DOUBLE_UNDERLINE, Attrs::DOUBLE_UNDERLINE),
        (Flags::UNDERCURL, Attrs::CURLY_UNDERLINE),
        (Flags::DOTTED_UNDERLINE, Attrs::DOTTED_UNDERLINE),
        (Flags::DASHED_UNDERLINE, Attrs::DASHED_UNDERLINE),
        (Flags::INVERSE, Attrs::INVERSE),
        (Flags::HIDDEN, Attrs::HIDDEN),
        (Flags::STRIKEOUT, Attrs::STRIKEOUT),
    ];
    let mut attrs = Attrs::empty();
    if !cell.flags.is_empty() {
        for (flag, attr) in MAP {
            if cell.flags.contains(flag) {
                attrs.insert(attr);
            }
        }
    }
    Style { fg: convert_color(cell.fg), bg: convert_color(cell.bg), attrs }
}

/// Flags that make a cell visible even when it holds a space.
const VISIBLE_FLAGS: Flags = Flags::INVERSE.union(Flags::ALL_UNDERLINES).union(Flags::STRIKEOUT);

/// What one grid cell contributes to a row.
enum CellKind {
    /// Nothing: the second half of a wide character, or the padding before one that did not
    /// fit at the end of the row.
    Skip,
    /// One blank cell: half of a wide character whose other half was erased or overwritten.
    /// The library leaves such halves behind; like xterm, Console shows them blank.
    Orphan,
    /// A character that is one cell wide.
    Narrow,
    /// A character that is two cells wide, followed by its spacer.
    Wide,
}

fn cell_kind(cells: &[Cell], index: usize) -> CellKind {
    let flags = cells[index].flags;
    if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) && index + 1 == cells.len() {
        CellKind::Skip
    } else if flags.contains(Flags::WIDE_CHAR_SPACER) {
        if index > 0 && cells[index - 1].flags.contains(Flags::WIDE_CHAR) {
            CellKind::Skip
        } else {
            CellKind::Orphan
        }
    } else if flags.contains(Flags::WIDE_CHAR) {
        if cells.get(index + 1).is_some_and(|next| next.flags.contains(Flags::WIDE_CHAR_SPACER)) {
            CellKind::Wide
        } else {
            CellKind::Orphan
        }
    } else {
        CellKind::Narrow
    }
}

/// A cell that shows nothing: trailing cells like this are not part of the row's text.
fn is_blank(cells: &[Cell], index: usize) -> bool {
    let cell = &cells[index];
    let invisible = cell.bg == ansi::Color::Named(NamedColor::Background)
        && !cell.flags.intersects(VISIBLE_FLAGS);
    match cell_kind(cells, index) {
        CellKind::Skip | CellKind::Wide => false,
        CellKind::Orphan => invisible,
        CellKind::Narrow => {
            invisible
                && (cell.c == ' ' || cell.c == '\t')
                && cell.zerowidth().is_none_or(<[char]>::is_empty)
        }
    }
}

fn convert_row(row: &GridRow<Cell>) -> Row {
    let cells = &row[..];
    let wrapped = cells.last().is_some_and(|cell| cell.flags.contains(Flags::WRAPLINE));
    let mut end = cells.len();
    if !wrapped {
        while end > 0 && is_blank(cells, end - 1) {
            end -= 1;
        }
    }

    let mut out = RowBuilder::new(wrapped, end);
    for (index, cell) in cells[..end].iter().enumerate() {
        let kind = cell_kind(cells, index);
        match kind {
            CellKind::Skip => {}
            CellKind::Orphan => out.push(' ', &[], false, convert_style(cell)),
            CellKind::Narrow | CellKind::Wide => {
                // The library stores a tab character in the cell where a tab started.
                let base = if cell.c == '\t' { ' ' } else { cell.c };
                let marks = cell.zerowidth().unwrap_or_default();
                out.push(base, marks, matches!(kind, CellKind::Wide), convert_style(cell));
            }
        }
    }
    out.finish()
}

/// Number of zero-width characters in the cell that the next zero-width character would be
/// attached to. Mirrors the cell selection of the library's `input`.
fn zerowidth_len_at_cursor(term: &Term<Replies>) -> usize {
    let grid = term.grid();
    let line = grid.cursor.point.line;
    let mut column = grid.cursor.point.column;
    if !grid.cursor.input_needs_wrap {
        column.0 = column.0.saturating_sub(1);
    }
    if grid[line][column].flags.contains(Flags::WIDE_CHAR_SPACER) {
        column.0 = column.0.saturating_sub(1);
    }
    grid[line][column].zerowidth().map_or(0, <[char]>::len)
}

/// Kitty keyboard protocol flags that are in effect, in the protocol's bit encoding.
fn kitty_flags(mode: TermMode) -> u8 {
    let mut flags = 0;
    for (flag, bit) in [
        (TermMode::DISAMBIGUATE_ESC_CODES, 1),
        (TermMode::REPORT_EVENT_TYPES, 2),
        (TermMode::REPORT_ALTERNATE_KEYS, 4),
        (TermMode::REPORT_ALL_KEYS_AS_ESC, 8),
        (TermMode::REPORT_ASSOCIATED_TEXT, 16),
    ] {
        if mode.contains(flag) {
            flags |= bit;
        }
    }
    flags
}

/// Sits between the library's parser and its terminal.
struct Proxy<'a> {
    term: &'a mut Term<Replies>,
    ext: &'a mut Ext,
}

impl Proxy<'_> {
    /// Called before every action that can scroll rows into the library's scrollback.
    #[inline]
    fn before_scroll(&mut self) {
        if self.term.grid().history_size() >= HARVEST_HIGH_WATER {
            harvest(self.term, &mut self.ext.scrolled);
        }
    }

    fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    fn report_private(&self, mode: u16, set: bool) {
        let state = if set { 1 } else { 2 };
        self.ext.replies.push(format!("\x1b[?{mode};{state}$y").as_bytes());
    }
}

/// Forwards handler methods to the library's terminal unchanged.
macro_rules! forward {
    ($( fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*); )*) => {
        $(
            #[inline]
            fn $name(&mut self $(, $arg: $ty)*) {
                Handler::$name(&mut *self.term $(, $arg)*)
            }
        )*
    };
}

/// Forwards handler methods that can scroll rows off the top of the screen.
macro_rules! forward_scrolling {
    ($( fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*); )*) => {
        $(
            #[inline]
            fn $name(&mut self $(, $arg: $ty)*) {
                self.before_scroll();
                Handler::$name(&mut *self.term $(, $arg)*)
            }
        )*
    };
}

impl Handler for Proxy<'_> {
    forward! {
        fn set_cursor_style(&mut self, style: Option<CursorStyle>);
        fn set_cursor_shape(&mut self, shape: VteCursorShape);
        fn goto(&mut self, line: i32, col: usize);
        fn goto_line(&mut self, line: i32);
        fn goto_col(&mut self, col: usize);
        fn insert_blank(&mut self, count: usize);
        fn move_up(&mut self, rows: usize);
        fn move_down(&mut self, rows: usize);
        fn identify_terminal(&mut self, intermediate: Option<char>);
        fn device_status(&mut self, arg: usize);
        fn move_forward(&mut self, cols: usize);
        fn move_backward(&mut self, cols: usize);
        fn move_down_and_cr(&mut self, rows: usize);
        fn move_up_and_cr(&mut self, rows: usize);
        fn backspace(&mut self);
        fn carriage_return(&mut self);
        fn bell(&mut self);
        fn substitute(&mut self);
        fn set_horizontal_tabstop(&mut self);
        fn scroll_down(&mut self, rows: usize);
        fn insert_blank_lines(&mut self, rows: usize);
        fn erase_chars(&mut self, count: usize);
        fn delete_chars(&mut self, count: usize);
        fn move_backward_tabs(&mut self, count: u16);
        fn move_forward_tabs(&mut self, count: u16);
        fn save_cursor_position(&mut self);
        fn restore_cursor_position(&mut self);
        fn clear_line(&mut self, mode: LineClearMode);
        fn clear_tabs(&mut self, mode: TabulationClearMode);
        fn set_tabs(&mut self, interval: u16);
        fn reverse_index(&mut self);
        fn terminal_attribute(&mut self, attr: Attr);
        fn set_mode(&mut self, mode: Mode);
        fn unset_mode(&mut self, mode: Mode);
        fn report_mode(&mut self, mode: Mode);
        fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>);
        fn set_keypad_application_mode(&mut self);
        fn unset_keypad_application_mode(&mut self);
        fn set_active_charset(&mut self, index: CharsetIndex);
        fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset);
        fn set_color(&mut self, index: usize, color: Rgb);
        fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str);
        fn reset_color(&mut self, index: usize);
        fn clipboard_store(&mut self, clipboard: u8, base64: &[u8]);
        fn clipboard_load(&mut self, clipboard: u8, terminator: &str);
        fn decaln(&mut self);
        fn push_title(&mut self);
        fn pop_title(&mut self);
        fn text_area_size_pixels(&mut self);
        fn text_area_size_chars(&mut self);
        fn set_mouse_cursor_icon(&mut self, icon: CursorIcon);
        fn set_keyboard_mode(&mut self, mode: KeyboardModes, apply: KeyboardModesApplyBehavior);
        fn set_modify_other_keys(&mut self, mode: ModifyOtherKeys);
        fn report_modify_other_keys(&mut self);
        fn set_scp(&mut self, char_path: ScpCharPath, update_mode: ScpUpdateMode);
    }

    forward_scrolling! {
        fn put_tab(&mut self, count: u16);
        fn linefeed(&mut self);
        fn newline(&mut self);
        fn scroll_up(&mut self, rows: usize);
        fn delete_lines(&mut self, rows: usize);
    }

    #[inline]
    fn input(&mut self, c: char) {
        if !c.is_ascii()
            && c.width() == Some(0)
            && zerowidth_len_at_cursor(self.term) >= MAX_ZEROWIDTH
        {
            return;
        }
        self.before_scroll();
        Handler::input(&mut *self.term, c);
    }

    fn clear_screen(&mut self, mode: ClearMode) {
        if matches!(mode, ClearMode::Saved) {
            if !self.alt_screen() {
                // ED 3: rows that scrolled off before it are gone (spec §5.5 item 4).
                self.ext.scrolled.clear();
                self.ext.cleared = true;
            }
        } else {
            self.before_scroll();
        }
        if matches!(mode, ClearMode::Above) && self.term.grid().cursor.point.line == Line(1) {
            // The library erases the rows above the cursor only from the third row on.
            self.term.grid_mut().reset_region(..Line(1));
        }
        Handler::clear_screen(&mut *self.term, mode);
    }

    fn reset_state(&mut self) {
        // RIS clears the library's scrollback. Rows that already left the screen stay history.
        harvest(self.term, &mut self.ext.scrolled);
        self.ext.sync = false;
        self.ext.x10_mouse = false;
        self.ext.keyboard_depth = [0, 0];
        Handler::reset_state(&mut *self.term);
    }

    fn set_title(&mut self, title: Option<String>) {
        let title = title.map(|mut title| {
            if let Some((index, _)) = title.char_indices().nth(MAX_TITLE_CHARS) {
                title.truncate(index);
            }
            title
        });
        Handler::set_title(&mut *self.term, title);
    }

    fn set_hyperlink(&mut self, hyperlink: Option<Hyperlink>) {
        let hyperlink = hyperlink.filter(|link| {
            link.uri.len() <= MAX_HYPERLINK_BYTES
                && link.id.as_ref().is_none_or(|id| id.len() <= MAX_HYPERLINK_ID_BYTES)
        });
        Handler::set_hyperlink(&mut *self.term, hyperlink);
    }

    fn set_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Named(NamedPrivateMode::SyncUpdate) => self.ext.sync = true,
            PrivateMode::Unknown(9) => {
                Handler::unset_private_mode(
                    &mut *self.term,
                    NamedPrivateMode::ReportMouseClicks.into(),
                );
                Handler::unset_private_mode(
                    &mut *self.term,
                    NamedPrivateMode::ReportCellMouseMotion.into(),
                );
                Handler::unset_private_mode(
                    &mut *self.term,
                    NamedPrivateMode::ReportAllMouseMotion.into(),
                );
                self.ext.x10_mouse = true;
            }
            PrivateMode::Unknown(47 | 1047) => {
                if !self.alt_screen() {
                    // Only the active grid can be harvested, so empty the primary one first.
                    harvest(self.term, &mut self.ext.scrolled);
                    self.term.swap_alt();
                }
            }
            PrivateMode::Unknown(1048) => Handler::save_cursor_position(&mut *self.term),
            PrivateMode::Named(NamedPrivateMode::SwapScreenAndSetRestoreCursor) => {
                harvest(self.term, &mut self.ext.scrolled);
                Handler::set_private_mode(&mut *self.term, mode);
            }
            PrivateMode::Named(NamedPrivateMode::ColumnMode) => {
                // DECCOLM: the library clears the screen (it does not resize).
                self.ext.display_erased |= !self.alt_screen();
                Handler::set_private_mode(&mut *self.term, mode);
            }
            mode => {
                if matches!(
                    mode,
                    PrivateMode::Named(
                        NamedPrivateMode::ReportMouseClicks
                            | NamedPrivateMode::ReportCellMouseMotion
                            | NamedPrivateMode::ReportAllMouseMotion
                    )
                ) {
                    self.ext.x10_mouse = false;
                }
                Handler::set_private_mode(&mut *self.term, mode);
            }
        }
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Named(NamedPrivateMode::SyncUpdate) => self.ext.sync = false,
            PrivateMode::Unknown(9) => self.ext.x10_mouse = false,
            PrivateMode::Unknown(47 | 1047) => {
                if self.alt_screen() {
                    self.term.swap_alt();
                }
            }
            PrivateMode::Unknown(1048) => Handler::restore_cursor_position(&mut *self.term),
            PrivateMode::Named(NamedPrivateMode::ColumnMode) => {
                self.ext.display_erased |= !self.alt_screen();
                Handler::unset_private_mode(&mut *self.term, mode);
            }
            mode => Handler::unset_private_mode(&mut *self.term, mode),
        }
    }

    fn report_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Named(NamedPrivateMode::SyncUpdate) => {
                self.report_private(2026, self.ext.sync);
            }
            PrivateMode::Unknown(9) => self.report_private(9, self.ext.x10_mouse),
            PrivateMode::Unknown(mode @ (47 | 1047)) => {
                self.report_private(mode, self.alt_screen())
            }
            mode => Handler::report_private_mode(&mut *self.term, mode),
        }
    }

    fn report_keyboard_mode(&mut self) {
        if !self.ext.kitty_keyboard {
            return;
        }
        // The library answers with the top of its stack, which misses changes made with
        // `CSI = flags ; mode u`. The protocol asks for the flags that are in effect.
        let flags = kitty_flags(*self.term.mode());
        self.ext.replies.push(format!("\x1b[?{flags}u").as_bytes());
    }

    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        if !self.ext.kitty_keyboard {
            return;
        }
        let depth = &mut self.ext.keyboard_depth
            [usize::from(self.term.mode().contains(TermMode::ALT_SCREEN))];
        if *depth >= KEYBOARD_STACK_LIMIT {
            return;
        }
        *depth += 1;
        Handler::push_keyboard_mode(&mut *self.term, mode);
    }

    fn pop_keyboard_modes(&mut self, count: u16) {
        let depth = &mut self.ext.keyboard_depth
            [usize::from(self.term.mode().contains(TermMode::ALT_SCREEN))];
        *depth = depth.saturating_sub(count);
        Handler::pop_keyboard_modes(&mut *self.term, count);
    }
}

/// A [`VtScreen`] backed by `alacritty_terminal` 0.26 (ADR-011). `Send`.
pub struct AlacrittyScreen {
    term: Term<Replies>,
    parser: Processor<NoSyncBuffer>,
    guard: OscGuard,
    carry: Utf8Carry,
    /// The parser state, followed to split a piece after the sequence it starts with.
    parse: Follower,
    ext: Ext,
}

impl fmt::Debug for AlacrittyScreen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (cols, rows) = self.size();
        f.debug_struct("AlacrittyScreen")
            .field("cols", &cols)
            .field("rows", &rows)
            .finish_non_exhaustive()
    }
}

impl AlacrittyScreen {
    /// Processes one piece of input completely and harvests the rows it scrolled off.
    fn feed_piece(&mut self, mut bytes: &[u8]) {
        let Self { term, parser, guard, carry, ext, .. } = self;
        let mut parse = |piece: &[u8]| {
            guard.filter(piece, |slice| {
                let mut proxy = Proxy { term: &mut *term, ext: &mut *ext };
                parser.advance(&mut proxy, slice);
            });
        };
        // The parser must never see a piece that ends inside a UTF-8 character (see the module
        // documentation). First complete a character carried over from the last feed.
        while carry.len > 0 && !bytes.is_empty() {
            let mut joined = [0u8; 8];
            joined[..carry.len].copy_from_slice(&carry.bytes[..carry.len]);
            let take = bytes.len().min(4);
            joined[carry.len..carry.len + take].copy_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            let joined = &joined[..carry.len + take];
            let (whole, rest) = joined.split_at(joined.len() - incomplete_utf8_suffix(joined));
            parse(whole);
            carry.bytes[..rest.len()].copy_from_slice(rest);
            carry.len = rest.len();
        }
        if carry.len == 0 {
            let (whole, rest) = bytes.split_at(bytes.len() - incomplete_utf8_suffix(bytes));
            parse(whole);
            carry.bytes[..rest.len()].copy_from_slice(rest);
            carry.len = rest.len();
        }
        harvest(term, &mut ext.scrolled);
    }
}

impl VtScreen for AlacrittyScreen {
    const PARSER: ParserDialect = ParserDialect::Vte;

    fn new(cols: u16, rows: u16, options: ScreenOptions) -> Result<Self, ScreenError> {
        let replies = Replies::default();
        let config = Config {
            scrolling_history: HISTORY_LIMIT,
            kitty_keyboard: options.kitty_keyboard,
            // Clipboard access needs the policy of spec §13.2 first.
            osc52: Osc52::Disabled,
            ..Config::default()
        };
        let term = Term::new(config, &Dims::new(cols, rows), replies.clone());
        Ok(Self {
            term,
            parser: Processor::new(),
            guard: OscGuard::default(),
            carry: Utf8Carry::default(),
            parse: Follower::new(Self::PARSER),
            ext: Ext {
                replies,
                scrolled: Pending::default(),
                cleared: false,
                sync: false,
                x10_mouse: false,
                display_erased: false,
                kitty_keyboard: options.kitty_keyboard,
                keyboard_depth: [0, 0],
            },
        })
    }

    fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut consumed = 0;
        while consumed < bytes.len() {
            if consumed > 0 && self.ext.scrolled.full() {
                break;
            }
            let piece = &bytes[consumed..consumed + next_piece(&bytes[consumed..])];
            // The sequence a piece starts with goes first, so that the erase of a DECCOLM is
            // marked before the text after it.
            let split = text_start(&mut self.parse, piece);
            if split > 0 {
                self.feed_piece(&piece[..split]);
                if self.ext.display_erased {
                    consumed += split;
                    break;
                }
            }
            if split < piece.len() {
                self.feed_piece(&piece[split..]);
            }
            consumed += piece.len();
        }
        consumed
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(Dims::new(cols, rows));
        harvest(&mut self.term, &mut self.ext.scrolled);
    }

    fn size(&self) -> (u16, u16) {
        // The terminal was created and resized from u16 values, so both fit.
        (self.term.columns() as u16, self.term.screen_lines() as u16)
    }

    fn cursor(&self) -> CursorState {
        let cursor = &self.term.grid().cursor;
        let style = self.term.cursor_style();
        CursorState {
            // The cursor is always inside the screen, whose size fits u16.
            row: cursor.point.line.0.max(0) as u16,
            col: cursor.point.column.0 as u16,
            visible: self.term.mode().contains(TermMode::SHOW_CURSOR),
            shape: match style.shape {
                VteCursorShape::Underline => CursorShape::Underline,
                VteCursorShape::Beam => CursorShape::Bar,
                VteCursorShape::Block | VteCursorShape::HollowBlock | VteCursorShape::Hidden => {
                    CursorShape::Block
                }
            },
            blinking: style.blinking,
            pending_wrap: cursor.input_needs_wrap,
        }
    }

    fn modes(&self) -> Modes {
        let mode = *self.term.mode();
        let mouse_tracking = if mode.contains(TermMode::MOUSE_MOTION) {
            MouseTracking::Motion
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            MouseTracking::Drag
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            MouseTracking::Click
        } else if self.ext.x10_mouse {
            MouseTracking::X10
        } else {
            MouseTracking::Off
        };
        let mouse_encoding = if mode.contains(TermMode::SGR_MOUSE) {
            MouseEncoding::Sgr
        } else if mode.contains(TermMode::UTF8_MOUSE) {
            MouseEncoding::Utf8
        } else {
            MouseEncoding::Legacy
        };
        Modes {
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
            mouse_tracking,
            mouse_encoding,
            focus_events: mode.contains(TermMode::FOCUS_IN_OUT),
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            app_keypad: mode.contains(TermMode::APP_KEYPAD),
            kitty_keyboard: kitty_flags(mode),
            synchronized_update: self.ext.sync,
        }
    }

    fn row(&self, row: u16) -> Row {
        if usize::from(row) >= self.term.screen_lines() {
            return Row::default();
        }
        convert_row(&self.term.grid()[Line(i32::from(row))])
    }

    fn take_scrolled_rows(&mut self) -> Scrolled {
        Scrolled { cleared: mem::take(&mut self.ext.cleared), rows: self.ext.scrolled.take() }
    }

    fn take_replies(&mut self) -> Vec<u8> {
        self.ext.replies.take()
    }

    fn end_synchronized_update(&mut self) {
        self.ext.sync = false;
    }

    fn take_display_erased(&mut self) -> bool {
        mem::take(&mut self.ext.display_erased)
    }
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::index::Column;

    use super::*;

    fn guard_output(parts: &[&[u8]]) -> Vec<u8> {
        let mut guard = OscGuard::default();
        let mut out = Vec::new();
        for part in parts {
            guard.filter(part, |slice| out.extend_from_slice(slice));
        }
        out
    }

    #[test]
    fn screen_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<AlacrittyScreen>();
    }

    #[test]
    fn osc_guard_passes_normal_streams_unchanged() {
        let stream: &[u8] =
            b"text\x1b[31m\x1b]0;title\x07more\x1b]8;;http://x\x1b\\link\x1bPdcs\x1b\\";
        assert_eq!(guard_output(&[stream]), stream);
        for cut in 0..=stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(guard_output(&[a, b]), stream, "cut at {cut}");
        }
    }

    #[test]
    fn osc_guard_cuts_overlong_osc_strings() {
        let payload = vec![b'x'; MAX_OSC_BYTES + 5000];
        let mut stream = b"a\x1b]0;".to_vec();
        stream.extend_from_slice(&payload);
        stream.extend_from_slice(b"\x07b");

        let mut expected = b"a\x1b]".to_vec();
        expected.extend_from_slice(b"0;");
        expected.extend_from_slice(&payload[..MAX_OSC_BYTES - 2]);
        expected.extend_from_slice(b"\x07b");

        assert_eq!(guard_output(&[&stream]), expected);
        let chunks: Vec<&[u8]> = stream.chunks(4099).collect();
        assert_eq!(guard_output(&chunks), expected);
        // The parser stays in its escape state over C0 controls, DEL, and 8-bit bytes, so the
        // guard must too.
        for prefix in [&b"\x1b\xff]0;"[..], b"\x1b\x7f\x80\x9c]0;", b"\x1b\x00\x1b\xc3\xa9]0;"] {
            let mut stream = prefix.to_vec();
            stream.extend_from_slice(&payload);
            assert_eq!(
                guard_output(&[&stream]).len(),
                prefix.len() - 2 + MAX_OSC_BYTES,
                "{prefix:?}"
            );
        }
        let mut sneaky = b"\x1b\n]0;".to_vec();
        sneaky.extend_from_slice(&payload);
        assert_eq!(guard_output(&[&sneaky]).len(), 3 + MAX_OSC_BYTES);
    }

    /// Reports whether the parser dispatched an OSC.
    #[derive(Default)]
    struct OscProbe {
        dispatched: bool,
    }

    impl alacritty_terminal::vte::Perform for OscProbe {
        fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {
            self.dispatched = true;
        }
    }

    /// Whether the library's parser is inside an OSC string after `stream`: only then does a
    /// BEL dispatch an OSC.
    fn parser_is_in_osc_string(stream: &[u8]) -> bool {
        let mut parser: alacritty_terminal::vte::Parser = alacritty_terminal::vte::Parser::new();
        parser.advance(&mut OscProbe::default(), stream);
        let mut probe = OscProbe::default();
        parser.advance(&mut probe, &[BEL]);
        probe.dispatched
    }

    #[test]
    fn guard_follows_the_parser_over_eight_bit_bytes() {
        for stream in [
            &b"\x1b]"[..],
            b"\x1b\xff]",
            b"\x1b\x7f]",
            b"\x1b\x80\x9c]",
            b"\x1b\x00\x1f]",
            b"\x1b\x1b]",
            b"\x1b\xc3\xa9]",
        ] {
            assert!(parser_is_in_osc_string(stream), "{stream:?}");
            let mut guard = OscGuard::default();
            guard.filter(stream, |_| {});
            assert!(matches!(guard.state, GuardState::Osc(_)), "{stream:?}");
        }
        for stream in [
            &b"\x1b ]"[..],
            b"\x1b[]",
            b"\x1b\x18]",
            b"\x1b\x1a]",
            b"]",
            b"\x1b]\x07",
            b"\x1b]\x18",
        ] {
            assert!(!parser_is_in_osc_string(stream), "{stream:?}");
            let mut guard = OscGuard::default();
            guard.filter(stream, |_| {});
            assert!(!matches!(guard.state, GuardState::Osc(_)), "{stream:?}");
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 4000,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// The guard is inside an OSC string exactly when the library's parser is, whatever
        /// the bytes are. If the guard were outside while the parser is inside, the parser's
        /// unbounded OSC buffer would be reachable (spec §5.6).
        #[test]
        fn guard_state_matches_the_parser(
            stream in proptest::collection::vec(
                proptest::prop_oneof![
                    6 => proptest::strategy::Just(ESC),
                    4 => proptest::strategy::Just(b']'),
                    2 => proptest::strategy::Just(BEL),
                    1 => proptest::strategy::Just(CAN),
                    1 => proptest::strategy::Just(SUB),
                    1 => proptest::strategy::Just(0x7f_u8),
                    1 => proptest::strategy::Just(b'X'),
                    3 => 0x00_u8..0x20,
                    3 => 0x20_u8..0x7f,
                    4 => 0x80_u8..=0xff,
                    2 => proptest::sample::select(b"[P_X^Y;0123 ".to_vec()),
                ],
                0..24,
            ),
            cut in proptest::prelude::any::<usize>(),
        ) {
            let mut guard = OscGuard::default();
            let mut forwarded = Vec::new();
            let (first, second) = stream.split_at(cut % (stream.len() + 1));
            guard.filter(first, |slice| forwarded.extend_from_slice(slice));
            guard.filter(second, |slice| forwarded.extend_from_slice(slice));
            proptest::prop_assert_eq!(&forwarded, &stream);
            proptest::prop_assert_eq!(
                matches!(guard.state, GuardState::Osc(_)),
                parser_is_in_osc_string(&stream)
            );
        }
    }

    #[test]
    fn incomplete_utf8_suffix_lengths() {
        let cases: [(&[u8], usize); 12] = [
            (b"", 0),
            (b"abc", 0),
            ("é".as_bytes(), 0),
            (b"a\xc3", 1),
            (b"\xe4\xb8", 2),
            (b"\xe4", 1),
            ("中".as_bytes(), 0),
            (b"\xf0\x9f\x91", 3),
            (b"\xf0\x9f", 2),
            ("👨".as_bytes(), 0),
            (b"\x80\x80\x80\x80", 0),
            (b"\xc3a", 0),
        ];
        for (bytes, expected) in cases {
            assert_eq!(incomplete_utf8_suffix(bytes), expected, "{bytes:?}");
        }
    }

    /// Pins the upstream defect that the UTF-8 carry in `feed` works around: when a character
    /// is split between two `advance` calls, the parser can drop the character after it.
    /// When this test fails, the library was fixed (the carry is harmless and may stay).
    #[test]
    fn upstream_split_utf8_drops_the_next_character() {
        let mut term = Term::new(Config::default(), &Dims::new(10, 2), Replies::default());
        let mut parser: Processor<NoSyncBuffer> = Processor::new();
        // "éaé" with the first character split after its first byte.
        parser.advance(&mut term, b"\xc3");
        parser.advance(&mut term, b"\xa9a\xc3\xa9");
        assert_eq!(convert_row(&term.grid()[Line(0)]).text, "éé");

        // The adapter does not lose it.
        let mut screen = AlacrittyScreen::new(10, 2, ScreenOptions::default()).unwrap();
        screen.feed_all(b"\xc3");
        screen.feed_all(b"\xa9a\xc3\xa9");
        assert_eq!(screen.row(0).text, "éaé");
    }

    /// Pins the upstream behaviour that `convert_row` normalises: erasing the second half of
    /// a wide character leaves the first half flagged as wide.
    #[test]
    fn upstream_erased_wide_half_leaves_an_orphan() {
        let mut term = Term::new(Config::default(), &Dims::new(4, 1), Replies::default());
        let mut parser: Processor<NoSyncBuffer> = Processor::new();
        parser.advance(&mut term, "한\x08\x1b[Xab".as_bytes());
        let row = &term.grid()[Line(0)];
        assert!(row[Column(0)].flags.contains(Flags::WIDE_CHAR));
        assert!(!row[Column(1)].flags.contains(Flags::WIDE_CHAR_SPACER));

        let converted = convert_row(row);
        assert_eq!(converted.text, " ab");
        assert_eq!(converted.cells(), 3);
    }

    /// Pins the upstream defect that the proxy's `clear_screen` works around: ED 1 with the
    /// cursor on the second row leaves the first row alone. When this test fails, the library
    /// was fixed and the workaround can go.
    #[test]
    fn upstream_erase_above_on_second_row_keeps_first_row() {
        let mut term = Term::new(Config::default(), &Dims::new(10, 4), Replies::default());
        let mut parser: Processor<NoSyncBuffer> = Processor::new();
        parser.advance(&mut term, b"L0\r\nL1\x1b[2;1H\x1b[1J");
        assert_eq!(convert_row(&term.grid()[Line(0)]).text, "L0");
        assert_eq!(convert_row(&term.grid()[Line(1)]).text, " 1");
    }

    /// Pins the upstream defect that [`KEYBOARD_STACK_LIMIT`] guards against. When this test
    /// fails, the library was fixed and the guard can go.
    #[test]
    #[should_panic]
    fn upstream_keyboard_stack_overflow_panics() {
        let config = Config { kitty_keyboard: true, ..Config::default() };
        let mut term = Term::new(config, &Dims::new(80, 24), Replies::default());
        let mut parser: Processor<NoSyncBuffer> = Processor::new();
        for _ in 0..5000 {
            parser.advance(&mut term, b"\x1b[>1u");
        }
    }
}
