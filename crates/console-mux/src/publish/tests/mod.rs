//! Tests of the publisher. The client-side document model of `console-render` is the oracle:
//! whatever the publisher sends, a `DocumentView` must accept, and it must end up with the
//! source's state.

mod client;
mod fake;

mod basics;
mod fetch;
mod hostile;
mod oracle;
mod scale;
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
use super::{DocumentSource, EngineSource, Outbound, Publisher, PublisherLimits, SubscriberId};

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
    /// The engine reported that verification was lost.
    lost: bool,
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
        }
    }

    fn document(&self) -> DocumentId {
        self.publisher.document()
    }

    fn publish(&mut self, events: &[EngineEvent]) {
        self.lost |= events.iter().any(|event| {
            matches!(event.kind, EventKind::VerificationLost { reason } if reason.withdraws_labels())
        });
        let mut source = EngineSource::new(&mut self.engine, &self.env);
        self.publisher.on_engine_events(&mut source, events, self.now, &mut self.out);
    }

    /// Feeds PTY output; the publisher hears of every engine call.
    fn feed(&mut self, bytes: impl AsRef<[u8]>) {
        let mut rest = bytes.as_ref();
        let (mut events, mut replies) = (Vec::new(), Vec::new());
        while !rest.is_empty() {
            let used = self.engine.feed(rest, self.now, &mut events, &mut replies);
            rest = &rest[used..];
            self.publish(&events);
            events.clear();
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let mut events = Vec::new();
        self.engine.resize(cols, rows, self.now, &mut events);
        self.publish(&events);
    }

    /// Lets engine time pass: an open synchronized update ends.
    fn engine_tick(&mut self) {
        let mut events = Vec::new();
        self.now = Timestamp(self.now.0 + 1_000);
        self.engine.tick(self.now, &mut events);
        self.publish(&events);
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
        let mut source = EngineSource::new(&mut self.engine, &self.env);
        self.publisher.on_blocks_removed(&mut source, &ids, self.now, &mut self.out);
        true
    }

    /// Runs publisher and clients until nothing is in flight and nothing is due. Stalled
    /// clients keep their queues.
    fn settle(&mut self, clients: &mut [&mut Client]) {
        let mut source = EngineSource::new(&mut self.engine, &self.env);
        settle(&mut self.publisher, &mut source, clients, &mut self.now, &mut self.out);
    }

    fn assert_converged(&mut self, client: &mut Client) {
        let mut source = EngineSource::new(&mut self.engine, &self.env);
        assert_converged(client, &mut source, self.lost);
        assert_visible_rows_loaded(client);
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
}

impl Stage {
    fn new(cols: u16, rows: u16, limits: PublisherLimits) -> Self {
        Self {
            source: FakeSource::new(cols, rows),
            publisher: Publisher::new(DocumentId::new(), limits),
            now: Timestamp(1_000),
            out: Vec::new(),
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
        }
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
