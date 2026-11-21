//! Find in a pane's output (spec §3.8 "Search: within a cell, within a surface ... including
//! output not currently loaded", F-019): the find bar below the pane header.
//!
//! * **Keys.** Ctrl+F opens the bar for the pane's surface, Ctrl+Shift+F for the cell at the
//!   top of the pane. Typing searches once the text has rested for [`FIND_DEBOUNCE`]. Enter or
//!   F3 goes to the next match, Shift+Enter or Shift+F3 to the previous one, Alt+C turns case
//!   matching on and off, and Escape closes the bar and gives the keyboard back to the input
//!   editor. The pane's keys yield to a live cell ([`PANE_KEYS`]): Ctrl+F and F3 of a program
//!   stay the program's.
//! * **Matches** come from the daemon a page at a time (`search`, client.md "Search";
//!   [`console_client::find::Find`]), output no client has loaded included, and are visited in
//!   document order. A find starts where the user is (`NotebookModel::find_origin`): in a pane
//!   that follows output, at the end, searching backward first, so a line near the end of a
//!   long output is found at once; otherwise at the first line at the top of the pane,
//!   forward. F3 and Shift+F3 go on in their directions. Going to one scrolls the pane there
//!   (`NotebookModel::reveal`); the lines there are fetched like any others. After a few pages
//!   without a match the find pauses, says which lines it searched, and the bar offers "Keep
//!   searching" (F3, Shift+F3 and Enter go on too). A page the daemon answers with
//!   `BUSY` (a newer search of the same scope on this connection, from another pane) is asked
//!   for again after [`FIND_RETRY`], never shown as a failure.
//! * **A narrow pane.** The text to find is one row that scrolls sideways
//!   (`InputEditor::set_single_line`), at least [`FIELD_MIN_WIDTH`] wide. Case matching, what
//!   the bar says and "Keep searching" follow it on the same row while they fit, else on a
//!   second row, where what the bar says is cut short rather than wrapped: nothing overlaps.
//! * **Highlights.** The rows on screen mark every match of the text in them in inverse video
//!   ([`highlight`]), found again in the whole logical line each row belongs to with the
//!   daemon's rule ([`SearchQuery::find`]), once per line and frame ([`line_matches`]); the
//!   current match is also underlined and bold ([`mark_current`]).
//! * **Accessibility (spec §8.5).** The bar is a group named "Find"; what it says ("3 of 10",
//!   with the current match's line) is a label named by its value; case matching is a toggle
//!   button with its state. GPUI at the pinned revision has no live-region property, so the
//!   status is read when it is reached, not announced on change.

use std::ops::Range;
use std::time::Duration;

use console_client::find::{Find, FindStatus, MAX_EMPTY_PAGES};
use console_domain::search::{SearchQuery, SearchScope};
use gpui::{
    AnyElement, App, ClickEvent, Entity, KeyBinding, Role, SharedString, Subscription, Task,
    Toggled, Window, actions, div, prelude::*, px, rgb,
};

use crate::cell::format_number;
use crate::daemon::display_line;
use crate::editor::InputEditor;
use crate::terminal::{CellAttrs, GridRow, StyleRun};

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

/// How long the find text rests before it is searched *(tunable)*: typing a word asks once.
pub const FIND_DEBOUNCE: Duration = Duration::from_millis(150);

/// How long a find waits before it asks again for a page the daemon answered with `BUSY`
/// *(tunable)*: two panes of a window that find in the same surface take turns rather than
/// replacing each other's page at once.
pub const FIND_RETRY: Duration = Duration::from_millis(100);

/// The narrowest the find field gets, in pixels *(tunable)*: in a narrower bar the controls
/// move to a second row.
pub const FIELD_MIN_WIDTH: f32 = 120.;

/// The width the find field takes before the bar's room is shared out, in pixels *(tunable)*.
const FIELD_BASIS: f32 = 160.;

/// Logical lines up to this long are searched whole for the highlights of their rows
/// *(tunable)*; a longer one only around each row.
pub const HIGHLIGHT_SCAN_BYTES: usize = 64 * 1024;

/// The pane's border colour (the shell's palette, `root.rs`).
const BORDER: u32 = 0x45475a;
/// Secondary text.
const MUTED: u32 = 0xa6adc8;
/// Text on a button.
const BUTTON_TEXT: u32 = 0xcdd6f4;
/// The frame of a focused button.
const FOCUSED: u32 = 0x89b4fa;

/// Stable identifiers of the find bar's elements (spec §8.5).
pub mod find_id {
    /// The bar.
    pub const BAR: &str = "console.pane.find";
    /// The field the text to find is typed in.
    pub const FIELD: &str = "console.pane.find.field";
    /// What the bar says about the matches.
    pub const STATUS: &str = "console.pane.find.status";
    /// The toggle of case matching.
    pub const CASE: &str = "console.pane.find.case";
    /// "Keep searching", while the find is paused.
    pub const MORE: &str = "console.pane.find.more";
}

actions!(
    find,
    [
        /// Opens the find bar for the pane's surface, or gives its field the keyboard (Ctrl+F).
        OpenFind,
        /// Opens the find bar for the cell at the top of the pane (Ctrl+Shift+F).
        FindInCell,
        /// Goes to the next match (F3, Enter in the field); goes on searching when paused.
        FindNext,
        /// Goes to the previous match (Shift+F3, Shift+Enter in the field).
        FindPrevious,
        /// Closes the find bar (Escape in the field).
        CloseFind,
        /// Turns case matching on or off (Alt+C in the field).
        ToggleFindCase,
    ]
);

/// Binds the find field's own keys. Call after the input editor's keys: the field's bindings
/// take precedence over the editor's because they are bound later in a deeper context. Ctrl+F,
/// Ctrl+Shift+F, F3 and Shift+F3 in the pane are commands ([`crate::commands`]).
pub fn init(cx: &mut App) {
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
    /// The search of a changed text, once it has rested for [`FIND_DEBOUNCE`].
    pub debounce: Option<Task<()>>,
    /// A page the daemon answered with `BUSY`, asked for again after [`FIND_RETRY`].
    pub retry: Option<Task<()>>,
    /// Keeps the field's events coming to the pane.
    pub _subscription: Subscription,
}

/// The field's text as a query: 1 to 4 KiB without control characters (client.md "Search").
#[must_use]
pub fn query_of(text: &str, ignore_case: bool) -> Option<SearchQuery> {
    let query = SearchQuery { text: text.to_owned(), ignore_case };
    query.validate().is_ok().then_some(query)
}

/// What the bar says about its find, as it is shown and read: where it stands, and for the
/// current match the text of its line (`excerpt`, untrusted output, shown bounded).
#[must_use]
pub fn status_text(find: Option<&Find>, text: &str, excerpt: Option<&str>) -> String {
    let Some(find) = find else {
        return if text.is_empty() { String::new() } else { "Not a text to find".to_owned() };
    };
    let count = match (find.count(), find.is_truncated()) {
        (count, true) => format!("{count}+"),
        (count, false) => count.to_string(),
    };
    let more = match find.status() {
        FindStatus::Unsearchable => return "This notebook is not searched".to_owned(),
        FindStatus::Failed(why) => return format!("Search failed: {}", display_line(why, 80)),
        FindStatus::Searching if find.count() == 0 => return "Searching…".to_owned(),
        FindStatus::Done if find.count() == 0 => return "No matches".to_owned(),
        FindStatus::Paused if find.count() == 0 => {
            return match find.searched_lines().filter(|lines| !lines.is_empty()) {
                // As people count lines: from 1, both ends included.
                Some(lines) => format!(
                    "No match in lines {}–{}, paused",
                    format_number(lines.start + 1),
                    format_number(lines.end)
                ),
                None => format!("No match in the last {MAX_EMPTY_PAGES} pages, paused"),
            };
        }
        FindStatus::Searching => " so far",
        FindStatus::Paused => " so far, paused",
        FindStatus::Done => "",
    };
    match (find.current(), excerpt) {
        (Some((number, _)), Some(line)) => {
            format!("{number} of {count}{more}: {}", display_line(line, 60))
        }
        (Some((number, _)), None) => format!("{number} of {count}{more}"),
        (None, _) => format!("{count} matches{more}"),
    }
}

/// The bar: the field, case matching, what was found, and "Keep searching" while paused
/// (module documentation, "A narrow pane").
pub fn bar_element(
    bar: &FindBar,
    status: String,
    on_case: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_more: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let paused = bar.find.as_ref().is_some_and(|find| *find.status() == FindStatus::Paused);
    let toggled = if bar.ignore_case { Toggled::False } else { Toggled::True };
    let more = paused.then(|| button(find_id::MORE, "Keep searching", None, on_more));
    let field = div()
        .id(find_id::FIELD)
        .debug_selector(|| find_id::FIELD.to_owned())
        .flex_grow(1.)
        .flex_shrink(1.)
        .flex_basis(px(FIELD_BASIS))
        .min_w(px(FIELD_MIN_WIDTH))
        .child(bar.field.clone());
    // What the bar says and "Keep searching" go together: on the field's row while they fit,
    // else on a row of their own, as wide as the bar, the text cut short.
    let said = div()
        .flex()
        .items_center()
        .gap_2()
        .flex_grow(1.)
        .flex_shrink(1.)
        .min_w_0()
        .overflow_hidden()
        .child(text_node(find_id::STATUS, status))
        .children(more);
    div()
        .id(find_id::BAR)
        .accessibility_id(find_id::BAR)
        .debug_selector(|| find_id::BAR.to_owned())
        .role(Role::Group)
        .aria_label("Find")
        .key_context(FIND_CONTEXT)
        .flex_none()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .pr_2()
        .border_b_1()
        .border_color(rgb(BORDER))
        .child(field)
        .child(button(find_id::CASE, "Match case", Some(toggled), on_case))
        .child(said)
        .into_any_element()
}

/// A button: a tab stop named `label`, with its toggled state when it is a toggle.
fn button(
    id: &'static str,
    label: &'static str,
    toggled: Option<Toggled>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let face = match toggled {
        Some(Toggled::True) => format!("[x] {label}"),
        Some(_) => format!("[ ] {label}"),
        None => label.to_owned(),
    };
    let element = div()
        .id(id)
        .accessibility_id(id)
        .debug_selector(move || id.to_owned())
        .role(Role::Button)
        .aria_label(label)
        .tab_index(0)
        .flex_none()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(rgb(BORDER))
        .focus(|style| style.border_color(rgb(FOCUSED)))
        .text_xs()
        .text_color(rgb(BUTTON_TEXT))
        .on_click(on_click)
        .child(face);
    match toggled {
        Some(toggled) => element.aria_toggled(toggled).into_any_element(),
        None => element.into_any_element(),
    }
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
        .min_w_0()
        .flex_shrink(1.)
        .truncate()
        .text_xs()
        .text_color(rgb(MUTED))
        .child(text)
        .into_any_element()
}

/// The matches of `query` in the logical line `line`, as byte ranges, for the highlights of
/// all its rows; `None` for a line longer than [`HIGHLIGHT_SCAN_BYTES`], whose rows are
/// searched one by one ([`highlight`]).
#[must_use]
pub fn line_matches(line: &str, query: &SearchQuery) -> Option<Vec<Range<usize>>> {
    (line.len() <= HIGHLIGHT_SCAN_BYTES).then(|| query.find(line))
}

/// Marks in inverse video the columns of `row` that matches of `query` cover. `row` shows
/// bytes `span` of the logical line `line` (`console_text::Line::row`); `matches` are the
/// line's matches when they were found once for all its rows ([`line_matches`]), so a match
/// that wraps onto the next row is marked on both.
///
/// Without them (a line longer than [`HIGHLIGHT_SCAN_BYTES`]) the line is searched only around
/// the row, so a frame's cost stays bounded (spec §8.2); there a match of a text that overlaps
/// itself may be marked one character off where the whole line's search would begin it.
pub fn highlight(
    row: &mut GridRow,
    line: &str,
    span: &Range<usize>,
    query: &SearchQuery,
    matches: Option<&[Range<usize>]>,
) {
    let near;
    let matches = match matches {
        Some(matches) => matches,
        None => {
            let reach = query.max_match_bytes();
            let start = floor_boundary(line, span.start.saturating_sub(reach));
            let end = floor_boundary(line, span.end.saturating_add(reach));
            near = query
                .find(&line[start..end])
                .into_iter()
                .map(|found| found.start + start..found.end + start)
                .collect::<Vec<_>>();
            &near
        }
    };
    restyle(row, span, matches, |attrs| attrs.inverse = !attrs.inverse);
}

/// Marks the current match, bytes `bytes` of the logical line a row shows bytes `span` of:
/// underlined and bold besides its highlight.
pub fn mark_current(row: &mut GridRow, span: &Range<usize>, bytes: &Range<usize>) {
    restyle(row, span, std::slice::from_ref(bytes), |attrs| {
        attrs.underline = true;
        attrs.bold = true;
    });
}

/// Applies `change` to the attributes of the columns of `row` (showing bytes `span` of its
/// line) that `ranges` (bytes of the line) cover.
fn restyle(
    row: &mut GridRow,
    span: &Range<usize>,
    ranges: &[Range<usize>],
    change: impl Fn(&mut CellAttrs),
) {
    let marked: Vec<Range<usize>> = ranges
        .iter()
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
    row.runs = restyled_runs(&row.runs, column, &columns, change);
}

/// The largest index at or below `index` that is a character boundary of `text`.
fn floor_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// `runs` over `width` columns with `change` applied to the attributes of `columns`, equal
/// neighbours merged.
fn restyled_runs(
    runs: &[StyleRun],
    width: u16,
    columns: &[Range<u16>],
    change: impl Fn(&mut CellAttrs),
) -> Vec<StyleRun> {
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
                change(&mut cell.attrs);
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

    fn columns_where(row: &GridRow, test: impl Fn(&CellAttrs) -> bool) -> Vec<u16> {
        let mut column = 0u16;
        let mut found = Vec::new();
        for run in &row.runs {
            for _ in 0..run.cells {
                if test(&run.attrs) {
                    found.push(column);
                }
                column += 1;
            }
        }
        found
    }

    fn inverse_columns(row: &GridRow) -> Vec<u16> {
        columns_where(row, |attrs| attrs.inverse)
    }

    #[test]
    fn matches_are_marked_on_every_row_they_cover() {
        // "an ERROR here" wrapped as "an ERR" | "OR here".
        let line = "an ERROR here";
        let q = query("error");
        let matches = line_matches(line, &q).unwrap();
        let mut first = GridRow::plain("an ERR");
        highlight(&mut first, line, &(0..6), &q, Some(&matches));
        assert_eq!(inverse_columns(&first), vec![3, 4, 5]);
        let mut second = GridRow::plain("OR here");
        highlight(&mut second, line, &(6..13), &q, Some(&matches));
        assert_eq!(inverse_columns(&second), vec![0, 1]);
        // Found around the row only, as for a long line: the same.
        let mut near = GridRow::plain("OR here");
        highlight(&mut near, line, &(6..13), &q, None);
        assert_eq!(inverse_columns(&near), vec![0, 1]);
        let mut none = GridRow::plain("an ERR");
        highlight(&mut none, line, &(0..6), &query("zzz"), None);
        assert_eq!(none, GridRow::plain("an ERR"), "a row without a match is left as it is");
    }

    #[test]
    fn the_current_match_is_underlined_and_bold() {
        let mut row = GridRow::plain("OR here");
        mark_current(&mut row, &(6..13), &(3..8));
        assert_eq!(columns_where(&row, |a| a.underline && a.bold), vec![0, 1]);
    }

    #[test]
    fn wide_clusters_take_their_columns() {
        let line = "日本 error";
        let mut row = GridRow::plain(line);
        let q = query("本");
        highlight(&mut row, line, &(0..line.len()), &q, line_matches(line, &q).as_deref());
        assert_eq!(inverse_columns(&row), vec![2, 3]);
    }

    #[test]
    fn the_status_says_where_the_find_stands() {
        assert_eq!(status_text(None, "", None), "");
        assert_eq!(status_text(None, "a\tb", None), "Not a text to find");
        assert!(query_of("", true).is_none() && query_of("a\tb", true).is_none());
        let scope = SearchScope::Surface(console_domain::ids::SurfaceId::new());
        let find = Find::new(scope, query("x"));
        assert_eq!(status_text(Some(&find), "x", None), "Searching…");
    }

    /// A find paused after pages without a match says which lines it searched, as people
    /// count them.
    #[test]
    fn a_paused_find_says_which_lines_it_searched() {
        use console_client::find::{Direction, Origin};
        use console_domain::ids::{CellId, RunId};
        use console_domain::output::OutputSource;
        use console_domain::search::{SearchPage, SearchPosition};

        let (cell, source) = (CellId::new(), OutputSource::Run(RunId::new()));
        let at = |line| SearchPosition { source, line, offset: 0 };
        let origin = Origin { cell, at: at(1_000_000), lines: 1_000_000, first_line: 0 };
        let scope = SearchScope::Cell(cell);
        let mut find = Find::starting_at(scope, query("x"), origin, Direction::Backward);
        for _ in 0..MAX_EMPTY_PAGES {
            assert!(find.next_request().is_some());
            let empty =
                SearchPage { matches: Vec::new(), next: Some(at(1_000_000)), unsearchable: false };
            find.answer(empty, |_| Some(0));
        }
        assert_eq!(*find.status(), FindStatus::Paused);
        assert_eq!(
            status_text(Some(&find), "x", None),
            "No match in lines 913,985–1,000,000, paused"
        );
    }
}
