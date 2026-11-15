//! Tests for layout trees: canonical-form invariants under every operation, and bounded
//! undo/redo (spec §3.9; §15.1 "Domain: layout invariants", "Property-based: layout tree
//! normalization and undo/redo").

use proptest::prelude::*;

use super::*;
use crate::ids::SurfaceId;

const BOUNDS: Rect = Rect { x: 0.0, y: 0.0, w: 1200.0, h: 800.0 };

fn pane() -> Pane {
    Pane::new(SurfaceId::new())
}

fn ids(layout: &LayoutNode) -> Vec<PaneId> {
    layout.panes().iter().map(|p| p.id).collect()
}

fn weights(layout: &LayoutNode) -> Vec<f32> {
    match layout {
        LayoutNode::Split { children, .. } => children.iter().map(|(w, _)| *w).collect(),
        LayoutNode::Leaf(_) => Vec::new(),
    }
}

fn axis(layout: &LayoutNode) -> Option<Axis> {
    match layout {
        LayoutNode::Split { axis, .. } => Some(*axis),
        LayoutNode::Leaf(_) => None,
    }
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-3
}

#[test]
fn single_pane_layout_is_valid_and_fills_the_bounds() {
    let p = pane();
    let layout = LayoutNode::single(p.clone());
    layout.validate().unwrap();
    assert_eq!(layout.pane_count(), 1);
    assert_eq!(layout.rects(BOUNDS), vec![(p.id, BOUNDS)]);
}

#[test]
fn split_right_puts_the_new_pane_after_the_target_with_equal_shares() {
    let (a, b) = (pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.validate().unwrap();
    assert_eq!(axis(&layout), Some(Axis::Horizontal));
    assert_eq!(ids(&layout), vec![a.id, b.id]);
    assert_eq!(weights(&layout), vec![0.5, 0.5]);
}

#[test]
fn split_left_and_top_put_the_new_pane_first() {
    let (a, b, c) = (pane(), pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Left, b.clone()).unwrap();
    assert_eq!(ids(&layout), vec![b.id, a.id]);
    layout.split(a.id, Edge::Top, c.clone()).unwrap();
    layout.validate().unwrap();
    assert_eq!(ids(&layout), vec![b.id, c.id, a.id]);
}

#[test]
fn splitting_along_the_parent_axis_flattens_instead_of_nesting() {
    let (a, b, c) = (pane(), pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.split(b.id, Edge::Right, c.clone()).unwrap();
    layout.validate().unwrap();
    // One horizontal split with three children; the half that b had was halved again.
    let w = weights(&layout);
    assert_eq!(ids(&layout), vec![a.id, b.id, c.id]);
    assert!(approx(w[0], 0.5) && approx(w[1], 0.25) && approx(w[2], 0.25), "{w:?}");
}

#[test]
fn split_rejects_unknown_targets_and_duplicate_panes() {
    let (a, b) = (pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    assert_eq!(layout.split(b.id, Edge::Right, pane()), Err(LayoutError::PaneNotFound(b.id)));
    assert_eq!(layout.split(a.id, Edge::Right, a.clone()), Err(LayoutError::DuplicatePane(a.id)));
    assert_eq!(layout, LayoutNode::single(a));
}

#[test]
fn the_same_surface_may_appear_in_several_panes() {
    // Spec §3.2: a surface MAY appear in several panes and views at once.
    let surface = SurfaceId::new();
    let (a, b) = (Pane::new(surface), Pane::new(surface));
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Bottom, b).unwrap();
    layout.validate().unwrap();
    assert!(layout.contains_surface(surface));
}

#[test]
fn removing_a_pane_gives_its_space_to_the_siblings() {
    let (a, b, c) = (pane(), pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.split(b.id, Edge::Right, c.clone()).unwrap();
    let removed = layout.remove(a.id).unwrap();
    assert_eq!(removed.id, a.id);
    layout.validate().unwrap();
    assert_eq!(ids(&layout), vec![b.id, c.id]);
    assert_eq!(weights(&layout), vec![0.5, 0.5]);
}

#[test]
fn removing_down_to_one_pane_collapses_the_split() {
    let (a, b) = (pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Bottom, b.clone()).unwrap();
    layout.remove(a.id).unwrap();
    assert_eq!(layout, LayoutNode::single(b));
}

#[test]
fn removing_collapses_and_flattens_into_the_grandparent() {
    // [a | (b / c)] -> remove b -> [a | c]; then [a | (c / d)] with a removed -> (c / d).
    let (a, b, c, d) = (pane(), pane(), pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.split(b.id, Edge::Bottom, c.clone()).unwrap();
    layout.remove(b.id).unwrap();
    layout.validate().unwrap();
    assert_eq!(axis(&layout), Some(Axis::Horizontal));
    assert_eq!(ids(&layout), vec![a.id, c.id]);

    layout.split(c.id, Edge::Bottom, d.clone()).unwrap();
    layout.remove(a.id).unwrap();
    layout.validate().unwrap();
    assert_eq!(axis(&layout), Some(Axis::Vertical));
    assert_eq!(ids(&layout), vec![c.id, d.id]);
}

#[test]
fn the_last_pane_cannot_be_removed() {
    let a = pane();
    let mut layout = LayoutNode::single(a.clone());
    assert_eq!(layout.remove(a.id), Err(LayoutError::LastPane));
    assert_eq!(layout, LayoutNode::single(a));
}

#[test]
fn removing_an_unknown_pane_changes_nothing() {
    let (a, b) = (pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b).unwrap();
    let before = layout.clone();
    let stranger = PaneId::new();
    assert_eq!(layout.remove(stranger), Err(LayoutError::PaneNotFound(stranger)));
    assert_eq!(layout, before);
}

#[test]
fn swap_exchanges_positions_and_keeps_shares() {
    let (a, b, c) = (pane(), pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.split(b.id, Edge::Bottom, c.clone()).unwrap();
    let rects_before = layout.rects(BOUNDS);
    layout.swap(a.id, c.id).unwrap();
    layout.validate().unwrap();
    assert_eq!(ids(&layout), vec![c.id, b.id, a.id]);
    let rects_after = layout.rects(BOUNDS);
    assert_eq!(rects_after[0].1, rects_before[0].1);
    assert_eq!(rects_after[2].1, rects_before[2].1);
    // The panes carried their surfaces with them.
    assert_eq!(layout.pane(a.id).unwrap().surface, a.surface);
    assert_eq!(layout.pane(c.id).unwrap().surface, c.surface);
}

#[test]
fn move_pane_redocks_and_is_atomic_on_error() {
    let (a, b, c) = (pane(), pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.split(b.id, Edge::Right, c.clone()).unwrap();
    layout.move_pane(c.id, a.id, Edge::Top).unwrap();
    layout.validate().unwrap();
    assert_eq!(ids(&layout), vec![c.id, a.id, b.id]);

    let before = layout.clone();
    let stranger = PaneId::new();
    assert_eq!(
        layout.move_pane(a.id, stranger, Edge::Left),
        Err(LayoutError::PaneNotFound(stranger))
    );
    assert_eq!(
        layout.move_pane(stranger, a.id, Edge::Left),
        Err(LayoutError::PaneNotFound(stranger))
    );
    assert_eq!(layout, before);
}

#[test]
fn set_weights_normalizes_and_validates() {
    let (a, b) = (pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b).unwrap();
    layout.set_weights(&[], &[3.0, 1.0]).unwrap();
    layout.validate().unwrap();
    assert_eq!(weights(&layout), vec![0.75, 0.25]);

    assert_eq!(layout.set_weights(&[], &[1.0]), Err(LayoutError::InvalidWeights));
    assert_eq!(layout.set_weights(&[], &[1.0, 0.0]), Err(LayoutError::InvalidWeights));
    assert_eq!(layout.set_weights(&[], &[1.0, f32::NAN]), Err(LayoutError::InvalidWeights));
    assert_eq!(layout.set_weights(&[0], &[1.0, 1.0]), Err(LayoutError::SplitNotFound));
    assert_eq!(layout.set_weights(&[7], &[1.0, 1.0]), Err(LayoutError::SplitNotFound));
    assert_eq!(weights(&layout), vec![0.75, 0.25]);
}

#[test]
fn rects_follow_axes_and_weights() {
    let (a, b, c) = (pane(), pane(), pane());
    let mut layout = LayoutNode::single(a.clone());
    layout.split(a.id, Edge::Right, b.clone()).unwrap();
    layout.split(b.id, Edge::Bottom, c.clone()).unwrap();
    let rects = layout.rects(BOUNDS);
    assert_eq!(rects[0], (a.id, Rect { x: 0.0, y: 0.0, w: 600.0, h: 800.0 }));
    assert_eq!(rects[1], (b.id, Rect { x: 600.0, y: 0.0, w: 600.0, h: 400.0 }));
    assert_eq!(rects[2], (c.id, Rect { x: 600.0, y: 400.0, w: 600.0, h: 400.0 }));
}

#[test]
fn pane_state_is_editable_in_place() {
    let a = pane();
    let mut layout = LayoutNode::single(a.clone());
    let other = SurfaceId::new();
    let slot = layout.pane_mut(a.id).unwrap();
    slot.follow = false;
    // Spec §3.9 "replace": only the reference changes; the former surface stays intact.
    slot.surface = other;
    assert!(!layout.pane(a.id).unwrap().follow);
    assert!(layout.contains_surface(other));
    assert!(!layout.contains_surface(a.surface));
}

#[test]
fn a_layout_is_bounded_in_panes_and_depth() {
    // A view fits one frame and decodes within protobuf's nesting limit (spec §7.2).
    let first = pane();
    let mut deep = LayoutNode::single(first.clone());
    let mut target = first.id;
    let mut edges = [Edge::Right, Edge::Bottom].into_iter().cycle();
    let mut depth = 0;
    while deep.validate().is_ok() {
        let next = pane();
        deep.split(target, edges.next().unwrap(), next.clone()).unwrap();
        target = next.id;
        depth += 1;
    }
    assert_eq!(depth, MAX_LAYOUT_DEPTH + 1, "alternating splits nest one level each");
    assert_eq!(deep.validate(), Err(LayoutError::Invalid("splits nested too deeply")));

    let share = 1.0 / MAX_PANES_PER_VIEW as f32;
    let row = (0..MAX_PANES_PER_VIEW).map(|_| (share, LayoutNode::single(pane()))).collect();
    let mut wide = LayoutNode::Split { axis: Axis::Horizontal, children: row };
    assert_eq!(wide.validate(), Ok(()));
    let target = wide.panes()[0].id;
    wide.split(target, Edge::Right, pane()).unwrap();
    assert_eq!(wide.validate(), Err(LayoutError::Invalid("too many panes")));
}

#[test]
fn undo_and_redo_walk_back_and_forth_and_a_new_change_drops_redo() {
    let (a, b, c) = (pane(), pane(), pane());
    let mut history = LayoutHistory::new(UNDO_STEPS);
    let mut layout = Some(LayoutNode::single(a.clone()));
    let first = layout.clone();

    history.record(layout.clone());
    layout.as_mut().unwrap().split(a.id, Edge::Right, b.clone()).unwrap();
    let second = layout.clone();

    let undone = history.undo(layout.clone()).unwrap();
    assert_eq!(undone, first);
    let redone = history.redo(undone).unwrap();
    assert_eq!(redone, second);

    history.undo(redone.clone()).unwrap();
    history.record(first.clone());
    assert_eq!(history.redo(first.clone()), None, "a new change drops the redo steps");
    assert_eq!(history.undo(Some(LayoutNode::single(c))), Some(first));
    assert_eq!(history.undo(None), None);
}

#[test]
fn undo_keeps_at_most_its_capacity() {
    let mut history = LayoutHistory::new(3);
    let layouts: Vec<_> = (0..5).map(|_| Some(LayoutNode::single(pane()))).collect();
    for layout in &layouts {
        history.record(layout.clone());
    }
    let mut current = None;
    let mut undone = Vec::new();
    while let Some(previous) = history.undo(current.clone()) {
        undone.push(previous.clone());
        current = previous;
    }
    assert_eq!(undone, vec![layouts[4].clone(), layouts[3].clone(), layouts[2].clone()]);
}

#[test]
fn canonicalize_repairs_trees_loaded_from_storage() {
    let (a, b, c) = (pane(), pane(), pane());
    let lone = LayoutNode::Split {
        axis: Axis::Vertical,
        children: vec![(9.0, LayoutNode::Leaf(c.clone()))],
    };
    let nested = LayoutNode::Split {
        axis: Axis::Horizontal,
        children: vec![(1.0, LayoutNode::Leaf(b.clone())), (1.0, lone)],
    };
    let messy = LayoutNode::Split {
        axis: Axis::Horizontal,
        children: vec![
            (f32::NAN, LayoutNode::Leaf(a.clone())),
            (0.0, LayoutNode::Split { axis: Axis::Vertical, children: Vec::new() }),
            (2.0, nested),
        ],
    };
    assert!(messy.validate().is_err());
    let fixed = messy.canonicalize().unwrap();
    fixed.validate().unwrap();
    assert_eq!(ids(&fixed), vec![a.id, b.id, c.id]);
}

#[test]
fn canonicalize_of_a_paneless_tree_is_none() {
    let empty = LayoutNode::Split {
        axis: Axis::Vertical,
        children: vec![(1.0, LayoutNode::Split { axis: Axis::Horizontal, children: Vec::new() })],
    };
    assert_eq!(empty.canonicalize(), None);
}

#[test]
fn validate_reports_duplicate_pane_ids() {
    let a = pane();
    let dup = LayoutNode::Split {
        axis: Axis::Horizontal,
        children: vec![(0.5, LayoutNode::Leaf(a.clone())), (0.5, LayoutNode::Leaf(a))],
    };
    assert_eq!(dup.validate(), Err(LayoutError::Invalid("duplicate pane id")));
}

#[derive(Debug, Clone)]
enum Op {
    Split(usize, Edge),
    Remove(usize),
    Swap(usize, usize),
    Move(usize, usize, Edge),
    Weights(Vec<f32>),
}

fn any_edge() -> impl Strategy<Value = Edge> {
    prop_oneof![Just(Edge::Left), Just(Edge::Right), Just(Edge::Top), Just(Edge::Bottom)]
}

fn any_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (any::<usize>(), any_edge()).prop_map(|(i, e)| Op::Split(i, e)),
        2 => any::<usize>().prop_map(Op::Remove),
        1 => (any::<usize>(), any::<usize>()).prop_map(|(a, b)| Op::Swap(a, b)),
        2 => (any::<usize>(), any::<usize>(), any_edge()).prop_map(|(a, b, e)| Op::Move(a, b, e)),
        1 => proptest::collection::vec(0.05f32..10.0, 2..6).prop_map(Op::Weights),
    ]
}

proptest! {
    /// Spec §15.1: layout tree normalization. Whatever sequence of docking operations runs,
    /// the tree stays canonical, panes are neither lost nor duplicated, and the pane
    /// rectangles tile the view exactly.
    #[test]
    fn every_operation_preserves_the_canonical_form(
        ops in proptest::collection::vec(any_op(), 1..60),
    ) {
        let first = pane();
        let mut layout = LayoutNode::single(first.clone());
        let mut expected: Vec<PaneId> = vec![first.id];

        for op in ops {
            let current = ids(&layout);
            let pick = |i: usize| current[i % current.len()];
            match op {
                Op::Split(i, edge) => {
                    let new = pane();
                    expected.push(new.id);
                    layout.split(pick(i), edge, new).unwrap();
                }
                Op::Remove(i) => {
                    let id = pick(i);
                    match layout.remove(id) {
                        Ok(removed) => {
                            prop_assert_eq!(removed.id, id);
                            expected.retain(|p| *p != id);
                        }
                        Err(e) => {
                            prop_assert_eq!(e, LayoutError::LastPane);
                            prop_assert_eq!(current.len(), 1);
                        }
                    }
                }
                Op::Swap(a, b) => layout.swap(pick(a), pick(b)).unwrap(),
                Op::Move(a, b, edge) => layout.move_pane(pick(a), pick(b), edge).unwrap(),
                Op::Weights(w) => {
                    // Applies only when the root is a split with a matching child count.
                    let _ = layout.set_weights(&[], &w);
                }
            }

            prop_assert_eq!(layout.validate(), Ok(()));
            let mut now = ids(&layout);
            now.sort();
            let mut want = expected.clone();
            want.sort();
            prop_assert_eq!(now, want);

            let rects = layout.rects(BOUNDS);
            let total = BOUNDS.w * BOUNDS.h;
            let area: f32 = rects.iter().map(|(_, r)| r.w * r.h).sum();
            prop_assert!((area - total).abs() < total * 1e-3, "area {}", area);
            for (_, r) in &rects {
                prop_assert!(r.w > 0.0 && r.h > 0.0);
                prop_assert!(r.x >= -0.5 && r.y >= -0.5);
                prop_assert!(r.x + r.w <= BOUNDS.w + 0.5 && r.y + r.h <= BOUNDS.h + 0.5);
            }
        }
    }

    /// Canonicalization is idempotent and keeps the panes of an already canonical tree.
    #[test]
    fn canonicalize_is_idempotent(ops in proptest::collection::vec(any_op(), 1..30)) {
        let mut layout = LayoutNode::single(pane());
        for op in ops {
            let current = ids(&layout);
            if let Op::Split(i, edge) = op {
                layout.split(current[i % current.len()], edge, pane()).unwrap();
            }
        }
        let once = layout.clone().canonicalize().unwrap();
        let twice = once.clone().canonicalize().unwrap();
        prop_assert_eq!(once.validate(), Ok(()));
        prop_assert_eq!(twice.validate(), Ok(()));
        prop_assert_eq!(ids(&once), ids(&layout));
        // Same shape and the same geometry (weights may differ by float rounding only).
        let (r1, r2) = (once.rects(BOUNDS), twice.rects(BOUNDS));
        prop_assert_eq!(r1.len(), r2.len());
        for ((id1, a), (id2, b)) in r1.iter().zip(&r2) {
            prop_assert_eq!(id1, id2);
            prop_assert!(approx(a.x, b.x) && approx(a.y, b.y) && approx(a.w, b.w) && approx(a.h, b.h));
        }
    }
}
