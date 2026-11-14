//! Property tests (brief tests 4 and 5): reconnect delta correctness (spec §14.1) and
//! robustness against malformed and hostile messages.

use console_domain::BlockKind;
use proptest::prelude::*;
use proptest::strategy::ValueTree;

use super::*;
use crate::LayoutKey;

// ---- reconnect delta correctness (test 4) -----------------------------------------------

/// One change to the daemon's document.
#[derive(Debug, Clone)]
enum Act {
    Open { at: usize, rows: usize, kind: u8, is_active: bool, verified: bool },
    Write { block: usize, rewrite: usize, grow: i8, announce: u8, cursor: bool },
    Reflow { block: usize, rows: usize },
    Finish { block: usize },
    Remove { block: usize },
    ScrollToTop { block: usize },
    AltScreen { rows: u32, first: u32, changed: u32 },
    UnknownOp,
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        4 => (0usize..8, 0usize..7, 0u8..4, any::<bool>(), any::<bool>()).prop_map(
            |(at, rows, kind, is_active, verified)| Act::Open { at, rows, kind, is_active, verified }
        ),
        6 => (0usize..8, 0usize..3, -3i8..6, 0u8..3, any::<bool>()).prop_map(
            |(block, rewrite, grow, announce, cursor)| Act::Write { block, rewrite, grow, announce, cursor }
        ),
        1 => (0usize..8, 0usize..9).prop_map(|(block, rows)| Act::Reflow { block, rows }),
        1 => (0usize..8).prop_map(|block| Act::Finish { block }),
        1 => (0usize..8).prop_map(|block| Act::Remove { block }),
        1 => (0usize..8).prop_map(|block| Act::ScrollToTop { block }),
        1 => (0u32..4, 0u32..4, 0u32..4)
            .prop_map(|(rows, first, changed)| Act::AltScreen { rows, first, changed }),
        1 => Just(Act::UnknownOp),
    ]
}

fn perform(daemon: &mut Daemon, act: &Act) {
    const KINDS: [&str; 4] =
        ["console.terminal_output", "console.command", "console.prompt", "vendor.widget"];
    match *act {
        Act::Open { at, rows, kind, is_active, verified } => {
            daemon.open(at, rows, KINDS[kind as usize], is_active, verified);
        }
        Act::Write { block, rewrite, grow, announce, cursor } => {
            daemon.write(block, rewrite, grow, announce, cursor);
        }
        Act::Reflow { block, rows } => daemon.reflow(block, rows),
        Act::Finish { block } => daemon.finish(block),
        Act::Remove { block } => daemon.remove(block),
        Act::ScrollToTop { block } => daemon.scroll_to_top(block),
        Act::AltScreen { rows, first, changed } => daemon.alt_screen(rows, first, changed),
        Act::UnknownOp => daemon.unknown_op(),
    }
}

/// One step of a session between a daemon and a view.
#[derive(Debug, Clone)]
enum Step {
    /// The daemon changes the document; the acts share one delta where the row rule allows.
    Produce(Vec<Act>),
    /// The next deltas of the stream arrive.
    Deliver(usize),
    /// The next deltas of the stream are lost.
    Lose(usize),
    /// The delta delivered last arrives again.
    Redeliver,
    /// The connection is replaced; the view subscribes again.
    Reconnect,
    /// The daemon prunes its log: a subscriber that is behind gets a snapshot.
    Prune,
    /// A frame: scroll, then send what the frame asks for and apply the answers. With `hold`
    /// the row responses are produced now and arrive later.
    Frame { scroll: i16, hold: bool },
    /// The row responses held back so far arrive, after whatever was delivered since.
    LateRows,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        5 => proptest::collection::vec(act(), 1..4).prop_map(Step::Produce),
        5 => (1usize..4).prop_map(Step::Deliver),
        1 => (1usize..3).prop_map(Step::Lose),
        1 => Just(Step::Redeliver),
        1 => Just(Step::Reconnect),
        1 => Just(Step::Prune),
        5 => (-60i16..60, proptest::bool::weighted(0.3))
            .prop_map(|(scroll, hold)| Step::Frame { scroll, hold }),
        2 => Just(Step::LateRows),
    ]
}

/// A daemon, a view, and the stream between them.
struct Session {
    daemon: Daemon,
    view: DocumentView,
    /// Sequence number of the last delta the daemon put on the stream (delivered or lost).
    sent: u64,
    /// Blocks per snapshot page.
    page: usize,
    /// Snapshots the view has received.
    snapshots: u32,
    /// Row responses the view stored.
    stored_fetches: u32,
    /// Row responses on their way: produced by the daemon, not yet applied.
    late: Vec<(pb::BlockRowsRequest, Option<pb::BlockRowsResponse>)>,
}

impl Session {
    fn deliver(&mut self, count: usize) {
        for _ in 0..count {
            if self.sent >= self.daemon.seq {
                return;
            }
            self.sent += 1;
            let delta = &self.daemon.log[self.sent as usize - 1];
            let before = self.view.last_seq();
            let outcome =
                self.view.apply_delta(delta).expect("a correct daemon's delta is accepted");
            match outcome {
                DeltaOutcome::Applied => {
                    assert_eq!((before + 1, self.view.last_seq()), (delta.seq, delta.seq))
                }
                DeltaOutcome::Duplicate => assert!(delta.seq <= before),
                DeltaOutcome::Gap { expected, got } => {
                    assert_eq!((expected, got), (before + 1, delta.seq));
                    assert!(got > expected);
                }
            }
            if outcome != DeltaOutcome::Applied {
                assert_eq!(self.view.last_seq(), before, "nothing was applied");
            }
        }
    }

    fn subscribe(&mut self, request: &pb::DocumentSubscribeRequest) {
        let (responses, resume) = self.daemon.subscribe(request, self.page);
        if responses[0].snapshot {
            self.snapshots += 1;
        }
        for response in &responses {
            self.view.apply_subscribe(response).expect("a correct daemon's response is accepted");
        }
        assert!(self.view.is_live());
        self.sent = resume;
    }

    fn rows_arrive(
        &mut self,
        fetch: &pb::BlockRowsRequest,
        response: Option<pb::BlockRowsResponse>,
    ) {
        let Some(response) = response else { return self.view.fetch_failed(fetch) };
        let discarded = self.view.stats().discarded_fetches;
        self.view.apply_rows(fetch, &response).expect("a correct daemon's rows are accepted");
        if self.view.stats().discarded_fetches == discarded {
            self.stored_fetches += 1;
        }
    }

    /// Runs one frame and plays the daemon for its requests. Returns the number of requests.
    fn frame(&mut self, scroll: i64, hold: bool) -> usize {
        self.view.scroll_by(scroll);
        let requests = self.view.frame(ROW).requests;
        let cap = self.view.limits().max_inflight_fetches;
        assert!(self.view.inflight_fetches() <= cap);
        for request in &requests {
            match request {
                Request::Subscribe(request) => self.subscribe(request),
                Request::SetWindow(window) => assert_eq!(window.cols, COLS),
                Request::FetchRows(fetch) => {
                    // The daemon answers from its state now, whenever the answer arrives.
                    let response = self.daemon.rows(fetch);
                    if hold {
                        self.late.push((fetch.clone(), response));
                    } else {
                        self.rows_arrive(fetch, response);
                    }
                }
            }
        }
        requests.len()
    }

    fn run(&mut self, step: &Step) {
        match step {
            Step::Produce(acts) => {
                for act in acts {
                    perform(&mut self.daemon, act);
                }
                self.daemon.flush();
            }
            Step::Deliver(count) => self.deliver(*count),
            Step::Lose(count) => self.sent = (self.sent + *count as u64).min(self.daemon.seq),
            Step::Redeliver => {
                if let Some(delta) =
                    self.sent.checked_sub(1).and_then(|at| self.daemon.log.get(at as usize))
                {
                    let before = self.view.last_seq();
                    let outcome = self.view.apply_delta(delta).expect("a correct daemon's delta");
                    assert!(outcome != DeltaOutcome::Applied || delta.seq == before + 1);
                }
            }
            Step::Reconnect => {
                self.view.connection_reset();
                self.frame(0, false);
            }
            Step::Prune => self.daemon.floor = self.daemon.seq,
            Step::Frame { scroll, hold } => {
                self.frame(i64::from(*scroll), *hold);
            }
            Step::LateRows => {
                for (fetch, response) in std::mem::take(&mut self.late) {
                    self.rows_arrive(&fetch, response);
                }
            }
        }
        self.view.validate().unwrap();
    }
}

/// What a run went through. The property tests return it so that a fixed sample can show
/// that the generators reach the paths the properties are about.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Reached {
    snapshots: u64,
    gaps: u64,
    duplicates: u64,
    stored_fetches: u64,
    discarded_fetches: u64,
    evicted_chunks: u64,
    applied_deltas: u64,
    refused_messages: u64,
}

/// Plays `steps`, lets everything arrive, and checks that the view shows the daemon's
/// document.
fn converge(
    steps: &[Step],
    page: usize,
    small_cache: bool,
    end_with_reconnect: bool,
) -> Result<Reached, TestCaseError> {
    let row_cache_bytes = if small_cache { 1_500 } else { 1 << 20 };
    let limits = ViewLimits { row_cache_bytes, fetch_chunk_rows: 4, ..limits() };
    let mut session = Session {
        daemon: Daemon::default(),
        view: view_with(limits),
        sent: 0,
        page,
        snapshots: 0,
        stored_fetches: 0,
        late: Vec::new(),
    };
    for step in steps {
        session.run(step);
    }

    // Let everything arrive. A delta lost at the very end of the stream leaves no gap to
    // see: the view learns of it when the connection that lost it is replaced, or when the
    // next delta arrives. A gap takes one frame to become a subscribe request.
    if end_with_reconnect {
        session.run(&Step::Reconnect);
    } else {
        session.run(&Step::Produce(vec![Act::UnknownOp]));
    }
    for _ in 0..3 {
        session.deliver(usize::MAX);
        session.run(&Step::LateRows);
        session.frame(0, false);
    }
    prop_assert!(session.view.is_live());
    assert_matches(&session.view, &session.daemon);
    // The alt screen is not part of a snapshot, so only an unbroken stream carries it.
    if session.snapshots == 0 {
        prop_assert_eq!(session.view.alt_screen(), session.daemon.alt.as_ref());
    }

    // In step with the daemon, every row on screen can be loaded, and is right.
    if !small_cache {
        let mut quiet = false;
        for _ in 0..64 {
            if session.frame(0, false) == 0 {
                quiet = true;
                break;
            }
        }
        prop_assert!(quiet, "the view never stopped asking");
        let plan = session.view.frame(ROW);
        for shown in &plan.visible {
            let wanted =
                (shown.rows.end - shown.rows.start) + (shown.tail_rows.end - shown.tail_rows.start);
            prop_assert_eq!(shown.loaded.len() as u64, wanted, "rows of {}", shown.block.id);
        }
    }
    assert_matches(&session.view, &session.daemon);

    let stats = session.view.stats();
    Ok(Reached {
        snapshots: u64::from(session.snapshots),
        gaps: stats.gaps,
        duplicates: stats.duplicate_deltas,
        stored_fetches: u64::from(session.stored_fetches),
        discarded_fetches: stats.discarded_fetches,
        evicted_chunks: stats.evicted_chunks,
        applied_deltas: session.view.last_seq(),
        refused_messages: stats.rejected_messages,
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Spec §14.1 "reconnect delta correctness": whatever is lost on the way and wherever
    /// the view reconnects, by replay or by snapshot, it ends up with the daemon's document:
    /// the same blocks in the same order with the same metadata, and no row that differs
    /// from the daemon's.
    #[test]
    fn any_delivery_converges_to_the_daemons_document(
        steps in proptest::collection::vec(step(), 1..60),
        page in 1usize..5,
        small_cache in any::<bool>(),
        end_with_reconnect in any::<bool>(),
    ) {
        let reached = converge(&steps, page, small_cache, end_with_reconnect)?;
        prop_assert_eq!(reached.refused_messages, 0, "a correct daemon is never refused");
    }
}

/// `cases` values of `strategy`, drawn from a fixed seed.
fn samples<S: Strategy>(strategy: S, cases: usize) -> Vec<S::Value> {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    (0..cases)
        .map(|_| strategy.new_tree(&mut runner).expect("a generated value").current())
        .collect()
}

/// The property above is only worth something if its sessions really lose deltas, reconnect
/// by replay and by snapshot, fetch rows, and evict them.
#[test]
fn the_session_generator_reaches_every_recovery_path() {
    let strategy =
        (proptest::collection::vec(step(), 1..60), 1usize..5, any::<bool>(), any::<bool>());
    let mut sessions = Reached::default();
    for (steps, page, small_cache, end_with_reconnect) in samples(strategy, 200) {
        let reached = converge(&steps, page, small_cache, end_with_reconnect).unwrap();
        sessions.snapshots += u64::from(reached.snapshots > 0);
        sessions.gaps += u64::from(reached.gaps > 0);
        sessions.duplicates += u64::from(reached.duplicates > 0);
        sessions.stored_fetches += u64::from(reached.stored_fetches > 0);
        sessions.discarded_fetches += u64::from(reached.discarded_fetches > 0);
        sessions.evicted_chunks += u64::from(reached.evicted_chunks > 0);
        sessions.applied_deltas += u64::from(reached.applied_deltas > 3);
    }
    eprintln!("sessions (of 200) that reached each path: {sessions:?}");
    assert!(sessions.snapshots >= 20, "{sessions:?}");
    assert!(sessions.gaps >= 20, "{sessions:?}");
    assert!(sessions.duplicates >= 20, "{sessions:?}");
    assert!(sessions.stored_fetches >= 20, "{sessions:?}");
    assert!(sessions.discarded_fetches >= 5, "{sessions:?}");
    assert!(sessions.evicted_chunks >= 5, "{sessions:?}");
    assert!(sessions.applied_deltas >= 100, "{sessions:?}");
}

// ---- hostile messages (test 5) ----------------------------------------------------------

/// A block id: usually one of six real ones, sometimes malformed.
fn hostile_id() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        8 => (0u64..6).prop_map(|n| bid(n).to_bytes().to_vec()),
        1 => Just(Vec::new()),
        1 => proptest::collection::vec(any::<u8>(), 0..20),
        1 => Just(vec![0u8; 16]),
    ]
}

/// A count: usually small, sometimes absurd.
fn hostile_count() -> impl Strategy<Value = u64> {
    prop_oneof![6 => 0u64..40, 1 => any::<u64>(), 1 => Just(u64::MAX), 1 => Just(u64::MAX - 1)]
}

fn hostile_row() -> impl Strategy<Value = pb::Row> {
    (
        "[a-zé漢]{0,60}",
        proptest::collection::vec((any::<u32>(), any::<u32>(), any::<u32>()), 0..3),
        any::<bool>(),
    )
        .prop_map(|(text, runs, soft_wrapped)| pb::Row {
            text,
            runs: runs
                .into_iter()
                .map(|(cells, colour, attrs)| pb::StyleRun {
                    cells,
                    fg: Some(pb::Color { color: Some(pb::color::Color::Indexed(colour)) }),
                    bg: (colour % 2 == 0)
                        .then_some(pb::Color { color: Some(pb::color::Color::Rgb(colour)) }),
                    attrs,
                    hyperlink: colour,
                })
                .collect(),
            soft_wrapped,
        })
}

fn hostile_rows() -> impl Strategy<Value = Vec<pb::Row>> {
    proptest::collection::vec(hostile_row(), 0..12)
}

fn hostile_info() -> impl Strategy<Value = pb::BlockInfo> {
    let kind = prop_oneof![
        3 => Just("console.terminal_output".to_owned()),
        1 => Just("console.command".to_owned()),
        1 => "[a-z.]{0,12}",
    ];
    let lifecycle = prop_oneof![6 => 1i32..4, 1 => -2i32..8];
    let command =
        proptest::option::of((any::<bool>(), proptest::option::of(any::<i32>())).prop_map(
            |(exit_unknown, exit_code)| pb::CommandMeta {
                exit_unknown,
                exit_code,
                ..Default::default()
            },
        ));
    (
        (hostile_id(), prop_oneof![3 => Just(Vec::new()), 1 => hostile_id()], kind, any::<i32>()),
        (lifecycle, 0u64..5, hostile_count(), hostile_count(), command),
    )
        .prop_map(
            |((block_id, parent_id, kind, trust), (lifecycle, revision, lines, rows, command))| {
                pb::BlockInfo {
                    block_id,
                    parent_id,
                    kind,
                    schema_version: 1,
                    trust,
                    lifecycle,
                    created_ms: 0,
                    updated_ms: 0,
                    revision,
                    line_count: lines,
                    row_count: rows,
                    command,
                }
            },
        )
}

fn hostile_op() -> impl Strategy<Value = pb::DocumentOp> {
    let cursor =
        || {
            proptest::option::of(
                (any::<u32>(), hostile_count(), -1i32..5)
                    .prop_map(|(col, row, shape)| pb::Cursor { col, row, shape, visible: true }),
            )
        };
    let wire = prop_oneof![
        4 => (proptest::option::weighted(0.9, hostile_info()), prop_oneof![1 => Just(Vec::new()), 3 => hostile_id()])
            .prop_map(|(block, after_block)| Wire::BlockOpened(pb::BlockOpened { block, after_block })),
        3 => hostile_info().prop_map(Wire::BlockChanged),
        1 => hostile_id().prop_map(Wire::BlockRemoved),
        5 => (hostile_id(), 0u64..6, hostile_count(), hostile_rows(), hostile_count(), any::<bool>(), cursor())
            .prop_map(|(block_id, revision, first_row, rows, row_count, consistent, cursor)| {
                // Half of the time the row count is made to fit, so that the op gets through.
                let row_count = if consistent {
                    row_count.max(first_row.saturating_add(rows.len() as u64))
                } else {
                    row_count
                };
                Wire::Rows(pb::RowsDelta { block_id, revision, first_row, rows, row_count, cursor })
            }),
        2 => (any::<bool>(), any::<u32>(), prop_oneof![4 => 0u32..12, 1 => any::<u32>()], 0u32..14, hostile_rows(), cursor())
            .prop_map(|(is_active, cols, rows, first_row, changed_rows, cursor)| {
                Wire::AltScreen(pb::AltScreenDelta { active: is_active, cols, rows, first_row, changed_rows, cursor })
            }),
        1 => hostile_id().prop_map(Wire::ScrollBlockToTop),
    ];
    proptest::option::weighted(0.95, wire).prop_map(|op| pb::DocumentOp { op })
}

/// Anything a peer or the UI can do to a view.
///
/// Raw hostile messages are mostly refused at the first check. To reach the code behind the
/// checks, a message marked `repair` is first made well-formed against the view's current
/// state (ids, enum values, ranges), keeping its hostile sizes and counts; a repaired delta
/// must then be accepted.
#[derive(Debug, Clone)]
enum Hostile {
    /// A delta; `seq == None` is the next sequence number, so that the delta is looked at.
    Delta {
        seq: Option<u64>,
        right_document: bool,
        repair: bool,
        ops: Vec<pb::DocumentOp>,
    },
    /// A subscribe response; `resume == None` is the view's own sequence number.
    Subscribe {
        snapshot: bool,
        resume: Option<u64>,
        blocks: Vec<pb::BlockInfo>,
        more: bool,
    },
    /// A row response to request `pick` of those in flight (or to a made-up request), at the
    /// block's own revision when `revision == None`.
    Rows {
        pick: usize,
        made_up: bool,
        repair: bool,
        revision: Option<u64>,
        first_row: Option<u64>,
        row_count: u64,
        rows: Vec<pb::Row>,
    },
    Failed {
        pick: usize,
    },
    /// A frame; `answer` plays a daemon that accepts the frame's subscribe request.
    Frame {
        overdraw: u64,
        scroll: i64,
        answer: bool,
    },
    Layout {
        cols: u32,
        row_height: u64,
    },
    Height(u64),
    Expand {
        block: u64,
        expanded: bool,
    },
    Reset,
    End,
}

fn hostile() -> impl Strategy<Value = Hostile> {
    let seq = || prop_oneof![8 => Just(None), 1 => any::<u64>().prop_map(Some), 1 => (0u64..6).prop_map(Some)];
    let likely = || proptest::bool::weighted(0.8);
    prop_oneof![
        8 => (seq(), proptest::bool::weighted(0.95), likely(), proptest::collection::vec(hostile_op(), 0..6))
            .prop_map(|(seq, right_document, repair, ops)| Hostile::Delta { seq, right_document, repair, ops }),
        2 => (any::<bool>(), seq(), proptest::collection::vec(hostile_info(), 0..6), any::<bool>())
            .prop_map(|(snapshot, resume, blocks, more)| Hostile::Subscribe { snapshot, resume, blocks, more }),
        5 => (0usize..8, proptest::bool::weighted(0.2), likely(), proptest::option::weighted(0.3, 0u64..6),
              proptest::option::weighted(0.3, hostile_count()), hostile_count(), hostile_rows())
            .prop_map(|(pick, made_up, repair, revision, first_row, row_count, rows)| {
                Hostile::Rows { pick, made_up, repair, revision, first_row, row_count, rows }
            }),
        1 => (0usize..8).prop_map(|pick| Hostile::Failed { pick }),
        7 => (0u64..200, -400i64..400, likely())
            .prop_map(|(overdraw, scroll, answer)| Hostile::Frame { overdraw, scroll, answer }),
        1 => (0u32..200, 0u64..30).prop_map(|(cols, row_height)| Hostile::Layout { cols, row_height }),
        1 => (0u64..500).prop_map(Hostile::Height),
        1 => (0u64..6, any::<bool>()).prop_map(|(block, expanded)| Hostile::Expand { block, expanded }),
        2 => Just(Hostile::Reset),
        1 => Just(Hostile::End),
    ]
}

/// A block id for malformed bytes: one of the six real ones.
fn repaired_id(bytes: &mut Vec<u8>) -> BlockId {
    match BlockId::from_bytes(bytes) {
        Ok(id) => id,
        Err(_) => {
            let id = bid(bytes.len() as u64 % 6);
            *bytes = id.to_bytes().to_vec();
            id
        }
    }
}

/// Makes a `BlockInfo` well-formed, keeping its counts and revision.
fn repair_info(info: &mut pb::BlockInfo) -> BlockId {
    if !info.parent_id.is_empty() {
        repaired_id(&mut info.parent_id);
    }
    if !(1..=3).contains(&info.lifecycle) {
        info.lifecycle = 1 + info.lifecycle.rem_euclid(3);
    }
    if let Some(command) = &mut info.command
        && command.exit_code.is_some()
    {
        command.exit_unknown = false;
    }
    repaired_id(&mut info.block_id)
}

/// Makes every op of a delta well-formed for `view` as it will be when the op is reached.
fn repair_ops(view: &DocumentView, ops: &mut [pb::DocumentOp]) {
    // The block list as the delta changes it.
    let mut blocks = order(view);
    for op in ops {
        let Some(wire) = &mut op.op else { continue };
        match wire {
            Wire::BlockOpened(opened) => match &mut opened.block {
                // An op without its block cannot be repaired: make it an unknown op.
                None => op.op = None,
                Some(info) => {
                    let id = repair_info(info);
                    if blocks.contains(&id) {
                        op.op = Some(Wire::BlockChanged(info.clone()));
                    } else {
                        let after = opened.after_block.len() % (blocks.len() + 1);
                        opened.after_block = match after.checked_sub(1) {
                            Some(before) => blocks[before].to_bytes().to_vec(),
                            None => Vec::new(),
                        };
                        blocks.insert(after, id);
                    }
                }
            },
            Wire::BlockChanged(info) => {
                repair_info(info);
            }
            Wire::BlockRemoved(id) => {
                let id = repaired_id(id);
                blocks.retain(|block| *block != id);
            }
            Wire::ScrollBlockToTop(id) => {
                repaired_id(id);
            }
            Wire::Rows(rows) => {
                let id = repaired_id(&mut rows.block_id);
                if rows.first_row.checked_add(rows.rows.len() as u64).is_none() {
                    rows.first_row = 0;
                }
                rows.row_count = rows.row_count.max(rows.first_row + rows.rows.len() as u64);
                // At or just after the block's revision, so that the rows are not stale.
                if let Some(block) = view.block(id) {
                    rows.revision = block.revision + rows.revision % 2;
                }
            }
            Wire::AltScreen(alt) => {
                alt.rows %= 12;
                alt.first_row = alt.first_row.min(alt.rows);
                alt.changed_rows.truncate((alt.rows - alt.first_row) as usize);
            }
        }
    }
}

/// Plays `messages` against a view with a small row cache, checking after every one that the
/// view is consistent and within its bounds.
fn play(messages: Vec<Hostile>) -> Result<Reached, TestCaseError> {
    let budget = 1_200;
    let limits = ViewLimits {
        row_cache_bytes: budget,
        fetch_chunk_rows: 4,
        collapse_limit_rows: 20,
        ..limits()
    };
    let mut view = view_with(limits);
    let mut cols = COLS;
    let mut asked: Vec<pb::BlockRowsRequest> = Vec::new();
    let mut reached = Reached::default();
    for message in messages {
        match message {
            Hostile::Delta { seq, right_document, repair, mut ops } => {
                if repair {
                    repair_ops(&view, &mut ops);
                }
                let mut delta = delta(seq.unwrap_or(view.last_seq().wrapping_add(1)), ops);
                if !right_document {
                    delta.document_id = bid(3).to_bytes().to_vec();
                }
                let before = (view.last_seq(), order(&view));
                let result = view.apply_delta(&delta);
                if result == Ok(DeltaOutcome::Applied) {
                    reached.applied_deltas += 1;
                } else {
                    // Refused, duplicate, or gap: the document is untouched.
                    prop_assert_eq!((view.last_seq(), order(&view)), before);
                }
                if repair && right_document {
                    prop_assert!(result.is_ok(), "a well-formed delta was refused: {:?}", result);
                }
            }
            Hostile::Subscribe { snapshot, resume, blocks, more } => {
                let resume_seq = resume.unwrap_or(view.last_seq());
                let response = pb::DocumentSubscribeResponse { snapshot, resume_seq, blocks, more };
                let before = (view.last_seq(), order(&view));
                if view.apply_subscribe(&response).is_err() {
                    prop_assert_eq!((view.last_seq(), order(&view)), before);
                    prop_assert!(!view.is_live());
                } else if snapshot && !more {
                    reached.snapshots += 1;
                }
            }
            Hostile::Rows { pick, made_up, repair, revision, first_row, row_count, mut rows } => {
                let request = if made_up || asked.is_empty() {
                    pb::BlockRowsRequest {
                        document_id: doc().to_bytes().to_vec(),
                        block_id: bid(pick as u64 % 6).to_bytes().to_vec(),
                        first_row: first_row.unwrap_or(0),
                        max_rows: 4,
                        cols,
                    }
                } else {
                    asked.swap_remove(pick % asked.len())
                };
                let block =
                    BlockId::from_bytes(&request.block_id).ok().and_then(|id| view.block(id));
                let mut response = pb::BlockRowsResponse {
                    revision: revision.or(block.map(|b| b.revision)).unwrap_or(1),
                    row_count,
                    first_row: first_row.unwrap_or(request.first_row),
                    rows: Vec::new(),
                };
                if repair {
                    // What a daemon would send, except for the row count.
                    rows.truncate(request.max_rows as usize);
                    response.first_row = request.first_row;
                    response.revision = block.map_or(1, |b| b.revision);
                    response.row_count =
                        row_count.max(request.first_row.saturating_add(rows.len() as u64));
                }
                response.rows = rows;
                let discarded = view.stats().discarded_fetches;
                let result = view.apply_rows(&request, &response);
                if result.is_ok() && view.stats().discarded_fetches == discarded {
                    reached.stored_fetches += 1;
                }
                if repair {
                    prop_assert!(
                        result.is_ok(),
                        "a well-formed response was refused: {:?}",
                        result
                    );
                }
            }
            Hostile::Failed { pick } => {
                if !asked.is_empty() {
                    let request = asked.swap_remove(pick % asked.len());
                    view.fetch_failed(&request);
                }
            }
            Hostile::Frame { overdraw, scroll, answer } => {
                view.scroll_by(scroll);
                let plan = view.frame(overdraw);
                let mut top = None;
                for shown in &plan.visible {
                    prop_assert!(top <= Some(shown.top), "blocks are in document order");
                    top = Some(shown.top);
                    prop_assert!(shown.rows.end <= shown.block.row_count);
                    prop_assert!(shown.tail_rows.end <= shown.block.row_count);
                    for (number, _) in &shown.loaded {
                        prop_assert!(
                            shown.rows.contains(number) || shown.tail_rows.contains(number)
                        );
                    }
                }
                let fetched = fetches(&plan.requests);
                let sane =
                    |f: &pb::BlockRowsRequest| (1..=4).contains(&f.max_rows) && f.cols == cols;
                prop_assert!(fetched.iter().all(sane));
                asked.extend(fetched);
                let subscribe = plan.requests.iter().find_map(|request| match request {
                    Request::Subscribe(request) => Some(request.last_seq),
                    _ => None,
                });
                if let (true, Some(last_seq)) = (answer, subscribe) {
                    prop_assert_eq!(view.apply_subscribe(&replay(last_seq)), Ok(()));
                    prop_assert!(view.is_live());
                }
            }
            Hostile::Layout { cols: new_cols, row_height } => {
                cols = new_cols;
                let key = LayoutKey { width_cols: cols, metrics: row_height };
                view.set_layout(cols, row_height, key);
            }
            Hostile::Height(height) => view.set_viewport_height(height * ROW),
            Hostile::Expand { block, expanded } => {
                view.set_expanded(bid(block), expanded);
            }
            Hostile::Reset => {
                view.connection_reset();
                asked.clear();
            }
            Hostile::End => view.scroll_to_end(),
        }
        if let Err(broken) = view.validate() {
            return Err(TestCaseError::fail(broken));
        }
        prop_assert!(view.row_cache_bytes() <= budget);
        prop_assert!(view.inflight_fetches() <= 4);
    }
    let stats = view.stats();
    reached.gaps = stats.gaps;
    reached.duplicates = stats.duplicate_deltas;
    reached.discarded_fetches = stats.discarded_fetches;
    reached.evicted_chunks = stats.evicted_chunks;
    reached.refused_messages = stats.rejected_messages;
    Ok(reached)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Arbitrary, malformed, and hostile messages never make the view panic, never leave it
    /// inconsistent, and never grow the row cache past its budget: `validate` checks the
    /// height index, the cache's bookkeeping and bound, and the in-flight cap after every
    /// message.
    #[test]
    fn hostile_messages_never_panic_and_never_exceed_the_bounds(
        messages in proptest::collection::vec(hostile(), 1..80),
    ) {
        play(messages)?;
    }
}

/// The hostile generator must get past the outer checks often enough to matter: deltas that
/// are applied, snapshots that are installed, rows that are stored and then evicted, as well
/// as messages that are refused.
#[test]
fn the_hostile_generator_reaches_the_code_behind_the_checks() {
    let mut total = Reached::default();
    for messages in samples(proptest::collection::vec(hostile(), 1..80), 200) {
        let reached = play(messages).unwrap();
        total.applied_deltas += reached.applied_deltas;
        total.refused_messages += reached.refused_messages;
        total.snapshots += reached.snapshots;
        total.stored_fetches += reached.stored_fetches;
        total.discarded_fetches += reached.discarded_fetches;
        total.evicted_chunks += reached.evicted_chunks;
        total.gaps += reached.gaps;
        total.duplicates += reached.duplicates;
    }
    eprintln!("over 200 hostile runs: {total:?}");
    assert!(total.applied_deltas >= 500, "{total:?}");
    assert!(total.refused_messages >= 200, "{total:?}");
    assert!(total.snapshots >= 20, "{total:?}");
    assert!(total.stored_fetches >= 50, "{total:?}");
    assert!(total.discarded_fetches >= 50, "{total:?}");
    assert!(total.evicted_chunks >= 100, "{total:?}");
    assert!(total.gaps >= 50 && total.duplicates >= 50, "{total:?}");
}

#[test]
fn kinds_used_by_the_generators_are_real() {
    assert_eq!(BlockKind::from_id("console.terminal_output"), Some(BlockKind::TerminalOutput));
    assert_eq!(BlockKind::from_id("console.prompt"), Some(BlockKind::Prompt));
    assert_eq!(BlockKind::from_id("vendor.widget"), None);
}
