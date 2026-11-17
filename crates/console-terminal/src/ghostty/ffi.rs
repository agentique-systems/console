//! Console's own declarations of the libghostty-vt 1.0.1 C ABI (spec §5.7).
//!
//! Written by hand from the headers of the pinned release (`include/ghostty/vt/*.h`, installed
//! by `cargo xtask vt` next to the library), and limited to what [`super::GhosttyScreen`] calls.
//! Names follow the C names without the `ghostty_`/`GHOSTTY_` prefix. Every C enum is an `int`
//! (`GHOSTTY_ENUM_TYPED`). The test at the end checks every struct layout and enum value
//! declared here against the type manifest of the linked library (`ghostty_type_json`), so a
//! change in the pinned headers fails the build's tests instead of corrupting memory.

use std::ffi::{c_char, c_void};

/// `GhosttyResult`.
pub(crate) type GResult = i32;
/// `GHOSTTY_SUCCESS`.
pub(crate) const SUCCESS: GResult = 0;
/// `GHOSTTY_OUT_OF_SPACE`.
pub(crate) const OUT_OF_SPACE: GResult = -3;
/// `GHOSTTY_UNSUPPORTED`.
pub(crate) const UNSUPPORTED: GResult = -8;

/// `GhosttyTerminal`: opaque handle.
pub(crate) type Terminal = *mut c_void;
/// `GhosttyRenderState`: opaque handle.
pub(crate) type RenderState = *mut c_void;
/// `GhosttyRenderStateRowIterator`: opaque handle.
pub(crate) type RowIterator = *mut c_void;
/// `GhosttyRenderStateRowCells`: opaque handle.
pub(crate) type RowCells = *mut c_void;
/// `GhosttyCell`: a packed value, decoded by [`super::layout::CellLayout`].
pub(crate) type Cell = u64;
/// `GhosttyRow`: opaque row value, read only through [`ghostty_row_get`].
pub(crate) type RowValue = u64;

/// `GhosttyGridRef` (frozen layout).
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

/// `GHOSTTY_POINT_TAG_ACTIVE` (tests read visible rows cell by cell with it).
#[cfg(test)]
pub(crate) const POINT_TAG_ACTIVE: i32 = 0;
/// `GHOSTTY_POINT_TAG_HISTORY`.
pub(crate) const POINT_TAG_HISTORY: i32 = 3;

impl Point {
    pub(crate) fn new(tag: i32, x: u16, y: u32) -> Self {
        let mut value = PointValue { padding: [0; 2] };
        value.coordinate = PointCoordinate { x, y };
        Self { tag, value }
    }
}

/// `GhosttyColorRgb` (tests read RGB backgrounds with it to check the bulk decoding).
#[cfg(test)]
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct ColorRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// `GhosttyStyleColor`: a tag byte and a union of a palette index or an RGB triple.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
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
#[derive(Clone, Copy, Default, PartialEq, Eq)]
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

/// `GhosttyString`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct GString {
    pub ptr: *const u8,
    pub len: usize,
}

/// `GhosttyCellsView`: a borrowed run of packed cells.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CellsView {
    pub ptr: *const Cell,
    pub len: usize,
}

impl Default for CellsView {
    fn default() -> Self {
        Self { ptr: std::ptr::null(), len: 0 }
    }
}

/// `GhosttyRenderStateOverscan`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Overscan {
    pub above: u16,
    pub below: u16,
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

/// `GhosttyAllocatorVtable` (tests count the library's allocations with it).
#[cfg(test)]
#[repr(C)]
pub(crate) struct AllocatorVtable {
    pub alloc: unsafe extern "C" fn(*mut c_void, usize, u8, usize) -> *mut c_void,
    pub resize:
        Option<unsafe extern "C" fn(*mut c_void, *mut c_void, usize, u8, usize, usize) -> bool>,
    pub remap: Option<
        unsafe extern "C" fn(*mut c_void, *mut c_void, usize, u8, usize, usize) -> *mut c_void,
    >,
    pub free: unsafe extern "C" fn(*mut c_void, *mut c_void, usize, u8, usize),
    pub reserved: [*mut c_void; 4],
}

/// `GhosttyAllocator`.
#[cfg(test)]
#[repr(C)]
pub(crate) struct Allocator {
    pub ctx: *mut c_void,
    pub vtable: *const AllocatorVtable,
}

/// `GhosttyTerminalWritePtyFn`.
pub(crate) type WritePtyFn =
    unsafe extern "C" fn(terminal: Terminal, userdata: *mut c_void, data: *const u8, len: usize);

/// `GhosttyTerminalXtversionFn`.
pub(crate) type XtversionFn = extern "C" fn(terminal: Terminal, userdata: *mut c_void) -> GString;

/// `GhosttyTerminalOption` values.
pub(crate) mod opt {
    pub(crate) const USERDATA: i32 = 1;
    pub(crate) const WRITE_PTY: i32 = 2;
    pub(crate) const XTVERSION: i32 = 5;
    pub(crate) const KITTY_IMAGE_STORAGE_LIMIT: i32 = 16;
    pub(crate) const APC_MAX_BYTES: i32 = 20;
    pub(crate) const SCROLLBACK_MAX_BYTES: i32 = 28;
    pub(crate) const TITLE_REPORT: i32 = 33;
    pub(crate) const MODE_DEFAULT: i32 = 34;
    pub(crate) const MODE: i32 = 35;
    pub(crate) const RESIZE_PULL_SCROLLBACK: i32 = 41;
}

/// `GhosttyTerminalData` values.
pub(crate) mod data {
    pub(crate) const COLS: i32 = 1;
    pub(crate) const ROWS: i32 = 2;
    pub(crate) const CURSOR_X: i32 = 3;
    pub(crate) const CURSOR_Y: i32 = 4;
    pub(crate) const CURSOR_PENDING_WRAP: i32 = 5;
    pub(crate) const ACTIVE_SCREEN: i32 = 6;
    pub(crate) const CURSOR_VISIBLE: i32 = 7;
    pub(crate) const KITTY_KEYBOARD_FLAGS: i32 = 8;
    pub(crate) const MOUSE_TRACKING: i32 = 11;
    pub(crate) const SCROLLBACK_ROWS: i32 = 15;
    pub(crate) const MODE: i32 = 37;
    #[cfg(test)]
    pub(crate) const VT_GROUND: i32 = 38;
    pub(crate) const MEMORY_USAGE: i32 = 42;
}

/// `GHOSTTY_TERMINAL_SCREEN_ALTERNATE` (`GhosttyTerminalScreen`).
pub(crate) const SCREEN_ALTERNATE: i32 = 1;

/// `GhosttyCellData` values, used by tests to check the bulk decoding against the library.
#[cfg(test)]
pub(crate) mod cell_data {
    pub(crate) const CODEPOINT: i32 = 1;
    pub(crate) const CONTENT_TAG: i32 = 2;
    pub(crate) const WIDE: i32 = 3;
    pub(crate) const HAS_STYLING: i32 = 5;
    pub(crate) const COLOR_PALETTE: i32 = 10;
    pub(crate) const COLOR_RGB: i32 = 11;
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

/// `GhosttyRenderStateOption` values.
pub(crate) mod render_opt {
    pub(crate) const DIRTY: i32 = 1;
    pub(crate) const OVERSCAN: i32 = 2;
}

/// `GhosttyRenderStateDirty` values.
pub(crate) const RENDER_STATE_DIRTY_FALSE: i32 = 0;
pub(crate) const RENDER_STATE_DIRTY_FULL: i32 = 2;

/// `GhosttyRenderStateRowData` values.
pub(crate) mod row_data {
    pub(crate) const DIRTY: i32 = 1;
    pub(crate) const RAW: i32 = 2;
    pub(crate) const CELLS: i32 = 3;
    pub(crate) const CELLS_RAW: i32 = 5;
    pub(crate) const VIEWPORT_Y: i32 = 6;
}

/// `GHOSTTY_RENDER_STATE_ROW_OPT_DIRTY` (`GhosttyRenderStateRowOption`).
pub(crate) const ROW_OPT_DIRTY: i32 = 1;

/// `GhosttyRenderStateRowCellsData` values.
pub(crate) mod cells_data {
    pub(crate) const STYLE: i32 = 2;
    pub(crate) const GRAPHEMES_UTF8: i32 = 9;
}

/// `GhosttyCursorStyle` values.
pub(crate) mod cursor_style {
    pub(crate) const BAR: i32 = 0;
    pub(crate) const UNDERLINE: i32 = 2;
}

// Each declaration is copied from the pinned header named in the comment, with C types mapped
// as follows: `GhosttyResult` and enums -> `i32`, handles -> `*mut c_void`, `uint16_t`,
// `uint32_t`, `size_t`, `bool` -> `u16`, `u32`, `usize`, `bool`, `const void*` ->
// `*const c_void`, `void*` -> `*mut c_void`, structs by value -> the `#[repr(C)]` types above.
unsafe extern "C" {
    // types.h
    pub(crate) fn ghostty_type_json() -> *const c_char;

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

    // screen.h (`ghostty_cell_get` only checks the bulk decoding in tests)
    #[cfg(test)]
    pub(crate) fn ghostty_cell_get(cell: Cell, data: i32, out: *mut c_void) -> GResult;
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
    pub(crate) fn ghostty_render_state_row_get_multi(
        iterator: RowIterator,
        count: usize,
        keys: *const i32,
        values: *mut *mut c_void,
        out_written: *mut usize,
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
    pub(crate) fn ghostty_render_state_row_cells_select(cells: RowCells, x: u16) -> GResult;
    pub(crate) fn ghostty_render_state_row_cells_get(
        cells: RowCells,
        data: i32,
        out: *mut c_void,
    ) -> GResult;
    pub(crate) fn ghostty_render_state_row_cells_free(cells: RowCells);
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use serde_json::Value;

    use super::*;

    fn manifest() -> Value {
        serde_json::from_str(&crate::ghostty::manifest_json()).expect("the manifest is JSON")
    }

    /// Every struct declared above has the size and field offsets of the linked library.
    #[test]
    fn struct_layouts_match_the_manifest() {
        let manifest = manifest();
        let types = &manifest["types"];
        let check = |name: &str, size: usize, fields: &[(&str, usize)]| {
            let ty = &types[name];
            assert_eq!(ty["size"].as_u64(), Some(size as u64), "size of {name}");
            let declared = ty["fields"].as_object().expect(name);
            assert_eq!(declared.len(), fields.len(), "number of fields of {name}");
            for (field, offset) in fields {
                assert_eq!(
                    declared[*field]["offset"].as_u64(),
                    Some(*offset as u64),
                    "offset of {name}.{field}"
                );
            }
        };
        check(
            "GhosttyGridRef",
            size_of::<GridRef>(),
            &[
                ("node", offset_of!(GridRef, node)),
                ("x", offset_of!(GridRef, x)),
                ("y", offset_of!(GridRef, y)),
            ],
        );
        check(
            "GhosttyPointCoordinate",
            size_of::<PointCoordinate>(),
            &[("x", offset_of!(PointCoordinate, x)), ("y", offset_of!(PointCoordinate, y))],
        );
        check(
            "GhosttyPoint",
            size_of::<Point>(),
            &[("tag", offset_of!(Point, tag)), ("value", offset_of!(Point, value))],
        );
        assert_eq!(
            types["GhosttyPointValue"]["size"].as_u64(),
            Some(size_of::<PointValue>() as u64)
        );
        check(
            "GhosttyColorRgb",
            size_of::<ColorRgb>(),
            &[
                ("r", offset_of!(ColorRgb, r)),
                ("g", offset_of!(ColorRgb, g)),
                ("b", offset_of!(ColorRgb, b)),
            ],
        );
        check(
            "GhosttyStyleColor",
            size_of::<StyleColor>(),
            &[("tag", offset_of!(StyleColor, tag)), ("value", offset_of!(StyleColor, value))],
        );
        check(
            "GhosttyStyle",
            size_of::<Style>(),
            &[
                ("fg_color", offset_of!(Style, fg_color)),
                ("bg_color", offset_of!(Style, bg_color)),
                ("underline_color", offset_of!(Style, underline_color)),
                ("flags", offset_of!(Style, flags)),
                ("reserved", offset_of!(Style, reserved)),
            ],
        );
        check(
            "GhosttyTerminalModeConfig",
            size_of::<ModeConfig>(),
            &[("mode", offset_of!(ModeConfig, mode)), ("value", offset_of!(ModeConfig, value))],
        );
        check(
            "GhosttyBuffer",
            size_of::<Buffer>(),
            &[
                ("ptr", offset_of!(Buffer, ptr)),
                ("cap", offset_of!(Buffer, cap)),
                ("len", offset_of!(Buffer, len)),
            ],
        );
        check(
            "GhosttyString",
            size_of::<GString>(),
            &[("ptr", offset_of!(GString, ptr)), ("len", offset_of!(GString, len))],
        );
        check(
            "GhosttyCellsView",
            size_of::<CellsView>(),
            &[("ptr", offset_of!(CellsView, ptr)), ("len", offset_of!(CellsView, len))],
        );
        check(
            "GhosttyRenderStateOverscan",
            size_of::<Overscan>(),
            &[("above", offset_of!(Overscan, above)), ("below", offset_of!(Overscan, below))],
        );
        check(
            "GhosttyTerminalMemoryUsage",
            size_of::<MemoryUsage>(),
            &[
                ("size", offset_of!(MemoryUsage, size)),
                ("compression_supported", offset_of!(MemoryUsage, compression_supported)),
                ("primary_pages", offset_of!(MemoryUsage, primary_pages)),
                ("primary_virtual_bytes", offset_of!(MemoryUsage, primary_virtual_bytes)),
                ("primary_resident_bytes", offset_of!(MemoryUsage, primary_resident_bytes)),
                ("primary_compressed_pages", offset_of!(MemoryUsage, primary_compressed_pages)),
                ("primary_compressed_bytes", offset_of!(MemoryUsage, primary_compressed_bytes)),
                ("primary_image_bytes", offset_of!(MemoryUsage, primary_image_bytes)),
                ("alternate_pages", offset_of!(MemoryUsage, alternate_pages)),
                ("alternate_virtual_bytes", offset_of!(MemoryUsage, alternate_virtual_bytes)),
                ("alternate_resident_bytes", offset_of!(MemoryUsage, alternate_resident_bytes)),
                ("alternate_compressed_pages", offset_of!(MemoryUsage, alternate_compressed_pages)),
                ("alternate_compressed_bytes", offset_of!(MemoryUsage, alternate_compressed_bytes)),
                ("alternate_image_bytes", offset_of!(MemoryUsage, alternate_image_bytes)),
            ],
        );
        check(
            "GhosttyAllocatorVtable",
            size_of::<AllocatorVtable>(),
            &[
                ("alloc", offset_of!(AllocatorVtable, alloc)),
                ("resize", offset_of!(AllocatorVtable, resize)),
                ("remap", offset_of!(AllocatorVtable, remap)),
                ("free", offset_of!(AllocatorVtable, free)),
                ("reserved", offset_of!(AllocatorVtable, reserved)),
            ],
        );
        check(
            "GhosttyAllocator",
            size_of::<Allocator>(),
            &[("ctx", offset_of!(Allocator, ctx)), ("vtable", offset_of!(Allocator, vtable))],
        );
        for (name, size) in [("GhosttyCell", 8), ("GhosttyRow", 8), ("GhosttyMode", 2)] {
            assert_eq!(types[name]["size"].as_u64(), Some(size), "size of {name}");
        }
        // Every C enum is an `int`.
        for name in
            ["GhosttyResult", "GhosttyTerminalOption", "GhosttyTerminalData", "GhosttyCellData"]
        {
            assert_eq!(types[name]["underlying"].as_str(), Some("i32"), "{name}");
        }
    }

    /// Every enum value declared above is the library's.
    #[test]
    fn enum_values_match_the_manifest() {
        let manifest = manifest();
        let types = &manifest["types"];
        let values: &[(&str, &str, i64)] = &[
            ("GhosttyResult", "SUCCESS", SUCCESS.into()),
            ("GhosttyResult", "OUT_OF_SPACE", OUT_OF_SPACE.into()),
            ("GhosttyResult", "UNSUPPORTED", UNSUPPORTED.into()),
            ("GhosttyPointTag", "ACTIVE", POINT_TAG_ACTIVE.into()),
            ("GhosttyPointTag", "HISTORY", POINT_TAG_HISTORY.into()),
            ("GhosttyStyleColorTag", "PALETTE", STYLE_COLOR_PALETTE.into()),
            ("GhosttyStyleColorTag", "RGB", STYLE_COLOR_RGB.into()),
            ("GhosttySgrUnderline", "SINGLE", underline::SINGLE.into()),
            ("GhosttySgrUnderline", "DOUBLE", underline::DOUBLE.into()),
            ("GhosttySgrUnderline", "CURLY", underline::CURLY.into()),
            ("GhosttySgrUnderline", "DOTTED", underline::DOTTED.into()),
            ("GhosttySgrUnderline", "DASHED", underline::DASHED.into()),
            ("GhosttyTerminalOption", "USERDATA", opt::USERDATA.into()),
            ("GhosttyTerminalOption", "WRITE_PTY", opt::WRITE_PTY.into()),
            ("GhosttyTerminalOption", "XTVERSION", opt::XTVERSION.into()),
            (
                "GhosttyTerminalOption",
                "KITTY_IMAGE_STORAGE_LIMIT",
                opt::KITTY_IMAGE_STORAGE_LIMIT.into(),
            ),
            ("GhosttyTerminalOption", "APC_MAX_BYTES", opt::APC_MAX_BYTES.into()),
            ("GhosttyTerminalOption", "SCROLLBACK_MAX_BYTES", opt::SCROLLBACK_MAX_BYTES.into()),
            ("GhosttyTerminalOption", "TITLE_REPORT", opt::TITLE_REPORT.into()),
            ("GhosttyTerminalOption", "MODE_DEFAULT", opt::MODE_DEFAULT.into()),
            ("GhosttyTerminalOption", "MODE", opt::MODE.into()),
            ("GhosttyTerminalOption", "RESIZE_PULL_SCROLLBACK", opt::RESIZE_PULL_SCROLLBACK.into()),
            ("GhosttyTerminalData", "COLS", data::COLS.into()),
            ("GhosttyTerminalData", "ROWS", data::ROWS.into()),
            ("GhosttyTerminalData", "CURSOR_X", data::CURSOR_X.into()),
            ("GhosttyTerminalData", "CURSOR_Y", data::CURSOR_Y.into()),
            ("GhosttyTerminalData", "CURSOR_PENDING_WRAP", data::CURSOR_PENDING_WRAP.into()),
            ("GhosttyTerminalData", "ACTIVE_SCREEN", data::ACTIVE_SCREEN.into()),
            ("GhosttyTerminalData", "CURSOR_VISIBLE", data::CURSOR_VISIBLE.into()),
            ("GhosttyTerminalData", "KITTY_KEYBOARD_FLAGS", data::KITTY_KEYBOARD_FLAGS.into()),
            ("GhosttyTerminalData", "MOUSE_TRACKING", data::MOUSE_TRACKING.into()),
            ("GhosttyTerminalData", "SCROLLBACK_ROWS", data::SCROLLBACK_ROWS.into()),
            ("GhosttyTerminalData", "MODE", data::MODE.into()),
            ("GhosttyTerminalData", "VT_GROUND", data::VT_GROUND.into()),
            ("GhosttyTerminalData", "MEMORY_USAGE", data::MEMORY_USAGE.into()),
            ("GhosttyTerminalScreen", "ALTERNATE", SCREEN_ALTERNATE.into()),
            ("GhosttyCellData", "CODEPOINT", cell_data::CODEPOINT.into()),
            ("GhosttyCellData", "CONTENT_TAG", cell_data::CONTENT_TAG.into()),
            ("GhosttyCellData", "WIDE", cell_data::WIDE.into()),
            ("GhosttyCellData", "HAS_STYLING", cell_data::HAS_STYLING.into()),
            ("GhosttyCellData", "COLOR_PALETTE", cell_data::COLOR_PALETTE.into()),
            ("GhosttyCellData", "COLOR_RGB", cell_data::COLOR_RGB.into()),
            ("GhosttyRowData", "WRAP", ROW_DATA_WRAP.into()),
            ("GhosttyRenderStateData", "DIRTY", render_data::DIRTY.into()),
            ("GhosttyRenderStateData", "ROW_ITERATOR", render_data::ROW_ITERATOR.into()),
            (
                "GhosttyRenderStateData",
                "CURSOR_VISUAL_STYLE",
                render_data::CURSOR_VISUAL_STYLE.into(),
            ),
            ("GhosttyRenderStateData", "CURSOR_BLINKING", render_data::CURSOR_BLINKING.into()),
            ("GhosttyRenderStateOption", "DIRTY", render_opt::DIRTY.into()),
            ("GhosttyRenderStateOption", "OVERSCAN", render_opt::OVERSCAN.into()),
            ("GhosttyRenderStateDirty", "FALSE", RENDER_STATE_DIRTY_FALSE.into()),
            ("GhosttyRenderStateDirty", "FULL", RENDER_STATE_DIRTY_FULL.into()),
            ("GhosttyRenderStateRowData", "DIRTY", row_data::DIRTY.into()),
            ("GhosttyRenderStateRowData", "RAW", row_data::RAW.into()),
            ("GhosttyRenderStateRowData", "CELLS", row_data::CELLS.into()),
            ("GhosttyRenderStateRowData", "CELLS_RAW", row_data::CELLS_RAW.into()),
            ("GhosttyRenderStateRowData", "VIEWPORT_Y", row_data::VIEWPORT_Y.into()),
            ("GhosttyRenderStateRowOption", "DIRTY", ROW_OPT_DIRTY.into()),
            ("GhosttyRenderStateRowCellsData", "STYLE", cells_data::STYLE.into()),
            ("GhosttyRenderStateRowCellsData", "GRAPHEMES_UTF8", cells_data::GRAPHEMES_UTF8.into()),
            ("GhosttyCursorStyle", "BAR", cursor_style::BAR.into()),
            ("GhosttyCursorStyle", "UNDERLINE", cursor_style::UNDERLINE.into()),
        ];
        for (ty, name, value) in values {
            assert_eq!(types[*ty]["values"][*name].as_i64(), Some(*value), "{ty}::{name}");
        }
    }

    /// The style flag bits and the underline field are the library's.
    #[test]
    fn style_flags_match_the_manifest() {
        let manifest = manifest();
        let bits = &manifest["types"]["GhosttyStyleFlags"]["bits"];
        let bit = |name: &str| (bits[name]["lsb"].as_u64(), bits[name]["width"].as_u64());
        for (name, flag) in [
            ("bold", style_flag::BOLD),
            ("italic", style_flag::ITALIC),
            ("faint", style_flag::FAINT),
            ("inverse", style_flag::INVERSE),
            ("invisible", style_flag::INVISIBLE),
            ("strikethrough", style_flag::STRIKETHROUGH),
        ] {
            assert_eq!(bit(name), (Some(u64::from(flag.trailing_zeros())), Some(1)), "{name}");
        }
        assert_eq!(
            bit("underline"),
            (
                Some(u64::from(style_flag::UNDERLINE_SHIFT)),
                Some(u64::from(
                    (style_flag::UNDERLINE_MASK >> style_flag::UNDERLINE_SHIFT).count_ones()
                ))
            )
        );
    }
}
