//! Terminal regions: painting a grid of cells with GPUI (spec §7.2, §5.5 item 1, §5.7, §8.1
//! item 1).
//!
//! A terminal region is painted from a [`GridSnapshot`]: plain data with rows of text, style
//! runs and a cursor. The daemon owns the terminal state; the snapshot is what reaches the
//! GUI through the protocol and the presentation models, and this module never sees a PTY or
//! a VT-library type (spec §7.1, §12).
//!
//! # Pipeline
//!
//! ```text
//! GridSnapshot ── batch_row ──▶ merged text runs + background rectangles   (pure)
//!              ── GridCache ──▶ shaped lines per row, reused while the row is unchanged
//!              ── TerminalGrid ▶ quads and glyphs in the GPUI scene, visible rows only
//! ```
//!
//! * [`clusters`] assigns every grapheme cluster of a row its column; a wide cluster takes two.
//! * [`batch_row`] merges cells into text runs and background rectangles.
//! * [`resolve_color`] and [`resolve_colors`] turn cell colours into theme colours.
//! * [`CellMetrics`] and [`grid_size_for`] relate pixels to cells.
//! * [`terminal_grid`] is the element.
//!
//! # Use in a view's `render`
//!
//! ```text
//! let font = default_terminal_font(cx);
//! let metrics = CellMetrics::measure(&font, px(13.), window);
//! let (cols, rows) = grid_size_for(pane_size, &metrics); // report this size to the daemon
//! terminal_grid(snapshot, theme, GridOptions {
//!     id: "pane-1.screen".into(),
//!     label: "Terminal output".into(),
//!     font, font_size: px(13.), metrics, first_row: 0,
//!     cache: self.grid_cache.clone(),
//! })
//! ```

mod batch;
mod element;
mod metrics;
mod snapshot;
mod theme;

pub use batch::{
    BackgroundPaint, GridCluster, PaintRun, Placement, RowMismatch, TextPaint, batch_row,
    cluster_cells, clusters,
};
pub use element::{GridCache, GridOptions, GridPrepaint, GridStats, TerminalGrid, terminal_grid};
pub use metrics::{
    CellMetrics, DEFAULT_EMOJI_FAMILY, DEFAULT_FONT_FAMILIES, default_terminal_font, grid_size_for,
    pick_family, terminal_font,
};
pub use snapshot::{
    CellAttrs, CellColor, CursorShape, GridCursor, GridRow, GridSnapshot, REGION_TEXT_MAX_BYTES,
    REGION_TEXT_MAX_ROWS, REGION_TEXT_TRUNCATED, StyleRun, region_text,
};
pub use theme::{ResolvedColors, TerminalTheme, resolve_color, resolve_colors};
