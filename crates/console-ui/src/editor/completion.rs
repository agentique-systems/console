//! Completion in the input editor (spec §3.3 "Completion", §4.8).
//!
//! Tab asks the owner for completions of the text around the caret with a
//! [`CompletionRequest`]; the owner answers with [`Completions`] filled from the daemon's
//! `completions` (C-2.1: the kernel's, Console's history and path completion). The editor
//! keeps only the newest request: an answer to an older one, or one that arrives after the
//! user moved on, is ignored. The state machine here is pure.

use std::ops::Range;

/// Rows of the completion list shown at once *(tunable)*.
pub const VISIBLE_COMPLETIONS: usize = 10;

/// A request for completions at the caret (an [`EditorEvent`]).
///
/// [`EditorEvent`]: super::EditorEvent
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionRequest {
    /// Identifies the request; the answer names it ([`super::InputEditor::supply_completions`]).
    pub id: u64,
    /// The text before the caret.
    pub before: String,
    /// The text after the caret.
    pub after: String,
}

/// One candidate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompletionItem {
    /// The text that replaces [`Completions::replaced`] when the item is chosen.
    pub text: String,
    /// What the list shows; the [`text`](Self::text) when empty.
    pub display: String,
    /// A short word for the kind of item ("command", "parameter", "path", "history"); may be
    /// empty.
    pub kind: String,
    /// More about the item (a parameter's type, a command's synopsis); may be empty.
    pub description: String,
}

impl CompletionItem {
    /// The text the list shows.
    #[must_use]
    pub fn shown(&self) -> &str {
        if self.display.is_empty() { &self.text } else { &self.display }
    }
}

/// The owner's answer to a [`CompletionRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Completions {
    /// The end of [`CompletionRequest::before`] that every item replaces (K-0 `completions`
    /// "REPLACED"). An answer whose `replaced` is not an end of `before` is ignored.
    pub replaced: String,
    /// The candidates, in the order to show them.
    pub items: Vec<CompletionItem>,
}

/// What the editor does with an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Ignored: late, foreign, or for text that has changed since.
    Ignored,
    /// Nothing matches.
    Empty,
    /// Exactly one item, and nothing was typed since the request: replace `range` with `text`
    /// at once.
    Apply {
        /// The byte range of the editor's text to replace.
        range: Range<usize>,
        /// The replacement.
        text: String,
    },
    /// Show the list.
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Open {
    /// Where the replaced text starts in the editor's text.
    anchor: usize,
    items: Vec<CompletionItem>,
    /// Indices into `items` that match the text typed since the anchor.
    visible: Vec<usize>,
    /// Index into `visible`.
    selected: usize,
    /// First row shown.
    top: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum State {
    #[default]
    Idle,
    Pending {
        id: u64,
        /// The text before the caret when the request was made.
        before: String,
    },
    Open(Open),
}

/// The completion state of one editor.
#[derive(Debug, Clone, Default)]
pub struct CompletionState {
    state: State,
}

impl CompletionState {
    /// True while the list is shown.
    #[must_use]
    pub fn is_open(&self) -> bool {
        matches!(self.state, State::Open(_))
    }

    /// True while an answer is awaited.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        matches!(self.state, State::Pending { .. })
    }

    /// Asks for completions of `text` around `caret`; any earlier request is forgotten.
    pub fn request(&mut self, id: u64, text: &str, caret: usize) -> CompletionRequest {
        let before = text[..caret].to_owned();
        let after = text[caret..].to_owned();
        self.state = State::Pending { id, before: before.clone() };
        CompletionRequest { id, before, after }
    }

    /// Closes the list and forgets a pending request (Escape, a caret movement, submission).
    pub fn close(&mut self) {
        self.state = State::Idle;
    }

    /// An answer arrived; `text` and `caret` are the editor's now.
    pub fn supply(&mut self, id: u64, answer: Completions, text: &str, caret: usize) -> Answer {
        let State::Pending { id: pending, before } = &self.state else {
            return Answer::Ignored;
        };
        if *pending != id {
            return Answer::Ignored;
        }
        let requested_at = before.len();
        // Nothing before the request's caret may have changed, and the caret may only have
        // moved forward by typing.
        let unchanged = text.get(..requested_at) == Some(before.as_str()) && caret >= requested_at;
        if !unchanged || !before.ends_with(&answer.replaced) || answer.items.is_empty() {
            let ignored = !unchanged || !before.ends_with(&answer.replaced);
            self.state = State::Idle;
            return if ignored { Answer::Ignored } else { Answer::Empty };
        }
        let anchor = requested_at - answer.replaced.len();
        if answer.items.len() == 1 && caret == requested_at {
            self.state = State::Idle;
            let text = answer.items.into_iter().next().map(|item| item.text).unwrap_or_default();
            return Answer::Apply { range: anchor..caret, text };
        }
        let mut open =
            Open { anchor, items: answer.items, visible: Vec::new(), selected: 0, top: 0 };
        filter(&mut open, &text[anchor..caret]);
        if open.visible.is_empty() {
            self.state = State::Idle;
            return Answer::Empty;
        }
        self.state = State::Open(open);
        Answer::Open
    }

    /// The text or caret changed while the list is open: the list is filtered by what was
    /// typed since its anchor, and closes when the caret left the replaced word or nothing
    /// matches.
    pub fn text_changed(&mut self, text: &str, caret: usize) {
        match &mut self.state {
            State::Open(open) => {
                if caret < open.anchor || !text.is_char_boundary(open.anchor) {
                    self.state = State::Idle;
                    return;
                }
                filter(open, &text[open.anchor..caret]);
                if open.visible.is_empty() {
                    self.state = State::Idle;
                }
            }
            State::Pending { before, .. } => {
                // Typing on after Tab keeps the request; anything that changes the text
                // before its caret makes the answer useless.
                if text.get(..before.len()) != Some(before.as_str()) || caret < before.len() {
                    self.state = State::Idle;
                }
            }
            State::Idle => {}
        }
    }

    /// Moves the selection by `delta` rows, wrapping around.
    pub fn move_selection(&mut self, delta: isize) {
        if let State::Open(open) = &mut self.state {
            let len = open.visible.len() as isize;
            open.selected = (open.selected as isize + delta).rem_euclid(len) as usize;
            scroll_into_view(open);
        }
    }

    /// Moves the selection by a page, without wrapping.
    pub fn move_page(&mut self, down: bool) {
        if let State::Open(open) = &mut self.state {
            let last = open.visible.len() - 1;
            open.selected = if down {
                (open.selected + VISIBLE_COMPLETIONS).min(last)
            } else {
                open.selected.saturating_sub(VISIBLE_COMPLETIONS)
            };
            scroll_into_view(open);
        }
    }

    /// Selects the visible row `row` (a click).
    pub fn select_row(&mut self, row: usize) {
        if let State::Open(open) = &mut self.state
            && row < open.visible.len()
        {
            open.selected = row;
            scroll_into_view(open);
        }
    }

    /// Chooses the selected item: returns the byte range of the editor's text it replaces
    /// (from the anchor to `caret`) and its text, and closes the list.
    pub fn accept(&mut self, caret: usize) -> Option<(Range<usize>, String)> {
        let State::Open(open) = std::mem::take(&mut self.state) else {
            return None;
        };
        let item = &open.items[open.visible[open.selected]];
        Some((open.anchor..caret.max(open.anchor), item.text.clone()))
    }

    /// The rows to show: the visible items from the first shown row, at most
    /// [`VISIBLE_COMPLETIONS`], with the index of the selected one among them; also the
    /// number of matching items.
    #[must_use]
    pub fn rows(&self) -> Option<(Vec<&CompletionItem>, Option<usize>, usize)> {
        let State::Open(open) = &self.state else {
            return None;
        };
        let end = (open.top + VISIBLE_COMPLETIONS).min(open.visible.len());
        let rows = open.visible[open.top..end].iter().map(|index| &open.items[*index]).collect();
        let selected = open.selected.checked_sub(open.top).filter(|row| *row < end - open.top);
        Some((rows, selected, open.visible.len()))
    }

    /// The first row shown, for mapping a clicked row to [`select_row`](Self::select_row).
    #[must_use]
    pub fn top(&self) -> usize {
        match &self.state {
            State::Open(open) => open.top,
            _ => 0,
        }
    }
}

fn scroll_into_view(open: &mut Open) {
    if open.selected < open.top {
        open.top = open.selected;
    } else if open.selected >= open.top + VISIBLE_COMPLETIONS {
        open.top = open.selected + 1 - VISIBLE_COMPLETIONS;
    }
}

/// Keeps the items whose text or shown text starts with `typed`, ignoring case and a leading
/// quote (a path the shell quoted still matches what the user typed), and keeps the selected
/// item selected if it still matches.
fn filter(open: &mut Open, typed: &str) {
    let previous = open.visible.get(open.selected).copied();
    let typed = fold(typed.trim_start_matches(['\'', '"']));
    open.visible = (0..open.items.len())
        .filter(|index| {
            let item = &open.items[*index];
            [item.text.as_str(), item.shown()].iter().any(|candidate| {
                fold(candidate.trim_start_matches(['\'', '"'])).starts_with(&typed)
            })
        })
        .collect();
    open.selected = previous
        .and_then(|previous| open.visible.iter().position(|index| *index == previous))
        .unwrap_or(0);
    open.top = 0;
    scroll_into_view(open);
}

fn fold(text: &str) -> String {
    text.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str) -> CompletionItem {
        CompletionItem { text: text.into(), ..CompletionItem::default() }
    }

    fn answer(replaced: &str, items: &[&str]) -> Completions {
        Completions { replaced: replaced.into(), items: items.iter().map(|t| item(t)).collect() }
    }

    #[test]
    fn a_request_carries_the_text_around_the_caret() {
        let mut state = CompletionState::default();
        let request = state.request(7, "Get-Ch | x", 6);
        assert_eq!(
            request,
            CompletionRequest { id: 7, before: "Get-Ch".into(), after: " | x".into() }
        );
        assert!(state.is_pending());
    }

    #[test]
    fn several_items_open_the_list_and_accept_replaces_the_word() {
        let mut state = CompletionState::default();
        let text = "ls; Get-Ch";
        let request = state.request(1, text, text.len());
        let got = state.supply(
            request.id,
            answer("Get-Ch", &["Get-ChildItem", "Get-Checkpoint", "Get-Character"]),
            text,
            text.len(),
        );
        assert_eq!(got, Answer::Open);
        let (rows, selected, count) = state.rows().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!((selected, count), (Some(0), 3));
        state.move_selection(1);
        assert_eq!(state.accept(text.len()), Some((4..10, "Get-Checkpoint".into())));
        assert!(!state.is_open());
    }

    #[test]
    fn one_item_is_applied_at_once() {
        let mut state = CompletionState::default();
        let request = state.request(1, "cd Doc", 6);
        let got = state.supply(request.id, answer("Doc", &["Documents\\"]), "cd Doc", 6);
        assert_eq!(got, Answer::Apply { range: 3..6, text: "Documents\\".into() });
    }

    #[test]
    fn typing_filters_the_open_list_and_closes_it_when_nothing_matches() {
        let mut state = CompletionState::default();
        let request = state.request(1, "Get-Ch", 6);
        state.supply(
            request.id,
            answer("Get-Ch", &["Get-ChildItem", "Get-Checkpoint"]),
            "Get-Ch",
            6,
        );
        state.move_selection(1);
        state.text_changed("Get-Che", 7);
        let (rows, selected, count) = state.rows().unwrap();
        assert_eq!(rows[0].text, "Get-Checkpoint");
        assert_eq!((selected, count), (Some(0), 1));
        state.text_changed("Get-Chz", 7);
        assert!(!state.is_open());
    }

    #[test]
    fn typing_before_the_answer_is_kept_as_a_filter() {
        let mut state = CompletionState::default();
        let request = state.request(1, "Get-Ch", 6);
        state.text_changed("Get-Chi", 7);
        assert!(state.is_pending());
        let got = state.supply(
            request.id,
            answer("Get-Ch", &["Get-ChildItem", "Get-Checkpoint"]),
            "Get-Chi",
            7,
        );
        assert_eq!(got, Answer::Open);
        assert_eq!(state.rows().unwrap().2, 1);
        assert_eq!(state.accept(7), Some((0..7, "Get-ChildItem".into())));
    }

    #[test]
    fn a_late_or_stale_answer_is_ignored() {
        let mut state = CompletionState::default();
        let first = state.request(1, "ab", 2);
        let second = state.request(2, "ab", 2);
        assert_eq!(state.supply(first.id, answer("ab", &["abc", "abd"]), "ab", 2), Answer::Ignored);
        assert!(state.is_pending());
        // The text before the caret changed: the answer does not fit any more.
        state.text_changed("xb", 2);
        assert!(!state.is_pending());
        assert_eq!(state.supply(second.id, answer("ab", &["abc"]), "xb", 2), Answer::Ignored);
        // Escape forgets the request.
        let third = state.request(3, "ab", 2);
        state.close();
        assert_eq!(state.supply(third.id, answer("ab", &["abc", "abd"]), "ab", 2), Answer::Ignored);
        // A `replaced` that is not the end of the text before the caret is refused.
        let fourth = state.request(4, "ab", 2);
        assert_eq!(
            state.supply(fourth.id, answer("zz", &["zzz", "zzy"]), "ab", 2),
            Answer::Ignored
        );
    }

    #[test]
    fn an_empty_answer_says_so() {
        let mut state = CompletionState::default();
        let request = state.request(1, "qq", 2);
        assert_eq!(state.supply(request.id, answer("qq", &[]), "qq", 2), Answer::Empty);
        assert!(!state.is_open() && !state.is_pending());
    }

    #[test]
    fn a_quoted_path_matches_what_was_typed() {
        let mut state = CompletionState::default();
        let request = state.request(1, "cd C:\\Pro", 9);
        let items = answer(
            "C:\\Pro",
            &["'C:\\Program Files'", "'C:\\Program Files (x86)'", "C:\\ProgramData"],
        );
        state.supply(request.id, items, "cd C:\\Pro", 9);
        state.text_changed("cd C:\\Progr", 11);
        assert_eq!(state.rows().unwrap().2, 3);
        state.text_changed("cd C:\\ProgramD", 14);
        assert_eq!(state.rows().unwrap().0[0].text, "C:\\ProgramData");
    }

    #[test]
    fn the_selection_scrolls_and_wraps() {
        let mut state = CompletionState::default();
        let request = state.request(1, "x", 1);
        let names: Vec<String> = (0..25).map(|i| format!("x{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        state.supply(request.id, answer("x", &refs), "x", 1);
        state.move_selection(-1);
        let (rows, selected, _) = state.rows().unwrap();
        assert_eq!(rows.last().unwrap().text, "x24");
        assert_eq!(selected, Some(VISIBLE_COMPLETIONS - 1));
        assert_eq!(state.top(), 15);
        state.move_selection(1);
        assert_eq!(state.rows().unwrap().1, Some(0));
        state.move_page(true);
        state.move_page(true);
        state.move_page(true);
        assert_eq!(state.accept(1).unwrap().1, "x24");
    }

    #[test]
    fn moving_the_caret_before_the_anchor_closes_the_list() {
        let mut state = CompletionState::default();
        let request = state.request(1, "echo ab", 7);
        state.supply(request.id, answer("ab", &["abc", "abd"]), "echo ab", 7);
        state.text_changed("echo ab", 4);
        assert!(!state.is_open());
    }
}
