//! Find in the fallback text of typed output items (spec §3.8, §9.1 "fallback_text is used for
//! search"; client.md "Search", item scope). GPUI-free.
//!
//! A find over a surface or a cell asks the daemon for its output (the pane's
//! [`console_client::find::Find`]) and, besides, for the whole fallback text of each item in
//! its scope, one item scope after another, a page at a time ([`ItemSearch`]). The descriptors
//! are document metadata the pane holds, so it knows the items to ask for. A match in an item
//! names the item: it is never one in the output at the same position.
//!
//! [`Stop`]s order the matches of both in the document's order: by the place of their cell,
//! the cell's output before its items, an item's matches by position. Going to an item's match
//! scrolls to the item.

use std::cmp::Ordering;
use std::collections::VecDeque;

use console_client::find::MAX_FIND_MATCHES;
use console_domain::ids::{CellId, ItemId};
use console_domain::search::{
    SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope,
};

/// A match of an item search: the item and where in its fallback text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemMatch {
    /// The item.
    pub item: ItemId,
    /// Its place among the items searched (document order).
    pub order: usize,
    /// The match: its cell, and the line and offset in the fallback text.
    pub found: SearchMatch,
}

/// The search of the fallback texts of a scope's items (module documentation).
#[derive(Debug, Clone)]
pub struct ItemSearch {
    query: SearchQuery,
    /// The items left to search, with their place, in document order.
    items: VecDeque<(usize, ItemId)>,
    /// The item being searched and where its next page starts.
    current: Option<(usize, ItemId, Option<SearchPosition>)>,
    /// A page is on its way.
    asked: bool,
    matches: Vec<ItemMatch>,
    truncated: bool,
}

impl ItemSearch {
    /// A search of `query` in the fallback texts of `items`, in document order.
    #[must_use]
    pub fn new(query: SearchQuery, items: Vec<ItemId>) -> Self {
        Self {
            query,
            items: items.into_iter().enumerate().collect(),
            current: None,
            asked: false,
            matches: Vec::new(),
            truncated: false,
        }
    }

    /// The next page to ask for, while none is on its way and items are left; the item it is
    /// for. One page at a time.
    pub fn next_request(&mut self) -> Option<(ItemId, SearchRequest)> {
        if self.asked || self.truncated {
            return None;
        }
        if self.current.is_none() {
            let (order, item) = self.items.pop_front()?;
            self.current = Some((order, item, None));
        }
        let (_, item, after) = self.current?;
        self.asked = true;
        let request = SearchRequest {
            scope: SearchScope::Item(item),
            query: self.query.clone(),
            after,
            limit: 0,
        };
        Some((item, request))
    }

    /// A page for `item` arrived: its matches are held, and the next page asked for next.
    /// A page for another item (a late answer) is ignored.
    pub fn answer(&mut self, item: ItemId, page: SearchPage) {
        let Some((order, current, _)) = self.current else { return };
        if current != item {
            return;
        }
        self.asked = false;
        for found in page.matches {
            if self.matches.len() >= MAX_FIND_MATCHES {
                self.truncated = true;
                break;
            }
            self.matches.push(ItemMatch { item, order, found });
        }
        self.current = page.next.map(|next| (order, item, Some(next)));
    }

    /// The page for `item` failed or the item is gone: the search goes on with the next item.
    pub fn failed(&mut self, item: ItemId) {
        if self.current.is_some_and(|(_, current, _)| current == item) {
            self.asked = false;
            self.current = None;
        }
    }

    /// The page for `item` was answered `BUSY`: it is asked again.
    pub fn busy(&mut self, item: ItemId) {
        if self.current.is_some_and(|(_, current, _)| current == item) {
            self.asked = false;
        }
    }

    /// The item whose page is on its way, if any.
    #[must_use]
    pub fn asking(&self) -> Option<ItemId> {
        self.current.filter(|_| self.asked).map(|(_, item, _)| item)
    }

    /// Whether every item has been searched.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.truncated || (self.current.is_none() && self.items.is_empty() && !self.asked)
    }

    /// The matches held, in document order of their items.
    #[must_use]
    pub fn matches(&self) -> &[ItemMatch] {
        &self.matches
    }
}

/// A match of a find in a pane: in the output, or in an item's fallback text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A match in the output (the pane's output find).
    Output(SearchMatch),
    /// A match in an item's fallback text.
    Item(ItemMatch),
}

impl Stop {
    /// The cell it is in.
    #[must_use]
    pub fn cell(&self) -> CellId {
        match self {
            Stop::Output(found) => found.cell,
            Stop::Item(found) => found.found.cell,
        }
    }
}

/// How two stops compare in the document's order, given the place of each cell: by cell, the
/// output before the items, items by their order, then by position.
#[must_use]
pub fn compare(a: &Stop, b: &Stop, place: &impl Fn(CellId) -> Option<usize>) -> Ordering {
    let at = |stop: &Stop| place(stop.cell()).unwrap_or(usize::MAX);
    at(a).cmp(&at(b)).then_with(|| match (a, b) {
        (Stop::Output(x), Stop::Output(y)) => x.at.cmp(&y.at),
        (Stop::Output(_), Stop::Item(_)) => Ordering::Less,
        (Stop::Item(_), Stop::Output(_)) => Ordering::Greater,
        (Stop::Item(x), Stop::Item(y)) => {
            x.order.cmp(&y.order).then_with(|| x.found.at.cmp(&y.found.at))
        }
    })
}

/// The stop after (`forward`) or before `from` among `stops`, in the document's order, going
/// round at either end; the first (or last) one when there is no `from`.
#[must_use]
pub fn step(
    stops: &[Stop],
    from: Option<&Stop>,
    forward: bool,
    place: &impl Fn(CellId) -> Option<usize>,
) -> Option<Stop> {
    let mut sorted: Vec<&Stop> = stops.iter().collect();
    sorted.sort_by(|a, b| compare(a, b, place));
    let next = match from {
        None if forward => sorted.first(),
        None => sorted.last(),
        Some(from) if forward => sorted
            .iter()
            .find(|stop| compare(stop, from, place) == Ordering::Greater)
            .or_else(|| sorted.first()),
        Some(from) => sorted
            .iter()
            .rev()
            .find(|stop| compare(stop, from, place) == Ordering::Less)
            .or_else(|| sorted.last()),
    };
    next.map(|stop| **stop)
}

#[cfg(test)]
mod tests {
    use console_domain::ids::RunId;
    use console_domain::output::OutputSource;

    use super::*;

    fn query() -> SearchQuery {
        SearchQuery { text: "parse".into(), ignore_case: true }
    }

    fn found(cell: CellId, run: RunId, line: u64) -> SearchMatch {
        SearchMatch {
            cell,
            at: SearchPosition { source: OutputSource::Run(run), line, offset: 0 },
            len: 5,
        }
    }

    /// Spec §9.1: a find asks each item's fallback text, one page at a time, item after item,
    /// following each page's `next`.
    #[test]
    fn items_are_searched_one_page_at_a_time() {
        let (a, b) = (ItemId::new(), ItemId::new());
        let (cell, run) = (CellId::new(), RunId::new());
        let mut search = ItemSearch::new(query(), vec![a, b]);
        let (item, request) = search.next_request().unwrap();
        assert_eq!((item, request.scope, request.after), (a, SearchScope::Item(a), None));
        assert!(search.next_request().is_none(), "one page at a time");
        let next = found(cell, run, 3).at;
        search.answer(
            a,
            SearchPage {
                matches: vec![found(cell, run, 1)],
                next: Some(next),
                unsearchable: false,
            },
        );
        let (item, request) = search.next_request().unwrap();
        assert_eq!((item, request.after), (a, Some(next)), "the item's next page");
        search.answer(b, SearchPage::default());
        assert!(search.next_request().is_none(), "a late answer for another item is ignored");
        search.answer(a, SearchPage::default());
        let (item, _) = search.next_request().unwrap();
        assert_eq!(item, b);
        search.busy(b);
        let (item, _) = search.next_request().unwrap();
        assert_eq!(item, b, "asked again after BUSY");
        search.failed(b);
        assert!(search.next_request().is_none());
        assert!(search.is_done());
        assert_eq!(search.matches().len(), 1);
        assert_eq!(search.matches()[0].item, a);
    }

    #[test]
    fn stops_go_in_document_order_output_before_items() {
        let (first, second) = (CellId::new(), CellId::new());
        let run = RunId::new();
        let item = ItemId::new();
        let place = |cell: CellId| Some(if cell == first { 0 } else { 1 });
        let out1 = Stop::Output(found(first, run, 4));
        let in1 = Stop::Item(ItemMatch { item, order: 0, found: found(first, run, 0) });
        let out2 = Stop::Output(found(second, run, 0));
        let stops = [out2, in1, out1];
        assert_eq!(step(&stops, None, true, &place), Some(out1));
        assert_eq!(step(&stops, Some(&out1), true, &place), Some(in1));
        assert_eq!(step(&stops, Some(&in1), true, &place), Some(out2));
        assert_eq!(step(&stops, Some(&out2), true, &place), Some(out1), "round at the end");
        assert_eq!(step(&stops, Some(&out1), false, &place), Some(out2), "round at the start");
        assert_eq!(step(&stops, None, false, &place), Some(out2));
        assert_eq!(step(&[], None, true, &place), None);
    }
}
