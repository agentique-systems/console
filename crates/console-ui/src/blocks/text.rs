//! Untrusted text, made safe to show (spec §13.2, §5.4 rule 5, §8.2, ADR-021 §4).
//!
//! Command text, working directories, kind ids and fallback texts come from the terminal byte
//! stream or from a producer. The chrome shows them as plain text and nothing else: nothing in
//! them is interpreted. Three things could still hurt a reader or the application, and all are
//! handled here:
//!
//! * **Characters that are not seen.** Bidirectional controls reorder the text around them
//!   (`U+202E` shows `exe.txt` for `txt.exe`), and zero-width characters hide a difference
//!   between two strings. Each such character is replaced by a visible mark such as `⟨U+202E⟩`.
//! * **Text that is cut without saying so.** Every cut is marked with [`TRUNCATION_MARK`] or
//!   [`CLUSTER_CUT_MARK`], or counted in [`DisplayCommand::hidden_lines`].
//! * **Text without end.** A fallback text may be 1 MB (spec §8.2), and one grapheme cluster
//!   may be a letter with ten thousand combining marks, which is one column wide. So text is
//!   bounded in every unit that costs something:
//!
//!   | Limit | Bounds |
//!   |---|---|
//!   | `max_lines`, `max_cols` (arguments) | the room the text takes |
//!   | [`MAX_CLUSTER_CODE_POINTS`] | how high marks can be stacked on one base character |
//!   | [`MAX_LINE_BYTES`] | the size of one shown line, whatever its width in columns |
//!   | [`MAX_LABEL_BYTES`] | the size of an accessible label |
//!   | [`MAX_LINE_SCAN_BYTES`], [`MAX_TEXT_SCAN_BYTES`] | the input that is read at all |
//!
//!   The work is proportional to what is shown, not to what was received: a line is segmented
//!   only until it is full, and text behind the scan limits is never looked at.
//!
//! The functions never change the text they are given: the caller keeps the original for
//! `CopyCommand` and `Rerun`.

use std::borrow::Cow;

use console_domain::EnvPath;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// What ends (or starts) a line that was cut.
pub const TRUNCATION_MARK: &str = "…";

/// What follows a grapheme cluster that had more than [`MAX_CLUSTER_CODE_POINTS`] code points:
/// the rest of the cluster is not shown.
pub const CLUSTER_CUT_MARK: &str = "⟨+⟩";

/// Distance between tab stops, in columns, when a TAB in command text is shown.
pub const TAB_WIDTH: usize = 4;

/// Code points of one grapheme cluster that are shown. A cluster is one column wide however
/// many combining marks it has, and the marks are drawn above and below the line; this bounds
/// the stack. Ordinary text has at most a few code points per cluster.
pub const MAX_CLUSTER_CODE_POINTS: usize = 8;

/// Bytes of one shown line, the truncation mark included. The column limit alone does not
/// bound the size of a line: a column may hold several code points.
pub const MAX_LINE_BYTES: usize = 1024;

/// Bytes of one line that are read. A line is full long before, unless it consists of code
/// points that are dropped; what is behind this limit is cut like any other overflow.
pub const MAX_LINE_SCAN_BYTES: usize = 4 * MAX_LINE_BYTES;

/// Bytes of a multi-line text that are read. Lines behind this limit are neither shown nor
/// counted; see [`DisplayCommand::unread_rest`].
pub const MAX_TEXT_SCAN_BYTES: usize = 64 * 1024;

/// Bytes of an accessible label. A label is rebuilt into the accessibility tree on every frame
/// while assistive technology is connected.
pub const MAX_LABEL_BYTES: usize = 4096;

/// Command text prepared for display by [`display_command`] (spec §4.6, §13.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplayCommand {
    /// The lines to show, in order. No line is wider than the column limit or larger than
    /// [`MAX_LINE_BYTES`], hidden characters are replaced by visible marks, and tabs are
    /// expanded to spaces.
    pub lines: Vec<String>,
    /// How many lines of the text follow the shown ones and are not shown.
    pub hidden_lines: usize,
    /// True when at least one shown line was cut; that line ends with [`TRUNCATION_MARK`].
    pub clipped: bool,
    /// True when the text is larger than [`MAX_TEXT_SCAN_BYTES`]. Only its start was read:
    /// [`hidden_lines`](Self::hidden_lines) counts the lines found there, and more may follow.
    pub unread_rest: bool,
}

impl DisplayCommand {
    /// True when there is no text at all: nothing is shown and nothing is hidden.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.hidden_lines == 0
    }

    /// True when the shown lines are not the whole text.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.clipped || self.hidden_lines > 0
    }

    /// The note that stands for the hidden lines, for example `… 3 more lines`, or
    /// `… at least 3 more lines` when the text was not read to its end; `None` when every
    /// line is shown.
    #[must_use]
    pub fn hidden_lines_note(&self) -> Option<String> {
        let at_least = if self.unread_rest { "at least " } else { "" };
        match self.hidden_lines {
            0 => None,
            1 => Some(format!("{TRUNCATION_MARK} {at_least}1 more line")),
            count => Some(format!("{TRUNCATION_MARK} {at_least}{count} more lines")),
        }
    }
}

/// Prepares command text, or any other untrusted multi-line text, for display (spec §13.2:
/// "sanitised, length-limited, never interpreted").
///
/// * Line feeds separate lines (ADR-021 §4); line feeds at the end of the text are dropped.
///   At most `max_lines` lines are shown and the rest are counted in
///   [`DisplayCommand::hidden_lines`].
/// * A TAB becomes spaces up to the next tab stop ([`TAB_WIDTH`]), so tokens stay apart.
/// * Characters that are not seen become visible marks such as `⟨U+202E⟩`: control
///   characters that are still in the text, bidirectional controls, zero-width and other
///   invisible format characters, variation selectors that do not follow an emoji, and any
///   character that stands alone and has no width.
/// * A grapheme cluster keeps its first [`MAX_CLUSTER_CODE_POINTS`] code points; if it had
///   more, [`CLUSTER_CUT_MARK`] follows it.
/// * A line wider than `max_cols` terminal columns, or larger than [`MAX_LINE_BYTES`], is cut
///   and ends with [`TRUNCATION_MARK`]; the mark is inside both limits. A visible mark is
///   never cut in half.
/// * At most [`MAX_TEXT_SCAN_BYTES`] of the text and [`MAX_LINE_SCAN_BYTES`] of a line are
///   read. A line is segmented only until it is full.
///
/// Empty text gives an empty result: the header then shows no command line at all.
#[must_use]
pub fn display_command(text: &str, max_lines: usize, max_cols: usize) -> DisplayCommand {
    display_counted(text, max_lines, max_cols).0
}

/// [`display_command`] for the body of a box that has its own title and frame, such as the
/// fallback text of an error block (spec §8.2): the same bounds and marks, except that a
/// zero-width joiner or non-joiner (U+200D, U+200C) **inside** a grapheme cluster is shown
/// as itself, so that `👩‍💻` is one emoji and joined scripts are written as they are. There
/// it cannot make text pass for what Console asserts (a trust label, a header field). A
/// joiner that stands alone, and every other hidden character, is still marked. Command
/// text in a header keeps [`display_command`].
#[must_use]
pub fn display_body(text: &str, max_lines: usize, max_cols: usize) -> DisplayCommand {
    display_with(text, max_lines, max_cols, Joiners::Keep).0
}

/// What a joiner inside a grapheme cluster becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Joiners {
    /// A visible mark, like any other hidden character.
    Mark,
    /// Itself: the cluster is drawn as the joiner makes it.
    Keep,
}

/// How much of its input a call looked at. Read by the tests, which pin the bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(not(test), allow(dead_code))]
struct Work {
    /// Bytes of the text that were handed to any scan: the splitting into lines included.
    bytes_read: usize,
    /// Grapheme clusters that were segmented.
    clusters: usize,
}

/// [`display_command`], and how much of the text it read.
fn display_counted(text: &str, max_lines: usize, max_cols: usize) -> (DisplayCommand, Work) {
    display_with(text, max_lines, max_cols, Joiners::Mark)
}

/// [`display_command`] or [`display_body`], as `joiners` says, and how much it read.
fn display_with(
    text: &str,
    max_lines: usize,
    max_cols: usize,
    joiners: Joiners,
) -> (DisplayCommand, Work) {
    let window = prefix(text, MAX_TEXT_SCAN_BYTES);
    let unread_rest = window.len() < text.len();
    // Line feeds at the end of the text are not lines of their own. With unread text behind
    // the window, the end of the window is not the end of the text.
    let window = if unread_rest { window } else { window.trim_end_matches('\n') };

    let mut work = Work { bytes_read: window.len(), clusters: 0 };
    let mut shown = DisplayCommand { unread_rest, ..DisplayCommand::default() };
    if window.is_empty() {
        return (shown, work);
    }

    let mut lines = window.split('\n').peekable();
    while let Some(line) = lines.next() {
        if shown.lines.len() >= max_lines {
            shown.hidden_lines = 1 + lines.by_ref().count();
            break;
        }
        // The last line of a window that is not the whole text goes on behind the window.
        let goes_on = unread_rest && lines.peek().is_none();
        let fitted = fit_start(line, max_cols, Tabs::Expand, joiners, goes_on);
        work.clusters += fitted.clusters;
        shown.clipped |= fitted.cut;
        shown.lines.push(fitted.text);
    }
    (shown, work)
}

/// A working directory as one line of at most `max_cols` columns (spec §4.6, §13.2).
///
/// The path is shown in the syntax of its own environment and is never translated (spec
/// §11.3). It is bounded and its hidden characters are marked as in [`display_command`]; a
/// line feed or a TAB in a path is marked too, because a path is one line. A path that is too
/// long keeps its end, which names the directory, and starts with [`TRUNCATION_MARK`].
///
/// Only the end of a path is shown, so only its end is read: at most
/// [`MAX_LINE_SCAN_BYTES`], also of a host path, which has to be decoded first.
#[must_use]
pub fn display_cwd(path: &EnvPath, max_cols: usize) -> String {
    match path {
        EnvPath::Wsl { path, .. } => fit_end(path, max_cols, false).text,
        EnvPath::Host(path) => {
            // The platform's encoding of a path is UTF-8 with, at most, some sequences that
            // are not; those become U+FFFD, as in `Path::to_string_lossy`.
            let bytes = path.as_os_str().as_encoded_bytes();
            let mut start = bytes.len().saturating_sub(MAX_LINE_SCAN_BYTES);
            // Not inside a character: continuation bytes are `10xxxxxx`.
            while start > 0 && start < bytes.len() && bytes[start] & 0xC0 == 0x80 {
                start += 1;
            }
            let tail: Cow<'_, str> = String::from_utf8_lossy(&bytes[start..]);
            fit_end(&tail, max_cols, start > 0).text
        }
    }
}

/// Untrusted text as one line of at most `max_cols` columns and [`MAX_LINE_BYTES`]: hidden
/// characters, line feeds and tabs become visible marks, and a line that is too long keeps
/// its start and ends with [`TRUNCATION_MARK`].
pub(crate) fn single_line(text: &str, max_cols: usize) -> String {
    fit_start(text, max_cols, Tabs::Mark, Joiners::Mark, false).text
}

/// `text`, or its start with [`TRUNCATION_MARK`] when it is larger than `max_bytes`. For
/// labels put together from parts that are each bounded already.
pub(crate) fn bound_bytes(mut text: String, max_bytes: usize) -> String {
    if text.len() > max_bytes {
        let keep = prefix(&text, max_bytes.saturating_sub(TRUNCATION_MARK.len())).len();
        text.truncate(keep);
        text.push_str(TRUNCATION_MARK);
    }
    text
}

/// What a TAB becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tabs {
    /// Spaces up to the next tab stop.
    Expand,
    /// A visible mark, like any other control character.
    Mark,
}

/// The longest prefix of `text` of at most `max_bytes` bytes.
fn prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The longest suffix of `text` of at most `max_bytes` bytes.
fn suffix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// A line that was fitted into its limits.
struct Fitted {
    text: String,
    /// Whether the line is not the whole input line.
    cut: bool,
    /// Grapheme clusters that were segmented to get there.
    clusters: usize,
}

/// Where the pieces of a line go: parts that are kept or dropped as a whole.
trait Pieces {
    /// The column the next piece starts at; decides the width of a tab.
    fn col(&self) -> usize;
    /// Takes a piece of `cols` columns. False when the line is full: the caller stops.
    fn add(&mut self, text: &str, cols: usize) -> bool;
}

/// A line that is filled from its start.
struct LineBuilder {
    line: String,
    cols: usize,
    max_cols: usize,
    /// Length of the longest start of `line` that leaves room for the truncation mark.
    cut_len: usize,
    /// Whether a piece did not fit.
    full: bool,
}

impl LineBuilder {
    fn new(max_cols: usize) -> Self {
        Self { line: String::new(), cols: 0, max_cols, cut_len: 0, full: false }
    }

    /// The line; cut and marked if a piece did not fit or the input `goes_on` unread.
    fn finish(mut self, goes_on: bool) -> (String, bool) {
        if !(self.full || goes_on) {
            return (self.line, false);
        }
        self.line.truncate(self.cut_len);
        if self.max_cols > 0 {
            self.line.push_str(TRUNCATION_MARK);
        }
        (self.line, true)
    }
}

impl Pieces for LineBuilder {
    fn col(&self) -> usize {
        self.cols
    }

    fn add(&mut self, text: &str, cols: usize) -> bool {
        let (cols, bytes) = (self.cols.saturating_add(cols), self.line.len() + text.len());
        if cols > self.max_cols || bytes > MAX_LINE_BYTES {
            self.full = true;
            return false;
        }
        self.line.push_str(text);
        self.cols = cols;
        if cols < self.max_cols && bytes + TRUNCATION_MARK.len() <= MAX_LINE_BYTES {
            self.cut_len = bytes;
        }
        true
    }
}

/// The pieces of one cluster, for a line that is filled from its end.
impl Pieces for Vec<(String, usize)> {
    fn col(&self) -> usize {
        // Only a tab that is expanded asks for the column, and such a line is filled from its
        // start.
        0
    }

    fn add(&mut self, text: &str, cols: usize) -> bool {
        self.push((text.to_owned(), cols));
        true
    }
}

/// Fits the start of `line` into `max_cols` columns and [`MAX_LINE_BYTES`]. `goes_on` says
/// that the input continues behind `line`, so the result is cut in any case.
///
/// Segmentation stops at the first piece that does not fit, and at most
/// [`MAX_LINE_SCAN_BYTES`] of the line are read.
fn fit_start(line: &str, max_cols: usize, tabs: Tabs, joiners: Joiners, goes_on: bool) -> Fitted {
    let window = prefix(line, MAX_LINE_SCAN_BYTES);
    let unread = window.len() < line.len();
    let mut builder = LineBuilder::new(max_cols);
    let mut clusters = 0;
    for cluster in window.graphemes(true) {
        clusters += 1;
        if !push_cluster(&mut builder, cluster, tabs, joiners) {
            break;
        }
    }
    let (text, cut) = builder.finish(unread || goes_on);
    Fitted { text, cut, clusters }
}

/// Fits the end of `line` into `max_cols` columns and [`MAX_LINE_BYTES`], reading it from its
/// end and at most [`MAX_LINE_SCAN_BYTES`] of it. Tabs are marked. `starts_before` says that
/// the input begins before `line`, so the result is cut in any case.
fn fit_end(line: &str, max_cols: usize, starts_before: bool) -> Fitted {
    let window = suffix(line, MAX_LINE_SCAN_BYTES);
    let unread = starts_before || window.len() < line.len();

    // The kept pieces, last piece first.
    let mut kept: Vec<String> = Vec::new();
    let (mut cols, mut bytes) = (0usize, 0usize);
    // How many of `kept` leave room for the truncation mark.
    let mut cut_count = 0;
    let mut full = false;
    let mut clusters = 0;
    let mut pieces: Vec<(String, usize)> = Vec::new();
    'line: for cluster in window.graphemes(true).rev() {
        clusters += 1;
        push_cluster(&mut pieces, cluster, Tabs::Mark, Joiners::Mark);
        for (text, piece_cols) in pieces.drain(..).rev() {
            let (next_cols, next_bytes) = (cols.saturating_add(piece_cols), bytes + text.len());
            if next_cols > max_cols || next_bytes > MAX_LINE_BYTES {
                full = true;
                break 'line;
            }
            (cols, bytes) = (next_cols, next_bytes);
            kept.push(text);
            if cols < max_cols && bytes + TRUNCATION_MARK.len() <= MAX_LINE_BYTES {
                cut_count = kept.len();
            }
        }
    }

    let cut = full || unread;
    let mut text = String::new();
    if cut {
        kept.truncate(cut_count);
        if max_cols > 0 {
            text.push_str(TRUNCATION_MARK);
        }
    }
    text.extend(kept.iter().rev().map(String::as_str));
    Fitted { text, cut, clusters }
}

/// Hands one grapheme cluster to `out` as pieces. False when `out` is full.
///
/// * A TAB is spaces or a mark, as `tabs` says.
/// * A character that is not seen becomes a visible mark of its own, so that it cannot hide
///   inside the cluster (a zero-width joiner between two letters). A cluster that consists of
///   one character without width is such a character, whatever it is.
/// * The other code points stay together, up to [`MAX_CLUSTER_CODE_POINTS`] of them; if more
///   were dropped, [`CLUSTER_CUT_MARK`] follows.
fn push_cluster(out: &mut impl Pieces, cluster: &str, tabs: Tabs, joiners: Joiners) -> bool {
    let mut chars = cluster.chars();
    let Some(first) = chars.next() else { return true };
    if chars.as_str().is_empty() {
        // One code point: nearly every cluster of ordinary text.
        return match first {
            '\t' if tabs == Tabs::Expand => {
                let cols = TAB_WIDTH - out.col() % TAB_WIDTH;
                out.add(&" ".repeat(cols), cols)
            }
            c if is_hidden(c) || is_variation_selector(c) => push_mark(out, c),
            c => match c.width() {
                Some(cols) if cols > 0 => out.add(cluster, cols),
                _ => push_mark(out, c),
            },
        };
    }

    let mut plain = String::new();
    let mut plain_count = 0usize;
    let mut dropped = false;
    let mut previous = None;
    for c in cluster.chars() {
        let kept_selector = is_emoji_selector(c) && previous.is_some_and(is_emoji_base);
        let kept_joiner = joiners == Joiners::Keep && matches!(c, '\u{200C}' | '\u{200D}');
        if (is_hidden(c) && !kept_joiner) || (is_variation_selector(c) && !kept_selector) {
            if !(push_plain(out, &mut plain) && push_mark(out, c)) {
                return false;
            }
        } else if plain_count < MAX_CLUSTER_CODE_POINTS {
            plain.push(c);
            plain_count += 1;
        } else {
            dropped = true;
        }
        previous = Some(c);
    }
    push_plain(out, &mut plain) && (!dropped || out.add(CLUSTER_CUT_MARK, 3))
}

/// Hands the collected plain code points of a cluster to `out` as one piece. Code points that
/// have no width together (combining marks left without their base) are marked one by one:
/// they would be drawn on whatever stands before them.
fn push_plain(out: &mut impl Pieces, plain: &mut String) -> bool {
    if plain.is_empty() {
        return true;
    }
    let fits = match plain.width() {
        0 => plain.chars().all(|c| push_mark(out, c)),
        cols => out.add(plain, cols),
    };
    plain.clear();
    fits
}

/// Hands the visible stand-in for a hidden character to `out`: its code point, as in
/// `⟨U+202E⟩`. Every character of a mark is one column wide.
fn push_mark(out: &mut impl Pieces, c: char) -> bool {
    let mark = format!("⟨U+{:04X}⟩", u32::from(c));
    out.add(&mark, mark.chars().count())
}

/// True for a character that is not seen where it stands but changes what is seen, or hides a
/// difference between two texts.
///
/// * C0 and C1 control characters. Segmentation already strips them from command text except
///   LF and TAB (ADR-021 §4); the chrome does not rely on that.
/// * Bidirectional controls: ALM, LRM, RLM, the embeddings and overrides `U+202A..=U+202E`,
///   and the isolates `U+2066..=U+2069`.
/// * Zero-width and invisible format characters: soft hyphen, combining grapheme joiner,
///   zero-width space, joiner and non-joiner, word joiner, the invisible operators, the
///   deprecated format characters, BOM, the Hangul and Khmer fillers, the Mongolian
///   separators and variation selectors, the specials `U+FFF0..=U+FFFB` (unassigned
///   ignorable code points and the interlinear annotation controls), the shorthand and
///   musical format controls, the tag characters, and the ideographic variation selectors
///   `U+E0100..=U+E01EF`.
/// * The line and paragraph separators `U+2028` and `U+2029`, which would break a line.
///
/// The variation selectors `U+FE00..=U+FE0F` depend on what they follow; see
/// [`is_variation_selector`]. A character that is not in this list and has no width is marked
/// when it stands alone ([`push_cluster`]). Look-alike letters and unusual spaces are not
/// hidden characters and are out of scope.
fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E007F}'
            | '\u{E0100}'..='\u{E01EF}'
    )
}

/// True for the variation selectors `U+FE00..=U+FE0F`. They are invisible and select a variant
/// of the character before them.
///
/// The rule: `U+FE0E` and `U+FE0F` directly after an emoji base stay, because they decide
/// between the text and the emoji form of that character. Every other use is marked: after a
/// letter or a digit a selector shows nothing and only makes two commands differ that look
/// the same.
fn is_variation_selector(c: char) -> bool {
    matches!(c, '\u{FE00}'..='\u{FE0F}')
}

/// True for the text and emoji presentation selectors, `U+FE0E` and `U+FE0F`.
fn is_emoji_selector(c: char) -> bool {
    matches!(c, '\u{FE0E}' | '\u{FE0F}')
}

/// True for a character that has an emoji form: the blocks and single characters that hold
/// the pictographic symbols. ASCII digits, `#` and `*` are left out on purpose: they are emoji
/// bases only for keycaps, and a selector after a digit of a command is not seen.
fn is_emoji_base(c: char) -> bool {
    matches!(
        c,
        '\u{00A9}'
            | '\u{00AE}'
            | '\u{203C}'
            | '\u{2049}'
            | '\u{2122}'
            | '\u{2139}'
            | '\u{2194}'..='\u{21AA}'
            | '\u{231A}'..='\u{23FF}'
            | '\u{24C2}'
            | '\u{25AA}'..='\u{25FE}'
            | '\u{2600}'..='\u{27BF}'
            | '\u{2934}'
            | '\u{2935}'
            | '\u{2B05}'..='\u{2B55}'
            | '\u{3030}'
            | '\u{303D}'
            | '\u{3297}'
            | '\u{3299}'
            | '\u{1F000}'..='\u{1FAFF}'
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn lines(text: &str, max_lines: usize, max_cols: usize) -> Vec<String> {
        display_command(text, max_lines, max_cols).lines
    }

    /// The width of a shown line, in columns.
    fn cols(line: &str) -> usize {
        line.width()
    }

    /// The end of `text` as one line, as a path is shown.
    fn line_end(text: &str, max_cols: usize) -> String {
        fit_end(text, max_cols, false).text
    }

    #[test]
    fn plain_text_is_shown_unchanged() {
        let shown = display_command("cargo test --workspace", 3, 80);
        assert_eq!(shown.lines, ["cargo test --workspace"]);
        assert_eq!(shown.hidden_lines, 0);
        assert!(!shown.clipped);
        assert!(!shown.is_truncated());
        assert!(!shown.is_empty());
        assert_eq!(shown.hidden_lines_note(), None);
    }

    #[test]
    fn empty_text_shows_no_line() {
        for text in ["", "\n", "\n\n\n"] {
            let shown = display_command(text, 3, 80);
            assert!(shown.is_empty(), "{text:?}");
            assert_eq!(shown, DisplayCommand::default());
        }
    }

    #[test]
    fn nothing_in_the_text_is_interpreted() {
        // Markup, escapes written out as text, shell syntax: all of it is just characters.
        let text = "echo '<b>$(rm -rf ~)</b>' \\e[31m \\n %s {0} &amp; `id`";
        assert_eq!(lines(text, 3, 200), [text]);
    }

    #[test]
    fn multi_line_text_keeps_its_lines() {
        let shown = display_command("for f in *; do\n  echo $f\n\ndone\n", 10, 80);
        assert_eq!(shown.lines, ["for f in *; do", "  echo $f", "", "done"]);
        assert_eq!(shown.hidden_lines, 0);
    }

    #[test]
    fn lines_beyond_the_limit_are_counted_not_shown() {
        let shown = display_command("one\ntwo\nthree\nfour\nfive", 2, 80);
        assert_eq!(shown.lines, ["one", "two"]);
        assert_eq!(shown.hidden_lines, 3);
        assert!(shown.is_truncated());
        assert!(!shown.clipped);
        assert_eq!(shown.hidden_lines_note().as_deref(), Some("… 3 more lines"));

        let shown = display_command("one\ntwo", 1, 80);
        assert_eq!(shown.hidden_lines_note().as_deref(), Some("… 1 more line"));

        // No line may be shown at all; the text is still not "absent".
        let shown = display_command("one\ntwo", 0, 80);
        assert!(shown.lines.is_empty());
        assert_eq!(shown.hidden_lines, 2);
        assert!(!shown.is_empty());
    }

    #[test]
    fn a_long_line_is_cut_with_a_mark_inside_the_limit() {
        let text = "x".repeat(4096);
        let shown = display_command(&text, 3, 40);
        assert_eq!(shown.lines.len(), 1);
        assert!(shown.clipped);
        assert!(shown.is_truncated());
        assert_eq!(shown.lines[0], format!("{}…", "x".repeat(39)));
        assert_eq!(cols(&shown.lines[0]), 40);

        // A line that fits exactly is not cut.
        let shown = display_command(&"x".repeat(40), 3, 40);
        assert!(!shown.clipped);
        assert_eq!(shown.lines[0], "x".repeat(40));
    }

    #[test]
    fn only_the_long_lines_are_cut() {
        let shown = display_command("short\nthis line is too long", 3, 10);
        assert_eq!(shown.lines, ["short", "this line…"]);
        assert!(shown.clipped);
    }

    #[test]
    fn wide_characters_count_two_columns_and_are_not_split() {
        // Each of the five characters is two columns wide: 10 columns in all.
        assert_eq!(lines("日本語の文", 1, 10), ["日本語の文"]);
        // Nine columns: four characters would take eight and leave one for the mark.
        assert_eq!(lines("日本語の文", 1, 9), ["日本語の…"]);
        // Eight columns: seven are left for text, which is three characters.
        let cut = lines("日本語の文", 1, 8);
        assert_eq!(cut, ["日本語…"]);
        assert!(cols(&cut[0]) <= 8);
        // A cluster of several code points stays whole.
        assert_eq!(lines("e\u{301}e\u{301}e\u{301}", 1, 2), ["e\u{301}…"]);
    }

    #[test]
    fn tabs_become_spaces_up_to_the_next_tab_stop() {
        assert_eq!(lines("a\tb", 1, 80), ["a   b"]);
        assert_eq!(lines("abcd\tb", 1, 80), ["abcd    b"]);
        assert_eq!(lines("\tmake\tall", 1, 80), ["    make    all"]);
        // The expansion counts against the column limit, and is kept or dropped as a whole.
        assert_eq!(lines("a\tb", 1, 5), ["a   b"]);
        assert_eq!(lines("a\tb", 1, 4), ["a…"]);
    }

    #[test]
    fn bidirectional_controls_are_made_visible() {
        // The classic: with U+202E this is displayed as "evil exe.txt" by a renderer that
        // obeys the override, while the file is "evil txt.exe".
        let shown = display_command("open evil\u{202E}txt.exe", 1, 80);
        assert_eq!(shown.lines, ["open evil⟨U+202E⟩txt.exe"]);

        let controls = [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        for control in controls {
            let shown = lines(&format!("a{control}b"), 1, 80);
            assert_eq!(shown, [format!("a⟨U+{:04X}⟩b", u32::from(control))]);
            assert!(!shown[0].contains(control), "U+{:04X} is still there", u32::from(control));
        }
    }

    /// A box's body draws a joiner inside a character as itself; everything else hidden is
    /// marked as in command text, and command text keeps marking joiners.
    #[test]
    fn a_body_keeps_joiners_inside_a_character() {
        let body = |text: &str| display_body(text, 3, 80).lines;
        assert_eq!(body("👩\u{200D}💻 at work"), ["👩\u{200D}💻 at work"]);
        assert_eq!(body("a\u{200C}b"), ["a\u{200C}b"]);
        assert_eq!(lines("👩\u{200D}💻", 1, 80), ["👩⟨U+200D⟩💻"], "command text marks it");
        // A joiner that stands alone has nothing to join: marked.
        assert_eq!(body("\u{200D}x"), ["⟨U+200D⟩x"]);
        // Every other hidden character is marked in a body too.
        for c in ['\u{200B}', '\u{200E}', '\u{200F}', '\u{202E}', '\u{2066}', '\u{FEFF}'] {
            assert_eq!(body(&format!("a{c}b")), [format!("a⟨U+{:04X}⟩b", u32::from(c))]);
        }
    }

    #[test]
    fn zero_width_characters_are_made_visible() {
        // "rm" and "r<ZWSP>m" look the same and are different commands.
        assert_eq!(lines("r\u{200B}m -rf", 1, 80), ["r⟨U+200B⟩m -rf"]);

        let hidden = [
            '\u{00AD}',
            '\u{034F}',
            '\u{180E}',
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{2060}',
            '\u{2063}',
            '\u{FEFF}',
            '\u{3164}',
            '\u{2028}',
            '\u{2029}',
            '\u{E0041}',
        ];
        for c in hidden {
            let shown = lines(&format!("a{c}b"), 1, 80);
            assert_eq!(shown, [format!("a⟨U+{:04X}⟩b", u32::from(c))]);
        }

        // A joiner inside an emoji sequence is shown too: the sequence is taken apart.
        assert_eq!(lines("👩\u{200D}💻", 1, 80), ["👩⟨U+200D⟩💻"]);
    }

    #[test]
    fn control_characters_that_were_not_stripped_are_made_visible() {
        assert_eq!(lines("a\u{1B}[31mb", 1, 80), ["a⟨U+001B⟩[31mb"]);
        assert_eq!(lines("a\rb", 1, 80), ["a⟨U+000D⟩b"]);
        assert_eq!(lines("a\r\nb", 2, 80), ["a⟨U+000D⟩", "b"]);
        assert_eq!(lines("a\u{0}\u{7F}\u{9B}b", 1, 80), ["a⟨U+0000⟩⟨U+007F⟩⟨U+009B⟩b"]);
    }

    #[test]
    fn ordinary_characters_are_never_marked() {
        let text = "ls -la ~/été/日本 🙂 «a» – ½ ♥\u{FE0F} äöü";
        assert_eq!(lines(text, 1, 200), [text]);
    }

    #[test]
    fn a_visible_mark_is_never_cut_in_half() {
        // "ab" + an 8-column mark + "cd": 12 columns.
        let text = "ab\u{202E}cd";
        assert_eq!(lines(text, 1, 12), ["ab⟨U+202E⟩cd"]);
        // 11 columns leave 10 for text: "ab" and the mark fit, "c" does not.
        assert_eq!(lines(text, 1, 11), ["ab⟨U+202E⟩…"]);
        // 10 columns leave 9: the mark does not fit after "ab" and is dropped whole.
        assert_eq!(lines(text, 1, 10), ["ab…"]);
        assert_eq!(lines(text, 1, 3), ["ab…"]);
        assert_eq!(lines(text, 1, 1), ["…"]);
        assert_eq!(lines(text, 1, 0), [""]);
    }

    #[test]
    fn the_column_limit_holds_for_every_width() {
        let text = "git commit\t-m '日本語 \u{202E}message\u{200B}' && echo done";
        let full = cols(&lines(text, 1, usize::MAX)[0]);
        for max_cols in 0..=full + 2 {
            let shown = display_command(text, 1, max_cols);
            let line = &shown.lines[0];
            assert!(cols(line) <= max_cols, "{max_cols}: {line:?}");
            assert_eq!(shown.clipped, max_cols < full, "{max_cols}");
            assert_eq!(line.ends_with(TRUNCATION_MARK), shown.clipped && max_cols > 0);
        }
    }

    #[test]
    fn the_output_is_bounded_whatever_the_input() {
        // The function borrows the text, so the caller's copy, which `CopyCommand` uses, is
        // untouched by construction. This pins the bound on what is shown.
        let text = format!("{}\n", "long line ".repeat(410)).repeat(3);
        assert!(text.len() > 4096);
        let shown = display_command(&text, 3, 200);
        assert_eq!(shown.lines.len(), 3);
        assert!(shown.lines.iter().all(|line| cols(line) <= 200));
    }

    #[test]
    fn working_directories_are_one_line() {
        let host = EnvPath::Host(PathBuf::from("C:\\src\\console"));
        assert_eq!(display_cwd(&host, 80), "C:\\src\\console");

        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u/app".into() };
        assert_eq!(display_cwd(&wsl, 80), "/home/u/app", "the path is not translated");

        // A long path keeps its end.
        let deep = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/a/b/c/d/e/f/g/console".into() };
        assert_eq!(display_cwd(&deep, 12), "…f/g/console");
        assert_eq!(display_cwd(&deep, 12).width(), 12);

        // A path is untrusted too (OSC 7 from a remote host), and it is one line.
        let odd = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/tmp/a\u{202E}b\nc\td".into() };
        assert_eq!(display_cwd(&odd, 80), "/tmp/a⟨U+202E⟩b⟨U+000A⟩c⟨U+0009⟩d");
    }

    #[test]
    fn single_lines_mark_the_side_that_was_cut() {
        assert_eq!(single_line("abcdefgh", 5), "abcd…");
        assert_eq!(line_end("abcdefgh", 5), "…efgh");
        assert_eq!(line_end("abcdefgh", 8), "abcdefgh");
        assert_eq!(line_end("abcdefgh", 0), "");
        // A mark is kept or dropped as a whole from this side too.
        assert_eq!(line_end("ab\u{202E}cd", 11), "…⟨U+202E⟩cd");
        assert_eq!(line_end("ab\u{202E}cd", 10), "…cd");
    }

    // --- variation selectors and marks without a base ------------------------------------------

    #[test]
    fn variation_selectors_stay_only_after_an_emoji() {
        // Text and emoji presentation of a pictographic character: part of that character.
        let emoji = "♥\u{FE0F} ☺\u{FE0E} ⚠\u{FE0F}";
        assert_eq!(lines(emoji, 1, 80), [emoji]);

        // After a letter or a digit a selector shows nothing: two commands that look the same.
        assert_eq!(lines("a\u{FE0F}b", 1, 80), ["a⟨U+FE0F⟩b"]);
        assert_eq!(lines("rm 1\u{FE0F}", 1, 80), ["rm 1⟨U+FE0F⟩"]);
        assert_eq!(lines("a\u{FE00}", 1, 80), ["a⟨U+FE00⟩"]);
        // Only the two presentation selectors belong to an emoji.
        assert_eq!(lines("♥\u{FE00}", 1, 80), ["♥⟨U+FE00⟩"]);
        // A selector with nothing before it.
        assert_eq!(lines("\u{FE0F}x", 1, 80), ["⟨U+FE0F⟩x"]);
        // Ideographic variation selectors and the unassigned specials are always marked.
        assert_eq!(lines("葛\u{E0100}", 1, 80), ["葛⟨U+E0100⟩"]);
        assert_eq!(lines("葛\u{E01EF}", 1, 80), ["葛⟨U+E01EF⟩"]);
        for c in ['\u{FFF0}', '\u{FFF4}', '\u{FFF8}', '\u{FFF9}', '\u{FFFB}'] {
            assert_eq!(lines(&format!("a{c}b"), 1, 80), [format!("a⟨U+{:04X}⟩b", u32::from(c))]);
        }
    }

    #[test]
    fn marks_without_a_base_are_made_visible() {
        // A combining mark at the start of a line would be drawn on what stands before it.
        assert_eq!(lines("\u{301}x", 1, 80), ["⟨U+0301⟩x"]);
        // Marks whose base is cut off from them by a hidden character.
        assert_eq!(lines("a\u{034F}\u{301}\u{302}", 1, 80), ["a⟨U+034F⟩⟨U+0301⟩⟨U+0302⟩"]);
        // A code point without width that is in no list, standing alone.
        assert_eq!(lines("a\u{E0080}b", 1, 80), ["a⟨U+E0080⟩b"]);
    }

    // --- bounds: clusters, bytes, and how much is read (spec §8.2, §13.2) -----------------------

    #[test]
    fn a_cluster_keeps_only_its_first_code_points() {
        let kept = format!("a{}", "\u{301}".repeat(MAX_CLUSTER_CODE_POINTS - 1));

        // "Zalgo": one base character with ten thousand combining marks is one cluster, one
        // column wide, and 20 kB large.
        let zalgo = format!("a{}b", "\u{301}".repeat(10_000));
        let (shown, work) = display_counted(&zalgo, 3, 80);
        assert_eq!(shown.lines, [format!("{kept}{CLUSTER_CUT_MARK}{TRUNCATION_MARK}")]);
        assert!(shown.clipped, "the line was not read to its end, and says so");
        assert_eq!(work.clusters, 1);
        assert_eq!(shown.lines[0].chars().count(), MAX_CLUSTER_CODE_POINTS + 3 + 1);

        // A cluster that ends inside the scan limit: the text after it is still shown.
        let short = format!("a{}b", "\u{301}".repeat(100));
        assert_eq!(lines(&short, 1, 80), [format!("{kept}{CLUSTER_CUT_MARK}b")]);
        // The mark takes columns like any other piece: 1 + 3 + 1.
        assert_eq!(lines(&short, 1, 5), [format!("{kept}{CLUSTER_CUT_MARK}b")]);
        assert_eq!(lines(&short, 1, 4), [format!("{kept}{TRUNCATION_MARK}")]);

        // Up to the limit nothing is dropped and nothing is marked.
        let most = format!("{kept}b");
        assert_eq!(lines(&most, 1, 80), [most.as_str()]);

        // The same from the other end of a line. There the base of the long cluster is behind
        // the scan limit: what is left are marks without a base, which are shown as such.
        assert_eq!(line_end(&short, 80), format!("{kept}{CLUSTER_CUT_MARK}b"));
        assert_eq!(
            line_end(&zalgo, 80),
            format!(
                "{TRUNCATION_MARK}{}{CLUSTER_CUT_MARK}b",
                "⟨U+0301⟩".repeat(MAX_CLUSTER_CODE_POINTS)
            )
        );
    }

    #[test]
    fn hidden_characters_cannot_pile_up_in_one_cluster() {
        // One base with thousands of joiners: every joiner is a mark of eight columns, so the
        // column limit ends the line.
        let text = format!("a{}b", "\u{200D}".repeat(5_000));
        let (shown, work) = display_counted(&text, 1, 40);
        assert_eq!(shown.lines, [format!("a{}…", "⟨U+200D⟩".repeat(4))]);
        assert_eq!(work.clusters, 1);
    }

    #[test]
    fn a_line_is_bounded_in_bytes_whatever_its_width() {
        // Every column holds a base character with seven marks: 15 bytes in one column.
        let heavy = format!("e{}", "\u{301}".repeat(7)).repeat(1_000);
        let shown = display_command(&heavy, 1, 200);
        let line = &shown.lines[0];
        assert!(shown.clipped);
        assert!(line.len() <= MAX_LINE_BYTES, "{} bytes", line.len());
        assert!(line.len() > MAX_LINE_BYTES - 16, "the line is filled up to the limit");
        assert!(line.ends_with(TRUNCATION_MARK));
        assert!(cols(line) < 200, "the byte limit ended the line before the column limit");

        let kept_end = line_end(&heavy, 200);
        assert!(kept_end.len() <= MAX_LINE_BYTES, "{} bytes", kept_end.len());
        assert!(kept_end.len() > MAX_LINE_BYTES - 16);
        assert!(kept_end.starts_with(TRUNCATION_MARK));

        // Without a column limit the byte limit is the only one.
        let plain = display_command(&"x".repeat(10_000), 1, usize::MAX);
        assert_eq!(plain.lines[0].len(), MAX_LINE_BYTES);
        assert!(plain.lines[0].ends_with(TRUNCATION_MARK));
    }

    #[test]
    fn a_megabyte_line_is_not_read_past_the_budget() {
        let text = "x".repeat(1 << 20);
        let (shown, work) = display_counted(&text, 20, 200);
        assert_eq!(shown.lines, [format!("{}…", "x".repeat(199))]);
        assert!(shown.clipped);
        assert!(shown.unread_rest);
        assert_eq!(shown.hidden_lines, 0);
        // The work is that of the 200 columns shown, not of the megabyte received.
        assert_eq!(work.clusters, 201, "segmentation stops at the first cluster that does not fit");
        assert!(work.bytes_read <= MAX_TEXT_SCAN_BYTES, "{} bytes read", work.bytes_read);

        // The same line as a path: read from its end, and no further.
        let fitted = fit_end(&text, 60, false);
        assert_eq!(fitted.text, format!("…{}", "x".repeat(59)));
        assert_eq!(fitted.clusters, 61);

        // A host path is decoded before it is shown: only its end is.
        let host = EnvPath::Host(PathBuf::from(format!("{}/日本/end", "/x".repeat(1 << 19))));
        assert_eq!(display_cwd(&host, 12), "…/x/日本/end");
        // A path inside the limit is not marked as cut.
        let host = EnvPath::Host(PathBuf::from("/日本/end"));
        assert_eq!(display_cwd(&host, 12), "/日本/end");
        // The window may begin inside a character of the path; the path is still shown.
        let path = format!("{}/en", "日".repeat(MAX_LINE_SCAN_BYTES));
        assert_eq!((path.len() - MAX_LINE_SCAN_BYTES) % 3, 2, "the limit falls inside a 日");
        assert_eq!(display_cwd(&EnvPath::Host(PathBuf::from(path)), 9), "…日日/en");
    }

    #[test]
    fn many_lines_are_counted_only_inside_the_scan_limit() {
        // 1.3 MB of five-byte lines.
        let text = "line\n".repeat(1 << 18);
        let (shown, work) = display_counted(&text, 3, 80);
        assert_eq!(shown.lines, ["line", "line", "line"]);
        assert!(!shown.clipped);
        assert!(shown.unread_rest);
        // The lines inside the limit, the cut one at its end included, less the three shown.
        assert_eq!(shown.hidden_lines, MAX_TEXT_SCAN_BYTES / 5 + 1 - 3);
        assert_eq!(shown.hidden_lines_note().as_deref(), Some("… at least 13105 more lines"));
        assert_eq!(work.bytes_read, MAX_TEXT_SCAN_BYTES);
        assert_eq!(work.clusters, 3 * 4, "only the shown lines are segmented");

        // A text inside the limit is counted exactly.
        let shown = display_command(&"line\n".repeat(10), 3, 80);
        assert!(!shown.unread_rest);
        assert_eq!(shown.hidden_lines_note().as_deref(), Some("… 7 more lines"));
    }

    #[test]
    fn a_shown_line_that_goes_on_behind_the_scan_limit_is_marked() {
        // Two lines; the second one crosses the limit of the text.
        let text = format!("first\n{}", "y".repeat(MAX_TEXT_SCAN_BYTES));
        let shown = display_command(&text, 5, usize::MAX);
        assert!(shown.unread_rest);
        assert_eq!(shown.lines.len(), 2);
        assert_eq!(shown.lines[0], "first");
        assert!(shown.lines[1].ends_with(TRUNCATION_MARK));
        assert!(shown.clipped);

        // Even when what was read of it would fit.
        let text = format!("{}\nab", "y".repeat(MAX_TEXT_SCAN_BYTES - 3));
        let shown = display_command(&format!("{text}cdef"), 5_000, 80);
        assert_eq!(shown.lines.last().map(String::as_str), Some("ab…"));
    }

    #[test]
    fn text_behind_the_limits_cannot_change_what_is_shown() {
        // Behind the limit of the text.
        let head = format!("{}{}", "echo start\n".repeat(3), "x".repeat(MAX_TEXT_SCAN_BYTES));
        let harmless = format!("{head} and so on");
        let hostile = format!("{head}\nrm -rf /\u{202E}{}", "\u{301}".repeat(100_000));
        assert_eq!(display_command(&harmless, 5, 80), display_command(&hostile, 5, 80));

        // Behind the limit of a line.
        let head = format!("a{}", "\u{301}".repeat(MAX_LINE_SCAN_BYTES));
        let harmless = format!("{head}tail");
        let hostile = format!("{head}\u{202E}\t\u{200B}{}", "z".repeat(50_000));
        assert_eq!(display_command(&harmless, 1, 80), display_command(&hostile, 1, 80));
    }

    #[test]
    fn labels_are_cut_at_a_character_boundary() {
        assert_eq!(bound_bytes("abc".to_owned(), 3), "abc");
        assert_eq!(bound_bytes("abcdefgh".to_owned(), 6), "abc…");
        // Ten bytes leave seven for text: two characters of three bytes.
        assert_eq!(bound_bytes("日本語日本語".to_owned(), 10), "日本…");
        let long = bound_bytes("x".repeat(10_000), MAX_LABEL_BYTES);
        assert_eq!(long.len(), MAX_LABEL_BYTES);
        assert!(long.ends_with(TRUNCATION_MARK));
    }
}
