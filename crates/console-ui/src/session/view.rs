//! [`SessionView`]: the state of one pane that shows a session, and what the owner and the
//! user do to it. What a frame draws is built in `frame.rs`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_domain::{BlockId, DocumentId, ExecEnv};
use console_input::TerminalModes;
use console_protocol::pb;
use console_render::LayoutKey;
use console_render::document::{BlockView, DeltaOutcome, DocumentView};
use gpui::{
    App, Context, Div, ElementId, EntityId, FocusHandle, Focusable, Font, InputHandler,
    IntoElement, KeyBinding, KeyDownEvent, Keystroke, Pixels, Render, Role, ScrollEvent, Stateful,
    Subscription, Task, Window, actions, div, prelude::*,
};

use super::cache::{BlockCache, GridSlot};
use super::chrome::{LIST_LABEL, TERMINAL_LABEL, alt_screen_id, root_id, terminal_id};
use super::element::FrameElement;
use super::frame::{FrameRecord, Layout, PaneSize, Probes};
use super::geometry::SizeSettle;
use super::options::{SessionViewOptions, SessionViewStats};
use super::transport::{SessionMessage, SessionRequest, SessionTransport};
use crate::blocks::{BlockAction, BlockTheme};
use crate::input::{
    InputKind, InputRequest, KEY_CONTEXT as TERMINAL_CONTEXT, PASSTHROUGH_CONTEXT, PasteRisk,
    TerminalInput, TerminalInputHandler,
};
use crate::terminal::{CellMetrics, GridCache, TerminalTheme, default_terminal_font};

actions!(
    session,
    [
        /// Scrolls the block list up by one page (spec §7.2).
        ScrollPageUp,
        /// Scrolls the block list down by one page.
        ScrollPageDown,
        /// Scrolls to the oldest block.
        ScrollToTop,
        /// Scrolls to the newest output and follows it again (spec §7.2 "pressing End").
        ScrollToBottom,
        /// Moves the keyboard focus from the terminal to the first block header on screen.
        FocusBlocks,
        /// Moves the keyboard focus back to the terminal.
        FocusTerminal,
        /// Moves the keyboard focus to the next header, action or control.
        FocusNext,
        /// Moves the keyboard focus to the previous header, action or control.
        FocusPrevious,
    ]
);

/// The key context of a [`SessionView`], for key bindings (spec §7.4 priority 3).
pub const KEY_CONTEXT: &str = "SessionView";
/// Added to the key context while the alt screen is shown: a full-screen program owns every
/// key then, and the bindings of [`default_key_bindings`] that scroll do not match.
pub const ALT_SCREEN_CONTEXT: &str = "alt_screen";

/// The default key bindings of a session view (spec §7.4: a small default set, all
/// rebindable). The application installs them with `App::bind_keys`, or its own instead.
///
/// GPUI dispatches a matching binding before the terminal's key encoder sees the key, so a
/// key that is bound here does **not** reach the session. The contract:
///
/// | Keys | Where | Action |
/// |---|---|---|
/// | Shift+PageUp, Shift+PageDown, Shift+Home, Shift+End | anywhere in the view; not on the alt screen, not with passthrough | scroll a page, to the top, to the bottom |
/// | F6 | anywhere in the view; not on the alt screen, not with passthrough | focus the first block header |
/// | PageUp, PageDown, Home, End | focus on a header, an action or a control | scroll |
/// | Tab, Shift+Tab | focus on a header, an action or a control | next, previous stop |
/// | Escape | focus on a header, an action or a control | focus the terminal |
///
/// With the focus in the terminal, plain PageUp, PageDown, Home, End, Tab and Escape are
/// the session's: shells and full-screen programs use every one of them. **Plain End is the
/// shell's key** (end of line); Shift+End is the key that returns to the newest output,
/// which is where spec §7.2's "pressing End" lands in a terminal. Typing does the same: input
/// that is sent while the pane is scrolled up jumps to the bottom.
///
/// On the alt screen, and while passthrough is on
/// ([`SessionView::set_passthrough`], spec §7.4 priority 2), the first two rows are not
/// active: those keys reach the terminal's encoder.
#[must_use]
pub fn default_key_bindings() -> Vec<KeyBinding> {
    let scrolling = format!("{KEY_CONTEXT} && !{ALT_SCREEN_CONTEXT} && !{PASSTHROUGH_CONTEXT}");
    let chrome = format!("{KEY_CONTEXT} && !{TERMINAL_CONTEXT}");
    let (scrolling, chrome) = (Some(scrolling.as_str()), Some(chrome.as_str()));
    vec![
        KeyBinding::new("shift-pageup", ScrollPageUp, scrolling),
        KeyBinding::new("shift-pagedown", ScrollPageDown, scrolling),
        KeyBinding::new("shift-home", ScrollToTop, scrolling),
        KeyBinding::new("shift-end", ScrollToBottom, scrolling),
        KeyBinding::new("f6", FocusBlocks, scrolling),
        KeyBinding::new("pageup", ScrollPageUp, chrome),
        KeyBinding::new("pagedown", ScrollPageDown, chrome),
        KeyBinding::new("home", ScrollToTop, chrome),
        KeyBinding::new("end", ScrollToBottom, chrome),
        KeyBinding::new("tab", FocusNext, chrome),
        KeyBinding::new("shift-tab", FocusPrevious, chrome),
        KeyBinding::new("escape", FocusTerminal, chrome),
    ]
}

/// A paste that waits for the user's answer (spec §7.4, §13.2 "Paste"). The dialog is the
/// owner's; the view only holds the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPaste {
    /// The text of the paste, unchanged. Nothing of it has been sent.
    pub text: String,
    /// Why it needs confirmation.
    pub reason: PasteRisk,
}

/// What the view shares with the callbacks of its input element. They run while the view
/// may be in the middle of an update, so they never touch the view itself.
pub(super) struct Shared {
    transport: RefCell<Box<dyn SessionTransport>>,
    /// Requests the transport has not been handed yet, in order.
    outgoing: RefCell<VecDeque<SessionRequest>>,
    /// A task that hands `outgoing` to the transport is scheduled or running.
    flushing: Cell<bool>,
    pending_paste: RefCell<Option<PendingPaste>>,
    /// Input was sent since the last frame (spec §7.2: typing returns to the newest output).
    pub(super) typed: Cell<bool>,
    /// The last frame showed the newest output, or the alt screen: input changes nothing
    /// about where the pane is.
    pub(super) at_rest: Cell<bool>,
    sent: Cell<u64>,
    resizes: Cell<u64>,
    input_bytes: Cell<u64>,
    bells: Cell<u64>,
}

impl Shared {
    /// Queues one request for the transport.
    ///
    /// The transport is **not** called here. The view sends while it is being updated and
    /// while a frame is being drawn, and a transport that answered at once (a test double, an
    /// in-process daemon) would then call [`SessionView::receive`] on a view that is in the
    /// middle of an update, which GPUI answers with a panic. So requests are queued, in
    /// order, and handed over by a task on the UI thread: it runs when the current update has
    /// returned, before the next event is handled. Inside `send` the view is at rest, and
    /// `receive` may be called.
    pub(super) fn send(self: &Rc<Self>, request: SessionRequest, cx: &App) {
        self.sent.set(self.sent.get() + 1);
        match &request {
            SessionRequest::Resize { .. } => self.resizes.set(self.resizes.get() + 1),
            SessionRequest::Input(bytes) => {
                self.input_bytes.set(self.input_bytes.get() + bytes.len() as u64);
            }
            SessionRequest::Document(_) | SessionRequest::Action { .. } => {}
        }
        self.outgoing.borrow_mut().push_back(request);
        if !self.flushing.replace(true) {
            let shared = Rc::clone(self);
            cx.spawn(async move |_| shared.flush()).detach();
        }
    }

    /// Hands every queued request to the transport, in order. A request that is queued
    /// while the transport runs (it called `receive`, and the view answered) is handed over
    /// by the same loop, after the one in hand: the transport is never entered twice.
    fn flush(&self) {
        loop {
            // The queue is not borrowed while the transport runs.
            let next = self.outgoing.borrow_mut().pop_front();
            let Some(request) = next else { break };
            self.transport.borrow_mut().send(request);
        }
        self.flushing.set(false);
    }

    /// Takes a request of the input element. Returns true when the view has to be drawn
    /// again.
    fn on_input(self: &Rc<Self>, request: InputRequest, cx: &App) -> bool {
        match request {
            InputRequest::Send { kind, bytes } => {
                // Bytes the user typed or pasted return a pane that is scrolled up to the
                // newest output, with its next frame ([`returns_to_output`]). (A pane that
                // is at the bottom has nothing to do: the flag is not set, so that it cannot
                // undo a scroll that comes later.)
                let jumps = !self.at_rest.get() && returns_to_output(kind);
                self.send(SessionRequest::Input(bytes), cx);
                if jumps {
                    self.typed.set(true);
                }
                jumps
            }
            InputRequest::ConfirmPaste { text, reason } => {
                *self.pending_paste.borrow_mut() = Some(PendingPaste { text, reason });
                true
            }
            InputRequest::Bell => {
                self.bells.set(self.bells.get() + 1);
                false
            }
            // Selection and copy are a later work package.
            InputRequest::CopySelection => false,
        }
    }
}

/// A timer for the document model's `next_wakeup`.
pub(super) struct Wakeup {
    /// The time it was armed for, on the view's clock.
    pub due: Duration,
    /// True once the timer has fired.
    pub fired: Rc<Cell<bool>>,
    /// Dropping the task cancels the timer.
    pub _timer: Task<()>,
}

/// How long the cursor stays in each phase of a blink.
pub(super) const BLINK_INTERVAL: Duration = Duration::from_millis(500);

/// The shortest wait of a wake-up timer. `next_wakeup` may name a time that has passed
/// ("draw a frame now"); the floor keeps a model that goes on saying so from spinning.
pub(super) const MIN_WAKEUP_DELAY: Duration = Duration::from_millis(50);

/// The most blocks whose first height estimate is filled in per frame (see
/// [`SessionView::receive`]).
pub(super) const PREMEASURE_PER_FRAME: usize = 4096;

/// The view of one session's block document (spec §4.6, §5.5, §5.7, §7.2, §7.4, §7.5): block
/// headers, output rows, the active block with its cursor, the alt screen while a
/// full-screen program runs, scrolling with follow mode, keyboard and mouse input, and the
/// pane's size.
///
/// It is a projection of daemon state (spec §7.1): it holds no session and no process, and
/// dropping it sends nothing and ends nothing (spec §4.5). See the
/// [module documentation](super) for the owner's duties.
pub struct SessionView {
    pub(super) document: DocumentId,
    pub(super) doc: DocumentView,
    pub(super) shared: Rc<Shared>,
    pub(super) input: TerminalInput,
    pub(super) font: Font,
    pub(super) font_size: Pixels,
    pub(super) terminal_theme: Arc<TerminalTheme>,
    pub(super) block_theme: BlockTheme,
    pub(super) exec_env: ExecEnv,
    pub(super) cursor_blink: bool,
    /// The origin of the view's monotonic clock, on the executor's clock.
    origin: Instant,
    /// The wall-clock time at `origin`, in milliseconds since the epoch.
    wall_origin: u64,
    /// Cell metrics and the scale factor they were measured at.
    pub(super) metrics: Option<(f32, CellMetrics)>,
    pub(super) size: SizeSettle<PaneSize>,
    /// The size the daemon was last told.
    pub(super) sent_size: Option<(u16, u16)>,
    /// The settled layout the model was given.
    pub(super) layout: Option<Layout>,
    /// Counts layout changes; part of every cache key.
    pub(super) epoch: u64,
    pub(super) probes: Option<Probes>,
    /// Caches of the blocks in the last frame's plan.
    pub(super) blocks: HashMap<BlockId, BlockCache>,
    /// The alt screen's snapshot.
    pub(super) alt: GridSlot,
    /// Counts the messages that may have changed the alt screen.
    pub(super) alt_epoch: u64,
    /// The revision of the last snapshot built.
    pub(super) next_snapshot: u64,
    /// Blocks that arrived and have not been given a first height estimate.
    pub(super) premeasure: VecDeque<BlockId>,
    /// Ids queued since the full list was last tidied; see [`Self::queue_premeasure`].
    queued_since_tidy: usize,
    /// The same, for the pages of a snapshot that is still arriving.
    snapshot_blocks: Vec<BlockId>,
    /// The view was in step with the daemon at least once.
    pub(super) was_live: bool,
    pub(super) frame_no: u64,
    /// The tallest chrome of the last frame, in layout units.
    pub(super) max_chrome: u64,
    /// Frames in a row that asked for another frame.
    pub(super) frame_streak: u32,
    pub(super) record: FrameRecord,
    /// The shaping caches of the grids of the last frame.
    pub(super) painted: Vec<GridCache>,
    pub(super) wakeup: Option<Wakeup>,
    pub(super) blink: Option<Task<()>>,
    pub(super) blink_on: bool,
    /// The focus handle of the view's container: it tells whether the focus is in the view.
    pub(super) root_focus: FocusHandle,
    /// The keyboard focus was inside the view when the last frame was built.
    pub(super) focus_within: bool,
    /// The session's terminal modes as the daemon reported them.
    modes: TerminalModes,
    /// The modes the input element was last given; see [`Self::sync_modes`].
    applied_modes: Option<TerminalModes>,
    pub(super) stats: SessionViewStats,
    _subscriptions: [Subscription; 4],
}

/// True when input of `kind` returns a pane that is scrolled up to the newest output (spec
/// §7.2: typing returns to the bottom). What the user typed or pasted does: a key that
/// produced bytes, committed text, a paste. What the terminal sends by itself does not: a
/// focus report (DECSET 1004) when the focus moves to a block header or the window loses the
/// keyboard. Nor does the mouse: a report names a cell of the screen the user is pointing
/// at, which is on screen, and moving the list under the pointer would move the cell.
pub(super) fn returns_to_output(kind: InputKind) -> bool {
    match kind {
        InputKind::Key | InputKind::Text | InputKind::Paste => true,
        InputKind::Mouse | InputKind::Focus => false,
    }
}

/// True when a key press types text. That is the one kind of key that goes from the block
/// chrome to the terminal (spec §7.4). `typing` is the terminal's own judgement
/// ([`TerminalInput::types_text`]), by its host and settings: a printable key alone or with
/// Shift, and text that AltGr (Windows) or a composing Option (macOS) produced.
///
/// Not text: a chord with Control, the platform key or Fn, or with Alt where Alt is Meta
/// (`Ctrl+C` on a focused header must not interrupt the shell); a key that types nothing
/// (Backspace, Delete, arrows, function keys); and Enter, Tab and Space, with or without
/// Shift, which are control characters or activate the focused control.
pub(super) fn types_text(keystroke: &Keystroke, typing: impl FnOnce(&Keystroke) -> bool) -> bool {
    if matches!(keystroke.key.as_str(), "enter" | "tab" | "space") {
        return false;
    }
    // The text the platform reports for the key, or, for an event that carries none, the
    // text GPUI derives from the key's name.
    typing(&keystroke.clone().with_simulated_ime())
}

/// Whether `action` on a block goes to the transport (spec §4.6). `block` is the block as
/// the model has it now, `None` when it is gone.
///
/// Collapsing is the view's own. A command whose text the model had to cut is not the
/// command that ran: it is not copied and not rerun, also when a click was under way while
/// the header still offered it. An action for a block that is gone is dropped.
pub(super) fn forwards(action: BlockAction, block: Option<&BlockView>) -> bool {
    match (action, block) {
        (BlockAction::ToggleCollapse, _) | (_, None) => false,
        (BlockAction::CopyCommand | BlockAction::Rerun, Some(block)) => !block.truncated.command,
        (BlockAction::CopyOutput | BlockAction::Bookmark | BlockAction::Export, Some(_)) => true,
    }
}

impl SessionView {
    /// Creates the view of `document`. Nothing is sent until the pane has a size: the first
    /// settled frame sends the size and subscribes (spec §6.5).
    pub fn new(
        document: DocumentId,
        transport: Box<dyn SessionTransport>,
        options: SessionViewOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let shared = Rc::new(Shared {
            transport: RefCell::new(transport),
            outgoing: RefCell::new(VecDeque::new()),
            flushing: Cell::new(false),
            pending_paste: RefCell::new(None),
            typed: Cell::new(false),
            at_rest: Cell::new(true),
            sent: Cell::new(0),
            resizes: Cell::new(0),
            input_bytes: Cell::new(0),
            bells: Cell::new(0),
        });
        let entity: EntityId = cx.entity_id();
        let mut input = TerminalInput::new(cx, {
            let shared = Rc::clone(&shared);
            move |request, _window, cx| {
                if shared.on_input(request, cx) {
                    cx.notify(entity);
                }
            }
        });
        input.set_identity(terminal_id(document), TERMINAL_LABEL);
        // The headers and controls are tab stops: so is the terminal, first in the order,
        // so that Shift+Tab from the first header lands on it (spec §7.5).
        input.set_tab_stop(true);

        let focus = input.focus_handle();
        let subscriptions = [
            cx.on_focus_in(&focus, window, |_, _, cx| cx.notify()),
            cx.on_focus_out(&focus, window, |_, _, _, cx| cx.notify()),
            cx.observe_window_activation(window, |_, _, cx| cx.notify()),
            // A header or control that had the focus left the screen (it scrolled away, or
            // "jump to bottom" did its work): the keyboard goes back to the terminal instead
            // of nowhere (spec §7.5 "keyboard-only operation").
            cx.on_focus_lost(window, |view, window, cx| {
                if view.focus_within {
                    window.focus(&view.input.focus_handle(), cx);
                }
            }),
        ];

        let wall_origin = options.wall_clock.map_or_else(
            || {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
            },
            |time| time.0,
        );
        // The width and row height are placeholders: the model gets the real ones with the
        // first settled size, before its first frame.
        let key = LayoutKey { width_cols: 0, metrics: 0 };
        Self {
            document,
            doc: DocumentView::new(document, 0, 1, key, options.limits),
            shared,
            input,
            font: options.font.unwrap_or_else(|| default_terminal_font(cx)),
            font_size: options.font_size,
            terminal_theme: options.terminal_theme,
            block_theme: options.block_theme,
            exec_env: options.exec_env,
            cursor_blink: options.cursor_blink,
            origin: cx.background_executor().now(),
            wall_origin,
            metrics: None,
            size: SizeSettle::default(),
            sent_size: None,
            layout: None,
            epoch: 0,
            probes: None,
            blocks: HashMap::new(),
            alt: GridSlot::new(alt_screen_id(document)),
            alt_epoch: 0,
            next_snapshot: 0,
            premeasure: VecDeque::new(),
            queued_since_tidy: 0,
            snapshot_blocks: Vec::new(),
            was_live: false,
            frame_no: 0,
            max_chrome: 0,
            frame_streak: 0,
            record: FrameRecord::default(),
            painted: Vec::new(),
            wakeup: None,
            blink: None,
            blink_on: true,
            root_focus: cx.focus_handle(),
            focus_within: false,
            modes: TerminalModes::default(),
            applied_modes: None,
            stats: SessionViewStats::default(),
            _subscriptions: subscriptions,
        }
    }

    /// The view's monotonic clock: the time since it was created, on the executor's clock
    /// (simulated in tests).
    pub(super) fn now(&self, cx: &App) -> Duration {
        cx.background_executor().now().saturating_duration_since(self.origin)
    }

    /// The wall-clock time at `now`, in milliseconds since the epoch.
    pub(super) fn wall_clock(&self, now: Duration) -> u64 {
        self.wall_origin.saturating_add(u64::try_from(now.as_millis()).unwrap_or(u64::MAX))
    }

    /// Takes one message from the daemon. The owner calls this **in the order the daemon
    /// sent the messages** (contract C-1.2); the view applies it at once and draws the result
    /// with its next frame, so everything that arrives between two frames is one frame
    /// (spec §7.2 "output updates are batched per frame").
    ///
    /// A message the document model refuses changes nothing here: the model then asks for a
    /// snapshot, or gives up, and the status line says which (spec §6.5 "Reliability").
    pub fn receive(&mut self, message: SessionMessage, cx: &mut Context<Self>) {
        let now = self.now(cx);
        match message {
            SessionMessage::Subscribed(response) => self.receive_subscribed(&response),
            SessionMessage::Delta(delta) => self.receive_delta(&delta),
            SessionMessage::Rows { request, response } => {
                if let Err(error) = self.doc.apply_rows(now, &request, &response) {
                    tracing::debug!(%error, "a row response was refused");
                }
            }
            SessionMessage::RowsFailed(request) => self.doc.fetch_failed(now, &request),
            SessionMessage::Modes(modes) => self.modes = modes,
            SessionMessage::ConnectionReset => {
                self.doc.connection_reset();
                self.snapshot_blocks.clear();
            }
        }
        self.sync_modes();
        cx.notify();
    }

    /// Gives the input element the modes it encodes with (spec §5.7), as the daemon reported
    /// them. Where the mouse reports is the frame's: the program's screen, which it gives
    /// the input element as its grid every frame.
    fn sync_modes(&mut self) {
        if self.applied_modes != Some(self.modes) {
            self.applied_modes = Some(self.modes);
            self.input.set_modes(self.modes);
        }
    }

    /// Remembers blocks that need a first height estimate (see `frame.rs`, `premeasure`).
    ///
    /// The list holds at most [`ViewLimits::max_blocks`](console_render::ViewLimits) ids,
    /// and queueing an id costs O(1) amortised, also when the list is full and nothing
    /// drains it (a hidden pane):
    ///
    /// * a full list is tidied (ids of blocks that are gone and repeated ids are taken out)
    ///   at most once per `max_blocks / 2` ids queued, so the pass over the list is paid for
    ///   by the ids that came since the last one: at most three steps per id;
    /// * a list that is full again before that drops its **oldest** id for each new one.
    ///   That takes a list in which more than half the ids are of different blocks that
    ///   still exist.
    ///
    /// A dropped id loses little: a block with rows gets its estimate when it is first
    /// planned, and only the row-less header of a block that old stays without one until
    /// its block changes.
    /// [`SessionViewStats::premeasure_queue_steps`] counts the work.
    fn queue_premeasure(&mut self, blocks: impl IntoIterator<Item = BlockId>) {
        let limit = self.doc.limits().max_blocks.max(1);
        for block in blocks {
            if self.premeasure.len() >= limit {
                if self.queued_since_tidy >= limit.div_ceil(2) {
                    self.queued_since_tidy = 0;
                    self.stats.premeasure_queue_steps += self.premeasure.len() as u64;
                    let mut seen = HashSet::with_capacity(self.premeasure.len());
                    self.premeasure
                        .retain(|queued| self.doc.block(*queued).is_some() && seen.insert(*queued));
                }
                if self.premeasure.len() >= limit {
                    self.premeasure.pop_front();
                }
            }
            self.premeasure.push_back(block);
            self.queued_since_tidy += 1;
            self.stats.premeasure_queue_steps += 1;
        }
    }

    fn receive_subscribed(&mut self, response: &pb::DocumentSubscribeResponse) {
        // A snapshot may replace the alt screen.
        self.alt_epoch = self.alt_epoch.wrapping_add(1);
        if response.snapshot {
            if response.page == 0 {
                self.snapshot_blocks.clear();
            }
            // A block without rows has no height until it has chrome, and a block without
            // height is never laid out: remember it, so that its header gets an estimate.
            // A snapshot of more blocks than the limit is refused whole by the model, so
            // nothing of a snapshot that is installed is cut off here.
            let room = self.doc.limits().max_blocks.saturating_sub(self.snapshot_blocks.len());
            self.snapshot_blocks.extend(
                response
                    .blocks
                    .iter()
                    .filter(|info| info.row_count == 0)
                    .filter_map(|info| BlockId::from_bytes(&info.block_id).ok())
                    .take(room),
            );
        }
        match self.doc.apply_subscribe(response) {
            Ok(()) if response.snapshot && !response.more => {
                let blocks = std::mem::take(&mut self.snapshot_blocks);
                self.queue_premeasure(blocks);
            }
            Ok(()) => {}
            Err(error) => {
                self.snapshot_blocks.clear();
                tracing::debug!(%error, "a subscribe response was refused");
            }
        }
    }

    fn receive_delta(&mut self, delta: &pb::DocumentDelta) {
        use pb::document_op::Op;

        self.alt_epoch = self.alt_epoch.wrapping_add(1);
        match self.doc.apply_delta(delta) {
            Ok(DeltaOutcome::Applied) => {
                // Blocks that were opened or changed get their first height estimate before
                // the next frame, so that a new header does not push the newest output out
                // of a pane that follows it.
                let blocks: Vec<BlockId> = delta
                    .ops
                    .iter()
                    .filter_map(|op| match &op.op {
                        Some(Op::BlockOpened(opened)) => opened.block.as_ref(),
                        Some(Op::BlockChanged(info)) => Some(info),
                        _ => None,
                    })
                    .filter_map(|info| BlockId::from_bytes(&info.block_id).ok())
                    .collect();
                self.queue_premeasure(blocks);
            }
            Ok(DeltaOutcome::Duplicate | DeltaOutcome::Gap { .. }) => {}
            Err(error) => tracing::debug!(%error, "a delta was refused"),
        }
    }

    /// Counters of the view, for tests and measurements.
    #[must_use]
    pub fn stats(&self) -> SessionViewStats {
        let rows_painted: usize =
            self.painted.iter().map(|cache| cache.stats().last_painted_rows.len()).sum();
        SessionViewStats {
            requests_sent: self.shared.sent.get(),
            resizes_sent: self.shared.resizes.get(),
            input_bytes: self.shared.input_bytes.get(),
            bells: self.shared.bells.get(),
            last_rows_painted: rows_painted as u64,
            ..self.stats
        }
    }

    /// The document model behind the view, for reading: sync state, viewport, memory.
    #[must_use]
    pub fn document(&self) -> &DocumentView {
        &self.doc
    }

    /// What the last frame showed: the blocks on screen with their contents and positions,
    /// the alt screen, the status line. For tests and diagnostics; it holds only what is on
    /// screen.
    #[must_use]
    pub fn last_frame(&self) -> &FrameRecord {
        &self.record
    }

    /// The size of the pane in cells as the daemon was last told, once a size has settled.
    #[must_use]
    pub fn grid_size(&self) -> Option<(u16, u16)> {
        self.sent_size
    }

    /// True while the pane follows new output (spec §7.2).
    #[must_use]
    pub fn is_following(&self) -> bool {
        self.doc.viewport().follow_output
    }

    /// Turns passthrough on or off for this pane (spec §7.4 priority 2). While it is on, the
    /// view's own bindings for keys a program may want (Shift+PageUp, Shift+PageDown,
    /// Shift+Home, Shift+End, F6) are not active: those keys go to the terminal's encoder.
    /// The key contexts carry [`PASSTHROUGH_CONTEXT`](crate::input::PASSTHROUGH_CONTEXT), so
    /// the application's own bindings can be written to yield in the same way.
    pub fn set_passthrough(&mut self, passthrough: bool, cx: &mut Context<Self>) {
        if self.input.passthrough() != passthrough {
            self.input.set_passthrough(passthrough);
            cx.notify();
        }
    }

    /// Whether passthrough is on.
    #[must_use]
    pub fn passthrough(&self) -> bool {
        self.input.passthrough()
    }

    // ---- paste -----------------------------------------------------------------------------

    /// The paste that waits for the user's answer, if there is one. The owner shows the
    /// question and calls [`confirm_paste`](Self::confirm_paste).
    #[must_use]
    pub fn pending_paste(&self) -> Option<PendingPaste> {
        self.shared.pending_paste.borrow().clone()
    }

    /// Answers the pending paste: `true` sends the text of that very request (the clipboard
    /// is not read again), `false` drops it. Without a pending paste it does nothing.
    pub fn confirm_paste(&mut self, confirmed: bool, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.shared.pending_paste.borrow_mut().take();
        if let (Some(pending), true) = (pending, confirmed) {
            self.terminal_takes_over(window, cx);
            self.input.paste(&pending.text, true, window, cx);
        }
        cx.notify();
    }

    /// Pastes `text` into the session (spec §7.4, §13.2 "Paste"). A paste that needs the
    /// user's answer becomes the [`pending_paste`](Self::pending_paste) and sends nothing.
    /// Like typing, a paste belongs to the terminal: when the focus is on a block header or
    /// a control of this view, it moves to the terminal.
    pub fn paste(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_takes_over(window, cx);
        self.input.paste(text, false, window, cx);
    }

    /// Pastes the text of the platform clipboard, like [`paste`](Self::paste).
    pub fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal_takes_over(window, cx);
        self.input.paste_clipboard(window, cx);
    }

    /// Moves the focus from the view's chrome to the terminal. A focus outside the view is
    /// left where it is: the view takes the keyboard from nobody else.
    fn terminal_takes_over(&self, window: &mut Window, cx: &mut App) {
        let terminal = self.input.focus_handle();
        if !terminal.is_focused(window) && self.root_focus.contains_focused(window, cx) {
            window.focus(&terminal, cx);
        }
    }

    /// The handler the platform's text input and input methods talk to (spec §7.4). The view
    /// registers one itself while the terminal has the focus; this one shares its state, for
    /// an owner that routes text input on its own, and for tests.
    #[must_use]
    pub fn input_handler(&self) -> TerminalInputHandler {
        self.input.input_handler()
    }

    // ---- scrolling -------------------------------------------------------------------------

    /// Scrolls by `pages` pages; negative is up, towards older blocks. A page is the pane
    /// less one row. Scrolling up stops following; reaching the bottom follows again
    /// (spec §7.2). While the alt screen is shown the list does not scroll.
    pub fn scroll_pages(&mut self, pages: i32, cx: &mut Context<Self>) {
        let Some(layout) = self.layout else { return };
        let height = self.doc.viewport().height;
        let page = height.saturating_sub(layout.size.row).max(layout.size.row);
        let page = i64::try_from(page).unwrap_or(i64::MAX);
        self.scroll_by(page.saturating_mul(i64::from(pages)), cx);
    }

    /// Scrolls by `rows` rows of the terminal font; negative is up.
    pub fn scroll_rows(&mut self, rows: i32, cx: &mut Context<Self>) {
        let Some(layout) = self.layout else { return };
        let row = i64::try_from(layout.size.row).unwrap_or(i64::MAX);
        self.scroll_by(row.saturating_mul(i64::from(rows)), cx);
    }

    fn scroll_by(&mut self, units: i64, cx: &mut Context<Self>) {
        if units == 0 || self.doc.alt_screen().is_some() {
            return;
        }
        self.doc.scroll_by(units);
        cx.notify();
    }

    /// Scrolls to the oldest block.
    pub fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        if self.doc.alt_screen().is_none() {
            self.doc.scroll_to_offset(0);
            cx.notify();
        }
    }

    /// Jumps to the newest output and follows it again (spec §7.2: "scrolling to the bottom
    /// or pressing End re-enables it").
    pub fn scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        if self.doc.alt_screen().is_none() {
            self.doc.scroll_to_end();
            cx.notify();
        }
    }

    /// The wheel or a touchpad, when the terminal did not claim the event (spec §7.4): with
    /// a mouse mode set the application gets it, as `console_ui::input` decides.
    fn on_wheel(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(layout) = self.layout else { return };
        let delta = event.delta.pixel_delta(layout.metrics.line_height);
        self.scroll_by(layout.units.scroll(delta.y), cx);
    }

    // ---- block actions ---------------------------------------------------------------------

    /// An action of a block header or notice (spec §4.6). Collapsing is applied here, on the
    /// model; every other action is forwarded and performed by the receiver.
    pub(super) fn on_block_action(
        &mut self,
        block: BlockId,
        action: BlockAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            BlockAction::ToggleCollapse => {
                // The block, and the output region of a command when it is on screen.
                let mut targets = vec![block];
                targets.extend(
                    self.record
                        .blocks
                        .iter()
                        .filter(|shown| shown.parent == Some(block))
                        .map(|shown| shown.id),
                );
                let collapsed = targets.iter().any(|id| self.doc.hidden_rows(*id).is_some());
                for id in targets {
                    self.doc.set_expanded(id, collapsed);
                }
                cx.notify();
            }
            action if forwards(action, self.doc.block(block)) => {
                self.shared.send(SessionRequest::Action { block, action }, cx);
            }
            // Not offered for this block as it is now; a click that was under way.
            _ => {}
        }
    }

    /// A key that nothing in the view took, while the focus is on a block header, an action
    /// or a control. When the key **types text** ([`types_text`]; AltGr and a composing
    /// Option type) the user is typing, and
    /// typing belongs to the terminal (spec §7.4): the terminal gets the focus and the key.
    ///
    /// Every other key does nothing there: Enter and Space activate the focused control, and
    /// a chord or a control key (Ctrl+C, Backspace, an arrow, a function key) is not sent to
    /// a session the user is not looking at the prompt of.
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let terminal = self.input.focus_handle();
        let typing = |keystroke: &Keystroke| self.input.types_text(keystroke);
        if terminal.is_focused(window) || !types_text(&event.keystroke, typing) {
            return;
        }
        window.focus(&terminal, cx);
        cx.stop_propagation();
        // The key is dispatched again when this dispatch is over, now to the terminal. (Not
        // from inside an update of this view: the dispatch calls this listener again.)
        let keystroke = event.keystroke.clone().with_simulated_ime();
        let mut text_input = self.input.input_handler();
        window.defer(cx, move |window, cx| {
            if window.dispatch_keystroke(keystroke.clone(), cx) {
                return;
            }
            // A key that types: the terminal left it to the text path, and the platform's
            // text input is attached to the terminal only with the next frame.
            if let Some(text) = &keystroke.key_char {
                text_input.replace_text_in_range(None, text, window, cx);
            }
        });
    }
}

impl Focusable for SessionView {
    /// The focus handle of the terminal: focusing the view gives the session the keyboard.
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.input.focus_handle()
    }
}

/// The container of a session view (spec §7.5): a group named [`LIST_LABEL`] that carries the
/// view's key context. Headers, actions and controls inside it are the tab stops.
fn root_container(document: DocumentId, alt_screen: bool, passthrough: bool) -> Stateful<Div> {
    let id = root_id(document);
    let selector = id.clone();
    let mut key_context = KEY_CONTEXT.to_owned();
    for (on, name) in [(alt_screen, ALT_SCREEN_CONTEXT), (passthrough, PASSTHROUGH_CONTEXT)] {
        if on {
            key_context.push(' ');
            key_context.push_str(name);
        }
    }
    div()
        .id(ElementId::Name(id.clone().into()))
        .accessibility_id(id)
        .debug_selector(move || selector)
        .role(Role::Group)
        .aria_label(LIST_LABEL)
        .key_context(key_context.as_str())
}

impl Render for SessionView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let alt_screen = self.doc.alt_screen().is_some();
        root_container(self.document, alt_screen, self.input.passthrough())
            .track_focus(&self.root_focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(|view, _: &ScrollPageUp, _, cx| view.scroll_pages(-1, cx)))
            .on_action(cx.listener(|view, _: &ScrollPageDown, _, cx| view.scroll_pages(1, cx)))
            .on_action(cx.listener(|view, _: &ScrollToTop, _, cx| view.scroll_to_top(cx)))
            .on_action(cx.listener(|view, _: &ScrollToBottom, _, cx| view.scroll_to_bottom(cx)))
            .on_action(cx.listener(|view, _: &FocusBlocks, window, cx| {
                // From the terminal, the next stop is the first header on screen.
                let terminal = view.input.focus_handle();
                if !terminal.is_focused(window) {
                    window.focus(&terminal, cx);
                }
                window.focus_next(cx);
            }))
            .on_action(cx.listener(|view, _: &FocusTerminal, window, cx| {
                window.focus(&view.input.focus_handle(), cx);
            }))
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
            .on_scroll(cx.listener(Self::on_wheel))
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(self.terminal_theme.background)
            .text_color(self.terminal_theme.foreground)
            .font(self.font.clone())
            .text_size(self.font_size)
            .child(FrameElement { view: cx.entity() })
    }
}

#[cfg(test)]
mod tests {
    use console_input::OptionAsMeta;
    use gpui::accesskit::{Action, Node};

    use super::*;
    use crate::input::{HostOs, InputOptions, InputState};

    #[test]
    fn the_view_is_a_group_named_as_the_list_of_blocks() {
        let document = DocumentId::new();
        let root = root_container(document, false, false);
        let id = Element::id(&root).expect("the container has an id");
        let mut node = Node::new(root.a11y_role().expect("the container has a role"));
        root.write_a11y_info(&mut node);

        let expected = root_id(document);
        assert_eq!(id, ElementId::Name(expected.clone().into()));
        assert_eq!(node.role(), Role::Group);
        assert_eq!(node.label(), Some(LIST_LABEL));
        assert_eq!(node.author_id(), Some(expected.as_str()));
        // The container is not a tab stop: the terminal and the chrome inside it are.
        assert!(!node.supports_action(Action::Focus));
    }

    #[test]
    fn every_default_binding_is_scoped_to_the_view() {
        let bindings = default_key_bindings();
        assert_eq!(bindings.len(), 12);
        for binding in &bindings {
            let predicate = binding.predicate().expect("no binding is global");
            assert!(predicate.to_string().contains(KEY_CONTEXT), "{predicate}");
        }
    }

    /// A block as the model holds it, with a command of which nothing was cut.
    fn block() -> BlockView {
        use console_domain::{BlockKind, BlockLifecycle, CommandMeta, Timestamp, Trust};
        use console_render::document::Truncated;

        BlockView {
            id: BlockId::new(),
            parent: None,
            kind: Some(BlockKind::Command),
            kind_id: std::borrow::Cow::Borrowed(BlockKind::Command.id()),
            schema_version: 1,
            trust: Trust::Verified,
            lifecycle: BlockLifecycle::Finished,
            created_at: Timestamp(0),
            updated_at: Timestamp(0),
            revision: 1,
            line_count: 1,
            row_count: 1,
            command: Some(Box::new(CommandMeta {
                command: Some("make".to_owned()),
                ..CommandMeta::default()
            })),
            cursor: None,
            truncated: Truncated::default(),
            unreadable: false,
        }
    }

    /// `types_text` as a view on `host` with `options` decides it.
    fn judged_on(host: HostOs, options: InputOptions) -> impl Fn(&Keystroke) -> bool {
        let state = InputState::new(host, options);
        move |keystroke| types_text(keystroke, |keystroke| state.types_text(keystroke))
    }

    fn with_text(keys: &'static str, text: &str) -> Keystroke {
        let mut keystroke = Keystroke::parse(keys).expect("a keystroke");
        keystroke.key_char = Some(text.to_owned());
        keystroke
    }

    #[test]
    fn only_user_input_returns_to_the_newest_output() {
        assert!(returns_to_output(InputKind::Key));
        assert!(returns_to_output(InputKind::Text));
        assert!(returns_to_output(InputKind::Paste));
        assert!(!returns_to_output(InputKind::Mouse), "the pointer's cell stays where it is");
        assert!(!returns_to_output(InputKind::Focus), "the terminal's own report");
    }

    /// Text that AltGr (Windows) or a composing Option (macOS) produced is typing, from a
    /// header as in the terminal (WP M1-22); Alt as Meta, Control, Command and Fn are chords.
    #[test]
    fn altgr_and_option_text_types_from_the_chrome() {
        let windows = judged_on(HostOs::Windows, InputOptions::default());
        assert!(windows(&with_text("ctrl-alt-q", "@")), "AltGr+Q on a German layout");
        assert!(windows(&with_text("ctrl-alt-e", "€")));
        assert!(!windows(&with_text("alt-b", "b")), "Alt is Meta on Windows");
        assert!(!windows(&with_text("ctrl-alt-q", "\u{11}")), "a control character");
        let no_altgr = InputOptions { altgr_is_text: false, ..InputOptions::default() };
        assert!(!judged_on(HostOs::Windows, no_altgr)(&with_text("ctrl-alt-q", "@")));
        // Control and Alt make AltGr on Windows only.
        assert!(!judged_on(HostOs::Linux, InputOptions::default())(&with_text("ctrl-alt-q", "@")));

        let composing =
            InputOptions { option_as_meta: OptionAsMeta::None, ..InputOptions::default() };
        let mac = judged_on(HostOs::MacOs, composing);
        assert!(mac(&with_text("alt-b", "∫")), "Option+B composes");
        assert!(mac(&with_text("alt-shift-2", "€")));
        assert!(!mac(&with_text("cmd-v", "v")), "Command is a chord");
        assert!(!mac(&with_text("ctrl-alt-b", "∫")), "Control is a chord");
        // With Option as Meta (the default) Option+B is a chord.
        assert!(!judged_on(HostOs::MacOs, InputOptions::default())(&with_text("alt-b", "∫")));
    }

    #[test]
    fn only_keys_that_type_text_go_from_the_chrome_to_the_terminal() {
        let judge = judged_on(HostOs::Windows, InputOptions::default());
        let types = |keys: &'static str| judge(&Keystroke::parse(keys).expect("a keystroke"));

        // Printable keys, alone or with Shift.
        for keys in ["a", "z", "7", "/", "-", "shift-a", "shift-1", "é"] {
            assert!(types(keys), "{keys} types text");
        }
        // Chords: never. `Ctrl+C` on a focused header must not interrupt the shell.
        for keys in ["ctrl-c", "ctrl-d", "alt-b", "cmd-v", "ctrl-shift-c", "ctrl-alt-q", "fn-a"] {
            assert!(!types(keys), "{keys} is a chord");
        }
        // Keys that type nothing.
        let silent = [
            "backspace",
            "delete",
            "up",
            "down",
            "left",
            "right",
            "home",
            "end",
            "pageup",
            "pagedown",
            "escape",
            "f1",
            "f6",
            "f12",
            "insert",
        ];
        for keys in silent {
            assert!(!types(keys), "{keys} types nothing");
        }
        // Enter, Tab and Space are the chrome's own, with or without Shift.
        for keys in
            ["enter", "shift-enter", "ctrl-enter", "tab", "shift-tab", "space", "shift-space"]
        {
            assert!(!types(keys), "{keys} is not forwarded");
        }

        // The platform's text for the key decides, when the event carries it: a control
        // character is not text, whatever the key is called.
        assert!(!judge(&with_text("x", "\u{3}")));
        assert!(judge(&with_text("x", "ß")));

        // A chord stays a chord when the platform reports text for it, unless the text is
        // the work of AltGr or a composing Option
        // (`altgr_and_option_text_types_from_the_chrome`).
        for (keys, text) in [("alt-b", "∫"), ("cmd-v", "v"), ("ctrl-c", "c"), ("ctrl-q", "q")] {
            assert!(!judge(&with_text(keys, text)), "{keys} with the text {text:?}");
        }
    }

    #[test]
    fn actions_on_a_cut_command_are_dropped_when_they_arrive() {
        let whole = block();
        for action in BlockAction::ALL {
            let expected = action != BlockAction::ToggleCollapse;
            assert_eq!(forwards(action, Some(&whole)), expected, "{action:?}");
        }

        // The model had to cut the command text: what is left is not the command that ran.
        let mut cut = block();
        cut.truncated.command = true;
        assert!(!forwards(BlockAction::CopyCommand, Some(&cut)));
        assert!(!forwards(BlockAction::Rerun, Some(&cut)));
        // What does not need the command text still goes out.
        for action in [BlockAction::CopyOutput, BlockAction::Bookmark, BlockAction::Export] {
            assert!(forwards(action, Some(&cut)), "{action:?}");
        }
        // A working directory that was dropped takes nothing away.
        let mut no_cwd = block();
        no_cwd.truncated.cwd = true;
        assert!(forwards(BlockAction::Rerun, Some(&no_cwd)));

        // A block that is gone gets no action at all.
        for action in BlockAction::ALL {
            assert!(!forwards(action, None), "{action:?}");
        }
    }
}
