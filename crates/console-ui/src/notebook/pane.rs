//! The notebook pane: one surface's cells, their output, live screens, and full-screen
//! programs (spec §3.1, §3.2, §3.4, §3.5, §5.4, §7.6, §8.2, §8.5).
//!
//! [`NotebookPane`] draws what its [`NotebookModel`] holds and sends what the model asks for. It
//! owns no process and nothing of the daemon's: dropping it ends nothing (spec §3.10).
//!
//! ```text
//! ┌ pane header: title · kernel · directory ─────────────────────────────┐
//! │ the visible cells, at the offsets the      │ or, while a program uses │
//! │ height index gives (virtualised, §8.2):    │ the alternate screen:    │
//! │   command cell: header, output rows, live  │ its screen, filling the  │
//! │   output / system cell: heading, rows      │ pane (§5.4)              │
//! └──────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! * **Only what is visible is built** (spec §8.2 "Virtualization"): the cells the viewport
//!   shows, plus a margin, and inside a tall cell only its visible output rows.
//! * **Finished output** is painted on the terminal grid in the terminal font, wrapped at the
//!   pane's width (spec §3.8). Each stretch of output rows is one accessibility node
//!   (`console.cell.<id>.output.<n>`, spec §8.5) whose value is the text of all its rows in the
//!   frame (the visible ones and a viewport's margin), rebuilt every frame, bounded to 500 rows
//!   and 64 KiB ([`region_text`](crate::terminal::region_text)). A row whose line is not
//!   fetched yet is blank until it arrives; a fetch that came back empty or failed is asked
//!   again after [`FETCH_RETRY_DELAY`] ([`MAX_FETCH_RETRIES`](super::MAX_FETCH_RETRIES) times
//!   at one size), so a finished run's output is not left blank.
//! * **A live screen** is painted at the terminal's size (spec §7.6): in a narrower pane it is
//!   clipped, in a wider one it is letterboxed, and its box shows how large the terminal is.
//! * **The terminal size this pane wants** follows from the pane's size and the terminal font
//!   ([`NotebookPane::terminal_size`]). The pane claims the size authority on the first
//!   keystroke into its live cell after the cell or its window got the focus, never on the
//!   focus alone (spec §7.6, `crate::workbench::windows::SizeClaim`).
//! * **Another window typing** (spec §4.6): while another window (another client) typed into
//!   the pane's kernel session in the last 10 s, the pane header says so ([`TYPING_TEXT`]),
//!   announced politely once each time it appears.
//! * **Rich output** (spec §9.1–§9.5; [`crate::rich`]): below a cell's output and live screen
//!   are the typed output items of the run it shows (tables, images, Markdown, text, error
//!   items) and, for a finished run whose whole output is JSON, CSV/TSV, or Markdown, a switch to
//!   its rendered view. Their contents are fetched once in view and read, decoded, sorted, and
//!   recognized off the window's thread ([`crate::rich::Job`]); only their rows in view are
//!   built. Find also searches the items' fallback texts ([`crate::rich::find`]).
//!
//! # The input editor and the keyboard focus (spec §3.3, §3.5, §8.3)
//!
//! Below the cells is the input editor ([`InputEditor`]) with the kernel and directory as its
//! prompt. What it submits becomes a command cell (`submit_command`; the daemon queues it while
//! a run is in progress), Ctrl+C in it while it is empty interrupts the running cell, its Tab
//! and history keys ask the daemon, and its text is saved as the pane's draft
//! ([`DRAFT_SAVE_DELAY`] after the last change) and restored when the pane is placed again.
//!
//! The screen of the running run is wrapped in the live cell's key capture ([`LiveInput`]):
//! everything typed there goes to the program as input events, Ctrl+C included.
//!
//! * The window gives the editor of its focused pane the keyboard focus.
//! * A run that starts in the pane that has the focus takes it (its live region; the capture is
//!   in place as soon as its screen arrives). A run that starts in another pane takes nothing.
//! * Escape in the live cell gives it back to the editor (a second Escape at once goes to the
//!   program); when the run ends, the editor gets it back too.
//! * A click on either moves the focus there.
//!
//! # The window feeds the pane
//!
//! A window shows several panes over one connection. The window's root view receives what the
//! connection says and hands each pane what concerns it ([`NotebookPane::connection_opened`],
//! [`NotebookPane::daemon_event`], [`NotebookPane::place`]); the pane sends its requests on the
//! connection's queue. Answers to the editor's completion and history requests are found again
//! by their ids, which carry the pane's [`tag`](NotebookPane::tag) in their upper 32 bits
//! ([`editor_request_id`]). The pane header's buttons ([`PaneAction`]) are the window's to carry
//! out: the pane emits them ([`PaneEvent`]).

use std::cell::Cell as StdCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_client::find::{Direction, Find, FindStatus};
use console_document_view::DiffLimits;
use console_document_view::OutputRow;
use console_domain::completion::{Completions, KernelCompletion};
use console_domain::document::{CellKind, CommandCell, Document, NewCell, SystemNotice};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::HistoryQuery;
use console_domain::ids::{CellId, DocumentId, ItemId, KernelSessionId, PaneId, RunId, SurfaceId};
use console_domain::kernel::TerminalSize;
use console_domain::limits::MAX_BATCH_CELLS;
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::run::{Run, RunMarks, RunStatus};
use console_domain::screen::ScreenModes;
use console_domain::search::{SearchMatch, SearchPage, SearchQuery, SearchScope};
use console_domain::time::Timestamp;
use console_protocol::client::ResolvedLink;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, Div, Entity, EventEmitter,
    ExternalPaths, FocusHandle, Focusable, Font, FontWeight, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, PromptLevel, Render, RenderImage, Role, ScrollEvent,
    SharedString, Size, Stateful, Subscription, Task, WeakEntity, Window, canvas, div, point,
    prelude::*, px, rgb, size,
};

use super::drop::{self as file_drop, DropPlan, PendingDrop};
use super::links::{self, LinkClick};

/// Which part of which logical line an output row shows.
type RowText = (Arc<console_text::Line>, console_text::RowSpan);

use super::commands::{
    BookmarkRun, COPY_MAX_BYTES, CancelCellRun, ClearCellOutput, CloseComparison, CompareRuns,
    CopyLastCommand, CopyLastOutput, DeleteCell, EditCell, FocusEditor, FocusNextCell,
    FocusPreviousCell, FocusRunningProgram, GoToCellEnd, GoToCellStart, GoToNotebookEnd,
    GoToNotebookStart, InsertCommandAbove, InsertCommandBelow, InsertMarkdownAbove,
    InsertMarkdownBelow, InterruptRun, MoveCellDown, MoveCellUp, OutputCopy, PinRun, RunAll,
    RunCell, RunFromHere, RunLastAgain, RunSelection, SelectCell, SendEscape, SendNextKey,
    ShowRunHistory, ToggleLastOutput,
};
use super::find::{
    self, CloseFind, FindBar, FindInCell, FindNext, FindPrevious, OpenFind, ToggleFindCase,
};
use super::model::{
    CellView, FrameCell, Geometry, LiveScreen, MatchPlace, NotebookModel, RecognitionStep, px_of,
    units,
};
use super::pacing::{Pacing, Redraw};
use super::runbook::{BATCH_GRACE, BatchOutcome, BatchWatch, RunBatch, any_imported, batch_cells};
use super::runs::{
    Comparison, RunText, compare, compare_pair, history_rows, run_title, summary, unified_rows,
};
use super::text::{LIVE_TITLE_MAX_COLS, editor_prompt, local_time, pane_header};
use crate::cell::{
    CellAction, CellTheme, CommandHeaderModel, HeaderExtras, Notice, NoticeModel, cell_notice,
    collapsed_notice, command_header_focusable, command_header_from, display_cwd,
    header_content_with, notice_content,
};
use crate::clipboard::bar::ClipboardBar;
use crate::daemon::{DaemonEvent, DaemonRequest, Placement, RequestKind, display_line};
use crate::editor::{
    Cancel, EditorEvent, HistoryPage, InputEditor, MoveTextEnd, MoveTextStart, Prompt,
};
use crate::keys::{GridGeometry, LiveInput, LiveInputEvent};
use crate::markdown::{self, LinkAction, Rendered, RowKind};
use crate::rich::find::{ItemSearch, Stop};
use crate::rich::store::{MAX_COPY_BYTES, Outcome, Work};
use crate::rich::{Block, ItemPainter, RichAction, RichGlobal, RichHandler, TableKey};
use crate::terminal::{
    CellAttrs, CellMetrics, GridCache, GridOptions, GridRow, GridSnapshot, StyleRun, TerminalTheme,
    default_terminal_font, grid_size_for, screen_snapshot, terminal_grid, wrapped_row,
};
use crate::workbench::BatchKind;
use crate::workbench::windows::{SizeClaim, Typing, is_typing};

/// Stable identifiers of the pane's elements: GPUI element id, external accessibility id (UI
/// Automation `AutomationId`, spec §8.5) and debug selector for headless tests.
///
/// They are the same in every pane: a window with several panes is searched pane by pane,
/// starting from the pane's own node ([`pane_node_id`]).
pub mod pane_id {
    /// The pane, before it is placed (once placed: [`super::pane_node_id`]).
    pub const PANE: &str = "console.pane";
    /// The pane header: surface, kernel, directory.
    pub const HEADER: &str = "console.pane.header";
    /// The region of the cells.
    pub const CELLS: &str = "console.pane.cells";
    /// The region a full-screen program fills (spec §5.4).
    pub const FULL_SCREEN: &str = "console.pane.full-screen";
    /// The text shown while there are no cells to show.
    pub const EMPTY: &str = "console.pane.empty";
    /// The comparison of two runs, in place of the cells (spec §3.6 "Compare runs").
    pub const COMPARE: &str = "console.pane.compare";
    /// What the comparison says about itself: the counts, and what was not compared.
    pub const COMPARE_SUMMARY: &str = "console.pane.compare.summary";
    /// The first run's lines shown, side by side.
    pub const COMPARE_OLD: &str = "console.pane.compare.old";
    /// The second run's lines shown, side by side.
    pub const COMPARE_NEW: &str = "console.pane.compare.new";
    /// The diff's lines shown.
    pub const COMPARE_DIFF: &str = "console.pane.compare.diff";
    /// The comparison's buttons: side by side, diff, previous and next page, close.
    pub const COMPARE_SIDE_BY_SIDE: &str = "console.pane.compare.side-by-side";
    /// The diff view's button.
    pub const COMPARE_UNIFIED: &str = "console.pane.compare.unified";
    /// The previous page's button.
    pub const COMPARE_UP: &str = "console.pane.compare.previous-page";
    /// The next page's button.
    pub const COMPARE_DOWN: &str = "console.pane.compare.next-page";
    /// The button that closes the comparison.
    pub const COMPARE_CLOSE: &str = "console.pane.compare.close";
    /// The region of the input editor, below the cells.
    pub const EDITOR: &str = "console.pane.editor";
    /// The "another window is typing" indicator in the pane header (spec §4.6).
    pub const TYPING: &str = "console.pane.typing";
}

/// What the pane header says while another window types into its kernel session (spec §4.6);
/// also its accessible name.
pub const TYPING_TEXT: &str = "Another window is typing";

/// The "another window is typing" indicator: a status, announced politely in the frame it
/// appears (spec §4.6, §8.5).
fn typing_element(text: &'static str, announce: bool) -> AnyElement {
    let element = div()
        .id(pane_id::TYPING)
        .accessibility_id(pane_id::TYPING)
        .debug_selector(|| pane_id::TYPING.to_owned())
        .role(Role::Status)
        .aria_label(text)
        .flex_none()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(rgb(color::TYPING))
        .text_xs()
        .text_color(rgb(color::TYPING))
        .child(text);
    if announce {
        element
            .a11y_synthetic_children(|subtree| {
                subtree.parent_node().set_live(gpui::accesskit::Live::Polite);
            })
            .into_any_element()
    } else {
        element.into_any_element()
    }
}

/// The wall clock as the daemon's times count it (one machine, one clock).
fn now_timestamp() -> Timestamp {
    Timestamp(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
    )
}

/// The shortest time between two announcements of error items *(tunable)*: a flood of errors
/// does not flood a screen reader.
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(1);

/// The bit of a search request's own id that names the search of the items' fallback texts
/// (`crate::rich::find`); the bits below it are the find's generation.
const ITEM_SEARCH: u64 = 1 << 31;

/// How long after the last change the pane's state (the input editor's text as its draft, the
/// scroll position) is saved *(tunable)*.
pub const DRAFT_SAVE_DELAY: Duration = Duration::from_millis(500);

/// How long a pane waits before it asks again for output lines whose fetch failed or came back
/// empty *(tunable)*; see [`MAX_FETCH_RETRIES`](super::MAX_FETCH_RETRIES).
pub const FETCH_RETRY_DELAY: Duration = Duration::from_millis(500);

/// The id of a placed pane's own node: its element id, accessibility id, and debug selector.
#[must_use]
pub fn pane_node_id(pane: PaneId) -> String {
    format!("console.pane.{pane}")
}

/// The id of a pane header's button for `action`.
#[must_use]
pub fn pane_action_id(pane: PaneId, action: PaneAction) -> String {
    format!("console.pane.{pane}.{}", action.slug())
}

/// The id an editor request of the pane tagged `tag` carries on the connection: the tag in the
/// upper 32 bits, the editor's own id in the lower ones. The window finds the pane again by
/// [`editor_request_tag`].
#[must_use]
pub fn editor_request_id(tag: u32, id: u64) -> u64 {
    (u64::from(tag) << 32) | (id & u64::from(u32::MAX))
}

/// The tag of the pane an editor request id belongs to ([`editor_request_id`]).
#[must_use]
pub fn editor_request_tag(id: u64) -> u32 {
    u32::try_from(id >> 32).unwrap_or(u32::MAX)
}

/// What the buttons of a pane header ask the window to do (spec §3.9, §3.10). The window
/// carries them out, with the confirmations §3.10 asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaneAction {
    /// A new notebook to the right of this pane (spec §3.9 "split").
    SplitRight,
    /// A new notebook below this pane.
    SplitDown,
    /// Show this pane alone in the view, or all panes again.
    ToggleMaximize,
    /// Close the pane (spec §3.10 "Close pane"): the surface may become unplaced; nothing ends.
    Close,
    /// Restart the surface's kernel (spec §3.10 "Restart kernel").
    RestartKernel,
    /// End the surface's kernel (spec §3.10 "End kernel").
    EndKernel,
    /// Delete the notebook with its document and history (spec §3.10 "Delete surface").
    Delete,
    /// Show the notebook in another view of the workspace as well (spec §3.9 "move a surface
    /// to another … view"; closing it here afterwards moves it).
    ShowInView,
    /// The notebook's other actions, in a menu.
    Menu,
}

impl PaneAction {
    /// The button's text and accessible name.
    #[must_use]
    pub fn label(self, maximized: bool) -> &'static str {
        match self {
            Self::SplitRight => "Split right",
            Self::SplitDown => "Split down",
            Self::ToggleMaximize if maximized => "Restore",
            Self::ToggleMaximize => "Maximize",
            Self::Close => "Close pane",
            Self::RestartKernel => "Restart kernel",
            Self::EndKernel => "End kernel",
            Self::Delete => "Delete notebook",
            Self::ShowInView => "Show in another view",
            Self::Menu => "Notebook actions",
        }
    }

    /// The button's short text; its accessible name is [`Self::label`].
    #[must_use]
    pub fn face(self, maximized: bool) -> &'static str {
        match self {
            Self::SplitRight => "Split →",
            Self::SplitDown => "Split ↓",
            Self::ToggleMaximize if maximized => "Restore",
            Self::ToggleMaximize => "Maximize",
            Self::Close => "Close",
            Self::RestartKernel => "Restart",
            Self::EndKernel => "End",
            Self::Delete => "Delete",
            Self::ShowInView => "Show in…",
            Self::Menu => "⋯",
        }
    }

    /// The last part of the button's id ([`pane_action_id`]).
    #[must_use]
    pub fn slug(self) -> &'static str {
        match self {
            Self::SplitRight => "split-right",
            Self::SplitDown => "split-down",
            Self::ToggleMaximize => "maximize",
            Self::Close => "close",
            Self::RestartKernel => "restart-kernel",
            Self::EndKernel => "end-kernel",
            Self::Delete => "delete",
            Self::ShowInView => "show-in-view",
            Self::Menu => "menu",
        }
    }
}

/// What the window tells a pane about its place in the view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneChrome {
    /// The header's buttons, in order.
    pub actions: Vec<PaneAction>,
    /// The pane is the view's focused pane: its frame is marked.
    pub focused: bool,
    /// The pane fills the view alone (maximized).
    pub maximized: bool,
}

/// What a pane tells the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneEvent {
    /// A header button was pressed.
    Action(PaneAction),
    /// Something to say in a notice: what a command of the pane did (copied, or could not).
    Notice(String),
    /// Run all, from here, or the selection: the window lists the commands and asks first
    /// (spec §3.6, §12.2); nothing runs without that.
    RunBatch(RunBatch),
}

/// The id of the live screen of `run`.
#[must_use]
pub fn live_screen_id(run: RunId) -> String {
    format!("console.run.{run}.screen")
}

/// The id of the `part`-th stretch of output rows of `cell` in a frame: `0` is the first, and
/// the tail of collapsed output follows its head.
#[must_use]
pub fn output_id(cell: CellId, part: usize) -> String {
    format!("console.cell.{cell}.output.{part}")
}

/// The id of the column one cell is drawn in.
#[must_use]
pub fn cell_id(cell: CellId) -> String {
    format!("console.cell.{cell}")
}

/// The id of a Markdown cell's box: it takes the keyboard focus, and its name starts with
/// "note:" (spec §3.7, §8.5).
#[must_use]
pub fn markdown_id(cell: CellId) -> String {
    format!("console.cell.{cell}.markdown")
}

/// The id of row `row` of a rendered Markdown cell.
#[must_use]
pub fn markdown_row_id(cell: CellId, row: usize) -> String {
    format!("console.cell.{cell}.markdown.{row}")
}

/// The id of the part of link `link` of a rendered Markdown cell that is span `span` of row
/// `row` (a link may wrap over two rows).
#[must_use]
pub fn markdown_link_id(cell: CellId, link: usize, row: usize, span: usize) -> String {
    format!("console.cell.{cell}.link.{link}.{row}.{span}")
}

/// The target of a link, shown while the pointer is over it (spec §12.2).
struct LinkTip(SharedString);

impl Render for LinkTip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_1()
            .bg(rgb(color::LETTERBOX))
            .text_color(rgb(color::BUTTON_TEXT))
            .text_xs()
            .child(self.0.clone())
    }
}

/// The id of the region of a cell's in-place editor.
#[must_use]
pub fn cell_editor_id(cell: CellId) -> String {
    format!("console.cell.{cell}.editor")
}

/// The id of the row of `run` in its cell's run history (spec §3.6).
#[must_use]
pub fn history_row_id(cell: CellId, run: RunId) -> String {
    format!("console.cell.{cell}.run.{run}")
}

/// Font size of output and live screens, in logical pixels.
const TERMINAL_FONT_SIZE: f32 = 13.;
/// Padding around the cells and around a full-screen program, in logical pixels.
const BODY_PADDING: f32 = 8.;
/// Space above each cell, in logical pixels.
const CELL_GAP: f32 = 8.;
/// Space between a cell's header and its output, in logical pixels.
const HEADER_GAP: f32 = 4.;
/// What a header's frame adds to its rows: borders and padding (`cell::header`), in logical
/// pixels.
const HEADER_FRAME: f32 = 14.;
/// How far beyond the viewport cells are built, in viewport heights (spec §8.2).
const OVERDRAW_VIEWPORTS: u64 = 1;
/// The narrowest the pane header's title gets before the header's buttons wrap below it, in
/// logical pixels.
const HEADER_MIN_WIDTH: f32 = 96.;

/// Colours of the pane that are not the cells' (the shell's palette, `root.rs`).
mod color {
    pub const BORDER: u32 = 0x45475a;
    /// The frame of the focused pane when the view has several, and of a focused button. (The
    /// keyboard focus itself is the other cue: the caret is in that pane.)
    pub const FOCUSED: u32 = 0x89b4fa;
    /// Behind a live screen that is narrower than its region: the letterbox.
    pub const LETTERBOX: u32 = 0x11111b;
    pub const MUTED: u32 = 0xa6adc8;
    pub const BUTTON_TEXT: u32 = 0xcdd6f4;
    /// Behind a line only the second run of a comparison has (its mark says so too).
    pub const ADDED: u32 = 0x1e3a2a;
    /// Behind a line only the first run of a comparison has.
    pub const REMOVED: u32 = 0x3a1e24;
    /// A link in a Markdown cell (it is underlined too).
    pub const LINK: u32 = 0x89b4fa;
    /// A heading in a Markdown cell (it is bold too).
    pub const HEADING: u32 = 0xf5c2e7;
    /// Behind the run a cell shows, in its run history (it says "shown" too).
    pub const SHOWN_RUN: u32 = 0x313244;
    /// Behind the focused row of a run history.
    pub const FOCUSED_ROW: u32 = 0x45475a;
    /// The "another window is typing" indicator (it says so in words too).
    pub const TYPING: u32 = 0xf9e2af;
}

/// What the last frame of the pane showed, for tests and diagnostics: the same strings a
/// screen reader is given.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneText {
    /// The pane header.
    pub header: String,
    /// The accessible label of the header or heading of every cell that was built, in
    /// document order.
    pub cells: Vec<String>,
    /// The run whose program filled the pane.
    pub full_screen: Option<RunId>,
    /// The text shown instead of cells, if any.
    pub empty: Option<String>,
    /// The "another window is typing" indicator, while it shows (spec §4.6).
    pub typing: Option<String>,
}

/// What the live cell's capture was last told about the screen it wraps.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LiveSetup {
    run: RunId,
    grid: GridGeometry,
    cursor: Option<(u16, u16)>,
    modes: ScreenModes,
    alternate: bool,
}

/// The pane's state as the daemon keeps it (spec §2.1 "Pane", §3.3 "The draft is per pane and
/// persisted with the pane", §8.2): the draft, the scroll anchor, follow mode.
#[derive(Debug, Default)]
struct Draft {
    /// The editor's text changed since it was last saved.
    dirty: bool,
    /// The user scrolled since the scroll position was last saved.
    scroll_dirty: bool,
    /// Counts scheduled saves; a save runs only if it is the latest one.
    generation: u64,
    /// A save is scheduled.
    pending: bool,
    /// The pane whose draft was restored into the editor.
    restored: Option<PaneId>,
}

/// The pane that shows one notebook surface (spec §3.2).
pub struct NotebookPane {
    /// Names this pane's editor requests on the connection ([`editor_request_id`]).
    tag: u32,
    /// The pane's own focus: the editor, the live cell, and the controls are inside it.
    focus: FocusHandle,
    chrome: PaneChrome,
    model: NotebookModel,
    /// Where requests for the open connection go; `None` while disconnected.
    requests: Option<async_channel::Sender<DaemonRequest>>,
    /// The input editor below the cells (spec §3.3).
    editor: Entity<InputEditor>,
    /// The live cell's key capture (spec §3.5, §8.3); it wraps the screen of `attached`.
    live: Entity<LiveInput>,
    /// The run whose live cell takes keys: the one that started last and still runs.
    attached: Option<RunId>,
    live_setup: Option<LiveSetup>,
    draft: Draft,
    /// The text of the last submission: given back to the editor if the daemon refuses it.
    last_submission: Option<String>,
    /// The terminal size last sent for a kernel session on this connection (spec §7.6).
    reported_size: Option<(KernelSessionId, TerminalSize)>,
    /// When this window claims the size authority: on the first keystroke after the focus
    /// (spec §7.6).
    claim: SizeClaim,
    /// "Another window is typing" (spec §4.6).
    typing: Typing,
    /// Hides the indicator when its time is up.
    typing_timer: Option<Task<()>>,
    theme: CellTheme,
    terminal_theme: Arc<TerminalTheme>,
    font: Font,
    font_size: Pixels,
    /// The height of a row of text in the last frame, in logical pixels.
    row_px: f32,
    /// The shaping cache of each grid region shown in the last frame, by element id.
    grids: HashMap<SharedString, GridCache>,
    /// Snapshots of live screens, by run and rows shown, with the screen's revision.
    screens: HashMap<(RunId, usize), (u64, Arc<GridSnapshot>)>,
    /// The size of the pane's body, measured when it is painted.
    body: Rc<StdCell<Option<Size<Pixels>>>>,
    terminal_size: Option<TerminalSize>,
    shown: PaneText,
    renders: u64,
    /// The timer that lets held output streams be asked again.
    fetch_retry: Option<Task<()>>,
    /// The clipboard question about this notebook's kernel session, at the bottom of the
    /// output (spec §12.2).
    clipboard_bar: Option<Entity<ClipboardBar>>,
    /// The height the bar was last painted with: the output keeps clear of it, so that the
    /// live cell's cursor row and prompt stay in sight.
    clipboard_inset: Rc<StdCell<Pixels>>,
    /// The find bar, while it is open (spec §3.8, `super::find`).
    find: Option<FindBar>,
    /// *Copy the last output* in progress (`super::commands`).
    copy: Option<OutputCopy>,
    /// The cell the cell commands act on: the one whose header last had the keyboard focus in
    /// this pane (`super::commands`).
    current: Option<CellId>,
    /// The focus handle of each cell header shown in the last frame, and of the current cell.
    cell_focus: HashMap<CellId, (FocusHandle, Subscription)>,
    /// The cell edited in place, while it is (spec §3.6, §3.7).
    editing: Option<CellEdit>,
    /// The cell whose run history is open (spec §3.6).
    history: Option<CellId>,
    /// The cells selected for *Run the selection* (spec §3.6).
    selected: BTreeSet<CellId>,
    /// A confirmed run batch, until it ended: the pane says how (spec §3.6).
    batch: Option<BatchWatch>,
    /// The cells the pane asked rows of the chrome for in the last frame.
    rows_for: Vec<CellId>,
    /// A comparison of two runs, while it is open (spec §3.6 "Compare runs").
    comparison: Option<Comparison>,
    /// The comparison's own focus: Escape, Page Up and Page Down work there.
    compare_focus: FocusHandle,
    /// The work that compares the two outputs, off the window's thread.
    compare_task: Option<Task<()>>,
    /// A cell this pane asked to insert: it is edited once it is in the document.
    inserting: Option<Inserting>,
    /// Decoded images of typed output items, as GPUI draws them (spec §9.5).
    images: HashMap<ItemId, Arc<RenderImage>>,
    /// The focus handle of each table shown: Left, Right, Enter, and Ctrl+C there.
    table_focus: HashMap<TableKey, FocusHandle>,
    /// Error items announced already (spec §8.5: once).
    announced: HashSet<ItemId>,
    /// When an error item was last announced.
    last_announcement: Option<Instant>,
    /// The finished run whose output is being fetched to recognize it (spec §9.3): its first
    /// line (`Some(line)`), or its whole text (`None`).
    recognition: Option<(RunId, OutputSource, Option<u64>)>,
    /// The search of the items' fallback texts of the open find, by its generation.
    item_find: Option<(u32, ItemSearch)>,
    /// The find's current match when it is in an item's fallback text.
    item_stop: Option<Stop>,
    /// A drop on a WSL2 surface whose paths are being translated (`super::drop`); a newer
    /// drop replaces it.
    dropping: Option<PendingDrop>,
    /// The `resolve_link` of the last Ctrl+click on a WSL2 kernel's file link, while it is out:
    /// only that answer opens anything.
    resolving: Option<u64>,
    /// The number of the last path or link request of this pane.
    path_requests: u32,
    /// This pane, for the handlers of its elements.
    this: WeakEntity<Self>,
    _subscriptions: Vec<Subscription>,
    /// When streamed output is drawn (`super::pacing`), and the timer that draws it when its
    /// turn comes.
    pacing: Pacing,
    stream_redraw: Option<Task<()>>,
}

/// A cell edited in place, and its editor.
struct CellEdit {
    cell: CellId,
    field: Entity<InputEditor>,
    markdown: bool,
    _subscription: Subscription,
}

/// A cell this pane asked the daemon to insert.
#[derive(Debug, Clone, Copy)]
struct Inserting {
    /// The cell it follows.
    after: Option<CellId>,
    /// The cell that was where it goes.
    displaced: Option<CellId>,
    /// A Markdown cell, else a command cell.
    markdown: bool,
}

impl EventEmitter<PaneEvent> for NotebookPane {}

impl Focusable for NotebookPane {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl NotebookPane {
    /// An empty pane in `window`, tagged `tag` (unique in the window, see [`Self::tag`]). It
    /// shows nothing until the window places it ([`Self::place`]) and hears from the daemon
    /// only what the window hands it. It takes no keyboard focus by itself.
    #[must_use]
    pub fn new(tag: u32, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(InputEditor::new);
        let live = cx.new(|cx| LiveInput::new(window, cx));
        let live_focus = live.focus_handle(cx);
        let editor_focus = editor.focus_handle(cx);
        let subscriptions = vec![
            cx.subscribe_in(&editor, window, Self::on_editor),
            cx.subscribe_in(&live, window, Self::on_live),
            // The live cell gets the keyboard, also when its window becomes the active one again
            // (another window may have typed meanwhile): its next keystroke makes this window
            // the size authority, the focus alone does not (spec §7.6). It, like the input
            // editor, ends the current cell.
            cx.on_focus_in(&live_focus, window, |pane, _, _| {
                pane.current = None;
                pane.claim.focused();
            }),
            cx.on_focus_in(&editor_focus, window, |pane, _, cx| {
                pane.current = None;
                cx.notify();
            }),
        ];
        // The images of a closed pane leave the GPU atlas with it.
        let subscriptions = {
            let mut subscriptions = subscriptions;
            subscriptions.push(cx.on_release(|pane: &mut Self, cx| {
                for (_, image) in pane.images.drain() {
                    cx.drop_image(image, None);
                }
            }));
            // Another pane evicted images of this one for its room (`rich::store`).
            subscriptions.push(cx.observe_global::<RichGlobal>(|pane: &mut Self, cx| {
                pane.model.rich_mut().forget_evicted();
                if pane.drop_images(None, cx) {
                    cx.notify();
                }
            }));
            subscriptions
        };
        // Image budgets and the bound of read contents are the process's, per kernel session.
        let mut model = NotebookModel::new();
        model.share_rich(cx.default_global::<RichGlobal>().0.clone());
        Self {
            tag,
            focus: cx.focus_handle(),
            chrome: PaneChrome::default(),
            model,
            requests: None,
            editor,
            live,
            attached: None,
            live_setup: None,
            draft: Draft::default(),
            last_submission: None,
            reported_size: None,
            claim: SizeClaim::default(),
            typing: Typing::default(),
            typing_timer: None,
            theme: CellTheme::dark(),
            terminal_theme: Arc::new(TerminalTheme::dark()),
            font: default_terminal_font(cx),
            font_size: px(TERMINAL_FONT_SIZE),
            row_px: 16.,
            grids: HashMap::new(),
            screens: HashMap::new(),
            body: Rc::new(StdCell::new(None)),
            terminal_size: None,
            shown: PaneText::default(),
            renders: 0,
            fetch_retry: None,
            clipboard_bar: None,
            clipboard_inset: Rc::new(StdCell::new(px(0.))),
            find: None,
            copy: None,
            current: None,
            cell_focus: HashMap::new(),
            editing: None,
            history: None,
            selected: BTreeSet::new(),
            batch: None,
            rows_for: Vec::new(),
            comparison: None,
            compare_focus: cx.focus_handle(),
            compare_task: None,
            inserting: None,
            images: HashMap::new(),
            table_focus: HashMap::new(),
            announced: HashSet::new(),
            last_announcement: None,
            recognition: None,
            item_find: None,
            item_stop: None,
            dropping: None,
            resolving: None,
            path_requests: 0,
            this: cx.weak_entity(),
            _subscriptions: subscriptions,
            pacing: Pacing::default(),
            stream_redraw: None,
        }
    }

    /// The surface the pane shows, once the window placed it.
    #[must_use]
    pub fn surface_id(&self) -> Option<SurfaceId> {
        self.model.placement().map(|placement| placement.surface.id)
    }

    /// Shows the clipboard question's bar over the bottom of the output, or none. It takes no
    /// focus; once painted, the output keeps clear of it (its rows may move, the bar does not).
    pub fn set_clipboard_bar(&mut self, bar: Option<Entity<ClipboardBar>>, cx: &mut Context<Self>) {
        if self.clipboard_bar != bar {
            if bar.is_none() {
                self.clipboard_inset.set(px(0.));
            }
            self.clipboard_bar = bar;
            cx.notify();
        }
    }

    /// The tag the window gave this pane: the upper 32 bits of its editor requests' ids
    /// ([`editor_request_id`]).
    #[must_use]
    pub fn tag(&self) -> u32 {
        self.tag
    }

    /// The pane the window placed here, if any.
    #[must_use]
    pub fn pane_id(&self) -> Option<PaneId> {
        self.model.placement().map(|placement| placement.pane)
    }

    /// Sets the header's buttons and whether the pane is the focused one.
    pub fn set_chrome(&mut self, chrome: PaneChrome, cx: &mut Context<Self>) {
        if self.chrome != chrome {
            self.chrome = chrome;
            cx.notify();
        }
    }

    /// Whether the keyboard focus is in this pane (its editor, its live cell, a cell, a cell's
    /// editor, the comparison, or a control). The pane's own focus handles are asked directly:
    /// one that just got the focus may not be in the last frame yet.
    #[must_use]
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.editor.focus_handle(cx).is_focused(window)
            || self.live.focus_handle(cx).is_focused(window)
            || self
                .editing
                .as_ref()
                .is_some_and(|edit| edit.field.focus_handle(cx).is_focused(window))
            || self.compare_focus.is_focused(window)
            || self.cell_focus.values().any(|(handle, _)| handle.is_focused(window))
            || self.focus.contains_focused(window, cx)
    }

    /// Gives the keyboard focus to the pane's live cell while a run takes keys, else to its
    /// input editor (spec §8.5: the focus goes where typing goes on).
    pub fn focus_input(&self, window: &mut Window, cx: &mut App) {
        let live = self.attached.is_some() && self.live_setup.is_some();
        if live {
            window.focus(&self.live.focus_handle(cx), cx);
        } else {
            window.focus(&self.editor.focus_handle(cx), cx);
        }
    }

    /// Gives the keyboard focus to the pane's input editor.
    pub fn focus_editor(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.editor.focus_handle(cx), cx);
    }

    /// A connection to daemon process `instance` is open; the pane's requests go to `requests`.
    pub fn connection_opened(
        &mut self,
        instance: [u8; 16],
        requests: async_channel::Sender<DaemonRequest>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model.connected(instance);
        self.requests = Some(requests);
        // A recognition asked on the connection that ended is asked again.
        self.recognition = None;
        // A new connection hears this window's size again.
        self.reported_size = None;
        let asked = self.model.place(self.model.placement().cloned());
        self.send(asked);
        // Pages asked on the connection that ended are not answered: the find starts again.
        self.restart_find(cx);
        self.after_change(window, cx);
        cx.notify();
    }

    /// The connection ended: what is shown stays until the next one says otherwise.
    pub fn connection_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.disconnected();
        self.requests = None;
        self.after_change(window, cx);
        cx.notify();
    }

    /// Places the pane (spec §2.2): the surface it shows, in which view and pane.
    pub fn place(
        &mut self,
        placement: Option<Placement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model.placement() == placement.as_ref() {
            return;
        }
        let requests = self.model.place(placement);
        self.send(requests);
        self.after_change(window, cx);
        cx.notify();
    }

    /// The pane's draft as the daemon keeps it (`get_pane_draft`, spec §3.3), for pane `pane`.
    /// It is put into the editor once per pane, unless the user typed there meanwhile.
    pub fn restore_draft(&mut self, pane: PaneId, draft: &str, cx: &mut Context<Self>) {
        if self.pane_id() != Some(pane) || self.draft.restored == Some(pane) {
            return;
        }
        self.draft.restored = Some(pane);
        let empty = self.editor.read(cx).text().is_empty();
        if !draft.is_empty() && empty && !self.draft.dirty {
            self.editor.update(cx, |editor, cx| editor.set_text(draft, cx));
        }
    }

    /// What the daemon said that concerns this pane (the window decides which do).
    pub fn daemon_event(
        &mut self,
        event: DaemonEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(feature = "profile")]
        let started = std::time::Instant::now();
        // Classified before it is applied: a run's last lines arrive while it is running.
        let focused = self.contains_focus(window, cx);
        let model = &self.model;
        let redraw = self.pacing.redraw(
            &event,
            self.attached,
            |run| model.is_running(run),
            cx.background_executor().now(),
            focused,
        );
        self.apply(event, window, cx);
        self.after_change(window, cx);
        self.check_batch(window, cx);
        self.schedule_fetch_retry(cx);
        self.rich_work(window, cx);
        self.redraw(redraw, cx);
        #[cfg(feature = "profile")]
        crate::profile::event(started.elapsed());
    }

    /// The document this pane shows, if it is placed.
    #[must_use]
    pub fn document_id(&self) -> Option<DocumentId> {
        self.model.document_id()
    }

    /// The requests that end what this pane watches, for when it is closed: its live screens.
    /// (Whether its document's subscription ends is the window's to decide: another pane may
    /// show the same document.)
    #[must_use]
    pub fn closing_requests(&self) -> Vec<DaemonRequest> {
        self.model.watched_screens().into_iter().map(DaemonRequest::UnsubscribeScreen).collect()
    }

    /// The input editor.
    #[must_use]
    pub fn editor(&self) -> &Entity<InputEditor> {
        &self.editor
    }

    /// The live cell's key capture.
    #[must_use]
    pub fn live_input(&self) -> &Entity<LiveInput> {
        &self.live
    }

    /// The run whose live cell takes keys, if one runs.
    #[must_use]
    pub fn attached_run(&self) -> Option<RunId> {
        self.attached
    }

    /// The notebook the pane shows.
    #[must_use]
    pub fn model(&self) -> &NotebookModel {
        &self.model
    }

    /// What the last frame showed.
    #[must_use]
    pub fn shown(&self) -> &PaneText {
        &self.shown
    }

    /// What the find bar says while it is open (spec §3.8): the text it shows and a screen
    /// reader is given.
    #[must_use]
    pub fn find_status(&self, cx: &App) -> Option<String> {
        let bar = self.find.as_ref()?;
        let place = self.current_place();
        let excerpt = place.as_ref().map(|place| place.excerpt.as_str());
        let status = find::status_text(bar.find.as_ref(), bar.field.read(cx).text(), excerpt);
        Some(self.with_item_matches(status))
    }

    /// What the find bar says, with the matches in items' fallback texts (spec §9.1).
    fn with_item_matches(&self, status: String) -> String {
        let Some((_, search)) = &self.item_find else { return status };
        let count = search.matches().len();
        match self.item_stop {
            Some(Stop::Item(found)) => {
                let number =
                    search.matches().iter().position(|m| *m == found).map_or(0, |at| at + 1);
                format!("{number} of {count} in typed results")
            }
            _ if count > 0 => format!("{status} · {count} in typed results"),
            _ => status,
        }
    }

    /// The decoded images the pane holds, by item (spec §9.5).
    #[must_use]
    pub fn images(&self) -> &HashMap<ItemId, Arc<RenderImage>> {
        &self.images
    }

    /// The find bar's field, while the bar is open.
    #[must_use]
    pub fn find_field(&self) -> Option<&Entity<InputEditor>> {
        self.find.as_ref().map(|bar| &bar.field)
    }

    /// Whether the line of the find's current match is inside the pane (spec §3.8: going to a
    /// match shows it); `None` while there is no current match or its line is not fetched.
    #[must_use]
    pub fn current_match_in_view(&self) -> Option<bool> {
        let place = self.current_place()?;
        Some(self.model.output_row_in_view(place.cell, place.row))
    }

    /// Where the find's current match is among the rows, once its line is fetched.
    fn current_place(&self) -> Option<MatchPlace> {
        let find = self.find.as_ref()?.find.as_ref()?;
        let (_, found) = find.current()?;
        self.model.match_place(found)
    }

    /// How many frames of the pane have been rendered (spec §1.5 M-09).
    #[must_use]
    pub fn render_count(&self) -> u64 {
        self.renders
    }

    /// The terminal size that fits this pane in the terminal font (spec §7.6: what this window
    /// asks for when it is the size authority), once the pane has been laid out.
    #[must_use]
    pub fn terminal_size(&self) -> Option<TerminalSize> {
        self.terminal_size
    }

    /// One thing the daemon said: the editor's answers go to the editor (with the id it gave
    /// them, [`editor_request_id`]), the rest to the model.
    fn apply(&mut self, event: DaemonEvent, window: &mut Window, cx: &mut Context<Self>) {
        let own = |id: u64| id & u64::from(u32::MAX);
        match event {
            DaemonEvent::Completions { id, completions } => {
                self.editor.update(cx, |editor, cx| {
                    editor.supply_completions(own(id), completions, window, cx);
                });
            }
            DaemonEvent::PathTranslated { id, result } => {
                self.path_translated(id, result, window, cx);
            }
            DaemonEvent::LinkResolved { id, result } => self.link_resolved(id, result, cx),
            DaemonEvent::History { id, entries, more } => {
                self.editor.update(cx, |editor, cx| {
                    editor.supply_history(own(id), HistoryPage { entries, more }, window, cx);
                });
            }
            DaemonEvent::Failed { request: RequestKind::Complete(id), .. } => {
                self.editor.update(cx, |editor, cx| {
                    editor.supply_completions(own(id), no_completions(), window, cx);
                });
            }
            DaemonEvent::Failed { request: RequestKind::History(id), .. } => {
                self.editor.update(cx, |editor, cx| {
                    editor.supply_history(own(id), HistoryPage::default(), window, cx);
                });
            }
            DaemonEvent::Text { source, text } => self.recognition_text(source, text),
            // Who typed last into this pane's kernel session: the indicator (spec §4.6).
            DaemonEvent::LastInput { kernel, input } => self.typing_reported(kernel, input, cx),
            // A fetch the link had no room for: asked again after the retry delay.
            DaemonEvent::NoRoom(request) => {
                if let DaemonRequest::FetchText { source, .. } = &*request {
                    self.recognition_no_room(*source);
                }
                let requests = self.model.apply(DaemonEvent::NoRoom(request));
                self.send(requests);
            }
            DaemonEvent::SearchResults { id, page } if own(id) & ITEM_SEARCH != 0 => {
                self.item_find_answered(own(id) & !ITEM_SEARCH, Ok(page), cx);
            }
            DaemonEvent::SearchBusy { id } if own(id) & ITEM_SEARCH != 0 => {
                self.item_find_answered(own(id) & !ITEM_SEARCH, Err(None), cx);
            }
            DaemonEvent::Failed { request: RequestKind::Search(id), error }
                if own(id) & ITEM_SEARCH != 0 =>
            {
                self.item_find_answered(own(id) & !ITEM_SEARCH, Err(Some(error)), cx);
            }
            DaemonEvent::SearchResults { id, page } => self.find_answered(own(id), Ok(page), cx),
            DaemonEvent::SearchBusy { id } => self.find_busy(own(id), cx),
            DaemonEvent::Failed { request: RequestKind::Search(id), error } => {
                self.find_answered(own(id), Err(error), cx);
            }
            DaemonEvent::Failed { request: RequestKind::Submit(_), error } => {
                // The daemon's text is untrusted and carries no output; debug level only.
                tracing::debug!(%error, "a submitted command was refused");
                if let Some(text) = self.last_submission.take() {
                    self.give_back(&text, cx);
                }
            }
            // Lines are the model's, and the output copy's when they continue it.
            DaemonEvent::Lines(lines) => {
                self.copy_lines(lines.source, lines.first_line, &lines.lines, cx);
                self.compare_lines(lines.source, lines.first_line, &lines.lines, cx);
                let (source, first, arrived) =
                    (lines.source, lines.first_line, !lines.lines.is_empty());
                let requests = self.model.apply(DaemonEvent::Lines(lines));
                self.send(requests);
                self.recognition_line(source, first, arrived);
            }
            DaemonEvent::Failed { request: RequestKind::Fetch { source, first_line }, error } => {
                self.copy_failed(source, first_line, cx);
                self.compare_failed(source, first_line, cx);
                self.recognition_line(source, first_line, false);
                let request = RequestKind::Fetch { source, first_line };
                let requests = self.model.apply(DaemonEvent::Failed { request, error });
                self.send(requests);
            }
            event => {
                let requests = self.model.apply(event);
                self.send(requests);
            }
        }
    }

    /// Brings the editor's prompt and the keyboard focus in line with what the daemon said.
    fn after_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = editor_prompt(self.model.kernel());
        self.editor.update(cx, |editor, cx| editor.set_prompt(prompt, cx));

        if (self.draft.dirty || self.draft.scroll_dirty) && !self.draft.pending {
            // Not saved for want of a connection or a placement: try again.
            self.schedule_draft_save(cx);
        }
        self.report_size(false);

        // A run that starts takes the keyboard focus (spec §3.5), when the focus is in this
        // pane: a run that starts in another pane of the view takes nothing.
        self.edit_inserted(window, cx);
        let started = self.model.take_started().into_iter().next_back();
        let live_focused = self.live.focus_handle(cx).is_focused(window);
        if let Some(run) = started {
            self.attached = Some(run);
            if self.contains_focus(window, cx) {
                window.focus(&self.live.focus_handle(cx), cx);
            }
        } else if self.attached.is_none_or(|run| !self.model.is_running(run)) {
            // The attached run ended: the running one, if any, takes keys from now on (a pane
            // that opens while a run is in progress attaches it without moving the focus).
            self.attached = self.model.running_run();
            if self.attached.is_none() && live_focused {
                window.focus(&self.editor.focus_handle(cx), cx);
            }
        }
    }

    fn on_editor(
        &mut self,
        _editor: &Entity<InputEditor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::Submit(text) => self.submit(text, cx),
            EditorEvent::Interrupt => {
                // Ctrl+C in an empty editor interrupts the running cell (spec §3.5).
                if let (Some(run), Some(document)) =
                    (self.model.running_run(), self.model.document().map(Document::id))
                {
                    self.send(vec![DaemonRequest::Interrupt { document, run }]);
                }
            }
            EditorEvent::CompletionRequested { id, request } => {
                let surface = self.model.placement().map(|placement| placement.surface.id);
                match surface.filter(|_| self.requests.is_some()) {
                    Some(surface) => self.send(vec![DaemonRequest::Complete {
                        id: editor_request_id(self.tag, *id),
                        surface,
                        request: request.clone(),
                    }]),
                    None => self.editor.update(cx, |editor, cx| {
                        editor.supply_completions(*id, no_completions(), window, cx);
                    }),
                }
            }
            EditorEvent::HistoryRequested(request) => {
                if self.requests.is_some() {
                    // Every surface's history, newest first; the editor filters by text.
                    let query = HistoryQuery {
                        workspace: None,
                        directory: None,
                        text: request.text.clone(),
                    };
                    self.send(vec![DaemonRequest::QueryHistory {
                        id: editor_request_id(self.tag, request.id),
                        query,
                        after: request.after,
                        limit: request.limit,
                    }]);
                } else {
                    let id = request.id;
                    self.editor.update(cx, |editor, cx| {
                        editor.supply_history(id, HistoryPage::default(), window, cx);
                    });
                }
            }
            EditorEvent::DraftChanged => {
                self.draft.dirty = true;
                self.schedule_draft_save(cx);
            }
        }
    }

    /// Submits the editor's text as a command cell (spec §3.3), or gives it back when it
    /// cannot be taken now.
    fn submit(&mut self, text: &str, cx: &mut Context<Self>) {
        let document = self.model.document().map(Document::id);
        match document.filter(|_| self.requests.is_some() && self.model.takes_submissions()) {
            Some(document) => {
                // The pane no longer keeps a match find went to in view.
                self.model.forget_reveal();
                self.last_submission = Some(text.to_owned());
                self.send(vec![DaemonRequest::Submit { document, text: text.to_owned() }]);
            }
            None => self.give_back(text, cx),
        }
    }

    /// Puts text the pane could not run back into an empty editor.
    fn give_back(&mut self, text: &str, cx: &mut Context<Self>) {
        if !self.editor.read(cx).text().is_empty() {
            return;
        }
        self.editor.update(cx, |editor, cx| editor.set_text(text, cx));
        self.draft.dirty = true;
        self.schedule_draft_save(cx);
    }

    fn on_live(
        &mut self,
        _live: &Entity<LiveInput>,
        event: &LiveInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            LiveInputEvent::Input(input) => {
                if let Some(run) = self.attached {
                    self.pacing.typed(cx.background_executor().now());
                    // Spec §7.6: the first keystroke after the focus claims the size authority,
                    // with this pane's size, before the key goes (in order, on one connection).
                    if self.claim.claims(input) {
                        self.report_size(true);
                    }
                    if is_typing(input) && self.typing.shown(now_timestamp()) {
                        self.typing.typed_here();
                        cx.notify();
                    }
                    self.send(vec![DaemonRequest::Input { run, event: input.clone() }]);
                }
            }
            LiveInputEvent::ReturnToEditor => window.focus(&self.editor.focus_handle(cx), cx),
            LiveInputEvent::ConfirmPaste(text) => self.confirm_paste(text.clone(), window, cx),
        }
    }

    /// Asks before pasting text with line breaks into a program that has not turned on
    /// bracketed paste: each line may run as a command (spec §12.2).
    fn confirm_paste(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let lines = text.lines().count();
        let detail = format!(
            "The program did not turn on bracketed paste, so each of the {lines} lines may run \
             as a command."
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            "Paste text with line breaks?",
            Some(&detail),
            &["Paste", "Cancel"],
            cx,
        );
        let live = self.live.downgrade();
        cx.spawn(async move |_, cx| {
            if matches!(answer.await, Ok(0)) {
                live.update(cx, |live, cx| live.paste_confirmed(&text, cx)).ok();
            }
        })
        .detach();
    }

    /// Saves the draft [`DRAFT_SAVE_DELAY`] after the last change.
    fn schedule_draft_save(&mut self, cx: &mut Context<Self>) {
        self.draft.generation += 1;
        self.draft.pending = true;
        let generation = self.draft.generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_SAVE_DELAY).await;
            this.update(cx, |pane, cx| {
                if pane.draft.generation == generation {
                    pane.draft.pending = false;
                    pane.save_draft(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Sends the pane's state (`set_pane_state`): the scroll position, and the draft when it
    /// changed. Without a connection or a placement it stays unsaved until there is one.
    fn save_draft(&mut self, cx: &mut Context<Self>) {
        let Some(placement) = self.model.placement() else { return };
        if !(self.draft.dirty || self.draft.scroll_dirty) || self.requests.is_none() {
            return;
        }
        let (scroll, follow) = self.model.pane_scroll();
        let draft = self.draft.dirty.then(|| self.editor.read(cx).text().to_owned());
        let request = DaemonRequest::SetPaneState {
            view: placement.view,
            pane: placement.pane,
            scroll,
            follow,
            draft,
        };
        self.send(vec![request]);
        self.draft.dirty = false;
        self.draft.scroll_dirty = false;
    }

    /// The daemon said who typed last into kernel session `kernel` (spec §4.6): this pane's
    /// indicator, when the pane shows that session. Only this pane draws again, and only when
    /// the indicator comes or goes.
    pub fn typing_reported(
        &mut self,
        kernel: KernelSessionId,
        input: console_protocol::client::LastInput,
        cx: &mut Context<Self>,
    ) {
        if self.model.kernel().is_none_or(|info| info.id != kernel) {
            return;
        }
        let now = now_timestamp();
        let was = self.typing.shown(now);
        self.typing.reported(kernel, input);
        self.watch_typing(cx);
        if self.typing.shown(now) != was {
            cx.notify();
        }
    }

    /// Draws the pane again when the "another window is typing" indicator's time is up: one
    /// timer while it shows, none otherwise (spec §1.5 M-09).
    fn watch_typing(&mut self, cx: &mut Context<Self>) {
        let Some(wait) = self.typing.hides_in(now_timestamp()) else {
            self.typing_timer = None;
            return;
        };
        self.typing_timer = Some(cx.spawn(async move |this, cx| {
            // A little after the end, so that the frame finds it over.
            cx.background_executor().timer(wait + Duration::from_millis(50)).await;
            this.update(cx, |pane, cx| {
                pane.typing_timer = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Tells the daemon the terminal size that fits this pane for its kernel (spec §7.6): when
    /// it changed, or with `claim` when this window takes the size authority.
    fn report_size(&mut self, claim: bool) {
        let kernel = self.model.kernel().filter(|info| info.state.is_live()).map(|info| info.id);
        let (Some(size), Some(kernel)) = (self.terminal_size, kernel) else { return };
        if self.requests.is_none() || (!claim && self.reported_size == Some((kernel, size))) {
            return;
        }
        self.reported_size = Some((kernel, size));
        self.send(vec![DaemonRequest::Resize { kernel, size, claim }]);
    }

    /// Tells the live cell's capture where the attached run's screen is and what it shows.
    fn sync_live_input(
        &mut self,
        metrics: &CellMetrics,
        full_screen: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.attached else { return };
        let Some(live) = self.model.screen(run) else { return };
        let screen = &live.screen;
        let rows = if full_screen { screen.rows().len() } else { live.rows() as usize };
        let rows = u16::try_from(rows).unwrap_or(u16::MAX);
        let cursor = screen.cursor();
        let setup = LiveSetup {
            run,
            grid: GridGeometry {
                origin: point(px(0.), px(0.)),
                cell: size(metrics.cell_width, metrics.line_height),
                cols: screen.size().cols(),
                rows,
            },
            cursor: (cursor.visible && cursor.row < rows).then_some((cursor.col, cursor.row)),
            modes: screen.modes(),
            alternate: screen.alternate(),
        };
        if self.live_setup == Some(setup) {
            return;
        }
        self.live_setup = Some(setup);
        self.live.update(cx, |input, cx| {
            input.set_grid(setup.grid, cx);
            input.set_cursor(setup.cursor, cx);
            input.set_modes(setup.modes, cx);
            input.set_alternate_screen(setup.alternate, cx);
        });
    }

    /// Queues requests for the daemon. A fetch that cannot be queued is not left in flight:
    /// a later frame asks for its lines again.
    fn send(&mut self, requests: Vec<DaemonRequest>) {
        let Some(sender) = self.requests.clone() else { return };
        for request in requests {
            if let Err(error) = sender.try_send(request) {
                tracing::debug!(%error, "a request could not be queued for the daemon");
                match error.into_inner() {
                    DaemonRequest::Fetch { source, first_line, .. } => {
                        self.model.fetch_failed(source, first_line);
                    }
                    // Asked for again by a later frame.
                    request @ (DaemonRequest::FetchItem(_) | DaemonRequest::FetchImage { .. }) => {
                        self.model.rich_mut().not_sent(&request);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Lets the model ask again for held streams after [`FETCH_RETRY_DELAY`], while it has
    /// retries left ([`MAX_FETCH_RETRIES`](super::MAX_FETCH_RETRIES)). One timer at a time; none
    /// while nothing is held, so an idle pane wakes nothing (spec §1.5 M-09).
    fn schedule_fetch_retry(&mut self, cx: &mut Context<Self>) {
        if self.fetch_retry.is_some() || !self.model.fetch_retry_pending() {
            return;
        }
        self.fetch_retry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FETCH_RETRY_DELAY).await;
            this.update(cx, |pane, cx| {
                pane.fetch_retry = None;
                if pane.model.retry_fetches() {
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn on_cell_action(
        &mut self,
        cell: CellId,
        action: CellAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let document = self.model.document();
        let command = document.and_then(|d| d.cell(cell)).and_then(|cell| match &cell.kind {
            CellKind::Command(command) => Some((cell.revision, command)),
            _ => None,
        });
        let latest = command.and_then(|(_, command)| {
            command.runs.last().and_then(|run| document.and_then(|d| d.run(*run)))
        });
        let mut requests = Vec::new();
        match action {
            CellAction::ToggleCollapse => self.model.toggle_collapsed(cell),
            CellAction::CopyCommand => {
                if let Some((_, command)) = command {
                    cx.write_to_clipboard(ClipboardItem::new_string(command.text.clone()));
                }
            }
            CellAction::RunAgain => {
                if let (Some((revision, _)), Some(document)) = (command, document) {
                    requests.push(DaemonRequest::RunAgain {
                        document: document.id(),
                        cell,
                        revision,
                    });
                }
            }
            CellAction::Interrupt => {
                if let (Some(run), Some(document)) =
                    (latest.filter(|run| run.status == RunStatus::Running), document)
                {
                    requests
                        .push(DaemonRequest::Interrupt { document: document.id(), run: run.id });
                }
            }
            CellAction::Cancel => {
                if let (Some(run), Some(document)) =
                    (latest.filter(|run| run.status == RunStatus::Queued), document)
                {
                    requests
                        .push(DaemonRequest::CancelRun { document: document.id(), run: run.id });
                }
            }
            CellAction::Pin => requests.extend(self.toggle_mark(cell, true)),
            CellAction::Bookmark => requests.extend(self.toggle_mark(cell, false)),
            CellAction::Edit | CellAction::Compare | CellAction::ShowHistory => {}
        }
        if action == CellAction::RunAgain {
            // The run that held a match find went to is no longer the one the cell shows, and
            // the cell shows its latest run again (spec §3.6).
            self.model.forget_reveal();
            self.model.show_run(cell, None);
        }
        self.send(requests);
        match action {
            CellAction::Edit => self.edit_cell(cell, window, cx),
            CellAction::Compare => self.start_comparison(cell, window, cx),
            CellAction::ShowHistory => self.toggle_history(cell, cx),
            _ => {}
        }
        cx.notify();
    }

    // ---- the pane's commands (spec §3.4, §3.5, §8.3; `super::commands`) -------------------

    /// Whether a live cell takes keys now: the running program's commands apply.
    fn takes_keys(&self) -> bool {
        self.attached.is_some() && self.live_setup.is_some()
    }

    /// The notebook's last command cell, with its latest run.
    fn last_command(&self) -> Option<(CellId, Option<&Run>)> {
        let document = self.model.document()?;
        let cell =
            document.cells().iter().rev().find(|cell| matches!(cell.kind, CellKind::Command(_)))?;
        let CellKind::Command(command) = &cell.kind else { return None };
        Some((cell.id, command.runs.last().and_then(|run| document.run(*run))))
    }

    fn focus_running_program(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.takes_keys() {
            window.focus(&self.live.focus_handle(cx), cx);
        }
    }

    /// "Send Escape to program" (spec §3.5, §8.3).
    fn send_escape(&mut self, cx: &mut Context<Self>) {
        if self.takes_keys() {
            self.live.update(cx, |live, cx| live.send_escape(cx));
        }
    }

    /// "Send next key to program" (spec §8.3): the live cell gets the keyboard, and its next
    /// key goes to the program whatever it is.
    fn send_next_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.takes_keys() {
            self.live.update(cx, |live, cx| live.send_next_key(cx));
            window.focus(&self.live.focus_handle(cx), cx);
        }
    }

    fn interrupt_run(&mut self) {
        if let (Some(run), Some(document)) =
            (self.model.running_run(), self.model.document().map(Document::id))
        {
            self.send(vec![DaemonRequest::Interrupt { document, run }]);
        }
    }

    /// One of the cell actions on the last command.
    fn last_command_action(
        &mut self,
        action: CellAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((cell, _)) = self.last_command() {
            self.on_cell_action(cell, action, window, cx);
            if action == CellAction::CopyCommand {
                cx.emit(PaneEvent::Notice("Command copied.".to_owned()));
            }
        }
    }

    /// Copies the whole output of the last command's latest run: asks the daemon for it a page
    /// at a time.
    fn copy_last_output(&mut self, cx: &mut Context<Self>) {
        let Some((cell, _)) = self.last_command() else { return };
        let Some((source, size)) = self.model.output_of(cell) else { return };
        self.copy = Some(OutputCopy::new(source, size.first_line, size.lines));
        if self.copy.as_ref().is_some_and(OutputCopy::is_done) {
            self.finish_copy(cx);
        } else {
            self.ask_copy(cx);
        }
    }

    fn ask_copy(&mut self, cx: &mut Context<Self>) {
        let Some(copy) = &self.copy else { return };
        let request = DaemonRequest::Fetch {
            source: copy.source,
            first_line: copy.next,
            max_lines: copy.page(),
        };
        let sent = self.requests.as_ref().is_some_and(|sender| sender.try_send(request).is_ok());
        if !sent {
            self.copy = None;
            cx.emit(PaneEvent::Notice("The output could not be copied.".to_owned()));
        }
    }

    /// Lines `first..` of `source` arrived: the copy takes them when they continue it.
    fn copy_lines(
        &mut self,
        source: OutputSource,
        first: u64,
        lines: &[LogicalLine],
        cx: &mut Context<Self>,
    ) {
        let Some(copy) = self.copy.as_mut() else { return };
        if copy.source != source || copy.next != first {
            return;
        }
        // No lines where more were: the rest was removed meanwhile; the copy has what there is.
        let done = lines.is_empty() || (copy.append(first, lines) && copy.is_done());
        if done {
            self.finish_copy(cx);
        } else {
            self.ask_copy(cx);
        }
    }

    fn copy_failed(&mut self, source: OutputSource, first: u64, cx: &mut Context<Self>) {
        if self.copy.as_ref().is_some_and(|copy| copy.source == source && copy.next == first) {
            self.copy = None;
            cx.emit(PaneEvent::Notice("The output could not be copied.".to_owned()));
        }
    }

    /// The copy is complete (or cut at its bound): its text goes to the clipboard.
    fn finish_copy(&mut self, cx: &mut Context<Self>) {
        let Some(copy) = self.copy.take() else { return };
        let lines = copy.lines;
        let text = if copy.cut {
            format!("Copied the first {lines} lines of the output ({} MiB).", COPY_MAX_BYTES >> 20)
        } else if lines == 1 {
            "Output copied (1 line).".to_owned()
        } else {
            format!("Output copied ({lines} lines).")
        };
        cx.write_to_clipboard(ClipboardItem::new_string(copy.text));
        cx.emit(PaneEvent::Notice(text));
    }

    // ---- rich output (spec §9.1–§9.5; `crate::rich`) ---------------------------------------

    /// Runs the rich output's work off the window's thread, drops the pixels of images the
    /// store let go, and fetches the next output to recognize. Called after every change and
    /// frame; does nothing when there is nothing to do.
    fn rich_work(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_images(Some(window), cx);
        for Work { job, slot } in self.model.rich_mut().take_jobs() {
            let work = cx.background_executor().spawn(async move { job.run() });
            cx.spawn(async move |this, cx| {
                let done = work.await;
                // A decode's place is given back whether or not the pane is still there.
                drop(slot);
                this.update(cx, |pane, cx| {
                    if let Some(outcome) = pane.model.rich_mut().job_done(done) {
                        pane.rich_outcome(outcome, cx);
                    }
                    pane.tell_evictions(cx);
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        self.start_recognition();
        self.tell_evictions(cx);
    }

    /// Drops the pixels of the images the store let go. Returns whether there were any.
    fn drop_images(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) -> bool {
        let dropped = self.model.rich_mut().take_dropped_images();
        for item in &dropped {
            if let Some(image) = self.images.remove(item) {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
        !dropped.is_empty()
    }

    /// The image budget is the process's: when this pane's image evicted another pane's, that
    /// pane is told (it observes [`RichGlobal`]) and drops their pixels.
    fn tell_evictions(&self, cx: &mut Context<Self>) {
        if self.model.rich().evicted_elsewhere() {
            cx.update_global::<RichGlobal, _>(|_, _| {});
        }
    }

    /// What a finished job gives the pane: a decoded image's pixels, or a table's copy.
    fn rich_outcome(&mut self, outcome: Outcome, cx: &mut Context<Self>) {
        match outcome {
            Outcome::Image(item, decoded) => {
                // The pixels move into the image GPUI draws; nothing is converted here.
                let pixels = image::RgbaImage::from_raw(
                    decoded.display_width,
                    decoded.display_height,
                    decoded.bgra,
                );
                if let Some(pixels) = pixels {
                    let frames = vec![image::Frame::new(pixels)];
                    if let Some(old) = self.images.insert(item, Arc::new(RenderImage::new(frames)))
                    {
                        cx.drop_image(old, None);
                    }
                }
            }
            Outcome::Copied(copied) => {
                let rows = copied.rows;
                cx.write_to_clipboard(ClipboardItem::new_string(copied.text));
                let notice = match (copied.cut, rows) {
                    (true, rows) => format!(
                        "Copied the first {rows} rows of the table ({} MiB).",
                        MAX_COPY_BYTES >> 20
                    ),
                    (false, 1) => "Table copied (1 row).".to_owned(),
                    (false, rows) => format!("Table copied ({rows} rows)."),
                };
                cx.emit(PaneEvent::Notice(notice));
            }
            Outcome::CopyFailed => {
                cx.emit(PaneEvent::Notice("The table could not be copied.".to_owned()));
            }
        }
    }

    /// Takes the next step towards recognizing a finished run's output (spec §9.3), one run
    /// at a time: from the lines the pane holds, or by fetching the whole output outside the
    /// line cache (`NotebookModel::next_recognition`).
    fn start_recognition(&mut self) {
        if self.recognition.is_some() || self.requests.is_none() {
            return;
        }
        match self.model.next_recognition() {
            Some(RecognitionStep::FromCache { run, text }) => {
                self.model.rich_mut().recognize_output(run, text);
            }
            Some(RecognitionStep::FirstLine { run, source, line }) => {
                let request = DaemonRequest::Fetch { source, first_line: line, max_lines: 1 };
                self.ask_recognition(run, source, Some(line), request);
            }
            Some(RecognitionStep::Fetch { run, source, size }) => {
                let request = DaemonRequest::FetchText {
                    source,
                    first_line: size.first_line,
                    end: size.lines,
                    cancel: self.model.rich().cancel().clone(),
                };
                self.ask_recognition(run, source, None, request);
            }
            None => {}
        }
    }

    fn ask_recognition(
        &mut self,
        run: RunId,
        source: OutputSource,
        line: Option<u64>,
        request: DaemonRequest,
    ) {
        let sent = self.requests.as_ref().is_some_and(|sender| sender.try_send(request).is_ok());
        if sent {
            self.recognition = Some((run, source, line));
        } else {
            self.model.rich_mut().recognize_later(run);
        }
    }

    /// Lines of `source` from `first` arrived or failed: the first line a recognition asked
    /// for is here (the run is looked at again), or will not come (it is not recognized).
    fn recognition_line(&mut self, source: OutputSource, first: u64, arrived: bool) {
        let Some((run, asked, Some(line))) = self.recognition else { return };
        if asked != source || line != first {
            return;
        }
        self.recognition = None;
        if arrived {
            self.model.rich_mut().recognize_later(run);
        } else {
            self.model.rich_mut().recognition_failed(run);
        }
    }

    /// The whole output of the run being recognized arrived, or could not be fetched.
    fn recognition_text(&mut self, source: OutputSource, text: Option<String>) {
        let Some((run, asked, None)) = self.recognition else { return };
        if asked != source {
            return;
        }
        self.recognition = None;
        match text {
            Some(text) => self.model.rich_mut().recognize_output(run, text),
            None => self.model.rich_mut().recognition_failed(run),
        }
    }

    /// The link had no room for the whole output of the run being recognized: the run is
    /// recognized later (the retry delay draws the pane again).
    fn recognition_no_room(&mut self, source: OutputSource) {
        let Some((run, asked, None)) = self.recognition else { return };
        if asked == source {
            self.recognition = None;
            self.model.rich_mut().recognize_later(run);
        }
    }

    /// What a click or a key on an item asks for.
    fn on_rich_action(&mut self, action: RichAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            RichAction::Sort { key, column } => {
                self.model.rich_mut().sort_table(key, column);
                self.focus_table(key, window, cx);
            }
            RichAction::MoveColumn { key, step } => self.model.rich_mut().move_column(key, step),
            // Copied off the window's thread, at most `MAX_COPY_BYTES` (`rich_outcome`).
            RichAction::Copy(key) => {
                self.model.rich_mut().copy_table(key);
            }
            RichAction::Focus(key) => self.focus_table(key, window, cx),
            RichAction::ToggleView(cell) => self.model.toggle_rendered_view(cell),
            RichAction::OpenLink(target) => self.open_output_link(&target, window, cx),
        }
        self.rich_work(window, cx);
        cx.notify();
    }

    /// Opens a link of a program's output (a Markdown item or recognized Markdown) as the user
    /// clicked it: as a note's link, except that a `file` link opens only from a kernel on this
    /// machine and only to a path on it (spec §12.2 "file (local kernels)"); otherwise the
    /// notice says why it does not.
    fn open_output_link(&mut self, target: &str, window: &mut Window, cx: &mut Context<Self>) {
        let local = matches!(self.model.exec_env(), ExecEnv::Host);
        match markdown::output_link_action(target, local) {
            Ok(_) => self.open_link(target, window, cx),
            Err(why) => cx.emit(PaneEvent::Notice(why.to_owned())),
        }
    }

    // ---- dropped files and clicked links (spec §13.4, Scenario Q; `super::drop`, `links`) --

    /// The id of the next path or link request of this pane ([`editor_request_id`]: the window
    /// hands the answer to the pane that asked).
    fn next_path_request(&mut self) -> u64 {
        self.path_requests = self.path_requests.wrapping_add(1);
        editor_request_id(self.tag, u64::from(self.path_requests))
    }

    /// Files dropped on the pane: their paths in the syntax of the surface's kernel, quoted for
    /// its shell, go into the input editor, or into the live cell while it has the keyboard; a
    /// WSL2 kernel's are translated inside its distribution first (`super::drop`).
    fn on_file_drop(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        tracing::info!(files = paths.paths().len(), "files dropped on a pane");
        let notice = |cx: &mut Context<Self>, text: String| cx.emit(PaneEvent::Notice(text));
        let Some(kernel) = self.model.kernel().cloned() else {
            notice(cx, "No kernel takes the dropped files.".to_owned());
            return;
        };
        if paths.paths().len() > file_drop::MAX_DROPPED_PATHS {
            let max = file_drop::MAX_DROPPED_PATHS;
            notice(cx, format!("Only the first {max} dropped files are inserted."));
        }
        let Some(quoting) = file_drop::quoting_of(&kernel) else {
            let shell = super::text::kernel_name(&kernel);
            notice(
                cx,
                format!("Console does not know how {shell} quotes a path; nothing is inserted."),
            );
            return;
        };
        match file_drop::plan(paths.paths(), &kernel.launch.env) {
            None => notice(cx, "The dropped files have no names a shell can take.".to_owned()),
            Some(DropPlan::Insert(paths)) => match file_drop::quoted_words(&paths, quoting) {
                Ok(text) => self.insert_dropped(&text, window, cx),
                Err(error) => notice(cx, format!("The dropped file cannot be inserted: {error}.")),
            },
            Some(DropPlan::Translate(paths)) => {
                let to = kernel.launch.env.clone();
                let mut ids = Vec::new();
                let mut requests = Vec::new();
                for path in paths {
                    let id = self.next_path_request();
                    ids.push(id);
                    requests.push(DaemonRequest::TranslatePath { id, path, to: to.clone() });
                }
                self.dropping = Some(PendingDrop::new(ids, quoting));
                self.send(requests);
            }
        }
    }

    /// An answer to a dropped file's translation; once every path of the drop is answered, the
    /// words are inserted, or the pane says why none are.
    fn path_translated(
        &mut self,
        id: u64,
        result: Result<EnvPath, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.dropping.as_mut().filter(|pending| pending.wants(id)) else {
            return;
        };
        let Some(done) = pending.answered(id, result) else { return };
        self.dropping = None;
        match done {
            Ok(text) => self.insert_dropped(&text, window, cx),
            Err(why) => {
                let why = display_line(&why, 160);
                cx.emit(PaneEvent::Notice(format!("The dropped file has no path there: {why}")));
            }
        }
    }

    /// The live cell while it has the keyboard, else the input editor, which then takes it
    /// (spec §13.4).
    fn insert_dropped(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.live.focus_handle(cx).is_focused(window) {
            // A file name may hold a line break (a Linux one may): typed into a running
            // program it would end the line there, whatever the quoting.
            if text.contains(['\n', '\r']) {
                let notice = "A dropped file name with a line break is not typed into a running \
                              program; drop it on the input editor.";
                cx.emit(PaneEvent::Notice(notice.to_owned()));
                return;
            }
            self.live.update(cx, |live, cx| live.paste(text, cx));
        } else {
            self.editor.update(cx, |editor, cx| editor.insert_text(text, window, cx));
            window.focus(&self.editor.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// A Ctrl+click on `target`, a link in the output (`super::links`): a WSL2 kernel's `file:`
    /// link is resolved inside its distribution first and opens at its `\\wsl.localhost\…`
    /// location; any other opens as an output link does.
    fn click_link(&mut self, target: String, window: &mut Window, cx: &mut Context<Self>) {
        let click = links::link_click(target, &self.model.exec_env());
        tracing::info!(resolve = matches!(click, LinkClick::Resolve(_)), "an output link clicked");
        match click {
            LinkClick::Open(target) => self.open_output_link(&target, window, cx),
            LinkClick::Resolve(uri) => {
                let Some(kernel) = self.model.kernel().map(|info| info.id) else { return };
                let id = self.next_path_request();
                self.resolving = Some(id);
                self.send(vec![DaemonRequest::ResolveLink { id, kernel, uri }]);
            }
        }
    }

    /// The answer to the last link resolution: the file opens with the system's application
    /// for it (spec §12.2: on the user's click; the client checked it is a local file).
    fn link_resolved(
        &mut self,
        id: u64,
        result: Result<ResolvedLink, String>,
        cx: &mut Context<Self>,
    ) {
        if self.resolving != Some(id) {
            return;
        }
        self.resolving = None;
        tracing::info!(resolved = result.is_ok(), "a link resolution answered");
        match result {
            // The rule of a host kernel's file link (`links::resolved_target`): no shortcut,
            // no network drive.
            Ok(link) => match links::resolved_target(&link, crate::markdown::network_drive) {
                Ok(path) => cx.open_with_system(&path),
                Err(why) => cx.emit(PaneEvent::Notice(why.to_owned())),
            },
            Err(why) => {
                tracing::info!(why = why.as_str(), "the link does not open");
                let why = display_line(&why, 160);
                cx.emit(PaneEvent::Notice(format!("The link does not open: {why}")));
            }
        }
    }

    fn focus_table(&mut self, key: TableKey, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.table_focus.entry(key).or_insert_with(|| cx.focus_handle()).clone();
        window.focus(&handle, cx);
    }

    // ---- find (spec §3.8, F-019; `super::find`) -------------------------------------------

    /// The pane's surface as a find's scope.
    fn surface_scope(&self) -> Option<SearchScope> {
        self.model.placement().map(|placement| SearchScope::Surface(placement.surface.id))
    }

    /// The cell at the top of the pane (the last one while the pane shows the end) as a find's
    /// scope.
    fn cell_scope(&self) -> Option<SearchScope> {
        let top = self.model.scroll_anchor().and_then(|anchor| anchor.cell);
        let last = || self.model.document().and_then(|d| d.cells().last()).map(|cell| cell.id);
        top.or_else(last).map(SearchScope::Cell)
    }

    /// Opens the find bar for `scope`, or moves an open one there, and gives its field the
    /// keyboard.
    fn open_find(&mut self, scope: SearchScope, window: &mut Window, cx: &mut Context<Self>) {
        self.current = None;
        if self.find.is_none() {
            let field = cx.new(InputEditor::new);
            let prompt = Prompt { kernel: "Find".to_owned(), cwd: String::new() };
            field.update(cx, |field, cx| {
                field.set_prompt(prompt, cx);
                field.set_single_line(cx);
            });
            let subscription = cx.subscribe_in(&field, window, Self::on_find_field);
            self.find = Some(FindBar {
                field,
                scope,
                ignore_case: true,
                find: None,
                generation: 0,
                debounce: None,
                retry: None,
                _subscription: subscription,
            });
        }
        let Some(bar) = self.find.as_mut() else { return };
        let moved = bar.scope != scope;
        bar.scope = scope;
        window.focus(&bar.field.focus_handle(cx), cx);
        if moved {
            self.restart_find(cx);
        }
        cx.notify();
    }

    /// Closes the find bar; the keyboard goes back to the input editor.
    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.item_find = None;
        self.item_stop = None;
        if self.find.take().is_some() {
            self.model.forget_reveal();
            self.focus_editor(window, cx);
            cx.notify();
        }
    }

    /// Starts the find of the field's text afresh: the text, the case, the scope, or the
    /// connection changed. Answers to the earlier find are ignored from now on.
    fn restart_find(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.find.as_ref().map(|bar| bar.scope) else { return };
        // The match of the earlier find is no longer kept in view.
        self.model.forget_reveal();
        // Where the user is: the end of a pane that follows output, else the top of the pane.
        let origin = self.model.find_origin(scope);
        let Some(bar) = self.find.as_mut() else { return };
        // The top bit of a generation names the search of items' fallback texts.
        bar.generation = bar.generation.wrapping_add(1) & !(ITEM_SEARCH as u32);
        let text = bar.field.read(cx).text().to_owned();
        let query = find::query_of(&text, bar.ignore_case);
        bar.find = query.clone().map(|query| match origin {
            Some((origin, direction)) => Find::starting_at(scope, query, origin, direction),
            None => Find::new(scope, query),
        });
        let generation = bar.generation;
        // The items in the scope, in document order (spec §9.1: their fallback texts are
        // searched too).
        let items = self.items_in_scope(scope);
        self.item_find = query.map(|query| (generation, ItemSearch::new(query, items)));
        self.item_stop = None;
        self.ask_find();
        self.ask_item_find();
        cx.notify();
    }

    /// The typed output items of a find's scope, in document order: every item of the
    /// surface, or those of the cell's runs and its own.
    fn items_in_scope(&self, scope: SearchScope) -> Vec<ItemId> {
        let Some(document) = self.model.document() else { return Vec::new() };
        let in_cell = |cell: CellId| -> Vec<ItemId> {
            let mut sources = vec![OutputSource::Cell(cell)];
            if let Some(CellKind::Command(command)) = document.cell(cell).map(|c| &c.kind) {
                sources.extend(command.runs.iter().map(|run| OutputSource::Run(*run)));
            }
            sources.iter().flat_map(|source| document.items_of(*source).map(|i| i.id)).collect()
        };
        match scope {
            SearchScope::Cell(cell) => in_cell(cell),
            SearchScope::Surface(_) => {
                document.cells().iter().flat_map(|c| in_cell(c.id)).collect()
            }
            SearchScope::Item(item) => vec![item],
        }
    }

    /// Asks for the next page of the search of the items' fallback texts, one at a time.
    fn ask_item_find(&mut self) {
        let Some(sender) = self.requests.clone() else { return };
        let tag = self.tag;
        let Some((generation, search)) = self.item_find.as_mut() else { return };
        let id = editor_request_id(tag, u64::from(*generation) | ITEM_SEARCH);
        let Some((item, request)) = search.next_request() else { return };
        if sender.try_send(DaemonRequest::Search { id, request }).is_err() {
            search.failed(item);
        }
    }

    /// A page of the search of the items' fallback texts of `generation`: `Err(None)` when
    /// the daemon answered `BUSY` (asked again), `Err(Some(_))` when it failed (the next item
    /// is searched). The first match goes to its item when the output has none.
    fn item_find_answered(
        &mut self,
        generation: u64,
        answer: Result<SearchPage, Option<String>>,
        cx: &mut Context<Self>,
    ) {
        let Some((at, search)) = self.item_find.as_mut() else { return };
        if u64::from(*at) != generation {
            return;
        }
        let Some(item) = search.asking() else { return };
        match answer {
            Ok(page) => search.answer(item, page),
            Err(None) => search.busy(item),
            Err(Some(error)) => {
                tracing::debug!(%error, "a search of an item failed");
                search.failed(item);
            }
        }
        let first = search.matches().first().copied();
        let output = self.find.as_ref().and_then(|bar| bar.find.as_ref());
        let output_empty =
            output.is_none_or(|find| find.count() == 0 && *find.status() != FindStatus::Searching);
        if self.item_stop.is_none()
            && output_empty
            && let Some(found) = first
        {
            self.item_stop = Some(Stop::Item(found));
            self.model.reveal_item(found.found.cell, found.item);
        }
        self.ask_item_find();
        cx.notify();
    }

    /// Starts the find of the field's text once the text has rested for
    /// [`FIND_DEBOUNCE`](super::find::FIND_DEBOUNCE): typing a word asks the daemon once.
    fn schedule_find(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = self.find.as_mut() else { return };
        // A newer change replaces the timer, and the one it replaces is dropped unfired.
        bar.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(find::FIND_DEBOUNCE).await;
            this.update(cx, |pane, cx| {
                if let Some(bar) = pane.find.as_mut() {
                    bar.debounce = None;
                }
                pane.restart_find(cx);
            })
            .ok();
        }));
    }

    /// Turns case matching on or off and finds again.
    fn toggle_find_case(&mut self, cx: &mut Context<Self>) {
        if let Some(bar) = self.find.as_mut() {
            bar.ignore_case = !bar.ignore_case;
        }
        self.restart_find(cx);
    }

    /// Goes on asking for pages after the find paused on pages without a match.
    fn keep_searching(&mut self, cx: &mut Context<Self>) {
        if let Some(find) = self.find.as_mut().and_then(|bar| bar.find.as_mut()) {
            find.keep_searching();
        }
        self.ask_find();
        cx.notify();
    }

    /// Asks for the find's next page when one is due (one page at a time).
    fn ask_find(&mut self) {
        let Some(sender) = self.requests.clone() else { return };
        let tag = self.tag;
        let Some(bar) = self.find.as_mut() else { return };
        let id = editor_request_id(tag, u64::from(bar.generation));
        let Some(find) = bar.find.as_mut() else { return };
        let Some(request) = find.next_request() else { return };
        if sender.try_send(DaemonRequest::Search { id, request }).is_err() {
            find.failed("the search could not be sent");
        }
    }

    /// A page of the find of `generation`, or why it failed. The first match found is gone to
    /// at once; the next page is asked for.
    fn find_answered(
        &mut self,
        generation: u64,
        answer: Result<SearchPage, String>,
        cx: &mut Context<Self>,
    ) {
        let model = &self.model;
        let Some(bar) = self.find.as_mut().filter(|bar| u64::from(bar.generation) == generation)
        else {
            return;
        };
        let Some(find) = bar.find.as_mut() else { return };
        match answer {
            Ok(page) => find.answer(page, |cell| model.place_of(cell)),
            Err(error) => find.failed(error),
        }
        // The first match found the find's way from where it started is gone to at once.
        let first = if find.current().is_none() { find.first_match() } else { None };
        if let Some(found) = first {
            self.reveal_match(found, cx);
        }
        self.ask_find();
        cx.notify();
    }

    /// The daemon answered the find of `generation` with `BUSY`: a newer search of the same
    /// scope on this connection replaced the page, from another pane or an answer that crossed
    /// a restart. Not a failure: the current find asks for the same page again after
    /// [`FIND_RETRY`](super::find::FIND_RETRY); an earlier one is forgotten.
    fn find_busy(&mut self, generation: u64, cx: &mut Context<Self>) {
        let Some(bar) = self.find.as_mut().filter(|bar| u64::from(bar.generation) == generation)
        else {
            return;
        };
        let Some(find) = bar.find.as_mut() else { return };
        find.busy();
        bar.retry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(find::FIND_RETRY).await;
            this.update(cx, |pane, cx| {
                if let Some(bar) = pane.find.as_mut() {
                    bar.retry = None;
                }
                pane.ask_find();
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Goes to the next or the previous match and scrolls the pane to it. The find asks its
    /// pages that way first from now on (F3 and Shift+F3 go on in their directions); going on
    /// from a find that paused on pages without a match also goes on searching.
    fn find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let items: Vec<Stop> = self
            .item_find
            .as_ref()
            .map(|(_, search)| search.matches().iter().copied().map(Stop::Item).collect())
            .unwrap_or_default();
        let item_stop = self.item_stop;
        let model = &self.model;
        let Some(find) = self.find.as_mut().and_then(|bar| bar.find.as_mut()) else { return };
        find.set_direction(if forward { Direction::Forward } else { Direction::Backward });
        let paused = *find.status() == FindStatus::Paused;
        let found = if items.is_empty() {
            (if forward { find.next_match() } else { find.previous_match() }).map(Stop::Output)
        } else {
            // Output and items' fallback texts together, in the document's order.
            let mut stops: Vec<Stop> = find.matches().copied().map(Stop::Output).collect();
            stops.extend(items);
            let from = item_stop.or_else(|| find.current().map(|(_, m)| Stop::Output(*m)));
            let place = |cell: CellId| model.place_of(cell);
            let next = crate::rich::find::step(&stops, from.as_ref(), forward, &place);
            if let Some(Stop::Output(target)) = next {
                // The output find goes there too: its current match is the one marked.
                for _ in 0..find.count() {
                    let at = if forward { find.next_match() } else { find.previous_match() };
                    if at.is_none_or(|at| at == target) {
                        break;
                    }
                }
            }
            next
        };
        if paused {
            self.keep_searching(cx);
        } else {
            self.ask_find();
        }
        match found {
            Some(Stop::Output(found)) => {
                self.item_stop = None;
                self.reveal_match(found, cx);
            }
            Some(stop @ Stop::Item(found)) => {
                self.item_stop = Some(stop);
                if self.model.reveal_item(found.found.cell, found.item) {
                    self.draft.scroll_dirty = true;
                }
            }
            None => {}
        }
        cx.notify();
    }

    /// Moves the pane's view with `go`, one of [`NotebookModel`]'s moves through the notebook
    /// (spec §8.2), and saves the scroll position.
    fn navigate(&mut self, go: fn(&mut NotebookModel), cx: &mut Context<Self>) {
        go(&mut self.model);
        self.draft.scroll_dirty = true;
        if !self.draft.pending {
            self.schedule_draft_save(cx);
        }
        cx.notify();
    }

    /// Scrolls the pane to a match.
    fn reveal_match(&mut self, found: SearchMatch, cx: &mut Context<Self>) {
        if self.model.reveal(found.cell, found.at.source, found.at.line) {
            self.draft.scroll_dirty = true;
            if !self.draft.pending {
                self.schedule_draft_save(cx);
            }
        }
    }

    /// The find field: a change of its text starts a new find. It has no completion and no
    /// history; Enter is the bar's (`FindNext`), and should a submission get here, the text is
    /// put back and it counts as "next".
    fn on_find_field(
        &mut self,
        field: &Entity<InputEditor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::DraftChanged => self.schedule_find(cx),
            EditorEvent::Submit(text) => {
                let text = text.clone();
                field.update(cx, |field, cx| field.set_text(&text, cx));
                self.find_step(true, cx);
            }
            EditorEvent::CompletionRequested { id, .. } => {
                let id = *id;
                field.update(cx, |field, cx| {
                    field.supply_completions(id, no_completions(), window, cx);
                });
            }
            EditorEvent::HistoryRequested(request) => {
                let id = request.id;
                field.update(cx, |field, cx| {
                    field.supply_history(id, HistoryPage::default(), window, cx);
                });
            }
            EditorEvent::Interrupt => {}
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(self.row_px));
        // A wheel turned down gives a negative delta; the document moves up.
        let down = -f32::from(delta.y);
        if self.comparison.is_some() {
            // The comparison scrolls by whole rows.
            let rows = (down / self.row_px.max(1.)).round() as i64;
            self.scroll_comparison(rows, cx);
            return;
        }
        let magnitude = i64::try_from(units(down.abs())).unwrap_or(i64::MAX);
        let amount = if down < 0. { -magnitude } else { magnitude };
        if amount != 0 {
            self.model.scroll_by(amount);
            self.draft.scroll_dirty = true;
            if !self.draft.pending {
                self.schedule_draft_save(cx);
            }
            cx.notify();
        }
    }

    /// Lays the pane out for its measured size and the terminal font.
    fn update_layout(&mut self, metrics: &CellMetrics) {
        self.row_px = f32::from(metrics.line_height);
        let Some(body) = self.body.get() else { return };
        let padding = px(2. * BODY_PADDING);
        let inner = Size {
            width: (body.width - padding).max(px(0.)),
            height: (body.height - padding).max(px(0.)),
        };
        let (cols, rows) = grid_size_for(inner, metrics);
        self.terminal_size = Some(TerminalSize::clamped(u32::from(cols), u32::from(rows)));
        let cell_width = f32::from(metrics.cell_width);
        self.model.set_cell_width(units(cell_width));
        self.model.set_geometry(Geometry {
            cols: u32::from(cols),
            row_height: units(self.row_px),
            cell_chrome: units(self.row_px + HEADER_FRAME + HEADER_GAP + CELL_GAP),
            metrics: (u64::from(cell_width.to_bits()) << 32) | u64::from(self.row_px.to_bits()),
        });
        self.model.set_viewport_height(units(f32::from(body.height)));
    }
}

/// Streamed output and its redraws (spec §8.2, §1.5 M-08; `super::pacing`).
impl NotebookPane {
    /// Draws the pane by the next frame, or starts the timer that draws streamed output when its
    /// turn comes; a frame drawn before it fires drops it (`render`).
    fn redraw(&mut self, redraw: Redraw, cx: &mut Context<Self>) {
        match redraw {
            Redraw::Now => cx.notify(),
            Redraw::Waiting => {}
            Redraw::After(wait) => {
                self.stream_redraw = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(wait).await;
                    this.update(cx, |pane, cx| {
                        pane.pacing.fired();
                        pane.stream_redraw = None;
                        cx.notify();
                    })
                    .ok();
                }));
            }
        }
    }
}

impl Render for NotebookPane {
    // The frame timer wraps the element in a build with feature `profile` (`crate::profile`).
    #[cfg_attr(not(feature = "profile"), allow(clippy::let_and_return))]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "profile")]
        let profiled = crate::profile::render_started();
        self.renders += 1;
        self.pacing.drawn(cx.background_executor().now());
        self.stream_redraw = None;
        let metrics = CellMetrics::measure(&self.font, self.font_size, window);
        self.update_layout(&metrics);
        self.report_size(false);
        let now = Timestamp(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
        );

        let title = self.model.placement().map(|placement| placement.surface.title.as_str());
        let header = pane_header(title, self.model.kernel());
        let view = cx.weak_entity();
        let on_action =
            move |cell: CellId, action: CellAction, window: &mut Window, cx: &mut App| {
                // The pane may be gone when a click arrives; then there is nothing to do.
                view.update(cx, |pane, cx| pane.on_cell_action(cell, action, window, cx)).ok();
            };

        let full_screen = self.model.full_screen_run();
        self.sync_live_input(&metrics, full_screen.is_some(), cx);
        // A comparison of two runs takes the place of the cells (spec §3.6).
        let comparison = match full_screen {
            None if self.comparison.is_some() => Some(self.comparison_element(cx)),
            _ => None,
        };
        // Rows of the chrome: the in-place editor, the run history.
        self.update_pane_rows(cx);
        // The frame: visible cells, their output rows, and the lines to fetch (spec §8.2).
        let overdraw = self
            .body
            .get()
            .map_or(0, |body| units(f32::from(body.height)).saturating_mul(OVERDRAW_VIEWPORTS));
        let frame = if full_screen.is_none() && comparison.is_none() {
            self.model.frame(overdraw)
        } else {
            Default::default()
        };
        self.send(frame.requests);
        self.schedule_fetch_retry(cx);
        self.rich_work(window, cx);
        // The tables shown keep focus handles (keyboard sorting and copy); the focused one
        // keeps its own while it is scrolled away.
        let mut tables: Vec<TableKey> = Vec::new();
        for cell in frame.cells.iter().filter(|cell| cell.items_top.is_some()) {
            for (block, _) in self.model.blocks(cell.id) {
                let key = match block {
                    Block::Item { item } => TableKey::Item(item),
                    Block::Recognized { run } => TableKey::Run(run),
                    Block::Switch { .. } => continue,
                };
                if self.model.rich().table(key).is_some() {
                    tables.push(key);
                }
            }
        }
        for key in &tables {
            self.table_focus.entry(*key).or_insert_with(|| cx.focus_handle());
        }
        let focused_table =
            self.table_focus.iter().find(|(_, handle)| handle.is_focused(window)).map(|(k, _)| *k);
        self.table_focus.retain(|key, _| tables.contains(key) || Some(*key) == focused_table);
        let rich_view = cx.weak_entity();
        let on_rich: RichHandler = Rc::new(move |action, window, cx| {
            rich_view.update(cx, |pane, cx| pane.on_rich_action(action, window, cx)).ok();
        });
        let current_item = match self.item_stop {
            Some(Stop::Item(found)) => Some(found.item),
            _ => None,
        };
        // Error items are announced once each (spec §8.5), at most one a second; those the
        // document no longer holds are forgotten.
        let model = &self.model;
        self.announced.retain(|item| model.has_item(*item));
        let announce_left =
            usize::from(self.last_announcement.is_none_or(|at| at.elapsed() >= ANNOUNCE_INTERVAL));
        let outputs: Vec<Vec<OutputRow>> = frame
            .cells
            .iter()
            .map(|cell| self.model.output_rows(cell.id, cell.output_rows.clone()))
            .collect();
        // The headers shown take the keyboard through handles the pane keeps; the current
        // cell keeps its handle (and an anchor that holds the focus) while it is not shown.
        let focus: HashMap<CellId, FocusHandle> = frame
            .cells
            .iter()
            .map(|cell| (cell.id, self.cell_handle(cell.id, window, cx)))
            .collect();
        let kept = self.current;
        self.cell_focus.retain(|cell, _| focus.contains_key(cell) || Some(*cell) == kept);
        let editing =
            self.editing.as_ref().map(|edit| (edit.cell, edit.field.clone(), edit.markdown));

        // Spec §4.6: another window typed into this pane's kernel session in the last 10 s; a
        // restarted kernel is another session, of which nothing was said yet.
        self.typing.follow(self.model.kernel().map(|info| info.id));
        let typing = self.typing.shown(now).then_some(TYPING_TEXT);
        let announce_typing = self.typing.announce(now);
        let mut shown = PaneText {
            header: header.clone(),
            typing: typing.map(str::to_owned),
            ..PaneText::default()
        };
        let current = self.current_place();
        let mut painter = Painter {
            model: &self.model,
            theme: &self.theme,
            terminal_theme: &self.terminal_theme,
            font: &self.font,
            font_size: self.font_size,
            metrics,
            row_px: self.row_px,
            cols: self.model.geometry().cols,
            grids: &mut self.grids,
            screens: &mut self.screens,
            used_grids: HashSet::new(),
            used_screens: HashSet::new(),
            shown: &mut shown,
            capture: self.attached.map(|run| (run, &self.live)),
            highlight: self.find.as_ref().and_then(|bar| bar.find.as_ref()).map(Find::query),
            line_matches: HashMap::new(),
            current: current.as_ref(),
            app: cx,
            focus: &focus,
            current_cell: self.current,
            editing,
            history: self.history,
            selected: &self.selected,
            this: self.this.clone(),
            tracked: HashSet::new(),
            items: ItemPainter {
                store: self.model.rich(),
                images: &self.images,
                focus: &self.table_focus,
                focused: focused_table,
                current: current_item,
                announced: &mut self.announced,
                announce_left,
                font: &self.font,
                font_size: self.font_size,
                row_px: self.row_px,
                cell_px: f32::from(metrics.cell_width),
                cols: self.model.geometry().cols,
                on_action: on_rich,
            },
        };
        let body = match (full_screen, comparison) {
            (Some(run), _) => painter.full_screen(run),
            (None, Some(comparison)) => comparison,
            (None, None) => {
                let cells: Vec<AnyElement> = frame
                    .cells
                    .iter()
                    .zip(outputs)
                    .map(|(cell, rows)| painter.cell(cell, rows, now, &on_action))
                    .collect();
                painter.cells_region(cells)
            }
        };
        let announced_now = painter.items.announce_left < announce_left;
        let (used_grids, used_screens) = (painter.used_grids, painter.used_screens);
        // The current cell's handle stays in the tree when no element of the frame holds it
        // (the cell is scrolled away, or it is a notice), so that the keys still reach the pane.
        let tracked = painter.tracked;
        let anchor = kept
            .filter(|cell| !tracked.contains(cell))
            .and_then(|cell| self.cell_focus.get(&cell))
            .map(|(handle, _)| div().track_focus(handle));
        if announced_now {
            self.last_announcement = Some(Instant::now());
        }
        self.grids.retain(|id, _| used_grids.contains(id));
        self.screens.retain(|key, _| used_screens.contains(key));
        self.shown = shown;

        // The output keeps clear of the clipboard question's bar: its region, and so the
        // terminal size, ends above it.
        let inset = if self.clipboard_bar.is_some() { self.clipboard_inset.get() } else { px(0.) };
        let measured = Rc::clone(&self.body);
        let pane = cx.weak_entity();
        let measure = canvas(
            move |bounds, _window, cx| {
                if measured.get() != Some(bounds.size) {
                    measured.set(Some(bounds.size));
                    // A new size changes the layout and the terminal size this pane wants. A
                    // view cannot be invalidated while the window draws, so the pane is told
                    // after the frame.
                    cx.defer(move |cx| {
                        pane.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom(inset);

        // The clipboard question lies over the bottom of the body, in the room the inset
        // leaves: the bar never moves. Its height is measured where it is painted.
        let bar = self.clipboard_bar.clone().map(|bar| {
            let height = Rc::clone(&self.clipboard_inset);
            let this = cx.weak_entity();
            let watch = canvas(
                move |bounds, _window, cx| {
                    if height.get() != bounds.size.height {
                        height.set(bounds.size.height);
                        cx.defer(move |cx| {
                            this.update(cx, |_, cx| cx.notify()).ok();
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full();
            div().absolute().left_0().right_0().bottom_0().child(watch).child(bar)
        });

        let body = div()
            .id("console.pane.body")
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .pb(inset)
            .on_scroll(
                cx.listener(|pane, event: &ScrollEvent, _window, cx| pane.on_scroll(event, cx)),
            )
            .on_drop(cx.listener(Self::on_file_drop))
            .child(measure)
            .child(body)
            .children(anchor)
            .children(bar);

        let pane = self.pane_id();
        let node_id: SharedString = match pane {
            Some(pane) => pane_node_id(pane).into(),
            None => pane_id::PANE.into(),
        };
        let selector = node_id.to_string();
        let buttons: Vec<AnyElement> = match pane {
            Some(pane) => self
                .chrome
                .actions
                .iter()
                .map(|action| self.action_button(pane, *action, cx))
                .collect(),
            None => Vec::new(),
        };
        let frame = if self.chrome.focused { color::FOCUSED } else { color::BORDER };
        let find_bar = self.find.as_ref().map(|bar| {
            let excerpt = current.as_ref().map(|place| place.excerpt.as_str());
            let status = find::status_text(bar.find.as_ref(), bar.field.read(cx).text(), excerpt);
            let status = self.with_item_matches(status);
            let on_case = cx.listener(|pane, _: &ClickEvent, _, cx| pane.toggle_find_case(cx));
            let on_more = cx.listener(|pane, _: &ClickEvent, _, cx| pane.keep_searching(cx));
            find::bar_element(bar, status, on_case, on_more)
        });
        // The pane's commands are handled while they apply, so that the palette lists them
        // only then (`super::commands`).
        let find_open = self.find.is_some();
        let takes_keys = self.takes_keys();
        let running = self.model.running_run().is_some();
        let last = self.last_command().map(|(cell, run)| (cell, run.is_some_and(Run::is_finished)));
        let last_output = last
            .and_then(|(cell, _)| self.model.output_of(cell))
            .is_some_and(|(_, size)| size.lines > size.first_line);
        let last_finished = last.is_some_and(|(_, finished)| finished);
        let run_again = last_finished && self.model.can_run();
        let copy_output = last_finished && last_output;
        let element = div()
            .id(node_id.clone())
            .accessibility_id(node_id)
            .debug_selector(move || selector)
            .role(Role::Group)
            .aria_label(header.clone())
            .track_focus(&self.focus)
            .key_context(find::PANE_CONTEXT)
            .on_action(cx.listener(|pane, _: &OpenFind, window, cx| {
                if let Some(scope) = pane.surface_scope() {
                    pane.open_find(scope, window, cx);
                }
            }))
            .on_action(cx.listener(|pane, _: &FindInCell, window, cx| {
                if let Some(scope) = pane.cell_scope() {
                    pane.open_find(scope, window, cx);
                }
            }))
            .when(find_open, |element| {
                element
                    .on_action(cx.listener(|pane, _: &FindNext, _, cx| pane.find_step(true, cx)))
                    .on_action(
                        cx.listener(|pane, _: &FindPrevious, _, cx| pane.find_step(false, cx)),
                    )
                    .on_action(
                        cx.listener(|pane, _: &CloseFind, window, cx| pane.close_find(window, cx)),
                    )
                    .on_action(
                        cx.listener(|pane, _: &ToggleFindCase, _, cx| pane.toggle_find_case(cx)),
                    )
            })
            .on_action(
                cx.listener(|pane, _: &FocusEditor, window, cx| pane.focus_editor(window, cx)),
            )
            .on_action(cx.listener(|pane, _: &GoToCellStart, _, cx| {
                pane.navigate(NotebookModel::go_to_cell_start, cx);
            }))
            .on_action(cx.listener(|pane, _: &GoToCellEnd, _, cx| {
                pane.navigate(NotebookModel::go_to_cell_end, cx);
            }))
            .on_action(cx.listener(|pane, _: &GoToNotebookStart, _, cx| {
                pane.navigate(NotebookModel::go_to_notebook_start, cx);
            }))
            .on_action(cx.listener(|pane, _: &GoToNotebookEnd, _, cx| {
                pane.navigate(NotebookModel::scroll_to_end, cx);
            }))
            // Ctrl+Home and Ctrl+End in an input editor (the pane's, or the find field) that is
            // already at the start or end of its text come here (the editor passes them on).
            .on_action(cx.listener(|pane, _: &MoveTextStart, _, cx| {
                pane.navigate(NotebookModel::go_to_cell_start, cx);
            }))
            .on_action(cx.listener(|pane, _: &MoveTextEnd, _, cx| {
                pane.navigate(NotebookModel::go_to_cell_end, cx);
            }))
            .when(takes_keys, |element| {
                element
                    .on_action(cx.listener(|pane, _: &FocusRunningProgram, window, cx| {
                        pane.focus_running_program(window, cx)
                    }))
                    .on_action(cx.listener(|pane, _: &SendEscape, _, cx| pane.send_escape(cx)))
                    .on_action(cx.listener(|pane, _: &SendNextKey, window, cx| {
                        pane.send_next_key(window, cx)
                    }))
            })
            .when(running, |element| {
                element.on_action(cx.listener(|pane, _: &InterruptRun, _, _| pane.interrupt_run()))
            })
            .when(last.is_some(), |element| {
                element.on_action(cx.listener(|pane, _: &CopyLastCommand, window, cx| {
                    pane.last_command_action(CellAction::CopyCommand, window, cx)
                }))
            })
            .when(run_again, |element| {
                element.on_action(cx.listener(|pane, _: &RunLastAgain, window, cx| {
                    pane.last_command_action(CellAction::RunAgain, window, cx)
                }))
            })
            .when(copy_output, |element| {
                element.on_action(
                    cx.listener(|pane, _: &CopyLastOutput, _, cx| pane.copy_last_output(cx)),
                )
            })
            .when(last_output, |element| {
                element.on_action(cx.listener(|pane, _: &ToggleLastOutput, window, cx| {
                    pane.last_command_action(CellAction::ToggleCollapse, window, cx)
                }))
            })
            .map(|element| self.cell_commands(element, cx))
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .border_1()
            .border_color(rgb(frame))
            .child(
                // In a narrow pane the buttons wrap onto further lines rather than being cut
                // off: every one of them, the menu last, stays visible and can be clicked.
                div()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .pr_1()
                    .border_b_1()
                    .border_color(rgb(color::BORDER))
                    .overflow_hidden()
                    .child(pane_header_element(&header))
                    .children(typing.map(|text| typing_element(text, announce_typing)))
                    .children(buttons),
            )
            .children(find_bar)
            .child(body)
            .child(
                identified(pane_id::EDITOR)
                    .flex_none()
                    .border_t_1()
                    .border_color(rgb(color::BORDER))
                    .child(self.editor.clone()),
            );
        #[cfg(feature = "profile")]
        let element = crate::profile::Timed::new(element, profiled);
        element
    }
}

impl NotebookPane {
    /// One button of the pane header: a tab stop that emits its [`PaneAction`] on click, Enter,
    /// or Space (spec §8.5).
    fn action_button(
        &self,
        pane: PaneId,
        action: PaneAction,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = pane_action_id(pane, action);
        let label = action.label(self.chrome.maximized);
        let face = action.face(self.chrome.maximized);
        div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id.clone())
            .debug_selector(move || id)
            .role(Role::Button)
            .aria_label(label)
            .tab_index(0)
            .flex_none()
            .px_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(color::BORDER))
            .focus(|style| style.border_color(rgb(color::FOCUSED)))
            .text_xs()
            .text_color(rgb(color::BUTTON_TEXT))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(PaneEvent::Action(action))))
            .child(face)
            .into_any_element()
    }
}

/// What the cell commands' availability depends on, for one frame.
struct CellCommands {
    /// The document is here: cells can be inserted, the last one gone to.
    document: bool,
    /// The current cell, if any (none while a comparison is open).
    current: Option<CellId>,
    /// The current cell is a command cell that may be run now.
    run: bool,
    /// It can be edited in place.
    edit: bool,
    /// Its latest run is queued.
    cancel: bool,
    /// The run it shows has output to clear.
    clear: bool,
    /// It has earlier runs.
    history: bool,
    /// Two of its runs can be compared.
    compare: bool,
    /// It can move up.
    up: bool,
    /// It can move down.
    down: bool,
    /// It can be deleted.
    delete: bool,
    /// It is a command cell: it can be selected for *Run the selection*.
    select: bool,
    /// It shows a run, which can be pinned and bookmarked.
    marks: bool,
}

impl NotebookPane {
    // ---- the current cell (spec §3.4, §3.6, §3.7, §8.5; `super::commands`) -----------------

    /// The cell the cell commands act on, while it is in the document.
    #[must_use]
    pub fn current_cell(&self) -> Option<CellId> {
        self.current.filter(|cell| self.model.cell(*cell).is_some())
    }

    /// The cell edited in place, if one is.
    #[must_use]
    pub fn editing_cell(&self) -> Option<CellId> {
        self.editing.as_ref().map(|edit| edit.cell)
    }

    /// The editor of the cell edited in place, if one is.
    #[must_use]
    pub fn cell_editor(&self) -> Option<&Entity<InputEditor>> {
        self.editing.as_ref().map(|edit| &edit.field)
    }

    /// The cell whose run history is open.
    #[must_use]
    pub fn history_cell(&self) -> Option<CellId> {
        self.history
    }

    /// The comparison of two runs, while it is open.
    #[must_use]
    pub fn comparison(&self) -> Option<&Comparison> {
        self.comparison.as_ref()
    }

    /// What the cell commands can do now.
    fn cell_command_state(&self) -> CellCommands {
        let document = self.model.document();
        let current = self.current_cell().filter(|_| self.comparison.is_none());
        let mut state = CellCommands {
            document: document.is_some() && self.comparison.is_none(),
            current,
            run: false,
            edit: false,
            cancel: false,
            clear: false,
            history: false,
            compare: false,
            up: false,
            down: false,
            delete: false,
            select: false,
            marks: false,
        };
        let (Some(document), Some(cell)) = (document, current) else { return state };
        let Some(found) = self.model.cell(cell) else { return state };
        let latest = match &found.kind {
            CellKind::Command(command) => command.runs.last().and_then(|run| document.run(*run)),
            _ => None,
        };
        let in_progress = latest.is_some_and(|run| !run.is_finished());
        match &found.kind {
            CellKind::Command(command) => {
                let text = command.draft.as_deref().unwrap_or(&command.text);
                state.run = self.model.can_run() && !in_progress && !text.trim().is_empty();
                state.edit = true;
                state.cancel = latest.is_some_and(|run| run.status == RunStatus::Queued);
                let shown = self.model.shown_run(cell);
                state.clear = shown.and_then(|run| document.run(run)).is_some_and(|run| {
                    run.is_finished() && run.output.lines > run.output.first_line
                });
                state.history = command.runs.len() > 1;
                let runs: Vec<&Run> =
                    command.runs.iter().filter_map(|run| document.run(*run)).collect();
                state.compare = shown.is_some_and(|shown| compare_pair(&runs, shown).is_some());
                state.select = true;
                state.marks = !command.runs.is_empty();
            }
            CellKind::Markdown { .. } => state.edit = true,
            CellKind::Output(_) | CellKind::System(_) => {}
        }
        state.up = self.model.move_target(cell, true).is_some();
        state.down = self.model.move_target(cell, false).is_some();
        state.delete = !in_progress;
        state
    }

    /// The pane's element with the cell commands that apply now (the palette lists those only).
    fn cell_commands(&self, element: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        let state = self.cell_command_state();
        let comparing = self.comparison.is_some();
        element
            .when(state.document, |element| {
                element
                    .on_action(cx.listener(|pane, _: &FocusPreviousCell, window, cx| {
                        pane.focus_previous_cell(window, cx);
                    }))
                    .on_action(cx.listener(|pane, _: &InsertCommandAbove, window, cx| {
                        pane.insert_cell(false, true, window, cx);
                    }))
                    .on_action(cx.listener(|pane, _: &InsertCommandBelow, window, cx| {
                        pane.insert_cell(false, false, window, cx);
                    }))
                    .on_action(cx.listener(|pane, _: &InsertMarkdownAbove, window, cx| {
                        pane.insert_cell(true, true, window, cx);
                    }))
                    .on_action(cx.listener(|pane, _: &InsertMarkdownBelow, window, cx| {
                        pane.insert_cell(true, false, window, cx);
                    }))
            })
            .when(state.current.is_some(), |element| {
                element
                    .on_action(cx.listener(|pane, _: &FocusNextCell, window, cx| {
                        pane.focus_next_cell(window, cx);
                    }))
                    .on_action(cx.listener(|pane, _: &RunFromHere, _, cx| {
                        pane.ask_batch(BatchKind::FromHere, cx);
                    }))
            })
            .when(state.document, |element| {
                element.on_action(cx.listener(|pane, _: &RunAll, _, cx| {
                    pane.ask_batch(BatchKind::All, cx);
                }))
            })
            .when(state.document && !self.selected.is_empty(), |element| {
                element.on_action(cx.listener(|pane, _: &RunSelection, _, cx| {
                    pane.ask_batch(BatchKind::Selection, cx);
                }))
            })
            .when(state.select, |element| {
                element.on_action(cx.listener(|pane, _: &SelectCell, _, cx| {
                    if let Some(cell) = pane.current_cell() {
                        pane.toggle_selected(cell, cx);
                    }
                }))
            })
            .when(state.marks, |element| {
                element
                    .on_action(cx.listener(|pane, _: &PinRun, _, cx| {
                        if let Some(cell) = pane.current_cell() {
                            let requests = pane.toggle_mark(cell, true);
                            pane.send(requests);
                            cx.notify();
                        }
                    }))
                    .on_action(cx.listener(|pane, _: &BookmarkRun, _, cx| {
                        if let Some(cell) = pane.current_cell() {
                            let requests = pane.toggle_mark(cell, false);
                            pane.send(requests);
                            cx.notify();
                        }
                    }))
            })
            .when(state.run, |element| {
                element.on_action(cx.listener(|pane, _: &RunCell, window, cx| {
                    if let Some(cell) = pane.current_cell() {
                        pane.run_cell(cell, window, cx);
                    }
                }))
            })
            .when(state.edit, |element| {
                element.on_action(cx.listener(|pane, _: &EditCell, window, cx| {
                    if let Some(cell) = pane.current_cell() {
                        pane.edit_cell(cell, window, cx);
                    }
                }))
            })
            .when(state.cancel, |element| {
                element.on_action(cx.listener(|pane, _: &CancelCellRun, window, cx| {
                    if let Some(cell) = pane.current_cell() {
                        pane.on_cell_action(cell, CellAction::Cancel, window, cx);
                    }
                }))
            })
            .when(state.clear, |element| {
                element.on_action(cx.listener(|pane, _: &ClearCellOutput, _, cx| {
                    pane.clear_current_output(cx);
                }))
            })
            .when(state.history, |element| {
                element.on_action(cx.listener(|pane, _: &ShowRunHistory, _, cx| {
                    if let Some(cell) = pane.current_cell() {
                        pane.toggle_history(cell, cx);
                    }
                }))
            })
            .when(state.compare, |element| {
                element.on_action(cx.listener(|pane, _: &CompareRuns, window, cx| {
                    if let Some(cell) = pane.current_cell() {
                        pane.start_comparison(cell, window, cx);
                    }
                }))
            })
            .when(comparing, |element| {
                element.on_action(cx.listener(|pane, _: &CloseComparison, window, cx| {
                    pane.close_comparison(window, cx);
                }))
            })
            .when(state.up, |element| {
                element.on_action(cx.listener(|pane, _: &MoveCellUp, _, cx| {
                    pane.move_current(true, cx);
                }))
            })
            .when(state.down, |element| {
                element.on_action(cx.listener(|pane, _: &MoveCellDown, _, cx| {
                    pane.move_current(false, cx);
                }))
            })
            .when(state.delete, |element| {
                element.on_action(cx.listener(|pane, _: &DeleteCell, window, cx| {
                    pane.delete_current(window, cx);
                }))
            })
    }

    /// The focus handle of `cell`'s header (or Markdown box); made on first use.
    fn cell_handle(
        &mut self,
        cell: CellId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        if let Some((handle, _)) = self.cell_focus.get(&cell) {
            return handle.clone();
        }
        let handle = cx.focus_handle();
        // The keyboard in the cell's header, a button of it included, makes it current.
        let subscription = cx.on_focus_in(&handle, window, move |pane, _, cx| {
            pane.current = Some(cell);
            cx.notify();
        });
        self.cell_focus.insert(cell, (handle.clone(), subscription));
        handle
    }

    /// Gives the keyboard to `cell`'s header, scrolled into the pane; it becomes current.
    fn focus_cell(&mut self, cell: CellId, window: &mut Window, cx: &mut Context<Self>) {
        self.model.reveal_cell(cell);
        let handle = self.cell_handle(cell, window, cx);
        window.focus(&handle, cx);
        self.current = Some(cell);
        self.draft.scroll_dirty = true;
        if !self.draft.pending {
            self.schedule_draft_save(cx);
        }
        cx.notify();
    }

    /// *Go to the previous cell*: from the input editor, the last cell.
    fn focus_previous_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = match self.current_cell() {
            Some(cell) => self.model.cell_before(cell),
            None => self.model.last_cell(),
        };
        if let Some(cell) = target {
            self.focus_cell(cell, window, cx);
        }
    }

    /// *Go to the next cell*: from the last cell, the input editor.
    fn focus_next_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.current_cell() else { return };
        match self.model.cell_after(cell) {
            Some(next) => self.focus_cell(next, window, cx),
            None => {
                self.current = None;
                self.focus_editor(window, cx);
            }
        }
    }

    /// Runs `cell` again (spec §3.6): the text being edited when it is, else its draft or its
    /// text. The cell shows its latest run again.
    fn run_cell(&mut self, cell: CellId, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.as_ref().is_some_and(|edit| edit.cell == cell && !edit.markdown) {
            self.commit_edit(None, true, window, cx);
            return;
        }
        self.on_cell_action(cell, CellAction::RunAgain, window, cx);
    }

    /// Opens `cell`'s editor in place (spec §3.6, §3.7): a command's draft or text, a Markdown
    /// cell's source. Enter runs a command and keeps a note; Escape keeps either without
    /// running; Shift+Enter breaks the line.
    fn edit_cell(&mut self, cell: CellId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(found) = self.model.cell(cell) else { return };
        let (text, markdown) = match &found.kind {
            CellKind::Command(command) => {
                (command.draft.clone().unwrap_or_else(|| command.text.clone()), false)
            }
            CellKind::Markdown { source } => (source.clone(), true),
            CellKind::Output(_) | CellKind::System(_) => return,
        };
        if let Some(edit) = self.editing.take() {
            if edit.cell == cell {
                window.focus(&edit.field.focus_handle(cx), cx);
                self.editing = Some(edit);
                return;
            }
            self.editing = Some(edit);
            self.commit_edit(None, false, window, cx);
        }
        let field = cx.new(InputEditor::new);
        let kernel = if markdown { "Note" } else { "Edit" };
        let prompt = Prompt { kernel: kernel.to_owned(), cwd: String::new() };
        field.update(cx, |field, cx| {
            field.set_prompt(prompt, cx);
            field.set_text(&text, cx);
        });
        let subscription = cx.subscribe_in(&field, window, Self::on_cell_editor);
        window.focus(&field.focus_handle(cx), cx);
        self.editing = Some(CellEdit { cell, field, markdown, _subscription: subscription });
        self.current = Some(cell);
        self.model.reveal_cell(cell);
        cx.notify();
    }

    /// The in-place editor: Enter commits (a command runs), its lines change the cell's height.
    fn on_cell_editor(
        &mut self,
        field: &Entity<InputEditor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::Submit(text) => {
                let run = self.editing.as_ref().is_some_and(|edit| !edit.markdown);
                self.commit_edit(Some(text.clone()), run, window, cx);
            }
            EditorEvent::CompletionRequested { id, .. } => {
                let id = *id;
                field.update(cx, |field, cx| {
                    field.supply_completions(id, no_completions(), window, cx);
                });
            }
            EditorEvent::HistoryRequested(request) => {
                let id = request.id;
                field.update(cx, |field, cx| {
                    field.supply_history(id, HistoryPage::default(), window, cx);
                });
            }
            EditorEvent::DraftChanged => cx.notify(),
            EditorEvent::Interrupt => {}
        }
    }

    /// Ends editing in place: the text (the editor's, unless `text` is given) becomes the
    /// cell's text, draft or source when it changed, and with `run` the command runs it in
    /// place (spec §3.6 "Edit and run"). The cell's header gets the keyboard back.
    fn commit_edit(
        &mut self,
        text: Option<String>,
        run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.editing.take() else { return };
        let text = text.unwrap_or_else(|| edit.field.read(cx).text().to_owned());
        let document = self.model.document();
        let found = document.and_then(|d| d.cell(edit.cell)).map(|cell| {
            let unchanged = match &cell.kind {
                CellKind::Command(command) => {
                    command.draft.as_deref().unwrap_or(&command.text) == text
                }
                CellKind::Markdown { source } => *source == text,
                CellKind::Output(_) | CellKind::System(_) => true,
            };
            (cell.revision, unchanged)
        });
        let (Some(document), Some((revision, unchanged))) = (document.map(Document::id), found)
        else {
            self.focus_editor(window, cx);
            return;
        };
        let cell = edit.cell;
        let runs = run && !edit.markdown;
        let request = match (runs, unchanged) {
            (true, true) => Some(DaemonRequest::RunAgain { document, cell, revision }),
            (true, false) => Some(DaemonRequest::EditAndRun { document, cell, revision, text }),
            (false, false) => Some(DaemonRequest::EditCell { document, cell, revision, text }),
            (false, true) => None,
        };
        if runs {
            self.model.forget_reveal();
            self.model.show_run(cell, None);
        }
        self.send(request.into_iter().collect());
        self.focus_cell(cell, window, cx);
    }

    /// Inserts a command or Markdown cell above or below the current cell, or at the end of the
    /// notebook without one (spec §3.6 "Insert anywhere", §3.7); it is edited once it arrives.
    fn insert_cell(
        &mut self,
        markdown: bool,
        above: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(document) = self.model.document().map(Document::id) else { return };
        if self.editing.is_some() {
            self.commit_edit(None, false, window, cx);
        }
        let after = match self.current_cell() {
            Some(cell) if above => self.model.cell_before(cell),
            Some(cell) => Some(cell),
            None => self.model.last_cell(),
        };
        let displaced = self.model.cell_following(after);
        let content = if markdown {
            NewCell::Markdown(String::new())
        } else {
            NewCell::Command(String::new())
        };
        self.inserting = Some(Inserting { after, displaced, markdown });
        self.send(vec![DaemonRequest::InsertCell { document, after, content }]);
        cx.notify();
    }

    /// Opens the editor of the cell this pane inserted, once the document has it: the empty
    /// cell of its kind where it was asked for.
    fn edit_inserted(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(wait) = self.inserting else { return };
        let Some(cell) =
            self.model.cell_following(wait.after).filter(|cell| Some(*cell) != wait.displaced)
        else {
            return;
        };
        let fits = self.model.cell(cell).is_some_and(|found| match &found.kind {
            CellKind::Markdown { source } => wait.markdown && source.is_empty(),
            CellKind::Command(command) => {
                !wait.markdown && command.text.is_empty() && command.runs.is_empty()
            }
            CellKind::Output(_) | CellKind::System(_) => false,
        });
        if fits {
            self.inserting = None;
            self.edit_cell(cell, window, cx);
        }
    }

    /// Moves the current cell one place up or down (spec §3.6: no run changes).
    fn move_current(&mut self, up: bool, cx: &mut Context<Self>) {
        let (Some(cell), Some(document)) =
            (self.current_cell(), self.model.document().map(Document::id))
        else {
            return;
        };
        if let Some(after) = self.model.move_target(cell, up) {
            self.send(vec![DaemonRequest::MoveCell { document, cell, after }]);
        }
        cx.notify();
    }

    /// Deletes the current cell, after asking when it has runs (spec §3.4 "delete cell
    /// (confirmed if it has runs)"). The keyboard goes to the next cell, else the editor.
    fn delete_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.current_cell() else { return };
        let Some(found) = self.model.cell(cell) else { return };
        let runs = match &found.kind {
            CellKind::Command(command) => command.runs.len(),
            _ => 0,
        };
        if runs == 0 {
            self.delete_now(cell, window, cx);
            return;
        }
        let detail = format!(
            "Its {} and their output are deleted from the notebook.",
            crate::cell::format_count(runs as u64, "run", "runs")
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            "Delete this cell?",
            Some(&detail),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if matches!(answer.await, Ok(0)) {
                this.update_in(cx, |pane, window, cx| pane.delete_now(cell, window, cx)).ok();
            }
        })
        .detach();
    }

    fn delete_now(&mut self, cell: CellId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(document) = self.model.document() else { return };
        let Some(revision) = document.cell(cell).map(|found| found.revision) else { return };
        let document = document.id();
        let next = self.model.cell_after(cell).or_else(|| self.model.cell_before(cell));
        if self.editing.as_ref().is_some_and(|edit| edit.cell == cell) {
            self.editing = None;
        }
        if self.history == Some(cell) {
            self.history = None;
        }
        self.send(vec![DaemonRequest::DeleteCell { document, cell, revision }]);
        match next {
            Some(next) => self.focus_cell(next, window, cx),
            None => {
                self.current = None;
                self.focus_editor(window, cx);
            }
        }
    }

    /// Deletes the output of the run the current cell shows (spec §3.10 "Clear output": no
    /// confirmation for one run).
    fn clear_current_output(&mut self, cx: &mut Context<Self>) {
        let Some(cell) = self.current_cell() else { return };
        if let Some(run) = self.model.shown_run(cell) {
            self.send(vec![DaemonRequest::ClearRunOutput(run)]);
        }
        cx.notify();
    }

    // ---- runbooks: batches, the selection, marks (spec §3.4, §3.6, §3.7) -------------------

    /// The cells selected for *Run the selection*, in no particular order.
    #[must_use]
    pub fn selected_cells(&self) -> &BTreeSet<CellId> {
        &self.selected
    }

    /// Adds `cell` to the selection, or takes it out.
    fn toggle_selected(&mut self, cell: CellId, cx: &mut Context<Self>) {
        if !self.selected.remove(&cell) {
            self.selected.insert(cell);
        }
        self.current = Some(cell);
        cx.notify();
    }

    /// Asks the window to confirm a batch of `kind` (spec §3.6): its commands, in order, at
    /// their revisions. Nothing runs here.
    fn ask_batch(&mut self, kind: BatchKind, cx: &mut Context<Self>) {
        let (Some(document), Some(surface)) = (self.model.document(), self.surface_id()) else {
            return;
        };
        let cells = batch_cells(document, kind, self.current_cell(), &self.selected);
        let notice = if cells.is_empty() {
            Some("There is no command to run: a command that runs now is left out.".to_owned())
        } else if cells.len() > MAX_BATCH_CELLS {
            Some(format!(
                "A batch runs at most {MAX_BATCH_CELLS} commands; this one has {}.",
                cells.len()
            ))
        } else {
            None
        };
        if let Some(text) = notice {
            cx.emit(PaneEvent::Notice(text));
            return;
        }
        let imported = any_imported(document, &cells);
        let batch = RunBatch { kind, surface, document: document.id(), cells, imported };
        cx.emit(PaneEvent::RunBatch(batch));
    }

    /// The window sent `batch` after the user confirmed it: the pane says how it ends. A
    /// selection that ran is cleared.
    pub fn watch_batch(&mut self, batch: &RunBatch, cx: &mut Context<Self>) {
        let Some(document) = self.model.document() else { return };
        self.batch = Some(BatchWatch::new(batch, document));
        if batch.kind == BatchKind::Selection {
            self.selected.clear();
        }
        cx.notify();
    }

    /// The daemon answered this pane's batch: the runs it queued (the pane follows them), or
    /// `None` when it refused the batch, which ends the watch (the window's notice says why).
    pub fn batch_answered(
        &mut self,
        runs: Option<Vec<RunId>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(runs) = runs else {
            self.batch = None;
            cx.notify();
            return;
        };
        if let Some(watch) = self.batch.as_mut() {
            // The batch this grace is for: a later batch has its own.
            let first = runs.first().copied();
            watch.queued(runs);
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(BATCH_GRACE).await;
                this.update_in(cx, |pane, window, cx| {
                    if let Some(watch) = pane.batch.as_mut()
                        && watch.first_run() == first
                    {
                        watch.stop_waiting();
                        pane.check_batch(window, cx);
                    }
                })
                .ok();
            })
            .detach();
        }
        self.check_batch(window, cx);
        cx.notify();
    }

    /// Says how the watched batch ended, once it has: where it stopped (that cell is shown and
    /// becomes current; the keyboard goes there when it is in this pane), that every command
    /// ran, or that some were withdrawn.
    fn check_batch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(watch), Some(document)) = (&mut self.batch, self.model.document()) else {
            return;
        };
        let Some(outcome) = watch.outcome(document) else { return };
        let text = outcome.text(watch.kind, watch.len());
        self.batch = None;
        if let BatchOutcome::Stopped { cell, .. } = outcome {
            if self.contains_focus(window, cx) {
                self.focus_cell(cell, window, cx);
            } else {
                self.model.reveal_cell(cell);
                self.current = Some(cell);
            }
        }
        cx.emit(PaneEvent::Notice(text));
    }

    /// Pins (`pin`) or bookmarks the run `cell` shows, or takes that mark off (spec §3.4).
    fn toggle_mark(&self, cell: CellId, pin: bool) -> Vec<DaemonRequest> {
        let Some(document) = self.model.document() else { return Vec::new() };
        let latest = match document.cell(cell).map(|c| &c.kind) {
            Some(CellKind::Command(command)) => command.runs.last().copied(),
            _ => None,
        };
        let Some(run) = self.model.shown_run(cell).or(latest).and_then(|run| document.run(run))
        else {
            return Vec::new();
        };
        let marks = if pin {
            RunMarks { pinned: !run.marks.pinned, ..run.marks }
        } else {
            RunMarks { bookmarked: !run.marks.bookmarked, ..run.marks }
        };
        vec![DaemonRequest::SetRunMarks { document: document.id(), run: run.id, marks }]
    }

    /// Shows run `run` in its cell and gives that cell the keyboard (a bookmark chosen, spec
    /// §3.4).
    pub fn go_to_run(&mut self, run: RunId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.model.document().and_then(|d| d.run(run)).map(|r| r.cell) else {
            return;
        };
        self.model.show_run(cell, Some(run));
        self.focus_cell(cell, window, cx);
    }

    /// Opens or closes `cell`'s run history (spec §3.6).
    fn toggle_history(&mut self, cell: CellId, cx: &mut Context<Self>) {
        self.history = if self.history == Some(cell) { None } else { Some(cell) };
        self.current = Some(cell);
        cx.notify();
    }

    /// Shows run `run` of `cell` in the cell: its output, fetched as needed (spec §3.6 "one
    /// click away").
    pub fn show_run(&mut self, cell: CellId, run: RunId, cx: &mut Context<Self>) {
        self.model.show_run(cell, Some(run));
        self.current = Some(cell);
        cx.notify();
    }

    /// Rows of the chrome the pane draws for its own reasons: the in-place editor and the run
    /// history (the model adds rendered Markdown).
    fn update_pane_rows(&mut self, cx: &App) {
        let mut wanted: Vec<(CellId, u64)> = Vec::new();
        if let Some(edit) = &self.editing {
            let lines = edit.field.read(cx).text().split('\n').count() as u64 + 1;
            let own = self.model.cell(edit.cell).map_or(0, |cell| match &cell.kind {
                CellKind::Markdown { source } => source.lines().count().max(1) as u64,
                _ => 0,
            });
            wanted.push((edit.cell, lines.saturating_sub(own)));
        }
        if let Some(cell) = self.history {
            let runs = self.model.cell(cell).map_or(0, |found| match &found.kind {
                CellKind::Command(command) => command.runs.len().min(super::runs::HISTORY_ROWS),
                _ => 0,
            });
            let rows = runs as u64 + 1;
            match wanted.iter_mut().find(|(at, _)| *at == cell) {
                Some((_, extra)) => *extra += rows,
                None => wanted.push((cell, rows)),
            }
        }
        for cell in std::mem::take(&mut self.rows_for) {
            if !wanted.iter().any(|(at, _)| *at == cell) {
                self.model.set_pane_rows(cell, 0);
            }
        }
        for (cell, rows) in &wanted {
            // A command cell's header may wrap its facts onto a second line (a long directory,
            // the earlier runs, the run shown): two rows more keep it clear of what is below.
            let command = self
                .model
                .cell(*cell)
                .is_some_and(|found| matches!(found.kind, CellKind::Command(_)));
            self.model.set_pane_rows(*cell, (*rows).max(1) + 2 * u64::from(command));
        }
        self.rows_for = wanted.into_iter().map(|(cell, _)| cell).collect();
    }

    /// Opens a link of a Markdown cell, as the user clicked it (spec §12.2: only on user
    /// action; `http`, `https`, `mailto`, `file` at once, others after asking, script and data
    /// targets never).
    pub fn open_link(&mut self, target: &str, window: &mut Window, cx: &mut Context<Self>) {
        match markdown::link_action(target) {
            LinkAction::Open => cx.open_url(target),
            LinkAction::Ask => {
                let shown = display_line(target, 200);
                let answer = window.prompt(
                    PromptLevel::Warning,
                    "Open this link?",
                    Some(&shown),
                    &["Open", "Cancel"],
                    cx,
                );
                let target = target.to_owned();
                cx.spawn(async move |_, cx| {
                    if matches!(answer.await, Ok(0)) {
                        cx.update(|cx| cx.open_url(&target));
                    }
                })
                .detach();
            }
            LinkAction::Refuse => {
                cx.emit(PaneEvent::Notice("Console does not open this link.".to_owned()));
            }
        }
    }

    // ---- comparing two runs (spec §3.6 "Compare runs", F-027) ------------------------------

    /// Compares the run `cell` shows with the run before it: both outputs are fetched whole
    /// (up to the diff's bounds) and compared off the window's thread.
    fn start_comparison(&mut self, cell: CellId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(document) = self.model.document() else { return };
        let Some(CellKind::Command(command)) = document.cell(cell).map(|found| &found.kind) else {
            return;
        };
        let runs: Vec<&Run> = command.runs.iter().filter_map(|run| document.run(*run)).collect();
        let Some(shown) = self.model.shown_run(cell) else { return };
        let Some((old, new)) = compare_pair(&runs, shown) else { return };
        let (Some(old_run), Some(new_run)) = (document.run(old), document.run(new)) else {
            return;
        };
        let text = |run: &Run| RunText::new(run.id, run.output.first_line, run.output.lines);
        let comparison = Comparison {
            cell,
            old: text(old_run),
            new: text(new_run),
            old_title: run_title(old_run),
            new_title: run_title(new_run),
            result: None,
            unified: false,
            top: 0,
        };
        self.comparison = Some(comparison);
        self.compare_task = None;
        self.current = Some(cell);
        self.ask_comparison(true, true);
        self.maybe_compare(cx);
        window.focus(&self.compare_focus, cx);
        cx.notify();
    }

    /// Asks for the next page of the texts named.
    fn ask_comparison(&mut self, old: bool, new: bool) {
        let Some(comparison) = self.comparison.as_mut() else { return };
        let mut requests = Vec::new();
        for (wanted, text) in [(old, &comparison.old), (new, &comparison.new)] {
            if wanted && !text.is_done() {
                requests.push(DaemonRequest::Fetch {
                    source: text.source(),
                    first_line: text.next,
                    max_lines: text.page(),
                });
            }
        }
        let sent = self.requests.as_ref().is_some_and(|sender| {
            requests.into_iter().all(|request| sender.try_send(request).is_ok())
        });
        if !sent && let Some(comparison) = self.comparison.as_mut() {
            comparison.old.failed |= old && !comparison.old.is_done();
            comparison.new.failed |= new && !comparison.new.is_done();
        }
    }

    /// Lines `first..` of `source` arrived: the comparison takes them when they continue one
    /// of its texts.
    fn compare_lines(
        &mut self,
        source: OutputSource,
        first: u64,
        lines: &[LogicalLine],
        cx: &mut Context<Self>,
    ) {
        let Some(comparison) = self.comparison.as_mut() else { return };
        let limits = DiffLimits::default();
        let old = comparison.old.source() == source && comparison.old.append(first, lines, limits);
        let new = comparison.new.source() == source && comparison.new.append(first, lines, limits);
        if old || new {
            self.ask_comparison(old, new);
            self.maybe_compare(cx);
            cx.notify();
        }
    }

    fn compare_failed(&mut self, source: OutputSource, first: u64, cx: &mut Context<Self>) {
        let Some(comparison) = self.comparison.as_mut() else { return };
        for text in [&mut comparison.old, &mut comparison.new] {
            if text.source() == source && text.next == first {
                text.failed = true;
                cx.notify();
            }
        }
    }

    /// Once both texts are here, compares them off the window's thread.
    fn maybe_compare(&mut self, cx: &mut Context<Self>) {
        let Some(comparison) = self.comparison.as_mut() else { return };
        let ready = comparison.old.is_done() && comparison.new.is_done() && !comparison.failed();
        if !ready || comparison.result.is_some() || self.compare_task.is_some() {
            return;
        }
        let old = std::mem::take(&mut comparison.old.lines);
        let new = std::mem::take(&mut comparison.new.lines);
        let work =
            cx.background_executor().spawn(async move { compare(old, new, DiffLimits::default()) });
        self.compare_task = Some(cx.spawn(async move |this, cx| {
            let compared = work.await;
            this.update(cx, |pane, cx| {
                if let Some(comparison) = pane.comparison.as_mut() {
                    comparison.result = Some(Arc::new(compared));
                }
                pane.compare_task = None;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Scrolls the comparison by `rows`, negative up.
    fn scroll_comparison(&mut self, rows: i64, cx: &mut Context<Self>) {
        let page = self.comparison_rows();
        let Some(comparison) = self.comparison.as_mut() else { return };
        let last = comparison.row_count().saturating_sub(page);
        let top = i64::try_from(comparison.top).unwrap_or(i64::MAX).saturating_add(rows);
        comparison.top = usize::try_from(top.max(0)).unwrap_or(0).min(last);
        cx.notify();
    }

    /// How many rows of the comparison fit the pane.
    fn comparison_rows(&self) -> usize {
        let height = self.body.get().map_or(400., |body| f32::from(body.height));
        ((height / self.row_px.max(1.)) as usize).saturating_sub(5).max(3)
    }

    /// Closes the comparison; the keyboard goes back to its cell.
    fn close_comparison(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(comparison) = self.comparison.take() else { return };
        self.compare_task = None;
        self.focus_cell(comparison.cell, window, cx);
    }

    fn set_unified(&mut self, unified: bool, cx: &mut Context<Self>) {
        if let Some(comparison) = self.comparison.as_mut() {
            comparison.unified = unified;
            comparison.top = 0;
        }
        cx.notify();
    }

    /// The comparison, in place of the cells: the two runs, what differs, and their lines side
    /// by side or as a diff, a page at a time.
    fn comparison_element(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let page = self.comparison_rows();
        let font = self.font.clone();
        let font_size = self.font_size;
        let row_px = self.row_px;
        let Some(comparison) = self.comparison.as_ref() else { return div().into_any_element() };
        let limits = DiffLimits::default();
        let status = match &comparison.result {
            Some(result) => summary(result, comparison.old.cut || comparison.new.cut, limits),
            None if comparison.failed() => "An output could not be loaded.".to_owned(),
            None => "Loading the outputs…".to_owned(),
        };
        let unified = comparison.unified;
        let buttons = div()
            .flex()
            .flex_wrap()
            .gap_1()
            .child(
                panel_button(pane_id::COMPARE_SIDE_BY_SIDE, "Side by side", Some(!unified))
                    .on_click(
                        cx.listener(|pane, _: &ClickEvent, _, cx| pane.set_unified(false, cx)),
                    ),
            )
            .child(
                panel_button(pane_id::COMPARE_UNIFIED, "Diff", Some(unified)).on_click(
                    cx.listener(|pane, _: &ClickEvent, _, cx| pane.set_unified(true, cx)),
                ),
            )
            .child(panel_button(pane_id::COMPARE_UP, "Previous page", None).on_click(cx.listener(
                move |pane, _: &ClickEvent, _, cx| pane.scroll_comparison(-(page as i64), cx),
            )))
            .child(panel_button(pane_id::COMPARE_DOWN, "Next page", None).on_click(cx.listener(
                move |pane, _: &ClickEvent, _, cx| pane.scroll_comparison(page as i64, cx),
            )))
            .child(panel_button(pane_id::COMPARE_CLOSE, "Close", None).on_click(
                cx.listener(|pane, _: &ClickEvent, window, cx| pane.close_comparison(window, cx)),
            ));
        // One row of either view: a mark (never colour alone, spec §8.5) and the line.
        let line_box = |text: String, mark: char, changed: bool| {
            let tint = if mark == '+' { color::ADDED } else { color::REMOVED };
            div()
                .h(px(row_px))
                .flex()
                .overflow_hidden()
                .whitespace_nowrap()
                .font(font.clone())
                .text_size(font_size)
                .when(changed, |row| row.bg(rgb(tint)))
                .child(div().flex_none().w(px(row_px)).child(mark.to_string()))
                .child(div().overflow_hidden().child(text))
        };
        let mut body = div().flex().flex_col().flex_1().min_h_0().overflow_hidden();
        if let Some(result) = &comparison.result {
            let top = comparison.top;
            // Untrusted output: one line, hidden characters made visible.
            let line = |lines: &[String], at: Option<usize>| {
                at.and_then(|at| lines.get(at))
                    .map(|text| display_line(text, COMPARE_LINE_COLS))
                    .unwrap_or_default()
            };
            if unified {
                let rows: Vec<(char, String)> = unified_rows(result)
                    .into_iter()
                    .skip(top)
                    .take(page)
                    .map(|(mark, at)| {
                        let lines = if mark == '+' { &result.new } else { &result.old };
                        (mark, line(lines, Some(at)))
                    })
                    .collect();
                let value: Vec<String> =
                    rows.iter().map(|(mark, text)| format!("{mark} {text}")).collect();
                body = body.child(
                    identified(pane_id::COMPARE_DIFF)
                        .role(Role::Label)
                        .aria_value(value.join("\n"))
                        .flex()
                        .flex_col()
                        .children(
                            rows.into_iter().map(|(mark, text)| line_box(text, mark, mark != ' ')),
                        ),
                );
            } else {
                let rows: Vec<_> = result.rows.iter().skip(top).take(page).copied().collect();
                // A row whose side has no line is blank and unmarked on that side.
                let side = |lines: &[String], at: Option<usize>, changed: bool| {
                    (line(lines, at), changed && at.is_some())
                };
                let old: Vec<(String, bool)> =
                    rows.iter().map(|row| side(&result.old, row.old, row.changed)).collect();
                let new: Vec<(String, bool)> =
                    rows.iter().map(|row| side(&result.new, row.new, row.changed)).collect();
                let column = |id: &'static str, lines: Vec<(String, bool)>, mark: char| {
                    let value: Vec<&str> = lines.iter().map(|(text, _)| text.as_str()).collect();
                    let value = value.join("\n");
                    identified(id)
                        .role(Role::Label)
                        .aria_value(value)
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .children(lines.into_iter().map(|(text, changed)| {
                            line_box(text, if changed { mark } else { ' ' }, changed)
                        }))
                };
                body = body.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(column(pane_id::COMPARE_OLD, old, '-'))
                        .child(column(pane_id::COMPARE_NEW, new, '+')),
                );
            }
        }
        let title = |text: String| div().overflow_hidden().whitespace_nowrap().child(text);
        let titles = div()
            .flex()
            .flex_col()
            .text_xs()
            .child(title(format!("− {}", comparison.old_title)))
            .child(title(format!("+ {}", comparison.new_title)));
        identified(pane_id::COMPARE)
            .role(Role::Group)
            .aria_label("Compare runs")
            .track_focus(&self.compare_focus)
            .on_key_down(cx.listener(|pane, event: &KeyDownEvent, window, cx| {
                let page = i64::try_from(pane.comparison_rows()).unwrap_or(1);
                match event.keystroke.key.as_str() {
                    "escape" => pane.close_comparison(window, cx),
                    "pageup" => pane.scroll_comparison(-page, cx),
                    "pagedown" => pane.scroll_comparison(page, cx),
                    "home" => pane.scroll_comparison(i64::MIN / 2, cx),
                    "end" => pane.scroll_comparison(i64::MAX / 2, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_1()
            .p(px(BODY_PADDING))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("console.pane.compare.title")
                            .role(Role::Heading)
                            .aria_level(3)
                            .aria_label("Compare runs")
                            .font_weight(FontWeight::BOLD)
                            .child("Compare runs"),
                    )
                    .child(buttons),
            )
            .child(titles)
            .child(
                identified(pane_id::COMPARE_SUMMARY)
                    .role(Role::Label)
                    .aria_value(status.clone())
                    .text_xs()
                    .text_color(rgb(color::MUTED))
                    .child(status),
            )
            .child(body)
            .into_any_element()
    }
}

/// Columns of a line a comparison shows; the rest of a longer line is cut.
const COMPARE_LINE_COLS: usize = 400;

/// A button of the comparison: a tab stop with a name; `pressed` for a view's toggle.
fn panel_button(id: &'static str, label: &'static str, pressed: Option<bool>) -> Stateful<Div> {
    identified(id)
        .role(Role::Button)
        .aria_label(label)
        .when_some(pressed, |button, pressed| button.aria_selected(pressed))
        .tab_index(0)
        .flex_none()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(rgb(color::BORDER))
        .focus(|style| style.border_color(rgb(color::FOCUSED)))
        .text_xs()
        .text_color(rgb(color::BUTTON_TEXT))
        .child(label)
}

/// An answer with no items: the editor closes its list.
fn no_completions() -> Completions {
    Completions { items: Vec::new(), truncated: false, kernel: KernelCompletion::Unavailable }
}

/// An element with one stable name for GPUI, assistive technology and tests.
fn identified(id: &'static str) -> Stateful<Div> {
    div().id(id).accessibility_id(id).debug_selector(|| id.to_owned())
}

/// The pane header: a heading named by its text (spec §3.1, §8.5). It keeps room for a few
/// words; the buttons wrap below it when the pane is narrower.
fn pane_header_element(text: &str) -> Stateful<Div> {
    identified(pane_id::HEADER)
        .role(Role::Heading)
        .aria_level(2)
        .aria_label(text.to_owned())
        .flex_1()
        .min_w(px(HEADER_MIN_WIDTH))
        .px_2()
        .py_1()
        .font_weight(FontWeight::BOLD)
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .child(text.to_owned())
}

/// Builds the elements of one frame; borrows what the pane holds.
struct Painter<'a> {
    model: &'a NotebookModel,
    theme: &'a CellTheme,
    terminal_theme: &'a Arc<TerminalTheme>,
    font: &'a Font,
    font_size: Pixels,
    metrics: CellMetrics,
    row_px: f32,
    cols: u32,
    grids: &'a mut HashMap<SharedString, GridCache>,
    screens: &'a mut HashMap<(RunId, usize), (u64, Arc<GridSnapshot>)>,
    used_grids: HashSet<SharedString>,
    used_screens: HashSet<(RunId, usize)>,
    shown: &'a mut PaneText,
    /// The run whose screen takes keys, and the capture that wraps it.
    capture: Option<(RunId, &'a Entity<LiveInput>)>,
    /// What the find bar looks for: its matches are marked in the output rows.
    highlight: Option<&'a SearchQuery>,
    /// The matches in each logical line shown in this frame, found once for all its rows;
    /// `None` for a line searched row by row. The line is held so its address stays its own.
    line_matches: HashMap<usize, LineMatches>,
    /// Where the find's current match is, marked besides the highlights.
    current: Option<&'a MatchPlace>,
    app: &'a App,
    /// The focus handles of the cells shown.
    focus: &'a HashMap<CellId, FocusHandle>,
    /// The pane's current cell.
    current_cell: Option<CellId>,
    /// The cell edited in place, its editor, and whether it is a Markdown cell.
    editing: Option<(CellId, Entity<InputEditor>, bool)>,
    /// The cell whose run history is open.
    history: Option<CellId>,
    /// The cells selected for *Run the selection*.
    selected: &'a BTreeSet<CellId>,
    /// The pane, for the handlers of what is drawn.
    this: WeakEntity<NotebookPane>,
    /// The cells whose focus handle an element of this frame holds.
    tracked: HashSet<CellId>,
    /// Typed output items and recognized views (`crate::rich`).
    items: ItemPainter<'a>,
}

/// A logical line shown in a frame and the find's matches in it (`None`: searched row by row).
type LineMatches = (Arc<console_text::Line>, Option<Vec<Range<usize>>>);

impl Painter<'_> {
    /// The region of the cells, each at its offset; or the text shown instead of cells.
    fn cells_region(&mut self, cells: Vec<AnyElement>) -> AnyElement {
        let region = identified(pane_id::CELLS)
            .role(Role::Group)
            .aria_label("Cells")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .line_height(px(self.row_px));
        if cells.is_empty() {
            let text = if self.model.document().is_some() {
                "No cells yet."
            } else if self.model.placement().is_some() {
                "Loading the notebook…"
            } else {
                "Waiting for the daemon…"
            };
            self.shown.empty = Some(text.to_owned());
            return region.p(px(BODY_PADDING)).child(empty_text(text)).into_any_element();
        }
        region.children(cells).into_any_element()
    }

    /// One visible cell, at its offset, as high as the height index says.
    fn cell<F>(
        &mut self,
        frame: &FrameCell,
        rows: Vec<OutputRow>,
        now: Timestamp,
        on_action: &F,
    ) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let model = self.model;
        let heading_px = px_of(frame.chrome as i64) - CELL_GAP - HEADER_GAP;
        let heading = match model.cell_view(frame.id) {
            Some(CellView::Command { cell, command, run, .. }) => {
                // An earlier run shows the exact text it ran (spec §3.6), the latest the cell's.
                let text = match run.filter(|_| model.shows_earlier_run(cell.id)) {
                    Some(run) => run.submitted_text.clone(),
                    None => command.text.clone(),
                };
                let header = CommandHeaderModel {
                    cell: cell.id,
                    text,
                    run: run.cloned(),
                    earlier_runs: command.runs.len().saturating_sub(1),
                    exec_env: model.exec_env(),
                    now,
                    collapsed: model.is_collapsed(cell.id),
                    can_run: model.can_run(),
                };
                let extras = self.extras(cell.id, command);
                let content = Arc::new(header_content_with(&header, &extras));
                self.shown.cells.push(content.label.clone());
                let header = match self.focus.get(&cell.id) {
                    Some(focus) => {
                        self.tracked.insert(cell.id);
                        command_header_focusable(
                            cell.id,
                            content,
                            self.theme,
                            focus.clone(),
                            on_action.clone(),
                        )
                        .into_any_element()
                    }
                    None => command_header_from(cell.id, content, self.theme, on_action.clone())
                        .into_any_element(),
                };
                let editor = self
                    .editing
                    .clone()
                    .filter(|(at, _, markdown)| *at == cell.id && !markdown)
                    .map(|(at, field, _)| self.cell_editor(at, &field));
                let history =
                    (self.history == Some(cell.id)).then(|| self.history(cell.id, command));
                // The editor and the run history take the rows the pane asked for at the bottom
                // of the cell's chrome: a header that wraps its facts onto a second line covers
                // none of them.
                let below: Vec<AnyElement> = editor.into_iter().chain(history).collect();
                let below = (!below.is_empty()).then(|| {
                    div().absolute().left_0().right_0().bottom_0().flex().flex_col().children(below)
                });
                div().size_full().relative().child(header).children(below).into_any_element()
            }
            Some(CellView::BackgroundOutput { cell, output }) => {
                let notice = Notice::BackgroundOutput { at: local_time(output.started_at) };
                self.notice(cell.id, notice, on_action)
            }
            Some(CellView::System { cell, notice }) => {
                let notice = match notice {
                    SystemNotice::KernelRestarted { .. } => Notice::KernelRestarted,
                    SystemNotice::SessionEnded { reason, .. } => Notice::SessionEnded(*reason),
                    SystemNotice::StartupOutput(_) => Notice::StartupOutput,
                };
                self.notice(cell.id, notice, on_action)
            }
            Some(CellView::Markdown { cell, source }) => self.markdown(cell.id, source),
            None => div().into_any_element(),
        };

        let id = frame.id;
        let mut column = div()
            .debug_selector(move || cell_id(id))
            .absolute()
            .top(px(px_of(frame.top)))
            .left(px(BODY_PADDING))
            .right(px(BODY_PADDING))
            .h(px(px_of(i64::try_from(frame.height).unwrap_or(i64::MAX))))
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .top(px(CELL_GAP))
                    .left_0()
                    .right_0()
                    .h(px(heading_px.max(0.)))
                    .overflow_hidden()
                    .child(heading),
            );
        column = column.children(self.output(frame, rows, on_action));
        if let (Some(live_top), Some(CellView::Command { run: Some(run), live: Some(live), .. })) =
            (frame.live_top, model.cell_view(frame.id))
        {
            column = column.child(
                div()
                    .absolute()
                    .top(px(px_of(i64::try_from(live_top).unwrap_or(i64::MAX))))
                    .left_0()
                    .right_0()
                    .child(self.live(run.id, live, false)),
            );
        }
        // Below the output and the live screen: the typed output items of what the cell shows,
        // and the switch and view of its recognized output (spec §9.1, §9.3).
        if let Some(items_top) = frame.items_top {
            let blocks = model.blocks(frame.id);
            let items = model.items_of(frame.id);
            let rows: u64 = blocks.iter().map(|(_, rows)| *rows).sum();
            let parts = self.items.blocks(frame.id, &blocks, &items, &frame.item_rows);
            column = column.child(
                div()
                    .absolute()
                    .top(px(px_of(i64::try_from(items_top).unwrap_or(i64::MAX))))
                    .left_0()
                    .right_0()
                    .h(px(rows as f32 * self.row_px))
                    .children(parts),
            );
        }
        column.into_any_element()
    }

    fn notice<F>(&mut self, cell: CellId, notice: Notice, on_action: &F) -> AnyElement
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let lines = self.model.output_of(cell).map_or(0, |(_, size)| size.lines - size.first_line);
        let model = NoticeModel { cell, notice, lines, collapsed: self.model.is_collapsed(cell) };
        self.shown.cells.push(notice_content(&model).label);
        cell_notice(&model, self.theme, on_action.clone()).into_any_element()
    }

    /// What the header of a command cell shows besides its run (spec §3.6).
    fn extras(&self, cell: CellId, command: &CommandCell) -> HeaderExtras {
        let earlier = self.model.shows_earlier_run(cell).then(|| {
            let shown = self.model.shown_run(cell);
            let place = command.runs.iter().position(|run| Some(*run) == shown);
            (place.map_or(0, |at| at + 1), command.runs.len())
        });
        HeaderExtras {
            draft: command.draft.clone(),
            notebook: true,
            history_open: self.history == Some(cell),
            earlier,
            current: self.current_cell == Some(cell),
            imported: command.imported,
            selected: self.selected.contains(&cell),
        }
    }

    /// The editor of a cell edited in place: Escape in it keeps the text without running it.
    fn cell_editor(&self, cell: CellId, field: &Entity<InputEditor>) -> AnyElement {
        let this = self.this.clone();
        let id = cell_editor_id(cell);
        let selector = id.clone();
        div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id)
            .debug_selector(move || selector)
            .role(Role::Group)
            .aria_label("Cell editor")
            .aria_description("Enter runs a command or keeps a note; Escape keeps the text; Shift+Enter breaks the line.")
            .on_action(move |_: &Cancel, window, cx| {
                this.update(cx, |pane, cx| pane.commit_edit(None, false, window, cx)).ok();
            })
            .border_1()
            .border_color(rgb(color::FOCUSED))
            .child(field.clone())
            .into_any_element()
    }

    /// The run history of a command cell, below its header (spec §3.6): a row per run, the
    /// latest first; a click or Enter shows that run's output in the cell.
    fn history(&self, cell: CellId, command: &CommandCell) -> AnyElement {
        let document = self.model.document();
        let runs: Vec<&Run> =
            command.runs.iter().filter_map(|run| document.and_then(|d| d.run(*run))).collect();
        let (rows, unlisted) = history_rows(&runs, self.model.shown_run(cell));
        let title = if unlisted > 0 {
            format!(
                "Runs, latest first ({unlisted} older not listed): choose one to show its output"
            )
        } else {
            "Runs, latest first: choose one to show its output".to_owned()
        };
        let row_px = self.row_px;
        div()
            .flex()
            .flex_col()
            .text_xs()
            .child(div().h(px(row_px)).px_2().text_color(rgb(color::MUTED)).child(title))
            .children(rows.into_iter().map(|row| {
                let id = history_row_id(cell, row.run);
                let selector = id.clone();
                let this = self.this.clone();
                let run = row.run;
                div()
                    .id(SharedString::from(id.clone()))
                    .accessibility_id(id)
                    .debug_selector(move || selector)
                    .role(Role::Button)
                    .aria_label(row.label)
                    .aria_selected(row.shown)
                    .tab_index(0)
                    .h(px(row_px))
                    .px_2()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(rgb(color::BUTTON_TEXT))
                    .when(row.shown, |row| row.bg(rgb(color::SHOWN_RUN)))
                    .focus(|style| style.bg(rgb(color::FOCUSED_ROW)))
                    .on_click(move |_, _, cx| {
                        this.update(cx, |pane, cx| pane.show_run(cell, run, cx)).ok();
                    })
                    .child(row.face)
            }))
            .into_any_element()
    }

    /// A Markdown cell (spec §3.7): its rendered rows in a box that takes the keyboard, or
    /// its editor while it is edited. Raw HTML shows as text, images as their alt text, and a
    /// link opens only when clicked (spec §12.2).
    fn markdown(&mut self, cell: CellId, source: &str) -> AnyElement {
        let rendered = self.model.markdown(cell);
        let first = rendered
            .as_ref()
            .and_then(|rendered| rendered.rows.iter().find(|row| row.kind != RowKind::Blank))
            .map(markdown::Row::text)
            .unwrap_or_default();
        let label = if first.is_empty() {
            "note: empty".to_owned()
        } else {
            format!("note: {}", display_line(&first, 200))
        };
        self.shown.cells.push(label.clone());
        let id = markdown_id(cell);
        let selector = id.clone();
        let current = self.current_cell == Some(cell);
        let mut column = div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id)
            .debug_selector(move || selector)
            .role(Role::Group)
            .aria_label(label)
            .tab_index(0)
            .px_2()
            .flex()
            .flex_col()
            .overflow_hidden()
            .border_1()
            .border_color(rgb(if current { color::FOCUSED } else { color::BORDER }))
            .focus(|style| style.border_color(rgb(color::FOCUSED)));
        if let Some(focus) = self.focus.get(&cell) {
            column = column.track_focus(focus);
            self.tracked.insert(cell);
        }
        let editing = self.editing.clone().filter(|(at, _, markdown)| *at == cell && *markdown);
        let column = match (editing, rendered) {
            (Some((at, field, _)), _) => column.child(self.cell_editor(at, &field)),
            (None, Some(rendered)) if !rendered.rows.is_empty() => {
                let rows: Vec<AnyElement> = rendered
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(n, row)| self.markdown_row(cell, n, row, &rendered))
                    .collect();
                column.children(rows)
            }
            (None, Some(_)) => {
                column.child(div().text_color(rgb(color::MUTED)).child("Empty note: F2 edits it."))
            }
            // Not rendered yet: its source as plain text.
            (None, None) => column.child(div().child(display_line(source, 200))),
        };
        column.into_any_element()
    }

    /// One row of rendered Markdown, one row of text high.
    fn markdown_row(
        &self,
        cell: CellId,
        n: usize,
        row: &markdown::Row,
        rendered: &Rendered,
    ) -> AnyElement {
        let id = markdown_row_id(cell, n);
        let selector = id.clone();
        let text = row.text();
        let base = div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id)
            .debug_selector(move || selector)
            .h(px(self.row_px))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap();
        let base = match row.kind {
            RowKind::Heading(level) => base
                .role(Role::Heading)
                .aria_level(usize::from(level))
                .aria_label(text)
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(color::HEADING)),
            RowKind::Blank => base,
            RowKind::Text | RowKind::Code | RowKind::Rule | RowKind::Cut => {
                base.role(Role::Label).aria_value(text)
            }
        };
        let spans: Vec<AnyElement> = row
            .spans
            .iter()
            .enumerate()
            .map(|(s, span)| self.markdown_span(cell, n, s, span, rendered))
            .collect();
        base.children(spans).into_any_element()
    }

    /// One span of a rendered row: its style, and for a link the target, shown on hover and
    /// given to assistive technology, opened only on a click (spec §12.2).
    fn markdown_span(
        &self,
        cell: CellId,
        row: usize,
        index: usize,
        span: &markdown::Span,
        rendered: &Rendered,
    ) -> AnyElement {
        let style = span.style;
        let mut element = div().flex_none().child(span.text.clone());
        if style.strong {
            element = element.font_weight(FontWeight::BOLD);
        }
        if style.emphasis {
            element = element.italic();
        }
        if style.strike {
            element = element.line_through();
        }
        if style.code || style.raw {
            element = element.font(self.font.clone()).text_size(self.font_size);
        }
        if style.raw {
            element = element.text_color(rgb(color::MUTED));
        }
        let target =
            style.link.and_then(|link| rendered.links.get(link).map(|t| (link, t.clone())));
        let Some((link, target)) = target else { return element.into_any_element() };
        let id = markdown_link_id(cell, link, row, index);
        let selector = id.clone();
        let this = self.this.clone();
        let shown: SharedString = display_line(&target, 200).into();
        let tip = shown.clone();
        element
            .id(SharedString::from(id.clone()))
            .accessibility_id(id)
            .debug_selector(move || selector)
            .role(Role::Link)
            .aria_label(span.text.clone())
            .aria_description(shown)
            .tab_index(0)
            .underline()
            .text_color(rgb(color::LINK))
            .cursor_pointer()
            .tooltip(move |_, cx| cx.new(|_| LinkTip(tip.clone())).into())
            .on_click(move |_, window, cx| {
                this.update(cx, |pane, cx| pane.open_link(&target, window, cx)).ok();
            })
            .into_any_element()
    }

    /// The visible output rows of a cell, at their rows: stretches of text on the grid, and
    /// the "show all" control where collapsed output hides lines (spec §3.4).
    fn output<F>(
        &mut self,
        frame: &FrameCell,
        rows: Vec<OutputRow>,
        on_action: &F,
    ) -> Vec<AnyElement>
    where
        F: Fn(CellId, CellAction, &mut Window, &mut App) + Clone + 'static,
    {
        let mut parts = Vec::new();
        let mut stretch: Vec<GridRow> = Vec::new();
        // Which part of which logical line each row of the stretch shows: where a Ctrl+click
        // finds its link (`super::links`).
        let mut texts: Vec<Option<RowText>> = Vec::new();
        let mut stretch_start = frame.output_rows.start;
        // The number of the next stretch of rows: its element id.
        let mut part = 0;
        // The logical line of the find's current match, once its first row is passed.
        let mut current_line: Option<usize> = None;
        let first = frame.output_rows.start;
        for (index, row) in (first..).zip(rows) {
            match row {
                OutputRow::Text { line, span } => {
                    let mut row = wrapped_row(&line.row(&span));
                    if let Some(query) = self.highlight {
                        let key = Arc::as_ptr(&line) as usize;
                        let (_, matches) = self.line_matches.entry(key).or_insert_with(|| {
                            (Arc::clone(&line), find::line_matches(line.text(), query))
                        });
                        find::highlight(
                            &mut row,
                            line.text(),
                            &span.bytes,
                            query,
                            matches.as_deref(),
                        );
                    }
                    // The current match: the rows of the logical line that starts at its row.
                    if let Some(place) = self.current.filter(|place| place.cell == frame.id) {
                        if index == place.row {
                            current_line = Some(Arc::as_ptr(&line) as usize);
                        }
                        if current_line == Some(Arc::as_ptr(&line) as usize) {
                            find::mark_current(&mut row, &span.bytes, &place.bytes);
                        }
                    }
                    stretch.push(row);
                    texts.push(Some((line, span)));
                }
                OutputRow::Pending => {
                    stretch.push(GridRow::default());
                    texts.push(None);
                }
                OutputRow::Removed => {
                    stretch.push(removed_row());
                    texts.push(None);
                }
                OutputRow::Cleared => {
                    stretch.push(cleared_row());
                    texts.push(None);
                }
                OutputRow::Hidden { lines } => {
                    let rows = std::mem::take(&mut stretch);
                    let shown = std::mem::take(&mut texts);
                    if let Some(element) = self.stretch(frame, stretch_start, rows, shown, part) {
                        parts.push(element);
                        part += 1;
                    }
                    let notice = collapsed_notice(frame.id, lines, self.theme, on_action.clone())
                        .into_any_element();
                    parts.push(
                        div()
                            .absolute()
                            .top(px(self.row_top(frame, index)))
                            .left_0()
                            .right_0()
                            .h(px(self.row_px))
                            .overflow_hidden()
                            .child(notice)
                            .into_any_element(),
                    );
                    stretch_start = index + 1;
                }
            }
        }
        parts.extend(self.stretch(frame, stretch_start, stretch, texts, part));
        parts
    }

    /// Where output row `index` of a cell starts, from the cell's top edge, in logical pixels.
    fn row_top(&self, frame: &FrameCell, index: u64) -> f32 {
        px_of(i64::try_from(frame.chrome).unwrap_or(i64::MAX)) + self.row_px * index as f32
    }

    /// One stretch of output rows on the grid, at its first row; `None` when it is empty. A
    /// Ctrl+click (Cmd+click on macOS) on a link in it opens the link (`super::links`); `texts`
    /// says which part of which line each row shows.
    fn stretch(
        &mut self,
        frame: &FrameCell,
        start: u64,
        rows: Vec<GridRow>,
        texts: Vec<Option<RowText>>,
        part: usize,
    ) -> Option<AnyElement> {
        if rows.is_empty() {
            return None;
        }
        // The revision is the stretch's text and wrap flags, what its accessibility text is made
        // of: that text is built again when they change, not on every frame the pane is drawn
        // (a flood draws the pane every frame).
        let mut text = std::hash::DefaultHasher::new();
        start.hash(&mut text);
        rows.hash(&mut text);
        for row in &rows {
            row.soft_wrapped.hash(&mut text);
        }
        let snapshot = GridSnapshot {
            cols: u16::try_from(self.cols.max(1)).unwrap_or(u16::MAX),
            rows,
            cursor: None,
            revision: text.finish(),
        };
        let grid = self.grid(output_id(frame.id, part), "Output", Arc::new(snapshot));
        // Where the stretch was painted, for the click's row and column.
        let bounds: Rc<StdCell<Option<Bounds<Pixels>>>> = Rc::new(StdCell::new(None));
        let painted = Rc::clone(&bounds);
        // At the stretch's own origin: an absolute box without insets would sit where it would
        // flow, after the grid.
        let measure = canvas(move |at, _, _| painted.set(Some(at)), |_, _, _, _| {})
            .absolute()
            .top_0()
            .left_0()
            .size_full();
        let this = self.this.clone();
        let (row_px, cell_px) = (self.row_px, f32::from(self.metrics.cell_width));
        let on_click = move |event: &MouseDownEvent, window: &mut Window, cx: &mut App| {
            if !event.modifiers.secondary(cx) {
                return;
            }
            let Some(at) = bounds.get() else {
                tracing::info!("a Ctrl+click on output not painted yet");
                return;
            };
            let x = f32::from(event.position.x - at.origin.x);
            let y = f32::from(event.position.y - at.origin.y);
            if x < 0.0 || y < 0.0 || row_px <= 0.0 || cell_px <= 0.0 {
                tracing::info!(x, y, row_px, cell_px, "a Ctrl+click outside the output's grid");
                return;
            }
            // Whole rows and cells: the pixel offsets are small and non-negative here.
            let (row, col) = ((y / row_px) as usize, (x / cell_px) as u32);
            let Some(Some((line, span))) = texts.get(row) else {
                tracing::info!(row, col, "a Ctrl+click on output beyond its rows");
                return;
            };
            let Some(target) = links::link_at(line, span, col) else {
                tracing::info!(row, col, "a Ctrl+click on output without a link there");
                return;
            };
            cx.stop_propagation();
            this.update(cx, |pane, cx| pane.click_link(target, window, cx)).ok();
        };
        Some(
            div()
                .absolute()
                .top(px(self.row_top(frame, start)))
                .left_0()
                .right_0()
                .child(grid)
                .child(measure)
                .on_mouse_down(MouseButton::Left, on_click)
                .into_any_element(),
        )
    }

    /// The live screen of `run` (spec §3.5): the rows in use inside the document, or the whole
    /// screen when the program fills the pane. The box has the terminal's size: clipped in a
    /// narrower region, letterboxed in a wider one (spec §7.6).
    fn live(&mut self, run: RunId, live: &LiveScreen, full_screen: bool) -> AnyElement {
        let screen = &live.screen;
        let rows = if full_screen { screen.rows().len() } else { live.rows() as usize };
        let key = (run, rows);
        self.used_screens.insert(key);
        let snapshot = match self.screens.get(&key) {
            Some((revision, snapshot)) if *revision == live.revision => Arc::clone(snapshot),
            _ => {
                let snapshot = Arc::new(screen_snapshot(screen, rows, false, live.revision));
                self.screens.insert(key, (live.revision, Arc::clone(&snapshot)));
                snapshot
            }
        };
        let size = screen.size();
        let width = self.metrics.cell_width * usize::from(size.cols());
        let height = self.metrics.line_height * rows;
        let label = if full_screen { "Full-screen program" } else { "Live terminal" };
        let grid = self.grid(live_screen_id(run), label, snapshot);
        let screen_box = div().w(width).h(height).bg(self.terminal_theme.background);
        let screen_box = match self.capture {
            // Keys, text, the mouse, and focus go to the program (spec §3.5, §8.3).
            Some((attached, input)) if attached == run => {
                screen_box.child(LiveInput::element(input, grid, self.app))
            }
            _ => screen_box.child(grid),
        };

        let mut caption = Vec::new();
        if !screen.title().is_empty() {
            caption.push(display_line(screen.title(), LIVE_TITLE_MAX_COLS));
        }
        if let Some(cwd) = screen.cwd() {
            caption.push(display_cwd(cwd, LIVE_TITLE_MAX_COLS));
        }
        // Inside the document the caption would take a row the height index does not count:
        // it is shown only when the program fills the pane.
        let caption = (full_screen && !caption.is_empty()).then(|| {
            div()
                .text_xs()
                .text_color(rgb(color::MUTED))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(caption.join(" · "))
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .children(caption)
            .child(div().w_full().overflow_hidden().bg(rgb(color::LETTERBOX)).child(screen_box))
            .into_any_element()
    }

    /// The program on the alternate screen, filling the pane (spec §3.5, §5.4).
    fn full_screen(&mut self, run: RunId) -> AnyElement {
        self.shown.full_screen = Some(run);
        let model = self.model;
        let content = model.screen(run).map(|live| self.live(run, live, true));
        identified(pane_id::FULL_SCREEN)
            .role(Role::Group)
            .aria_label("Full-screen program")
            .flex_1()
            .min_h_0()
            .p(px(BODY_PADDING))
            .overflow_hidden()
            .children(content)
            .into_any_element()
    }

    /// A grid element with its own shaping cache, kept while the region is shown. Its id is
    /// also the debug selector of the box around it, for headless tests.
    fn grid(&mut self, id: String, label: &'static str, snapshot: Arc<GridSnapshot>) -> AnyElement {
        let selector = id.clone();
        let id = SharedString::from(id);
        self.used_grids.insert(id.clone());
        let cache = self.grids.entry(id.clone()).or_default().clone();
        let grid = terminal_grid(
            snapshot,
            Arc::clone(self.terminal_theme),
            GridOptions {
                id,
                label: label.into(),
                font: self.font.clone(),
                font_size: self.font_size,
                metrics: self.metrics,
                first_row: 0,
                cache,
            },
        );
        div().w_full().debug_selector(move || selector).child(grid).into_any_element()
    }
}

/// The row that stands for output removed by retention or a clear (spec §10.3: "earlier
/// output removed").
fn removed_row() -> GridRow {
    const TEXT: &str = "earlier output removed";
    let dim = CellAttrs { dim: true, italic: true, ..CellAttrs::default() };
    GridRow {
        text: TEXT.to_owned(),
        runs: vec![StyleRun { cells: TEXT.len() as u16, attrs: dim, ..StyleRun::default() }],
        soft_wrapped: false,
    }
}

/// The separator row of a "cleared here" marker (spec §5.3): the program erased the display or
/// the scrollback at this point of its output.
fn cleared_row() -> GridRow {
    const TEXT: &str = "── cleared here ──";
    let dim = CellAttrs { dim: true, ..CellAttrs::default() };
    let cells = u16::try_from(TEXT.chars().count()).unwrap_or(u16::MAX);
    GridRow {
        text: TEXT.to_owned(),
        runs: vec![StyleRun { cells, attrs: dim, ..StyleRun::default() }],
        soft_wrapped: false,
    }
}

/// The text shown instead of cells.
fn empty_text(text: &'static str) -> Stateful<Div> {
    identified(pane_id::EMPTY)
        .role(Role::Label)
        .aria_value(text)
        .text_color(rgb(color::MUTED))
        .child(text)
}
