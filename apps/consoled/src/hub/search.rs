//! `search` (spec §3.8 "Search: within a cell, within a surface ... including output not
//! currently loaded", §10.5, F-019; client.md "Search"; protocol 2.2).
//!
//! The hub resolves the scope from the notebook it holds: the output streams of a cell (the
//! runs of a command cell, its run history included, or the output a cell holds) or of every
//! cell of a surface's document, each with the cell its matches are in. The store thread then
//! reads one page of matches from the store's search index and chunk files
//! (`console_store::Store::search`), in order with the writes queued before it, and answers.
//!
//! * Pages, not a stream: nothing is kept between requests. A page ends early, with `next`, once
//!   it has cost [`SEARCH_WORK`], so a search never holds the store thread, and with it the
//!   output of other sessions, for long (spec §6.5).
//! * A cell or surface that does not exist, or a surface being deleted (deleted for its user,
//!   spec §3.10), is `NOT_FOUND`: search never returns deleted content (spec §10.5). The store
//!   never reads removed lines.
//! * An ephemeral surface would be answered `unsearchable`; surfaces cannot be made ephemeral
//!   yet (F-036, P1), and nothing of one would be in the store (spec §10.5 "nothing written to
//!   disk, nothing indexed").
//! * **Load.** A connection has at most one page doing work per scope: a newer search of the
//!   same scope (a user typing on) replaces the pages still queued for the older one, which are
//!   answered `BUSY` at once without reading anything ([`Searches`]). Two scopes, two panes of a
//!   window, search side by side. A page whose client has left reads nothing. The pages a
//!   connection has queued are bounded by the bytes reserved for their replies
//!   ([`SEARCH_REPLY_BYTES`], `Limits::reply_reserve_bytes`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use console_domain::document::{CellKind, Document};
use console_domain::ids::{CellId, ItemId};
use console_domain::limits::MAX_SEARCH_MATCHES;
use console_domain::output::OutputSource;
use console_domain::search::{SearchRequest, SearchScope};
use console_protocol::client::{self, pb};
use console_protocol::common::{ErrorCode, RemoteError};
use console_store::SearchWork;

use super::{ConnId, Hub, Next, Outcome, message};
use crate::notebook::{Notebook, Plan};
use crate::ops::Answer;
use crate::storage::Step;

/// What one page may cost the store thread *(tunable)*: it ends, with `next`, once it has read
/// this many bytes of chunk files or spent this long. A search through the index reads only the
/// chunks that may hold a match; output not indexed yet is read whole.
pub const SEARCH_WORK: SearchWork =
    SearchWork { bytes: 32 * 1024 * 1024, time: Duration::from_millis(50) };

/// Bytes reserved on a client's queue for a page being read (`crate::outlet::Outlet::reserve`):
/// at most [`MAX_SEARCH_MATCHES`] matches of under 100 bytes each (client.md "Search").
pub const SEARCH_REPLY_BYTES: usize = 100 * MAX_SEARCH_MATCHES + 64;

fn refuse(code: ErrorCode, why: impl Into<String>) -> Outcome {
    Outcome::Now(Answer::Error(RemoteError::new(code, why).into()), Next::Continue)
}

/// The searches with pages on the store thread, per connection and scope (module
/// documentation, "Load"): each counts its pages, and a queued page that is not the latest of
/// its scope reads nothing.
#[derive(Debug, Default)]
pub struct Searches {
    by_conn: HashMap<ConnId, HashMap<SearchScope, Arc<AtomicU64>>>,
}

impl Searches {
    /// A new page of `scope` for `conn`: its number, and the count it is compared with when it
    /// runs. Scopes without a page in flight are forgotten, so this holds no more than the
    /// pages queued.
    fn start(&mut self, conn: ConnId, scope: SearchScope) -> (u64, Arc<AtomicU64>) {
        let scopes = self.by_conn.entry(conn).or_default();
        scopes.retain(|_, latest| Arc::strong_count(latest) > 1);
        let latest = Arc::clone(scopes.entry(scope).or_default());
        let number = latest.fetch_add(1, Ordering::SeqCst) + 1;
        (number, latest)
    }

    /// The client left: its searches are forgotten (its queued pages read nothing).
    pub fn client_left(&mut self, conn: ConnId) {
        self.by_conn.remove(&conn);
    }
}

impl Hub {
    /// `search` (module documentation): one page, read on the store thread.
    pub(super) fn search(&mut self, conn: ConnId, request_id: u64, search: &pb::Search) -> Outcome {
        let request = match SearchRequest::try_from(search) {
            Ok(request) => request,
            Err(error) => return refuse(ErrorCode::Unsupported, error.to_string()),
        };
        let Some(core) = self.core.as_ref() else {
            return refuse(ErrorCode::Unsupported, "this daemon does not serve the request yet");
        };
        if let SearchScope::Item(item) = request.scope {
            return self.search_item(conn, request_id, item, request);
        }
        let sources = match sources(&core.notebook, request.scope) {
            Ok(sources) => sources,
            Err(error) => return Outcome::Now(Answer::Error(error.into()), Next::Continue),
        };
        let (Some(outlet), Some(reply)) =
            (self.clients.get(&conn).cloned(), self.reply_slot(conn, SEARCH_REPLY_BYTES))
        else {
            return Outcome::Read(Plan::default());
        };
        let (number, latest) = self.searches.start(conn, request.scope);
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            if outlet.is_closed() {
                return;
            }
            if latest.load(Ordering::SeqCst) != number {
                let error = RemoteError::new(ErrorCode::Busy, "a newer search replaced this page");
                let _ = reply.reply(message(request_id, Answer::Error(error.into())));
                return;
            }
            let answer = match store.search(
                &request.query,
                &sources,
                request.after,
                request.limit,
                SEARCH_WORK,
            ) {
                Ok(page) => Answer::SearchResults((&page).into()),
                Err(error) => {
                    tracing::warn!(%error, "a search failed");
                    Answer::Error(RemoteError::new(ErrorCode::Internal, error.to_string()).into())
                }
            };
            let _ = reply.reply(message(request_id, answer));
        })));
        Outcome::Read(plan)
    }
}

impl Hub {
    /// `search` of an item scope (client.md "Search", 2.3): the item's whole fallback text, read
    /// from the store, one page of matches in it (`SearchQuery::item_page`), each naming the item
    /// (`client::search_results`). `NOT_FOUND` for an item no document holds, or one of a
    /// surface being deleted (spec §10.5).
    fn search_item(
        &mut self,
        conn: ConnId,
        request_id: u64,
        item: ItemId,
        request: SearchRequest,
    ) -> Outcome {
        let Some(core) = self.core.as_ref() else {
            return refuse(ErrorCode::NotFound, "no such item");
        };
        let found = core.notebook.documents.values().find_map(|document| {
            if core.notebook.deleting.contains(&document.surface()) {
                return None;
            }
            let held = document.item(item)?;
            let cell = match held.target {
                OutputSource::Run(run) => document.run(run)?.cell,
                OutputSource::Cell(cell) => cell,
            };
            Some((cell, held.target))
        });
        let Some((cell, target)) = found else {
            return refuse(ErrorCode::NotFound, "no such item");
        };
        let (Some(outlet), Some(reply)) =
            (self.clients.get(&conn).cloned(), self.reply_slot(conn, SEARCH_REPLY_BYTES))
        else {
            return Outcome::Read(Plan::default());
        };
        let (number, latest) = self.searches.start(conn, request.scope);
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            if outlet.is_closed() {
                return;
            }
            if latest.load(Ordering::SeqCst) != number {
                let error = RemoteError::new(ErrorCode::Busy, "a newer search replaced this page");
                let _ = reply.reply(message(request_id, Answer::Error(error.into())));
                return;
            }
            let answer = match store.item_content(item) {
                Ok(Some((_, fallback_text))) => {
                    let page = request.query.item_page(
                        cell,
                        target,
                        &fallback_text,
                        request.after.as_ref(),
                        request.limit,
                    );
                    Answer::SearchResults(client::search_results(&page, &request.scope))
                }
                Ok(None) => {
                    Answer::Error(RemoteError::new(ErrorCode::NotFound, "no such item").into())
                }
                Err(error) => {
                    tracing::warn!(%error, "a search of an item failed");
                    Answer::Error(RemoteError::new(ErrorCode::Internal, error.to_string()).into())
                }
            };
            let _ = reply.reply(message(request_id, answer));
        })));
        Outcome::Read(plan)
    }
}

/// The output streams a search of `scope` reads, each with the cell its matches are in
/// (client.md "Search": scope).
fn sources(
    notebook: &Notebook,
    scope: SearchScope,
) -> Result<Vec<(CellId, OutputSource)>, RemoteError> {
    let not_found = |what: &str| RemoteError::new(ErrorCode::NotFound, format!("no such {what}"));
    let shown = |document: &&Document| !notebook.deleting.contains(&document.surface());
    let (document, only) = match scope {
        SearchScope::Surface(surface) => {
            let document = notebook
                .surfaces
                .get(&surface)
                .and_then(|surface| notebook.documents.get(&surface.document))
                .filter(shown)
                .ok_or_else(|| not_found("surface"))?;
            (document, None)
        }
        SearchScope::Cell(cell) => {
            let document = notebook
                .documents
                .values()
                .find(|document| document.cell(cell).is_some())
                .filter(shown)
                .ok_or_else(|| not_found("cell"))?;
            (document, Some(cell))
        }
        // Answered by `Hub::search_item`.
        SearchScope::Item(_) => return Err(not_found("item")),
    };
    let mut sources = Vec::new();
    for cell in document.cells().iter().filter(|cell| only.is_none_or(|id| cell.id == id)) {
        match &cell.kind {
            CellKind::Command(command) => {
                sources.extend(command.runs.iter().map(|run| (cell.id, OutputSource::Run(*run))));
            }
            _ if cell.output().is_some() => sources.push((cell.id, OutputSource::Cell(cell.id))),
            _ => {}
        }
    }
    Ok(sources)
}
