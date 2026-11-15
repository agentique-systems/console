//! View layout trees (spec §2.1 "View", "Pane", §3.9).
//!
//! A view's layout is a split tree whose leaves are panes. Every operation here rearranges
//! panes and nothing else: no operation can start, suspend, or end a kernel session (spec
//! §3.9), because this module has no access to any.
//!
//! # Canonical form
//!
//! Every tree produced by this module satisfies, and [`LayoutNode::validate`] checks:
//!
//! 1. a split has at least two children;
//! 2. no child of a split is a split with the same axis (nested same-axis splits are flattened);
//! 3. the weights of a split are finite, positive, and sum to 1;
//! 4. pane IDs are unique within the tree. (A *surface* may appear in several panes, §2.2.)
//! 5. every pane's input draft is at most [`MAX_DRAFT_BYTES`] and has no NUL;
//! 6. the tree has at most [`MAX_PANES_PER_VIEW`] panes, so a view fits one frame.

use std::collections::{BTreeSet, VecDeque};

use crate::ids::{CellId, PaneId, SurfaceId};
use crate::limits::{MAX_DRAFT_BYTES, MAX_PANES_PER_VIEW};

/// Tolerance for weight sums.
const WEIGHT_EPSILON: f32 = 1e-3;

/// Direction in which a split lays out its children.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Axis {
    /// Children sit side by side, left to right.
    Horizontal,
    /// Children are stacked, top to bottom.
    Vertical,
}

/// Side of a target pane at which a new pane is docked (spec §3.9 drop zones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    /// Dock to the left of the target.
    Left,
    /// Dock to the right of the target.
    Right,
    /// Dock above the target.
    Top,
    /// Dock below the target.
    Bottom,
}

impl Edge {
    /// The split axis this edge implies.
    #[must_use]
    pub fn axis(self) -> Axis {
        match self {
            Edge::Left | Edge::Right => Axis::Horizontal,
            Edge::Top | Edge::Bottom => Axis::Vertical,
        }
    }

    /// True when the new pane goes before the target in child order.
    fn before(self) -> bool {
        matches!(self, Edge::Left | Edge::Top)
    }
}

/// Where a pane's viewport is anchored in its surface's document: the first visible logical
/// line of a cell. Width-independent, so it survives reflow (spec §3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScrollAnchor {
    /// The cell at the top of the viewport.
    pub cell: CellId,
    /// Logical line offset inside that cell.
    pub line: u64,
}

/// A leaf of a layout tree: one placement of one surface (spec §2.1 "Pane").
///
/// A pane is not a process. It holds only per-placement state: scroll anchor, follow mode, and
/// input draft (spec §2.1, §3.3, §8.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    /// Identity of this placement.
    pub id: PaneId,
    /// The surface shown here. Exactly one (spec §2.2).
    pub surface: SurfaceId,
    /// Persisted scroll position; `None` is the top of the document.
    pub scroll: Option<ScrollAnchor>,
    /// The pane follows new output (spec §8.2 "Follow mode").
    pub follow: bool,
    /// The input editor's draft, persisted with the pane (spec §3.3).
    pub draft: String,
}

impl Pane {
    /// A new pane showing `surface`, following output, with an empty draft.
    #[must_use]
    pub fn new(surface: SurfaceId) -> Self {
        Self { id: PaneId::new(), surface, scroll: None, follow: true, draft: String::new() }
    }

    /// True when the draft is within [`MAX_DRAFT_BYTES`] and has no NUL.
    #[must_use]
    pub fn has_valid_draft(&self) -> bool {
        self.draft.len() <= MAX_DRAFT_BYTES && !self.draft.contains('\0')
    }
}

/// An axis-aligned rectangle in abstract layout units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

/// A layout tree node (spec §3.9 "split trees whose leaves are panes"). Splits are n-ary.
#[derive(Debug, Clone, PartialEq)]
pub enum LayoutNode {
    /// A pane.
    Leaf(Pane),
    /// A split with weighted children, in visual order.
    Split {
        /// Direction the children are laid out in.
        axis: Axis,
        /// `(weight, child)` pairs; weights sum to 1.
        children: Vec<(f32, LayoutNode)>,
    },
}

/// A layout operation that cannot be applied, or a tree that breaks the canonical form.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    /// The addressed pane is not in this layout.
    #[error("pane {0} is not in this layout")]
    PaneNotFound(PaneId),
    /// A pane with this ID is already in the layout.
    #[error("pane {0} is already in this layout")]
    DuplicatePane(PaneId),
    /// The last pane cannot be removed from a tree; the view becomes empty instead.
    #[error("cannot remove the last pane of a layout")]
    LastPane,
    /// The path does not address a split.
    #[error("no split at the given path")]
    SplitNotFound,
    /// The weights do not match the split's child count or are not finite and positive.
    #[error("invalid split weights")]
    InvalidWeights,
    /// The tree violates the canonical form.
    #[error("layout invariant violated: {0}")]
    Invalid(&'static str),
}

fn sane_weight(weight: f32) -> f32 {
    if weight.is_finite() && weight > 0.0 { weight } else { 1.0 }
}

fn normalize(children: &mut [(f32, LayoutNode)]) {
    let total: f32 = children.iter().map(|(w, _)| *w).sum();
    for (w, _) in children.iter_mut() {
        *w /= total;
    }
}

/// An empty split, used only as a momentary placeholder while a node is moved.
fn hole() -> LayoutNode {
    LayoutNode::Split { axis: Axis::Horizontal, children: Vec::new() }
}

impl LayoutNode {
    /// A layout with one pane.
    #[must_use]
    pub fn single(pane: Pane) -> Self {
        LayoutNode::Leaf(pane)
    }

    /// Rewrites any tree into canonical form: drops empty splits, collapses single-child
    /// splits, flattens nested same-axis splits, replaces unusable weights with an equal
    /// share, and renormalizes. Returns `None` when the tree contains no pane.
    ///
    /// Used after every edit and when loading a layout from the store. It never drops a
    /// pane, but it does not repair duplicate pane IDs; [`Self::validate`] reports those.
    #[must_use]
    pub fn canonicalize(self) -> Option<LayoutNode> {
        match self {
            LayoutNode::Leaf(pane) => Some(LayoutNode::Leaf(pane)),
            LayoutNode::Split { axis, children } => {
                let mut kept: Vec<(f32, LayoutNode)> = children
                    .into_iter()
                    .filter_map(|(w, child)| Some((sane_weight(w), child.canonicalize()?)))
                    .collect();
                if kept.is_empty() {
                    return None;
                }
                normalize(&mut kept);

                let mut flat: Vec<(f32, LayoutNode)> = Vec::with_capacity(kept.len());
                for (weight, child) in kept {
                    match child {
                        // A canonical child split has weights summing to 1, so scaling by
                        // the parent's share keeps this level's sum at 1.
                        LayoutNode::Split { axis: child_axis, children: grandchildren }
                            if child_axis == axis =>
                        {
                            flat.extend(grandchildren.into_iter().map(|(gw, g)| (weight * gw, g)));
                        }
                        other => flat.push((weight, other)),
                    }
                }
                if flat.len() == 1 {
                    return flat.pop().map(|(_, only)| only);
                }
                normalize(&mut flat);
                Some(LayoutNode::Split { axis, children: flat })
            }
        }
    }

    /// Checks the canonical form (see the module docs).
    pub fn validate(&self) -> Result<(), LayoutError> {
        let mut seen = BTreeSet::new();
        self.validate_node(None, &mut seen)?;
        if seen.len() > MAX_PANES_PER_VIEW {
            return Err(LayoutError::Invalid("too many panes"));
        }
        Ok(())
    }

    fn validate_node(
        &self,
        parent_axis: Option<Axis>,
        seen: &mut BTreeSet<PaneId>,
    ) -> Result<(), LayoutError> {
        match self {
            LayoutNode::Leaf(pane) => {
                if !pane.has_valid_draft() {
                    return Err(LayoutError::Invalid("pane draft is too long or has NUL"));
                }
                if seen.insert(pane.id) {
                    Ok(())
                } else {
                    Err(LayoutError::Invalid("duplicate pane id"))
                }
            }
            LayoutNode::Split { axis, children } => {
                if children.len() < 2 {
                    return Err(LayoutError::Invalid("split with fewer than two children"));
                }
                if parent_axis == Some(*axis) {
                    return Err(LayoutError::Invalid("nested split with the same axis"));
                }
                if children.iter().any(|(w, _)| !w.is_finite() || *w <= 0.0) {
                    return Err(LayoutError::Invalid("weight is not finite and positive"));
                }
                let total: f32 = children.iter().map(|(w, _)| *w).sum();
                if (total - 1.0).abs() > WEIGHT_EPSILON {
                    return Err(LayoutError::Invalid("weights do not sum to 1"));
                }
                children.iter().try_for_each(|(_, child)| child.validate_node(Some(*axis), seen))
            }
        }
    }

    /// The panes in visual order (left to right, top to bottom, depth first).
    #[must_use]
    pub fn panes(&self) -> Vec<&Pane> {
        let mut out = Vec::new();
        self.collect_panes(&mut out);
        out
    }

    fn collect_panes<'a>(&'a self, out: &mut Vec<&'a Pane>) {
        match self {
            LayoutNode::Leaf(pane) => out.push(pane),
            LayoutNode::Split { children, .. } => {
                children.iter().for_each(|(_, child)| child.collect_panes(out));
            }
        }
    }

    /// Number of panes.
    #[must_use]
    pub fn pane_count(&self) -> usize {
        match self {
            LayoutNode::Leaf(_) => 1,
            LayoutNode::Split { children, .. } => {
                children.iter().map(|(_, c)| c.pane_count()).sum()
            }
        }
    }

    /// The pane with this ID, if present.
    #[must_use]
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        match self {
            LayoutNode::Leaf(pane) => (pane.id == id).then_some(pane),
            LayoutNode::Split { children, .. } => children.iter().find_map(|(_, c)| c.pane(id)),
        }
    }

    /// Mutable access to a pane's per-placement state (scroll anchor, follow mode, draft,
    /// surface).
    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        match self {
            LayoutNode::Leaf(pane) => (pane.id == id).then_some(pane),
            LayoutNode::Split { children, .. } => {
                children.iter_mut().find_map(|(_, c)| c.pane_mut(id))
            }
        }
    }

    /// True when some pane shows `surface`.
    #[must_use]
    pub fn contains_surface(&self, surface: SurfaceId) -> bool {
        self.panes().iter().any(|p| p.surface == surface)
    }

    fn replace_root(&mut self, f: impl FnOnce(LayoutNode) -> LayoutNode) {
        let root = std::mem::replace(self, hole());
        *self = f(root);
    }

    /// Docks `new_pane` at `edge` of the pane `target`, halving the target's share
    /// (spec §3.9 "split").
    pub fn split(&mut self, target: PaneId, edge: Edge, new_pane: Pane) -> Result<(), LayoutError> {
        if self.pane(new_pane.id).is_some() {
            return Err(LayoutError::DuplicatePane(new_pane.id));
        }
        if self.pane(target).is_none() {
            return Err(LayoutError::PaneNotFound(target));
        }
        let mut new_pane = Some(new_pane);
        self.split_at(target, edge, &mut new_pane);
        // The tree still holds every pane, so canonicalization cannot come back empty.
        self.replace_root(|root| root.canonicalize().unwrap_or_else(hole));
        Ok(())
    }

    fn split_at(&mut self, target: PaneId, edge: Edge, new_pane: &mut Option<Pane>) -> bool {
        match self {
            LayoutNode::Leaf(pane) if pane.id == target => {
                let Some(new_pane) = new_pane.take() else { return true };
                let old = std::mem::replace(self, hole());
                let new = LayoutNode::Leaf(new_pane);
                let children = if edge.before() {
                    vec![(0.5, new), (0.5, old)]
                } else {
                    vec![(0.5, old), (0.5, new)]
                };
                *self = LayoutNode::Split { axis: edge.axis(), children };
                true
            }
            LayoutNode::Leaf(_) => false,
            LayoutNode::Split { children, .. } => {
                children.iter_mut().any(|(_, child)| child.split_at(target, edge, new_pane))
            }
        }
    }

    /// Removes a pane and gives its space to its siblings (spec §3.10 "Close pane").
    ///
    /// Returns the removed pane. The surface it showed is untouched: if no other pane
    /// references it, it becomes *unplaced*, and its kernel session *detached* (spec §2.2).
    /// The last pane cannot be removed here; the caller makes the view empty instead.
    pub fn remove(&mut self, id: PaneId) -> Result<Pane, LayoutError> {
        if matches!(self, LayoutNode::Leaf(pane) if pane.id == id) {
            return Err(LayoutError::LastPane);
        }
        let removed = self.take_pane(id).ok_or(LayoutError::PaneNotFound(id))?;
        // At least one pane is left: the root was not a leaf, and only one leaf was taken.
        self.replace_root(|root| root.canonicalize().unwrap_or_else(hole));
        Ok(removed)
    }

    fn take_pane(&mut self, id: PaneId) -> Option<Pane> {
        let LayoutNode::Split { children, .. } = self else { return None };
        if let Some(index) =
            children.iter().position(|(_, c)| matches!(c, LayoutNode::Leaf(p) if p.id == id))
        {
            return match children.remove(index).1 {
                LayoutNode::Leaf(pane) => Some(pane),
                LayoutNode::Split { .. } => None,
            };
        }
        children.iter_mut().find_map(|(_, child)| child.take_pane(id))
    }

    /// Moves the pane `source` to `edge` of the pane `target` (spec §3.9 "move").
    /// On error the layout is unchanged.
    pub fn move_pane(
        &mut self,
        source: PaneId,
        target: PaneId,
        edge: Edge,
    ) -> Result<(), LayoutError> {
        if source == target {
            return Ok(());
        }
        if self.pane(target).is_none() {
            return Err(LayoutError::PaneNotFound(target));
        }
        let pane = self.remove(source)?;
        // `target` was verified above and is not `source`, so it is still present.
        self.split(target, edge, pane)
    }

    /// Swaps the positions of two panes (spec §3.9 "swap").
    pub fn swap(&mut self, a: PaneId, b: PaneId) -> Result<(), LayoutError> {
        let pane_a = self.pane(a).ok_or(LayoutError::PaneNotFound(a))?.clone();
        let pane_b = self.pane(b).ok_or(LayoutError::PaneNotFound(b))?.clone();
        if a == b {
            return Ok(());
        }
        // Each leaf is visited once and tested against its original ID before it is
        // overwritten, so the two panes trade places exactly.
        self.for_each_pane_mut(&mut |pane| {
            if pane.id == a {
                *pane = pane_b.clone();
            } else if pane.id == b {
                *pane = pane_a.clone();
            }
        });
        Ok(())
    }

    fn for_each_pane_mut(&mut self, f: &mut impl FnMut(&mut Pane)) {
        match self {
            LayoutNode::Leaf(pane) => f(pane),
            LayoutNode::Split { children, .. } => {
                children.iter_mut().for_each(|(_, child)| child.for_each_pane_mut(f));
            }
        }
    }

    /// Splits weights for the split at `path` (child indexes from the root; empty = root).
    /// Weights are normalized (spec §3.9 "resize").
    pub fn set_weights(&mut self, path: &[usize], weights: &[f32]) -> Result<(), LayoutError> {
        let mut node = self;
        for &index in path {
            let LayoutNode::Split { children, .. } = node else {
                return Err(LayoutError::SplitNotFound);
            };
            node = &mut children.get_mut(index).ok_or(LayoutError::SplitNotFound)?.1;
        }
        let LayoutNode::Split { children, .. } = node else {
            return Err(LayoutError::SplitNotFound);
        };
        if weights.len() != children.len() || weights.iter().any(|w| !w.is_finite() || *w <= 0.0) {
            return Err(LayoutError::InvalidWeights);
        }
        for ((slot, _), weight) in children.iter_mut().zip(weights) {
            *slot = *weight;
        }
        normalize(children);
        Ok(())
    }

    /// The rectangle of every pane when the layout fills `bounds`, in visual order.
    #[must_use]
    pub fn rects(&self, bounds: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::with_capacity(self.pane_count());
        self.collect_rects(bounds, &mut out);
        out
    }

    fn collect_rects(&self, bounds: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            LayoutNode::Leaf(pane) => out.push((pane.id, bounds)),
            LayoutNode::Split { axis, children } => {
                let mut offset = 0.0f32;
                for (weight, child) in children {
                    let rect = match axis {
                        Axis::Horizontal => Rect {
                            x: bounds.x + offset * bounds.w,
                            y: bounds.y,
                            w: weight * bounds.w,
                            h: bounds.h,
                        },
                        Axis::Vertical => Rect {
                            x: bounds.x,
                            y: bounds.y + offset * bounds.h,
                            w: bounds.w,
                            h: weight * bounds.h,
                        },
                    };
                    child.collect_rects(rect, out);
                    offset += weight;
                }
            }
        }
    }
}

/// Undo and redo of a view's layout changes, bounded (spec §3.9 "undo/redo (per view, 100
/// steps)"). It stores whole layouts, so undoing is applying an earlier layout as a new,
/// revisioned layout transaction.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutHistory {
    undo: VecDeque<Option<LayoutNode>>,
    redo: Vec<Option<LayoutNode>>,
    capacity: usize,
}

/// Undo steps kept per view *(tunable)* (spec §3.9).
pub const UNDO_STEPS: usize = 100;

impl Default for LayoutHistory {
    fn default() -> Self {
        Self::new(UNDO_STEPS)
    }
}

impl LayoutHistory {
    /// An empty history keeping at most `capacity` undo steps.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self { undo: VecDeque::new(), redo: Vec::new(), capacity }
    }

    /// Records the layout as it was before a committed change. Clears the redo steps and drops
    /// the oldest undo step beyond the capacity.
    pub fn record(&mut self, before: Option<LayoutNode>) {
        self.redo.clear();
        self.undo.push_back(before);
        while self.undo.len() > self.capacity {
            self.undo.pop_front();
        }
    }

    /// The layout to apply to undo the last change, given the current one; `None` when there
    /// is nothing to undo.
    pub fn undo(&mut self, current: Option<LayoutNode>) -> Option<Option<LayoutNode>> {
        let previous = self.undo.pop_back()?;
        self.redo.push(current);
        Some(previous)
    }

    /// The layout to apply to redo the last undone change, given the current one.
    pub fn redo(&mut self, current: Option<LayoutNode>) -> Option<Option<LayoutNode>> {
        let next = self.redo.pop()?;
        self.undo.push_back(current);
        Some(next)
    }
}

#[cfg(test)]
#[path = "layout_tests.rs"]
mod tests;
