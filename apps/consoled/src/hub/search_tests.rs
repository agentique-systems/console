//! `search` through the hub with a notebook and a store thread (client.md "Search"; spec §3.8,
//! §10.5, F-019): a line near the end of a long run of flood output is found page by page while
//! the store indexes in the background; output that was cleared or deleted is never returned;
//! scopes, limits, and refusals.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId};
use console_domain::kernel::{
    KernelEvent, KernelExit, KernelLevel, KernelSession, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::{LogicalLine, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::search::{
    SearchMatch, SearchPage, SearchPosition, SearchQuery, SearchRequest, SearchScope,
};
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use console_protocol::Channel;
use console_protocol::client::{self, pb};
use console_protocol::common::handshake::DaemonInstanceId;
use console_protocol::common::pb as common_pb;
use console_store::{KernelSessionRecord, Store};
use tokio::sync::mpsc;

use super::{ClientLink, ConnId, Core, Hub, Identity, Limits, Next, Order};
use crate::hosts::{DaemonIdentity, HostContext};
use crate::notebook::{Notebook, Tunables};
use crate::ops::{Answer, Request};
use crate::storage::{self, Done, Job, Step, StoreHandle};

/// The flood benchmark's lines (`benchmarks/tests/flood.rs`): 80 bytes with the line feed.
const FILLER: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";

/// 16 MB of them: the flood's 1 GB at a size a test writes in seconds.
const FLOOD_LINES: u64 = 16_000_000 / 80;

/// The line that holds the needle, near the end.
const NEEDLE_LINE: u64 = FLOOD_LINES - 25;

const NEEDLE: &str = "FLOOD-NEEDLE";

/// Flood line `n`; line [`NEEDLE_LINE`] holds the needle in place of the start of the filler.
fn flood_line(n: u64, needle_at: Option<u64>) -> LogicalLine {
    let text = if needle_at == Some(n) {
        format!("{n:010} {NEEDLE} {}", &FILLER[NEEDLE.len() + 1..])
    } else {
        format!("{n:010} {FILLER}")
    };
    LogicalLine::segment(StyledText::plain(text).unwrap(), 79, false)
}

/// Writes a store as the daemon leaves it: one surface with a finished run of flood output, a
/// run that holds the needle and was cleared, and a cell that held it and was deleted.
struct Seeder {
    store: Store,
    surface: Surface,
    document: Document,
    kernel: KernelSession,
}

fn record(kernel: &KernelSession) -> KernelSessionRecord {
    KernelSessionRecord {
        info: kernel.info(),
        runs_started: kernel.runs_started(),
        started_at: Timestamp(1),
        ended_at: kernel.state().is_final().then_some(Timestamp(2)),
    }
}

impl Seeder {
    fn new(root: &Path) -> Seeder {
        let mut store = Store::open(root).expect("the store opens");
        let launch = LaunchSpec {
            env: ExecEnv::Host,
            program: "kernel".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        };
        let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
        let mut surface =
            Surface::new(SurfaceId::new(), "flood".into(), DocumentId::new(), profile.id).unwrap();
        let mut kernel = KernelSession::new(
            KernelSessionId::new(),
            surface.id,
            profile.launch.clone(),
            TerminalSize::new(80, 24).unwrap(),
        )
        .unwrap();
        kernel.apply(KernelEvent::Hello(KernelLevel::Full)).unwrap();
        let document = Document::new(surface.document, surface.id);
        let mut txn = store.begin().unwrap();
        txn.put_profile(&profile).unwrap();
        txn.insert_surface(&surface).unwrap();
        txn.insert_kernel_session(&record(&kernel)).unwrap();
        let before = surface.revision;
        surface.bind_kernel(&kernel, None).unwrap();
        txn.update_surface(&surface, before).unwrap();
        txn.commit().unwrap();
        Seeder { store, surface, document, kernel }
    }

    /// Runs a command whose output is `lines` to its end, publishing about 1 MB per commit.
    fn run(&mut self, text: &str, lines: impl Iterator<Item = LogicalLine>) -> (CellId, RunId) {
        let (cell, run) = (CellId::new(), RunId::new());
        let kernel = self.kernel.id();
        let queued =
            self.document.append_command(cell, run, kernel, text.into(), RunOrigin::User).unwrap();
        self.kernel.submit(run).unwrap();
        let mut txn = self.store.begin().unwrap();
        txn.apply_delta(&queued).unwrap();
        txn.commit().unwrap();
        assert_eq!(self.kernel.dispatch(), Some(run));
        let number = self.kernel.run_started(run).unwrap();
        let started = self.document.start_run(run, number, Timestamp(10), None, true, 0).unwrap();
        let mut txn = self.store.begin().unwrap();
        txn.apply_delta(&started).unwrap();
        txn.update_kernel_session(&record(&self.kernel)).unwrap();
        txn.commit().unwrap();

        let source = OutputSource::Run(run);
        let mut writer = self.store.output_writer(source).unwrap();
        let mut batch: Vec<LogicalLine> = Vec::new();
        let mut lines = lines.peekable();
        while lines.peek().is_some() {
            batch.extend(lines.by_ref().take(12_000));
            writer.append(writer.next_line(), &batch).unwrap();
            batch.clear();
            let mut txn = self.store.begin().unwrap();
            let size = txn.publish(&mut writer).unwrap();
            let grown = self.document.grow_output(source, size).unwrap();
            txn.apply_delta(&grown).unwrap();
            txn.commit().unwrap();
        }
        self.kernel.run_finished(run).unwrap();
        let finished = self
            .document
            .finish_run(run, RunStatus::Succeeded, Timestamp(20), None, false)
            .unwrap();
        let mut txn = self.store.begin().unwrap();
        txn.apply_delta(&finished).unwrap();
        txn.update_kernel_session(&record(&self.kernel)).unwrap();
        txn.commit().unwrap();
        (cell, run)
    }

    /// Clears the output of `run` (spec §3.10 "Clear output").
    fn clear(&mut self, run: RunId) {
        let source = OutputSource::Run(run);
        let lines = self.store.output_size(source).unwrap().lines;
        let cleared = self.document.remove_output(source, lines).unwrap();
        let mut txn = self.store.begin().unwrap();
        txn.remove_output(source, lines).unwrap();
        txn.apply_delta(&cleared).unwrap();
        txn.commit().unwrap();
    }

    /// Deletes `cell` with its runs and output.
    fn delete(&mut self, cell: CellId) {
        let revision = self.document.cell(cell).unwrap().revision;
        let deleted = self.document.delete_cell(cell, revision).unwrap();
        let mut txn = self.store.begin().unwrap();
        txn.apply_delta(&deleted).unwrap();
        txn.commit().unwrap();
    }

    /// Ends the kernel session, so that nothing is live when the daemon starts.
    fn finish(mut self) -> SurfaceId {
        self.kernel.apply(KernelEvent::EndRequested).unwrap();
        self.kernel.apply(KernelEvent::Exited(KernelExit::Code(0))).unwrap();
        let mut txn = self.store.begin().unwrap();
        txn.update_kernel_session(&record(&self.kernel)).unwrap();
        txn.commit().unwrap();
        self.surface.id
    }
}

/// What the seeded store holds.
struct Seeded {
    surface: SurfaceId,
    flood: (CellId, RunId),
    cleared: (CellId, RunId),
    deleted: CellId,
}

fn seed(root: &Path) -> Seeded {
    let mut seeder = Seeder::new(root);
    let flood = seeder.run("flood", (0..FLOOD_LINES).map(|n| flood_line(n, Some(NEEDLE_LINE))));
    let cleared = seeder.run("noise", (0..2_000).map(|n| flood_line(n, Some(1_500))));
    seeder.clear(cleared.1);
    let (deleted, _) = seeder.run("secret", (0..2_000).map(|n| flood_line(n, Some(700))));
    seeder.delete(deleted);
    let surface = seeder.finish();
    Seeded { surface, flood, cleared, deleted }
}

struct Fixture {
    hub: Hub,
    store: StoreHandle,
    reports: mpsc::UnboundedReceiver<Done>,
    _orders: mpsc::UnboundedReceiver<Order>,
    thread: JoinHandle<()>,
    conn: ConnId,
    link: ClientLink,
    next_request: u64,
}

impl Fixture {
    /// A hub over the store under `dir`, as a daemon starts, with one client of protocol 2.2.
    fn open(dir: &Path) -> Fixture {
        let store = Store::open(&dir.join("store")).expect("the store opens");
        let (notebook, live) = Notebook::load(&store, Tunables::default()).unwrap();
        assert!(live.is_empty(), "nothing runs");
        let (handle, reports, thread) = storage::start(store).unwrap();
        let (sender, orders) = mpsc::unbounded_channel();
        let context = HostContext {
            identity: DaemonIdentity::new("9.9.9", Channel::dev()),
            program: PathBuf::from("console-host"),
            channel: Channel::dev(),
            registry_dir: dir.join("registry"),
            log_dir: dir.join("logs"),
        };
        let core = Core::new(notebook, handle.clone(), context, sender);
        let identity = Identity {
            version: "9.9.9".into(),
            channel: Channel::dev(),
            pid: 1,
            instance: DaemonInstanceId::from_bytes([5; 16]),
        };
        let (mut hub, _signals) = Hub::with_core(identity, Limits::default(), None, core);
        let conn = hub.connection_opened().unwrap();
        let link = hub.client_joined(conn, client::CURRENT);
        Fixture {
            hub,
            store: handle,
            reports,
            _orders: orders,
            thread,
            conn,
            link,
            next_request: 1,
        }
    }

    /// Sends a request of client `conn` and returns its answer, once the store has done what
    /// the request planned.
    async fn call_as(
        &mut self,
        conn: ConnId,
        link: Option<&mut ClientLink>,
        body: Request,
    ) -> Answer {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame = pb::ClientMessage { request_id, operation_id: Vec::new(), body: Some(body) };
        let permit = self.store.reserve().await.unwrap();
        assert_eq!(self.hub.handle(conn, frame, Some(permit)), Next::Continue);
        self.store.read(|_| ()).await.unwrap();
        while let Ok(report) = self.reports.try_recv() {
            if let Done::Failed(why) = report {
                panic!("the store failed: {why}");
            }
        }
        let link = link.unwrap_or(&mut self.link);
        let frame = link.frames.try_recv().expect("an answer is queued").frame;
        assert_eq!(frame.request_id, request_id);
        frame.body.expect("an answer has a body")
    }

    async fn call(&mut self, body: Request) -> Answer {
        self.call_as(self.conn, None, body).await
    }

    /// Hands a request of client `conn` to the hub and returns its ID, without waiting for the
    /// store.
    async fn send(&mut self, conn: ConnId, body: Request) -> u64 {
        let request_id = self.next_request;
        self.next_request += 1;
        let frame = pb::ClientMessage { request_id, operation_id: Vec::new(), body: Some(body) };
        let permit = self.store.reserve().await.unwrap();
        assert_eq!(self.hub.handle(conn, frame, Some(permit)), Next::Continue);
        request_id
    }

    /// Holds the store thread until the returned sender is dropped or sent to: the jobs queued
    /// meanwhile wait behind it.
    async fn hold_store(&mut self) -> std::sync::mpsc::Sender<()> {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let permit = self.store.reserve().await.unwrap();
        permit.send(Job {
            steps: vec![Step::Read(Box::new(move |_| {
                let _ = gate.recv();
            }))],
        });
        release
    }

    /// The answers queued for the first client, by request ID.
    fn answers(&mut self) -> HashMap<u64, Answer> {
        std::iter::from_fn(|| self.link.frames.try_recv().ok())
            .map(|queued| {
                let frame = queued.frame;
                (frame.request_id, frame.body.expect("an answer has a body"))
            })
            .collect()
    }

    /// One page, checked against the request (client.md "Search": order, bounds, `next`).
    async fn page(&mut self, request: &SearchRequest) -> Result<SearchPage, common_pb::Error> {
        match self.call(Request::Search(request.into())).await {
            Answer::SearchResults(reply) => {
                let page = SearchPage::try_from(reply).expect("a well-formed page");
                page.validate(request.after.as_ref()).expect("a page in order that moves on");
                Ok(page)
            }
            Answer::Error(error) => Err(error),
            other => panic!("not a search answer: {other:?}"),
        }
    }

    /// Every match, page after page from `next`; also the number of pages.
    async fn all(&mut self, mut request: SearchRequest) -> (Vec<SearchMatch>, usize) {
        let mut found = Vec::new();
        for pages in 1..=10_000 {
            let page = self.page(&request).await.expect("a page");
            assert!(!page.unsearchable);
            found.extend(page.matches);
            match page.next {
                None => return (found, pages),
                Some(next) => request.after = Some(next),
            }
        }
        panic!("the pages do not end");
    }

    fn close(self) {
        drop(self.hub);
        drop(self.store);
        self.thread.join().unwrap();
    }
}

fn request(scope: SearchScope, text: &str, ignore_case: bool, limit: u32) -> SearchRequest {
    SearchRequest {
        scope,
        query: SearchQuery { text: text.into(), ignore_case },
        after: None,
        limit,
    }
}

fn code(error: &common_pb::Error) -> common_pb::ErrorCode {
    common_pb::ErrorCode::try_from(error.code).unwrap_or(common_pb::ErrorCode::Unspecified)
}

/// Spec §3.8, F-019, Scenario H "search finds a line near the end": the needle near the end of
/// 16 MB of flood output is found in the surface and in its cell, through output no client
/// has loaded, while the store indexes in the background; the cleared run and the deleted
/// cell, which held it too, are never searched (spec §10.5).
#[tokio::test]
async fn a_line_near_the_end_of_a_long_run_is_found_and_removed_output_never() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = seed(&dir.path().join("store"));
    let mut fx = Fixture::open(dir.path());
    let (flood_cell, flood_run) = seeded.flood;
    let expected = vec![SearchMatch {
        cell: flood_cell,
        at: SearchPosition { source: OutputSource::Run(flood_run), line: NEEDLE_LINE, offset: 11 },
        len: NEEDLE.len() as u32,
    }];
    for ignore_case in [true, false] {
        let text = if ignore_case { "flood-needle" } else { NEEDLE };
        let surface = request(SearchScope::Surface(seeded.surface), text, ignore_case, 0);
        assert_eq!(fx.all(surface).await.0, expected, "surface, ignore_case {ignore_case}");
        let cell = request(SearchScope::Cell(flood_cell), text, ignore_case, 0);
        assert_eq!(fx.all(cell).await.0, expected, "cell, ignore_case {ignore_case}");
    }
    // The cleared run's cell is searched and holds nothing.
    let cleared = request(SearchScope::Cell(seeded.cleared.0), NEEDLE, false, 0);
    assert_eq!(fx.all(cleared).await.0, Vec::new());
    // The deleted cell is gone.
    let deleted = request(SearchScope::Cell(seeded.deleted), NEEDLE, false, 0);
    let error = fx.page(&deleted).await.unwrap_err();
    assert_eq!(code(&error), common_pb::ErrorCode::NotFound);
    fx.close();
}

/// Pages hold at most their limit, come in the order of positions, and continue where the
/// previous page ended; a query of fewer than three characters, which the index cannot narrow,
/// reads the output page by page within the work bound and finds every match once.
#[tokio::test]
async fn pages_hold_their_limit_and_continue_where_they_ended() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = seed(&dir.path().join("store"));
    let mut fx = Fixture::open(dir.path());
    let (flood_cell, flood_run) = seeded.flood;
    let mut search = request(SearchScope::Surface(seeded.surface), "ABCDEF", false, 100);
    for page_number in 0..3u64 {
        let page = fx.page(&search).await.unwrap();
        assert_eq!(page.matches.len(), 100);
        for (i, found) in page.matches.iter().enumerate() {
            let line = page_number * 100 + i as u64;
            let at = SearchPosition { source: OutputSource::Run(flood_run), line, offset: 47 };
            assert_eq!(*found, SearchMatch { cell: flood_cell, at, len: 6 });
        }
        assert_eq!(page.next, page.matches.last().map(|m| m.at));
        search.after = page.next;
    }
    // "Z0": every flood line has it once ("...XYZ012345"), read without the index.
    let (found, pages) = fx.all(request(SearchScope::Cell(flood_cell), "Z0", false, 0)).await;
    assert_eq!(found.len() as u64, FLOOD_LINES);
    assert!(pages >= (FLOOD_LINES as usize).div_ceil(4_096), "{pages} pages");
    assert!(found.windows(2).all(|pair| pair[0].at < pair[1].at), "in order, each once");
    fx.close();
}

#[tokio::test]
async fn unknown_scopes_and_invalid_texts_are_refused_and_older_clients_are_not_served() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = seed(&dir.path().join("store"));
    let mut fx = Fixture::open(dir.path());
    for scope in [SearchScope::Cell(CellId::new()), SearchScope::Surface(SurfaceId::new())] {
        let error = fx.page(&request(scope, "x", false, 0)).await.unwrap_err();
        assert_eq!(code(&error), common_pb::ErrorCode::NotFound, "{scope:?}");
    }
    let surface = SearchScope::Surface(seeded.surface);
    for text in [String::new(), "x".repeat(4_097), "a\tb".into()] {
        let error = fx.page(&request(surface, &text, false, 0)).await.unwrap_err();
        assert_eq!(code(&error), common_pb::ErrorCode::Unsupported, "{text:?}");
    }
    let no_scope = pb::Search { scope: None, text: "x".into(), ..pb::Search::default() };
    let Answer::Error(error) = fx.call(Request::Search(no_scope)).await else {
        panic!("a search without a scope is refused");
    };
    assert_eq!(code(&error), common_pb::ErrorCode::Unsupported);
    // A client of 2.1 knows no search (client.md "Versions").
    let older = fx.hub.connection_opened().unwrap();
    let mut link = fx.hub.client_joined(older, client::V2_1);
    let body = Request::Search((&request(surface, "x", false, 0)).into());
    let Answer::Error(error) = fx.call_as(older, Some(&mut link), body).await else {
        panic!("a 2.1 client is not served a search");
    };
    assert_eq!(code(&error), common_pb::ErrorCode::Unsupported);
    fx.close();
}

/// Lead decision 5: a newer search of the same scope replaces the page still queued for the
/// older one, which is answered `BUSY` at once without reading; a search of another scope is not
/// replaced; the page of a client that has left reads nothing and answers nothing.
#[tokio::test]
async fn a_newer_search_replaces_the_queued_page_of_its_scope() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = seed(&dir.path().join("store"));
    let mut fx = Fixture::open(dir.path());
    let surface = SearchScope::Surface(seeded.surface);
    let cell = SearchScope::Cell(seeded.flood.0);
    let search = |scope, text: &str| Request::Search((&request(scope, text, false, 0)).into());
    let release = fx.hold_store().await;
    let conn = fx.conn;
    let older = fx.send(conn, search(surface, "FLOOD")).await;
    let other = fx.send(conn, search(cell, NEEDLE)).await;
    let newer = fx.send(conn, search(surface, NEEDLE)).await;
    // A second client searches, and leaves before its page is read.
    let gone = fx.hub.connection_opened().unwrap();
    let mut gone_link = fx.hub.client_joined(gone, client::CURRENT);
    fx.send(gone, search(surface, NEEDLE)).await;
    fx.hub.connection_closed(gone);
    release.send(()).unwrap();
    fx.store.read(|_| ()).await.unwrap();
    let answers = fx.answers();
    assert_eq!(answers.len(), 3);
    match &answers[&older] {
        Answer::Error(error) => assert_eq!(code(error), common_pb::ErrorCode::Busy),
        other => panic!("the replaced page: {other:?}"),
    }
    // Each is a page of its search (whether it reached the needle depends on how much of the
    // output the store indexed before it was held, and on the page's work bound).
    for id in [other, newer] {
        let Answer::SearchResults(page) = &answers[&id] else { panic!("{:?}", answers[&id]) };
        let page = SearchPage::try_from(page.clone()).expect("a well-formed page");
        page.validate(None).expect("a page in order");
        assert!(page.matches.len() == 1 || page.next.is_some(), "{page:?}");
    }
    assert!(gone_link.frames.try_recv().is_err(), "nothing for a client that left");
    fx.close();
}

/// Lead decision 1: an indexing step that fails never stops the daemon. Indexing stops, and a
/// search still finds what is not indexed.
#[tokio::test]
async fn a_failing_index_step_stops_indexing_not_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let seeded = seed(&dir.path().join("store"));
    {
        // Every row the store would mark indexed is refused.
        let db = dir.path().join("store").join("db").join("console.db");
        let conn = console_store::rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER test_refuses_indexing BEFORE UPDATE OF indexed ON output_search \
             WHEN NEW.indexed = 1 BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;",
        )
        .unwrap();
    }
    let mut fx = Fixture::open(dir.path());
    // The store thread is idle at once and tries a step.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let surface = SearchScope::Surface(seeded.surface);
    let (found, _) = fx.all(request(surface, NEEDLE, false, 0)).await;
    assert_eq!(found.len(), 1);
    let indexed = fx.store.read(|store| store.search_index_bytes().unwrap()).await.unwrap();
    assert_eq!(indexed, 0, "nothing was indexed");
    fx.close();
}
