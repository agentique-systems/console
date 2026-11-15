//! The oracle property (required test 1 of WP M1-18): a real session engine fed shell-like
//! output, and client models that subscribe, scroll, resize, stall, and reconnect at any
//! time. Every `DocumentView` accepts everything it is sent and ends with the engine's state.

use std::time::Duration;

use console_domain::Timestamp;
use console_render::document::ViewLimits;
use proptest::prelude::*;

use super::client::Client;
use super::{PublisherLimits, Rig, o, v};

/// A piece of PTY output.
fn fragment() -> BoxedStrategy<Vec<u8>> {
    let text = |pattern: &'static str| pattern.prop_map(String::into_bytes).boxed();
    let fixed = |bytes: String| Just(bytes.into_bytes()).boxed();
    prop_oneof![
        // Plain output: words, line breaks, lines longer than any width in play.
        6 => text("[a-z0-9 ./-]{1,30}"),
        4 => fixed("\r\n".into()),
        2 => (20usize..260).prop_map(|len| "wrap-".repeat(len / 5 + 1).into_bytes()).boxed(),
        2 => (1usize..40).prop_map(|lines| "line of output\r\n".repeat(lines).into_bytes()).boxed(),
        1 => fixed("h\u{e9}llo \u{4e2d}\u{6587} \u{1f600} e\u{301}\r\n".into()),
        2 => fixed("\x1b[1;31mred\x1b[0m \x1b[4;38;5;33mblue\x1b[m \x1b[48;2;1;2;3mbg\x1b[m".into()),
        // An open-channel command cycle, whole or in parts.
        3 => fixed([o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat()),
        3 => fixed(o("D;0")),
        1 => fixed(o("D")),
        2 => fixed([o("A"), "$ ".into()].concat()),
        1 => fixed(o("C")),
        // The verified channel, and what makes the verifier give up.
        2 => fixed([v("P"), "> ".into(), v("I"), "ls -l\r\n".into(), v("X;ls -l")].concat()),
        2 => fixed(v("E;0")),
        1 => fixed(v("W;/home/me")),
        1 => fixed(v("!")),
        1 => fixed(v("!;revoked")),
        // Clears.
        1 => fixed("\x1b[2J\x1b[H".into()),
        1 => fixed("\x1b[3J".into()),
        1 => fixed("\x1bc".into()),
        // The cursor, and things that change nothing visible.
        2 => fixed("\x1b[A\x1b[3C".into()),
        1 => fixed("\x1b[H".into()),
        1 => fixed("\x1b[?25l".into()),
        1 => fixed("\x1b[?25h".into()),
        1 => fixed("\x1b[5 q".into()),
        1 => fixed("\r\x1b[K".into()),
        // A full-screen program.
        2 => fixed("\x1b[?1049h\x1b[H~ file\r\n~\r\n-- INSERT --".into()),
        2 => fixed("\x1b[2;3Hedited \x1b[7mtext\x1b[m".into()),
        2 => fixed("\x1b[?1049l".into()),
        // Synchronized updates.
        1 => fixed("\x1b[?2026h".into()),
        1 => fixed("\x1b[?2026l".into()),
    ]
    .boxed()
}

/// PTY output, printed as text in a failing case.
#[derive(Clone)]
struct Bytes(Vec<u8>);

impl std::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "b\"{}\"", self.0.escape_ascii())
    }
}

#[derive(Debug, Clone)]
enum Step {
    Feed(Bytes),
    Resize(u16, u16),
    /// Engine time passes: a synchronized update that is still open ends.
    EngineTick,
    /// A retention policy removes the oldest closed block.
    Evict,
    /// Time passes for the publisher.
    Tick(u16),
    /// A client applies some of what it was sent.
    Deliver(usize, usize),
    /// A client draws a frame and sends its requests.
    Frame(usize),
    Scroll(usize, i16),
    ScrollToEnd(usize),
    SetCols(usize, u32),
    /// The connection is replaced; the view subscribes again from where it was.
    Reconnect(usize),
    /// The connection stops or starts draining.
    Stall(usize, bool),
    /// Everything runs to rest and every client that drains is compared with the engine.
    Check,
}

fn step() -> impl Strategy<Value = Step> {
    let who = 0usize..3;
    prop_oneof![
        12 => fragment().prop_map(|bytes| Step::Feed(Bytes(bytes))),
        1 => (prop_oneof![Just(20u16), Just(31), Just(47), 4u16..90], 2u16..12)
            .prop_map(|(cols, rows)| Step::Resize(cols, rows)),
        1 => Just(Step::EngineTick),
        1 => Just(Step::Evict),
        2 => (0u16..250).prop_map(Step::Tick),
        6 => (who.clone(), 1usize..12).prop_map(|(who, most)| Step::Deliver(who, most)),
        5 => who.clone().prop_map(Step::Frame),
        2 => (who.clone(), -40i16..40).prop_map(|(who, delta)| Step::Scroll(who, delta)),
        1 => who.clone().prop_map(Step::ScrollToEnd),
        1 => (who.clone(), prop_oneof![Just(20u32), Just(31), Just(47), 3u32..120])
            .prop_map(|(who, cols)| Step::SetCols(who, cols)),
        1 => who.clone().prop_map(Step::Reconnect),
        1 => (who, any::<bool>()).prop_map(|(who, stalled)| Step::Stall(who, stalled)),
        1 => Just(Step::Check),
    ]
}

/// One limit: its smallest value, a small one, or the default. The extremes carry weight: a
/// fault that needs two or three limits at their smallest at once (a window of one block,
/// one op per delta, no debounce) must be within reach of a few hundred cases.
fn limit<T: Clone + std::fmt::Debug + 'static>(
    smallest: T,
    small: impl Strategy<Value = T> + 'static,
    default: T,
) -> BoxedStrategy<T> {
    prop_oneof![3 => Just(smallest), 2 => small, 2 => Just(default)].boxed()
}

/// Limits that put the edges within reach of a short session: every limit at its smallest
/// (as a failing case once shrank to), the defaults, or each limit drawn by itself.
fn limits() -> impl Strategy<Value = PublisherLimits> {
    let default = PublisherLimits::default();
    let drawn = (
        (
            limit(1usize, 2usize..12, default.delta_log_len),
            limit(1u32, 2u32..6, default.max_window_blocks),
            limit(1u32, 2u32..9, default.max_rows_per_delta),
            limit(1usize, 2usize..5, default.max_ops_per_delta),
        ),
        (
            limit(1u32, 2u32..12, default.max_fetch_rows),
            limit(1u32, 2u32..4, default.snapshot_page_blocks),
            limit(600usize, Just(4_000usize), default.max_pending_bytes_per_subscriber),
            limit(200usize, Just(4_096usize), default.max_delta_bytes),
        ),
        (
            limit(0u64, 1u64..150, 100),
            limit(0u64, 1u64..40, 20),
            limit(1usize, 2usize..4, default.max_held_snapshots),
        ),
    )
        .prop_map(
            move |(
                (log, window, rows, ops),
                (fetch, page, pending, bytes),
                (debounce, pace, held),
            )| {
                PublisherLimits {
                    delta_log_len: log,
                    max_window_blocks: window,
                    max_rows_per_delta: rows,
                    max_ops_per_delta: ops,
                    max_fetch_rows: fetch,
                    snapshot_page_blocks: page,
                    max_pending_bytes_per_subscriber: pending,
                    max_delta_bytes: bytes,
                    max_fetch_bytes: bytes,
                    snapshot_page_bytes: bytes,
                    width_change_debounce: Duration::from_millis(debounce),
                    private_work_interval: Duration::from_millis(pace),
                    max_held_snapshots: held,
                    ..default
                }
            },
        );
    prop_oneof![2 => Just(default), 2 => Just(smallest_limits()), 6 => drawn]
}

/// How the worker of a session drives the publisher.
#[derive(Debug, Clone, Copy, Default)]
struct Driver {
    /// As the session runtime does: no call to the publisher after an engine call that
    /// produced no event.
    skip_empty: bool,
    /// The publisher reads through the runtime's `EngineAccess`.
    through_access: bool,
    /// Every snapshot is a held one from the first: the copy of the block list, the wait
    /// for a place among the held snapshots, and the deltas worked out from the document
    /// when the log has lost them are what these sessions are about.
    hold: bool,
}

/// How the worker drives the publisher, drawn: one session in four holds its snapshots.
fn driver() -> impl Strategy<Value = Driver> {
    (any::<bool>(), any::<bool>(), proptest::bool::weighted(0.25))
        .prop_map(|(skip_empty, through_access, hold)| Driver { skip_empty, through_access, hold })
}

fn run(limits: PublisherLimits, steps: Vec<Step>, driver: Driver) -> Reached {
    // A held snapshot that takes more than a call to page, while the document changes, ends
    // behind a short log, and the deltas since are worked out from the document.
    let limits = if driver.hold {
        PublisherLimits {
            delta_log_len: limits.delta_log_len.min(2),
            snapshot_page_blocks: limits.snapshot_page_blocks.min(2),
            ..limits
        }
    } else {
        limits
    };
    let mut rig = Rig::new(31, 6, limits);
    rig.skip_empty = driver.skip_empty;
    rig.through_access = driver.through_access;
    if driver.hold {
        rig.publisher.lazy_snapshots = 0;
        rig.publisher.pages_per_call = 1;
    }
    let view_limits = ViewLimits { fetch_chunk_rows: 5, margin_blocks: 2, ..ViewLimits::default() };
    let mut clients: Vec<Client> = [20u32, 31, 47]
        .into_iter()
        .enumerate()
        .map(|(at, cols)| Client::with_limits(at as u64 + 1, rig.document(), cols, view_limits))
        .collect();
    let mut connections = 10;

    fn check(rig: &mut Rig, clients: &mut [Client]) {
        // Rows are in the middle of a change during a synchronized update: end it first.
        rig.engine_tick();
        let mut all: Vec<&mut Client> = clients.iter_mut().collect();
        rig.settle(&mut all);
        for client in clients.iter_mut().filter(|client| !client.stalled) {
            rig.assert_converged(client);
        }
        // A block's revision is a fact of the document: every client that is up to date
        // holds the same one, whatever its width and window.
        let live: Vec<&Client> = clients.iter().filter(|client| !client.stalled).collect();
        if let Some((first, others)) = live.split_first() {
            for position in 0..first.view.block_count() {
                let revision =
                    first.view.block_at(position).map(|block| (block.id, block.revision));
                for other in others {
                    let held =
                        other.view.block_at(position).map(|block| (block.id, block.revision));
                    assert_eq!(held, revision, "block {position}: revisions differ");
                }
            }
        }
    }

    for step in steps {
        match step {
            Step::Feed(bytes) => rig.feed(bytes.0),
            Step::Resize(cols, rows) => rig.resize(cols, rows),
            Step::EngineTick => rig.engine_tick(),
            Step::Evict => {
                rig.evict_first();
            }
            Step::Tick(ms) => rig.with(|publisher, source, now, out| {
                *now = Timestamp(now.0 + u64::from(ms));
                publisher.tick(source, *now, out);
            }),
            Step::Deliver(who, most) => {
                clients[who].take(&mut rig.publisher, &mut rig.out);
                clients[who].deliver(&mut rig.publisher, most);
            }
            Step::Frame(who) => {
                let client = &mut clients[who];
                rig.with(|publisher, source, now, out| {
                    client.take(publisher, out);
                    if !client.stalled {
                        client.frame(publisher, source, *now, out);
                    }
                });
            }
            Step::Scroll(who, delta) => clients[who].view.scroll_by(i64::from(delta)),
            Step::ScrollToEnd(who) => clients[who].view.scroll_to_end(),
            Step::SetCols(who, cols) => clients[who].set_cols(cols),
            Step::Reconnect(who) => {
                connections += 1;
                clients[who].take(&mut rig.publisher, &mut rig.out);
                clients[who].reconnect(&mut rig.publisher, connections);
            }
            Step::Stall(who, stalled) => clients[who].stalled = stalled,
            Step::Check => check(&mut rig, &mut clients),
        }
        // The transport: every message goes to its subscriber's queue, in order.
        for client in &mut clients {
            client.take(&mut rig.publisher, &mut rig.out);
        }
        rig.out.clear();
    }

    // The stream is quiet. Every connection drains, and every view has the engine's state.
    for client in &mut clients {
        client.stalled = false;
    }
    check(&mut rig, &mut clients);
    assert_eq!(rig.publisher.stats().resyncs, 0);
    if rig.lost {
        for client in &clients {
            for position in 0..client.view.block_count() {
                let trust = client.view.block_at(position).map(|block| block.trust);
                assert_eq!(trust, Some(console_domain::Trust::Unverified));
            }
        }
    }
    // Scrolled to the end, each shows the newest rows.
    for client in &mut clients {
        client.view.scroll_to_end();
    }
    check(&mut rig, &mut clients);
    Reached {
        stats: rig.publisher.stats(),
        lost: rig.lost,
        row_responses: clients.iter().map(|client| client.responses.len() as u64).sum(),
        errors: clients.iter().map(|client| u64::from(client.errors)).sum(),
        quiet_calls: rig.quiet_calls,
    }
}

/// What a session exercised.
struct Reached {
    stats: crate::publish::PublisherStats,
    lost: bool,
    row_responses: u64,
    errors: u64,
    /// Engine calls without an event, each checked against the publisher's assumption.
    quiet_calls: u64,
}

/// The generated sessions are only worth their name if they reach the publisher's paths. A
/// fixed batch of them must: replays and snapshots, snapshots started over, slow
/// subscribers, row requests that wait, re-layouts, sequence numbers for one subscriber's
/// own work, and the loss of verification.
#[test]
fn the_generated_sessions_reach_every_path() {
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    let config = Config { cases: 300, failure_persistence: None, ..Config::default() };
    let rng = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
    let mut runner = TestRunner::new_with_rng(config, rng);
    let total = std::cell::RefCell::new((
        crate::publish::PublisherStats::default(),
        0u64,
        0u64,
        0u64,
        0u64,
    ));
    let strategy = (limits(), proptest::collection::vec(step(), 1..90), driver());
    runner
        .run(&strategy, |(limits, steps, driver)| {
            let reached = run(limits, steps, driver);
            let mut total = total.borrow_mut();
            let (sum, stats) = (&mut total.0, reached.stats);
            sum.seqs += stats.seqs;
            sum.idle_seqs += stats.idle_seqs;
            sum.rows += stats.rows;
            sum.coalesced += stats.coalesced;
            sum.snapshots += stats.snapshots;
            sum.snapshot_restarts += stats.snapshot_restarts;
            sum.held_snapshots += stats.held_snapshots;
            sum.diffs += stats.diffs;
            sum.pages += stats.pages;
            sum.replays += stats.replays;
            sum.relayouts += stats.relayouts;
            sum.fetches += stats.fetches;
            sum.deferred_fetches += stats.deferred_fetches;
            total.1 += u64::from(reached.lost);
            total.2 += reached.row_responses;
            total.3 += reached.errors;
            total.4 += reached.quiet_calls;
            Ok(())
        })
        .expect("every session converges");
    let (stats, lost, row_responses, errors, quiet_calls) = *total.borrow();
    println!("{stats:?} lost {lost} row responses {row_responses} errors {errors}");
    println!("quiet engine calls {quiet_calls}");
    assert!(stats.seqs > 3_000, "{stats:?}");
    assert!(stats.rows > 10_000, "{stats:?}");
    assert!(stats.replays > 50 && stats.snapshots > 300, "{stats:?}");
    assert!(stats.pages > stats.snapshots, "paged snapshots: {stats:?}");
    assert!(stats.snapshot_restarts > 3, "{stats:?}");
    assert!(stats.held_snapshots > 50 && stats.diffs > 5, "{stats:?}");
    assert!(stats.coalesced > 50, "{stats:?}");
    assert!(stats.idle_seqs > 50, "{stats:?}");
    assert!(stats.relayouts > 50, "{stats:?}");
    assert!(stats.fetches > 500 && row_responses > 500, "{stats:?}");
    assert!(stats.deferred_fetches > 20, "{stats:?}");
    assert!(lost > 5, "verification lost in {lost} sessions");
    // Engine calls without an event were held to the publisher's assumption about them.
    assert!(quiet_calls > 1_000, "{quiet_calls} engine calls without an event");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(1500), ..ProptestConfig::default() })]

    /// 1,500 sessions by default (times `PUBLISH_TEST_SCALE`), after the saved seeds.
    ///
    /// The views are judged on what they are told as well as on where they end: a stream
    /// that claims the cursor for a closed block, or leaves a claim standing, fails at once
    /// (`Client::note_cursors`). Comparing end states alone let 17,000 sessions pass a
    /// publisher that announced a closed block with the cursor whenever a block closed
    /// during a synchronized update: the end of the update withdrew the claim, and only a
    /// re-layout result built in between and sent after the withdrawal left a difference
    /// at the end (a block closing and a width change taking effect within one update, and a
    /// re-layout still unsent when it ends). Following the claims finds the fault in about
    /// 30 cases.
    #[test]
    fn every_view_accepts_everything_and_converges_to_the_engine(
        limits in limits(),
        steps in proptest::collection::vec(step(), 1..90),
        driver in driver(),
    ) {
        run(limits, steps, driver);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: super::cases(200), ..ProptestConfig::default() })]

    /// Longer sessions with the default limits: more blocks, more rows per block.
    #[test]
    fn long_sessions_converge(
        steps in proptest::collection::vec(step(), 150..400),
        driver in driver(),
    ) {
        run(PublisherLimits::default(), steps, driver);
    }
}

#[test]
fn a_scripted_session_with_every_kind_of_event_converges() {
    let feed = |text: String| Step::Feed(Bytes(text.into_bytes()));
    let steps = vec![
        Step::Frame(0),
        feed([v("P"), "> ".into(), v("I"), "ls -l\r\n".into(), v("X;ls -l")].concat()),
        feed("total 3\r\nfile one\r\nfile two\r\n".into()),
        Step::Deliver(0, 100),
        Step::Frame(0),
        Step::Frame(1),
        feed(v("E;0")),
        feed([o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat()),
        feed("wrap-".repeat(40)),
        Step::Check,
        Step::Stall(1, true),
        feed("line of output\r\n".repeat(30)),
        Step::Resize(47, 8),
        feed("\x1b[?1049h\x1b[H~ file\r\n~".into()),
        Step::Check,
        Step::SetCols(0, 12),
        Step::Frame(2),
        feed("\x1b[?1049l".into()),
        feed(o("D;0")),
        Step::Evict,
        Step::Reconnect(0),
        feed(v("!")),
        feed("after the loss\r\n".into()),
        Step::Check,
        Step::Stall(1, false),
        Step::Scroll(2, -30),
        Step::Check,
    ];
    for hold in [false, true] {
        let driver = Driver { skip_empty: true, through_access: true, hold };
        run(PublisherLimits::default(), steps.clone(), driver);
        run(smallest_limits(), steps.clone(), driver);
    }
}

/// The limits a failing case of the property shrank to: one record in the log, a window of
/// one block, one row and one op per delta, pages of two blocks, no debounce.
fn smallest_limits() -> PublisherLimits {
    PublisherLimits {
        delta_log_len: 1,
        max_window_blocks: 1,
        max_rows_per_delta: 1,
        max_delta_bytes: 200,
        max_ops_per_delta: 1,
        max_fetch_rows: 1,
        max_fetch_bytes: 200,
        max_pending_bytes_per_subscriber: 600,
        snapshot_page_blocks: 2,
        snapshot_page_bytes: 200,
        width_change_debounce: Duration::ZERO,
        ..PublisherLimits::default()
    }
}

#[test]
fn a_block_that_closes_during_a_synchronized_update_does_not_keep_the_cursor() {
    // Found by the property on `main` (seed in `proptest-regressions`). A command runs; a
    // synchronized update starts; client 0 changes its width (no debounce); the verifier
    // gives up, which ends the command and closes its blocks while the update is still open.
    // What `main` sent client 0, traced:
    //   delta 9:  rows (cols 20) + block_changed(finished) of the command block, both with
    //             the cursor: the announced cursor stood (synchronized update) on a block
    //             that had closed.
    //   tick:     the width takes effect; the re-layout reads the block's metadata, cursor
    //             included, and keeps it until it fills a delta.
    //   delta 11: the update ends, the cursor is read again (none): block_changed without it.
    //   delta 12: the re-layout result from the tick: block_changed with the cursor again.
    // The view ended with the cursor on a closed block; the engine has none. Fixed by: the
    // announced cursor goes when its block closes, and only an open block's metadata
    // carries it, so nothing built earlier and sent later can claim it.
    let feed = |text: String| Step::Feed(Bytes(text.into_bytes()));
    let steps = vec![
        feed("a".into()),
        feed("a".into()),
        feed([o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat()),
        Step::Check,
        feed("wrap-".repeat(9)),
        feed("\x1b[?2026h".into()),
        Step::SetCols(0, 31),
        Step::Frame(0),
        feed(v("!")),
        Step::Tick(0),
    ];
    for driver in [
        Driver::default(),
        Driver { skip_empty: true, through_access: false, hold: false },
        Driver { skip_empty: true, through_access: true, hold: false },
        Driver { skip_empty: false, through_access: false, hold: true },
    ] {
        run(smallest_limits(), steps.clone(), driver);
        run(PublisherLimits::default(), steps.clone(), driver);
    }
}

#[test]
fn a_block_that_closes_while_the_cursor_stands_is_announced_without_it() {
    // The first half of the fault above, with the default limits: the shortest case the
    // property finds against `main` once the test client follows every claim of the cursor
    // (after 29 cases). The command block holds the cursor; a synchronized update starts; the
    // next prompt closes the command block while the update is open. The delta that closes
    // it must not say that it holds the cursor (on `main` it did, and only the end of the
    // update withdrew it).
    let feed = |text: String| Step::Feed(Bytes(text.into_bytes()));
    let command = [o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat();
    let steps = vec![
        feed("0".into()),
        feed(command.clone()),
        Step::Frame(0),
        feed("\x1b[?2026h".into()),
        feed(command),
    ];
    let hold = Driver { skip_empty: true, through_access: true, hold: true };
    for driver in [Driver::default(), hold] {
        run(PublisherLimits::default(), steps.clone(), driver);
        run(smallest_limits(), steps.clone(), driver);
    }
}

#[test]
fn deltas_worked_out_after_a_held_snapshot_start_from_what_the_subscriber_was_sent() {
    // Found by the review's stress run of the property (seed in `proptest-regressions`).
    // Traced: client 2 was sent a held snapshot at number 2 and then deltas 3 to 5 worked
    // out from the document (the log had lost them): delta 5 opened a block that the log's
    // record 6 opens. The client reconnected with `last_seq` 5 and was replayed from the
    // log: record 6 opened the block a second time, and the view refused it as a
    // duplicate. Up to the number a plan leads to, a number does not mean the same state
    // to every subscriber; no replay starts below it now. (The other fault the review
    // named, a plan that starts from the snapshot's list instead of what the deltas from
    // the log told the subscriber, is `progress::a_plan_starts_from_the_deltas_…`.)
    let feed = |text: String| Step::Feed(Bytes(text.into_bytes()));
    let clear = || feed("\x1b[2J\x1b[H".into());
    let steps = vec![
        feed([v("P"), "> ".into(), v("I"), "ls -l\r\n".into(), v("X;ls -l")].concat()),
        clear(),
        Step::Frame(2),
        clear(),
        Step::Resize(20, 2),
        feed(v("E;0")),
        feed("\x1b[?1049l".into()),
        Step::Tick(0),
        feed([o("A"), "$ ".into(), o("B"), "make\r\n".into(), o("C")].concat()),
        Step::EngineTick,
        feed(o("D;0")),
        Step::Tick(0),
        Step::Deliver(2, 6),
        Step::Reconnect(2),
        Step::Tick(0),
    ];
    let limits = PublisherLimits {
        delta_log_len: 2,
        max_window_blocks: 1,
        max_rows_per_delta: 1,
        max_delta_bytes: 200,
        max_fetch_rows: 1,
        max_fetch_bytes: 200,
        max_pending_bytes_per_subscriber: 600,
        snapshot_page_blocks: 1,
        snapshot_page_bytes: 200,
        width_change_debounce: Duration::ZERO,
        private_work_interval: Duration::ZERO,
        max_held_snapshots: 1,
        ..PublisherLimits::default()
    };
    for driver in [
        Driver { skip_empty: false, through_access: false, hold: true },
        Driver { skip_empty: true, through_access: true, hold: true },
    ] {
        run(limits, steps.clone(), driver);
    }
}
