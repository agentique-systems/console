//! The input editor's text model (spec §3.3): the text, the selection, the input method's
//! composition, and undo. No GPUI: every rule here is tested without a window.
//!
//! Offsets are UTF-8 byte offsets into the text. Every offset the model produces is on a
//! character boundary; the movements it offers stop on grapheme boundaries, so a caret never
//! lands inside a user-perceived character. The input method speaks UTF-16
//! ([`utf16_to_utf8`], [`utf8_to_utf16`]).

use std::ops::Range;

use console_domain::limits::MAX_CELL_TEXT_BYTES;
use unicode_segmentation::UnicodeSegmentation as _;

/// Longest text the editor holds, in bytes: the largest command text a cell can carry
/// (spec §10.3, `MAX_CELL_TEXT_BYTES`). An insertion that would go beyond it is cut at a
/// character boundary.
pub const MAX_TEXT_BYTES: usize = MAX_CELL_TEXT_BYTES;

/// Most undo steps kept *(tunable)*.
const MAX_UNDO_STEPS: usize = 200;
/// Most bytes of text the undo and redo stacks keep together *(tunable)*: memory is bounded
/// (spec §10.3) even for many edits of a large text.
const MAX_UNDO_BYTES: usize = 4 * 1024 * 1024;

/// What an edit does, for grouping edits into undo steps: consecutive typing is one step, and
/// so is consecutive deleting; anything else is a step of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKind {
    /// Characters typed (or committed by an input method).
    Typing,
    /// Characters deleted with Backspace or Delete.
    Deleting,
    /// Anything else: paste, cut, a completion, a history entry, a newline.
    Other,
}

/// How far a deletion or movement reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Granularity {
    /// One grapheme (a user-perceived character).
    Grapheme,
    /// To the start of the previous word (backward) or the start of the next word (forward),
    /// as Windows text fields do with Control.
    Word,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    text: String,
    anchor: usize,
    head: usize,
}

/// The editor's text, selection, and composition, with undo and redo.
///
/// The selection runs from `anchor` to `head`; the caret is at `head`. While an input method
/// composes, `marked` is the byte range of the composition inside the text (spec §8.4).
#[derive(Debug, Clone, Default)]
pub struct EditorModel {
    text: String,
    anchor: usize,
    head: usize,
    marked: Option<Range<usize>>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// The kind of the last edit while it can still be merged with the next one.
    group: Option<EditKind>,
}

impl EditorModel {
    /// An empty editor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The caret: where the selection ends.
    #[must_use]
    pub fn head(&self) -> usize {
        self.head
    }

    /// Where the selection starts (equal to [`head`](Self::head) when nothing is selected).
    #[must_use]
    pub fn anchor(&self) -> usize {
        self.anchor
    }

    /// The selection as an ordered range.
    #[must_use]
    pub fn selection(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    /// True when the caret is before the anchor (the selection was made backwards).
    #[must_use]
    pub fn is_reversed(&self) -> bool {
        self.head < self.anchor
    }

    /// The selected text.
    #[must_use]
    pub fn selected_text(&self) -> &str {
        &self.text[self.selection()]
    }

    /// The input method's composition, as a byte range of the text.
    #[must_use]
    pub fn marked(&self) -> Option<Range<usize>> {
        self.marked.clone()
    }

    /// True when the text is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    // -----------------------------------------------------------------------------------------
    // Selection and movement

    /// Moves the caret to `offset` (snapped to a character boundary inside the text); with
    /// `extend` the anchor stays, otherwise the selection collapses there. Ends the current
    /// undo group.
    pub fn move_to(&mut self, offset: usize, extend: bool) {
        let offset = self.clamp(offset);
        self.head = offset;
        if !extend {
            self.anchor = offset;
        }
        self.group = None;
    }

    /// Selects `range` with the caret at its end (or at its start with `reversed`).
    pub fn select(&mut self, range: Range<usize>, reversed: bool) {
        let (start, end) = (self.clamp(range.start), self.clamp(range.end));
        let (start, end) = (start.min(end), start.max(end));
        (self.anchor, self.head) = if reversed { (end, start) } else { (start, end) };
        self.group = None;
    }

    /// Selects the whole text.
    pub fn select_all(&mut self) {
        self.select(0..self.text.len(), false);
    }

    /// The grapheme boundary before `offset` (0 at the start).
    #[must_use]
    pub fn previous_grapheme(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .rev()
            .find_map(|(index, _)| (index < offset).then_some(index))
            .unwrap_or(0)
    }

    /// The grapheme boundary after `offset` (the text's length at the end).
    #[must_use]
    pub fn next_grapheme(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .find_map(|(index, _)| (index > offset).then_some(index))
            .unwrap_or(self.text.len())
    }

    /// The grapheme boundary at or before `offset`.
    #[must_use]
    pub fn grapheme_floor(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        if offset == self.text.len() {
            return offset;
        }
        self.text
            .grapheme_indices(true)
            .rev()
            .find_map(|(index, _)| (index <= offset).then_some(index))
            .unwrap_or(0)
    }

    /// The start of the word before `offset`: white space is skipped backwards, then the run
    /// of word characters (or of other punctuation) that ends there (Control+Left on Windows).
    #[must_use]
    pub fn previous_word_start(&self, offset: usize) -> usize {
        let before = &self.text[..self.clamp(offset)];
        let mut chars = before.char_indices().rev().peekable();
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        let Some(&(_, first)) = chars.peek() else {
            return 0;
        };
        let class = char_class(first);
        let mut start = before.len();
        while let Some((index, _)) = chars.next_if(|(_, c)| char_class(*c) == class) {
            start = index;
        }
        if start == before.len() { 0 } else { start }
    }

    /// The start of the next word after `offset`: the run of word characters (or of other
    /// punctuation) at `offset` is skipped, then white space (Control+Right on Windows).
    #[must_use]
    pub fn next_word_start(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        let after = &self.text[offset..];
        let mut chars = after.char_indices().peekable();
        if let Some(&(_, first)) = chars.peek()
            && !first.is_whitespace()
        {
            let class = char_class(first);
            while chars.next_if(|(_, c)| char_class(*c) == class).is_some() {}
        }
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        offset + chars.peek().map_or(after.len(), |(index, _)| *index)
    }

    /// The run of characters of one class (word, white space, or punctuation) around `offset`
    /// (a double click).
    #[must_use]
    pub fn word_at(&self, offset: usize) -> Range<usize> {
        let offset = self.clamp(offset);
        let at =
            self.text[offset..].chars().next().or_else(|| self.text[..offset].chars().next_back());
        let Some(class) = at.map(char_class) else {
            return offset..offset;
        };
        let start = self.text[..offset]
            .char_indices()
            .rev()
            .take_while(|(_, c)| char_class(*c) == class)
            .last()
            .map_or(offset, |(index, _)| index);
        let end = self.text[offset..]
            .char_indices()
            .find(|(_, c)| char_class(*c) != class)
            .map_or(self.text.len(), |(index, _)| offset + index);
        start..end
    }

    /// The start of the line (after the previous line break) that contains `offset`.
    #[must_use]
    pub fn line_start(&self, offset: usize) -> usize {
        self.text[..self.clamp(offset)].rfind('\n').map_or(0, |index| index + 1)
    }

    /// The end of the line (before the next line break) that contains `offset`.
    #[must_use]
    pub fn line_end(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[offset..].find('\n').map_or(self.text.len(), |index| offset + index)
    }

    /// The offset one line above (`up`) or below the caret, keeping the column in graphemes
    /// where the other line is long enough; `None` on the first (or last) line. Used when the
    /// view has no layout yet; with a layout, movement follows the wrapped rows.
    #[must_use]
    pub fn vertical_offset(&self, offset: usize, up: bool) -> Option<usize> {
        let start = self.line_start(offset);
        let column = self.text[start..self.clamp(offset)].graphemes(true).count();
        let target_start = if up {
            if start == 0 {
                return None;
            }
            self.line_start(start - 1)
        } else {
            let end = self.line_end(offset);
            if end == self.text.len() {
                return None;
            }
            end + 1
        };
        let target_end = self.line_end(target_start);
        let line = &self.text[target_start..target_end];
        let within = line.grapheme_indices(true).nth(column).map_or(line.len(), |(i, _)| i);
        Some(target_start + within)
    }

    // -----------------------------------------------------------------------------------------
    // Edits

    /// Replaces the selection (or the composition, while one is active) with `text`; the caret
    /// follows the inserted text. Returns the replaced range.
    pub fn insert(&mut self, text: &str, kind: EditKind) -> Range<usize> {
        let range = self.marked.clone().unwrap_or_else(|| self.selection());
        self.replace(range, text, kind)
    }

    /// Replaces `range` with `text`; the caret follows the inserted text, and a composition
    /// ends. The text is cut at a character boundary if the result would exceed
    /// [`MAX_TEXT_BYTES`]. Returns the range that was replaced.
    pub fn replace(&mut self, range: Range<usize>, text: &str, kind: EditKind) -> Range<usize> {
        let range = self.clamp_range(range);
        self.begin_edit(kind);
        let text = self.fit(text, range.len());
        self.text.replace_range(range.clone(), text);
        let end = range.start + text.len();
        self.anchor = end;
        self.head = end;
        self.marked = None;
        if kind == EditKind::Typing && text.ends_with(char::is_whitespace) {
            // A word ends: the next typed character starts a new undo step.
            self.group = None;
        }
        range
    }

    /// Replaces the whole text and puts the caret at its end (a history entry, a draft). One
    /// undo step.
    pub fn set_text(&mut self, text: &str) {
        self.replace(0..self.text.len(), text, EditKind::Other);
        self.group = None;
    }

    /// Clears the text and forgets undo and redo (after a submission).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Deletes the selection, or the grapheme or word before the caret.
    pub fn delete_backward(&mut self, granularity: Granularity) {
        let range = if self.anchor != self.head {
            self.selection()
        } else {
            let start = match granularity {
                Granularity::Grapheme => self.previous_grapheme(self.head),
                Granularity::Word => self.previous_word_start(self.head),
            };
            start..self.head
        };
        if !range.is_empty() {
            self.replace(range, "", EditKind::Deleting);
        }
    }

    /// Deletes the selection, or the grapheme or word after the caret.
    pub fn delete_forward(&mut self, granularity: Granularity) {
        let range = if self.anchor != self.head {
            self.selection()
        } else {
            let end = match granularity {
                Granularity::Grapheme => self.next_grapheme(self.head),
                Granularity::Word => self.next_word_start(self.head),
            };
            self.head..end
        };
        if !range.is_empty() {
            self.replace(range, "", EditKind::Deleting);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Composition (spec §8.4)

    /// Shows the input method's composition: `text` replaces `range` (or the current
    /// composition, or the selection) and becomes the marked text; `selected` is the selection
    /// inside `text` the input method asks for (byte offsets into `text`), else the caret goes
    /// to its end. An empty `text` ends the composition. A composition is not an undo step;
    /// its commit is.
    pub fn set_marked(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
    ) {
        let range = range
            .map(|range| self.clamp_range(range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        if self.marked.is_none() {
            // The state before the composition is what undoing its commit returns to.
            self.begin_edit(EditKind::Typing);
        }
        let text = self.fit(text, range.len());
        self.text.replace_range(range.clone(), text);
        self.marked = (!text.is_empty()).then(|| range.start..range.start + text.len());
        let (start, end) = match selected {
            Some(selected) => {
                let clamp = |offset: usize| floor_char(text, offset.min(text.len()));
                (range.start + clamp(selected.start), range.start + clamp(selected.end))
            }
            None => (range.start + text.len(), range.start + text.len()),
        };
        self.anchor = start;
        self.head = end;
    }

    /// Commits `text` in place of `range`, the composition, or the selection (an input
    /// method's result, or a typed character).
    pub fn commit(&mut self, range: Option<Range<usize>>, text: &str) {
        let composing = self.marked.is_some();
        let range = range
            .map(|range| self.clamp_range(range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection());
        if composing {
            // `set_marked` already opened the undo step of this composition.
            let text = self.fit(text, range.len());
            self.text.replace_range(range.clone(), text);
            let end = range.start + text.len();
            (self.anchor, self.head) = (end, end);
            self.marked = None;
            self.group = Some(EditKind::Typing);
        } else {
            self.replace(range, text, EditKind::Typing);
        }
    }

    /// Ends the composition and keeps its text as it is.
    pub fn unmark(&mut self) {
        self.marked = None;
    }

    // -----------------------------------------------------------------------------------------
    // Undo

    /// Undoes the last step; false when there is none.
    pub fn undo(&mut self) -> bool {
        let Some(snapshot) = self.undo.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.redo.push(current);
        self.restore(snapshot);
        true
    }

    /// Redoes the last undone step; false when there is none.
    pub fn redo(&mut self) -> bool {
        let Some(snapshot) = self.redo.pop() else {
            return false;
        };
        let current = self.snapshot();
        self.undo.push(current);
        self.restore(snapshot);
        true
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot { text: self.text.clone(), anchor: self.anchor, head: self.head }
    }

    fn restore(&mut self, snapshot: Snapshot) {
        self.text = snapshot.text;
        self.anchor = snapshot.anchor;
        self.head = snapshot.head;
        self.marked = None;
        self.group = None;
    }

    /// Opens a new undo step unless this edit continues the current group.
    fn begin_edit(&mut self, kind: EditKind) {
        let merges = kind != EditKind::Other && self.group == Some(kind);
        if !merges {
            let snapshot = self.snapshot();
            self.undo.push(snapshot);
            self.trim_undo();
        }
        self.redo.clear();
        self.group = (kind != EditKind::Other).then_some(kind);
    }

    fn trim_undo(&mut self) {
        let mut bytes: usize = self.undo.iter().map(|snapshot| snapshot.text.len()).sum();
        while self.undo.len() > MAX_UNDO_STEPS || (bytes > MAX_UNDO_BYTES && self.undo.len() > 1) {
            let removed = self.undo.remove(0);
            bytes -= removed.text.len();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Helpers

    /// `offset` clamped into the text and moved back to a character boundary.
    fn clamp(&self, offset: usize) -> usize {
        floor_char(&self.text, offset.min(self.text.len()))
    }

    fn clamp_range(&self, range: Range<usize>) -> Range<usize> {
        let (start, end) = (self.clamp(range.start), self.clamp(range.end));
        start.min(end)..start.max(end)
    }

    /// The longest prefix of `text` that keeps the text within [`MAX_TEXT_BYTES`] when it
    /// replaces `replaced` bytes.
    fn fit<'a>(&self, text: &'a str, replaced: usize) -> &'a str {
        let room = MAX_TEXT_BYTES.saturating_sub(self.text.len() - replaced);
        if text.len() <= room {
            text
        } else {
            tracing::warn!(room, inserted = text.len(), "input editor text cut at its limit");
            &text[..floor_char(text, room)]
        }
    }
}

/// Word characters, white space, and everything else (punctuation): Control+Left and
/// Control+Right stop where the class changes.
fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// `offset` moved back to the nearest character boundary of `text` (`offset <= text.len()`).
fn floor_char(text: &str, mut offset: usize) -> usize {
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// The UTF-8 offset of the UTF-16 offset `offset` in `text` (the end for an offset past it).
#[must_use]
pub fn utf16_to_utf8(text: &str, offset: usize) -> usize {
    let mut utf16 = 0;
    for (index, c) in text.char_indices() {
        if utf16 >= offset {
            return index;
        }
        utf16 += c.len_utf16();
    }
    text.len()
}

/// The UTF-16 offset of the UTF-8 offset `offset` in `text`.
#[must_use]
pub fn utf8_to_utf16(text: &str, offset: usize) -> usize {
    text[..floor_char(text, offset.min(text.len()))].encode_utf16().count()
}

/// A UTF-16 range of `text` as a UTF-8 range.
#[must_use]
pub fn range_from_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    utf16_to_utf8(text, range.start)..utf16_to_utf8(text, range.end)
}

/// A UTF-8 range of `text` as a UTF-16 range.
#[must_use]
pub fn range_to_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    utf8_to_utf16(text, range.start)..utf8_to_utf16(text, range.end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(text: &str) -> EditorModel {
        let mut model = EditorModel::new();
        model.insert(text, EditKind::Other);
        model
    }

    #[test]
    fn typing_inserts_at_the_caret_and_replaces_the_selection() {
        let mut m = EditorModel::new();
        for c in ["g", "i", "t"] {
            m.insert(c, EditKind::Typing);
        }
        assert_eq!(m.text(), "git");
        m.move_to(1, false);
        m.move_to(3, true);
        assert_eq!(m.selected_text(), "it");
        m.insert("o", EditKind::Typing);
        assert_eq!(m.text(), "go");
        assert_eq!((m.anchor(), m.head()), (2, 2));
    }

    #[test]
    fn movement_stops_on_grapheme_boundaries() {
        // e + combining acute, a flag (two regional indicators), and a CJK character.
        let m = model("e\u{301}🇸🇪日");
        assert_eq!(m.next_grapheme(0), 3);
        assert_eq!(m.next_grapheme(3), 11);
        assert_eq!(m.next_grapheme(11), 14);
        assert_eq!(m.previous_grapheme(14), 11);
        assert_eq!(m.previous_grapheme(11), 3);
        assert_eq!(m.previous_grapheme(3), 0);
        assert_eq!(m.grapheme_floor(2), 0);
        assert_eq!(m.grapheme_floor(14), 14);
    }

    #[test]
    fn backspace_deletes_a_whole_grapheme() {
        let mut m = model("ae\u{301}");
        m.delete_backward(Granularity::Grapheme);
        assert_eq!(m.text(), "a");
    }

    #[test]
    fn word_movement_follows_windows_text_fields() {
        let m = model("git commit --amend  -m x");
        assert_eq!(m.next_word_start(0), 4);
        assert_eq!(m.next_word_start(4), 11);
        assert_eq!(m.next_word_start(11), 13);
        assert_eq!(m.next_word_start(13), 20);
        assert_eq!(m.previous_word_start(24), 23);
        assert_eq!(m.previous_word_start(20), 13);
        assert_eq!(m.previous_word_start(13), 11);
        assert_eq!(m.previous_word_start(4), 0);
        assert_eq!(m.previous_word_start(0), 0);
        let mut m = model("cd C:\\src");
        m.delete_backward(Granularity::Word);
        assert_eq!(m.text(), "cd C:\\");
        m.move_to(0, false);
        m.delete_forward(Granularity::Word);
        assert_eq!(m.text(), "C:\\");
    }

    #[test]
    fn a_double_click_selects_a_run_of_one_class() {
        let m = model("git commit --amend");
        assert_eq!(m.word_at(5), 4..10);
        assert_eq!(m.word_at(3), 3..4);
        assert_eq!(m.word_at(12), 11..13);
        assert_eq!(m.word_at(18), 13..18);
        assert_eq!(model("").word_at(0), 0..0);
    }

    #[test]
    fn lines_and_vertical_movement_keep_the_column() {
        let m = model("abc\nx\nhello");
        assert_eq!(m.line_start(5), 4);
        assert_eq!(m.line_end(4), 5);
        assert_eq!(m.line_end(7), 11);
        assert_eq!(m.vertical_offset(2, true), None);
        assert_eq!(m.vertical_offset(2, false), Some(5));
        assert_eq!(m.vertical_offset(5, false), Some(7));
        assert_eq!(m.vertical_offset(9, true), Some(5));
        assert_eq!(m.vertical_offset(9, false), None);
    }

    #[test]
    fn typing_is_one_undo_step_per_word() {
        let mut m = EditorModel::new();
        for c in "ls -la".chars() {
            m.insert(&c.to_string(), EditKind::Typing);
        }
        assert!(m.undo());
        assert_eq!(m.text(), "ls ");
        assert!(m.undo());
        assert_eq!(m.text(), "");
        assert!(!m.undo());
        assert!(m.redo());
        assert!(m.redo());
        assert_eq!(m.text(), "ls -la");
        assert!(!m.redo());
    }

    #[test]
    fn a_new_edit_forgets_redo_and_a_move_ends_a_group() {
        let mut m = EditorModel::new();
        m.insert("a", EditKind::Typing);
        m.insert("b", EditKind::Typing);
        m.move_to(0, false);
        m.insert("c", EditKind::Typing);
        assert_eq!(m.text(), "cab");
        assert!(m.undo());
        assert_eq!(m.text(), "ab");
        m.insert("x", EditKind::Other);
        assert!(!m.redo());
    }

    #[test]
    fn a_composition_is_marked_and_its_commit_is_one_undo_step() {
        let mut m = model("x ");
        m.set_marked(None, "に", None);
        assert_eq!(m.marked(), Some(2..5));
        m.set_marked(None, "にほ", Some(6..6));
        assert_eq!(m.text(), "x にほ");
        assert_eq!(m.marked(), Some(2..8));
        assert_eq!(m.head(), 8);
        m.set_marked(None, "日本", Some(0..6));
        assert_eq!((m.anchor(), m.head()), (2, 8));
        m.commit(None, "日本");
        assert_eq!(m.text(), "x 日本");
        assert_eq!(m.marked(), None);
        assert_eq!(m.head(), 8);
        assert!(m.undo());
        assert_eq!(m.text(), "x ");
    }

    #[test]
    fn an_empty_composition_ends_it() {
        let mut m = model("a");
        m.set_marked(None, "ㅎ", None);
        m.set_marked(None, "", None);
        assert_eq!(m.text(), "a");
        assert_eq!(m.marked(), None);
    }

    #[test]
    fn the_text_is_bounded() {
        let mut m = EditorModel::new();
        let big = "é".repeat(MAX_TEXT_BYTES);
        m.insert(&big, EditKind::Other);
        assert!(m.text().len() <= MAX_TEXT_BYTES);
        assert!(m.text().len() >= MAX_TEXT_BYTES - 1);
        m.insert("more", EditKind::Typing);
        assert!(m.text().len() <= MAX_TEXT_BYTES);
    }

    #[test]
    fn undo_memory_is_bounded() {
        let mut m = EditorModel::new();
        let line = "x".repeat(64 * 1024);
        for _ in 0..300 {
            m.insert(&line, EditKind::Other);
            m.set_text("");
        }
        assert!(m.undo.len() <= MAX_UNDO_STEPS);
        let bytes: usize = m.undo.iter().map(|s| s.text.len()).sum();
        assert!(bytes <= MAX_UNDO_BYTES + line.len());
    }

    #[test]
    fn utf16_offsets_round_trip() {
        let text = "a😀b日";
        assert_eq!(utf8_to_utf16(text, 5), 3);
        assert_eq!(utf16_to_utf8(text, 3), 5);
        assert_eq!(utf16_to_utf8(text, 99), text.len());
        assert_eq!(range_to_utf16(text, &(1..6)), 1..4);
        assert_eq!(range_from_utf16(text, &(1..4)), 1..6);
        // An offset inside a character is moved back to its start.
        assert_eq!(utf8_to_utf16(text, 2), 1);
    }

    #[test]
    fn offsets_from_outside_are_clamped_to_boundaries() {
        let mut m = model("日本");
        m.move_to(4, false);
        assert_eq!(m.head(), 3);
        m.select(1..99, false);
        assert_eq!(m.selection(), 0..6);
        m.replace(2..4, "x", EditKind::Other);
        assert_eq!(m.text(), "x本");
    }
}
