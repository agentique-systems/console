//! Rules from the review of the work package: trust that changes without a revision, a size
//! that settles after a long drag, what a header may offer, where the mouse goes, passthrough,
//! typing outside the terminal, a transport that answers at once, and what a dropped view
//! leaves behind.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use console_domain::BlockKind;
use console_input::{MouseMode, TerminalModes};
use console_protocol::pb;
use console_render::document::{Request, SyncState, VerificationLostReason, ViewLimits};
use console_ui::blocks::{BlockAction, HeaderPart, action_id, error_block_id, header_id, part_id};
use console_ui::session::{
    SessionMessage, SessionRequest, SessionTransport, SessionView, SessionViewEvent,
    SessionViewOptions, default_key_bindings, notes_id, trust_status_id, verification_lost_text,
};
use console_ui::terminal::grid_size_for;
use gpui::{
    AsyncApp, Focusable, Keystroke, Modifiers, MouseButton, TestAppContext, VisualTestContext,
    WeakEntity, point, prelude::*, px, size,
};

use super::fake::{Block, Daemon, bid, cursor};
use super::{Answers, Fixture, Host, PANE, limits, options, rows_text, shown};

fn history(blocks: u64) -> Daemon {
    Daemon::with((1..=blocks).map(|n| Block::generated(n, 5)).collect())
}

// --- trust (spec §5.2, §13.1; contract C-1.3) ----------------------------------------------------

/// A prompt, a finished command and a running one, all verified.
fn verified_session() -> Daemon {
    Daemon::with(vec![
        Block::prompt(1, "$ cargo test"),
        Block::command(2, "cargo test", &["ok"]),
        Block::running(3, "cargo build", &["Compiling"]),
    ])
}

#[track_caller]
fn assert_trust(t: &mut Fixture, unverified: bool) {
    let frame = t.frame();
    for block in [bid(2), bid(3)] {
        let header = shown(&frame, block).header.clone().expect("a command has a header");
        assert_eq!(header.unverified, unverified, "block {block}: {}", header.label);
        assert_eq!(header.label.contains("unverified"), unverified, "{}", header.label);
        assert_eq!(
            t.bounds(part_id(block, HeaderPart::TrustBadge)).is_some(),
            unverified,
            "the badge of block {block}"
        );
    }
}

#[gpui::test]
fn a_snapshot_that_downgrades_trust_at_the_same_revision_shows_in_the_next_frame(
    cx: &mut TestAppContext,
) {
    let mut t = Fixture::open(cx, verified_session());
    assert_trust(&mut t, false);
    let revisions = |t: &Fixture| {
        t.session.read_with(&t.cx, |view, _| {
            [bid(2), bid(3)].map(|block| view.document().block(block).map(|view| view.revision))
        })
    };
    let before = revisions(&t);

    // The daemon's blocks lose their trust and keep their revisions; a snapshot says so.
    for block in &mut t.daemon.blocks {
        block.info.trust = pb::Trust::Unverified as i32;
    }
    let frames = t.stats().frames;
    let snapshot = t.daemon.snapshot();
    // Before anything else arrives or is answered, the header says "unverified": the frame
    // that follows the snapshot derives it anew (the badge makes the header a little taller,
    // which that frame corrects with one more).
    let derived = t.stats().contents_built;
    t.receive(snapshot);
    let drawn = t.stats().frames - frames;
    assert!((1..=2).contains(&drawn), "{drawn} frames");
    assert!(t.stats().contents_built > derived, "the kept content was not shown again");
    assert_eq!(revisions(&t), before, "no revision changed");
    assert_trust(&mut t, true);
    // And so does every frame after it.
    t.settle();
    assert_trust(&mut t, true);
    assert_eq!(revisions(&t), before);
}

#[gpui::test]
fn verification_lost_downgrades_every_header_on_screen(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, verified_session());
    assert_trust(&mut t, false);

    let model = |t: &Fixture| {
        t.session.read_with(&t.cx, |view, _| {
            let document = view.document();
            let revisions = [bid(2), bid(3)].map(|block| document.block(block).unwrap().revision);
            (document.sync_state(), document.verification_lost(), document.trust_epoch(), revisions)
        })
    };
    let (_, lost_before, epoch_before, revisions_before) = model(&t);
    assert_eq!(lost_before, None);
    assert_eq!(t.frame().verification_lost, None);
    assert!(t.bounds(trust_status_id(t.daemon.document)).is_none());

    // Contract C-1.3: the model applies the op in place. Nothing is refused and no snapshot
    // is asked for; no revision changes; the view stays live. The frame that follows the
    // delta already says "unverified" on every header (the badge makes a header a little
    // taller, which that frame corrects with one more).
    let (sent, frames) = (t.sent().len(), t.stats().frames);
    let lost = t.daemon.lose_verification();
    t.receive(lost);
    t.cx.run_until_parked();
    let drawn = t.stats().frames - frames;
    assert!((1..=2).contains(&drawn), "{drawn} frames");
    assert_trust(&mut t, true);
    assert_eq!(t.outbox.since(sent), [], "applied in place: no snapshot is asked for");
    let (state, lost, epoch, revisions) = model(&t);
    assert_eq!(state, SyncState::Live);
    assert_eq!(lost, Some(VerificationLostReason::ConflictingHello));
    assert_eq!(revisions, revisions_before, "no revision changed");
    assert_ne!(epoch, epoch_before, "the model says that labels changed");

    // The status line says what happened to the whole session, and why: text, and the
    // name of a status node. The sync status has nothing to say.
    let expected = verification_lost_text(VerificationLostReason::ConflictingHello);
    assert!(expected.contains("a second program announced itself as its shell"));
    assert_eq!(t.frame().verification_lost.as_deref(), Some(expected));
    assert_eq!(t.frame().status, None);
    let line = t.bounds(trust_status_id(t.daemon.document)).expect("the line is painted");
    assert_eq!((line.left(), line.top(), line.size.width), (px(0.), px(0.), PANE.width));

    // It stays that way: later frames, later output, and a block that opens claiming to be
    // verified change nothing about it.
    let message = t.daemon.append(bid(3), &["Compiling more"], None);
    t.deliver(message);
    let message = t.daemon.open(Block::command(4, "echo trust me", &["trust me"]));
    t.deliver(message);
    t.wheel(20.);
    t.wheel(-20.);
    assert_trust(&mut t, true);
    let claimed = shown(&t.frame(), bid(4)).header.clone().unwrap();
    assert!(claimed.unverified, "a later claim of \"verified\" is not shown as verified");
    assert_eq!(t.frame().verification_lost.as_deref(), Some(expected));

    // A reconnect that continues the conversation (a replay) keeps the line. (After one that
    // is answered with a snapshot the model no longer has the reason: the lasting fact is
    // the session's info, which the owner of the view shows.)
    t.deliver(SessionMessage::ConnectionReset);
    assert_eq!(model(&t).0, SyncState::Live);
    assert_eq!(t.frame().verification_lost.as_deref(), Some(expected));
    assert_trust(&mut t, true);
}

// --- size (spec §5.5 item 6) -----------------------------------------------------------------------

#[gpui::test]
fn a_drag_through_twelve_sizes_sends_one_resize_for_the_last(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(40));
    let metrics = t.metrics();
    let first = grid_size_for(PANE, &metrics);
    assert_eq!(t.resizes(), [first]);

    // Twelve draws in a row, each with another size; then the pane rests at the last one.
    let sizes: Vec<_> = (1..=12)
        .map(|step| size(px(800. - 24. * step as f32), px(600. - 9. * step as f32)))
        .collect();
    let grids: Vec<_> = sizes.iter().map(|pane| grid_size_for(*pane, &metrics)).collect();
    assert!(grids.windows(2).all(|pair| pair[0] != pair[1]), "every size is another grid");
    let sent = t.sent().len();
    t.drag(&sizes);

    let last = grids[11];
    assert_eq!(t.resizes(), [first, last], "one resize, for the size the pane rests at");
    assert_eq!(t.frame().size, Some(last));
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.grid_size()), Some(last));
    // The model has the last width too, and no width in between was asked for.
    let widths: Vec<u32> = t
        .outbox
        .since(sent)
        .iter()
        .filter_map(|request| match request {
            SessionRequest::Document(Request::SetWindow(window)) => Some(window.cols),
            SessionRequest::Document(Request::FetchRows(fetch)) => Some(fetch.cols),
            _ => None,
        })
        .collect();
    assert!(
        !widths.is_empty() && widths.iter().all(|cols| *cols == u32::from(last.0)),
        "{widths:?}"
    );

    // And the view is at rest again.
    let before = t.stats();
    assert_eq!(t.pass_time(2_000), 0);
    assert_eq!(t.stats().draws, before.draws);
}

// --- what a header offers (spec §4.6) ---------------------------------------------------------------

#[gpui::test]
fn a_cut_command_is_marked_and_neither_copied_nor_rerun(cx: &mut TestAppContext) {
    // The second command is longer than the model keeps (64 KiB): what the view has is not
    // the command that ran.
    let long = format!("echo {}", "x".repeat(70_000));
    let daemon = Daemon::with(vec![
        Block::command(1, "echo whole", &["whole"]),
        Block::command(2, &long, &["cut"]),
    ]);
    let mut t = Fixture::open(cx, daemon);
    let cut = t.session.read_with(&t.cx, |view, _| {
        [bid(1), bid(2)].map(|block| view.document().block(block).unwrap().truncated.command)
    });
    assert_eq!(cut, [false, true], "the model says which command was cut");

    let frame = t.frame();
    let whole = shown(&frame, bid(1));
    assert!(whole.notes.is_empty());
    let offered = &whole.header.as_ref().unwrap().actions;
    assert!(offered.contains(&BlockAction::CopyCommand) && offered.contains(&BlockAction::Rerun));

    let block = shown(&frame, bid(2));
    let header = block.header.as_ref().unwrap();
    assert!(!header.actions.contains(&BlockAction::CopyCommand), "{:?}", header.actions);
    assert!(!header.actions.contains(&BlockAction::Rerun), "{:?}", header.actions);
    for kept in [BlockAction::CopyOutput, BlockAction::Bookmark, BlockAction::Export] {
        assert!(header.actions.contains(&kept), "{kept:?}");
    }
    // It says so, in words, under the header.
    assert_eq!(
        block.notes,
        ["The command text is cut short; copying and rerunning it are not offered."]
    );
    assert!(t.bounds(notes_id(bid(2))).is_some(), "the note is painted");
    assert!(t.bounds(notes_id(bid(1))).is_none());

    // The buttons are not there to be pressed; the others are, and work.
    for missing in [BlockAction::CopyCommand, BlockAction::Rerun] {
        assert!(t.bounds(action_id(bid(2), missing)).is_none(), "{missing:?} is painted");
        assert!(t.bounds(action_id(bid(1), missing)).is_some());
    }
    let sent = t.sent().len();
    let button = t.bounds(action_id(bid(2), BlockAction::CopyOutput)).unwrap();
    t.cx.simulate_click(button.center(), Modifiers::none());
    t.settle();
    assert_eq!(
        t.outbox.since(sent),
        [SessionRequest::Action { block: bid(2), action: BlockAction::CopyOutput }]
    );
}

#[gpui::test]
fn collapsing_is_offered_only_where_the_model_collapses(cx: &mut TestAppContext) {
    let rows = |rows: u64| {
        move |info: &mut pb::BlockInfo| {
            info.row_count = rows;
            info.line_count = rows;
        }
    };
    // The limit of the tests is 20 rows. A short command; a long one; a long one that still
    // runs; and a command whose long output is a block of its own.
    let output = Block::generated(5, 30).with(|info| info.parent_id = bid(4).to_bytes().to_vec());
    let daemon = Daemon::with(vec![
        Block::command(1, "short", &[]).with(rows(3)),
        Block::command(2, "long", &[]).with(rows(30)),
        Block::running(3, "long and running", &[]).with(rows(30)),
        Block::command(4, "long output", &[]),
        output,
    ]);
    let mut t = Fixture::open(cx, daemon);
    t.view(|view, _, cx| view.scroll_to_top(cx));
    // Whether the header of `block` offers the toggle; what it offers is what is painted (an
    // element that is not painted has no node in the accessibility tree and is no tab stop).
    let offers = |t: &mut Fixture, block| {
        let frame = t.frame();
        let header = shown(&frame, block).header.clone().expect("on screen");
        let offered = header.actions.contains(&BlockAction::ToggleCollapse);
        let painted = t.bounds(action_id(block, BlockAction::ToggleCollapse)).is_some();
        assert_eq!(painted, offered, "block {block}: the toggle button");
        offered
    };

    assert!(!offers(&mut t, bid(1)), "a block the model does not collapse has nothing to toggle");
    assert!(offers(&mut t, bid(2)), "a collapsed block can be expanded");
    assert_eq!(shown(&t.frame(), bid(2)).hidden_rows, Some(24));

    // The focus order has no stop for a toggle that is not there: from the first header the
    // next stop is "Copy command"; on the second header it is the toggle.
    t.focus();
    let focused = |t: &mut Fixture| t.cx.update(|window, cx| window.focused(cx));
    let activate = |t: &mut Fixture| {
        let sent = t.sent().len();
        t.keys("tab");
        t.press("enter");
        t.outbox.since(sent)
    };
    t.keys("f6");
    let forwarded = |block, action| vec![SessionRequest::Action { block, action }];
    assert_eq!(activate(&mut t), forwarded(bid(1), BlockAction::CopyCommand));
    let rest =
        [BlockAction::CopyOutput, BlockAction::Rerun, BlockAction::Bookmark, BlockAction::Export];
    for action in rest {
        assert_eq!(activate(&mut t), forwarded(bid(1), action));
    }
    t.keys("tab");
    let second_header = focused(&mut t).expect("the header of the second block");
    // Its first stop is the toggle: Enter expands the block, here, and forwards nothing.
    // (What goes out is the request for the rows that were hidden.)
    let sent = activate(&mut t);
    assert!(sent.iter().all(|request| matches!(request, SessionRequest::Document(_))), "{sent:?}");
    assert_eq!(shown(&t.frame(), bid(2)).hidden_rows, None, "expanded");
    assert_ne!(focused(&mut t), Some(second_header));

    // Expanded, it can be collapsed again: the toggle stays.
    assert!(offers(&mut t, bid(2)));

    // A block that still runs is never collapsed by the model, whatever its size.
    let thirty_rows = 30. * f32::from(t.metrics().line_height);
    t.wheel(-thirty_rows);
    assert!(!offers(&mut t, bid(3)));
    assert_eq!(shown(&t.frame(), bid(3)).hidden_rows, None);
    // A command answers for the output block under it.
    t.view(|view, _, cx| view.scroll_to_bottom(cx));
    assert!(offers(&mut t, bid(4)));
    let frame = t.frame();
    let command = shown(&frame, bid(4)).header.clone().unwrap();
    assert!(command.collapsed);
    assert_eq!(command.rows.as_deref(), Some("30 rows"));
}

// --- the mouse (spec §5.7) -------------------------------------------------------------------------

/// The mouse reaches the program on the alt screen, and in the block list only where the
/// daemon says the program's screen begins (contract C-1.6). A daemon that does not say (an
/// older one: no `Cursor.screen_first_row`) leaves the block list without a screen, so not
/// even the rows of the block that holds the cursor are reported into.
#[gpui::test]
fn mouse_modes_report_on_the_alt_screen_and_not_in_the_block_list(cx: &mut TestAppContext) {
    let mut daemon = history(40);
    daemon.blocks.push(Block::new(41, BlockKind::Prompt, &["one", "two", "$ "]).with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(cursor(2, 2));
    }));
    let mut t = Fixture::open(cx, daemon);
    let metrics = t.metrics();
    let cell = |col: f32, row: f32| {
        point(metrics.cell_width * (col + 0.5), metrics.line_height * (row + 0.5))
    };
    let none = Modifiers::none();
    let mouse = any_event();

    // A program sets a mouse mode on the primary screen. Nothing of the block list is the
    // program's, not even the rows of the running block with the cursor: a click is the
    // view's, and the wheel scrolls the list.
    t.deliver(SessionMessage::Modes(mouse));
    let sent = t.sent().len();
    for row in 0..3 {
        let at = block_cell(&mut t, bid(41), row, 2.);
        t.cx.simulate_mouse_down(at, MouseButton::Left, none);
        t.cx.simulate_mouse_up(at, MouseButton::Left, none);
        t.cx.simulate_mouse_move(at, None::<MouseButton>, none);
    }
    t.cx.simulate_mouse_down(cell(2., 3.), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(2., 3.), MouseButton::Left, none);
    t.cx.simulate_mouse_move(cell(4., 4.), None::<MouseButton>, none);
    t.settle();
    let terminal = t.session.read_with(&t.cx, |view, cx| view.focus_handle(cx));
    assert!(t.cx.update(|window, _| terminal.is_focused(window)), "the click focused the terminal");
    let at = block_cell(&mut t, bid(41), 1, 5.);
    t.wheel_at(at, 100.);
    assert!(!t.following(), "the wheel over the running block scrolled the list");
    assert_eq!(t.input_since(sent), b"", "no mouse report in the block list");
    t.view(|view, _, cx| view.scroll_to_bottom(cx));

    // A selection drag over the running block's rows is the view's, every part of it: the
    // terminal keeps nothing of it for the program (no dead clicks outside the alt screen).
    let pointer = t.host.read_with(&t.cx, |host, _| Rc::clone(&host.pointer)).unwrap();
    let before = pointer.get();
    let sent = t.sent().len();
    let (from, to) = (block_cell(&mut t, bid(41), 0, 0.), block_cell(&mut t, bid(41), 2, 4.));
    t.cx.simulate_mouse_down(from, MouseButton::Left, none);
    t.cx.simulate_mouse_move(to, MouseButton::Left, none);
    t.cx.simulate_mouse_up(to, MouseButton::Left, none);
    t.settle();
    let after = pointer.get();
    assert_eq!(
        [after[0] - before[0], after[1] - before[1], after[2] - before[2]],
        [1, 1, 1],
        "the press, the drag and the release reached the view"
    );
    assert_eq!(t.input_since(sent), b"", "and nothing of it the program");

    // On the alt screen the program's screen is the pane: reports, in its cells.
    let message = t.daemon.alt_screen(80, 24, &["less"], Some(cursor(0, 0)));
    t.deliver(message);
    let sent = t.sent().len();
    t.cx.simulate_mouse_down(cell(2., 3.), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(2., 3.), MouseButton::Left, none);
    t.settle();
    assert_eq!(t.input_since(sent), b"\x1b[<0;3;4M\x1b[<0;3;4m");
    let sent = t.sent().len();
    t.wheel_at(cell(5., 5.), 3. * f32::from(metrics.line_height));
    let report = t.input_since(sent);
    assert!(report.starts_with(b"\x1b[<64;6;6M"), "{:?}", String::from_utf8_lossy(&report));

    // Back on the primary screen, with the mode still set: nothing again.
    let message = t.daemon.alt_screen_off();
    t.deliver(message);
    let sent = t.sent().len();
    t.cx.simulate_mouse_down(cell(2., 3.), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(2., 3.), MouseButton::Left, none);
    t.wheel_at(cell(5., 5.), 40.);
    assert_eq!(t.input_since(sent), b"");
    // The other modes are not withheld: a paste is still bracketed there.
    t.deliver(SessionMessage::Modes(TerminalModes { bracketed_paste: true, ..mouse }));
    let sent = t.sent().len();
    t.view(|view, window, cx| view.paste("a\nb", window, cx));
    assert_eq!(t.input_since(sent), b"\x1b[200~a\rb\x1b[201~");
}

/// Where the rows of `block` were drawn in the last frame: the middle of cell `col` of block
/// row `row`, in window coordinates (the pane is at the window's origin).
#[track_caller]
fn block_cell(t: &mut Fixture, block: console_domain::BlockId, row: u64, col: f32) -> Point {
    let metrics = t.metrics();
    let frame = t.frame();
    let rows = shown(&frame, block).rows.clone().expect("the block's rows are on screen");
    assert!(row >= rows.first_row, "row {row} is above the rows drawn ({})", rows.first_row);
    let y = rows.top + metrics.line_height * ((row - rows.first_row) as f32 + 0.5);
    point(metrics.cell_width * (col + 0.5), y)
}

type Point = gpui::Point<gpui::Pixels>;

fn any_event() -> TerminalModes {
    TerminalModes { mouse: MouseMode::AnyEvent, mouse_sgr: true, ..TerminalModes::default() }
}

/// A cursor at `(col, row)` of a block whose live screen begins at block row `first`.
fn on_screen(col: u32, row: u64, first: u64) -> pb::Cursor {
    pb::Cursor { screen_first_row: Some(first), ..cursor(col, row) }
}

/// A left click at `at`; returns what it sent the program.
fn click(t: &mut Fixture, at: Point) -> Vec<u8> {
    let sent = t.sent().len();
    t.cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    t.cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
    t.settle();
    t.input_since(sent)
}

/// A left click on cell `col` of block row `row`; returns what it sent the program.
fn click_row(t: &mut Fixture, block: console_domain::BlockId, row: u64, col: f32) -> Vec<u8> {
    let at = block_cell(t, block, row, col);
    click(t, at)
}

/// The SGR report of a left press and release at the screen's 1-based cell `(col, row)`.
fn sgr_click(col: u16, row: u16) -> Vec<u8> {
    format!("\x1b[<0;{col};{row}M\x1b[<0;{col};{row}m").into_bytes()
}

/// Contract C-1.6, with a block shorter than the screen that has history: three rows of
/// history, then the program's screen, whose blank rows at the bottom the daemon does not
/// send. The screen's rows report in the program's cells; the history above it, the gap below
/// it, and the closed blocks are the view's. A cursor without the first row (an older
/// daemon's) takes the screen away again.
#[gpui::test]
fn mouse_modes_report_into_the_running_blocks_screen_where_the_daemon_says(
    cx: &mut TestAppContext,
) {
    let mut daemon = history(40);
    let rows = ["h0", "h1", "h2", "fzf> ab", "  one", "> two"];
    daemon.blocks.push(Block::new(41, BlockKind::TerminalOutput, &rows).with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(on_screen(7, 3, 3));
    }));
    let mut t = Fixture::open(cx, daemon);
    t.deliver(SessionMessage::Modes(any_event()));
    let (running, closed) = (bid(41), bid(40));

    assert_eq!(click_row(&mut t, running, 3, 2.), sgr_click(3, 1), "the screen's top row");
    assert_eq!(click_row(&mut t, running, 5, 0.), sgr_click(1, 3));
    assert_eq!(click_row(&mut t, running, 2, 2.), b"", "history above the screen");
    assert_eq!(click_row(&mut t, running, 6, 2.), b"", "below the block's last row");
    assert_eq!(click_row(&mut t, closed, 4, 2.), b"", "a closed block");

    // The program writes on; a daemon that does not say where the screen begins (an older
    // one) leaves no screen in the block list.
    let message = t.daemon.append(running, &["  three"], Some(cursor(0, 6)));
    t.deliver(message);
    assert_eq!(click_row(&mut t, running, 3, 2.), b"", "no first row, no screen");
    assert_eq!(click_row(&mut t, running, 6, 0.), b"");
    // It says again: the screen scrolled by one row.
    let message = t.daemon.append(running, &["  four"], Some(on_screen(0, 7, 4)));
    t.deliver(message);
    assert_eq!(click_row(&mut t, running, 4, 1.), sgr_click(2, 1));
    assert_eq!(click_row(&mut t, running, 3, 1.), b"", "now history");
}

/// Contract C-1.6 after `clear`: the daemon keeps the block's history and the screen begins
/// below it with the prompt, on the block's last row. Counting the screen back from the
/// block's end (an estimate) would name rows of the history; the daemon's first row does not.
#[gpui::test]
fn after_a_clear_the_screen_begins_where_the_daemon_says(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(3));
    let metrics = t.metrics();
    let screen_rows = u64::from(grid_size_for(PANE, &metrics).1);
    // A running program that filled the screen: 100 rows, the screen the last of them.
    let full = 100;
    let message = t.daemon.open(Block::generated(41, full).with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(on_screen(0, full - 1, full - screen_rows));
    }));
    t.deliver(message);
    t.deliver(SessionMessage::Modes(any_event()));
    let running = bid(41);
    assert_eq!(click_row(&mut t, running, full - screen_rows, 0.), sgr_click(1, 1));
    let bottom = u16::try_from(screen_rows).expect("a pane's rows fit u16");
    assert_eq!(click_row(&mut t, running, full - 1, 3.), sgr_click(4, bottom));

    // `clear`: the history stays, the screen's rows are dropped, the prompt is on the first
    // row of a new screen.
    let history_rows = full - screen_rows;
    let message = t.daemon.change(running, |info| {
        info.row_count = history_rows + 1;
        info.line_count = history_rows + 1;
        info.cursor = Some(on_screen(2, history_rows, history_rows));
    });
    t.deliver(message);
    t.view(|view, _, cx| view.scroll_to_bottom(cx));
    assert_eq!(click_row(&mut t, running, history_rows, 1.), sgr_click(2, 1));
    assert_eq!(click_row(&mut t, running, history_rows - 1, 1.), b"", "the history");
}

/// Contract C-1.6 during a resize: the pane gets shorter before the daemon has resized its
/// screen. While the cursor is not within the pane's rows of the first row the facts
/// disagree and nothing is reported; once the daemon says where the smaller screen begins,
/// reports resume in its cells.
#[gpui::test]
fn during_a_resize_the_mouse_waits_for_the_daemons_first_row(cx: &mut TestAppContext) {
    let mut daemon = history(5);
    let rows: Vec<String> = (0..20).map(|n| format!("row {n}")).collect();
    let rows: Vec<&str> = rows.iter().map(String::as_str).collect();
    daemon.blocks.push(Block::new(41, BlockKind::TerminalOutput, &rows).with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(on_screen(0, 19, 10));
    }));
    let mut t = Fixture::open(cx, daemon);
    t.deliver(SessionMessage::Modes(any_event()));
    let running = bid(41);
    assert_eq!(click_row(&mut t, running, 10, 0.), sgr_click(1, 1));
    assert_eq!(click_row(&mut t, running, 19, 0.), sgr_click(1, 10));

    // The pane shrinks to five rows; the daemon has not caught up.
    let metrics = t.metrics();
    let small = size(PANE.width, metrics.line_height * 5.5);
    assert_eq!(grid_size_for(small, &metrics).1, 5);
    t.resize(small);
    assert_eq!(t.resizes().last().map(|size| size.1), Some(5));
    assert_eq!(click_row(&mut t, running, 19, 0.), b"", "the cursor is off the pane's screen");
    assert_eq!(click_row(&mut t, running, 16, 0.), b"");

    // The daemon resized its screen: five rows left its top for the history.
    let message = t.daemon.change(running, |info| info.cursor = Some(on_screen(0, 19, 15)));
    t.deliver(message);
    assert_eq!(click_row(&mut t, running, 15, 2.), sgr_click(3, 1));
    assert_eq!(click_row(&mut t, running, 19, 2.), sgr_click(3, 5));
}

// --- focus order (spec §7.5) ------------------------------------------------------------------------

/// WP M1-22: the terminal is a tab stop, first in the order. Tab and Shift+Tab walk the
/// headers and their actions in visual order and come back to the terminal; Shift+Tab from
/// the first header lands on the terminal, not on the last control.
#[gpui::test]
fn tab_and_shift_tab_walk_the_headers_and_the_terminal(cx: &mut TestAppContext) {
    let daemon = Daemon::with(vec![
        Block::command(1, "make", &["ok"]),
        Block::command(2, "make test", &["ok"]),
    ]);
    let mut t = Fixture::open(cx, daemon);
    t.focus();
    let terminal = t.session.read_with(&t.cx, |view, cx| view.focus_handle(cx));
    let focused = |t: &mut Fixture| t.cx.update(|window, cx| window.focused(cx));

    // F6: the first header. Shift+Tab: back to the terminal.
    t.keys("f6");
    let first_header = focused(&mut t).expect("a header has the focus");
    assert_ne!(first_header, terminal);
    t.keys("shift-tab");
    assert_eq!(focused(&mut t), Some(terminal.clone()), "Shift+Tab does not wrap past it");

    // Forward from the first header, every stop once, and then the terminal again.
    t.keys("f6");
    let mut forward = vec![first_header.clone()];
    for _ in 0..64 {
        t.keys("tab");
        let now = focused(&mut t).expect("something has the focus");
        if now == terminal {
            break;
        }
        assert!(!forward.contains(&now), "a stop came twice");
        forward.push(now);
    }
    assert_eq!(focused(&mut t), Some(terminal.clone()), "Tab from the last stop: the terminal");
    // Two headers with five actions each.
    assert_eq!(forward.len(), 12, "{forward:?}");
    // In the terminal, Tab is the session's key.
    let sent = t.sent().len();
    t.keys("tab");
    assert_eq!(t.input_since(sent), b"\t");
    assert_eq!(focused(&mut t), Some(terminal.clone()));

    // Backward: the same stops in the reverse order, from the last.
    t.cx.update(|window, cx| window.focus(forward.last().unwrap(), cx));
    t.settle();
    let mut backward = vec![focused(&mut t).unwrap()];
    for _ in 1..forward.len() {
        t.keys("shift-tab");
        backward.push(focused(&mut t).unwrap());
    }
    backward.reverse();
    assert_eq!(backward, forward);
    t.keys("shift-tab");
    assert_eq!(focused(&mut t), Some(terminal));
}

// --- passthrough (spec §7.4 priority 2) -------------------------------------------------------------

#[gpui::test]
fn passthrough_hands_the_views_own_keys_to_the_terminal(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(40));
    t.focus();
    let terminal = t.session.read_with(&t.cx, |view, cx| view.focus_handle(cx));
    assert!(!t.session.read_with(&t.cx, |view, _| view.passthrough()));

    // Off: Shift+PageUp scrolls the view and F6 leaves the terminal; nothing is typed.
    let sent = t.sent().len();
    t.keys("shift-pageup");
    assert!(!t.following());
    t.keys("f6");
    assert_ne!(t.cx.update(|window, cx| window.focused(cx)), Some(terminal.clone()));
    assert_eq!(t.input_since(sent), b"");
    t.keys("escape");
    t.view(|view, _, cx| view.scroll_to_bottom(cx));
    assert!(t.following());

    // On: the same keys are the program's.
    t.view(|view, _, cx| view.set_passthrough(true, cx));
    assert!(t.session.read_with(&t.cx, |view, _| view.passthrough()));
    let sent = t.sent().len();
    t.keys("shift-pageup");
    assert_eq!(t.input_since(sent), b"\x1b[5;2~");
    assert!(t.following(), "the view did not scroll");
    let sent = t.sent().len();
    t.keys("f6");
    assert_eq!(t.input_since(sent), b"\x1b[17~");
    assert_eq!(t.cx.update(|window, cx| window.focused(cx)), Some(terminal), "the focus stayed");
    let sent = t.sent().len();
    t.keys("shift-home shift-end shift-pagedown");
    assert_eq!(t.input_since(sent), b"\x1b[1;2H\x1b[1;2F\x1b[6;2~");

    // Off again: the view's keys are back.
    t.view(|view, _, cx| view.set_passthrough(false, cx));
    let sent = t.sent().len();
    t.keys("shift-pageup");
    assert!(!t.following());
    assert_eq!(t.input_since(sent), b"");
}

// --- typing outside the terminal, and while scrolled up (spec §7.2, §7.4) ----------------------------

#[gpui::test]
fn typing_on_a_block_header_goes_to_the_terminal(cx: &mut TestAppContext) {
    let mut blocks: Vec<Block> = (1..=30).map(|n| Block::generated(n, 5)).collect();
    blocks.insert(28, Block::command(100, "cargo test", &["ok"]));
    let mut t = Fixture::open(cx, Daemon::with(blocks));
    t.focus();
    let terminal = t.session.read_with(&t.cx, |view, cx| view.focus_handle(cx));
    let focused = |t: &mut Fixture| t.cx.update(|window, cx| window.focused(cx));

    // On the header, Enter and Space are the chrome's keys: they activate, and a header
    // activates nothing. Nothing is typed, and the focus stays.
    t.keys("f6");
    let header = focused(&mut t).expect("the header has the focus");
    assert_ne!(header, terminal);
    let sent = t.sent().len();
    t.press("enter");
    t.press("space");
    assert_eq!(t.outbox.since(sent), []);
    assert_eq!(focused(&mut t), Some(header));

    // A letter is typing: the terminal gets the focus and the letter.
    t.keys("l");
    assert_eq!(t.input_since(sent), b"l");
    assert_eq!(focused(&mut t), Some(terminal.clone()));
    t.keys("s");
    assert_eq!(t.input_since(sent), b"ls", "and the terminal goes on taking keys");

    // So is a shifted letter, from an action button this time.
    t.keys("f6 tab");
    let button = focused(&mut t).expect("an action has the focus");
    assert_ne!(button, terminal);
    let sent = t.sent().len();
    t.keys("shift-l");
    assert_eq!(t.input_since(sent), b"L");
    assert_eq!(focused(&mut t), Some(terminal.clone()));

    // Everything else is not typing, and is not sent to a session the user is not at the
    // prompt of: a chord (Ctrl+C on a header must not interrupt the shell), a key that types
    // nothing, a modified Enter. Nothing goes out, and the focus stays where it is.
    t.keys("f6");
    let header = focused(&mut t).expect("the header has the focus");
    assert_ne!(header, terminal);
    let sent = t.sent().len();
    for keys in ["ctrl-c", "ctrl-d", "alt-b", "up", "backspace", "delete", "f5", "shift-enter"] {
        t.keys(keys);
        assert_eq!(t.outbox.since(sent), [], "{keys} on a header sends nothing");
        assert_eq!(focused(&mut t), Some(header.clone()), "{keys} leaves the focus alone");
    }

    // A paste is the user's input like typing: the terminal takes the focus and the text.
    t.view(|view, window, cx| view.paste("echo pasted", window, cx));
    assert_eq!(t.input_since(sent), b"echo pasted");
    assert_eq!(focused(&mut t), Some(terminal));
}

/// WP M1-22: text that AltGr produced is typing, also on a header: the terminal gets the
/// focus and the character, once. Control+Alt without text stays a chord.
#[gpui::test]
fn altgr_text_on_a_block_header_goes_to_the_terminal(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, Daemon::with(vec![Block::command(1, "make", &["ok"])]));
    t.focus();
    let terminal = t.session.read_with(&t.cx, |view, cx| view.focus_handle(cx));
    let focused = |t: &mut Fixture| t.cx.update(|window, cx| window.focused(cx));
    // A key as the Windows backend delivers it: the key-down, then its text unless stopped.
    let press = |t: &mut Fixture, keystroke: Keystroke| {
        t.cx.update(|window, cx| window.dispatch_keystroke(keystroke, cx));
        t.settle();
    };
    let mut alt_gr_q = Keystroke::parse("ctrl-alt-q").unwrap();
    alt_gr_q.key_char = Some("@".to_owned());

    t.keys("f6");
    let header = focused(&mut t).expect("the header has the focus");
    assert_ne!(header, terminal);
    let sent = t.sent().len();
    press(&mut t, alt_gr_q.clone());
    assert_eq!(t.input_since(sent), b"@", "AltGr+Q types `@` on a German layout");
    assert_eq!(focused(&mut t), Some(terminal.clone()));

    // Control+Alt+Q without text: a chord, which a header keeps from the session.
    t.keys("f6");
    let sent = t.sent().len();
    press(&mut t, Keystroke::parse("ctrl-alt-q").unwrap());
    assert_eq!(t.outbox.since(sent), []);
    assert_eq!(focused(&mut t), Some(header));
}

#[gpui::test]
fn a_focus_report_is_not_typing(cx: &mut TestAppContext) {
    // The session asked for focus reports (DECSET 1004), and the user reads older output.
    let mut blocks: Vec<Block> = (1..=40).map(|n| Block::generated(n, 5)).collect();
    blocks.insert(36, Block::command(100, "cargo test", &["ok"]));
    let mut t = Fixture::open(cx, Daemon::with(blocks));
    t.deliver(SessionMessage::Modes(TerminalModes {
        focus_events: true,
        ..TerminalModes::default()
    }));
    t.focus();
    t.wheel(200.);
    assert!(!t.following());
    let header = t.bounds(header_id(bid(100))).expect("the command's header is on screen");
    let top_block = t.frame().blocks[0].clone();
    let reading = |t: &Fixture| {
        let frame = t.frame();
        !t.following() && frame.jump_to_bottom && frame.blocks[0].top == top_block.top
    };

    // The focus goes to the header: the terminal reports "focus lost" to the program. That
    // is the terminal's report, not the user's typing: the pane stays where it is.
    let sent = t.sent().len();
    t.keys("f6");
    assert_eq!(t.input_since(sent), b"\x1b[O", "the report is sent");
    assert!(reading(&t), "a focus report must not jump to the bottom");

    // And back to the terminal, with Escape and with a click on a header: "focus gained",
    // "focus lost", and still no jump.
    let sent = t.sent().len();
    t.keys("escape");
    assert_eq!(t.input_since(sent), b"\x1b[I");
    assert!(reading(&t));
    let sent = t.sent().len();
    t.cx.simulate_click(header.center(), Modifiers::none());
    t.settle();
    assert_eq!(t.input_since(sent), b"\x1b[O");
    assert!(reading(&t));
    // The window loses and regains the keyboard: the same.
    t.keys("escape");
    t.cx.deactivate_window();
    t.settle();
    t.cx.update(|window, _| window.activate_window());
    t.settle();
    assert!(reading(&t));

    // A key the user types does jump, with the same mode set.
    let sent = t.sent().len();
    t.keys("a");
    assert_eq!(t.input_since(sent), b"a");
    assert!(t.following(), "typing returns to the newest output");
}

#[gpui::test]
fn typing_while_scrolled_up_returns_to_the_newest_output(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(40));
    t.focus();
    t.wheel(250.);
    assert!(!t.following() && t.frame().jump_to_bottom);

    let sent = t.sent().len();
    t.keys("a");
    assert_eq!(t.input_since(sent), b"a");
    assert!(t.following(), "the pane is where the echo will be");
    assert!(!t.frame().jump_to_bottom);
    assert_eq!(t.frame().blocks.last().map(|block| block.id), Some(bid(40)));

    // Plain End is the shell's key (end of line): it is sent, and like all typing it
    // returns to the bottom. Shift+End is the view's key for that, and sends nothing.
    t.wheel(250.);
    let sent = t.sent().len();
    t.keys("end");
    assert_eq!(t.input_since(sent), b"\x1b[F");
    assert!(t.following());
    t.wheel(250.);
    let sent = t.sent().len();
    t.keys("shift-end");
    assert_eq!(t.input_since(sent), b"");
    assert!(t.following());

    // A paste is typing too. Reading while following needs no frame for a key.
    t.wheel(250.);
    t.view(|view, window, cx| view.paste("echo hi", window, cx));
    assert!(t.following());
    let draws = t.stats().draws;
    t.keys("b");
    assert_eq!(t.stats().draws, draws, "a key at the bottom draws nothing by itself");
}

// --- a transport that answers at once ---------------------------------------------------------------

/// A transport that answers inside `send`: it plays the daemon in the same call and hands the
/// answer straight to the view.
struct Immediate {
    daemon: Rc<RefCell<Daemon>>,
    view: Rc<RefCell<Option<WeakEntity<SessionView>>>>,
    cx: AsyncApp,
    sent: Rc<RefCell<Vec<SessionRequest>>>,
}

impl SessionTransport for Immediate {
    fn send(&mut self, request: SessionRequest) {
        self.sent.borrow_mut().push(request.clone());
        let answer = match &request {
            // Input is echoed: the daemon appends a row to the last block.
            SessionRequest::Input(bytes) => {
                let mut daemon = self.daemon.borrow_mut();
                let last = daemon.blocks.last().expect("a block").id();
                let text = format!("typed {}", String::from_utf8_lossy(bytes));
                Some(daemon.append(last, &[&text], None))
            }
            other => self.daemon.borrow().answer(other),
        };
        let view = self.view.borrow().clone();
        if let (Some(message), Some(view)) = (answer, view) {
            self.cx.update(|cx| view.update(cx, |view, cx| view.receive(message, cx)).ok());
        }
    }
}

#[gpui::test]
fn a_transport_may_answer_from_inside_send(cx: &mut TestAppContext) {
    let daemon = Rc::new(RefCell::new(Daemon::with(vec![
        Block::command(1, "cargo test", &[]).with(|info| {
            info.row_count = 6;
            info.line_count = 6;
        }),
        Block::new(2, BlockKind::Prompt, &["$ "])
            .with(|info| info.lifecycle = pb::BlockLifecycle::Active as i32),
    ])));
    let sent = Rc::new(RefCell::new(Vec::new()));
    let slot = Rc::new(RefCell::new(None));
    let transport = Immediate {
        daemon: Rc::clone(&daemon),
        view: Rc::clone(&slot),
        cx: cx.to_async(),
        sent: Rc::clone(&sent),
    };
    let document = daemon.borrow().document;
    let host = cx.add_window(move |window, cx| {
        let session = cx.new(|cx| {
            *slot.borrow_mut() = Some(cx.weak_entity());
            SessionView::new(document, Box::new(transport), options(), window, cx)
        });
        Host {
            session: Some(session),
            pane: PANE,
            drag: Default::default(),
            pointer: Default::default(),
        }
    });
    let mut cx = VisualTestContext::from_window(host.into(), cx);
    cx.update(|window, cx| {
        cx.bind_keys(default_key_bindings());
        window.activate_window();
    });
    cx.run_until_parked();
    let session = host.read_with(&cx, |host, _| host.session.clone()).unwrap().unwrap();

    // Size, subscription, snapshot, rows: every answer came back inside the `send` that
    // asked, and the view took each one.
    let kinds: Vec<&str> = sent
        .borrow()
        .iter()
        .map(|request| match request {
            SessionRequest::Resize { .. } => "resize",
            SessionRequest::Document(Request::Subscribe(_)) => "subscribe",
            SessionRequest::Document(Request::SetWindow(_)) => "window",
            SessionRequest::Document(Request::FetchRows(_)) => "rows",
            SessionRequest::Input(_) => "input",
            SessionRequest::Action { .. } => "action",
        })
        .collect();
    assert_eq!(kinds[..2], ["resize", "subscribe"], "{kinds:?}");
    assert!(kinds.contains(&"rows"), "{kinds:?}");
    let frame = session.read_with(&cx, |view, _| view.last_frame().clone());
    assert_eq!(frame.status, None);
    assert_eq!(
        rows_text(shown(&frame, bid(1))),
        "b1 r0\nb1 r1\nb1 r2\nb1 r3\nb1 r4\nb1 r5",
        "the rows were asked for and answered in the same call"
    );

    // A key: the input goes out, the echo comes back inside that `send`, and is on screen.
    let focus = session.read_with(&cx, |view, cx| view.focus_handle(cx));
    cx.update(|window, cx| window.focus(&focus, cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("x");
    cx.run_until_parked();
    assert_eq!(sent.borrow().last(), Some(&SessionRequest::Input(b"x".to_vec())));
    let frame = session.read_with(&cx, |view, _| view.last_frame().clone());
    assert_eq!(rows_text(shown(&frame, bid(2))), "$\ntyped x");

    // A block action from a click, the same way.
    let before = sent.borrow().len();
    let button = cx
        .debug_bounds(Box::leak(action_id(bid(1), BlockAction::Bookmark).into_boxed_str()))
        .expect("the action is on screen");
    cx.simulate_click(button.center(), Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        sent.borrow()[before..],
        [SessionRequest::Action { block: bid(1), action: BlockAction::Bookmark }]
    );
}

// --- the document model's API (contract C-1.4, C-1.5; WP M1-22 Part B) ----------------------------

/// Window answers reach the model in their place among the other messages: none is ignored
/// or refused, and the list scrolls through a document larger than the window.
#[gpui::test]
fn window_answers_reach_the_model_in_their_place(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(300));
    t.view(|view, _, cx| view.scroll_to_top(cx));
    t.view(|view, _, cx| view.scroll_pages(40, cx));
    t.view(|view, _, cx| view.scroll_to_bottom(cx));
    let windows = t
        .sent()
        .iter()
        .filter(|request| matches!(request, SessionRequest::Document(Request::SetWindow(_))))
        .count();
    assert!(windows > 0, "the view moved its window");
    let stats = t.session.read_with(&t.cx, |view, _| view.document().stats());
    assert_eq!(stats.ignored_window_responses, 0, "every answer matched its request");
    assert_eq!(stats.rejected_messages, 0);
    assert_eq!(t.frame().blocks.last().map(|block| block.id), Some(bid(300)));

    // The answers were applied, not dropped: the last one, handed over a second time, is
    // one the model already has, and is counted as such.
    let last = t
        .sent()
        .into_iter()
        .rev()
        .find_map(|request| match request {
            SessionRequest::Document(Request::SetWindow(window)) => Some(window),
            _ => None,
        })
        .expect("a window request");
    let answer = t.daemon.window(&last);
    t.view(|view, _, cx| view.receive_window(&last, &answer, cx));
    let stats = t.session.read_with(&t.cx, |view, _| view.document().stats());
    assert_eq!(stats.ignored_window_responses, 1, "a second answer to an answered request");
    assert_eq!(stats.rejected_messages, 0);
}

/// Window answers change what the model does: a daemon that grants a narrower width than
/// the view asked for has its width adopted (contract C-1.4).
#[gpui::test]
fn a_narrower_width_in_a_window_answer_is_adopted(cx: &mut TestAppContext) {
    let mut t = Fixture::open_with(cx, history(300), options(), PANE, Answers::None);
    let snapshot = t.daemon.snapshot();
    t.deliver(snapshot);
    let asked = t.session.read_with(&t.cx, |view, _| view.document().cols());
    // Scroll far away so that the view asks for another window; nothing answers yet.
    let from = t.sent().len();
    t.view(|view, _, cx| view.scroll_to_top(cx));
    let request = t
        .outbox
        .since(from)
        .into_iter()
        .find_map(|request| match request {
            SessionRequest::Document(Request::SetWindow(window)) => Some(window),
            _ => None,
        })
        .expect("a window request");
    assert_eq!(request.cols, asked);
    let narrower = asked - 10;
    let answer = pb::DocumentSetWindowResponse { window: request.window.clone(), cols: narrower };
    t.view(|view, _, cx| view.receive_window(&request, &answer, cx));
    let cols = t.session.read_with(&t.cx, |view, _| view.document().cols());
    assert_eq!(cols, narrower, "the daemon's width is the width now");
}

/// Contract C-1.5, spec §8.2, §13.2: a block of a kind this build does not render shows its
/// fallback text in the error block, without what would reorder or hide text, and follows
/// the text when it changes.
#[gpui::test]
fn an_unknown_kind_shows_its_fallback_text_without_hidden_controls(cx: &mut TestAppContext) {
    let text = "Q3 \u{202E}gnp.exe\u{202C} up 4%\u{2066}!\u{2069}\nsee \u{200B}report";
    let chart = Block::of_kind(1, "console.chart", &[])
        .with(|info| info.fallback_text = Some(text.to_owned()));
    let mut t = Fixture::open(cx, Daemon::with(vec![chart, Block::command(2, "ls", &["a"])]));
    let error = shown(&t.frame(), bid(1)).error.clone().expect("an error block");
    assert_eq!(error.title, "Unsupported content · console.chart");
    assert_eq!(error.text.lines, ["Q3 gnp.exe up 4%!", "see report"]);
    assert_eq!(error.spoken_text.as_deref(), Some("Q3 gnp.exe up 4%!\nsee report"));
    assert!(t.bounds(error_block_id(bid(1))).is_some(), "the error block is painted");

    let message = t.daemon.change(bid(1), |info| info.fallback_text = Some("Q4".to_owned()));
    t.deliver(message);
    let error = shown(&t.frame(), bid(1)).error.clone().unwrap();
    assert_eq!(error.text.lines, ["Q4"]);
    // A joiner inside a character is drawn as itself in the error block's body; a zero-width
    // space beside it is not.
    let joined = "\u{1F469}\u{200D}\u{1F4BB} on call\u{200B}!";
    let message = t.daemon.change(bid(1), |info| info.fallback_text = Some(joined.to_owned()));
    t.deliver(message);
    let error = shown(&t.frame(), bid(1)).error.clone().unwrap();
    assert_eq!(error.text.lines, ["\u{1F469}\u{200D}\u{1F4BB} on call!"]);
    let message = t.daemon.change(bid(1), |info| info.fallback_text = None);
    t.deliver(message);
    assert!(shown(&t.frame(), bid(1)).error.clone().unwrap().text.is_empty());
}

/// Spec §6.5 "Reliability": when the document model gives up, the view asks its owner for a
/// new connection, once per failure; the reset ends the failure and the view subscribes
/// again.
#[gpui::test]
fn a_model_that_gives_up_asks_its_owner_for_a_reset_once(cx: &mut TestAppContext) {
    let mut t = Fixture::open_with(cx, history(3), options(), PANE, Answers::None);
    let snapshot = t.daemon.snapshot();
    t.deliver(snapshot);
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.document().sync_state()), SyncState::Live);
    let events = Rc::new(RefCell::new(Vec::new()));
    let session = t.session.clone();
    t.cx.update(|_, cx| {
        let events = Rc::clone(&events);
        cx.subscribe(&session, move |_, event: &SessionViewEvent, _| {
            events.borrow_mut().push(event.clone());
        })
        .detach();
    });
    // The next delta in sequence names a block with an id that is not an id: refused, and
    // refused again before 64 deltas were applied.
    let refused = |t: &mut Fixture| {
        let seq = t.session.read_with(&t.cx, |view, _| view.document().last_seq()) + 1;
        let SessionMessage::Delta(mut delta) = t.daemon.append(bid(3), &["x"], None) else {
            unreachable!("an append is a delta")
        };
        delta.seq = seq;
        if let Some(pb::document_op::Op::Rows(rows)) = &mut delta.ops[0].op {
            rows.block_id = vec![1, 2, 3];
        }
        t.deliver(SessionMessage::Delta(delta));
    };
    refused(&mut t);
    assert!(events.borrow().is_empty(), "one refusal: the model asks for a snapshot itself");
    refused(&mut t);
    let failed = t.session.read_with(&t.cx, |view, _| view.document().failure().cloned());
    assert!(failed.is_some(), "the model gave up");
    assert_eq!(
        *events.borrow(),
        [SessionViewEvent::ResetConnection { reason: failed.unwrap() }],
        "the owner is asked once"
    );
    refused(&mut t);
    t.settle();
    assert_eq!(events.borrow().len(), 1, "and not again for the same failure");

    // The owner resets: the failure ends and the view subscribes again.
    let sent = t.sent().len();
    t.deliver(SessionMessage::ConnectionReset);
    assert!(t.session.read_with(&t.cx, |view, _| view.document().failure().is_none()));
    let subscribed = t
        .outbox
        .since(sent)
        .iter()
        .any(|request| matches!(request, SessionRequest::Document(Request::Subscribe(_))));
    assert!(subscribed, "{:?}", t.outbox.since(sent));

    // In step again, then a second failure: the owner is asked again.
    let snapshot = t.daemon.snapshot();
    t.deliver(snapshot);
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.document().sync_state()), SyncState::Live);
    refused(&mut t);
    refused(&mut t);
    let failed = t.session.read_with(&t.cx, |view, _| view.document().failure().cloned());
    assert!(failed.is_some(), "the model gave up again");
    assert_eq!(events.borrow().len(), 2, "a new failure asks again");
}

/// The collapse toggle goes through the model's choice (`set_collapsed`): a closed block
/// that is collapsible but under the automatic limit can be collapsed, and expanded again.
#[gpui::test]
fn the_toggle_collapses_a_collapsible_block_under_the_limit(cx: &mut TestAppContext) {
    // Ten rows: more than the previews (3 + 3), fewer than the limit (20).
    let daemon = Daemon::with(vec![Block::command(1, "make", &[]).with(|info| {
        info.row_count = 10;
        info.line_count = 10;
    })]);
    let mut t = Fixture::open(cx, daemon);
    assert_eq!(shown(&t.frame(), bid(1)).hidden_rows, None, "shown whole");
    let header = shown(&t.frame(), bid(1)).header.clone().unwrap();
    assert!(header.actions.contains(&BlockAction::ToggleCollapse), "collapsible: offered");
    let toggle = t.bounds(action_id(bid(1), BlockAction::ToggleCollapse)).unwrap();
    t.cx.simulate_click(toggle.center(), Modifiers::none());
    t.settle();
    assert_eq!(shown(&t.frame(), bid(1)).hidden_rows, Some(4), "collapsed by the user");
    let toggle = t.bounds(action_id(bid(1), BlockAction::ToggleCollapse)).unwrap();
    t.cx.simulate_click(toggle.center(), Modifiers::none());
    t.settle();
    assert_eq!(shown(&t.frame(), bid(1)).hidden_rows, None, "expanded again");
}

/// The user's collapse choice stays with the block through a delta that changes it and
/// through a snapshot (`DocumentView::set_collapsed`), and so does the choice to expand a
/// block the automatic rule collapses.
#[gpui::test]
fn a_collapse_choice_survives_a_delta_and_a_snapshot(cx: &mut TestAppContext) {
    let rows = |rows: u64| {
        move |info: &mut pb::BlockInfo| {
            info.row_count = rows;
            info.line_count = rows;
        }
    };
    // Block 1 is under the automatic limit (20), block 2 above it.
    let daemon = Daemon::with(vec![
        Block::command(1, "make", &[]).with(rows(10)),
        Block::command(2, "make test", &[]).with(rows(30)),
    ]);
    let mut t = Fixture::open(cx, daemon);
    t.view(|view, _, cx| view.scroll_to_top(cx));
    let click_toggle = |t: &mut Fixture, block| {
        let toggle = t.bounds(action_id(block, BlockAction::ToggleCollapse)).unwrap();
        t.cx.simulate_click(toggle.center(), Modifiers::none());
        t.settle();
    };
    click_toggle(&mut t, bid(1));
    click_toggle(&mut t, bid(2));
    let hidden = |t: &mut Fixture| {
        t.view(|view, _, cx| view.scroll_to_top(cx));
        let frame = t.frame();
        [shown(&frame, bid(1)).hidden_rows, shown(&frame, bid(2)).hidden_rows]
    };
    assert_eq!(hidden(&mut t), [Some(4), None], "collapsed and expanded by the user");

    // A delta changes both blocks (a new revision each).
    let message = t.daemon.change(bid(1), |info| info.updated_ms += 1);
    t.deliver(message);
    let message = t.daemon.change(bid(2), |info| info.updated_ms += 1);
    t.deliver(message);
    assert_eq!(hidden(&mut t), [Some(4), None], "after a delta");

    // A snapshot replaces the document's metadata.
    let snapshot = t.daemon.snapshot();
    t.deliver(snapshot);
    assert_eq!(hidden(&mut t), [Some(4), None], "after a snapshot");
}

// --- first height estimates lose nothing --------------------------------------------

#[gpui::test]
fn headers_of_blocks_that_arrive_while_the_pane_is_hidden_are_not_lost(cx: &mut TestAppContext) {
    // A document of at most eight blocks, behind a pane without area: nothing is drawn, so
    // the blocks that wait for a first height estimate pile up.
    let limits = ViewLimits { max_blocks: 8, ..limits() };
    let options = SessionViewOptions { limits, ..options() };
    let mut t = Fixture::open_with(cx, Daemon::new(), options, size(px(0.), px(0.)), Answers::All);

    // Thirty commands come and go; each is remembered for an estimate.
    for n in 1..=30 {
        let message = t.daemon.open(Block::command(n, "true", &[]));
        t.deliver(message);
        let message = t.daemon.remove(bid(n));
        t.deliver(message);
    }
    // Then three stay. They have no rows: without an estimate they have no height, and a
    // block without height is never laid out.
    for n in 101..=103 {
        let message = t.daemon.open(Block::command(n, "make", &[]));
        t.deliver(message);
    }
    assert_eq!(t.sent(), [], "a hidden pane asked for nothing");

    t.resize(PANE);
    let frame = t.frame();
    let ids: Vec<_> = frame.blocks.iter().map(|block| block.id).collect();
    assert_eq!(ids, [bid(101), bid(102), bid(103)]);
    for n in 101..=103 {
        assert!(t.bounds(header_id(bid(n))).is_some(), "the header of block {n}");
    }
}

// --- what a view leaves behind (spec §4.5, §2.4 M-07) -----------------------------------------------

#[gpui::test]
fn dropping_the_view_cancels_its_timers_and_sends_nothing(cx: &mut TestAppContext) {
    // A view with both timers armed: a row fetch that failed, and a blinking cursor.
    let prompt = Block::prompt(1, "$ ").with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(cursor(2, 0));
    });
    let options = SessionViewOptions { cursor_blink: true, ..options() };
    let daemon = Daemon::with(vec![Block::generated(2, 6), prompt]);
    let mut t = Fixture::open_with(cx, daemon, options, PANE, Answers::HoldRows);
    t.focus();
    for failed in std::mem::take(&mut t.held) {
        t.receive(SessionMessage::RowsFailed(failed));
    }
    t.settle();
    assert!(t.stats().wakeups_armed >= 1, "a wake-up is armed");
    let draws = t.stats().draws;
    t.cx.executor().advance_clock(Duration::from_millis(500));
    t.settle();
    assert!(t.stats().draws > draws, "and the timers do draw while the view lives");

    // The pane is closed: the window drops the view, and so does the test.
    let Fixture { mut cx, host, session, outbox, .. } = t;
    let sent = outbox.all().len();
    let weak = session.downgrade();
    drop(session);
    host.update(&mut cx, |host, _, cx| {
        host.session = None;
        cx.notify();
    })
    .unwrap();
    cx.run_until_parked();
    assert!(weak.upgrade().is_none(), "nothing keeps the view alive: no timer, no task");

    // A minute passes: no timer fires into the void, and nothing is sent for a view that
    // is gone (dropping a view ends nothing and asks for nothing, spec §4.5).
    for _ in 0..600 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert_eq!(cx.update(|window, cx| window.simulate_next_frame(cx)), 0);
    }
    assert_eq!(outbox.all().len(), sent);
}

#[gpui::test]
fn a_cursor_that_is_not_on_screen_does_not_blink(cx: &mut TestAppContext) {
    // The block with the cursor is the last of a long history; the cursor is on its third
    // row.
    let mut daemon = history(40);
    daemon.blocks.push(Block::new(41, BlockKind::Prompt, &["one", "two", "$ "]).with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(cursor(2, 2));
    }));
    let options = SessionViewOptions { cursor_blink: true, ..options() };
    let mut t = Fixture::open_with(cx, daemon, options, PANE, Answers::All);
    t.focus();
    let blinks = |t: &mut Fixture| {
        let before = t.stats();
        assert_eq!(t.pass_time(2_000), 0);
        let after = t.stats();
        assert_eq!(after.self_requested_frames, before.self_requested_frames);
        after.draws - before.draws
    };
    assert_eq!(blinks(&mut t), 4, "on screen and focused: it blinks");

    // Scrolled up by a row and a half: rows of the block still show, the cursor's row is
    // below the pane. Nothing blinks.
    let line = f32::from(t.metrics().line_height);
    t.wheel(1.5 * line);
    assert!(t.frame().blocks.iter().any(|block| block.id == bid(41)), "the block shows");
    assert_eq!(blinks(&mut t), 0, "a cursor below the pane, in a block that shows");
    // Further up, the block is gone from the screen: the same.
    t.wheel(4. * line);
    assert!(t.frame().blocks.iter().all(|block| block.id != bid(41)));
    assert_eq!(blinks(&mut t), 0, "a cursor in a block that does not show");
    t.view(|view, _, cx| view.scroll_to_bottom(cx));
    assert_eq!(blinks(&mut t), 4);

    // The pane is hidden: nothing is on screen at all.
    t.resize(size(px(0.), px(0.)));
    assert_eq!(blinks(&mut t), 0, "a hidden pane");
    t.resize(PANE);
    assert_eq!(blinks(&mut t), 4, "and it is back with the pane");
}
