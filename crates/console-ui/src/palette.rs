//! The command palette (spec §3.1 "Every action is reachable from the command palette, which
//! shows its shortcut", §8.3, §8.5, F-018).
//!
//! Ctrl+Shift+P (Cmd+Shift+P on macOS; [`Toggle`]) opens it over whatever has the keyboard
//! focus, a live cell included: an overlay at the top of the window with a field and the list of
//! commands that can run where the focus was ([`crate::commands`]), each with the keys that run
//! it there and a short description. Typing narrows the list (a fuzzy match on the title,
//! [`fuzzy_match`]); Up and Down (Tab, Shift+Tab, Page Up, Page Down) move the cursor; Enter or
//! a click runs the command where the focus was, which gets the focus back first; Escape, the
//! same key again, or a click beside the palette closes it and gives the focus back. A modal
//! dialog keeps the keyboard while it is open: the palette does not open over it.
//!
//! [`Palette`] is GPUI-free: the entries, the query, the rows that match in their order, and the
//! cursor. [`palette_element`] draws it; the root view keeps it and carries out the choice.
//!
//! # Accessibility (spec §8.5)
//!
//! The palette is a dialog named "Command palette"; its field is the input editor; the list is
//! a list box named "Commands" whose options are named by title and keys ("Split right,
//! Alt+Shift+D"), described by their description, and the cursor's option is the active
//! descendant.

use std::ops::Range;

use gpui::{
    Action, AnyElement, App, Entity, FontWeight, HighlightStyle, KeyBinding, Modifiers,
    MouseButton, Role, SharedString, StyledText, Window, actions, div, prelude::*, px, rgb,
};

use crate::editor::InputEditor;

/// The key context of the palette.
pub const PALETTE_CONTEXT: &str = "Palette";

/// Where the palette's own keys apply: they take Up, Down, Tab, Enter and Escape from the input
/// editor its field is made of.
pub const FIELD_KEYS: &str = "Palette > InputEditor";

/// The most rows the list shows at once; fewer when the window is low ([`rows_that_fit`]). The
/// cursor scrolls the list.
pub const MAX_VISIBLE_ROWS: usize = 10;

/// The fewest rows the list shows, however low the window.
pub const MIN_VISIBLE_ROWS: usize = 3;

/// The height of a row, in logical pixels: a title and a description.
pub const ROW_HEIGHT: f32 = 48.;

/// What the palette takes besides its rows, in logical pixels: the room above it, the field,
/// the list's padding and its count, and the room below it above the status bar.
const CHROME_HEIGHT: f32 = 160.;

/// How many rows fit in a window `height` logical pixels high, between [`MIN_VISIBLE_ROWS`] and
/// [`MAX_VISIBLE_ROWS`].
#[must_use]
pub fn rows_that_fit(height: f32) -> usize {
    let rows = ((height - CHROME_HEIGHT) / ROW_HEIGHT).floor();
    if rows.is_nan() || rows < MIN_VISIBLE_ROWS as f32 {
        MIN_VISIBLE_ROWS
    } else if rows > MAX_VISIBLE_ROWS as f32 {
        MAX_VISIBLE_ROWS
    } else {
        rows as usize
    }
}

actions!(
    palette,
    [
        /// Opens the command palette over the focus, or closes it.
        Toggle,
        /// Moves the cursor to the next command.
        SelectNext,
        /// Moves the cursor to the previous command.
        SelectPrevious,
        /// Moves the cursor a page down.
        SelectNextPage,
        /// Moves the cursor a page up.
        SelectPreviousPage,
        /// Runs the command under the cursor where the focus was.
        Confirm,
        /// Closes the palette; the focus goes back.
        Dismiss,
    ]
);

/// Binds the palette's own keys (its [`Toggle`] key is a command, bound with the others). Call
/// after the input editor's keys: these are bound later in a deeper context and so take
/// precedence.
pub fn init(cx: &mut App) {
    let field = Some(FIELD_KEYS);
    cx.bind_keys([
        KeyBinding::new("down", SelectNext, field),
        KeyBinding::new("up", SelectPrevious, field),
        KeyBinding::new("tab", SelectNext, field),
        KeyBinding::new("shift-tab", SelectPrevious, field),
        KeyBinding::new("pagedown", SelectNextPage, field),
        KeyBinding::new("pageup", SelectPreviousPage, field),
        KeyBinding::new("enter", Confirm, field),
        KeyBinding::new("escape", Dismiss, field),
    ]);
}

/// Stable ids of the palette's elements: GPUI element id, accessibility id, and debug selector.
pub mod palette_id {
    /// The palette.
    pub const PALETTE: &str = "console.palette";
    /// What covers the window behind it.
    pub const SCRIM: &str = "console.palette.scrim";
    /// The field's frame.
    pub const FIELD: &str = "console.palette.field";
    /// The list of commands.
    pub const LIST: &str = "console.palette.list";
    /// What the list says when no command matches.
    pub const EMPTY: &str = "console.palette.empty";
    /// Where the list says how many commands it holds beyond the rows shown.
    pub const MORE: &str = "console.palette.more";
}

/// The id of the row of the command named `name`.
#[must_use]
pub fn item_id(name: &str) -> String {
    format!("console.palette.item.{name}")
}

/// One command the palette offers.
pub struct Entry {
    /// What it shows.
    pub title: &'static str,
    /// Below the title.
    pub description: &'static str,
    /// The keys that run it where the focus was, as they are written ([`shortcut_text`]).
    pub shortcut: Option<String>,
    /// What runs.
    pub action: Box<dyn Action>,
}

impl Entry {
    /// The command's name (its action's).
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.action.name()
    }

    /// Its accessible name: the title and the keys.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.shortcut {
            Some(keys) => format!("{}, {keys}", self.title),
            None => self.title.to_owned(),
        }
    }
}

/// A row of the list: an entry that matches the query, with the byte ranges of its title that
/// matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The entry's index.
    pub entry: usize,
    /// What matched, in the title.
    pub highlights: Vec<Range<usize>>,
}

/// The palette's state; see the module documentation.
pub struct Palette {
    entries: Vec<Entry>,
    query: String,
    rows: Vec<Row>,
    cursor: usize,
    top: usize,
    /// How many rows are shown at once.
    shown_rows: usize,
}

impl Palette {
    /// A palette of `entries`, in their order, before anything is typed.
    #[must_use]
    pub fn new(entries: Vec<Entry>) -> Self {
        let mut palette = Self {
            entries,
            query: String::new(),
            rows: Vec::new(),
            cursor: 0,
            top: 0,
            shown_rows: MAX_VISIBLE_ROWS,
        };
        palette.set_query("");
        palette
    }

    /// What was typed.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Narrows the list to the entries whose title matches `query`, best first; the cursor goes
    /// to the first.
    pub fn set_query(&mut self, query: &str) {
        self.query = query.to_owned();
        let typed = !query.trim().is_empty();
        let mut scored: Vec<(i32, usize, Row)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let (score, highlights) = fuzzy_match(query, entry.title)?;
                let length = if typed { entry.title.len() } else { 0 };
                Some((score, length, Row { entry: index, highlights }))
            })
            .collect();
        // Best score first, then the shorter title, then the registry's order (alone before
        // anything is typed).
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.entry.cmp(&b.2.entry)));
        self.rows = scored.into_iter().map(|(_, _, row)| row).collect();
        self.cursor = 0;
        self.top = 0;
    }

    /// The rows, in the list's order.
    #[must_use]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The entry of `row`.
    #[must_use]
    pub fn entry(&self, row: &Row) -> &Entry {
        &self.entries[row.entry]
    }

    /// The row under the cursor, if the list has rows.
    #[must_use]
    pub fn cursor(&self) -> Option<usize> {
        (!self.rows.is_empty()).then_some(self.cursor)
    }

    /// The rows shown: as many as are shown at once from the first one shown, the cursor among
    /// them.
    #[must_use]
    pub fn visible(&self) -> Range<usize> {
        self.top..(self.top + self.shown_rows).min(self.rows.len())
    }

    /// Shows `rows` rows at once (at least one), the cursor among them.
    pub fn set_shown_rows(&mut self, rows: usize) {
        self.shown_rows = rows.max(1);
        self.reveal();
    }

    /// How far a page moves the cursor: the rows shown at once.
    #[must_use]
    pub fn page(&self) -> usize {
        self.shown_rows
    }

    /// Moves the cursor by `rows`: one step wraps around the ends, a page stops at them.
    pub fn move_cursor(&mut self, rows: isize) {
        let count = self.rows.len();
        if count == 0 {
            return;
        }
        let last = count - 1;
        self.cursor = match rows {
            1 if self.cursor == last => 0,
            -1 if self.cursor == 0 => last,
            rows if rows < 0 => self.cursor.saturating_sub(rows.unsigned_abs()),
            rows => (self.cursor + rows.unsigned_abs()).min(last),
        };
        self.reveal();
    }

    /// Puts the cursor on `row`.
    pub fn set_cursor(&mut self, row: usize) {
        if row < self.rows.len() {
            self.cursor = row;
            self.reveal();
        }
    }

    fn reveal(&mut self) {
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + self.shown_rows {
            self.top = self.cursor + 1 - self.shown_rows;
        }
    }

    /// The titles of the rows, in order.
    #[must_use]
    pub fn titles(&self) -> Vec<String> {
        self.rows.iter().map(|row| self.entry(row).title.to_owned()).collect()
    }

    /// The entry under the cursor.
    #[must_use]
    pub fn chosen(&self) -> Option<&Entry> {
        self.rows.get(self.cursor).map(|row| self.entry(row))
    }

    /// The action of the entry under the cursor, taking the palette.
    #[must_use]
    pub fn into_chosen(mut self) -> Option<Box<dyn Action>> {
        let index = self.rows.get(self.cursor)?.entry;
        Some(self.entries.swap_remove(index).action)
    }
}

/// The score a matching character gets.
const MATCH: i32 = 1;
/// What a match at the start of a word adds.
const WORD_START: i32 = 8;
/// What a match right after the previous one adds.
const ADJACENT: i32 = 10;
/// What a match at the very start adds.
const FIRST: i32 = 4;
/// What skipping characters between two matches costs.
const GAP: i32 = 3;
/// Queries longer than this many characters match nothing.
const MAX_QUERY_CHARS: usize = 64;

/// How well `query` matches `text`: its characters, white space left out and case ignored, in
/// order in `text`, preferring the starts of words and characters that follow each other. The
/// score (higher is better) and the byte ranges of `text` that matched; `None` when they do not
/// all appear in order. An empty query matches everything with score 0.
#[must_use]
pub fn fuzzy_match(query: &str, text: &str) -> Option<(i32, Vec<Range<usize>>)> {
    let query: Vec<char> =
        query.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect();
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let (n, m) = (query.len(), chars.len());
    if n > m || n > MAX_QUERY_CHARS {
        return None;
    }
    let lower: Vec<char> =
        chars.iter().map(|(_, c)| c.to_lowercase().next().unwrap_or(*c)).collect();
    let word_start = |j: usize| {
        j == 0 || {
            let (previous, current) = (chars[j - 1].1, chars[j].1);
            !previous.is_alphanumeric() || (previous.is_lowercase() && current.is_uppercase())
        }
    };
    // score[i][j]: the best score of the first i + 1 query characters with the last at j.
    let mut score: Vec<Vec<Option<i32>>> = vec![vec![None; m]; n];
    let mut from = vec![vec![0usize; m]; n];
    for i in 0..n {
        // The best score of the previous character at some k < j - 1.
        let mut gapped: Option<(i32, usize)> = None;
        for j in 0..m {
            if i > 0 && j >= 2 {
                let k = j - 2;
                if let Some(s) = score[i - 1][k]
                    && gapped.is_none_or(|(best, _)| s > best)
                {
                    gapped = Some((s, k));
                }
            }
            if lower[j] != query[i] {
                continue;
            }
            let bonus = MATCH + if word_start(j) { WORD_START } else { 0 };
            if i == 0 {
                score[0][j] = Some(bonus + if j == 0 { FIRST } else { 0 });
                continue;
            }
            let adjacent =
                (j >= 1).then(|| score[i - 1][j - 1]).flatten().map(|s| (s + ADJACENT, j - 1));
            let gapped = gapped.map(|(s, k)| (s - GAP, k));
            let best = match (adjacent, gapped) {
                (Some(a), Some(g)) => Some(if a.0 >= g.0 { a } else { g }),
                (a, g) => a.or(g),
            };
            if let Some((s, k)) = best {
                score[i][j] = Some(s + bonus);
                from[i][j] = k;
            }
        }
    }
    let (mut j, best) = (0..m)
        .filter_map(|j| score[n - 1][j].map(|s| (j, s)))
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))?;
    let mut positions = vec![0usize; n];
    for i in (0..n).rev() {
        positions[i] = j;
        if i > 0 {
            j = from[i][j];
        }
    }
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for position in positions {
        let (start, c) = chars[position];
        let end = start + c.len_utf8();
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    }
    Some((best, ranges))
}

/// How a binding's keys are written: `Ctrl+Shift+P` on Windows and Linux, `⌘⇧P` on macOS; a
/// sequence with spaces.
#[must_use]
pub fn shortcut_text(binding: &KeyBinding) -> String {
    binding
        .keystrokes()
        .iter()
        .map(|stroke| keystroke_text(stroke.modifiers(), stroke.key()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// How one keystroke is written on this platform.
#[must_use]
pub fn keystroke_text(modifiers: &Modifiers, key: &str) -> String {
    if cfg!(target_os = "macos") {
        let mut text = String::new();
        for (on, symbol) in [
            (modifiers.control, "⌃"),
            (modifiers.alt, "⌥"),
            (modifiers.shift, "⇧"),
            (modifiers.platform, "⌘"),
        ] {
            if on {
                text.push_str(symbol);
            }
        }
        let key = match key {
            "left" => "←".to_owned(),
            "right" => "→".to_owned(),
            "up" => "↑".to_owned(),
            "down" => "↓".to_owned(),
            "enter" => "↩".to_owned(),
            "escape" => "⎋".to_owned(),
            "tab" => "⇥".to_owned(),
            key => key_name(key),
        };
        text.push_str(&key);
        text
    } else {
        let platform = if cfg!(windows) { "Win" } else { "Super" };
        let mut parts: Vec<String> = [
            (modifiers.control, "Ctrl"),
            (modifiers.alt, "Alt"),
            (modifiers.shift, "Shift"),
            (modifiers.platform, platform),
            (modifiers.function, "Fn"),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| name.to_owned())
        .collect();
        parts.push(key_name(key));
        parts.join("+")
    }
}

/// A key's name as a keyboard's label says it.
fn key_name(key: &str) -> String {
    match key {
        "pageup" => "Page Up".to_owned(),
        "pagedown" => "Page Down".to_owned(),
        "escape" => "Esc".to_owned(),
        key if key.chars().count() == 1 => key.to_uppercase(),
        key if key.len() > 1
            && key.starts_with('f')
            && key[1..].chars().all(|c| c.is_ascii_digit()) =>
        {
            key.to_uppercase()
        }
        key => {
            let mut chars = key.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

/// Colours of the palette (the shell's palette, as the dialogs').
mod color {
    pub const SCRIM: u32 = 0x11111b;
    pub const PANEL: u32 = 0x1e1e2e;
    pub const BORDER: u32 = 0x585b70;
    pub const TEXT: u32 = 0xcdd6f4;
    pub const MUTED: u32 = 0xa6adc8;
    pub const CURSOR: u32 = 0x89b4fa;
    pub const CHOSEN: u32 = 0x313244;
}

/// The palette's element: over the whole window, its field `field` (which has the keyboard
/// focus) above the rows shown. `on_choose` is called with a row clicked, `on_dismiss` with a
/// click beside the palette.
pub fn palette_element(
    palette: &Palette,
    field: &Entity<InputEditor>,
    on_choose: impl Fn(usize, &mut Window, &mut App) + Clone + 'static,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let count = palette.rows().len();
    let cursor = palette.cursor();
    let visible = palette.visible();
    let mut list = div()
        .id(palette_id::LIST)
        .accessibility_id(palette_id::LIST)
        .debug_selector(|| palette_id::LIST.to_owned())
        .role(Role::ListBox)
        .aria_label("Commands")
        .flex()
        .flex_col()
        .py_1();
    for index in visible.clone() {
        let row = &palette.rows()[index];
        let entry = palette.entry(row);
        let chosen = cursor == Some(index);
        let id = item_id(entry.name());
        let on_choose = on_choose.clone();
        let match_style = HighlightStyle {
            color: Some(rgb(color::CURSOR).into()),
            font_weight: Some(FontWeight::BOLD),
            ..HighlightStyle::default()
        };
        let title = StyledText::new(entry.title)
            .with_highlights(row.highlights.iter().map(|range| (range.clone(), match_style)));
        let mut line = div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().flex_1().min_w_0().truncate().child(title));
        if let Some(keys) = &entry.shortcut {
            line = line.child(
                div().flex_none().text_xs().text_color(rgb(color::MUTED)).child(keys.clone()),
            );
        }
        let mut element = div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id.clone())
            .debug_selector(move || id)
            .role(Role::ListBoxOption)
            .aria_label(entry.label())
            .aria_description(entry.description)
            .aria_selected(chosen)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(count)
            .h(px(ROW_HEIGHT))
            .flex()
            .flex_col()
            .justify_center()
            .overflow_hidden()
            .mx_1()
            .px_2()
            .rounded_sm()
            .border_1()
            .border_color(rgb(if chosen { color::CURSOR } else { color::PANEL }))
            .on_click(move |_, window, cx| on_choose(index, window, cx))
            .child(line)
            .child(
                div().text_xs().text_color(rgb(color::MUTED)).truncate().child(entry.description),
            );
        if chosen {
            element = element.bg(rgb(color::CHOSEN)).aria_active_descendant();
        }
        list = list.child(element);
    }
    if count == 0 {
        let text = "No command matches";
        list = list.child(
            div()
                .id(palette_id::EMPTY)
                .accessibility_id(palette_id::EMPTY)
                .debug_selector(|| palette_id::EMPTY.to_owned())
                .role(Role::Label)
                .aria_value(text)
                .px_3()
                .py_1()
                .text_color(rgb(color::MUTED))
                .child(text),
        );
    } else if count > visible.len() {
        let position = cursor.map_or(0, |cursor| cursor + 1);
        let text = format!("{position} of {count}");
        list = list.child(
            div()
                .id(palette_id::MORE)
                .accessibility_id(palette_id::MORE)
                .debug_selector(|| palette_id::MORE.to_owned())
                .role(Role::Label)
                .aria_value(text.clone())
                .px_3()
                .text_xs()
                .text_color(rgb(color::MUTED))
                .child(text),
        );
    }
    let panel = div()
        .id(palette_id::PALETTE)
        .accessibility_id(palette_id::PALETTE)
        .debug_selector(|| palette_id::PALETTE.to_owned())
        .role(Role::Dialog)
        .aria_label("Command palette")
        .key_context(PALETTE_CONTEXT)
        .w(px(560.))
        .max_w_full()
        .flex()
        .flex_col()
        .bg(rgb(color::PANEL))
        .border_1()
        .border_color(rgb(color::BORDER))
        .rounded_md()
        .overflow_hidden()
        .text_color(rgb(color::TEXT))
        // A press inside the palette is the palette's: it does not close it.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .id(palette_id::FIELD)
                .accessibility_id(palette_id::FIELD)
                .debug_selector(|| palette_id::FIELD.to_owned())
                .border_b_1()
                .border_color(rgb(color::BORDER))
                .child(field.clone()),
        )
        .child(list);
    // The scrim covers the window: nothing behind the palette takes the mouse (spec §8.3), and
    // a press there closes it.
    div()
        .id(palette_id::SCRIM)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        .flex()
        .flex_col()
        .items_center()
        .pt(px(48.))
        .px_4()
        .bg(gpui::rgba((color::SCRIM << 8) | 0x60))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| on_dismiss(window, cx))
        .child(panel)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(title: &'static str) -> Entry {
        Entry { title, description: "d", shortcut: None, action: Box::new(Toggle) }
    }

    #[test]
    fn the_query_matches_in_order_ignoring_case_and_white_space() {
        assert_eq!(fuzzy_match("", "Split right"), Some((0, Vec::new())));
        let (_, ranges) = fuzzy_match("split right", "Split right").unwrap();
        assert_eq!(ranges, [0..5, 6..11]);
        let (_, ranges) = fuzzy_match("SR", "Split right").unwrap();
        assert_eq!(ranges, [0..1, 6..7], "word starts are preferred");
        assert_eq!(fuzzy_match("rs", "Split right"), None, "in order only");
        assert_eq!(fuzzy_match("splitx", "Split right"), None);
    }

    #[test]
    fn word_starts_and_runs_score_higher() {
        let (start, _) = fuzzy_match("cv", "Close view").unwrap();
        let (inner, _) = fuzzy_match("cv", "Recover").unwrap_or((i32::MIN, Vec::new()));
        assert!(start > inner, "{start} vs {inner}");
        let (run, _) = fuzzy_match("find", "Find next").unwrap();
        let (spread, _) = fuzzy_match("find", "Focus the input editor done").unwrap();
        assert!(run > spread, "{run} vs {spread}");
    }

    #[test]
    fn non_ascii_titles_match_on_character_boundaries() {
        let (_, ranges) = fuzzy_match("nb", "New notebook…").unwrap();
        for range in ranges {
            assert!("New notebook…".is_char_boundary(range.start));
            assert!("New notebook…".is_char_boundary(range.end));
        }
        assert!(fuzzy_match("…", "New notebook…").is_some());
    }

    #[test]
    fn the_list_narrows_best_first_and_the_cursor_wraps() {
        let mut palette = Palette::new(vec![
            entry("Split right"),
            entry("Split down"),
            entry("Close view"),
            entry("Close pane"),
        ]);
        assert_eq!(palette.titles(), ["Split right", "Split down", "Close view", "Close pane"]);
        assert_eq!(palette.cursor(), Some(0));
        palette.move_cursor(-1);
        assert_eq!(palette.chosen().map(|e| e.title), Some("Close pane"), "Up wraps around");
        palette.move_cursor(1);
        assert_eq!(palette.cursor(), Some(0), "Down wraps around");

        palette.set_query("close v");
        assert_eq!(palette.titles(), ["Close view"]);
        palette.set_query("cl");
        assert_eq!(palette.titles(), ["Close view", "Close pane"], "equal: the registry's order");
        palette.set_query("pane");
        assert_eq!(palette.titles(), ["Close pane"]);
        palette.set_query("zz");
        assert_eq!(palette.titles(), Vec::<String>::new());
        assert_eq!(palette.cursor(), None);
        assert!(palette.into_chosen().is_none());
    }

    #[test]
    fn the_rows_shown_follow_the_cursor() {
        let titles: Vec<&'static str> =
            (0..25).map(|i| &*Box::leak(format!("Command {i:02}").into_boxed_str())).collect();
        let mut palette = Palette::new(titles.into_iter().map(entry).collect());
        assert_eq!(palette.visible(), 0..MAX_VISIBLE_ROWS);
        palette.move_cursor(MAX_VISIBLE_ROWS as isize);
        assert_eq!(palette.cursor(), Some(MAX_VISIBLE_ROWS));
        assert_eq!(palette.visible(), 1..MAX_VISIBLE_ROWS + 1);
        palette.move_cursor(100);
        assert_eq!(palette.cursor(), Some(24), "a page stops at the end");
        assert_eq!(palette.visible(), 15..25);
        palette.move_cursor(1);
        assert_eq!(palette.visible(), 0..MAX_VISIBLE_ROWS, "one step wraps to the top");
        palette.set_cursor(12);
        assert_eq!(palette.visible(), 3..13);
        // A lower window shows fewer rows; the cursor stays among them.
        palette.set_shown_rows(4);
        assert_eq!(palette.visible(), 9..13);
        assert_eq!(palette.page(), 4);
    }

    #[test]
    fn as_many_rows_are_shown_as_fit_the_window() {
        assert_eq!(rows_that_fit(2_000.), MAX_VISIBLE_ROWS);
        assert_eq!(rows_that_fit(100.), MIN_VISIBLE_ROWS);
        let fit = rows_that_fit(560.);
        assert!(fit < MAX_VISIBLE_ROWS && fit > MIN_VISIBLE_ROWS, "{fit}");
        assert!(CHROME_HEIGHT + fit as f32 * ROW_HEIGHT <= 560.);
    }

    #[test]
    fn keys_are_written_as_the_platform_labels_them() {
        let ctrl_shift = Modifiers { control: true, shift: true, ..Modifiers::default() };
        let alt = Modifiers { alt: true, ..Modifiers::default() };
        if cfg!(target_os = "macos") {
            assert_eq!(keystroke_text(&ctrl_shift, "p"), "⌃⇧P");
            assert_eq!(keystroke_text(&alt, "left"), "⌥←");
        } else {
            assert_eq!(keystroke_text(&ctrl_shift, "p"), "Ctrl+Shift+P");
            assert_eq!(keystroke_text(&alt, "left"), "Alt+Left");
            assert_eq!(keystroke_text(&Modifiers::default(), "f6"), "F6");
            assert_eq!(keystroke_text(&Modifiers::default(), "pageup"), "Page Up");
            assert_eq!(keystroke_text(&ctrl_shift, "f6"), "Ctrl+Shift+F6");
        }
    }

    #[test]
    fn an_entry_is_named_by_its_title_and_keys() {
        let mut split = entry("Split right");
        assert_eq!(split.label(), "Split right");
        split.shortcut = Some("Alt+Shift+D".to_owned());
        assert_eq!(split.label(), "Split right, Alt+Shift+D");
        assert_eq!(split.name(), "palette::Toggle");
    }
}
