//! Find in output, as a client keeps it (spec §3.8 "Search: within a cell, within a surface
//! ... including output not currently loaded", F-019; client.md "Search").
//!
//! A [`Find`] is one search of a cell or a surface while its user moves through the matches:
//! it asks the daemon for one page after another ([`Find::next_request`], [`Find::answer`])
//! until the scope is searched or it holds [`MAX_FIND_MATCHES`], keeps the matches in document
//! order, and moves a current match forward and back ([`Find::next_match`],
//! [`Find::previous_match`]). It does no I/O: the caller sends the requests and hands it the
//! pages.
//!
//! * **From where its user is.** A find made with [`Find::starting_at`] starts at a position (the
//!   [`Origin`]: the first line the user sees, or the end of the output a pane follows) and
//!   searches both ways from it, first in the [`Direction`] it was given. The daemon's pages
//!   only go forward (client.md "Search": `after`), so the find searches *behind* its origin in
//!   windows: one page chain from [`FIRST_WINDOW_LINES`] lines before the origin up to it, then
//!   one from [`WINDOW_GROWTH`] times as many lines before that up to where the last began, and
//!   so on to the first line the output still keeps, then from the start of the scope up to
//!   there. A line near the end of a long output is so found by the first page, however long
//!   the output is. *Ahead* of the origin it asks the daemon's pages as they come; when a
//!   window's last page reads on past the part searched ahead, the side ahead goes on from
//!   where that page stopped. The two ways together cover the scope once; a match found twice
//!   is held once. A page continues only *after* a position: the side ahead of an origin at
//!   line 0 starts just before the origin's stream, at a position no stream holds (client.md
//!   "Search": a page continues by comparison, whether or not the source it names exists), so
//!   that it finds a match at the stream's first byte itself.
//! * **Contiguous around the origin.** The matches held are every match of one stretch of the
//!   scope, in the order of [`SearchPosition`], that reaches the origin: no part of the scope
//!   between a match held and the origin is left unsearched. A window's pages run *toward* the
//!   origin, so its matches are held once the window is searched, not page by page: until
//!   then its user cannot go to them, and the first match is the nearest.
//! * **Where windows begin.** A window, and the side ahead, begins at the start of a line
//!   segment the find chose, not at a match or a `next`. In a logical line longer than one
//!   segment the daemon then searches the line from that segment on as if it began there
//!   (client.md "Search": where a search resumes): for a text whose matches can overlap (`aa`,
//!   `aba`), a find may so hold, near where a window or the side ahead begins, a match that
//!   overlaps one held before it.
//! * **Document order.** The daemon answers in the order of output sources (client.md "Search":
//!   "a client that shows matches in document order sorts them itself"). A find orders matches
//!   by the place of their cell in the document, then by position: within a cell, its runs in
//!   the order they ran, then lines, then offsets. Matches in a cell the document no longer
//!   holds are dropped.
//! * **Bounded.** At most [`MAX_FIND_MATCHES`] are held: the nearest the origin, those the way
//!   the find goes first before the others. A find that reaches it stops asking and says so
//!   ([`Find::is_truncated`]).
//! * **The current match is a position**, not an index, so pages that arrive while the user
//!   moves never make it jump. The first one is the nearest match the first way from the origin
//!   ([`Find::first_match`]); next and previous go on in document order, and stay at the last
//!   (first) match held while pages that way are still to come.
//! * **Paused after empty pages.** The daemon ends a page early, even with no match, to bound
//!   its work. After [`MAX_EMPTY_PAGES`] pages in a row without a match, a find stops asking
//!   ([`FindStatus::Paused`]) until its user asks it to go on ([`Find::keep_searching`]): a
//!   text that is rare in a lot of output that is not indexed yet does not keep the daemon
//!   reading, also behind the origin and during a flood (load control). One exception: the
//!   pages of the first window, unless it reaches back to the start of the scope (it is then
//!   unbounded), count once, when it is searched (with a match if any of them had one), so
//!   that the lines nearest the origin are always searched. A pause may so come in the middle
//!   of a window; its matches so far wait for the rest of it. [`Find::searched_lines`] says
//!   how far it got.
//! * **BUSY is not a failure.** The daemon answers a page that waited while a newer search of
//!   the same scope came on the same connection with `BUSY` (client.md "Search"), for instance
//!   from another pane of the same window. The find asks for the same page again
//!   ([`Find::busy`]); the caller waits a moment first.

use std::collections::{HashSet, VecDeque};
use std::ops::Range;

use console_domain::ids::{CellId, RunId};
use console_domain::output::OutputSource;
use console_domain::search::{
    SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope, comes_after,
};

/// Matches one find holds at most *(tunable)*: a common text in a long run has millions; a
/// find shows those nearest where it started and says there are more.
pub const MAX_FIND_MATCHES: usize = 10_000;

/// Pages without a match in a row after which a find stops asking for more until its user asks
/// it to go on *(tunable)*.
pub const MAX_EMPTY_PAGES: u32 = 3;

/// Lines of the first window a find searches behind its origin *(tunable)*: a line this near
/// the origin is found by the find's first page.
pub const FIRST_WINDOW_LINES: u64 = 4_096;

/// How much longer each window behind the origin is than the one before *(tunable)*: the
/// windows reach the start of a long output in few pages.
pub const WINDOW_GROWTH: u64 = 4;

/// Which way from its origin a find searches first and its user moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Toward the end: later lines, later cells.
    Forward,
    /// Toward the start.
    Backward,
}

/// Where a find starts: a position in an output stream of the scope, the cell it is in, and
/// the lines the stream had when the find started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    /// The cell whose output holds the position.
    pub cell: CellId,
    /// The position: a line of the stream (its end for a pane that follows output), offset 0.
    pub at: SearchPosition,
    /// The stream's line count when the find started.
    pub lines: u64,
    /// The stream's first kept line when the find started (`OutputSize::first_line`): lines
    /// before it were removed, and no window begins before it.
    pub first_line: u64,
}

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

/// The search behind the origin: one window's page chain at a time (module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behind {
    /// Everything before the origin is searched.
    Done,
    /// A window: its pages continue after `after` (`None`: the start of the scope) until one
    /// reaches `stop`, where the part already searched begins; its own matches are those at
    /// or before `stop`. It began after `from`, at line `start` of the origin's stream (0 for
    /// the last one, which begins at the scope's start), and is `lines` long.
    Window {
        after: Option<SearchPosition>,
        from: Option<SearchPosition>,
        stop: SearchPosition,
        start: u64,
        lines: u64,
    },
}

/// Which part of the scope a page was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Behind,
    Ahead,
}

/// The position a window that begins at line `start` of `origin`'s stream continues after: the
/// line before it (so a match at the start of line `start` is found), or the scope's start for
/// the first lines.
fn window_after(origin: &Origin, start: u64) -> Option<SearchPosition> {
    (start > 0).then(|| SearchPosition { source: origin.at.source, line: start - 1, offset: 0 })
}

/// The position just before the first position of `source` in the order of [`SearchPosition`]
/// (output sources by ID, a run's stream before a cell's of the same ID), which no stream holds:
/// a page that continues after it begins with the first byte of `source`. `None` when no ID can
/// name it, which UUIDv7 identifiers make practically impossible.
fn just_before(source: OutputSource) -> Option<SearchPosition> {
    let before = match source {
        OutputSource::Cell(cell) => OutputSource::Run(RunId::from_bytes(&cell.to_bytes()).ok()?),
        OutputSource::Run(run) => {
            let id = u128::from_be_bytes(run.to_bytes()).checked_sub(1)?;
            OutputSource::Cell(CellId::from_bytes(&id.to_be_bytes()).ok()?)
        }
    };
    Some(SearchPosition { source: before, line: u64::MAX, offset: u32::MAX })
}

/// The window behind `origin` that ends at line `end` of its stream, where the part searched
/// begins (`stop`), and is `lines` long. It begins no earlier than the stream's first kept
/// line; once one began there, the next begins at the start of the scope.
fn window(origin: &Origin, end: u64, stop: SearchPosition, lines: u64) -> Behind {
    let start =
        if end <= origin.first_line { 0 } else { end.saturating_sub(lines).max(origin.first_line) };
    let from = window_after(origin, start);
    Behind::Window { after: from, from, stop, start, lines }
}

/// One find in a cell or a surface (module documentation).
#[derive(Debug, Clone)]
pub struct Find {
    scope: SearchScope,
    query: SearchQuery,
    origin: Option<Origin>,
    /// The way pages are asked first, and the way the user last moved.
    direction: Direction,
    behind: Behind,
    /// The next page ahead continues after this (`None`: the start of the scope); `None` once
    /// everything ahead is searched. Of a page ahead of an origin, the matches before the
    /// origin are passed over: they are the first window's.
    ahead: Option<Option<SearchPosition>>,
    /// The first line of the origin's stream from which on everything up to the origin is
    /// searched.
    searched_from: u64,
    /// The page on its way: which part, and its `after`.
    asked: Option<(Side, Option<SearchPosition>)>,
    /// The matches the window in progress found so far, in order: held once the window is
    /// searched. At most [`MAX_FIND_MATCHES`], the nearest the origin.
    pending: VecDeque<SearchMatch>,
    /// Matches of the window in progress farther from the origin were left out of `pending`.
    pending_cut: bool,
    /// The matches held, in document order, each with its cell's place.
    matches: Vec<(usize, SearchMatch)>,
    held: HashSet<SearchPosition>,
    /// The origin's cell's place in the document, as of the last page or reorder.
    origin_place: Option<usize>,
    current: Option<SearchPosition>,
    status: FindStatus,
    truncated: bool,
    /// Pages in a row that took the search further from its origin and held no match.
    empty_pages: u32,
}

impl Find {
    /// A find of `query` in `scope` from its start, forward; nothing is asked yet
    /// ([`Find::next_request`]).
    #[must_use]
    pub fn new(scope: SearchScope, query: SearchQuery) -> Self {
        Find {
            scope,
            query,
            origin: None,
            direction: Direction::Forward,
            behind: Behind::Done,
            ahead: Some(None),
            searched_from: 0,
            asked: None,
            pending: VecDeque::new(),
            pending_cut: false,
            matches: Vec::new(),
            held: HashSet::new(),
            origin_place: None,
            current: None,
            status: FindStatus::Searching,
            truncated: false,
            empty_pages: 0,
        }
    }

    /// A find of `query` in `scope` from `origin`, first in `direction` (module
    /// documentation); nothing is asked yet ([`Find::next_request`]). An origin before the
    /// stream's first kept line starts at that line.
    #[must_use]
    pub fn starting_at(
        scope: SearchScope,
        query: SearchQuery,
        origin: Origin,
        direction: Direction,
    ) -> Self {
        let line = origin.at.line.max(origin.first_line);
        let origin = Origin { at: SearchPosition { line, offset: 0, ..origin.at }, ..origin };
        Find {
            origin: Some(origin),
            direction,
            behind: window(&origin, line, origin.at, FIRST_WINDOW_LINES),
            // From the start of the line before, so that a match at the start of the origin's
            // line is ahead; at line 0, from just before the stream. Should no position name
            // that, after the first byte, which the first window then reaches first.
            ahead: Some(Some(
                window_after(&origin, line)
                    .or_else(|| just_before(origin.at.source))
                    .unwrap_or(origin.at),
            )),
            searched_from: line,
            ..Find::new(scope, query)
        }
    }

    /// Where the find looks.
    #[must_use]
    pub fn scope(&self) -> SearchScope {
        self.scope
    }

    /// What it looks for.
    #[must_use]
    pub fn query(&self) -> &SearchQuery {
        &self.query
    }

    /// Where it started, when it did not start at the start of its scope.
    #[must_use]
    pub fn origin(&self) -> Option<&Origin> {
        self.origin.as_ref()
    }

    /// Where it stands with the daemon.
    #[must_use]
    pub fn status(&self) -> &FindStatus {
        &self.status
    }

    /// The way it asks pages first.
    #[must_use]
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Asks pages `direction` first from now on (the user moved that way): F3 and Shift+F3
    /// continue in their directions.
    pub fn set_direction(&mut self, direction: Direction) {
        self.direction = direction;
    }

    /// The part to ask next: the first window while only it can reach the first byte of the
    /// origin's stream (the side ahead starts after it), else the find's direction first, then
    /// the other.
    fn side(&self) -> Option<Side> {
        let behind = self.behind != Behind::Done;
        let ahead = self.ahead.is_some();
        let first_byte = match (self.origin, self.behind) {
            (Some(origin), Behind::Window { stop, .. }) => {
                origin.at.line == 0 && stop == origin.at && self.ahead == Some(Some(origin.at))
            }
            _ => false,
        };
        match self.direction {
            _ if first_byte => Some(Side::Behind),
            Direction::Backward if behind => Some(Side::Behind),
            Direction::Forward if ahead => Some(Side::Ahead),
            _ if behind => Some(Side::Behind),
            _ if ahead => Some(Side::Ahead),
            _ => None,
        }
    }

    /// The request for the next page, when one is due and none is on its way; the caller
    /// sends it and hands the answer to [`Find::answer`] or [`Find::failed`].
    pub fn next_request(&mut self) -> Option<SearchRequest> {
        if self.status != FindStatus::Searching || self.asked.is_some() {
            return None;
        }
        let side = self.side()?;
        let after = match (side, self.behind) {
            (Side::Behind, Behind::Window { after, .. }) => after,
            (Side::Behind, Behind::Done) => return None,
            (Side::Ahead, _) => self.ahead.flatten(),
        };
        self.asked = Some((side, after));
        Some(SearchRequest { scope: self.scope, query: self.query.clone(), after, limit: 0 })
    }

    /// The page that answers the last request. `place` gives the place of a cell in the
    /// document (`None`: the document no longer holds it). A page that does not answer the
    /// request (out of order, or not moving on) fails the find. Pages without a match count
    /// toward the pause, those of a bounded first window once (module documentation).
    pub fn answer(&mut self, page: SearchPage, place: impl Fn(CellId) -> Option<usize>) {
        let Some((side, after)) = self.asked.take() else { return };
        if let Err(error) = page.validate(after.as_ref()) {
            self.status = FindStatus::Failed(error.to_string());
            return;
        }
        if page.unsearchable {
            self.status = FindStatus::Unsearchable;
            return;
        }
        self.origin_place = self.origin.and_then(|origin| place(origin.cell));
        let moved = match side {
            Side::Ahead => {
                let origin = self.origin.map(|origin| origin.at);
                let found: Vec<SearchMatch> = page
                    .matches
                    .into_iter()
                    .filter(|found| origin.is_none_or(|origin| found.at >= origin))
                    .collect();
                let any = !found.is_empty();
                self.hold(found, &place);
                self.ahead = page.next.map(Some);
                Some(any)
            }
            Side::Behind => self.window_page(page, &place),
        };
        if let Some(found) = moved {
            self.empty_pages = if found { 0 } else { self.empty_pages + 1 };
        }
        self.matches.sort_unstable_by_key(|(place, found)| (*place, found.at));
        if self.truncated {
            self.pending.clear();
        }
        self.status = if self.truncated || (self.behind == Behind::Done && self.ahead.is_none()) {
            FindStatus::Done
        } else if self.empty_pages >= MAX_EMPTY_PAGES {
            FindStatus::Paused
        } else {
            FindStatus::Searching
        };
    }

    /// A page of the window behind the origin. The window goes on, or it is searched: its
    /// matches are held, nearest the origin first, with those its last page read past the part
    /// searched ahead, from where the side ahead goes on; and the next window, further back,
    /// begins. Returns whether the page held a match, for the pause; for the first window,
    /// while it is bounded, `None` until it is searched, then whether any of its pages did.
    fn window_page(
        &mut self,
        page: SearchPage,
        place: &dyn Fn(CellId) -> Option<usize>,
    ) -> Option<bool> {
        let Behind::Window { from, stop, start, lines, .. } = self.behind else { return None };
        let first_bounded = from.is_some() && self.origin.is_some_and(|origin| stop == origin.at);
        let (own, past): (Vec<SearchMatch>, Vec<SearchMatch>) =
            page.matches.into_iter().partition(|found| found.at <= stop);
        let page_found = !own.is_empty();
        for found in own {
            if self.pending.len() == MAX_FIND_MATCHES {
                self.pending.pop_front();
                self.pending_cut = true;
            }
            self.pending.push_back(found);
        }
        if let Some(next) = page.next.filter(|next| *next < stop) {
            self.behind = Behind::Window { after: Some(next), from, stop, start, lines };
            return (!first_bounded).then_some(page_found);
        }
        let past: Vec<SearchMatch> = match (self.origin, self.ahead) {
            (Some(origin), Some(searched)) => past
                .into_iter()
                .filter(|found| found.at >= origin.at && comes_after(&found.at, searched.as_ref()))
                .collect(),
            _ => Vec::new(),
        };
        if let Some(searched) = self.ahead {
            self.ahead = match page.next {
                None => None,
                Some(next) if comes_after(&next, searched.as_ref()) => Some(Some(next)),
                Some(_) => Some(searched),
            };
        }
        let behind: Vec<SearchMatch> = self.pending.drain(..).rev().collect();
        let found = !past.is_empty() || if first_bounded { !behind.is_empty() } else { page_found };
        if self.direction == Direction::Forward {
            self.hold(past, place);
            self.hold(behind, place);
        } else {
            self.hold(behind, place);
            self.hold(past, place);
        }
        self.truncated |= std::mem::take(&mut self.pending_cut);
        self.searched_from = start;
        self.behind = match (self.origin, from) {
            (Some(origin), Some(reached)) => {
                window(&origin, start, reached, lines.saturating_mul(WINDOW_GROWTH))
            }
            _ => Behind::Done,
        };
        Some(found)
    }

    /// Holds `found`, offered nearest the origin first, while the find holds fewer than
    /// [`MAX_FIND_MATCHES`] (then it is truncated); a match already held, or in a cell the
    /// document no longer holds, is passed over. The caller sorts the matches after.
    fn hold(
        &mut self,
        found: impl IntoIterator<Item = SearchMatch>,
        place: &dyn Fn(CellId) -> Option<usize>,
    ) {
        for found in found {
            if self.held.contains(&found.at) {
                continue;
            }
            let Some(at) = place(found.cell) else { continue };
            if self.matches.len() >= MAX_FIND_MATCHES {
                self.truncated = true;
                return;
            }
            self.matches.push((at, found));
            self.held.insert(found.at);
        }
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
        self.asked = None;
    }

    /// The last request failed: `why` says how.
    pub fn failed(&mut self, why: impl Into<String>) {
        self.asked = None;
        self.status = FindStatus::Failed(why.into());
    }

    /// The lines of the origin's stream searched so far, all of them from the first to the
    /// last, as the origin's stream counted them when the find started; `None` for a find from
    /// the start of its scope.
    #[must_use]
    pub fn searched_lines(&self) -> Option<Range<u64>> {
        let origin = self.origin?;
        let end = match self.ahead {
            None => origin.lines,
            Some(Some(at)) if at.source == origin.at.source => {
                at.line.max(origin.at.line).min(origin.lines)
            }
            Some(Some(at)) if at > origin.at => origin.lines,
            Some(_) => origin.at.line,
        };
        Some(self.searched_from.min(end)..end)
    }

    /// Orders the matches again after the document changed: cells moved, or were deleted
    /// (their matches are dropped).
    pub fn reorder(&mut self, place: impl Fn(CellId) -> Option<usize>) {
        let mut matches: Vec<(usize, SearchMatch)> = std::mem::take(&mut self.matches)
            .into_iter()
            .filter_map(|(_, found)| place(found.cell).map(|at| (at, found)))
            .collect();
        matches.sort_by_key(|(place, found)| (*place, found.at));
        self.held = matches.iter().map(|(_, found)| found.at).collect();
        self.matches = matches;
        self.origin_place = self.origin.and_then(|origin| place(origin.cell));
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

    /// How many matches held come before the origin in document order (none for a find from
    /// the start of its scope).
    fn before_origin(&self) -> usize {
        let Some(origin) = self.origin else { return 0 };
        let Some(place) = self.origin_place else { return 0 };
        self.matches.partition_point(|(at, found)| (*at, found.at) < (place, origin.at))
    }

    /// The first match to go to: the nearest one the find's direction from its origin (at or
    /// after it forward, before it backward), or the nearest one the other way once nothing is
    /// left to search the first way. `None` while
    /// none is held there. It becomes the current match.
    pub fn first_match(&mut self) -> Option<SearchMatch> {
        let split = self.before_origin();
        let backward = self.direction == Direction::Backward;
        let (searched_first_way, nearest_first, nearest_other) = if backward {
            (self.behind == Behind::Done, split.checked_sub(1), Some(split))
        } else {
            (self.ahead.is_none(), Some(split), split.checked_sub(1))
        };
        let index = nearest_first
            .filter(|index| *index < self.matches.len())
            .or_else(|| nearest_other.filter(|i| searched_first_way && *i < self.matches.len()))?;
        self.go(index)
    }

    /// Moves to the next match in document order: from the current one, or the nearest after
    /// the origin. After the last one held it stays while pages ahead are still to come, and
    /// goes round to the first once everything ahead is searched or the find asks no more.
    /// Returns the new current match.
    pub fn next_match(&mut self) -> Option<SearchMatch> {
        let index = match self.current.and_then(|at| self.index_of(at)) {
            None if self.origin.is_some() => self.before_origin(),
            None => 0,
            Some(index) if index + 1 < self.matches.len() => index + 1,
            Some(_) if self.ahead.is_some() && self.status != FindStatus::Done => {
                return self.current_match();
            }
            Some(_) => 0,
        };
        if index >= self.matches.len() {
            return self.current_match();
        }
        self.go(index)
    }

    /// Moves to the previous match: from the current one, or the nearest before the origin
    /// (the last one for a find from the start). Before the first one held it stays while
    /// pages behind are still to come, and goes round to the last once everything behind is
    /// searched or the find asks no more. Returns the new current match.
    pub fn previous_match(&mut self) -> Option<SearchMatch> {
        let last = self.matches.len().checked_sub(1)?;
        let index = match self.current.and_then(|at| self.index_of(at)) {
            None if self.origin.is_some() => self.before_origin().checked_sub(1)?,
            Some(index) if index > 0 => index - 1,
            Some(_) if self.behind != Behind::Done && self.status != FindStatus::Done => {
                return self.current_match();
            }
            None | Some(_) => last,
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
    use console_domain::ids::SurfaceId;
    use console_domain::search::page_limit;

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

    fn page(matches: Vec<SearchMatch>, next: Option<SearchPosition>) -> SearchPage {
        SearchPage { matches, next, unsearchable: false }
    }

    /// A cell of one run whose output has `lines` lines, and a find in it from its end,
    /// backward: what a pane that follows the end of a long output starts.
    fn from_the_end(lines: u64) -> (Find, CellId, OutputSource) {
        let (cell, source) = (CellId::new(), OutputSource::Run(RunId::new()));
        let origin = Origin { cell, at: at(source, lines), lines, first_line: 0 };
        let find = Find::starting_at(SearchScope::Cell(cell), query(), origin, Direction::Backward);
        (find, cell, source)
    }

    /// A cell with two runs, the earlier first in the order of positions.
    fn two_runs() -> (CellId, OutputSource, OutputSource) {
        let (a, b) = (OutputSource::Run(RunId::new()), OutputSource::Run(RunId::new()));
        let (older, newer) = if at(a, 0) < at(b, 0) { (a, b) } else { (b, a) };
        (CellId::new(), older, newer)
    }

    /// The length of every line of the fake daemon's streams, in bytes.
    const LINE_BYTES: u32 = 10;

    /// Which lines of a fake stream hold a match.
    type Hits = fn(u64) -> bool;

    /// One output stream the fake daemon searches: lines `first..lines` of `source`, in
    /// `cell`, with a match at the start of each line `hits` picks.
    struct Stream {
        cell: CellId,
        source: OutputSource,
        first: u64,
        lines: u64,
        hits: Hits,
    }

    fn stream(cell: CellId, source: OutputSource, lines: u64, hits: Hits) -> Stream {
        Stream { cell, source, first: 0, lines, hits }
    }

    /// A daemon that answers `search` as client.md "Search" says, over its streams in the
    /// order of their positions: a page ends once it has read `page_lines` lines, or at the
    /// most matches a page holds, with its `next`.
    struct Daemon {
        streams: Vec<Stream>,
        page_lines: u64,
    }

    impl Daemon {
        fn new(mut streams: Vec<Stream>, page_lines: u64) -> Self {
            // A page that resumes at the end of a line then moves on past it.
            assert!(page_lines >= 2);
            streams.sort_by_key(|stream| at(stream.source, 0));
            Daemon { streams, page_lines }
        }

        fn page(&self, request: &SearchRequest) -> SearchPage {
            let after = request.after;
            let most = page_limit(request.limit);
            let (mut matches, mut read, mut last_read) = (Vec::new(), 0, None);
            for stream in &self.streams {
                let begin = match after {
                    Some(after) if after.source == stream.source => after.line.max(stream.first),
                    Some(after) if at(stream.source, 0) < after => continue,
                    _ => stream.first,
                };
                for line in begin..stream.lines {
                    if read == self.page_lines {
                        return page(matches, last_read);
                    }
                    read += 1;
                    let position = at(stream.source, line);
                    if (stream.hits)(line) && comes_after(&position, after.as_ref()) {
                        matches.push(SearchMatch { cell: stream.cell, at: position, len: 3 });
                        if matches.len() == most {
                            return page(matches, Some(position));
                        }
                    }
                    last_read = Some(SearchPosition { offset: LINE_BYTES, ..position });
                }
            }
            page(matches, None)
        }
    }

    /// Asks the find's next page and answers it from `daemon`; `false` when none is due.
    fn step(find: &mut Find, daemon: &Daemon) -> bool {
        let Some(request) = find.next_request() else { return false };
        find.answer(daemon.page(&request), |_| Some(0));
        true
    }

    /// Answers pages until the find asks no more, going on after each pause.
    fn run(find: &mut Find, daemon: &Daemon) {
        for _ in 0..10_000 {
            if !step(find, daemon) {
                if find.status() != &FindStatus::Paused {
                    return;
                }
                find.keep_searching();
            }
        }
        panic!("the find never ended");
    }

    /// Scenario H: a line near the end of 5 million lines is found by the first page, which
    /// searches the last window before the end.
    #[test]
    fn a_line_near_the_end_is_found_by_the_first_page() {
        let lines = 5_000_000;
        let (mut find, cell, source) = from_the_end(lines);
        let first = find.next_request().expect("the first page");
        assert_eq!(first.after, Some(at(source, lines - FIRST_WINDOW_LINES - 1)));
        // The daemon reads on to the end of the output: the window is searched.
        let near = found(cell, source, lines - 100);
        find.answer(page(vec![near], Some(at(source, lines))), |_| Some(0));
        assert_eq!(find.first_match().map(|m| m.at.line), Some(lines - 100));
        assert_eq!(find.current().map(|(n, _)| n), Some(1));
        assert_eq!(find.status(), &FindStatus::Searching);
        assert_eq!(find.searched_lines(), Some(lines - FIRST_WINDOW_LINES..lines));
        // The next window lies before it, WINDOW_GROWTH times as long.
        let second = find.next_request().expect("the next window");
        let start = lines - FIRST_WINDOW_LINES - FIRST_WINDOW_LINES * WINDOW_GROWTH;
        assert_eq!(second.after, Some(at(source, start - 1)));
    }

    /// The windows behind the origin reach the start of the scope; a window's matches are held
    /// once it is searched, and one a later window reads again is held once. The first
    /// window's last page read on to the end of the output: nothing is left ahead.
    #[test]
    fn windows_behind_reach_the_start_of_the_scope() {
        let lines = 10_000;
        let (mut find, cell, source) = from_the_end(lines);
        let start = lines - FIRST_WINDOW_LINES;
        assert_eq!(find.next_request().unwrap().after, Some(at(source, start - 1)));
        // A page that stops short of the window's end: the window goes on from its `next`.
        let first = found(cell, source, 7_000);
        find.answer(page(vec![first], Some(at(source, 8_000))), |_| Some(0));
        assert_eq!(find.count(), 0, "held once the window is searched");
        assert_eq!(find.next_request().unwrap().after, Some(at(source, 8_000)));
        find.answer(page(vec![found(cell, source, 9_000)], None), |_| Some(0));
        assert_eq!(find.count(), 2);
        // The last window starts at the start of the scope and stops where the first began.
        assert_eq!(find.next_request().unwrap().after, None);
        let again = found(cell, source, 7_000);
        let last = page(vec![found(cell, source, 10), again], Some(at(source, 7_000)));
        find.answer(last, |_| Some(0));
        assert_eq!(find.count(), 3, "the match found twice is held once");
        assert_eq!(find.searched_lines(), Some(0..lines));
        assert_eq!(find.status(), &FindStatus::Done);
        assert_eq!(find.next_request(), None);
        let lines_found: Vec<u64> = find.matches().map(|m| m.at.line).collect();
        assert_eq!(lines_found, vec![10, 7_000, 9_000]);
    }

    /// F3 and Shift+F3 go on in their directions: forward from where the user is asks ahead
    /// first; the previous match from the first one held stays while pages behind are to come.
    #[test]
    fn each_direction_asks_its_own_side_first() {
        let (cell, source) = (CellId::new(), OutputSource::Run(RunId::new()));
        let origin = Origin { cell, at: at(source, 50_000), lines: 100_000, first_line: 0 };
        let mut find =
            Find::starting_at(SearchScope::Cell(cell), query(), origin, Direction::Forward);
        let ahead = find.next_request().unwrap();
        assert_eq!(ahead.after, Some(at(source, 49_999)), "ahead first");
        let at_origin = found(cell, source, 50_000);
        find.answer(page(vec![at_origin], Some(at(source, 60_000))), |_| Some(0));
        assert_eq!(find.first_match().map(|m| m.at.line), Some(50_000), "a match at the origin");
        let stays = find.previous_match().map(|m| m.at.line);
        assert_eq!(stays, Some(50_000), "it stays: nothing behind is held yet");
        find.set_direction(Direction::Backward);
        let behind = find.next_request().unwrap();
        let window = 50_000 - FIRST_WINDOW_LINES - 1;
        assert_eq!(behind.after, Some(at(source, window)), "then behind");
        let before = found(cell, source, 47_000);
        find.answer(page(vec![before], Some(at(source, 50_001))), |_| Some(0));
        assert_eq!(find.previous_match().map(|m| m.at.line), Some(47_000));
        assert_eq!(find.next_match().map(|m| m.at.line), Some(50_000));
        // At the last match held, with pages ahead to come: it stays.
        assert_eq!(find.next_match().map(|m| m.at.line), Some(50_000));
    }

    /// The pause counts the empty pages that took the search further from its origin, and
    /// the find says how far it got.
    #[test]
    fn a_paused_find_says_how_far_it_got() {
        let lines = 1_000_000;
        let (mut find, _, source) = from_the_end(lines);
        let mut start = lines - FIRST_WINDOW_LINES;
        for window in 0..MAX_EMPTY_PAGES {
            let request = find.next_request().expect("a page");
            assert_eq!(request.after, Some(at(source, start - 1)), "window {window}");
            find.answer(page(Vec::new(), Some(at(source, lines))), |_| Some(0));
            assert_eq!(find.searched_lines(), Some(start..lines));
            start -= FIRST_WINDOW_LINES * WINDOW_GROWTH.pow(window + 1);
        }
        assert_eq!(find.status(), &FindStatus::Paused);
        assert_eq!(find.next_request(), None);
        assert_eq!(find.first_match(), None);
        find.keep_searching();
        assert!(find.next_request().is_some(), "on again");
    }

    /// A backward find from the end of a long output in which every line matches: the window
    /// that passes the bound holds the matches nearest the end, without a gap, and the find
    /// says there are more.
    #[test]
    fn a_window_that_passes_the_bound_holds_the_nearest() {
        let lines = 1_000_000;
        let (mut find, cell, source) = from_the_end(lines);
        let daemon = Daemon::new(vec![stream(cell, source, lines, |_| true)], lines);
        run(&mut find, &daemon);
        assert_eq!(find.status(), &FindStatus::Done);
        assert!(find.is_truncated());
        let held: Vec<u64> = find.matches().map(|m| m.at.line).collect();
        let nearest: Vec<u64> = (lines - MAX_FIND_MATCHES as u64..lines).collect();
        assert_eq!(held, nearest, "the matches nearest the end, every one of them");
        // Shift+F3 from the end goes back line by line.
        assert_eq!(find.first_match().map(|m| m.at.line), Some(lines - 1));
        for line in (lines - 20..lines - 1).rev() {
            assert_eq!(find.previous_match().map(|m| m.at.line), Some(line));
        }
    }

    /// A window behind the origin that needs several pages: a match its first pages find is
    /// not gone to before the window is searched, so the first match is the nearest and
    /// Shift+F3 passes over none.
    #[test]
    fn a_window_of_several_pages_is_held_once_searched() {
        let lines = 1_000_000;
        let (mut find, cell, source) = from_the_end(lines);
        let hits: Hits = |line| line == 800_000 || line == 850_000;
        let daemon = Daemon::new(vec![stream(cell, source, lines, hits)], 40_000);
        let (mut far, mut pages) = (None, 0);
        while find.count() == 0 {
            if find.status() == &FindStatus::Paused {
                find.keep_searching();
            }
            let request = find.next_request().expect("a page");
            let answer = daemon.page(&request);
            if answer.matches.iter().any(|m| m.at.line == 800_000) {
                far.get_or_insert(pages);
            }
            find.answer(answer, |_| Some(0));
            pages += 1;
            if find.count() == 0 {
                assert_eq!(find.first_match(), None, "page {pages}: a window in progress");
            }
        }
        assert!(far.is_some_and(|far| far + 1 < pages), "pages of the window came after");
        let held: Vec<u64> = find.matches().map(|m| m.at.line).collect();
        assert_eq!(held, vec![800_000, 850_000]);
        assert_eq!(find.first_match().map(|m| m.at.line), Some(850_000), "the nearest");
        assert_eq!(find.previous_match().map(|m| m.at.line), Some(800_000));
        let stays = find.previous_match().map(|m| m.at.line);
        assert_eq!(stays, Some(800_000), "it stays: windows behind are still to come");
    }

    /// A forward find from the start of a run's output, in a cell whose earlier run is long: the
    /// side ahead starts just before the run's stream, so its first page finds the match at the
    /// very first byte and reads nothing of the earlier run, which is searched behind after.
    #[test]
    fn a_match_at_the_first_byte_is_found_ahead_first() {
        let (cell, older, newer) = two_runs();
        let origin = Origin { cell, at: at(newer, 0), lines: 100_000, first_line: 0 };
        let scope = SearchScope::Cell(cell);
        let mut find = Find::starting_at(scope, query(), origin, Direction::Forward);
        assert_eq!(find.searched_lines(), Some(0..0));
        let daemon = Daemon::new(
            vec![
                stream(cell, older, 100_000, |line| line % 100 == 0),
                stream(cell, newer, 100_000, |line| line == 0 || line == 7),
            ],
            20_000,
        );
        let first = find.next_request().expect("the first page");
        let older_end = SearchPosition { source: older, line: u64::MAX, offset: u32::MAX };
        let between = |after: SearchPosition| older_end < after && after < at(newer, 0);
        assert!(first.after.is_some_and(between), "just before the run's stream: {first:?}");
        let page = daemon.page(&first);
        assert!(page.matches.iter().all(|m| m.at.source == newer), "nothing of the earlier run");
        find.answer(page, |_| Some(0));
        assert_eq!(find.first_match().map(|m| m.at), Some(at(newer, 0)));
        assert_eq!(find.next_match().map(|m| m.at), Some(at(newer, 7)));
        assert_eq!(find.searched_lines(), Some(0..19_999));
        // Shift+F3 at the first match stays until the earlier run is searched, behind.
        find.set_direction(Direction::Backward);
        assert_eq!(find.previous_match().map(|m| m.at), Some(at(newer, 0)));
        assert_eq!(find.previous_match().map(|m| m.at), Some(at(newer, 0)), "nothing behind yet");
        run(&mut find, &daemon);
        assert_eq!(find.previous_match().map(|m| m.at), Some(at(older, 99_900)));
    }

    /// The position just before a stream lies after every position of the streams before it
    /// and before the stream's first byte, for a run's stream and for a cell's.
    #[test]
    fn just_before_a_stream_is_after_the_streams_before_it() {
        let (_, older, newer) = two_runs();
        let older_end = SearchPosition { source: older, line: u64::MAX, offset: u32::MAX };
        let before = just_before(newer).expect("a position");
        assert!(older_end < before && before < at(newer, 0), "{before:?}");
        let cell = OutputSource::Cell(CellId::new());
        let before = just_before(cell).expect("a position");
        assert!(before < at(cell, 0) && before.source != cell, "{before:?}");
    }

    /// A forward find from line 0: a text there only is found, and a find that pauses
    /// counts as searched only lines its pages read.
    #[test]
    fn a_forward_find_from_line_0_counts_only_lines_it_searched() {
        fn first_byte(line: u64) -> bool {
            line == 0
        }
        fn nowhere(_: u64) -> bool {
            false
        }
        let (cell, source) = (CellId::new(), OutputSource::Run(RunId::new()));
        let origin = Origin { cell, at: at(source, 0), lines: 100_000, first_line: 0 };
        let cases: [(Hits, usize, u64); 2] = [(first_byte, 1, 3_996), (nowhere, 0, 2_997)];
        for (hits, count, end) in cases {
            let scope = SearchScope::Cell(cell);
            let mut find = Find::starting_at(scope, query(), origin, Direction::Forward);
            let daemon = Daemon::new(vec![stream(cell, source, 100_000, hits)], 1_000);
            while step(&mut find, &daemon) {}
            assert_eq!(find.status(), &FindStatus::Paused);
            assert_eq!(find.count(), count);
            assert_eq!(find.searched_lines(), Some(0..end));
        }
    }

    /// A forward find from the start of a run whose earlier run holds more matches than the
    /// find may: the side ahead is searched first and held whole, then the window behind holds
    /// the earlier run's matches nearest the origin, without a gap.
    #[test]
    fn a_forward_find_that_passes_the_bound_holds_ahead_first() {
        let (cell, older, newer) = two_runs();
        let origin = Origin { cell, at: at(newer, 0), lines: 1_000, first_line: 0 };
        let scope = SearchScope::Cell(cell);
        let mut find = Find::starting_at(scope, query(), origin, Direction::Forward);
        let streams =
            vec![stream(cell, older, 12_000, |_| true), stream(cell, newer, 1_000, |_| true)];
        run(&mut find, &Daemon::new(streams, 100_000));
        assert_eq!(find.status(), &FindStatus::Done);
        assert!(find.is_truncated());
        // The newer run's 1,000 matches, then 9,000 of the earlier run's 12,000.
        let held: Vec<SearchPosition> = find.matches().map(|m| m.at).collect();
        let behind = (3_000..12_000).map(|line| at(older, line));
        let expected: Vec<SearchPosition> =
            behind.chain((0..1_000).map(|l| at(newer, l))).collect();
        assert_eq!(held, expected);
        assert_eq!(find.first_match().map(|m| m.at), Some(at(newer, 0)));
    }

    /// The pages of the first window behind the origin count once toward the pause: the lines
    /// nearest the origin are searched, however many pages that takes.
    #[test]
    fn the_pages_of_the_first_window_count_once() {
        let lines = 1_000_000;
        let (mut find, cell, source) = from_the_end(lines);
        let daemon = Daemon::new(vec![stream(cell, source, lines, |line| line == 999_990)], 1_000);
        let mut pages = 0;
        while find.count() == 0 {
            assert!(step(&mut find, &daemon), "page {pages}: the find does not pause");
            pages += 1;
        }
        assert_eq!(pages, 5, "the first window's pages");
        assert_eq!(find.status(), &FindStatus::Searching);
        assert_eq!(find.first_match().map(|m| m.at.line), Some(999_990));
    }

    /// Every page of a later window counts toward the pause, also one that does not finish it:
    /// reading behind the origin stops after a few pages without a match however long the
    /// window is, and goes on where it stopped.
    #[test]
    fn the_pages_of_later_windows_count_toward_the_pause() {
        let lines = 1_000_000;
        let (mut find, cell, source) = from_the_end(lines);
        let daemon = Daemon::new(vec![stream(cell, source, lines, |_| false)], 1_000);
        let mut pages = 0;
        while step(&mut find, &daemon) {
            pages += 1;
        }
        assert_eq!(find.status(), &FindStatus::Paused);
        assert_eq!(pages, 7, "the first window's five pages, counted once, then two");
        assert_eq!(find.searched_lines(), Some(lines - FIRST_WINDOW_LINES..lines));
        find.keep_searching();
        let on = find.next_request().expect("on again");
        let stopped = SearchPosition { source, line: 981_517, offset: LINE_BYTES };
        assert_eq!(on.after, Some(stopped), "where the window stopped");
    }

    /// Windows behind the origin begin no earlier than the first line the output keeps; then
    /// the last one searches the start of the scope.
    #[test]
    fn windows_begin_no_earlier_than_the_first_kept_line() {
        let (cell, source) = (CellId::new(), OutputSource::Run(RunId::new()));
        let origin = Origin { cell, at: at(source, 30_000), lines: 30_000, first_line: 29_000 };
        let scope = SearchScope::Cell(cell);
        let mut find = Find::starting_at(scope, query(), origin, Direction::Backward);
        let kept = Stream { cell, source, first: 29_000, lines: 30_000, hits: |_| false };
        let daemon = Daemon::new(vec![kept], 100_000);
        let mut afters = Vec::new();
        while let Some(request) = find.next_request() {
            afters.push(request.after);
            find.answer(daemon.page(&request), |_| Some(0));
        }
        assert_eq!(afters, vec![Some(at(source, 28_999)), None]);
        assert_eq!(find.status(), &FindStatus::Done);
        assert_eq!(find.searched_lines(), Some(0..30_000));
    }

    /// F3 at the last match held goes round to the first once nothing is left ahead, even
    /// while windows behind are still to come.
    #[test]
    fn the_next_match_goes_round_once_nothing_is_left_ahead() {
        let lines = 1_000_000;
        let (mut find, cell, source) = from_the_end(lines);
        let hits: Hits = |line| line == 999_000 || line == 999_500;
        let daemon = Daemon::new(vec![stream(cell, source, lines, hits)], lines);
        assert!(step(&mut find, &daemon));
        assert_eq!(find.status(), &FindStatus::Searching, "windows behind are still to come");
        assert_eq!(find.first_match().map(|m| m.at.line), Some(999_500));
        assert_eq!(find.next_match().map(|m| m.at.line), Some(999_000), "round to the first");
    }
}
