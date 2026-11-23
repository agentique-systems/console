//! The input editor (spec §3.3): Console's own editor, where commands are composed for Full-
//! and Prompt-level kernels.
//!
//! [`InputEditor`] is a GPUI entity. Its owner (the notebook pane) places it, gives it the
//! prompt ([`InputEditor::set_prompt`]), and listens to its [`EditorEvent`]s:
//!
//! | Event | The owner |
//! |---|---|
//! | [`EditorEvent::Submit`] | appends a command cell and runs it (queued while one runs, §3.6) |
//! | [`EditorEvent::Interrupt`] | interrupts the running cell, if any (Ctrl+C in an empty editor, §3.5) |
//! | [`EditorEvent::CompletionRequested`] | asks the daemon (`complete`, C-2.1) and passes its `completions` to [`InputEditor::supply_completions`] |
//! | [`EditorEvent::HistoryRequested`] | runs the daemon's `query_history` (C-2.1), adding its workspace and directory filters, and answers with [`InputEditor::supply_history`] |
//! | [`EditorEvent::DraftChanged`] | persists [`InputEditor::text`] as the pane's draft (§3.3), debounced |
//!
//! The editor never talks to the daemon itself, and it never sees a terminal: what it submits
//! is text (spec §3.3, §4.4).
//!
//! # Keys (Windows conventions)
//!
//! Enter submits; Shift+Enter inserts a line break (the kernel's completeness check is P1, so
//! Enter always submits non-blank text). Arrows, Home and End, Control with them for words and
//! the whole text, Shift to select; Backspace and Delete, with Control for words; Ctrl+A,
//! Ctrl+C / Ctrl+Insert, Ctrl+X / Shift+Delete, Ctrl+V / Shift+Insert, Ctrl+Z, Ctrl+Y /
//! Ctrl+Shift+Z. Up on the first row and Down on the last row walk history (most recent first;
//! the draft comes back after the newest entry). Ctrl+R searches history (Ctrl+R again: older,
//! Ctrl+S: newer, Enter or an arrow: take the match into the editor, Escape: back to the
//! draft). Tab asks for completions; with the list open, Up and Down (Shift+Tab, Page Up and
//! Page Down) choose, Tab or Enter take the choice, typing filters, Escape closes. Escape with
//! nothing to close is left to the owner. Bindings are made by [`init`].
//!
//! # Text input
//!
//! Typed text arrives through GPUI's input handler ([`gpui::EntityInputHandler`]), so dead
//! keys, AltGr, and input methods work: the composition is shown underlined at the caret and
//! the candidate window is placed there (spec §8.4, ADR-110). On Windows the editor keeps a
//! hidden system caret at its caret, which the emoji panel and screen magnifiers follow
//! (Spike I gap 7).
//!
//! # Accessibility (spec §8.5)
//!
//! The editor is a multi-line editable text field ([`A11Y_ID`], named [`A11Y_LABEL`], its
//! prompt as the description): UI Automation sees an Edit with the Value and Text patterns,
//! the text, and the selection. The completion list is a list box whose selected option is
//! reported as the active descendant.

mod completion;
mod element;
mod history;
mod model;
#[cfg(test)]
mod tests;

use std::ops::Range;

use gpui::{
    Anchor, App, Bounds, ClipboardItem, Context, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, IntoElement, KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, Render, Rgba, Role, UTF16Selection, Window, actions, anchored, deferred, div,
    point, prelude::*, px,
};

pub use completion::VISIBLE_COMPLETIONS;
pub use history::{HISTORY_PAGE_LEN, HistoryPage, HistoryRequest};
pub use model::MAX_TEXT_BYTES;

use completion::{Answer, CompletionState, kind_label, shown};
use console_domain::completion::{CompletionItem, CompletionRequest, Completions};
use element::{EditorElement, EditorLayout, ShapeInput, find_ignore_case, text_field_a11y};
use history::{HistorySearch, HistoryWalk, WalkStep};
use model::{EditKind, EditorModel, Granularity, range_from_utf16, range_to_utf16, utf8_to_utf16};

/// The key context of the editor; every binding of [`init`] is made in it.
pub const KEY_CONTEXT: &str = "InputEditor";
/// Element id and accessibility id of the editor (UI Automation `AutomationId`).
pub const A11Y_ID: &str = "console.input-editor";
/// Accessible name of the editor.
pub const A11Y_LABEL: &str = "Input editor";
/// Element id and accessibility id of the completion list.
pub const COMPLETIONS_A11Y_ID: &str = "console.input-editor.completions";

actions!(
    input_editor,
    [
        /// Moves the caret one grapheme left, or to the start of the selection.
        MoveLeft,
        /// Moves the caret one grapheme right, or to the end of the selection.
        MoveRight,
        /// Moves the caret one row up; on the first row, shows the previous history entry.
        MoveUp,
        /// Moves the caret one row down; on the last row, shows the next history entry.
        MoveDown,
        /// Moves the caret to the start of the previous word.
        MoveWordLeft,
        /// Moves the caret to the start of the next word.
        MoveWordRight,
        /// Moves the caret to the start of its line.
        MoveLineStart,
        /// Moves the caret to the end of its line.
        MoveLineEnd,
        /// Moves the caret to the start of the text.
        MoveTextStart,
        /// Moves the caret to the end of the text.
        MoveTextEnd,
        /// Extends the selection one grapheme left.
        SelectLeft,
        /// Extends the selection one grapheme right.
        SelectRight,
        /// Extends the selection one row up.
        SelectUp,
        /// Extends the selection one row down.
        SelectDown,
        /// Extends the selection to the start of the previous word.
        SelectWordLeft,
        /// Extends the selection to the start of the next word.
        SelectWordRight,
        /// Extends the selection to the start of the line.
        SelectLineStart,
        /// Extends the selection to the end of the line.
        SelectLineEnd,
        /// Extends the selection to the start of the text.
        SelectTextStart,
        /// Extends the selection to the end of the text.
        SelectTextEnd,
        /// Selects the whole text.
        SelectAll,
        /// Deletes the selection or the grapheme before the caret.
        DeleteBackward,
        /// Deletes the selection or the grapheme after the caret.
        DeleteForward,
        /// Deletes to the start of the previous word.
        DeleteWordBackward,
        /// Deletes to the start of the next word.
        DeleteWordForward,
        /// Copies the selection; in an empty editor, asks to interrupt the running cell.
        Copy,
        /// Cuts the selection.
        Cut,
        /// Pastes the clipboard's text.
        Paste,
        /// Undoes the last edit.
        Undo,
        /// Redoes the last undone edit.
        Redo,
        /// Submits the text, or takes the chosen completion or history match.
        Submit,
        /// Inserts a line break.
        InsertNewline,
        /// Asks for completions, or takes the chosen one.
        Complete,
        /// Chooses the previous completion.
        CompletePrevious,
        /// Closes the completion list or the history search, or collapses the selection.
        Cancel,
        /// Chooses a completion a page up.
        PageUp,
        /// Chooses a completion a page down.
        PageDown,
        /// Starts a history search, or shows the next older match.
        SearchHistory,
        /// Shows the next newer match of the history search.
        SearchHistoryForward,
    ]
);

/// Binds the editor's keys (Windows conventions, see the module documentation). Call once at
/// start-up.
pub fn init(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("left", MoveLeft, context),
        KeyBinding::new("right", MoveRight, context),
        KeyBinding::new("up", MoveUp, context),
        KeyBinding::new("down", MoveDown, context),
        KeyBinding::new("ctrl-left", MoveWordLeft, context),
        KeyBinding::new("ctrl-right", MoveWordRight, context),
        KeyBinding::new("home", MoveLineStart, context),
        KeyBinding::new("end", MoveLineEnd, context),
        KeyBinding::new("ctrl-home", MoveTextStart, context),
        KeyBinding::new("ctrl-end", MoveTextEnd, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("shift-up", SelectUp, context),
        KeyBinding::new("shift-down", SelectDown, context),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, context),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, context),
        KeyBinding::new("shift-home", SelectLineStart, context),
        KeyBinding::new("shift-end", SelectLineEnd, context),
        KeyBinding::new("ctrl-shift-home", SelectTextStart, context),
        KeyBinding::new("ctrl-shift-end", SelectTextEnd, context),
        KeyBinding::new("ctrl-a", SelectAll, context),
        KeyBinding::new("backspace", DeleteBackward, context),
        KeyBinding::new("shift-backspace", DeleteBackward, context),
        KeyBinding::new("delete", DeleteForward, context),
        KeyBinding::new("ctrl-backspace", DeleteWordBackward, context),
        KeyBinding::new("ctrl-delete", DeleteWordForward, context),
        KeyBinding::new("ctrl-c", Copy, context),
        KeyBinding::new("ctrl-insert", Copy, context),
        KeyBinding::new("ctrl-x", Cut, context),
        KeyBinding::new("shift-delete", Cut, context),
        KeyBinding::new("ctrl-v", Paste, context),
        KeyBinding::new("shift-insert", Paste, context),
        KeyBinding::new("ctrl-z", Undo, context),
        KeyBinding::new("ctrl-y", Redo, context),
        KeyBinding::new("ctrl-shift-z", Redo, context),
        KeyBinding::new("enter", Submit, context),
        KeyBinding::new("shift-enter", InsertNewline, context),
        KeyBinding::new("tab", Complete, context),
        KeyBinding::new("shift-tab", CompletePrevious, context),
        KeyBinding::new("escape", Cancel, context),
        KeyBinding::new("pageup", PageUp, context),
        KeyBinding::new("pagedown", PageDown, context),
        KeyBinding::new("ctrl-r", SearchHistory, context),
        KeyBinding::new("ctrl-s", SearchHistoryForward, context),
    ]);
}

/// What the editor shows before the text (spec §3.3 "Prompt line"): the kernel and the current
/// directory, as `kernel cwd > `.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Prompt {
    /// A short name of the kernel ("pwsh", "bash", "cmd").
    pub kernel: String,
    /// The kernel's current directory.
    pub cwd: String,
}

impl Prompt {
    /// The prompt as shown, without control characters.
    #[must_use]
    pub fn text(&self) -> String {
        let parts: Vec<&str> = [self.kernel.as_str(), self.cwd.as_str()]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        let text =
            if parts.is_empty() { "> ".to_owned() } else { format!("{} > ", parts.join(" ")) };
        text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
    }
}

/// The editor's colours.
#[derive(Debug, Clone, PartialEq)]
pub struct EditorTheme {
    /// Behind the editor.
    pub background: Rgba,
    /// The text.
    pub text: Rgba,
    /// The prompt.
    pub prompt: Rgba,
    /// Secondary text in the completion list (kind, description, count).
    pub muted: Rgba,
    /// The caret.
    pub caret: Rgba,
    /// Behind selected text.
    pub selection: Rgba,
    /// Behind the part of a history match that matches the search.
    pub match_highlight: Rgba,
    /// The prompt of a search without a match.
    pub failed: Rgba,
    /// Behind the completion list.
    pub popup_background: Rgba,
    /// Around the completion list.
    pub popup_border: Rgba,
    /// Behind the chosen completion.
    pub popup_selected: Rgba,
}

/// An opaque colour from `0xRRGGBB`, or with alpha from `0xRRGGBBAA`.
const fn hex(value: u32, alpha: f32) -> Rgba {
    Rgba {
        r: ((value >> 16) & 0xff) as f32 / 255.,
        g: ((value >> 8) & 0xff) as f32 / 255.,
        b: (value & 0xff) as f32 / 255.,
        a: alpha,
    }
}

impl Default for EditorTheme {
    /// The dark palette of the application shell.
    fn default() -> Self {
        Self {
            background: hex(0x1e1e2e, 1.),
            text: hex(0xcdd6f4, 1.),
            prompt: hex(0x89b4fa, 1.),
            muted: hex(0xa6adc8, 1.),
            caret: hex(0xf5e0dc, 1.),
            selection: hex(0x585b70, 0.8),
            match_highlight: hex(0x6c5a2a, 1.),
            failed: hex(0xf38ba8, 1.),
            popup_background: hex(0x181825, 1.),
            popup_border: hex(0x45475a, 1.),
            popup_selected: hex(0x313244, 1.),
        }
    }
}

/// What the editor tells its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    /// Run this text (Enter). The editor is empty afterwards; an owner that cannot take the
    /// text gives it back with [`InputEditor::set_text`].
    Submit(String),
    /// Ctrl+C in an empty editor: interrupt the running cell, if there is one (spec §3.5).
    Interrupt,
    /// Tab: complete the text around the caret (C-2.1 `complete`); answer with
    /// [`InputEditor::supply_completions`] and this `id`.
    CompletionRequested {
        /// Identifies the request.
        id: u64,
        /// The text before and after the caret.
        request: CompletionRequest,
    },
    /// History is needed: answer with [`InputEditor::supply_history`].
    HistoryRequested(HistoryRequest),
    /// The text changed; [`InputEditor::text`] is the pane's draft (spec §3.3).
    DraftChanged,
}

/// The input editor (spec §3.3). See the module documentation.
pub struct InputEditor {
    focus: FocusHandle,
    model: EditorModel,
    prompt: Prompt,
    theme: EditorTheme,
    walk: HistoryWalk,
    search: Option<HistorySearch>,
    /// The input method's composition while a search query is typed.
    search_marked: Option<String>,
    completion: CompletionState,
    next_request: u64,
    /// Counts changes of the shown text; a layout is used only for the text it was made for.
    revision: u64,
    /// The layout of the last frame.
    layout: Option<EditorLayout>,
    /// The horizontal position kept across consecutive Up and Down presses.
    goal_x: Option<Pixels>,
    /// A left-button drag selects.
    mouse_selecting: bool,
    /// The text is one row that scrolls sideways, never wrapped ([`InputEditor::set_single_line`]).
    single_line: bool,
}

impl EventEmitter<EditorEvent> for InputEditor {}

impl Focusable for InputEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl InputEditor {
    /// An empty editor with the default prompt and theme.
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            model: EditorModel::new(),
            prompt: Prompt::default(),
            theme: EditorTheme::default(),
            walk: HistoryWalk::default(),
            search: None,
            search_marked: None,
            completion: CompletionState::default(),
            next_request: 0,
            revision: 0,
            layout: None,
            goal_x: None,
            mouse_selecting: false,
            single_line: false,
        }
    }

    /// The text (the pane's draft).
    #[must_use]
    pub fn text(&self) -> &str {
        self.model.text()
    }

    /// The selection, as a byte range of [`text`](Self::text); empty at the caret.
    #[must_use]
    pub fn selection(&self) -> Range<usize> {
        self.model.selection()
    }

    /// The caret, as a byte offset into [`text`](Self::text).
    #[must_use]
    pub fn caret(&self) -> usize {
        self.model.head()
    }

    /// The input method's composition (part of [`text`](Self::text) while it lasts), or the
    /// search's while a history search is on.
    #[must_use]
    pub fn composition(&self) -> Option<&str> {
        match &self.search {
            Some(_) => self.search_marked.as_deref(),
            None => self.model.marked().map(|range| &self.model.text()[range]),
        }
    }

    /// Inserts `text` at the caret, over the selection, as a paste does (a dropped file's path,
    /// spec §13.4): one undo step, carriage returns as line feeds, other control characters
    /// but tab removed.
    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = clean_paste(text);
        if text.is_empty() {
            return;
        }
        self.model.insert(&text, EditKind::Other);
        self.changed(window, cx);
    }

    /// Replaces the text, with the caret at its end (a restored draft, a text the owner could
    /// not run). Emits no [`EditorEvent::DraftChanged`].
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.walk.end();
        self.search = None;
        self.completion.close();
        self.model.set_text(text);
        self.revision += 1;
        cx.notify();
    }

    /// The prompt.
    #[must_use]
    pub fn prompt(&self) -> &Prompt {
        &self.prompt
    }

    /// Sets the prompt (the kernel or its current directory changed).
    pub fn set_prompt(&mut self, prompt: Prompt, cx: &mut Context<Self>) {
        if self.prompt != prompt {
            self.prompt = prompt;
            self.revision += 1;
            cx.notify();
        }
    }

    /// Where the last frame painted the prompt and the text, in window coordinates: inside the
    /// editor for a single-line editor, however long its text; `None` before the first frame.
    #[must_use]
    pub fn painted_text_bounds(&self) -> Option<Bounds<Pixels>> {
        self.layout.as_ref().map(|layout| layout.painted)
    }

    /// Shows the text on one row, after the prompt, that scrolls sideways to keep the caret in
    /// view instead of wrapping: a field in a bar that may be narrow (the find bar).
    pub fn set_single_line(&mut self, cx: &mut Context<Self>) {
        if !self.single_line {
            self.single_line = true;
            self.revision += 1;
            cx.notify();
        }
    }

    /// Sets the colours.
    pub fn set_theme(&mut self, theme: EditorTheme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    /// True while the completion list is shown.
    #[must_use]
    pub fn is_completing(&self) -> bool {
        self.completion.is_open()
    }

    /// The completion list as shown: the rows, and which one is chosen.
    #[must_use]
    pub fn completion_rows(&self) -> Option<(Vec<CompletionItem>, Option<usize>)> {
        let (rows, selected, _, _) = self.completion.rows()?;
        Some((rows.into_iter().cloned().collect(), selected))
    }

    /// The history search's text, while a search is on.
    #[must_use]
    pub fn search_query(&self) -> Option<&str> {
        self.search.as_ref().map(HistorySearch::query)
    }

    /// The history match shown, while a search is on.
    #[must_use]
    pub fn search_match(&self) -> Option<&str> {
        self.search.as_ref().and_then(HistorySearch::current)
    }

    /// The answer to [`EditorEvent::CompletionRequested`]. An answer to an older request, or
    /// one that no longer fits the text, is ignored. One item is applied at once; several open
    /// the list at the caret.
    pub fn supply_completions(
        &mut self,
        id: u64,
        answer: Completions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model.marked().is_some() {
            // An input method is composing: the answer would replace text under it.
            self.completion.close();
            return;
        }
        let caret = self.model.head();
        match self.completion.supply(id, answer, self.model.text(), caret) {
            Answer::Apply { range, text } => {
                self.model.replace(range, &text, EditKind::Other);
                self.changed(window, cx);
            }
            Answer::Open | Answer::Empty => cx.notify(),
            Answer::Ignored => {}
        }
    }

    /// The answer to [`EditorEvent::HistoryRequested`]. An answer to a request that is no
    /// longer current is ignored.
    pub fn supply_history(
        &mut self,
        id: u64,
        page: HistoryPage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = &mut self.next_request;
        let mut next_id = || {
            *next += 1;
            *next
        };
        if let Some(search) = self.search.as_mut() {
            let (applied, more) = search.supply(id, page, &mut next_id);
            if let Some(request) = more {
                cx.emit(EditorEvent::HistoryRequested(request));
            }
            if applied {
                self.revision += 1;
                cx.notify();
            }
            return;
        }
        if let Some(step) = self.walk.supply(id, page, &mut next_id) {
            self.apply_walk(step, window, cx);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Internals

    fn next_id(&mut self) -> u64 {
        self.next_request += 1;
        self.next_request
    }

    /// The user edited the text: a history walk ends.
    fn changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.walk.end();
        self.edited(window, cx);
    }

    /// The text changed (also by a history walk).
    fn edited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.revision += 1;
        self.goal_x = None;
        self.completion.text_changed(self.model.text(), self.model.head());
        window.notify_text_input_changed(&self.focus);
        cx.emit(EditorEvent::DraftChanged);
        cx.notify();
    }

    /// The caret or the selection moved by a movement key: the completion list closes.
    fn moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.completion.close();
        self.own_primary(cx);
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    /// Linux: a selection becomes PRIMARY, as in every X11 and Wayland application (spec §8.4:
    /// "on Linux both CLIPBOARD and PRIMARY"); moving the caret keeps the last one. Elsewhere
    /// nothing.
    fn own_primary(&self, cx: &mut Context<Self>) {
        #[cfg(target_os = "linux")]
        {
            let selected = self.model.selected_text();
            if !selected.is_empty() {
                cx.write_to_primary(ClipboardItem::new_string(selected.to_owned()));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = cx;
    }

    /// Linux: a middle click pastes PRIMARY where it is clicked (spec §8.4: "middle-click paste
    /// from PRIMARY on by default on Linux"). Elsewhere nothing.
    fn paste_primary(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(target_os = "linux")]
        {
            // Where the click is, in the text shown now: during a history search that is the
            // entry the search shows, which finishing the search accepts as the text (so the
            // offset is taken from the layout before, and fitted to the text after).
            let offset = self
                .current_layout()
                .map(|layout| layout.offset_at(event.position - layout.bounds.origin));
            window.focus(&self.focus, cx);
            self.finish_search(true, window, cx);
            let Some(text) = cx.read_from_primary().and_then(|item| item.text()) else {
                return;
            };
            let text = clean_paste(&text);
            if text.is_empty() {
                return;
            }
            if let Some(offset) = offset {
                let offset = self.model.grapheme_floor(offset);
                self.model.move_to(offset, false);
            }
            self.model.insert(&text, EditKind::Other);
            self.changed(window, cx);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (event, window, cx);
    }

    /// A layout that shows the current text, if the last frame made one.
    fn current_layout(&self) -> Option<&EditorLayout> {
        self.layout.as_ref().filter(|layout| layout.revision == self.revision)
    }

    fn move_caret(
        &mut self,
        offset: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.finish_search(true, window, cx) {
            return;
        }
        self.model.move_to(offset, extend);
        self.goal_x = None;
        self.moved(window, cx);
    }

    fn apply_walk(&mut self, step: WalkStep, window: &mut Window, cx: &mut Context<Self>) {
        match step {
            WalkStep::Show(text) => {
                self.model.set_text(&text);
                self.edited(window, cx);
            }
            WalkStep::Request(request) => cx.emit(EditorEvent::HistoryRequested(request)),
            WalkStep::End => {}
        }
    }

    fn walk_history(&mut self, older: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.completion.close();
        let step = if older {
            let text = self.model.text().to_owned();
            let next = &mut self.next_request;
            self.walk.older(&text, || {
                *next += 1;
                *next
            })
        } else {
            self.walk.newer()
        };
        self.apply_walk(step, window, cx);
    }

    /// Up or Down: one row in the wrapped text; past the first or last row, history (or, when
    /// selecting, the start or end of the text).
    fn vertical(&mut self, up: bool, extend: bool, window: &mut Window, cx: &mut Context<Self>) {
        let head = self.model.head();
        let target = match self.current_layout() {
            Some(layout) => {
                let goal = self.goal_x.or_else(|| layout.position(head).map(|p| p.x));
                goal.map(|goal| (layout.vertical(head, goal, up), Some(goal)))
            }
            None => Some((self.model.vertical_offset(head, up), None)),
        };
        let Some((target, goal)) = target else {
            return;
        };
        match target {
            Some(target) => {
                let target = self.model.grapheme_floor(target);
                self.model.move_to(target, extend);
                self.goal_x = goal;
                self.moved(window, cx);
            }
            None if extend => {
                let end = if up { 0 } else { self.model.text().len() };
                self.model.move_to(end, true);
                self.moved(window, cx);
            }
            None => self.walk_history(up, window, cx),
        }
    }

    fn start_search(&mut self, cx: &mut Context<Self>) {
        self.completion.close();
        self.walk.end();
        let id = self.next_id();
        let (search, request) = HistorySearch::start(id);
        self.search = Some(search);
        self.search_marked = None;
        self.revision += 1;
        cx.emit(EditorEvent::HistoryRequested(request));
        cx.notify();
    }

    /// Ends a history search, taking its match into the editor (`accept`) or going back to the
    /// draft. False when no search was on.
    fn finish_search(&mut self, accept: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(search) = self.search.take() else {
            return false;
        };
        self.search_marked = None;
        self.revision += 1;
        if accept
            && let Some(found) = search.current()
            && found != self.model.text()
        {
            self.model.set_text(found);
            self.changed(window, cx);
        }
        cx.notify();
        true
    }

    fn set_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        let id = self.next_id();
        if let Some(search) = self.search.as_mut() {
            let request = search.set_query(&query, id);
            self.revision += 1;
            cx.emit(EditorEvent::HistoryRequested(request));
            cx.notify();
        }
    }

    fn accept_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let caret = self.model.head();
        if let Some((range, text)) = self.completion.accept(caret) {
            self.model.replace(range, &text, EditKind::Other);
            self.changed(window, cx);
        }
    }

    /// The byte offset under a window position, from the last frame's layout.
    fn offset_at(&self, position: Point<Pixels>) -> Option<usize> {
        let layout = self.current_layout()?;
        let offset = layout.offset_at(position - layout.bounds.origin);
        Some(self.model.grapheme_floor(offset))
    }

    /// What the element shapes this frame.
    fn shape_input(&self, window: &Window) -> ShapeInput {
        let style = window.text_style();
        let theme = &self.theme;
        let (prompt, text, marked, highlight, prompt_color) = match &self.search {
            Some(search) => {
                let label = if search.failed() { "failing search" } else { "search" };
                let marked = self.search_marked.as_deref().unwrap_or("");
                let prompt = format!("{label} '{}{marked}': ", search.query());
                let text = search.current().unwrap_or(self.model.text()).to_owned();
                let highlight =
                    search.current().and_then(|found| find_ignore_case(found, search.query()));
                let color = if search.failed() { theme.failed } else { theme.prompt };
                (prompt, text, None, highlight, color)
            }
            None => (
                self.prompt.text(),
                self.model.text().to_owned(),
                self.model.marked(),
                None,
                theme.prompt,
            ),
        };
        let prompt: String = prompt.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        ShapeInput {
            prompt: prompt.into(),
            text: text.into(),
            marked,
            highlight,
            prompt_color: prompt_color.into(),
            text_color: theme.text.into(),
            highlight_color: theme.match_highlight.into(),
            font: style.font(),
            font_size: style.font_size.to_pixels(window.rem_size()),
            line_height: window.line_height(),
            revision: self.revision,
            single_line: self.single_line,
            scroll_x: self.layout.as_ref().map_or(Pixels::ZERO, |layout| layout.scroll_x),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Actions

    fn move_left(&mut self, _: &MoveLeft, window: &mut Window, cx: &mut Context<Self>) {
        let selection = self.model.selection();
        let target = if selection.is_empty() {
            self.model.previous_grapheme(self.model.head())
        } else {
            selection.start
        };
        self.move_caret(target, false, window, cx);
    }

    fn move_right(&mut self, _: &MoveRight, window: &mut Window, cx: &mut Context<Self>) {
        let selection = self.model.selection();
        let target = if selection.is_empty() {
            self.model.next_grapheme(self.model.head())
        } else {
            selection.end
        };
        self.move_caret(target, false, window, cx);
    }

    fn move_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_open() {
            self.completion.move_selection(-1);
            cx.notify();
        } else if !self.finish_search(true, window, cx) {
            self.vertical(true, false, window, cx);
        }
    }

    fn move_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_open() {
            self.completion.move_selection(1);
            cx.notify();
        } else if !self.finish_search(true, window, cx) {
            self.vertical(false, false, window, cx);
        }
    }

    fn move_word_left(&mut self, _: &MoveWordLeft, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.model.previous_word_start(self.model.head());
        self.move_caret(target, false, window, cx);
    }

    fn move_word_right(&mut self, _: &MoveWordRight, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.model.next_word_start(self.model.head());
        self.move_caret(target, false, window, cx);
    }

    fn move_line_start(&mut self, _: &MoveLineStart, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.model.line_start(self.model.head());
        self.move_caret(target, false, window, cx);
    }

    fn move_line_end(&mut self, _: &MoveLineEnd, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.model.line_end(self.model.head());
        self.move_caret(target, false, window, cx);
    }

    /// Ctrl+Home: to the start of the text; already there, the key goes on to the element
    /// around the editor (a notebook pane goes to the start of its cell).
    fn move_text_start(&mut self, _: &MoveTextStart, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.head() == 0 && self.model.selection().is_empty() {
            cx.propagate();
            return;
        }
        self.move_caret(0, false, window, cx);
    }

    /// Ctrl+End: to the end of the text; already there, the key goes on to the element around
    /// the editor (a notebook pane goes to the end of its cell).
    fn move_text_end(&mut self, _: &MoveTextEnd, window: &mut Window, cx: &mut Context<Self>) {
        let end = self.model.text().len();
        if self.model.head() == end && self.model.selection().is_empty() {
            cx.propagate();
            return;
        }
        self.move_caret(end, false, window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.model.previous_grapheme(self.model.head());
        self.move_caret(target, true, window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.model.next_grapheme(self.model.head());
        self.move_caret(target, true, window, cx);
    }

    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        if !self.finish_search(true, window, cx) {
            self.vertical(true, true, window, cx);
        }
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        if !self.finish_search(true, window, cx) {
            self.vertical(false, true, window, cx);
        }
    }

    fn select_word_left(
        &mut self,
        _: &SelectWordLeft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.model.previous_word_start(self.model.head());
        self.move_caret(target, true, window, cx);
    }

    fn select_word_right(
        &mut self,
        _: &SelectWordRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.model.next_word_start(self.model.head());
        self.move_caret(target, true, window, cx);
    }

    fn select_line_start(
        &mut self,
        _: &SelectLineStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = self.model.line_start(self.model.head());
        self.move_caret(target, true, window, cx);
    }

    fn select_line_end(&mut self, _: &SelectLineEnd, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.model.line_end(self.model.head());
        self.move_caret(target, true, window, cx);
    }

    fn select_text_start(
        &mut self,
        _: &SelectTextStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_caret(0, true, window, cx);
    }

    fn select_text_end(&mut self, _: &SelectTextEnd, window: &mut Window, cx: &mut Context<Self>) {
        let end = self.model.text().len();
        self.move_caret(end, true, window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_search(true, window, cx) {
            return;
        }
        self.model.select_all();
        self.moved(window, cx);
    }

    fn delete_backward(&mut self, _: &DeleteBackward, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = &self.search {
            let mut query = search.query().to_owned();
            if let Some((index, _)) =
                unicode_segmentation::UnicodeSegmentation::grapheme_indices(query.as_str(), true)
                    .next_back()
            {
                query.truncate(index);
                self.set_search_query(query, cx);
            }
            return;
        }
        self.model.delete_backward(Granularity::Grapheme);
        self.changed(window, cx);
    }

    fn delete_forward(&mut self, _: &DeleteForward, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_search(true, window, cx) {
            return;
        }
        self.model.delete_forward(Granularity::Grapheme);
        self.changed(window, cx);
    }

    fn delete_word_backward(
        &mut self,
        _: &DeleteWordBackward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.finish_search(true, window, cx) {
            return;
        }
        self.model.delete_backward(Granularity::Word);
        self.changed(window, cx);
    }

    fn delete_word_forward(
        &mut self,
        _: &DeleteWordForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.finish_search(true, window, cx) {
            return;
        }
        self.model.delete_forward(Granularity::Word);
        self.changed(window, cx);
    }

    fn copy(&mut self, _: &Copy, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_search(false, window, cx) {
            return;
        }
        let selected = self.model.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
        } else if self.model.is_empty() {
            cx.emit(EditorEvent::Interrupt);
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.finish_search(true, window, cx) {
            return;
        }
        let selected = self.model.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
            self.model.insert("", EditKind::Other);
            self.changed(window, cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let text = clean_paste(&text);
        if text.is_empty() {
            return;
        }
        if let Some(search) = &self.search {
            let line: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            let query = format!("{}{line}", search.query());
            self.set_search_query(query, cx);
            return;
        }
        self.model.insert(&text, EditKind::Other);
        self.changed(window, cx);
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if !self.finish_search(false, window, cx) && self.model.undo() {
            self.changed(window, cx);
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if !self.finish_search(false, window, cx) && self.model.redo() {
            self.changed(window, cx);
        }
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_open() {
            self.accept_completion(window, cx);
            return;
        }
        if self.finish_search(true, window, cx) {
            return;
        }
        let text = self.model.text().to_owned();
        if text.trim().is_empty() {
            return;
        }
        self.model.clear();
        self.walk.end();
        self.completion.close();
        self.revision += 1;
        self.goal_x = None;
        window.notify_text_input_changed(&self.focus);
        cx.emit(EditorEvent::Submit(text));
        cx.emit(EditorEvent::DraftChanged);
        cx.notify();
    }

    fn insert_newline(&mut self, _: &InsertNewline, window: &mut Window, cx: &mut Context<Self>) {
        self.completion.close();
        if self.finish_search(true, window, cx) {
            return;
        }
        self.model.insert("\n", EditKind::Other);
        self.changed(window, cx);
    }

    fn complete(&mut self, _: &Complete, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_open() {
            self.accept_completion(window, cx);
            return;
        }
        if self.finish_search(true, window, cx) || self.model.marked().is_some() {
            return;
        }
        let id = self.next_id();
        let request = self.completion.request(id, self.model.text(), self.model.head());
        cx.emit(EditorEvent::CompletionRequested { id, request });
    }

    fn complete_previous(
        &mut self,
        _: &CompletePrevious,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.completion.is_open() {
            self.completion.move_selection(-1);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_open() || self.completion.is_pending() {
            self.completion.close();
            cx.notify();
            return;
        }
        if self.finish_search(false, window, cx) {
            return;
        }
        if !self.model.selection().is_empty() {
            let head = self.model.head();
            self.model.move_to(head, false);
            self.moved(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn page_up(&mut self, _: &PageUp, _window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_open() {
            self.completion.move_page(false);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn page_down(&mut self, _: &PageDown, _window: &mut Window, cx: &mut Context<Self>) {
        if self.completion.is_open() {
            self.completion.move_page(true);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn search_history(&mut self, _: &SearchHistory, _window: &mut Window, cx: &mut Context<Self>) {
        let next = &mut self.next_request;
        match self.search.as_mut() {
            Some(search) => {
                if let Some(request) = search.older(|| {
                    *next += 1;
                    *next
                }) {
                    cx.emit(EditorEvent::HistoryRequested(request));
                }
                self.revision += 1;
                cx.notify();
            }
            None => self.start_search(cx),
        }
    }

    fn search_history_forward(
        &mut self,
        _: &SearchHistoryForward,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.search.as_mut() {
            Some(search) => {
                search.newer();
                self.revision += 1;
                cx.notify();
            }
            None => cx.propagate(),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Mouse

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.finish_search(true, window, cx);
        let Some(offset) = self.offset_at(event.position) else {
            return;
        };
        match event.click_count {
            2 => {
                let word = self.model.word_at(offset);
                self.model.select(word, false);
            }
            3.. => {
                let line = self.model.line_start(offset)..self.model.line_end(offset);
                self.model.select(line, false);
            }
            _ => self.model.move_to(offset, event.modifiers.shift),
        }
        self.mouse_selecting = true;
        self.goal_x = None;
        self.moved(window, cx);
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.mouse_selecting {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.mouse_selecting = false;
            return;
        }
        if let Some(offset) = self.offset_at(event.position)
            && offset != self.model.head()
        {
            self.model.move_to(offset, true);
            window.notify_text_selection_changed(&self.focus);
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.mouse_selecting) {
            // The end of a selection made with the mouse.
            self.own_primary(cx);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Rendering

    fn completion_popup(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (rows, selected, count, truncated) = self.completion.rows()?;
        let layout = self.current_layout()?;
        let caret = layout.caret_bounds(self.model.head())?;
        let top = self.completion.top();
        let theme = self.theme.clone();
        let shown_rows = rows.len();
        let items: Vec<CompletionItem> = rows.into_iter().cloned().collect();
        let list = div()
            .id(COMPLETIONS_A11Y_ID)
            .role(Role::ListBox)
            .accessibility_id(COMPLETIONS_A11Y_ID)
            .aria_label("Completions")
            .flex()
            .flex_col()
            .min_w(px(240.))
            .max_w(px(640.))
            .py(px(2.))
            .bg(theme.popup_background)
            .border_1()
            .border_color(theme.popup_border)
            .rounded(px(4.))
            .text_color(theme.text)
            .children(items.into_iter().enumerate().map(|(row, item)| {
                let chosen = selected == Some(row);
                let kind = kind_label(&item);
                let description = item.description.clone().unwrap_or_default();
                let mut label = shown(&item).to_owned();
                for extra in [kind, description.as_str()] {
                    if !extra.is_empty() {
                        label.push_str(", ");
                        label.push_str(extra);
                    }
                }
                div()
                    .id(("console.input-editor.completion", row))
                    .role(Role::ListBoxOption)
                    .aria_label(label)
                    .aria_selected(chosen)
                    .aria_position_in_set(top + row + 1)
                    .aria_size_of_set(count)
                    .when(chosen, |el| el.bg(theme.popup_selected).aria_active_descendant())
                    .flex()
                    .flex_row()
                    .gap(px(12.))
                    .px(px(8.))
                    .child(div().flex_none().child(shown(&item).to_owned()))
                    .when(!kind.is_empty(), |el| {
                        el.child(div().flex_none().text_color(theme.muted).child(kind))
                    })
                    .when(!description.is_empty(), |el| {
                        el.child(div().text_color(theme.muted).truncate().child(description))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            this.completion.select_row(top + row);
                            this.accept_completion(window, cx);
                            cx.stop_propagation();
                        }),
                    )
            }))
            .when(count > shown_rows || truncated, |list| {
                let position = selected.map_or(0, |row| top + row + 1);
                let more = if truncated { "+ (type more to narrow)" } else { "" };
                list.child(
                    div()
                        .px(px(8.))
                        .text_color(theme.muted)
                        .child(format!("{position} of {count}{more}")),
                )
            });
        let at = caret.origin - point(px(0.), px(2.));
        Some(
            deferred(
                anchored()
                    .position(at)
                    .anchor(Anchor::BottomLeft)
                    .snap_to_window_with_margin(px(8.))
                    .child(list),
            )
            .with_priority(1),
        )
    }
}

/// Pasted text with line breaks as `\n` and without control characters other than line
/// breaks and tabs.
fn clean_paste(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

impl Render for InputEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let text = self.model.text().to_owned();
        let (anchor, head) = (self.model.anchor(), self.model.head());
        let popup = self.completion_popup(cx);
        div()
            .id(A11Y_ID)
            .role(Role::MultilineTextInput)
            .accessibility_id(A11Y_ID)
            .aria_label(A11Y_LABEL)
            .aria_description(self.prompt.text())
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::move_left))
            .on_action(cx.listener(Self::move_right))
            .on_action(cx.listener(Self::move_up))
            .on_action(cx.listener(Self::move_down))
            .on_action(cx.listener(Self::move_word_left))
            .on_action(cx.listener(Self::move_word_right))
            .on_action(cx.listener(Self::move_line_start))
            .on_action(cx.listener(Self::move_line_end))
            .on_action(cx.listener(Self::move_text_start))
            .on_action(cx.listener(Self::move_text_end))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_line_start))
            .on_action(cx.listener(Self::select_line_end))
            .on_action(cx.listener(Self::select_text_start))
            .on_action(cx.listener(Self::select_text_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::delete_backward))
            .on_action(cx.listener(Self::delete_forward))
            .on_action(cx.listener(Self::delete_word_backward))
            .on_action(cx.listener(Self::delete_word_forward))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::insert_newline))
            .on_action(cx.listener(Self::complete))
            .on_action(cx.listener(Self::complete_previous))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::search_history))
            .on_action(cx.listener(Self::search_history_forward))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            // A drag that ends outside the editor ends its selection too.
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::paste_primary))
            .a11y_synthetic_children(move |builder| text_field_a11y(builder, &text, anchor, head))
            .w_full()
            .px(px(8.))
            .py(px(6.))
            .bg(self.theme.background)
            .text_color(self.theme.text)
            .child(EditorElement { editor: cx.entity() })
            .children(popup)
    }
}

impl EntityInputHandler for InputEditor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let text = self.model.text();
        let range = range_from_utf16(text, &range_utf16);
        adjusted_range.replace(range_to_utf16(text, &range));
        Some(text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let text = self.model.text();
        Some(UTF16Selection {
            range: range_to_utf16(text, &self.model.selection()),
            reversed: self.model.is_reversed(),
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.search.is_some() {
            return None;
        }
        self.model.marked().map(|range| range_to_utf16(self.model.text(), &range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.search_marked = None;
        } else {
            self.model.unmark();
        }
        self.revision += 1;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Keys the editor does not bind (Ctrl+B, an Escape it passed on) still produce their
        // control character through the platform: never text.
        let typed: String = text.chars().filter(|c| !c.is_control()).collect();
        if let Some(search) = &self.search {
            self.search_marked = None;
            if !typed.is_empty() {
                let query = format!("{}{typed}", search.query());
                self.set_search_query(query, cx);
            }
            cx.notify();
            return;
        }
        if typed.is_empty() && self.model.marked().is_none() {
            return;
        }
        let range = range_utf16.map(|range| range_from_utf16(self.model.text(), &range));
        self.model.commit(range, &typed);
        self.changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search.is_some() {
            self.search_marked = (!new_text.is_empty()).then(|| new_text.to_owned());
        } else {
            let range = range_utf16.map(|range| range_from_utf16(self.model.text(), &range));
            let selected = new_selected_range_utf16.map(|range| range_from_utf16(new_text, &range));
            self.model.set_marked(range, new_text, selected);
            self.completion.text_changed(self.model.text(), self.model.head());
            window.notify_text_input_changed(&self.focus);
        }
        self.revision += 1;
        // The candidate window follows the composition.
        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        if self.search.is_some() {
            return Some(layout.prompt_end());
        }
        let range = range_from_utf16(self.model.text(), &range_utf16);
        layout.range_bounds(range)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.offset_at(point)?;
        Some(utf8_to_utf16(self.model.text(), offset))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_from_utf16(self.model.text(), &range_utf16);
        self.model.select(range, false);
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.model.text().encode_utf16().count())
    }
}
