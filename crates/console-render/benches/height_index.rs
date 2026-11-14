//! Benchmarks for the height index and viewport (work package M1-03, spec §2.4 M-04,
//! §14.3 Spike B, §20 question 3).
//!
//! Run with `pwsh scripts/cargo-slot.ps1 bench -p console-render`. The whole run is sized to
//! stay well inside the 300 s time box.
//!
//! Two documents are measured:
//!
//! - `m04`: 10,000 blocks holding about 1,000,000 lines (1 to 199 lines per block), the
//!   history named by M-04 and Spike B.
//! - `stress`: 1,000,000 blocks of 1 to 3 lines, a hundred times more blocks than M-04
//!   asks for, with about 50 blocks under the viewport.
//!
//! `frame/*` is everything the presentation model does in one frame: apply a metadata delta
//! for the active block, re-anchor, scroll by one wheel tick, compute the visible range and
//! the subscription window, and record a measured height for every visible block. Compare
//! it with the 16.7 ms frame budget of M-04.

use std::hint::black_box;
use std::time::Duration;

use console_domain::BlockId;
use console_render::{BlockEstimate, HeightIndex, LayoutKey, Viewport, subscription_window};
use criterion::{BenchmarkId, Criterion};

const KEY: LayoutKey = LayoutKey { width_cols: 120, metrics: 1 };
const OTHER_KEY: LayoutKey = LayoutKey { width_cols: 100, metrics: 1 };
/// Layout units per row: 20 px.
const ROW: u64 = 20;
/// Header and padding per block, in layout units.
const CHROME: u64 = 30;
/// A 1200 px tall pane.
const VIEWPORT: u64 = 1_200;
/// Half a viewport of overdraw above and below.
const OVERDRAW: u64 = 600;

/// A deterministic block ID (UUIDv7-shaped) for `n`.
fn bid(n: u64) -> BlockId {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70;
    bytes[8..].copy_from_slice(&n.to_be_bytes());
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    BlockId::from_bytes(&bytes).expect("a well-formed UUIDv7")
}

/// A document shape: how many blocks, and how many lines block `n` has.
#[derive(Clone, Copy)]
struct Shape {
    name: &'static str,
    blocks: u64,
    lines: fn(u64) -> u64,
}

const M04: Shape = Shape { name: "m04", blocks: 10_000, lines: |n| 1 + (n * 7_919) % 199 };
const STRESS: Shape = Shape { name: "stress", blocks: 1_000_000, lines: |n| 1 + n % 3 };

fn estimate(shape: Shape, n: u64) -> BlockEstimate {
    BlockEstimate { line_count: (shape.lines)(n), wrapped_rows_hint: None, chrome: CHROME }
}

fn build(shape: Shape, fanout: usize) -> HeightIndex {
    let mut index = HeightIndex::with_fanout(ROW, KEY, fanout);
    for n in 0..shape.blocks {
        index.push(bid(n), 1, estimate(shape, n)).expect("fresh id");
    }
    index
}

/// xorshift64*: a cheap deterministic stream of pseudo-random numbers.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

fn config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(300))
        .measurement_time(Duration::from_secs(1))
        .sample_size(20)
        .without_plots()
}

/// Building a document by appending, as the GUI does when it attaches to a surface.
fn bench_build(c: &mut Criterion) {
    let mut group = c.benchmark_group("build");
    group.bench_function(BenchmarkId::from_parameter("m04_10k_blocks"), |b| {
        b.iter(|| black_box(build(M04, console_render::DEFAULT_FANOUT)).len());
    });
    group.sample_size(10).measurement_time(Duration::from_secs(4));
    group.bench_function(BenchmarkId::from_parameter("stress_1m_blocks"), |b| {
        b.iter(|| black_box(build(STRESS, console_render::DEFAULT_FANOUT)).len());
    });
    group.finish();
}

/// Point operations and per-frame operations on both documents.
fn bench_operations(c: &mut Criterion) {
    for shape in [M04, STRESS] {
        let mut index = build(shape, console_render::DEFAULT_FANOUT);
        let total = index.total_height();
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

        c.bench_function(&format!("block_at/{}", shape.name), |b| {
            b.iter(|| black_box(index.block_at(rng.below(total))));
        });
        c.bench_function(&format!("offset_of/{}", shape.name), |b| {
            b.iter(|| black_box(index.offset_of(bid(rng.below(shape.blocks)))));
        });
        c.bench_function(&format!("get/{}", shape.name), |b| {
            b.iter(|| black_box(index.get(rng.below(shape.blocks) as usize)));
        });

        // 256 viewports scattered over the document, not following.
        let viewports: Vec<Viewport> = (0..256)
            .map(|_| {
                let mut viewport = Viewport::new(VIEWPORT);
                viewport.scroll_to_offset(&index, rng.below(total - VIEWPORT));
                viewport
            })
            .collect();
        let mut turn = 0usize;
        c.bench_function(&format!("visible/{}", shape.name), |b| {
            b.iter(|| {
                turn = (turn + 1) % viewports.len();
                black_box(viewports[turn].visible(&index, OVERDRAW))
            });
        });
        let per_window: usize =
            viewports.iter().map(|v| v.visible(&index, OVERDRAW).blocks.len()).sum();
        println!(
            "visible/{}: {:.1} blocks per window on average",
            shape.name,
            per_window as f64 / viewports.len() as f64
        );

        let following = Viewport::new(VIEWPORT);
        c.bench_function(&format!("visible_following/{}", shape.name), |b| {
            b.iter(|| black_box(following.visible(&index, OVERDRAW)));
        });

        let mut scrolled = viewports[0];
        let mut direction = -1i64;
        c.bench_function(&format!("scroll_by/{}", shape.name), |b| {
            b.iter(|| {
                // Three wheel ticks up, three down: stays near the starting position.
                turn = (turn + 1) % 3;
                if turn == 0 {
                    direction = -direction;
                }
                scrolled.scroll_by(&index, 60 * direction);
            });
        });

        // Mutations. Heights vary so that no call takes the "nothing changed" shortcut.
        let mut counter = 0u64;
        c.bench_function(&format!("set_measured/{}", shape.name), |b| {
            b.iter(|| {
                counter += 1;
                index.set_measured(bid(rng.below(shape.blocks)), 1, KEY, 40 + counter % 97)
            });
        });
        let mut index = build(shape, console_render::DEFAULT_FANOUT);
        let mut revision = 1u64;
        c.bench_function(&format!("update_active_block/{}", shape.name), |b| {
            b.iter(|| {
                revision += 1;
                index.update(
                    bid(shape.blocks - 1),
                    revision,
                    BlockEstimate { line_count: revision, wrapped_rows_hint: None, chrome: CHROME },
                )
            });
        });

        // A resize: every measurement is dropped, then the next frame's visible range.
        let mut flip = false;
        c.bench_function(&format!("set_layout_key_then_visible/{}", shape.name), |b| {
            b.iter(|| {
                flip = !flip;
                index.set_layout_key(if flip { OTHER_KEY } else { KEY });
                black_box(viewports[7].visible(&index, OVERDRAW))
            });
        });
        index.set_layout_key(KEY);

        // One whole frame, for a pane that follows output and for one scrolled into history.
        // The frame is stationary: the active block's size cycles and measured heights
        // alternate around the estimate, so every frame does the same amount of work.
        for (pane, start) in [("following", Viewport::new(VIEWPORT)), ("scrolled", viewports[3])] {
            let mut viewport = start;
            let mut index = build(shape, console_render::DEFAULT_FANOUT);
            let active = shape.blocks - 1;
            let mut revision = 1u64;
            let mut active_lines = 1u64;
            let mut tick = 0u64;
            let mut direction = -1i64;
            let mut frames = 0u64;
            let mut laid_out = 0u64;
            c.bench_function(&format!("frame/{}/{pane}", shape.name), |b| {
                b.iter(|| {
                    tick += 1;
                    frames += 1;
                    // 1. A metadata delta: the active block has a new revision and size.
                    revision += 1;
                    active_lines = 1 + revision % 40;
                    index.update(
                        bid(active),
                        revision,
                        BlockEstimate {
                            line_count: active_lines,
                            wrapped_rows_hint: None,
                            chrome: CHROME,
                        },
                    );
                    viewport.on_content_changed(&index);
                    // 2. A wheel tick (the scrolled pane only: the following pane stays put).
                    if pane == "scrolled" {
                        if tick.is_multiple_of(3) {
                            direction = -direction;
                        }
                        viewport.scroll_by(&index, 60 * direction);
                    }
                    // 3. What to lay out and what to subscribe to.
                    let visible = viewport.visible(&index, OVERDRAW);
                    let window = subscription_window(&index, &visible, 32);
                    // 4. Every visible block was laid out: record a height that differs from
                    //    the one recorded in the previous frame.
                    for block in &visible.blocks {
                        let n = block.index as u64;
                        let lines = if n == active { active_lines } else { (shape.lines)(n) };
                        let height = lines * ROW + CHROME + 1 + tick % 2;
                        index.set_measured(block.id, block.revision, KEY, height);
                    }
                    laid_out += visible.blocks.len() as u64;
                    black_box(window)
                });
            });
            println!(
                "frame/{}/{pane}: {:.1} blocks measured per frame on average",
                shape.name,
                laid_out as f64 / frames.max(1) as f64
            );
        }
    }
}

/// Node size: the same operations on 1,000,000 blocks for several fan-outs (spec §20
/// question 3).
fn bench_fanout(c: &mut Criterion) {
    for fanout in [8usize, 16, 32, 64, 128] {
        let mut group = c.benchmark_group(format!("fanout_{fanout}"));
        group.sample_size(10).measurement_time(Duration::from_secs(3));
        group.bench_function("build_1m", |b| {
            b.iter(|| black_box(build(STRESS, fanout)).len());
        });
        group.sample_size(20).measurement_time(Duration::from_secs(1));

        let mut index = build(STRESS, fanout);
        let total = index.total_height();
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        group.bench_function("block_at_1m", |b| {
            b.iter(|| black_box(index.block_at(rng.below(total))));
        });
        group.bench_function("offset_of_1m", |b| {
            b.iter(|| black_box(index.offset_of(bid(rng.below(STRESS.blocks)))));
        });
        let mut counter = 0u64;
        group.bench_function("set_measured_1m", |b| {
            b.iter(|| {
                counter += 1;
                index.set_measured(bid(rng.below(STRESS.blocks)), 1, KEY, 40 + counter % 97)
            });
        });
        let mut next = STRESS.blocks;
        group.bench_function("insert_middle_1m", |b| {
            b.iter(|| {
                next += 1;
                index.insert(500_000, bid(next), 1, estimate(STRESS, next))
            });
        });
        group.finish();
    }
}

/// The baseline a tree replaces: a flat `Vec` of heights, where an offset is a prefix sum.
fn bench_flat_vec(c: &mut Criterion) {
    for shape in [M04, STRESS] {
        let heights: Vec<u64> = (0..shape.blocks).map(|n| estimate(shape, n).height(ROW)).collect();
        let total: u64 = heights.iter().sum();
        let mut rng = Rng(0xA076_1D64_78BD_642F);
        c.bench_function(&format!("flat_vec_offset_of/{}", shape.name), |b| {
            b.iter(|| {
                let position = rng.below(shape.blocks) as usize;
                black_box(heights[..position].iter().sum::<u64>())
            });
        });
        c.bench_function(&format!("flat_vec_block_at/{}", shape.name), |b| {
            b.iter(|| {
                let mut rest = rng.below(total);
                black_box(heights.iter().position(|&height| {
                    if rest < height {
                        true
                    } else {
                        rest -= height;
                        false
                    }
                }))
            });
        });
    }
}

/// Prints bytes per block and tree depth for both documents and every fan-out.
fn report_memory() {
    for shape in [M04, STRESS] {
        let lines: u64 = (0..shape.blocks).map(shape.lines).sum();
        for fanout in [8usize, 16, 32, 64, 128] {
            let index = build(shape, fanout);
            println!(
                "memory/{}/fanout_{fanout}: {} blocks, {lines} lines, depth {}, {} bytes, {:.1} bytes per block",
                shape.name,
                index.len(),
                index.depth(),
                index.memory_bytes(),
                index.memory_bytes() as f64 / index.len() as f64,
            );
        }
    }
}

fn main() {
    report_memory();
    let mut criterion = config().configure_from_args();
    bench_build(&mut criterion);
    bench_operations(&mut criterion);
    bench_fanout(&mut criterion);
    bench_flat_vec(&mut criterion);
    criterion.final_summary();
}
