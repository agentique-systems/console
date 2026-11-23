//! Several windows of one GUI (spec §2.2 "one process, many windows", §4.6, §7.6, §10.4,
//! F-032, Scenario K), without GPUI.
//!
//! Each window is its own client of the daemon, with its own connection: the daemon serializes
//! the input of all of them per kernel session and keeps the terminal size of the client that
//! typed last (spec §4.6, §7.6). What this module keeps is the window's side of that:
//!
//! * [`WindowSet`]: which windows are open, each with its own selection of views
//!   ([`Selection`]) and its bounds on the screen. Which windows show which views is the GUI's
//!   own cache state (spec §10.4), never the daemon's (spec §2.2). The set is written to the
//!   window cache with the workbench ([`super::cache`]) and the windows come back on the next
//!   start ([`to_restore`]): a window closed while others stay open leaves the set; the last
//!   window closed, or the application quit, keeps it. At most [`MAX_WINDOWS`] are open.
//! * [`SizeClaim`]: a window becomes the size authority of a kernel session on its first
//!   keystroke into the live cell after the cell or the window got the focus, not on the focus
//!   alone (spec §7.6 "the most recently focused client that sent keyboard input").
//! * [`Typing`]: the indicator "another window is typing" of a pane (spec §4.6): shown while
//!   the last typing the daemon accepted for the pane's kernel session came from another client
//!   and is less than 10 s old (plus 2 s: the daemon reports steady typing that often;
//!   [`LastInput::indicator_ends`]), and announced when it appears, at most once in
//!   [`TYPING_ANNOUNCE_GAP`].

use console_domain::ids::{KernelSessionId, PaneId, ViewId, WorkspaceId};
use console_domain::input::{InputEvent, KeyAction};
use console_domain::time::Timestamp;
use console_protocol::client::LastInput;

use super::model::Selection;
use crate::daemon::WorkbenchState;

/// The most windows a GUI has open at once *(tunable)*; also the most the cache keeps.
pub const MAX_WINDOWS: usize = 16;

/// The smallest and largest window extent the cache takes back, in logical pixels: anything
/// else is not a window a person left there.
const EXTENT: (f32, f32) = (64., 100_000.);

/// How a window was shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowState {
    /// At its bounds.
    #[default]
    Windowed,
    /// Maximized; its bounds are where it goes when restored.
    Maximized,
    /// Full screen; its bounds are where it goes when restored.
    Fullscreen,
}

/// Where a window was on the screen: its bounds when windowed, in logical pixels, and how it
/// was shown.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SavedBounds {
    /// The left edge.
    pub x: f32,
    /// The top edge.
    pub y: f32,
    /// The width.
    pub width: f32,
    /// The height.
    pub height: f32,
    /// Windowed, maximized, or full screen.
    pub state: WindowState,
}

impl SavedBounds {
    /// Whether these are bounds a window can be opened at: finite, and of a sensible size.
    #[must_use]
    pub fn is_sane(&self) -> bool {
        let finite = [self.x, self.y, self.width, self.height].iter().all(|v| v.is_finite());
        let extent = |v: f32| (EXTENT.0..=EXTENT.1).contains(&v);
        finite
            && extent(self.width)
            && extent(self.height)
            && self.x.abs() <= EXTENT.1
            && self.y.abs() <= EXTENT.1
    }
}

/// A display's bounds in logical pixels: left, top, width, height.
pub type DisplayArea = (f32, f32, f32, f32);

/// Where a window the cache kept at `saved` opens on the displays there are now (spec §10.4):
/// on the display it overlaps most, no larger than that display and moved wholly onto it, so
/// that a window never comes back off the screen or larger than it. `None` when the bounds are
/// not sane or overlap no display (one unplugged since): the window opens where a new one does.
#[must_use]
pub fn placed(saved: SavedBounds, displays: &[DisplayArea]) -> Option<SavedBounds> {
    if !saved.is_sane() {
        return None;
    }
    let overlap = |&(x, y, width, height): &DisplayArea| {
        let across = (saved.x + saved.width).min(x + width) - saved.x.max(x);
        let down = (saved.y + saved.height).min(y + height) - saved.y.max(y);
        across.max(0.) * down.max(0.)
    };
    let (x, y, width, height) = displays
        .iter()
        .copied()
        .filter(|display| display.2 > 0. && display.3 > 0. && overlap(display) > 0.)
        .max_by(|a, b| overlap(a).total_cmp(&overlap(b)))?;
    let fit_width = saved.width.min(width);
    let fit_height = saved.height.min(height);
    // Within the display: never past its far edge, then never before its near one.
    Some(SavedBounds {
        x: saved.x.min(x + width - fit_width).max(x),
        y: saved.y.min(y + height - fit_height).max(y),
        width: fit_width,
        height: fit_height,
        state: saved.state,
    })
}

/// One window as the set keeps it: what it shows, and where it is.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SavedWindow {
    /// Its view, the focused and maximized pane of each view, the collapsed workspaces.
    pub selection: Selection,
    /// Its bounds; `None`: where a new window opens.
    pub bounds: Option<SavedBounds>,
}

/// A window's key in the set: unique for the life of the process.
pub type WindowKey = u64;

/// One window of the set.
#[derive(Debug, Clone)]
struct Entry {
    key: WindowKey,
    /// Its number among the open windows, from 1: its title says it (`Console (2)`).
    number: usize,
    window: SavedWindow,
    /// Still open. A window that closed stays in the set (`false`) only while the application
    /// quits or when it was the last one.
    open: bool,
}

/// The windows of the GUI; see the module documentation.
#[derive(Debug, Default)]
pub struct WindowSet {
    entries: Vec<Entry>,
    next: WindowKey,
    quitting: bool,
    /// The window that was active last: it shows a runbook another program opens.
    last_active: Option<WindowKey>,
}

impl WindowSet {
    /// An empty set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether another window may open ([`MAX_WINDOWS`]).
    #[must_use]
    pub fn can_open(&self) -> bool {
        self.open_count() < MAX_WINDOWS
    }

    /// How many windows are open.
    #[must_use]
    pub fn open_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.open).count()
    }

    /// The number the next window that opens gets: the smallest no open window has, from 1.
    #[must_use]
    pub fn next_number(&self) -> usize {
        (1..)
            .find(|number| !self.entries.iter().any(|e| e.open && e.number == *number))
            .unwrap_or(1)
    }

    /// The number of the open window `key` ([`Self::next_number`] when it opened).
    #[must_use]
    pub fn number(&self, key: WindowKey) -> Option<usize> {
        self.entries.iter().find(|entry| entry.key == key && entry.open).map(|entry| entry.number)
    }

    /// A window opens with `window`; its key. It gets [`Self::next_number`]. When no window is
    /// open, what the set kept of the windows before (the last one, or those of a quit) is a
    /// past start's and is dropped.
    pub fn opened(&mut self, window: SavedWindow) -> WindowKey {
        if self.open_count() == 0 {
            self.entries.clear();
            self.quitting = false;
        }
        let number = self.next_number();
        self.next += 1;
        let key = self.next;
        self.entries.push(Entry { key, number, window, open: true });
        if self.last_active.is_none_or(|active| !self.is_open(active)) {
            self.last_active = Some(key);
        }
        key
    }

    /// Whether the window `key` is open.
    #[must_use]
    pub fn is_open(&self, key: WindowKey) -> bool {
        self.entries.iter().any(|entry| entry.key == key && entry.open)
    }

    /// What the set keeps of window `key` now.
    #[must_use]
    pub fn get(&self, key: WindowKey) -> Option<&SavedWindow> {
        self.entries.iter().find(|entry| entry.key == key).map(|entry| &entry.window)
    }

    /// Changes what the set keeps of window `key`.
    pub fn update(&mut self, key: WindowKey, change: impl FnOnce(&mut SavedWindow)) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key && entry.open) {
            change(&mut entry.window);
        }
    }

    /// The window `key` closed. While the application quits, and when it was the last open
    /// window, the set keeps it (the next start brings it back); otherwise the user closed it
    /// and it leaves the set.
    pub fn closed(&mut self, key: WindowKey) {
        let last = self.open_count() <= 1;
        let keep = self.quitting || last;
        if keep {
            if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
                entry.open = false;
            }
        } else {
            self.entries.retain(|entry| entry.key != key);
        }
        if self.last_active == Some(key) {
            self.last_active = self.entries.iter().find(|entry| entry.open).map(|entry| entry.key);
        }
    }

    /// The application quits: every window closes and the set keeps them all.
    pub fn quit(&mut self) {
        self.quitting = true;
    }

    /// Whether the application quits.
    #[must_use]
    pub fn quitting(&self) -> bool {
        self.quitting
    }

    /// Window `key` became the active one.
    pub fn activated(&mut self, key: WindowKey) {
        if self.is_open(key) {
            self.last_active = Some(key);
        }
    }

    /// The window that was active last, if it is open.
    #[must_use]
    pub fn last_active(&self) -> Option<WindowKey> {
        self.last_active.filter(|key| self.is_open(*key))
    }

    /// The open windows' keys, in the order they opened.
    #[must_use]
    pub fn open_keys(&self) -> Vec<WindowKey> {
        self.entries.iter().filter(|entry| entry.open).map(|entry| entry.key).collect()
    }

    /// The windows to write to the cache, in the order they opened.
    #[must_use]
    pub fn saved(&self) -> Vec<SavedWindow> {
        self.entries.iter().map(|entry| entry.window.clone()).take(MAX_WINDOWS).collect()
    }
}

/// The windows to open when the GUI starts, from what the cache kept of `windows` and the
/// workbench `state` it kept with them (spec §10.4): those whose shown view is still an open
/// view of `state` (a window that showed no view comes back too), at most [`MAX_WINDOWS`];
/// always at least one.
#[must_use]
pub fn to_restore(state: &WorkbenchState, windows: Vec<SavedWindow>) -> Vec<SavedWindow> {
    let open = |view: ViewId| {
        state.views.iter().any(|candidate| candidate.id == view && candidate.archived_at.is_none())
    };
    let first_bounds = windows.first().and_then(|window| window.bounds);
    let mut kept: Vec<SavedWindow> = windows
        .into_iter()
        .filter(|window| window.selection.active.is_none_or(open))
        .take(MAX_WINDOWS)
        .collect();
    if kept.is_empty() {
        kept.push(SavedWindow { selection: Selection::default(), bounds: first_bounds });
    }
    kept
}

/// The windows as text, the cache's last part: for each window a line `window <x> <y> <width>
/// <height> <windowed|maximized|fullscreen>` (or `window -` without bounds), followed by its
/// selection: `active <view>`, `focus <view> <pane>`, `max <view> <pane>`, `collapsed
/// <workspace>`.
#[must_use]
pub fn windows_text(windows: &[SavedWindow]) -> String {
    let mut text = String::new();
    for window in windows.iter().take(MAX_WINDOWS) {
        match window.bounds {
            Some(bounds) => {
                let state = match bounds.state {
                    WindowState::Windowed => "windowed",
                    WindowState::Maximized => "maximized",
                    WindowState::Fullscreen => "fullscreen",
                };
                text.push_str(&format!(
                    "window {} {} {} {} {state}\n",
                    bounds.x, bounds.y, bounds.width, bounds.height
                ));
            }
            None => text.push_str("window -\n"),
        }
        let selection = &window.selection;
        if let Some(view) = selection.active {
            text.push_str(&format!("active {view}\n"));
        }
        for (view, pane) in &selection.focused {
            text.push_str(&format!("focus {view} {pane}\n"));
        }
        for (view, pane) in &selection.maximized {
            text.push_str(&format!("max {view} {pane}\n"));
        }
        for workspace in &selection.collapsed {
            text.push_str(&format!("collapsed {workspace}\n"));
        }
    }
    text
}

/// Reads [`windows_text`]; lines it does not understand are skipped, and so are windows beyond
/// [`MAX_WINDOWS`]. Selection lines before the first `window` line are one window's without
/// bounds (the cache of a GUI that had one window).
#[must_use]
pub fn parse_windows(text: &str) -> Vec<SavedWindow> {
    let mut windows: Vec<SavedWindow> = Vec::new();
    let mut current: Option<SavedWindow> = None;
    let mut dropped = false;
    for line in text.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        if words.first() == Some(&"window") {
            if let Some(window) = current.take() {
                windows.push(window);
            }
            dropped = windows.len() >= MAX_WINDOWS;
            if !dropped {
                current = Some(SavedWindow {
                    selection: Selection::default(),
                    bounds: bounds(&words[1..]),
                });
            }
            continue;
        }
        if dropped {
            continue;
        }
        let window = current.get_or_insert_with(SavedWindow::default);
        let selection = &mut window.selection;
        match words.as_slice() {
            ["active", view] => selection.active = view.parse::<ViewId>().ok(),
            ["focus", view, pane] => {
                if let (Ok(view), Ok(pane)) = (view.parse::<ViewId>(), pane.parse::<PaneId>()) {
                    selection.focused.insert(view, pane);
                }
            }
            ["max", view, pane] => {
                if let (Ok(view), Ok(pane)) = (view.parse::<ViewId>(), pane.parse::<PaneId>()) {
                    selection.maximized.insert(view, pane);
                }
            }
            ["collapsed", workspace] => {
                if let Ok(workspace) = workspace.parse::<WorkspaceId>() {
                    selection.collapsed.insert(workspace);
                }
            }
            _ => {}
        }
    }
    if let Some(window) = current {
        windows.push(window);
    }
    windows.truncate(MAX_WINDOWS);
    windows
}

/// The bounds of a `window` line after its first word; `None` for `-` or anything not sane.
fn bounds(words: &[&str]) -> Option<SavedBounds> {
    let [x, y, width, height, state] = words else { return None };
    let number = |word: &str| word.parse::<f32>().ok();
    let state = match *state {
        "windowed" => WindowState::Windowed,
        "maximized" => WindowState::Maximized,
        "fullscreen" => WindowState::Fullscreen,
        _ => return None,
    };
    let bounds = SavedBounds {
        x: number(x)?,
        y: number(y)?,
        width: number(width)?,
        height: number(height)?,
        state,
    };
    bounds.is_sane().then_some(bounds)
}

/// When a window claims the size authority of a kernel session (spec §7.6): on its first
/// keystroke into the live cell after the cell, or the window, got the keyboard focus; never on
/// the focus alone. The daemon makes a client that sends keyboard input the authority too; the
/// claim carries the size of the pane that typed, which is what the window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SizeClaim {
    /// The next keystroke claims.
    armed: bool,
}

impl SizeClaim {
    /// The live cell, or its window, got the keyboard focus: the next keystroke claims.
    pub fn focused(&mut self) {
        self.armed = true;
    }

    /// `event` goes from the live cell to the program: whether to claim the size authority
    /// before it. Only typing claims ([`is_typing`]), and only the first after the focus came;
    /// a mouse event, a focus report or a key release does not.
    pub fn claims(&mut self, event: &InputEvent) -> bool {
        let typing = is_typing(event);
        let claim = typing && self.armed;
        if typing {
            self.armed = false;
        }
        claim
    }
}

/// Whether `event` is typing (spec §7.6 "keyboard input", §4.6 "typed"): a key pressed or
/// repeated, committed text, or a paste. A key release is not: a window that loses the focus
/// releases the keys still held (the Alt of Alt+Tab), and that must not make it the typist.
pub fn is_typing(event: &InputEvent) -> bool {
    match event {
        InputEvent::Key(key) => key.action != KeyAction::Release,
        InputEvent::Text(_) | InputEvent::Paste(_) => true,
        _ => false,
    }
}

/// The least time between two announcements of a pane's "another window is typing"
/// indicator *(tunable)*: windows that take turns typing do not make it speak at every turn.
pub const TYPING_ANNOUNCE_GAP: std::time::Duration = std::time::Duration::from_secs(5);

/// The pane's "another window is typing" indicator (spec §4.6); see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Typing {
    /// The kernel session the indicator is about.
    kernel: Option<KernelSessionId>,
    /// The last input to it, when it was another client's, as the daemon said.
    other: Option<LastInput>,
    /// The indicator showed in the last frame.
    seen: bool,
    /// When it was last announced.
    announced_at: Option<Timestamp>,
}

impl Typing {
    /// The pane shows kernel session `kernel` (or none): when that is another one than before
    /// (a restarted kernel is a new session), what was said about the last one is void.
    pub fn follow(&mut self, kernel: Option<KernelSessionId>) {
        if self.kernel != kernel {
            self.reset();
            self.kernel = kernel;
        }
    }

    /// The daemon said who typed last into kernel session `kernel`, the pane's.
    pub fn reported(&mut self, kernel: KernelSessionId, input: LastInput) {
        self.follow(Some(kernel));
        self.other = (!input.here).then_some(input);
    }

    /// This window typed into the pane's kernel session: the indicator goes at once.
    pub fn typed_here(&mut self) {
        self.other = None;
    }

    /// Forgets everything: no kernel session, nothing shown or announced.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether the indicator shows at `now`.
    #[must_use]
    pub fn shown(&self, now: Timestamp) -> bool {
        self.other.is_some_and(|input| input.another_client_typed(now))
    }

    /// How long after `now` the indicator goes, while it shows
    /// ([`LastInput::indicator_ends`]).
    #[must_use]
    pub fn hides_in(&self, now: Timestamp) -> Option<std::time::Duration> {
        let ends = self.other.filter(|_| self.shown(now))?.indicator_ends();
        Some(std::time::Duration::from_millis(ends.0.saturating_sub(now.0)))
    }

    /// Whether the frame at `now` announces the indicator to assistive technology, politely:
    /// when it appears, unless it was announced less than [`TYPING_ANNOUNCE_GAP`] before.
    pub fn announce(&mut self, now: Timestamp) -> bool {
        let shown = self.shown(now);
        let appears = shown && !self.seen;
        self.seen = shown;
        let gap = u64::try_from(TYPING_ANNOUNCE_GAP.as_millis()).unwrap_or(u64::MAX);
        let recent = self.announced_at.is_some_and(|at| now.0.saturating_sub(at.0) < gap);
        if appears && !recent {
            self.announced_at = Some(now);
            return true;
        }
        false
    }
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;
