//! The notebook surface: one pane that shows a surface's document (spec §3.1, §3.2, §3.4,
//! §3.5, §5.4, §7.4, §7.6, §8.2).
//!
//! | Part | What it is |
//! |---|---|
//! | [`NotebookModel`] | the pane's document view (`console-document-view`: replica, line cache, wrapping, height index, viewport, collapse), live screens, and what to ask the daemon next; no GPUI |
//! | [`NotebookPane`] | the GPUI view: pane header with its buttons ([`PaneAction`]), the visible cells with their chrome and output rows, live screens, full-screen programs, the input editor, and where the keyboard focus goes |
//! | [`pane_header`], [`kernel_label`], [`editor_prompt`], [`local_time`] | the words the pane shows about its surface and kernel |
//!
//! The pane is a projection (spec §2.2): it holds the document as the daemon sent it, and only
//! the window's own state besides (which cells are collapsed, scroll position, caches).
//! Closing it ends nothing (spec §3.10).

mod model;
mod pane;
mod text;

pub use model::{
    CellView, FrameCell, Geometry, LiveScreen, MAX_FETCH_RETRIES, NotebookModel, PaneFrame,
    UNITS_PER_PX, px_of, units,
};
pub use pane::{
    DRAFT_SAVE_DELAY, FETCH_RETRY_DELAY, NotebookPane, PaneAction, PaneChrome, PaneEvent, PaneText,
    cell_id, editor_request_id, editor_request_tag, live_screen_id, output_id, pane_action_id,
    pane_id, pane_node_id,
};
pub use text::{
    LIVE_TITLE_MAX_COLS, NO_SURFACE, PANE_CWD_MAX_COLS, TITLE_MAX_COLS, editor_prompt,
    kernel_label, kernel_name, local_time, pane_header,
};
