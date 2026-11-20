//! Find in a pane's output (spec §3.8 "Search: within a cell, within a surface ... including
//! output not currently loaded", F-019): the find bar below the pane header.
//!
//! * **Keys.** Ctrl+F opens the bar for the pane's surface, Ctrl+Shift+F for the cell at the
//!   top of the pane. Typing searches as the text changes. Enter or F3 goes to the next match,
//!   Shift+Enter or Shift+F3 to the previous one, Alt+C turns case matching on and off, and
//!   Escape closes the bar and gives the keyboard back to the input editor. The pane's keys
//!   yield to a live cell ([`PANE_KEYS`]): Ctrl+F and F3 of a program stay the program's.
//! * **Matches** come from the daemon a page at a time (`search`, client.md "Search";
//!   [`console_client::find::Find`]), output no client has loaded included, and are visited in
//!   document order. Going to one scrolls the pane there (`NotebookModel::reveal`); the lines
//!   there are fetched like any others.
//! * **Highlights.** The rows on screen mark every match of the text in them ([`highlight`]),
//!   found again in the whole logical line each row belongs to with the daemon's rule
//!   ([`SearchQuery::find`]), so a match that wraps or runs over several segments is marked on
//!   every row it covers.

use std::ops::Range;

use console_client::find::{Find, FindStatus};
use console_domain::search::{SearchQuery, SearchScope};
use gpui::{
    AnyElement, App, Entity, KeyBinding, Role, SharedString, Subscription, actions, div,
    prelude::*, rgb,
};

use crate::daemon::display_line;
use crate::editor::InputEditor;
use crate::terminal::{GridRow, StyleRun};

/// The key context of a notebook pane.
pub const PANE_CONTEXT: &str = "NotebookPane";

/// The key context of its find bar.
pub const FIND_CONTEXT: &str = "FindBar";

/// Where the pane's find keys apply: in the pane, but not in a live cell, whose keys are the
/// program's (spec §3.5, §8.3).
pub const PANE_KEYS: &str = "NotebookPane && !LiveInput";

/// Where the find field's own keys apply: they take Enter, Shift+Enter, and Escape from the
/// input editor the field is made of.
pub const FIELD_KEYS: &str = "FindBar > InputEditor";

/// The pane's border colour (the shell's palette, `root.rs`).
const BORDER: u32 = 0x45475a;
/// Secondary text.
const MUTED: u32 = 0xa6adc8;

/// Stable identifiers of the find bar's elements (spec §8.5).
pub mod find_id {
    /// The bar.
    pub const BAR: &str = "console.pane.find";
    /// What the bar says about the matches.
    pub const STATUS: &str = "console.pane.find.status";
    /// Whether case matters.
    pub const CASE: &str = "console.pane.find.case";
}

actions!(
    find,
    [
        /// Opens the find bar for the pane's surface, or gives its field the keyboard (Ctrl+F).
        OpenFind,
        /// Opens the find bar for the cell at the top of the pane (Ctrl+Shift+F).
        FindInCell,
        /// Goes to the next match (F3, Enter in the field).
        FindNext,
        /// Goes to the previous match (Shift+F3, Shift+Enter in the field).
        FindPrevious,
        /// Closes the find bar (Escape in the field).
        CloseFind,
        /// Turns case matching on or off (Alt+C in the field).
        ToggleFindCase,
    ]
);

/// Binds the find keys. Call once at start-up, after the input editor's keys: the field's
/// bindings take precedence over the editor's because they are bound later in a deeper context.
pub fn init(cx: &mut App) {
    let pane = Some(PANE_KEYS);
    cx.bind_keys([
        KeyBinding::new("ctrl-f", OpenFind, pane),
        KeyBinding::new("ctrl-shift-f", FindInCell, pane),
        KeyBinding::new("f3", FindNext, pane),
        KeyBinding::new("shift-f3", FindPrevious, pane),
    ]);
    let field = Some(FIELD_KEYS);
    cx.bind_keys([
        KeyBinding::new("enter", FindNext, field),
        KeyBinding::new("shift-enter", FindPrevious, field),
        KeyBinding::new("escape", CloseFind, field),
        KeyBinding::new("alt-c", ToggleFindCase, field),
    ]);
}

/// The find bar of a pane: its field and the find its text started.
pub struct FindBar {
    /// The text to find.
    pub field: Entity<InputEditor>,
    /// Where it looks.
    pub scope: SearchScope,
    /// Case is ignored (the default).
    pub ignore_case: bool,
    /// The find of the field's text; `None` while the text is not one to search for.
    pub find: Option<Find>,
    /// Counts the finds of this bar: the answers to an earlier one are ignored. It is the low
    /// half of the requests' ids (`editor_request_id`).
    pub generation: u32,
    /// Keeps the field's events coming to the pane.
    pub _subscription: Subscription,
}

/// The field's text as a query: 1 to 4 KiB without control characters (client.md "Search").
#[must_use]
pub fn query_of(text: &str, ignore_case: bool) -> Option<SearchQuery> {
    let query = SearchQuery { text: text.to_owned(), ignore_case };
    query.validate().is_ok().then_some(query)
}

/// What the bar says about its find, as it is shown and read out.
#[must_use]
pub fn status_text(find: Option<&Find>, text: &str) -> String {
    let Some(find) = find else {
        return if text.is_empty() { String::new() } else { "Not a text to find".to_owned() };
    };
    let count = match (find.count(), find.is_truncated()) {
        (count, true) => format!("{count}+"),
        (count, false) => count.to_string(),
    };
    match find.status() {
        FindStatus::Unsearchable => "This notebook is not searched".to_owned(),
        FindStatus::Failed(why) => format!("Search failed: {}", display_line(why, 80)),
        FindStatus::Searching if find.count() == 0 => "Searching…".to_owned(),
        FindStatus::Done if find.count() == 0 => "No matches".to_owned(),
        status => {
            let more = if *status == FindStatus::Searching { " so far" } else { "" };
            match find.current() {
                Some((number, _)) => format!("{number} of {count}{more}"),
                None => format!("{count} matches{more}"),
            }
        }
    }
}

/// The bar: the field, whether case matters, and what was found.
pub fn bar_element(bar: &FindBar, status: String) -> AnyElement {
    let case = if bar.ignore_case { "Aa: ignored" } else { "Aa: matches" };
    div()
        .id(find_id::BAR)
        .accessibility_id(find_id::BAR)
        .debug_selector(|| find_id::BAR.to_owned())
        .role(Role::Group)
        .aria_label("Find")
        .key_context(FIND_CONTEXT)
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .pr_2()
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(div().flex_1().min_w_0().child(bar.field.clone()))
        .child(text_node(find_id::CASE, case.to_owned()))
        .child(text_node(find_id::STATUS, status))
        .into_any_element()
}

/// A line of text that assistive technology reads (a label is named by its value, spec §8.5).
fn text_node(id: &'static str, text: String) -> AnyElement {
    let text = SharedString::from(text);
    div()
        .id(id)
        .accessibility_id(id)
        .debug_selector(move || id.to_owned())
        .role(Role::Label)
        .aria_value(text.clone())
        .flex_none()
        .text_xs()
        .text_color(rgb(MUTED))
        .child(text)
        .into_any_element()
}

/// Marks in inverse video the columns of `row` that matches of `query` cover. `row` shows
/// bytes `span` of the logical line `line` (`console_text::Line::row`): the matches are found
/// in the whole line, so a match that wraps onto the next row is marked on both.
///
/// A line longer than [`HIGHLIGHT_SCAN_BYTES`] is searched only around the row, so a frame's
/// cost stays bounded (spec §8.2); there a match of a text that overlaps itself may be marked
/// one character off where the whole line's search would begin it.
pub fn highlight(row: &mut GridRow, line: &str, span: &Range<usize>, query: &SearchQuery) {
    let (base, text) = if line.len() <= HIGHLIGHT_SCAN_BYTES {
        (0, line)
    } else {
        let reach = query.max_match_bytes();
        let start = floor_boundary(line, span.start.saturating_sub(reach));
        let end = floor_boundary(line, span.end.saturating_add(reach));
        (start, &line[start..end])
    };
    let marked: Vec<Range<usize>> = query
        .find(text)
        .into_iter()
        .map(|found| found.start + base..found.end + base)
        .filter(|found| found.start < span.end && found.end > span.start)
        .map(|found| found.start.max(span.start) - span.start..found.end.min(span.end) - span.start)
        .collect();
    if marked.is_empty() {
        return;
    }
    let mut columns: Vec<Range<u16>> = Vec::new();
    let mut column: u16 = 0;
    for cluster in console_text::clusters(&row.text) {
        let width = cluster.cells;
        let inside =
            marked.iter().any(|m| cluster.bytes.start < m.end && cluster.bytes.end > m.start);
        if inside && width > 0 {
            match columns.last_mut() {
                Some(last) if last.end == column => last.end = column.saturating_add(width),
                _ => columns.push(column..column.saturating_add(width)),
            }
        }
        column = column.saturating_add(width);
    }
    row.runs = marked_runs(&row.runs, column, &columns);
}

/// Logical lines up to this long are searched whole for the highlights of a row *(tunable)*.
pub const HIGHLIGHT_SCAN_BYTES: usize = 64 * 1024;

/// The largest index at or below `index` that is a character boundary of `text`.
fn floor_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// `runs` over `width` columns with the attributes of `columns` inverted, equal neighbours
/// merged.
fn marked_runs(runs: &[StyleRun], width: u16, columns: &[Range<u16>]) -> Vec<StyleRun> {
    let mut cells: Vec<StyleRun> = Vec::with_capacity(usize::from(width));
    for run in runs {
        cells.extend(std::iter::repeat_n(StyleRun { cells: 1, ..*run }, usize::from(run.cells)));
    }
    while cells.len() < usize::from(width) {
        cells.push(StyleRun::plain(1));
    }
    for range in columns {
        for column in range.clone() {
            if let Some(cell) = cells.get_mut(usize::from(column)) {
                cell.attrs.inverse = !cell.attrs.inverse;
            }
        }
    }
    let mut merged: Vec<StyleRun> = Vec::new();
    for cell in cells {
        match merged.last_mut() {
            Some(last) if StyleRun { cells: 1, ..*last } == cell => {
                last.cells = last.cells.saturating_add(1);
            }
            _ => merged.push(cell),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(text: &str) -> SearchQuery {
        SearchQuery { text: text.into(), ignore_case: true }
    }

    fn inverse_columns(row: &GridRow) -> Vec<u16> {
        let mut column = 0u16;
        let mut found = Vec::new();
        for run in &row.runs {
            for _ in 0..run.cells {
                if run.attrs.inverse {
                    found.push(column);
                }
                column += 1;
            }
        }
        found
    }

    #[test]
    fn matches_are_marked_on_every_row_they_cover() {
        // "an ERROR here" wrapped as "an ERR" | "OR here".
        let line = "an ERROR here";
        let mut first = GridRow::plain("an ERR");
        highlight(&mut first, line, &(0..6), &query("error"));
        assert_eq!(inverse_columns(&first), vec![3, 4, 5]);
        let mut second = GridRow::plain("OR here");
        highlight(&mut second, line, &(6..13), &query("error"));
        assert_eq!(inverse_columns(&second), vec![0, 1]);
        let mut none = GridRow::plain("an ERR");
        highlight(&mut none, line, &(0..6), &query("zzz"));
        assert_eq!(none, GridRow::plain("an ERR"), "a row without a match is left as it is");
    }

    #[test]
    fn wide_clusters_take_their_columns() {
        let line = "日本 error";
        let mut row = GridRow::plain(line);
        highlight(&mut row, line, &(0..line.len()), &query("本"));
        assert_eq!(inverse_columns(&row), vec![2, 3]);
    }

    #[test]
    fn the_status_says_where_the_find_stands() {
        assert_eq!(status_text(None, ""), "");
        assert_eq!(status_text(None, "a\tb"), "Not a text to find");
        assert!(query_of("", true).is_none() && query_of("a\tb", true).is_none());
        let scope = SearchScope::Surface(console_domain::ids::SurfaceId::new());
        let find = Find::new(scope, query("x"));
        assert_eq!(status_text(Some(&find), "x"), "Searching…");
    }
}
