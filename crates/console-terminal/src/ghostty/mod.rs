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
//!   packed cells (`GHOSTTY_RENDER_STATE_ROW_DATA_CELLS_RAW`) and decoded in Rust; only cells
//!   with a style or a multi-codepoint cluster need another call (styles are cached per id
//!   within a row).
//! * **Scrolled rows.** The library has no call that hands out rows as they scroll off. Within
//!   one `feed` call the backend reads the scrollback rows in batches through the render state,
//!   always before a sequence that could change the scrollback and before the call returns,
//!   then erases the library's scrollback by setting its byte limit to zero and back.
//!   Scrollback beyond the overscan limit (only a very large reflow or repeat produces that much
//!   at once) is read cell by cell through grid references, oldest first.
//! * **Visible rows** are converted only when the render state marks them changed.
//! * **ED 3** is not reported by the library, so [`Scrolled::cleared`] is never set; the
//!   emulator adapter recognizes erases itself.
//! * A terminal handle is a raw pointer, so the screen is neither `Send` nor `Sync`.
//! * [`ScreenOptions::kitty_keyboard`] is ignored; the protocol is always on.

mod ffi;
mod layout;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::fmt;
use std::mem;
use std::ptr;

use self::layout::{CellLayout, Content, Width};
use crate::screen::{
    Attrs, Color, CursorShape, CursorState, MAX_COLS, MAX_PENDING_ROWS, Modes, MouseEncoding,
    MouseTracking, Row, RowBuilder, ScreenError, ScreenOptions, Scrolled, Style, VtScreen,
    clamp_size, next_piece,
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

/// Whether a piece of input starts with a sequence that can change the library's scrollback,
/// so that waiting scrollback rows must be read before it: RIS, any erase (`CSI … J`), and any
/// mode change (`CSI … h`/`l`, which includes the screen switches). A sequence that does not
/// end inside the piece counts as one.
fn may_change_scrollback(piece: &[u8]) -> bool {
    match piece {
        [0x1b, b'c', ..] => true,
        [0x1b, b'[', rest @ ..] => {
            match rest.iter().position(|byte| (0x40..=0x7e).contains(byte)) {
                Some(end) => matches!(rest[end], b'J' | b'h' | b'l'),
                None => true,
            }
        }
        _ => false,
    }
}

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

/// State the library's callbacks write into. Boxed so that its address stays fixed while the
/// screen moves; the terminal holds that address as its userdata.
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
    /// Tests: the most pages one update's style cache has seen.
    #[cfg(test)]
    max_pages: usize,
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
    sink: Box<Sink>,
    render: RefCell<Render>,
    layout: &'static CellLayout,
    cols: u16,
    rows: u16,
    scrolled: Vec<Row>,
    /// Tests: read every scrolled row cell by cell as well and require the same result.
    #[cfg(test)]
    check_bulk: bool,
}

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
        // render state only copies from the terminal during updates and holds no reference
        // into it, so the order of the two frees does not matter.
        unsafe { ffi::ghostty_terminal_free(self.term) };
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
    /// An identity of the page that holds the row, for caching styles across rows, or `None`
    /// when styles may only be cached within the row.
    fn page(&mut self) -> Option<usize>;
}

/// Styles by id, each read from the library at most once per render-state update.
///
/// A style id names a style within the page that holds the row. Within one row the id alone is
/// the key; across rows the key is the page and the id. A row's page is the `node` of a grid
/// reference to it, which grid_ref.h documents as "the internal storage page that holds the
/// cell"; it is only compared for equality, and only while the terminal does not change: the
/// cache is cleared at every update.
#[derive(Default)]
struct StyleCache {
    row: Vec<(u16, Style)>,
    pages: HashMap<(usize, u16), Style>,
}

impl StyleCache {
    fn start_row(&mut self) {
        self.row.clear();
    }

    fn clear(&mut self) {
        self.row.clear();
        self.pages.clear();
    }

    fn get(&mut self, id: u16, x: u16, extras: &mut impl CellExtras) -> Style {
        if id == 0 {
            return Style::default();
        }
        if let Some(&(_, style)) = self.row.iter().find(|(known, _)| *known == id) {
            return style;
        }
        let page = extras.page();
        let style = match page.and_then(|page| self.pages.get(&(page, id))) {
            Some(style) => *style,
            None => {
                let style = extras.style(x).map(|style| convert_style(&style)).unwrap_or_default();
                if let Some(page) = page {
                    self.pages.insert((page, id), style);
                }
                style
            }
        };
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

/// Styles, clusters, and the page of the row a render-state row iterator is on.
struct RenderExtras {
    iterator: ffi::RowIterator,
    cells: ffi::RowCells,
    /// `cells` has been populated for the current row.
    populated: bool,
    term: ffi::Terminal,
    /// The row as a grid point: tag and row (`GHOSTTY_POINT_TAG_*`).
    point: (i32, u32),
    /// The page, once looked up.
    page: Option<Option<usize>>,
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

    fn page(&mut self) -> Option<usize> {
        *self.page.get_or_insert_with(|| {
            let mut grid = ffi::GridRef::default();
            let point = ffi::Point::new(self.point.0, 0, self.point.1);
            // SAFETY: `term` is live and has not changed since the render-state update this
            // row comes from; `grid` is a valid output.
            let ok = unsafe { ffi::ghostty_terminal_grid_ref(self.term, point, &raw mut grid) };
            // The page pointer is only compared, never dereferenced.
            (ok == ffi::SUCCESS && !grid.node.is_null()).then_some(grid.node as usize)
        })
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

    fn page(&mut self) -> Option<usize> {
        None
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
        // SAFETY: `term` is live and `value` points to the input type the header documents
        // for `option` (callers follow `GhosttyTerminalOption` in terminal.h).
        let result = unsafe {
            ffi::ghostty_terminal_set(self.term, option, ptr::from_ref(value).cast::<c_void>())
        };
        result == ffi::SUCCESS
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
        let mut captured = Vec::new();
        // `count.min(OVERSCAN_ROWS)` fits a `u16`.
        self.set_overscan(count.min(usize::from(OVERSCAN_ROWS)) as u16);
        if !self.update_render(Some((&mut captured, count)), false) {
            // A row could not be read in bulk: read the whole batch cell by cell, so that no
            // row is lost or repeated.
            captured.clear();
        }
        self.set_overscan(0);
        let older = count.saturating_sub(captured.len());
        self.scrolled.reserve(count);
        for y in 0..older {
            let row = self.history_row(y);
            self.scrolled.push(row);
        }
        #[cfg(test)]
        if self.check_bulk {
            let start = self.scrolled.len();
            let reference: Vec<Row> = (older..count).map(|y| self.history_row(y)).collect();
            assert_eq!(captured, reference, "bulk and per-cell scrollback rows differ");
            assert_eq!(self.scrolled.len(), start);
        }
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

    /// Scrollback row `y` (0 is the oldest), read cell by cell.
    fn history_row(&self, y: usize) -> Row {
        // The scrollback budget keeps the row count far below `u32::MAX`.
        self.row_per_cell(ffi::POINT_TAG_HISTORY, y as u32)
    }

    /// A row read cell by cell through grid references, with styles cached within the row
    /// only.
    fn row_per_cell(&self, tag: i32, y: u32) -> Row {
        let mut extras = GridExtras { term: self.term, tag, y };
        let (cells, wrapped) = extras.row(self.cols);
        convert_row(self.layout, &cells, wrapped, &mut extras, &mut Scratch::default())
    }

    /// The visible rows read cell by cell (for tests that compare them with the bulk read).
    #[cfg(test)]
    fn visible_rows_per_cell(&self) -> Vec<Row> {
        (0..self.rows).map(|y| self.row_per_cell(ffi::POINT_TAG_ACTIVE, u32::from(y))).collect()
    }

    fn take_library_replies(&mut self) -> Vec<u8> {
        mem::take(&mut self.sink.replies)
    }

    fn changed(&mut self) {
        self.render.get_mut().fresh = false;
    }

    /// Updates the render state from the terminal. Scrollback rows it captured above the
    /// screen are appended to `history`, given with the number of scrollback rows the terminal
    /// holds; visible rows the library marks changed are converted when `convert` is set and
    /// otherwise remembered as stale. Returns whether every row could be read; if not, the
    /// visible rows are converted in full next time.
    fn update_render(&self, mut history: Option<(&mut Vec<Row>, usize)>, convert: bool) -> bool {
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
        // Pages may have changed since the last update.
        render.scratch.styles.clear();
        let (iterator, cells, term) = (render.rows, render.cells, self.term);
        let extras = move |point: (i32, u32)| RenderExtras {
            iterator,
            cells,
            populated: false,
            term,
            point,
            page: None,
        };
        // SAFETY: the iterator was populated from the state's last update.
        while unsafe { ffi::ghostty_render_state_row_iterator_next(iterator) } {
            let Some(fields) = row_fields(iterator) else {
                complete = false;
                continue;
            };
            let Ok(y) = usize::try_from(fields.viewport_y) else {
                // Above the screen: a scrollback row captured by the overscan request. Row -1
                // is the newest of the `count` scrollback rows.
                if let Some((history, count)) = history.as_mut() {
                    let history_y = (*count as i64 + i64::from(fields.viewport_y)).max(0);
                    // The scrollback budget keeps the row count far below `u32::MAX`.
                    let mut extras = extras((ffi::POINT_TAG_HISTORY, history_y as u32));
                    let row =
                        read_render_row(&mut extras, &fields, self.layout, &mut render.scratch);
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
                // `y` is below the screen height, a `u16`.
                let mut extras = extras((ffi::POINT_TAG_ACTIVE, y as u32));
                render.cache[y] =
                    read_render_row(&mut extras, &fields, self.layout, &mut render.scratch);
                render.stale[y] = false;
            }
        }
        #[cfg(test)]
        {
            let pages: std::collections::HashSet<usize> =
                render.scratch.styles.pages.keys().map(|(page, _)| *page).collect();
            render.max_pages = render.max_pages.max(pages.len());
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
        max_pages: 0,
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

impl VtScreen for GhosttyScreen {
    fn new(cols: u16, rows: u16, _options: ScreenOptions) -> Result<Self, ScreenError> {
        let (cols, rows) = clamp_size(cols, rows);
        let fail = |reason: &str| ScreenError::Backend { cols, rows, reason: reason.to_owned() };
        let layout = CellLayout::linked().map_err(|error| fail(&error))?;
        let render = create_render().ok_or_else(|| fail("render state allocation failed"))?;
        let mut term: ffi::Terminal = ptr::null_mut();
        // SAFETY: `term` is a valid output; NULL selects the library's default allocator.
        let result = unsafe { ffi::ghostty_terminal_new(ptr::null(), &raw mut term, cols, rows) };
        if result != ffi::SUCCESS || term.is_null() {
            return Err(fail(&format!("ghostty_terminal_new returned {result}")));
        }
        let mut screen = Self {
            term,
            sink: Box::default(),
            render: RefCell::new(render),
            layout,
            cols,
            rows,
            scrolled: Vec::new(),
            #[cfg(test)]
            check_bulk: false,
        };
        let userdata: *mut Sink = &raw mut *screen.sink;
        let write_pty: ffi::WritePtyFn = on_write_pty;
        let xtversion: ffi::XtversionFn = on_xtversion;
        // SAFETY: the userdata is the boxed sink, which lives as long as the terminal (the
        // terminal is freed in `Drop::drop`, before the fields drop). The callbacks have the
        // signatures of `GhosttyTerminalWritePtyFn` and `GhosttyTerminalXtversionFn`; data and
        // function pointers are passed by value, as the option table in terminal.h says.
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
            && screen.set(ffi::opt::SCROLLBACK_MAX_BYTES, &SCROLLBACK_BYTES);
        if !configured {
            return Err(fail("terminal configuration failed"));
        }
        Ok(screen)
    }

    fn feed(&mut self, bytes: &[u8]) -> usize {
        let mut consumed = 0;
        // Scrollback rows written but not read yet.
        let mut waiting = 0;
        while consumed < bytes.len() {
            if consumed > 0 && self.scrolled.len() + waiting >= MAX_PENDING_ROWS {
                break;
            }
            // Every escape sequence starts a piece, so waiting rows are read before a sequence
            // that could clear the scrollback or switch screens.
            let piece = &bytes[consumed..consumed + next_piece(&bytes[consumed..])];
            if waiting > 0 && may_change_scrollback(piece) {
                self.harvest();
            }
            // SAFETY: `term` is live and the slice is valid for its length. The callbacks that
            // may run during the call write only into `self.sink`, which is not borrowed here.
            unsafe { ffi::ghostty_terminal_vt_write(self.term, piece.as_ptr(), piece.len()) };
            consumed += piece.len();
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
        let (cols, rows) = clamp_size(cols, rows);
        // SAFETY: `term` is live; the sizes are within the library's limits.
        let result = unsafe {
            ffi::ghostty_terminal_resize(self.term, cols, rows, CELL_PIXELS.0, CELL_PIXELS.1)
        };
        if result == ffi::SUCCESS {
            self.cols = cols;
            self.rows = rows;
        }
        self.harvest();
        self.changed();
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
            app_cursor: self.mode(1),
            app_keypad: self.mode(66),
            kitty_keyboard: self.get(ffi::data::KITTY_KEYBOARD_FLAGS).unwrap_or(0),
            synchronized_update: self.mode(2026),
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
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn sequences_that_can_change_the_scrollback_are_recognized() {
        for piece in [
            &b"\x1bc"[..],
            b"\x1b[3J",
            b"\x1b[J text",
            b"\x1b[?1049h",
            b"\x1b[?47l",
            b"\x1b[4h",
            b"\x1b[",
            b"\x1b[1;2",
        ] {
            assert!(may_change_scrollback(piece), "{piece:?}");
        }
        for piece in [&b"text"[..], b"\x1b[31mred", b"\x1b[2;3H", b"\x1b]0;t\x07", b"\x1b7", b""] {
            assert!(!may_change_scrollback(piece), "{piece:?}");
        }
    }

    /// Rows waiting in the library's scrollback within one feed call are read before a
    /// sequence that could change the scrollback.
    #[test]
    fn waiting_rows_survive_scrollback_changes() {
        let lines: String = (0..10).map(|line| format!("l{line}\r\n")).collect();
        let expected: Vec<String> = (0..8).map(|line| format!("l{line}")).collect();
        for change in ["\x1b[3J", "\x1bc", "\x1b[2J", "\x1b[?1049h", "\x1b[?1049h\x1b[?1049l"] {
            let mut screen = GhosttyScreen::new(10, 3, ScreenOptions::default()).unwrap();
            screen.check_bulk = true;
            screen.feed_all(format!("{lines}{change}").as_bytes());
            let texts: Vec<String> =
                screen.take_scrolled_rows().rows.into_iter().map(|row| row.text).collect();
            assert!(texts.len() >= 8 && texts[..8] == expected, "{change:?}: {texts:?}");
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
        /// bulk (styles cached across rows of a page, row fields read with one call, buffers
        /// reused) equal the same rows read cell by cell with styles read per row, both the
        /// scrolled rows and the visible ones, for any stream.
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

    /// Styled output whose scrollback spans several pages in one update: rows read with styles
    /// cached across rows equal rows read cell by cell, for the scrolled rows and the screen.
    #[test]
    fn styles_cached_across_rows_match_per_cell_reads() {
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
        let pages = screen.render.borrow().max_pages;
        assert!(pages >= 2, "one update's styles came from {pages} page(s); the test needs more");
    }
}
