//! Completion in the input editor (spec §3.3 "Completion", §4.8).
//!
//! Tab asks the owner for completions of the text around the caret: a C-2.1
//! [`CompletionRequest`] (the text before and after the caret). The owner passes the daemon's
//! `completions` back unchanged ([`Completions`]: the kernel's items, then Console's history
//! and path items, each saying which bytes around the caret it replaces). The editor keeps only
//! the newest request: an answer to an older one, or one that no longer fits the text, is
//! ignored. The state machine here is pure.

use std::ops::Range;

use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionRequest, CompletionSource, Completions,
};

/// Rows of the completion list shown at once *(tunable)*.
pub const VISIBLE_COMPLETIONS: usize = 10;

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
    /// The text around the caret when the request was made; the caret was at the end of
    /// `request.before`.
    request: CompletionRequest,
    /// The items that fit the request.
    items: Vec<CompletionItem>,
    /// Indices into `items` that match what was typed since the request.
    visible: Vec<usize>,
    /// Index into `visible`.
    selected: usize,
    /// First row shown.
    top: usize,
    /// The daemon left items out (typing more narrows the list).
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum State {
    #[default]
    Idle,
    Pending {
        id: u64,
        request: CompletionRequest,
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
        let request =
            CompletionRequest { before: text[..caret].to_owned(), after: text[caret..].to_owned() };
        self.state = State::Pending { id, request: request.clone() };
        request
    }

    /// Closes the list and forgets a pending request (Escape, a caret movement, submission).
    pub fn close(&mut self) {
        self.state = State::Idle;
    }

    /// An answer arrived; `text` and `caret` are the editor's now.
    pub fn supply(&mut self, id: u64, answer: Completions, text: &str, caret: usize) -> Answer {
        let State::Pending { id: pending, request } = &self.state else {
            return Answer::Ignored;
        };
        if *pending != id {
            // An answer to an earlier request: the pending one stays.
            return Answer::Ignored;
        }
        if !still_fits(request, text, caret) {
            self.state = State::Idle;
            return Answer::Ignored;
        }
        let request = request.clone();
        let at = request.before.len();
        // Items that do not fit the text they were asked about are dropped.
        let items: Vec<CompletionItem> = answer
            .items
            .into_iter()
            .filter(|item| item.validate().is_ok() && item.apply(&request).is_some())
            .collect();
        if items.is_empty() {
            self.state = State::Idle;
            return Answer::Empty;
        }
        if items.len() == 1 && caret == at {
            self.state = State::Idle;
            let item = &items[0];
            let range = at - item.replace_before as usize..at + item.replace_after as usize;
            return Answer::Apply { range, text: item.text.clone() };
        }
        let mut open = Open {
            request,
            items,
            visible: Vec::new(),
            selected: 0,
            top: 0,
            truncated: answer.truncated,
        };
        filter(&mut open, text, caret);
        if open.visible.is_empty() {
            self.state = State::Idle;
            return Answer::Empty;
        }
        self.state = State::Open(open);
        Answer::Open
    }

    /// The text or caret changed: an open list is filtered by what was typed since the
    /// request; it closes, and a pending request is forgotten, when the text around the
    /// request's caret changed otherwise, or nothing matches.
    pub fn text_changed(&mut self, text: &str, caret: usize) {
        match &mut self.state {
            State::Open(open) => {
                if !still_fits(&open.request, text, caret) {
                    self.state = State::Idle;
                    return;
                }
                filter(open, text, caret);
                if open.visible.is_empty() {
                    self.state = State::Idle;
                }
            }
            State::Pending { request, .. } => {
                if !still_fits(request, text, caret) {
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

    /// Chooses the selected item: returns the byte range of the editor's text it replaces (its
    /// bytes before the request's caret, what was typed since, and its bytes after) and its
    /// text, and closes the list.
    pub fn accept(&mut self, caret: usize) -> Option<(Range<usize>, String)> {
        let State::Open(open) = std::mem::take(&mut self.state) else {
            return None;
        };
        let item = &open.items[open.visible[open.selected]];
        let at = open.request.before.len();
        let start = at - item.replace_before as usize;
        let end = caret.max(at) + item.replace_after as usize;
        Some((start..end, item.text.clone()))
    }

    /// The rows to show: the visible items from the first shown row, at most
    /// [`VISIBLE_COMPLETIONS`], with the index of the selected one among them; also the
    /// number of matching items, and whether the daemon left items out.
    #[must_use]
    pub fn rows(&self) -> Option<(Vec<&CompletionItem>, Option<usize>, usize, bool)> {
        let State::Open(open) = &self.state else {
            return None;
        };
        let end = (open.top + VISIBLE_COMPLETIONS).min(open.visible.len());
        let rows = open.visible[open.top..end].iter().map(|index| &open.items[*index]).collect();
        let selected = open.selected.checked_sub(open.top).filter(|row| *row < end - open.top);
        Some((rows, selected, open.visible.len(), open.truncated))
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

/// The text the list shows for an item.
#[must_use]
pub fn shown(item: &CompletionItem) -> &str {
    item.display.as_deref().unwrap_or(&item.text)
}

/// A short word for what an item is, or where it came from when its source does not say.
#[must_use]
pub fn kind_label(item: &CompletionItem) -> &'static str {
    match item.kind {
        Some(CompletionKind::Command) => "command",
        Some(CompletionKind::Parameter) => "parameter",
        Some(CompletionKind::Value) => "value",
        Some(CompletionKind::File) => "file",
        Some(CompletionKind::Directory) => "directory",
        Some(CompletionKind::Variable) => "variable",
        Some(CompletionKind::Member) => "member",
        Some(CompletionKind::Type) => "type",
        Some(CompletionKind::Keyword) => "keyword",
        Some(CompletionKind::CommandLine) => "history",
        None => match item.source {
            CompletionSource::Kernel => "",
            CompletionSource::History => "history",
            CompletionSource::Path => "path",
        },
    }
}

/// True while the text before the request's caret and the text after the caret are what they
/// were when the request was made, and the caret has only moved on by typing.
fn still_fits(request: &CompletionRequest, text: &str, caret: usize) -> bool {
    let at = request.before.len();
    caret >= at
        && text.get(..at) == Some(request.before.as_str())
        && text.get(caret..) == Some(request.after.as_str())
}

fn scroll_into_view(open: &mut Open) {
    if open.selected < open.top {
        open.top = open.selected;
    } else if open.selected >= open.top + VISIBLE_COMPLETIONS {
        open.top = open.selected + 1 - VISIBLE_COMPLETIONS;
    }
}

/// Keeps the items whose text or shown text starts with what it would replace now (its bytes
/// before the request's caret and what was typed since), ignoring case and a leading quote (a
/// path the shell quoted still matches what the user typed); keeps the selected item selected
/// if it still matches.
fn filter(open: &mut Open, text: &str, caret: usize) {
    let previous = open.visible.get(open.selected).copied();
    let at = open.request.before.len();
    open.visible = (0..open.items.len())
        .filter(|index| {
            let item = &open.items[*index];
            let Some(typed) = text.get(at - item.replace_before as usize..caret) else {
                return false;
            };
            let typed = fold(typed);
            [item.text.as_str(), shown(item)]
                .iter()
                .any(|candidate| fold(candidate).starts_with(&typed))
        })
        .collect();
    open.selected = previous
        .and_then(|previous| open.visible.iter().position(|index| *index == previous))
        .unwrap_or(0);
    open.top = 0;
    scroll_into_view(open);
}

/// Lower case without leading quotes.
fn fold(text: &str) -> String {
    text.trim_start_matches(['\'', '"']).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use console_domain::completion::KernelCompletion;

    fn item(text: &str, replace_before: u32) -> CompletionItem {
        CompletionItem {
            text: text.into(),
            replace_before,
            replace_after: 0,
            display: None,
            description: None,
            kind: Some(CompletionKind::Command),
            source: CompletionSource::Kernel,
        }
    }

    /// Kernel items that all replace the last `replaced` bytes.
    fn answer(replaced: u32, items: &[&str]) -> Completions {
        Completions {
            items: items.iter().map(|text| item(text, replaced)).collect(),
            truncated: false,
            kernel: KernelCompletion::Answered,
        }
    }

    #[test]
    fn a_request_carries_the_text_around_the_caret() {
        let mut state = CompletionState::default();
        let request = state.request(7, "Get-Ch | x", 6);
        assert_eq!(request, CompletionRequest { before: "Get-Ch".into(), after: " | x".into() });
        assert!(state.is_pending());
    }

    #[test]
    fn several_items_open_the_list_and_accept_replaces_the_word() {
        let mut state = CompletionState::default();
        let text = "ls; Get-Ch";
        state.request(1, text, text.len());
        let got = state.supply(
            1,
            answer(6, &["Get-ChildItem", "Get-Checkpoint", "Get-Character"]),
            text,
            text.len(),
        );
        assert_eq!(got, Answer::Open);
        let (rows, selected, count, truncated) = state.rows().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!((selected, count, truncated), (Some(0), 3, false));
        state.move_selection(1);
        assert_eq!(state.accept(text.len()), Some((4..10, "Get-Checkpoint".into())));
        assert!(!state.is_open());
    }

    #[test]
    fn one_item_is_applied_at_once_with_its_bytes_on_both_sides() {
        let mut state = CompletionState::default();
        state.request(1, "cd Doc", 6);
        let got = state.supply(1, answer(3, &["Documents\\"]), "cd Doc", 6);
        assert_eq!(got, Answer::Apply { range: 3..6, text: "Documents\\".into() });
        // A history item replaces the whole line, before and after the caret.
        state.request(2, "git st -s", 6);
        let whole = CompletionItem {
            replace_after: 3,
            kind: Some(CompletionKind::CommandLine),
            source: CompletionSource::History,
            ..item("git status --short", 6)
        };
        let reply =
            Completions { items: vec![whole], truncated: false, kernel: KernelCompletion::Busy };
        assert_eq!(
            state.supply(2, reply, "git st -s", 6),
            Answer::Apply { range: 0..9, text: "git status --short".into() }
        );
    }

    #[test]
    fn typing_filters_the_open_list_and_closes_it_when_nothing_matches() {
        let mut state = CompletionState::default();
        state.request(1, "Get-Ch", 6);
        state.supply(1, answer(6, &["Get-ChildItem", "Get-Checkpoint"]), "Get-Ch", 6);
        state.move_selection(1);
        state.text_changed("Get-Che", 7);
        let (rows, selected, count, _) = state.rows().unwrap();
        assert_eq!(rows[0].text, "Get-Checkpoint");
        assert_eq!((selected, count), (Some(0), 1));
        state.text_changed("Get-Chz", 7);
        assert!(!state.is_open());
    }

    #[test]
    fn typing_before_the_answer_is_kept_as_a_filter() {
        let mut state = CompletionState::default();
        state.request(1, "Get-Ch", 6);
        state.text_changed("Get-Chi", 7);
        assert!(state.is_pending());
        let got = state.supply(1, answer(6, &["Get-ChildItem", "Get-Checkpoint"]), "Get-Chi", 7);
        assert_eq!(got, Answer::Open);
        assert_eq!(state.rows().unwrap().2, 1);
        assert_eq!(state.accept(7), Some((0..7, "Get-ChildItem".into())));
    }

    #[test]
    fn a_late_or_stale_answer_is_ignored() {
        let mut state = CompletionState::default();
        state.request(1, "ab", 2);
        state.request(2, "ab", 2);
        assert_eq!(state.supply(1, answer(2, &["abc", "abd"]), "ab", 2), Answer::Ignored);
        assert!(state.is_pending());
        // The text before the caret changed: the answer does not fit any more.
        state.text_changed("xb", 2);
        assert!(!state.is_pending());
        assert_eq!(state.supply(2, answer(2, &["abc"]), "xb", 2), Answer::Ignored);
        // Escape forgets the request.
        state.request(3, "ab", 2);
        state.close();
        assert_eq!(state.supply(3, answer(2, &["abc", "abd"]), "ab", 2), Answer::Ignored);
        // Items that replace more than there is are dropped.
        state.request(4, "ab", 2);
        assert_eq!(state.supply(4, answer(9, &["zzz", "zzy"]), "ab", 2), Answer::Empty);
    }

    #[test]
    fn an_empty_answer_says_so() {
        let mut state = CompletionState::default();
        state.request(1, "qq", 2);
        assert_eq!(state.supply(1, answer(2, &[]), "qq", 2), Answer::Empty);
        assert!(!state.is_open() && !state.is_pending());
    }

    #[test]
    fn a_quoted_path_matches_what_was_typed() {
        let mut state = CompletionState::default();
        state.request(1, "cd C:\\Pro", 9);
        let items =
            answer(6, &["'C:\\Program Files'", "'C:\\Program Files (x86)'", "C:\\ProgramData"]);
        state.supply(1, items, "cd C:\\Pro", 9);
        state.text_changed("cd C:\\Progr", 11);
        assert_eq!(state.rows().unwrap().2, 3);
        state.text_changed("cd C:\\ProgramD", 14);
        assert_eq!(state.rows().unwrap().0[0].text, "C:\\ProgramData");
    }

    #[test]
    fn items_of_different_sources_filter_by_their_own_replaced_text() {
        let mut state = CompletionState::default();
        state.request(1, "git st", 6);
        let history = CompletionItem {
            kind: Some(CompletionKind::CommandLine),
            source: CompletionSource::History,
            ..item("git status --short", 6)
        };
        let reply = Completions {
            items: vec![item("status", 2), item("stash", 2), history],
            truncated: true,
            kernel: KernelCompletion::Answered,
        };
        assert_eq!(state.supply(1, reply, "git st", 6), Answer::Open);
        state.text_changed("git sta", 7);
        let (rows, _, count, truncated) = state.rows().unwrap();
        assert_eq!(count, 3);
        assert!(truncated);
        assert_eq!(kind_label(rows[2]), "history");
        state.text_changed("git stat", 8);
        let texts: Vec<&str> =
            state.rows().unwrap().0.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, ["status", "git status --short"]);
        state.move_selection(1);
        assert_eq!(state.accept(8), Some((0..8, "git status --short".into())));
    }

    #[test]
    fn the_selection_scrolls_and_wraps() {
        let mut state = CompletionState::default();
        state.request(1, "x", 1);
        let names: Vec<String> = (0..25).map(|i| format!("x{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        state.supply(1, answer(1, &refs), "x", 1);
        state.move_selection(-1);
        let (rows, selected, _, _) = state.rows().unwrap();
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
    fn moving_the_caret_before_the_request_closes_the_list() {
        let mut state = CompletionState::default();
        state.request(1, "echo ab", 7);
        state.supply(1, answer(2, &["abc", "abd"]), "echo ab", 7);
        state.text_changed("echo ab", 4);
        assert!(!state.is_open());
    }
}
