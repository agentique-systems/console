//! The notebook surface: one pane that shows a surface's document (spec §3.1, §3.2, §3.4,
//! §3.5, §5.4, §7.4, §7.6, §8.2).
//!
//! | Part | What it is |
//! |---|---|
//! | [`NotebookModel`] | the document, live screens and fetched lines of one pane, and what to ask the daemon next; no GPUI |
//! | [`NotebookPane`] | the GPUI view: pane header, cells with their chrome and output, live screens, full-screen programs |
//! | [`pane_header`], [`kernel_label`], [`local_time`] | the words the pane shows about its surface and kernel |
//!
//! The pane is a projection (spec §2.2): it holds the document as the daemon sent it, and only
//! the window's own state besides (which cells are collapsed, scroll position, caches).
//! Closing it ends nothing (spec §3.10).

mod model;
mod pane;
mod text;

pub use model::{CellView, EXPANDED_LINES, FETCH_LINES, LiveScreen, NotebookModel, OutputView};
pub use pane::{NotebookPane, PaneText, live_screen_id, output_id, pane_id};
pub use text::{
    LIVE_TITLE_MAX_COLS, NO_SURFACE, PANE_CWD_MAX_COLS, TITLE_MAX_COLS, kernel_label, local_time,
    pane_header,
};
