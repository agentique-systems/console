//! The notebook surface: one pane that shows a surface's document (spec §3.1, §3.2, §3.4,
//! §3.5, §5.4, §7.4, §7.6, §8.2).
//!
//! | Part | What it is |
//! |---|---|
//! | [`NotebookModel`] | the pane's document view (`console-document-view`: replica, line cache, wrapping, height index, viewport, collapse), live screens, and what to ask the daemon next; no GPUI |
//! | [`NotebookPane`] | the GPUI view: pane header with its buttons ([`PaneAction`]), the visible cells with their chrome and output rows, live screens, full-screen programs, the input editor, and where the keyboard focus goes |
//! | [`pane_header`], [`kernel_label`], [`editor_prompt`], [`local_time`] | the words the pane shows about its surface and kernel |
//! | [`OpenFind`], [`FindInCell`], [`FindNext`], [`FindPrevious`], [`CloseFind`], [`highlight`] | find in the pane's output (spec §3.8, F-019), output no client has loaded included |
//! | [`SendEscape`], [`SendNextKey`], [`RunLastAgain`], [`CopyLastOutput`], [`GoToCellStart`], … | the pane's commands for the command palette (spec §3.4, §3.5, §8.2, §8.3, F-018) |
//!
//! The pane is a projection (spec §2.2): it holds the document as the daemon sent it, and only
//! the window's own state besides (which cells are collapsed, scroll position, caches).
//! Closing it ends nothing (spec §3.10).

mod commands;
mod find;
mod model;
mod pane;
mod text;

pub use commands::{
    COPY_MAX_BYTES, COPY_PAGE_LINES, CopyLastCommand, CopyLastOutput, FocusEditor,
    FocusRunningProgram, GoToCellEnd, GoToCellStart, GoToNotebookEnd, GoToNotebookStart,
    InterruptRun, OutputCopy, RunLastAgain, SendEscape, SendNextKey, ToggleLastOutput,
};

pub use find::{
    CloseFind, FIELD_KEYS, FIELD_MIN_WIDTH, FIND_CONTEXT, FIND_DEBOUNCE, FIND_RETRY, FindInCell,
    FindNext, FindPrevious, HIGHLIGHT_SCAN_BYTES, OpenFind, PANE_CONTEXT, PANE_KEYS,
    ToggleFindCase, find_id, highlight, init as init_find, line_matches, mark_current, query_of,
    status_text,
};
pub use model::{
    CellView, FrameCell, Geometry, LiveScreen, MAX_FETCH_RETRIES, MatchPlace, NotebookModel,
    PaneFrame, REVEAL_CONTEXT_ROWS, UNITS_PER_PX, px_of, units,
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
