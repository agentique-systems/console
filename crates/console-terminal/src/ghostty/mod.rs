//! libghostty-vt backend of [`VtScreen`], through Console's own binding to the library's C ABI
//! (spec §5.7, §19.2 Spike V).
//!
//! The library is the static libghostty-vt 1.0.1 that `cargo xtask vt` builds; the build script
//! links it and never downloads anything. [`ffi`] declares the subset of the C ABI used here;
//! [`layout`] decodes the library's packed cells.
//!
//! How the [`VtScreen`] contract maps onto the library:
//!
//! * **Replies.** The library calls a write-PTY callback for every answer. The callback appends
//!   to a buffer owned by this screen. Title reports, clipboard reads, ENQ, and size reports
//!   stay off (the library's defaults; the switch that exists is set explicitly), spec §12.2.
//!   XTVERSION is answered as Console.
//! * **Rows are read in bulk.** The library's render state copies the screen, and, with an
//!   overscan request, the scrollback rows directly above it. Each row is read as one array of
//!   packed cells (`GHOSTTY_RENDER_STATE_ROW_DATA_CELLS_RAW`) and decoded in Rust. A style takes
//!   one more call per style id and row (a style id is only valid within its page, so nothing is
//!   cached across rows); a cluster of several codepoints takes one more call per cell.
//! * **Scrolled rows.** The library has no call that hands out rows as they scroll off. Within
//!   one `feed` call the backend reads the scrollback rows in batches of at most
//!   [`HARVEST_BATCH`] through the render state, always before a sequence that could change the
//!   scrollback, the active screen, or the size, and before the call returns; then it erases the
//!   library's scrollback by setting its byte limit to zero and back. To find those sequences it
//!   follows the library's parser state (`parse.rs`): RIS, any `CSI … J`, any `CSI … h`/`l`, a
//!   restore of private modes (`CSI ? … r`), and any 8-bit C1 control inside a sequence or a
//!   string. Scrollback beyond the overscan limit (only a very large reflow or repeat produces
//!   that much at once) is read cell by cell through grid references, oldest first. Because
//!   rows are read in batches, the rows of one batch can come on top of
//!   [`MAX_PENDING_BYTES`](crate::MAX_PENDING_BYTES).
//! * **Size.** The size belongs to the pane (spec §7.6). When a program changes it (DECCOLM:
//!   `CSI ? 3 h` with mode 40 set), the backend reads the rows that moved and puts it back.
//! * **Kitty graphics** are handled by Console itself (spec §5.6, §9.4): the library stores no
//!   image and buffers no APC payload.
//! * **Visible rows** are converted only when the render state marks them changed.
//! * **ED 3** is not reported by the library, so [`Scrolled::cleared`] is never set; the
//!   emulator adapter recognizes erases itself.
//! * A terminal handle is a raw pointer, so the screen is neither `Send` nor `Sync`.
//! * [`ScreenOptions::kitty_keyboard`] is ignored; the protocol is always on.

mod ffi;
mod layout;

use std::cell::RefCell;
use std::ffi::{CStr, c_void};
use std::fmt;
use std::mem;
use std::ptr;

use self::layout::{CellLayout, Content, Width};
use crate::parse::{Csi, ESC, Follower, ParserDialect, Step, is_c1};
use crate::screen::{
    Attrs, Color, CursorShape, CursorState, MAX_COLS, MAX_PENDING_BYTES, MAX_PENDING_ROWS, Modes,
    MouseEncoding, MouseTracking, Row, RowBuilder, ScreenError, ScreenOptions, Scrolled, Style,
    VtScreen, clamp_size, next_piece,
};

/// Scrollback budget of the library. It only has to hold the rows that scroll off while one
/// piece of input is processed; they are harvested right after.
const SCROLLBACK_BYTES: usize = 256 * 1024 * 1024;

/// Most scrollback rows one render-state update captures above the screen. Older rows (only a
/// very large reflow or repeat produces more at once) are read cell by cell.
const OVERSCAN_ROWS: u16 = 4096;

/// Scrollback rows that may wait in the library during one `feed` call before they are read.
/// Reading them in batches spreads the cost of a render-state update over many rows; every
/// row is read before `feed` returns.
const HARVEST_BATCH: usize = 1024;

/// Whether a piece of input may change the library's scrollback, active screen, or size, so
/// that waiting scrollback rows must be read before it: RIS, any erase (`CSI … J`), any mode
/// change (`CSI … h`/`l`, which includes the screen switches and DECCOLM), a restore of private
/// modes (`CSI ? … r`), or an 8-bit C1 control while the parser is not in the ground state
/// (`ESC 0x9B 3 J` is ED 3). `parse` follows the library's parser across pieces and calls. A
/// piece holds at most one `ESC`, at its start (`next_piece`), so once the parser is back in
/// the ground state the rest of the piece is text.
///
/// For such a piece, returns where the text after the sequence starts, so that the text is
/// written after the backend has acted on the sequence (a DECCOLM's text must not be printed at
/// the width the backend is about to undo).
fn may_change_scrollback(parse: &mut Follower, piece: &[u8]) -> Option<Hazard> {
    let mut hazard = false;
    let mut modes = None;
    for (index, &byte) in piece.iter().enumerate() {
        if parse.at_ground() && byte != ESC {
            return hazard.then_some(Hazard { text_start: index, modes });
        }
        hazard |= !parse.at_ground() && is_c1(byte);
        hazard |= match parse.step(byte) {
            Step::Esc(last) => last == b'c',
            Step::Csi(csi) => {
                modes = csi.private_mode().then_some(csi);
                matches!(csi.last, b'J' | b'h' | b'l')
                    || (csi.last == b'r' && csi.marker == Some(b'?'))
            }
            Step::None | Step::Started => false,
        };
    }
    hazard.then_some(Hazard { text_start: piece.len(), modes })
}

/// A piece that may change the scrollback, the active screen, or the size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hazard {
    /// Where the text after the sequence starts.
    text_start: usize,
    /// The sequence, if it sets, resets, or restores private modes: it may be DECCOLM.
    modes: Option<Csi>,
}

/// Kitty graphics image storage in the library, in bytes: none, which turns the protocol off in
/// the library (Console handles it, spec §5.6).
const KITTY_IMAGE_STORAGE: u64 = 0;

/// Bytes of an APC payload the library buffers: none, so that an image sent to the terminal
/// costs the library no memory (spec §10.3).
const APC_MAX_BYTES: usize = 0;

/// Cell size passed to the library on resize. Console has no pixel geometry in the session
/// host, and pixel size reports are off.
const CELL_PIXELS: (u32, u32) = (8, 16);

/// The terminal name and version reported to XTVERSION (`CSI > q`).
const XTVERSION: &str = concat!("Console ", env!("CARGO_PKG_VERSION"));

/// Memory the library reports for one terminal (`GHOSTTY_TERMINAL_DATA_MEMORY_USAGE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LibraryMemory {
    /// Address space reserved for the pages of both screens, in bytes.
    pub virtual_bytes: u64,
    /// Physical memory used by the pages of both screens, in bytes. The library documents this
    /// as the figure to budget against.
    pub resident_bytes: u64,
    /// Number of pages of both screens.
    pub pages: u64,
}

/// The type manifest of the linked library (`ghostty_type_json`), or an empty string if the
/// library returns none.
pub(crate) fn manifest_json() -> String {
    // SAFETY: `ghostty_type_json` takes no arguments and returns a pointer to a NUL-terminated
    // string that is valid for the lifetime of the process (types.h), or null.
    let text = unsafe { ffi::ghostty_type_json() };
    if text.is_null() {
        return String::new();
    }
    // SAFETY: `text` is non-null, NUL-terminated, and never freed (see above).
    unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
}

/// State the library's callbacks write into. It lives on the heap behind a raw pointer
/// (`Box::into_raw`), so its address stays fixed while the screen moves; the terminal holds
/// that address as its userdata.
#[derive(Default)]
struct Sink {
    replies: Vec<u8>,
}

/// Write-PTY callback: collects the library's answers to queries.
///
/// # Safety
///
/// Called by the library during `ghostty_terminal_vt_write` or `ghostty_terminal_resize` with
/// the userdata this module set: a pointer to the [`Sink`] of the screen that owns the
/// terminal, which outlives the terminal and is not otherwise borrowed during those calls.
/// `data` points to `len` readable bytes for the duration of the call.
unsafe extern "C" fn on_write_pty(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || data.is_null() || len == 0 {
        return;
    }
    // SAFETY: by the function's contract `userdata` is the screen's boxed sink and nothing else
    // refers to it during this call.
    let sink = unsafe { &mut *userdata.cast::<Sink>() };
    // SAFETY: by the function's contract `data` points to `len` bytes valid during this call.
    let reply = unsafe { std::slice::from_raw_parts(data, len) };
    sink.replies.extend_from_slice(reply);
}

/// XTVERSION callback: Console's name and version. The string is static, so it outlives the
/// call as the header requires.
extern "C" fn on_xtversion(_terminal: ffi::Terminal, _userdata: *mut c_void) -> ffi::GString {
    ffi::GString { ptr: XTVERSION.as_ptr(), len: XTVERSION.len() }
}

/// The library's render state and the reusable iterators that read it.
struct Render {
    state: ffi::RenderState,
    rows: ffi::RowIterator,
    cells: ffi::RowCells,
    /// Converted visible rows; a row is current unless its `stale` flag is set.
    cache: Vec<Row>,
    /// The library marked the row changed in an update that did not convert it.
    stale: Vec<bool>,
    /// The terminal has not changed since `cache` was brought up to date.
    fresh: bool,
    /// Buffers reused for every row an update converts.
    scratch: Scratch,
    /// Tests: the row read (counted over updates from now) that fails as if the library had
    /// refused it, to exercise the fallback to per-cell reads.
    #[cfg(test)]
    fail_row: Option<usize>,
}

impl Render {
    /// Tests: whether the next row read fails (see `fail_row`).
    #[cfg(test)]
    fn fail_this_row(&mut self) -> bool {
        match self.fail_row {
            Some(0) => {
                self.fail_row = None;
                true
            }
            Some(rows) => {
                self.fail_row = Some(rows - 1);
                false
            }
            None => false,
        }
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        // SAFETY: each handle was created by the matching `_new` call (or is null, which every
        // free function accepts) and is freed exactly once, here.
        unsafe {
            ffi::ghostty_render_state_row_cells_free(self.cells);
            ffi::ghostty_render_state_row_iterator_free(self.rows);
            ffi::ghostty_render_state_free(self.state);
        }
    }
}

/// A [`VtScreen`] backed by libghostty-vt 1.0.1 (spec §5.7). Not `Send`.
pub struct GhosttyScreen {
    term: ffi::Terminal,
    /// The callbacks' state. It comes from `Box::into_raw` before its address is handed to the
    /// library and is freed after the terminal, so nothing moves or frees it while the library
    /// holds the address.
    sink: *mut Sink,
    render: RefCell<Render>,
    layout: &'static CellLayout,
    cols: u16,
    rows: u16,
    /// The library's parser state, followed to find sequences that change the scrollback.
    parse: Follower,
    scrolled: Vec<Row>,
    /// Bytes of `scrolled` ([`Row::output_bytes`]).
    scrolled_bytes: usize,
    /// Tests: read every scrolled row cell by cell as well and require the same result.
    #[cfg(test)]
    check_bulk: bool,
    /// The library erased the primary screen by itself (DECCOLM) since the last
    /// `take_display_erased`.
    display_erased: bool,
    /// Tests: start a new render state after the library is resized (always on outside tests).
    #[cfg(test)]
    fresh_render_on_resize: bool,
    /// Tests: write a piece whole, as round 4 did (`ROUND4_RESIZE`).
    #[cfg(test)]
    round4_resize: bool,
}

/// Tests: an environment variable that turns off what the Linux round changed around resizes
/// (the new render state after a resize, writing a sequence before its text), to replay the
/// round-4 behaviour under Valgrind (`cargo xtask vt --memcheck`).
#[cfg(test)]
pub(crate) const ROUND4_RESIZE: &str = "CONSOLE_VT_TEST_ROUND4_RESIZE";

impl fmt::Debug for GhosttyScreen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GhosttyScreen")
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

impl Drop for GhosttyScreen {
    fn drop(&mut self) {
        // SAFETY: `term` was created by `ghostty_terminal_new` and is freed exactly once. The
        // render state, freed afterwards with the fields, holds pins on pages of this terminal
        // but dereferences them only during an update, and none follows. The sink came from
        // `Box::into_raw` and is freed exactly once, after the terminal, the only other holder
        // of its address.
        unsafe {
            ffi::ghostty_terminal_free(self.term);
            drop(Box::from_raw(self.sink));
        }
    }
}

fn convert_color(color: ffi::StyleColor) -> Color {
    match color.tag {
        ffi::STYLE_COLOR_PALETTE => Color::Indexed(color.value[0]),
        ffi::STYLE_COLOR_RGB => Color::Rgb(color.value[0], color.value[1], color.value[2]),
        _ => Color::Default,
    }
}

fn convert_style(style: &ffi::Style) -> Style {
    use ffi::style_flag as flag;
    let mut attrs = Attrs::empty();
    for (bit, attr) in [
        (flag::BOLD, Attrs::BOLD),
        (flag::FAINT, Attrs::DIM),
        (flag::ITALIC, Attrs::ITALIC),
        (flag::INVERSE, Attrs::INVERSE),
        (flag::INVISIBLE, Attrs::HIDDEN),
        (flag::STRIKETHROUGH, Attrs::STRIKEOUT),
    ] {
        if style.flags & bit != 0 {
            attrs.insert(attr);
        }
    }
    match (style.flags & flag::UNDERLINE_MASK) >> flag::UNDERLINE_SHIFT {
        ffi::underline::SINGLE => attrs.insert(Attrs::UNDERLINE),
        ffi::underline::DOUBLE => attrs.insert(Attrs::DOUBLE_UNDERLINE),
        ffi::underline::CURLY => attrs.insert(Attrs::CURLY_UNDERLINE),
        ffi::underline::DOTTED => attrs.insert(Attrs::DOTTED_UNDERLINE),
        ffi::underline::DASHED => attrs.insert(Attrs::DASHED_UNDERLINE),
        _ => {}
    }
    Style { fg: convert_color(style.fg_color), bg: convert_color(style.bg_color), attrs }
}

/// Attributes that make a cell visible even when it holds a space.
const VISIBLE_ATTRS: Attrs = Attrs::INVERSE
    .union(Attrs::UNDERLINE)
    .union(Attrs::DOUBLE_UNDERLINE)
    .union(Attrs::CURLY_UNDERLINE)
    .union(Attrs::DOTTED_UNDERLINE)
    .union(Attrs::DASHED_UNDERLINE)
    .union(Attrs::STRIKEOUT);

/// What a packed cell does not hold, read with separate calls for the few cells that need it.
trait CellExtras {
    /// The style of the cell in column `x`.
    fn style(&mut self, x: u16) -> Option<ffi::Style>;
    /// Appends the grapheme cluster of the cell in column `x` (base codepoint first) to `out`.
    fn graphemes(&mut self, x: u16, out: &mut Vec<char>);
}

/// Styles of one row by id, each read from the library at most once. A style id names a style
/// within the page that holds the row, so the cache starts empty for every row.
#[derive(Default)]
struct StyleCache {
    row: Vec<(u16, Style)>,
}

impl StyleCache {
    fn start_row(&mut self) {
        self.row.clear();
    }

    fn get(&mut self, id: u16, x: u16, extras: &mut impl CellExtras) -> Style {
        if id == 0 {
            return Style::default();
        }
        if let Some(&(_, style)) = self.row.iter().find(|(known, _)| *known == id) {
            return style;
        }
        let style = extras.style(x).map(|style| convert_style(&style)).unwrap_or_default();
        self.row.push((id, style));
        style
    }
}

/// Buffers reused for every converted row: the style cache and the cluster buffer. A row's own
/// text and runs are allocated per row, because the rows are handed out.
#[derive(Default)]
struct Scratch {
    styles: StyleCache,
    marks: Vec<char>,
}

/// Converts one library row from its packed cells.
fn convert_row(
    layout: &CellLayout,
    raws: &[ffi::Cell],
    wrapped: bool,
    extras: &mut impl CellExtras,
    scratch: &mut Scratch,
) -> Row {
    let raws = &raws[..raws.len().min(usize::from(MAX_COLS))];
    let Scratch { styles, marks } = scratch;
    styles.start_row();
    // Trailing cells that show nothing are not part of the row, unless it is soft-wrapped.
    let end = if wrapped {
        raws.len()
    } else {
        let mut end = 0;
        for (x, &raw) in raws.iter().enumerate().rev() {
            let cell = layout.decode(raw);
            let shows = match (cell.width, cell.content) {
                (Width::SpacerHead, _) => false,
                (Width::SpacerTail | Width::Wide, _) => true,
                (_, Content::Codepoint(0 | 0x20)) => {
                    // `x` is below `MAX_COLS`.
                    let style = styles.get(cell.style_id, x as u16, extras);
                    style.bg != Color::Default || style.attrs.bits() & VISIBLE_ATTRS.bits() != 0
                }
                // Text, a cluster, or a background colour.
                _ => true,
            };
            if shows {
                end = x + 1;
                break;
            }
        }
        end
    };
    let mut out = RowBuilder::new(wrapped, end);
    let probe = layout.plain_probe();
    let codepoint = |value: u32| match value {
        0 => ' ',
        // ASCII needs no validation.
        1..0x80 => char::from(value as u8),
        value => char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER),
    };
    let mut next = 0;
    while next < end {
        // `next` is below `MAX_COLS`.
        let x = next as u16;
        let raw = raws[next];
        next += 1;
        // A run of narrow one-codepoint cells in one style is appended at once.
        if let Some((style_id, value)) = probe.check(raw) {
            let style = styles.get(style_id, x, extras);
            out.push_plain(style, |text| {
                text.push(codepoint(value));
                let mut cells: u16 = 1;
                while next < end {
                    match probe.check(raws[next]) {
                        Some((id, value)) if id == style_id => {
                            text.push(codepoint(value));
                            cells += 1;
                            next += 1;
                        }
                        _ => break,
                    }
                }
                cells
            });
            continue;
        }
        let cell = layout.decode(raw);
        let wide = match cell.width {
            // Spacers are the second half of a wide character or padding before one.
            Width::SpacerTail | Width::SpacerHead => continue,
            Width::Wide => true,
            Width::Narrow => false,
        };
        let mut style = styles.get(cell.style_id, x, extras);
        marks.clear();
        let base = match cell.content {
            Content::Codepoint(value) => codepoint(value),
            Content::Grapheme(first) => {
                extras.graphemes(x, marks);
                if marks.is_empty() { codepoint(first) } else { marks.remove(0) }
            }
            Content::BgPalette(index) => {
                style.bg = Color::Indexed(index);
                ' '
            }
            Content::BgRgb(r, g, b) => {
                style.bg = Color::Rgb(r, g, b);
                ' '
            }
        };
        out.push(base, marks, wide, style);
    }
    out.finish()
}

/// Styles and clusters of the row a render-state row iterator is on.
struct RenderExtras {
    iterator: ffi::RowIterator,
    cells: ffi::RowCells,
    /// `cells` has been populated for the current row.
    populated: bool,
}

impl RenderExtras {
    /// Positions the row cells on column `x`, populating them for the row first if needed.
    fn select(&mut self, x: u16) -> bool {
        if !self.populated {
            // SAFETY: `iterator` is on a row of a render state that has not been updated since,
            // and `cells` is a live row-cells handle, which the call populates for that row.
            let result = unsafe {
                ffi::ghostty_render_state_row_get(
                    self.iterator,
                    ffi::row_data::CELLS,
                    (&raw mut self.cells).cast(),
                )
            };
            self.populated = result == ffi::SUCCESS;
        }
        if !self.populated {
            return false;
        }
        // SAFETY: `cells` was populated for the current row; an out-of-range `x` is refused.
        let result = unsafe { ffi::ghostty_render_state_row_cells_select(self.cells, x) };
        result == ffi::SUCCESS
    }
}

impl CellExtras for RenderExtras {
    fn style(&mut self, x: u16) -> Option<ffi::Style> {
        if !self.select(x) {
            return None;
        }
        let mut style = ffi::Style::default();
        // SAFETY: `select` positioned the row cells on a cell; `style` is a `GhosttyStyle`.
        let result = unsafe {
            ffi::ghostty_render_state_row_cells_get(
                self.cells,
                ffi::cells_data::STYLE,
                (&raw mut style).cast(),
            )
        };
        (result == ffi::SUCCESS).then_some(style)
    }

    fn graphemes(&mut self, x: u16, out: &mut Vec<char>) {
        if !self.select(x) {
            return;
        }
        let mut bytes = [0u8; 64];
        let mut buffer = ffi::Buffer { ptr: bytes.as_mut_ptr(), cap: bytes.len(), len: 0 };
        // SAFETY: the row cells are on the cell; `buffer` describes the writable `bytes`.
        let mut result = unsafe {
            ffi::ghostty_render_state_row_cells_get(
                self.cells,
                ffi::cells_data::GRAPHEMES_UTF8,
                (&raw mut buffer).cast(),
            )
        };
        let mut large = Vec::new();
        if result == ffi::OUT_OF_SPACE {
            large.resize(buffer.len, 0u8);
            buffer = ffi::Buffer { ptr: large.as_mut_ptr(), cap: large.len(), len: 0 };
            // SAFETY: as above, with a writable buffer of the size the library asked for.
            result = unsafe {
                ffi::ghostty_render_state_row_cells_get(
                    self.cells,
                    ffi::cells_data::GRAPHEMES_UTF8,
                    (&raw mut buffer).cast(),
                )
            };
        }
        if result != ffi::SUCCESS {
            return;
        }
        let written = if large.is_empty() { &bytes[..] } else { &large[..] };
        out.extend(String::from_utf8_lossy(&written[..buffer.len.min(written.len())]).chars());
    }
}

/// Styles and clusters of one row read cell by cell through grid references: scrollback beyond
/// the overscan limit, and the reference the tests compare the bulk reads with. Styles are
/// cached within the row only.
struct GridExtras {
    term: ffi::Terminal,
    /// `GHOSTTY_POINT_TAG_HISTORY` or `GHOSTTY_POINT_TAG_ACTIVE`.
    tag: i32,
    y: u32,
}

impl GridExtras {
    fn grid_ref(&self, x: u16) -> Option<ffi::GridRef> {
        let mut grid = ffi::GridRef::default();
        let point = ffi::Point::new(self.tag, x, self.y);
        // SAFETY: `term` is live and `grid` is a valid output; the reference is used only
        // before the terminal changes again.
        let ok = unsafe { ffi::ghostty_terminal_grid_ref(self.term, point, &raw mut grid) };
        (ok == ffi::SUCCESS).then_some(grid)
    }

    /// The packed cells and the soft-wrap flag of the row.
    fn row(&self, cols: u16) -> (Vec<ffi::Cell>, bool) {
        let mut wrapped = false;
        if let Some(grid) = self.grid_ref(0) {
            let mut row: ffi::RowValue = 0;
            // SAFETY: `grid` is a fresh reference into the live terminal; outputs are valid.
            let ok = unsafe { ffi::ghostty_grid_ref_row(&raw const grid, &raw mut row) };
            if ok == ffi::SUCCESS {
                // SAFETY: `row` came from the library; `wrapped` is the `bool` WRAP writes.
                unsafe { ffi::ghostty_row_get(row, ffi::ROW_DATA_WRAP, (&raw mut wrapped).cast()) };
            }
        }
        let cells = (0..cols)
            .map(|x| {
                let mut cell: ffi::Cell = 0;
                if let Some(grid) = self.grid_ref(x) {
                    // SAFETY: `grid` is a fresh reference into the live terminal.
                    unsafe { ffi::ghostty_grid_ref_cell(&raw const grid, &raw mut cell) };
                }
                cell
            })
            .collect();
        (cells, wrapped)
    }
}

impl CellExtras for GridExtras {
    fn style(&mut self, x: u16) -> Option<ffi::Style> {
        let grid = self.grid_ref(x)?;
        let mut style = ffi::Style::default();
        // SAFETY: `grid` is a fresh reference into the live terminal; `style` is valid.
        let ok = unsafe { ffi::ghostty_grid_ref_style(&raw const grid, &raw mut style) };
        (ok == ffi::SUCCESS).then_some(style)
    }

    fn graphemes(&mut self, x: u16, out: &mut Vec<char>) {
        let Some(grid) = self.grid_ref(x) else { return };
        let mut written = 0usize;
        // SAFETY: a null buffer of length 0 asks for the number of codepoints only.
        unsafe {
            ffi::ghostty_grid_ref_graphemes(&raw const grid, ptr::null_mut(), 0, &raw mut written)
        };
        let mut codepoints = vec![0u32; written];
        // SAFETY: `codepoints` holds `written` writable `u32`s.
        let ok = unsafe {
            ffi::ghostty_grid_ref_graphemes(
                &raw const grid,
                codepoints.as_mut_ptr(),
                codepoints.len(),
                &raw mut written,
            )
        };
        if ok == ffi::SUCCESS {
            out.extend(
                codepoints[..written.min(codepoints.len())]
                    .iter()
                    .map(|&c| char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER)),
            );
        }
    }
}

/// What one call reads about the row a render-state row iterator is on.
struct RowFields {
    viewport_y: i32,
    dirty: bool,
    raw: ffi::RowValue,
    view: ffi::CellsView,
}

/// Reads the fields of the row a render-state row iterator is on with one call
/// (`ghostty_render_state_row_get_multi`), or `None` if the library refuses.
fn row_fields(iterator: ffi::RowIterator) -> Option<RowFields> {
    let mut fields =
        RowFields { viewport_y: 0, dirty: true, raw: 0, view: ffi::CellsView::default() };
    let keys = [
        ffi::row_data::VIEWPORT_Y,
        ffi::row_data::DIRTY,
        ffi::row_data::RAW,
        ffi::row_data::CELLS_RAW,
    ];
    let mut values: [*mut c_void; 4] = [
        (&raw mut fields.viewport_y).cast(),
        (&raw mut fields.dirty).cast(),
        (&raw mut fields.raw).cast(),
        (&raw mut fields.view).cast(),
    ];
    // SAFETY: `iterator` is on a row of an up-to-date render state. `keys` and `values` both
    // hold four entries, and each value points to the output type render.h documents for its
    // key (`int32_t`, `bool`, `GhosttyRow`, `GhosttyCellsView`); all outlive the call.
    let result = unsafe {
        ffi::ghostty_render_state_row_get_multi(
            iterator,
            keys.len(),
            keys.as_ptr(),
            values.as_mut_ptr(),
            ptr::null_mut(),
        )
    };
    (result == ffi::SUCCESS).then_some(fields)
}

/// Converts the row a render-state row iterator is on, from the fields [`row_fields`] read.
fn read_render_row(
    extras: &mut RenderExtras,
    fields: &RowFields,
    layout: &CellLayout,
    scratch: &mut Scratch,
) -> Row {
    let mut wrapped = false;
    // SAFETY: `fields.raw` came from the library for this row; `wrapped` is the `bool` WRAP
    // writes.
    unsafe { ffi::ghostty_row_get(fields.raw, ffi::ROW_DATA_WRAP, (&raw mut wrapped).cast()) };
    let view = fields.view;
    let raws: &[ffi::Cell] = if view.ptr.is_null() {
        &[]
    } else {
        // SAFETY: the view borrows `view.len` cells owned by the render state, which stay valid
        // until the render state is updated. The slice is used only inside this function, and
        // nothing here updates the render state (`RenderExtras` reads it).
        unsafe { std::slice::from_raw_parts(view.ptr, view.len) }
    };
    convert_row(layout, raws, wrapped, extras, scratch)
}

impl GhosttyScreen {
    fn get<T: Default>(&self, data: i32) -> Option<T> {
        let mut out = T::default();
        // SAFETY: `term` is live and `out` is the type the header documents for `data`
        // (callers follow `GhosttyTerminalData` in terminal.h).
        let result = unsafe { ffi::ghostty_terminal_get(self.term, data, (&raw mut out).cast()) };
        (result == ffi::SUCCESS).then_some(out)
    }

    fn set<T>(&mut self, option: i32, value: &T) -> bool {
        self.set_option(option, value) == ffi::SUCCESS
    }

    fn set_option<T>(&mut self, option: i32, value: &T) -> ffi::GResult {
        // SAFETY: `term` is live and `value` points to the input type the header documents
        // for `option` (callers follow `GhosttyTerminalOption` in terminal.h).
        unsafe {
            ffi::ghostty_terminal_set(self.term, option, ptr::from_ref(value).cast::<c_void>())
        }
    }

    fn mode(&self, value: u16) -> bool {
        let mut config = ffi::ModeConfig { mode: value, value: false };
        // SAFETY: `term` is live; `config` is the in/out `GhosttyTerminalModeConfig`.
        let result = unsafe {
            ffi::ghostty_terminal_get(self.term, ffi::data::MODE, (&raw mut config).cast())
        };
        result == ffi::SUCCESS && config.value
    }

    /// Moves the library's scrollback rows into `self.scrolled`, oldest first, and erases the
    /// library's scrollback.
    fn harvest(&mut self) {
        let count: usize = self.get(ffi::data::SCROLLBACK_ROWS).unwrap_or(0);
        if count == 0 {
            return;
        }
        // The newest rows come from one render-state update that captures them above the
        // screen, which also records which visible rows changed. Older ones, if any, are read
        // cell by cell.
        // The library's width, which differs from `self.cols` after a program changed it.
        let cols = self.get(ffi::data::COLS).unwrap_or(self.cols);
        let mut captured = Vec::new();
        // `count.min(OVERSCAN_ROWS)` fits a `u16`.
        self.set_overscan(count.min(usize::from(OVERSCAN_ROWS)) as u16);
        if !self.update_render(Some(&mut captured), false) {
            // A row could not be read in bulk: read the whole batch cell by cell, so that no
            // row is lost or repeated.
            captured.clear();
        }
        self.set_overscan(0);
        let older = count.saturating_sub(captured.len());
        self.scrolled.reserve(count);
        for y in 0..older {
            let row = self.history_row(y, cols);
            self.scrolled_bytes += row.output_bytes();
            self.scrolled.push(row);
        }
        #[cfg(test)]
        if self.check_bulk {
            let start = self.scrolled.len();
            let reference: Vec<Row> = (older..count).map(|y| self.history_row(y, cols)).collect();
            assert_eq!(captured, reference, "bulk and per-cell scrollback rows differ");
            assert_eq!(self.scrolled.len(), start);
        }
        self.scrolled_bytes += captured.iter().map(Row::output_bytes).sum::<usize>();
        self.scrolled.append(&mut captured);
        // A byte limit of zero erases the retained history; then scrollback is enabled again.
        self.set(ffi::opt::SCROLLBACK_MAX_BYTES, &0usize);
        self.set(ffi::opt::SCROLLBACK_MAX_BYTES, &SCROLLBACK_BYTES);
        self.changed();
    }

    /// Requests `above` scrollback rows in the next render-state update.
    fn set_overscan(&self, above: u16) {
        let overscan = ffi::Overscan { above, below: 0 };
        let state = self.render.borrow().state;
        // SAFETY: the state is live; the value is the `GhosttyRenderStateOverscan` the option
        // takes, read during the call.
        unsafe {
            ffi::ghostty_render_state_set(
                state,
                ffi::render_opt::OVERSCAN,
                (&raw const overscan).cast(),
            )
        };
    }

    /// Scrollback row `y` (0 is the oldest) of a library `cols` wide, read cell by cell.
    fn history_row(&self, y: usize, cols: u16) -> Row {
        // The scrollback budget keeps the row count far below `u32::MAX`.
        self.row_per_cell(ffi::POINT_TAG_HISTORY, y as u32, cols)
    }

    /// A row of a library `cols` wide read cell by cell through grid references.
    fn row_per_cell(&self, tag: i32, y: u32, cols: u16) -> Row {
        let mut extras = GridExtras { term: self.term, tag, y };
        let (cells, wrapped) = extras.row(cols);
        convert_row(self.layout, &cells, wrapped, &mut extras, &mut Scratch::default())
    }

    /// The visible rows read cell by cell (for tests that compare them with the bulk read).
    #[cfg(test)]
    fn visible_rows_per_cell(&self) -> Vec<Row> {
        (0..self.rows)
            .map(|y| self.row_per_cell(ffi::POINT_TAG_ACTIVE, u32::from(y), self.cols))
            .collect()
    }

    /// Hands `bytes` to the library's parser.
    fn write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // SAFETY: `term` is live and the slice is valid for its length. The callbacks that may
        // run during the call write only into the sink, to which no reference exists during the
        // call.
        unsafe { ffi::ghostty_terminal_vt_write(self.term, bytes.as_ptr(), bytes.len()) };
    }

    fn take_library_replies(&mut self) -> Vec<u8> {
        // SAFETY: the sink is live until `drop`. The library writes to it only during calls this
        // screen makes, and none runs while `&mut self` is held here.
        let sink = unsafe { &mut *self.sink };
        mem::take(&mut sink.replies)
    }

    /// Puts the library back to this screen's size if a program changed it (DECCOLM), after
    /// reading the rows the change moved into the scrollback (spec §7.6: the size belongs to
    /// the pane).
    fn keep_size(&mut self) {
        let cols = self.get(ffi::data::COLS).unwrap_or(self.cols);
        let rows = self.get(ffi::data::ROWS).unwrap_or(self.rows);
        if (cols, rows) != (self.cols, self.rows) {
            self.harvest();
            self.resize_library();
        }
    }

    /// Resizes the library to `self.cols` by `self.rows` and reads the rows that moved into the
    /// scrollback. Returns whether the library accepted the size.
    fn resize_library(&mut self) -> bool {
        // SAFETY: `term` is live; the sizes are within the library's limits (`clamp_size`).
        let result = unsafe {
            ffi::ghostty_terminal_resize(
                self.term,
                self.cols,
                self.rows,
                CELL_PIXELS.0,
                CELL_PIXELS.1,
            )
        };
        // The render state decides what to copy again by comparing the terminal with its last
        // update, so a round trip between two updates (DECCOLM to 132 columns and back, two
        // quick resizes) could leave it with rows it copied before. A property-test case on
        // Linux arm64 read one row differently in two terminals after DECCOLM; it did not
        // reproduce in isolation, so this is a precaution, not a proven fix. A new render state
        // copies everything at its first update, and resizes are rare.
        #[cfg(test)]
        let fresh = self.fresh_render_on_resize;
        #[cfg(not(test))]
        let fresh = true;
        if fresh {
            match create_render() {
                Some(render) => *self.render.get_mut() = render,
                None => self.render.get_mut().cache.clear(),
            }
        }
        self.harvest();
        self.changed();
        result == ffi::SUCCESS
    }

    fn changed(&mut self) {
        self.render.get_mut().fresh = false;
    }

    /// Updates the render state from the terminal. Scrollback rows it captured above the
    /// screen are appended to `history`; visible rows the library marks changed are converted
    /// when `convert` is set and otherwise remembered as stale. Returns whether every row could
    /// be read; if not, the visible rows are converted in full next time.
    fn update_render(&self, mut history: Option<&mut Vec<Row>>, convert: bool) -> bool {
        let mut guard = self.render.borrow_mut();
        let render = &mut *guard;
        let rows = usize::from(self.rows);
        let mut full = render.cache.len() != rows;
        render.cache.resize(rows, Row::default());
        render.stale.resize(rows, true);
        // SAFETY: the state and the terminal are live; `rows` is a live iterator handle that
        // the state populates.
        let ready = unsafe {
            ffi::ghostty_render_state_update(render.state, self.term) == ffi::SUCCESS
                && ffi::ghostty_render_state_get(
                    render.state,
                    ffi::render_data::ROW_ITERATOR,
                    (&raw mut render.rows).cast(),
                ) == ffi::SUCCESS
        };
        if !ready {
            return false;
        }
        let mut complete = true;
        let mut dirty = ffi::RENDER_STATE_DIRTY_FULL;
        // SAFETY: the state is live; `dirty` is a `GhosttyRenderStateDirty`.
        unsafe {
            ffi::ghostty_render_state_get(
                render.state,
                ffi::render_data::DIRTY,
                (&raw mut dirty).cast(),
            )
        };
        full |= dirty == ffi::RENDER_STATE_DIRTY_FULL;
        let (iterator, cells) = (render.rows, render.cells);
        let extras = move || RenderExtras { iterator, cells, populated: false };
        // SAFETY: the iterator was populated from the state's last update.
        while unsafe { ffi::ghostty_render_state_row_iterator_next(iterator) } {
            let fields = row_fields(iterator);
            #[cfg(test)]
            let fields = fields.filter(|_| !render.fail_this_row());
            let Some(fields) = fields else {
                complete = false;
                continue;
            };
            let Ok(y) = usize::try_from(fields.viewport_y) else {
                // Above the screen: a scrollback row captured by the overscan request, oldest
                // first.
                if let Some(history) = history.as_mut() {
                    let row =
                        read_render_row(&mut extras(), &fields, self.layout, &mut render.scratch);
                    history.push(row);
                }
                continue;
            };
            if y >= rows {
                continue;
            }
            let row_dirty = fields.dirty;
            if row_dirty || full {
                render.stale[y] = true;
                let clean = false;
                // SAFETY: the iterator is on a row; the value is the `bool` DIRTY takes.
                unsafe {
                    ffi::ghostty_render_state_row_set(
                        iterator,
                        ffi::ROW_OPT_DIRTY,
                        (&raw const clean).cast(),
                    )
                };
            }
            if convert && render.stale[y] {
                render.cache[y] =
                    read_render_row(&mut extras(), &fields, self.layout, &mut render.scratch);
                render.stale[y] = false;
            }
        }
        let clean = ffi::RENDER_STATE_DIRTY_FALSE;
        // SAFETY: the state is live; the value is a `GhosttyRenderStateDirty`.
        unsafe {
            ffi::ghostty_render_state_set(
                render.state,
                ffi::render_opt::DIRTY,
                (&raw const clean).cast(),
            )
        };
        if !complete {
            render.cache.clear();
        } else if convert {
            render.fresh = true;
        }
        complete
    }

    /// Brings the converted visible rows up to date.
    fn refresh(&self) {
        let fresh = {
            let render = self.render.borrow();
            render.fresh && render.cache.len() == usize::from(self.rows)
        };
        if !fresh {
            self.update_render(None, true);
        }
    }

    /// Converts every visible row again, ignoring the library's dirty flags (for tests that
    /// check the incremental conversion against a full one).
    #[cfg(test)]
    pub(crate) fn reread_rows(&self) -> Vec<Row> {
        self.render.borrow_mut().cache.clear();
        self.update_render(None, true);
        self.render.borrow().cache.clone()
    }

    /// Memory the library reports for this terminal (both screens).
    pub fn library_memory(&self) -> Option<LibraryMemory> {
        let mut usage =
            ffi::MemoryUsage { size: mem::size_of::<ffi::MemoryUsage>(), ..Default::default() };
        // SAFETY: `term` is live; `usage` is a sized `GhosttyTerminalMemoryUsage` whose `size`
        // field is set as the header requires.
        let result = unsafe {
            ffi::ghostty_terminal_get(self.term, ffi::data::MEMORY_USAGE, (&raw mut usage).cast())
        };
        (result == ffi::SUCCESS).then_some(LibraryMemory {
            virtual_bytes: usage.primary_virtual_bytes + usage.alternate_virtual_bytes,
            resident_bytes: usage.primary_resident_bytes + usage.alternate_resident_bytes,
            pages: usage.primary_pages + usage.alternate_pages,
        })
    }
}

fn create_render() -> Option<Render> {
    let mut render = Render {
        state: ptr::null_mut(),
        rows: ptr::null_mut(),
        cells: ptr::null_mut(),
        cache: Vec::new(),
        stale: Vec::new(),
        fresh: false,
        scratch: Scratch::default(),
        #[cfg(test)]
        fail_row: None,
    };
    // SAFETY: each `_new` call writes one handle into a valid field; a failed call leaves it
    // null, which `Render::drop` passes to the matching free function.
    let ok = unsafe {
        ffi::ghostty_render_state_new(ptr::null(), &raw mut render.state) == ffi::SUCCESS
            && ffi::ghostty_render_state_row_iterator_new(ptr::null(), &raw mut render.rows)
                == ffi::SUCCESS
            && ffi::ghostty_render_state_row_cells_new(ptr::null(), &raw mut render.cells)
                == ffi::SUCCESS
    };
    ok.then_some(render)
}

impl GhosttyScreen {
    /// A screen whose terminal allocates through `allocator` (null: the library's default),
    /// configured as the module documentation describes.
    fn create(cols: u16, rows: u16, allocator: *const c_void) -> Result<Self, ScreenError> {
        let (cols, rows) = clamp_size(cols, rows);
        let fail = |reason: &str| ScreenError::Backend { cols, rows, reason: reason.to_owned() };
        let layout = CellLayout::linked().map_err(|error| fail(&error))?;
        let render = create_render().ok_or_else(|| fail("render state allocation failed"))?;
        let mut term: ffi::Terminal = ptr::null_mut();
        // SAFETY: `term` is a valid output. `allocator` is null, which selects the library's
        // default, or (tests) a `GhosttyAllocator` that outlives the terminal.
        let result = unsafe { ffi::ghostty_terminal_new(allocator, &raw mut term, cols, rows) };
        if result != ffi::SUCCESS || term.is_null() {
            return Err(fail(&format!("ghostty_terminal_new returned {result}")));
        }
        let mut screen = Self {
            term,
            sink: Box::into_raw(Box::default()),
            render: RefCell::new(render),
            layout,
            cols,
            rows,
            parse: Follower::new(Self::PARSER),
            scrolled: Vec::new(),
            scrolled_bytes: 0,
            display_erased: false,
            #[cfg(test)]
            check_bulk: false,
            #[cfg(test)]
            fresh_render_on_resize: std::env::var_os(ROUND4_RESIZE).is_none(),
            #[cfg(test)]
            round4_resize: std::env::var_os(ROUND4_RESIZE).is_some(),
        };
        let userdata = screen.sink;
        let write_pty: ffi::WritePtyFn = on_write_pty;
        let xtversion: ffi::XtversionFn = on_xtversion;
        // SAFETY: the userdata is the sink, which stays at its address until it is freed after
        // the terminal (`Drop::drop`). The callbacks have the signatures of
        // `GhosttyTerminalWritePtyFn` and `GhosttyTerminalXtversionFn`; data and function
        // pointers are passed by value, as the option table in terminal.h says.
        let configured = unsafe {
            ffi::ghostty_terminal_set(term, ffi::opt::USERDATA, userdata.cast::<c_void>())
                == ffi::SUCCESS
                && ffi::ghostty_terminal_set(term, ffi::opt::WRITE_PTY, write_pty as *const c_void)
                    == ffi::SUCCESS
                && ffi::ghostty_terminal_set(term, ffi::opt::XTVERSION, xtversion as *const c_void)
                    == ffi::SUCCESS
        };
        // Spec §12.2: nothing the program can set is reported back. Title reports, clipboard
        // reads, ENQ answers, size reports, and checksum reports are off by default in the
        // library; the one with a switch is set explicitly.
        let configured = configured
            && screen.set(ffi::opt::TITLE_REPORT, &false)
            // Harvested rows are immutable output; a taller screen must not pull them back.
            && screen.set(ffi::opt::RESIZE_PULL_SCROLLBACK, &false)
            // Spec §5.7: grapheme clustering. The library starts with mode 2027 off (legacy
            // per-codepoint widths); Console makes it the default, which RIS restores.
            && screen.set(ffi::opt::MODE_DEFAULT, &ffi::ModeConfig { mode: 2027, value: true })
            && screen.set(ffi::opt::SCROLLBACK_MAX_BYTES, &SCROLLBACK_BYTES)
            // Spec §5.6: no kitty graphics in the library (a build without them has nothing to
            // turn off), and no APC payload buffered.
            && matches!(
                screen.set_option(ffi::opt::KITTY_IMAGE_STORAGE_LIMIT, &KITTY_IMAGE_STORAGE),
                ffi::SUCCESS | ffi::UNSUPPORTED
            )
            && screen.set(ffi::opt::APC_MAX_BYTES, &APC_MAX_BYTES);
        if !configured {
            return Err(fail("terminal configuration failed"));
        }
        Ok(screen)
    }
}

impl VtScreen for GhosttyScreen {
    const PARSER: ParserDialect = ParserDialect::Ghostty;

    fn new(cols: u16, rows: u16, _options: ScreenOptions) -> Result<Self, ScreenError> {
        Self::create(cols, rows, ptr::null())
    }

    fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut consumed = 0;
        // Scrollback rows written but not read yet.
        let mut waiting = 0;
        while consumed < bytes.len() {
            if consumed > 0
                && (self.scrolled.len() + waiting >= MAX_PENDING_ROWS
                    || self.scrolled_bytes >= MAX_PENDING_BYTES)
            {
                break;
            }
            // Every escape sequence starts a piece, so waiting rows are read before a sequence
            // that could clear the scrollback, switch screens, or change the size.
            let piece = &bytes[consumed..consumed + next_piece(&bytes[consumed..])];
            let hazard = may_change_scrollback(&mut self.parse, piece);
            if hazard.is_some() && waiting > 0 {
                self.harvest();
            }
            #[cfg(test)]
            let hazard = hazard.map(|hazard| Hazard {
                text_start: if self.round4_resize { piece.len() } else { hazard.text_start },
                ..hazard
            });
            let (sequence, text) = piece.split_at(hazard.map_or(0, |hazard| hazard.text_start));
            let modes = hazard.and_then(|hazard| hazard.modes);
            let allowed_before = modes.is_some() && self.mode(40);
            self.write(sequence);
            if hazard.is_some() {
                self.keep_size();
            }
            if modes.is_some_and(|csi| csi.deccolm_runs(allowed_before, self.mode(40))) {
                // The caller marks the erase before the text that follows it.
                self.display_erased = true;
                consumed += sequence.len();
                break;
            }
            self.write(text);
            consumed += piece.len();
            // Tests: the followed parser state is the library's. After an ASCII byte the
            // library is not inside a UTF-8 sequence, so its ground state is the parser's.
            #[cfg(test)]
            if piece.last().is_some_and(u8::is_ascii) {
                let ground = self.get(ffi::data::VT_GROUND).unwrap_or(false);
                assert_eq!(self.parse.at_ground(), ground, "parser state after {piece:?}");
            }
            waiting = self.get(ffi::data::SCROLLBACK_ROWS).unwrap_or(0);
            if waiting >= HARVEST_BATCH {
                self.harvest();
                waiting = 0;
            }
        }
        self.harvest();
        if consumed > 0 {
            self.changed();
        }
        consumed
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let previous = (self.cols, self.rows);
        (self.cols, self.rows) = clamp_size(cols, rows);
        if !self.resize_library() {
            (self.cols, self.rows) = previous;
        }
    }

    fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    fn cursor(&self) -> CursorState {
        self.refresh();
        let render = self.render.borrow();
        let (mut style, mut blinking) = (1i32, false);
        // SAFETY: the render state is live and was updated by `refresh`; the outputs have the
        // documented types (`GhosttyCursorStyle`, `bool`).
        unsafe {
            ffi::ghostty_render_state_get(
                render.state,
                ffi::render_data::CURSOR_VISUAL_STYLE,
                (&raw mut style).cast(),
            );
            ffi::ghostty_render_state_get(
                render.state,
                ffi::render_data::CURSOR_BLINKING,
                (&raw mut blinking).cast(),
            );
        }
        CursorState {
            row: self.get(ffi::data::CURSOR_Y).unwrap_or(0),
            col: self.get(ffi::data::CURSOR_X).unwrap_or(0),
            visible: self.get(ffi::data::CURSOR_VISIBLE).unwrap_or(true),
            shape: match style {
                ffi::cursor_style::BAR => CursorShape::Bar,
                ffi::cursor_style::UNDERLINE => CursorShape::Underline,
                _ => CursorShape::Block,
            },
            blinking,
            pending_wrap: self.get(ffi::data::CURSOR_PENDING_WRAP).unwrap_or(false),
        }
    }

    fn modes(&self) -> Modes {
        // The tracking mode bits stay set independently; whether tracking is on at all is
        // reported separately and follows xterm (resetting any of them turns it off).
        let tracking: bool = self.get(ffi::data::MOUSE_TRACKING).unwrap_or(false);
        let mouse_tracking = if !tracking {
            MouseTracking::Off
        } else if self.mode(1003) {
            MouseTracking::Motion
        } else if self.mode(1002) {
            MouseTracking::Drag
        } else if self.mode(1000) {
            MouseTracking::Click
        } else if self.mode(9) {
            MouseTracking::X10
        } else {
            MouseTracking::Off
        };
        let mouse_encoding = if self.mode(1006) {
            MouseEncoding::Sgr
        } else if self.mode(1005) {
            MouseEncoding::Utf8
        } else {
            MouseEncoding::Legacy
        };
        Modes {
            alt_screen: self.get::<i32>(ffi::data::ACTIVE_SCREEN) == Some(ffi::SCREEN_ALTERNATE),
            bracketed_paste: self.mode(2004),
            mouse_tracking,
            mouse_encoding,
            focus_events: self.mode(1004),
            alternate_scroll: self.mode(1007),
            app_cursor: self.mode(1),
            app_keypad: self.mode(66),
            backarrow_sends_bs: self.mode(67),
            kitty_keyboard: self.get(ffi::data::KITTY_KEYBOARD_FLAGS).unwrap_or(0),
            synchronized_update: self.mode(2026),
            // The library keeps neither; the emulator adapter follows them.
            modify_other_keys: 0,
            win32_input: false,
        }
    }

    fn row(&self, row: u16) -> Row {
        if row >= self.rows {
            return Row::default();
        }
        self.refresh();
        self.render.borrow().cache.get(usize::from(row)).cloned().unwrap_or_default()
    }

    fn take_scrolled_rows(&mut self) -> Scrolled {
        self.scrolled_bytes = 0;
        Scrolled { cleared: false, rows: mem::take(&mut self.scrolled) }
    }

    fn take_replies(&mut self) -> Vec<u8> {
        self.take_library_replies()
    }

    fn end_synchronized_update(&mut self) {
        let config = ffi::ModeConfig { mode: 2026, value: false };
        self.set(ffi::opt::MODE, &config);
        self.changed();
    }

    fn take_display_erased(&mut self) -> bool {
        mem::take(&mut self.display_erased)
    }
}

#[cfg(test)]
mod tests {
    use std::alloc::Layout;
    use std::cell::Cell;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn replies_arrive_through_the_callback() {
        let mut screen = GhosttyScreen::new(20, 4, ScreenOptions::default()).unwrap();
        screen.feed_all(b"\x1b[2;3H\x1b[6n");
        assert_eq!(screen.take_replies(), b"\x1b[2;3R");
        // The sink stays valid when the screen moves.
        let mut moved = Box::new(screen);
        moved.feed_all(b"\x1b[5n");
        assert_eq!(moved.take_replies(), b"\x1b[0n");
    }

    /// Whether each piece, fed in order, may change the scrollback.
    fn hazards(pieces: &[&[u8]]) -> Vec<bool> {
        let mut parse = Follower::new(ParserDialect::Ghostty);
        pieces.iter().map(|piece| may_change_scrollback(&mut parse, piece).is_some()).collect()
    }

    /// DECCOLM is recognized from the followed parameters, whichever write they came in.
    #[test]
    fn deccolm_runs_only_where_mode_40_allows_it() {
        let runs = |parts: &[&[u8]], before: bool, after: bool| {
            let mut parse = Follower::new(ParserDialect::Ghostty);
            let csi = parts
                .iter()
                .flat_map(|part| part.iter())
                .find_map(|&byte| match parse.step(byte) {
                    Step::Csi(csi) => Some(csi),
                    _ => None,
                })
                .unwrap();
            csi.deccolm_runs(before, after)
        };
        assert!(runs(&[b"\x1b[?3h"], true, true));
        assert!(runs(&[b"\x1b[?3l"], true, true));
        assert!(runs(&[b"\x1b[?", b"3h"], true, true), "split across writes");
        assert!(!runs(&[b"\x1b[?3h"], false, false));
        assert!(runs(&[b"\x1b[?40;3h"], false, true), "40 set before 3");
        assert!(!runs(&[b"\x1b[?3;40h"], false, true), "40 set after 3");
        assert!(!runs(&[b"\x1b[?40;3l"], true, false), "40 reset before 3");
        assert!(runs(&[b"\x1b[?40;3r"], false, true), "40 restored, then 3");
        assert!(runs(&[b"\x1b\x9b?6;3h"], true, true), "8-bit introducer");
        assert!(!runs(&[b"\x1b[?30h"], true, true));
        assert!(!runs(&[b"\x1b[?1049h"], true, true));
        assert!(!runs(&[b"\x1b[3h"], true, true), "not a private mode");
    }

    #[test]
    fn the_text_after_a_sequence_that_changes_the_size_is_written_after_it() {
        let end = |piece: &[u8]| {
            may_change_scrollback(&mut Follower::new(ParserDialect::Ghostty), piece)
                .map(|hazard| hazard.text_start)
        };
        assert_eq!(end(b"\x1b[?3htext"), Some(5));
        assert_eq!(end(b"\x1b[?3h"), Some(5));
        assert_eq!(end(b"\x1b[?3"), None, "no final byte yet: the next piece decides");
        assert_eq!(end(b"\x1b\x9b?3hx"), Some(5));
        assert_eq!(end(b"\x1b[31mtext"), None);
    }

    #[test]
    fn sequences_that_can_change_the_scrollback_are_recognized() {
        for piece in [
            &b"\x1bc"[..],
            b"\x1b[3J",
            b"\x1b[J text",
            b"\x1b[?1049h",
            b"\x1b[?47l",
            b"\x1b[4h",
            b"\x1b[?40h",
            b"\x1b[?1049;3r",
            // 8-bit controls inside a sequence or string.
            b"\x1b\x9b3J",
            b"\x1b[1\x9b2J",
            b"\x1b\x9b?1049h",
            b"\x1b_Gq\x9b3J",
            b"\x1b]0;\x9b\x07",
        ] {
            assert_eq!(hazards(&[piece]), [true], "{piece:?}");
        }
        for piece in [
            &b"text"[..],
            b"\x1b[31mred",
            b"\x1b[2;3H",
            b"\x1b]0;t\x07",
            b"\x1b7",
            b"",
            b"\x1b[2;5r",
            b"\x1b[?1049s",
            // At ground, bytes 0x80-0x9F are UTF-8 data.
            b"\x9b3J",
            b"\x1b[m caf\xc3\xa9 \xe2\x80\x94 \xe2\x9b\x84",
        ] {
            assert_eq!(hazards(&[piece]), [false], "{piece:?}");
        }
        // The final byte decides, whichever piece or call it comes in.
        assert_eq!(hazards(&[b"\x1b[", b"3J"]), [false, true]);
        assert_eq!(hazards(&[b"\x1b[?1049", b"h text"]), [false, true]);
        assert_eq!(hazards(&[b"\x1b", b"\x9b2J"]), [false, true]);
        assert_eq!(hazards(&[b"\x1b]0;", b"x\x07 text \x9b"]), [false, false]);
    }

    /// Rows waiting in the library's scrollback within one feed call are read before a
    /// sequence that could change the scrollback, also one introduced by an 8-bit control or a
    /// restore of saved modes; no row is lost or stranded on the inactive screen.
    #[test]
    fn waiting_rows_survive_scrollback_changes() {
        let lines: Vec<u8> = (0..10).flat_map(|line| format!("l{line}\r\n").into_bytes()).collect();
        let expected: Vec<String> = (0..8).map(|line| format!("l{line}")).collect();
        // Saves mode 1049 as set, so that restoring it switches to the alternate screen.
        let saved: &[u8] = b"\x1b[?1049h\x1b[?1049s\x1b[?1049l";
        for (before, change) in [
            (&b""[..], &b"\x1b[3J"[..]),
            (b"", b"\x1bc"),
            (b"", b"\x1b[2J"),
            (b"", b"\x1b[?1049h"),
            (b"", b"\x1b[?1049h\x1b[?1049l"),
            (b"", b"\x1b\x9b3J"),
            (b"", b"\x1b\x9b?1049h"),
            (b"", b"\x1b[1\x9b?1049h"),
            (saved, b"\x1b[?1049r"),
        ] {
            let mut screen = GhosttyScreen::new(10, 3, ScreenOptions::default()).unwrap();
            screen.check_bulk = true;
            screen.feed_all(&[before, &lines, change].concat());
            let texts: Vec<String> =
                screen.take_scrolled_rows().rows.into_iter().map(|row| row.text).collect();
            assert_eq!(texts, expected, "{:?}", String::from_utf8_lossy(change));
        }
    }

    /// A row the render state does not hand out makes the backend read that batch cell by cell
    /// and convert the visible rows in full next time: no row is lost or repeated.
    #[test]
    fn a_failed_bulk_read_falls_back_to_per_cell_reads() {
        let text: String =
            (0..40).map(|line| format!("\x1b[3{}mline {line}\x1b[m\r\n", line % 8)).collect();
        let mut reference = GhosttyScreen::new(20, 5, ScreenOptions::default()).unwrap();
        reference.feed_all(text.as_bytes());
        let rows = reference.take_scrolled_rows().rows;
        let visible: Vec<Row> = (0..5).map(|row| reference.row(row)).collect();
        assert_eq!(rows.len(), 36);
        // One update reads the 36 scrollback rows, then the 5 visible ones.
        for fail in [0, 1, 20, 35, 36, 40] {
            let mut screen = GhosttyScreen::new(20, 5, ScreenOptions::default()).unwrap();
            screen.render.get_mut().fail_row = Some(fail);
            screen.feed_all(text.as_bytes());
            assert_eq!(screen.render.get_mut().fail_row, None, "row {fail} failed");
            assert_eq!(screen.take_scrolled_rows().rows, rows, "row {fail} failed");
            assert_eq!((0..5).map(|row| screen.row(row)).collect::<Vec<_>>(), visible);
        }
    }

    /// Live and peak bytes the library allocated through [`counting_allocator`].
    #[derive(Default)]
    struct Counter {
        live: Cell<usize>,
        peak: Cell<usize>,
    }

    unsafe extern "C" fn counting_alloc(
        ctx: *mut c_void,
        len: usize,
        alignment: u8,
        _ret: usize,
    ) -> *mut c_void {
        // SAFETY: `ctx` is the test's `Counter`, which outlives the terminal.
        let counter = unsafe { &*ctx.cast::<Counter>() };
        let Ok(layout) = Layout::from_size_align(len.max(1), 1 << alignment) else {
            return ptr::null_mut();
        };
        // SAFETY: the layout has a non-zero size.
        let memory = unsafe { std::alloc::alloc(layout) };
        if !memory.is_null() {
            counter.live.set(counter.live.get() + len);
            counter.peak.set(counter.peak.get().max(counter.live.get()));
        }
        memory.cast()
    }

    unsafe extern "C" fn counting_free(
        ctx: *mut c_void,
        memory: *mut c_void,
        len: usize,
        alignment: u8,
        _ret: usize,
    ) {
        // SAFETY: as in `counting_alloc`.
        let counter = unsafe { &*ctx.cast::<Counter>() };
        counter.live.set(counter.live.get() - len);
        // SAFETY: allocator.h: `memory` came from `counting_alloc`, and the library passes the
        // length and alignment it allocated with, so this is the layout used there.
        unsafe {
            std::alloc::dealloc(
                memory.cast(),
                Layout::from_size_align_unchecked(len.max(1), 1 << alignment),
            );
        };
    }

    /// Spec §5.6, §10.3: the library buffers no APC payload and stores no image, so a large
    /// kitty graphics command does not grow its memory. A terminal with the library's defaults,
    /// measured the same way, shows that the measurement sees such a buffer.
    #[test]
    fn a_large_apc_payload_does_not_grow_the_library() {
        let payload = [&b"\x1b_Ga=T,f=100;"[..], &vec![b'A'; 4 << 20], b"\x1b\\after"].concat();
        let counter = Counter::default();
        let vtable = ffi::AllocatorVtable {
            alloc: counting_alloc,
            resize: None,
            remap: None,
            free: counting_free,
            reserved: [ptr::null_mut(); 4],
        };
        let allocator = ffi::Allocator {
            ctx: ptr::from_ref(&counter).cast_mut().cast(),
            vtable: &raw const vtable,
        };
        let allocator: *const c_void = ptr::from_ref(&allocator).cast();
        let grown = |feed: &mut dyn FnMut()| {
            counter.peak.set(counter.live.get());
            let before = counter.live.get();
            feed();
            counter.peak.get() - before
        };

        let mut screen = GhosttyScreen::create(80, 24, allocator).unwrap();
        screen.feed_all(b"warm up\r\n");
        let console = grown(&mut || screen.feed_all(&payload));
        assert_eq!(screen.row(1).text, "after");
        drop(screen);
        assert!(console < 64 << 10, "the library allocated {console} bytes for the payload");

        let mut term: ffi::Terminal = ptr::null_mut();
        // SAFETY: `term` is a valid output; the allocator, its vtable, and its counter outlive
        // the terminal, which is freed below.
        let created = unsafe { ffi::ghostty_terminal_new(allocator, &raw mut term, 80, 24) };
        assert_eq!(created, ffi::SUCCESS);
        let defaults = grown(&mut || {
            // SAFETY: `term` is live; the payload is valid for its length. No callback is set.
            unsafe { ffi::ghostty_terminal_vt_write(term, payload.as_ptr(), payload.len()) };
        });
        // SAFETY: `term` was created above and is freed once.
        unsafe { ffi::ghostty_terminal_free(term) };
        assert!(defaults >= 4 << 20, "with the library's defaults it allocated {defaults} bytes");
        assert_eq!(counter.live.get(), 0, "everything the library allocated was freed");
    }

    /// Spec §12.2, §10.3: an OSC string the library would keep up to 8 MiB of (OSC 5522, and
    /// OSC 52 brought past the marker scanner by an 8-bit introducer) grows the library through
    /// the emulator adapter by little more than [`crate::MAX_OSC_BYTES`]. The library alone,
    /// measured the same way, keeps megabytes of it. A 0x9D in the ground state is text to the
    /// library, not an OSC, and costs it no more either.
    #[test]
    fn an_osc_longer_than_the_limit_does_not_grow_the_library_beyond_it() {
        let data = vec![b'A'; 8 << 20];
        let streams = [
            ([&b"\x1b]5522;"[..], &data, b"\x07\r\nafter"].concat(), true),
            ([&b"\x1b\x9d52;c;"[..], &data, b"\x07\r\nafter"].concat(), true),
            ([&b"\x9d52;c;"[..], &data, b"\x07\r\nafter"].concat(), false),
        ];
        let counter = Counter::default();
        let vtable = ffi::AllocatorVtable {
            alloc: counting_alloc,
            resize: None,
            remap: None,
            free: counting_free,
            reserved: [ptr::null_mut(); 4],
        };
        let allocator = ffi::Allocator {
            ctx: ptr::from_ref(&counter).cast_mut().cast(),
            vtable: &raw const vtable,
        };
        let allocator: *const c_void = ptr::from_ref(&allocator).cast();
        let grown = |feed: &mut dyn FnMut()| {
            counter.peak.set(counter.live.get());
            let before = counter.live.get();
            feed();
            counter.peak.get() - before
        };
        for (stream, osc) in &streams {
            let what = stream[..8].escape_ascii().to_string();
            let screen = GhosttyScreen::create(80, 24, allocator).unwrap();
            let mut emulator = crate::emulator::Emulator::with_screen(screen);
            emulator.feed_all(b"warm up\r\n");
            let console = grown(&mut || {
                let mut rest = &stream[..];
                while !rest.is_empty() {
                    let used = emulator.feed(rest);
                    rest = &rest[used..];
                    drop(emulator.take_output());
                }
            });
            let (_, rows) = emulator.size();
            let last = (0..rows).rev().map(|row| emulator.row(row).text).find(|t| !t.is_empty());
            assert_eq!(last.as_deref(), Some("after"), "{what}");
            drop(emulator);
            assert!(console < 3 << 20, "{what}: the library allocated {console} bytes");
            if *osc {
                let mut alone = GhosttyScreen::create(80, 24, allocator).unwrap();
                alone.feed_all(b"warm up\r\n");
                let library = grown(&mut || alone.feed_all(stream));
                drop(alone);
                assert!(library > 6 << 20, "{what}: the library alone allocated {library} bytes");
            }
        }
        assert_eq!(counter.live.get(), 0, "everything the library allocated was freed");
    }

    /// The input of a property-test case that gave two results on Linux arm64: after DECCOLM on
    /// a tiny screen (the library goes to 132 columns and back between two render-state
    /// updates), every terminal shows the same rows, and they equal a cell-by-cell read. Without
    /// a new render state after the resize the test only reports how many terminals read a stale
    /// row (none, on Windows and on Linux arm64, when this test runs alone).
    #[test]
    fn rows_after_a_size_round_trip_are_read_fresh() {
        let data: &[u8] = b"\n\x1b7\n\x1b]0;title\x07 a0a\r\n\x1b]2;t\x1b\\\x1b[? A\n\x1b[?25l\n\
            \x1b[?10 Aa0 A0 AA0 A00 A\n\n0 aaAa  0  aA   aaa Ae\xcc\x810aaAA0 00A0 0 a0aAA\
            \x1b[?40h\x1b[?3h  aA aA  0\x1b[? A";
        let mut library = None;
        for fresh in [false, true] {
            let mut stale = 0;
            for terminal in 0..12 {
                let mut screen = GhosttyScreen::new(2, 1, ScreenOptions::default()).unwrap();
                screen.fresh_render_on_resize = fresh;
                screen.feed_all(data);
                drop(screen.take_scrolled_rows());
                let rows = vec![screen.row(0)];
                let direct = screen.visible_rows_per_cell();
                let first = library.get_or_insert_with(|| direct.clone());
                assert_eq!(&direct, first, "the library's own rows, terminal {terminal}");
                if rows != direct {
                    stale += 1;
                    assert!(
                        !fresh,
                        "terminal {terminal} read {rows:?}, the library has {direct:?}"
                    );
                }
            }
            println!("new render state after a resize: {fresh}; stale reads: {stale} of 12");
        }
    }

    #[test]
    fn xtversion_names_console() {
        let mut screen = GhosttyScreen::new(20, 4, ScreenOptions::default()).unwrap();
        screen.feed_all(b"\x1b[>q\x1b[>0q");
        let expected = format!("\x1bP>|Console {}\x1b\\", env!("CARGO_PKG_VERSION"));
        assert_eq!(String::from_utf8(screen.take_replies()).unwrap(), expected.repeat(2));
    }

    #[test]
    fn the_library_reports_its_memory() {
        let screen = GhosttyScreen::new(80, 24, ScreenOptions::default()).unwrap();
        let memory = screen.library_memory().unwrap();
        assert!(memory.pages >= 1 && memory.resident_bytes > 0, "{memory:?}");
    }

    /// Spec §10.3: the library's scrollback is drained after every piece, so its pages do not
    /// grow with sustained output (they live outside the Rust heap, which the counting
    /// allocator tests in `tests/bounded.rs` measure).
    #[test]
    fn library_memory_stays_flat_under_sustained_output() {
        let mut screen = GhosttyScreen::new(80, 24, ScreenOptions::default()).unwrap();
        let line = b"\x1b[31ma line of sustained output\x1b[0m that scrolls off the top\r\n";
        let mut feed = |count: usize| {
            for _ in 0..count {
                screen.feed_all(line);
                drop(screen.take_scrolled_rows());
            }
            screen.library_memory().unwrap()
        };
        let warm = feed(1_000);
        let after = feed(50_000);
        assert!(
            after.resident_bytes <= warm.resident_bytes && after.pages <= warm.pages,
            "before {warm:?}, after {after:?}"
        );
    }

    /// A reflow that pushes more rows into the scrollback than one render-state update
    /// captures reads the older rows cell by cell, in order.
    #[test]
    fn scrollback_beyond_the_overscan_is_read_in_order() {
        let mut screen = GhosttyScreen::new(1000, 20, ScreenOptions::default()).unwrap();
        screen.check_bulk = true;
        for row in 0..20u8 {
            screen.feed_all(format!("\x1b[{};1H", row + 1).as_bytes());
            screen.feed_all(char::from(b'a' + row).to_string().repeat(1000).as_bytes());
        }
        drop(screen.take_scrolled_rows());
        // 2 columns: every 1000-cell row becomes 500 rows, 10,000 in all.
        screen.resize(2, 20);
        let mut text = String::new();
        let rows = screen.take_scrolled_rows().rows;
        assert!(rows.len() > usize::from(OVERSCAN_ROWS), "{} rows", rows.len());
        for row in rows.iter().chain((0..20).map(|y| screen.row(y)).collect::<Vec<_>>().iter()) {
            text.push_str(&row.text);
        }
        let expected: String =
            (0..20u8).map(|row| char::from(b'a' + row).to_string().repeat(1000)).collect();
        assert_eq!(text.trim_end(), expected);
    }

    /// The bulk decoding of every visible cell equals what `ghostty_cell_get` reports for it.
    fn check_cells_against_the_library(screen: &GhosttyScreen) -> Result<(), TestCaseError> {
        let mut guard = screen.render.borrow_mut();
        let render = &mut *guard;
        let layout = screen.layout;
        // SAFETY: the state and terminal are live; the iterator is populated from the update.
        let ready = unsafe {
            ffi::ghostty_render_state_update(render.state, screen.term) == ffi::SUCCESS
                && ffi::ghostty_render_state_get(
                    render.state,
                    ffi::render_data::ROW_ITERATOR,
                    (&raw mut render.rows).cast(),
                ) == ffi::SUCCESS
        };
        prop_assert!(ready);
        // SAFETY: the iterator was populated from the update above.
        while unsafe { ffi::ghostty_render_state_row_iterator_next(render.rows) } {
            let mut view = ffi::CellsView::default();
            // SAFETY: the iterator is on a row; `view` is a `GhosttyCellsView`.
            let ok = unsafe {
                ffi::ghostty_render_state_row_get(
                    render.rows,
                    ffi::row_data::CELLS_RAW,
                    (&raw mut view).cast(),
                )
            };
            prop_assert_eq!(ok, ffi::SUCCESS);
            // SAFETY: the view is valid until the next update, which happens after this loop.
            let raws = unsafe { std::slice::from_raw_parts(view.ptr, view.len) };
            for &raw in raws {
                let get = |data: i32| -> u32 {
                    let mut out = 0u32;
                    // SAFETY: every queried field fits in a `u32` (enums are `int`, the
                    // codepoint is `uint32_t`, `bool` and the palette index are one byte and
                    // the rest of `out` stays zero on a little-endian target).
                    unsafe { ffi::ghostty_cell_get(raw, data, (&raw mut out).cast()) };
                    out
                };
                let cell = layout.decode(raw);
                let (tag, codepoint) = match cell.content {
                    layout::Content::Codepoint(c) => (0, c),
                    layout::Content::Grapheme(c) => (1, c),
                    layout::Content::BgPalette(index) => {
                        prop_assert_eq!(get(ffi::cell_data::COLOR_PALETTE), u32::from(index));
                        (2, 0)
                    }
                    layout::Content::BgRgb(r, g, b) => {
                        let mut rgb = ffi::ColorRgb::default();
                        // SAFETY: COLOR_RGB writes a `GhosttyColorRgb`.
                        unsafe {
                            ffi::ghostty_cell_get(
                                raw,
                                ffi::cell_data::COLOR_RGB,
                                (&raw mut rgb).cast(),
                            )
                        };
                        prop_assert_eq!(rgb, ffi::ColorRgb { r, g, b });
                        (3, 0)
                    }
                };
                prop_assert_eq!(get(ffi::cell_data::CONTENT_TAG), tag);
                prop_assert_eq!(get(ffi::cell_data::CODEPOINT), codepoint);
                let width = match cell.width {
                    layout::Width::Narrow => 0,
                    layout::Width::Wide => 1,
                    layout::Width::SpacerTail => 2,
                    layout::Width::SpacerHead => 3,
                };
                prop_assert_eq!(get(ffi::cell_data::WIDE), width);
                prop_assert_eq!(get(ffi::cell_data::HAS_STYLING) != 0, cell.style_id != 0);
            }
        }
        // This update consumed the library's dirty flags: convert everything next time.
        render.cache.clear();
        Ok(())
    }

    #[test]
    fn bulk_decoding_matches_the_library_on_a_sample() {
        let mut screen = GhosttyScreen::new(20, 6, ScreenOptions::default()).unwrap();
        screen.feed_all(
            "a中b\x1b[41m\x1b[K\r\n\x1b[48;2;1;2;3m\x1b[K\x1b[0m👨\u{200d}👩e\u{301}\r\n\x1b[1;4:3mx\x1b[0m"
                .as_bytes(),
        );
        check_cells_against_the_library(&screen).unwrap();
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 300, ..ProptestConfig::default() })]

        /// The packed-cell decoding agrees with the library field by field, and rows read in
        /// bulk (row fields read with one call, buffers reused) equal the same rows read cell by
        /// cell, both the scrolled rows and the visible ones, for any stream.
        #[test]
        fn bulk_reads_equal_per_cell_reads(
            data in crate::conformance::vt_stream(),
            cols in 2u16..40,
            rows in 1u16..12,
        ) {
            let mut screen = GhosttyScreen::new(cols, rows, ScreenOptions::default()).unwrap();
            screen.check_bulk = true;
            screen.feed_all(&data);
            let visible: Vec<Row> = (0..rows).map(|row| screen.row(row)).collect();
            prop_assert_eq!(visible, screen.visible_rows_per_cell());
            check_cells_against_the_library(&screen)?;
        }
    }

    /// Styled output whose scrollback spans several pages in one update: rows read in bulk
    /// equal rows read cell by cell, for the scrolled rows and the screen.
    #[test]
    fn styled_rows_across_pages_match_per_cell_reads() {
        let mut text = String::new();
        for line in 0..6000usize {
            for word in 0..8usize {
                let color = (line * 7 + word * 13) % 256;
                text.push_str(&match word % 4 {
                    0 => format!("\x1b[38;5;{color}mword{word}\x1b[0m "),
                    1 => format!("\x1b[1;3{}mbold{word}\x1b[22;39m ", color % 8),
                    2 => format!("\x1b[38;2;{color};{};90mrgb{word}\x1b[m ", 255 - color),
                    _ => format!("\x1b[4;48;5;{color}mline{word}\x1b[0m "),
                });
            }
            text.push_str("\r\n");
        }
        let mut screen = GhosttyScreen::new(80, 24, ScreenOptions::default()).unwrap();
        screen.check_bulk = true;
        screen.feed_all(text.as_bytes());
        assert_eq!(screen.take_scrolled_rows().rows.len(), 6000 - 23);
        let visible: Vec<Row> = (0..24).map(|row| screen.row(row)).collect();
        assert_eq!(visible, screen.visible_rows_per_cell());
    }
}
