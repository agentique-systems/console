//! Required test 11 (spec §5.6, §14.3 Spike B, §2.4 M-04): a frame costs what is on screen,
//! not what the document holds. The same pane over 1,000 and over 100,000 blocks reports the
//! same counters.

use std::time::Instant;

use console_ui::session::SessionViewStats;
use console_ui::terminal::grid_size_for;
use gpui::TestAppContext;

use super::fake::{Block, Daemon};
use super::{Fixture, PANE};

/// `blocks` blocks: every fourth a finished command with three rows, the others plain
/// output of five rows. Rows are generated on demand.
fn history(blocks: u64) -> Daemon {
    Daemon::with(
        (1..=blocks)
            .map(|n| {
                if n % 4 == 0 {
                    Block::command(n, "make", &[]).with(|info| {
                        info.row_count = 3;
                        info.line_count = 3;
                    })
                } else {
                    Block::generated(n, 5)
                }
            })
            .collect(),
    )
}

/// What one scale measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Measured {
    /// The counters of a frame that changed nothing.
    steady: Frame,
    /// What scrolling one page cost, in all the frames it took.
    page: Page,
    cache_bytes: usize,
}

/// The counters of one frame that do not depend on the height of the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Frame {
    rows_painted: u64,
    blocks_planned: u64,
    chrome_built: u64,
    rows_converted: u64,
    block_visits: u64,
}

impl Frame {
    fn of(stats: &SessionViewStats) -> Self {
        Self {
            rows_painted: stats.last_rows_painted,
            blocks_planned: stats.last_blocks_planned,
            chrome_built: stats.last_chrome_built,
            rows_converted: stats.last_rows_converted,
            block_visits: stats.last_model_block_visits,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Page {
    frames: u64,
    requests: u64,
    rows_converted: u64,
    block_visits: u64,
}

fn measure(cx: &mut TestAppContext, blocks: u64) -> (Measured, u64, f64) {
    let mut t = Fixture::open(cx, history(blocks));
    assert_eq!(
        t.session.read_with(&t.cx, |view, _| view.document().block_count()),
        blocks as usize
    );

    // Three pages up from the end, into blocks that were never laid out.
    for _ in 0..3 {
        t.view(|view, _, cx| view.scroll_pages(-1, cx));
    }

    // One more page, measured over all the frames it takes (rows arrive, heights settle).
    let before = t.stats();
    t.view(|view, _, cx| view.scroll_pages(-1, cx));
    let after = t.stats();
    let page = Page {
        frames: after.frames - before.frames,
        requests: after.requests_sent - before.requests_sent,
        rows_converted: after.rows_converted - before.rows_converted,
        block_visits: after.model_block_visits - before.model_block_visits,
    };

    // Frames that change nothing: what a frame costs at rest. (Indicative timing only: a
    // debug build on a machine that is in use.)
    let frames: u32 = 50;
    let started = Instant::now();
    for _ in 0..frames {
        t.view(|_, _, cx| cx.notify());
    }
    let per_frame_ms = started.elapsed().as_secs_f64() * 1000. / f64::from(frames);
    let steady = t.stats();
    assert_eq!(steady.frames - after.frames, u64::from(frames), "one notification, one frame");

    let measured = Measured { steady: Frame::of(&steady), page, cache_bytes: steady.cache_bytes };
    println!(
        "session view at {blocks} blocks: steady frame {:?}, index node visits {}, \
         {per_frame_ms:.2} ms per frame (indicative); one page {:?}; view caches {} bytes; \
         model {:?}",
        measured.steady,
        steady.last_index_node_visits,
        measured.page,
        measured.cache_bytes,
        t.session.read_with(&t.cx, |view, _| view.document().memory()),
    );
    (measured, steady.last_index_node_visits, per_frame_ms)
}

#[gpui::test]
fn a_frame_costs_the_same_at_one_thousand_and_at_one_hundred_thousand_blocks(
    cx: &mut TestAppContext,
) {
    let (small, small_nodes, _) = measure(cx, 1_000);
    let (large, large_nodes, _) = measure(cx, 100_000);

    // The same pane shows the same blocks and rows, and looks at the same number of blocks
    // of the model, whatever the document holds.
    assert_eq!((small.steady, small.page), (large.steady, large.page));
    // (The generated rows of the larger document have longer numbers in them.)
    assert!(large.cache_bytes.abs_diff(small.cache_bytes) < 1024, "{small:?} {large:?}");

    // What is on screen: about a pane of rows painted, a few blocks, nothing converted and
    // no header derived again in a frame that changed nothing.
    let mut t = Fixture::open(cx, history(8));
    let pane_rows = u64::from(grid_size_for(PANE, &t.metrics()).1);
    let steady = large.steady;
    assert!(
        steady.rows_painted >= pane_rows / 2 && steady.rows_painted <= pane_rows + 2,
        "{steady:?}"
    );
    assert!(steady.blocks_planned <= pane_rows, "{steady:?}");
    assert_eq!(steady.rows_converted, 0, "an unchanged frame converts no row");
    assert!(steady.block_visits <= 8 * steady.blocks_planned + 16, "{steady:?}");

    // Scrolling a page costs a page: rows converted and requests are bounded by what a pane
    // and its overdraw hold, in a handful of frames.
    let page = large.page;
    assert!(page.frames >= 1 && page.frames <= 6, "{page:?}");
    assert!(page.rows_converted <= 8 * pane_rows, "{page:?}");
    assert!(page.requests <= 4 * pane_rows, "{page:?}");
    assert!(page.block_visits <= page.frames * (8 * steady.blocks_planned + 16), "{page:?}");

    // The index is a tree: its share of a frame grows with its height, not its size.
    assert!(small_nodes > 0 && large_nodes <= 4 * small_nodes, "{small_nodes} and {large_nodes}");
    // The view's caches hold what is on screen.
    assert!(large.cache_bytes < 512 * 1024, "{} bytes", large.cache_bytes);
    t.settle();
}
