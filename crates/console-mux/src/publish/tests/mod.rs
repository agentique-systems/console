//! Tests of the publisher. The client-side document model of `console-render` is the oracle:
//! whatever the publisher sends, a `DocumentView` must accept, and it must end up with the
//! source's state.

mod client;
mod fake;

mod basics;
mod fetch;
mod hostile;
mod oracle;
mod pacing;
mod progress;
mod scale;
mod seam;
mod slow;
mod subscribe;
mod trust;

use console_blocks::BlockHistory;
use console_blocks::engine::{
    EngineConfig, EngineEvent, EventKind, SessionEngine, Verification, VerificationLoss,
    VerifiedEvent, VerifiedMarker,
};
use console_domain::{BlockId, DocumentId, ExecEnv, ResourceId, Timestamp};
use console_protocol::pb;
use console_protocol::pb::document_op::Op;
use console_protocol::pb::server_frame::Body;
use console_terminal::AlacrittyScreen;

use self::client::{Client, assert_converged, assert_visible_rows_loaded};
use self::fake::FakeSource;
use super::{
    AccessSource, DocumentSource, EngineSource, Outbound, Publisher, PublisherLimits, SubscriberId,
};

type Engine = SessionEngine<AlacrittyScreen, BlockHistory>;

/// Number of cases of a property: `default`, times `PUBLISH_TEST_SCALE` when that is set, for
/// a longer search than the gate runs.
fn cases(default: u32) -> u32 {
    let scale = std::env::var("PUBLISH_TEST_SCALE").ok().and_then(|scale| scale.parse().ok());
    default.saturating_mul(scale.unwrap_or(1))
}

const NONCE: &str = "5ec2e7";

/// A verified marker (OSC 7711 with the session's nonce). The verb `!` makes the scripted
/// verifier give up on the session.
fn v(body: &str) -> String {
    format!("\x1b]7711;{NONCE};{body}\x1b\\")
}

/// An open-channel marker (OSC 133).
fn o(body: &str) -> String {
    format!("\x1b]133;{body}\x07")
}

/// A stand-in for the verifier of `console-shell`: `<nonce>;<verb>[;arg]`.
fn verifier(payload: &str) -> Verification {
    let mut fields = payload.split(';');
    if fields.next() != Some(NONCE) {
        return Verification::Rejected;
    }
    let event = match (fields.next(), fields.next()) {
        (Some("!"), Some("revoked")) => return Verification::Poisoned(VerificationLoss::Revoked),
        (Some("!"), Some("invalid")) => {
            return Verification::Poisoned(VerificationLoss::InvalidHello);
        }
        (Some("!"), _) => return Verification::Poisoned(VerificationLoss::ConflictingHello),
        (Some("P"), _) => VerifiedEvent::PromptStart,
        (Some("I"), _) => VerifiedEvent::InputStart { prompt_level: false },
        (Some("X"), text) => VerifiedEvent::OutputStart {
            command: text.map(|text| console_blocks::engine::CommandText {
                text: text.to_owned(),
                truncated: false,
            }),
        },
        (Some("E"), code) => VerifiedEvent::CommandEnd { exit: code.and_then(|c| c.parse().ok()) },
        (Some("W"), Some(path)) => VerifiedEvent::Cwd(path.to_owned()),
        _ => VerifiedEvent::Other,
    };
    Verification::Verified(VerifiedMarker { aid: None, event })
}

/// A real session engine and its publisher, driven the way the session worker drives them.
struct Rig {
    engine: Engine,
    env: ExecEnv,
    publisher: Publisher,
    now: Timestamp,
    out: Vec<Outbound>,
    /// The engine reported that verification was lost for a reason that withdraws labels.
    lost: bool,
    /// As the session runtime does: the publisher is not called after an engine call that
    /// produced no event.
    skip_empty: bool,
    /// The publisher reads through the runtime's `EngineAccess` instead of the engine.
    through_access: bool,
    /// Every engine call is checked against what the publisher assumes of a call without
    /// events ([`Rig::engine_call`]). The check reads the whole document twice per call: a
    /// test that builds a long history turns it off for that part.
    check_quiet_calls: bool,
    /// Engine calls without an event that the check has seen.
    quiet_calls: u64,
}

impl Rig {
    fn new(cols: u16, rows: u16, limits: PublisherLimits) -> Self {
        let document = DocumentId::new();
        let config = EngineConfig { cols, rows, ..EngineConfig::default() };
        let engine =
            Engine::new(ResourceId::new(), document, config, Box::new(verifier), BlockId::new)
                .expect("a screen");
        Self {
            engine,
            env: ExecEnv::Host,
            publisher: Publisher::new(document, limits),
            now: Timestamp(1_000),
            out: Vec::new(),
            lost: false,
            skip_empty: false,
            through_access: false,
            check_quiet_calls: true,
            quiet_calls: 0,
        }
    }

    fn document(&self) -> DocumentId {
        self.publisher.document()
    }

    /// Runs `f` with the publisher and its source, as one call of the worker.
    fn with<R>(
        &mut self,
        f: impl FnOnce(&mut Publisher, &mut dyn DocumentSource, &mut Timestamp, &mut Vec<Outbound>) -> R,
    ) -> R {
        if self.through_access {
            let mut source = AccessSource::new(&mut self.engine, &self.env);
            f(&mut self.publisher, &mut source, &mut self.now, &mut self.out)
        } else {
            let mut source = EngineSource::new(&mut self.engine, &self.env);
            f(&mut self.publisher, &mut source, &mut self.now, &mut self.out)
        }
    }

    fn publish(&mut self, events: &[EngineEvent]) {
        self.lost |= events.iter().any(|event| {
            matches!(event.kind, EventKind::VerificationLost { reason } if reason.withdraws_labels())
        });
        if self.skip_empty && events.is_empty() {
            return;
        }
        self.with(|publisher, source, now, out| {
            publisher.on_engine_events(source, events, *now, out);
        });
    }

    /// Everything the publisher keeps or has announced of what it reads from the engine,
    /// and whether a synchronized update is open: the block list, every block's metadata
    /// and row count, the rows of the blocks that are open, the cursor, and the alt screen.
    /// (The PTY's size is read anew by every call and kept by none: a resize of a session
    /// without rows reports no event, and needs none.)
    fn reads(&mut self) -> (bool, String) {
        use std::fmt::Write as _;
        let mut source = EngineSource::new(&mut self.engine, &self.env);
        let (cols, _) = source.pty_size();
        let mut all = format!("{:?} {:?}", source.cursor(), source.alt_screen());
        for position in 0..source.block_count() {
            let Some(id) = source.block_id_at(position) else { break };
            let open = source.block_lifecycle(id).is_some_and(|lifecycle| !lifecycle.is_closed());
            // An open block is laid out at the PTY's width; a closed one at a subscriber's,
            // whatever the PTY's is.
            let count = source.row_count(id, if open { cols } else { 40 });
            let _ = write!(all, "\n{:?} {count:?}", source.block(id));
            if open {
                let _ = write!(all, " {:?}", source.rows(id, cols, 0, u32::MAX));
            }
        }
        (source.synchronized_update(), all)
    }

    /// One call of the engine, published as the worker publishes it.
    ///
    /// It also holds the engine to what the publisher assumes of it (module documentation,
    /// "What the publisher assumes of the engine"): a call that reports no event has changed
    /// nothing the publisher reads, unless a synchronized update is open.
    fn engine_call<R>(&mut self, call: impl FnOnce(&mut Engine, &mut Vec<EngineEvent>) -> R) -> R {
        let before = self.check_quiet_calls.then(|| self.reads());
        let mut events = Vec::new();
        let result = call(&mut self.engine, &mut events);
        if let Some(before) = before.filter(|_| events.is_empty()) {
            self.quiet_calls += 1;
            let after = self.reads();
            assert!(
                before.0 || after.0 || before.1 == after.1,
                "an engine call without an event changed what the publisher reads:\n{}\n{}",
                before.1,
                after.1
            );
        }
        self.publish(&events);
        result
    }

    /// Feeds PTY output; the publisher hears of every engine call.
    fn feed(&mut self, bytes: impl AsRef<[u8]>) {
        let mut rest = bytes.as_ref();
        let now = self.now;
        while !rest.is_empty() {
            let used =
                self.engine_call(|engine, events| engine.feed(rest, now, events, &mut Vec::new()));
            rest = &rest[used..];
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let now = self.now;
        self.engine_call(|engine, events| engine.resize(cols, rows, now, events));
    }

    /// Lets engine time pass: an open synchronized update ends.
    fn engine_tick(&mut self) {
        self.now = Timestamp(self.now.0 + 1_000);
        let now = self.now;
        self.engine_call(|engine, events| engine.tick(now, events));
    }

    /// Removes the first closed top-level block, as a retention policy would.
    fn evict_first(&mut self) -> bool {
        let block = self
            .engine
            .document()
            .blocks()
            .find(|entry| entry.envelope.lifecycle.is_closed() && entry.envelope.parent.is_none())
            .map(|entry| entry.envelope.id);
        let Some(block) = block else { return false };
        let Ok(removed) = self.engine.evict(block) else { return false };
        let ids: Vec<BlockId> = removed.iter().map(|entry| entry.envelope.id).collect();
        self.with(|publisher, source, now, out| {
            publisher.on_blocks_removed(source, &ids, *now, out);
        });
        true
    }

    /// Runs publisher and clients until nothing is in flight and nothing is due. Stalled
    /// clients keep their queues.
    fn settle(&mut self, clients: &mut [&mut Client]) {
        self.with(|publisher, source, now, out| settle(publisher, source, clients, now, out));
    }

    fn assert_converged(&mut self, client: &mut Client) {
        let lost = self.lost;
        self.with(|_, source, _, _| assert_converged(client, source, lost));
        assert_visible_rows_loaded(client);
    }
}

/// What a property needs of a publisher and its source, scripted ([`Stage`]) or real
/// ([`Rig`]), so that it runs against both.
trait Bed {
    fn document(&self) -> DocumentId;
    /// Runs `f` with the publisher, its source, the time, and the messages not yet routed.
    fn with<R>(
        &mut self,
        f: impl FnOnce(&mut Publisher, &mut dyn DocumentSource, &mut Timestamp, &mut Vec<Outbound>) -> R,
    ) -> R;
    /// `lines` lines of output to the block that is open, published as one engine call.
    fn output(&mut self, lines: usize);
    /// The open block closes and another opens.
    fn next_block(&mut self);
    /// The PTY is resized.
    fn resize_pty(&mut self, cols: u16);
    /// A synchronized update starts or ends.
    fn synchronize(&mut self, on: bool);
    /// The blocks of the document, in order.
    fn blocks(&mut self) -> Vec<BlockId>;
    /// Rows the source has handed out so far, where it counts them.
    fn rows_read(&self) -> u64 {
        0
    }
    fn check(&mut self, client: &mut Client);
}

impl Bed for Rig {
    fn document(&self) -> DocumentId {
        Rig::document(self)
    }

    fn with<R>(
        &mut self,
        f: impl FnOnce(&mut Publisher, &mut dyn DocumentSource, &mut Timestamp, &mut Vec<Outbound>) -> R,
    ) -> R {
        Rig::with(self, f)
    }

    fn output(&mut self, lines: usize) {
        self.feed("a line of real output\r\n".repeat(lines));
    }

    fn next_block(&mut self) {
        self.feed([o("D;0"), o("A"), "$ ".into(), o("B"), "next\r\n".into(), o("C")].concat());
    }

    fn resize_pty(&mut self, cols: u16) {
        self.resize(cols, 6);
    }

    fn synchronize(&mut self, on: bool) {
        self.feed(if on { "\x1b[?2026h" } else { "\x1b[?2026l" });
    }

    fn blocks(&mut self) -> Vec<BlockId> {
        self.engine.document().blocks().map(|entry| entry.envelope.id).collect()
    }

    fn check(&mut self, client: &mut Client) {
        // A synchronized update that is still open ends.
        self.engine_tick();
        self.settle(&mut [&mut *client]);
        self.assert_converged(client);
    }
}

/// Runs the publisher and the clients until no message is queued for a client that drains,
/// no client asks for anything, and the publisher has nothing due.
fn settle(
    publisher: &mut Publisher,
    source: &mut dyn DocumentSource,
    clients: &mut [&mut Client],
    now: &mut Timestamp,
    out: &mut Vec<Outbound>,
) {
    for round in 0.. {
        assert!(round < 100_000, "publisher and clients did not settle");
        let mut busy = false;
        for client in clients.iter_mut() {
            client.take(publisher, out);
            if !client.stalled {
                busy |= client.deliver(publisher, usize::MAX) > 0;
                busy |= client.frame(publisher, source, *now, out) > 0;
            }
        }
        if let Some(due) = publisher.next_deadline() {
            *now = Timestamp(now.0.max(due.0));
            publisher.tick(source, *now, out);
            busy = true;
        }
        for client in clients.iter_mut() {
            client.take(publisher, out);
        }
        if !busy {
            break;
        }
    }
    // Messages for subscribers that are gone.
    out.clear();
}

/// A scripted source with its publisher.
struct Stage {
    source: FakeSource,
    publisher: Publisher,
    now: Timestamp,
    out: Vec<Outbound>,
    /// Row hints the engine would hold back during a synchronized update.
    held: Vec<EngineEvent>,
}

impl Stage {
    fn new(cols: u16, rows: u16, limits: PublisherLimits) -> Self {
        Self {
            source: FakeSource::new(cols, rows),
            publisher: Publisher::new(DocumentId::new(), limits),
            now: Timestamp(1_000),
            out: Vec::new(),
            held: Vec::new(),
        }
    }

    fn document(&self) -> DocumentId {
        self.publisher.document()
    }

    /// Publishes what the source did since the last call, as one engine call.
    fn publish(&mut self) {
        let events = self.source.take();
        self.publisher.on_engine_events(&mut self.source, &events, self.now, &mut self.out);
    }

    fn settle(&mut self, clients: &mut [&mut Client]) {
        settle(&mut self.publisher, &mut self.source, clients, &mut self.now, &mut self.out);
    }

    /// Publishes, then runs everything to rest.
    fn run(&mut self, clients: &mut [&mut Client]) {
        self.publish();
        self.settle(clients);
    }

    fn assert_converged(&mut self, client: &mut Client) {
        assert_converged(client, &mut self.source, false);
        assert_visible_rows_loaded(client);
    }

    fn subscribe_request(
        &self,
        last_seq: u64,
        cols: u32,
        tail: u32,
    ) -> pb::DocumentSubscribeRequest {
        pb::DocumentSubscribeRequest {
            document_id: self.document().to_bytes().to_vec(),
            last_seq,
            window: Some(pb::ViewportWindow {
                follow_tail: true,
                tail_blocks: tail,
                ..Default::default()
            }),
            cols,
            force_snapshot: false,
            layout_cols: 0,
        }
    }

    /// Publishes what the source did, as the engine reports it: during a synchronized update
    /// the row hints are held back until it ends.
    fn publish_as_engine(&mut self) {
        let events = self.source.take();
        let events = if self.source.sync {
            let (rows, other): (Vec<_>, Vec<_>) = events
                .into_iter()
                .partition(|event| matches!(event.kind, EventKind::RowsChanged { .. }));
            self.held.extend(rows);
            other
        } else {
            let mut all = std::mem::take(&mut self.held);
            all.extend(events);
            all
        };
        self.publisher.on_engine_events(&mut self.source, &events, self.now, &mut self.out);
    }

    /// The block that takes output: the newest one, opened if it is closed.
    fn open_block(&mut self) -> BlockId {
        match self.source.blocks.last() {
            Some(block) if !block.facts.lifecycle.is_closed() => block.facts.id,
            _ => self.source.open(console_domain::BlockKind::GenericOutput, None),
        }
    }
}

impl Bed for Stage {
    fn document(&self) -> DocumentId {
        Stage::document(self)
    }

    fn with<R>(
        &mut self,
        f: impl FnOnce(&mut Publisher, &mut dyn DocumentSource, &mut Timestamp, &mut Vec<Outbound>) -> R,
    ) -> R {
        f(&mut self.publisher, &mut self.source, &mut self.now, &mut self.out)
    }

    fn output(&mut self, lines: usize) {
        let block = self.open_block();
        let lines: Vec<String> = (0..lines).map(|n| format!("scripted output {n}")).collect();
        self.source.print(block, &lines.iter().map(String::as_str).collect::<Vec<_>>());
        self.publish_as_engine();
    }

    fn next_block(&mut self) {
        let block = self.open_block();
        // A block that closes during a synchronized update reports its rows first.
        let mut events = std::mem::take(&mut self.held);
        events.extend(self.source.take());
        self.publisher.on_engine_events(&mut self.source, &events, self.now, &mut self.out);
        self.source.close(block);
        self.source.open(console_domain::BlockKind::GenericOutput, None);
        self.publish_as_engine();
    }

    fn resize_pty(&mut self, cols: u16) {
        self.source.resize(cols, 8);
        self.publish_as_engine();
    }

    fn synchronize(&mut self, on: bool) {
        self.source.sync = on;
        self.publish_as_engine();
    }

    fn blocks(&mut self) -> Vec<BlockId> {
        self.source.ids()
    }

    fn rows_read(&self) -> u64 {
        self.source.rows_read.get()
    }

    fn check(&mut self, client: &mut Client) {
        self.synchronize(false);
        self.settle(&mut [&mut *client]);
        self.assert_converged(client);
    }
}

/// The deltas among `out` for `subscriber`, in order.
fn deltas_for(out: &[Outbound], subscriber: SubscriberId) -> Vec<&pb::DocumentDelta> {
    out.iter()
        .filter(|message| message.subscriber() == subscriber)
        .filter_map(|message| match message.body() {
            Body::DocumentDelta(delta) => Some(delta),
            _ => None,
        })
        .collect()
}

/// The subscribe responses among `out` for `subscriber`, in order.
fn pages_for(out: &[Outbound], subscriber: SubscriberId) -> Vec<&pb::DocumentSubscribeResponse> {
    out.iter()
        .filter(|message| message.subscriber() == subscriber)
        .filter_map(|message| match message.body() {
            Body::DocumentSubscribe(page) => Some(page),
            _ => None,
        })
        .collect()
}

fn ops(delta: &pb::DocumentDelta) -> Vec<&Op> {
    delta.ops.iter().filter_map(|op| op.op.as_ref()).collect()
}

/// A short name for an op, for assertions on what a delta holds.
fn op_name(op: &Op) -> &'static str {
    match op {
        Op::BlockOpened(_) => "opened",
        Op::BlockChanged(_) => "changed",
        Op::BlockRemoved(_) => "removed",
        Op::Rows(_) => "rows",
        Op::AltScreen(_) => "alt",
        Op::ScrollBlockToTop(_) => "scroll",
        Op::VerificationLost(_) => "lost",
    }
}

fn op_names(deltas: &[pb::DocumentDelta]) -> Vec<&'static str> {
    deltas.iter().flat_map(|delta| ops(delta).into_iter().map(op_name)).collect()
}
