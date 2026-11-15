//! Console's own declarations of the libghostty-vt 1.0.1 C ABI (spec §5.7).
//!
//! Written by hand from the headers of the pinned release (`include/ghostty/vt/*.h`, installed
//! by `cargo xtask vt` next to the library), and limited to what [`super::GhosttyScreen`] calls.
//! Names follow the C names without the `ghostty_`/`GHOSTTY_` prefix. Every C enum is an `int`
//! (`GHOSTTY_ENUM_TYPED` is `: int` or plain C, whose enums are `int` on every target of spec
//! §13.5); the layouts of the structs are checked by tests against the sizes the headers
//! document.

use std::ffi::c_void;

/// `GhosttyResult`.
pub(crate) type GResult = i32;
/// `GHOSTTY_SUCCESS`.
pub(crate) const SUCCESS: GResult = 0;
/// `GHOSTTY_OUT_OF_SPACE`.
pub(crate) const OUT_OF_SPACE: GResult = -3;

/// `GhosttyTerminal`: opaque handle.
pub(crate) type Terminal = *mut c_void;
/// `GhosttyRenderState`: opaque handle.
pub(crate) type RenderState = *mut c_void;
/// `GhosttyRenderStateRowIterator`: opaque handle.
pub(crate) type RowIterator = *mut c_void;
/// `GhosttyRenderStateRowCells`: opaque handle.
pub(crate) type RowCells = *mut c_void;
/// `GhosttyCell`: packed cell value, read only through [`ghostty_cell_get`].
pub(crate) type Cell = u64;
/// `GhosttyRow`: opaque row value, read only through [`ghostty_row_get`].
pub(crate) type RowValue = u64;

/// `GhosttyGridRef` (frozen layout, 16 bytes on 64-bit targets).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct GridRef {
    pub node: *mut c_void,
    pub x: u16,
    pub y: u16,
}

impl Default for GridRef {
    fn default() -> Self {
        Self { node: std::ptr::null_mut(), x: 0, y: 0 }
    }
}

/// `GhosttyPointCoordinate`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct PointCoordinate {
    pub x: u16,
    pub y: u32,
}

/// `GhosttyPointValue`: a coordinate, padded to 16 bytes for ABI stability.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) union PointValue {
    pub coordinate: PointCoordinate,
    pub padding: [u64; 2],
}

/// `GhosttyPoint`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Point {
    pub tag: i32,
    pub value: PointValue,
}

/// `GHOSTTY_POINT_TAG_HISTORY`.
pub(crate) const POINT_TAG_HISTORY: i32 = 3;

impl Point {
    pub(crate) fn new(tag: i32, x: u16, y: u32) -> Self {
        Self { tag, value: PointValue { padding: [0; 2] } }.with(x, y)
    }

    fn with(mut self, x: u16, y: u32) -> Self {
        self.value.coordinate = PointCoordinate { x, y };
        self
    }
}

/// `GhosttyColorRgb`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct ColorRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// `GhosttyStyleColor`: a tag byte and a union of a palette index or an RGB triple.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct StyleColor {
    pub tag: u8,
    pub value: [u8; 3],
}

/// `GHOSTTY_STYLE_COLOR_PALETTE`.
pub(crate) const STYLE_COLOR_PALETTE: u8 = 1;
/// `GHOSTTY_STYLE_COLOR_RGB`.
pub(crate) const STYLE_COLOR_RGB: u8 = 2;

/// `GhosttyStyle`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Style {
    pub fg_color: StyleColor,
    pub bg_color: StyleColor,
    pub underline_color: StyleColor,
    pub flags: u16,
    pub reserved: u16,
}

/// `GHOSTTY_STYLE_FLAG_*` and the underline field (`GHOSTTY_STYLE_UNDERLINE_SHIFT/MASK`).
pub(crate) mod style_flag {
    pub(crate) const BOLD: u16 = 1 << 0;
    pub(crate) const ITALIC: u16 = 1 << 1;
    pub(crate) const FAINT: u16 = 1 << 2;
    pub(crate) const INVERSE: u16 = 1 << 4;
    pub(crate) const INVISIBLE: u16 = 1 << 5;
    pub(crate) const STRIKETHROUGH: u16 = 1 << 6;
    pub(crate) const UNDERLINE_SHIFT: u16 = 8;
    pub(crate) const UNDERLINE_MASK: u16 = 0x7 << UNDERLINE_SHIFT;
}

/// `GhosttySgrUnderline` values stored in the underline field of [`Style::flags`].
pub(crate) mod underline {
    pub(crate) const SINGLE: u16 = 1;
    pub(crate) const DOUBLE: u16 = 2;
    pub(crate) const CURLY: u16 = 3;
    pub(crate) const DOTTED: u16 = 4;
    pub(crate) const DASHED: u16 = 5;
}

/// `GhosttyTerminalModeConfig`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct ModeConfig {
    /// `GhosttyMode`: the mode number, with bit 15 set for ANSI modes.
    pub mode: u16,
    pub value: bool,
}

/// `GhosttyBuffer`.
#[repr(C)]
pub(crate) struct Buffer {
    pub ptr: *mut u8,
    pub cap: usize,
    pub len: usize,
}

/// `GhosttyTerminalMemoryUsage` (a sized struct: `size` must be set by the caller).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct MemoryUsage {
    pub size: usize,
    pub compression_supported: bool,
    pub primary_pages: u64,
    pub primary_virtual_bytes: u64,
    pub primary_resident_bytes: u64,
    pub primary_compressed_pages: u64,
    pub primary_compressed_bytes: u64,
    pub primary_image_bytes: u64,
    pub alternate_pages: u64,
    pub alternate_virtual_bytes: u64,
    pub alternate_resident_bytes: u64,
    pub alternate_compressed_pages: u64,
    pub alternate_compressed_bytes: u64,
    pub alternate_image_bytes: u64,
}

/// `GhosttyTerminalWritePtyFn`.
pub(crate) type WritePtyFn =
    unsafe extern "C" fn(terminal: Terminal, userdata: *mut c_void, data: *const u8, len: usize);

/// `GhosttyTerminalOption` values.
pub(crate) mod opt {
    pub(crate) const USERDATA: i32 = 1;
    pub(crate) const WRITE_PTY: i32 = 2;
    pub(crate) const SCROLLBACK_MAX_BYTES: i32 = 28;
    pub(crate) const TITLE_REPORT: i32 = 33;
    pub(crate) const MODE_DEFAULT: i32 = 34;
    pub(crate) const MODE: i32 = 35;
    pub(crate) const RESIZE_PULL_SCROLLBACK: i32 = 41;
}

/// `GhosttyTerminalData` values.
pub(crate) mod data {
    pub(crate) const CURSOR_X: i32 = 3;
    pub(crate) const CURSOR_Y: i32 = 4;
    pub(crate) const CURSOR_PENDING_WRAP: i32 = 5;
    pub(crate) const ACTIVE_SCREEN: i32 = 6;
    pub(crate) const CURSOR_VISIBLE: i32 = 7;
    pub(crate) const KITTY_KEYBOARD_FLAGS: i32 = 8;
    pub(crate) const MOUSE_TRACKING: i32 = 11;
    pub(crate) const SCROLLBACK_ROWS: i32 = 15;
    pub(crate) const MODE: i32 = 37;
    pub(crate) const MEMORY_USAGE: i32 = 42;
}

/// `GHOSTTY_TERMINAL_SCREEN_ALTERNATE` (`GhosttyTerminalScreen`).
pub(crate) const SCREEN_ALTERNATE: i32 = 1;

/// `GhosttyCellData` values.
pub(crate) mod cell_data {
    pub(crate) const CODEPOINT: i32 = 1;
    pub(crate) const CONTENT_TAG: i32 = 2;
    pub(crate) const WIDE: i32 = 3;
    pub(crate) const HAS_STYLING: i32 = 5;
    pub(crate) const COLOR_PALETTE: i32 = 10;
    pub(crate) const COLOR_RGB: i32 = 11;
}

/// `GhosttyCellContentTag` values.
pub(crate) mod content {
    pub(crate) const GRAPHEME: i32 = 1;
    pub(crate) const BG_COLOR_PALETTE: i32 = 2;
    pub(crate) const BG_COLOR_RGB: i32 = 3;
}

/// `GhosttyCellWide` values.
pub(crate) mod wide {
    pub(crate) const WIDE: i32 = 1;
    pub(crate) const SPACER_TAIL: i32 = 2;
    pub(crate) const SPACER_HEAD: i32 = 3;
}

/// `GHOSTTY_ROW_DATA_WRAP` (`GhosttyRowData`).
pub(crate) const ROW_DATA_WRAP: i32 = 1;

/// `GhosttyRenderStateData` values.
pub(crate) mod render_data {
    pub(crate) const DIRTY: i32 = 3;
    pub(crate) const ROW_ITERATOR: i32 = 4;
    pub(crate) const CURSOR_VISUAL_STYLE: i32 = 10;
    pub(crate) const CURSOR_BLINKING: i32 = 12;
}

/// `GHOSTTY_RENDER_STATE_OPT_DIRTY` and the `GhosttyRenderStateDirty` values.
pub(crate) const RENDER_STATE_OPT_DIRTY: i32 = 1;
pub(crate) const RENDER_STATE_DIRTY_FALSE: i32 = 0;
pub(crate) const RENDER_STATE_DIRTY_FULL: i32 = 2;

/// `GhosttyRenderStateRowData` values.
pub(crate) mod row_data {
    pub(crate) const DIRTY: i32 = 1;
    pub(crate) const RAW: i32 = 2;
    pub(crate) const CELLS: i32 = 3;
}

/// `GHOSTTY_RENDER_STATE_ROW_OPT_DIRTY` (`GhosttyRenderStateRowOption`).
pub(crate) const ROW_OPT_DIRTY: i32 = 1;

/// `GhosttyRenderStateRowCellsData` values.
pub(crate) mod cells_data {
    pub(crate) const RAW: i32 = 1;
    pub(crate) const STYLE: i32 = 2;
    pub(crate) const GRAPHEMES_UTF8: i32 = 9;
}

/// `GhosttyCursorStyle` values.
pub(crate) mod cursor_style {
    pub(crate) const BAR: i32 = 0;
    pub(crate) const UNDERLINE: i32 = 2;
}

// SAFETY (for every declaration below): each signature is copied from the pinned header
// named in the comment, with C types mapped as follows: `GhosttyResult` and enums -> `i32`,
// handles -> `*mut c_void`, `uint16_t`/`uint32_t`/`size_t`/`bool` -> `u16`/`u32`/`usize`/
// `bool`, `const void*` -> `*const c_void`, `void*` -> `*mut c_void`.
unsafe extern "C" {
    // terminal.h
    pub(crate) fn ghostty_terminal_new(
        allocator: *const c_void,
        terminal: *mut Terminal,
        cols: u16,
        rows: u16,
    ) -> GResult;
    pub(crate) fn ghostty_terminal_free(terminal: Terminal);
    pub(crate) fn ghostty_terminal_resize(
        terminal: Terminal,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> GResult;
    pub(crate) fn ghostty_terminal_set(
        terminal: Terminal,
        option: i32,
        value: *const c_void,
    ) -> GResult;
    pub(crate) fn ghostty_terminal_vt_write(terminal: Terminal, data: *const u8, len: usize);
    pub(crate) fn ghostty_terminal_get(terminal: Terminal, data: i32, out: *mut c_void) -> GResult;
    pub(crate) fn ghostty_terminal_grid_ref(
        terminal: Terminal,
        point: Point,
        out_ref: *mut GridRef,
    ) -> GResult;

    // grid_ref.h
    pub(crate) fn ghostty_grid_ref_cell(grid_ref: *const GridRef, out_cell: *mut Cell) -> GResult;
    pub(crate) fn ghostty_grid_ref_row(grid_ref: *const GridRef, out_row: *mut RowValue)
    -> GResult;
    pub(crate) fn ghostty_grid_ref_graphemes(
        grid_ref: *const GridRef,
        buf: *mut u32,
        buf_len: usize,
        out_written: *mut usize,
    ) -> GResult;
    pub(crate) fn ghostty_grid_ref_style(
        grid_ref: *const GridRef,
        out_style: *mut Style,
    ) -> GResult;

    // screen.h
    pub(crate) fn ghostty_cell_get(cell: Cell, data: i32, out: *mut c_void) -> GResult;
    pub(crate) fn ghostty_cell_get_multi(
        cell: Cell,
        count: usize,
        keys: *const i32,
        values: *mut *mut c_void,
        out_written: *mut usize,
    ) -> GResult;
    pub(crate) fn ghostty_row_get(row: RowValue, data: i32, out: *mut c_void) -> GResult;

    // render.h
    pub(crate) fn ghostty_render_state_new(
        allocator: *const c_void,
        state: *mut RenderState,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_free(state: RenderState);
    pub(crate) fn ghostty_render_state_update(state: RenderState, terminal: Terminal) -> GResult;
    pub(crate) fn ghostty_render_state_get(
        state: RenderState,
        data: i32,
        out: *mut c_void,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_set(
        state: RenderState,
        option: i32,
        value: *const c_void,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_row_iterator_new(
        allocator: *const c_void,
        iterator: *mut RowIterator,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_row_iterator_free(iterator: RowIterator);
    pub(crate) fn ghostty_render_state_row_iterator_next(iterator: RowIterator) -> bool;
    pub(crate) fn ghostty_render_state_row_get(
        iterator: RowIterator,
        data: i32,
        out: *mut c_void,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_row_set(
        iterator: RowIterator,
        option: i32,
        value: *const c_void,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_row_cells_new(
        allocator: *const c_void,
        cells: *mut RowCells,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_row_cells_next(cells: RowCells) -> bool;
    pub(crate) fn ghostty_render_state_row_cells_get(
        cells: RowCells,
        data: i32,
        out: *mut c_void,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_row_cells_free(cells: RowCells);
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, size_of};

    use super::*;

    /// Sizes and alignments the headers state or imply for 64-bit targets.
    #[test]
    fn layouts_match_the_headers() {
        // grid_ref.h: "It is 16 bytes on 64-bit targets".
        assert_eq!(size_of::<GridRef>(), 16);
        // point.h: a 4-byte tag, then a union padded to two uint64_t.
        assert_eq!(size_of::<PointValue>(), 16);
        assert_eq!(size_of::<Point>(), 24);
        assert_eq!(align_of::<Point>(), 8);
        // style.h: three 4-byte colours, then two uint16_t.
        assert_eq!(size_of::<StyleColor>(), 4);
        assert_eq!(align_of::<StyleColor>(), 1);
        assert_eq!(size_of::<Style>(), 16);
        assert_eq!(size_of::<ColorRgb>(), 3);
        // terminal.h: GhosttyTerminalModeConfig is a uint16_t and a bool.
        assert_eq!(size_of::<ModeConfig>(), 4);
        // types.h: GhosttyBuffer is a pointer and two size_t.
        assert_eq!(size_of::<Buffer>(), 24);
        // terminal.h: size_t, bool, then twelve uint64_t.
        assert_eq!(size_of::<MemoryUsage>(), 8 + 8 + 12 * 8);
    }
}
