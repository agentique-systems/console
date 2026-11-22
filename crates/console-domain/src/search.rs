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
//!   content"). An ephemeral surface, or a cell of one, is not searched at all, and the page
//!   says so ([`SearchPage::unsearchable`]), apart from finding nothing.
//! * Case is compared by [`fold_case`]; a search resumes after a position as
//!   [`SearchQuery::resume_after`] says; [`OutputSearch`] searches a stream of any length in
//!   bounded memory.
//! * With an item scope ([`SearchScope::Item`]), the whole fallback text of one typed output
//!   item (spec §9.1), which document metadata holds only the start of.
//! * Not the text of cells (commands, drafts, Markdown sources): that is document metadata,
//!   which every subscribed client holds (spec §7.4 kind 1) and searches itself with
//!   [`SearchQuery::find`].
//! * Not the rows of a live screen: they become output lines once they scroll off or the run
//!   finishes (spec §3.5); a client searches the screen it shows itself.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::ops::Range;

use crate::ids::{CellId, ItemId, SurfaceId};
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
    /// A page says its scope was not searched, yet holds matches or a `next`.
    #[error("an unsearchable page holds matches or a next position")]
    UnsearchableWithResults,
}

/// What a search looks for: a literal text. Regular expressions are not part of contract C-2.2
/// (the spec does not ask for them; a later minor may add them).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SearchQuery {
    /// The text: 1 to [`MAX_SEARCH_TEXT_BYTES`] bytes, without control characters (output text
    /// has none, so such a text could never match).
    pub text: String,
    /// Case is ignored: two characters match when their [`fold_case`] forms are equal. `K`
    /// matches `k`, `Ä` matches `ä`; `İ`, whose lowercase form is two characters, matches only
    /// itself.
    pub ignore_case: bool,
}

/// The character `c` as a search compares it when case is ignored: its lowercase mapping as
/// Rust's [`char::to_lowercase`] gives it at the daemon's [`char::UNICODE_VERSION`], where that
/// mapping is one character; a character whose lowercase form is several characters (`İ`)
/// stands for itself. This is the contract's definition (client.md "Search"): every searcher
/// (the daemon, its store's index, a client) folds with this function, so that they agree, and
/// an index built at another Unicode version is rebuilt.
#[must_use]
pub fn fold_case(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// The largest index at or below `index` that is a character boundary of `text`.
fn floor_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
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
        let needle: String = self.text.chars().map(fold_case).collect();
        let folded: String = haystack.chars().map(fold_case).collect();
        // `folded` holds the characters of `haystack` one for one: walking both together maps
        // an offset in `folded` back to `haystack`. Matches come in order, so one walk does.
        let mut chars = haystack.chars();
        let (mut in_folded, mut in_haystack) = (0usize, 0usize);
        let mut to_haystack = |target: usize| {
            while in_folded < target {
                let Some(c) = chars.next() else { break };
                in_folded += fold_case(c).len_utf8();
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

    /// The longest match of this query, in bytes: the text's length when case matters, four
    /// bytes per character of the text when it is ignored (a folded character may stand for one
    /// of another length). At most [`MAX_MATCH_BYTES`] for a valid query.
    #[must_use]
    pub fn max_match_bytes(&self) -> usize {
        if self.ignore_case { 4 * self.text.chars().count() } else { self.text.len() }
    }

    /// Where a search of `text` resumes after position `at` (a character boundary), as a search
    /// of the whole text would: when the text matches at `at` (a match answered), after that
    /// match; otherwise at the next character. `at` is the position of a match, or a position no
    /// match of the whole text covers (a page's `next`): resuming there finds exactly the
    /// matches of the whole text that start after it.
    #[must_use]
    pub fn resume_after(&self, text: &str, at: usize) -> usize {
        let at = floor_boundary(text, at);
        let end = floor_boundary(text, at.saturating_add(self.max_match_bytes()));
        match self.find(&text[at..end]).first() {
            Some(found) if found.start == 0 => at + found.end,
            _ => text[at..].chars().next().map_or(text.len(), |c| at + c.len_utf8()),
        }
    }

    /// The matches in consecutive lines of one output stream, `lines[0]` being line `first`
    /// (spec §7.4 kind 2), as matches in `cell` at positions of `source`, in order: an
    /// [`OutputSearch`] fed every line, then finished.
    #[must_use]
    pub fn find_in_output(
        &self,
        cell: CellId,
        source: OutputSource,
        first: u64,
        lines: &[LogicalLine],
    ) -> Vec<SearchMatch> {
        let mut search = OutputSearch::new(self, cell, source);
        let mut found = Vec::new();
        for (index, line) in (first..).zip(lines) {
            found.extend(search.push(index, line));
        }
        found.extend(search.finish());
        found
    }

    /// One page of a search of an item's fallback text `text` (client.md "Search", item scope):
    /// its matches after `after`, as matches in `cell` at positions of `target` (the item's
    /// target) in the lines [`crate::item::fallback_lines`] makes of the text, at most
    /// [`page_limit`] of `limit`. While more remain, `next` is the page's last match. The text
    /// is read one line at a time and the search stops once the page is full, so the work and
    /// the memory are bounded by the page, not by the text (a whole fallback text is up to
    /// 1 MB).
    #[must_use]
    pub fn item_page(
        &self,
        cell: CellId,
        target: OutputSource,
        text: &str,
        after: Option<&SearchPosition>,
        limit: u32,
    ) -> SearchPage {
        let limit = page_limit(limit);
        let mut search = OutputSearch::new(self, cell, target);
        let mut matches: Vec<SearchMatch> = Vec::new();
        for (index, line) in (0..).zip(crate::item::fallback_lines(text)) {
            let found = search.push(index, &line);
            matches.extend(found.into_iter().filter(|m| comes_after(&m.at, after)));
            if matches.len() > limit {
                break;
            }
        }
        if matches.len() <= limit {
            let found = search.finish();
            matches.extend(found.into_iter().filter(|m| comes_after(&m.at, after)));
        }
        let next = (matches.len() > limit).then(|| matches[limit - 1].at);
        matches.truncate(limit);
        SearchPage { matches, next, unsearchable: false }
    }
}

/// A search of one output stream fed line by line, in bounded memory however long a logical
/// line is (spec §10.3): it holds at most the query's longest match ([`SearchQuery::max_match_bytes`],
/// at most [`MAX_MATCH_BYTES`]) of text behind the newest segment, and finds exactly the
/// matches [`SearchQuery::find`] finds in each whole logical line.
///
/// Each logical line is searched as one text, its segments joined: a match may start in one
/// segment and run on into the next. A marker line is no text and ends a logical line, so no
/// match spans it. Feeding starts where a logical line starts, or where a page left off
/// ([`OutputSearch::resume`]); a logical line that is cut off at the end is searched as far as
/// it goes. [`OutputSearch::next_position`] says where a page that stops now may continue.
#[derive(Debug, Clone)]
pub struct OutputSearch<'q> {
    query: &'q SearchQuery,
    cell: CellId,
    source: OutputSource,
    /// The text of the logical line in progress from where the search goes on.
    window: String,
    /// Where `window` starts in the logical line, in bytes.
    window_start: u64,
    /// The bytes of the logical line fed so far.
    line_len: u64,
    /// The segments of the logical line that reach into `window`: line index and where each
    /// starts in the logical line, in order, one per start.
    segments: VecDeque<(u64, u64)>,
    /// A search that resumes after this position and has not been fed its line yet.
    resume: Option<SearchPosition>,
    /// The window starts at the position a search resumes after: the match there was answered,
    /// or else the character there was passed ([`SearchQuery::resume_after`]).
    skip_first: bool,
    /// The last line fed.
    last_fed: Option<Fed>,
    /// Where every match up to and including it has been returned, and from where a resumed
    /// search finds exactly the rest ([`OutputSearch::next_position`]).
    answered: Option<SearchPosition>,
}

/// What [`OutputSearch`] keeps of the last line fed.
#[derive(Debug, Clone, Copy)]
struct Fed {
    line: u64,
    /// The length of its text.
    len: u32,
    /// The length of its last character; 0 for an empty line.
    last_char: u32,
    /// Its logical line goes on in the next line.
    continues: bool,
}

impl Fed {
    fn of(index: u64, line: &LogicalLine) -> Fed {
        let text = line.text.text();
        Fed {
            line: index,
            len: saturating_u32(text.len()),
            last_char: text.chars().next_back().map_or(0, |c| saturating_u32(c.len_utf8())),
            continues: line.continues && !line.is_marker(),
        }
    }
}

impl<'q> OutputSearch<'q> {
    /// A search of `source`, whose matches are in `cell`.
    #[must_use]
    pub fn new(query: &'q SearchQuery, cell: CellId, source: OutputSource) -> Self {
        Self {
            query,
            cell,
            source,
            window: String::new(),
            window_start: 0,
            line_len: 0,
            segments: VecDeque::new(),
            resume: None,
            skip_first: false,
            last_fed: None,
            answered: None,
        }
    }

    /// A search of `after.source` that resumes after `after`, a match answered or a page's
    /// `next` (client.md "Search": where a search resumes), as a search of the whole logical
    /// line would: when the text matches at `after`, after that match, reading on across the
    /// following segments while the match runs into them; otherwise at the character after
    /// `after`. Feed it line `after.line` first, then the lines after it: it finds exactly the
    /// matches of the whole logical line, and of the lines after it, that start after `after`.
    ///
    /// Lines fed before `after.line` are passed over. When the first line fed comes after
    /// `after.line` (that line was removed), the search starts there, at a fresh line.
    #[must_use]
    pub fn resume(query: &'q SearchQuery, cell: CellId, after: SearchPosition) -> Self {
        Self { resume: Some(after), ..Self::new(query, cell, after.source) }
    }

    /// Feeds line `index` of the stream (lines in order, without gaps); returns the matches
    /// that are settled now, in order.
    pub fn push(&mut self, index: u64, line: &LogicalLine) -> Vec<SearchMatch> {
        if let Some(after) = self.resume {
            if index < after.line {
                return Vec::new();
            }
            self.resume = None;
            if index == after.line && !line.is_marker() {
                return self.push_from(index, line, after.offset);
            }
        }
        self.last_fed = Some(Fed::of(index, line));
        if line.is_marker() {
            return self.finish();
        }
        let text = line.text.text();
        let start = self.line_len;
        // An empty segment holds no match start: the next segment at the same start does.
        if self.segments.back().is_some_and(|(_, last)| *last == start) {
            self.segments.pop_back();
        }
        self.segments.push_back((index, start));
        self.window.push_str(text);
        self.line_len += text.len() as u64;
        if line.continues { self.settle() } else { self.finish() }
    }

    /// Feeds the line a resumed search starts in, from `offset` on.
    fn push_from(&mut self, index: u64, line: &LogicalLine, offset: u32) -> Vec<SearchMatch> {
        let text = line.text.text();
        let from = floor_boundary(text, usize::try_from(offset).unwrap_or(usize::MAX));
        self.last_fed = Some(Fed::of(index, line));
        self.segments.push_back((index, 0));
        self.window.push_str(&text[from..]);
        self.window_start = from as u64;
        self.line_len = text.len() as u64;
        self.skip_first = true;
        if line.continues { self.settle() } else { self.finish() }
    }

    /// The end of the lines fed: the matches of the logical line in progress. The search is
    /// then ready for the next logical line.
    pub fn finish(&mut self) -> Vec<SearchMatch> {
        self.skip_resumed(true);
        let found = self.query.find(&self.window).into_iter().map(|r| self.locate(r)).collect();
        // The last character the window holds, which every match found here starts at or before.
        let last_held = self
            .window
            .chars()
            .next_back()
            .map(|c| self.position(self.window.len() - c.len_utf8()));
        self.window.clear();
        self.window_start = 0;
        self.line_len = 0;
        self.segments.clear();
        // Where a later page resumes: the end of the line when it ended; when it was cut off
        // (it may go on in lines not fed yet), its last character, so that a match starting
        // where it goes on is not taken for one answered (`SearchQuery::resume_after`). When the
        // last segment fed is empty, that character is in an earlier segment: the last one the
        // window holds (none when it holds nothing, and then nothing was found here).
        let resume = self.last_fed.and_then(|fed| {
            let at = |offset| SearchPosition { source: self.source, line: fed.line, offset };
            match fed {
                Fed { continues: false, .. } => Some(at(fed.len)),
                Fed { last_char: 0, .. } => last_held,
                Fed { len, last_char, .. } => Some(at(len - last_char)),
            }
        });
        if let Some(at) = resume {
            self.answered = Some(self.answered.map_or(at, |answered| answered.max(at)));
        }
        found
    }

    /// The bytes of text held now: at most the query's longest match plus a line segment.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.window.len()
    }

    /// Where a page that stops now continues: every match up to and including this position has
    /// been returned by [`push`](Self::push) and [`finish`](Self::finish), and a search resumed
    /// there ([`OutputSearch::resume`]) finds exactly the matches after it. It is the position of
    /// the last match returned when nothing after it is settled yet; otherwise a position no
    /// match covers, after every match returned (client.md "Search": a page's `next`). After
    /// [`finish`](Self::finish), it is the end of the last line fed, where only a line that
    /// continues it later could hold a further match. `None` before anything is settled.
    #[must_use]
    pub fn next_position(&self) -> Option<SearchPosition> {
        self.answered
    }

    /// Passes over what a resumed search must not answer again: the match at its start, or
    /// else the character there. Decided once the window holds the longest match there could
    /// be, or at the end of the logical line (`ended`).
    fn skip_resumed(&mut self, ended: bool) {
        if !self.skip_first || (!ended && self.window.len() < self.query.max_match_bytes().max(1)) {
            return;
        }
        self.skip_first = false;
        let skip = self.query.resume_after(&self.window, 0);
        self.window.drain(..skip);
        self.window_start += skip as u64;
        while self.segments.get(1).is_some_and(|(_, start)| *start <= self.window_start) {
            self.segments.pop_front();
        }
    }

    /// Settles the matches no later text can change: those that start more than the query's
    /// longest match before the end of the window (an earlier-starting match that runs past the
    /// end would start after them), and drops the text before where the search goes on.
    fn settle(&mut self) -> Vec<SearchMatch> {
        self.skip_resumed(false);
        if self.skip_first {
            return Vec::new();
        }
        let keep = self.query.max_match_bytes().max(1);
        let safe = floor_boundary(&self.window, self.window.len().saturating_sub(keep));
        let mut cut = safe;
        let mut found: Vec<SearchMatch> = Vec::new();
        let mut last_end = 0;
        for range in self.query.find(&self.window) {
            if range.start >= safe {
                break;
            }
            cut = cut.max(range.end);
            last_end = range.end;
            found.push(self.locate(range));
        }
        if cut > 0 {
            // Where a page may stop: the last match when it reaches the cut (the text after it
            // is not settled), else the character before the cut, which no match covers.
            self.answered = match found.last() {
                Some(last) if last_end == cut => Some(last.at),
                _ => {
                    let before = self.window[..cut].chars().next_back().map_or(0, char::len_utf8);
                    Some(self.position(cut - before))
                }
            };
        }
        self.window.drain(..cut);
        self.window_start += cut as u64;
        while self.segments.get(1).is_some_and(|(_, start)| *start <= self.window_start) {
            self.segments.pop_front();
        }
        found
    }

    /// The position of byte `at` of the window: in the segment it falls in, the last one that
    /// starts at or before it.
    fn position(&self, at: usize) -> SearchPosition {
        let start = self.window_start + at as u64;
        let index = self.segments.partition_point(|(_, segment)| *segment <= start);
        let (line, segment_start) =
            index.checked_sub(1).and_then(|i| self.segments.get(i)).copied().unwrap_or((0, 0));
        let offset = saturating_u32(usize::try_from(start - segment_start).unwrap_or(usize::MAX));
        SearchPosition { source: self.source, line, offset }
    }

    /// The match at `range` of the window.
    fn locate(&self, range: Range<usize>) -> SearchMatch {
        SearchMatch {
            cell: self.cell,
            at: self.position(range.start),
            len: saturating_u32(range.len()),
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
    /// The whole fallback text of one typed output item (client 2.3; spec §9.1 "used for
    /// search"), as the lines [`crate::item::fallback_lines`] makes of it
    /// ([`SearchQuery::item_page`]). Its matches name the item's cell and, as their source, the
    /// item's target; their positions are compared only with each other, and on the wire each
    /// names the item (client.md "Search"), so a find that merges scopes never takes one for a
    /// match in output.
    Item(ItemId),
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
    /// it is after the request's `after`, and is either the position of the page's last match
    /// or a position after the end of every match answered, so that the search resumes there
    /// as [`SearchQuery::resume_after`] says.
    pub next: Option<SearchPosition>,
    /// The scope is an ephemeral surface or a cell of one: nothing was searched (spec §10.5), as
    /// opposed to nothing found. Such a page has no match and no `next`.
    pub unsearchable: bool,
}

impl SearchPage {
    /// The answer for a scope that is not searched: an ephemeral surface or a cell of one.
    #[must_use]
    pub fn unsearchable() -> Self {
        SearchPage { matches: Vec::new(), next: None, unsearchable: true }
    }

    /// Checks a page that answers a request continuing after `after`: the bounds of every
    /// match (a match in a cell's own output names that cell), their order, that `next` moves
    /// on, and that an unsearchable page holds nothing.
    pub fn validate(&self, after: Option<&SearchPosition>) -> Result<(), SearchError> {
        if self.matches.len() > MAX_SEARCH_MATCHES {
            return Err(SearchError::TooManyMatches);
        }
        if self.unsearchable && (!self.matches.is_empty() || self.next.is_some()) {
            return Err(SearchError::UnsearchableWithResults);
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
        let page = SearchPage {
            matches: vec![found(0, 1), found(0, 5), found(2, 0)],
            next: None,
            unsearchable: false,
        };
        assert_eq!(page.validate(None), Ok(()));
        let after = found(0, 0).at;
        assert_eq!(page.validate(Some(&after)), Ok(()));
        assert_eq!(page.validate(Some(&found(0, 1).at)), Err(SearchError::OutOfOrder));
        let swapped =
            SearchPage { matches: vec![found(0, 5), found(0, 1)], next: None, unsearchable: false };
        assert_eq!(swapped.validate(None), Err(SearchError::OutOfOrder));
        // `next` moves on: not before the last match, after `after`.
        let more = SearchPage { next: Some(found(9, 0).at), ..page.clone() };
        assert_eq!(more.validate(Some(&after)), Ok(()));
        let behind = SearchPage { next: Some(found(0, 2).at), ..page.clone() };
        assert_eq!(behind.validate(None), Err(SearchError::OutOfOrder));
        let empty =
            SearchPage { matches: Vec::new(), next: Some(found(4, 0).at), unsearchable: false };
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
            let page = SearchPage { matches: vec![bad], next: None, unsearchable: false };
            assert_eq!(page.validate(None), Err(SearchError::BadMatch), "{bad:?}");
        }
        let own = SearchMatch {
            at: SearchPosition { source: OutputSource::Cell(cell), line: 0, offset: 0 },
            ..found(0, 0)
        };
        assert_eq!(
            SearchPage { matches: vec![own], next: None, unsearchable: false }.validate(None),
            Ok(())
        );
        let full: Vec<_> = (0..=MAX_SEARCH_MATCHES as u64).map(|line| found(line, 0)).collect();
        let too_many = SearchPage { matches: full, next: None, unsearchable: false };
        assert_eq!(too_many.validate(None), Err(SearchError::TooManyMatches));
    }

    #[test]
    fn an_unsearchable_scope_is_not_the_same_as_no_match() {
        // Spec §10.5: an ephemeral surface is never searched, and the page says so.
        let page = SearchPage::unsearchable();
        assert!(page.unsearchable && page.matches.is_empty() && page.next.is_none());
        assert_eq!(page.validate(None), Ok(()));
        assert_ne!(page, SearchPage::default(), "nothing found is another answer");
        let source = OutputSource::Run(RunId::new());
        let next = SearchPosition { source, line: 1, offset: 0 };
        let with_next = SearchPage { next: Some(next), ..SearchPage::unsearchable() };
        assert_eq!(with_next.validate(None), Err(SearchError::UnsearchableWithResults));
    }

    #[test]
    fn a_search_resumes_after_a_match_or_at_the_next_character() {
        let text = "aaaa b aa";
        let q = query("aa", false);
        assert_eq!(q.find(text), vec![0..2, 2..4, 7..9]);
        // After a match: at its end.
        assert_eq!(q.resume_after(text, 0), 2);
        assert_eq!(q.resume_after(text, 2), 4);
        // After a `next` no match covers: at the next character.
        assert_eq!(q.resume_after(text, 4), 5);
        assert_eq!(q.resume_after(text, 9), 9, "the end");
        let folded = query("K", true);
        assert_eq!(folded.resume_after("x\u{212A}y", 1), 4, "a match of another length");
        assert_eq!(folded.resume_after("é", 0), 2, "the next character, not byte");
    }

    #[test]
    fn a_long_logical_line_is_searched_in_bounded_memory() {
        // Spec §10.3: no single line can exhaust memory. 4 MiB in 256 segments, match at the end
        // and across a segment boundary.
        let q = query("needle", true);
        let cell = CellId::new();
        let source = OutputSource::Run(RunId::new());
        let mut search = OutputSearch::new(&q, cell, source);
        let filler = "x".repeat(MAX_TEXT_BYTES);
        let mut found = Vec::new();
        let mut most = 0;
        for index in 0..256u64 {
            let text = match index {
                100 => format!("{}NEE", &filler[3..]),
                101 => format!("dle{}", &filler[3..]),
                _ => filler.clone(),
            };
            let last = index == 255;
            let text = if last { format!("{}needle", &filler[6..]) } else { text };
            found.extend(search.push(index, &segment(&text, !last)));
            most = most.max(search.held_bytes());
        }
        found.extend(search.finish());
        assert!(most <= q.max_match_bytes() + MAX_TEXT_BYTES, "held {most} bytes");
        let at = |line, offset| SearchMatch {
            cell,
            at: SearchPosition { source, line, offset },
            len: 6,
        };
        let tail = u32::try_from(MAX_TEXT_BYTES - 6).unwrap();
        let split = u32::try_from(MAX_TEXT_BYTES - 3).unwrap();
        assert_eq!(found, vec![at(100, split), at(255, tail)]);
    }

    #[test]
    fn a_resumed_search_reads_on_to_pass_the_match_it_resumes_after() {
        // "abababa" in segments "ab" | "ab" | "aba": the whole line's matches of "aba" are at
        // 0 and 4. The first runs on into line 1, which a search resumed after it reads before
        // deciding where to go on; resuming at the overlapping 2 would find a false match.
        let q = query("aba", false);
        let cell = CellId::new();
        let source = OutputSource::Run(RunId::new());
        let lines = vec![segment("ab", true), segment("ab", true), segment("aba", false)];
        let all = q.find_in_output(cell, source, 0, &lines);
        let at: Vec<(u64, u32)> = all.iter().map(|m| (m.at.line, m.at.offset)).collect();
        assert_eq!(at, vec![(0, 0), (2, 0)]);
        let mut resumed = OutputSearch::resume(&q, cell, all[0].at);
        let mut found = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            found.extend(resumed.push(index as u64, line));
        }
        found.extend(resumed.finish());
        assert_eq!(found, all[1..]);
        assert_eq!(resumed.next_position(), Some(SearchPosition { source, line: 2, offset: 3 }));
        // A resumed search passes over lines before its position.
        let mut late = OutputSearch::resume(&q, cell, all[1].at);
        assert!(lines.iter().enumerate().all(|(i, l)| late.push(i as u64, l).is_empty()));
        assert!(late.finish().is_empty());
    }

    #[test]
    fn a_line_cut_off_after_an_empty_segment_goes_on_after_its_matches() {
        // "Ab" and then an empty segment, both continuing, end what is fed: the logical line is
        // cut off, its last character is in the segment before the last, and a page that stops
        // there goes on from it, after the match at "A", not from the end of the line before.
        let q = query("ab", true);
        let cell = CellId::new();
        let source = OutputSource::Run(RunId::new());
        let at = |line, offset| SearchPosition { source, line, offset };
        let lines = vec![segment("x", false), segment("Ab", true), segment("", true)];
        let mut search = OutputSearch::new(&q, cell, source);
        let mut found = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            found.extend(search.push(index as u64, line));
        }
        found.extend(search.finish());
        assert_eq!(found.iter().map(|m| m.at).collect::<Vec<_>>(), vec![at(1, 0)]);
        assert_eq!(search.next_position(), Some(at(1, 1)));
        // Resumed there, it finds nothing more.
        let mut resumed = OutputSearch::resume(&q, cell, at(1, 1));
        assert!(lines.iter().enumerate().all(|(i, l)| resumed.push(i as u64, l).is_empty()));
        assert!(resumed.finish().is_empty());
    }

    #[test]
    fn a_page_holds_what_its_limit_says() {
        assert_eq!(page_limit(0), MAX_SEARCH_MATCHES);
        assert_eq!(page_limit(10), 10);
        assert_eq!(page_limit(u32::MAX), MAX_SEARCH_MATCHES);
    }

    #[test]
    fn an_items_fallback_text_is_searched_in_pages_as_its_lines() {
        // Client.md "Search", item scope: the lines `fallback_lines` makes, paged.
        let q = SearchQuery { text: "ab".into(), ignore_case: false };
        let (cell, target) = (CellId::new(), OutputSource::Run(RunId::new()));
        let text = "ab\tab\nx\nab";
        let lines: Vec<LogicalLine> = crate::item::fallback_lines(text).collect();
        let all = q.find_in_output(cell, target, 0, &lines);
        assert_eq!(all.len(), 3);
        let whole = q.item_page(cell, target, text, None, 0);
        assert_eq!((whole.matches.clone(), whole.next), (all.clone(), None));
        let first = q.item_page(cell, target, text, None, 2);
        assert_eq!(first.matches, all[..2]);
        assert_eq!(first.next, Some(all[1].at), "the last match of a full page");
        let rest = q.item_page(cell, target, text, first.next.as_ref(), 2);
        assert_eq!((rest.matches, rest.next), (all[2..].to_vec(), None));
        // A text of a million matches stops at the page.
        let many = "a".repeat(1_000_000);
        let one = SearchQuery { text: "a".into(), ignore_case: false };
        let page = one.item_page(cell, target, &many, None, 10);
        assert_eq!((page.matches.len(), page.next), (10, Some(page.matches[9].at)));
    }

    proptest! {
        /// Resuming after any match, or after a position between matches, finds exactly the
        /// rest of the whole text's matches.
        #[test]
        fn resuming_finds_the_rest_of_the_matches(
            text in "[aAbkK\u{212A}é ]{0,40}",
            needle in "[aAbkK\u{212A}é]{1,3}",
            ignore_case in any::<bool>(),
        ) {
            let query = SearchQuery { text: needle, ignore_case };
            let all = query.find(&text);
            for (i, found) in all.iter().enumerate() {
                let resume = query.resume_after(&text, found.start);
                prop_assert_eq!(resume, found.end);
                let rest: Vec<Range<usize>> =
                    query.find(&text[resume..]).into_iter().map(|r| r.start + resume..r.end + resume).collect();
                prop_assert_eq!(&rest[..], &all[i + 1..]);
            }
            // A position no match covers.
            for (at, _) in text.char_indices() {
                if all.iter().any(|r| r.start <= at && at < r.end) {
                    continue;
                }
                let resume = query.resume_after(&text, at);
                let rest: Vec<Range<usize>> =
                    query.find(&text[resume..]).into_iter().map(|r| r.start + resume..r.end + resume).collect();
                let expected: Vec<Range<usize>> =
                    all.iter().filter(|r| r.start > at).cloned().collect();
                prop_assert_eq!(rest, expected);
            }
        }

        /// The streaming search finds exactly what a whole-line search finds in every logical
        /// line, across segments, empty segments, and markers.
        #[test]
        fn the_streaming_search_equals_the_whole_line_search(
            parts in proptest::collection::vec(("[aAbkK\u{212A}é ]{0,9}", 0u8..4), 1..60),
            needle in "[aAbkK\u{212A}é]{1,3}",
            ignore_case in any::<bool>(),
        ) {
            let query = SearchQuery { text: needle, ignore_case };
            let cell = CellId::new();
            let source = OutputSource::Run(RunId::new());
            // 0 ends a logical line, 1 and 2 continue it, 3 is a marker.
            let lines: Vec<LogicalLine> = parts
                .iter()
                .map(|(text, kind)| match kind {
                    3 => LogicalLine::cleared(),
                    0 => segment(text, false),
                    _ => segment(text, true),
                })
                .collect();
            let mut expected = Vec::new();
            let mut whole = String::new();
            let mut starts: Vec<(u64, usize)> = Vec::new();
            let end_line = |whole: &mut String, starts: &mut Vec<(u64, usize)>, out: &mut Vec<SearchMatch>| {
                for range in query.find(whole) {
                    let at = starts.partition_point(|(_, s)| *s <= range.start) - 1;
                    let (line, start) = starts[at];
                    out.push(SearchMatch {
                        cell,
                        at: SearchPosition { source, line, offset: (range.start - start) as u32 },
                        len: range.len() as u32,
                    });
                }
                whole.clear();
                starts.clear();
            };
            for (index, line) in lines.iter().enumerate() {
                if line.is_marker() {
                    end_line(&mut whole, &mut starts, &mut expected);
                    continue;
                }
                starts.push((index as u64, whole.len()));
                whole.push_str(line.text.text());
                if !line.continues {
                    end_line(&mut whole, &mut starts, &mut expected);
                }
            }
            end_line(&mut whole, &mut starts, &mut expected);
            prop_assert_eq!(query.find_in_output(cell, source, 0, &lines), expected);
        }

        /// A page may stop after any line: the matches returned so far end at its
        /// `next_position`, and searches resumed there, page after page, find exactly the rest,
        /// also when a page stops inside a logical line or inside a match that runs on into the
        /// next segment.
        #[test]
        fn pages_that_stop_anywhere_and_resume_find_every_match_once(
            parts in proptest::collection::vec(("[aAbkK\u{212A}é ]{0,9}", 0u8..4), 1..50),
            needle in "[aAbkK\u{212A}é]{1,3}",
            ignore_case in any::<bool>(),
            page_lines in 1usize..6,
        ) {
            let query = SearchQuery { text: needle, ignore_case };
            let cell = CellId::new();
            let source = OutputSource::Run(RunId::new());
            let lines: Vec<LogicalLine> = parts
                .iter()
                .map(|(text, kind)| match kind {
                    3 => LogicalLine::cleared(),
                    0 => segment(text, false),
                    _ => segment(text, true),
                })
                .collect();
            let expected = query.find_in_output(cell, source, 0, &lines);
            let mut got: Vec<SearchMatch> = Vec::new();
            let mut after: Option<SearchPosition> = None;
            let mut pages = 0;
            let text_bytes: usize = lines.iter().map(|line| line.text.text().len()).sum();
            'pages: loop {
                pages += 1;
                prop_assert!(pages <= text_bytes + 2 * lines.len() + 2, "the pages move on");
                let (mut search, mut index) = match after {
                    Some(at) => (OutputSearch::resume(&query, cell, at), at.line as usize),
                    None => (OutputSearch::new(&query, cell, source), 0),
                };
                let mut page = Vec::new();
                let mut fed = 0;
                loop {
                    let Some(line) = lines.get(index) else {
                        page.extend(search.finish());
                        // A page that stops at the end goes on from there: after its matches.
                        if let Some(next) = search.next_position() {
                            prop_assert!(page.iter().all(|m| m.at <= next), "{page:?} {next:?}");
                        }
                        got.extend(page);
                        break 'pages;
                    };
                    page.extend(search.push(index as u64, line));
                    index += 1;
                    fed += 1;
                    // A page stops only where it has moved on past where it started.
                    let next = search.next_position().filter(|n| after.is_none_or(|a| *n > a));
                    if fed >= page_lines && let Some(next) = next {
                        prop_assert!(page.iter().all(|m| m.at <= next), "{page:?} {next:?}");
                        got.extend(page);
                        after = Some(next);
                        break;
                    }
                }
            }
            prop_assert_eq!(got, expected);
        }

        /// Cutting a logical line into segments never changes what a search finds in it.
        #[test]
        fn segments_do_not_change_what_is_found(
            words in proptest::collection::vec("[aAbKk\u{212A}é ]{0,6}", 1..40),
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
            let page = SearchPage { matches: found, next: None, unsearchable: false };
            prop_assert_eq!(page.validate(None), Ok(()));
        }
    }
}
