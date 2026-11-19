//! Tests for the height index: a model-based property test against a naive `Vec`, the
//! estimate/measurement rules, lazy layout invalidation, and the node-visit bounds.

use console_domain::ids::CellId;
use proptest::prelude::*;

use super::{CellEstimate, CellInfo, HeightIndex, HeightIndexError, Hit, LayoutKey};
use crate::testutil::{KEY, bid, lines};

const OTHER_KEY: LayoutKey = LayoutKey { width_cols: 120, metrics: 1 };

// ---- naive reference model -----------------------------------------------------------

#[derive(Debug, Clone)]
struct ModelCell {
    id: CellId,
    revision: u64,
    estimate: CellEstimate,
    measured: Option<u64>,
}

/// The obviously-correct reference: a `Vec` in document order; every query is a linear scan.
#[derive(Debug, Clone)]
struct Model {
    cells: Vec<ModelCell>,
    row_height: u64,
    key: LayoutKey,
}

impl Model {
    fn height(&self, cell: &ModelCell) -> u64 {
        cell.measured.unwrap_or_else(|| cell.estimate.height(self.row_height))
    }

    fn infos(&self) -> Vec<CellInfo> {
        let mut top = 0u64;
        self.cells
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let height = self.height(cell);
                let info = CellInfo {
                    index,
                    id: cell.id,
                    revision: cell.revision,
                    top,
                    height,
                    measured: cell.measured.is_some(),
                };
                top += height;
                info
            })
            .collect()
    }

    fn cell_at(infos: &[CellInfo], y: u64) -> Option<Hit> {
        infos.iter().find(|info| info.top <= y && y < info.top + info.height).map(|info| Hit {
            index: info.index,
            id: info.id,
            offset_in_cell: y - info.top,
            top: info.top,
            height: info.height,
        })
    }
}

/// Compares every query of the index with the model and checks the tree invariants.
fn assert_matches(index: &HeightIndex, model: &Model) -> Result<(), TestCaseError> {
    if let Err(violation) = index.validate() {
        return Err(TestCaseError::fail(violation.to_string()));
    }
    let infos = model.infos();
    let total: u64 = infos.iter().map(|info| info.height).sum();

    prop_assert_eq!(index.len(), infos.len());
    prop_assert_eq!(index.is_empty(), infos.is_empty());
    prop_assert_eq!(index.total_height(), total);
    prop_assert_eq!(index.row_height(), model.row_height);
    prop_assert_eq!(index.layout_key(), model.key);
    prop_assert_eq!(index.iter_from(0).collect::<Vec<_>>(), infos.clone());

    for info in &infos {
        prop_assert!(index.contains(info.id));
        prop_assert_eq!(index.offset_of(info.id), Some(info.top));
        prop_assert_eq!(index.index_of(info.id), Some(info.index));
        prop_assert_eq!(index.info(info.id), Some(*info));
        prop_assert_eq!(index.height_of(info.id), Some((info.height, info.measured)));
        prop_assert_eq!(index.get(info.index), Some(*info));
        // Both edges of the cell, and the unit before it.
        for y in [info.top.saturating_sub(1), info.top, (info.top + info.height).saturating_sub(1)]
        {
            prop_assert_eq!(index.cell_at(y), Model::cell_at(&infos, y), "cell_at({})", y);
        }
    }
    prop_assert_eq!(index.get(infos.len()), None);
    prop_assert_eq!(index.cell_at(total), None);
    prop_assert_eq!(index.cell_at(total.saturating_add(1)), None);
    prop_assert_eq!(index.cell_at(u64::MAX), None);
    prop_assert_eq!(index.iter_from(infos.len()).next(), None);

    // Iteration from the middle crosses leaf boundaries the same way.
    let middle = infos.len() / 2;
    prop_assert_eq!(index.iter_from(middle).collect::<Vec<_>>(), infos[middle..].to_vec());
    Ok(())
}

// ---- operations ----------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Op {
    Insert { at: prop::sample::Index, estimate: CellEstimate },
    Push { estimate: CellEstimate },
    Remove { pick: prop::sample::Index },
    Update { pick: prop::sample::Index, revision_step: i8, estimate: CellEstimate },
    SetMeasured { pick: prop::sample::Index, stale_revision: bool, stale_key: bool, height: u64 },
    SetLayout { key: u8, row_height: u64 },
    InsertDuplicate { pick: prop::sample::Index },
    InsertOutOfBounds,
    TouchUnknown,
}

fn estimate() -> impl Strategy<Value = CellEstimate> {
    (0u64..60, 0u64..4).prop_map(|(rows, chrome)| CellEstimate { rows, chrome })
}

fn op(insert_weight: u32, remove_weight: u32) -> impl Strategy<Value = Op> {
    prop_oneof![
        insert_weight => (any::<prop::sample::Index>(), estimate())
            .prop_map(|(at, estimate)| Op::Insert { at, estimate }),
        insert_weight => estimate().prop_map(|estimate| Op::Push { estimate }),
        remove_weight => any::<prop::sample::Index>().prop_map(|pick| Op::Remove { pick }),
        3 => (any::<prop::sample::Index>(), -1i8..=1, estimate()).prop_map(
            |(pick, revision_step, estimate)| Op::Update { pick, revision_step, estimate }
        ),
        4 => (any::<prop::sample::Index>(), prop::bool::weighted(0.15), prop::bool::weighted(0.15), 0u64..300)
            .prop_map(|(pick, stale_revision, stale_key, height)| Op::SetMeasured {
                pick,
                stale_revision,
                stale_key,
                height
            }),
        1 => (0u8..3, 1u64..4).prop_map(|(key, row_height)| Op::SetLayout { key, row_height }),
        1 => any::<prop::sample::Index>().prop_map(|pick| Op::InsertDuplicate { pick }),
        1 => Just(Op::InsertOutOfBounds),
        1 => Just(Op::TouchUnknown),
    ]
}

fn key(n: u8) -> LayoutKey {
    LayoutKey { width_cols: 80 + u32::from(n), metrics: 7 }
}

/// Applies one operation to both the index and the model, checking the return values.
fn apply(
    index: &mut HeightIndex,
    model: &mut Model,
    next_id: &mut u64,
    op: &Op,
) -> Result<(), TestCaseError> {
    let len = model.cells.len();
    let mut fresh = || {
        *next_id += 1;
        bid(*next_id)
    };
    match op {
        Op::Insert { at, estimate } => {
            let at = at.index(len + 1);
            let id = fresh();
            prop_assert_eq!(index.insert(at, id, 1, *estimate), Ok(()));
            model
                .cells
                .insert(at, ModelCell { id, revision: 1, estimate: *estimate, measured: None });
        }
        Op::Push { estimate } => {
            let id = fresh();
            prop_assert_eq!(index.push(id, 1, *estimate), Ok(()));
            model.cells.push(ModelCell { id, revision: 1, estimate: *estimate, measured: None });
        }
        Op::Remove { pick } if len > 0 => {
            let removed = model.cells.remove(pick.index(len));
            prop_assert!(index.remove(removed.id));
            prop_assert!(!index.remove(removed.id), "a cell can be removed only once");
            prop_assert!(!index.contains(removed.id));
            prop_assert_eq!(index.offset_of(removed.id), None);
        }
        Op::Update { pick, revision_step, estimate } if len > 0 => {
            let cell = &mut model.cells[pick.index(len)];
            let revision = cell.revision.saturating_add_signed(i64::from(*revision_step));
            let applied = index.update(cell.id, revision, *estimate);
            prop_assert_eq!(applied, revision >= cell.revision);
            if revision >= cell.revision {
                if revision != cell.revision {
                    cell.measured = None;
                }
                cell.revision = revision;
                cell.estimate = *estimate;
            }
        }
        Op::SetMeasured { pick, stale_revision, stale_key, height } if len > 0 => {
            let cell = &mut model.cells[pick.index(len)];
            let revision = if *stale_revision { cell.revision + 1 } else { cell.revision };
            let measured_key =
                if *stale_key { LayoutKey { metrics: 99, ..model.key } } else { model.key };
            let applied = index.set_measured(cell.id, revision, measured_key, *height);
            prop_assert_eq!(applied, !stale_revision && !stale_key);
            if applied {
                cell.measured = Some(*height);
            }
        }
        Op::SetLayout { key: n, row_height } => {
            let new_key = key(*n);
            if new_key != model.key || *row_height != model.row_height {
                // The naive model does the O(n) pass the index must avoid.
                model.cells.iter_mut().for_each(|cell| cell.measured = None);
            }
            if *row_height == model.row_height {
                index.set_layout_key(new_key);
            } else {
                index.set_layout(*row_height, new_key);
            }
            model.key = new_key;
            model.row_height = *row_height;
        }
        Op::InsertDuplicate { pick } if len > 0 => {
            let id = model.cells[pick.index(len)].id;
            prop_assert_eq!(
                index.insert(0, id, 1, lines(1)),
                Err(HeightIndexError::DuplicateCell(id))
            );
            prop_assert_eq!(index.push(id, 1, lines(1)), Err(HeightIndexError::DuplicateCell(id)));
        }
        Op::InsertOutOfBounds => {
            prop_assert_eq!(
                index.insert(len + 1, fresh(), 1, lines(1)),
                Err(HeightIndexError::OutOfBounds { at: len + 1, len })
            );
        }
        Op::TouchUnknown => {
            let unknown = bid(u64::MAX >> 2);
            prop_assert!(!index.remove(unknown));
            prop_assert!(!index.update(unknown, 1, lines(1)));
            prop_assert!(!index.set_measured(unknown, 1, model.key, 5));
            prop_assert_eq!(index.offset_of(unknown), None);
            prop_assert_eq!(index.height_of(unknown), None);
            prop_assert_eq!(index.info(unknown), None);
        }
        // The operation needs a cell and the document is empty.
        Op::Remove { .. }
        | Op::Update { .. }
        | Op::SetMeasured { .. }
        | Op::InsertDuplicate { .. } => {}
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// Brief item 1: for any sequence of operations the index agrees with the naive model on
    /// every query, and the tree invariants hold after every operation. A small fan-out makes
    /// trees several levels deep, so splits, merges, redistribution, and root growth and
    /// collapse all happen; the second half of each sequence removes more than it inserts.
    #[test]
    fn index_matches_the_naive_model(
        fanout in prop_oneof![3 => Just(4usize), 1 => Just(5usize), 1 => Just(8usize), 1 => Just(32usize)],
        grow in prop::collection::vec(op(6, 1), 0..90),
        shrink in prop::collection::vec(op(1, 6), 0..90),
    ) {
        let mut model = Model { cells: Vec::new(), row_height: 2, key: key(0) };
        let mut index = HeightIndex::with_fanout(model.row_height, model.key, fanout);
        let mut next_id = 0;
        assert_matches(&index, &model)?;
        for op in grow.iter().chain(&shrink) {
            apply(&mut index, &mut model, &mut next_id, op)?;
            assert_matches(&index, &model)?;
        }
    }

    /// The same, for long sequences: grows to hundreds of cells and drains to empty.
    #[test]
    fn index_survives_growing_large_and_draining(
        fanout in prop_oneof![Just(4usize), Just(6usize)],
        grow in prop::collection::vec(op(8, 1), 300..500),
        order in any::<u64>(),
    ) {
        let mut model = Model { cells: Vec::new(), row_height: 3, key: key(0) };
        let mut index = HeightIndex::with_fanout(model.row_height, model.key, fanout);
        let mut next_id = 0;
        for (step, op) in grow.iter().enumerate() {
            apply(&mut index, &mut model, &mut next_id, op)?;
            if step.is_multiple_of(25) {
                assert_matches(&index, &model)?;
            }
        }
        assert_matches(&index, &model)?;
        prop_assert!(index.depth() >= 3, "the tree should be several levels deep");

        // Drain in a pseudo-random order derived from `order`.
        let mut state = order | 1;
        let mut step = 0u32;
        while !model.cells.is_empty() {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let pick = (state >> 33) as usize % model.cells.len();
            let removed = model.cells.remove(pick);
            prop_assert!(index.remove(removed.id));
            if let Err(violation) = index.validate() {
                return Err(TestCaseError::fail(violation.to_string()));
            }
            step += 1;
            if step.is_multiple_of(25) {
                assert_matches(&index, &model)?;
            }
        }
        assert_matches(&index, &model)?;
        prop_assert_eq!(index.depth(), 1);
        prop_assert_eq!(index.total_height(), 0);
    }
}

// ---- estimates and measurements (brief item 2) ---------------------------------------

#[test]
fn unmeasured_height_is_rows_times_row_height_plus_chrome() {
    let mut index = HeightIndex::new(20, KEY);
    let a = bid(1);
    let b = bid(2);
    index.push(a, 1, CellEstimate { rows: 10, chrome: 7 }).unwrap();
    index.push(b, 1, CellEstimate { rows: 25, chrome: 3 }).unwrap();

    assert_eq!(index.height_of(a), Some((10 * 20 + 7, false)));
    assert_eq!(index.height_of(b), Some((25 * 20 + 3, false)));
    assert_eq!(index.offset_of(a), Some(0));
    assert_eq!(index.offset_of(b), Some(207));
    assert_eq!(index.total_height(), 207 + 503);
    assert_eq!(index.len(), 2);
}

#[test]
fn measured_height_replaces_the_estimate_only_for_the_matching_revision_and_key() {
    let mut index = HeightIndex::new(20, KEY);
    let a = bid(1);
    let b = bid(2);
    index.push(a, 3, lines(10)).unwrap();
    index.push(b, 1, lines(1)).unwrap();

    // Stale revision (older and newer), stale key, unknown cell: all rejected, no change.
    assert!(!index.set_measured(a, 2, KEY, 999));
    assert!(!index.set_measured(a, 4, KEY, 999));
    assert!(!index.set_measured(a, 3, OTHER_KEY, 999));
    assert!(!index.set_measured(bid(77), 3, KEY, 999));
    assert_eq!(index.height_of(a), Some((200, false)));
    assert_eq!(index.offset_of(b), Some(200));

    // Matching (revision, key): the measurement replaces the estimate.
    assert!(index.set_measured(a, 3, KEY, 215));
    assert_eq!(index.height_of(a), Some((215, true)));
    assert_eq!(index.offset_of(b), Some(215));
    assert_eq!(index.total_height(), 235);
    // Repeating it is accepted and changes nothing.
    assert!(index.set_measured(a, 3, KEY, 215));
    assert_eq!(index.total_height(), 235);
    index.validate().unwrap();
}

#[test]
fn update_with_a_new_revision_discards_the_measurement() {
    let mut index = HeightIndex::new(20, KEY);
    let a = bid(1);
    index.push(a, 1, lines(10)).unwrap();
    assert!(index.set_measured(a, 1, KEY, 215));

    // Same revision, new estimate (the daemon re-wrapped the cell): measurement stays.
    assert!(index.update(a, 1, lines(12)));
    assert_eq!(index.height_of(a), Some((215, true)));

    // New revision (the cell grew): back to the estimate until it is laid out again.
    assert!(index.update(a, 2, lines(12)));
    assert_eq!(index.height_of(a), Some((240, false)));
    assert_eq!(index.info(a).map(|info| info.revision), Some(2));
    // A measurement taken for the old revision arrives late: rejected.
    assert!(!index.set_measured(a, 1, KEY, 215));
    assert_eq!(index.height_of(a), Some((240, false)));
    assert!(index.set_measured(a, 2, KEY, 250));
    assert_eq!(index.height_of(a), Some((250, true)));

    // An update for an older revision arrives late: rejected, nothing changes.
    assert!(!index.update(a, 1, lines(1)));
    assert_eq!(index.height_of(a), Some((250, true)));
    index.validate().unwrap();
}

#[test]
fn insert_rejects_duplicates_and_positions_past_the_end() {
    let mut index = HeightIndex::new(1, KEY);
    index.push(bid(1), 1, lines(1)).unwrap();
    assert_eq!(index.push(bid(1), 1, lines(1)), Err(HeightIndexError::DuplicateCell(bid(1))));
    assert_eq!(
        index.insert(2, bid(2), 1, lines(1)),
        Err(HeightIndexError::OutOfBounds { at: 2, len: 1 })
    );
    assert_eq!(index.len(), 1);
    index.insert(0, bid(2), 1, lines(5)).unwrap();
    assert_eq!(index.get(0).map(|info| info.id), Some(bid(2)));
    assert_eq!(index.offset_of(bid(1)), Some(5));
}

#[test]
fn cell_at_skips_cells_of_height_zero() {
    let mut index = HeightIndex::new(10, KEY);
    index.push(bid(1), 1, lines(0)).unwrap();
    index.push(bid(2), 1, lines(1)).unwrap();
    index.push(bid(3), 1, lines(0)).unwrap();
    index.push(bid(4), 1, lines(1)).unwrap();
    assert_eq!(index.cell_at(0).map(|hit| (hit.id, hit.offset_in_cell)), Some((bid(2), 0)));
    assert_eq!(index.cell_at(9).map(|hit| (hit.id, hit.offset_in_cell)), Some((bid(2), 9)));
    assert_eq!(
        index.cell_at(10),
        Some(Hit { index: 3, id: bid(4), offset_in_cell: 0, top: 10, height: 10 })
    );
    assert_eq!(index.cell_at(20), None);
    assert_eq!(index.offset_of(bid(3)), Some(10));
}

#[test]
fn sums_saturate_instead_of_overflowing() {
    let mut index = HeightIndex::with_fanout(u64::MAX, KEY, 4);
    let huge = CellEstimate { rows: u64::MAX, chrome: u64::MAX };
    for n in 0..40 {
        index.push(bid(n), 1, huge).unwrap();
    }
    assert!(index.set_measured(bid(3), 1, KEY, u64::MAX));
    index.validate().unwrap();
    assert_eq!(index.total_height(), u64::MAX);
    assert_eq!(index.height_of(bid(0)), Some((u64::MAX, false)));
    assert_eq!(index.offset_of(bid(0)), Some(0));
    assert_eq!(index.offset_of(bid(39)), Some(u64::MAX));
    assert_eq!(index.cell_at(5).map(|hit| hit.id), Some(bid(0)));
    assert_eq!(index.cell_at(u64::MAX), None);
    for n in 0..40 {
        assert!(index.remove(bid(n)));
    }
    assert_eq!(index.total_height(), 0);
}

#[test]
fn a_zero_row_height_is_raised_to_one() {
    let mut index = HeightIndex::new(0, KEY);
    assert_eq!(index.row_height(), 1);
    index.push(bid(1), 1, lines(3)).unwrap();
    assert_eq!(index.total_height(), 3);
    index.set_layout(0, OTHER_KEY);
    assert_eq!(index.row_height(), 1);
}

// ---- drain and refill (review follow-up 5) -------------------------------------------

/// An index drained to empty, in any order, is as good as new: the tree collapses to one
/// empty leaf, every query answers "nothing", and refilling it (reusing some of the removed
/// IDs) gives the same answers as a fresh `Vec` model, in the same memory.
#[test]
fn drain_to_empty_then_insert_again() {
    const CELLS: u64 = 300;
    let shape = |n: u64| CellEstimate { rows: n % 5, chrome: 1 };

    for fanout in [4usize, 5, 32] {
        for order in ["front", "back", "middle", "alternate"] {
            let context = format!("fanout {fanout}, draining from the {order}");
            let mut index = HeightIndex::with_fanout(2, KEY, fanout);
            let mut filled_bytes = 0;

            for round in 0..3u64 {
                // Fill: a third appended, a third prepended, a third inserted in the middle.
                // Round 0 uses IDs 0..300; later rounds reuse half of them.
                let first_id = round * CELLS / 2;
                let mut model: Vec<(CellId, u64)> = Vec::new();
                for n in 0..CELLS {
                    let id = bid(first_id + n);
                    let at = match n % 3 {
                        0 => model.len(),
                        1 => 0,
                        _ => model.len() / 2,
                    };
                    index.insert(at, id, round + 1, shape(n)).unwrap();
                    model.insert(at, (id, shape(n).height(2)));
                    assert!(index.set_measured(id, round + 1, KEY, shape(n).height(2) + n % 2));
                    model[at].1 += n % 2;
                }
                index.validate().unwrap_or_else(|violation| panic!("{context}: {violation}"));
                assert_eq!(index.len(), model.len(), "{context}");
                let mut top = 0;
                for (position, &(id, height)) in model.iter().enumerate() {
                    assert_eq!(
                        index.info(id).map(|i| (i.index, i.top, i.height)),
                        Some((position, top, height)),
                        "{context}"
                    );
                    if height > 0 {
                        assert_eq!(index.cell_at(top).map(|hit| hit.id), Some(id), "{context}");
                    }
                    top += height;
                }
                assert_eq!(index.total_height(), top, "{context}");
                assert!(index.depth() >= if fanout == 32 { 2 } else { 4 }, "{context}");

                // The arena reuses freed nodes: refilling does not need more memory.
                if round == 0 {
                    filled_bytes = index.memory_bytes();
                } else {
                    let bytes = index.memory_bytes();
                    assert!(
                        bytes <= filled_bytes + filled_bytes / 4,
                        "{context}: {bytes} bytes after refill, {filled_bytes} after the first fill"
                    );
                }

                // Drain to empty, checking the invariants after every removal.
                let mut step = 0usize;
                while !model.is_empty() {
                    let pick = match order {
                        "front" => 0,
                        "back" => model.len() - 1,
                        "middle" => model.len() / 2,
                        _ if step.is_multiple_of(2) => 0,
                        _ => model.len() - 1,
                    };
                    let (id, _) = model.remove(pick);
                    assert!(index.remove(id), "{context}");
                    index.validate().unwrap_or_else(|violation| panic!("{context}: {violation}"));
                    step += 1;
                    if step.is_multiple_of(50) {
                        let total: u64 = model.iter().map(|&(_, height)| height).sum();
                        assert_eq!(index.total_height(), total, "{context}");
                        assert_eq!(
                            index.iter_from(0).map(|b| b.id).collect::<Vec<_>>(),
                            model.iter().map(|&(id, _)| id).collect::<Vec<_>>(),
                            "{context}"
                        );
                    }
                }

                // Empty: one leaf, and every query answers "nothing".
                assert!(index.is_empty(), "{context}");
                assert_eq!(index.len(), 0, "{context}");
                assert_eq!(index.total_height(), 0, "{context}");
                assert_eq!(index.depth(), 1, "{context}");
                assert_eq!(index.cell_at(0), None, "{context}");
                assert_eq!(index.get(0), None, "{context}");
                assert_eq!(index.iter_from(0).next(), None, "{context}");
                assert_eq!(index.offset_of(bid(first_id)), None, "{context}");
                assert!(!index.contains(bid(first_id)), "{context}");
                assert!(!index.remove(bid(first_id)), "{context}");
                assert!(!index.update(bid(first_id), 9, lines(1)), "{context}");
                assert!(!index.set_measured(bid(first_id), 1, KEY, 5), "{context}");
            }

            // And a single cell after the last drain.
            index.push(bid(9_999), 1, lines(4)).unwrap();
            assert_eq!(index.offset_of(bid(9_999)), Some(0), "{context}");
            assert_eq!(index.total_height(), 8, "{context}");
            assert_eq!(index.cell_at(7).map(|hit| hit.id), Some(bid(9_999)), "{context}");
            index.validate().unwrap_or_else(|violation| panic!("{context}: {violation}"));
        }
    }
}

// ---- lazy layout invalidation (brief item 3) -----------------------------------------

#[test]
fn layout_key_change_reverts_to_estimates_without_visiting_any_node() {
    const CELLS: u64 = 100_000;
    let mut index = HeightIndex::new(10, KEY);
    for n in 0..CELLS {
        index.push(bid(n), 1, lines(2)).unwrap();
    }
    // Lay out every cell: each measures 5 units more than its estimate.
    for n in 0..CELLS {
        assert!(index.set_measured(bid(n), 1, KEY, 25));
    }
    assert_eq!(index.total_height(), CELLS * 25);
    assert_eq!(index.offset_of(bid(CELLS - 1)), Some((CELLS - 1) * 25));

    // Setting the current key again is not a change.
    index.reset_node_visits();
    index.set_layout_key(KEY);
    assert_eq!(index.total_height(), CELLS * 25);

    // A new key: no node is visited at call time, yet every height is an estimate again.
    index.set_layout_key(OTHER_KEY);
    assert_eq!(index.node_visits(), 0, "set_layout_key must not walk the tree");
    assert_eq!(index.layout_key(), OTHER_KEY);
    assert_eq!(index.total_height(), CELLS * 20);
    assert_eq!(index.node_visits(), 0, "total_height is O(1)");
    for n in [0, 1, 31, 32, 4_999, 50_000, CELLS - 1] {
        assert_eq!(index.height_of(bid(n)), Some((20, false)));
        assert_eq!(index.offset_of(bid(n)), Some(n * 20));
        assert_eq!(index.cell_at(n * 20 + 19).map(|hit| hit.id), Some(bid(n)));
    }
    index.validate().unwrap();

    // Measurements under the old key are stale; measurements under the new key apply.
    assert!(!index.set_measured(bid(7), 1, KEY, 25));
    assert_eq!(index.height_of(bid(7)), Some((20, false)));
    assert!(index.set_measured(bid(7), 1, OTHER_KEY, 33));
    assert_eq!(index.height_of(bid(7)), Some((33, true)));
    assert_eq!(index.offset_of(bid(8)), Some(7 * 20 + 33));
    assert_eq!(index.offset_of(bid(CELLS - 1)), Some((CELLS - 1) * 20 + 13));
    assert_eq!(index.total_height(), CELLS * 20 + 13);
    index.validate().unwrap();

    // Going back to the first key does not resurrect the old measurements.
    index.set_layout_key(KEY);
    assert_eq!(index.total_height(), CELLS * 20);
    assert_eq!(index.height_of(bid(7)), Some((20, false)));
    index.validate().unwrap();
}

#[test]
fn row_height_change_re_estimates_every_cell_without_visiting_any_node() {
    let mut index = HeightIndex::with_fanout(10, KEY, 4);
    for n in 0..500u64 {
        index.push(bid(n), 1, CellEstimate { rows: n % 7, chrome: 3 }).unwrap();
        assert!(index.set_measured(bid(n), 1, KEY, 1_000));
    }
    assert_eq!(index.total_height(), 500_000);

    index.reset_node_visits();
    index.set_layout(16, OTHER_KEY);
    assert_eq!(index.node_visits(), 0);
    let rows: u64 = (0..500u64).map(|n| n % 7).sum();
    assert_eq!(index.total_height(), rows * 16 + 500 * 3);
    assert_eq!(index.height_of(bid(6)), Some((6 * 16 + 3, false)));
    let before_300: u64 = (0..300u64).map(|n| (n % 7) * 16 + 3).sum();
    assert_eq!(index.offset_of(bid(300)), Some(before_300));
    index.validate().unwrap();
}

// ---- shape and cost on a large index (brief item 7) ----------------------------------

/// Builds an index of `count` cells by appending. Cell `n` has `1 + n % 3` rows.
fn appended(count: u64, row_height: u64) -> HeightIndex {
    let mut index = HeightIndex::new(row_height, KEY);
    for n in 0..count {
        index.push(bid(n), 1, lines(1 + n % 3)).unwrap();
    }
    index
}

#[test]
fn appending_keeps_nodes_mostly_full() {
    let index = appended(10_000, 20);
    index.validate().unwrap();
    // Appending splits unevenly, so leaves stay about 78 % full. An even split would leave
    // them half full and cost about 155 bytes per cell.
    let per_cell = index.memory_bytes() / index.len();
    println!("{per_cell} bytes per cell at 10,000 appended cells");
    assert!(per_cell <= 130, "{per_cell} bytes per cell");
    assert_eq!(index.depth(), 3);
}

/// Brief item 7: on a 1,000,000-cell index the per-frame operations visit O(log n) nodes.
///
/// The concrete bound: the tree is 5 levels deep, and no point operation touches more than
/// 6 node accesses per level (30 in total), wherever in the document it lands.
#[test]
fn point_operations_visit_logarithmically_many_nodes_at_one_million_cells() {
    const CELLS: u64 = 1_000_000;
    const BOUND: u64 = 30;
    let mut index = appended(CELLS, 20);
    assert_eq!(index.len(), 1_000_000);
    assert_eq!(index.depth(), 5);

    let total = index.total_height();
    let picks = [0, 1, 24, 25, 12_345, 499_999, 500_000, 777_777, CELLS - 2, CELLS - 1];
    // Worst case seen per operation, in the order of `names` below.
    let mut worst = [0u64; 6];
    fn record(worst: &mut u64, index: &HeightIndex) {
        *worst = (*worst).max(index.node_visits());
        index.reset_node_visits();
    }

    for (step, &n) in picks.iter().enumerate() {
        let id = bid(n);
        index.reset_node_visits();

        let offset = index.offset_of(id).unwrap();
        record(&mut worst[0], &index);

        assert_eq!(index.cell_at(offset).map(|hit| hit.id), Some(id));
        record(&mut worst[1], &index);
        // An offset unrelated to the picked cell, spread over the document.
        assert!(index.cell_at(total / picks.len() as u64 * step as u64).is_some());
        record(&mut worst[1], &index);

        assert!(index.set_measured(id, 1, KEY, 1_000 + n));
        record(&mut worst[2], &index);

        assert!(index.update(id, 2, lines(50)));
        record(&mut worst[3], &index);

        assert_eq!(index.get(n as usize).map(|info| info.id), Some(id));
        record(&mut worst[4], &index);

        assert_eq!(index.height_of(id), Some((1_000, false)));
        record(&mut worst[5], &index);
    }

    let names = ["offset_of", "cell_at", "set_measured", "update", "get", "height_of"];
    for (name, visits) in names.iter().zip(worst) {
        println!("{name}: at most {visits} node visits on {CELLS} cells");
        assert!(visits <= BOUND, "{name} visited {visits} nodes (bound {BOUND})");
    }
    assert!(worst[5] <= 1, "height_of reads one leaf");
    index.validate().unwrap();
}

#[test]
fn iteration_visits_one_node_per_cell_plus_a_logarithmic_start() {
    let index = appended(1_000_000, 20);
    for start in [0usize, 24, 499_990, 999_000] {
        index.reset_node_visits();
        let cells: Vec<_> = index.iter_from(start).take(200).collect();
        assert_eq!(cells.len(), 200);
        assert_eq!(cells[0].index, start);
        assert_eq!(cells[199].id, bid(start as u64 + 199));
        let visits = index.node_visits();
        // 200 cells span 8 or 9 leaves; moving to the next leaf costs a few accesses.
        assert!(visits <= 5 + 200 + 60, "iterating 200 cells visited {visits} nodes");
    }
}

#[test]
fn inserts_and_removes_in_the_middle_of_a_large_index_stay_logarithmic() {
    let mut index = appended(200_000, 20);
    let depth = index.depth() as u64;
    let mut worst_insert = 0;
    let mut worst_remove = 0;
    for n in 0..2_000u64 {
        index.reset_node_visits();
        index.insert(100_000, bid(1_000_000 + n), 1, lines(2)).unwrap();
        worst_insert = worst_insert.max(index.node_visits());
    }
    for n in 0..2_000u64 {
        index.reset_node_visits();
        assert!(index.remove(bid(50_000 + n * 7)));
        worst_remove = worst_remove.max(index.node_visits());
    }
    index.validate().unwrap();
    assert_eq!(index.len(), 200_000);
    // A split or merge makes at most two accesses per moved item, and moves at most half a
    // node: at most `fanout + 1` extra accesses per level on top of the constant cost.
    let bound = depth * (10 + 33);
    assert!(worst_insert <= bound, "insert visited {worst_insert} nodes (bound {bound})");
    assert!(worst_remove <= bound, "remove visited {worst_remove} nodes (bound {bound})");
}

#[test]
fn an_output_estimate_adds_the_rows_the_longest_line_needs() {
    assert_eq!(CellEstimate::for_output(0, 500, 80, 7), CellEstimate { rows: 0, chrome: 7 });
    assert_eq!(CellEstimate::for_output(10, 80, 80, 0), CellEstimate { rows: 10, chrome: 0 });
    assert_eq!(CellEstimate::for_output(10, 81, 80, 0), CellEstimate { rows: 11, chrome: 0 });
    assert_eq!(CellEstimate::for_output(10, 240, 80, 0), CellEstimate { rows: 12, chrome: 0 });
    assert_eq!(CellEstimate::for_output(3, 5, 0, 0), CellEstimate { rows: 3 + 4, chrome: 0 });
    assert_eq!(CellEstimate::for_output(u64::MAX, u64::MAX, 1, 0).rows, u64::MAX);
}
