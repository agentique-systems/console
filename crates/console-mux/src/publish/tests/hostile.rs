//! Requests with arbitrary fields (spec §13.1, §13.2 "protocol validation"; required test 9
//! of WP M1-18): nothing panics, nothing is read or held in proportion to a claimed size,
//! and nothing the publisher sends is refused by the client model.

use console_domain::{BlockId, BlockKind};
use console_protocol::pb;
use console_protocol::pb::server_frame::Body;
use proptest::prelude::*;

use super::client::Client;
use super::{Outbound, PublisherLimits, Stage, SubscriberId};
use crate::publish::wire::{MAX_ROW_BYTES, ROW_RUN_BYTES};

/// Bytes for an id field: nothing, a block of the document, a well-formed id the document
/// does not hold, or garbage of any length.
#[derive(Debug, Clone)]
enum IdBytes {
    Empty,
    Block(usize),
    Unknown,
    Garbage(Vec<u8>),
}

fn id_bytes() -> impl Strategy<Value = IdBytes> {
    prop_oneof![
        1 => Just(IdBytes::Empty),
        4 => (0usize..64).prop_map(IdBytes::Block),
        1 => Just(IdBytes::Unknown),
        2 => proptest::collection::vec(any::<u8>(), 0..40).prop_map(IdBytes::Garbage),
    ]
}

fn any_u32() -> impl Strategy<Value = u32> {
    prop_oneof![Just(0u32), 1u32..200, Just(1_000), Just(1_001), Just(u32::MAX), any::<u32>()]
}

fn any_u64() -> impl Strategy<Value = u64> {
    prop_oneof![Just(0u64), 0u64..40, Just(u64::MAX), any::<u64>()]
}

#[derive(Debug, Clone)]
struct WindowSpec {
    first: IdBytes,
    last: IdBytes,
    follow_tail: bool,
    tail_blocks: u32,
    present: bool,
}

fn window() -> impl Strategy<Value = WindowSpec> {
    (id_bytes(), id_bytes(), any::<bool>(), any_u32(), any::<bool>()).prop_map(
        |(first, last, follow_tail, tail_blocks, present)| WindowSpec {
            first,
            last,
            follow_tail,
            tail_blocks,
            present,
        },
    )
}

#[derive(Debug, Clone)]
enum Step {
    Subscribe {
        who: u64,
        document: IdBytes,
        last_seq: u64,
        window: WindowSpec,
        cols: u32,
        force: bool,
    },
    SetWindow {
        who: u64,
        document: IdBytes,
        window: WindowSpec,
        cols: u32,
    },
    Fetch {
        who: u64,
        document: IdBytes,
        block: IdBytes,
        first_row: u64,
        max_rows: u32,
        cols: u32,
    },
    Unsubscribe(u64),
    Backlog {
        who: u64,
        bytes: usize,
    },
    /// The session goes on.
    Output(u8),
    NextBlock,
    Tick(u16),
}

fn step() -> impl Strategy<Value = Step> {
    let who = 0u64..6;
    prop_oneof![
        3 => (who.clone(), id_bytes(), any_u64(), window(), any_u32(), any::<bool>()).prop_map(
            |(who, document, last_seq, window, cols, force)| Step::Subscribe {
                who, document, last_seq, window, cols, force,
            }
        ),
        3 => (who.clone(), id_bytes(), window(), any_u32())
            .prop_map(|(who, document, window, cols)| Step::SetWindow { who, document, window, cols }),
        5 => (who.clone(), id_bytes(), id_bytes(), any_u64(), any_u32(), any_u32()).prop_map(
            |(who, document, block, first_row, max_rows, cols)| Step::Fetch {
                who, document, block, first_row, max_rows, cols,
            }
        ),
        1 => who.clone().prop_map(Step::Unsubscribe),
        1 => (who, prop_oneof![Just(0usize), Just(usize::MAX), any::<usize>()])
            .prop_map(|(who, bytes)| Step::Backlog { who, bytes }),
        3 => (1u8..5).prop_map(Step::Output),
        1 => Just(Step::NextBlock),
        2 => (0u16..300).prop_map(Step::Tick),
    ]
}

struct World {
    stage: Stage,
    blocks: Vec<BlockId>,
    active: BlockId,
}

impl World {
    fn bytes(&self, spec: &IdBytes, document: bool) -> Vec<u8> {
        match spec {
            IdBytes::Empty => Vec::new(),
            // For a document id, "a block" stands for the right id.
            IdBytes::Block(_) if document => self.stage.document().to_bytes().to_vec(),
            IdBytes::Block(at) => self.blocks[at % self.blocks.len()].to_bytes().to_vec(),
            IdBytes::Unknown => BlockId::new().to_bytes().to_vec(),
            IdBytes::Garbage(bytes) => bytes.clone(),
        }
    }

    fn window(&self, spec: &WindowSpec) -> Option<pb::ViewportWindow> {
        spec.present.then(|| pb::ViewportWindow {
            first_block: self.bytes(&spec.first, false),
            last_block: self.bytes(&spec.last, false),
            follow_tail: spec.follow_tail,
            tail_blocks: spec.tail_blocks,
        })
    }
}

/// Checks a message for a subscriber that has no view: sizes within the limits.
fn check_bounds(message: &Outbound, limits: &PublisherLimits) {
    let row_ok = |row: &pb::Row| row.text.len() + row.runs.len() * ROW_RUN_BYTES <= MAX_ROW_BYTES;
    match message.body() {
        Body::BlockRows(rows) => {
            assert!(rows.rows.len() <= limits.max_fetch_rows as usize);
            assert!(
                rows.first_row.saturating_add(rows.rows.len() as u64) <= rows.row_count
                    || rows.rows.is_empty()
            );
            assert!(rows.rows.iter().all(row_ok));
        }
        Body::DocumentSubscribe(page) => {
            assert!(page.blocks.len() <= limits.snapshot_page_blocks as usize);
        }
        Body::DocumentDelta(delta) => {
            let rows: usize = delta
                .ops
                .iter()
                .map(|op| match &op.op {
                    Some(pb::document_op::Op::Rows(rows)) => rows.rows.len(),
                    Some(pb::document_op::Op::AltScreen(alt)) => alt.changed_rows.len(),
                    _ => 0,
                })
                .sum();
            assert!(rows <= limits.max_rows_per_delta as usize);
        }
        _ => {}
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(300), ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_requests_never_panic_and_never_cost_or_send_more_than_the_limits(
        steps in proptest::collection::vec(step(), 1..80),
    ) {
        let limits = PublisherLimits {
            max_subscribers: 7,
            max_fetch_rows: 16,
            max_rows_per_delta: 16,
            max_deferred_fetches: 3,
            max_window_blocks: 6,
            snapshot_page_blocks: 4,
            delta_log_len: 16,
            ..PublisherLimits::default()
        };
        let mut stage = Stage::new(40, 8, limits);
        let mut blocks = Vec::new();
        for n in 0..12 {
            let lines: Vec<String> = (0..=n).map(|line| format!("block {n} line {line} {}", "x".repeat(n * 9))).collect();
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            blocks.push(stage.source.seed(BlockKind::GenericOutput, &lines, true));
        }
        let active = stage.source.open(BlockKind::GenericOutput, None);
        blocks.push(active);
        stage.publish();
        let mut world = World { stage, blocks, active };

        // A well-behaved client beside the hostile ones: it is the oracle for what the
        // publisher sends to someone who follows the protocol.
        let mut honest = Client::new(100, world.stage.document(), 30);
        {
            let stage = &mut world.stage;
            honest.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
        }
        // Views for hostile subscribers that were answered with a snapshot: whatever they
        // asked for, what they are sent must be applicable.
        let mut views: Vec<Client> = Vec::new();

        for step in steps {
            let stage = &mut world.stage;
            let rows_read = stage.source.rows_read.get();
            match &step {
                Step::Subscribe { who, document, last_seq, window, cols, force } => {
                    let request = pb::DocumentSubscribeRequest {
                        document_id: world.bytes(document, true),
                        last_seq: *last_seq,
                        window: world.window(window),
                        cols: *cols,
                        force_snapshot: *force,
                    };
                    let stage = &mut world.stage;
                    let id = SubscriberId(*who);
                    let result = stage.publisher.subscribe(&mut stage.source, id, 1, &request, stage.now, &mut stage.out);
                    views.retain(|view| view.id != id);
                    let snapshot = stage.out.iter().any(|message| {
                        message.subscriber() == id
                            && matches!(message.body(), Body::DocumentSubscribe(page) if page.snapshot && page.page == 0)
                    });
                    if result.is_ok() && snapshot {
                        views.push(Client::new(*who, stage.document(), *cols));
                    }
                }
                Step::SetWindow { who, document, window, cols } => {
                    let request = pb::DocumentSetWindowRequest {
                        document_id: world.bytes(document, true),
                        window: world.window(window),
                        cols: *cols,
                    };
                    let stage = &mut world.stage;
                    let id = SubscriberId(*who);
                    let result = stage.publisher.set_window(&mut stage.source, id, 2, &request, stage.now, &mut stage.out);
                    if result.is_ok() {
                        // Its view has to know its width, as a real client does.
                        for view in views.iter_mut().filter(|view| view.id == id) {
                            view.set_cols(*cols);
                        }
                    }
                }
                Step::Fetch { who, document, block, first_row, max_rows, cols } => {
                    let request = pb::BlockRowsRequest {
                        document_id: world.bytes(document, true),
                        block_id: world.bytes(block, false),
                        first_row: *first_row,
                        max_rows: *max_rows,
                        cols: *cols,
                    };
                    let stage = &mut world.stage;
                    let _ = stage.publisher.fetch_rows(&mut stage.source, SubscriberId(*who), 3, &request, stage.now, &mut stage.out);
                    let read = stage.source.rows_read.get() - rows_read;
                    prop_assert!(read <= 16, "{} rows read for one request", read);
                }
                Step::Unsubscribe(who) => {
                    stage.publisher.unsubscribe(SubscriberId(*who));
                    views.retain(|view| view.id != SubscriberId(*who));
                }
                Step::Backlog { who, bytes } => stage.publisher.set_backlog(SubscriberId(*who), *bytes),
                Step::Output(lines) => {
                    let lines: Vec<String> = (0..*lines).map(|n| format!("output {n}")).collect();
                    stage.source.print(world.active, &lines.iter().map(String::as_str).collect::<Vec<_>>());
                    stage.publish();
                }
                Step::NextBlock => {
                    stage.source.close(world.active);
                    world.active = stage.source.open(BlockKind::GenericOutput, None);
                    world.blocks.push(world.active);
                    stage.publish();
                }
                Step::Tick(ms) => {
                    stage.now = console_domain::Timestamp(stage.now.0 + u64::from(*ms));
                    stage.publisher.tick(&mut stage.source, stage.now, &mut stage.out);
                }
            }
            let stage = &mut world.stage;
            for message in &stage.out {
                check_bounds(message, &limits);
            }
            // The views apply what is theirs, in order.
            for view in &mut views {
                let id = view.id;
                let (mine, rest): (Vec<_>, Vec<_>) = stage.out.drain(..).partition(|m| m.subscriber() == id);
                stage.out = rest;
                for message in mine {
                    // Replies to requests the view did not make are not for it to judge.
                    if matches!(message, Outbound::Reply { request_id: 2 | 3, .. }) {
                        continue;
                    }
                    view.queue.push_back(message);
                }
                while !view.queue.is_empty() {
                    let before = view.queue.len();
                    view.deliver(&mut stage.publisher, usize::MAX);
                    prop_assert!(view.queue.len() < before);
                }
            }
            honest.take(&mut stage.publisher, &mut stage.out);
            honest.deliver(&mut stage.publisher, usize::MAX);
            honest.frame(&mut stage.publisher, &mut stage.source, stage.now, &mut stage.out);
            stage.out.clear();
            let memory = stage.publisher.memory();
            prop_assert!(memory.subscribers <= 7);
            prop_assert!(memory.largest_subscriber_bytes <= 32 * 1024, "{:?}", memory);
            prop_assert!(memory.log_entries <= 16);
        }

        // The honest client was never disturbed and holds the document.
        let stage = &mut world.stage;
        for who in 0..6 {
            stage.publisher.unsubscribe(SubscriberId(who));
        }
        stage.settle(&mut [&mut honest]);
        stage.assert_converged(&mut honest);
    }
}
