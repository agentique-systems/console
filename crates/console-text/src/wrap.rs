//! Joining the segments of a logical line and wrapping it into rows (spec §7.4 "continues",
//! §8.2).

use std::ops::Range;

use console_domain::output::{Link, LogicalLine, Style, StyleRun};

use crate::width::clusters;

/// One logical line: the segments of an output line joined, with style runs and links.
///
/// Style runs cover the whole text (bytes a segment leaves unstyled get explicit default-style
/// runs) and adjacent runs of equal style are merged. A link that a segment boundary cut in
/// two is merged back.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
    text: String,
    styles: Vec<StyleRun>,
    /// End offset of each style run: `styles[i]` covers `style_ends[i - 1]..style_ends[i]`.
    style_ends: Vec<usize>,
    links: Vec<Link>,
}

impl Line {
    /// Joins the segments of one logical line (every segment but the last has `continues`).
    #[must_use]
    pub fn from_segments<'a>(segments: impl IntoIterator<Item = &'a LogicalLine>) -> Self {
        let mut line = Line::default();
        for segment in segments {
            let base = line.text.len();
            let text = segment.text.text();
            line.text.push_str(text);
            let mut covered = 0usize;
            for run in segment.text.styles() {
                line.push_style(run.len as usize, run.style);
                covered += run.len as usize;
            }
            if covered < text.len() {
                line.push_style(text.len() - covered, Style::default());
            }
            for link in segment.text.links() {
                let start = base + link.start as usize;
                match line.links.last_mut() {
                    Some(last)
                        if last.start as usize + last.len as usize == start
                            && last.uri == link.uri
                            && last.len.checked_add(link.len).is_some() =>
                    {
                        last.len += link.len;
                    }
                    _ => line.links.push(Link {
                        start: u32::try_from(start).unwrap_or(u32::MAX),
                        len: link.len,
                        uri: link.uri.clone(),
                    }),
                }
            }
        }
        line
    }

    fn push_style(&mut self, len: usize, style: Style) {
        if len == 0 {
            return;
        }
        let end = self.style_ends.last().copied().unwrap_or(0) + len;
        // A run longer than `u32::MAX` bytes cannot occur: a line is bounded by memory budgets.
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        if let (Some(last), Some(last_end)) = (self.styles.last_mut(), self.style_ends.last_mut())
            && last.style == style
            && let Some(sum) = last.len.checked_add(len)
        {
            last.len = sum;
            *last_end = end;
            return;
        }
        self.styles.push(StyleRun { len, style });
        self.style_ends.push(end);
    }

    /// The joined text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Wraps the line at `cols` columns; see [`wrap`].
    #[must_use]
    pub fn wrap(&self, cols: u32) -> Vec<RowSpan> {
        wrap(&self.text, cols)
    }

    /// Number of rows at `cols` columns; see [`row_count`].
    #[must_use]
    pub fn row_count(&self, cols: u32) -> u64 {
        row_count(&self.text, cols)
    }

    /// The content of one row of this line: its text, and the style runs and links clipped to
    /// the row, with offsets relative to the row's text.
    ///
    /// `span` must come from [`Line::wrap`] of this line.
    #[must_use]
    pub fn row(&self, span: &RowSpan) -> Row<'_> {
        let bytes = span.bytes.clone();
        let mut styles = Vec::new();
        let first = self.style_ends.partition_point(|&end| end <= bytes.start);
        for (i, &end) in self.style_ends.iter().enumerate().skip(first) {
            let start = if i == 0 { 0 } else { self.style_ends[i - 1] };
            if start >= bytes.end {
                break;
            }
            styles.push(StyleSpan {
                bytes: start.max(bytes.start) - bytes.start..end.min(bytes.end) - bytes.start,
                style: self.styles[i].style,
            });
        }
        let mut links = Vec::new();
        for link in &self.links {
            let start = link.start as usize;
            let end = start + link.len as usize;
            if end <= bytes.start {
                continue;
            }
            if start >= bytes.end {
                break;
            }
            links.push(LinkSpan {
                bytes: start.max(bytes.start) - bytes.start..end.min(bytes.end) - bytes.start,
                uri: &link.uri,
            });
        }
        Row {
            text: &self.text[bytes],
            cells: span.cells,
            soft_wrapped: span.soft_wrapped,
            styles,
            links,
        }
    }
}

/// Where one row of a wrapped line lies in the line's text ([`wrap`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSpan {
    /// Byte range of the row in the line's text.
    pub bytes: Range<usize>,
    /// Width of the row in cells; at most the wrap width unless a single cluster is wider.
    pub cells: u32,
    /// The line continues in the next row because it was wrapped, not because it ended: the
    /// row is full or the next cluster did not fit. False on the last row of a line.
    pub soft_wrapped: bool,
}

/// A stretch of a row's text in one style; offsets are relative to the row's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyleSpan {
    /// Byte range in the row's text.
    pub bytes: Range<usize>,
    /// The style.
    pub style: Style,
}

/// An OSC 8 hyperlink on a stretch of a row's text; offsets are relative to the row's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan<'a> {
    /// Byte range in the row's text.
    pub bytes: Range<usize>,
    /// The target, untrusted (spec §12.2: it opens only on user action).
    pub uri: &'a str,
}

/// One row ready to lay out ([`Line::row`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row<'a> {
    /// The row's text.
    pub text: &'a str,
    /// Width in cells.
    pub cells: u32,
    /// See [`RowSpan::soft_wrapped`].
    pub soft_wrapped: bool,
    /// Style runs covering the whole text, in order.
    pub styles: Vec<StyleSpan>,
    /// Hyperlinks, in order.
    pub links: Vec<LinkSpan<'a>>,
}

/// Breaks `text` into rows of at most `cols` cells at cluster boundaries.
///
/// A cluster is never split. A wide cluster that does not fit in the last column starts the
/// next row, so that row ends one cell early. A cluster wider than `cols` (a wide character at
/// `cols == 1`) gets a row of its own. `cols` of 0 is treated as 1. An empty text is one empty
/// row. Rows tile the text exactly.
#[must_use]
pub fn wrap(text: &str, cols: u32) -> Vec<RowSpan> {
    let cols = u64::from(cols.max(1));
    if text.is_empty() {
        return vec![RowSpan { bytes: 0..0, cells: 0, soft_wrapped: false }];
    }
    let mut rows = Vec::new();
    if text.is_ascii() {
        let step = usize::try_from(cols).unwrap_or(usize::MAX);
        let mut start = 0;
        while start < text.len() {
            let end = start.saturating_add(step).min(text.len());
            rows.push(RowSpan {
                bytes: start..end,
                cells: u32::try_from(end - start).unwrap_or(u32::MAX),
                soft_wrapped: end < text.len(),
            });
            start = end;
        }
        return rows;
    }
    let (mut start, mut used) = (0usize, 0u64);
    for cluster in clusters(text) {
        let width = u64::from(cluster.cells);
        if used > 0 && used + width > cols {
            rows.push(RowSpan {
                bytes: start..cluster.bytes.start,
                cells: u32::try_from(used).unwrap_or(u32::MAX),
                soft_wrapped: true,
            });
            start = cluster.bytes.start;
            used = 0;
        }
        used += width;
    }
    rows.push(RowSpan {
        bytes: start..text.len(),
        cells: u32::try_from(used).unwrap_or(u32::MAX),
        soft_wrapped: false,
    });
    rows
}

/// Number of rows [`wrap`] produces, without building them. O(1) for ASCII text.
#[must_use]
pub fn row_count(text: &str, cols: u32) -> u64 {
    let cols = u64::from(cols.max(1));
    if text.is_empty() {
        return 1;
    }
    if text.is_ascii() {
        return (text.len() as u64).div_ceil(cols);
    }
    let (mut rows, mut used) = (1u64, 0u64);
    for cluster in clusters(text) {
        let width = u64::from(cluster.cells);
        if used > 0 && used + width > cols {
            rows += 1;
            used = 0;
        }
        used += width;
    }
    rows
}

#[cfg(test)]
mod tests {
    use console_domain::output::{Color, StyleFlags, StyledText};
    use proptest::prelude::*;

    use super::*;

    fn texts(text: &str, cols: u32) -> Vec<&str> {
        wrap(text, cols).iter().map(|r| &text[r.bytes.clone()]).collect()
    }

    fn bold() -> Style {
        Style { flags: StyleFlags::BOLD, ..Style::default() }
    }

    fn red() -> Style {
        Style { fg: Color::Indexed(1), ..Style::default() }
    }

    fn segment(
        text: &str,
        styles: &[(u32, Style)],
        links: &[(u32, u32, &str)],
        more: bool,
    ) -> LogicalLine {
        let styles = styles.iter().map(|&(len, style)| StyleRun { len, style }).collect();
        let links = links
            .iter()
            .map(|&(start, len, uri)| Link { start, len, uri: uri.to_owned() })
            .collect();
        LogicalLine {
            text: StyledText::new(text.to_owned(), styles, links).unwrap(),
            cells: 0,
            continues: more,
        }
    }

    #[test]
    fn an_empty_line_is_one_empty_row() {
        assert_eq!(wrap("", 10), vec![RowSpan { bytes: 0..0, cells: 0, soft_wrapped: false }]);
        assert_eq!(row_count("", 10), 1);
    }

    #[test]
    fn ascii_breaks_every_cols_bytes_and_a_full_row_adds_no_empty_row() {
        assert_eq!(texts("abcdefg", 3), ["abc", "def", "g"]);
        assert_eq!(texts("abcdef", 3), ["abc", "def"]);
        let rows = wrap("abcdefg", 3);
        assert_eq!(rows.iter().map(|r| r.soft_wrapped).collect::<Vec<_>>(), [true, true, false]);
        assert_eq!(rows.iter().map(|r| r.cells).collect::<Vec<_>>(), [3, 3, 1]);
    }

    #[test]
    fn a_wide_character_never_splits_across_rows() {
        // Three narrow cells, then a wide one that does not fit in the last column.
        assert_eq!(texts("abc日def", 4), ["abc", "日de", "f"]);
        let rows = wrap("abc日def", 4);
        assert_eq!(rows[0].cells, 3);
        assert_eq!(rows[1].cells, 4);
        assert_eq!(texts("日日日", 5), ["日日", "日"]);
    }

    #[test]
    fn a_cluster_wider_than_the_row_gets_a_row_of_its_own() {
        assert_eq!(texts("a日b", 1), ["a", "日", "b"]);
        assert_eq!(wrap("日", 0).len(), 1);
    }

    #[test]
    fn combining_marks_and_zwj_sequences_stay_in_one_row() {
        let family = "👨\u{200d}👩\u{200d}👧";
        let text = format!("ab{family}c");
        assert_eq!(texts(&text, 2), ["ab".to_owned(), family.to_owned(), "c".to_owned()]);
        assert_eq!(texts("e\u{301}e\u{301}", 1), ["e\u{301}", "e\u{301}"]);
    }

    #[test]
    fn segments_join_with_styles_and_links() {
        let first = segment("abc", &[(2, bold())], &[(1, 2, "https://x/")], true);
        let second = segment("def", &[(1, red())], &[(0, 1, "https://x/")], false);
        let line = Line::from_segments([&first, &second]);
        assert_eq!(line.text(), "abcdef");
        let spans = line.wrap(100);
        let row = line.row(&spans[0]);
        assert_eq!(
            row.styles,
            vec![
                StyleSpan { bytes: 0..2, style: bold() },
                StyleSpan { bytes: 2..3, style: Style::default() },
                StyleSpan { bytes: 3..4, style: red() },
                StyleSpan { bytes: 4..6, style: Style::default() },
            ]
        );
        // The link cut by the segment boundary is one link again.
        assert_eq!(row.links, vec![LinkSpan { bytes: 1..4, uri: "https://x/" }]);
    }

    #[test]
    fn equal_neighbouring_styles_merge() {
        let first = segment("ab", &[(2, bold())], &[], true);
        let second = segment("cd", &[(2, bold())], &[], false);
        let line = Line::from_segments([&first, &second]);
        let spans = line.wrap(100);
        assert_eq!(line.row(&spans[0]).styles, vec![StyleSpan { bytes: 0..4, style: bold() }]);
    }

    #[test]
    fn rows_clip_styles_and_links_to_their_text() {
        let seg = segment("abcdef", &[(4, bold()), (2, red())], &[(1, 4, "u")], false);
        let line = Line::from_segments([&seg]);
        let spans = line.wrap(3);
        let first = line.row(&spans[0]);
        let second = line.row(&spans[1]);
        assert_eq!(first.text, "abc");
        assert_eq!(first.styles, vec![StyleSpan { bytes: 0..3, style: bold() }]);
        assert_eq!(first.links, vec![LinkSpan { bytes: 1..3, uri: "u" }]);
        assert!(first.soft_wrapped);
        assert_eq!(second.text, "def");
        assert_eq!(
            second.styles,
            vec![StyleSpan { bytes: 0..1, style: bold() }, StyleSpan { bytes: 1..3, style: red() }]
        );
        assert_eq!(second.links, vec![LinkSpan { bytes: 0..2, uri: "u" }]);
        assert!(!second.soft_wrapped);
    }

    fn mixed_text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                4 => "[a-z ]".prop_map(String::from),
                1 => Just("日".to_owned()),
                1 => Just("e\u{301}".to_owned()),
                1 => Just("🙂".to_owned()),
                1 => Just("👨\u{200d}👩".to_owned()),
                1 => Just("\u{200b}".to_owned()),
            ],
            0..60,
        )
        .prop_map(|parts| parts.concat())
    }

    proptest! {
        #[test]
        fn rows_tile_the_text_and_fit_the_width(text in mixed_text(), cols in 1u32..12) {
            let rows = wrap(&text, cols);
            prop_assert_eq!(rows.len() as u64, row_count(&text, cols));
            let mut next = 0;
            for (i, row) in rows.iter().enumerate() {
                prop_assert_eq!(row.bytes.start, next);
                next = row.bytes.end;
                let slice = &text[row.bytes.clone()];
                prop_assert_eq!(u64::from(row.cells), crate::text_cells(slice));
                // Over-wide only when the row is one wide cluster in a one-column wrap.
                prop_assert!(
                    row.cells <= cols || crate::clusters(slice).filter(|c| c.cells > 0).count() == 1
                );
                prop_assert_eq!(row.soft_wrapped, i + 1 < rows.len());
            }
            prop_assert_eq!(next, text.len());
            // Greedy: a row ends early only because the next cluster did not fit.
            for pair in rows.windows(2) {
                let first = crate::clusters(&text[pair[1].bytes.clone()]).next().unwrap();
                prop_assert!(pair[0].cells + u32::from(first.cells) > cols);
            }
        }
    }
}
