//! Workspaces, views, surfaces, and the ownership rules between them (spec §3.1–§3.4, §4.4, §4.5).
//!
//! The rules encoded here are normative (spec §3.2):
//!
//! * a workspace organizes views; a view owns its layout, **not** the processes behind its
//!   surfaces;
//! * a pane references exactly one surface; a surface may appear in several panes and views;
//! * a surface with no pane referencing it is *unplaced*, and its resource is *detached*.
//!   Nothing in this crate terminates a resource: placement is pure bookkeeping, and no
//!   function here can produce a [`crate::SessionEvent`]. Reference counts are never a
//!   reason to end a process.

use std::collections::{BTreeMap, BTreeSet};

use crate::env::{EnvPath, LaunchSpec};
use crate::ids::{DocumentId, PaneId, ResourceId, SurfaceId, ViewId, WorkspaceId};
use crate::layout::{LayoutError, LayoutNode, Pane};

/// A named organizational context: optional roots and an ordered list of views (spec §3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// Stable identity.
    pub id: WorkspaceId,
    /// Display name. Never a key (spec §3.3).
    pub title: String,
    /// Root directories; each may live in a different execution environment (spec §11.3).
    pub roots: Vec<EnvPath>,
    /// Views in sidebar order.
    pub view_ids: Vec<ViewId>,
    /// Bumped by every committed mutation.
    pub revision: u64,
}

/// What a surface shows (spec §3.4 `SurfaceKind`; v1 has terminals only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SurfaceKind {
    /// A terminal surface.
    Terminal,
}

/// What kind of resource a binding refers to (spec §3.1 "Resource").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceKind {
    /// A PTY, its child process, and terminal state.
    TerminalSession,
}

/// A surface's reference to a daemon-managed resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResourceBinding {
    /// The bound resource.
    pub resource_id: ResourceId,
    /// Its kind.
    pub kind: ResourceKind,
}

/// A persistent, typed working object that outlives the resources it binds (spec §3.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surface {
    /// Stable identity; kept across session restarts (spec §6.2).
    pub id: SurfaceId,
    /// What the surface shows.
    pub kind: SurfaceKind,
    /// Display name.
    pub title: String,
    /// The surface's content document.
    pub document_id: DocumentId,
    /// Bound resources. A v1 terminal surface binds at most one live session (spec §3.2).
    pub bindings: Vec<ResourceBinding>,
    /// What to start on explicit restart.
    pub launch_spec: Option<LaunchSpec>,
}

/// A named, persistent working arrangement: a layout tree of panes (spec §3.1).
///
/// A view is not a template: selecting it never spawns processes.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    /// Stable identity.
    pub id: ViewId,
    /// Owning workspace.
    pub workspace_id: WorkspaceId,
    /// Display name.
    pub title: String,
    /// The layout; `None` when the view has no panes (it shows a placeholder).
    pub layout: Option<LayoutNode>,
    /// The pane that had focus when the layout was last committed.
    pub focused_pane: Option<PaneId>,
    /// Bumped by every committed mutation; the optimistic-concurrency token (spec §4.4).
    pub revision: u64,
}

/// A view mutation that was not applied. The view is unchanged in every case.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ViewEditError {
    /// The caller's revision is not the current one: refresh and retry (spec §4.4).
    #[error("stale revision: expected {expected}, view is at {actual}")]
    StaleRevision {
        /// Revision the caller based its edit on.
        expected: u64,
        /// The view's current revision.
        actual: u64,
    },
    /// The layout operation itself was invalid.
    #[error(transparent)]
    Layout(#[from] LayoutError),
}

impl View {
    /// A new view at revision 0, optionally with one pane.
    #[must_use]
    pub fn new(workspace_id: WorkspaceId, title: impl Into<String>, first: Option<Pane>) -> Self {
        let focused_pane = first.as_ref().map(|pane| pane.id);
        Self {
            id: ViewId::new(),
            workspace_id,
            title: title.into(),
            layout: first.map(LayoutNode::single),
            focused_pane,
            revision: 0,
        }
    }

    /// The view's panes in visual order.
    #[must_use]
    pub fn panes(&self) -> Vec<&Pane> {
        self.layout.as_ref().map(LayoutNode::panes).unwrap_or_default()
    }

    /// Applies one layout transaction under optimistic concurrency (spec §4.4, §7.3).
    ///
    /// A write carrying a stale `expected_revision` is rejected. If `edit` fails, the view
    /// is left exactly as it was. On success the revision is bumped and the focused pane is
    /// kept if it still exists, otherwise moved to the first pane.
    pub fn edit_layout<T>(
        &mut self,
        expected_revision: u64,
        edit: impl FnOnce(&mut Option<LayoutNode>) -> Result<T, LayoutError>,
    ) -> Result<T, ViewEditError> {
        if expected_revision != self.revision {
            return Err(ViewEditError::StaleRevision {
                expected: expected_revision,
                actual: self.revision,
            });
        }
        let mut draft = self.layout.clone();
        let value = edit(&mut draft)?;
        if let Some(layout) = &draft {
            layout.validate()?;
        }
        self.layout = draft;
        let still_there =
            |pane: PaneId| self.layout.as_ref().is_some_and(|l| l.pane(pane).is_some());
        if !self.focused_pane.is_some_and(still_there) {
            self.focused_pane = self.panes().first().map(|pane| pane.id);
        }
        self.revision += 1;
        Ok(value)
    }

    /// Closes a pane (spec §4.5 "Close pane"): removes it from the layout and returns it.
    /// Closing the last pane leaves the view empty. Processes are not affected.
    pub fn close_pane(
        &mut self,
        expected_revision: u64,
        pane: PaneId,
    ) -> Result<Pane, ViewEditError> {
        self.edit_layout(expected_revision, |layout| {
            let Some(tree) = layout.as_mut() else {
                return Err(LayoutError::PaneNotFound(pane));
            };
            match tree.remove(pane) {
                Err(LayoutError::LastPane) => match layout.take() {
                    Some(LayoutNode::Leaf(last)) => Ok(last),
                    // `LastPane` is only returned when the root is that single leaf.
                    other => {
                        *layout = other;
                        Err(LayoutError::Invalid("last pane was not the root leaf"))
                    }
                },
                other => other,
            }
        })
    }
}

/// Every placement of every surface across `views` (spec §3.2).
#[must_use]
pub fn placements<'a>(
    views: impl IntoIterator<Item = &'a View>,
) -> BTreeMap<SurfaceId, Vec<(ViewId, PaneId)>> {
    let mut map: BTreeMap<SurfaceId, Vec<(ViewId, PaneId)>> = BTreeMap::new();
    for view in views {
        for pane in view.panes() {
            map.entry(pane.surface_id).or_default().push((view.id, pane.id));
        }
    }
    map
}

/// What closing a view would do to the surfaces it shows (spec §4.5 "Close view", Scenario D).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CloseViewImpact {
    /// Surfaces placed only in the closing view: they would become unplaced, and their
    /// resources detached. The user chooses *Keep running* (default) or *Terminate* for each.
    pub would_unplace: Vec<SurfaceId>,
    /// Surfaces also placed in another view: listed separately, never terminated by this action.
    pub shared: Vec<SurfaceId>,
}

/// Classifies the surfaces of `closing` against all views (which may include `closing`).
/// Each surface is listed once, in the closing view's visual order.
#[must_use]
pub fn close_view_impact<'a>(
    closing: &View,
    all_views: impl IntoIterator<Item = &'a View>,
) -> CloseViewImpact {
    let elsewhere: BTreeSet<SurfaceId> = all_views
        .into_iter()
        .filter(|view| view.id != closing.id)
        .flat_map(|view| view.panes().into_iter().map(|pane| pane.surface_id))
        .collect();
    let mut seen = BTreeSet::new();
    let mut impact = CloseViewImpact::default();
    for pane in closing.panes() {
        if !seen.insert(pane.surface_id) {
            continue;
        }
        if elsewhere.contains(&pane.surface_id) {
            impact.shared.push(pane.surface_id);
        } else {
            impact.would_unplace.push(pane.surface_id);
        }
    }
    impact
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Edge;

    fn view_with(surfaces: &[SurfaceId]) -> View {
        let mut view = View::new(WorkspaceId::new(), "v", None);
        for surface in surfaces {
            let pane = Pane::new(*surface);
            let revision = view.revision;
            view.edit_layout(revision, |layout| match layout {
                None => {
                    *layout = Some(LayoutNode::single(pane));
                    Ok(())
                }
                Some(tree) => {
                    let target = tree.panes()[0].id;
                    tree.split(target, Edge::Right, pane)
                }
            })
            .unwrap();
        }
        view
    }

    #[test]
    fn a_new_single_pane_view_focuses_its_pane() {
        let pane = Pane::new(SurfaceId::new());
        let view = View::new(WorkspaceId::new(), "Development", Some(pane.clone()));
        assert_eq!(view.revision, 0);
        assert_eq!(view.focused_pane, Some(pane.id));
        assert_eq!(view.panes().len(), 1);
    }

    #[test]
    fn stale_revisions_are_rejected_and_change_nothing() {
        // Spec §4.4: a write carrying a stale revision is rejected.
        let mut view = view_with(&[SurfaceId::new()]);
        let before = view.clone();
        let err = view.edit_layout(view.revision + 1, |_| Ok(())).unwrap_err();
        assert_eq!(
            err,
            ViewEditError::StaleRevision { expected: before.revision + 1, actual: before.revision }
        );
        assert_eq!(view, before);
    }

    #[test]
    fn a_failed_edit_leaves_the_view_untouched() {
        let mut view = view_with(&[SurfaceId::new(), SurfaceId::new()]);
        let before = view.clone();
        let stranger = PaneId::new();
        let err = view
            .edit_layout(view.revision, |layout| {
                let tree = layout.as_mut().ok_or(LayoutError::PaneNotFound(stranger))?;
                // First a change that succeeds, then one that fails: neither may stick.
                let first = tree.panes()[0].id;
                tree.split(first, Edge::Bottom, Pane::new(SurfaceId::new()))?;
                tree.remove(stranger).map(|_| ())
            })
            .unwrap_err();
        assert_eq!(err, ViewEditError::Layout(LayoutError::PaneNotFound(stranger)));
        assert_eq!(view, before);
    }

    #[test]
    fn each_committed_edit_bumps_the_revision_once() {
        let mut view = view_with(&[SurfaceId::new()]);
        let r = view.revision;
        view.edit_layout(r, |_| Ok(())).unwrap();
        assert_eq!(view.revision, r + 1);
    }

    #[test]
    fn closing_a_pane_moves_focus_and_keeps_the_view() {
        let (s1, s2) = (SurfaceId::new(), SurfaceId::new());
        let mut view = view_with(&[s1, s2]);
        let focused = view.focused_pane.unwrap();
        let closed = view.close_pane(view.revision, focused).unwrap();
        assert_eq!(closed.id, focused);
        assert_eq!(view.panes().len(), 1);
        assert_eq!(view.focused_pane, Some(view.panes()[0].id));
    }

    #[test]
    fn closing_the_last_pane_empties_the_view() {
        let mut view = view_with(&[SurfaceId::new()]);
        let only = view.panes()[0].id;
        view.close_pane(view.revision, only).unwrap();
        assert_eq!(view.layout, None);
        assert_eq!(view.focused_pane, None);
        // Closing again is an error, not a panic.
        let err = view.close_pane(view.revision, only).unwrap_err();
        assert_eq!(err, ViewEditError::Layout(LayoutError::PaneNotFound(only)));
    }

    #[test]
    fn closing_a_pane_unplaces_its_surface_but_the_surface_survives() {
        // Spec §3.2/§4.5: the surface becomes unplaced; nothing here ends a resource.
        let (s1, s2) = (SurfaceId::new(), SurfaceId::new());
        let mut view = view_with(&[s1, s2]);
        let pane_of_s2 = view.panes().iter().find(|p| p.surface_id == s2).unwrap().id;
        assert!(placements([&view]).contains_key(&s2));
        view.close_pane(view.revision, pane_of_s2).unwrap();
        let placed = placements([&view]);
        assert!(!placed.contains_key(&s2), "s2 is now unplaced");
        assert!(placed.contains_key(&s1));
    }

    #[test]
    fn placements_list_every_pane_of_a_surface_across_views() {
        let shared = SurfaceId::new();
        let a = view_with(&[shared, SurfaceId::new()]);
        let b = view_with(&[shared]);
        let placed = placements([&a, &b]);
        let spots = &placed[&shared];
        assert_eq!(spots.len(), 2);
        assert!(spots.iter().any(|(view, _)| *view == a.id));
        assert!(spots.iter().any(|(view, _)| *view == b.id));
    }

    #[test]
    fn scenario_d_close_view_separates_exclusive_and_shared_surfaces() {
        // Spec §17 Scenario D: a view with two sessions, one of them also in another view.
        let (exclusive, shared) = (SurfaceId::new(), SurfaceId::new());
        let closing = view_with(&[exclusive, shared]);
        let other = view_with(&[shared]);
        let impact = close_view_impact(&closing, [&closing, &other]);
        assert_eq!(impact.would_unplace, vec![exclusive]);
        assert_eq!(impact.shared, vec![shared]);
    }

    #[test]
    fn a_surface_shown_twice_in_the_closing_view_is_listed_once() {
        let twice = SurfaceId::new();
        let closing = view_with(&[twice, twice]);
        let impact = close_view_impact(&closing, [&closing]);
        assert_eq!(impact.would_unplace, vec![twice]);
        assert!(impact.shared.is_empty());
    }

    #[test]
    fn closing_an_empty_view_affects_nothing() {
        let closing = View::new(WorkspaceId::new(), "empty", None);
        assert_eq!(close_view_impact(&closing, [&closing]), CloseViewImpact::default());
    }
}
