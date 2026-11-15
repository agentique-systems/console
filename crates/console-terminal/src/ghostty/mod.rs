//! libghostty-vt backend of [`VtScreen`], through Console's own binding to the library's C ABI
//! (spec §5.7, §19.2 Spike V).
//!
//! The library is the static libghostty-vt 1.0.1 that `cargo xtask vt` builds; the build script
//! links it and never downloads anything. [`ffi`] declares the subset of the C ABI used here.
//!
//! How the [`VtScreen`] contract maps onto the library:
//!
//! * **Replies.** The library calls a write-PTY callback for every answer. The callback appends
//!   to a buffer owned by this screen. Title reports, clipboard reads, ENQ, and size reports
//!   stay off (the library's defaults, set explicitly below), spec §12.2.
//! * **Scrolled rows.** The library has no call that hands out rows as they scroll off. After
//!   every piece of input the backend reads the scrollback rows through grid references and
//!   then erases the library's scrollback by setting its byte limit to zero and back.
//! * **Visible rows** are read through the library's render state, which reports which rows
//!   changed; only those are converted again.
//! * **ED 3** is not reported by the library, so [`Scrolled::cleared`] is never set.
//! * A terminal handle is a raw pointer, so the screen is neither `Send` nor `Sync`.
//! * [`ScreenOptions::kitty_keyboard`] is ignored; the protocol is always on.

mod ffi;

use std::cell::RefCell;
use std::ffi::c_void;
use std::fmt;
use std::mem;
use std::ptr;

use crate::screen::{
    Attrs, Color, CursorShape, CursorState, MAX_PENDING_ROWS, Modes, MouseEncoding, MouseTracking,
    Row, RowBuilder, ScreenError, ScreenOptions, Scrolled, Style, VtScreen, clamp_size, next_piece,
};

/// Scrollback budget of the library. It only has to hold the rows that scroll off while one
/// piece of input is processed; they are harvested right after.
const SCROLLBACK_BYTES: usize = 256 * 1024 * 1024;

/// Cell size passed to the library on resize. Console has no pixel geometry in the session
/// host, and pixel size reports are off.
const CELL_PIXELS: (u32, u32) = (8, 16);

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
unsafe extern "C" fn on_write_pty(
    _terminal: ffi::Terminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    if userdata.is_null() || data.is_null() || len == 0 {
        return;
    }
    // SAFETY: see the function's contract: `userdata` is the screen's boxed sink, and no
    // reference to it exists while the library runs. `data` points to `len` bytes owned by
    // the library for the duration of this call.
    unsafe {
        let sink = &mut *userdata.cast::<Sink>();
        sink.replies.extend_from_slice(std::slice::from_raw_parts(data, len));
    }
}

/// The library's render state and the reusable iterators that read it.
struct Render {
    state: ffi::RenderState,
    rows: ffi::RowIterator,
    cells: ffi::RowCells,
    /// Converted visible rows, valid while `fresh` is set.
    cache: Vec<Row>,
    /// The terminal has not changed since `cache` was brought up to date.
    fresh: bool,
}

impl Drop for Render {
    fn drop(&mut self) {
        // SAFETY: each handle was created by the matching `_new` call (or is null, which the
        // library accepts) and is freed exactly once, here.
        unsafe {
            ffi::ghostty_render_state_row_cells_free(self.cells);
            ffi::ghostty_render_state_row_iterator_free(self.rows);
            ffi::ghostty_render_state_free(self.state);
        }
    }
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

/// What [`read_cell`] needs to read one cell, from either source of cells.
trait CellSource {
    /// The raw cell value.
    fn raw(&mut self) -> Option<ffi::Cell>;
    /// The cell's style; called only for cells that have styling.
    fn style(&mut self) -> Option<ffi::Style>;
    /// Appends the cell's grapheme cluster to `out`; called only for multi-codepoint cells.
    fn graphemes(&mut self, out: &mut Vec<char>);
}

/// A [`VtScreen`] backed by libghostty-vt 1.0.1 (spec §5.7). Not `Send`.
pub struct GhosttyScreen {
    term: ffi::Terminal,
    sink: Box<Sink>,
    render: RefCell<Render>,
    cols: u16,
    rows: u16,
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

/// Reads one field of a raw cell; `T` must be the output type the header documents for `data`.
fn cell_field<T: Default>(cell: ffi::Cell, data: i32) -> Option<T> {
    let mut out = T::default();
    // SAFETY: `out` is a valid `T`, the type `ghostty_cell_get` writes for `data` (see the
    // callers, which follow `GhosttyCellData` in screen.h).
    let result = unsafe { ffi::ghostty_cell_get(cell, data, (&raw mut out).cast()) };
    (result == ffi::SUCCESS).then_some(out)
}

/// The fields of a raw cell that every cell needs, read with one call.
struct CellFields {
    wide: i32,
    tag: i32,
    has_styling: bool,
    codepoint: u32,
}

impl CellFields {
    fn read(cell: ffi::Cell) -> Option<Self> {
        let mut fields = CellFields { wide: 0, tag: 0, has_styling: false, codepoint: 0 };
        let keys = [
            ffi::cell_data::WIDE,
            ffi::cell_data::CONTENT_TAG,
            ffi::cell_data::HAS_STYLING,
            ffi::cell_data::CODEPOINT,
        ];
        let mut values: [*mut c_void; 4] = [
            (&raw mut fields.wide).cast(),
            (&raw mut fields.tag).cast(),
            (&raw mut fields.has_styling).cast(),
            (&raw mut fields.codepoint).cast(),
        ];
        // SAFETY: `keys` and `values` both hold four entries; each value points to the output
        // type screen.h documents for its key (`GhosttyCellWide`, `GhosttyCellContentTag`,
        // `bool`, `uint32_t`), and all four outlive the call.
        let result = unsafe {
            ffi::ghostty_cell_get_multi(
                cell,
                keys.len(),
                keys.as_ptr(),
                values.as_mut_ptr(),
                ptr::null_mut(),
            )
        };
        (result == ffi::SUCCESS).then_some(fields)
    }
}

/// Attributes that make a cell visible even when it holds a space.
const VISIBLE_ATTRS: Attrs = Attrs::INVERSE
    .union(Attrs::UNDERLINE)
    .union(Attrs::DOUBLE_UNDERLINE)
    .union(Attrs::CURLY_UNDERLINE)
    .union(Attrs::DOTTED_UNDERLINE)
    .union(Attrs::DASHED_UNDERLINE)
    .union(Attrs::STRIKEOUT);

/// Reads one cell. `None` for the second half of a wide character and for the padding before a
/// wide character that did not fit; a cell the library cannot resolve reads as blank.
fn read_cell(source: &mut impl CellSource, marks: &mut Vec<char>) -> Option<CellInfo> {
    let blank = CellInfo {
        base: ' ',
        marks: marks.len()..marks.len(),
        wide: false,
        style: Style::default(),
        blank: true,
    };
    let Some(cell) = source.raw() else { return Some(blank) };
    let Some(fields) = CellFields::read(cell) else { return Some(blank) };
    let wide = match fields.wide {
        ffi::wide::SPACER_TAIL | ffi::wide::SPACER_HEAD => return None,
        ffi::wide::WIDE => true,
        _ => false,
    };
    let tag = fields.tag;
    let mut style = if fields.has_styling {
        source.style().map(|style| convert_style(&style)).unwrap_or_default()
    } else {
        Style::default()
    };
    let mark_start = marks.len();
    let base = match tag {
        ffi::content::GRAPHEME => {
            let mut cluster = Vec::new();
            source.graphemes(&mut cluster);
            match cluster.split_first() {
                Some((base, rest)) => {
                    marks.extend_from_slice(rest);
                    *base
                }
                None => ' ',
            }
        }
        ffi::content::BG_COLOR_PALETTE => {
            if let Some(index) = cell_field::<u8>(cell, ffi::cell_data::COLOR_PALETTE) {
                style.bg = Color::Indexed(index);
            }
            ' '
        }
        ffi::content::BG_COLOR_RGB => {
            if let Some(rgb) = cell_field::<ffi::ColorRgb>(cell, ffi::cell_data::COLOR_RGB) {
                style.bg = Color::Rgb(rgb.r, rgb.g, rgb.b);
            }
            ' '
        }
        _ => match fields.codepoint {
            0 => ' ',
            codepoint => char::from_u32(codepoint).unwrap_or(char::REPLACEMENT_CHARACTER),
        },
    };
    let blank = base == ' '
        && marks.len() == mark_start
        && !wide
        && style.bg == Color::Default
        && style.attrs.bits() & VISIBLE_ATTRS.bits() == 0;
    Some(CellInfo { base, marks: mark_start..marks.len(), wide, style, blank })
}

/// Builds a [`Row`] from the cells of one library row.
fn build_row(source: &mut impl CellSource, cols: u16, wrapped: bool) -> Row {
    let mut cells: Vec<CellInfo> = Vec::with_capacity(usize::from(cols));
    let mut marks: Vec<char> = Vec::new();
    for _ in 0..cols {
        if let Some(cell) = read_cell(source, &mut marks) {
            cells.push(cell);
        }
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

/// Cells of one scrollback row, read through grid references (one per cell).
struct HistoryCells {
    term: ffi::Terminal,
    y: u32,
    x: u16,
    grid: ffi::GridRef,
}

impl CellSource for HistoryCells {
    fn raw(&mut self) -> Option<ffi::Cell> {
        let point = ffi::Point::new(ffi::POINT_TAG_HISTORY, self.x, self.y);
        self.x = self.x.saturating_add(1);
        self.grid = ffi::GridRef::default();
        let mut cell: ffi::Cell = 0;
        // SAFETY: `term` is a live terminal; `grid` and `cell` are valid outputs. The grid
        // reference is used only before the terminal changes again.
        let found = unsafe {
            ffi::ghostty_terminal_grid_ref(self.term, point, &raw mut self.grid) == ffi::SUCCESS
                && ffi::ghostty_grid_ref_cell(&raw const self.grid, &raw mut cell) == ffi::SUCCESS
        };
        found.then_some(cell)
    }

    fn style(&mut self) -> Option<ffi::Style> {
        let mut style = ffi::Style::default();
        // SAFETY: `grid` was filled by the last `raw` call and the terminal has not changed.
        let ok = unsafe { ffi::ghostty_grid_ref_style(&raw const self.grid, &raw mut style) };
        (ok == ffi::SUCCESS).then_some(style)
    }

    fn graphemes(&mut self, out: &mut Vec<char>) {
        let mut buffer = [0u32; 16];
        let mut written = 0usize;
        // SAFETY: `grid` was filled by the last `raw` call; the buffer holds `buffer.len()`
        // codepoints and `written` is a valid output.
        let mut result = unsafe {
            ffi::ghostty_grid_ref_graphemes(
                &raw const self.grid,
                buffer.as_mut_ptr(),
                buffer.len(),
                &raw mut written,
            )
        };
        let mut large = Vec::new();
        let codepoints: &[u32] = if result == ffi::OUT_OF_SPACE {
            large.resize(written, 0u32);
            // SAFETY: as above, with a buffer of the size the library asked for.
            result = unsafe {
                ffi::ghostty_grid_ref_graphemes(
                    &raw const self.grid,
                    large.as_mut_ptr(),
                    large.len(),
                    &raw mut written,
                )
            };
            &large[..written.min(large.len())]
        } else {
            &buffer[..written.min(buffer.len())]
        };
        if result == ffi::SUCCESS {
            out.extend(
                codepoints
                    .iter()
                    .map(|&c| char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER)),
            );
        }
    }
}

/// Cells of one visible row, read through the render state's row-cells iterator.
struct RenderCells {
    cells: ffi::RowCells,
}

impl CellSource for RenderCells {
    fn raw(&mut self) -> Option<ffi::Cell> {
        let mut cell: ffi::Cell = 0;
        // SAFETY: `cells` was populated for the current row of an up-to-date render state.
        let ok = unsafe {
            ffi::ghostty_render_state_row_cells_next(self.cells)
                && ffi::ghostty_render_state_row_cells_get(
                    self.cells,
                    ffi::cells_data::RAW,
                    (&raw mut cell).cast(),
                ) == ffi::SUCCESS
        };
        ok.then_some(cell)
    }

    fn style(&mut self) -> Option<ffi::Style> {
        let mut style = ffi::Style::default();
        // SAFETY: the iterator is on the cell `raw` returned; `style` is a `GhosttyStyle`.
        let ok = unsafe {
            ffi::ghostty_render_state_row_cells_get(
                self.cells,
                ffi::cells_data::STYLE,
                (&raw mut style).cast(),
            )
        };
        (ok == ffi::SUCCESS).then_some(style)
    }

    fn graphemes(&mut self, out: &mut Vec<char>) {
        let mut bytes = [0u8; 64];
        let mut buffer = ffi::Buffer { ptr: bytes.as_mut_ptr(), cap: bytes.len(), len: 0 };
        // SAFETY: the iterator is on the current cell; `buffer` describes `bytes`.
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
            // SAFETY: as above, with a buffer of the size the library asked for.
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

    /// Moves the library's scrollback rows into `self.scrolled`, oldest first.
    fn harvest(&mut self) {
        let count: usize = self.get(ffi::data::SCROLLBACK_ROWS).unwrap_or(0);
        if count == 0 {
            return;
        }
        self.scrolled.reserve(count);
        for y in 0..count {
            let wrapped = self.history_row_wrapped(y as u32);
            // The scrollback budget keeps the row count far below `u32::MAX`.
            let mut cells =
                HistoryCells { term: self.term, y: y as u32, x: 0, grid: ffi::GridRef::default() };
            let row = build_row(&mut cells, self.cols, wrapped);
            self.scrolled.push(row);
        }
        // A byte limit of zero erases the retained history; then scrollback is enabled again.
        self.set(ffi::opt::SCROLLBACK_MAX_BYTES, &0usize);
        self.set(ffi::opt::SCROLLBACK_MAX_BYTES, &SCROLLBACK_BYTES);
    }

    fn history_row_wrapped(&self, y: u32) -> bool {
        let point = ffi::Point::new(ffi::POINT_TAG_HISTORY, 0, y);
        let mut grid = ffi::GridRef::default();
        let mut row: ffi::RowValue = 0;
        let mut wrapped = false;
        // SAFETY: `term` is live; every output is a valid local of the documented type.
        unsafe {
            ffi::ghostty_terminal_grid_ref(self.term, point, &raw mut grid) == ffi::SUCCESS
                && ffi::ghostty_grid_ref_row(&raw const grid, &raw mut row) == ffi::SUCCESS
                && ffi::ghostty_row_get(row, ffi::ROW_DATA_WRAP, (&raw mut wrapped).cast())
                    == ffi::SUCCESS
                && wrapped
        }
    }

    fn take_library_replies(&mut self) -> Vec<u8> {
        mem::take(&mut self.sink.replies)
    }

    fn changed(&mut self) {
        self.render.get_mut().fresh = false;
    }

    /// Brings the converted visible rows up to date, converting only rows the library reports
    /// as changed.
    fn refresh(&self) {
        let mut render = self.render.borrow_mut();
        if render.fresh && render.cache.len() == usize::from(self.rows) {
            return;
        }
        let rows = usize::from(self.rows);
        let mut full = render.cache.len() != rows;
        render.cache.resize(rows, Row::default());
        let Render { state, rows: iterator, cells, cache, fresh } = &mut *render;
        // SAFETY: all handles are live; the row iterator and the row cells are populated from
        // the render state right after its update and used before the next one.
        unsafe {
            if ffi::ghostty_render_state_update(*state, self.term) != ffi::SUCCESS
                || ffi::ghostty_render_state_get(
                    *state,
                    ffi::render_data::ROW_ITERATOR,
                    (&raw mut *iterator).cast(),
                ) != ffi::SUCCESS
            {
                return;
            }
            let mut dirty = ffi::RENDER_STATE_DIRTY_FULL;
            ffi::ghostty_render_state_get(*state, ffi::render_data::DIRTY, (&raw mut dirty).cast());
            full |= dirty == ffi::RENDER_STATE_DIRTY_FULL;
            let mut y = 0;
            while y < rows && ffi::ghostty_render_state_row_iterator_next(*iterator) {
                let mut dirty = true;
                ffi::ghostty_render_state_row_get(
                    *iterator,
                    ffi::row_data::DIRTY,
                    (&raw mut dirty).cast(),
                );
                if dirty || full {
                    let mut raw: ffi::RowValue = 0;
                    let mut wrapped = false;
                    if ffi::ghostty_render_state_row_get(
                        *iterator,
                        ffi::row_data::RAW,
                        (&raw mut raw).cast(),
                    ) == ffi::SUCCESS
                    {
                        ffi::ghostty_row_get(raw, ffi::ROW_DATA_WRAP, (&raw mut wrapped).cast());
                    }
                    cache[y] = if ffi::ghostty_render_state_row_get(
                        *iterator,
                        ffi::row_data::CELLS,
                        (&raw mut *cells).cast(),
                    ) == ffi::SUCCESS
                    {
                        build_row(&mut RenderCells { cells: *cells }, self.cols, wrapped)
                    } else {
                        Row::default()
                    };
                    let clean = false;
                    ffi::ghostty_render_state_row_set(
                        *iterator,
                        ffi::ROW_OPT_DIRTY,
                        (&raw const clean).cast(),
                    );
                }
                y += 1;
            }
            let clean = ffi::RENDER_STATE_DIRTY_FALSE;
            ffi::ghostty_render_state_set(
                *state,
                ffi::RENDER_STATE_OPT_DIRTY,
                (&raw const clean).cast(),
            );
        }
        *fresh = true;
    }

    /// Converts every visible row again, ignoring the library's dirty flags (for tests that
    /// check the incremental conversion against a full one).
    #[cfg(test)]
    pub(crate) fn reread_rows(&self) -> Vec<Row> {
        self.render.borrow_mut().cache.clear();
        self.refresh();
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
        fresh: false,
    };
    // SAFETY: each call writes one handle into a valid local; a failed call leaves it null,
    // which `Render::drop` passes to the matching free function (a no-op for null).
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
            cols,
            rows,
            scrolled: Vec::new(),
        };
        let userdata: *mut Sink = &raw mut *screen.sink;
        let callback: ffi::WritePtyFn = on_write_pty;
        // SAFETY: the userdata is the boxed sink, which lives as long as the terminal (it is
        // dropped after `Drop::drop` freed the terminal); the callback has the signature of
        // `GhosttyTerminalWritePtyFn`. Function and data pointers are passed by value, as the
        // header's examples do.
        let configured = unsafe {
            ffi::ghostty_terminal_set(term, ffi::opt::USERDATA, userdata.cast::<c_void>())
                == ffi::SUCCESS
                && ffi::ghostty_terminal_set(term, ffi::opt::WRITE_PTY, callback as *const c_void)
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
        while consumed < bytes.len() {
            if consumed > 0 && self.scrolled.len() >= MAX_PENDING_ROWS {
                break;
            }
            // Every escape sequence starts a piece, so the rows that scrolled off before it are
            // harvested before it can switch screens or clear the scrollback.
            let piece = &bytes[consumed..consumed + next_piece(&bytes[consumed..])];
            // SAFETY: `term` is live; the slice is valid for its length. The write-PTY
            // callback may run during the call and writes only into `self.sink`, which is not
            // borrowed here.
            unsafe { ffi::ghostty_terminal_vt_write(self.term, piece.as_ptr(), piece.len()) };
            consumed += piece.len();
            self.harvest();
        }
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
}
