//! Bounds outside the row cache (review findings 4 and 5): string caps, the alt screen, the
//! block limit, snapshot paging, and the memory report.

use console_domain::EnvPath;

use super::*;
use crate::document::blocks::BlockState;

/// The most bytes one block's metadata can hold: the fixed part plus every capped string.
pub(super) fn block_bytes_bound() -> usize {
    size_of::<(BlockId, BlockState)>()
        + MAX_KIND_ID_BYTES
        + size_of::<console_domain::CommandMeta>()
        + MAX_COMMAND_BYTES
        + 2 * MAX_PATH_BYTES
        + MAX_FALLBACK_TEXT_BYTES
}

/// The most bytes an alt screen of `rows` rows can hold.
pub(super) fn alt_screen_bytes_bound(rows: usize) -> usize {
    // A row is refused above `MAX_ROW_BYTES` of text and runs.
    rows * (size_of::<RowData>() + MAX_ROW_BYTES)
}

// ---- strings ----------------------------------------------------------------------------

#[test]
fn oversized_strings_are_cut_or_dropped_and_the_block_says_so() {
    let command = |text: String, path: String| pb::CommandMeta {
        command: Some(text),
        cwd: Some(pb::EnvPath { wsl_distro: "Ubuntu".to_owned(), path }),
        ..Default::default()
    };
    let mut long = info(1, 1);
    // 100 three-byte characters: the cut falls on a character boundary below the limit.
    long.kind = "漢".repeat(100);
    long.command =
        Some(command("x".repeat(MAX_COMMAND_BYTES + 5_000), "/".repeat(MAX_PATH_BYTES + 1)));
    let mut fine = info(2, 1);
    fine.kind = "v".repeat(MAX_KIND_ID_BYTES);
    fine.command = Some(command("y".repeat(MAX_COMMAND_BYTES), "/".repeat(MAX_PATH_BYTES)));

    let view = subscribed(0, vec![long, fine]);
    let block = view.block(bid(1)).unwrap();
    assert_eq!(
        block.truncated,
        Truncated { kind: true, command: true, cwd: true, fallback_text: false }
    );
    assert!(block.truncated.any() && !block.unreadable);
    assert_eq!(block.kind, None);
    assert_eq!(block.kind_id, "漢".repeat(42), "126 bytes: the last whole character that fits");
    let meta = block.command.as_deref().unwrap();
    assert_eq!(meta.command.as_ref().map(String::len), Some(MAX_COMMAND_BYTES));
    assert_eq!(meta.cwd, None, "a cut path would name another directory: it is dropped");
    assert!(block.heap_bytes() <= block_bytes_bound());

    // At the limits nothing is cut.
    let block = view.block(bid(2)).unwrap();
    assert_eq!(block.truncated, Truncated::default());
    assert!(!block.truncated.any());
    assert_eq!(block.kind_id.len(), MAX_KIND_ID_BYTES);
    let meta = block.command.as_deref().unwrap();
    assert_eq!(meta.command.as_ref().map(String::len), Some(MAX_COMMAND_BYTES));
    let expected = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/".repeat(MAX_PATH_BYTES) };
    assert_eq!(meta.cwd, Some(expected));

    // The report counts them, and stays under the per-block bound.
    let memory = view.memory();
    assert_eq!(memory.blocks, 2);
    assert!(memory.block_metadata_bytes > 2 * MAX_COMMAND_BYTES);
    assert!(memory.block_metadata_bytes <= 2 * block_bytes_bound());
    view.validate().unwrap();
}

#[test]
fn metadata_bytes_follow_the_blocks() {
    let mut view = subscribed(0, vec![info(1, 1)]);
    let empty = view.memory().block_metadata_bytes;
    assert_eq!(empty, size_of::<(BlockId, BlockState)>(), "a known kind owns no string");

    let mut wordy = info(1, 1);
    wordy.kind = "vendor.widget".to_owned();
    wordy.command =
        Some(pb::CommandMeta { command: Some("c".repeat(1_000)), ..Default::default() });
    view.apply_delta(&delta(1, vec![changed(wordy.clone())])).unwrap();
    assert!(view.memory().block_metadata_bytes >= empty + 1_000 + 13);
    view.apply_delta(&delta(2, vec![changed(info(1, 1))])).unwrap();
    assert_eq!(view.memory().block_metadata_bytes, empty);

    wordy.block_id = bid(2).to_bytes().to_vec();
    view.apply_delta(&delta(3, vec![opened(wordy, Some(1))])).unwrap();
    assert!(view.memory().block_metadata_bytes >= 2 * empty + 1_000);
    view.apply_delta(&delta(4, vec![removed(2)])).unwrap();
    assert_eq!(view.memory().block_metadata_bytes, empty);
    view.validate().unwrap();
}

// ---- the alt screen ---------------------------------------------------------------------

fn alt(rows: u32, first_row: u32, changed_rows: Vec<pb::Row>) -> pb::AltScreenDelta {
    pb::AltScreenDelta { active: true, cols: 200, rows, first_row, changed_rows, cursor: None }
}

#[test]
fn the_alt_screen_is_bounded_in_rows_and_in_bytes() {
    let mut view = subscribed(0, vec![]);
    let screen = |patch| op(Wire::AltScreen(patch));
    // The tallest screen there can be; 64 of its rows as large as a row can be (one style
    // run each).
    let text = "x".repeat(MAX_ROW_BYTES - size_of::<RunData>());
    let mut seq = 0;
    for first in [0, 32] {
        seq += 1;
        let rows = (0..32).map(|_| row(&text)).collect();
        let outcome =
            view.apply_delta(&delta(seq, vec![screen(alt(MAX_ALT_SCREEN_ROWS, first, rows))]));
        assert_eq!(outcome, Ok(DeltaOutcome::Applied));
    }
    let bytes = view.memory().alt_screen_bytes;
    assert!(bytes >= 64 * MAX_ROW_BYTES);
    assert!(
        bytes <= alt_screen_bytes_bound(64) + MAX_ALT_SCREEN_ROWS as usize * size_of::<RowData>()
    );
    assert!(bytes <= alt_screen_bytes_bound(MAX_ALT_SCREEN_ROWS as usize));
    assert_eq!(view.alt_screen().unwrap().bytes(), bytes);

    // One more row, or one more byte in a row, is refused; the screen stays as it is.
    let too_tall = screen(alt(MAX_ALT_SCREEN_ROWS + 1, 0, vec![]));
    let error = view.apply_delta(&delta(seq + 1, vec![too_tall]));
    assert_eq!(error, Err(ViewError::AltScreenTooLarge(MAX_ALT_SCREEN_ROWS + 1)));
    assert_eq!(view.memory().alt_screen_bytes, bytes);
    // (The refusal made the view ask for a snapshot; a snapshot carries the screen too.)
    assert!(subscribe_of(&mut view).force_snapshot);
    let mut with_screen = snapshot(seq, vec![]);
    with_screen.alt_screen = Some(alt(2, 0, vec![row("top"), row("bottom")]));
    view.apply_subscribe(&with_screen).unwrap();
    let texts: Vec<&str> =
        view.alt_screen().unwrap().grid.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(texts, ["top", "bottom"]);

    let too_wide = screen(alt(2, 0, vec![row(&format!("{text}y"))]));
    let error = view.apply_delta(&delta(seq + 1, vec![too_wide]));
    assert_eq!(error, Err(ViewError::RowTooLarge(MAX_ROW_BYTES + 1)));
    assert_eq!(view.alt_screen().unwrap().grid[0].text, "top");
}

#[test]
fn a_snapshot_says_whether_an_alt_screen_is_active() {
    let mut view = subscribed(0, vec![info(1, 1)]);
    view.apply_delta(&delta(1, vec![op(Wire::AltScreen(alt(3, 1, vec![row("vim")])))])).unwrap();
    assert!(view.alt_screen().is_some());

    // A snapshot without one: the program has left the alt screen meanwhile.
    view.apply_subscribe(&snapshot(5, vec![info(1, 1)])).unwrap();
    assert_eq!(view.alt_screen(), None);

    // A snapshot with one, on its last page only.
    let mut last = page(9, 1, 2, vec![info(2, 1)], false);
    last.alt_screen = Some(pb::AltScreenDelta {
        cursor: Some(pb::Cursor {
            col: 2,
            row: 1,
            shape: 0,
            visible: true,
            screen_first_row: None,
        }),
        ..alt(2, 0, vec![row("htop"), row("q: quit")])
    });
    view.apply_subscribe(&page(9, 0, 2, vec![info(1, 1)], true)).unwrap();
    assert_eq!(view.alt_screen(), None);
    view.apply_subscribe(&last).unwrap();
    let screen = view.alt_screen().unwrap();
    assert_eq!((screen.cols, screen.rows, screen.grid[1].text.as_str()), (200, 2, "q: quit"));
    assert_eq!(screen.cursor.map(|c| (c.col, c.row)), Some((2, 1)));

    // A snapshot whose alt screen is malformed is refused whole.
    let mut bad = snapshot(12, vec![]);
    bad.alt_screen = Some(alt(1, 1, vec![row("past the end")]));
    let error = view.apply_subscribe(&bad);
    assert_eq!(error, Err(ViewError::RowsOutOfRange { first_row: 1, rows: 1, limit: 1 }));
    assert_eq!((view.block_count(), view.last_seq()), (2, 9));
    assert!(view.alt_screen().is_some());
}

// ---- the block limit --------------------------------------------------------------------

#[test]
fn a_document_cannot_have_more_blocks_than_the_limit() {
    let mut view = view_with(ViewLimits { max_blocks: 3, ..limits() });
    // A snapshot that announces more is refused on its first page, before any block is kept.
    let error = view.apply_subscribe(&page(1, 0, 4, vec![info(1, 1)], true));
    assert_eq!(error, Err(ViewError::TooManyBlocks { limit: 3 }));
    assert_eq!(view.memory().pending_snapshot_blocks, 0);
    view.connection_reset();

    view.apply_subscribe(&snapshot(1, vec![info(1, 1), info(2, 1), info(3, 1)])).unwrap();
    // A delta that opens a fourth block is refused whole.
    let error = view.apply_delta(&delta(2, vec![opened(info(4, 1), Some(3))]));
    assert_eq!(error, Err(ViewError::TooManyBlocks { limit: 3 }));
    assert_eq!(view.block_count(), 3);
    view.connection_reset();
    view.apply_subscribe(&snapshot(1, vec![info(1, 1), info(2, 1), info(3, 1)])).unwrap();
    // Removing one first makes room, within one delta too.
    let ops = vec![removed(1), opened(info(4, 1), Some(3))];
    assert_eq!(view.apply_delta(&delta(2, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(order(&view), vec![bid(2), bid(3), bid(4)]);
    view.validate().unwrap();
}

// ---- snapshot paging (contract C-1.2) ---------------------------------------------------

/// Every way pages can fail to be one complete snapshot is refused whole: the document on
/// screen stays, nothing is kept of the pages, and the view asks again.
#[test]
fn pages_that_do_not_form_one_complete_snapshot_are_refused_whole() {
    let one = |n| vec![info(n, 1)];
    let cases: Vec<(&str, Vec<pb::DocumentSubscribeResponse>)> = vec![
        ("a page is missing", vec![page(9, 0, 3, one(2), true), page(9, 2, 3, one(4), false)]),
        (
            "a page is repeated",
            vec![
                page(9, 0, 3, one(2), true),
                page(9, 0, 3, one(2), true),
                page(9, 2, 3, one(4), false),
            ],
        ),
        ("pages are out of order", vec![page(9, 1, 2, one(3), true), page(9, 0, 2, one(2), false)]),
        ("the first page is not page 0", vec![page(9, 1, 1, one(2), false)]),
        (
            "more blocks than announced",
            vec![page(9, 0, 1, one(2), true), page(9, 1, 1, one(3), false)],
        ),
        (
            "fewer blocks than announced",
            vec![page(9, 0, 3, one(2), true), page(9, 1, 3, one(3), false)],
        ),
        ("one page with too many blocks", vec![page(9, 0, 1, vec![info(2, 1), info(3, 1)], false)]),
        (
            "pages disagree on the total",
            vec![page(9, 0, 2, one(2), true), page(9, 1, 3, one(3), false)],
        ),
        (
            "pages disagree on the sequence number",
            vec![page(9, 0, 2, one(2), true), page(8, 1, 2, one(3), false)],
        ),
        (
            "a block is listed twice",
            vec![page(9, 0, 2, one(2), true), page(9, 1, 2, one(2), false)],
        ),
    ];
    for (what, pages) in cases {
        let mut view = subscribed(3, vec![info(1, 5)]);
        let results: Vec<bool> =
            pages.iter().map(|page| view.apply_subscribe(page).is_ok()).collect();
        assert!(results.contains(&false), "{what}: no page was refused");
        assert_eq!((order(&view), view.last_seq()), (vec![bid(1)], 3), "{what}");
        // Whatever followed the refused page was refused or is waiting, never installed.
        assert!(!view.is_live(), "{what}");
        assert!(view.memory().pending_snapshot_blocks <= 3, "{what}");
        view.validate().unwrap();
    }
}

#[test]
fn pages_of_two_responses_never_mix_into_one_block_list() {
    // Response A (4 blocks at sequence number 9) is under way when the view subscribes again
    // and response B (2 blocks at 12) starts. A transport that fails to drop A's remaining
    // pages cannot make the view install a mix.
    let mut view = subscribed(3, vec![info(1, 5)]);
    view.apply_subscribe(&page(9, 0, 4, vec![info(2, 1), info(3, 1)], true)).unwrap();
    view.apply_subscribe(&page(12, 0, 2, vec![info(7, 1)], true)).unwrap();
    assert_eq!(view.memory().pending_snapshot_blocks, 1, "page 0 starts over");
    // A's second page: not B's.
    let error = view.apply_subscribe(&page(9, 1, 4, vec![info(4, 1), info(5, 1)], false));
    assert_eq!(error, Err(ViewError::SnapshotPageMismatch));
    assert_eq!(order(&view), vec![bid(1)]);
    assert_eq!(view.sync_state(), SyncState::AwaitingSnapshot { ignored_replays: 0 });
    // B's second page has nothing to continue any more: also refused, and now the view has
    // been refused twice. It never showed anything but its old document.
    let error = view.apply_subscribe(&page(12, 1, 2, vec![info(8, 1)], false));
    assert_eq!(error, Err(ViewError::SnapshotPageMismatch));
    assert_eq!(order(&view), vec![bid(1)]);
    assert!(matches!(view.sync_state(), SyncState::Failed { .. }));

    // A complete response in order is taken, here after the caller starts the view again.
    view.connection_reset();
    view.apply_subscribe(&page(12, 0, 2, vec![info(7, 1)], true)).unwrap();
    view.apply_subscribe(&page(12, 1, 2, vec![info(8, 1)], false)).unwrap();
    assert_eq!((order(&view), view.last_seq()), (vec![bid(7), bid(8)], 12));
}

#[test]
fn a_snapshot_under_way_is_bounded_by_what_it_announced() {
    let mut view = subscribed(3, vec![info(1, 5)]);
    // Ten pages are announced to hold 20 blocks; the peer keeps sending.
    for number in 0..10 {
        let blocks =
            vec![info(100 + 2 * u64::from(number), 1), info(101 + 2 * u64::from(number), 1)];
        view.apply_subscribe(&page(9, number, 20, blocks, true)).unwrap();
    }
    let memory = view.memory();
    assert_eq!(memory.pending_snapshot_blocks, 20);
    assert!(memory.pending_snapshot_bytes >= 20 * size_of::<BlockView>());
    assert!(memory.pending_snapshot_bytes <= 20 * block_bytes_bound());
    let error = view.apply_subscribe(&page(9, 10, 20, vec![info(200, 1)], true));
    assert_eq!(error, Err(ViewError::SnapshotPageMismatch));
    assert_eq!(view.memory().pending_snapshot_blocks, 0);
    assert_eq!(view.memory().pending_snapshot_bytes, 0);
}

// ---- the memory report ------------------------------------------------------------------

#[test]
fn the_memory_report_adds_up() {
    let mut view = subscribed(0, vec![info(1, 30), info(2, 30)]);
    assert_eq!(
        view.memory(),
        MemoryReport {
            blocks: 2,
            block_metadata_bytes: 2 * size_of::<(BlockId, BlockState)>(),
            ..Default::default()
        }
    );
    // Two fetches under way.
    let requests = fetches(&view.frame(T0, 0).requests);
    assert_eq!(view.memory().fetch_records, 2);
    for request in &requests {
        view.apply_rows(T0, request, &answer(2, 1, 30, request)).unwrap();
    }
    view.frame(T0, 0);
    let memory = view.memory();
    assert_eq!(memory.fetch_records, 0);
    assert_eq!(memory.row_cache_bytes, view.row_cache_bytes());
    assert!(memory.row_cache_bytes > 0);
    assert_eq!(memory.row_cache_pinned_bytes, memory.row_cache_bytes, "all of it is on screen");
    // Scrolled away, the rows stay in the cache but are no longer pinned.
    view.scroll_to_offset(0);
    view.frame(T0, 0);
    let memory = view.memory();
    assert!(memory.row_cache_bytes > 0);
    assert_eq!(memory.row_cache_pinned_bytes, 0);
}

// ---- the block-visit counter (review finding 7) -----------------------------------------

#[test]
fn a_pass_over_the_block_table_is_counted_and_a_frame_makes_none() {
    let mut view = subscribed(0, (0..1_000).map(|n| info(n, 5)).collect());
    view.scroll_to_offset(500 * 5 * ROW);
    view.frame(T0, 0);
    view.reset_block_visits();
    let visible = view.frame(T0, 0).visible.len() as u64;
    assert!(visible >= 2);
    assert!(view.block_visits() <= 2 * visible, "{} visits", view.block_visits());

    // The counter is not blind to a scan that allocates nothing: a walk over every block,
    // as `validate` makes, is counted block by block.
    view.reset_block_visits();
    view.validate().unwrap();
    assert!(view.block_visits() >= 1_000, "{} visits", view.block_visits());
}

// ---- rows (review round 2, finding 4) ----------------------------------------------------

#[test]
fn a_row_larger_than_a_terminal_can_make_is_refused() {
    // The limit covers 1,000 columns, each with its own style and 45 bytes of text.
    let widest = pb::Row {
        text: "x".repeat(45 * 1_000),
        runs: vec![pb::StyleRun { cells: 1, attrs: 1, ..Default::default() }; 1_000],
        soft_wrapped: false,
    };
    assert_eq!(wire::row_bytes(&widest), 65_000);
    assert!(wire::row_bytes(&widest) <= MAX_ROW_BYTES);
    let too_wide = row(&"x".repeat(MAX_ROW_BYTES));

    // In a delta: the whole delta is refused.
    let mut view = subscribed(0, vec![active(1, 8)]);
    let ops = vec![rows_op(1, 2, 0, vec![widest.clone()], 8)];
    assert_eq!(view.apply_delta(&delta(1, ops)), Ok(DeltaOutcome::Applied));
    assert_eq!(view.row(bid(1), 0).map(RowData::heap_bytes), Some(65_000));
    let ops = vec![rows_op(1, 3, 1, vec![too_wide.clone()], 8)];
    let error = view.apply_delta(&delta(2, ops)).unwrap_err();
    assert_eq!(error, ViewError::RowTooLarge(MAX_ROW_BYTES + size_of::<RunData>()));
    assert_eq!(view.row(bid(1), 1), None);

    // In a row response: nothing of it is stored, and the chunk is not asked for at once.
    let mut view = subscribed(0, vec![info(1, 8)]);
    let request = fetches(&view.frame(T0, 0).requests).remove(0);
    let mut response = answer(1, 1, 8, &request);
    response.rows[5] = too_wide;
    let error = view.apply_rows(T0, &request, &response).unwrap_err();
    assert_eq!(error, ViewError::RowTooLarge(MAX_ROW_BYTES + size_of::<RunData>()));
    assert_eq!(view.row_cache_bytes(), 0);
    assert!(idle(&mut view, 10).is_empty());
    // So the rows a frame pins are bounded by the view: rows on screen × `MAX_ROW_BYTES`.
    view.validate().unwrap();
}

// ---- the strings budget (review round 2, finding 3) --------------------------------------

#[test]
fn block_strings_together_stay_within_their_budget() {
    let command = |n: u64, bytes: usize| {
        let mut block = info(n, 1);
        block.kind = BlockKind::Command.id().to_owned();
        block.command = Some(pb::CommandMeta {
            command: Some("c".repeat(bytes)),
            cwd: Some(pb::EnvPath { wsl_distro: String::new(), path: "/srv/app".to_owned() }),
            ..Default::default()
        });
        block
    };
    // Room for three commands of 10 KiB, not for a fourth.
    let budget = 35 * 1024;
    let mut view = view_with(ViewLimits { block_string_bytes: budget, ..limits() });
    let blocks = (1..=5).map(|n| command(n, 10 * 1024)).collect();
    view.apply_subscribe(&snapshot(0, blocks)).unwrap();
    for n in 1..=3 {
        let block = view.block(bid(n)).unwrap();
        assert_eq!(block.truncated, Truncated::default(), "block {n}");
        assert_eq!(
            block.command.as_deref().unwrap().command.as_ref().map(String::len),
            Some(10_240)
        );
    }
    for n in 4..=5 {
        let block = view.block(bid(n)).unwrap();
        assert_eq!(
            block.truncated,
            Truncated { kind: false, command: true, cwd: true, fallback_text: false },
            "block {n}"
        );
        let meta = block.command.as_deref().unwrap();
        assert_eq!((meta.command.as_ref(), meta.cwd.as_ref()), (None, None));
        assert_eq!(block.kind, Some(BlockKind::Command), "the block itself is kept");
    }
    let fixed = 5 * size_of::<console_domain::CommandMeta>();
    assert!(view.memory().block_string_bytes <= budget + fixed);

    // Deltas are held to the same budget: opening, and changing.
    view.apply_delta(&delta(1, vec![opened(command(6, 10 * 1024), Some(5))])).unwrap();
    assert!(view.block(bid(6)).unwrap().truncated.command);
    // A block that goes makes room for the next one.
    view.apply_delta(&delta(2, vec![removed(1), changed(command(4, 9 * 1024))])).unwrap();
    assert_eq!(view.block(bid(4)).unwrap().truncated, Truncated::default());
    let fixed = 5 * size_of::<console_domain::CommandMeta>();
    assert!(view.memory().block_string_bytes <= budget + fixed);
    view.validate().unwrap();
}

#[test]
fn the_default_limits_suit_a_gui_client() {
    let limits = ViewLimits::default();
    assert_eq!(limits.max_blocks, 262_144);
    assert_eq!(limits.block_string_bytes, 32 * 1024 * 1024);
    // 355 bytes per block (measured in `tests/document_cost.rs`; the fallback text added
    // 21): about 89 MiB of block metadata at the limit, plus the strings budget.
    assert!(limits.max_blocks * 355 < 96 * 1024 * 1024);
}
