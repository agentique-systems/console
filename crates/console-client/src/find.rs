//! Find in output, as a client keeps it (spec §3.8 "Search: within a cell, within a surface
//! ... including output not currently loaded", F-019; client.md "Search").
//!
//! A [`Find`] is one search of a cell or a surface while its user moves through the matches:
//! it asks the daemon for one page after another ([`Find::next_request`], [`Find::answer`])
//! until the daemon says there is no more or it holds [`MAX_FIND_MATCHES`], keeps the matches
//! in document order, and moves a current match forward and back ([`Find::next_match`],
//! [`Find::previous_match`]). It does no I/O: the caller sends the requests and hands it the pages.
//!
//! * **Document order.** The daemon answers in the order of output sources (client.md "Search":
//!   "a client that shows matches in document order sorts them itself"). A find orders matches
//!   by the place of their cell in the document, then by position: within a cell, its runs in
//!   the order they ran, then lines, then offsets. Matches in a cell the document no longer
//!   holds are dropped.
//! * **Bounded.** At most [`MAX_FIND_MATCHES`] are held; a find that reaches it stops asking
//!   and says so ([`Find::is_truncated`]).
//! * **The current match is a position**, not an index, so pages that arrive while the user
//!   moves never make it jump.
//! * **Paused after empty pages.** The daemon ends a page early, even with no match, to bound
//!   its work. After [`MAX_EMPTY_PAGES`] such pages in a row a find stops asking
//!   ([`FindStatus::Paused`]) until its user asks it to go on ([`Find::keep_searching`]): a text
//!   that is rare in a lot of output that is not indexed yet does not keep the daemon reading.
//! * **BUSY is not a failure.** The daemon answers a page that waited while a newer search of
//!   the same scope came on the same connection with `BUSY` (client.md "Search"), for instance
//!   from another pane of the same window. The find asks for the same page again
//!   ([`Find::busy`]); the caller waits a moment first.

use console_domain::ids::CellId;
use console_domain::search::{
    SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope,
};

/// Matches one find holds at most *(tunable)*: a common text in a long run has millions; a
/// find shows the first ones and says there are more.
pub const MAX_FIND_MATCHES: usize = 10_000;

/// Pages without a match in a row after which a find stops asking for more until its user asks
/// it to go on *(tunable)*.
pub const MAX_EMPTY_PAGES: u32 = 3;

/// Where a find stands with the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindStatus {
    /// Pages are still to come.
    Searching,
    /// Every match is held, or as many as a find holds.
    Done,
    /// Pages are still to come, and [`MAX_EMPTY_PAGES`] pages in a row held no match: none is
    /// asked for until [`Find::keep_searching`].
    Paused,
    /// The scope is not searched (an ephemeral surface or a cell of one, spec §10.5).
    Unsearchable,
    /// The daemon refused or failed the search; the text says why (shown as the daemon's
    /// text, which the caller sanitises).
    Failed(String),
}

/// One find in a cell or a surface (module documentation).
#[derive(Debug, Clone)]
pub struct Find {
    /// The next page's request: its `after` is where the daemon continues.
    request: SearchRequest,
    /// The matches held, in document order, each with its cell's place.
    matches: Vec<(usize, SearchMatch)>,
    current: Option<SearchPosition>,
    status: FindStatus,
    /// A page was asked for and has not been answered.
    asked: bool,
    truncated: bool,
    /// Pages in a row that held no match.
    empty_pages: u32,
}

impl Find {
    /// A find of `query` in `scope`; nothing is asked yet ([`Find::next_request`]).
    #[must_use]
    pub fn new(scope: SearchScope, query: SearchQuery) -> Self {
        Find {
            request: SearchRequest { scope, query, after: None, limit: 0 },
            matches: Vec::new(),
            current: None,
            status: FindStatus::Searching,
            asked: false,
            truncated: false,
            empty_pages: 0,
        }
    }

    /// Where the find looks.
    #[must_use]
    pub fn scope(&self) -> SearchScope {
        self.request.scope
    }

    /// What it looks for.
    #[must_use]
    pub fn query(&self) -> &SearchQuery {
        &self.request.query
    }

    /// Where it stands with the daemon.
    #[must_use]
    pub fn status(&self) -> &FindStatus {
        &self.status
    }

    /// The request for the next page, when one is due and none is on its way; the caller
    /// sends it and hands the answer to [`Find::answer`] or [`Find::failed`].
    pub fn next_request(&mut self) -> Option<SearchRequest> {
        if self.status != FindStatus::Searching || self.asked {
            return None;
        }
        self.asked = true;
        Some(self.request.clone())
    }

    /// The page that answers the last request. `place` gives the place of a cell in the
    /// document (`None`: the document no longer holds it). A page that does not answer the
    /// request (out of order, or not moving on) fails the find.
    pub fn answer(&mut self, page: SearchPage, place: impl Fn(CellId) -> Option<usize>) {
        if !self.asked {
            return;
        }
        self.asked = false;
        if let Err(error) = page.validate(self.request.after.as_ref()) {
            self.status = FindStatus::Failed(error.to_string());
            return;
        }
        if page.unsearchable {
            self.status = FindStatus::Unsearchable;
            return;
        }
        self.empty_pages = if page.matches.is_empty() { self.empty_pages + 1 } else { 0 };
        for found in page.matches {
            if self.matches.len() >= MAX_FIND_MATCHES {
                self.truncated = true;
                break;
            }
            let Some(at) = place(found.cell) else { continue };
            let key = (at, found.at);
            let index = self.matches.partition_point(|(place, m)| (*place, m.at) < key);
            self.matches.insert(index, (at, found));
        }
        self.status = match page.next {
            Some(next) if !self.truncated => {
                self.request.after = Some(next);
                if self.empty_pages >= MAX_EMPTY_PAGES {
                    FindStatus::Paused
                } else {
                    FindStatus::Searching
                }
            }
            _ => FindStatus::Done,
        };
    }

    /// Goes on asking for pages after a pause ([`FindStatus::Paused`]); otherwise nothing.
    pub fn keep_searching(&mut self) {
        if self.status == FindStatus::Paused {
            self.status = FindStatus::Searching;
            self.empty_pages = 0;
        }
    }

    /// The daemon answered the last request with `BUSY` (module documentation): the same page
    /// is due again ([`Find::next_request`]), and the find stays where it stands.
    pub fn busy(&mut self) {
        self.asked = false;
    }

    /// The last request failed: `why` says how.
    pub fn failed(&mut self, why: impl Into<String>) {
        self.asked = false;
        self.status = FindStatus::Failed(why.into());
    }

    /// Orders the matches again after the document changed: cells moved, or were deleted
    /// (their matches are dropped).
    pub fn reorder(&mut self, place: impl Fn(CellId) -> Option<usize>) {
        let mut matches: Vec<(usize, SearchMatch)> = std::mem::take(&mut self.matches)
            .into_iter()
            .filter_map(|(_, found)| place(found.cell).map(|at| (at, found)))
            .collect();
        matches.sort_by_key(|(place, found)| (*place, found.at));
        self.matches = matches;
        if self.current.is_some_and(|current| self.index_of(current).is_none()) {
            self.current = None;
        }
    }

    /// The number of matches held.
    #[must_use]
    pub fn count(&self) -> usize {
        self.matches.len()
    }

    /// Whether the find stopped at [`MAX_FIND_MATCHES`] with more to come.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// The matches held, in document order.
    pub fn matches(&self) -> impl Iterator<Item = &SearchMatch> {
        self.matches.iter().map(|(_, found)| found)
    }

    /// The current match and its number among the matches held, from 1.
    #[must_use]
    pub fn current(&self) -> Option<(usize, &SearchMatch)> {
        let index = self.index_of(self.current?)?;
        Some((index + 1, &self.matches[index].1))
    }

    /// Moves to the next match in document order, from the first one; after the last it goes
    /// round to the first once every match is held (while pages are to come it stays).
    /// Returns the new current match.
    pub fn next_match(&mut self) -> Option<SearchMatch> {
        let index = match self.current.and_then(|at| self.index_of(at)) {
            None => 0,
            Some(index) if index + 1 < self.matches.len() => index + 1,
            Some(_) if self.status != FindStatus::Done => return self.current_match(),
            Some(_) => 0,
        };
        self.go(index)
    }

    /// Moves to the previous match, from the last one; before the first it goes round to the
    /// last. Returns the new current match.
    pub fn previous_match(&mut self) -> Option<SearchMatch> {
        let last = self.matches.len().checked_sub(1)?;
        let index = match self.current.and_then(|at| self.index_of(at)) {
            Some(index) if index > 0 => index - 1,
            _ => last,
        };
        self.go(index)
    }

    fn go(&mut self, index: usize) -> Option<SearchMatch> {
        let found = self.matches.get(index).map(|(_, found)| *found)?;
        self.current = Some(found.at);
        Some(found)
    }

    fn current_match(&self) -> Option<SearchMatch> {
        self.current.and_then(|at| self.index_of(at)).map(|index| self.matches[index].1)
    }

    fn index_of(&self, at: SearchPosition) -> Option<usize> {
        self.matches.iter().position(|(_, found)| found.at == at)
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::{RunId, SurfaceId};
    use console_domain::output::OutputSource;

    use super::*;

    fn query() -> SearchQuery {
        SearchQuery { text: "err".into(), ignore_case: true }
    }

    fn at(source: OutputSource, line: u64) -> SearchPosition {
        SearchPosition { source, line, offset: 0 }
    }

    fn found(cell: CellId, source: OutputSource, line: u64) -> SearchMatch {
        SearchMatch { cell, at: at(source, line), len: 3 }
    }

    #[test]
    fn pages_are_asked_one_at_a_time_until_there_is_no_next() {
        let mut find = Find::new(SearchScope::Surface(SurfaceId::new()), query());
        let (cell, source) = (CellId::new(), OutputSource::Run(RunId::new()));
        let first = find.next_request().expect("the first page is asked for");
        assert_eq!(first.after, None);
        assert_eq!(find.next_request(), None, "one page at a time");
        let page = SearchPage {
            matches: vec![found(cell, source, 1)],
            next: Some(at(source, 9)),
            unsearchable: false,
        };
        find.answer(page, |_| Some(0));
        assert_eq!(find.status(), &FindStatus::Searching);
        let second = find.next_request().expect("the next page");
        assert_eq!(second.after, Some(at(source, 9)), "continues from next");
        find.answer(SearchPage::default(), |_| Some(0));
        assert_eq!(find.status(), &FindStatus::Done);
        assert_eq!(find.next_request(), None);
        assert_eq!(find.count(), 1);
    }

    /// M2-05 round 2, decision 3: BUSY is not a failure; the same page is asked for again.
    #[test]
    fn a_busy_page_is_asked_for_again() {
        let mut find = Find::new(SearchScope::Surface(SurfaceId::new()), query());
        let source = OutputSource::Run(RunId::new());
        let first = find.next_request().unwrap();
        find.answer(
            SearchPage { matches: Vec::new(), next: Some(at(source, 4)), unsearchable: false },
            |_| Some(0),
        );
        let second = find.next_request().unwrap();
        assert_ne!(second, first);
        find.busy();
        assert_eq!(find.status(), &FindStatus::Searching, "not a failure");
        assert_eq!(find.next_request(), Some(second), "the same page again");
        assert_eq!(find.next_request(), None, "one page at a time");
    }

    #[test]
    fn matches_go_in_document_order_and_navigation_wraps_once_complete() {
        // Two cells; the second's run is older, so the daemon answers it first.
        let (first, second) = (CellId::new(), CellId::new());
        let older = OutputSource::Run(RunId::new());
        let newer = OutputSource::Run(RunId::new());
        let place = move |cell: CellId| {
            if cell == first {
                Some(0)
            } else if cell == second {
                Some(1)
            } else {
                None
            }
        };
        let mut find = Find::new(SearchScope::Surface(SurfaceId::new()), query());
        find.next_request();
        let page = SearchPage {
            matches: vec![found(second, older, 3), found(first, newer, 7)],
            next: Some(at(newer, 7)),
            unsearchable: false,
        };
        find.answer(page, place);
        let order: Vec<CellId> = find.matches().map(|m| m.cell).collect();
        assert_eq!(order, vec![first, second]);
        assert_eq!(find.next_match().map(|m| m.cell), Some(first));
        assert_eq!(find.next_match().map(|m| m.cell), Some(second));
        // At the last match while pages are still to come: it stays.
        assert_eq!(find.next_match().map(|m| m.cell), Some(second));
        assert_eq!(find.current().map(|(n, _)| n), Some(2));
        find.next_request();
        find.answer(SearchPage::default(), place);
        assert_eq!(find.next_match().map(|m| m.cell), Some(first), "round to the first");
        assert_eq!(find.previous_match().map(|m| m.cell), Some(second), "back round to the last");
        // The first cell moves below the second.
        find.reorder(|cell| place(cell).map(|p| 1 - p));
        assert_eq!(find.current().map(|(n, m)| (n, m.cell)), Some((1, second)));
        // The second cell is deleted.
        find.reorder(|cell| (cell == first).then_some(0));
        assert_eq!(find.count(), 1);
        assert_eq!(find.current(), None);
    }

    #[test]
    fn a_page_out_of_order_or_unsearchable_ends_the_find() {
        let source = OutputSource::Run(RunId::new());
        let cell = CellId::new();
        let mut find = Find::new(SearchScope::Cell(cell), query());
        find.next_request();
        let page = SearchPage {
            matches: vec![found(cell, source, 5), found(cell, source, 2)],
            next: None,
            unsearchable: false,
        };
        find.answer(page, |_| Some(0));
        assert!(matches!(find.status(), FindStatus::Failed(_)));
        let mut find = Find::new(SearchScope::Cell(cell), query());
        find.next_request();
        find.answer(SearchPage::unsearchable(), |_| Some(0));
        assert_eq!(find.status(), &FindStatus::Unsearchable);
        assert_eq!(find.next_match(), None);
        let mut find = Find::new(SearchScope::Cell(cell), query());
        find.answer(SearchPage::default(), |_| Some(0));
        assert_eq!(find.status(), &FindStatus::Searching, "an answer nobody asked for");
        find.next_request();
        find.failed("no such cell");
        assert_eq!(find.status(), &FindStatus::Failed("no such cell".into()));
    }

    #[test]
    fn a_find_pauses_after_empty_pages_until_asked_to_go_on() {
        let source = OutputSource::Run(RunId::new());
        let cell = CellId::new();
        let mut find = Find::new(SearchScope::Cell(cell), query());
        for line in 1..=MAX_EMPTY_PAGES as u64 {
            assert!(find.next_request().is_some(), "page {line}");
            let page = SearchPage {
                matches: Vec::new(),
                next: Some(at(source, line)),
                unsearchable: false,
            };
            find.answer(page, |_| Some(0));
        }
        assert_eq!(find.status(), &FindStatus::Paused);
        assert_eq!(find.next_request(), None, "no page while paused");
        find.keep_searching();
        let request = find.next_request().expect("asked again");
        assert_eq!(request.after, Some(at(source, u64::from(MAX_EMPTY_PAGES))));
        // A page with a match starts the count again.
        let page = SearchPage {
            matches: vec![found(cell, source, 10)],
            next: Some(at(source, 11)),
            unsearchable: false,
        };
        find.answer(page, |_| Some(0));
        assert_eq!(find.status(), &FindStatus::Searching);
    }

    #[test]
    fn a_find_holds_at_most_its_bound() {
        let source = OutputSource::Run(RunId::new());
        let cell = CellId::new();
        let mut find = Find::new(SearchScope::Cell(cell), query());
        let mut line = 0;
        while find.status() == &FindStatus::Searching {
            let Some(_) = find.next_request() else { break };
            let matches: Vec<SearchMatch> =
                (line..line + 4_096).map(|l| found(cell, source, l)).collect();
            line += 4_096;
            let next = matches.last().map(|m| m.at);
            find.answer(SearchPage { matches, next, unsearchable: false }, |_| Some(0));
        }
        assert_eq!(find.count(), MAX_FIND_MATCHES);
        assert!(find.is_truncated());
        assert_eq!(find.status(), &FindStatus::Done);
    }
}
