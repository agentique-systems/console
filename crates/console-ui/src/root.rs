//! The root view of the main window: the application shell (spec §3.1), the workbench it shows
//! (spec §3.9, §3.10), and what the window knows about its daemon (spec §2.2, §3.1 "Daemon:
//! connected").
//!
//! ```text
//! ┌ sidebar ──────────┬ content: the shown view's split layout of notebook panes ──────────┐
//! │ Workspaces        │ ┌ pane header · buttons ┐║┌ pane header · buttons ──────────────┐ │
//! │ ▾ Default         │ │ cells                 │║│ cells                               │ │
//! │   ● Main          │ │ > editor              │║│ > editor                            │ │
//! │ + New workspace   │ └───────────────────────┘║└─────────────────────────────────────┘ │
//! ├ status bar: kernels running · detached ──────────────────────────── Daemon: connected ┤
//! ```
//!
//! The root view receives everything the connection says and hands it on: the workbench's
//! listings and answers to the [`Workbench`] model, document, screen, and line events to the
//! notebook panes they concern. It keeps one [`NotebookPane`] per pane of the shown view; a pane
//! that leaves the view is dropped and its subscriptions end (its document's only when no other
//! pane shows it). A one-pane view shows no split UI (spec §3.1).
//!
//! Dialogs are modal (spec §8.3): while one is open it has the keyboard focus and covers the
//! window. The command palette ([`crate::palette`]) opens over any other focus and gives it back:
//! the command chosen runs where the focus was. A program's clipboard question (spec §12.2) is
//! no dialog: each pane of its notebook
//! shows a bar at the bottom of its output that never takes the focus; F6, Ctrl+Shift+F6 or
//! *Answer clipboard question* reaches it. The status bar counts the questions no shown pane
//! displays, and the sidebar marks the views that show them.
//! Closing a window ends nothing (spec §3.10 invariant).
//!
//! **Runbooks** (spec §3.6, §3.7): *Open runbook…* reads a Markdown file chosen in the
//! platform's file dialog, asks which profile's kernel runs it (the one that matches the most
//! code blocks first), and opens it in a view of its own; nothing runs and no kernel starts. A
//! notebook's *Run all*, *Run from here* and *Run the selection* are listed in a dialog first,
//! always; only what the user confirms runs. *Export as runbook…* writes the shown notebook to
//! a file chosen in the platform's save dialog. *Clipboard setting…* changes the shown view's
//! workspace's setting for programs' clipboard writes (spec §12.2), *Show bookmarks* lists the
//! bookmarked runs of the focused notebook.

use std::cell::{Cell as StdCell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use console_client::runbook::{self as runbook_file, Runbook};
use console_domain::clipboard::{ClipboardRequest, ClipboardWrite};
use console_domain::ids::{KernelSessionId, PaneId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::KernelSessionInfo;
use console_domain::workspace::{Axis, Edge, LayoutNode, WorkspaceSettings};
use console_protocol::Channel;
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Div, Entity, FocusHandle, Focusable, Font, FontWeight,
    MouseButton, MouseDownEvent, MouseMoveEvent, PathPromptOptions, Pixels, Point, Role,
    SharedString, Size, Stateful, Subscription, Task, Window, canvas, div, prelude::*, px, rgb,
};

use crate::clipboard::bar::{ClipboardAnswer, ClipboardBar};
use crate::clipboard::{self, ClipboardPrompts};
use crate::daemon::{
    ConnectionMessage, DaemonConnection, DaemonEvent, DaemonRequest, DaemonStatus, RequestKind,
    WorkbenchState, display_line,
};
use crate::editor::{EditorEvent, HistoryPage, InputEditor, Prompt};
use crate::notebook::{
    NotebookPane, PaneAction, PaneChrome, PaneEvent, RunBatch, bookmarked_runs, editor_request_tag,
    export_cells,
};
use crate::palette::{self, Palette, palette_element};
use crate::terminal::{CellMetrics, default_terminal_font};
use crate::workbench::windows::{SavedWindow, WindowKey};
use crate::workbench::{
    self, Answer, Dialog, DialogInput, Direction, Purpose, Selection, SidebarItem, Toast,
    WindowAction, Workbench, cache, dialog_element, layout, toast_id,
};
use crate::{AppWindows, commands, keymap};

/// Writes a clipboard write the daemon let through to the selections it names (spec §12.2,
/// §8.4: the clipboard, and on Linux the primary selection; elsewhere a write of the primary
/// selection alone changes nothing). The text is written as it came; empty empties them.
/// Whether `event` can change what the window's root holds or shows: the workbench, the kernel
/// sessions it lists, clipboard questions, a notice. Every other event concerns panes only,
/// which draw again themselves (streamed output at most every 33 ms, `notebook::pacing`): the
/// root then neither redraws the window nor looks at the focus (spec §1.5 M-08, §3.1).
fn changes_root(event: &DaemonEvent) -> bool {
    match event {
        DaemonEvent::Workbench(_)
        | DaemonEvent::Answered { .. }
        | DaemonEvent::Kernel(_)
        | DaemonEvent::Clipboard(_)
        | DaemonEvent::ClipboardSettled(_)
        | DaemonEvent::WorkbenchChanged(_)
        | DaemonEvent::WorkbenchEnded(_) => true,
        DaemonEvent::Failed { request, .. } => matches!(request, RequestKind::Workbench),
        DaemonEvent::PaneDraft { .. }
        | DaemonEvent::LastInput { .. }
        | DaemonEvent::Snapshot(_)
        | DaemonEvent::Delta(_)
        | DaemonEvent::DocumentEnded(_)
        | DaemonEvent::Screen(_)
        | DaemonEvent::ScreenEnded(_)
        | DaemonEvent::Lines(_)
        | DaemonEvent::Completions { .. }
        | DaemonEvent::History { .. }
        | DaemonEvent::SearchResults { .. }
        | DaemonEvent::SearchBusy { .. }
        | DaemonEvent::PathTranslated { .. }
        | DaemonEvent::LinkResolved { .. }
        | DaemonEvent::ItemContent(_)
        | DaemonEvent::Image { .. }
        | DaemonEvent::Text { .. }
        | DaemonEvent::NoRoom(_) => false,
    }
}

fn write_clipboard(write: &ClipboardWrite, cx: &App) {
    if write.clipboard {
        cx.write_to_clipboard(ClipboardItem::new_string(write.text.clone()));
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        if write.primary {
            cx.write_to_primary(ClipboardItem::new_string(write.text.clone()));
        }
    }
}

/// Stable identifiers of the shell elements.
///
/// Each string is used three ways: as the GPUI element id, as the *author id* that AccessKit
/// exposes outside the process (UI Automation `AutomationId` on Windows, `AXIdentifier` on
/// macOS, AT-SPI `AccessibleId` on Linux), and as the `debug_selector` that headless tests
/// pass to `VisualTestContext::debug_bounds`. Keep them stable: assistive-technology scripts
/// and UI tests address elements by these names (spec §8.5).
pub mod a11y_id {
    /// The sidebar region that lists workspaces and named views.
    pub const SIDEBAR: &str = "console.sidebar";
    /// The "Workspaces" heading inside the sidebar.
    pub const SIDEBAR_HEADING: &str = "console.sidebar.heading";
    /// The tree of workspaces and views inside the sidebar.
    pub const SIDEBAR_TREE: &str = "console.sidebar.tree";
    /// The content region that holds the panes of the active view.
    pub const CONTENT: &str = "console.content";
    /// The text shown in the content region when there is no pane to show.
    pub const CONTENT_EMPTY: &str = "console.content.empty";
    /// The button of an empty view that asks for a new notebook.
    pub const CONTENT_NEW_NOTEBOOK: &str = "console.content.new-notebook";
    /// The status bar across the bottom of the window.
    pub const STATUS_BAR: &str = "console.status-bar";
    /// The kernel counts inside the status bar.
    pub const KERNELS: &str = "console.status-bar.kernels";
    /// The daemon connection status inside the status bar.
    pub const DAEMON_STATUS: &str = "console.status-bar.daemon";
    /// The count of clipboard questions no shown pane displays, inside the status bar.
    pub const CLIPBOARD: &str = "console.status-bar.clipboard";
}

/// The id of a sidebar entry (spec §3.1, §8.5: the sidebar tree is exposed).
#[must_use]
pub fn sidebar_item_id(item: SidebarItem) -> String {
    match item {
        SidebarItem::Workspace(id) => format!("console.sidebar.workspace.{id}"),
        SidebarItem::View(id) => format!("console.sidebar.view.{id}"),
        SidebarItem::Closed(id) => format!("console.sidebar.closed.{id}"),
        SidebarItem::ClosedView(id) => format!("console.sidebar.closed-view.{id}"),
        SidebarItem::NewWorkspace => "console.sidebar.new-workspace".to_owned(),
        SidebarItem::NewNotebook => "console.sidebar.new-notebook".to_owned(),
    }
}

/// The id of a button of a sidebar entry: `new-view`, `rename`, `delete` (a workspace),
/// `rename`, `close` (a view), `reopen` (a closed view).
#[must_use]
pub fn sidebar_button_id(item: SidebarItem, button: &str) -> String {
    format!("{}.{button}", sidebar_item_id(item))
}

/// The id of the divider after child `index` of the split at `path` of `view`.
#[must_use]
pub fn divider_id(view: ViewId, path: &[usize], index: usize) -> String {
    let path: Vec<String> = path.iter().map(ToString::to_string).collect();
    format!(
        "console.split.{view}.{}.{index}",
        if path.is_empty() { "r".to_owned() } else { path.join("-") }
    )
}

/// Placeholder palette. Themes are a later milestone; these values only have to keep the
/// text readable (contrast above 7:1 against the backgrounds).
mod color {
    pub const SURFACE: u32 = 0x1e1e2e;
    pub const PANEL: u32 = 0x181825;
    pub const BORDER: u32 = 0x45475a;
    pub const TEXT: u32 = 0xcdd6f4;
    pub const MUTED: u32 = 0xa6adc8;
    pub const SELECTED: u32 = 0x313244;
    pub const CURSOR: u32 = 0x89b4fa;
    pub const DIVIDER: u32 = 0x313244;
    pub const ASKS: u32 = 0xf9e2af;
}

/// The mark of a sidebar view one of whose notebooks waits for an answer to a clipboard
/// question (spec §12.2); its accessible name says so in words.
const ASKS_MARK: &str = "• clipboard";

/// Width of the sidebar, in logical pixels.
const SIDEBAR_WIDTH: f32 = 220.;
/// Height of the status bar, in logical pixels.
const STATUS_BAR_HEIGHT: f32 = 26.;
/// Thickness of a divider between panes, in logical pixels.
const DIVIDER: f32 = 4.;
/// What a pane adds around its rows of text: header, editor, padding, borders (logical
/// pixels); with 20 × 4 cells of the terminal font this is a pane's minimum size (spec §3.9).
const PANE_CHROME: (f32, f32) = (20., 70.);
/// The minimum pane size in cells (spec §3.9 *(tunable)*).
const MIN_PANE_CELLS: (f32, f32) = (20., 4.);
/// How long a toast stays *(tunable)*.
pub const TOAST_TIME: Duration = Duration::from_secs(10);
/// How long after a change of the workbench the window's cache is written *(tunable)*.
pub const CACHE_DELAY: Duration = Duration::from_millis(500);
/// Columns of a workspace or view name the sidebar shows.
const NAME_MAX_COLS: usize = 40;

/// The text a frame of the shell shows (spec §3.1, §8.5).
///
/// Each string is drawn and is also the accessible name of its element, so what a screen
/// reader announces is what is on screen. [`RootView::shown`] returns the text of the last
/// frame that was rendered.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellText {
    /// The status line: [`DaemonStatus::label`].
    pub status: String,
    /// The kernel counts of the status bar; empty when there are none.
    pub kernels: String,
    /// The accessible names of the sidebar's entries, in order.
    pub sidebar: Vec<String>,
    /// The panes shown, in visual order.
    pub panes: Vec<PaneId>,
    /// The text shown instead of panes, if any.
    pub empty: Option<String>,
    /// The status bar's count of clipboard questions no shown pane displays; empty when none.
    pub clipboard: String,
    /// The open dialog's title.
    pub dialog: Option<String>,
    /// The toast's text.
    pub toast: Option<String>,
    /// The titles of the commands the open command palette lists, in order.
    pub palette: Option<Vec<String>>,
}

impl ShellText {
    /// The text for a connection in this state, before anything else is known.
    #[must_use]
    pub fn of(status: &DaemonStatus) -> Self {
        Self { status: status.label(), ..Self::default() }
    }
}

/// A notebook pane of the shown view.
struct PaneSlot {
    entity: Entity<NotebookPane>,
    view: ViewId,
    _subscriptions: Vec<Subscription>,
}

/// A divider being dragged (spec §3.9 "resize by mouse").
#[derive(Debug, Clone)]
struct Drag {
    view: ViewId,
    path: Vec<usize>,
    divider: usize,
    axis: Axis,
    /// The weights while dragging; committed on release.
    weights: Option<Vec<f32>>,
}

/// The bar of a clipboard question in one pane (spec §12.2).
struct OpenBar {
    kernel: KernelSessionId,
    entity: Entity<ClipboardBar>,
    _subscription: Subscription,
}

/// An open dialog, with its name field.
struct OpenDialog {
    dialog: Dialog,
    editor: Option<Entity<InputEditor>>,
    /// Where the focus goes back to.
    returns_to: Option<FocusHandle>,
    _subscription: Option<Subscription>,
}

/// The open command palette, with its field.
struct OpenPalette {
    palette: Palette,
    field: Entity<InputEditor>,
    /// Where the focus was: it goes back there, and the chosen command runs there.
    returns_to: Option<FocusHandle>,
    _subscription: Subscription,
}

/// What a window starts with (`crate::open_window`).
pub(crate) struct WindowStart {
    /// The release channel whose daemon the window belongs to.
    pub(crate) channel: Channel,
    /// Where the window cache is (spec §10.4); `None`: no cache.
    pub(crate) cache_dir: Option<PathBuf>,
    /// How long a clipboard question takes no answer after it appeared.
    pub(crate) clipboard_grace: Duration,
    /// The window in the window set.
    pub(crate) key: WindowKey,
    /// The workbench to show until the daemon lists it, with the window's selection: from the
    /// cache, or from the window that opened this one.
    pub(crate) restore: Option<(WorkbenchState, Selection)>,
}

/// How far a new window opens from the one that opened it, in logical pixels.
const NEW_WINDOW_OFFSET: f32 = 32.;

/// Root view of a window: sidebar, content region and status bar (spec §3.1).
///
/// The view is a projection of daemon state (spec §2.2). It owns no process and nothing of the
/// daemon's, so dropping it or closing its window ends nothing (spec §3.10): the connection
/// worker stops, the connection closes, and the daemon carries on.
///
/// **Several windows** (F-032): every window has its own root view, workbench, and connection;
/// the application's windows are in its window set (`crate::AppWindows`), which the window
/// cache keeps (spec §10.4). *New window*, *Move pane to new window*, and *Show in another
/// window* open more.
pub struct RootView {
    channel: Channel,
    /// This window in the window set.
    key: WindowKey,
    /// `None`: the window was started without a daemon connection.
    connection: Option<Entity<DaemonConnection>>,
    workbench: Workbench,
    /// Where requests go while a connection is open.
    requests: Option<async_channel::Sender<DaemonRequest>>,
    /// The daemon process of the open connection.
    instance: Option<[u8; 16]>,
    /// The notebook panes of the shown view.
    panes: BTreeMap<PaneId, PaneSlot>,
    next_tag: u32,
    /// The window's own focus, on an element of no size: it has the keyboard when nothing else
    /// does (no view, an empty view, the focused pane gone), so that keys still reach the
    /// window's commands (spec §8.5 "Everything works from the keyboard").
    focus: FocusHandle,
    sidebar_focus: FocusHandle,
    /// The sidebar entry under the keyboard cursor.
    sidebar_cursor: Option<SidebarItem>,
    dialog_focus: FocusHandle,
    /// The view and pane where the root last saw the keyboard as its workbench said (it moved it
    /// there, or found it there): a pane that holds the keyboard while the workbench still
    /// names this one took it from the user ([`RootView::adopt_focus`]).
    focus_synced: StdCell<Option<(ViewId, PaneId)>>,
    dialog: Option<OpenDialog>,
    /// The command palette, while it is open (spec §3.1).
    palette: Option<OpenPalette>,
    /// Programs' clipboard writes and the questions about them (spec §12.2).
    clipboard: ClipboardPrompts,
    /// The question's bar of each pane of the shown view whose notebook's kernel asks.
    clipboard_bars: BTreeMap<PaneId, OpenBar>,
    /// How long a bar takes no answer after it appeared or changed ([`clipboard::KEY_GRACE`]
    /// or longer).
    clipboard_grace: Duration,
    toast: Option<Toast>,
    toast_timer: Option<Task<()>>,
    drag: Option<Drag>,
    /// The bounds of each split of the shown view in the last frame, by path.
    split_bounds: Rc<RefCell<HashMap<Vec<usize>, Bounds<Pixels>>>>,
    /// The size of the content region in the last frame.
    content_size: Rc<StdCell<Option<Size<Pixels>>>>,
    /// The terminal font, for the minimum pane size (spec §3.9: in cells).
    font: Font,
    /// The terminal font's cell size in the last frame (width, height).
    cell: (f32, f32),
    cache_dir: Option<PathBuf>,
    /// The workbench revision and the count of window changes last written to the cache.
    cached: (u64, u64),
    /// Counts the changes of the window's place on the screen.
    window_changes: u64,
    /// A daemon listed the workbench on this window: only then is the cache written.
    listed: bool,
    cache_task: Option<Task<()>>,
    shown: ShellText,
    /// A runbook read from a file and its title, while its dialog asks which profile opens it.
    runbook: Option<(Runbook, String)>,
    /// A run batch while its confirmation is open: the pane that asked, and the batch.
    batch: Option<(PaneId, RunBatch)>,
    /// A workspace's settings while the clipboard setting's dialog is open.
    settings: Option<WorkspaceSettings>,
    renders: u64,
    /// Shows the cached workbench once the window is up, then hands on what the daemon says.
    _messages: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl RootView {
    /// Creates the root view of window `start.key` for the daemon of `start.channel`.
    ///
    /// With a `connection` the view shows what that entity knows and is redrawn when it
    /// changes, and only then (spec §1.5 M-09). Without one the window is offline. With
    /// `start.restore` the window first shows that workbench, the one it cached when it last
    /// ran or the one of the window that opened it (spec §10.4); with `start.cache_dir` it keeps
    /// the cache up to date.
    #[must_use]
    pub(crate) fn new(
        start: WindowStart,
        connection: Option<Entity<DaemonConnection>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let WindowStart { channel, cache_dir, clipboard_grace, key, restore } = start;
        let mut subscriptions = Vec::new();
        if let Some(connection) = &connection {
            subscriptions.push(cx.observe(connection, |_, _, cx| cx.notify()));
        }
        subscriptions.push(cx.on_release(|root, cx| root.window_closed(cx)));
        // Where the window is, and which window was active last, are the window set's.
        subscriptions.push(cx.observe_window_bounds(window, |root, window, cx| {
            root.bounds_changed(window, cx);
        }));
        subscriptions.push(cx.observe_window_activation(window, |root, window, cx| {
            if window.is_window_active() {
                cx.default_global::<AppWindows>().set.activated(root.key);
            }
        }));
        let bounds = crate::saved_bounds(window.window_bounds());
        cx.default_global::<AppWindows>().set.update(key, |saved| saved.bounds = Some(bounds));
        let messages = connection
            .as_ref()
            .and_then(|connection| connection.update(cx, |c, _| c.take_messages()));
        // The cached workbench is shown right after the window is up, not while it opens: a
        // window is visible but answers no message while it is being built, and UI Automation
        // gives up on a window that does not answer (spec §8.5). What the daemon says waits
        // until then, so that its workbench reconciles the cached one (spec §10.4) and the
        // cached view, focused panes, and maximized panes stay where they still fit.
        let listener = (messages.is_some() || restore.is_some()).then(|| {
            cx.spawn_in(window, async move |this, cx| {
                if let Some((state, selection)) = restore {
                    let shown = this.update_in(cx, |root, window, cx| {
                        root.workbench.restore_cached(state, selection);
                        root.cached = (root.workbench.revision(), root.window_changes);
                        root.after_change(window, cx);
                        cx.notify();
                    });
                    if shown.is_err() {
                        return;
                    }
                }
                let Some(messages) = messages else { return };
                while let Ok(message) = messages.recv().await {
                    let received =
                        this.update_in(cx, |root, window, cx| root.receive(message, window, cx));
                    if received.is_err() {
                        // The window is gone; so is the reason to listen.
                        break;
                    }
                }
            })
        });
        let workbench = Workbench::new();
        let cached = (workbench.revision(), 0);
        let mut root = Self {
            channel,
            key,
            connection,
            workbench,
            requests: None,
            instance: None,
            panes: BTreeMap::new(),
            next_tag: 1,
            focus: cx.focus_handle(),
            sidebar_focus: cx.focus_handle(),
            sidebar_cursor: None,
            dialog_focus: cx.focus_handle(),
            focus_synced: StdCell::new(None),
            dialog: None,
            palette: None,
            clipboard: ClipboardPrompts::new(),
            clipboard_bars: BTreeMap::new(),
            clipboard_grace,
            toast: None,
            toast_timer: None,
            drag: None,
            split_bounds: Rc::new(RefCell::new(HashMap::new())),
            content_size: Rc::new(StdCell::new(None)),
            font: default_terminal_font(cx),
            cell: (8., 16.),
            cache_dir,
            cached,
            window_changes: 0,
            listed: false,
            cache_task: None,
            shown: ShellText::default(),
            runbook: None,
            batch: None,
            settings: None,
            renders: 0,
            _messages: listener,
            _subscriptions: subscriptions,
        };
        root.after_change(window, cx);
        // Spec §10.6: a keymap file with problems is one notice; the window opens all the same.
        if let Some(text) = keymap::take_notice(cx) {
            root.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
        }
        root
    }

    /// The open command palette, if any (spec §3.1).
    #[must_use]
    pub fn palette(&self) -> Option<&Palette> {
        self.palette.as_ref().map(|open| &open.palette)
    }

    /// The release channel whose daemon this window belongs to (spec §6.8).
    #[must_use]
    pub fn channel(&self) -> &Channel {
        &self.channel
    }

    /// The entity that follows the daemon, unless the window is offline.
    #[must_use]
    pub fn connection(&self) -> Option<&Entity<DaemonConnection>> {
        self.connection.as_ref()
    }

    /// The workbench the window shows.
    #[must_use]
    pub fn workbench(&self) -> &Workbench {
        &self.workbench
    }

    /// The focused pane of the shown view, if it has one.
    #[must_use]
    pub fn pane(&self) -> Option<&Entity<NotebookPane>> {
        let view = self.workbench.active_view()?;
        let pane = self.workbench.focused_pane(view)?;
        self.panes.get(&pane).map(|slot| &slot.entity)
    }

    /// The notebook pane of `pane`, if the shown view holds it.
    #[must_use]
    pub fn pane_entity(&self, pane: PaneId) -> Option<&Entity<NotebookPane>> {
        self.panes.get(&pane).map(|slot| &slot.entity)
    }

    /// The open dialog, if any.
    #[must_use]
    pub fn dialog(&self) -> Option<&Dialog> {
        self.dialog.as_ref().map(|open| &open.dialog)
    }

    /// The clipboard questions' bars, by pane (spec §12.2).
    pub fn clipboard_bars(&self) -> impl Iterator<Item = (PaneId, &Entity<ClipboardBar>)> {
        self.clipboard_bars.iter().map(|(pane, bar)| (*pane, &bar.entity))
    }

    /// The toast shown, if any.
    #[must_use]
    pub fn toast(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    /// The daemon connection status shown in the status bar.
    #[must_use]
    pub fn daemon_status(&self, cx: &App) -> DaemonStatus {
        match &self.connection {
            Some(connection) => connection.read(cx).status().clone(),
            None => DaemonStatus::Offline,
        }
    }

    /// The text of the last frame that was rendered; empty before the first one.
    ///
    /// Tests assert on this rather than on the state: a change that was not followed by a
    /// frame does not show up here.
    #[must_use]
    pub fn shown(&self) -> &ShellText {
        &self.shown
    }

    /// How many frames of this view have been rendered. An idle window renders none (spec
    /// §1.5 M-09); tests and diagnostics read the count.
    #[must_use]
    pub fn render_count(&self) -> u64 {
        self.renders
    }

    // ---- the connection ------------------------------------------------------------------

    fn receive(&mut self, message: ConnectionMessage, window: &mut Window, cx: &mut Context<Self>) {
        match message {
            ConnectionMessage::Connected { instance, requests } => {
                self.instance = Some(instance);
                self.requests = Some(requests.clone());
                self.workbench.connected();
                let mut drafts = Vec::new();
                for (pane, slot) in &self.panes {
                    let requests = requests.clone();
                    slot.entity.update(cx, |notebook, cx| {
                        notebook.connection_opened(instance, requests, window, cx);
                    });
                    drafts.push(DaemonRequest::GetPaneDraft { view: slot.view, pane: *pane });
                }
                self.send(drafts);
            }
            ConnectionMessage::Disconnected => {
                self.instance = None;
                self.requests = None;
                self.workbench.disconnected();
                for slot in self.panes.values() {
                    slot.entity.update(cx, |notebook, cx| notebook.connection_closed(window, cx));
                }
                // Client.md "Clipboard": questions end with the connection.
                self.clipboard.disconnected();
            }
            ConnectionMessage::Event(event) => {
                // What concerns panes only (a document's deltas, streamed lines, live screens,
                // answers to a pane's requests, who typed last) leaves the root as it was: the
                // panes draw again themselves, streamed output at its own pace
                // (`notebook::pacing`), and the root neither redraws the window for it nor
                // looks at the focus (spec §1.5 M-08, §3.1).
                let changes_root = changes_root(&event);
                self.route(*event, window, cx);
                if !changes_root {
                    return;
                }
            }
        }
        self.after_change(window, cx);
        cx.notify();
    }

    /// Hands one thing the daemon said to the workbench or to the panes it concerns; see
    /// [`changes_root`] for which concern the root.
    fn route(&mut self, event: DaemonEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            DaemonEvent::Workbench(state) => {
                self.listed = true;
                let requests = self.workbench.apply_listing(*state);
                self.send(requests);
            }
            DaemonEvent::Answered { id, result } => {
                let requests = self.workbench.answered(id, result);
                self.send(requests);
            }
            DaemonEvent::PaneDraft { pane, draft, .. } => {
                if let Some(slot) = self.panes.get(&pane) {
                    slot.entity.update(cx, |notebook, cx| notebook.restore_draft(pane, &draft, cx));
                }
            }
            DaemonEvent::Kernel(info) => {
                if info.state.is_final() {
                    self.clipboard.kernel_ended(info.id);
                }
                self.workbench.kernel_changed(info.clone());
                self.hand_to_panes(|_| true, &DaemonEvent::Kernel(info), window, cx);
            }
            // Who typed last: to the panes of that kernel session, for their indicator (spec
            // §4.6).
            DaemonEvent::LastInput { kernel, input } => {
                for slot in self.panes.values() {
                    slot.entity.update(cx, |pane, cx| pane.typing_reported(kernel, input, cx));
                }
            }
            // The bar follows in `after_change`.
            DaemonEvent::Clipboard(request) => {
                if let Some(write) = self.clipboard.request(request) {
                    write_clipboard(&write, cx);
                }
            }
            DaemonEvent::ClipboardSettled(settled) => self.clipboard.settled(&settled),
            DaemonEvent::Snapshot(snapshot) => {
                let document = snapshot.document;
                let event = DaemonEvent::Snapshot(snapshot);
                self.hand_to_panes(|pane| pane.document_id() == Some(document), &event, window, cx);
            }
            DaemonEvent::Delta(delta) => {
                let document = delta.document;
                let event = DaemonEvent::Delta(delta);
                self.hand_to_panes(|pane| pane.document_id() == Some(document), &event, window, cx);
            }
            DaemonEvent::DocumentEnded(document) => {
                let event = DaemonEvent::DocumentEnded(document);
                self.hand_to_panes(|pane| pane.document_id() == Some(document), &event, window, cx);
            }
            DaemonEvent::Lines(lines) => {
                let source = lines.source;
                let event = DaemonEvent::Lines(lines);
                self.hand_to_panes(|pane| pane.model().has_source(source), &event, window, cx);
            }
            // Only to the panes that watch the run: a flood's screen updates (up to 250 a
            // second) do not draw the other panes again.
            DaemonEvent::Screen(update) => {
                let run = update.run;
                let event = DaemonEvent::Screen(update);
                self.hand_to_panes(|pane| pane.model().watches_screen(run), &event, window, cx);
            }
            DaemonEvent::ScreenEnded(run) => {
                let event = DaemonEvent::ScreenEnded(run);
                self.hand_to_panes(|pane| pane.model().watches_screen(run), &event, window, cx);
            }
            // A typed output item's content and an image's asset: to the panes that show it.
            DaemonEvent::ItemContent(content) => {
                let item = content.item;
                let event = DaemonEvent::ItemContent(content);
                self.hand_to_panes(|pane| pane.model().has_item(item), &event, window, cx);
            }
            DaemonEvent::Image { item, bytes } => {
                let event = DaemonEvent::Image { item, bytes };
                self.hand_to_panes(|pane| pane.model().has_item(item), &event, window, cx);
            }
            DaemonEvent::Text { source, text } => {
                let event = DaemonEvent::Text { source, text };
                self.hand_to_panes(|pane| pane.model().has_source(source), &event, window, cx);
            }
            // What the daemon's workbench stream says changed (client protocol 2.3). A runbook
            // another program opened is shown in the window that was active last, and never
            // in place of what a window showed because another window of this GUI made it.
            DaemonEvent::WorkbenchChanged(change) => {
                let app = cx.try_global::<AppWindows>();
                let follows_new =
                    app.and_then(|app| app.set.last_active()).is_none_or(|key| key == self.key);
                let requests = self.workbench.changed_with(*change, |surface| {
                    follows_new && !app.is_some_and(|app| app.was_made_here(surface))
                });
                self.send(requests);
            }
            DaemonEvent::WorkbenchEnded(resume_after) => {
                self.send(vec![DaemonRequest::SubscribeWorkbench { resume_after }]);
            }
            // A fetch the link had no room for: to the panes that may have asked.
            DaemonEvent::NoRoom(request) => {
                let (item, source) = match &*request {
                    DaemonRequest::FetchItem(item) | DaemonRequest::FetchImage { item, .. } => {
                        (Some(*item), None)
                    }
                    DaemonRequest::FetchText { source, .. } => (None, Some(*source)),
                    _ => (None, None),
                };
                let event = DaemonEvent::NoRoom(request);
                let wanted = |pane: &NotebookPane| {
                    item.is_some_and(|item| pane.model().has_item(item))
                        || source.is_some_and(|source| pane.model().has_source(source))
                };
                self.hand_to_panes(wanted, &event, window, cx);
            }
            event @ (DaemonEvent::Completions { id, .. }
            | DaemonEvent::History { id, .. }
            | DaemonEvent::SearchResults { id, .. }
            | DaemonEvent::SearchBusy { id }
            | DaemonEvent::PathTranslated { id, .. }
            | DaemonEvent::LinkResolved { id, .. }) => {
                let tag = editor_request_tag(id);
                self.hand_to_panes(|pane| pane.tag() == tag, &event, window, cx);
            }
            DaemonEvent::Failed { request, error } => {
                let event = DaemonEvent::Failed { request, error: error.clone() };
                match request {
                    RequestKind::Complete(id)
                    | RequestKind::History(id)
                    | RequestKind::Search(id) => {
                        let tag = editor_request_tag(id);
                        self.hand_to_panes(|pane| pane.tag() == tag, &event, window, cx);
                    }
                    RequestKind::SubscribeDocument(document) | RequestKind::Submit(document) => {
                        self.hand_to_panes(
                            |pane| pane.document_id() == Some(document),
                            &event,
                            window,
                            cx,
                        );
                    }
                    RequestKind::Fetch { source, .. } => {
                        self.hand_to_panes(
                            |pane| pane.model().has_source(source),
                            &event,
                            window,
                            cx,
                        );
                    }
                    RequestKind::SubscribeScreen(_) | RequestKind::Input(_) => {
                        self.hand_to_panes(|_| true, &event, window, cx);
                    }
                    RequestKind::Item(item) => {
                        self.hand_to_panes(|pane| pane.model().has_item(item), &event, window, cx);
                    }
                    RequestKind::Workbench => {
                        let why = display_line(&error, 160);
                        self.show_toast(
                            Toast {
                                text: format!("The workbench could not be listed: {why}"),
                                undo: None,
                                end_kernel: None,
                            },
                            cx,
                        );
                    }
                    RequestKind::Document | RequestKind::PaneState | RequestKind::PaneDraft(_) => {
                        // The daemon's text carries no output; debug level only.
                        tracing::debug!(?request, %error, "a request failed");
                    }
                }
            }
        }
    }

    /// Hands `event` to every pane `wanted` picks.
    fn hand_to_panes(
        &mut self,
        wanted: impl Fn(&NotebookPane) -> bool,
        event: &DaemonEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets: Vec<Entity<NotebookPane>> = self
            .panes
            .values()
            .filter(|slot| wanted(slot.entity.read(cx)))
            .map(|slot| slot.entity.clone())
            .collect();
        for entity in targets {
            let event = event.clone();
            entity.update(cx, |notebook, cx| notebook.daemon_event(event, window, cx));
        }
    }

    fn send(&self, requests: Vec<DaemonRequest>) {
        let Some(sender) = &self.requests else { return };
        for request in requests {
            if let Err(error) = sender.try_send(request) {
                tracing::debug!(%error, "a request could not be queued for the daemon");
            }
        }
    }

    // ---- keeping panes, focus, notices, and the cache in line with the workbench ------------

    /// After every change: the panes of the shown view, the focus, the clipboard question's
    /// bar, the workbench's notices, and the cache.
    fn after_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_panes(window, cx);
        self.sync_clipboard_bars(window, cx);
        for notice in self.workbench.take_notices() {
            self.show_toast(Toast { text: notice, undo: None, end_kernel: None }, cx);
        }
        if let Some(settings) = self.workbench.take_settings() {
            self.clipboard_dialog(settings, window, cx);
        }
        for (document, runs) in self.workbench.take_batch_answers() {
            let watching: Vec<Entity<NotebookPane>> = self
                .panes
                .values()
                .filter(|slot| slot.entity.read(cx).document_id() == Some(document))
                .map(|slot| slot.entity.clone())
                .collect();
            for entity in watching {
                let runs = runs.clone();
                entity.update(cx, |notebook, cx| notebook.batch_answered(runs, window, cx));
            }
        }
        // The notebooks this window made: another window of the GUI does not switch to a view
        // made for one of them (it did not ask for it).
        let created = self.workbench.take_created();
        if !created.is_empty() {
            cx.default_global::<AppWindows>().made(created);
        }
        // A notebook moved to a new window, or shown in one: its view exists now.
        for view in self.workbench.take_windows_to_open() {
            let selection = Selection { active: Some(view), ..Selection::default() };
            self.open_window_with(selection, window, cx);
        }
        self.schedule_cache(cx);
    }

    /// One notebook pane per pane of the shown view: new ones are made (and told about the
    /// connection, and asked for their drafts), gone ones dropped (and their subscriptions
    /// ended), and every one placed with its chrome.
    fn sync_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.workbench.active_view();
        let layout = view.and_then(|view| self.workbench.layout(view));
        let wanted: Vec<PaneId> =
            layout.as_ref().map(|l| l.panes().iter().map(|p| p.id).collect()).unwrap_or_default();

        // Gone panes: their live screens end, and their documents unless another pane shows
        // them.
        let gone: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(pane, slot)| Some(slot.view) != view || !wanted.contains(pane))
            .map(|(pane, _)| *pane)
            .collect();
        let mut requests = Vec::new();
        let mut released = Vec::new();
        // The keyboard focus is lost with a pane that goes, or there is none yet.
        let mut lost = window.focused(cx).is_none();
        for pane in gone {
            if let Some(slot) = self.panes.remove(&pane) {
                let notebook = slot.entity.read(cx);
                lost |= notebook.contains_focus(window, cx);
                requests.extend(notebook.closing_requests());
                released.extend(notebook.document_id());
            }
        }
        let Some(view) = view else {
            self.send(requests);
            if lost {
                window.focus(&self.focus, cx);
            }
            return;
        };

        let mut drafts = Vec::new();
        let mut made = Vec::new();
        for pane in &wanted {
            if self.panes.contains_key(pane) {
                continue;
            }
            made.push(*pane);
            let tag = self.next_tag;
            self.next_tag += 1;
            let entity = cx.new(|cx| NotebookPane::new(tag, window, cx));
            let focus = entity.read(cx).focus_handle(cx);
            let pane_id = *pane;
            let subscriptions = vec![
                cx.subscribe_in(&entity, window, Self::on_pane_event),
                cx.on_focus_in(&focus, window, move |root: &mut Self, window, cx| {
                    root.pane_focused(view, pane_id, window, cx);
                }),
            ];
            if let (Some(instance), Some(requests)) = (self.instance, self.requests.clone()) {
                entity.update(cx, |notebook, cx| {
                    notebook.connection_opened(instance, requests, window, cx);
                });
                drafts.push(DaemonRequest::GetPaneDraft { view, pane: *pane });
            }
            self.panes.insert(*pane, PaneSlot { entity, view, _subscriptions: subscriptions });
        }
        let shown: Vec<_> =
            self.panes.values().filter_map(|slot| slot.entity.read(cx).document_id()).collect();
        requests.extend(
            released
                .into_iter()
                .filter(|document| !shown.contains(document))
                .map(DaemonRequest::UnsubscribeDocument),
        );
        requests.extend(drafts);

        self.adopt_focus(view, window, cx);
        let several = wanted.len() > 1;
        let focused = self.workbench.focused_pane(view);
        let maximized = self.workbench.maximized_pane(view);
        for (pane, slot) in &self.panes {
            let placement = self.workbench.placement(view, *pane);
            // A pane made now learns the kernel sessions the daemon announced before it
            // existed (a reopened view, another view shown, a notebook shown elsewhere too).
            let kernels: Vec<KernelSessionInfo> = match &placement {
                Some(placement) if made.contains(pane) => {
                    self.workbench.kernels_of(placement.surface.id).cloned().collect()
                }
                _ => Vec::new(),
            };
            let chrome = chrome(*pane, several, focused, maximized);
            slot.entity.update(cx, |notebook, cx| {
                notebook.place(placement, window, cx);
                notebook.set_chrome(chrome, cx);
                for info in kernels {
                    notebook.daemon_event(DaemonEvent::Kernel(info), window, cx);
                }
            });
        }
        self.send(requests);
        if lost && self.workbench.focused_pane(view).is_none() {
            // An empty view: the window keeps the keyboard.
            window.focus(&self.focus, cx);
        }
        self.sync_focus(view, window, cx);
    }

    /// Keeps the keyboard focus in the view's focused pane (spec §3.3: the input editor is
    /// focused when a notebook opens; a new notebook gets the focus). The sidebar, a dialog and
    /// the command palette keep it while they have it.
    fn sync_focus(&self, view: ViewId, window: &mut Window, cx: &mut App) {
        if self.keyboard_outside_panes(window, cx) {
            return;
        }
        let Some(target) = self.workbench.focused_pane(view) else { return };
        if self.focus_holder(window, cx) == Some(target) {
            self.focus_synced.set(Some((view, target)));
        } else {
            self.focus_pane(view, window, cx);
        }
    }

    /// Spec §3.1: a click on a notebook gives it the keyboard. GPUI moves the focus at once and
    /// tells the workbench through the pane's focus-in listener, which runs after the next
    /// frame; anything that syncs the panes before that (a daemon message about the workbench
    /// or a kernel) must not move the focus back. So the pane that holds the keyboard becomes
    /// the view's focused pane, unless the workbench named another one since the root last saw
    /// the keyboard where it said (a key that moves it, a closed or new pane, another view):
    /// then the workbench wins and [`Self::sync_focus`] moves the keyboard there.
    fn adopt_focus(&mut self, view: ViewId, window: &Window, cx: &App) {
        let target = self.workbench.focused_pane(view);
        let unchanged = target.is_some() && self.focus_synced.get() == target.map(|p| (view, p));
        if !unchanged || self.keyboard_outside_panes(window, cx) {
            return;
        }
        if let Some(holder) = self.focus_holder(window, cx).filter(|holder| Some(*holder) != target)
        {
            self.workbench.set_focused(view, holder);
            self.focus_synced.set(Some((view, holder)));
        }
    }

    /// Whether the sidebar, a dialog, the command palette, or a clipboard question's bar has
    /// the keyboard, which they keep while they have it.
    fn keyboard_outside_panes(&self, window: &Window, cx: &App) -> bool {
        self.dialog.is_some()
            || self.palette.is_some()
            || self.sidebar_focus.contains_focused(window, cx)
            || self.clipboard_bar_focused(window, cx)
    }

    /// The pane of the shown view that holds the keyboard, if one does.
    fn focus_holder(&self, window: &Window, cx: &App) -> Option<PaneId> {
        self.panes
            .iter()
            .find(|(_, slot)| slot.entity.read(cx).contains_focus(window, cx))
            .map(|(pane, _)| *pane)
    }

    /// Gives the keyboard focus to the focused pane of `view`: its live cell or its editor.
    fn focus_pane(&self, view: ViewId, window: &mut Window, cx: &mut App) {
        let Some(pane) = self.workbench.focused_pane(view) else { return };
        if let Some(slot) = self.panes.get(&pane) {
            slot.entity.update(cx, |notebook, cx| notebook.focus_input(window, cx));
            self.focus_synced.set(Some((view, pane)));
        }
    }

    fn pane_focused(
        &mut self,
        view: ViewId,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workbench.focused_pane(view) != Some(pane) {
            self.workbench.set_focused(view, pane);
            self.after_change(window, cx);
            cx.notify();
        }
    }

    fn show_toast(&mut self, toast: Toast, cx: &mut Context<Self>) {
        self.toast = Some(toast);
        self.toast_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_TIME).await;
            this.update(cx, |root, cx| {
                root.toast = None;
                root.toast_timer = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// What the window cache would write now: the workbench revision and the window changes.
    fn cache_revision(&self) -> (u64, u64) {
        (self.workbench.revision(), self.window_changes)
    }

    /// Keeps this window's selection in the window set, and writes the cache [`CACHE_DELAY`]
    /// after the workbench or the window last changed, once a daemon has listed it on this
    /// window.
    fn schedule_cache(&mut self, cx: &mut Context<Self>) {
        let revision = self.cache_revision();
        if revision == self.cached {
            return;
        }
        let selection = self.workbench.selection();
        cx.default_global::<AppWindows>().set.update(self.key, |saved| saved.selection = selection);
        if self.cache_dir.is_none() || !self.listed {
            return;
        }
        self.cache_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CACHE_DELAY).await;
            this.update(cx, |root, cx| {
                if root.cache_revision() == revision {
                    root.write_cache(cx);
                }
            })
            .ok();
        }));
    }

    /// The workbench and the window set as the cache keeps them (spec §10.4): this window's
    /// listing of the workbench, and every window of the set, this one with its selection now.
    fn cache_contents(&self, cx: &mut App) -> (WorkbenchState, Vec<SavedWindow>) {
        let (state, selection) = self.workbench.snapshot();
        let set = &mut cx.default_global::<AppWindows>().set;
        set.update(self.key, |saved| saved.selection = selection);
        (state, set.saved())
    }

    /// Writes the cache on a background thread.
    fn write_cache(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.cache_dir.clone() else { return };
        self.cached = self.cache_revision();
        let (state, windows) = self.cache_contents(cx);
        let write = cache::next_write();
        cx.background_spawn(async move {
            if let Err(error) = cache::save(&dir, &state, &windows, write) {
                tracing::debug!(%error, "the workbench cache could not be written");
            }
        })
        .detach();
    }

    /// The window closes: it leaves the window set (unless it is the last window or the
    /// application quits, spec §10.4), and the cache is written now.
    fn window_closed(&mut self, cx: &mut App) {
        let selection = self.workbench.selection();
        let set = &mut cx.default_global::<AppWindows>().set;
        set.update(self.key, |saved| saved.selection = selection);
        set.closed(self.key);
        let Some(dir) = self.cache_dir.clone() else { return };
        if !self.listed {
            return;
        }
        let (state, windows) =
            (self.workbench.snapshot().0, cx.default_global::<AppWindows>().set.saved());
        if let Err(error) = cache::save(&dir, &state, &windows, cache::next_write()) {
            tracing::debug!(%error, "the workbench cache could not be written");
        }
    }

    /// The window moved or was resized: the window set keeps where it is.
    fn bounds_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let bounds = crate::saved_bounds(window.window_bounds());
        cx.default_global::<AppWindows>().set.update(self.key, |saved| saved.bounds = Some(bounds));
        self.window_changes += 1;
        self.schedule_cache(cx);
    }

    // ---- other windows (F-032) ---------------------------------------------------------------

    /// Opens another window showing `selection`, with this window's workbench until its own
    /// connection lists it, a little below and right of this one (spec §2.2, F-032).
    fn open_window_with(&mut self, selection: Selection, window: &Window, cx: &mut Context<Self>) {
        if !cx.default_global::<AppWindows>().set.can_open() {
            let text = format!(
                "No more windows: at most {} are open at once.",
                workbench::windows::MAX_WINDOWS
            );
            self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
            return;
        }
        let mut bounds = crate::saved_bounds(window.window_bounds());
        bounds.x += NEW_WINDOW_OFFSET;
        bounds.y += NEW_WINDOW_OFFSET;
        bounds.state = workbench::windows::WindowState::Windowed;
        let (state, _) = self.workbench.snapshot();
        let saved = SavedWindow { selection: selection.clone(), bounds: Some(bounds) };
        // Opened after this update: a window is not opened from inside another one's.
        cx.defer(move |cx| {
            if let Err(error) = crate::open_window(cx, Some((state, selection)), saved, None) {
                tracing::warn!(%error, "a new window did not open");
            }
        });
    }

    /// *New window*: another window with the whole workbench, showing what this one shows.
    fn new_window(&mut self, window: &Window, cx: &mut Context<Self>) {
        let selection = self.workbench.selection();
        self.open_window_with(selection, window, cx);
    }

    /// *Move pane to new window* for `pane` of the shown view.
    fn move_to_new_window(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else { return };
        let requests = self.workbench.move_to_new_window(view, pane);
        self.send(requests);
        self.after_change(window, cx);
        cx.notify();
    }

    /// *Show in another window* for `pane` of the shown view: asks which window, or a new one.
    fn show_in_window_dialog(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else { return };
        let others = self.other_windows(cx);
        self.open_dialog(Dialog::show_in_window(view, pane, &others), window, cx);
    }

    /// The other open windows, by their titles and what they show.
    fn other_windows(&self, cx: &App) -> Vec<(WindowKey, String)> {
        let Some(app) = cx.try_global::<AppWindows>() else { return Vec::new() };
        app.set
            .open_keys()
            .into_iter()
            .filter(|key| *key != self.key)
            .map(|key| {
                let shows = app
                    .set
                    .get(key)
                    .and_then(|saved| saved.selection.active)
                    .and_then(|view| self.workbench.view(view))
                    .map_or_else(|| "no view".to_owned(), |view| display_line(&view.name, 40));
                // Named as its title names it.
                let title = crate::window_title(app.set.number(key).unwrap_or(1));
                (key, format!("{title} \u{b7} {shows}"))
            })
            .collect()
    }

    /// Shows the notebook of `pane` of `view` in the view window `target` shows as well.
    fn show_in_other_window(
        &mut self,
        view: ViewId,
        pane: PaneId,
        target: WindowKey,
        cx: &mut Context<Self>,
    ) -> Vec<DaemonRequest> {
        let shown = cx
            .try_global::<AppWindows>()
            .and_then(|app| app.set.get(target))
            .and_then(|saved| saved.selection.active);
        let text = match shown {
            None => "That window shows no view: open one there first.".to_owned(),
            Some(shown) if shown == view => {
                "That window shows this view: the notebook is there already.".to_owned()
            }
            Some(shown) => {
                let (area, min) = self.area_and_min();
                let requests = self.workbench.show_in_view(view, pane, shown, area, min);
                if requests.is_empty() {
                    return requests;
                }
                let name = self
                    .workbench
                    .view(shown)
                    .map(|v| display_line(&v.name, 60))
                    .unwrap_or_default();
                let text = format!("Also shown in the other window, in \u{201c}{name}\u{201d}.");
                self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
                return requests;
            }
        };
        self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
        Vec::new()
    }

    /// *Quit*: every window closes and the window set is kept for the next start (spec §10.4).
    fn quit(&mut self, cx: &mut Context<Self>) {
        cx.default_global::<AppWindows>().set.quit();
        if let Some(dir) = self.cache_dir.clone()
            && self.listed
        {
            let (state, windows) = self.cache_contents(cx);
            if let Err(error) = cache::save(&dir, &state, &windows, cache::next_write()) {
                tracing::debug!(%error, "the workbench cache could not be written");
            }
        }
        cx.quit();
    }

    // ---- what the user does ------------------------------------------------------------------

    /// The content region's size and a pane's minimum size, in logical pixels (spec §3.9).
    fn area_and_min(&self) -> ((f32, f32), (f32, f32)) {
        let area = self
            .content_size
            .get()
            .map_or((1100., 650.), |size| (f32::from(size.width), f32::from(size.height)));
        let min = (
            MIN_PANE_CELLS.0 * self.cell.0 + PANE_CHROME.0,
            MIN_PANE_CELLS.1 * self.cell.1 + PANE_CHROME.1,
        );
        (area, min)
    }

    /// Runs a model action on the shown view and sends what it asks for.
    fn with_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut Workbench, ViewId, (f32, f32), (f32, f32)) -> Vec<DaemonRequest>,
    ) {
        let Some(view) = self.workbench.active_view() else { return };
        let (area, min) = self.area_and_min();
        let requests = action(&mut self.workbench, view, area, min);
        self.send(requests);
        self.after_change(window, cx);
        self.focus_pane(view, window, cx);
        cx.notify();
    }

    fn split(&mut self, edge: Edge, window: &mut Window, cx: &mut Context<Self>) {
        self.with_view(window, cx, |workbench, view, area, min| {
            match workbench.default_profile(Some(view)) {
                Some(profile) => workbench.new_notebook(view, profile, edge, area, min),
                None => Vec::new(),
            }
        });
    }

    fn focus_towards(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else { return };
        if self.workbench.focus_towards(view, direction).is_some() {
            self.after_change(window, cx);
            self.focus_pane(view, window, cx);
            cx.notify();
        }
    }

    fn swap_towards(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        self.with_view(window, cx, |workbench, view, _, _| workbench.swap_towards(view, direction));
    }

    fn resize_towards(
        &mut self,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_view(window, cx, |workbench, view, area, min| {
            workbench.resize_towards(view, direction, area, min)
        });
    }

    /// Closes `pane` of the shown view (spec §3.10 "Close pane"): a toast offers *Undo* and,
    /// when its kernel is now detached, *End kernel*.
    fn close_pane(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else { return };
        let (requests, closed) = self.workbench.close_pane(view, pane);
        self.send(requests);
        if let Some(closed) = closed {
            let text = if closed.detached.is_some() {
                format!("Pane closed. \u{201c}{}\u{201d} keeps running, detached.", closed.title)
            } else {
                format!("Pane closed: \u{201c}{}\u{201d}.", closed.title)
            };
            self.show_toast(Toast { text, undo: Some(view), end_kernel: closed.detached }, cx);
        }
        self.after_change(window, cx);
        self.focus_pane(view, window, cx);
        cx.notify();
    }

    /// A pane header's button (spec §3.9, §3.10).
    fn pane_action(
        &mut self,
        pane: PaneId,
        action: PaneAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.workbench.active_view() else { return };
        self.workbench.set_focused(view, pane);
        let surface = self.workbench.placement(view, pane).map(|placement| placement.surface.id);
        match action {
            PaneAction::SplitRight => self.split(Edge::Right, window, cx),
            PaneAction::SplitDown => self.split(Edge::Bottom, window, cx),
            PaneAction::ToggleMaximize => {
                self.workbench.toggle_maximize(view, pane);
                self.after_change(window, cx);
                self.focus_pane(view, window, cx);
                cx.notify();
            }
            PaneAction::Close => self.close_pane(pane, window, cx),
            PaneAction::RestartKernel => {
                if let Some(surface) = surface {
                    self.restart_kernel(surface, window, cx);
                }
            }
            PaneAction::EndKernel => {
                if let Some(surface) = surface {
                    self.end_kernel(surface, window, cx);
                }
            }
            PaneAction::Delete => {
                if let Some(surface) = surface {
                    self.delete_surface(surface, window, cx);
                }
            }
            PaneAction::ShowInView => {
                let workspace = self.workbench.active_workspace();
                let targets: Vec<(ViewId, String)> = workspace
                    .map(|workspace| self.workbench.open_views(workspace))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|other| other.id != view)
                    .map(|other| (other.id, other.name.clone()))
                    .collect();
                if targets.is_empty() {
                    let text = "There is no other open view in this workspace: create one in the \
                                sidebar first."
                        .to_owned();
                    self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
                } else {
                    self.open_dialog(Dialog::show_in_view(view, pane, &targets), window, cx);
                }
            }
            PaneAction::Menu => {
                let title = self
                    .workbench
                    .placement(view, pane)
                    .map(|placement| placement.surface.title)
                    .unwrap_or_default();
                let mut actions = vec![PaneAction::RestartKernel];
                if surface.is_some_and(|surface| self.workbench.live_kernel(surface).is_some()) {
                    actions.push(PaneAction::EndKernel);
                }
                actions.extend([PaneAction::ShowInView, PaneAction::Delete]);
                let windows = [WindowAction::MoveToNewWindow, WindowAction::ShowInWindow];
                self.open_dialog(Dialog::pane_menu(pane, &title, &actions, &windows), window, cx);
            }
        }
    }

    fn on_pane_event(
        &mut self,
        entity: &Entity<NotebookPane>,
        event: &PaneEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) =
            self.panes.iter().find(|(_, slot)| slot.entity == *entity).map(|(id, _)| *id)
        else {
            return;
        };
        match event {
            PaneEvent::Action(action) => self.pane_action(pane, *action, window, cx),
            PaneEvent::Notice(text) => {
                let toast = Toast { text: text.clone(), undo: None, end_kernel: None };
                self.show_toast(toast, cx);
            }
            PaneEvent::RunBatch(batch) => self.confirm_batch(pane, batch.clone(), window, cx),
        }
    }

    /// Restarts the kernel of `surface`, asking first if a run is in progress (spec §3.10).
    fn restart_kernel(&mut self, surface: SurfaceId, window: &mut Window, cx: &mut Context<Self>) {
        let busy = self.kernel_row(surface).filter(|row| row.busy);
        match busy {
            Some(row) => self.open_dialog(Dialog::restart_kernel(&row), window, cx),
            None => {
                let requests = self.workbench.restart_kernel(surface);
                self.send(requests);
            }
        }
    }

    /// Ends the kernel of `surface`, asking first if a run is in progress (spec §3.10).
    fn end_kernel(&mut self, surface: SurfaceId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.kernel_row(surface) else { return };
        if row.busy {
            self.open_dialog(Dialog::end_kernel(&row), window, cx);
        } else {
            let requests = self.workbench.end_kernel(row.kernel);
            self.send(requests);
        }
    }

    /// Deletes `surface`: always asked (spec §3.10 "Delete surface").
    fn delete_surface(&mut self, surface: SurfaceId, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.workbench.surface(surface).map(|s| s.title.clone()).unwrap_or_default();
        let live = self.kernel_row(surface);
        self.open_dialog(Dialog::delete_surface(surface, &title, live.as_ref()), window, cx);
    }

    fn kernel_row(&self, surface: SurfaceId) -> Option<workbench::KernelRow> {
        self.workbench.kernel_row(surface)
    }

    /// Closes `view`, asking when kernels would be detached (spec §3.10 "Close view").
    fn close_view(&mut self, view: ViewId, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.workbench.view(view).map(|v| v.name.clone()).unwrap_or_default();
        let impact = self.workbench.close_view_impact(view);
        match Dialog::close_view(view, &name, impact) {
            Some(dialog) => self.open_dialog(dialog, window, cx),
            None => {
                let requests = self.workbench.close_view(view, Vec::new());
                self.send(requests);
            }
        }
    }

    fn new_notebook_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else { return };
        let dialog = Dialog::new_notebook(view, Edge::Right, self.workbench.profiles());
        self.open_dialog(dialog, window, cx);
    }

    /// Asks for the name of a new workspace (spec §3.1).
    fn new_workspace_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.workbench.workspaces().len() + 1;
        let dialog = Dialog::name_prompt(
            Purpose::CreateWorkspace,
            "New workspace",
            &format!("Workspace {count}"),
            "Create",
        );
        self.open_dialog(dialog, window, cx);
    }

    /// Asks for the name of a new view of `workspace` (spec §3.1).
    fn new_view_dialog(
        &mut self,
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.workbench.open_views(workspace).len() + 1;
        let dialog = Dialog::name_prompt(
            Purpose::CreateView(workspace),
            "New view",
            &format!("View {count}"),
            "Create",
        );
        self.open_dialog(dialog, window, cx);
    }

    /// The workspace of the shown view, else the first one.
    fn current_workspace(&self) -> Option<WorkspaceId> {
        self.workbench
            .active_workspace()
            .or_else(|| self.workbench.workspaces().first().map(|workspace| workspace.id))
    }

    // ---- the command palette (spec §3.1, §8.3, F-018) ----------------------------------------

    /// Opens the palette over the focus with the commands that can run there, each with the
    /// keys that run it there; or closes it. Not over a dialog, which is modal.
    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_some() {
            self.dismiss_palette(window, cx);
            return;
        }
        if self.dialog.is_some() {
            return;
        }
        let returns_to = window.focused(cx);
        let mut root_context = gpui::KeyContext::default();
        root_context.add(workbench::KEY_CONTEXT);
        let entries: Vec<palette::Entry> = commands::commands()
            .into_iter()
            .filter(|command| command.listed)
            .filter(|command| window.is_action_available(command.action.as_ref(), cx))
            .map(|command| {
                let action = command.action.as_ref();
                // The keys that run it where the focus is; without a focus, at the root.
                let binding = returns_to
                    .as_ref()
                    .and_then(|focus| {
                        window.highest_precedence_binding_for_action_in(action, focus)
                    })
                    .or_else(|| {
                        window.highest_precedence_binding_for_action_in_context(
                            action,
                            root_context.clone(),
                        )
                    });
                palette::Entry {
                    title: command.title,
                    description: command.description,
                    shortcut: binding.map(|binding| palette::shortcut_text(&binding)),
                    action: command.action,
                }
            })
            .collect();
        let field = cx.new(InputEditor::new);
        field.update(cx, |field, cx| {
            field.set_prompt(Prompt { kernel: "Command".to_owned(), cwd: String::new() }, cx);
        });
        let subscription = cx.subscribe_in(&field, window, Self::on_palette_field);
        window.focus(&field.focus_handle(cx), cx);
        self.palette = Some(OpenPalette {
            palette: Palette::new(entries),
            field,
            returns_to,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn on_palette_field(
        &mut self,
        field: &Entity<InputEditor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::DraftChanged => {
                let text = field.read(cx).text().to_owned();
                if let Some(open) = &mut self.palette {
                    open.palette.set_query(&text);
                    cx.notify();
                }
            }
            // Enter is the palette's; should a submission get here, it runs the chosen command.
            EditorEvent::Submit(_) => self.run_palette_choice(None, window, cx),
            // The field has no completion and no history.
            EditorEvent::CompletionRequested { id, .. } => {
                let id = *id;
                field.update(cx, |field, cx| {
                    let none = console_domain::completion::Completions {
                        items: Vec::new(),
                        truncated: false,
                        kernel: console_domain::completion::KernelCompletion::Unavailable,
                    };
                    field.supply_completions(id, none, window, cx);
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

    /// Closes the palette and runs the command of row `row` (else the cursor's) where the
    /// focus was: the focus goes back there first.
    fn run_palette_choice(
        &mut self,
        row: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut open) = self.palette.take() else { return };
        if let Some(row) = row {
            open.palette.set_cursor(row);
        }
        let returns_to = open.returns_to.clone();
        let action = open.palette.into_chosen();
        self.return_focus(returns_to, window, cx);
        if let Some(action) = action {
            window.dispatch_action(action, cx);
        }
        cx.notify();
    }

    /// Closes the palette; the focus goes back where it was.
    fn dismiss_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.palette.take() {
            self.return_focus(open.returns_to, window, cx);
            cx.notify();
        }
    }

    fn move_palette_cursor(&mut self, rows: isize, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.palette {
            open.palette.move_cursor(rows);
            cx.notify();
        }
    }

    // ---- dialogs (spec §3.10, §8.3) ----------------------------------------------------------

    fn open_dialog(&mut self, dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) {
        let returns_to = window.focused(cx);
        let (editor, subscription) = match &dialog.name {
            Some(initial) => {
                let editor = cx.new(InputEditor::new);
                let initial = initial.clone();
                editor.update(cx, |editor, cx| {
                    editor.set_prompt(Prompt { kernel: "Name".to_owned(), cwd: String::new() }, cx);
                    editor.set_text(&initial, cx);
                });
                let subscription = cx.subscribe_in(&editor, window, Self::on_dialog_editor);
                (Some(editor), Some(subscription))
            }
            None => (None, None),
        };
        match &editor {
            Some(editor) => window.focus(&editor.focus_handle(cx), cx),
            None => window.focus(&self.dialog_focus, cx),
        }
        self.dialog = Some(OpenDialog { dialog, editor, returns_to, _subscription: subscription });
        cx.notify();
    }

    fn on_dialog_editor(
        &mut self,
        editor: &Entity<InputEditor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::Submit(name) => {
                self.answer_dialog(Answer::Confirm, Some(name.clone()), window, cx)
            }
            // A name field has no completion and no history.
            EditorEvent::CompletionRequested { id, .. } => {
                let id = *id;
                editor.update(cx, |editor, cx| {
                    let none = console_domain::completion::Completions {
                        items: Vec::new(),
                        truncated: false,
                        kernel: console_domain::completion::KernelCompletion::Unavailable,
                    };
                    editor.supply_completions(id, none, window, cx);
                });
            }
            EditorEvent::HistoryRequested(request) => {
                let id = request.id;
                editor.update(cx, |editor, cx| {
                    editor.supply_history(id, HistoryPage::default(), window, cx)
                });
            }
            EditorEvent::Interrupt | EditorEvent::DraftChanged => {}
        }
    }

    fn dialog_input(&mut self, input: DialogInput, window: &mut Window, cx: &mut Context<Self>) {
        match input {
            DialogInput::Answer(answer) => self.answer_dialog(answer, None, window, cx),
            DialogInput::Choice(index, end) => {
                if let Some(open) = &mut self.dialog {
                    open.dialog.set_choice(index, end);
                    cx.notify();
                }
            }
        }
    }

    /// Carries out the open dialog's answer and closes it. `name` is the name field's text
    /// when it was submitted from the field itself.
    fn answer_dialog(
        &mut self,
        answer: Answer,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.dialog.take() else { return };
        let name =
            name.or_else(|| open.editor.as_ref().map(|editor| editor.read(cx).text().to_owned()));
        let name = name.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty());
        let dialog = open.dialog;
        // A notebook's dialog that did something hands the keyboard to that notebook, not
        // back to the menu button that opened it: what is typed next is a command. Cancel
        // returns the focus to where it was.
        let notebook = match answer {
            Answer::Cancel => None,
            _ => self.dialog_pane(&dialog.purpose),
        };
        match notebook {
            Some(pane) => self.focus_notebook(pane, window, cx),
            None => self.return_focus(open.returns_to, window, cx),
        }
        let requests = match (answer, dialog.purpose) {
            (Answer::Cancel, _) => {
                self.runbook = None;
                self.batch = None;
                self.settings = None;
                Vec::new()
            }
            (Answer::Profile(profile), Purpose::OpenRunbook) => self.import_runbook(profile, cx),
            (Answer::Confirm, Purpose::RunCells(pane)) => match self.batch.take() {
                Some((at, batch)) if at == pane => {
                    let cells =
                        batch.cells.iter().map(|(cell, revision, _)| (*cell, *revision)).collect();
                    let requests = self.workbench.run_cells(batch.surface, batch.document, cells);
                    if let Some(slot) = self.panes.get(&pane) {
                        slot.entity.update(cx, |notebook, cx| notebook.watch_batch(&batch, cx));
                    }
                    requests
                }
                _ => Vec::new(),
            },
            (Answer::Policy(policy), Purpose::ClipboardSetting(_)) => match self.settings.take() {
                Some(settings) => self.workbench.set_clipboard(settings, policy),
                None => Vec::new(),
            },
            (Answer::Run(run), Purpose::Bookmarks(pane)) => {
                if let Some(slot) = self.panes.get(&pane) {
                    slot.entity.update(cx, |notebook, cx| notebook.go_to_run(run, window, cx));
                }
                Vec::new()
            }
            (Answer::Profile(profile), Purpose::NewNotebook { view, edge }) => {
                let (area, min) = self.area_and_min();
                self.workbench.new_notebook(view, profile, edge, area, min)
            }
            (Answer::Pane(action), Purpose::PaneMenu(pane)) => {
                self.pane_action(pane, action, window, cx);
                Vec::new()
            }
            (Answer::WindowAction(action), Purpose::PaneMenu(pane)) => {
                match action {
                    WindowAction::MoveToNewWindow => self.move_to_new_window(pane, window, cx),
                    WindowAction::ShowInWindow => self.show_in_window_dialog(pane, window, cx),
                }
                Vec::new()
            }
            (Answer::Window(target), Purpose::ShowInWindow { view, pane }) => {
                self.show_in_other_window(view, pane, target, cx)
            }
            (Answer::NewWindow, Purpose::ShowInWindow { view, pane }) => {
                self.workbench.show_in_new_window(view, pane)
            }
            (Answer::View(target), Purpose::ShowInView { view, pane }) => {
                let (area, min) = self.area_and_min();
                let requests = self.workbench.show_in_view(view, pane, target, area, min);
                if !requests.is_empty() {
                    let name = self
                        .workbench
                        .view(target)
                        .map(|v| display_line(&v.name, 60))
                        .unwrap_or_default();
                    let text = format!("Also shown in \u{201c}{name}\u{201d}.");
                    self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
                }
                requests
            }
            (
                Answer::Profile(_)
                | Answer::Pane(_)
                | Answer::View(_)
                | Answer::Policy(_)
                | Answer::Run(_)
                | Answer::WindowAction(_)
                | Answer::Window(_)
                | Answer::NewWindow,
                _,
            )
            | (
                Answer::Confirm,
                Purpose::NewNotebook { .. }
                | Purpose::PaneMenu(_)
                | Purpose::ShowInView { .. }
                | Purpose::ShowInWindow { .. }
                | Purpose::OpenRunbook
                | Purpose::ClipboardSetting(_)
                | Purpose::Bookmarks(_),
            ) => Vec::new(),
            (Answer::Confirm, Purpose::CloseView(view)) => {
                self.workbench.close_view(view, dialog.ended())
            }
            (Answer::Confirm, Purpose::DeleteWorkspace(workspace)) => {
                self.workbench.delete_workspace(workspace, dialog.ended())
            }
            (Answer::Confirm, Purpose::DeleteSurface(surface)) => {
                self.workbench.delete_surface(surface)
            }
            (Answer::Confirm, Purpose::EndKernel(kernel)) => self.workbench.end_kernel(kernel),
            (Answer::Confirm, Purpose::RestartKernel(surface)) => {
                self.workbench.restart_kernel(surface)
            }
            (Answer::Confirm, Purpose::CreateWorkspace) => {
                name.map(|name| self.workbench.create_workspace(name)).unwrap_or_default()
            }
            (Answer::Confirm, Purpose::CreateView(workspace)) => {
                name.map(|name| self.workbench.create_view(workspace, name)).unwrap_or_default()
            }
            (Answer::Confirm, Purpose::RenameWorkspace(workspace)) => name
                .map(|name| self.workbench.rename_workspace(workspace, name))
                .unwrap_or_default(),
            (Answer::Confirm, Purpose::RenameView(view)) => {
                name.map(|name| self.workbench.rename_view(view, name)).unwrap_or_default()
            }
        };
        self.send(requests);
        self.after_change(window, cx);
        cx.notify();
    }

    /// The pane of the shown view a dialog is about: the pane of its menu, or the one that
    /// shows its notebook. `None` for a dialog about a view or a workspace.
    fn dialog_pane(&self, purpose: &Purpose) -> Option<PaneId> {
        let surface = match purpose {
            Purpose::PaneMenu(pane)
            | Purpose::ShowInView { pane, .. }
            | Purpose::ShowInWindow { pane, .. }
            | Purpose::RunCells(pane)
            | Purpose::Bookmarks(pane) => {
                return self.panes.contains_key(pane).then_some(*pane);
            }
            Purpose::RestartKernel(surface) | Purpose::DeleteSurface(surface) => *surface,
            Purpose::EndKernel(kernel) => self.workbench.kernel_session(*kernel)?.surface,
            _ => return None,
        };
        let view = self.workbench.active_view()?;
        self.panes.keys().copied().find(|pane| {
            self.workbench.placement(view, *pane).is_some_and(|p| p.surface.id == surface)
        })
    }

    /// Makes `pane` the shown view's focused pane and gives it the keyboard focus: its live
    /// cell or its editor.
    fn focus_notebook(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else { return };
        self.workbench.set_focused(view, pane);
        self.focus_pane(view, window, cx);
    }

    /// Gives the keyboard focus back after a dialog or the palette: to where it was, else to
    /// the shown view's focused pane, else to the window itself.
    fn return_focus(
        &mut self,
        returns_to: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self
            .workbench
            .active_view()
            .filter(|view| self.workbench.focused_pane(*view).is_some());
        match (returns_to, pane) {
            (Some(focus), _) => window.focus(&focus, cx),
            (None, Some(view)) => self.focus_pane(view, window, cx),
            (None, None) => window.focus(&self.focus, cx),
        }
    }

    // ---- runbooks, bookmarks, and the clipboard setting (spec §3.4, §3.6, §3.7, §12.2) -------

    /// Shows `view` once the daemon lists it: the view this window was started to show
    /// (`console runbook open`).
    pub fn show_view(&mut self, view: ViewId) {
        self.workbench.follow(view);
    }

    /// Lists a notebook's run batch and asks before anything runs (spec §3.6, §21 decision 6).
    fn confirm_batch(
        &mut self,
        pane: PaneId,
        batch: RunBatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let commands: Vec<String> = batch.cells.iter().map(|(_, _, text)| text.clone()).collect();
        let start_kernel = self.workbench.live_kernel(batch.surface).is_none();
        let dialog = Dialog::run_cells(pane, batch.kind, &commands, batch.imported, start_kernel);
        self.batch = Some((pane, batch));
        self.open_dialog(dialog, window, cx);
    }

    /// *Open runbook…*: the platform's file dialog, then [`RootView::open_runbook`].
    fn open_runbook_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.workbench.is_connected() {
            let text = "A runbook opens once the window is connected to the daemon.".to_owned();
            self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
            return;
        }
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open runbook".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            this.update_in(cx, |root, window, cx| root.open_runbook(path, window, cx)).ok();
        })
        .detach();
    }

    /// Reads the runbook at `path` (a Markdown file, spec §3.7) off the window's thread, then
    /// asks which profile's kernel runs it. Nothing is imported before the user chooses, and
    /// nothing runs then either.
    pub fn open_runbook(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let read = cx.background_executor().spawn(async move { read_runbook(&path) });
        cx.spawn_in(window, async move |this, cx| {
            let read = read.await;
            this.update_in(cx, |root, window, cx| root.runbook_read(read, window, cx)).ok();
        })
        .detach();
    }

    fn runbook_read(
        &mut self,
        read: Result<(Runbook, String), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (runbook, title) = match read {
            Ok(read) => read,
            Err(why) => {
                self.show_toast(Toast { text: why, undo: None, end_kernel: None }, cx);
                return;
            }
        };
        let default = self.workbench.default_profile(self.workbench.active_view());
        let choices: Vec<(ProfileId, String, usize)> = runbook
            .rank(self.workbench.profiles(), default)
            .into_iter()
            .map(|profile| {
                (profile.id, profile.name.clone(), runbook.matches(&profile.launch).blocks)
            })
            .collect();
        let dialog = Dialog::open_runbook(&title, runbook.blocks(), &choices);
        self.runbook = Some((runbook, title));
        self.open_dialog(dialog, window, cx);
    }

    /// Opens the runbook read with `profile`: its cells for that kernel (blocks for another
    /// kernel stay notes, and a notice says so), in a new notebook and view of their own.
    fn import_runbook(&mut self, profile: ProfileId, cx: &mut Context<Self>) -> Vec<DaemonRequest> {
        let Some((runbook, title)) = self.runbook.take() else { return Vec::new() };
        let Some(profile) = self.workbench.profiles().iter().find(|p| p.id == profile).cloned()
        else {
            return Vec::new();
        };
        match runbook.cells_for(&profile.launch) {
            Ok(imported) => {
                if let Some(text) = imported.notice(&display_line(&profile.name, 60)) {
                    self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
                }
                self.workbench.open_runbook(title, profile.id, imported.cells)
            }
            Err(error) => {
                let text = format!("The runbook cannot be opened: {error}");
                self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
                Vec::new()
            }
        }
    }

    /// *Export as runbook…* (spec §3.7): the focused notebook's Markdown cells and commands,
    /// written to a file chosen in the platform's save dialog.
    fn export_runbook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let exported = self.pane().and_then(|entity| {
            let notebook = entity.read(cx);
            let document = notebook.model().document()?;
            let surface = self.workbench.surface(notebook.surface_id()?)?;
            let language = self
                .workbench
                .profiles()
                .iter()
                .find(|profile| profile.id == surface.profile)
                .map_or_else(|| "shell".to_owned(), |p| runbook_file::kernel_language(&p.launch));
            let text = runbook_file::export(&export_cells(document), &language);
            Some((surface.title.clone(), text))
        });
        let Some((title, text)) = exported else {
            let text = "No notebook is shown to export.".to_owned();
            self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
            return;
        };
        let path = cx.prompt_for_new_path(&home_dir(), Some(&file_name_for(&title)));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = path.await else { return };
            let target = path.clone();
            let written =
                cx.background_executor().spawn(async move { std::fs::write(&target, text) }).await;
            let text = match written {
                Ok(()) => format!(
                    "Exported \u{201c}{}\u{201d} to {}.",
                    display_line(&title, 60),
                    display_line(&path.display().to_string(), 120)
                ),
                Err(error) => format!("The runbook could not be written: {error}"),
            };
            this.update_in(cx, |root, _, cx| {
                root.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
            })
            .ok();
        })
        .detach();
    }

    /// *Show bookmarks*: the bookmarked runs of the focused notebook (spec §3.4).
    fn show_bookmarks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else { return };
        let Some(pane) = self.workbench.focused_pane(view) else { return };
        let Some(entity) = self.panes.get(&pane).map(|slot| slot.entity.clone()) else { return };
        let runs = entity.read(cx).model().document().map(bookmarked_runs).unwrap_or_default();
        self.open_dialog(Dialog::bookmarks(pane, &runs), window, cx);
    }

    /// *Clipboard setting…*: asks the daemon for the shown view's workspace's settings; their
    /// dialog opens when they arrive ([`RootView::clipboard_dialog`]).
    fn ask_clipboard_setting(&mut self, cx: &mut Context<Self>) {
        let requests = self.workbench.ask_settings();
        if requests.is_empty() {
            let text = "No workspace is shown.".to_owned();
            self.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
        }
        self.send(requests);
    }

    fn clipboard_dialog(
        &mut self,
        settings: WorkspaceSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .workbench
            .workspaces()
            .iter()
            .find(|workspace| workspace.id == settings.workspace)
            .map_or_else(String::new, |workspace| workspace.name.clone());
        let dialog = Dialog::clipboard_setting(settings.workspace, &name, settings.clipboard);
        self.settings = Some(settings);
        self.open_dialog(dialog, window, cx);
    }

    // ---- clipboard writes (spec §12.2) -------------------------------------------------------

    /// One bar per pane of the shown view whose notebook's kernel session asks: a new bar for
    /// a new question, the newer text for the same one, none when its question is closed. A
    /// bar never takes the keyboard focus; when one goes while it has it, the focus returns to
    /// the shown view's focused pane.
    fn sync_clipboard_bars(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut had_focus = false;
        let gone: Vec<PaneId> = self
            .clipboard_bars
            .keys()
            .filter(|pane| !self.panes.contains_key(*pane))
            .copied()
            .collect();
        for pane in gone {
            if let Some(bar) = self.clipboard_bars.remove(&pane) {
                had_focus |= bar.entity.read(cx).focus_handle(cx).is_focused(window);
            }
        }
        let panes: Vec<(PaneId, Option<SurfaceId>)> = self
            .panes
            .iter()
            .map(|(pane, slot)| (*pane, slot.entity.read(cx).surface_id()))
            .collect();
        for (pane, surface) in panes {
            let question = surface
                .and_then(|surface| self.clipboard.questions().find(|q| q.surface == surface))
                .cloned();
            let same = matches!(
                (self.clipboard_bars.get(&pane), &question),
                (Some(bar), Some(question)) if bar.kernel == question.kernel_session
            );
            if !same && let Some(old) = self.clipboard_bars.remove(&pane) {
                had_focus |= old.entity.read(cx).focus_handle(cx).is_focused(window);
            }
            if let Some(question) = &question {
                let (headline, preview) = self.clipboard_text(question, cx);
                match self.clipboard_bars.get(&pane) {
                    Some(bar) => {
                        bar.entity.update(cx, |bar, cx| bar.set_text(headline, preview, cx));
                    }
                    None => {
                        let (kernel, grace) = (question.kernel_session, self.clipboard_grace);
                        let entity = cx.new(|cx| {
                            ClipboardBar::new(kernel, headline, preview, grace, window, cx)
                        });
                        let subscription =
                            cx.subscribe_in(&entity, window, Self::on_clipboard_answer);
                        self.clipboard_bars
                            .insert(pane, OpenBar { kernel, entity, _subscription: subscription });
                    }
                }
            }
            let entity = self.clipboard_bars.get(&pane).map(|bar| bar.entity.clone());
            if let Some(slot) = self.panes.get(&pane) {
                slot.entity.update(cx, |notebook, cx| notebook.set_clipboard_bar(entity, cx));
            }
        }
        if had_focus && let Some(view) = self.workbench.active_view() {
            self.focus_pane(view, window, cx);
        }
    }

    /// The bar's sentence and the text it shows: the notebook, the command that was running
    /// when a pane shows its run (never said to be what asked), the program's text.
    fn clipboard_text(&self, question: &ClipboardRequest, cx: &App) -> (String, String) {
        let notebook = self
            .workbench
            .surface(question.surface)
            .map_or_else(|| "a notebook".to_owned(), |surface| surface.title.clone());
        let command = question.write.run.and_then(|run| {
            self.panes.values().find_map(|slot| {
                let document = slot.entity.read(cx).model().document()?;
                let text = document.run(run)?.submitted_text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            })
        });
        (
            clipboard::headline(&notebook, command.as_deref()),
            clipboard::preview(&question.write.text),
        )
    }

    /// The notebooks whose question no pane displays: the panes `displayed` (the frame's)
    /// show none of them.
    fn clipboard_waiting(&self, displayed: &[PaneId], cx: &App) -> Vec<SurfaceId> {
        let shown: Vec<SurfaceId> = displayed
            .iter()
            .filter_map(|pane| self.panes.get(pane))
            .filter_map(|slot| slot.entity.read(cx).surface_id())
            .collect();
        self.clipboard.questions().map(|q| q.surface).filter(|s| !shown.contains(s)).collect()
    }

    /// The bars of panes this frame displays that the last frame did not (a maximized pane
    /// was restored): their grace time starts again, as for a bar that appears.
    fn clipboard_bars_reappear(&self, displayed: &[PaneId], cx: &App) {
        for (pane, bar) in &self.clipboard_bars {
            if displayed.contains(pane) && !self.shown.panes.contains(pane) {
                bar.entity.read(cx).reappeared(cx);
            }
        }
    }

    /// The user answered in a bar (a click, or a deliberate key on the focused bar).
    fn on_clipboard_answer(
        &mut self,
        _bar: &Entity<ClipboardBar>,
        answer: &ClipboardAnswer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = self.clipboard.answered(answer.kernel, answer.allow);
        self.send(vec![request]);
        self.after_change(window, cx);
        cx.notify();
    }

    /// The pane whose bar has the keyboard focus, if one does.
    fn focused_clipboard_bar(&self, window: &Window, cx: &App) -> Option<PaneId> {
        self.clipboard_bars
            .iter()
            .find(|(_, bar)| bar.entity.read(cx).focus_handle(cx).is_focused(window))
            .map(|(pane, _)| *pane)
    }

    /// Whether a bar has the keyboard focus.
    fn clipboard_bar_focused(&self, window: &Window, cx: &App) -> bool {
        self.focused_clipboard_bar(window, cx).is_some()
    }

    /// Moves the keyboard focus to a bar, a deliberate step of the user (F6, the action
    /// *Answer clipboard question*, Ctrl+Shift+F6): the bar of `pane`, or with `None` the
    /// focused pane's, else the first one in the view's order. Its pane becomes the focused
    /// one. `false` when there is no such bar.
    fn focus_clipboard_bar(
        &mut self,
        pane: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(view) = self.workbench.active_view() else { return false };
        let order: Vec<PaneId> = self
            .workbench
            .layout(view)
            .map(|l| l.panes().iter().map(|p| p.id).collect())
            .unwrap_or_default();
        let has_bar = |pane: &PaneId| self.clipboard_bars.contains_key(pane);
        let pane = match pane {
            Some(pane) => Some(pane).filter(has_bar),
            None => self
                .workbench
                .focused_pane(view)
                .filter(has_bar)
                .or_else(|| order.iter().copied().find(has_bar)),
        };
        let Some(pane) = pane else { return false };
        self.workbench.set_focused(view, pane);
        self.after_change(window, cx);
        let Some(bar) = self.clipboard_bars.get(&pane).map(|bar| bar.entity.clone()) else {
            return false;
        };
        bar.update(cx, |bar, cx| bar.focus_deliberately(window, cx));
        cx.notify();
        true
    }

    // ---- the sidebar (spec §3.1) -------------------------------------------------------------

    /// Opens a sidebar entry: shows a view, expands or collapses a workspace, lists or hides
    /// closed views, reopens a closed view, or starts creating something.
    fn sidebar_activate(&mut self, item: SidebarItem, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_cursor = Some(item);
        match item {
            SidebarItem::Workspace(workspace) => self.workbench.toggle_collapsed(workspace),
            SidebarItem::View(view) => {
                self.workbench.activate(view);
                self.after_change(window, cx);
                self.focus_pane(view, window, cx);
            }
            SidebarItem::Closed(workspace) => self.workbench.toggle_closed(workspace),
            SidebarItem::ClosedView(view) => {
                let requests = self.workbench.reopen_view(view);
                self.send(requests);
            }
            SidebarItem::NewWorkspace => self.new_workspace_dialog(window, cx),
            SidebarItem::NewNotebook => self.new_notebook_dialog(window, cx),
        }
        self.after_change(window, cx);
        cx.notify();
    }

    /// A button of a sidebar entry.
    fn sidebar_button(
        &mut self,
        item: SidebarItem,
        button: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (item, button) {
            (SidebarItem::Workspace(workspace), "new-view") => {
                self.new_view_dialog(workspace, window, cx);
            }
            (SidebarItem::Workspace(_) | SidebarItem::View(_), "rename") => {
                self.rename(item, window, cx)
            }
            (SidebarItem::Workspace(_) | SidebarItem::View(_), "delete" | "close") => {
                self.delete(item, window, cx);
            }
            (SidebarItem::ClosedView(view), "reopen") => {
                let requests = self.workbench.reopen_view(view);
                self.send(requests);
            }
            _ => {}
        }
    }

    fn rename(&mut self, item: SidebarItem, window: &mut Window, cx: &mut Context<Self>) {
        let dialog = match item {
            SidebarItem::Workspace(workspace) => {
                let name = self
                    .workbench
                    .workspaces()
                    .iter()
                    .find(|w| w.id == workspace)
                    .map(|w| w.name.clone());
                name.map(|name| {
                    Dialog::name_prompt(
                        Purpose::RenameWorkspace(workspace),
                        "Rename workspace",
                        &name,
                        "Rename",
                    )
                })
            }
            SidebarItem::View(view) => self.workbench.view(view).map(|v| {
                Dialog::name_prompt(Purpose::RenameView(view), "Rename view", &v.name, "Rename")
            }),
            _ => None,
        };
        if let Some(dialog) = dialog {
            self.open_dialog(dialog, window, cx);
        }
    }

    fn delete(&mut self, item: SidebarItem, window: &mut Window, cx: &mut Context<Self>) {
        match item {
            SidebarItem::View(view) => self.close_view(view, window, cx),
            SidebarItem::Workspace(workspace) => {
                let name = self
                    .workbench
                    .workspaces()
                    .iter()
                    .find(|w| w.id == workspace)
                    .map(|w| w.name.clone())
                    .unwrap_or_default();
                let impact = self.workbench.delete_workspace_impact(workspace);
                self.open_dialog(Dialog::delete_workspace(workspace, &name, impact), window, cx);
            }
            _ => {}
        }
    }

    fn move_sidebar_cursor(&mut self, forward: bool, cx: &mut Context<Self>) {
        let items = self.workbench.sidebar_items();
        if items.is_empty() {
            return;
        }
        let at =
            self.sidebar_cursor.and_then(|cursor| items.iter().position(|item| *item == cursor));
        let next = match (at, forward) {
            (None, _) => 0,
            (Some(at), true) => (at + 1).min(items.len() - 1),
            (Some(at), false) => at.saturating_sub(1),
        };
        self.sidebar_cursor = Some(items[next]);
        cx.notify();
    }

    fn focus_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_cursor.is_none() {
            self.sidebar_cursor = self
                .workbench
                .active_view()
                .map(SidebarItem::View)
                .or_else(|| self.workbench.sidebar_items().first().copied());
        }
        window.focus(&self.sidebar_focus, cx);
        cx.notify();
    }

    /// F6: the sidebar, then each pane in visual order (a pane's clipboard question just before
    /// it), then the sidebar again (spec §8.5).
    fn next_region(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.workbench.active_view() else {
            self.focus_sidebar(window, cx);
            return;
        };
        let panes: Vec<PaneId> = self
            .workbench
            .layout(view)
            .map(|l| l.panes().iter().map(|p| p.id).collect())
            .unwrap_or_default();
        /// A stop of the F6 cycle.
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Region {
            Sidebar,
            /// A pane's clipboard question (spec §12.2: reached on purpose, never by itself).
            Question(PaneId),
            Pane(PaneId),
        }
        let mut regions = vec![Region::Sidebar];
        for pane in &panes {
            if self.clipboard_bars.contains_key(pane) {
                regions.push(Region::Question(*pane));
            }
            regions.push(Region::Pane(*pane));
        }
        let current = if self.sidebar_focus.contains_focused(window, cx) {
            Some(Region::Sidebar)
        } else if let Some(pane) = self.focused_clipboard_bar(window, cx) {
            Some(Region::Question(pane))
        } else {
            self.workbench.focused_pane(view).map(Region::Pane)
        };
        let at = current.and_then(|region| regions.iter().position(|r| *r == region)).unwrap_or(0);
        let count = regions.len();
        let next = if forward { (at + 1) % count } else { (at + count - 1) % count };
        match regions[next] {
            Region::Sidebar => self.focus_sidebar(window, cx),
            Region::Question(pane) => {
                self.focus_clipboard_bar(Some(pane), window, cx);
            }
            Region::Pane(pane) => {
                self.workbench.set_focused(view, pane);
                self.after_change(window, cx);
                self.focus_pane(view, window, cx);
                cx.notify();
            }
        }
    }

    // ---- dividers (spec §3.9 "resize by mouse") ----------------------------------------------

    fn start_drag(
        &mut self,
        view: ViewId,
        path: Vec<usize>,
        divider: usize,
        axis: Axis,
        cx: &mut Context<Self>,
    ) {
        self.drag = Some(Drag { view, path, divider, axis, weights: None });
        cx.notify();
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = &self.drag else { return };
        let Some(bounds) = self.split_bounds.borrow().get(&drag.path).copied() else { return };
        let Some(layout) = self.workbench.layout(drag.view) else { return };
        let Some(split) = layout::node_at(&layout, &drag.path) else { return };
        let LayoutNode::Split { children, .. } = split else { return };
        let dividers = (children.len().saturating_sub(1)) as f32 * DIVIDER;
        let (at, extent, min) = match drag.axis {
            Axis::Horizontal => (
                f32::from(position.x - bounds.origin.x),
                f32::from(bounds.size.width),
                self.area_and_min().1.0,
            ),
            Axis::Vertical => (
                f32::from(position.y - bounds.origin.y),
                f32::from(bounds.size.height),
                self.area_and_min().1.1,
            ),
        };
        let at = at - drag.divider as f32 * DIVIDER - DIVIDER / 2.;
        let weights = layout::drag_weights(split, drag.divider, at, extent - dividers, min);
        if let (Some(drag), Some(weights)) = (&mut self.drag, weights) {
            drag.weights = Some(weights);
            cx.notify();
        }
    }

    fn end_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else { return };
        let Some(weights) = drag.weights else {
            cx.notify();
            return;
        };
        let children = self.workbench.layout(drag.view).as_ref().and_then(|layout| {
            match layout::node_at(layout, &drag.path) {
                Some(LayoutNode::Split { children, .. }) => Some(layout::split_name(children)),
                _ => None,
            }
        });
        if let Some(children) = children {
            let requests = self.workbench.set_weights(drag.view, children, weights);
            self.send(requests);
        }
        self.after_change(window, cx);
        cx.notify();
    }

    // ---- actions -----------------------------------------------------------------------------

    fn register_actions(&self, element: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        use workbench::{
            ClosePane, CloseView, DeleteNotebook, EndKernel, FocusNextControl, FocusPaneDown,
            FocusPaneLeft, FocusPaneRight, FocusPaneUp, FocusPreviousControl, FocusSidebar,
            NewNotebook, NextRegion, PreviousRegion, RedoLayout, ResizePaneDown, ResizePaneLeft,
            ResizePaneRight, ResizePaneUp, RestartKernel, SplitDown, SplitRight, SwapPaneDown,
            SwapPaneLeft, SwapPaneRight, SwapPaneUp, ToggleMaximize, UndoLayout,
        };
        let focused = |root: &Self| {
            let view = root.workbench.active_view()?;
            Some((view, root.workbench.focused_pane(view)?))
        };
        element
            .on_action(
                cx.listener(|root, _: &NewNotebook, window, cx| {
                    root.new_notebook_dialog(window, cx)
                }),
            )
            .on_action(
                cx.listener(|root, _: &SplitRight, window, cx| root.split(Edge::Right, window, cx)),
            )
            .on_action(
                cx.listener(|root, _: &SplitDown, window, cx| root.split(Edge::Bottom, window, cx)),
            )
            .on_action(cx.listener(move |root, _: &ClosePane, window, cx| {
                if let Some((_, pane)) = focused(root) {
                    root.close_pane(pane, window, cx);
                }
            }))
            .on_action(cx.listener(move |root, _: &ToggleMaximize, window, cx| {
                if let Some((_, pane)) = focused(root) {
                    root.pane_action(pane, PaneAction::ToggleMaximize, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &UndoLayout, window, cx| {
                root.with_view(window, cx, |workbench, view, _, _| workbench.undo(view));
            }))
            .on_action(cx.listener(|root, _: &RedoLayout, window, cx| {
                root.with_view(window, cx, |workbench, view, _, _| workbench.redo(view));
            }))
            .on_action(cx.listener(|root, _: &FocusPaneLeft, window, cx| {
                root.focus_towards(Direction::Left, window, cx)
            }))
            .on_action(cx.listener(|root, _: &FocusPaneRight, window, cx| {
                root.focus_towards(Direction::Right, window, cx)
            }))
            .on_action(cx.listener(|root, _: &FocusPaneUp, window, cx| {
                root.focus_towards(Direction::Up, window, cx)
            }))
            .on_action(cx.listener(|root, _: &FocusPaneDown, window, cx| {
                root.focus_towards(Direction::Down, window, cx)
            }))
            .on_action(cx.listener(|root, _: &SwapPaneLeft, window, cx| {
                root.swap_towards(Direction::Left, window, cx)
            }))
            .on_action(cx.listener(|root, _: &SwapPaneRight, window, cx| {
                root.swap_towards(Direction::Right, window, cx)
            }))
            .on_action(cx.listener(|root, _: &SwapPaneUp, window, cx| {
                root.swap_towards(Direction::Up, window, cx)
            }))
            .on_action(cx.listener(|root, _: &SwapPaneDown, window, cx| {
                root.swap_towards(Direction::Down, window, cx)
            }))
            .on_action(cx.listener(|root, _: &ResizePaneLeft, window, cx| {
                root.resize_towards(Direction::Left, window, cx)
            }))
            .on_action(cx.listener(|root, _: &ResizePaneRight, window, cx| {
                root.resize_towards(Direction::Right, window, cx)
            }))
            .on_action(cx.listener(|root, _: &ResizePaneUp, window, cx| {
                root.resize_towards(Direction::Up, window, cx)
            }))
            .on_action(cx.listener(|root, _: &ResizePaneDown, window, cx| {
                root.resize_towards(Direction::Down, window, cx)
            }))
            .on_action(cx.listener(move |root, _: &RestartKernel, window, cx| {
                if let Some((_, pane)) = focused(root) {
                    root.pane_action(pane, PaneAction::RestartKernel, window, cx);
                }
            }))
            .on_action(cx.listener(move |root, _: &EndKernel, window, cx| {
                if let Some((_, pane)) = focused(root) {
                    root.pane_action(pane, PaneAction::EndKernel, window, cx);
                }
            }))
            .on_action(cx.listener(move |root, _: &DeleteNotebook, window, cx| {
                if let Some((_, pane)) = focused(root) {
                    root.pane_action(pane, PaneAction::Delete, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &CloseView, window, cx| {
                if let Some(view) = root.workbench.active_view() {
                    root.close_view(view, window, cx);
                }
            }))
            .on_action(
                cx.listener(|root, _: &FocusSidebar, window, cx| root.focus_sidebar(window, cx)),
            )
            .on_action(
                cx.listener(|root, _: &NextRegion, window, cx| root.next_region(true, window, cx)),
            )
            .on_action(cx.listener(|root, _: &PreviousRegion, window, cx| {
                root.next_region(false, window, cx)
            }))
            .on_action(cx.listener(|root, _: &workbench::AnswerClipboardQuestion, window, cx| {
                // With no question open, Ctrl+Shift+F6 goes on to the program.
                if !root.focus_clipboard_bar(None, window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|_, _: &FocusNextControl, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &FocusPreviousControl, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|root, _: &workbench::SelectPrevious, _, cx| {
                root.move_sidebar_cursor(false, cx)
            }))
            .on_action(cx.listener(|root, _: &workbench::SelectNext, _, cx| {
                root.move_sidebar_cursor(true, cx)
            }))
            .on_action(cx.listener(|root, _: &workbench::Activate, window, cx| {
                if let Some(item) = root.sidebar_cursor {
                    root.sidebar_activate(item, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::Rename, window, cx| {
                if let Some(item) = root.sidebar_cursor {
                    root.rename(item, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::Delete, window, cx| {
                if let Some(item) = root.sidebar_cursor {
                    root.delete(item, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::Leave, window, cx| {
                if let Some(view) = root.workbench.active_view() {
                    root.focus_pane(view, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::Confirm, window, cx| {
                if let Some(answer) = root.dialog.as_ref().and_then(|open| open.dialog.enter()) {
                    root.answer_dialog(answer, None, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::Cancel, window, cx| {
                root.answer_dialog(Answer::Cancel, None, window, cx);
            }))
            .on_action(cx.listener(|root, _: &workbench::NextControl, _, cx| {
                if let Some(open) = &mut root.dialog {
                    open.dialog.next(true);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::PreviousControl, _, cx| {
                if let Some(open) = &mut root.dialog {
                    open.dialog.next(false);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::Choose, window, cx| {
                let answer = root.dialog.as_mut().and_then(|open| open.dialog.choose());
                match answer {
                    Some(answer) => root.answer_dialog(answer, None, window, cx),
                    None => cx.notify(),
                }
            }))
    }

    /// The command palette's actions, and the workbench commands it added (spec §3.1, F-018).
    fn register_palette_actions(
        &self,
        element: Stateful<Div>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        use workbench::{
            ClipboardSetting, DeleteWorkspace, ExportRunbook, NewView, NewWorkspace, OpenRunbook,
            ReloadKeyBindings, RenameView, RenameWorkspace, ShowBookmarks, ShowInView,
        };
        element
            .on_action(
                cx.listener(|root, _: &OpenRunbook, window, cx| {
                    root.open_runbook_dialog(window, cx)
                }),
            )
            .on_action(
                cx.listener(|root, _: &ExportRunbook, window, cx| root.export_runbook(window, cx)),
            )
            .on_action(
                cx.listener(|root, _: &ClipboardSetting, _, cx| root.ask_clipboard_setting(cx)),
            )
            .on_action(
                cx.listener(|root, _: &ShowBookmarks, window, cx| root.show_bookmarks(window, cx)),
            )
            .on_action(
                cx.listener(|root, _: &palette::Toggle, window, cx| {
                    root.toggle_palette(window, cx)
                }),
            )
            .on_action(
                cx.listener(|root, _: &palette::SelectNext, _, cx| root.move_palette_cursor(1, cx)),
            )
            .on_action(cx.listener(|root, _: &palette::SelectPrevious, _, cx| {
                root.move_palette_cursor(-1, cx)
            }))
            .on_action(cx.listener(|root, _: &palette::SelectNextPage, _, cx| {
                let page = root.palette.as_ref().map_or(1, |open| open.palette.page());
                root.move_palette_cursor(isize::try_from(page).unwrap_or(1), cx)
            }))
            .on_action(cx.listener(|root, _: &palette::SelectPreviousPage, _, cx| {
                let page = root.palette.as_ref().map_or(1, |open| open.palette.page());
                root.move_palette_cursor(-isize::try_from(page).unwrap_or(1), cx)
            }))
            .on_action(cx.listener(|root, _: &palette::Confirm, window, cx| {
                root.run_palette_choice(None, window, cx)
            }))
            .on_action(cx.listener(|root, _: &palette::Dismiss, window, cx| {
                root.dismiss_palette(window, cx)
            }))
            .on_action(cx.listener(|root, _: &NewWorkspace, window, cx| {
                root.new_workspace_dialog(window, cx)
            }))
            .on_action(cx.listener(|root, _: &NewView, window, cx| {
                if let Some(workspace) = root.current_workspace() {
                    root.new_view_dialog(workspace, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &RenameView, window, cx| {
                if let Some(view) = root.workbench.active_view() {
                    root.rename(SidebarItem::View(view), window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &RenameWorkspace, window, cx| {
                if let Some(workspace) = root.current_workspace() {
                    root.rename(SidebarItem::Workspace(workspace), window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &DeleteWorkspace, window, cx| {
                if let Some(workspace) = root.current_workspace() {
                    root.delete(SidebarItem::Workspace(workspace), window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &ShowInView, window, cx| {
                let view = root.workbench.active_view();
                if let Some(pane) = view.and_then(|view| root.workbench.focused_pane(view)) {
                    root.pane_action(pane, PaneAction::ShowInView, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &ReloadKeyBindings, _, cx| {
                let text = keymap::reload(cx);
                root.show_toast(Toast { text, undo: None, end_kernel: None }, cx);
            }))
            // Windows (F-032).
            .on_action(cx.listener(|root, _: &workbench::NewWindow, window, cx| {
                root.new_window(window, cx);
            }))
            .on_action(cx.listener(|root, _: &workbench::MovePaneToNewWindow, window, cx| {
                let view = root.workbench.active_view();
                if let Some(pane) = view.and_then(|view| root.workbench.focused_pane(view)) {
                    root.move_to_new_window(pane, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::ShowInWindow, window, cx| {
                let view = root.workbench.active_view();
                if let Some(pane) = view.and_then(|view| root.workbench.focused_pane(view)) {
                    root.show_in_window_dialog(pane, window, cx);
                }
            }))
            .on_action(cx.listener(|root, _: &workbench::Quit, _, cx| root.quit(cx)))
    }

    // ---- rendering ---------------------------------------------------------------------------

    /// The sidebar region: workspaces and views as a tree, and the actions (spec §3.1).
    fn sidebar(
        &self,
        shown: &mut ShellText,
        waiting: &[SurfaceId],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let focused = self.sidebar_focus.is_focused(window);
        let items = self.workbench.sidebar_items();
        let active = self.workbench.active_view();
        // The views other than the shown one that show a notebook whose question waits.
        let asking = |view: ViewId| {
            Some(view) != active
                && self.workbench.layout(view).is_some_and(|layout| {
                    layout.panes().iter().any(|pane| waiting.contains(&pane.surface))
                })
        };
        let mut tree = div()
            .id(a11y_id::SIDEBAR_TREE)
            .accessibility_id(a11y_id::SIDEBAR_TREE)
            .debug_selector(|| a11y_id::SIDEBAR_TREE.to_owned())
            .role(Role::Tree)
            .aria_label("Workspaces and views")
            .track_focus(&self.sidebar_focus)
            .key_context(workbench::SIDEBAR_CONTEXT)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_px();
        for item in items {
            let asks = matches!(item, SidebarItem::View(view) if asking(view));
            let (element, label) = self.sidebar_item(item, focused, asks, cx);
            shown.sidebar.push(label);
            tree = tree.child(element);
        }
        labelled(a11y_id::SIDEBAR, Role::Navigation, "Sidebar")
            .w(px(SIDEBAR_WIDTH))
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(color::PANEL))
            .border_r_1()
            .border_color(rgb(color::BORDER))
            .child(sidebar_heading())
            .child(tree)
    }

    /// One sidebar entry and its accessible name; `asks`: a notebook of the view waits for an
    /// answer to a clipboard question (spec §12.2).
    fn sidebar_item(
        &self,
        item: SidebarItem,
        focused: bool,
        asks: bool,
        cx: &mut Context<Self>,
    ) -> (AnyElement, String) {
        let active = self.workbench.active_view();
        let (text, depth, selected, expanded, buttons, role): (
            String,
            f32,
            bool,
            Option<bool>,
            &[&str],
            Role,
        ) = match item {
            SidebarItem::Workspace(workspace) => {
                let name = self
                    .workbench
                    .workspaces()
                    .iter()
                    .find(|w| w.id == workspace)
                    .map_or(String::new(), |w| display_line(&w.name, NAME_MAX_COLS));
                (
                    name,
                    0.,
                    false,
                    Some(!self.workbench.is_collapsed(workspace)),
                    &["new-view", "rename", "delete"],
                    Role::TreeItem,
                )
            }
            SidebarItem::View(view) => {
                let name = self
                    .workbench
                    .view(view)
                    .map_or(String::new(), |v| display_line(&v.name, NAME_MAX_COLS));
                (name, 1., active == Some(view), None, &["rename", "close"], Role::TreeItem)
            }
            SidebarItem::Closed(workspace) => {
                let count = self.workbench.closed_views(workspace).len();
                (
                    format!("Recently closed ({count})"),
                    1.,
                    false,
                    Some(self.workbench.shows_closed(workspace)),
                    &[],
                    Role::TreeItem,
                )
            }
            SidebarItem::ClosedView(view) => {
                let name = self
                    .workbench
                    .view(view)
                    .map_or(String::new(), |v| display_line(&v.name, NAME_MAX_COLS));
                (name, 2., false, None, &["reopen"], Role::TreeItem)
            }
            SidebarItem::NewWorkspace => {
                ("New workspace".to_owned(), 0., false, None, &[], Role::Button)
            }
            SidebarItem::NewNotebook => {
                ("New notebook".to_owned(), 0., false, None, &[], Role::Button)
            }
        };
        let face = match (item, expanded) {
            (_, Some(true)) => format!("▾ {text}"),
            (_, Some(false)) => format!("▸ {text}"),
            (SidebarItem::View(_), None) if selected => format!("● {text}"),
            (SidebarItem::NewWorkspace | SidebarItem::NewNotebook, None) => format!("+ {text}"),
            _ => text.clone(),
        };
        let mut label = if selected { format!("{text}, shown") } else { text.clone() };
        if asks {
            label.push_str(", a program asks to copy to the clipboard");
        }
        let id = sidebar_item_id(item);
        let cursor = focused && self.sidebar_cursor == Some(item);
        let mut row = div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id.clone())
            .debug_selector(move || id)
            .role(role)
            .aria_label(label.clone())
            .flex()
            .items_center()
            .gap_1()
            .pl(px(4. + depth * 12.))
            .pr_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(if cursor { color::CURSOR } else { color::PANEL }))
            .on_click(
                cx.listener(move |root, _, window, cx| root.sidebar_activate(item, window, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(face),
            )
            .when(asks, |row| {
                row.child(div().flex_none().text_xs().text_color(rgb(color::ASKS)).child(ASKS_MARK))
            });
        if role == Role::TreeItem {
            row = row.aria_level(depth as usize + 1).aria_selected(selected);
        }
        if let Some(expanded) = expanded {
            row = row.aria_expanded(expanded);
        }
        if selected {
            row = row.bg(rgb(color::SELECTED)).font_weight(FontWeight::BOLD);
        }
        if cursor {
            row = row.aria_active_descendant();
        }
        for button in buttons {
            let button = *button;
            let id = sidebar_button_id(item, button);
            let (face, name) = match button {
                "new-view" => ("+", "New view"),
                "rename" => ("✎", "Rename"),
                "delete" => ("✕", "Delete workspace"),
                "close" => ("✕", "Close view"),
                _ => ("↺", "Reopen view"),
            };
            row = row.child(
                div()
                    .id(SharedString::from(id.clone()))
                    .accessibility_id(id.clone())
                    .debug_selector(move || id)
                    .role(Role::Button)
                    .aria_label(name)
                    .flex_none()
                    .px_1()
                    .text_color(rgb(color::MUTED))
                    .on_click(cx.listener(move |root, _, window, cx| {
                        cx.stop_propagation();
                        root.sidebar_button(item, button, window, cx);
                    }))
                    .child(face),
            );
        }
        (row.into_any_element(), label)
    }

    /// The content region: the shown view's split layout, its maximized pane, or what is shown
    /// instead (spec §3.1, §3.9).
    fn content(&mut self, shown: &mut ShellText, cx: &mut Context<Self>) -> Stateful<Div> {
        self.split_bounds.borrow_mut().clear();
        let measured = Rc::clone(&self.content_size);
        let root = cx.weak_entity();
        let measure = canvas(
            move |bounds, _window, cx| {
                if measured.get() != Some(bounds.size) {
                    measured.set(Some(bounds.size));
                    cx.defer(move |cx| {
                        root.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let region = content().relative().child(measure);

        let view = self.workbench.active_view();
        let layout = view.and_then(|view| self.workbench.layout(view));
        let body = match (view, layout) {
            (Some(view), Some(layout)) => {
                let maximized = self.workbench.maximized_pane(view);
                match maximized.and_then(|pane| self.panes.get(&pane)) {
                    Some(slot) => {
                        shown.panes = maximized.into_iter().collect();
                        pane_cell(slot.entity.clone().into_any_element())
                    }
                    None => {
                        shown.panes = layout.panes().iter().map(|p| p.id).collect();
                        self.layout_element(view, &layout, Vec::new(), cx)
                    }
                }
            }
            (Some(_), None) => {
                let text = "This view has no notebooks.";
                shown.empty = Some(text.to_owned());
                self.empty_view(text, true, cx)
            }
            (None, _) => {
                let text = if self.workbench.is_connected() {
                    "No view is open. Create a workspace or reopen a view in the sidebar."
                } else if self.connection.is_some() {
                    "Waiting for the daemon…"
                } else {
                    "Not connected to a daemon."
                };
                shown.empty = Some(text.to_owned());
                self.empty_view(text, false, cx)
            }
        };
        region.child(body)
    }

    fn empty_view(&self, text: &'static str, offer: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut element = div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .child(text_node(a11y_id::CONTENT_EMPTY, text).text_color(rgb(color::MUTED)));
        if offer {
            element = element.child(
                identified(a11y_id::CONTENT_NEW_NOTEBOOK)
                    .role(Role::Button)
                    .aria_label("New notebook")
                    .px_3()
                    .py_1()
                    .border_1()
                    .border_color(rgb(color::BORDER))
                    .rounded_sm()
                    .on_click(
                        cx.listener(|root, _, window, cx| root.new_notebook_dialog(window, cx)),
                    )
                    .child("New notebook"),
            );
        }
        element.into_any_element()
    }

    /// The element of a layout node: a pane, or a split of its children with dividers between
    /// them (spec §3.9).
    fn layout_element(
        &self,
        view: ViewId,
        node: &LayoutNode,
        path: Vec<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            LayoutNode::Leaf(pane) => match self.panes.get(&pane.id) {
                Some(slot) => pane_cell(slot.entity.clone().into_any_element()),
                None => div().size_full().into_any_element(),
            },
            LayoutNode::Split { axis, children } => {
                let dragged = self
                    .drag
                    .as_ref()
                    .filter(|drag| drag.view == view && drag.path == path)
                    .and_then(|drag| drag.weights.clone());
                let weights: Vec<f32> =
                    dragged.unwrap_or_else(|| children.iter().map(|(weight, _)| *weight).collect());
                let store = Rc::clone(&self.split_bounds);
                let key = path.clone();
                let measure = canvas(
                    move |bounds, _window, _cx| {
                        store.borrow_mut().insert(key, bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full();
                let mut container =
                    div().relative().size_full().min_w_0().min_h_0().flex().child(measure);
                container = match axis {
                    Axis::Horizontal => container.flex_row(),
                    Axis::Vertical => container.flex_col(),
                };
                for (index, ((_, child), weight)) in children.iter().zip(weights).enumerate() {
                    if index > 0 {
                        container =
                            container.child(self.divider(view, &path, index - 1, *axis, cx));
                    }
                    let mut child_path = path.clone();
                    child_path.push(index);
                    let mut cell = div()
                        .relative()
                        .min_w_0()
                        .min_h_0()
                        .overflow_hidden()
                        .flex_basis(px(0.))
                        .child(self.layout_element(view, child, child_path, cx));
                    cell.style().flex_grow = Some(weight);
                    container = container.child(cell);
                }
                container.into_any_element()
            }
        }
    }

    /// The divider after child `index` of a split: dragged with the mouse to resize.
    fn divider(
        &self,
        view: ViewId,
        path: &[usize],
        index: usize,
        axis: Axis,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = divider_id(view, path, index);
        let path = path.to_vec();
        let element = div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id.clone())
            .debug_selector(move || id)
            .role(Role::Splitter)
            .aria_label("Resize panes")
            .flex_none()
            .bg(rgb(color::DIVIDER))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |root, _: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    root.start_drag(view, path.clone(), index, axis, cx);
                }),
            );
        let element = match axis {
            Axis::Horizontal => element.w(px(DIVIDER)).h_full().cursor_col_resize(),
            Axis::Vertical => element.h(px(DIVIDER)).w_full().cursor_row_resize(),
        };
        element.into_any_element()
    }

    fn toast_element(&self, toast: &Toast, cx: &mut Context<Self>) -> AnyElement {
        let button = |id: &'static str, label: &'static str| {
            identified(id)
                .role(Role::Button)
                .aria_label(label)
                .px_2()
                .border_1()
                .border_color(rgb(color::BORDER))
                .rounded_sm()
                .child(label)
        };
        let mut row = identified(toast_id::TOAST)
            .role(Role::Status)
            .aria_label(toast.text.clone())
            .absolute()
            .right(px(12.))
            .bottom(px(STATUS_BAR_HEIGHT + 12.))
            .max_w(px(520.))
            .flex()
            .items_center()
            .gap_2()
            .p_2()
            .bg(rgb(color::PANEL))
            .border_1()
            .border_color(rgb(color::CURSOR))
            .rounded_md()
            .child(div().flex_1().min_w_0().child(toast.text.clone()));
        if let Some(view) = toast.undo {
            row = row.child(button(toast_id::UNDO, "Undo").on_click(cx.listener(
                move |root, _, window, cx| {
                    root.toast = None;
                    let requests = root.workbench.undo(view);
                    root.send(requests);
                    root.after_change(window, cx);
                    cx.notify();
                },
            )));
        }
        if let Some(kernel) = toast.end_kernel {
            row = row.child(button(toast_id::END_KERNEL, "End kernel").on_click(cx.listener(
                move |root, _, window, cx| {
                    root.toast = None;
                    let busy = root
                        .workbench
                        .kernel_session(kernel)
                        .and_then(|info| root.kernel_row(info.surface))
                        .filter(|row| row.busy && row.kernel == kernel);
                    match busy {
                        Some(row) => root.open_dialog(Dialog::end_kernel(&row), window, cx),
                        None => {
                            let requests = root.workbench.end_kernel(kernel);
                            root.send(requests);
                        }
                    }
                    cx.notify();
                },
            )));
        }
        row = row.child(button(toast_id::DISMISS, "Dismiss").on_click(cx.listener(
            |root, _, _, cx| {
                root.toast = None;
                cx.notify();
            },
        )));
        row.into_any_element()
    }
}

/// Reads a runbook file (at most `console_client::runbook::MAX_RUNBOOK_BYTES`) and parses it:
/// the runbook and its title (its first heading, else the file's name), or what to tell the
/// user.
fn read_runbook(path: &std::path::Path) -> Result<(Runbook, String), String> {
    use std::io::Read as _;
    let name = display_line(&path.display().to_string(), 120);
    let unreadable = |error: std::io::Error| format!("{name} cannot be read: {error}");
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.take(runbook_file::MAX_RUNBOOK_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    let runbook = runbook_file::parse_bytes(&bytes)
        .map_err(|error| format!("{name} is no runbook: {error}"))?;
    let title = runbook.title().unwrap_or_else(|| {
        let stem = path.file_stem().map(|stem| stem.to_string_lossy().into_owned());
        let stem: String = stem.unwrap_or_default().chars().filter(|c| !c.is_control()).collect();
        if stem.trim().is_empty() { "Runbook".to_owned() } else { stem }
    });
    Ok((runbook, title.chars().take(200).collect()))
}

/// Where the save dialog of an export starts: the user's home directory, else the current one.
fn home_dir() -> PathBuf {
    ["USERPROFILE", "HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .find(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The file name an export suggests for a notebook titled `title`.
fn file_name_for(title: &str) -> String {
    let stem: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | ' ') { c } else { '_' })
        .take(60)
        .collect();
    let stem = stem.trim();
    format!("{}.md", if stem.is_empty() { "runbook" } else { stem })
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let metrics = CellMetrics::measure(&self.font, px(13.), window);
        self.cell = (f32::from(metrics.cell_width), f32::from(metrics.line_height));
        let mut shown = ShellText::of(&self.daemon_status(cx));
        let (live, detached) = self.workbench.kernel_counts();
        if live > 0 {
            shown.kernels = match detached {
                0 => format!("{live} {} running", if live == 1 { "kernel" } else { "kernels" }),
                _ => format!(
                    "{live} {} running · {detached} detached",
                    if live == 1 { "kernel" } else { "kernels" }
                ),
            };
        }
        let content = self.content(&mut shown, cx);
        // Spec §12.2: questions no shown pane displays are counted and marked on their views.
        self.clipboard_bars_reappear(&shown.panes, cx);
        let waiting = self.clipboard_waiting(&shown.panes, cx);
        shown.clipboard = clipboard::waiting_text(waiting.len());
        let sidebar = self.sidebar(&mut shown, &waiting, window, cx);
        shown.dialog = self.dialog.as_ref().map(|open| open.dialog.title.clone());
        shown.toast = self.toast.as_ref().map(|toast| toast.text.clone());
        let toast = self.toast.clone().map(|toast| self.toast_element(&toast, cx));
        let dialog = self.dialog.as_ref().map(|open| {
            let root = cx.weak_entity();
            dialog_element(
                &open.dialog,
                open.editor.as_ref(),
                &self.dialog_focus,
                move |input, window, cx| {
                    root.update(cx, |root, cx| root.dialog_input(input, window, cx)).ok();
                },
            )
        });
        shown.palette = self.palette.as_ref().map(|open| open.palette.titles());
        // The palette shows as many rows as fit the window.
        let height = f32::from(window.viewport_size().height);
        if let Some(open) = &mut self.palette {
            open.palette.set_shown_rows(palette::rows_that_fit(height));
        }
        let palette = self.palette.as_ref().map(|open| {
            let (choose, dismiss) = (cx.weak_entity(), cx.weak_entity());
            palette_element(
                &open.palette,
                &open.field,
                move |row, window, cx| {
                    choose
                        .update(cx, |root, cx| root.run_palette_choice(Some(row), window, cx))
                        .ok();
                },
                move |window, cx| {
                    dismiss.update(cx, |root, cx| root.dismiss_palette(window, cx)).ok();
                },
            )
        });
        let status = status_bar(&shown);
        self.shown = shown;

        let root = div()
            .id("console.root")
            .key_context(workbench::KEY_CONTEXT)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(color::SURFACE))
            .text_color(rgb(color::TEXT))
            .text_sm()
            .on_mouse_move(cx.listener(|root, event: &MouseMoveEvent, _window, cx| {
                if root.drag.is_some() {
                    root.drag_to(event.position, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|root, _, window, cx| root.end_drag(window, cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|root, _, window, cx| root.end_drag(window, cx)),
            )
            // The window's own focus: of no size, so that no click lands on it.
            .child(div().id("console.root.focus").track_focus(&self.focus))
            .child(div().flex().flex_1().min_h_0().child(sidebar).child(content))
            .child(status)
            .children(toast)
            .children(dialog)
            .children(palette);
        let root = self.register_actions(root, cx);
        self.register_palette_actions(root, cx)
    }
}

/// The header buttons and marks of a pane (spec §3.1: a one-pane view shows no split UI). The
/// notebook's other actions are in its menu.
fn chrome(
    pane: PaneId,
    several: bool,
    focused: Option<PaneId>,
    maximized: Option<PaneId>,
) -> PaneChrome {
    let mut actions = vec![PaneAction::SplitRight, PaneAction::SplitDown];
    if several {
        actions.push(PaneAction::ToggleMaximize);
        actions.push(PaneAction::Close);
    }
    actions.push(PaneAction::Menu);
    PaneChrome {
        actions,
        focused: several && focused == Some(pane),
        maximized: maximized == Some(pane),
    }
}

/// A pane's place in a split: it fills its cell.
fn pane_cell(pane: AnyElement) -> AnyElement {
    div().size_full().min_w_0().min_h_0().child(pane).into_any_element()
}

/// An element with one stable name for GPUI, for assistive technology and for tests; see
/// [`a11y_id`].
fn identified(id: &'static str) -> Stateful<Div> {
    div().id(id).accessibility_id(id).debug_selector(|| id.to_owned())
}

/// A region or heading: an element with an id, an accessible role and a label (spec §8.5).
///
/// GPUI leaves an element out of the accessibility tree unless it has both an id and a role.
/// Text inside a labelled element is added as a plain string child, which has no id and so no
/// node of its own: the parent already carries the same string as its label, and a second
/// node would make a screen reader announce the text twice.
///
/// Not for [`Role::Label`]: AccessKit takes the name of a label node from its *value* and
/// ignores its label, so such an element would be nameless. Use [`text_node`] for text.
fn labelled(id: &'static str, role: Role, label: impl Into<SharedString>) -> Stateful<Div> {
    debug_assert!(
        role != Role::Label,
        "a `Role::Label` node is named by its value: use `text_node`"
    );
    identified(id).role(role).aria_label(label)
}

/// A piece of text that is its own accessibility node (spec §8.5).
///
/// The node has [`Role::Label`] and carries the text as its *value*, which is where AccessKit
/// reads the name of a label from (UI Automation `Name` on Windows). GPUI's own `text!`
/// element does the same but cannot carry an external accessibility id, so it is not used.
///
/// The text is drawn as it is given. A string that may come from outside this process must
/// have passed through [`display_line`] first; [`DaemonStatus::label`] sees to that.
fn text_node(id: &'static str, text: impl Into<SharedString>) -> Stateful<Div> {
    let text = text.into();
    identified(id).role(Role::Label).aria_value(text.clone()).child(text)
}

/// The "Workspaces" heading of the sidebar.
fn sidebar_heading() -> Stateful<Div> {
    const TEXT: &str = "Workspaces";
    labelled(a11y_id::SIDEBAR_HEADING, Role::Heading, TEXT)
        .aria_level(2)
        .font_weight(FontWeight::BOLD)
        .child(TEXT)
}

/// The content region: the panes of the shown view (spec §3.1, §3.9).
fn content() -> Stateful<Div> {
    labelled(a11y_id::CONTENT, Role::Main, "Content").flex_1().min_w_0().min_h_0().flex().flex_col()
}

/// The status bar across the bottom of the window (spec §3.1): the clipboard questions no
/// shown pane displays (spec §12.2), the kernel counts and the connection status. The bar has the status role, whose content assistive technology treats
/// as advisory information that changes.
fn status_bar(text: &ShellText) -> Stateful<Div> {
    let mut bar = labelled(a11y_id::STATUS_BAR, Role::Status, "Status bar")
        .h(px(STATUS_BAR_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .gap_4()
        .px_2()
        .bg(rgb(color::PANEL))
        .border_t_1()
        .border_color(rgb(color::BORDER))
        .overflow_hidden();
    if !text.clipboard.is_empty() {
        bar = bar.child(text_node(a11y_id::CLIPBOARD, text.clipboard.clone()).flex_none());
    }
    if !text.kernels.is_empty() {
        bar = bar.child(text_node(a11y_id::KERNELS, text.kernels.clone()).flex_none());
    }
    bar.child(daemon_status(text))
}

/// The daemon connection status, as text (spec §8.5: no colour-only status).
///
/// This is the one element of the shell that draws text from outside the process (the
/// daemon's version, error messages). The string is sanitised and bounded by
/// [`DaemonStatus::label`]; the element in addition clips it to its own box: combining marks
/// are drawn above and below their line and would otherwise paint over the neighbours. A long
/// text is cut on screen with an ellipsis; the accessible name keeps the whole (bounded) text.
fn daemon_status(text: &ShellText) -> Stateful<Div> {
    text_node(a11y_id::DAEMON_STATUS, text.status.clone()).min_w_0().truncate()
}

#[cfg(test)]
mod tests {
    //! Accessibility semantics, element by element (spec §8.5).
    //!
    //! GPUI builds an AccessKit node for an element from `Element::id`, `Element::a11y_role`
    //! and `Element::write_a11y_info`. The test platform never builds the tree itself (see
    //! `tests/root_view.rs`), so these tests ask the real elements of the shell for exactly
    //! that data. The assembled tree is checked on a real window by `tests/uia_probe.ps1`.

    use gpui::ElementId;
    use gpui::accesskit::Node;

    use super::*;

    /// The AccessKit node GPUI would build for `element`, with its element id.
    fn node_of(element: &Stateful<Div>) -> (ElementId, Node) {
        let id = Element::id(element).expect("a labelled element has an id");
        let role = element.a11y_role().expect("a labelled element has a role");
        let mut node = Node::new(role);
        element.write_a11y_info(&mut node);
        (id, node)
    }

    /// The name that assistive technology is given for `node`.
    ///
    /// AccessKit takes the name of a `Role::Label` node from its *value* and the name of every
    /// other node from its *label* (`accesskit_consumer::Node::label_comes_from_value`, which
    /// the platform adapters use). A `Label` node that only has a label has no name.
    fn accessible_name(node: &Node) -> Option<&str> {
        if node.role() == Role::Label { node.value() } else { node.label() }
    }

    #[track_caller]
    fn assert_node(element: &Stateful<Div>, id: &'static str, role: Role, name: &str) {
        let (element_id, node) = node_of(element);
        assert_eq!(element_id, ElementId::from(id));
        assert_eq!(node.role(), role);
        assert_eq!(accessible_name(&node), Some(name));
        assert_eq!(node.author_id(), Some(id), "the id is exposed outside the process");
    }

    #[test]
    fn sidebar_heading_is_a_workspaces_heading() {
        let heading = sidebar_heading();
        assert_node(&heading, a11y_id::SIDEBAR_HEADING, Role::Heading, "Workspaces");
        assert_eq!(node_of(&heading).1.level(), Some(2));
    }

    #[test]
    fn content_is_the_main_landmark() {
        assert_node(&content(), a11y_id::CONTENT, Role::Main, "Content");
    }

    #[test]
    fn status_bar_is_a_status_region() {
        let bar = status_bar(&ShellText::of(&DaemonStatus::Offline));
        assert_node(&bar, a11y_id::STATUS_BAR, Role::Status, "Status bar");
    }

    /// The accessible name of the status node is the status text, in every state, and changes
    /// with it.
    #[test]
    fn daemon_status_is_named_by_its_text_in_every_state() {
        let states = [
            (DaemonStatus::Offline, "Daemon: offline"),
            (DaemonStatus::Connecting { attempt: 1 }, "Daemon: connecting"),
            (DaemonStatus::connected("0.1.0"), "Daemon: connected (version 0.1.0)"),
            (
                DaemonStatus::reconnecting(2, "the daemon closed the connection"),
                "Daemon: disconnected, reconnecting (attempt 2): the daemon closed the connection",
            ),
            (
                DaemonStatus::incompatible("The running daemon is older than this window."),
                "Daemon: incompatible. The running daemon is older than this window.",
            ),
        ];
        for (status, name) in states {
            let element = daemon_status(&ShellText::of(&status));
            assert_node(&element, a11y_id::DAEMON_STATUS, Role::Label, name);
        }
    }

    /// A hostile version string reaches neither the screen nor a screen reader as control
    /// characters; the element carries the sanitised text.
    #[test]
    fn daemon_strings_reach_the_element_sanitised() {
        let hostile = DaemonStatus::Connected { version: "1\u{1b}[2J\u{202e}x".to_owned() };
        let element = daemon_status(&ShellText::of(&hostile));
        let (_, node) = node_of(&element);
        let name = accessible_name(&node).expect("the status has a name");
        assert_eq!(name, "Daemon: connected (version 1⟨U+001B⟩[2J⟨U+202E⟩x)");
    }

    /// Text from the daemon cannot paint outside its own box, and nothing the status bar draws
    /// leaves the bar.
    #[test]
    fn daemon_text_is_clipped_to_its_box() {
        use gpui::Overflow;

        let shown = ShellText::of(&DaemonStatus::reconnecting(1, "a\u{301}\u{301}\u{301}"));
        let mut status = daemon_status(&shown);
        assert_eq!(status.style().overflow.x, Some(Overflow::Hidden));
        assert_eq!(status.style().overflow.y, Some(Overflow::Hidden));
        let mut bar = status_bar(&shown);
        assert_eq!(bar.style().overflow.x, Some(Overflow::Hidden));
        assert_eq!(bar.style().overflow.y, Some(Overflow::Hidden));
    }

    /// `labelled` names an element through its label, which AccessKit ignores for
    /// `Role::Label`; text nodes must be built with `text_node`.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "use `text_node`")]
    fn labelled_rejects_the_label_role() {
        let _ = labelled("console.test", Role::Label, "never named");
    }

    #[test]
    fn accessibility_ids_are_unique() {
        let ids = [
            a11y_id::SIDEBAR,
            a11y_id::SIDEBAR_HEADING,
            a11y_id::SIDEBAR_TREE,
            a11y_id::CONTENT,
            a11y_id::CONTENT_EMPTY,
            a11y_id::CONTENT_NEW_NOTEBOOK,
            a11y_id::STATUS_BAR,
            a11y_id::KERNELS,
            a11y_id::DAEMON_STATUS,
            a11y_id::CLIPBOARD,
        ];
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn sidebar_and_divider_ids_name_their_items() {
        use console_domain::ids::WorkspaceId;
        let view = ViewId::new();
        let workspace = WorkspaceId::new();
        assert_eq!(
            sidebar_item_id(SidebarItem::View(view)),
            format!("console.sidebar.view.{view}")
        );
        assert_eq!(
            sidebar_button_id(SidebarItem::Workspace(workspace), "rename"),
            format!("console.sidebar.workspace.{workspace}.rename")
        );
        assert_eq!(divider_id(view, &[], 0), format!("console.split.{view}.r.0"));
        assert_eq!(divider_id(view, &[1, 0], 2), format!("console.split.{view}.1-0.2"));
    }

    /// Spec §14.2: `console-ui` never reaches a pseudoterminal, the emulator, or the store; it
    /// reaches the daemon only through the IPC client (`console-client`) and the contract
    /// crates.
    ///
    /// This looks at the manifest of this crate only, and is stricter than needed there: it
    /// also keeps out crates the GUI has no use for. What the crate may reach through its
    /// dependencies is the `dep-direction` rule of `cargo xtask hygiene`, on the resolved graph.
    #[test]
    fn manifest_has_no_daemon_side_dependency() {
        let manifest = include_str!("../Cargo.toml");
        for forbidden in [
            "console-pty",
            "console-terminal",
            "console-platform",
            "console-store",
            "console-mux",
            "console-blocks",
            "console-wsl",
            "console-shell",
            "consoled",
        ] {
            assert!(!manifest.contains(forbidden), "console-ui must not depend on {forbidden}");
        }
        assert!(manifest.contains("console-client"), "the daemon is reached through the client");
    }
}
