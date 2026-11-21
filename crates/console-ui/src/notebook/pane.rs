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
//!   ([`NotebookPane::terminal_size`]).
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
use std::collections::{HashMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use console_client::find::{Direction, Find, FindStatus};
use console_document_view::OutputRow;
use console_domain::completion::{Completions, KernelCompletion};
use console_domain::document::{CellKind, Document, SystemNotice};
use console_domain::history::HistoryQuery;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, PaneId, RunId, SurfaceId};
use console_domain::kernel::TerminalSize;
use console_domain::output::{LogicalLine, OutputSource};
use console_domain::run::{Run, RunStatus};
use console_domain::screen::ScreenModes;
use console_domain::search::{SearchMatch, SearchPage, SearchQuery, SearchScope};
use console_domain::time::Timestamp;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle,
    Focusable, Font, FontWeight, IntoElement, Pixels, PromptLevel, Render, Role, ScrollEvent,
    SharedString, Size, Stateful, Subscription, Task, Window, canvas, div, point, prelude::*, px,
    rgb, size,
};

use super::commands::{
    COPY_MAX_BYTES, CopyLastCommand, CopyLastOutput, FocusEditor, FocusRunningProgram, GoToCellEnd,
    GoToCellStart, GoToNotebookEnd, GoToNotebookStart, InterruptRun, OutputCopy, RunLastAgain,
    SendEscape, SendNextKey, ToggleLastOutput,
};
use super::find::{
    self, CloseFind, FindBar, FindInCell, FindNext, FindPrevious, OpenFind, ToggleFindCase,
};
use super::model::{
    CellView, FrameCell, Geometry, LiveScreen, MatchPlace, NotebookModel, px_of, units,
};
use super::text::{LIVE_TITLE_MAX_COLS, editor_prompt, local_time, pane_header};
use crate::cell::{
    CellAction, CellTheme, CommandHeaderModel, Notice, NoticeModel, cell_notice, collapsed_notice,
    command_header_from, display_body, display_cwd, header_content, notice_content,
};
use crate::clipboard::bar::ClipboardBar;
use crate::daemon::{DaemonEvent, DaemonRequest, Placement, RequestKind, display_line};
use crate::editor::{EditorEvent, HistoryPage, InputEditor, MoveTextEnd, MoveTextStart, Prompt};
use crate::keys::{GridGeometry, LiveInput, LiveInputEvent};
use crate::terminal::{
    CellAttrs, CellMetrics, GridCache, GridOptions, GridRow, GridSnapshot, StyleRun, TerminalTheme,
    default_terminal_font, grid_size_for, screen_snapshot, terminal_grid, wrapped_row,
};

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
    /// The region of the input editor, below the cells.
    pub const EDITOR: &str = "console.pane.editor";
}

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
    _subscriptions: Vec<Subscription>,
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
        let subscriptions = vec![
            cx.subscribe_in(&editor, window, Self::on_editor),
            cx.subscribe_in(&live, window, Self::on_live),
            // The live cell with the keyboard makes this window the size authority (spec §7.6).
            cx.on_focus_in(&live_focus, window, |pane, _, _| pane.report_size(true)),
        ];
        Self {
            tag,
            focus: cx.focus_handle(),
            chrome: PaneChrome::default(),
            model: NotebookModel::new(),
            requests: None,
            editor,
            live,
            attached: None,
            live_setup: None,
            draft: Draft::default(),
            last_submission: None,
            reported_size: None,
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
            _subscriptions: subscriptions,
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

    /// Whether the keyboard focus is in this pane (its editor, its live cell, or a control).
    /// The editor and the live cell are asked directly: one that just got the focus may not be
    /// in the last frame yet.
    #[must_use]
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.editor.focus_handle(cx).is_focused(window)
            || self.live.focus_handle(cx).is_focused(window)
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
        self.apply(event, window, cx);
        self.after_change(window, cx);
        self.schedule_fetch_retry(cx);
        cx.notify();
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
        Some(find::status_text(bar.find.as_ref(), bar.field.read(cx).text(), excerpt))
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
                let requests = self.model.apply(DaemonEvent::Lines(lines));
                self.send(requests);
            }
            DaemonEvent::Failed { request: RequestKind::Fetch { source, first_line }, error } => {
                self.copy_failed(source, first_line, cx);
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
                if let DaemonRequest::Fetch { source, first_line, .. } = error.into_inner() {
                    self.model.fetch_failed(source, first_line);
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

    fn on_cell_action(&mut self, cell: CellId, action: CellAction, cx: &mut Context<Self>) {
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
        }
        if action == CellAction::RunAgain {
            // The run that held a match find went to is no longer the one the cell shows.
            self.model.forget_reveal();
        }
        self.send(requests);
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
    fn last_command_action(&mut self, action: CellAction, cx: &mut Context<Self>) {
        if let Some((cell, _)) = self.last_command() {
            self.on_cell_action(cell, action, cx);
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
        bar.generation = bar.generation.wrapping_add(1);
        let text = bar.field.read(cx).text().to_owned();
        bar.find = find::query_of(&text, bar.ignore_case).map(|query| match origin {
            Some((origin, direction)) => Find::starting_at(scope, query, origin, direction),
            None => Find::new(scope, query),
        });
        self.ask_find();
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
        let Some(find) = self.find.as_mut().and_then(|bar| bar.find.as_mut()) else { return };
        find.set_direction(if forward { Direction::Forward } else { Direction::Backward });
        let paused = *find.status() == FindStatus::Paused;
        let found = if forward { find.next_match() } else { find.previous_match() };
        if paused {
            self.keep_searching(cx);
        } else {
            self.ask_find();
        }
        if let Some(found) = found {
            self.reveal_match(found, cx);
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
        self.model.set_geometry(Geometry {
            cols: u32::from(cols),
            row_height: units(self.row_px),
            cell_chrome: units(self.row_px + HEADER_FRAME + HEADER_GAP + CELL_GAP),
            metrics: (u64::from(cell_width.to_bits()) << 32) | u64::from(self.row_px.to_bits()),
        });
        self.model.set_viewport_height(units(f32::from(body.height)));
    }
}

impl Render for NotebookPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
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
        let on_action = move |cell: CellId, action: CellAction, _: &mut Window, cx: &mut App| {
            // The pane may be gone when a click arrives; then there is nothing to do.
            view.update(cx, |pane, cx| pane.on_cell_action(cell, action, cx)).ok();
        };

        let full_screen = self.model.full_screen_run();
        self.sync_live_input(&metrics, full_screen.is_some(), cx);
        // The frame: visible cells, their output rows, and the lines to fetch (spec §8.2).
        let overdraw = self
            .body
            .get()
            .map_or(0, |body| units(f32::from(body.height)).saturating_mul(OVERDRAW_VIEWPORTS));
        let frame =
            if full_screen.is_none() { self.model.frame(overdraw) } else { Default::default() };
        self.send(frame.requests);
        self.schedule_fetch_retry(cx);
        let outputs: Vec<Vec<OutputRow>> = frame
            .cells
            .iter()
            .map(|cell| self.model.output_rows(cell.id, cell.output_rows.clone()))
            .collect();

        let mut shown = PaneText { header: header.clone(), ..PaneText::default() };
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
        };
        let body = match full_screen {
            Some(run) => painter.full_screen(run),
            None => {
                let cells: Vec<AnyElement> = frame
                    .cells
                    .iter()
                    .zip(outputs)
                    .map(|(cell, rows)| painter.cell(cell, rows, now, &on_action))
                    .collect();
                painter.cells_region(cells)
            }
        };
        let (used_grids, used_screens) = (painter.used_grids, painter.used_screens);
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
            .child(measure)
            .child(body)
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
        div()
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
                element.on_action(cx.listener(|pane, _: &CopyLastCommand, _, cx| {
                    pane.last_command_action(CellAction::CopyCommand, cx)
                }))
            })
            .when(run_again, |element| {
                element.on_action(cx.listener(|pane, _: &RunLastAgain, _, cx| {
                    pane.last_command_action(CellAction::RunAgain, cx)
                }))
            })
            .when(copy_output, |element| {
                element.on_action(
                    cx.listener(|pane, _: &CopyLastOutput, _, cx| pane.copy_last_output(cx)),
                )
            })
            .when(last_output, |element| {
                element.on_action(cx.listener(|pane, _: &ToggleLastOutput, _, cx| {
                    pane.last_command_action(CellAction::ToggleCollapse, cx)
                }))
            })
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
            )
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
                let header = CommandHeaderModel {
                    cell: cell.id,
                    text: command.text.clone(),
                    run: run.cloned(),
                    earlier_runs: command.runs.len().saturating_sub(1),
                    exec_env: model.exec_env(),
                    now,
                    collapsed: model.is_collapsed(cell.id),
                    can_run: model.can_run(),
                };
                let content = header_content(&header);
                self.shown.cells.push(content.label.clone());
                command_header_from(cell.id, Arc::new(content), self.theme, on_action.clone())
                    .into_any_element()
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
            Some(CellView::Markdown { source, .. }) => self.markdown(source),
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

    fn markdown(&mut self, source: &str) -> AnyElement {
        const MAX_LINES: usize = 200;
        const MAX_COLS: usize = 200;
        let text = display_body(source, MAX_LINES, MAX_COLS);
        self.shown.cells.push(format!("note: {}", text.lines.first().cloned().unwrap_or_default()));
        div()
            .px_2()
            .children(text.lines.iter().map(|line| {
                div().overflow_hidden().child(if line.is_empty() {
                    " ".to_owned()
                } else {
                    line.clone()
                })
            }))
            .children(text.hidden_lines_note().map(|note| div().text_xs().child(note)))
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
                }
                OutputRow::Pending => stretch.push(GridRow::default()),
                OutputRow::Removed => stretch.push(removed_row()),
                OutputRow::Cleared => stretch.push(cleared_row()),
                OutputRow::Hidden { lines } => {
                    let rows = std::mem::take(&mut stretch);
                    if let Some(element) = self.stretch(frame, stretch_start, rows, part) {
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
        parts.extend(self.stretch(frame, stretch_start, stretch, part));
        parts
    }

    /// Where output row `index` of a cell starts, from the cell's top edge, in logical pixels.
    fn row_top(&self, frame: &FrameCell, index: u64) -> f32 {
        px_of(i64::try_from(frame.chrome).unwrap_or(i64::MAX)) + self.row_px * index as f32
    }

    /// One stretch of output rows on the grid, at its first row; `None` when it is empty.
    fn stretch(
        &mut self,
        frame: &FrameCell,
        start: u64,
        rows: Vec<GridRow>,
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
        Some(
            div()
                .absolute()
                .top(px(self.row_top(frame, start)))
                .left_0()
                .right_0()
                .child(grid)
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
