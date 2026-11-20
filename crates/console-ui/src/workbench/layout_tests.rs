//! Layout operations and geometry without a window (spec §3.9).

use console_domain::ids::SurfaceId;

use super::*;

fn pane() -> Pane {
    Pane::new(SurfaceId::new())
}

/// `a | b`, side by side, halves.
fn side_by_side() -> (LayoutNode, PaneId, PaneId) {
    let (a, b) = (pane(), pane());
    let (a_id, b_id) = (a.id, b.id);
    let mut layout = LayoutNode::single(a);
    layout.split(a_id, Edge::Right, b).unwrap();
    (layout, a_id, b_id)
}

/// `a | (b / c)`: a on the left, b above c on the right.
fn three() -> (LayoutNode, PaneId, PaneId, PaneId) {
    let (mut layout, a, b) = side_by_side();
    let c = pane();
    let c_id = c.id;
    layout.split(b, Edge::Bottom, c).unwrap();
    (layout, a, b, c_id)
}

fn weights(node: &LayoutNode) -> Vec<f32> {
    match node {
        LayoutNode::Split { children, .. } => children.iter().map(|(w, _)| *w).collect(),
        LayoutNode::Leaf(_) => Vec::new(),
    }
}

#[track_caller]
fn assert_weights(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len(), "{actual:?} vs {expected:?}");
    for (a, e) in actual.iter().zip(expected) {
        assert!((a - e).abs() < 1e-3, "{actual:?} vs {expected:?}");
    }
}

#[test]
fn operations_change_the_layout_and_keep_it_canonical() {
    let (layout, a, b) = side_by_side();
    let c = pane();
    let split = LayoutOp::Split { target: b, edge: Edge::Bottom, pane: c.clone() };
    let after = apply(Some(layout.clone()), &split).unwrap().unwrap();
    after.validate().unwrap();
    assert_eq!(after.pane_count(), 3);

    // Removing a pane gives its room back; removing the last leaves the view empty.
    let removed = apply(Some(after.clone()), &LayoutOp::Remove { pane: c.id }).unwrap().unwrap();
    assert_eq!(removed, layout);
    let single = LayoutNode::single(pane());
    let only = first_pane(&single).unwrap();
    assert_eq!(apply(Some(single), &LayoutOp::Remove { pane: only }).unwrap(), None);

    // Swapping trades the places of two panes.
    let swapped = apply(Some(layout.clone()), &LayoutOp::Swap { a, b }).unwrap().unwrap();
    assert_eq!(swapped.panes().iter().map(|p| p.id).collect::<Vec<_>>(), [b, a]);

    // Restore is the whole layout, as it was.
    assert_eq!(apply(Some(after), &LayoutOp::Restore(Some(layout.clone()))).unwrap(), Some(layout));
    assert_eq!(apply(None, &LayoutOp::Restore(None)).unwrap(), None);
}

#[test]
fn an_operation_names_panes_so_it_survives_another_clients_change() {
    let (layout, a, b) = side_by_side();
    // The user drags the divider: the split is named by the first panes of its children.
    let op = LayoutOp::SetWeights { children: vec![a, b], weights: vec![0.7, 0.3] };
    let resized = apply(Some(layout.clone()), &op).unwrap().unwrap();
    assert_weights(&weights(&resized), &[0.7, 0.3]);

    // Meanwhile another client split `b`: the same split still starts with `a` and `b`, so the
    // operation applies to the refreshed layout.
    let mut refreshed = layout;
    refreshed.split(b, Edge::Bottom, pane()).unwrap();
    let resized = apply(Some(refreshed.clone()), &op).unwrap().unwrap();
    assert_weights(&weights(&resized), &[0.7, 0.3]);

    // A split that is gone: the operation does not apply.
    let gone = LayoutOp::SetWeights { children: vec![b, a], weights: vec![0.5, 0.5] };
    assert_eq!(apply(Some(refreshed), &gone), Err(LayoutError::SplitNotFound));
    // A pane that is gone.
    let missing = LayoutOp::Remove { pane: pane().id };
    assert!(apply(Some(LayoutNode::single(pane())), &missing).is_err());
}

#[test]
fn focus_moves_to_the_neighbour_in_each_direction() {
    let (layout, a, b, c) = three();
    assert_eq!(neighbour(&layout, a, Direction::Right), Some(b), "the nearer, upper one first");
    assert_eq!(neighbour(&layout, b, Direction::Left), Some(a));
    assert_eq!(neighbour(&layout, c, Direction::Left), Some(a));
    assert_eq!(neighbour(&layout, b, Direction::Down), Some(c));
    assert_eq!(neighbour(&layout, c, Direction::Up), Some(b));
    assert_eq!(neighbour(&layout, a, Direction::Left), None, "nothing beyond the edge");
    assert_eq!(neighbour(&layout, a, Direction::Up), None);
    assert_eq!(neighbour(&layout, c, Direction::Right), None);
}

#[test]
fn a_keyboard_resize_moves_the_divider_on_the_panes_side() {
    let (layout, a, b) = side_by_side();
    let area = (1000., 600.);
    let min = (100., 80.);
    // `a` grows to the right, `b` shrinks from the left: both move the one divider right.
    for pane in [a, b] {
        let Some(LayoutOp::SetWeights { children, weights }) =
            resize(&layout, pane, Direction::Right, area, min)
        else {
            panic!("the divider moves")
        };
        assert_eq!(children, [a, b]);
        assert_weights(&weights, &[0.55, 0.45]);
    }
    let Some(LayoutOp::SetWeights { weights, .. }) = resize(&layout, a, Direction::Left, area, min)
    else {
        panic!("the divider moves")
    };
    assert_weights(&weights, &[0.45, 0.55]);
    // No vertical split: up and down move nothing.
    assert_eq!(resize(&layout, a, Direction::Down, area, min), None);
}

#[test]
fn a_resize_never_makes_a_pane_smaller_than_its_minimum() {
    let (mut layout, a, b) = side_by_side();
    // 1000 px wide, a pane needs 450: `a` may take at most 550.
    let (area, min) = ((1000., 600.), (450., 80.));
    let mut steps = 0;
    while let Some(op) = resize(&layout, a, Direction::Right, area, min) {
        layout = apply(Some(layout), &op).unwrap().unwrap();
        steps += 1;
        assert!(steps < 100, "the resize ends");
    }
    assert_weights(&weights(&layout), &[0.55, 0.45]);
    // A view too small for both minima moves nothing.
    assert_eq!(resize(&layout, b, Direction::Left, (800., 600.), min), None);
}

#[test]
fn a_stacked_branch_needs_the_largest_minimum_of_its_panes() {
    let (layout, a, _b, c) = three();
    let LayoutNode::Split { children, .. } = &layout else { panic!("a split") };
    assert_eq!(min_extent(&layout, Axis::Horizontal, 100.), 200.);
    assert_eq!(min_extent(&children[1].1, Axis::Horizontal, 100.), 100.);
    assert_eq!(min_extent(&children[1].1, Axis::Vertical, 80.), 160.);
    // `c` resizes the vertical split it is in; `a` the horizontal one.
    let Some(LayoutOp::SetWeights { children: named, .. }) =
        resize(&layout, c, Direction::Up, (1000., 600.), (100., 80.))
    else {
        panic!("the divider moves")
    };
    assert_eq!(named.len(), 2);
    assert_ne!(named[0], a);
}

#[test]
fn dragging_a_divider_follows_the_pointer_within_the_minima() {
    let (layout, _a, _b) = side_by_side();
    assert_weights(&drag_weights(&layout, 0, 300., 1000., 100.).unwrap(), &[0.3, 0.7]);
    assert_weights(&drag_weights(&layout, 0, 50., 1000., 100.).unwrap(), &[0.1, 0.9]);
    assert_weights(&drag_weights(&layout, 0, 990., 1000., 100.).unwrap(), &[0.9, 0.1]);
    assert_eq!(drag_weights(&layout, 1, 500., 1000., 100.), None, "no divider after the last");
}

#[test]
fn a_pane_is_split_only_when_both_halves_keep_their_minimum() {
    let (layout, a, _b) = side_by_side();
    // Each half is 500 px wide and 600 px high.
    assert!(can_split(&layout, a, Edge::Right, (1000., 600.), (250., 80.)));
    assert!(!can_split(&layout, a, Edge::Right, (1000., 600.), (260., 80.)));
    assert!(can_split(&layout, a, Edge::Bottom, (1000., 600.), (260., 300.)));
    assert!(!can_split(&layout, a, Edge::Bottom, (1000., 600.), (260., 301.)));
    assert!(!can_split(&layout, pane().id, Edge::Right, (1000., 600.), (1., 1.)));
}
