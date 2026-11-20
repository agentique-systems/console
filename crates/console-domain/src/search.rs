//! Search within output (spec §3.4 "search within output", §3.8, §10.5, F-019).
//!
//! A search looks for a text in the output of one cell, or of every cell of a surface,
//! including output no client has loaded. [`SearchQuery::find`] defines what matches,
//! [`SearchQuery::find_in_output`] how output lines are searched, and [`SearchPosition`] the
//! order matches come in and where a page continues ([`comes_after`]), so that the daemon's
//! store, a client's search of what it holds, and any other reader agree.
//!
//! What a search covers:
//! * The text lines of the output streams in scope (spec §7.4 kind 2): the output of each run
//!   of a command cell, its run history included, and the output an `Output` cell or a
//!   startup-output `System` cell holds (background and startup output). A logical line is
//!   searched whole, its segments joined; a marker line ("cleared here") is no text.
//! * Never lines removed by retention or by a clear, cells or surfaces that were deleted, or
//!   anything of an ephemeral surface (spec §10.5: "Search never returns deleted or ephemeral
//!   content"). A search of an ephemeral surface, or of one of its cells, finds nothing.
//! * Not the text of cells (commands, drafts, Markdown sources): that is document metadata,
//!   which every subscribed client holds (spec §7.4 kind 1) and searches itself with
//!   [`SearchQuery::find`].
//! * Not the rows of a live screen: they become output lines once they scroll off or the run
//!   finishes (spec §3.5); a client searches the screen it shows itself.

use std::cmp::Ordering;
use std::ops::Range;

use crate::ids::{CellId, SurfaceId};
use crate::limits::{MAX_SEARCH_MATCHES, MAX_SEARCH_TEXT_BYTES, MAX_TEXT_BYTES, has_control_chars};
use crate::output::{LogicalLine, OutputSource};

/// Longest match, in bytes: every character of the text matches one character of output, of
/// at most 4 bytes (with case ignored, a character may match one of another length).
pub const MAX_MATCH_BYTES: usize = 4 * MAX_SEARCH_TEXT_BYTES;

/// Why a search request or a page of results was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SearchError {
    /// The text is empty: it would match everywhere.
    #[error("the search text is empty")]
    Empty,
    /// The text is longer than [`MAX_SEARCH_TEXT_BYTES`].
    #[error("the search text exceeds {MAX_SEARCH_TEXT_BYTES} bytes")]
    TooLong,
    /// The text contains a control character, which output text never does.
    #[error("the search text contains a control character")]
    ControlCharacter,
    /// A match is empty or longer than [`MAX_MATCH_BYTES`], starts beyond the largest line
    /// segment, or names a cell other than the one whose output it is in.
    #[error("a match is empty, too long, beyond its line, or in another cell")]
    BadMatch,
    /// More than [`MAX_SEARCH_MATCHES`] matches.
    #[error("more than {MAX_SEARCH_MATCHES} matches in one page")]
    TooManyMatches,
    /// The matches are not in the order of [`SearchPosition`], or not after the position the
    /// page continues from, or `next` does not move past them.
    #[error("the page is out of order or does not move on")]
    OutOfOrder,
}

/// What a search looks for: a literal text. Regular expressions are not part of contract C-2.2
/// (the spec does not ask for them; a later minor may add them).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SearchQuery {
    /// The text: 1 to [`MAX_SEARCH_TEXT_BYTES`] bytes, without control characters (output text
    /// has none, so such a text could never match).
    pub text: String,
    /// Case is ignored: two characters match when their lowercase forms are equal, where a
    /// character whose lowercase form is more than one character stands for itself (Unicode's
    /// default lowercase mapping, `char::to_lowercase`). `K` matches `k`, `Ä` matches `ä`;
    /// `İ`, whose lowercase form is two characters, matches only itself.
    pub ignore_case: bool,
}

/// The character `c` is compared as when case is ignored.
fn fold(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

fn saturating_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl SearchQuery {
    /// Checks the text: not empty, at most [`MAX_SEARCH_TEXT_BYTES`], no control characters.
    pub fn validate(&self) -> Result<(), SearchError> {
        if self.text.is_empty() {
            return Err(SearchError::Empty);
        }
        if self.text.len() > MAX_SEARCH_TEXT_BYTES {
            return Err(SearchError::TooLong);
        }
        if has_control_chars(&self.text) {
            return Err(SearchError::ControlCharacter);
        }
        Ok(())
    }

    /// The matches in `haystack`, leftmost first and not overlapping, as byte ranges of
    /// `haystack`. A match covers as many characters as the text has. An empty text matches
    /// nothing.
    #[must_use]
    pub fn find(&self, haystack: &str) -> Vec<Range<usize>> {
        if self.text.is_empty() {
            return Vec::new();
        }
        if !self.ignore_case {
            return haystack
                .match_indices(self.text.as_str())
                .map(|(at, found)| at..at + found.len())
                .collect();
        }
        let needle: String = self.text.chars().map(fold).collect();
        let folded: String = haystack.chars().map(fold).collect();
        // `folded` holds the characters of `haystack` one for one: walking both together maps
        // an offset in `folded` back to `haystack`. Matches come in order, so one walk does.
        let mut chars = haystack.chars();
        let (mut in_folded, mut in_haystack) = (0usize, 0usize);
        let mut to_haystack = |target: usize| {
            while in_folded < target {
                let Some(c) = chars.next() else { break };
                in_folded += fold(c).len_utf8();
                in_haystack += c.len_utf8();
            }
            in_haystack
        };
        folded
            .match_indices(needle.as_str())
            .map(|(at, found)| {
                let start = to_haystack(at);
                start..to_haystack(at + found.len())
            })
            .collect()
    }

    /// The matches in consecutive lines of one output stream, `lines[0]` being line `first`
    /// (spec §7.4 kind 2), as matches in `cell` at positions of `source`, in order.
    ///
    /// Each logical line is searched as one text, its segments joined: a match may start in
    /// one segment and run on into the next. A marker line is no text and ends a logical line,
    /// so no match spans it. `lines` starts where a logical line starts; a logical line it cuts
    /// off at its end is searched as far as it goes. One logical line is held in memory at a
    /// time.
    #[must_use]
    pub fn find_in_output(
        &self,
        cell: CellId,
        source: OutputSource,
        first: u64,
        lines: &[LogicalLine],
    ) -> Vec<SearchMatch> {
        let mut found = Vec::new();
        let mut text = String::new();
        // The index of each segment of the logical line in `text`, and where it starts there.
        let mut segments: Vec<(u64, usize)> = Vec::new();
        for (index, line) in (first..).zip(lines) {
            if !line.is_marker() {
                segments.push((index, text.len()));
                text.push_str(line.text.text());
                if line.continues {
                    continue;
                }
            }
            self.find_in_line(cell, source, &text, &segments, &mut found);
            text.clear();
            segments.clear();
        }
        self.find_in_line(cell, source, &text, &segments, &mut found);
        found
    }

    fn find_in_line(
        &self,
        cell: CellId,
        source: OutputSource,
        text: &str,
        segments: &[(u64, usize)],
        found: &mut Vec<SearchMatch>,
    ) {
        for range in self.find(text) {
            // The segment the match starts in: the last one that starts at or before it (an
            // empty segment shares its start with the next one, which holds the match).
            let at = segments.partition_point(|(_, start)| *start <= range.start);
            let Some(&(line, start)) = at.checked_sub(1).and_then(|i| segments.get(i)) else {
                continue;
            };
            let at = SearchPosition { source, line, offset: saturating_u32(range.start - start) };
            found.push(SearchMatch { cell, at, len: saturating_u32(range.len()) });
        }
    }
}

/// What a search looks in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SearchScope {
    /// One cell: the output of each of its runs, or the output it holds.
    Cell(CellId),
    /// Every cell of a surface's document.
    Surface(SurfaceId),
}

/// A place in the order of search results: output sources in the order of their IDs (UUIDv7:
/// the order they were created, so a cell's runs come in the order they ran), then line
/// indexes, then byte offsets within a line segment. A match's position is where it starts.
///
/// The order does not depend on where cells are in their document, so a search continues
/// correctly while the document changes: a page continues after a position by comparison
/// ([`comes_after`]), whether or not the source it names still exists. A client that shows
/// matches in document order sorts them itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SearchPosition {
    /// The output stream.
    pub source: OutputSource,
    /// The line (segment) index in it.
    pub line: u64,
    /// The byte offset in that line segment's text.
    pub offset: u32,
}

impl SearchPosition {
    fn key(&self) -> ([u8; 16], u8, u64, u32) {
        let (id, kind) = match self.source {
            OutputSource::Run(run) => (run.to_bytes(), 0),
            OutputSource::Cell(cell) => (cell.to_bytes(), 1),
        };
        (id, kind, self.line, self.offset)
    }
}

impl Ord for SearchPosition {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(&other.key())
    }
}

impl PartialOrd for SearchPosition {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Whether a match at `position` belongs on a page that continues after `after`: it comes
/// later in the order of [`SearchPosition`]. Without `after`, every match does.
#[must_use]
pub fn comes_after(position: &SearchPosition, after: Option<&SearchPosition>) -> bool {
    after.is_none_or(|after| position > after)
}

/// One match (spec §3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SearchMatch {
    /// The cell whose output it is in: the run's cell, or the cell that holds the output.
    pub cell: CellId,
    /// Where it starts.
    pub at: SearchPosition,
    /// Its length in bytes of the logical line's text, from 1 to [`MAX_MATCH_BYTES`]. A match
    /// longer than the rest of its segment runs on into the following segments of the line.
    pub len: u32,
}

/// A search request: what to look for, where, and which page.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SearchRequest {
    /// Where to look.
    pub scope: SearchScope,
    /// What to look for.
    pub query: SearchQuery,
    /// Only matches after this position ([`comes_after`]); `None`: from the start. A page
    /// continues from the previous page's [`SearchPage::next`].
    pub after: Option<SearchPosition>,
    /// At most this many matches; see [`page_limit`].
    pub limit: u32,
}

/// The most matches a page answering `limit` holds: [`MAX_SEARCH_MATCHES`] for 0 (the daemon's
/// choice) and for any larger limit.
#[must_use]
pub fn page_limit(limit: u32) -> usize {
    match usize::try_from(limit) {
        Ok(0) | Err(_) => MAX_SEARCH_MATCHES,
        Ok(limit) => limit.min(MAX_SEARCH_MATCHES),
    }
}

/// One page of search results.
///
/// The daemon may end a page before its limit, even with no match at all, to bound the work of
/// one request; it then sets `next`. A client asks again from `next` until a page comes without
/// one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchPage {
    /// Matches in the order of [`SearchPosition`], each after the request's `after`; at most
    /// [`MAX_SEARCH_MATCHES`].
    pub matches: Vec<SearchMatch>,
    /// Present while output remains to be searched: the `after` of the next page. Every match
    /// up to and including it has been answered, on this page or an earlier one. It moves on:
    /// it is after the request's `after`, and not before the page's last match.
    pub next: Option<SearchPosition>,
}

impl SearchPage {
    /// Checks a page that answers a request continuing after `after`: the bounds of every
    /// match (a match in a cell's own output names that cell), their order, and that `next`
    /// moves on.
    pub fn validate(&self, after: Option<&SearchPosition>) -> Result<(), SearchError> {
        if self.matches.len() > MAX_SEARCH_MATCHES {
            return Err(SearchError::TooManyMatches);
        }
        let mut previous = after.copied();
        for found in &self.matches {
            let len = usize::try_from(found.len).unwrap_or(usize::MAX);
            let offset = usize::try_from(found.at.offset).unwrap_or(usize::MAX);
            let own_cell = match found.at.source {
                OutputSource::Cell(cell) => cell == found.cell,
                OutputSource::Run(_) => true,
            };
            if !(1..=MAX_MATCH_BYTES).contains(&len) || offset >= MAX_TEXT_BYTES || !own_cell {
                return Err(SearchError::BadMatch);
            }
            if previous.is_some_and(|previous| found.at <= previous) {
                return Err(SearchError::OutOfOrder);
            }
            previous = Some(found.at);
        }
        if let Some(next) = self.next {
            let behind_matches = previous.is_some_and(|last| next < last);
            let not_after = after.is_some_and(|after| next <= *after);
            if behind_matches || not_after {
                return Err(SearchError::OutOfOrder);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::ids::RunId;
    use crate::output::StyledText;

    fn query(text: &str, ignore_case: bool) -> SearchQuery {
        SearchQuery { text: text.into(), ignore_case }
    }

    fn segment(text: &str, continues: bool) -> LogicalLine {
        LogicalLine::segment(StyledText::plain(text).unwrap(), 1, continues)
    }

    #[test]
    fn literal_matches_are_leftmost_and_do_not_overlap() {
        assert_eq!(query("aa", false).find("aaaaa"), vec![0..2, 2..4]);
        assert_eq!(query("error", false).find("error: no error"), vec![0..5, 10..15]);
        assert_eq!(query("Error", false).find("error"), Vec::<Range<usize>>::new());
        assert!(query("", false).find("anything").is_empty());
        assert!(query("", true).find("anything").is_empty());
        assert_eq!(query("é", false).find("café é"), vec![3..5, 6..8]);
    }

    #[test]
    fn case_is_ignored_by_lowercase_form() {
        assert_eq!(query("ERROR", true).find("an Error, an error"), vec![3..8, 13..18]);
        assert_eq!(query("ärger", true).find("ÄRGER"), vec![0..6]);
        // The Kelvin sign (3 bytes) lowercases to `k` (1 byte): the range is the output's.
        assert_eq!(query("k", true).find("x\u{212A}y"), vec![1..4]);
        assert_eq!(query("\u{212A}", true).find("Kk"), vec![0..1, 1..2]);
        // `İ` lowercases to two characters: it matches only itself.
        assert_eq!(query("i", true).find("İi"), vec![2..3]);
        assert_eq!(query("İ", true).find("İi"), vec![0..2]);
        // Ranges after a folded character of another length stay on the output's characters.
        assert_eq!(query("b", true).find("\u{212A}B\u{212A}b"), vec![3..4, 7..8]);
    }

    #[test]
    fn queries_are_bounded_and_free_of_controls() {
        assert_eq!(query("cargo", true).validate(), Ok(()));
        assert_eq!(query("", false).validate(), Err(SearchError::Empty));
        assert_eq!(query(&"x".repeat(MAX_SEARCH_TEXT_BYTES), false).validate(), Ok(()));
        assert_eq!(
            query(&"x".repeat(MAX_SEARCH_TEXT_BYTES + 1), false).validate(),
            Err(SearchError::TooLong)
        );
        for bad in ["a\nb", "tab\t", "\u{1b}[31m"] {
            assert_eq!(query(bad, false).validate(), Err(SearchError::ControlCharacter), "{bad:?}");
        }
    }

    #[test]
    fn logical_lines_are_searched_whole_and_markers_end_them() {
        let cell = CellId::new();
        let source = OutputSource::Run(RunId::new());
        let lines = vec![
            segment("first err", true), // 10
            segment("or here", false),  // 11: "first error here"
            segment("error", false),    // 12
            segment("err", false),      // 13
            LogicalLine::cleared(),     // 14: ends nothing (13 ended)
            segment("err", true),       // 15
            LogicalLine::cleared(),     // 16: ends the logical line of 15
            segment("or", false),       // 17
            segment("", true),          // 18: an empty segment
            segment("error", false),    // 19
        ];
        let found = query("error", false).find_in_output(cell, source, 10, &lines);
        let at = |line, offset, len| SearchMatch {
            cell,
            at: SearchPosition { source, line, offset },
            len,
        };
        assert_eq!(found, vec![at(10, 6, 5), at(12, 0, 5), at(19, 0, 5)]);
        // A logical line cut off at the end of the slice is searched as far as it goes.
        let cut = query("err", false).find_in_output(cell, source, 0, &lines[..1]);
        assert_eq!(cut, vec![at(0, 6, 3)]);
        assert!(query("x", false).find_in_output(cell, source, 0, &[]).is_empty());
    }

    #[test]
    fn positions_follow_source_ids_then_lines_then_offsets() {
        let (older_run, cell, newer_run) = (RunId::new(), CellId::new(), RunId::new());
        let at = |source, line, offset| SearchPosition { source, line, offset };
        let ordered = [
            at(OutputSource::Run(older_run), 0, 9),
            at(OutputSource::Run(older_run), 1, 0),
            at(OutputSource::Cell(cell), 0, 0),
            at(OutputSource::Run(newer_run), 0, 0),
            at(OutputSource::Run(newer_run), 0, 1),
        ];
        assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]), "{ordered:?}");
        // A page continues by comparison, also after its source was deleted.
        let rest: Vec<_> = ordered.iter().filter(|p| comes_after(p, Some(&ordered[2]))).collect();
        assert_eq!(rest, vec![&ordered[3], &ordered[4]]);
        assert!(ordered.iter().all(|p| comes_after(p, None)));
    }

    #[test]
    fn pages_are_checked() {
        let cell = CellId::new();
        let source = OutputSource::Run(RunId::new());
        let found = |line, offset| SearchMatch {
            cell,
            at: SearchPosition { source, line, offset },
            len: 3,
        };
        let page = SearchPage { matches: vec![found(0, 1), found(0, 5), found(2, 0)], next: None };
        assert_eq!(page.validate(None), Ok(()));
        let after = found(0, 0).at;
        assert_eq!(page.validate(Some(&after)), Ok(()));
        assert_eq!(page.validate(Some(&found(0, 1).at)), Err(SearchError::OutOfOrder));
        let swapped = SearchPage { matches: vec![found(0, 5), found(0, 1)], next: None };
        assert_eq!(swapped.validate(None), Err(SearchError::OutOfOrder));
        // `next` moves on: not before the last match, after `after`.
        let more = SearchPage { next: Some(found(9, 0).at), ..page.clone() };
        assert_eq!(more.validate(Some(&after)), Ok(()));
        let behind = SearchPage { next: Some(found(0, 2).at), ..page.clone() };
        assert_eq!(behind.validate(None), Err(SearchError::OutOfOrder));
        let empty = SearchPage { matches: Vec::new(), next: Some(found(4, 0).at) };
        assert_eq!(empty.validate(Some(&found(3, 0).at)), Ok(()), "work bounded, no match yet");
        assert_eq!(empty.validate(Some(&found(4, 0).at)), Err(SearchError::OutOfOrder));
        // Bounds of a match.
        for bad in [
            SearchMatch { len: 0, ..found(0, 0) },
            SearchMatch { len: u32::try_from(MAX_MATCH_BYTES).unwrap() + 1, ..found(0, 0) },
            found(0, u32::try_from(MAX_TEXT_BYTES).unwrap()),
            SearchMatch {
                at: SearchPosition {
                    source: OutputSource::Cell(CellId::new()),
                    line: 0,
                    offset: 0,
                },
                ..found(0, 0)
            },
        ] {
            let page = SearchPage { matches: vec![bad], next: None };
            assert_eq!(page.validate(None), Err(SearchError::BadMatch), "{bad:?}");
        }
        let own = SearchMatch {
            at: SearchPosition { source: OutputSource::Cell(cell), line: 0, offset: 0 },
            ..found(0, 0)
        };
        assert_eq!(SearchPage { matches: vec![own], next: None }.validate(None), Ok(()));
        let full: Vec<_> = (0..=MAX_SEARCH_MATCHES as u64).map(|line| found(line, 0)).collect();
        let too_many = SearchPage { matches: full, next: None };
        assert_eq!(too_many.validate(None), Err(SearchError::TooManyMatches));
    }

    #[test]
    fn a_page_holds_what_its_limit_says() {
        assert_eq!(page_limit(0), MAX_SEARCH_MATCHES);
        assert_eq!(page_limit(10), 10);
        assert_eq!(page_limit(u32::MAX), MAX_SEARCH_MATCHES);
    }

    proptest! {
        /// Cutting a logical line into segments never changes what a search finds in it.
        #[test]
        fn segments_do_not_change_what_is_found(
            words in proptest::collection::vec("[aAbKk\u{212A}é ]{0,6}", 1..8),
            needle in "[aAbkK\u{212A}é]{1,3}",
            ignore_case in any::<bool>(),
        ) {
            let query = SearchQuery { text: needle, ignore_case };
            let whole: String = words.concat();
            let lines: Vec<LogicalLine> = words
                .iter()
                .enumerate()
                .map(|(i, word)| segment(word, i + 1 < words.len()))
                .collect();
            let cell = CellId::new();
            let source = OutputSource::Run(RunId::new());
            let found = query.find_in_output(cell, source, 0, &lines);
            let starts: Vec<usize> = words
                .iter()
                .scan(0, |offset, word| {
                    let start = *offset;
                    *offset += word.len();
                    Some(start)
                })
                .collect();
            let expected: Vec<(u64, u32, u32)> = query
                .find(&whole)
                .into_iter()
                .map(|range| {
                    // The last segment starting at or before the match: the one holding its
                    // first byte, since an empty segment shares its start with the next.
                    let index = starts.iter().rposition(|s| *s <= range.start).unwrap();
                    prop_assert!(range.start < starts[index] + words[index].len());
                    Ok((index as u64, (range.start - starts[index]) as u32, range.len() as u32))
                })
                .collect::<Result<_, TestCaseError>>()?;
            let got: Vec<(u64, u32, u32)> =
                found.iter().map(|m| (m.at.line, m.at.offset, m.len)).collect();
            prop_assert_eq!(got, expected);
            prop_assert_eq!(SearchPage { matches: found, next: None }.validate(None), Ok(()));
        }
    }
}
