//! Required test 10 (spec §2.4 M-07): how many frames are drawn while time passes and
//! nothing arrives. A frame is counted by `SessionViewStats::draws`; animation frames are
//! counted by `Window::simulate_next_frame` and must never be asked for; frames the view
//! asks itself for (`SessionViewStats::self_requested_frames`: a size to confirm, a height to
//! correct) must not occur while it is idle, so that a bounded burst of them cannot pass for
//! rest.

use console_domain::Timestamp;
use console_protocol::pb;
use console_render::document::{FETCH_RETRY_BASE, Request};
use console_ui::blocks::header_id;
use console_ui::session::{SessionMessage, SessionRequest, SessionViewOptions};
use gpui::TestAppContext;

use super::fake::{Block, Daemon, STARTED_MS, bid, cursor};
use super::{Answers, Fixture, PANE, options, shown};

/// Draws of the view so far.
fn draws(t: &Fixture) -> u64 {
    t.stats().draws
}

/// Lets `ms` milliseconds pass while nothing arrives. Whatever the timers draw meanwhile, no
/// animation frame is asked for, and the view asks itself for no frame.
#[track_caller]
fn idle(t: &mut Fixture, ms: u64) {
    let before = t.stats().self_requested_frames;
    assert_eq!(t.pass_time(ms), 0, "an animation frame was asked for");
    let asked = t.stats().self_requested_frames - before;
    assert_eq!(asked, 0, "the view asked itself for {asked} frames while idle");
}

/// A history that is longer than the pane, with finished commands in it.
fn quiet_history() -> Vec<Block> {
    (1..=40)
        .map(
            |n| {
                if n % 5 == 0 { Block::command(n, "true", &["ok"]) } else { Block::generated(n, 4) }
            },
        )
        .collect()
}

// (a) A quiet live session.
#[gpui::test]
fn a_quiet_session_draws_nothing(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, Daemon::with(quiet_history()));
    assert!(t.frame().blocks.iter().any(|block| block.header.is_some()), "headers are on screen");
    let before = t.stats();

    // Ten minutes: no frame, no animation frame, no request, no timer.
    idle(&mut t, 600_000);
    let after = t.stats();
    assert_eq!(after.draws, before.draws);
    assert_eq!(after.requests_sent, before.requests_sent);
    assert_eq!(after.wakeups_armed, 0);

    // The same while the user reads further up, with "jump to bottom" on screen.
    t.wheel(150.);
    assert!(t.frame().jump_to_bottom);
    let before = draws(&t);
    idle(&mut t, 60_000);
    assert_eq!(draws(&t), before);

    // Control: the harness does see a frame when there is a reason for one.
    let message = t.daemon.open(Block::output(99, &["news"]));
    t.deliver(message);
    assert!(draws(&t) > before);
}

// (b) A running command on screen, and (c) the same command scrolled out of view.
#[gpui::test]
fn a_running_header_ticks_once_per_second_only_while_it_is_on_screen(cx: &mut TestAppContext) {
    // The command started 300 ms before the view was created, and is the first block of a
    // long history.
    let mut blocks = vec![Block::running(1, "cargo build", &["Compiling"])];
    blocks.extend((2..=40).map(|n| Block::generated(n, 4)));
    let options = SessionViewOptions { wall_clock: Some(Timestamp(STARTED_MS + 300)), ..options() };
    let mut t = Fixture::open_with(cx, Daemon::with(blocks), options, PANE, Answers::All);

    // (c) The pane follows the end: the running command is far above it. Nothing ticks.
    assert!(t.bounds(header_id(bid(1))).is_none());
    let before = draws(&t);
    idle(&mut t, 5_000);
    assert_eq!(draws(&t), before, "a running block that is not on screen draws nothing");

    // (b) Scrolled to the top: the header is on screen and is drawn again when each second
    // of the running time begins, and at no other time.
    t.view(|view, _, cx| view.scroll_to_top(cx));
    assert!(t.bounds(header_id(bid(1))).is_some());
    let shown_at = shown(&t.frame(), bid(1)).header.clone().unwrap().duration.clone();
    assert_eq!(shown_at.as_deref(), Some("5 s"), "five seconds have passed");
    let before = draws(&t);
    idle(&mut t, 10_000);
    assert_eq!(draws(&t) - before, 10, "one frame per second of running time");
    let header = shown(&t.frame(), bid(1)).header.clone().unwrap();
    assert_eq!(header.duration.as_deref(), Some("15 s"), "the running time is content");

    // (c) again, the hard case: the header is just above the pane, inside the overdraw.
    let height = t.bounds(header_id(bid(1))).unwrap().size.height;
    t.wheel(-(f32::from(height) + 3.));
    assert!(t.bounds(header_id(bid(1))).is_none());
    assert_eq!(t.frame().blocks[0].id, bid(1), "its rows still show");
    let before = draws(&t);
    idle(&mut t, 5_000);
    assert_eq!(draws(&t), before, "a header that is scrolled away has no timer");

    // The command ends while its header is on screen: the ticking stops.
    t.wheel(100.);
    assert!(t.bounds(header_id(bid(1))).is_some());
    let message = t.daemon.finish(bid(1), 0, 21);
    t.deliver(message);
    let before = draws(&t);
    idle(&mut t, 5_000);
    assert_eq!(draws(&t), before);
}

// (d) A row fetch that failed: one wake-up, at the time the model names.
#[gpui::test]
fn a_failed_fetch_is_retried_by_one_wakeup(cx: &mut TestAppContext) {
    let daemon = Daemon::with(vec![Block::generated(1, 6)]);
    let mut t = Fixture::open_with(cx, daemon, options(), PANE, Answers::HoldRows);
    assert_eq!(t.held.len(), 1, "one chunk of rows was asked for");
    assert_eq!(t.stats().wakeups_armed, 0, "a request in flight needs no timer");

    // The request fails. The rows stay placeholders, and one timer is armed.
    let failed = t.held.remove(0);
    t.deliver(SessionMessage::RowsFailed(failed.clone()));
    assert_eq!(t.stats().wakeups_armed, 1);
    assert!(t.held.is_empty(), "not asked again at once");
    let rows = shown(&t.frame(), bid(1)).rows.clone().unwrap();
    assert_eq!(rows.missing, 6);

    // Nothing happens until the wait is over; then exactly one frame, which asks again.
    let wait = u64::try_from(FETCH_RETRY_BASE.as_millis()).unwrap();
    let before = draws(&t);
    idle(&mut t, wait - 100);
    assert_eq!(draws(&t), before, "no frame before the wake-up");
    idle(&mut t, 100);
    assert_eq!(draws(&t), before + 1, "one frame at the wake-up");
    assert_eq!(t.held, [failed], "the same rows are asked for again");

    // That request is in flight: the view waits for the transport, without a timer.
    let before = t.stats();
    idle(&mut t, 60_000);
    assert_eq!(t.stats().draws, before.draws);
    assert_eq!(t.stats().wakeups_armed, before.wakeups_armed);

    // It is answered: the rows are there, and the view is idle.
    t.release_rows();
    assert_eq!(shown(&t.frame(), bid(1)).rows.as_ref().unwrap().missing, 0);
    let before = draws(&t);
    idle(&mut t, 60_000);
    assert_eq!(draws(&t), before);
    let fetches = t
        .sent()
        .iter()
        .filter(|request| matches!(request, SessionRequest::Document(Request::FetchRows(_))))
        .count();
    assert_eq!(fetches, 2);
}

/// A prompt that holds the cursor, at the end of a short document.
fn with_cursor() -> Daemon {
    let prompt = Block::prompt(2, "$ ").with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(cursor(2, 0));
    });
    Daemon::with(vec![Block::command(1, "true", &["ok"]), prompt])
}

// (e) The cursor blinks while the terminal has the focus, and only then.
#[gpui::test]
fn the_cursor_blinks_only_while_the_terminal_has_the_focus(cx: &mut TestAppContext) {
    let options = SessionViewOptions { cursor_blink: true, ..options() };
    let mut t = Fixture::open_with(cx, with_cursor(), options, PANE, Answers::All);
    let cursor_of =
        |t: &Fixture| shown(&t.frame(), bid(2)).rows.clone().unwrap().snapshot.cursor.unwrap();

    // Without the focus: a hollow block that stands still.
    let before = draws(&t);
    idle(&mut t, 5_000);
    assert_eq!(draws(&t), before, "an unfocused cursor draws nothing");
    assert!(cursor_of(&t).visible);

    // With the focus: one frame per half second, the cursor on and off, and never an
    // animation frame.
    t.focus();
    let before = draws(&t);
    let mut phases = Vec::new();
    for _ in 0..6 {
        idle(&mut t, 500);
        phases.push(cursor_of(&t).visible);
    }
    assert_eq!(draws(&t) - before, 6, "one frame per blink phase");
    assert_eq!(phases, [false, true, false, true, false, true]);

    // The window is no longer the active one: the blinking stops, in the "on" phase.
    t.cx.deactivate_window();
    t.settle();
    let before = draws(&t);
    idle(&mut t, 5_000);
    assert_eq!(draws(&t), before);
    assert!(cursor_of(&t).visible);
}

#[gpui::test]
fn a_cursor_that_is_set_not_to_blink_draws_nothing(cx: &mut TestAppContext) {
    // `cursor_blink: false`, the setting M-07 is measured with.
    let mut t = Fixture::open(cx, with_cursor());
    t.focus();
    let before = draws(&t);
    idle(&mut t, 10_000);
    assert_eq!(draws(&t), before);
}

// (f) Reduced motion.
#[gpui::test]
fn reduced_motion_stops_the_blink(cx: &mut TestAppContext) {
    let options = SessionViewOptions { cursor_blink: true, ..options() };
    let mut t = Fixture::open_with(cx, with_cursor(), options, PANE, Answers::All);
    t.cx.update(|_, cx| cx.set_reduce_motion(true));
    t.focus();
    let before = draws(&t);
    idle(&mut t, 5_000);
    assert_eq!(draws(&t), before, "no motion, no frames");
    let cursor = shown(&t.frame(), bid(2)).rows.clone().unwrap().snapshot.cursor.unwrap();
    assert!(cursor.visible, "the cursor stands, in its \"on\" phase");

    // Motion is allowed again: the blink starts with the next frame.
    t.cx.update(|_, cx| cx.set_reduce_motion(false));
    t.settle();
    let message = t.daemon.append(bid(2), &[], Some(cursor_at_end()));
    t.deliver(message);
    let before = draws(&t);
    idle(&mut t, 2_000);
    assert_eq!(draws(&t) - before, 4);
}

fn cursor_at_end() -> pb::Cursor {
    cursor(3, 0)
}
