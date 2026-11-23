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
//! | [`RunCell`], [`EditCell`], [`FocusPreviousCell`], [`InsertMarkdownBelow`], [`MoveCellUp`], [`CompareRuns`], … | the commands on the current cell: run again, edit in place, insert, move, delete, run history, compare runs (spec §3.6, §3.7, F-024, F-025, F-027) |
//! | [`history_rows`], [`RunText`], [`compare`], [`Comparison`] | a cell's run history and the comparison of two runs, without GPUI |
//! | [`RunAll`], [`RunFromHere`], [`RunSelection`], [`SelectCell`], [`PinRun`], [`BookmarkRun`]; [`batch_cells`], [`BatchWatch`], [`export_cells`] | runbooks in the pane: run batches with their confirmation and where they stopped, the selection, run marks, export (spec §3.4, §3.6, §3.7, F-026) |
//!
//! The pane is a projection (spec §2.2): it holds the document as the daemon sent it, and only
//! the window's own state besides (which cells are collapsed, scroll position, caches).
//! Closing it ends nothing (spec §3.10).

mod commands;
mod drop;
mod find;
mod links;
mod model;
mod pacing;
mod pane;
mod runbook;
mod runs;
mod text;

pub use commands::{BookmarkRun, PinRun, RunAll, RunFromHere, RunSelection, SelectCell};
pub use commands::{
    COPY_MAX_BYTES, COPY_PAGE_LINES, CancelCellRun, ClearCellOutput, CloseComparison, CompareRuns,
    CopyLastCommand, CopyLastOutput, DeleteCell, EditCell, FocusEditor, FocusNextCell,
    FocusPreviousCell, FocusRunningProgram, GoToCellEnd, GoToCellStart, GoToNotebookEnd,
    GoToNotebookStart, InsertCommandAbove, InsertCommandBelow, InsertMarkdownAbove,
    InsertMarkdownBelow, InterruptRun, MoveCellDown, MoveCellUp, OutputCopy, RunCell, RunLastAgain,
    SendEscape, SendNextKey, ShowRunHistory, ToggleLastOutput,
};
pub use runbook::{
    BatchOutcome, BatchWatch, RunBatch, any_imported, batch_cells, bookmarked_runs, export_cells,
};

pub use find::{
    CloseFind, FIELD_KEYS, FIELD_MIN_WIDTH, FIND_CONTEXT, FIND_DEBOUNCE, FIND_RETRY, FindInCell,
    FindNext, FindPrevious, HIGHLIGHT_SCAN_BYTES, OpenFind, PANE_CONTEXT, PANE_KEYS,
    ToggleFindCase, find_id, highlight, init as init_find, line_matches, mark_current, query_of,
    status_text,
};
pub use model::{
    CellView, FrameCell, Geometry, LiveScreen, MAX_FETCH_RETRIES, MatchPlace, NotebookModel,
    PaneFrame, REVEAL_CONTEXT_ROWS, RecognitionStep, UNITS_PER_PX, px_of, units,
};
pub use pane::{
    DRAFT_SAVE_DELAY, FETCH_RETRY_DELAY, NotebookPane, PaneAction, PaneChrome, PaneEvent, PaneText,
    TYPING_TEXT, cell_editor_id, cell_id, editor_request_id, editor_request_tag, history_row_id,
    live_screen_id, markdown_id, markdown_link_id, markdown_row_id, output_id, pane_action_id,
    pane_id, pane_node_id,
};
pub use runs::{
    COMPARE_PAGE_LINES, Compared, Comparison, HISTORY_ROWS, HistoryRow, RunText, compare,
    compare_pair, history_row, history_rows, run_title, summary, unified_rows,
};
pub use text::{
    LIVE_TITLE_MAX_COLS, NO_SURFACE, PANE_CWD_MAX_COLS, TITLE_MAX_COLS, editor_prompt,
    kernel_label, kernel_name, local_time, pane_header,
};
