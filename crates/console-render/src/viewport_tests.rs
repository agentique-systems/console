//! Tests for viewport virtualization, scroll anchoring, follow mode, and the subscription
//! window.

use console_domain::{BlockId, ScrollAnchor};
use proptest::prelude::*;

use super::{Viewport, VisibleBlock, VisibleRange, subscription_window};
use crate::height_index::{BlockEstimate, HeightIndex};
use crate::testutil::{KEY, bid, lines};

/// An index with row height `row_height` holding one block per element of `line_counts`;
/// block `n` has ID `bid(n)` and revision 1.
fn index_of_lines(row_height: u64, line_counts: &[u64]) -> HeightIndex {
    index_with_fanout(row_height, line_counts, crate::DEFAULT_FANOUT)
}

fn index_with_fanout(row_height: u64, line_counts: &[u64], fanout: usize) -> HeightIndex {
    let mut index = HeightIndex::with_fanout(row_height, KEY, fanout);
    for (n, &count) in line_counts.iter().enumerate() {
        index.push(bid(n as u64), 1, lines(count)).unwrap();
    }
    index
}

fn anchor(block: u64, row: u32) -> ScrollAnchor {
    ScrollAnchor { block: Some(bid(block)), row }
}

/// The scroll position of a viewport: `(anchor, sub_row, follow_output)`.
fn position(viewport: &Viewport) -> (ScrollAnchor, u64, bool) {
    (viewport.anchor, viewport.sub_row, viewport.follow_output)
}

/// `(id, span, rows)` of every visible block.
fn spans(visible: &VisibleRange) -> Vec<(BlockId, std::ops::Range<u64>, std::ops::Range<u64>)> {
    visible.blocks.iter().map(|b| (b.id, b.span.clone(), b.rows.clone())).collect()
}

// ---- visible range: exact hand-built cases (brief item 6) ----------------------------

#[test]
fn empty_index_has_no_visible_blocks() {
    let index = HeightIndex::new(10, KEY);
    let viewport = Viewport::new(100);
    let visible = viewport.visible(&index, 50);
    assert_eq!(
        visible,
        VisibleRange { top_offset: 0, window: 0..0, indices: 0..0, blocks: Vec::new() }
    );
    assert!(visible.is_empty());
    assert_eq!(visible.first(), None);
    assert_eq!(visible.last(), None);
    assert_eq!(viewport.top(&index), 0);
    assert!(viewport.is_at_end(&index));
    assert_eq!(subscription_window(&index, &visible, 3), None);
}

#[test]
fn viewport_taller_than_all_content_shows_everything_from_the_top() {
    let index = index_of_lines(10, &[1, 2, 3]);
    for viewport in [Viewport::new(100), Viewport::restore(anchor(2, 1), false, 100)] {
        let visible = viewport.visible(&index, 0);
        assert_eq!(visible.top_offset, 0);
        assert_eq!(visible.window, 0..60);
        assert_eq!(visible.indices, 0..3);
        assert_eq!((visible.first(), visible.last()), (Some(0), Some(2)));
        assert_eq!(
            visible.blocks,
            vec![
                VisibleBlock {
                    index: 0,
                    id: bid(0),
                    revision: 1,
                    top: 0,
                    height: 10,
                    measured: false,
                    span: 0..10,
                    rows: 0..1
                },
                VisibleBlock {
                    index: 1,
                    id: bid(1),
                    revision: 1,
                    top: 10,
                    height: 20,
                    measured: false,
                    span: 0..20,
                    rows: 0..2
                },
                VisibleBlock {
                    index: 2,
                    id: bid(2),
                    revision: 1,
                    top: 30,
                    height: 30,
                    measured: false,
                    span: 0..30,
                    rows: 0..3
                },
            ]
        );
        // Overdraw cannot extend the window past the document.
        assert_eq!(viewport.visible(&index, 1_000).window, 0..60);
    }
}

#[test]
fn block_taller_than_the_viewport_yields_a_row_sub_range() {
    // Block 1 has 1,000,000 rows: only the rows under the viewport are reported.
    let mut index = index_of_lines(10, &[2, 1_000_000, 2]);
    let mut viewport = Viewport::new(50);
    viewport.scroll_to_offset(&index, 20 + 3_005);
    assert_eq!(viewport.anchor, anchor(1, 300));
    assert_eq!(viewport.sub_row, 5);
    assert!(!viewport.follow_output);

    let visible = viewport.visible(&index, 0);
    assert_eq!(visible.top_offset, 3_025);
    assert_eq!(visible.window, 3_025..3_075);
    assert_eq!(visible.indices, 1..2);
    assert_eq!(
        visible.blocks,
        vec![VisibleBlock {
            index: 1,
            id: bid(1),
            revision: 1,
            top: 20,
            height: 10_000_000,
            measured: false,
            // Rows 300 (partly) to 305 (partly): six rows for a 50-unit viewport.
            span: 3_005..3_055,
            rows: 300..306,
        }]
    );

    // With overdraw the sub-range grows by the overdraw on both sides, still inside block 1.
    let overdrawn = viewport.visible(&index, 100);
    assert_eq!(overdrawn.window, 2_925..3_175);
    assert_eq!(spans(&overdrawn), vec![(bid(1), 2_905..3_155, 290..316)]);

    // A measured height is reported as such.
    assert!(index.set_measured(bid(1), 1, KEY, 10_000_007));
    let measured = viewport.visible(&index, 0);
    assert!(measured.blocks[0].measured);
    assert_eq!(measured.blocks[0].height, 10_000_007);
    assert_eq!(measured.blocks[0].span, 3_005..3_055);
}

#[test]
fn viewport_across_block_boundaries_reports_partial_spans() {
    // Heights with chrome 4: 14, 24, 34, 44, 54. Tops: 0, 14, 38, 72, 116. Total 170.
    let mut index = HeightIndex::new(10, KEY);
    for n in 0..5u64 {
        index
            .push(
                bid(n),
                1,
                BlockEstimate { line_count: n + 1, wrapped_rows_hint: None, chrome: 4 },
            )
            .unwrap();
    }
    let mut viewport = Viewport::new(60);
    viewport.scroll_to_offset(&index, 30);
    // Offset 30 is 16 units into block 1: row 1, 6 units into the row.
    assert_eq!((viewport.anchor, viewport.sub_row), (anchor(1, 1), 6));

    let visible = viewport.visible(&index, 0);
    assert_eq!(visible.top_offset, 30);
    assert_eq!(visible.window, 30..90);
    assert_eq!(visible.indices, 1..4);
    assert_eq!(
        spans(&visible),
        vec![(bid(1), 16..24, 1..3), (bid(2), 0..34, 0..4), (bid(3), 0..18, 0..2)]
    );
    assert_eq!(visible.blocks.iter().map(|b| b.top).collect::<Vec<_>>(), vec![14, 38, 72]);
}

#[test]
fn overdraw_extends_the_window_and_is_clamped_at_both_ends() {
    // Ten blocks of 10 units. Total 100.
    let index = index_of_lines(10, &[1; 10]);
    let mut viewport = Viewport::new(20);

    // In the middle: 15 units of overdraw on each side.
    viewport.scroll_to_offset(&index, 40);
    let middle = viewport.visible(&index, 15);
    assert_eq!(middle.top_offset, 40);
    assert_eq!(middle.window, 25..75);
    assert_eq!(middle.indices, 2..8);
    assert_eq!(middle.blocks[0].span, 5..10);
    assert_eq!(middle.blocks[5].span, 0..5);

    // At the top: nothing above offset 0.
    viewport.scroll_to_offset(&index, 0);
    let top = viewport.visible(&index, 15);
    assert_eq!(top.window, 0..35);
    assert_eq!(top.indices, 0..4);

    // At the end: nothing below the document.
    viewport.scroll_to_end(&index);
    let end = viewport.visible(&index, 15);
    assert_eq!(end.top_offset, 80);
    assert_eq!(end.window, 65..100);
    assert_eq!(end.indices, 6..10);

    // Absurd overdraw saturates rather than overflowing.
    let all = viewport.visible(&index, u64::MAX);
    assert_eq!(all.window, 0..100);
    assert_eq!(all.indices, 0..10);
}

#[test]
fn zero_height_blocks_are_spanned_by_the_range_but_not_listed() {
    // Heights: 0, 10, 0, 0, 10, 0, 10, 0.
    let index = index_of_lines(10, &[0, 1, 0, 0, 1, 0, 1, 0]);
    let mut viewport = Viewport::new(20);
    viewport.scroll_to_offset(&index, 0);
    let visible = viewport.visible(&index, 0);
    assert_eq!(visible.window, 0..20);
    // Positions 1 to 4: the empty blocks 2 and 3 lie inside the range, 0 and 5 outside it.
    assert_eq!(visible.indices, 1..5);
    assert_eq!(spans(&visible), vec![(bid(1), 0..10, 0..1), (bid(4), 0..10, 0..1)]);
    assert_eq!(visible.blocks.iter().map(|b| b.index).collect::<Vec<_>>(), vec![1, 4]);
    // The subscription window still covers the empty blocks in between.
    assert_eq!(subscription_window(&index, &visible, 0), Some((bid(1), bid(4))));

    // A document of only zero-height blocks has nothing to show.
    let empty = index_of_lines(10, &[0, 0, 0]);
    assert!(Viewport::new(20).visible(&empty, 5).is_empty());
}

/// Review follow-up 3: a long run of empty blocks inside the window is skipped, not walked.
#[test]
fn a_run_of_zero_height_blocks_is_skipped_in_logarithmic_time() {
    const RUN: u64 = 200_000;
    let mut index = HeightIndex::new(10, KEY);
    index.push(bid(0), 1, lines(3)).unwrap();
    for n in 1..=RUN {
        index.push(bid(n), 1, lines(0)).unwrap();
    }
    index.push(bid(RUN + 1), 1, lines(3)).unwrap();
    index.push(bid(RUN + 2), 1, lines(0)).unwrap();
    assert_eq!(index.total_height(), 60);

    let mut viewport = Viewport::new(40);
    viewport.scroll_to_offset(&index, 10);
    index.reset_node_visits();
    let visible = viewport.visible(&index, 0);
    let visits = index.node_visits();

    assert_eq!(visible.window, 10..50);
    assert_eq!(visible.indices, 0..RUN as usize + 2);
    assert_eq!(spans(&visible), vec![(bid(0), 10..30, 1..3), (bid(RUN + 1), 0..20, 0..2)]);
    assert!(visits <= 48, "visible walked the empty run: {visits} node visits");
    assert_eq!(subscription_window(&index, &visible, 0), Some((bid(0), bid(RUN + 1))));
}

#[test]
fn a_viewport_of_height_zero_sees_nothing_without_overdraw() {
    let index = index_of_lines(10, &[1, 1, 1]);
    let viewport = Viewport::new(0);
    assert_eq!(viewport.top(&index), 30);
    assert!(viewport.visible(&index, 0).is_empty());
    assert_eq!(viewport.visible(&index, 5).indices, 2..3);
}

proptest! {
    /// The visible range equals a naive scan over all blocks, for any heights (including
    /// zero), viewport size, position, and overdraw.
    #[test]
    fn visible_range_matches_a_naive_scan(
        line_counts in prop::collection::vec(0u64..6, 0..80),
        fanout in prop_oneof![Just(4usize), Just(32usize)],
        height in 0u64..80,
        target in 0u64..1_500,
        overdraw in 0u64..50,
    ) {
        let index = index_with_fanout(3, &line_counts, fanout);
        let mut viewport = Viewport::new(height);
        viewport.scroll_to_offset(&index, target);
        let visible = viewport.visible(&index, overdraw);

        let total = index.total_height();
        let top = target.min(total.saturating_sub(height));
        let start = top.saturating_sub(overdraw);
        let end = (top + height + overdraw).min(total).max(start);
        prop_assert_eq!(visible.top_offset, top);
        prop_assert_eq!(visible.window.clone(), start..end);

        let all: Vec<_> = index.iter_from(0).collect();
        let hit: Vec<usize> = all
            .iter()
            .filter(|b| b.height > 0 && b.top < end && b.top + b.height > start)
            .map(|b| b.index)
            .collect();
        match (hit.first(), hit.last()) {
            (Some(&first), Some(&last)) => {
                prop_assert_eq!(visible.indices.clone(), first..last + 1);
                // Exactly the blocks with some height that intersect the window.
                prop_assert_eq!(visible.blocks.len(), hit.len());
                let mut covered = 0;
                for (block, expected) in visible.blocks.iter().zip(hit.iter().map(|&i| &all[i])) {
                    prop_assert_eq!(block.index, expected.index);
                    prop_assert_eq!(block.id, expected.id);
                    prop_assert_eq!(block.top, expected.top);
                    prop_assert_eq!(block.height, expected.height);
                    let from = start.max(expected.top) - expected.top;
                    let to = end.min(expected.top + expected.height) - expected.top;
                    prop_assert_eq!(block.span.clone(), from..to);
                    prop_assert_eq!(block.rows.clone(), from / 3..to.div_ceil(3));
                    covered += to - from;
                }
                // The spans tile the window exactly: nothing missing, nothing twice.
                prop_assert_eq!(covered, end - start);
            }
            _ => prop_assert!(visible.is_empty()),
        }
    }
}

// ---- follow output (brief item 5; spec §7.2) -----------------------------------------

#[test]
fn following_viewport_stays_at_the_end_when_content_arrives() {
    let mut index = index_of_lines(10, &[1; 10]);
    let mut viewport = Viewport::new(30);
    assert!(viewport.follow_output);
    assert_eq!(viewport.top(&index), 70);

    index.push(bid(100), 1, lines(5)).unwrap();
    viewport.on_content_changed(&index);
    assert!(viewport.follow_output);
    assert_eq!(viewport.anchor, ScrollAnchor::default());
    assert_eq!(viewport.top(&index), 120);
    assert!(viewport.is_at_end(&index));

    // The active block grows.
    assert!(index.update(bid(100), 2, lines(9)));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 160);
    assert_eq!(viewport.visible(&index, 0).window, 160..190);
}

#[test]
fn scrolling_up_turns_follow_off_and_new_content_no_longer_moves_the_viewport() {
    let mut index = index_of_lines(10, &[1; 10]);
    let mut viewport = Viewport::new(30);

    viewport.scroll_by(&index, -1);
    assert!(!viewport.follow_output, "any deliberate scroll up turns follow off");
    assert_eq!(viewport.top(&index), 69);
    assert_eq!((viewport.anchor, viewport.sub_row), (anchor(6, 0), 9));

    let before = viewport;
    let shown = spans(&viewport.visible(&index, 0));
    for n in 0..20u64 {
        index.push(bid(100 + n), 1, lines(3)).unwrap();
        viewport.on_content_changed(&index);
        assert_eq!(viewport, before, "new content must not move a viewport that is not following");
        assert_eq!(viewport.top(&index), 69);
        assert_eq!(spans(&viewport.visible(&index, 0)), shown);
    }
}

#[test]
fn scrolling_to_the_bottom_or_pressing_end_turns_follow_on_again() {
    let mut index = index_of_lines(10, &[1; 10]);
    let mut viewport = Viewport::new(30);

    // Scroll up, then part of the way down: still not following.
    viewport.scroll_by(&index, -50);
    assert!(!viewport.follow_output);
    viewport.scroll_by(&index, 20);
    assert!(!viewport.follow_output);
    assert_eq!(viewport.top(&index), 40);
    // A zero delta is not a scroll.
    viewport.scroll_by(&index, 0);
    assert!(!viewport.follow_output);
    assert_eq!(viewport.top(&index), 40);

    // Scroll down to exactly the bottom: following again.
    viewport.scroll_by(&index, 30);
    assert!(viewport.follow_output);
    assert_eq!(viewport.anchor, ScrollAnchor::default());
    index.push(bid(100), 1, lines(2)).unwrap();
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 90);

    // Scroll up, then overshoot the bottom: clamped, following again.
    viewport.scroll_by(&index, -35);
    assert!(!viewport.follow_output);
    viewport.scroll_by(&index, i64::MAX);
    assert!(viewport.follow_output);
    assert_eq!(viewport.top(&index), 90);

    // Scroll up, then End.
    viewport.scroll_by(&index, i64::MIN);
    assert!(!viewport.follow_output);
    assert_eq!(viewport.top(&index), 0);
    viewport.scroll_to_end(&index);
    assert!(viewport.follow_output);
    assert_eq!(viewport.top(&index), 90);

    // Dragging the scrollbar up turns follow off; dragging it to the bottom turns it on.
    viewport.scroll_to_offset(&index, 15);
    assert!(!viewport.follow_output);
    assert_eq!(viewport.top(&index), 15);
    viewport.scroll_to_offset(&index, 55);
    assert!(!viewport.follow_output, "moving down short of the bottom does not re-enable follow");
    viewport.scroll_to_offset(&index, 90);
    assert!(viewport.follow_output);
}

#[test]
fn scrolling_when_everything_fits_keeps_following() {
    // There is nowhere to scroll to: the viewport is at the top and at the bottom at once.
    let mut index = index_of_lines(10, &[1, 1]);
    let mut viewport = Viewport::new(100);
    viewport.scroll_by(&index, -40);
    assert!(viewport.follow_output);
    assert_eq!(viewport.top(&index), 0);

    // Once the content outgrows the viewport it keeps following.
    for n in 0..20u64 {
        index.push(bid(100 + n), 1, lines(1)).unwrap();
    }
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 120);
}

#[test]
fn restored_end_anchor_without_follow_is_pinned_on_the_first_content_change() {
    // Persisted state "at the end, not following": it shows the end, but must not follow.
    let mut index = index_of_lines(10, &[1; 10]);
    let mut viewport = Viewport::restore(ScrollAnchor::default(), false, 30);
    assert_eq!(viewport.top(&index), 70);
    viewport.on_content_changed(&index);
    assert_eq!((viewport.anchor, viewport.sub_row), (anchor(7, 0), 0));
    assert!(!viewport.follow_output);

    index.push(bid(100), 1, lines(5)).unwrap();
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 70);
}

#[derive(Debug, Clone)]
enum Act {
    Push(u64),
    GrowLast(u64),
    ScrollBy(i64),
    ScrollToEnd,
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        3 => (0u64..8).prop_map(Act::Push),
        3 => (1u64..8).prop_map(Act::GrowLast),
        4 => (-120i64..120).prop_map(Act::ScrollBy),
        1 => Just(Act::ScrollToEnd),
    ]
}

proptest! {
    /// Brief item 5 as a state-machine property: for any interleaving of new output and
    /// scrolling, the follow-mode rules of spec §7.2 hold after every step.
    #[test]
    fn follow_mode_rules_hold_for_any_interleaving(
        initial in prop::collection::vec(0u64..6, 0..30),
        height in 1u64..90,
        fanout in prop_oneof![Just(4usize), Just(32usize)],
        acts in prop::collection::vec(act(), 1..80),
    ) {
        const ROW: u64 = 4;
        let mut index = index_with_fanout(ROW, &initial, fanout);
        let mut next_id = 10_000u64;
        // `(id, revision, lines)` of the last block: the "active" one.
        let mut last = initial.last().map(|&count| (bid(initial.len() as u64 - 1), 1u64, count));
        let mut viewport = Viewport::new(height);

        for act in &acts {
            let following = viewport.follow_output;
            let before = viewport;
            let top = viewport.top(&index);
            match act {
                Act::Push(_) | Act::GrowLast(_) => {
                    match (act, &mut last) {
                        (Act::GrowLast(extra), Some((id, revision, count))) => {
                            *revision += 1;
                            *count += extra;
                            prop_assert!(index.update(*id, *revision, lines(*count)));
                        }
                        (Act::Push(count), _) | (Act::GrowLast(count), None) => {
                            next_id += 1;
                            index.push(bid(next_id), 1, lines(*count)).unwrap();
                            last = Some((bid(next_id), 1, *count));
                        }
                        _ => unreachable!("every content act is covered above"),
                    }
                    viewport.on_content_changed(&index);
                    if following {
                        // At the end with follow on: new content keeps the viewport at the end.
                        prop_assert!(viewport.follow_output);
                        prop_assert_eq!(viewport.top(&index), viewport.max_top(&index));
                        prop_assert!(viewport.is_at_end(&index));
                    } else {
                        // Follow off: the viewport never moves on new content.
                        prop_assert_eq!(viewport, before);
                        prop_assert_eq!(viewport.top(&index), top);
                    }
                }
                Act::ScrollBy(delta) => {
                    let max_top = viewport.max_top(&index);
                    viewport.scroll_by(&index, *delta);
                    let expected = top.saturating_add_signed(*delta).min(max_top);
                    prop_assert_eq!(viewport.top(&index), expected);
                    if *delta == 0 {
                        prop_assert_eq!(viewport, before);
                    } else if expected == max_top {
                        prop_assert!(viewport.follow_output, "reaching the bottom turns follow on");
                    } else if *delta < 0 {
                        prop_assert!(!viewport.follow_output, "scrolling up turns follow off");
                    } else {
                        prop_assert_eq!(viewport.follow_output, following);
                    }
                }
                Act::ScrollToEnd => {
                    viewport.scroll_to_end(&index);
                    prop_assert!(viewport.follow_output);
                    prop_assert_eq!(viewport.top(&index), viewport.max_top(&index));
                }
            }
            // Always: the viewport never extends past the end of the document, and a
            // following viewport is at the end.
            prop_assert!(viewport.top(&index) <= viewport.max_top(&index));
            if viewport.follow_output {
                prop_assert!(viewport.is_at_end(&index));
            }
        }
    }
}

// ---- the top floor (spec §5.5 item 4: `clear` at the prompt) --------------------------

#[test]
fn scroll_block_to_top_puts_a_short_tail_at_the_top_and_keeps_following() {
    // 50 rows of history, then a prompt of one row; the viewport shows 10 rows.
    let mut index = index_of_lines(10, &[10, 10, 10, 10, 10, 1]);
    let mut viewport = Viewport::new(100);
    assert_eq!(viewport.top(&index), 410);

    assert!(viewport.scroll_block_to_top(&index, bid(5)));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.floor(), Some(bid(5)));
    assert!(viewport.follow_output, "output is still followed");
    assert_eq!(viewport.top(&index), 500, "the prompt's top edge");
    assert_eq!(viewport.max_top(&index), 500);
    assert!(viewport.is_at_end(&index));
    // Only the prompt is visible; the nine rows below it are blank.
    let visible = viewport.visible(&index, 0);
    assert_eq!((visible.top_offset, visible.window.clone()), (500, 500..510));
    assert_eq!(spans(&visible), vec![(bid(5), 0..10, 0..1)]);
    // Overdraw reaches back into the history that was scrolled out of view.
    assert_eq!(viewport.visible(&index, 20).window, 480..510);

    // Output grows under the prompt: the prompt stays at the top edge.
    index.push(bid(6), 1, lines(6)).unwrap();
    viewport.on_content_changed(&index);
    assert_eq!((viewport.top(&index), viewport.floor()), (500, Some(bid(5))));

    // Once the content from the prompt on fills the viewport, the floor has done its work
    // and the viewport follows the end of the document.
    assert!(index.update(bid(6), 2, lines(30)));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.floor(), None);
    assert_eq!(viewport.top(&index), 710);
    assert!(viewport.follow_output);
}

#[test]
fn scrolling_up_from_the_floor_is_continuous_and_scrolling_down_returns_to_it() {
    let index = index_of_lines(10, &[10, 10, 10, 10, 10, 1]);
    let mut viewport = Viewport::new(100);
    viewport.scroll_block_to_top(&index, bid(5));
    assert_eq!(viewport.top(&index), 500);

    // Two rows up: two rows of history come into view above the prompt. No jump.
    viewport.scroll_by(&index, -20);
    assert_eq!(viewport.top(&index), 480);
    assert_eq!(position(&viewport), (anchor(4, 8), 0, false));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 480, "a valid position: it is not clamped away");
    assert_eq!(viewport.floor(), Some(bid(5)));

    // New output while scrolled up moves nothing.
    let mut grown = index_of_lines(10, &[10, 10, 10, 10, 10, 1, 3]);
    viewport.on_content_changed(&grown);
    assert_eq!(viewport.top(&grown), 480);

    // Back down: the end of the scrollable range is the prompt's top edge again.
    viewport.scroll_by(&grown, 1_000);
    assert_eq!(viewport.top(&grown), 500);
    assert!(viewport.follow_output);
    // End does the same.
    viewport.scroll_by(&grown, -300);
    viewport.scroll_to_end(&grown);
    assert_eq!(viewport.top(&grown), 500);

    // Removing the floor block ends the floor: the viewport is at the usual end.
    viewport.before_remove(&grown, bid(5));
    grown.remove(bid(5));
    viewport.on_content_changed(&grown);
    assert_eq!(viewport.floor(), None);
    assert_eq!(viewport.top(&grown), 430);
}

#[test]
fn scroll_block_to_top_anchors_a_block_with_a_viewport_of_content_below() {
    let index = index_of_lines(10, &[10, 10, 10, 10, 10, 1]);
    let mut viewport = Viewport::new(100);
    assert!(viewport.scroll_block_to_top(&index, bid(2)));
    assert_eq!(position(&viewport), (anchor(2, 0), 0, false));
    assert_eq!(viewport.floor(), None);
    assert_eq!(viewport.top(&index), 200);
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(2, 0), 0, false));

    // Exactly a viewport of content from the block on: its top edge is the usual end of the
    // range, so the viewport keeps following and no floor remains.
    let exact = index_of_lines(10, &[10, 10, 10, 10, 10]);
    let mut viewport = Viewport::new(100);
    assert!(viewport.scroll_block_to_top(&exact, bid(4)));
    viewport.on_content_changed(&exact);
    assert_eq!(position(&viewport), (ScrollAnchor::default(), 0, true));
    assert_eq!((viewport.top(&exact), viewport.floor()), (400, None));

    // A block that is not in the index changes nothing.
    let before = viewport;
    assert!(!viewport.scroll_block_to_top(&index, bid(99)));
    assert_eq!(viewport, before);
}

#[test]
fn a_floor_in_a_document_shorter_than_the_viewport() {
    // Three rows, then `clear`: the prompt goes to the top although everything would fit.
    let mut index = index_of_lines(10, &[2, 1]);
    let mut viewport = Viewport::new(100);
    assert_eq!(viewport.top(&index), 0);
    viewport.scroll_block_to_top(&index, bid(1));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 20);
    assert_eq!(spans(&viewport.visible(&index, 0)), vec![(bid(1), 0..10, 0..1)]);
    // The first block of a document is at the top anyway: no floor is kept.
    viewport.scroll_block_to_top(&index, bid(0));
    viewport.on_content_changed(&index);
    assert_eq!((viewport.top(&index), viewport.floor()), (0, None));
    // A floor of height zero at the very end: the whole viewport is blank.
    index.push(bid(2), 1, lines(0)).unwrap();
    viewport.scroll_block_to_top(&index, bid(2));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 30);
    assert!(viewport.visible(&index, 0).is_empty());
    viewport.scroll_by(&index, -10);
    assert_eq!(viewport.top(&index), 20);
}

// ---- scroll anchoring (brief item 4) -------------------------------------------------

#[test]
fn correcting_an_estimate_above_the_viewport_shifts_the_offset_not_the_content() {
    let mut index = index_of_lines(10, &[5; 20]); // 20 blocks of 50 units
    let mut viewport = Viewport::new(100);
    viewport.scroll_to_offset(&index, 525);
    let before = position(&viewport);
    assert_eq!(before, (anchor(10, 2), 5, false));
    let shown = spans(&viewport.visible(&index, 0));

    // Block 3 is laid out and turns out 37 units taller than estimated.
    assert!(index.set_measured(bid(3), 1, KEY, 87));
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), before);
    assert_eq!(viewport.top(&index), 562);
    assert_eq!(spans(&viewport.visible(&index, 0)), shown);

    // Block 0 is pruned.
    viewport.before_remove(&index, bid(0));
    assert!(index.remove(bid(0)));
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), before);
    assert_eq!(viewport.top(&index), 512);
    assert_eq!(spans(&viewport.visible(&index, 0)), shown);

    // Older history is inserted at the front.
    index.insert(0, bid(500), 1, lines(100)).unwrap();
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), before);
    assert_eq!(viewport.top(&index), 1_512);
    assert_eq!(spans(&viewport.visible(&index, 0)), shown);

    // The width changes: every measurement is dropped, the anchor still holds.
    index.set_layout_key(crate::LayoutKey { width_cols: 132, metrics: 1 });
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), before);
    assert_eq!(viewport.top(&index), 1_475);
    assert_eq!(spans(&viewport.visible(&index, 0)), shown);
}

/// Review finding 1: when the anchor block shrinks below the anchor row, the anchor must
/// move to the block that is at the top edge, or later height changes between the two
/// blocks would move the content.
#[test]
fn shrinking_the_anchor_block_re_anchors_at_the_top_edge() {
    let mut line_counts = vec![5, 5, 100];
    line_counts.extend([5; 27]);
    let mut index = index_of_lines(10, &line_counts);
    let mut viewport = Viewport::new(100);
    viewport.scroll_to_offset(&index, 1_000);
    assert_eq!(position(&viewport), (anchor(2, 90), 0, false));

    // Block 2 is re-wrapped from 100 rows to 10. Offset 1,000 is now the top of block 19.
    assert!(index.update(bid(2), 2, lines(10)));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 1_000, "the viewport itself does not move");
    assert_eq!(position(&viewport), (anchor(19, 0), 0, false));
    let shown = spans(&viewport.visible(&index, 0));
    assert_eq!(shown[0], (bid(19), 0..50, 0..5));

    // A block between the old anchor block and the top edge changes height: the content at
    // the top edge stays, the offset shifts.
    assert!(index.set_measured(bid(5), 1, KEY, 87));
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(19, 0), 0, false));
    assert_eq!(viewport.top(&index), 1_037);
    assert_eq!(spans(&viewport.visible(&index, 0)), shown);

    // The same when a measurement comes in smaller than the anchor row.
    viewport.scroll_to_offset(&index, 1_037 + 30);
    assert_eq!(position(&viewport), (anchor(19, 3), 0, false));
    assert!(index.set_measured(bid(19), 1, KEY, 20));
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(20, 1), 0, false));
    assert_eq!(viewport.top(&index), 1_067);

    // A block that shrinks to nothing under the anchor hands over to the next block.
    viewport.scroll_to_offset(&index, 1_057);
    assert_eq!(position(&viewport), (anchor(20, 0), 0, false));
    assert!(index.update(bid(20), 2, lines(0)));
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(21, 0), 0, false));
    assert_eq!(viewport.top(&index), 1_057);
}

#[test]
fn removing_the_anchor_block_moves_the_anchor_to_the_next_block() {
    let mut index = index_of_lines(10, &[5; 20]);
    let mut viewport = Viewport::new(100);
    viewport.scroll_to_offset(&index, 525);

    // Removing some other block leaves the anchor alone.
    viewport.before_remove(&index, bid(4));
    assert_eq!(viewport.anchor, anchor(10, 2));

    viewport.before_remove(&index, bid(10));
    assert!(index.remove(bid(10)));
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(11, 0), 0, false));
    assert_eq!(viewport.top(&index), 500);

    // Pruning a run of blocks that contains the anchor lands on the first survivor.
    for n in (5..10).chain(11..15) {
        viewport.before_remove(&index, bid(n));
        assert!(index.remove(bid(n)));
    }
    viewport.on_content_changed(&index);
    assert_eq!(viewport.anchor, anchor(15, 0));
    assert_eq!(viewport.top(&index), 250);
}

/// Review follow-up 4: forgetting `before_remove` degrades gracefully. The viewport lands
/// on the block that took the removed block's place, not at the end of the document.
#[test]
fn removing_the_anchor_block_without_notice_lands_on_its_successor() {
    let mut index = index_of_lines(10, &[5; 20]);
    let mut viewport = Viewport::new(100);
    viewport.scroll_to_offset(&index, 525);
    // In the same batch a block above is measured and the anchor block is removed.
    assert!(index.set_measured(bid(3), 1, KEY, 87));
    assert!(index.remove(bid(10)));

    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(11, 0), 0, false));
    assert_eq!(viewport.top(&index), 537);

    // The repaired anchor does not follow new output.
    index.push(bid(100), 1, lines(50)).unwrap();
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 537);

    // The anchor block and everything after it disappear: the viewport is pinned to the
    // end of what is left, and stays there when output resumes.
    for n in (11..20).chain([100]) {
        assert!(index.remove(bid(n)));
    }
    viewport.on_content_changed(&index);
    assert_eq!(index.total_height(), 537);
    assert_eq!(viewport.top(&index), 437);
    assert_eq!(position(&viewport), (anchor(8, 0), 0, false));
    index.push(bid(101), 1, lines(50)).unwrap();
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 437);
}

#[test]
fn a_document_emptied_under_a_scrolled_viewport_refills_from_the_top() {
    let mut index = index_of_lines(10, &[5; 20]);
    let mut viewport = Viewport::new(100);
    viewport.scroll_to_offset(&index, 525);
    for n in 0..20 {
        assert!(index.remove(bid(n)));
    }
    viewport.on_content_changed(&index);
    assert!(!viewport.follow_output);
    assert_eq!(viewport.top(&index), 0);
    assert!(viewport.visible(&index, 0).is_empty());

    // New content arrives: the viewport was at offset 0 and stays there.
    for n in 0..30 {
        index.push(bid(200 + n), 1, lines(5)).unwrap();
    }
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(200, 0), 0, false));
    assert_eq!(viewport.top(&index), 0);
}

#[test]
fn removing_the_last_block_under_the_anchor_goes_to_the_end() {
    let mut index = index_of_lines(10, &[5, 5, 100]);
    let mut viewport = Viewport::new(100);
    viewport.scroll_to_offset(&index, 300);
    assert_eq!(viewport.anchor, anchor(2, 20));
    viewport.before_remove(&index, bid(2));
    assert_eq!(viewport.anchor, ScrollAnchor::default());
    assert!(index.remove(bid(2)));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 0);
    assert_eq!(position(&viewport), (anchor(0, 0), 0, false));
}

/// Lead decision 2: a viewport that is not following never moves on new content, also
/// after the document became too short for its anchor.
#[test]
fn a_viewport_clamped_by_a_shrinking_document_stays_put_when_content_returns() {
    let mut index = index_of_lines(10, &[5; 20]);
    let mut viewport = Viewport::new(100);
    viewport.scroll_to_offset(&index, 700);
    assert_eq!(viewport.anchor, anchor(14, 0));

    // The tail of the document shrinks: the viewport is clamped to the new end, and the
    // anchor moves to the content that is at the top edge now.
    for n in 15..20 {
        assert!(index.update(bid(n), 2, lines(0)));
    }
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 650);
    assert_eq!(position(&viewport), (anchor(13, 0), 0, false));
    let shown = spans(&viewport.visible(&index, 0));

    // The content grows back: nothing moves.
    assert!(index.update(bid(19), 3, lines(30)));
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 650);
    assert_eq!(position(&viewport), (anchor(13, 0), 0, false));
    assert_eq!(spans(&viewport.visible(&index, 0)), shown);

    // The document becomes shorter than the viewport: everything is shown from the top...
    for n in 2..20 {
        assert!(index.update(bid(n), 4, lines(0)));
    }
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 0);
    assert_eq!(position(&viewport), (anchor(0, 0), 0, false));
    // ...and when output resumes, the top edge stays at the top of the document.
    index.push(bid(300), 1, lines(500)).unwrap();
    viewport.on_content_changed(&index);
    assert_eq!(viewport.top(&index), 0);
    assert!(!viewport.follow_output);
}

#[test]
fn a_restored_anchor_waits_for_the_document_to_load() {
    // The viewport is restored before the block list has arrived.
    let mut index = HeightIndex::new(10, KEY);
    let mut viewport = Viewport::restore(anchor(7, 2), false, 100);
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(7, 2), 0, false), "nothing to resolve against yet");

    for n in 0..20 {
        index.push(bid(n), 1, lines(5)).unwrap();
    }
    viewport.on_content_changed(&index);
    assert_eq!(position(&viewport), (anchor(7, 2), 0, false));
    assert_eq!(viewport.top(&index), 370);

    // A restored anchor whose block no longer exists shows the end, without following.
    let mut gone = Viewport::restore(anchor(999, 2), false, 100);
    gone.on_content_changed(&index);
    assert_eq!(position(&gone), (anchor(18, 0), 0, false));
    index.push(bid(50), 1, lines(5)).unwrap();
    gone.on_content_changed(&index);
    assert_eq!(gone.top(&index), 900);

    // A restored anchor that points past the end of its block is normalized.
    let mut stale = Viewport::restore(anchor(7, 9), false, 100);
    stale.on_content_changed(&index);
    assert_eq!(position(&stale), (anchor(8, 4), 0, false));
    assert_eq!(stale.top(&index), 440);
}

#[test]
fn rows_beyond_u32_stay_addressable_through_sub_row() {
    let index = index_of_lines(1, &[u64::from(u32::MAX) + 1_000, 5]);
    let mut viewport = Viewport::new(10);
    let target = u64::from(u32::MAX) + 500;
    viewport.scroll_to_offset(&index, target);
    assert_eq!(viewport.anchor, anchor(0, u32::MAX));
    assert_eq!(viewport.sub_row, 500);
    assert_eq!(viewport.top(&index), target);
}

#[derive(Debug, Clone)]
enum Change {
    Measure { pick: prop::sample::Index, height: u64 },
    Update { pick: prop::sample::Index, lines: u64 },
    Remove { pick: prop::sample::Index },
    Insert { pick: prop::sample::Index, lines: u64 },
    SetLayout { width: u32 },
}

fn change() -> impl Strategy<Value = Change> {
    let pick = any::<prop::sample::Index>;
    prop_oneof![
        3 => (pick(), 0u64..200).prop_map(|(pick, height)| Change::Measure { pick, height }),
        3 => (pick(), 0u64..40).prop_map(|(pick, lines)| Change::Update { pick, lines }),
        2 => pick().prop_map(|pick| Change::Remove { pick }),
        2 => (pick(), 0u64..40).prop_map(|(pick, lines)| Change::Insert { pick, lines }),
        1 => (80u32..83).prop_map(|width| Change::SetLayout { width }),
    ]
}

proptest! {
    /// Brief item 4: whatever happens to the blocks above the viewport (estimates corrected,
    /// blocks removed, blocks inserted, all measurements dropped), the content at the
    /// viewport's top stays the same: the anchor is unchanged, the absolute offset shifts by
    /// exactly the change in height above, and the visible blocks and spans are identical.
    #[test]
    fn content_at_the_top_stays_put_when_anything_above_changes(
        line_counts in prop::collection::vec(1u64..12, 2..70),
        fanout in prop_oneof![Just(4usize), Just(32usize)],
        height in 1u64..120,
        fraction in 0.0f64..1.0,
        changes in prop::collection::vec(change(), 1..40),
    ) {
        const ROW: u64 = 4;
        let mut index = index_with_fanout(ROW, &line_counts, fanout);
        let mut viewport = Viewport::new(height);
        let max_top = viewport.max_top(&index);
        prop_assume!(max_top > 0);
        let target = ((max_top as f64 * fraction) as u64).min(max_top - 1);
        viewport.scroll_to_offset(&index, target);
        prop_assert!(!viewport.follow_output);

        let anchored = position(&viewport);
        let anchor_block = viewport.anchor.block.expect("a scrolled-up viewport has a block anchor");
        let in_block = target - index.offset_of(anchor_block).unwrap();
        let shown = spans(&viewport.visible(&index, 0));
        prop_assert_eq!(shown[0].0, anchor_block);
        prop_assert_eq!(shown[0].1.start, in_block);

        let mut next_id = 50_000u64;
        let mut key = KEY;
        for change in &changes {
            // Blocks strictly above the anchor block are at positions `0..above`.
            let above = index.index_of(anchor_block).unwrap();
            let top_before = viewport.top(&index);
            let total_before = index.total_height();
            let below_before = total_before - index.offset_of(anchor_block).unwrap();
            match change {
                Change::Measure { pick, height } if above > 0 => {
                    let block = index.get(pick.index(above)).unwrap();
                    prop_assert!(index.set_measured(block.id, block.revision, key, *height));
                }
                Change::Update { pick, lines: count } if above > 0 => {
                    let block = index.get(pick.index(above)).unwrap();
                    prop_assert!(index.update(block.id, block.revision + 1, lines(*count)));
                }
                Change::Remove { pick } if above > 0 => {
                    let block = index.get(pick.index(above)).unwrap();
                    viewport.before_remove(&index, block.id);
                    prop_assert!(index.remove(block.id));
                }
                Change::Insert { pick, lines: count } => {
                    next_id += 1;
                    index.insert(pick.index(above + 1), bid(next_id), 1, lines(*count)).unwrap();
                }
                Change::SetLayout { width } => {
                    // Blocks at and below the anchor are unmeasured in this test, so dropping
                    // every measurement changes heights only above the viewport.
                    key = crate::LayoutKey { width_cols: *width, ..KEY };
                    index.set_layout_key(key);
                }
                Change::Measure { .. } | Change::Update { .. } | Change::Remove { .. } => {}
            }
            viewport.on_content_changed(&index);

            // The anchor is unchanged...
            prop_assert_eq!(position(&viewport), anchored);
            // ...the absolute offset shifts by exactly the change in height above...
            let block_top = index.offset_of(anchor_block).unwrap();
            let top_after = viewport.top(&index);
            prop_assert_eq!(top_after, block_top + in_block);
            let below_after = index.total_height() - block_top;
            prop_assert_eq!(below_after, below_before, "nothing at or below the anchor changed");
            let shift = i128::from(index.total_height()) - i128::from(total_before);
            prop_assert_eq!(i128::from(top_after) - i128::from(top_before), shift);
            // ...and the same content is on screen at the same place.
            let visible = viewport.visible(&index, 0);
            prop_assert_eq!(visible.top_offset, top_after);
            prop_assert_eq!(spans(&visible), shown.clone());
            if let Err(violation) = index.validate() {
                return Err(TestCaseError::fail(violation.to_string()));
            }
        }
    }
}

#[derive(Debug, Clone)]
enum AnyChange {
    Measure {
        pick: prop::sample::Index,
        height: u64,
    },
    Update {
        pick: prop::sample::Index,
        lines: u64,
    },
    Remove {
        pick: prop::sample::Index,
        notify: bool,
    },
    Insert {
        pick: prop::sample::Index,
        lines: u64,
    },
    /// Shrinks the anchor block itself to `lines` rows (review finding 1).
    ShrinkAnchor {
        lines: u64,
    },
    /// Removes the anchor block itself.
    RemoveAnchor {
        notify: bool,
    },
    SetLayout {
        width: u32,
    },
}

fn any_change() -> impl Strategy<Value = AnyChange> {
    let pick = any::<prop::sample::Index>;
    prop_oneof![
        3 => (pick(), 0u64..120).prop_map(|(pick, height)| AnyChange::Measure { pick, height }),
        3 => (pick(), 0u64..20).prop_map(|(pick, lines)| AnyChange::Update { pick, lines }),
        2 => (pick(), any::<bool>()).prop_map(|(pick, notify)| AnyChange::Remove { pick, notify }),
        2 => (pick(), 0u64..20).prop_map(|(pick, lines)| AnyChange::Insert { pick, lines }),
        3 => (0u64..4).prop_map(|lines| AnyChange::ShrinkAnchor { lines }),
        1 => any::<bool>().prop_map(|notify| AnyChange::RemoveAnchor { notify }),
        1 => (80u32..83).prop_map(|width| AnyChange::SetLayout { width }),
    ]
}

proptest! {
    /// Review finding 1 and lead decision 2 as a property. Blocks anywhere in the document
    /// change, including the anchor block shrinking below the anchor row, the anchor block
    /// disappearing (with or without `before_remove`), and the document becoming shorter
    /// than the viewport. After every `on_content_changed` on a viewport that is not
    /// following:
    ///
    /// 1. the anchor is normalized: it names the block at the top edge and nothing clamps;
    /// 2. follow mode stays off;
    /// 3. a height change above the anchor block then shifts the offset and nothing else;
    /// 4. new output at the end then moves nothing at all.
    #[test]
    fn anchor_stays_normalized_whatever_changes(
        line_counts in prop::collection::vec(1u64..12, 2..50),
        fanout in prop_oneof![Just(4usize), Just(32usize)],
        height in 1u64..150,
        position_in_document in 0.0f64..1.0,
        changes in prop::collection::vec(any_change(), 1..40),
    ) {
        const ROW: u64 = 4;
        let mut index = index_with_fanout(ROW, &line_counts, fanout);
        let mut viewport = Viewport::new(height);
        let max_top = viewport.max_top(&index);
        prop_assume!(max_top > 0);
        viewport.scroll_to_offset(&index, (max_top as f64 * position_in_document) as u64 % max_top);
        prop_assert!(!viewport.follow_output);

        let mut next_id = 70_000u64;
        let mut key = KEY;
        for change in &changes {
            let len = index.len();
            let anchor_block = viewport.anchor.block.and_then(|id| index.info(id));
            match change {
                AnyChange::Measure { pick, height } if len > 0 => {
                    let block = index.get(pick.index(len)).unwrap();
                    prop_assert!(index.set_measured(block.id, block.revision, key, *height));
                }
                AnyChange::Update { pick, lines: count } if len > 0 => {
                    let block = index.get(pick.index(len)).unwrap();
                    prop_assert!(index.update(block.id, block.revision + 1, lines(*count)));
                }
                AnyChange::Remove { pick, notify } if len > 0 => {
                    let block = index.get(pick.index(len)).unwrap();
                    if *notify {
                        viewport.before_remove(&index, block.id);
                    }
                    prop_assert!(index.remove(block.id));
                }
                AnyChange::Insert { pick, lines: count } => {
                    next_id += 1;
                    index.insert(pick.index(len + 1), bid(next_id), 1, lines(*count)).unwrap();
                }
                AnyChange::ShrinkAnchor { lines: count } => {
                    if let Some(block) = anchor_block {
                        prop_assert!(index.update(block.id, block.revision + 1, lines(*count)));
                    }
                }
                AnyChange::RemoveAnchor { notify } => {
                    if let Some(block) = anchor_block {
                        if *notify {
                            viewport.before_remove(&index, block.id);
                        }
                        prop_assert!(index.remove(block.id));
                    }
                }
                AnyChange::SetLayout { width } => {
                    key = crate::LayoutKey { width_cols: *width, ..KEY };
                    index.set_layout_key(key);
                }
                AnyChange::Measure { .. } | AnyChange::Update { .. } | AnyChange::Remove { .. } => {}
            }
            viewport.on_content_changed(&index);

            // 2. Content changes never turn follow mode on.
            prop_assert!(!viewport.follow_output);
            // 1. The anchor is normalized.
            let top = viewport.top(&index);
            let Some(anchor_id) = viewport.anchor.block else {
                // Only when there is nothing to anchor to: no content at the top edge.
                prop_assert_eq!(index.block_at(viewport.max_top(&index)), None);
                prop_assert_eq!(top, viewport.max_top(&index));
                continue;
            };
            let block = index.info(anchor_id).expect("the anchor names a block in the index");
            let offset = u64::from(viewport.anchor.row) * ROW + viewport.sub_row;
            prop_assert!(offset < block.height, "anchor row {} is outside its block", offset);
            prop_assert_eq!(top, block.top + offset, "the position is being clamped");
            let hit = index.block_at(top).expect("content at the top edge");
            prop_assert_eq!((hit.id, hit.offset_in_block), (anchor_id, offset));
            let pinned = position(&viewport);
            let shown = spans(&viewport.visible(&index, 0));
            prop_assert_eq!(shown[0].0, anchor_id);

            // 3. A block above the anchor block changes height: only the offset moves.
            //    (A document shorter than the viewport is shown from its top, so there the
            //    content has to move when something above it grows.)
            if block.index > 0 && index.total_height() >= viewport.height {
                let above = index.get(block.index / 2).unwrap();
                prop_assert!(index.set_measured(above.id, above.revision, key, above.height + 7));
                viewport.on_content_changed(&index);
                prop_assert_eq!(position(&viewport), pinned);
                prop_assert_eq!(viewport.top(&index), top + 7);
                prop_assert_eq!(spans(&viewport.visible(&index, 0)), shown.clone());
            }

            // 4. New output arrives at the end: nothing moves.
            let top = viewport.top(&index);
            next_id += 1;
            index.push(bid(next_id), 1, lines(3)).unwrap();
            viewport.on_content_changed(&index);
            prop_assert_eq!(position(&viewport), pinned);
            prop_assert_eq!(viewport.top(&index), top);
            if let Err(violation) = index.validate() {
                return Err(TestCaseError::fail(violation.to_string()));
            }
        }
    }
}

// ---- subscription window (brief item 8; spec §6.5) -----------------------------------

#[test]
fn subscription_window_covers_the_visible_blocks_plus_the_margin() {
    let index = index_of_lines(10, &[1; 100]);
    let mut viewport = Viewport::new(50);
    viewport.scroll_to_offset(&index, 400);
    let visible = viewport.visible(&index, 0);
    assert_eq!(visible.indices, 40..45);

    assert_eq!(subscription_window(&index, &visible, 0), Some((bid(40), bid(44))));
    assert_eq!(subscription_window(&index, &visible, 10), Some((bid(30), bid(54))));
    // Overdraw widens the visible range, and the margin is added on top of it.
    let overdrawn = viewport.visible(&index, 25);
    assert_eq!(overdrawn.indices, 37..48);
    assert_eq!(subscription_window(&index, &overdrawn, 10), Some((bid(27), bid(57))));
}

#[test]
fn subscription_window_is_clamped_at_both_ends() {
    let index = index_of_lines(10, &[1; 100]);
    let mut viewport = Viewport::new(50);

    viewport.scroll_to_offset(&index, 0);
    let top = viewport.visible(&index, 0);
    assert_eq!(subscription_window(&index, &top, 10), Some((bid(0), bid(14))));

    viewport.scroll_to_end(&index);
    let end = viewport.visible(&index, 0);
    assert_eq!(end.indices, 95..100);
    assert_eq!(subscription_window(&index, &end, 10), Some((bid(85), bid(99))));

    // A margin larger than the document covers the document.
    assert_eq!(subscription_window(&index, &end, 1_000), Some((bid(0), bid(99))));
    assert_eq!(subscription_window(&index, &end, usize::MAX), Some((bid(0), bid(99))));

    // A visible range computed before blocks were removed is clamped to what is left.
    let mut shorter = index_of_lines(10, &[1; 100]);
    for n in 90..100 {
        assert!(shorter.remove(bid(n)));
    }
    assert_eq!(subscription_window(&shorter, &end, 2), Some((bid(89), bid(89))));
}

proptest! {
    #[test]
    fn subscription_window_contains_every_visible_block_and_the_margin(
        line_counts in prop::collection::vec(1u64..6, 1..80),
        height in 1u64..60,
        target in 0u64..1_500,
        overdraw in 0u64..30,
        margin in 0usize..12,
    ) {
        let index = index_with_fanout(3, &line_counts, 4);
        let mut viewport = Viewport::new(height);
        viewport.scroll_to_offset(&index, target);
        let visible = viewport.visible(&index, overdraw);
        let (first, last) = subscription_window(&index, &visible, margin).expect("content is visible");
        let first = index.index_of(first).unwrap();
        let last = index.index_of(last).unwrap();
        prop_assert_eq!(first, visible.indices.start.saturating_sub(margin));
        prop_assert_eq!(last, (visible.indices.end - 1 + margin).min(index.len() - 1));
        prop_assert!(first <= visible.indices.start && visible.indices.end - 1 <= last);
    }
}

// ---- no full-history pass per frame (brief item 7; spec §14.3 Spike B) ---------------

/// A whole frame on a 1,000,000-block index: apply an update to the active block, keep the
/// viewport in place, compute the visible range and the subscription window, and record
/// the measured height of every visible block.
#[test]
fn a_frame_on_one_million_blocks_visits_logarithmically_many_nodes() {
    const BLOCKS: u64 = 1_000_000;
    let mut index = HeightIndex::new(20, KEY);
    for n in 0..BLOCKS {
        index.push(bid(n), 1, lines(1 + n % 3)).unwrap();
    }
    assert_eq!(index.depth(), 5);
    let total = index.total_height();

    // (name, viewport) pairs: following at the end, and anchored at several depths.
    let mut viewports = vec![("end", Viewport::new(1_000))];
    for (name, top) in
        [("top", 0), ("early", 12_345), ("middle", total / 2), ("late", total - 5_000)]
    {
        let mut viewport = Viewport::new(1_000);
        viewport.scroll_to_offset(&index, top);
        viewports.push((name, viewport));
    }

    let mut revision = 1;
    for (name, mut viewport) in viewports {
        // 1. A metadata delta for the active block arrives.
        index.reset_node_visits();
        revision += 1;
        assert!(index.update(bid(BLOCKS - 1), revision, lines(revision)));
        let update = index.node_visits();

        // 2. The viewport reacts and the visible range is computed.
        index.reset_node_visits();
        viewport.on_content_changed(&index);
        let visible = viewport.visible(&index, 500);
        let visible_visits = index.node_visits();
        let blocks = visible.blocks.len() as u64;
        assert!((25..=110).contains(&blocks), "{blocks} blocks in a 2,000-unit window");

        // 3. The subscription window.
        index.reset_node_visits();
        let window = subscription_window(&index, &visible, 50);
        assert!(window.is_some());
        let window_visits = index.node_visits();

        // 4. A wheel tick.
        index.reset_node_visits();
        viewport.scroll_by(&index, -60);
        let scroll = index.node_visits();

        // 5. Every visible block is laid out and measured.
        index.reset_node_visits();
        for block in &visible.blocks {
            assert!(index.set_measured(block.id, block.revision, KEY, block.height + 1));
        }
        let measure = index.node_visits();

        println!(
            "{name}: update {update}, visible {visible_visits} for {blocks} blocks, \
             window {window_visits}, scroll {scroll}, measure {measure} node visits"
        );
        // Concrete bounds for a 5-level tree: 6 accesses per level for a point operation,
        // and for `visible` a fixed 64 plus one access per visible block.
        assert!(update <= 30, "{name}: update visited {update} nodes");
        assert!(
            visible_visits <= 64 + blocks,
            "{name}: visible visited {visible_visits} nodes for {blocks} blocks"
        );
        assert!(window_visits <= 30, "{name}: subscription_window visited {window_visits} nodes");
        assert!(scroll <= 30, "{name}: scroll_by visited {scroll} nodes");
        assert!(measure <= 30 * blocks, "{name}: measuring visited {measure} nodes");
    }
}
