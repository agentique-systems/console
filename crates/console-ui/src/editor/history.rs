//! History in the input editor (spec §3.3 "History", §4.8): walking past entries with Up and
//! Down, and searching them (Control+R).
//!
//! The editor never talks to the daemon. It asks its owner for pages of entries with a
//! [`HistoryRequest`], which maps onto the daemon's `query_history` (C-2.1: newest first, paged
//! by the run of the last entry received); the owner adds the workspace and directory filters it
//! wants and answers with a [`HistoryPage`] of [`HistoryEntry`]s. An answer to a request that is
//! no longer the current one is ignored. Both state machines here are pure.

use std::collections::HashSet;

use console_domain::history::{HistoryEntry, TextFilter, TextMatch};
use console_domain::ids::RunId;

/// Entries asked for per page *(tunable)*.
pub const HISTORY_PAGE_LEN: u32 = 50;

/// A request for one page of history, newest first (an [`EditorEvent`]): C-2.1
/// `query_history` without its workspace and directory filters, which are the owner's.
///
/// [`EditorEvent`]: super::EditorEvent
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRequest {
    /// Identifies the request; the answer names it ([`super::InputEditor::supply_history`]).
    pub id: u64,
    /// The text filter: `None` for a walk (every entry); a search asks for the entries that
    /// contain its text, ignoring the case of ASCII letters.
    pub text: Option<TextFilter>,
    /// The page after the entry of this run (the last one received); `None` for the first page.
    pub after: Option<RunId>,
    /// Most entries wanted.
    pub limit: u32,
}

/// The owner's answer to a [`HistoryRequest`]: C-2.1 `history`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryPage {
    /// The entries, newest first.
    pub entries: Vec<HistoryEntry>,
    /// Older entries exist.
    pub more: bool,
}

/// Pages of history fetched for one walk or one search, without repeated or empty commands.
#[derive(Debug, Default)]
struct Pages {
    entries: Vec<String>,
    seen: HashSet<String>,
    /// The run of the last entry received: where the next page starts.
    after: Option<RunId>,
    /// No more pages exist.
    exhausted: bool,
    /// The request in flight.
    pending: Option<u64>,
}

impl Pages {
    /// Adds a page; commands already seen, and `skip`, are left out.
    fn add(&mut self, page: HistoryPage, skip: &str) {
        for entry in page.entries {
            self.after = Some(entry.run);
            if entry.text.is_empty() || entry.text == skip || !self.seen.insert(entry.text.clone())
            {
                continue;
            }
            self.entries.push(entry.text);
        }
        self.exhausted = !page.more;
        self.pending = None;
    }

    /// Asks for the next page; a search for `query`, a walk with an empty one.
    fn request(&mut self, id: u64, query: &str) -> HistoryRequest {
        self.pending = Some(id);
        let text = (!query.is_empty()).then(|| TextFilter {
            text: query.to_owned(),
            mode: TextMatch::Substring,
            ignore_case: true,
        });
        HistoryRequest { id, text, after: self.after, limit: HISTORY_PAGE_LEN }
    }
}

/// What the editor does after a history step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkStep {
    /// Show this text in the editor.
    Show(String),
    /// Ask the owner for more entries; the step completes when they arrive.
    Request(HistoryRequest),
    /// Nothing further in this direction.
    End,
}

/// Up and Down through history (spec §3.3): most recent first, the current draft kept.
///
/// The walk starts at the first Up and ends when the text is edited or submitted; each walk
/// fetches its entries anew, so it sees the runs of every surface (spec §3.3). Entries equal
/// to an earlier one, or to the draft, are skipped.
#[derive(Debug, Default)]
pub struct HistoryWalk {
    pages: Pages,
    /// The shown entry; `None` while the draft is shown.
    index: Option<usize>,
    /// The text when the walk started.
    draft: Option<String>,
    /// Up presses that arrived while a page was in flight.
    owed: usize,
}

impl HistoryWalk {
    /// True while a walk is in progress (an entry or the kept draft is shown).
    #[cfg(test)]
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.draft.is_some()
    }

    /// The index of the shown entry (0 is the most recent); `None` while the draft is shown.
    #[cfg(test)]
    #[must_use]
    pub fn index(&self) -> Option<usize> {
        self.index
    }

    /// Ends the walk (the text was edited or submitted); the next Up starts a new one.
    pub fn end(&mut self) {
        *self = Self::default();
    }

    /// One step back in time (Up on the first row). `text` is the editor's text; `next_id`
    /// gives a request id if one is needed.
    pub fn older(&mut self, text: &str, next_id: impl FnOnce() -> u64) -> WalkStep {
        if self.draft.is_none() {
            self.draft = Some(text.to_owned());
        }
        if self.pages.pending.is_some() {
            self.owed += 1;
            return WalkStep::End;
        }
        let wanted = self.index.map_or(0, |index| index + 1);
        if let Some(entry) = self.pages.entries.get(wanted) {
            self.index = Some(wanted);
            return WalkStep::Show(entry.clone());
        }
        if self.pages.exhausted {
            return WalkStep::End;
        }
        self.owed = 1;
        WalkStep::Request(self.pages.request(next_id(), ""))
    }

    /// One step forward in time (Down on the last row): the next newer entry, then the draft.
    pub fn newer(&mut self) -> WalkStep {
        self.owed = 0;
        match self.index {
            None => WalkStep::End,
            Some(0) => {
                self.index = None;
                WalkStep::Show(self.draft.clone().unwrap_or_default())
            }
            Some(index) => {
                self.index = Some(index - 1);
                WalkStep::Show(self.pages.entries[index - 1].clone())
            }
        }
    }

    /// A page arrived. Returns what to show if it completes owed Up presses; the step may ask
    /// for a further page. An answer to another request is ignored (`None`).
    pub fn supply(
        &mut self,
        id: u64,
        page: HistoryPage,
        next_id: impl FnOnce() -> u64,
    ) -> Option<WalkStep> {
        if self.pages.pending != Some(id) {
            return None;
        }
        let draft = self.draft.clone().unwrap_or_default();
        self.pages.add(page, &draft);
        let owed = std::mem::take(&mut self.owed);
        let base = self.index.map_or(0, |index| index + 1);
        let available = self.pages.entries.len().saturating_sub(base);
        if owed == 0 {
            return None;
        }
        if available >= owed || (self.pages.exhausted && available > 0) {
            let target = base + owed.min(available) - 1;
            self.index = Some(target);
            return Some(WalkStep::Show(self.pages.entries[target].clone()));
        }
        if self.pages.exhausted {
            return Some(WalkStep::End);
        }
        // Not enough yet: skip what arrived and ask for more.
        if available > 0 {
            self.index = Some(base + available - 1);
        }
        self.owed = owed - available;
        Some(WalkStep::Request(self.pages.request(next_id(), "")))
    }
}

/// The state of a history search (Control+R).
#[derive(Debug, Default)]
pub struct HistorySearch {
    query: String,
    pages: Pages,
    /// The shown match among `pages.entries`.
    index: usize,
    /// Steps to older matches asked for while a page was in flight.
    owed: usize,
}

impl HistorySearch {
    /// Starts a search; the editor keeps its own text meanwhile (taken back on cancel). The
    /// returned request asks for the most recent entries.
    #[must_use]
    pub fn start(id: u64) -> (Self, HistoryRequest) {
        let mut search = Self::default();
        let request = search.pages.request(id, "");
        (search, request)
    }

    /// The search text.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The match shown, if any.
    #[must_use]
    pub fn current(&self) -> Option<&str> {
        self.pages.entries.get(self.index).map(String::as_str)
    }

    /// True while an answer is awaited.
    #[cfg(test)]
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pages.pending.is_some()
    }

    /// True when the query has no match (and none is on the way).
    #[must_use]
    pub fn failed(&self) -> bool {
        self.pages.pending.is_none() && self.current().is_none()
    }

    /// The query changed: matches are fetched anew.
    pub fn set_query(&mut self, query: &str, id: u64) -> HistoryRequest {
        self.query = query.to_owned();
        self.pages = Pages::default();
        self.index = 0;
        self.owed = 0;
        self.pages.request(id, query)
    }

    /// The next older match (Control+R again). May ask for another page.
    pub fn older(&mut self, next_id: impl FnOnce() -> u64) -> Option<HistoryRequest> {
        if self.pages.pending.is_some() {
            self.owed += 1;
            return None;
        }
        if self.index + 1 < self.pages.entries.len() {
            self.index += 1;
            return None;
        }
        if self.pages.exhausted {
            return None;
        }
        self.owed = 1;
        let query = self.query.clone();
        Some(self.pages.request(next_id(), &query))
    }

    /// The next newer match (Control+S).
    pub fn newer(&mut self) {
        self.owed = 0;
        self.index = self.index.saturating_sub(1);
    }

    /// A page arrived; an answer to another request is ignored (`false`). May return a request
    /// for a further page when older matches are still owed.
    pub fn supply(
        &mut self,
        id: u64,
        page: HistoryPage,
        next_id: impl FnOnce() -> u64,
    ) -> (bool, Option<HistoryRequest>) {
        if self.pages.pending != Some(id) {
            return (false, None);
        }
        self.pages.add(page, "");
        // The first match of a query is shown without a step; each owed step is one older.
        let target = self.index + std::mem::take(&mut self.owed);
        let len = self.pages.entries.len();
        if target < len {
            self.index = target;
            return (true, None);
        }
        self.index = len.saturating_sub(1);
        if self.pages.exhausted {
            return (true, None);
        }
        // The wanted match is on a later page (or every entry of this one was a repeat).
        self.owed = target - self.index;
        let query = self.query.clone();
        (true, Some(self.pages.request(next_id(), &query)))
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::SurfaceId;
    use console_domain::run::RunStatus;
    use console_domain::time::Timestamp;

    use super::*;

    fn page(entries: &[&str], more: bool) -> HistoryPage {
        HistoryPage {
            entries: entries
                .iter()
                .map(|text| HistoryEntry {
                    run: RunId::new(),
                    text: (*text).to_owned(),
                    surface: SurfaceId::new(),
                    workspace: None,
                    cwd: None,
                    started_at: Some(Timestamp(1)),
                    status: RunStatus::Succeeded,
                })
                .collect(),
            more,
        }
    }

    fn ids() -> impl FnMut() -> u64 {
        let mut next = 0;
        move || {
            next += 1;
            next
        }
    }

    #[test]
    fn a_walk_fetches_shows_most_recent_first_and_returns_to_the_draft() {
        let mut id = ids();
        let mut walk = HistoryWalk::default();
        let WalkStep::Request(request) = walk.older("draft", &mut id) else { panic!() };
        assert_eq!(request.text, None);
        assert_eq!(request.after, None);
        assert_eq!(request.limit, HISTORY_PAGE_LEN);
        let shown =
            walk.supply(request.id, page(&["ls", "git status", "ls", "cargo"], false), &mut id);
        assert_eq!(shown, Some(WalkStep::Show("ls".into())));
        assert_eq!(walk.older("ls", &mut id), WalkStep::Show("git status".into()));
        // The repeated "ls" is skipped.
        assert_eq!(walk.older("git status", &mut id), WalkStep::Show("cargo".into()));
        assert_eq!(walk.older("cargo", &mut id), WalkStep::End);
        assert_eq!(walk.newer(), WalkStep::Show("git status".into()));
        assert_eq!(walk.newer(), WalkStep::Show("ls".into()));
        assert_eq!(walk.newer(), WalkStep::Show("draft".into()));
        assert_eq!(walk.newer(), WalkStep::End);
        assert!(walk.is_active());
        walk.end();
        assert!(!walk.is_active());
    }

    #[test]
    fn a_walk_asks_for_the_next_page_and_counts_presses_in_flight() {
        let mut id = ids();
        let mut walk = HistoryWalk::default();
        let WalkStep::Request(first) = walk.older("", &mut id) else { panic!() };
        // Two more Up presses before the answer.
        assert_eq!(walk.older("", &mut id), WalkStep::End);
        assert_eq!(walk.older("", &mut id), WalkStep::End);
        let first_page = page(&["a", "b"], true);
        let last = first_page.entries.last().map(|entry| entry.run);
        let step = walk.supply(first.id, first_page, &mut id);
        let Some(WalkStep::Request(second)) = step else { panic!("{step:?}") };
        assert_eq!(second.after, last, "the next page starts after the last entry received");
        assert_eq!(second.text, None);
        assert_eq!(walk.index(), Some(1));
        let step = walk.supply(second.id, page(&["c", "d"], false), &mut id);
        assert_eq!(step, Some(WalkStep::Show("c".into())));
        assert_eq!(walk.older("c", &mut id), WalkStep::Show("d".into()));
    }

    #[test]
    fn a_late_or_foreign_page_is_ignored() {
        let mut id = ids();
        let mut walk = HistoryWalk::default();
        let WalkStep::Request(request) = walk.older("x", &mut id) else { panic!() };
        assert_eq!(walk.supply(request.id + 7, page(&["a"], false), &mut id), None);
        walk.end();
        assert_eq!(walk.supply(request.id, page(&["a"], false), &mut id), None);
    }

    #[test]
    fn an_empty_history_ends_the_walk() {
        let mut id = ids();
        let mut walk = HistoryWalk::default();
        let WalkStep::Request(request) = walk.older("x", &mut id) else { panic!() };
        assert_eq!(walk.supply(request.id, page(&[], false), &mut id), Some(WalkStep::End));
        assert_eq!(walk.newer(), WalkStep::End);
    }

    #[test]
    fn a_search_shows_matches_and_ignores_old_answers() {
        let mut id = ids();
        let (mut search, first) = HistorySearch::start(id());
        assert_eq!(
            search.supply(first.id, page(&["ls", "cargo build"], false), &mut id),
            (true, None)
        );
        assert_eq!(search.current(), Some("ls"));
        let request = search.set_query("car", id());
        let filter =
            TextFilter { text: "car".into(), mode: TextMatch::Substring, ignore_case: true };
        assert_eq!(request.text.as_ref(), Some(&filter));
        assert_eq!(request.after, None);
        assert!(search.is_pending());
        assert!(!search.failed());
        let (applied, more) =
            search.supply(request.id, page(&["cargo build", "cargo test"], true), &mut id);
        assert!(applied && more.is_none());
        assert_eq!(search.current(), Some("cargo build"));
        assert_eq!(search.older(&mut id), None);
        assert_eq!(search.current(), Some("cargo test"));
        let next = search.older(&mut id).expect("asks for the next page");
        assert_eq!(next.text, Some(filter));
        assert!(next.after.is_some());
        let (_, more) = search.supply(next.id, page(&["cargo run"], false), &mut id);
        assert_eq!(more, None);
        assert_eq!(search.current(), Some("cargo run"));
        search.newer();
        assert_eq!(search.current(), Some("cargo test"));
        // An answer to the old query is ignored.
        assert_eq!(search.supply(first.id, page(&["zzz"], false), &mut id), (false, None));
    }

    #[test]
    fn a_search_without_matches_has_failed() {
        let mut id = ids();
        let (mut search, _) = HistorySearch::start(id());
        let request = search.set_query("nothing", id());
        search.supply(request.id, page(&[], false), &mut id);
        assert!(search.failed());
        assert_eq!(search.current(), None);
    }
}
