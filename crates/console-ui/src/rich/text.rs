//! Plain text of an item as rows: a `console.text` item, and the fallback text an error item,
//! an item of a kind this window does not know, or a refused image shows (spec §9.1). GPUI-free.
//!
//! The text is shown as the text it is, in the terminal font: characters that are invisible or
//! reorder text are made visible ([`markdown::visible`]), each line is wrapped at the pane's
//! width between grapheme clusters, and at most [`MAX_TEXT_ROWS`] rows are made; the last then
//! says that the rest is not shown. The rows are those of the one renderer of Markdown
//! ([`Rendered`]), so that one painter draws both.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::markdown::{self, Rendered, Row, RowKind, Span, SpanStyle};

/// The most rows an item's text takes *(tunable)*; the rest is in its fallback text, which
/// search, copy, and export see whole.
pub const MAX_TEXT_ROWS: usize = 2_000;

/// `text` as rows of at most `cols` terminal columns (module documentation).
#[must_use]
pub fn text_rows(text: &str, cols: u32) -> Rendered {
    let width = usize::try_from(cols).unwrap_or(usize::MAX).max(8);
    let style = SpanStyle { code: true, ..SpanStyle::default() };
    let row = |text: String| Row { kind: RowKind::Code, spans: vec![Span { text, style }] };
    let mut rows = Vec::new();
    let mut cut = false;
    'lines: for line in text.split('\n') {
        let line = markdown::visible(line.strip_suffix('\r').unwrap_or(line));
        let mut current = String::new();
        let mut used = 0;
        for grapheme in line.graphemes(true) {
            let w = UnicodeWidthStr::width(grapheme);
            if used + w > width && !current.is_empty() {
                rows.push(row(std::mem::take(&mut current)));
                used = 0;
                if rows.len() >= MAX_TEXT_ROWS {
                    cut = true;
                    break 'lines;
                }
            }
            current.push_str(grapheme);
            used += w;
        }
        rows.push(row(current));
        if rows.len() >= MAX_TEXT_ROWS {
            cut = true;
            break;
        }
    }
    // Nothing after the last line break is no row of its own.
    if !cut && text.ends_with('\n') && rows.last().is_some_and(|row| row.text().is_empty()) {
        rows.pop();
    }
    if cut {
        rows.truncate(MAX_TEXT_ROWS - 1);
        let note = "… (the rest is in the text that search and copy see)".to_owned();
        rows.push(Row {
            kind: RowKind::Cut,
            spans: vec![Span { text: note, style: SpanStyle::default() }],
        });
    }
    Rendered { rows, links: Vec::new(), cut }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn texts(rendered: &Rendered) -> Vec<String> {
        rendered.rows.iter().map(Row::text).collect()
    }

    #[test]
    fn lines_are_wrapped_and_hidden_characters_shown() {
        assert_eq!(texts(&text_rows("abcdefghij\nxy\n", 8)), ["abcdefgh", "ij", "xy"]);
        assert_eq!(texts(&text_rows("a\u{202E}b", 80)), ["a⟨U+202E⟩b"]);
        assert_eq!(texts(&text_rows("tab\there", 80)), ["tab    here"]);
        assert_eq!(texts(&text_rows("", 80)), [""]);
        assert_eq!(texts(&text_rows("one\r\ntwo", 80)), ["one", "two"]);
    }

    #[test]
    fn long_text_is_cut_and_says_so() {
        let rendered = text_rows(&"x\n".repeat(MAX_TEXT_ROWS + 10), 80);
        assert!(rendered.cut);
        assert_eq!(rendered.rows.len(), MAX_TEXT_ROWS);
        assert_eq!(rendered.rows.last().unwrap().kind, RowKind::Cut);
    }

    proptest! {
        #[test]
        fn random_text_never_panics_and_fits(text in "\\PC{0,300}", cols in 0u32..120) {
            let rendered = text_rows(&text, cols);
            prop_assert!(!rendered.rows.is_empty());
            prop_assert!(rendered.rows.len() <= MAX_TEXT_ROWS);
            for row in &rendered.rows {
                let width = UnicodeWidthStr::width(row.text().as_str());
                // A cluster wider than the row is one row of its own.
                prop_assert!(width <= (cols as usize).max(8) || row.text().graphemes(true).count() == 1);
            }
        }
    }
}
