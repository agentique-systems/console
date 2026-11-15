//! Required tests 1 to 6: what a session looks like, late rows, follow mode, a growing
//! active block, collapsing, and the alt screen.

use console_domain::{BlockKind, BlockLifecycle, CommandMeta, ExecEnv, ExitInfo, Timestamp, Trust};
use console_render::document::Request;
use console_ui::blocks::{
    BlockAction, CommandHeaderModel, HeaderContent, HeaderPart, action_id, collapsed_notice_id,
    header_content, header_id, part_id,
};
use console_ui::session::{
    PLACEHOLDER_MARK, SessionRequest, alt_screen_id, jump_id, rows_id, tail_rows_id,
};
use console_ui::terminal::{CursorShape, grid_size_for, region_text};
use gpui::{Modifiers, TestAppContext, px, size};

use super::fake::{Block, Daemon, STARTED_MS, bid, cursor};
use super::{Answers, Fixture, PANE, assert_px, options, rows_text, shown};

/// Sixty blocks of five generated rows each, every fourth of them a command: far more than
/// a pane holds.
fn long_history() -> Daemon {
    Daemon::with(
        (1..=60)
            .map(|n| {
                if n % 4 == 0 {
                    Block::command(n, &format!("make step-{n}"), &[]).with(|info| {
                        info.row_count = 5;
                        info.line_count = 5;
                    })
                } else {
                    Block::generated(n, 5)
                }
            })
            .collect(),
    )
}

/// The chrome's content for a block the model does not collapse: the view offers no collapse
/// toggle where it would do nothing (see `rules::collapsing_is_offered_only_where_…`).
fn without_toggle(mut content: HeaderContent) -> HeaderContent {
    content.actions.retain(|action| *action != BlockAction::ToggleCollapse);
    content
}

// --- required test 1: a scripted session ----------------------------------------------------------

#[gpui::test]
fn a_scripted_session_shows_what_the_model_says(cx: &mut TestAppContext) {
    // A prompt and a finished command are there when the view subscribes.
    let daemon = Daemon::with(vec![
        Block::prompt(1, "PS C:\\src> cargo test"),
        Block::command(2, "cargo test", &["running 2 tests", "test a ... ok", "test result: ok"]),
    ]);
    let mut t = Fixture::open(cx, daemon);

    // Then the user types a second command; its metadata is not verified, and it runs.
    let message = t.daemon.open(Block::prompt(3, "PS C:\\src> git status"));
    t.deliver(message);
    let second = Block::running(4, "git status", &["On branch main", ""]).with(|info| {
        info.trust = console_protocol::pb::Trust::Unverified as i32;
        info.cursor = Some(cursor(0, 1));
    });
    let message = t.daemon.open(second);
    t.deliver(message);

    let frame = t.frame();
    let ids: Vec<_> = frame.blocks.iter().map(|block| block.id).collect();
    assert_eq!(ids, [bid(1), bid(2), bid(3), bid(4)], "document order, top to bottom");
    assert_eq!(frame.status, None, "in step with the daemon");
    assert!(frame.alt_screen.is_none() && !frame.jump_to_bottom);

    // Exact visible text per block.
    assert_eq!(rows_text(shown(&frame, bid(1))), "PS C:\\src> cargo test");
    assert_eq!(rows_text(shown(&frame, bid(2))), "running 2 tests\ntest a ... ok\ntest result: ok");
    assert_eq!(rows_text(shown(&frame, bid(3))), "PS C:\\src> git status");
    assert_eq!(rows_text(shown(&frame, bid(4))), "On branch main\n", "an empty row is a row");
    for block in &frame.blocks {
        let rows = block.rows.as_ref().expect("every block has rows");
        assert_eq!((rows.first_row, rows.missing), (0, 0), "{}: all rows are loaded", block.id);
    }

    // Prompts have no header; commands have exactly the header the chrome derives from the
    // model's metadata: status, duration, trust.
    assert!(shown(&frame, bid(1)).header.is_none() && shown(&frame, bid(3)).header.is_none());
    let finished = CommandHeaderModel {
        block: bid(2),
        meta: CommandMeta {
            command: Some("cargo test".to_owned()),
            cwd: None,
            started_at: Some(Timestamp(STARTED_MS)),
            ended_at: Some(Timestamp(STARTED_MS + 2_000)),
            exit: Some(ExitInfo::Code(0)),
        },
        lifecycle: BlockLifecycle::Finished,
        trust: Trust::Verified,
        exec_env: ExecEnv::Host,
        now: Timestamp(STARTED_MS + 5_000),
        collapsed: false,
        total_rows: 3,
        command_truncated: false,
    };
    let header = shown(&frame, bid(2)).header.clone().expect("a command has a header");
    assert_eq!(*header, without_toggle(header_content(&finished)));
    assert_eq!(header.status.text, "succeeded");
    assert!(!header.unverified);

    let running = CommandHeaderModel {
        block: bid(4),
        meta: CommandMeta {
            command: Some("git status".to_owned()),
            cwd: None,
            started_at: Some(Timestamp(STARTED_MS)),
            ended_at: None,
            exit: None,
        },
        lifecycle: BlockLifecycle::Active,
        trust: Trust::Unverified,
        total_rows: 2,
        command_truncated: false,
        ..finished.clone()
    };
    let header = shown(&frame, bid(4)).header.clone().expect("a command has a header");
    assert_eq!(*header, without_toggle(header_content(&running)));
    assert_eq!(header.status.text, "running");
    assert!(header.unverified, "trust comes from the model, and is shown");

    // The cursor is on the block that holds it; without the focus it is a hollow block.
    let rows = shown(&frame, bid(4)).rows.clone().unwrap();
    let painted = rows.snapshot.cursor.expect("the active block draws the cursor");
    assert_eq!((painted.col, painted.row, painted.visible), (0, 1, true));
    assert_eq!(painted.shape, CursorShape::HollowBlock);
    assert!(shown(&frame, bid(2)).rows.as_ref().unwrap().snapshot.cursor.is_none());

    // Where it is painted: each block under the one before, rows under their header, each
    // as wide as the pane.
    let line = t.metrics().line_height;
    let prompt = t.bounds(rows_id(bid(1))).expect("the prompt's rows are painted");
    assert_eq!((prompt.left(), prompt.top()), (px(0.), px(0.)));
    assert_px(prompt.size.height, line, "one row");
    assert_eq!(prompt.size.width, PANE.width);
    let header = t.bounds(header_id(bid(2))).expect("the header is painted");
    assert_px(header.top(), prompt.bottom(), "the header follows the prompt");
    assert_eq!(header.size.width, PANE.width);
    let rows = t.bounds(rows_id(bid(2))).expect("the output is painted");
    assert!(rows.top() >= header.bottom() && rows.top() - header.bottom() < px(1.), "{rows:?}");
    assert_px(rows.size.height, line * 3., "three rows");
    let next = t.bounds(rows_id(bid(3))).expect("the second prompt is painted");
    assert_px(next.top(), rows.bottom(), "blocks tile");
    assert!(t.bounds(header_id(bid(1))).is_none(), "a prompt has no header");

    // Trust and status are painted parts of the header, never colour alone.
    assert!(t.bounds(part_id(bid(4), HeaderPart::TrustBadge)).is_some());
    assert!(t.bounds(part_id(bid(2), HeaderPart::TrustBadge)).is_none());
    for block in [bid(2), bid(4)] {
        assert!(t.bounds(part_id(block, HeaderPart::StatusIcon)).is_some());
        assert!(t.bounds(part_id(block, HeaderPart::StatusText)).is_some());
    }

    // The command ends with exit code 1 after seven seconds.
    let message = t.daemon.finish(bid(4), 1, 7);
    t.deliver(message);
    let frame = t.frame();
    let header = shown(&frame, bid(4)).header.clone().unwrap();
    assert_eq!(header.status.text, "failed · exit 1");
    assert_eq!(header.duration.as_deref(), Some("7.0 s"));
    assert!(header.unverified);
    assert_eq!(rows_text(shown(&frame, bid(4))), "On branch main\n", "the rows were fetched again");
    assert!(shown(&frame, bid(4)).rows.as_ref().unwrap().snapshot.cursor.is_none());
}

#[gpui::test]
fn a_command_without_rows_still_shows_its_header(cx: &mut TestAppContext) {
    // The command is one block and its output another: the command block has no rows, so
    // the model gives it no height until the view tells it the header's.
    let daemon = Daemon::with(vec![
        Block::command(1, "cd src", &[]),
        Block::command(2, "ls", &[]),
        Block::output(3, &["Cargo.toml", "src"])
            .with(|info| info.parent_id = bid(2).to_bytes().to_vec()),
    ]);
    let mut t = Fixture::open(cx, daemon);

    let frame = t.frame();
    let ids: Vec<_> = frame.blocks.iter().map(|block| block.id).collect();
    assert_eq!(ids, [bid(1), bid(2), bid(3)]);
    assert_eq!(shown(&frame, bid(1)).header.as_ref().unwrap().command.lines, ["cd src"]);
    assert!(shown(&frame, bid(1)).rows.is_none());
    assert_eq!(rows_text(shown(&frame, bid(3))), "Cargo.toml\nsrc");

    let first = t.bounds(header_id(bid(1))).expect("the first header is painted");
    let second = t.bounds(header_id(bid(2))).expect("the second header is painted");
    let output = t.bounds(rows_id(bid(3))).expect("the output is painted");
    assert_eq!(first.top(), px(0.));
    assert!(first.size.height > px(10.));
    assert_px(second.top(), first.bottom().ceil(), "headers tile");
    assert_px(output.top(), second.bottom().ceil(), "the output follows its command");

    // A command that arrives later, also without rows.
    let message = t.daemon.open(Block::running(4, "sleep 5", &[]));
    t.deliver(message);
    assert!(t.bounds(header_id(bid(4))).is_some(), "a command without output shows at once");
    assert_eq!(t.frame().blocks.last().unwrap().id, bid(4));
}

#[gpui::test]
fn each_kind_of_block_has_its_own_chrome(cx: &mut TestAppContext) {
    let daemon = Daemon::with(vec![
        Block::new(1, BlockKind::GenericOutput, &["background job done"]),
        Block::of_kind(2, "console.chart", &[]),
        Block::new(3, BlockKind::Table, &[]),
        Block::prompt(4, "$ "),
    ]);
    let mut t = Fixture::open(cx, daemon);
    let frame = t.frame();

    // Generic output: no metadata, none invented; a thin line and the rows.
    let generic = shown(&frame, bid(1));
    assert!(generic.header.is_none() && generic.error.is_none());
    assert_eq!(rows_text(generic), "background job done");
    let rows = t.bounds(rows_id(bid(1))).unwrap();
    assert!(rows.top() > px(0.) && rows.top() < px(10.), "under the line: {rows:?}");

    // A kind this build does not know, and a kind it has no renderer for: the error block
    // with the kind id, and nothing else.
    for (block, kind) in [(bid(2), "console.chart"), (bid(3), "console.table")] {
        let error = shown(&frame, block).error.clone().expect("an error block");
        assert_eq!(error.title, format!("Unsupported content · {kind}"));
        assert!(error.text.is_empty() && shown(&frame, block).header.is_none());
    }
}

// --- required test 2: late rows and measured heights ---------------------------------------------

#[gpui::test]
fn late_rows_fill_placeholders_without_moving_anything(cx: &mut TestAppContext) {
    let mut t = Fixture::open_with(cx, long_history(), options(), PANE, Answers::HoldRows);
    assert!(!t.held.is_empty(), "the rows of the blocks on screen were asked for");

    // Nothing has arrived: every row is a placeholder of a row's height.
    let before = t.frame();
    assert!(!before.blocks.is_empty());
    for block in &before.blocks {
        let rows = block.rows.as_ref().expect("rows are laid out before they are loaded");
        assert_eq!(rows.missing, rows.snapshot.rows.len(), "{}", block.id);
        assert!(rows.snapshot.rows.iter().all(|row| row.text == PLACEHOLDER_MARK));
    }
    let last = before.blocks.last().unwrap();
    assert_eq!(last.id, bid(60));
    assert_px(last.top + last.height, PANE.height, "the pane follows the end");

    // The rows arrive: the placeholders are filled, and no block has moved or grown.
    t.release_rows();
    let after = t.frame();
    assert_eq!(after.blocks.len(), before.blocks.len());
    for (was, is) in before.blocks.iter().zip(&after.blocks) {
        assert_eq!((was.id, was.top, was.height), (is.id, is.top, is.height));
        let rows = is.rows.as_ref().unwrap();
        assert_eq!(rows.missing, 0, "{}", is.id);
        assert_eq!(rows.top, was.rows.as_ref().unwrap().top);
    }
    assert_eq!(rows_text(shown(&after, bid(59))), "b59 r0\nb59 r1\nb59 r2\nb59 r3\nb59 r4");
}

#[gpui::test]
fn scrolling_moves_the_content_by_exactly_the_scroll_distance(cx: &mut TestAppContext) {
    // Blocks that enter from above are laid out for the first time: their headers are
    // measured and their heights replace the estimates. None of that may move what the
    // user is reading: every block that stays on screen moves by the wheel's distance and
    // by nothing else.
    let mut t = Fixture::open_with(cx, long_history(), options(), PANE, Answers::HoldRows);
    t.release_rows();

    for distance in [35., 120., 61., 240., 7., 333., 90.] {
        let before = t.frame();
        t.wheel(distance);
        let moved = t.frame();
        assert!(!t.following(), "a scroll up stops following");
        let mut compared = 0;
        for was in &before.blocks {
            if let Some(is) = moved.blocks.iter().find(|block| block.id == was.id) {
                assert_px(
                    is.top - was.top,
                    px(distance),
                    &format!("block {} after {distance}", was.id),
                );
                compared += 1;
            }
        }
        assert!(compared >= 3, "blocks stay on screen across a scroll of {distance}");

        // The rows of the blocks that came into view arrive late: again nothing moves.
        t.release_rows();
        let loaded = t.frame();
        assert_eq!(loaded.blocks.len(), moved.blocks.len());
        for (was, is) in moved.blocks.iter().zip(&loaded.blocks) {
            assert_eq!((was.id, was.top, was.height), (is.id, is.top, is.height));
            assert!(is.rows.as_ref().is_none_or(|rows| rows.missing == 0));
        }
    }

    // And back down: the same, in the other direction.
    for distance in [50., 200.] {
        let before = t.frame();
        t.wheel(-distance);
        t.release_rows();
        let moved = t.frame();
        for was in &before.blocks {
            if let Some(is) = moved.blocks.iter().find(|block| block.id == was.id) {
                assert_px(
                    was.top - is.top,
                    px(distance),
                    &format!("block {} after -{distance}", was.id),
                );
            }
        }
    }
}

#[gpui::test]
fn a_block_first_seen_at_the_top_edge_gets_its_header_above_the_pane(cx: &mut TestAppContext) {
    // A command that was never laid out has, in the model, the height of its rows alone.
    // A scroll that lands the top edge inside those rows shows them where the model has
    // them. The block is then given its header's height: above the pane, where the header
    // belongs, with the rows on screen staying exactly where they are.
    let line = f32::from(Fixture::open(cx, Daemon::new()).metrics().line_height);
    let pane = f32::from(PANE.height);
    // Enough plain output under the command to keep it out of the first plan: more than
    // the pane and its overdraw (half a pane).
    let filler_blocks = ((1.5 * pane / line).ceil() as u64 + 4).div_ceil(5) + 1;
    let filler = filler_blocks as f32 * 5. * line;

    // The top edge lands deep inside a long block, and one row under the top of a short
    // one (nearer to the top than a header is tall).
    for (rows, depth, runs) in [(10_000_u64, 3.5_f32, true), (3, 2., false)] {
        let command = if runs {
            Block::running(1, "make world", &[])
        } else {
            Block::command(1, "make world", &[])
        };
        let mut blocks = vec![command.with(|info| {
            info.row_count = rows;
            info.line_count = rows;
        })];
        blocks.extend((2..2 + filler_blocks).map(|n| Block::generated(n, 5)));
        let mut t = Fixture::open(cx, Daemon::with(blocks));
        let before = t.frame();
        assert!(before.blocks.iter().all(|block| block.id != bid(1)), "not on screen yet");

        // Scroll up until `depth` rows of the command show above the plain output.
        let distance = filler - pane + depth * line;
        assert!(distance > 0. && distance < pane, "{distance} in a pane of {pane}");
        t.wheel(distance);
        let after = t.frame();
        assert_eq!(after.blocks[0].id, bid(1), "{rows} rows: the command is at the top edge");
        assert!(t.bounds(header_id(bid(1))).is_none(), "{rows} rows: its header is above");
        // The output under the command starts `depth` rows below the top edge, as scrolled.
        assert_px(shown(&after, bid(2)).top, px(depth * line), &format!("{rows} rows"));
        let shown_rows = shown(&after, bid(1)).rows.clone().expect("its last rows show");
        let last_row_bottom = shown_rows.top + px(line) * (rows - shown_rows.first_row) as f32;
        assert_px(last_row_bottom, px(depth * line), "the command's rows end where they did");
        // Everything that was on screen moved by the wheel's distance and by nothing else.
        let mut compared = 0;
        for was in &before.blocks {
            if let Some(is) = after.blocks.iter().find(|block| block.id == was.id) {
                assert_px(is.top - was.top, px(distance), &format!("{rows} rows, {}", was.id));
                compared += 1;
            }
        }
        assert!(compared >= 1, "{rows} rows: something stayed on screen");

        // One more row up: the header is still above, and the model has its height now.
        t.wheel(line);
        assert_px(shown(&t.frame(), bid(2)).top, px((depth + 1.) * line), "one row further");
        if !runs {
            // The short block's header comes into view with the next rows, above its rows.
            t.wheel(4. * line);
            let header = t.bounds(header_id(bid(1))).expect("the header is on screen now");
            let first_rows = t.bounds(rows_id(bid(1))).unwrap();
            assert!(header.bottom() <= first_rows.top() + px(0.5), "{header:?} {first_rows:?}");
        }
    }
}

#[gpui::test]
fn a_new_command_appears_with_its_header_in_one_frame(cx: &mut TestAppContext) {
    // The block is given an ordinary header's height when it arrives, so the frame that
    // first shows it already has the newest output at the bottom edge: no second frame
    // moves it there.
    let mut t = Fixture::open(cx, long_history());
    for n in 61..64 {
        let frames = t.stats().frames;
        let message = t.daemon.open(Block::running(n, "cargo run", &["Running target"]));
        t.deliver(message);
        assert_eq!(t.stats().frames, frames + 1, "block {n}: one delta, one frame");
        assert!(t.bounds(header_id(bid(n))).is_some(), "block {n}: the header is on screen");
        assert_px(bottom(&t), PANE.height, "the pane follows the new block");
    }
}

// --- required test 3: follow mode ------------------------------------------------------------------

/// The bottom edge of the last block of the frame.
fn bottom(t: &Fixture) -> gpui::Pixels {
    let frame = t.frame();
    let last = frame.blocks.last().expect("a block is on screen");
    last.top + last.height
}

#[gpui::test]
fn follow_mode_keeps_the_newest_output_in_view(cx: &mut TestAppContext) {
    let mut daemon = long_history();
    daemon.blocks.push(Block::running(61, "cargo build", &["Compiling a"]));
    let mut t = Fixture::open(cx, daemon);
    assert!(t.following(), "a new pane follows output");
    assert_px(bottom(&t), PANE.height, "the end of the document is at the bottom edge");

    // Output grows: the bottom stays in view.
    for step in 0..8 {
        let message = t.daemon.append(bid(61), &[&format!("Compiling crate-{step}")], None);
        t.deliver(message);
        assert_eq!(t.frame().blocks.last().unwrap().id, bid(61));
        assert_px(bottom(&t), PANE.height, "after growing");
        assert!(t.following());
    }
    assert!(!t.frame().jump_to_bottom && t.bounds(jump_id(t.daemon.document)).is_none());

    // A scroll up stops following: new output no longer moves the pane, and the way back
    // is offered.
    t.wheel(100.);
    assert!(!t.following());
    assert!(t.frame().jump_to_bottom);
    let before = t.frame();
    let message = t.daemon.append(bid(61), &["Compiling more", "Compiling even more"], None);
    t.deliver(message);
    let after = t.frame();
    for was in &before.blocks {
        if let Some(is) = after.blocks.iter().find(|block| block.id == was.id) {
            assert_eq!(is.top, was.top, "block {} moved under a reader", was.id);
        }
    }

    // "Jump to bottom" resumes.
    let button = t.bounds(jump_id(t.daemon.document)).expect("the control is painted");
    assert!(button.right() <= PANE.width && button.bottom() <= PANE.height, "{button:?}");
    t.cx.simulate_click(button.center(), Modifiers::none());
    t.settle();
    assert!(t.following());
    assert_px(bottom(&t), PANE.height, "back at the end");
    assert!(!t.frame().jump_to_bottom && t.bounds(jump_id(t.daemon.document)).is_none());
    let text = rows_text(shown(&t.frame(), bid(61)));
    assert!(text.ends_with("Compiling more\nCompiling even more"), "{text}");
}

#[gpui::test]
fn clear_puts_the_prompt_at_the_top_and_keeps_the_history(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, long_history());
    let message = t.daemon.open(Block::prompt(61, "$ "));
    t.deliver(message);
    assert_px(bottom(&t), PANE.height, "the prompt is at the bottom before the clear");

    // `clear` at the prompt (spec §5.5 item 4).
    let message = t.daemon.scroll_to_top(bid(61));
    t.deliver(message);
    let frame = t.frame();
    assert_eq!(frame.blocks.len(), 1, "earlier blocks are scrolled out of view");
    assert_eq!((frame.blocks[0].id, frame.blocks[0].top), (bid(61), px(0.)));
    assert!(t.following(), "the pane still follows: output grows under the prompt");

    // Output after the clear grows downward from the top.
    let message = t.daemon.open(Block::output(62, &["hello"]));
    t.deliver(message);
    let frame = t.frame();
    assert_eq!(shown(&frame, bid(61)).top, px(0.));
    assert!(shown(&frame, bid(62)).top > px(0.));

    // The history was not deleted: it is one scroll away.
    t.wheel(60.);
    let frame = t.frame();
    assert_eq!(frame.blocks[0].id, bid(60), "the block before the prompt is back");
    assert_px(shown(&frame, bid(61)).top, px(60.), "the prompt moved down by the scroll");
    assert_eq!(rows_text(shown(&frame, bid(60))).lines().last(), Some("b60 r4"));
}

// --- required test 4: the active block grows ------------------------------------------------------

#[gpui::test]
fn the_active_block_grows_without_moving_the_anchor(cx: &mut TestAppContext) {
    let mut daemon = long_history();
    daemon.blocks.push(Block::running(61, "cargo build", &["Compiling a"]));
    let mut t = Fixture::open(cx, daemon);

    // Following: every delta is one frame, and that frame already has the block at its new
    // height, header included (the estimate carries the chrome): the bottom never jumps.
    for step in 0..6 {
        let frames = t.stats().frames;
        let message =
            t.daemon.append(bid(61), &[&format!("row {step}")], Some(cursor(0, 2 + step)));
        t.deliver(message);
        assert_eq!(t.stats().frames, frames + 1, "one delta, one frame, no correction");
        assert_px(bottom(&t), PANE.height, "the bottom is the bottom");
    }
    let header = t.bounds(header_id(bid(61))).expect("the running header is on screen");
    let rows = t.bounds(rows_id(bid(61))).unwrap();
    assert!(rows.top() >= header.bottom() && rows.top() - header.bottom() < px(1.));

    // Reading further up: the block still grows row by row, and nothing on screen moves.
    let four_rows = 4. * f32::from(t.metrics().line_height);
    t.wheel(four_rows);
    let reading = t.frame();
    assert!(reading.blocks.iter().any(|block| block.id == bid(61)), "the active block shows");
    for step in 0..6 {
        let frames = t.stats().frames;
        let message = t.daemon.append(bid(61), &[&format!("more {step}")], None);
        t.deliver(message);
        assert_eq!(t.stats().frames, frames + 1);
        let now = t.frame();
        for was in &reading.blocks {
            let is = shown(&now, was.id);
            assert_eq!(is.top, was.top, "block {} moved while the active block grew", was.id);
        }
    }
    let grown = shown(&t.frame(), bid(61)).height - shown(&reading, bid(61)).height;
    assert_px(grown, t.metrics().line_height * 6., "six rows taller");
}

// --- required test 5: collapse --------------------------------------------------------------------

#[gpui::test]
fn a_large_block_collapses_and_expands_locally(cx: &mut TestAppContext) {
    // Thirty rows with a limit of twenty: three at the head, three at the tail, 24 hidden.
    let big = Block::command(1, "seq 1 30", &[]).with(|info| {
        info.row_count = 30;
        info.line_count = 30;
    });
    let mut t = Fixture::open(cx, Daemon::with(vec![big]));
    let line = t.metrics().line_height;

    let frame = t.frame();
    let block = shown(&frame, bid(1));
    assert_eq!(block.hidden_rows, Some(24));
    assert_eq!(rows_text(block), "b1 r0\nb1 r1\nb1 r2");
    let tail = block.tail.as_ref().expect("the tail preview is on screen");
    assert_eq!((tail.first_row, tail.missing), (27, 0));
    assert_eq!(region_text(&tail.snapshot, 0), "b1 r27\nb1 r28\nb1 r29");
    let header = block.header.as_ref().unwrap();
    assert!(header.collapsed);
    assert_eq!(header.rows.as_deref(), Some("30 rows"));

    // Head, notice, tail, in that order, without overlap.
    let head = t.bounds(rows_id(bid(1))).unwrap();
    let notice = t.bounds(collapsed_notice_id(bid(1))).expect("the notice is painted");
    let tail = t.bounds(tail_rows_id(bid(1))).unwrap();
    assert_px(head.size.height, line * 3., "three head rows");
    assert_px(tail.size.height, line * 3., "three tail rows");
    assert!(
        head.bottom() <= notice.top() && notice.bottom() <= tail.top(),
        "{head:?} {notice:?} {tail:?}"
    );
    assert!(tail.top() - head.bottom() >= line, "the notice has at least a row");

    // Expanding is local: nothing but the missing rows is asked of the daemon.
    let sent = t.sent().len();
    t.cx.simulate_click(notice.center(), Modifiers::none());
    t.settle();
    let requests = t.outbox.since(sent);
    assert!(
        requests.iter().all(|request| matches!(
            request,
            SessionRequest::Document(Request::FetchRows(_) | Request::SetWindow(_))
        )),
        "{requests:?}"
    );
    let fetched: Vec<_> = requests
        .iter()
        .filter_map(|request| match request {
            SessionRequest::Document(Request::FetchRows(fetch)) => Some(fetch.first_row),
            _ => None,
        })
        .collect();
    assert!(!fetched.is_empty(), "the middle rows were fetched");

    let frame = t.frame();
    let block = shown(&frame, bid(1));
    assert_eq!(block.hidden_rows, None);
    assert!(block.tail.is_none() && t.bounds(collapsed_notice_id(bid(1))).is_none());
    let text = rows_text(block);
    assert_eq!(text.lines().count(), 30);
    assert!(text.starts_with("b1 r0\n") && text.contains("\nb1 r15\n") && text.ends_with("b1 r29"));
    assert!(!block.header.as_ref().unwrap().collapsed);
    assert_px(t.bounds(rows_id(bid(1))).unwrap().size.height, line * 30., "thirty rows");

    // A delta to the expanded block keeps it expanded.
    let message = t.daemon.change(bid(1), |info| info.updated_ms += 1);
    t.deliver(message);
    let frame = t.frame();
    assert_eq!(shown(&frame, bid(1)).hidden_rows, None, "the user's choice stays");
    assert_eq!(rows_text(shown(&frame, bid(1))).lines().count(), 30);

    // The header's own toggle collapses it again; that is not forwarded either.
    let sent = t.sent().len();
    let toggle = t.bounds(action_id(bid(1), BlockAction::ToggleCollapse)).unwrap();
    t.cx.simulate_click(toggle.center(), Modifiers::none());
    t.settle();
    assert_eq!(shown(&t.frame(), bid(1)).hidden_rows, Some(24));
    assert!(
        !t.outbox
            .since(sent)
            .iter()
            .any(|request| matches!(request, SessionRequest::Action { .. })),
        "collapsing is the view's own business"
    );
}

#[gpui::test]
fn other_block_actions_are_forwarded_and_not_performed(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, Daemon::with(vec![Block::command(1, "cargo test", &["ok"])]));
    for action in [
        BlockAction::CopyCommand,
        BlockAction::CopyOutput,
        BlockAction::Rerun,
        BlockAction::Bookmark,
        BlockAction::Export,
    ] {
        let sent = t.sent().len();
        let button = t.bounds(action_id(bid(1), action)).expect("the action is offered");
        t.cx.simulate_click(button.center(), Modifiers::none());
        t.settle();
        assert_eq!(t.outbox.since(sent), [SessionRequest::Action { block: bid(1), action }]);
    }
    // In particular a rerun typed nothing into the session.
    assert_eq!(t.input_since(0), b"");
}

// --- required test 6: the alt screen ---------------------------------------------------------------

#[gpui::test]
fn the_alt_screen_replaces_the_list_and_gives_it_back(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, long_history());
    t.wheel(130.);
    let list = t.frame();
    assert!(!t.following() && list.jump_to_bottom);
    let metrics = t.metrics();
    let (pane_cols, pane_rows) = grid_size_for(PANE, &metrics);

    // A full-screen program starts: 100 columns by 30 rows, whatever the pane is.
    let message = t.daemon.alt_screen(
        100,
        30,
        &["top - 10:00:00 up 1 day", "  PID USER"],
        Some(cursor(2, 1)),
    );
    t.deliver(message);
    let frame = t.frame();
    let screen = frame.alt_screen.clone().expect("the alt screen is shown");
    assert!(frame.blocks.is_empty(), "the list is not drawn");
    assert!(!frame.jump_to_bottom, "nothing of the list is offered");
    assert!(t.bounds(header_id(bid(60))).is_none() && t.bounds(rows_id(bid(59))).is_none());
    // At the PTY's size: its rows as they are, clipped to the pane, never reflowed.
    // Only the rows that reach into the pane are read: the whole rows and a partial one.
    let reaching = (f32::from(PANE.height) / f32::from(metrics.line_height)).ceil() as usize;
    assert_eq!(screen.rows.len(), reaching.min(30));
    assert!(screen.rows.len() >= usize::from(pane_rows.min(30)));
    assert_eq!(screen.cols, 100.min(pane_cols + 1));
    // (The rows the program has not drawn are blank.)
    assert_eq!(region_text(&screen, 0).trim_end(), "top - 10:00:00 up 1 day\n  PID USER");
    assert_eq!(screen.cursor.map(|c| (c.col, c.row)), Some((2, 1)));
    let painted = t.bounds(alt_screen_id(t.daemon.document)).expect("the screen is painted");
    assert_eq!((painted.left(), painted.top()), (px(0.), px(0.)));

    // The wheel does not scroll the hidden list, and with no mouse mode set nothing is sent.
    let sent = t.sent().len();
    t.wheel(200.);
    t.keys("shift-pageup");
    assert!(t.frame().alt_screen.is_some());
    assert!(t.outbox.since(sent).iter().all(|request| matches!(request, SessionRequest::Input(_))));

    // The program redraws a row.
    let message = t.daemon.alt_screen(100, 30, &["top - 10:00:03 up 1 day"], Some(cursor(0, 0)));
    t.deliver(message);
    let redrawn = t.frame().alt_screen.unwrap();
    assert!(region_text(&redrawn, 0).starts_with("top - 10:00:03"));

    // It exits: the list is back where it was.
    let message = t.daemon.alt_screen_off();
    t.deliver(message);
    let back = t.frame();
    assert!(back.alt_screen.is_none() && t.bounds(alt_screen_id(t.daemon.document)).is_none());
    assert_eq!(back.blocks.len(), list.blocks.len());
    for (was, is) in list.blocks.iter().zip(&back.blocks) {
        assert_eq!((was.id, was.top, was.height), (is.id, is.top, is.height));
    }
    assert!(!t.following() && back.jump_to_bottom);
}

#[gpui::test]
fn a_resize_while_the_alt_screen_is_active_is_sent(cx: &mut TestAppContext) {
    let mut t = Fixture::open(cx, long_history());
    let message = t.daemon.alt_screen(100, 30, &["vim"], None);
    t.deliver(message);
    let before = t.resizes();
    assert_eq!(before.len(), 1);

    let smaller = size(px(640.), px(400.));
    t.resize(smaller);
    let metrics = t.metrics();
    assert_eq!(t.resizes(), [before[0], grid_size_for(smaller, &metrics)]);
    // The screen is not reflowed: it shows what the program last drew, until it redraws.
    let screen = t.frame().alt_screen.expect("still the alt screen");
    assert!(region_text(&screen, 0).starts_with("vim"));

    // The program redraws at the new size.
    let (cols, rows) = grid_size_for(smaller, &metrics);
    let message = t.daemon.alt_screen(u32::from(cols), u32::from(rows), &["vim, smaller"], None);
    t.deliver(message);
    let screen = t.frame().alt_screen.unwrap();
    assert_eq!((screen.cols, screen.rows.len()), (cols, usize::from(rows)));
}
