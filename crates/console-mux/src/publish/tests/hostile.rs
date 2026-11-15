//! Requests with arbitrary fields (spec §13.1, §13.2 "protocol validation"; required test 9
//! of WP M1-18): nothing panics, nothing is read or held in proportion to a claimed size,
//! and nothing the publisher sends is refused by the client model. Against the scripted
//! source and against the real engine.

use std::collections::HashSet;

use console_domain::{BlockId, BlockKind, Timestamp};
use console_protocol::pb;
use console_protocol::pb::server_frame::Body;
use proptest::prelude::*;

use super::client::Client;
use super::{Bed, Outbound, PublisherLimits, Rig, Stage, SubscriberId, o};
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
        layout_cols: u32,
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
        3 => (who.clone(), id_bytes(), any_u64(), window(), any_u32(), any_u32(), any::<bool>())
            .prop_map(|(who, document, last_seq, window, cols, layout_cols, force)| {
                Step::Subscribe { who, document, last_seq, window, cols, layout_cols, force }
            }),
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

fn limits() -> PublisherLimits {
    PublisherLimits {
        max_subscribers: 7,
        max_fetch_rows: 16,
        max_rows_per_delta: 16,
        max_deferred_fetches: 3,
        max_window_blocks: 6,
        snapshot_page_blocks: 4,
        delta_log_len: 16,
        ..PublisherLimits::default()
    }
}

fn bytes(document: &[u8], blocks: &[BlockId], spec: &IdBytes, for_document: bool) -> Vec<u8> {
    match spec {
        IdBytes::Empty => Vec::new(),
        // For a document id, "a block" stands for the right id.
        IdBytes::Block(_) if for_document => document.to_vec(),
        IdBytes::Block(_) if blocks.is_empty() => Vec::new(),
        IdBytes::Block(at) => blocks[at % blocks.len()].to_bytes().to_vec(),
        IdBytes::Unknown => BlockId::new().to_bytes().to_vec(),
        IdBytes::Garbage(bytes) => bytes.clone(),
    }
}

fn viewport(document: &[u8], blocks: &[BlockId], spec: &WindowSpec) -> Option<pb::ViewportWindow> {
    spec.present.then(|| pb::ViewportWindow {
        first_block: bytes(document, blocks, &spec.first, false),
        last_block: bytes(document, blocks, &spec.last, false),
        follow_tail: spec.follow_tail,
        tail_blocks: spec.tail_blocks,
    })
}

/// Ids of the row requests start here; a subscribe request has id 1, a window request 2.
const FIRST_FETCH_ID: u64 = 1_000;

/// Ticks within which every accepted row request is answered once its connection drains:
/// the pages of a snapshot of this test's documents (a few blocks, four per page, four pages
/// per tick), the deltas of the whole log (16, of 64 per tick), one debounce interval, and
/// the same again for each subscriber that had to wait for a place among the held snapshots.
const ANSWER_TICKS: usize = 16;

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
        Body::DocumentSetWindow(response) => {
            // The window and the width in effect, after clamping (contract C-1.4).
            assert!((1..=1_000).contains(&response.cols), "{response:?}");
            let window = response.window.as_ref().expect("the window in effect");
            assert!(window.tail_blocks <= limits.max_window_blocks);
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

/// Runs `steps` against `bed`, with a well-behaved client beside the hostile subscribers.
fn abuse<B: Bed>(bed: &mut B, steps: Vec<Step>) -> Result<(), TestCaseError> {
    let limits = limits();
    let document = bed.document().to_bytes().to_vec();
    // A well-behaved client beside the hostile ones: it is the oracle for what the
    // publisher sends to someone who follows the protocol.
    let mut honest = Client::new(100, bed.document(), 30);
    bed.with(|publisher, source, now, out| {
        honest.frame(publisher, source, *now, out);
    });
    // Views for hostile subscribers that were answered with a snapshot: whatever they asked
    // for, what they are sent must be applicable.
    let mut views: Vec<Client> = Vec::new();
    // Row requests the publisher accepted and has not answered yet. Each has an id of its
    // own, so that its answer can be told from any other.
    let mut waiting: HashSet<(SubscriberId, u64)> = HashSet::new();
    let mut next_fetch = FIRST_FETCH_ID;
    let answered = |out: &[Outbound], waiting: &mut HashSet<(SubscriberId, u64)>| {
        for message in out {
            if let Outbound::Reply { subscriber, request_id, body } = message
                && matches!(body, Body::BlockRows(_) | Body::Error(_))
                && *request_id >= FIRST_FETCH_ID
            {
                // Exactly one answer for each request.
                assert!(waiting.remove(&(*subscriber, *request_id)), "a second answer");
            }
        }
    };

    for step in steps {
        let blocks = bed.blocks();
        match &step {
            Step::Subscribe { who, document: id, last_seq, window, cols, layout_cols, force } => {
                let request = pb::DocumentSubscribeRequest {
                    document_id: bytes(&document, &blocks, id, true),
                    last_seq: *last_seq,
                    window: viewport(&document, &blocks, window),
                    cols: *cols,
                    force_snapshot: *force,
                    layout_cols: *layout_cols,
                };
                let id = SubscriberId(*who);
                let (result, snapshot) = bed.with(|publisher, source, now, out| {
                    let result = publisher.subscribe(source, id, 1, &request, *now, out);
                    let snapshot = out.iter().any(|message| {
                        message.subscriber() == id
                            && matches!(message.body(), Body::DocumentSubscribe(page) if page.snapshot && page.page == 0)
                    });
                    (result, snapshot)
                });
                views.retain(|view| view.id != id);
                if result.is_ok() && snapshot {
                    views.push(Client::new(*who, bed.document(), *cols));
                }
            }
            Step::SetWindow { who, document: id, window, cols } => {
                let request = pb::DocumentSetWindowRequest {
                    document_id: bytes(&document, &blocks, id, true),
                    window: viewport(&document, &blocks, window),
                    cols: *cols,
                };
                let id = SubscriberId(*who);
                let result = bed.with(|publisher, source, now, out| {
                    publisher.set_window(source, id, 2, &request, *now, out)
                });
                if result.is_ok() {
                    // Its view has to know its width, as a real client does.
                    for view in views.iter_mut().filter(|view| view.id == id) {
                        view.set_cols(*cols);
                    }
                }
            }
            Step::Fetch { who, document: id, block, first_row, max_rows, cols } => {
                let request = pb::BlockRowsRequest {
                    document_id: bytes(&document, &blocks, id, true),
                    block_id: bytes(&document, &blocks, block, false),
                    first_row: *first_row,
                    max_rows: *max_rows,
                    cols: *cols,
                };
                let before = bed.rows_read();
                next_fetch += 1;
                let (who, id) = (SubscriberId(*who), next_fetch);
                let accepted = bed.with(|publisher, source, now, out| {
                    publisher.fetch_rows(source, who, id, &request, *now, out).is_ok()
                });
                if accepted {
                    waiting.insert((who, id));
                }
                let read = bed.rows_read() - before;
                prop_assert!(read <= 16, "{} rows read for one request", read);
            }
            Step::Unsubscribe(who) => {
                bed.with(|publisher, _, _, out| publisher.unsubscribe(SubscriberId(*who), out));
                views.retain(|view| view.id != SubscriberId(*who));
            }
            Step::Backlog { who, bytes } => {
                bed.with(|publisher, _, _, _| publisher.set_backlog(SubscriberId(*who), *bytes));
            }
            Step::Output(lines) => bed.output(usize::from(*lines)),
            Step::NextBlock => bed.next_block(),
            Step::Tick(ms) => bed.with(|publisher, source, now, out| {
                *now = Timestamp(now.0 + u64::from(*ms));
                publisher.tick(source, *now, out);
            }),
        }
        let memory = bed.with(|publisher, source, now, out| {
            for message in out.iter() {
                check_bounds(message, &limits);
            }
            answered(out, &mut waiting);
            // The views apply what is theirs, in order.
            for view in &mut views {
                let id = view.id;
                let (mine, rest): (Vec<_>, Vec<_>) =
                    out.drain(..).partition(|message| message.subscriber() == id);
                *out = rest;
                for message in mine {
                    // Replies to requests the view did not make are not for it to judge.
                    if matches!(message, Outbound::Reply { request_id, .. } if request_id != 1) {
                        continue;
                    }
                    view.queue.push_back(message);
                }
                while !view.queue.is_empty() {
                    // The queue makes progress: nothing in it stops the view.
                    let applied = view.deliver(publisher, usize::MAX);
                    assert!(applied > 0, "a view's queue does not drain");
                }
            }
            honest.take(publisher, out);
            honest.deliver(publisher, usize::MAX);
            honest.frame(publisher, source, *now, out);
            out.clear();
            publisher.memory()
        });
        prop_assert!(memory.subscribers <= 7);
        prop_assert!(memory.largest_subscriber_bytes <= 32 * 1024, "{:?}", memory);
        prop_assert!(memory.log_entries <= 16);
    }

    // Every request the publisher accepted is answered, and within a bounded number of
    // ticks once the connections drain: whatever a subscriber was in the middle of (a
    // snapshot, catching up with the log, a width change inside the debounce interval, the
    // wait for a place among the held snapshots), a few ticks see it through.
    for _ in 0..ANSWER_TICKS {
        bed.with(|publisher, source, now, out| {
            for who in 0..6 {
                publisher.set_backlog(SubscriberId(who), 0);
            }
            *now = Timestamp(now.0 + 300);
            publisher.tick(source, *now, out);
            answered(out, &mut waiting);
            honest.take(publisher, out);
            honest.deliver(publisher, usize::MAX);
            out.clear();
        });
    }
    prop_assert!(waiting.is_empty(), "requests without an answer: {:?}", waiting);

    // The honest client was never disturbed and holds the document.
    bed.with(|publisher, _, _, out| {
        for who in 0..6 {
            publisher.unsubscribe(SubscriberId(who), out);
        }
        out.clear();
    });
    bed.check(&mut honest);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(300), ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_requests_never_panic_and_never_cost_or_send_more_than_the_limits(
        steps in proptest::collection::vec(step(), 1..80),
    ) {
        let mut stage = Stage::new(40, 8, limits());
        for n in 0..12 {
            let lines: Vec<String> = (0..=n)
                .map(|line| format!("block {n} line {line} {}", "x".repeat(n * 9)))
                .collect();
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            stage.source.seed(BlockKind::GenericOutput, &lines, true);
        }
        stage.source.open(BlockKind::GenericOutput, None);
        stage.publish();
        abuse(&mut stage, steps)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(100), ..ProptestConfig::default() })]

    /// The same against the real engine and its reflowing history.
    #[test]
    fn arbitrary_requests_against_the_real_engine(
        steps in proptest::collection::vec(step(), 1..80),
    ) {
        let mut rig = Rig::new(40, 6, limits());
        for n in 0..6 {
            let command = [o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat();
            rig.feed(command);
            rig.feed(format!("output {n} {}\r\n", "wrap ".repeat(n * 7)).repeat(n + 1));
            rig.feed(o("D;0"));
        }
        rig.feed([o("A"), "$ ".into(), o("B"), "tail\r\n".into(), o("C")].concat());
        abuse(&mut rig, steps)?;
    }
}
