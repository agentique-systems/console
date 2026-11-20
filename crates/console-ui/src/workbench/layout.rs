//! Layout operations of a view as the window makes them (spec §3.9), without a window.
//!
//! A [`LayoutOp`] says what the user did in terms that survive a refresh: the panes it is about,
//! not positions in a tree. Applying it to a layout gives the next layout, in canonical form
//! (`console_domain::workspace::layout`). When the daemon refuses a layout transaction for a
//! stale revision, the window lists the view again and applies the same operations to the
//! layout it got (spec §3.9 "retried once by the client after refresh").
//!
//! The geometry helpers work on the layout's own coordinates: the view is the unit square
//! ([`unit_rects`]), and sizes in pixels are only needed to keep panes at their minimum size
//! (spec §3.9: 20 columns × 4 rows).

use console_domain::ids::PaneId;
use console_domain::workspace::{Axis, Edge, LayoutError, LayoutNode, Pane, Rect};

/// How far one keyboard resize moves a divider, as a share of its split *(tunable)*.
pub const RESIZE_STEP: f32 = 0.05;

/// A direction on the screen, for focus movement, swapping, and resizing by keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Towards the left edge.
    Left,
    /// Towards the right edge.
    Right,
    /// Towards the top edge.
    Up,
    /// Towards the bottom edge.
    Down,
}

impl Direction {
    /// The split axis along which this direction runs.
    #[must_use]
    pub fn axis(self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Up | Self::Down => Axis::Vertical,
        }
    }

    /// True for the directions towards the end of a split (right, down).
    #[must_use]
    pub fn forward(self) -> bool {
        matches!(self, Self::Right | Self::Down)
    }
}

/// One change of a view's layout, as the user made it (spec §3.9).
#[derive(Debug, Clone, PartialEq)]
pub enum LayoutOp {
    /// Dock `pane` at `edge` of `target` ("split").
    Split {
        /// The pane that is split.
        target: PaneId,
        /// Where the new pane goes.
        edge: Edge,
        /// The new pane.
        pane: Pane,
    },
    /// Remove a pane ("close pane"); the last pane leaves the view empty.
    Remove {
        /// The pane.
        pane: PaneId,
    },
    /// Swap two panes ("swap", "move a surface to another pane").
    Swap {
        /// One pane.
        a: PaneId,
        /// The other.
        b: PaneId,
    },
    /// New weights for the split whose children start with these panes ("resize").
    SetWeights {
        /// The first pane of each child of the split, in order: names the split.
        children: Vec<PaneId>,
        /// The new weights, one per child.
        weights: Vec<f32>,
    },
    /// The whole layout, as it was before ("undo", "redo").
    Restore(Option<LayoutNode>),
}

/// Applies `op` to `layout`.
///
/// # Errors
///
/// When the operation does not fit the layout (a pane or split it names is gone); the layout is
/// then dropped by the caller, which keeps its own copy.
pub fn apply(layout: Option<LayoutNode>, op: &LayoutOp) -> Result<Option<LayoutNode>, LayoutError> {
    match op {
        LayoutOp::Restore(layout) => Ok(layout.clone()),
        LayoutOp::Split { target, edge, pane } => {
            let mut node = layout.ok_or(LayoutError::PaneNotFound(*target))?;
            node.split(*target, *edge, pane.clone())?;
            Ok(Some(node))
        }
        LayoutOp::Remove { pane } => {
            let mut node = layout.ok_or(LayoutError::PaneNotFound(*pane))?;
            match node.remove(*pane) {
                Ok(_) => Ok(Some(node)),
                Err(LayoutError::LastPane) => Ok(None),
                Err(error) => Err(error),
            }
        }
        LayoutOp::Swap { a, b } => {
            let mut node = layout.ok_or(LayoutError::PaneNotFound(*a))?;
            node.swap(*a, *b)?;
            Ok(Some(node))
        }
        LayoutOp::SetWeights { children, weights } => {
            let mut node = layout.ok_or(LayoutError::SplitNotFound)?;
            let path = split_path(&node, children).ok_or(LayoutError::SplitNotFound)?;
            node.set_weights(&path, weights)?;
            Ok(Some(node))
        }
    }
}

/// The first pane of `node`, in visual order; `None` only for a split without children, which
/// the canonical form does not have.
#[must_use]
pub fn first_pane(node: &LayoutNode) -> Option<PaneId> {
    match node {
        LayoutNode::Leaf(pane) => Some(pane.id),
        LayoutNode::Split { children, .. } => children.first().and_then(|(_, c)| first_pane(c)),
    }
}

/// The first pane of each child of a split: what names the split in [`LayoutOp::SetWeights`].
#[must_use]
pub fn split_name(children: &[(f32, LayoutNode)]) -> Vec<PaneId> {
    children.iter().filter_map(|(_, child)| first_pane(child)).collect()
}

/// The path (child indexes from the root) of the split whose children start with `children`.
#[must_use]
pub fn split_path(node: &LayoutNode, children: &[PaneId]) -> Option<Vec<usize>> {
    let LayoutNode::Split { children: kids, .. } = node else { return None };
    if kids.len() == children.len() && split_name(kids) == children {
        return Some(Vec::new());
    }
    kids.iter().enumerate().find_map(|(index, (_, child))| {
        split_path(child, children).map(|mut path| {
            path.insert(0, index);
            path
        })
    })
}

/// The node at `path`.
#[must_use]
pub fn node_at<'a>(node: &'a LayoutNode, path: &[usize]) -> Option<&'a LayoutNode> {
    let mut node = node;
    for &index in path {
        let LayoutNode::Split { children, .. } = node else { return None };
        node = &children.get(index)?.1;
    }
    Some(node)
}

/// The rectangle of every pane when the layout fills the unit square, in visual order.
#[must_use]
pub fn unit_rects(layout: &LayoutNode) -> Vec<(PaneId, Rect)> {
    layout.rects(Rect { x: 0., y: 0., w: 1., h: 1. })
}

/// The rectangle of the node at `path` when the layout fills `bounds`.
#[must_use]
pub fn rect_at(node: &LayoutNode, path: &[usize], bounds: Rect) -> Option<Rect> {
    let mut node = node;
    let mut rect = bounds;
    for &index in path {
        let LayoutNode::Split { axis, children } = node else { return None };
        let before: f32 = children.iter().take(index).map(|(weight, _)| *weight).sum();
        let (weight, child) = children.get(index)?;
        rect = match axis {
            Axis::Horizontal => {
                Rect { x: rect.x + before * rect.w, y: rect.y, w: weight * rect.w, h: rect.h }
            }
            Axis::Vertical => {
                Rect { x: rect.x, y: rect.y + before * rect.h, w: rect.w, h: weight * rect.h }
            }
        };
        node = child;
    }
    Some(rect)
}

/// The path of the pane `pane` (child indexes from the root).
#[must_use]
pub fn pane_path(node: &LayoutNode, pane: PaneId) -> Option<Vec<usize>> {
    match node {
        LayoutNode::Leaf(leaf) => (leaf.id == pane).then(Vec::new),
        LayoutNode::Split { children, .. } => {
            children.iter().enumerate().find_map(|(index, (_, child))| {
                pane_path(child, pane).map(|mut path| {
                    path.insert(0, index);
                    path
                })
            })
        }
    }
}

/// The smallest extent of `node` along `axis`, in pixels, when every pane needs `min` pixels
/// along it: side by side the minima add up, stacked the largest counts.
#[must_use]
pub fn min_extent(node: &LayoutNode, axis: Axis, min: f32) -> f32 {
    match node {
        LayoutNode::Leaf(_) => min,
        LayoutNode::Split { axis: split_axis, children } => {
            let extents = children.iter().map(|(_, child)| min_extent(child, axis, min));
            if *split_axis == axis { extents.sum() } else { extents.fold(0., f32::max) }
        }
    }
}

/// The pane next to `pane` in `direction`: of the panes whose near edge touches or lies beyond
/// its far edge and that overlap it across, the nearest, then the one that overlaps most.
#[must_use]
pub fn neighbour(layout: &LayoutNode, pane: PaneId, direction: Direction) -> Option<PaneId> {
    const EPSILON: f32 = 1e-4;
    let rects = unit_rects(layout);
    let (_, from) = rects.iter().find(|(id, _)| *id == pane)?;
    let overlap = |a0: f32, a1: f32, b0: f32, b1: f32| (a1.min(b1) - a0.max(b0)).max(0.);
    rects
        .iter()
        .filter(|(id, _)| *id != pane)
        .filter_map(|(id, rect)| {
            let (gap, across) = match direction {
                Direction::Right => (
                    rect.x - (from.x + from.w),
                    overlap(from.y, from.y + from.h, rect.y, rect.y + rect.h),
                ),
                Direction::Left => (
                    from.x - (rect.x + rect.w),
                    overlap(from.y, from.y + from.h, rect.y, rect.y + rect.h),
                ),
                Direction::Down => (
                    rect.y - (from.y + from.h),
                    overlap(from.x, from.x + from.w, rect.x, rect.x + rect.w),
                ),
                Direction::Up => (
                    from.y - (rect.y + rect.h),
                    overlap(from.x, from.x + from.w, rect.x, rect.x + rect.w),
                ),
            };
            (gap >= -EPSILON && across > EPSILON).then_some((*id, gap, across))
        })
        .min_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
        })
        .map(|(id, _, _)| id)
}

/// The weights after moving a divider of a split one [`RESIZE_STEP`] in `direction`, for the
/// pane `pane` (spec §3.9 "resize by keyboard"): the nearest split along the direction's axis
/// in which the pane's branch has a neighbour moves the divider on the pane's side in that
/// direction (the pane grows towards a neighbour; at the edge of the split it shrinks from the
/// other side). `area` is the view's size in pixels and `min` a pane's smallest size; no
/// child is made smaller than its minimum. `None` when nothing can move.
#[must_use]
pub fn resize(
    layout: &LayoutNode,
    pane: PaneId,
    direction: Direction,
    area: (f32, f32),
    min: (f32, f32),
) -> Option<LayoutOp> {
    let axis = direction.axis();
    let path = pane_path(layout, pane)?;
    // From the nearest ancestor to the root.
    for depth in (0..path.len()).rev() {
        let split_path = &path[..depth];
        let index = path[depth];
        let Some(LayoutNode::Split { axis: split_axis, children }) = node_at(layout, split_path)
        else {
            continue;
        };
        if *split_axis != axis || children.len() < 2 {
            continue;
        }
        let last = children.len() - 1;
        let divider = match (direction.forward(), index) {
            (true, i) if i < last => i,
            (true, i) => i - 1,
            (false, 0) => 0,
            (false, i) => i - 1,
        };
        let rect = rect_at(layout, split_path, Rect { x: 0., y: 0., w: area.0, h: area.1 })?;
        let (extent, minimum) = match axis {
            Axis::Horizontal => (rect.w, min.0),
            Axis::Vertical => (rect.h, min.1),
        };
        if extent <= 0. {
            return None;
        }
        let mut weights: Vec<f32> = children.iter().map(|(weight, _)| *weight).collect();
        let (left, right) = (divider, divider + 1);
        let pair = weights[left] + weights[right];
        let floor = |child: usize| min_extent(&children[child].1, axis, minimum) / extent;
        let moved = if direction.forward() { RESIZE_STEP } else { -RESIZE_STEP };
        let wanted = weights[left] + moved;
        let lowest = floor(left);
        let highest = pair - floor(right);
        if lowest > highest {
            return None;
        }
        let new_left = wanted.clamp(lowest, highest);
        if (new_left - weights[left]).abs() < 1e-4 {
            return None;
        }
        weights[left] = new_left;
        weights[right] = pair - new_left;
        return Some(LayoutOp::SetWeights { children: split_name(children), weights });
    }
    None
}

/// The weights of a split while its divider between `divider` and `divider + 1` is dragged to
/// `at` pixels from the split's start, along a split `extent` pixels long; no child is made
/// smaller than its minimum (`min` pixels per pane along the axis).
#[must_use]
pub fn drag_weights(
    split: &LayoutNode,
    divider: usize,
    at: f32,
    extent: f32,
    min: f32,
) -> Option<Vec<f32>> {
    let LayoutNode::Split { axis, children } = split else { return None };
    if divider + 1 >= children.len() || extent <= 0. {
        return None;
    }
    let mut weights: Vec<f32> = children.iter().map(|(weight, _)| *weight).collect();
    let before: f32 = weights[..divider].iter().sum();
    let pair = weights[divider] + weights[divider + 1];
    let lowest = min_extent(&children[divider].1, *axis, min) / extent;
    let highest = pair - min_extent(&children[divider + 1].1, *axis, min) / extent;
    if lowest > highest {
        return None;
    }
    let new_left = (at / extent - before).clamp(lowest, highest);
    weights[divider] = new_left;
    weights[divider + 1] = pair - new_left;
    Some(weights)
}

/// Whether `target` can be split at `edge`: both halves keep at least `min` pixels across the
/// split (spec §3.9 minimum pane size), in a view of `area` pixels.
#[must_use]
pub fn can_split(
    layout: &LayoutNode,
    target: PaneId,
    edge: Edge,
    area: (f32, f32),
    min: (f32, f32),
) -> bool {
    let Some((_, rect)) = unit_rects(layout).into_iter().find(|(id, _)| *id == target) else {
        return false;
    };
    match edge.axis() {
        Axis::Horizontal => rect.w * area.0 >= 2. * min.0,
        Axis::Vertical => rect.h * area.1 >= 2. * min.1,
    }
}

#[cfg(test)]
#[path = "layout_tests.rs"]
mod tests;
