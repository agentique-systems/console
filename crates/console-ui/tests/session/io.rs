//! Required tests 7 to 9 and 13: the pane's size, input, sync states, and keyboard focus.

use console_input::{MouseMode, TerminalModes};
use console_protocol::pb;
use console_render::document::{Request, SyncState};
use console_ui::blocks::{BlockAction, action_id, header_id};
use console_ui::input::PasteRisk;
use console_ui::session::{
    PendingPaste, SessionMessage, SessionRequest, jump_id, preedit_id, rows_id, status_id,
    sync_text,
};
use console_ui::terminal::{REGION_TEXT_MAX_BYTES, grid_size_for, region_text};
use gpui::{Focusable, InputHandler, Modifiers, MouseButton, TestAppContext, point, px, size};

use super::fake::{Block, Daemon, bid, cursor};
use super::{Answers, Fixture, PANE, assert_px, options, shown};

fn history(blocks: u64) -> Daemon {
    Daemon::with((1..=blocks).map(|n| Block::generated(n, 5)).collect())
}

fn subscribes(requests: &[SessionRequest]) -> Vec<&pb::DocumentSubscribeRequest> {
    requests
        .iter()
        .filter_map(|request| match request {
            SessionRequest::Document(Request::Subscribe(subscribe)) => Some(subscribe),
            _ => None,
        })
        .collect()
}

// --- required test 7: size ------------------------------------------------------------------------

#[gpui::test]
fn each_settled_size_is_sent_once_and_never_zero(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(40));
    let metrics = t.metrics();
    let first = grid_size_for(PANE, &metrics);
    assert!(first.0 >= 20 && first.1 >= 10, "a real grid: {first:?}");

    // The size goes out before anything else, and the subscription carries the width.
    let sent = t.sent();
    assert_eq!(sent[0], SessionRequest::Resize { cols: first.0, rows: first.1 });
    let subscribe = subscribes(&sent);
    assert_eq!(subscribe.len(), 1);
    assert_eq!(subscribe[0].cols, u32::from(first.0));
    assert_eq!(t.resizes(), [first]);
    assert_eq!(t.frame().size, Some(first));

    // More frames at the same size send nothing.
    let quiet = t.sent().len();
    t.wheel(40.);
    t.wheel(-40.);
    assert_eq!(t.resizes().len(), 1);
    assert!(!t.outbox.since(quiet).iter().any(|r| matches!(r, SessionRequest::Resize { .. })));

    // A narrower pane: one resize, the model's width follows, and the rows are asked for
    // again at that width.
    let before = t.sent().len();
    let narrow = size(px(480.), px(600.));
    t.resize(narrow);
    let second = grid_size_for(narrow, &metrics);
    assert_ne!(second.0, first.0);
    assert_eq!(t.resizes(), [first, second]);
    let after = t.outbox.since(before);
    let windows: Vec<u32> = after
        .iter()
        .filter_map(|request| match request {
            SessionRequest::Document(Request::SetWindow(window)) => Some(window.cols),
            _ => None,
        })
        .collect();
    assert!(!windows.is_empty(), "the daemon is told the new width");
    assert!(windows.iter().all(|cols| *cols == u32::from(second.0)), "{windows:?}");
    let fetches: Vec<u32> = after
        .iter()
        .filter_map(|request| match request {
            SessionRequest::Document(Request::FetchRows(fetch)) => Some(fetch.cols),
            _ => None,
        })
        .collect();
    assert!(!fetches.is_empty(), "rows are laid out for a width: they are fetched again");
    assert!(fetches.iter().all(|cols| *cols == u32::from(second.0)));
    assert_eq!(t.frame().size, Some(second));
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.grid_size()), Some(second));

    // A shorter pane of the same width: the rows changed, so the daemon is told; the
    // model's width did not, so nothing is fetched again.
    let before = t.sent().len();
    let short = size(px(480.), px(300.));
    t.resize(short);
    let third = grid_size_for(short, &metrics);
    assert_eq!((third.0, third.1 < second.1), (second.0, true));
    assert_eq!(t.resizes(), [first, second, third]);
    assert!(!t.outbox.since(before).iter().any(|request| {
        matches!(request, SessionRequest::Document(Request::SetWindow(window)) if window.cols != u32::from(second.0))
    }));

    // A pane without area sends nothing and shows nothing.
    let before = t.sent().len();
    for hidden in
        [size(px(0.), px(0.)), size(px(480.), px(0.)), size(px(0.), px(300.)), size(px(3.), px(2.))]
    {
        t.resize(hidden);
        assert_eq!(t.outbox.since(before), [], "a pane of {hidden:?}");
        assert_eq!(t.frame().size, None);
        assert!(t.frame().blocks.is_empty());
    }
    // New output while hidden asks for nothing either.
    let message = t.daemon.open(Block::output(99, &["while hidden"]));
    t.deliver(message);
    assert_eq!(t.outbox.since(before), []);

    // Back at the size it had: nothing to tell the daemon, and the output is there.
    t.resize(short);
    assert_eq!(t.resizes(), [first, second, third]);
    assert_eq!(t.frame().blocks.last().map(|block| block.id), Some(bid(99)));
    for (cols, rows) in t.resizes() {
        assert!(cols > 0 && rows > 0);
    }
}

#[gpui::test]
fn a_pane_without_area_does_not_even_subscribe(cx: &mut TestAppContext) {
    let mut t = Fixture::open_with(cx, history(5), options(), size(px(0.), px(0.)), Answers::All);
    assert_eq!(t.sent(), []);
    assert_eq!(t.stats().frames, 0);
    assert_eq!(t.pass_time(1_000), 0);
    assert_eq!(t.sent(), []);

    // It gets a pane: the size, then the subscription.
    t.resize(PANE);
    let sent = t.sent();
    assert!(matches!(sent[0], SessionRequest::Resize { .. }), "{sent:?}");
    assert!(matches!(sent[1], SessionRequest::Document(Request::Subscribe(_))), "{sent:?}");
    assert_eq!(t.frame().blocks.last().map(|block| block.id), Some(bid(5)));
}

// --- required test 8: input -----------------------------------------------------------------------

#[gpui::test]
fn typed_keys_reach_the_transport_as_bytes(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(40));
    let sent = t.sent().len();

    // Without the focus the view takes no key.
    t.keys("a");
    assert_eq!(t.input_since(sent), b"");

    t.focus();
    t.keys("l s enter");
    assert_eq!(t.input_since(sent), b"ls\r");
    t.keys("ctrl-c");
    assert_eq!(t.input_since(sent), b"ls\r\x03");
    // Tab, Home and End are bound for the chrome only: in the terminal they are the
    // session's (completion, line editing).
    let sent = t.sent().len();
    t.keys("tab home end");
    assert_eq!(t.input_since(sent), b"\t\x1b[H\x1b[F");
    assert!(t.following(), "the view did not scroll");

    // Plain paging keys are the session's; with Shift they scroll the view (the binding
    // contract of `default_key_bindings`).
    let sent = t.sent().len();
    t.keys("pageup");
    assert_eq!(t.input_since(sent), b"\x1b[5~");
    assert!(t.following(), "the view did not scroll");
    let top = t.frame().blocks[0].id;
    t.keys("shift-pageup");
    assert_eq!(t.input_since(sent), b"\x1b[5~", "nothing more was sent");
    assert!(!t.following());
    assert_ne!(t.frame().blocks[0].id, top, "a page further up");
    t.keys("shift-end");
    assert!(t.following());
    assert_eq!(t.input_since(sent), b"\x1b[5~");
    t.keys("shift-home");
    assert_eq!((t.frame().blocks[0].id, t.frame().blocks[0].top), (bid(1), px(0.)));
    t.keys("shift-pagedown");
    assert!(t.frame().blocks[0].id != bid(1) || t.frame().blocks[0].top < px(0.));
}

#[gpui::test]
fn a_risky_paste_waits_for_the_users_answer(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(3));
    t.focus();
    let sent = t.sent().len();

    // One line: pasted at once.
    t.view(|view, window, cx| view.paste("echo hi", window, cx));
    assert_eq!(t.input_since(sent), b"echo hi");
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.pending_paste()), None);

    // Two lines into a shell without bracketed paste: nothing is sent, and the request is
    // there for the owner's dialog, with the text unchanged.
    let sent = t.sent().len();
    t.view(|view, window, cx| view.paste("rm -rf a\nrm -rf b", window, cx));
    assert_eq!(t.input_since(sent), b"");
    let pending = t.session.read_with(&t.cx, |view, _| view.pending_paste());
    assert_eq!(
        pending,
        Some(PendingPaste { text: "rm -rf a\nrm -rf b".to_owned(), reason: PasteRisk::MultiLine })
    );

    // "No": nothing is sent and nothing is left pending.
    t.view(|view, window, cx| view.confirm_paste(false, window, cx));
    assert_eq!(t.input_since(sent), b"");
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.pending_paste()), None);

    // "Yes": the text of that request, line breaks as carriage returns.
    t.view(|view, window, cx| view.paste("ls\npwd", window, cx));
    t.view(|view, window, cx| view.confirm_paste(true, window, cx));
    assert_eq!(t.input_since(sent), b"ls\rpwd");
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.pending_paste()), None);
    // An answer without a question does nothing.
    t.view(|view, window, cx| view.confirm_paste(true, window, cx));
    assert_eq!(t.input_since(sent), b"ls\rpwd");

    // With bracketed paste (modes arrive through `receive`) the paste is marked and sent.
    let sent = t.sent().len();
    t.deliver(SessionMessage::Modes(TerminalModes {
        bracketed_paste: true,
        ..TerminalModes::default()
    }));
    t.view(|view, window, cx| view.paste("a\nb", window, cx));
    assert_eq!(t.input_since(sent), b"\x1b[200~a\rb\x1b[201~");
    assert_eq!(t.session.read_with(&t.cx, |view, _| view.pending_paste()), None);
}

#[gpui::test]
fn the_mouse_and_the_wheel_go_where_the_modes_say(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, history(40));
    let metrics = t.metrics();
    let cell = |col: f32, row: f32| {
        point(metrics.cell_width * (col + 0.5), metrics.line_height * (row + 0.5))
    };
    let none = Modifiers::none();

    // No mouse mode: a click focuses the terminal and reports nothing; the wheel scrolls
    // the list.
    let sent = t.sent().len();
    t.cx.simulate_mouse_down(cell(2., 3.), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(2., 3.), MouseButton::Left, none);
    t.settle();
    assert_eq!(t.input_since(sent), b"");
    let terminal = t.session.read_with(&t.cx, |view, cx| view.focus_handle(cx));
    assert!(t.cx.update(|window, _| terminal.is_focused(window)), "a click focuses the terminal");
    t.wheel(100.);
    assert!(!t.following(), "the wheel scrolled the list");
    assert_eq!(t.input_since(sent), b"");

    // A mouse mode on the primary screen is withheld from the input element (the cells
    // would be the pane's, not the program's; see `rules.rs`): still no report, and the
    // wheel still scrolls the list.
    t.deliver(SessionMessage::Modes(TerminalModes {
        mouse: MouseMode::Normal,
        mouse_sgr: true,
        ..TerminalModes::default()
    }));
    let before = t.frame();
    t.cx.simulate_mouse_down(cell(2., 3.), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(2., 3.), MouseButton::Left, none);
    t.settle();
    t.wheel_at(cell(5., 5.), 3. * f32::from(metrics.line_height));
    assert_eq!(t.input_since(sent), b"");
    let after = t.frame();
    let moved = shown(&after, before.blocks[1].id).top - before.blocks[1].top;
    assert_px(moved, metrics.line_height * 3., "the list scrolled by the wheel's three rows");
    let before = after;

    // On the alt screen the mode applies: presses and the wheel are the program's, in
    // cells of the pane, which is its screen there. Without a mode the wheel does nothing
    // (alternate scroll is the encoder's decision, and it sends nothing today).
    let message = t.daemon.alt_screen(80, 24, &["less"], Some(cursor(0, 0)));
    t.deliver(message);
    let sent = t.sent().len();
    t.cx.simulate_mouse_down(cell(2., 3.), MouseButton::Left, none);
    t.cx.simulate_mouse_up(cell(2., 3.), MouseButton::Left, none);
    t.settle();
    assert_eq!(t.input_since(sent), b"\x1b[<0;3;4M\x1b[<0;3;4m");
    let sent = t.sent().len();
    t.wheel_at(cell(5., 5.), -2. * f32::from(metrics.line_height));
    let report = t.input_since(sent);
    assert!(report.starts_with(b"\x1b[<65;6;6M"), "{:?}", String::from_utf8_lossy(&report));
    t.deliver(SessionMessage::Modes(TerminalModes::default()));
    let sent = t.sent().len();
    t.wheel_at(cell(5., 5.), 100.);
    assert_eq!(t.outbox.since(sent), []);
    let message = t.daemon.alt_screen_off();
    t.deliver(message);
    assert_eq!(t.frame().blocks[0].top, before.blocks[0].top, "the list is where it was");
}

#[gpui::test]
fn the_preedit_text_is_drawn_at_the_cursor_and_never_sent(cx: &mut TestAppContext) {
    // A prompt that holds the cursor in its third column.
    let prompt = Block::prompt(2, "$ ").with(|info| {
        info.lifecycle = pb::BlockLifecycle::Active as i32;
        info.cursor = Some(cursor(2, 0));
    });
    let mut t = Fixture::open(cx, Daemon::with(vec![Block::output(1, &["hello"]), prompt]));
    t.focus();
    let document = t.daemon.document;
    assert!(t.bounds(preedit_id(document)).is_none(), "no composition, no preedit text");

    // The input method composes: the preedit string stands at the cursor's cell.
    let sent = t.sent().len();
    let mut ime = t.session.read_with(&t.cx, |view, _| view.input_handler());
    t.cx.update(|window, cx| ime.replace_and_mark_text_in_range(None, "にほ", None, window, cx));
    t.settle();
    let metrics = t.metrics();
    let preedit = t.bounds(preedit_id(document)).expect("the preedit text is painted");
    let rows = t.bounds(rows_id(bid(2))).expect("the prompt is painted");
    assert_px(preedit.left(), metrics.cell_width * 2., "at the cursor's column");
    assert_px(preedit.top(), rows.top(), "on the cursor's row");
    assert!(preedit.size.width > px(0.));
    assert_eq!(t.input_since(sent), b"", "a preedit string is never sent");

    // The commit is sent, and the preedit text is gone.
    t.cx.update(|window, cx| ime.replace_text_in_range(None, "日本", window, cx));
    t.settle();
    assert_eq!(t.input_since(sent), "日本".as_bytes());
    assert!(t.bounds(preedit_id(document)).is_none());
}

// --- required test 9: sync states -------------------------------------------------------------------

#[gpui::test]
fn every_sync_state_is_shown_and_recovery_asks_once(cx: &mut TestAppContext) {
    let mut t = Fixture::open_with(cx, history(6), options(), PANE, Answers::None);
    let document = t.daemon.document;
    let state = |t: &Fixture| t.session.read_with(&t.cx, |view, _| view.document().sync_state());

    // Subscribing: the request is out, nothing has come back.
    assert_eq!(subscribes(&t.sent()).len(), 1);
    assert_eq!(state(&t), SyncState::Subscribing);
    assert_eq!(t.frame().status.as_deref(), Some("Loading the session…"));
    let line = t.bounds(status_id(document)).expect("the status line is painted");
    assert_eq!((line.left(), line.top(), line.size.width), (px(0.), px(0.), PANE.width));

    // Live: no status line.
    let snapshot = t.daemon.snapshot();
    t.deliver(snapshot);
    assert_eq!(state(&t), SyncState::Live);
    assert_eq!(t.frame().status, None);
    assert!(t.bounds(status_id(document)).is_none());
    assert_eq!(t.frame().blocks.len(), 6);

    // A delta the model refuses (a block id that is no id): the view asks for a snapshot,
    // once, however many frames follow, and says so over the content it still shows.
    let before = t.sent().len();
    let seq = t.daemon.seq + 1;
    let refused = SessionMessage::Delta(pb::DocumentDelta {
        document_id: document.to_bytes().to_vec(),
        seq,
        ops: vec![pb::DocumentOp { op: Some(pb::document_op::Op::BlockRemoved(vec![1, 2, 3])) }],
    });
    t.deliver(refused.clone());
    for _ in 0..3 {
        t.wheel(10.);
        t.wheel(-10.);
    }
    assert_eq!(state(&t), SyncState::AwaitingSnapshot { ignored_replays: 0 });
    let asked = t.outbox.since(before);
    let again = subscribes(&asked);
    assert_eq!(again.len(), 1, "one request, not one per frame: {asked:?}");
    assert!(again[0].force_snapshot);
    assert_eq!(
        t.frame().status.as_deref(),
        Some("Out of step with the daemon: waiting for a fresh copy…")
    );
    assert_eq!(t.frame().blocks.len(), 6, "the last good content stays");

    // A second refusal: the view gives up, shows why, and asks for nothing more.
    let before = t.sent().len();
    t.deliver(refused);
    let failed = state(&t);
    assert!(matches!(failed, SyncState::Failed { .. }), "{failed:?}");
    let text = t.frame().status.expect("a failure is shown");
    assert_eq!(Some(text.to_string()), sync_text(&failed, true));
    assert!(text.starts_with("This view stopped updating: field `block_removed`"), "{text}");
    assert!(t.bounds(status_id(document)).is_some());
    t.wheel(10.);
    assert_eq!(t.pass_time(2_000), 0);
    assert_eq!(subscribes(&t.outbox.since(before)).len(), 0, "a view that gave up is quiet");
    assert_eq!(t.frame().blocks.len(), 6);

    // A new connection: it subscribes again, once, and a snapshot brings it back.
    let before = t.sent().len();
    t.deliver(SessionMessage::ConnectionReset);
    assert_eq!(subscribes(&t.outbox.since(before)).len(), 1);
    assert!(t.frame().status.is_some());
    let message = t.daemon.open(Block::output(7, &["after the reconnect"]));
    drop(message); // The delta was sent on the old connection; the snapshot has the block.
    let snapshot = t.daemon.snapshot();
    t.deliver(snapshot);
    assert_eq!(state(&t), SyncState::Live);
    assert_eq!(t.frame().status, None);
    assert_eq!(t.frame().blocks.len(), 7);

    // A reconnect of a view that is in step says "reconnecting" and resumes from its
    // sequence number.
    let before = t.sent().len();
    t.deliver(SessionMessage::ConnectionReset);
    assert_eq!(t.frame().status.as_deref(), Some("Reconnecting to the session…"));
    let asked = t.outbox.since(before);
    let again = subscribes(&asked);
    assert_eq!((again.len(), again[0].last_seq, again[0].force_snapshot), (1, t.daemon.seq, false));
    let replay = t.daemon.replay();
    t.deliver(replay);
    assert_eq!(t.frame().status, None);
}

// --- required test 13: keyboard focus ---------------------------------------------------------------

#[gpui::test]
fn focus_goes_from_the_list_through_header_and_actions_to_jump_to_bottom(cx: &mut TestAppContext) {
    // One command among plain output, scrolled so that it is on screen and the pane does
    // not follow: the stops are the terminal, the header, its actions, "jump to bottom".
    let mut blocks: Vec<Block> = (1..=30).map(|n| Block::generated(n, 5)).collect();
    blocks.insert(27, Block::command(100, "cargo test", &["ok"]));
    let mut t = Fixture::open(cx, Daemon::with(blocks));
    t.wheel(30.);
    assert!(t.frame().jump_to_bottom && t.bounds(header_id(bid(100))).is_some());
    let focused = |t: &mut Fixture| t.cx.update(|window, cx| window.focused(cx));

    // The list: focusing the view focuses the terminal, which takes the keys (typing is
    // tested in `typed_keys_reach_the_transport_as_bytes`; here it would also return the
    // pane to the newest output).
    t.focus();
    let terminal = t.session.read_with(&t.cx, |view, cx| view.focus_handle(cx));
    assert_eq!(focused(&mut t), Some(terminal.clone()));

    // F6 leaves the terminal for the first header. A header performs nothing: Enter on it
    // activates nothing and types nothing. (A key that types returns to the terminal; see
    // `rules::typing_on_a_block_header_goes_to_the_terminal`.)
    let sent = t.sent().len();
    t.keys("f6");
    let header = focused(&mut t).expect("the header takes the focus");
    assert_ne!(header, terminal);
    t.press("enter");
    assert_eq!(t.outbox.since(sent), [], "the header emits nothing and types nothing");
    assert_eq!(focused(&mut t), Some(header));

    // Tab: every action the header offers, in the chrome's order. Enter activates. The
    // block has one row: the model does not collapse it, so there is no collapse toggle and
    // no stop for one (a block that has it: `rules::collapsing_is_offered_only_where_…`).
    assert!(t.bounds(action_id(bid(100), BlockAction::ToggleCollapse)).is_none());
    let offered = [
        BlockAction::CopyCommand,
        BlockAction::CopyOutput,
        BlockAction::Rerun,
        BlockAction::Bookmark,
        BlockAction::Export,
    ];
    for action in offered {
        t.keys("tab");
        let sent = t.sent().len();
        t.press("enter");
        assert_eq!(
            t.outbox.since(sent),
            [SessionRequest::Action { block: bid(100), action }],
            "the stop after the previous one is {action:?}"
        );
    }

    // Then "jump to bottom"; Enter follows output again. The control is gone with that, and
    // the keyboard is back in the terminal, not nowhere.
    t.keys("tab");
    assert!(!t.following());
    t.press("enter");
    assert!(t.following());
    assert!(t.bounds(jump_id(t.daemon.document)).is_none());
    assert_eq!(focused(&mut t), Some(terminal.clone()));

    // Shift+Tab goes back, and Escape returns to the terminal from anywhere in the chrome.
    t.wheel(30.);
    t.keys("f6");
    let header_again = focused(&mut t).expect("the header");
    assert_ne!(header_again, terminal);
    t.keys("tab");
    assert_ne!(focused(&mut t), Some(header_again.clone()));
    t.keys("shift-tab");
    assert_eq!(focused(&mut t), Some(header_again));
    t.keys("escape");
    assert_eq!(focused(&mut t), Some(terminal.clone()));
    let sent = t.sent().len();
    t.keys("escape");
    assert_eq!(t.input_since(sent), b"\x1b", "in the terminal, Escape is the session's");

    // In the chrome, plain paging keys scroll the view and type nothing. The header leaves
    // the screen with that page, and the focus returns to the terminal.
    t.keys("f6");
    assert_ne!(focused(&mut t), Some(terminal.clone()));
    let sent = t.sent().len();
    let top = t.frame().blocks[0].id;
    t.keys("pageup");
    assert_ne!(t.frame().blocks[0].id, top);
    assert_eq!(t.input_since(sent), b"");
    assert!(t.bounds(header_id(bid(100))).is_none());
    assert_eq!(focused(&mut t), Some(terminal));
}

#[gpui::test]
fn the_rows_of_a_block_are_one_bounded_text_node(cx: &mut TestAppContext) {
    // The accessible text of a block is the text of its rows on screen: bounded by the
    // pane, whatever the block holds.
    let active =
        Block::generated(1, 4_000).with(|info| info.lifecycle = pb::BlockLifecycle::Active as i32);
    let mut t = Fixture::open(cx, Daemon::with(vec![active]));
    let frame = t.frame();
    let block = shown(&frame, bid(1));
    assert_eq!(block.hidden_rows, None, "a block that still runs is not collapsed");
    let rows = block.rows.as_ref().unwrap();
    let pane_rows = usize::from(grid_size_for(PANE, &t.metrics()).1);
    let held = rows.snapshot.rows.len();
    assert!(held >= pane_rows && held <= 3 * pane_rows, "{held} rows in the snapshot");
    assert_eq!(rows.first_row + held as u64, 4_000, "the newest rows");
    let text = region_text(&rows.snapshot, 0);
    assert!(text.len() <= REGION_TEXT_MAX_BYTES && text.ends_with("b1 r3999"), "{}", text.len());
    assert!(t.bounds(rows_id(bid(1))).is_some());
    // What the painter painted is what is inside the pane.
    let painted = t.stats().last_rows_painted;
    assert!(
        painted >= pane_rows as u64 && painted <= pane_rows as u64 + 1,
        "{painted} rows painted"
    );
}
