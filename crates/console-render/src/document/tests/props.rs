//! Property tests (brief tests 4 and 5): reconnect delta correctness (spec §14.1) and
//! robustness against malformed and hostile messages.

use std::collections::HashMap;

use console_domain::BlockKind;
use proptest::prelude::*;
use proptest::strategy::ValueTree;

use super::bounds::{alt_screen_bytes_bound, block_bytes_bound};
use super::*;

// ---- reconnect delta correctness (test 4) -----------------------------------------------

/// One change to the daemon's document.
#[derive(Debug, Clone)]
enum Act {
    Open {
        at: usize,
        rows: usize,
        kind: u8,
        is_active: bool,
        verified: bool,
    },
    Write {
        block: usize,
        rewrite: usize,
        grow: i8,
        announce: u8,
        cursor: bool,
    },
    Reflow {
        block: usize,
        rows: usize,
    },
    Finish {
        block: usize,
    },
    Remove {
        block: usize,
    },
    ScrollToTop {
        block: usize,
    },
    AltScreen {
        rows: u32,
        first: u32,
        changed: u32,
    },
    UnknownOp,
    /// The session loses its verified channel (contract C-1.3); the reason may be one this
    /// build does not know.
    LoseVerification {
        reason: i32,
    },
}

fn act() -> impl Strategy<Value = Act> {
    // The loss is rare, as it is in a session, so that documents with verified blocks and
    // documents that lost verification both get their share of the sessions (the generator
    // test below counts them).
    prop_oneof![
        12 => (0usize..8, 0usize..7, 0u8..4, proptest::bool::weighted(0.7), any::<bool>()).prop_map(
            |(at, rows, kind, is_active, verified)| Act::Open { at, rows, kind, is_active, verified }
        ),
        18 => (0usize..8, 0usize..3, -3i8..6, 0u8..3, any::<bool>()).prop_map(
            |(block, rewrite, grow, announce, cursor)| Act::Write { block, rewrite, grow, announce, cursor }
        ),
        3 => (0usize..8, 0usize..9).prop_map(|(block, rows)| Act::Reflow { block, rows }),
        3 => (0usize..8).prop_map(|block| Act::Finish { block }),
        3 => (0usize..8).prop_map(|block| Act::Remove { block }),
        3 => (0usize..8).prop_map(|block| Act::ScrollToTop { block }),
        3 => (0u32..4, 0u32..4, 0u32..4)
            .prop_map(|(rows, first, changed)| Act::AltScreen { rows, first, changed }),
        3 => Just(Act::UnknownOp),
        2 => (0i32..5).prop_map(|reason| Act::LoseVerification { reason }),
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
        Act::LoseVerification { reason } => daemon.lose_verification(reason),
    }
}

/// One step of a session between a daemon and a view.
#[derive(Debug, Clone)]
enum Step {
    /// The daemon changes the document; the acts share one delta.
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
    /// the row responses are produced now and arrive later. With `measure` the UI lays out
    /// what the frame showed and reports the heights.
    Frame { scroll: i16, hold: bool, measure: bool },
    /// The row responses held back so far arrive, after whatever was delivered since.
    LateRows,
    /// The pane becomes narrow or wide, with a small or a large font.
    Layout { narrow: bool, tall: bool },
    /// The user expands or collapses a block.
    Expand { block: usize, expanded: bool },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        10 => proptest::collection::vec(act(), 1..4).prop_map(Step::Produce),
        10 => (1usize..4).prop_map(Step::Deliver),
        2 => (1usize..3).prop_map(Step::Lose),
        2 => Just(Step::Redeliver),
        2 => Just(Step::Reconnect),
        2 => Just(Step::Prune),
        10 => (-60i16..60, proptest::bool::weighted(0.3), any::<bool>())
            .prop_map(|(scroll, hold, measure)| Step::Frame { scroll, hold, measure }),
        4 => Just(Step::LateRows),
        2 => (any::<bool>(), any::<bool>()).prop_map(|(narrow, tall)| Step::Layout { narrow, tall }),
        1 => (0usize..8, any::<bool>()).prop_map(|(block, expanded)| Step::Expand { block, expanded }),
    ]
}

/// A daemon, a view, and the stream between them.
struct Session {
    daemon: Daemon,
    view: DocumentView,
    /// Sequence number of the last delta the daemon put on the stream (delivered or lost).
    sent: u64,
    /// Blocks per snapshot page.
    per_page: usize,
    /// Snapshots the view has received.
    snapshots: u32,
    /// Row responses the view stored.
    stored_fetches: u32,
    /// The UI's clock. A frame takes 16 ms.
    now: Duration,
    /// Row responses on their way: produced by the daemon, not yet applied.
    late: Vec<(pb::BlockRowsRequest, Option<pb::BlockRowsResponse>)>,
    /// The width changed at some point: row counts of closed blocks may be the old width's.
    resized: bool,
    /// The blocks the last frame showed.
    shown: Vec<BlockId>,
    /// The last frame had every row it showed in memory.
    complete: bool,
    /// Deltas carrying `verification_lost` that the view applied.
    losses: u32,
    /// Labels those deltas withdrew from blocks the view held.
    withdrawn: u32,
}

impl Session {
    fn deliver(&mut self, count: usize) {
        for _ in 0..count {
            if self.sent >= self.daemon.seq {
                return;
            }
            self.sent += 1;
            let delta = self.daemon.delta(self.sent);
            let before = self.view.last_seq();
            let verified = verified_blocks(&self.view);
            let outcome =
                self.view.apply_delta(&delta).expect("a correct daemon's delta is accepted");
            match outcome {
                DeltaOutcome::Applied => {
                    assert_eq!((before + 1, self.view.last_seq()), (delta.seq, delta.seq));
                    if carries_loss(&delta) {
                        // In place: every label is gone with this delta, and no snapshot
                        // is needed for it.
                        assert_eq!(verified_blocks(&self.view), 0);
                        assert!(self.view.verification_lost().is_some());
                        self.losses += 1;
                        self.withdrawn += verified as u32;
                    }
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
        assert!(!request.force_snapshot, "a correct daemon is never refused");
        let (responses, resume) = self.daemon.subscribe(request, self.per_page);
        if responses[0].snapshot {
            self.snapshots += 1;
        }
        for response in &responses {
            self.view.apply_subscribe(response).expect("a correct daemon's response is accepted");
        }
        assert_eq!(self.view.sync_state(), SyncState::Live);
        self.sent = resume;
    }

    fn rows_arrive(
        &mut self,
        fetch: &pb::BlockRowsRequest,
        response: Option<pb::BlockRowsResponse>,
    ) {
        let now = self.now;
        let Some(response) = response else { return self.view.fetch_failed(now, fetch) };
        let discarded = self.view.stats().discarded_fetches;
        self.view.apply_rows(now, fetch, &response).expect("a correct daemon's rows are accepted");
        if self.view.stats().discarded_fetches == discarded && !response.rows.is_empty() {
            self.stored_fetches += 1;
        }
    }

    /// Runs one frame and plays the daemon for its requests. Returns the number of requests.
    fn frame(&mut self, scroll: i64, hold: bool) -> usize {
        self.view.scroll_by(scroll);
        self.now += ms(16);
        let plan = self.view.frame(self.now, ROW);
        self.shown = plan.visible.iter().map(|shown| shown.block.id).collect();
        self.complete = plan.visible.iter().all(|shown| {
            let wanted =
                (shown.rows.end - shown.rows.start) + (shown.tail_rows.end - shown.tail_rows.start);
            shown.loaded.len() as u64 == wanted
        });
        let requests = plan.requests;
        let cap = self.view.limits().max_inflight_fetches;
        assert!(self.view.inflight_fetches() <= cap);
        for request in &requests {
            match request {
                Request::Subscribe(request) => self.subscribe(request),
                Request::SetWindow(window) => self.daemon.cols = window.cols,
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
        // A wake-up that is due is honoured by the frame that follows it: the view never
        // asks to be woken at once again.
        assert!(self.view.next_wakeup().is_none_or(|due| due > self.now));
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
                if self.sent > 0 {
                    let delta = self.daemon.delta(self.sent);
                    let before = self.view.last_seq();
                    let outcome = self.view.apply_delta(&delta).expect("a correct daemon's delta");
                    assert!(outcome != DeltaOutcome::Applied || delta.seq == before + 1);
                }
            }
            Step::Reconnect => {
                // Responses under way on the old connection never arrive.
                self.late.clear();
                self.view.connection_reset();
                self.frame(0, false);
            }
            Step::Prune => self.daemon.floor = self.daemon.seq,
            Step::Frame { scroll, hold, measure: lay_out } => {
                self.frame(i64::from(*scroll), *hold);
                if *lay_out {
                    measure(&mut self.view, &self.shown);
                }
            }
            Step::LateRows => {
                for (fetch, response) in std::mem::take(&mut self.late) {
                    self.rows_arrive(&fetch, response);
                }
            }
            Step::Layout { narrow, tall } => {
                let cols = if *narrow { NARROW - 20 } else { COLS };
                let row_height = if *tall { ROW + 4 } else { ROW };
                self.resized |= cols != self.view.cols();
                self.view.set_layout(cols, row_height, key_for(cols, row_height));
            }
            Step::Expand { block, expanded } => {
                if !self.daemon.blocks.is_empty() {
                    let at = block % self.daemon.blocks.len();
                    let id = BlockId::from_bytes(&self.daemon.blocks[at].info.block_id).unwrap();
                    self.view.set_expanded(id, *expanded);
                }
            }
        }
        self.view.validate().unwrap();
        assert_heights_fresh(&self.view);
        // The view learns of a loss from the daemon only, and a correct daemon reports no
        // block as verified afterwards: nothing is ever clamped.
        assert!(self.daemon.lost || self.view.verification_lost().is_none());
        assert_eq!(self.view.stats().trust_clamped, 0);
    }
}

/// True when `delta` carries a `verification_lost` op.
fn carries_loss(delta: &pb::DocumentDelta) -> bool {
    delta.ops.iter().any(|op| matches!(op.op, Some(Wire::VerificationLost(_))))
}

/// Number of blocks the view shows as verified.
fn verified_blocks(view: &DocumentView) -> usize {
    labels(view).iter().filter(|(_, trust)| *trust == Trust::Verified).count()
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
    measured_blocks: u64,
    over_budget_frames: u64,
    resized: u64,
    /// Deltas carrying `verification_lost` that were applied.
    losses: u64,
    /// Labels those deltas withdrew from blocks the view held.
    withdrawn: u64,
    /// `Verified` labels stored as `Unverified` afterwards.
    clamped: u64,
    /// Times a snapshot after a reset ended the sticky state.
    restored: u64,
    /// Blocks seen as verified: at the end of a session, or summed over a run's messages.
    verified: u64,
}

/// Plays `steps`, lets everything arrive, and checks that the view shows the daemon's
/// document.
fn converge(
    steps: &[Step],
    per_page: usize,
    small_cache: bool,
    end_with_reconnect: bool,
) -> Result<Reached, TestCaseError> {
    // The small cache is smaller than the rows on screen, which are kept nonetheless.
    let row_cache_bytes = if small_cache { 600 } else { 1 << 20 };
    let limits = ViewLimits { row_cache_bytes, fetch_chunk_rows: 4, ..limits() };
    let mut session = Session {
        daemon: Daemon::default(),
        view: view_with(limits),
        sent: 0,
        per_page,
        snapshots: 0,
        stored_fetches: 0,
        now: T0,
        late: Vec::new(),
        resized: false,
        shown: Vec::new(),
        complete: false,
        losses: 0,
        withdrawn: 0,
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
    assert_matches(&session.view, &session.daemon, !session.resized);
    let measured_blocks =
        session.view.index().iter_from(0).filter(|block| block.measured).count() as u64;

    // After a width change the daemon sends row counts for the new width only as the view
    // fetches rows or with a snapshot: take one, and every count must be right.
    if session.resized {
        session.run(&Step::Produce(vec![Act::UnknownOp]));
        session.run(&Step::Prune);
        session.run(&Step::Reconnect);
        session.deliver(usize::MAX);
        prop_assert!(session.view.is_live());
        assert_matches(&session.view, &session.daemon, true);
    }

    // In step with the daemon, every row on screen gets loaded, however small the cache: at
    // once, or after the wait that follows a response that brought nothing (a response held
    // back from before a width change can settle a newer request for the same rows). The UI
    // draws no frame while it has nothing to do: it sleeps until the wake-up the view names.
    let mut settled = false;
    for _ in 0..64 {
        if session.frame(0, false) == 0 && session.complete {
            settled = true;
            break;
        }
        if let Some(due) = session.view.next_wakeup() {
            session.now = session.now.max(due);
        }
    }
    prop_assert!(settled, "the rows on screen were never all loaded");
    // Then the view comes to rest: no wake-up, and no request however long it is left alone.
    // (The same frame as before: another overdraw would be new input.)
    prop_assert_eq!(session.view.next_wakeup(), None);
    for _ in 0..100 {
        session.now += ms(1_000);
        prop_assert!(session.view.frame(session.now, ROW).requests.is_empty());
    }
    assert_matches(&session.view, &session.daemon, true);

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
        measured_blocks,
        over_budget_frames: stats.frames_over_budget,
        resized: u64::from(session.resized),
        losses: u64::from(session.losses),
        withdrawn: u64::from(session.withdrawn),
        clamped: stats.trust_clamped,
        restored: 0,
        verified: verified_blocks(&session.view) as u64,
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Spec §14.1 "reconnect delta correctness": whatever is lost on the way and wherever
    /// the view reconnects, by replay or by snapshot, it ends up with the daemon's document:
    /// the same blocks in the same order with the same metadata, and no row that differs
    /// from the daemon's. On the way the UI measures blocks and changes the width and the
    /// font; no measured height outlives the layout it was measured for.
    #[test]
    fn any_delivery_converges_to_the_daemons_document(
        steps in proptest::collection::vec(step(), 1..60),
        per_page in 1usize..5,
        small_cache in any::<bool>(),
        end_with_reconnect in any::<bool>(),
    ) {
        let reached = converge(&steps, per_page, small_cache, end_with_reconnect)?;
        prop_assert_eq!(reached.refused_messages, 0, "a correct daemon is never refused");
        prop_assert_eq!(reached.clamped, 0, "a correct daemon's labels are never clamped");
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
/// by replay and by snapshot, fetch rows, evict them, measure blocks, and change the width.
#[test]
fn the_session_generator_reaches_every_recovery_path() {
    let strategy =
        (proptest::collection::vec(step(), 1..60), 1usize..5, any::<bool>(), any::<bool>());
    let mut sessions = Reached::default();
    for (steps, per_page, small_cache, end_with_reconnect) in samples(strategy, 200) {
        let reached = converge(&steps, per_page, small_cache, end_with_reconnect).unwrap();
        sessions.snapshots += u64::from(reached.snapshots > 0);
        sessions.gaps += u64::from(reached.gaps > 0);
        sessions.duplicates += u64::from(reached.duplicates > 0);
        sessions.stored_fetches += u64::from(reached.stored_fetches > 0);
        sessions.discarded_fetches += u64::from(reached.discarded_fetches > 0);
        sessions.evicted_chunks += u64::from(reached.evicted_chunks > 0);
        sessions.applied_deltas += u64::from(reached.applied_deltas > 3);
        sessions.measured_blocks += u64::from(reached.measured_blocks > 0);
        sessions.over_budget_frames += u64::from(reached.over_budget_frames > 0);
        sessions.resized += reached.resized;
        sessions.losses += u64::from(reached.losses > 0);
        sessions.withdrawn += u64::from(reached.withdrawn > 0);
        sessions.verified += u64::from(reached.verified > 0);
    }
    eprintln!("sessions (of 200) that reached each path: {sessions:?}");
    assert!(sessions.snapshots >= 20, "{sessions:?}");
    assert!(sessions.gaps >= 20, "{sessions:?}");
    assert!(sessions.duplicates >= 20, "{sessions:?}");
    assert!(sessions.stored_fetches >= 20, "{sessions:?}");
    assert!(sessions.discarded_fetches >= 5, "{sessions:?}");
    assert!(sessions.evicted_chunks >= 5, "{sessions:?}");
    assert!(sessions.applied_deltas >= 100, "{sessions:?}");
    assert!(sessions.measured_blocks >= 20, "{sessions:?}");
    assert!(sessions.over_budget_frames >= 20, "{sessions:?}");
    assert!(sessions.resized >= 20, "{sessions:?}");
    // Verification is lost in place, with labels to withdraw, in some sessions; others end
    // with verified blocks.
    assert!(sessions.losses >= 20, "{sessions:?}");
    assert!(sessions.withdrawn >= 10, "{sessions:?}");
    assert!(sessions.verified >= 20, "{sessions:?}");
}

// ---- hostile messages (test 5) ----------------------------------------------------------

/// A block id: usually one of six real ones, sometimes malformed.
fn hostile_id() -> BoxedStrategy<Vec<u8>> {
    let strategy = {
        prop_oneof![
            12 => (0u64..6).prop_map(|n| bid(n).to_bytes().to_vec()),
            1 => Just(Vec::new()),
            1 => proptest::collection::vec(any::<u8>(), 0..20),
            1 => Just(vec![0u8; 16]),
        ]
    };
    strategy.boxed()
}

/// A count: usually small, sometimes absurd.
fn hostile_count() -> BoxedStrategy<u64> {
    let strategy = {
        prop_oneof![8 => 0u64..40, 1 => any::<u64>(), 1 => Just(u64::MAX), 1 => Just(u64::MAX - 1)]
    };
    strategy.boxed()
}

/// Text of a few characters, or occasionally of `long` bytes and more.
fn hostile_text(long: usize) -> BoxedStrategy<String> {
    let strategy = {
        prop_oneof![
            12 => "[a-zé漢]{0,60}",
            1 => (1usize..4, "[a-zé漢]").prop_map(move |(times, unit)| unit.repeat(times * long)),
        ]
    };
    strategy.boxed()
}

fn hostile_row() -> BoxedStrategy<pb::Row> {
    let strategy = {
        (
            hostile_text(MAX_ROW_BYTES),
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
    };
    strategy.boxed()
}

fn hostile_rows() -> BoxedStrategy<Vec<pb::Row>> {
    let strategy = { proptest::collection::vec(hostile_row(), 0..12) };
    strategy.boxed()
}

fn hostile_cursor() -> BoxedStrategy<Option<pb::Cursor>> {
    let strategy =
        {
            proptest::option::of(
                (any::<u32>(), hostile_count(), -1i32..5)
                    .prop_map(|(col, row, shape)| pb::Cursor { col, row, shape, visible: true }),
            )
        };
    strategy.boxed()
}

fn hostile_info() -> BoxedStrategy<pb::BlockInfo> {
    let strategy = {
        let kind = prop_oneof![
            6 => Just("console.terminal_output".to_owned()),
            2 => Just("console.command".to_owned()),
            2 => "[a-z.]{0,12}",
            1 => hostile_text(MAX_KIND_ID_BYTES),
        ];
        let lifecycle = prop_oneof![12 => 1i32..4, 1 => -2i32..8];
        let command = proptest::option::of(
            (
                proptest::bool::weighted(0.2),
                proptest::option::of(any::<i32>()),
                proptest::option::of(hostile_text(MAX_COMMAND_BYTES)),
                proptest::option::of((hostile_text(MAX_PATH_BYTES), hostile_text(MAX_PATH_BYTES))),
            )
                .prop_map(|(exit_unknown, exit_code, command, cwd)| pb::CommandMeta {
                    exit_unknown,
                    exit_code,
                    command,
                    cwd: cwd.map(|(wsl_distro, path)| pb::EnvPath { wsl_distro, path }),
                    ..Default::default()
                }),
        );
        (
            (
                hostile_id(),
                prop_oneof![5 => Just(Vec::new()), 1 => hostile_id()],
                kind,
                // Mostly a claim to be verified: the label a hostile daemon wants on screen.
                prop_oneof![
                    4 => Just(pb::Trust::Verified as i32),
                    2 => Just(pb::Trust::Unverified as i32),
                    1 => any::<i32>(),
                ],
            ),
            (lifecycle, 0u64..5, hostile_count(), hostile_count(), command, hostile_cursor()),
        )
            .prop_map(
                |(
                    (block_id, parent_id, kind, trust),
                    (lifecycle, revision, lines, rows, command, cursor),
                )| {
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
                        cursor,
                        fallback_text: None,
                    }
                },
            )
    };
    strategy.boxed()
}

fn hostile_alt_screen() -> BoxedStrategy<pb::AltScreenDelta> {
    let strategy = {
        (
            proptest::bool::weighted(0.8),
            any::<u32>(),
            prop_oneof![6 => 0u32..12, 1 => any::<u32>()],
            0u32..14,
            hostile_rows(),
            hostile_cursor(),
        )
            .prop_map(|(is_active, cols, rows, first_row, changed_rows, cursor)| {
                pb::AltScreenDelta {
                    active: is_active,
                    cols,
                    rows,
                    first_row,
                    changed_rows,
                    cursor,
                }
            })
    };
    strategy.boxed()
}

fn hostile_op() -> BoxedStrategy<pb::DocumentOp> {
    let strategy = {
        // `verification_lost` at any place in a delta, rarely enough that a run has verified
        // blocks for a while before it and often a reset and a snapshot after it (the
        // generator test below counts both).
        let wire = prop_oneof![
            3 => prop_oneof![3 => 0i32..4, 1 => any::<i32>()]
                .prop_map(|reason| Wire::VerificationLost(pb::VerificationLost { reason })),
            12 => (
                proptest::option::weighted(0.9, hostile_info()),
                prop_oneof![1 => Just(Vec::new()), 3 => hostile_id()]
            )
                .prop_map(|(block, after_block)| {
                    Wire::BlockOpened(pb::BlockOpened { block, after_block })
                }),
            9 => hostile_info().prop_map(Wire::BlockChanged),
            3 => hostile_id().prop_map(Wire::BlockRemoved),
            15 => (
                hostile_id(),
                (0u64..6, 0u64..6),
                hostile_count(),
                hostile_rows(),
                hostile_count(),
                hostile_cursor()
            )
                .prop_map(|(block_id, (base_revision, revision), first_row, rows, row_count, cursor)| {
                    Wire::Rows(pb::RowsDelta {
                        block_id,
                        revision,
                        first_row,
                        rows,
                        row_count,
                        cursor,
                        base_revision,
                        cols: 0,
                    })
                }),
            6 => hostile_alt_screen().prop_map(Wire::AltScreen),
            3 => hostile_id().prop_map(Wire::ScrollBlockToTop),
        ];
        proptest::option::weighted(0.95, wire).prop_map(|op| pb::DocumentOp { op })
    };
    strategy.boxed()
}

/// Anything a peer or the UI can do to a view.
///
/// Raw hostile messages are mostly refused at the first check. To reach the code behind the
/// checks, a message marked `repair` is first made well-formed against the view's current
/// state (ids, enum values, ranges, paging), keeping its hostile sizes, counts, and strings;
/// a repaired message must then be accepted.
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
        repair: bool,
        resume: Option<u64>,
        blocks: Vec<pb::BlockInfo>,
        more: bool,
        page: u32,
        total_blocks: u64,
        alt_screen: Option<pb::AltScreenDelta>,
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
    /// A frame, `wait` milliseconds after the last one, or at the view's wake-up when `wake`
    /// is set and there is one. `answer` plays a daemon that answers the frame's subscribe
    /// request, with `blocks` when a snapshot is asked for. `measure` reports laid-out
    /// heights.
    Frame {
        overdraw: u64,
        scroll: i64,
        answer: bool,
        measure: bool,
        blocks: Vec<pb::BlockInfo>,
        wait: u64,
        wake: bool,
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
    /// A height for a revision that may or may not be the block's.
    Measure {
        block: u64,
        revision: u64,
        height: u64,
    },
    Reset,
    End,
}

fn hostile() -> BoxedStrategy<Hostile> {
    let strategy = {
        let seq = || prop_oneof![8 => Just(None), 1 => any::<u64>().prop_map(Some), 1 => (0u64..6).prop_map(Some)];
        let likely = || proptest::bool::weighted(0.8);
        let infos = || proptest::collection::vec(hostile_info(), 0..6);
        prop_oneof![
            8 => (seq(), proptest::bool::weighted(0.95), likely(), proptest::collection::vec(hostile_op(), 0..6))
                .prop_map(|(seq, right_document, repair, ops)| Hostile::Delta { seq, right_document, repair, ops }),
            3 => (
                (proptest::bool::weighted(0.8), likely(), seq(), infos()),
                (any::<bool>(), 0u32..3, hostile_count(), proptest::option::of(hostile_alt_screen())),
            )
                .prop_map(|((snapshot, repair, resume, blocks), (more, page, total_blocks, alt_screen))| {
                    Hostile::Subscribe { snapshot, repair, resume, blocks, more, page, total_blocks, alt_screen }
                }),
            5 => (0usize..8, proptest::bool::weighted(0.2), likely(), proptest::option::weighted(0.3, 0u64..6),
                  proptest::option::weighted(0.3, hostile_count()), hostile_count(), hostile_rows())
                .prop_map(|(pick, made_up, repair, revision, first_row, row_count, rows)| {
                    Hostile::Rows { pick, made_up, repair, revision, first_row, row_count, rows }
                }),
            1 => (0usize..8).prop_map(|pick| Hostile::Failed { pick }),
            8 => (0u64..200, -400i64..400, likely(), any::<bool>(), infos(),
                  prop_oneof![4 => 0u64..40, 1 => 0u64..40_000], any::<bool>())
                .prop_map(|(overdraw, scroll, answer, measure, blocks, wait, wake)| {
                    Hostile::Frame { overdraw, scroll, answer, measure, blocks, wait, wake }
                }),
            1 => (0u32..200, 0u64..30).prop_map(|(cols, row_height)| Hostile::Layout { cols, row_height }),
            1 => (0u64..500).prop_map(Hostile::Height),
            1 => (0u64..6, any::<bool>()).prop_map(|(block, expanded)| Hostile::Expand { block, expanded }),
            1 => (0u64..6, 0u64..5, hostile_count())
                .prop_map(|(block, revision, height)| Hostile::Measure { block, revision, height }),
            2 => Just(Hostile::Reset),
            1 => Just(Hostile::End),
        ]
    };
    strategy.boxed()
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

/// Makes a `BlockInfo` well-formed, keeping its counts, strings, and revision.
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

/// Makes an alt-screen delta fit the view's bounds: few rows, rows inside the screen, no
/// row over the byte cap.
fn repair_alt_screen(alt: &mut pb::AltScreenDelta) {
    alt.rows %= 12;
    alt.first_row = alt.first_row.min(alt.rows);
    alt.changed_rows.truncate((alt.rows - alt.first_row) as usize);
    alt.changed_rows.retain(|row| wire::row_bytes(row) <= MAX_ROW_BYTES);
}

/// Makes every op of a delta well-formed for `view` as it will be when the op is reached.
fn repair_ops(view: &DocumentView, ops: &mut [pb::DocumentOp]) {
    // The block list as the delta changes it.
    let mut blocks = order(view);
    let room = view.limits().max_blocks;
    for op in ops {
        let Some(wire) = &mut op.op else { continue };
        match wire {
            Wire::BlockOpened(opened) => match &mut opened.block {
                // An op without its block cannot be repaired: make it an unknown op.
                None => op.op = None,
                Some(info) => {
                    let id = repair_info(info);
                    if blocks.contains(&id) || blocks.len() >= room {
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
                rows.rows.retain(|row| wire::row_bytes(row) <= MAX_ROW_BYTES);
                if rows.first_row.checked_add(rows.rows.len() as u64).is_none() {
                    rows.first_row = 0;
                }
                rows.row_count = rows.row_count.max(rows.first_row + rows.rows.len() as u64);
                // At or just after the block's revision, so that the rows are not stale, and
                // usually a patch of the revision the view holds.
                if let Some(block) = view.block(id) {
                    if rows.base_revision % 3 != 0 {
                        rows.base_revision = block.revision;
                    }
                    rows.revision = block.revision + rows.revision % 2;
                }
            }
            Wire::AltScreen(alt) => repair_alt_screen(alt),
            // Contract C-1.3: nothing in it can be malformed, whatever its reason says.
            Wire::VerificationLost(_) => {}
        }
    }
}

/// A well-formed one-page snapshot of the distinct blocks among `blocks`, at most `room`.
fn repaired_snapshot(
    resume_seq: u64,
    mut blocks: Vec<pb::BlockInfo>,
    room: usize,
    mut alt_screen: Option<pb::AltScreenDelta>,
) -> pb::DocumentSubscribeResponse {
    let mut seen = Vec::new();
    blocks.retain_mut(|info| {
        let id = repair_info(info);
        let fresh = !seen.contains(&id) && seen.len() < room;
        if fresh {
            seen.push(id);
        }
        fresh
    });
    if let Some(alt) = &mut alt_screen {
        repair_alt_screen(alt);
    }
    pb::DocumentSubscribeResponse { alt_screen, ..snapshot(resume_seq, blocks) }
}

/// Every bound the view promises, read from its memory report.
fn check_bounds(view: &DocumentView, budget: usize) -> Result<(), TestCaseError> {
    let limits = *view.limits();
    let memory = view.memory();
    prop_assert!(memory.blocks <= limits.max_blocks);
    prop_assert!(memory.block_metadata_bytes <= memory.blocks * block_bytes_bound());
    // The strings budget holds; past it a block keeps its kind id and the fixed part of its
    // command metadata.
    let kept = MAX_KIND_ID_BYTES + size_of::<console_domain::CommandMeta>();
    prop_assert!(
        memory.block_string_bytes <= limits.block_string_bytes + memory.blocks * kept,
        "{} bytes of block strings",
        memory.block_string_bytes
    );
    // The cache is within its budget, or holds nothing but the rows on screen.
    prop_assert!(
        memory.row_cache_bytes <= budget || memory.row_cache_bytes == memory.row_cache_pinned_bytes,
        "{} bytes of rows, {} of them on screen, budget {budget}",
        memory.row_cache_bytes,
        memory.row_cache_pinned_bytes
    );
    let alt_rows = view.alt_screen().map_or(0, |alt| alt.grid.len());
    prop_assert!(alt_rows <= MAX_ALT_SCREEN_ROWS as usize);
    prop_assert!(memory.alt_screen_bytes <= alt_screen_bytes_bound(alt_rows));
    prop_assert!(memory.pending_snapshot_blocks <= limits.max_blocks);
    prop_assert!(
        memory.pending_snapshot_bytes <= memory.pending_snapshot_blocks * block_bytes_bound()
    );
    prop_assert!(view.inflight_fetches() <= limits.max_inflight_fetches);
    prop_assert!(memory.fetch_records <= limits.max_inflight_fetches + 4096);
    Ok(())
}

/// Plays `messages` against a view with a small row cache and a small block limit, checking
/// after every one that the view is consistent and within its bounds.
fn play(messages: Vec<Hostile>) -> Result<Reached, TestCaseError> {
    let budget = 600;
    let limits = ViewLimits {
        row_cache_bytes: budget,
        fetch_chunk_rows: 4,
        collapse_limit_rows: 20,
        max_blocks: 5,
        block_string_bytes: 100_000,
        ..limits()
    };
    let mut view = view_with(limits);
    let mut now = T0;
    let mut cols = COLS;
    let mut asked: Vec<pb::BlockRowsRequest> = Vec::new();
    let mut reached = Reached::default();
    // What the view must hold about trust, worked out from the messages alone. `sticky`:
    // a delta carrying `verification_lost` was applied and no snapshot has ended it.
    // `armed`: `connection_reset` was called and neither a replay response nor the op has
    // arrived since, so a snapshot that comes now ends it.
    let (mut sticky, mut armed) = (false, false);
    for message in messages {
        let labels_before: HashMap<BlockId, Trust> = labels(&view).into_iter().collect();
        let (epoch_before, lost_before) = (view.trust_epoch(), sticky);
        // A snapshot this message installed and, when it came in one page, its blocks.
        let mut snapshot_installed = false;
        let mut installed: Option<Vec<pb::BlockInfo>> = None;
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
                let unknown_before = view.stats().unknown_ops;
                let result = view.apply_delta(&delta);
                if result == Ok(DeltaOutcome::Applied) {
                    reached.applied_deltas += 1;
                    // The op is one this build knows: only ops without a body are unknown.
                    let unknown = delta.ops.iter().filter(|op| op.op.is_none()).count() as u64;
                    prop_assert_eq!(view.stats().unknown_ops - unknown_before, unknown);
                    if carries_loss(&delta) {
                        reached.losses += 1;
                        reached.withdrawn += labels_before
                            .values()
                            .filter(|trust| **trust == Trust::Verified)
                            .count() as u64;
                        (sticky, armed) = (true, false);
                    }
                } else {
                    // Refused, duplicate, or gap: the document is untouched.
                    prop_assert_eq!((view.last_seq(), order(&view)), before);
                }
                if repair && right_document {
                    prop_assert!(result.is_ok(), "a well-formed delta was refused: {:?}", result);
                }
            }
            Hostile::Subscribe {
                snapshot,
                repair,
                resume,
                blocks,
                more,
                page,
                total_blocks,
                alt_screen,
            } => {
                let resume_seq = resume.unwrap_or(view.last_seq());
                let response = if repair && snapshot {
                    repaired_snapshot(resume_seq, blocks, limits.max_blocks, alt_screen)
                } else {
                    pb::DocumentSubscribeResponse {
                        snapshot,
                        resume_seq,
                        blocks,
                        more,
                        alt_screen,
                        page,
                        total_blocks,
                    }
                };
                let before = (view.last_seq(), order(&view));
                let was_failed = matches!(view.sync_state(), SyncState::Failed { .. });
                // A replay, taken or not, continues the conversation the view was in.
                if !response.snapshot && !was_failed {
                    armed = false;
                }
                match view.apply_subscribe(&response) {
                    Err(_) => {
                        prop_assert_eq!((view.last_seq(), order(&view)), before);
                        prop_assert!(!view.is_live() && !was_failed);
                        prop_assert!(!(repair && snapshot), "a well-formed snapshot was refused");
                    }
                    // A view that gave up takes nothing until it is reset.
                    Ok(()) if was_failed => {
                        prop_assert_eq!((view.last_seq(), order(&view)), before);
                        let still_failed = matches!(view.sync_state(), SyncState::Failed { .. });
                        prop_assert!(still_failed);
                    }
                    Ok(()) if response.snapshot && !response.more => {
                        reached.snapshots += 1;
                        prop_assert_eq!(view.sync_state(), SyncState::Live);
                        prop_assert_eq!(view.block_count() as u64, response.total_blocks);
                        snapshot_installed = true;
                        if response.page == 0 {
                            installed = Some(response.blocks.clone());
                        }
                    }
                    Ok(()) => {}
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
                    rows.retain(|row| wire::row_bytes(row) <= MAX_ROW_BYTES);
                    rows.truncate(request.max_rows as usize);
                    response.first_row = request.first_row;
                    response.revision = block.map_or(1, |b| b.revision);
                    response.row_count =
                        row_count.max(request.first_row.saturating_add(rows.len() as u64));
                    if request.first_row.checked_add(rows.len() as u64).is_none() {
                        rows.clear();
                    }
                }
                response.rows = rows;
                let discarded = view.stats().discarded_fetches;
                let fruitless = view.stats().fruitless_fetches;
                let result = view.apply_rows(now, &request, &response);
                let stats = view.stats();
                if result.is_ok()
                    && stats.discarded_fetches == discarded
                    && stats.fruitless_fetches == fruitless
                {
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
                    view.fetch_failed(now, &request);
                }
            }
            Hostile::Frame { overdraw, scroll, answer, measure, blocks, wait, wake } => {
                view.scroll_by(scroll);
                now = match view.next_wakeup() {
                    Some(due) if wake => now.max(due),
                    _ => now + ms(wait),
                };
                let plan = view.frame(now, overdraw);
                let top_offset = plan.top_offset;
                let shown: Vec<BlockId> = plan.visible.iter().map(|shown| shown.block.id).collect();
                let mut top = None;
                for shown in &plan.visible {
                    prop_assert!(top <= Some(shown.top), "blocks are in document order");
                    top = Some(shown.top);
                    prop_assert!(shown.rows.end <= shown.block.row_count);
                    prop_assert!(shown.tail_rows.end <= shown.block.row_count);
                    for (number, row) in &shown.loaded {
                        prop_assert!(
                            shown.rows.contains(number) || shown.tail_rows.contains(number)
                        );
                        prop_assert!(row.heap_bytes() <= MAX_ROW_BYTES);
                    }
                }
                let fetched = fetches(&plan.requests);
                let sane =
                    |f: &pb::BlockRowsRequest| (1..=4).contains(&f.max_rows) && f.cols == cols;
                prop_assert!(fetched.iter().all(sane));
                asked.extend(fetched);
                let subscribe = plan.requests.iter().find_map(|request| match request {
                    Request::Subscribe(request) => Some(request.clone()),
                    _ => None,
                });
                prop_assert_eq!(top_offset, view.viewport().top(view.index()));
                // The frame honoured every wake-up that was due: no timer fires at once.
                prop_assert!(view.next_wakeup().is_none_or(|due| due > now));
                if let (true, Some(request)) = (answer, subscribe) {
                    let response = if request.force_snapshot {
                        repaired_snapshot(request.last_seq, blocks, limits.max_blocks, None)
                    } else {
                        replay(request.last_seq)
                    };
                    prop_assert_eq!(view.apply_subscribe(&response), Ok(()));
                    prop_assert_eq!(view.sync_state(), SyncState::Live);
                    if response.snapshot {
                        snapshot_installed = true;
                        installed = Some(response.blocks);
                    } else {
                        armed = false;
                    }
                }
                if measure {
                    // Blocks a snapshot just removed are skipped.
                    super::measure(&mut view, &shown);
                    reached.measured_blocks += shown.len() as u64;
                }
            }
            Hostile::Layout { cols: new_cols, row_height } => {
                cols = new_cols;
                view.set_layout(cols, row_height, key_for(cols, row_height));
            }
            Hostile::Height(height) => view.set_viewport_height(height * ROW),
            Hostile::Expand { block, expanded } => {
                view.set_expanded(bid(block), expanded);
            }
            Hostile::Measure { block, revision, height } => {
                // Accepted only for the block's revision; then it is what the UI measured,
                // so give the height the test UI would.
                let id = bid(block);
                if view.block(id).is_some_and(|b| b.revision == revision) {
                    let height = ui_height(&view, id);
                    prop_assert!(view.set_measured(id, revision, height));
                } else {
                    prop_assert!(!view.set_measured(id, revision, height));
                }
            }
            Hostile::Reset => {
                view.connection_reset();
                asked.clear();
                armed = sticky;
            }
            Hostile::End => view.scroll_to_end(),
        }
        if let Err(broken) = view.validate() {
            return Err(TestCaseError::fail(broken));
        }
        assert_heights_fresh(&view);
        check_bounds(&view, budget)?;

        // Trust (contract C-1.3). Only a snapshot that is the first answer after a reset
        // ends the sticky state; until then no block is verified, whatever was sent.
        if snapshot_installed && sticky && armed {
            (sticky, armed) = (false, false);
            reached.restored += 1;
        }
        let labels_after = labels(&view);
        prop_assert_eq!(view.verification_lost().is_some(), sticky);
        let verified = labels_after.iter().filter(|(_, trust)| *trust == Trust::Verified).count();
        prop_assert!(!sticky || verified == 0, "{} verified blocks after the loss", verified);
        reached.verified += verified as u64;
        // A snapshot's labels are taken as sent, or all withdrawn: never anything else.
        for info in installed.iter().flatten() {
            let id = BlockId::from_bytes(&info.block_id).expect("an installed block's id");
            let sent = info.trust == pb::Trust::Verified as i32;
            let held = view.block(id).expect("an installed block").trust;
            prop_assert_eq!(held == Trust::Verified, sent && !sticky, "label of {}", id);
        }
        // The epoch moves by one exactly when a block held before the message has another
        // label or is gone, or when the sticky state began or ended. So a block that leaves
        // and returns relabelled, in however many messages, is never of the same epoch.
        let labels_now: HashMap<BlockId, Trust> = labels_after.into_iter().collect();
        let moved = sticky != lost_before
            || labels_before.iter().any(|(id, before)| labels_now.get(id) != Some(before));
        prop_assert_eq!(view.trust_epoch(), epoch_before + u64::from(moved));
    }
    let stats = view.stats();
    reached.gaps = stats.gaps;
    reached.duplicates = stats.duplicate_deltas;
    reached.discarded_fetches = stats.discarded_fetches;
    reached.evicted_chunks = stats.evicted_chunks;
    reached.refused_messages = stats.rejected_messages;
    reached.over_budget_frames = stats.frames_over_budget;
    reached.clamped = stats.trust_clamped;
    Ok(reached)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Arbitrary, malformed, and hostile messages never make the view panic, never leave it
    /// inconsistent, and never make it hold more than its limits allow: after every message
    /// `validate` checks the height index, the cache's bookkeeping, and the in-flight cap,
    /// and `check_bounds` checks every part of the memory report against its bound.
    ///
    /// Nor can they put a "verified" label back (contract C-1.3): `verification_lost` comes
    /// at any place in any delta, and once a delta carrying it was applied no block is
    /// verified, whatever deltas and snapshots claim, until `connection_reset` is answered
    /// with a snapshot. And the trust epoch moves exactly when a label on record changes,
    /// a block leaves, or verification is lost or regained.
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
        total.measured_blocks += reached.measured_blocks;
        total.over_budget_frames += reached.over_budget_frames;
        total.losses += reached.losses;
        total.withdrawn += reached.withdrawn;
        total.clamped += reached.clamped;
        total.restored += reached.restored;
        total.verified += reached.verified;
    }
    eprintln!("over 200 hostile runs: {total:?}");
    assert!(total.applied_deltas >= 500, "{total:?}");
    assert!(total.refused_messages >= 200, "{total:?}");
    assert!(total.snapshots >= 50, "{total:?}");
    assert!(total.stored_fetches >= 50, "{total:?}");
    assert!(total.discarded_fetches >= 50, "{total:?}");
    assert!(total.evicted_chunks >= 50, "{total:?}");
    assert!(total.gaps >= 50 && total.duplicates >= 50, "{total:?}");
    assert!(total.measured_blocks >= 100, "{total:?}");
    assert!(total.over_budget_frames >= 20, "{total:?}");
    // Trust: verification is lost while blocks are verified, verified claims follow and are
    // clamped, resets and snapshots end the sticky state, and blocks are verified again.
    assert!(total.losses >= 50, "{total:?}");
    assert!(total.withdrawn >= 50, "{total:?}");
    assert!(total.clamped >= 50, "{total:?}");
    assert!(total.restored >= 20, "{total:?}");
    assert!(total.verified >= 500, "{total:?}");
}

#[test]
fn kinds_used_by_the_generators_are_real() {
    assert_eq!(BlockKind::from_id("console.terminal_output"), Some(BlockKind::TerminalOutput));
    assert_eq!(BlockKind::from_id("console.prompt"), Some(BlockKind::Prompt));
    assert_eq!(BlockKind::from_id("vendor.widget"), None);
}
