//! Untrusted text, made safe to show (spec §13.2, §5.4 rule 5, ADR-021 §4).
//!
//! Command text, working directories, kind ids and fallback texts come from the terminal byte
//! stream or from a producer. The chrome shows them as plain text and nothing else: nothing in
//! them is interpreted. Two things could still mislead a reader, and both are handled here:
//!
//! * **Characters that are not seen.** Bidirectional controls reorder the text around them
//!   (`U+202E` shows `exe.txt` for `txt.exe`), and zero-width characters hide a difference
//!   between two strings. Each such character is replaced by a visible mark such as `⟨U+202E⟩`.
//! * **Text that is cut without saying so.** Text is bounded in lines and in columns, and
//!   every cut is marked with [`TRUNCATION_MARK`] or counted in
//!   [`DisplayCommand::hidden_lines`].
//!
//! The functions never change the text they are given: the caller keeps the original for
//! `CopyCommand` and `Rerun`.

use std::borrow::Cow;

use console_domain::EnvPath;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// What ends (or starts) a line that was cut at the column limit.
pub const TRUNCATION_MARK: &str = "…";

/// Distance between tab stops, in columns, when a TAB in command text is shown.
pub const TAB_WIDTH: usize = 4;

/// Command text prepared for display by [`display_command`] (spec §4.6, §13.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DisplayCommand {
    /// The lines to show, in order. No line is wider than the column limit, hidden characters
    /// are replaced by visible marks, and tabs are expanded to spaces.
    pub lines: Vec<String>,
    /// How many lines of the text follow the shown ones and are not shown.
    pub hidden_lines: usize,
    /// True when at least one shown line was cut at the column limit; that line ends with
    /// [`TRUNCATION_MARK`].
    pub clipped: bool,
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

    /// The note that stands for the hidden lines, for example `… 3 more lines`; `None` when
    /// every line is shown.
    #[must_use]
    pub fn hidden_lines_note(&self) -> Option<String> {
        match self.hidden_lines {
            0 => None,
            1 => Some(format!("{TRUNCATION_MARK} 1 more line")),
            count => Some(format!("{TRUNCATION_MARK} {count} more lines")),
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
/// * Bidirectional controls, zero-width and other invisible format characters, and any
///   control character that is still in the text become visible marks such as `⟨U+202E⟩`.
/// * A line wider than `max_cols` terminal columns is cut and ends with [`TRUNCATION_MARK`];
///   the mark is inside the limit. A visible mark is never cut in half.
///
/// Empty text gives an empty result: the header then shows no command line at all.
#[must_use]
pub fn display_command(text: &str, max_lines: usize, max_cols: usize) -> DisplayCommand {
    let text = text.trim_end_matches('\n');
    let mut shown = DisplayCommand::default();
    if text.is_empty() {
        return shown;
    }
    for (index, line) in text.split('\n').enumerate() {
        if index >= max_lines {
            shown.hidden_lines += 1;
            continue;
        }
        let (line, clipped) = fit(&pieces(line, Tabs::Expand), max_cols, Keep::Start);
        shown.clipped |= clipped;
        shown.lines.push(line);
    }
    shown
}

/// A working directory as one line of at most `max_cols` columns (spec §4.6, §13.2).
///
/// The path is shown in the syntax of its own environment and is never translated (spec
/// §11.3). Hidden characters become visible marks, as in [`display_command`]; a line feed or a
/// TAB in a path is marked too, because a path is one line. A path that is too long keeps its
/// end, which names the directory, and starts with [`TRUNCATION_MARK`].
#[must_use]
pub fn display_cwd(path: &EnvPath, max_cols: usize) -> String {
    let text = match path {
        EnvPath::Host(path) => path.to_string_lossy(),
        EnvPath::Wsl { path, .. } => Cow::Borrowed(path.as_str()),
    };
    single_line(&text, max_cols, Keep::End)
}

/// Untrusted text as one line of at most `max_cols` columns: hidden characters, line feeds and
/// tabs become visible marks, and a cut is marked on the side that was cut.
pub(crate) fn single_line(text: &str, max_cols: usize, keep: Keep) -> String {
    fit(&pieces(text, Tabs::Mark), max_cols, keep).0
}

/// Which end of a line survives when the line is too wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    /// Keep the start; the mark is at the end.
    Start,
    /// Keep the end; the mark is at the start.
    End,
}

/// What a TAB becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tabs {
    /// Spaces up to the next tab stop.
    Expand,
    /// A visible mark, like any other control character.
    Mark,
}

/// A part of a line that is kept or dropped as a whole when the line is cut.
struct Piece<'a> {
    text: Cow<'a, str>,
    /// Width in terminal columns.
    cols: usize,
}

/// Splits one line into pieces: grapheme clusters, expanded tabs, and visible marks.
fn pieces(line: &str, tabs: Tabs) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut col = 0usize;
    for cluster in line.graphemes(true) {
        if cluster == "\t" && tabs == Tabs::Expand {
            let cols = TAB_WIDTH - col % TAB_WIDTH;
            col += cols;
            pieces.push(Piece { text: Cow::Owned(" ".repeat(cols)), cols });
        } else if cluster.chars().any(is_hidden) {
            // A cluster with a hidden character in it is taken apart, so that the character
            // cannot hide inside the cluster (a zero-width joiner between two letters).
            for c in cluster.chars() {
                let piece = if is_hidden(c) {
                    let mark = visible_mark(c);
                    let cols = mark.chars().count();
                    Piece { text: Cow::Owned(mark), cols }
                } else {
                    Piece { text: Cow::Owned(c.to_string()), cols: c.width().unwrap_or(0) }
                };
                col += piece.cols;
                pieces.push(piece);
            }
        } else {
            let cols = cluster.width();
            col += cols;
            pieces.push(Piece { text: Cow::Borrowed(cluster), cols });
        }
    }
    pieces
}

/// Joins `pieces` into a line of at most `max_cols` columns. Returns the line and whether it
/// was cut. The truncation mark takes one of the columns.
fn fit(pieces: &[Piece<'_>], max_cols: usize, keep: Keep) -> (String, bool) {
    let total: usize = pieces.iter().map(|piece| piece.cols).sum();
    if total <= max_cols {
        return (pieces.iter().map(|piece| piece.text.as_ref()).collect(), false);
    }
    let mark = if max_cols == 0 { "" } else { TRUNCATION_MARK };
    let budget = max_cols.saturating_sub(1);
    let mut used = 0usize;
    let fits = |piece: &&Piece<'_>| {
        used += piece.cols;
        used <= budget
    };
    let line = match keep {
        Keep::Start => {
            let mut line: String =
                pieces.iter().take_while(fits).map(|piece| piece.text.as_ref()).collect();
            line.push_str(mark);
            line
        }
        Keep::End => {
            let kept = pieces.iter().rev().take_while(fits).count();
            let mut line = mark.to_owned();
            line.extend(pieces[pieces.len() - kept..].iter().map(|piece| piece.text.as_ref()));
            line
        }
    };
    (line, true)
}

/// The visible stand-in for a hidden character: its code point, as in `⟨U+202E⟩`.
fn visible_mark(c: char) -> String {
    format!("⟨U+{:04X}⟩", u32::from(c))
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
///   separators, the interlinear annotation and shorthand format controls, the musical format
///   controls, and the tag characters.
/// * The line and paragraph separators `U+2028` and `U+2029`, which would break a line.
///
/// Variation selectors are left alone: they belong to the character before them (emoji
/// presentation). Look-alike letters and unusual spaces are not hidden characters and are
/// out of scope.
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
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E007F}'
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
        assert_eq!(single_line("abcdefgh", 5, Keep::Start), "abcd…");
        assert_eq!(single_line("abcdefgh", 5, Keep::End), "…efgh");
        assert_eq!(single_line("abcdefgh", 8, Keep::End), "abcdefgh");
        assert_eq!(single_line("abcdefgh", 0, Keep::End), "");
    }
}
