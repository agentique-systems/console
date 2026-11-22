//! Sync convergence (spec §15.1 "sync convergence (a model client against the publishers, with
//! reconnects, slow clients, and pruning)", §7.4, §6.5).
//!
//! A daemon document changes at random (cells, runs, output growth, output pruning, kernel
//! restarts); session hosts change live screens at random and send their updates in parts
//! through a pipe that delivers them late. Model clients with outbound queues of different sizes
//! read at random, disconnect and reconnect (resuming where they were), watch and unwatch
//! screens; the daemon restarts (a new instance: nothing resumes). The document client is the
//! GUI's own replica, `console_document_view::DocumentModel`.
//!
//! Checked throughout: every snapshot page and delta applies; a client renders only screens the
//! program really showed (never a mix of two updates); the resume buffer stays within its
//! budget. Checked at the end, once everything is delivered: every client holds exactly the
//! daemon's document and exactly the screen of every run it watches.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use console_document_view::{Applied, DocumentModel, SyncState};
use console_domain::document::{Delta, Document, DocumentError, NewCell, SystemNotice};
use console_domain::env::EnvPath;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::kernel::TerminalSize;
use console_domain::output::{OutputSize, OutputSource, StyledText};
use console_domain::run::{RunOrigin, RunStatus};
use console_domain::screen::{Cursor, Screen, ScreenModes, ScreenRow, ScreenUpdate};
use console_domain::time::Timestamp;
use console_protocol::client::pb;
use console_sync::{StreamBody, SyncLimits, SyncService};
use proptest::prelude::*;
use prost::Message;

// --- the daemon's document ------------------------------------------------------------------

#[derive(Debug, Clone)]
enum DocOp {
    InsertCommand(usize),
    InsertMarkdown(usize),
    Edit(usize),
    Move(usize, usize),
    Delete(usize),
    Submit,
    RunAgain(usize),
    Start,
    Grow(u16),
    Finish(i32),
    Prune(usize, u16),
    Cancel,
    Background,
    Seal(usize),
    Restart,
}

fn any_doc_op() -> impl Strategy<Value = DocOp> {
    prop_oneof![
        any::<usize>().prop_map(DocOp::InsertCommand),
        any::<usize>().prop_map(DocOp::InsertMarkdown),
        any::<usize>().prop_map(DocOp::Edit),
        (any::<usize>(), any::<usize>()).prop_map(|(a, b)| DocOp::Move(a, b)),
        any::<usize>().prop_map(DocOp::Delete),
        Just(DocOp::Submit),
        Just(DocOp::Submit),
        any::<usize>().prop_map(DocOp::RunAgain),
        Just(DocOp::Start),
        (1u16..500).prop_map(DocOp::Grow),
        (-3i32..3).prop_map(DocOp::Finish),
        (any::<usize>(), 0u16..400).prop_map(|(i, k)| DocOp::Prune(i, k)),
        Just(DocOp::Cancel),
        Just(DocOp::Background),
        any::<usize>().prop_map(DocOp::Seal),
        Just(DocOp::Restart),
    ]
}

fn cwd() -> Option<EnvPath> {
    Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u".into() })
}

struct DaemonDocument {
    doc: Document,
    kernel: KernelSessionId,
    started: u64,
    clock: u64,
}

impl DaemonDocument {
    fn pick(&self, i: usize) -> Option<CellId> {
        let cells = self.doc.cells();
        (!cells.is_empty()).then(|| cells[i % cells.len()].id)
    }

    fn after(&self, i: usize) -> Option<CellId> {
        if i.is_multiple_of(3) { None } else { self.pick(i) }
    }

    fn with_status(&self, status: RunStatus) -> Option<RunId> {
        self.doc
            .runs()
            .find(|r| r.kernel_session == self.kernel && r.status == status)
            .map(|r| r.id)
    }

    /// The deltas of one operation; none when the document refuses it.
    fn step(&mut self, op: DocOp) -> Vec<Delta> {
        fn one(delta: Result<Delta, DocumentError>) -> Vec<Delta> {
            delta.into_iter().collect()
        }
        self.clock += 1;
        let at = Timestamp(self.clock);
        let kernel = self.kernel;
        match op {
            DocOp::InsertCommand(i) => {
                let after = self.after(i);
                one(self.doc.insert_cell(
                    CellId::new(),
                    after,
                    NewCell::Command(format!("cmd {i}")),
                ))
            }
            DocOp::InsertMarkdown(i) => {
                let after = self.after(i);
                one(self.doc.insert_cell(CellId::new(), after, NewCell::Markdown(format!("# {i}"))))
            }
            DocOp::Edit(i) => {
                let Some(cell) = self.pick(i) else { return Vec::new() };
                let revision = self.doc.cell(cell).map_or(0, |c| c.revision);
                one(self.doc.edit_cell(cell, revision, format!("edited {i}")))
            }
            DocOp::Move(a, b) => {
                let (Some(cell), after) = (self.pick(a), self.pick(b)) else { return Vec::new() };
                one(self.doc.move_cell(cell, after.filter(|x| *x != cell)))
            }
            DocOp::Delete(i) => {
                let Some(cell) = self.pick(i) else { return Vec::new() };
                let revision = self.doc.cell(cell).map_or(0, |c| c.revision);
                one(self.doc.delete_cell(cell, revision))
            }
            DocOp::Submit => one(self.doc.append_command(
                CellId::new(),
                RunId::new(),
                kernel,
                "submitted".into(),
                RunOrigin::User,
            )),
            DocOp::RunAgain(i) => {
                let Some(cell) = self.pick(i) else { return Vec::new() };
                let revision = self.doc.cell(cell).map_or(0, |c| c.revision);
                one(self.doc.run_cell(cell, revision, RunId::new(), kernel, RunOrigin::Runbook))
            }
            DocOp::Start => {
                if self.with_status(RunStatus::Running).is_some() {
                    return Vec::new();
                }
                let Some(run) = self.with_status(RunStatus::Queued) else { return Vec::new() };
                let delta = self.doc.start_run(run, self.started + 1, at, cwd(), true, 0);
                if delta.is_ok() {
                    self.started += 1;
                }
                one(delta)
            }
            DocOp::Grow(k) => {
                let Some(run) = self.with_status(RunStatus::Running) else { return Vec::new() };
                let Some(old) = self.doc.run(run).map(|r| r.output) else { return Vec::new() };
                let size = OutputSize {
                    lines: old.lines + u64::from(k),
                    bytes: old.bytes + 10 * u64::from(k),
                    longest_line_cells: old.longest_line_cells.max(u64::from(k) * 3),
                    first_line: old.first_line,
                    removed: old.removed,
                };
                one(self.doc.grow_output(OutputSource::Run(run), size))
            }
            DocOp::Finish(code) => {
                let Some(run) = self.with_status(RunStatus::Running) else { return Vec::new() };
                one(self.doc.finish_run(run, RunStatus::from_exit_code(code), at, cwd(), code < 0))
            }
            DocOp::Prune(i, k) => {
                let runs: Vec<_> = self
                    .doc
                    .runs()
                    .filter(|r| r.status != RunStatus::Queued)
                    .map(|r| (r.id, r.output))
                    .collect();
                let Some((run, output)) = runs.get(i % runs.len().max(1)).copied() else {
                    return Vec::new();
                };
                let first = (output.first_line + u64::from(k)).min(output.lines);
                one(self.doc.remove_output(OutputSource::Run(run), first))
            }
            DocOp::Cancel => {
                let Some(run) = self.with_status(RunStatus::Queued) else { return Vec::new() };
                one(self.doc.remove_run(run))
            }
            DocOp::Background => one(self.doc.append_output_cell(CellId::new(), kernel, at)),
            DocOp::Seal(i) => {
                let Some(cell) = self.pick(i) else { return Vec::new() };
                one(self.doc.seal_output(cell))
            }
            DocOp::Restart => {
                // The old kernel ends: its running run is interrupted, its queue withdrawn,
                // then the new one is announced (spec §4.5 rule 3, §3.6, §6.6).
                let mut deltas = Vec::new();
                if let Some(run) = self.with_status(RunStatus::Running) {
                    deltas.extend(self.doc.finish_run(
                        run,
                        RunStatus::Interrupted,
                        at,
                        None,
                        false,
                    ));
                }
                while let Some(run) = self.with_status(RunStatus::Queued) {
                    match self.doc.remove_run(run) {
                        Ok(delta) => deltas.push(delta),
                        Err(_) => break,
                    }
                }
                self.kernel = KernelSessionId::new();
                self.started = 0;
                let notice = SystemNotice::KernelRestarted { kernel_session: self.kernel };
                deltas.extend(self.doc.append_notice(CellId::new(), notice));
                deltas
            }
        }
    }
}

// --- live screens ---------------------------------------------------------------------------

fn size(cols: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(cols, rows).expect("a valid size")
}

fn row(text: String) -> ScreenRow {
    ScreenRow { text: StyledText::plain(text).expect("plain text"), wrapped: false }
}

/// The parts in which a session host sends `update`: its rows in `pieces` groups; the first
/// part carries `reset`, the title, and the working directory; all but the last have `more`.
fn host_parts(update: &ScreenUpdate, pieces: usize) -> Vec<ScreenUpdate> {
    let chunk = update.rows.len().div_ceil(pieces.max(1)).max(1);
    let mut groups: Vec<Vec<(u16, ScreenRow)>> =
        update.rows.chunks(chunk).map(<[_]>::to_vec).collect();
    if groups.is_empty() {
        groups.push(Vec::new());
    }
    let last = groups.len() - 1;
    groups
        .into_iter()
        .enumerate()
        .map(|(i, rows)| {
            let first = i == 0;
            ScreenUpdate {
                rows,
                more: i < last,
                reset: update.reset && first,
                title: update.title.clone().filter(|_| first),
                cwd: update.cwd.clone().filter(|_| first),
                ..update.clone()
            }
        })
        .collect()
}

// --- clients ----------------------------------------------------------------------------------

struct Client {
    /// The bytes its outbound queue takes before the daemon stops pulling for it.
    room: usize,
    conn: Option<u32>,
    queue: VecDeque<pb::ServerMessage>,
    queued: usize,
    model: DocumentModel,
    /// The runs it shows.
    wants: BTreeSet<RunId>,
    /// Its screens; `None` while it waits for the reset that starts a watch.
    screens: BTreeMap<RunId, Option<Screen>>,
}

impl Client {
    fn new(room: usize) -> Self {
        Self {
            room,
            conn: None,
            queue: VecDeque::new(),
            queued: 0,
            model: DocumentModel::new(),
            wants: BTreeSet::new(),
            screens: BTreeMap::new(),
        }
    }
}

fn instance_bytes(instance: u32) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[..4].copy_from_slice(&instance.to_be_bytes());
    bytes
}

// --- the world ------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Op {
    Doc(DocOp),
    Screen { run: usize, rows: Vec<(u16, u8)>, title: Option<u8>, cursor: (u16, u16), pieces: u8 },
    Resize { run: usize, cols: u16, rows: u16, pieces: u8 },
    HostDeliver(u8),
    EndRun(usize),
    Drain { client: usize, frames: u8 },
    Disconnect(usize),
    Connect(usize),
    Watch { client: usize, run: usize },
    Unwatch { client: usize, run: usize },
    DaemonRestart,
}

fn any_op() -> impl Strategy<Value = Op> {
    let screen = (
        0..2usize,
        proptest::collection::vec((0u16..40, any::<u8>()), 0..8),
        proptest::option::of(any::<u8>()),
        (0u16..200, 0u16..60),
        1u8..4,
    )
        .prop_map(|(run, rows, title, cursor, pieces)| Op::Screen {
            run,
            rows,
            title,
            cursor,
            pieces,
        });
    prop_oneof![
        8 => any_doc_op().prop_map(Op::Doc),
        5 => screen,
        1 => (0..2usize, 20u16..120, 4u16..40, 1u8..3)
            .prop_map(|(run, cols, rows, pieces)| Op::Resize { run, cols, rows, pieces }),
        4 => (1u8..8).prop_map(Op::HostDeliver),
        1 => (0..2usize).prop_map(Op::EndRun),
        6 => (0..3usize, 1u8..12).prop_map(|(client, frames)| Op::Drain { client, frames }),
        1 => (0..3usize).prop_map(Op::Disconnect),
        2 => (0..3usize).prop_map(Op::Connect),
        2 => (0..3usize, 0..2usize).prop_map(|(client, run)| Op::Watch { client, run }),
        1 => (0..3usize, 0..2usize).prop_map(|(client, run)| Op::Unwatch { client, run }),
        1 => Just(Op::DaemonRestart),
    ]
}

fn any_limits() -> impl Strategy<Value = SyncLimits> {
    (
        prop_oneof![Just(0usize), Just(600), Just(4_000), Just(1 << 20)],
        0usize..3,
        prop_oneof![Just(200usize), Just(2_000), Just(64 * 1024)],
    )
        .prop_map(|(resume_bytes, idle_documents, message_target)| SyncLimits {
            resume_bytes,
            idle_documents,
            message_target,
        })
}

/// How often the situations the property is about occurred, so that a test can show that the
/// random operations reach them.
#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    snapshots: u32,
    resumes_with_deltas: u32,
    overruns: u32,
    multi_part_screen_updates: u32,
    renders: u32,
    finished_runs: u32,
    daemon_restarts: u32,
    reconnects: u32,
}

impl Seen {
    fn add(&mut self, other: Seen) {
        self.snapshots += other.snapshots;
        self.resumes_with_deltas += other.resumes_with_deltas;
        self.overruns += other.overruns;
        self.multi_part_screen_updates += other.multi_part_screen_updates;
        self.renders += other.renders;
        self.finished_runs += other.finished_runs;
        self.daemon_restarts += other.daemon_restarts;
        self.reconnects += other.reconnects;
    }
}

struct World {
    limits: SyncLimits,
    sync: SyncService<u32>,
    instance: u32,
    next_conn: u32,
    daemon: DaemonDocument,
    runs: Vec<RunId>,
    /// The screens as the programs show them (the session hosts' emulators).
    truth: BTreeMap<RunId, Screen>,
    /// Every screen each program showed: what a client may render.
    history: BTreeMap<RunId, Vec<Screen>>,
    /// Host updates on their way to the daemon.
    pipe: VecDeque<ScreenUpdate>,
    /// The runs whose hosts were asked to send their screen.
    host_watch: BTreeSet<RunId>,
    clients: Vec<Client>,
    largest_delta: usize,
    seen: Seen,
}

impl World {
    fn new(limits: SyncLimits) -> Self {
        let mut world = World {
            limits,
            sync: SyncService::new(limits),
            instance: 1,
            next_conn: 1,
            daemon: DaemonDocument {
                doc: Document::new(DocumentId::new(), SurfaceId::new()),
                kernel: KernelSessionId::new(),
                started: 0,
                clock: 0,
            },
            runs: Vec::new(),
            truth: BTreeMap::new(),
            history: BTreeMap::new(),
            pipe: VecDeque::new(),
            host_watch: BTreeSet::new(),
            // A slow client, a middling one, and a fast one.
            clients: vec![Client::new(600), Client::new(8 * 1024), Client::new(1 << 20)],
            largest_delta: 0,
            seen: Seen::default(),
        };
        for _ in 0..2 {
            let run = world.new_run();
            world.runs.push(run);
        }
        world
    }

    fn new_run(&mut self) -> RunId {
        let run = RunId::new();
        let screen = Screen::new(size(80, 24));
        self.history.insert(run, vec![screen.clone()]);
        self.truth.insert(run, screen);
        run
    }

    // --- the daemon's side ---

    fn pump(&mut self, index: usize) {
        let client = &mut self.clients[index];
        let Some(conn) = client.conn else { return };
        while client.queued < client.room {
            let Some(body) = self.sync.next(conn) else { break };
            let message = pb::ServerMessage { request_id: 0, body: Some(body) };
            client.queued += message.encoded_len();
            client.queue.push_back(message);
        }
    }

    fn pump_conns(&mut self, conns: &[u32]) {
        for index in 0..self.clients.len() {
            if self.clients[index].conn.is_some_and(|c| conns.contains(&c)) {
                self.pump(index);
            }
        }
    }

    fn publish(&mut self, deltas: Vec<Delta>) {
        for delta in deltas {
            let bytes = pb::DocumentDelta::try_from(&delta).expect("encodes").encoded_len();
            self.largest_delta = self.largest_delta.max(bytes);
            let published = self.sync.publish(&delta);
            assert_eq!(published.dropped, None, "deltas are published in order");
            let woken = published.clients;
            self.pump_conns(&woken);
            let kept = self.sync.kept_delta_bytes(self.daemon.doc.id());
            assert!(kept <= self.limits.resume_bytes.max(self.largest_delta), "resume buffer");
        }
    }

    fn host_watch_starts(&mut self, run: RunId) {
        self.host_watch.insert(run);
        let reset = self.truth[&run].reset_update(run);
        self.pipe.extend(host_parts(&reset, 2));
    }

    fn deliver(&mut self, count: usize) {
        for _ in 0..count {
            let Some(part) = self.pipe.pop_front() else { return };
            let woken = self.sync.screen_update(&part).expect("host updates apply");
            self.pump_conns(&woken);
        }
    }

    fn change_screen(&mut self, run: RunId, update: &ScreenUpdate, pieces: u8) {
        let truth = self.truth.get_mut(&run).expect("a live run");
        if update.reset {
            *truth = Screen::new(update.size);
        }
        truth.apply(update).expect("the model's updates are valid");
        let shown = truth.clone();
        self.history.entry(run).or_default().push(shown);
        if self.host_watch.contains(&run) {
            self.pipe.extend(host_parts(update, usize::from(pieces)));
        }
    }

    // --- the clients' side ---

    fn subscribe_document(&mut self, index: usize) {
        let client = &mut self.clients[index];
        let Some(conn) = client.conn else { return };
        let resume = client.model.begin_subscribe();
        let reply = self
            .sync
            .subscribe_document(conn, &self.daemon.doc, resume)
            .expect("the daemon's document is published");
        client.model.on_subscribed(reply.snapshot, reply.seq);
        assert_ne!(client.model.state(), SyncState::Stale, "a resume finds its document");
        if reply.snapshot {
            self.seen.snapshots += 1;
        } else if reply.seq < self.daemon.doc.seq() {
            self.seen.resumes_with_deltas += 1;
        }
    }

    fn watch(&mut self, index: usize, run: RunId) {
        let client = &mut self.clients[index];
        client.wants.insert(run);
        client.screens.insert(run, None);
        let Some(conn) = client.conn else { return };
        if self.sync.subscribe_screen(conn, run) {
            self.host_watch_starts(run);
        }
    }

    fn connect(&mut self, index: usize) {
        if self.clients[index].conn.is_some() {
            return;
        }
        let conn = self.next_conn;
        self.next_conn += 1;
        let instance = self.instance;
        if conn > 3 {
            self.seen.reconnects += 1;
        }
        let client = &mut self.clients[index];
        client.conn = Some(conn);
        client.model.bind_instance(instance_bytes(instance));
        let live: BTreeSet<RunId> = self.runs.iter().copied().collect();
        client.wants.retain(|run| live.contains(run));
        let wants: Vec<RunId> = client.wants.iter().copied().collect();
        self.subscribe_document(index);
        for run in wants {
            self.watch(index, run);
        }
        self.pump(index);
    }

    fn disconnect(&mut self, index: usize) {
        let client = &mut self.clients[index];
        let Some(conn) = client.conn.take() else { return };
        client.queue.clear();
        client.queued = 0;
        client.screens.clear();
        for run in self.sync.client_left(conn) {
            self.host_watch.remove(&run);
        }
    }

    /// The client reads up to `frames` messages.
    fn drain(&mut self, index: usize, frames: usize) {
        for _ in 0..frames {
            let Some(message) = self.clients[index].queue.pop_front() else { break };
            self.clients[index].queued -= message.encoded_len();
            let body = message.body.expect("a body");
            self.receive(index, body);
        }
        self.pump(index);
    }

    fn receive(&mut self, index: usize, body: StreamBody) {
        let client = &mut self.clients[index];
        match body {
            StreamBody::SnapshotPage(page) => {
                client.model.push_page(page).expect("snapshot pages install");
            }
            StreamBody::Delta(delta) => {
                let delta = Delta::try_from(delta).expect("deltas decode");
                assert_eq!(client.model.apply(&delta), Ok(Applied::Applied), "deltas apply");
            }
            StreamBody::Screen(part) => {
                let part = ScreenUpdate::try_from(part).expect("screen updates decode");
                if !client.wants.contains(&part.run) {
                    return;
                }
                let slot = client.screens.entry(part.run).or_default();
                if part.reset {
                    *slot = Some(Screen::new(part.size));
                }
                let Some(screen) = slot else { return };
                screen.apply(&part).expect("screen updates apply");
                if part.more {
                    self.seen.multi_part_screen_updates += 1;
                } else {
                    self.seen.renders += 1;
                    let shown = &self.history[&part.run];
                    assert!(
                        shown.iter().rev().any(|s| s == &*screen),
                        "a client renders only what was shown"
                    );
                }
            }
            StreamBody::Unsubscribed(notice) => match notice.target {
                Some(pb::unsubscribed::Target::Document(_)) => {
                    assert_eq!(notice.reason, pb::UnsubscribedReason::Overrun as i32);
                    self.seen.overruns += 1;
                    client.model.on_unsubscribed();
                    self.subscribe_document(index);
                }
                Some(pb::unsubscribed::Target::ScreenRun(run)) => {
                    assert_eq!(notice.reason, pb::UnsubscribedReason::Finished as i32);
                    let run = RunId::from_bytes(&run).expect("a run ID");
                    self.seen.finished_runs += 1;
                    client.wants.remove(&run);
                    client.screens.remove(&run);
                }
                other => panic!("unexpected unsubscribed {other:?}"),
            },
            other => panic!("unexpected stream message {other:?}"),
        }
    }

    // --- operations ---

    fn step(&mut self, op: Op) {
        match op {
            Op::Doc(op) => {
                let deltas = self.daemon.step(op);
                self.publish(deltas);
            }
            Op::Screen { run, rows, title, cursor, pieces } => {
                let run = self.runs[run % self.runs.len()];
                let current = &self.truth[&run];
                let (cols, height) = (current.size().cols(), current.size().rows());
                let rows: BTreeMap<u16, ScreenRow> = rows
                    .into_iter()
                    .map(|(i, seed)| (i % height, row(format!("row {seed}"))))
                    .collect();
                let update = ScreenUpdate {
                    run,
                    reset: false,
                    size: current.size(),
                    alternate: false,
                    cursor: Cursor {
                        col: cursor.0 % cols,
                        row: cursor.1 % height,
                        visible: true,
                        ..Cursor::default()
                    },
                    modes: ScreenModes::default(),
                    title: title.map(|seed| format!("title {seed}")),
                    cwd: None,
                    rows: rows.into_iter().collect(),
                    more: false,
                };
                self.change_screen(run, &update, pieces);
            }
            Op::Resize { run, cols, rows, pieces } => {
                let run = self.runs[run % self.runs.len()];
                let current = &self.truth[&run];
                let mut update = current.reset_update(run);
                update.size = size(cols, rows);
                update.rows.retain(|(i, _)| *i < rows);
                update.cursor.col = update.cursor.col.min(cols - 1);
                update.cursor.row = update.cursor.row.min(rows - 1);
                self.change_screen(run, &update, pieces);
            }
            Op::HostDeliver(count) => self.deliver(usize::from(count)),
            Op::EndRun(index) => {
                let index = index % self.runs.len();
                let run = self.runs[index];
                let woken = self.sync.run_ended(run);
                self.host_watch.remove(&run);
                self.truth.remove(&run);
                self.runs[index] = self.new_run();
                self.pump_conns(&woken);
            }
            Op::Drain { client, frames } => self.drain(client, usize::from(frames)),
            Op::Disconnect(client) => self.disconnect(client),
            Op::Connect(client) => self.connect(client),
            Op::Watch { client, run } => {
                let run = self.runs[run % self.runs.len()];
                if !self.clients[client].wants.contains(&run) {
                    self.watch(client, run);
                    self.pump(client);
                }
            }
            Op::Unwatch { client, run } => {
                let run = self.runs[run % self.runs.len()];
                let state = &mut self.clients[client];
                if state.wants.remove(&run) {
                    state.screens.remove(&run);
                    if let Some(conn) = state.conn
                        && self.sync.unsubscribe_screen(conn, run)
                    {
                        self.host_watch.remove(&run);
                    }
                }
            }
            Op::DaemonRestart => {
                // A new daemon instance: no subscription and no sequence number survives, the
                // hosts send nothing until they are asked again, and what was on its way is lost.
                self.sync = SyncService::new(self.limits);
                self.instance += 1;
                self.seen.daemon_restarts += 1;
                self.pipe.clear();
                self.host_watch.clear();
                for client in &mut self.clients {
                    client.conn = None;
                    client.queue.clear();
                    client.queued = 0;
                    client.screens.clear();
                }
            }
        }
    }

    /// Delivers everything and lets every client catch up.
    fn settle(&mut self) {
        for _ in 0..100_000 {
            let mut progress = !self.pipe.is_empty();
            self.deliver(self.pipe.len());
            for index in 0..self.clients.len() {
                if self.clients[index].conn.is_none() {
                    self.connect(index);
                    progress = true;
                }
                self.pump(index);
                if !self.clients[index].queue.is_empty() {
                    let frames = self.clients[index].queue.len();
                    self.drain(index, frames);
                    progress = true;
                }
            }
            if !progress {
                return;
            }
        }
        panic!("the clients never caught up");
    }

    fn check_converged(&self) {
        for client in &self.clients {
            assert_eq!(client.model.state(), SyncState::Live);
            assert_eq!(client.model.document(), Some(&self.daemon.doc), "the same document");
            for run in &client.wants {
                assert!(self.host_watch.contains(run), "the host sends what a client watches");
                let screen = client.screens.get(run).and_then(Option::as_ref);
                assert_eq!(screen, self.truth.get(run), "the same screen");
                assert_eq!(self.sync.screen(*run), self.truth.get(run));
            }
        }
    }
}

/// Runs one case: every client connects, the operations happen, everything is delivered, and
/// every client must hold what the daemon holds.
fn run_case(limits: SyncLimits, ops: Vec<Op>) -> Seen {
    let mut world = World::new(limits);
    for index in 0..world.clients.len() {
        world.connect(index);
    }
    for op in ops {
        world.step(op);
    }
    world.settle();
    world.check_converged();
    world.seen
}

fn any_case() -> impl Strategy<Value = (SyncLimits, Vec<Op>)> {
    (any_limits(), proptest::collection::vec(any_op(), 1..160))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn clients_converge_to_the_daemons_document_and_screens(case in any_case()) {
        let (limits, ops) = case;
        run_case(limits, ops);
    }
}

/// The random cases reach every situation the property is about; otherwise it would hold
/// vacuously.
#[test]
fn the_random_cases_reach_every_situation() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let strategy = any_case();
    let mut seen = Seen::default();
    for _ in 0..256 {
        let (limits, ops) = strategy.new_tree(&mut runner).expect("a case").current();
        seen.add(run_case(limits, ops));
    }
    assert!(seen.snapshots > 0, "{seen:?}");
    assert!(seen.resumes_with_deltas > 0, "{seen:?}");
    assert!(seen.overruns > 0, "{seen:?}");
    assert!(seen.multi_part_screen_updates > 0, "{seen:?}");
    assert!(seen.renders > 0, "{seen:?}");
    assert!(seen.finished_runs > 0, "{seen:?}");
    assert!(seen.daemon_restarts > 0, "{seen:?}");
    assert!(seen.reconnects > 0, "{seen:?}");
}

/// A client that never reads holds nothing beyond its queue, however much changes.
#[test]
fn a_client_that_never_reads_stays_bounded() {
    let limits = SyncLimits { resume_bytes: 4_000, ..SyncLimits::default() };
    let mut world = World::new(limits);
    for index in 0..world.clients.len() {
        world.connect(index);
    }
    let run = world.runs[0];
    world.watch(0, run);
    for i in 0..600u32 {
        world.step(Op::Doc(DocOp::Submit));
        world.step(Op::Doc(DocOp::Start));
        world.step(Op::Doc(DocOp::Grow(7)));
        world.step(Op::Doc(DocOp::Finish(0)));
        let rows = vec![(u16::try_from(i % 24).unwrap_or(0), u8::try_from(i % 251).unwrap_or(0))];
        world.step(Op::Screen { run: 0, rows, title: None, cursor: (0, 0), pieces: 1 });
        world.deliver(world.pipe.len());
        // The fast clients read everything.
        world.drain(1, usize::MAX);
        world.drain(2, usize::MAX);
        let slow = &world.clients[0];
        assert!(slow.queued <= slow.room + 64 * 1024, "the slow client's queue is bounded");
    }
    assert!(world.sync.kept_delta_bytes(world.daemon.doc.id()) <= 4_000);
    world.settle();
    world.check_converged();
}
