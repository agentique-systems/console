//! [`SessionView`]: the state of one pane that shows a session, and what the owner and the
//! user do to it. What a frame draws is built in `frame.rs`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_domain::{BlockId, DocumentId, ExecEnv};
use console_protocol::pb;
use console_render::LayoutKey;
use console_render::document::{DeltaOutcome, DocumentView};
use gpui::{
    App, Context, Div, ElementId, EntityId, FocusHandle, Focusable, Font, IntoElement, KeyBinding,
    Pixels, Render, Role, ScrollEvent, Stateful, Subscription, Task, Window, actions, div,
    prelude::*,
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
    InputRequest, KEY_CONTEXT as TERMINAL_CONTEXT, PasteRisk, TerminalInput, TerminalInputHandler,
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
/// | Shift+PageUp, Shift+PageDown, Shift+Home, Shift+End | anywhere in the view, not on the alt screen | scroll a page, to the top, to the bottom |
/// | F6 | anywhere in the view, not on the alt screen | focus the first block header |
/// | PageUp, PageDown, Home, End | focus on a header, an action or a control | scroll |
/// | Tab, Shift+Tab | focus on a header, an action or a control | next, previous stop |
/// | Escape | focus on a header, an action or a control | focus the terminal |
///
/// With the focus in the terminal, plain PageUp, PageDown, Home, End, Tab and Escape are
/// the session's: shells and full-screen programs use every one of them. On the alt screen
/// nothing is bound.
#[must_use]
pub fn default_key_bindings() -> Vec<KeyBinding> {
    let scrolling = format!("{KEY_CONTEXT} && !{ALT_SCREEN_CONTEXT}");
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
    pending_paste: RefCell<Option<PendingPaste>>,
    sent: Cell<u64>,
    resizes: Cell<u64>,
    input_bytes: Cell<u64>,
    bells: Cell<u64>,
}

impl Shared {
    /// Hands one request to the transport.
    pub(super) fn send(&self, request: SessionRequest) {
        self.sent.set(self.sent.get() + 1);
        match &request {
            SessionRequest::Resize { .. } => self.resizes.set(self.resizes.get() + 1),
            SessionRequest::Input(bytes) => {
                self.input_bytes.set(self.input_bytes.get() + bytes.len() as u64);
            }
            SessionRequest::Document(_) | SessionRequest::Action { .. } => {}
        }
        self.transport.borrow_mut().send(request);
    }

    /// Takes a request of the input element. Returns true when the view has to be drawn
    /// again.
    fn on_input(&self, request: InputRequest) -> bool {
        match request {
            InputRequest::Send(bytes) => {
                self.send(SessionRequest::Input(bytes));
                false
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
    pub(super) premeasure: Vec<BlockId>,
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
    pub(super) stats: SessionViewStats,
    _subscriptions: [Subscription; 4],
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
            pending_paste: RefCell::new(None),
            sent: Cell::new(0),
            resizes: Cell::new(0),
            input_bytes: Cell::new(0),
            bells: Cell::new(0),
        });
        let entity: EntityId = cx.entity_id();
        let mut input = TerminalInput::new(cx, {
            let shared = Rc::clone(&shared);
            move |request, _window, cx| {
                if shared.on_input(request) {
                    cx.notify(entity);
                }
            }
        });
        input.set_identity(terminal_id(document), TERMINAL_LABEL);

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
            premeasure: Vec::new(),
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
            SessionMessage::Modes(modes) => self.input.set_modes(modes),
            SessionMessage::ConnectionReset => {
                self.doc.connection_reset();
                self.snapshot_blocks.clear();
            }
        }
        cx.notify();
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
                let room = self.doc.limits().max_blocks.saturating_sub(self.premeasure.len());
                self.premeasure.extend(self.snapshot_blocks.drain(..).take(room));
                self.snapshot_blocks.clear();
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
                let room = self.doc.limits().max_blocks.saturating_sub(self.premeasure.len());
                self.premeasure.extend(
                    delta
                        .ops
                        .iter()
                        .filter_map(|op| match &op.op {
                            Some(Op::BlockOpened(opened)) => opened.block.as_ref(),
                            Some(Op::BlockChanged(info)) => Some(info),
                            _ => None,
                        })
                        .filter_map(|info| BlockId::from_bytes(&info.block_id).ok())
                        .take(room),
                );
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
            self.input.paste(&pending.text, true, window, cx);
        }
        cx.notify();
    }

    /// Pastes `text` into the session (spec §7.4, §13.2 "Paste"). A paste that needs the
    /// user's answer becomes the [`pending_paste`](Self::pending_paste) and sends nothing.
    pub fn paste(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.paste(text, false, window, cx);
    }

    /// Pastes the text of the platform clipboard, like [`paste`](Self::paste).
    pub fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.paste_clipboard(window, cx);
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
            // A command that was cut is not the command that ran (the header does not offer
            // these; a click that was under way is dropped here).
            BlockAction::CopyCommand | BlockAction::Rerun
                if self.doc.block(block).is_none_or(|view| view.truncated.command) => {}
            action => self.shared.send(SessionRequest::Action { block, action }),
        }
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
fn root_container(document: DocumentId, alt_screen: bool) -> Stateful<Div> {
    let id = root_id(document);
    let selector = id.clone();
    let key_context = if alt_screen {
        format!("{KEY_CONTEXT} {ALT_SCREEN_CONTEXT}")
    } else {
        KEY_CONTEXT.to_owned()
    };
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
        root_container(self.document, self.doc.alt_screen().is_some())
            .track_focus(&self.root_focus)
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
    use gpui::accesskit::{Action, Node};

    use super::*;

    #[test]
    fn the_view_is_a_group_named_as_the_list_of_blocks() {
        let document = DocumentId::new();
        let root = root_container(document, false);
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
}
