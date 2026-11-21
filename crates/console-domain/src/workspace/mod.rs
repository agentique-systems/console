//! Workspaces, views, surfaces, and the ownership rules between them (spec §2.1, §2.2, §3.9,
//! §3.10).
//!
//! The rules encoded here are normative (spec §2.2):
//!
//! * a view owns its layout, never the kernel sessions behind its surfaces;
//! * a pane references exactly one surface; a surface may appear in several panes and views;
//! * a surface owns its document and binds at most one live kernel session; a restart binds a
//!   new kernel session to the same surface ([`Surface::bind_kernel`]);
//! * a surface no pane references is *unplaced*, and its kernel session *detached*. Nothing here
//!   ends a kernel session: placement is bookkeeping, and reference counts are never a reason to
//!   end a process (spec P-03).

pub mod layout;
pub mod lifecycle;

use std::collections::BTreeMap;

use crate::clipboard::ClipboardPolicy;
use crate::env::{EnvPath, PathError};
use crate::ids::{DocumentId, KernelSessionId, PaneId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use crate::kernel::{KernelSession, is_valid_name};
use crate::limits::{MAX_CELL_TEXT_BYTES, MAX_VIEWS_PER_WORKSPACE, MAX_WORKSPACE_ROOTS};
use crate::time::Timestamp;

pub use layout::{
    Axis, Edge, LayoutError, LayoutHistory, LayoutNode, Pane, Rect, ScrollAnchor, UNDO_STEPS,
};

/// A change to a workspace, view, or surface that was not applied. The entity is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    /// The caller's revision is not the current one: refresh and retry once (spec §3.9).
    #[error("stale revision: expected {expected}, current is {actual}")]
    StaleRevision {
        /// Revision the caller based its change on.
        expected: u64,
        /// The current revision.
        actual: u64,
    },
    /// A name is too long or contains control characters (spec §12.2).
    #[error("invalid name")]
    InvalidName,
    /// A workspace root is not a valid path.
    #[error(transparent)]
    InvalidPath(PathError),
    /// A bound of [`crate::limits`] would be exceeded.
    #[error("too many {0}")]
    Limit(&'static str),
    /// A pane draft contains NUL.
    #[error("the draft contains NUL")]
    InvalidDraft,
    /// The layout operation itself was invalid.
    #[error(transparent)]
    Layout(#[from] LayoutError),
    /// The kernel session cannot be bound to this surface: it belongs to another surface, or
    /// the surface's current kernel session is still live (spec §2.2, §6.6).
    #[error("kernel session {0} cannot be bound to this surface")]
    Binding(KernelSessionId),
}

fn check_revision(expected: u64, actual: u64) -> Result<(), EditError> {
    if expected == actual { Ok(()) } else { Err(EditError::StaleRevision { expected, actual }) }
}

fn check_name(name: &str) -> Result<(), EditError> {
    if is_valid_name(name) { Ok(()) } else { Err(EditError::InvalidName) }
}

/// A named context: optional root directories and an ordered list of views (spec §2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// Identity.
    pub id: WorkspaceId,
    /// Display name. Never a key (spec §2.4).
    pub name: String,
    /// Root directories; each may belong to a different execution environment (spec §13.4).
    pub roots: Vec<EnvPath>,
    /// Views, in sidebar order.
    pub views: Vec<ViewId>,
    /// Bumped by every committed change.
    pub revision: u64,
}

impl Workspace {
    /// A new workspace at revision 1 with no views.
    pub fn new(id: WorkspaceId, name: String, roots: Vec<EnvPath>) -> Result<Self, EditError> {
        let workspace = Self { id, name, roots, views: Vec::new(), revision: 1 };
        workspace.validate()?;
        Ok(workspace)
    }

    /// Checks the name, at most [`MAX_WORKSPACE_ROOTS`] valid roots, and at most
    /// [`MAX_VIEWS_PER_WORKSPACE`] views listed once each, so a workspace fits one frame.
    pub fn validate(&self) -> Result<(), EditError> {
        check_name(&self.name)?;
        if self.roots.len() > MAX_WORKSPACE_ROOTS {
            return Err(EditError::Limit("workspace roots"));
        }
        for root in &self.roots {
            root.validate().map_err(EditError::InvalidPath)?;
        }
        let unique: std::collections::BTreeSet<_> = self.views.iter().collect();
        if self.views.len() > MAX_VIEWS_PER_WORKSPACE || unique.len() != self.views.len() {
            return Err(EditError::Limit("views in the workspace"));
        }
        Ok(())
    }

    /// Renames the workspace at `expected_revision`.
    pub fn rename(&mut self, expected_revision: u64, name: String) -> Result<(), EditError> {
        check_revision(expected_revision, self.revision)?;
        check_name(&name)?;
        self.name = name;
        self.revision += 1;
        Ok(())
    }

    /// Appends a newly created view to the sidebar order; at most [`MAX_VIEWS_PER_WORKSPACE`].
    pub fn add_view(&mut self, view: ViewId) -> Result<(), EditError> {
        if self.views.contains(&view) {
            return Ok(());
        }
        if self.views.len() >= MAX_VIEWS_PER_WORKSPACE {
            return Err(EditError::Limit("views in the workspace"));
        }
        self.views.push(view);
        self.revision += 1;
        Ok(())
    }
}

/// The settings the daemon keeps for one workspace (spec §10.6 "Workspace settings are stored in
/// the metadata database"), with their own revision: 0 while they are the defaults, then +1 per
/// change. Renaming the workspace does not change them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkspaceSettings {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The concurrency token of a change (spec §7.3).
    pub revision: u64,
    /// OSC 52 clipboard writes (spec §12.2; default: ask once per kernel session).
    pub clipboard: ClipboardPolicy,
}

impl WorkspaceSettings {
    /// The defaults of a workspace, at revision 0.
    #[must_use]
    pub fn defaults(workspace: WorkspaceId) -> Self {
        Self { workspace, revision: 0, clipboard: ClipboardPolicy::default() }
    }

    /// Replaces the settings at `expected_revision` (`StaleRevision` for another one).
    pub fn set(
        &mut self,
        expected_revision: u64,
        clipboard: ClipboardPolicy,
    ) -> Result<(), EditError> {
        check_revision(expected_revision, self.revision)?;
        self.clipboard = clipboard;
        self.revision += 1;
        Ok(())
    }
}

/// A named, persistent arrangement: a layout tree of panes (spec §2.1). Selecting a view never
/// starts a process.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    /// Identity.
    pub id: ViewId,
    /// The workspace it belongs to.
    pub workspace: WorkspaceId,
    /// Display name.
    pub name: String,
    /// The layout; `None` when the view has no panes.
    pub layout: Option<LayoutNode>,
    /// Bumped by every committed change of the layout's structure and of the view's name and
    /// archive state; the concurrency token of layout transactions (spec §3.9). Pane state
    /// (scroll anchor, follow mode, draft) is outside it.
    pub revision: u64,
    /// When the view was closed. A closed view is archived for 7 days *(tunable)* (spec §3.10).
    pub archived_at: Option<Timestamp>,
}

impl View {
    /// A new view at revision 1. The layout must be in canonical form.
    pub fn new(
        id: ViewId,
        workspace: WorkspaceId,
        name: String,
        layout: Option<LayoutNode>,
    ) -> Result<Self, EditError> {
        check_name(&name)?;
        if let Some(layout) = &layout {
            layout.validate()?;
        }
        Ok(Self { id, workspace, name, layout, revision: 1, archived_at: None })
    }

    /// The view's panes in visual order.
    #[must_use]
    pub fn panes(&self) -> Vec<&Pane> {
        self.layout.as_ref().map(LayoutNode::panes).unwrap_or_default()
    }

    /// Applies one layout transaction (spec §3.9): replaces the layout at `expected_revision`.
    /// A stale revision is rejected; the new layout must be in canonical form. A pane whose ID
    /// and surface survive keeps its current scroll anchor and follow mode; the given state
    /// applies to new panes and to panes whose surface was replaced. No layout transaction
    /// starts, suspends, or ends a kernel session.
    ///
    /// Returns the panes that left this view ([`removed_panes`]). Their drafts are deleted only
    /// if no other view holds them ([`orphaned_panes`]).
    pub fn apply_layout(
        &mut self,
        expected_revision: u64,
        layout: Option<LayoutNode>,
    ) -> Result<Vec<PaneId>, EditError> {
        let removed = removed_panes(self.layout.as_ref(), layout.as_ref());
        self.edit_layout(expected_revision, |current| {
            *current = layout;
            Ok(())
        })?;
        Ok(removed)
    }

    /// Applies one layout transaction built by `edit` on a copy of the layout. If `edit` fails
    /// or leaves the layout outside the canonical form, the view is unchanged.
    pub fn edit_layout<T>(
        &mut self,
        expected_revision: u64,
        edit: impl FnOnce(&mut Option<LayoutNode>) -> Result<T, LayoutError>,
    ) -> Result<T, EditError> {
        check_revision(expected_revision, self.revision)?;
        let mut draft = self.layout.clone();
        let value = edit(&mut draft)?;
        if let Some(layout) = &mut draft {
            layout.validate()?;
            if let Some(current) = &self.layout {
                keep_pane_state(current, layout);
            }
        }
        self.layout = draft;
        self.revision += 1;
        Ok(value)
    }

    /// Records a pane's scroll anchor and follow mode (spec §2.1 "Pane", §8.2). Not a layout
    /// transaction: it carries no revision and leaves the view's revision alone, so saving pane
    /// state never makes a layout transaction stale. Last writer wins. The pane's input draft is
    /// a separate record ([`validate_draft`]).
    pub fn set_pane_state(
        &mut self,
        pane: PaneId,
        scroll: Option<ScrollAnchor>,
        follow: bool,
    ) -> Result<(), EditError> {
        let slot = self
            .layout
            .as_mut()
            .and_then(|l| l.pane_mut(pane))
            .ok_or(EditError::Layout(LayoutError::PaneNotFound(pane)))?;
        slot.scroll = scroll;
        slot.follow = follow;
        Ok(())
    }

    /// Renames the view at `expected_revision`.
    pub fn rename(&mut self, expected_revision: u64, name: String) -> Result<(), EditError> {
        check_revision(expected_revision, self.revision)?;
        check_name(&name)?;
        self.name = name;
        self.revision += 1;
        Ok(())
    }

    /// Reopens a closed (archived) view at `expected_revision`: the undo of a close (spec
    /// §3.10). Its panes, and their drafts, are as they were.
    pub fn reopen(&mut self, expected_revision: u64) -> Result<(), EditError> {
        check_revision(expected_revision, self.revision)?;
        self.archived_at = None;
        self.revision += 1;
        Ok(())
    }

    /// Closes (archives) the view at `expected_revision` (spec §3.10 "Close view"). The
    /// kernel sessions behind its surfaces are not touched here: see [`lifecycle`]. Its panes
    /// still exist, so their drafts are kept until the view is deleted.
    pub fn archive(&mut self, expected_revision: u64, at: Timestamp) -> Result<(), EditError> {
        check_revision(expected_revision, self.revision)?;
        self.archived_at = Some(at);
        self.revision += 1;
        Ok(())
    }
}

/// A persistent object with a stable identity that owns one document and binds at most one
/// live kernel session (spec §2.1, §2.5). In v1 every surface is a notebook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Surface {
    /// Identity; kept across kernel restarts.
    pub id: SurfaceId,
    /// Display name.
    pub title: String,
    /// The document this surface owns.
    pub document: DocumentId,
    /// The profile it was created from.
    pub profile: ProfileId,
    /// The kernel session most recently bound to it: live, or final with its history kept
    /// ("Kernel ended"); `None` before the first start. At most this one can be live.
    pub kernel: Option<KernelSessionId>,
    /// Bumped by every committed change.
    pub revision: u64,
}

impl Surface {
    /// A new surface at revision 1 with no kernel session.
    pub fn new(
        id: SurfaceId,
        title: String,
        document: DocumentId,
        profile: ProfileId,
    ) -> Result<Self, EditError> {
        check_name(&title)?;
        Ok(Self { id, title, document, profile, kernel: None, revision: 1 })
    }

    /// Renames the surface at `expected_revision`.
    pub fn rename(&mut self, expected_revision: u64, title: String) -> Result<(), EditError> {
        check_revision(expected_revision, self.revision)?;
        check_name(&title)?;
        self.title = title;
        self.revision += 1;
        Ok(())
    }

    /// Binds a newly started kernel session (spec §2.2, §6.6). `kernel` must be bound to this
    /// surface and must not be the current one; `previous` is the current kernel session, which
    /// must be final, so a surface never binds two live kernel sessions.
    pub fn bind_kernel(
        &mut self,
        kernel: &KernelSession,
        previous: Option<&KernelSession>,
    ) -> Result<(), EditError> {
        let refused = Err(EditError::Binding(kernel.id()));
        if kernel.surface() != self.id || Some(kernel.id()) == self.kernel {
            return refused;
        }
        match (self.kernel, previous) {
            (None, None) => {}
            (Some(current), Some(previous))
                if previous.id() == current && previous.state().is_final() => {}
            _ => return refused,
        }
        self.kernel = Some(kernel.id());
        self.revision += 1;
        Ok(())
    }
}

/// Copies the state of every pane of `current` whose ID and surface survive in `next`.
fn keep_pane_state(current: &LayoutNode, next: &mut LayoutNode) {
    for pane in current.panes() {
        if let Some(slot) = next.pane_mut(pane.id).filter(|slot| slot.surface == pane.surface) {
            slot.scroll = pane.scroll;
            slot.follow = pane.follow;
        }
    }
}

/// The panes of `current` that are not in `next`: they left the view.
#[must_use]
pub fn removed_panes(current: Option<&LayoutNode>, next: Option<&LayoutNode>) -> Vec<PaneId> {
    let Some(current) = current else { return Vec::new() };
    current
        .panes()
        .into_iter()
        .filter(|pane| next.and_then(|n| n.pane(pane.id)).is_none())
        .map(|pane| pane.id)
        .collect()
}

/// Of `candidates`, the panes no view holds any more, open or closed: their drafts are deleted.
///
/// Drafts are keyed by pane ID alone (pane IDs are unique), so a pane moved to another view keeps
/// its draft: the mover adds the pane to the target view before removing it from the source.
/// A closed view keeps its panes until it is deleted, so reopening it finds their drafts.
#[must_use]
pub fn orphaned_panes<'a>(
    candidates: &[PaneId],
    views: impl IntoIterator<Item = &'a View>,
) -> Vec<PaneId> {
    let held: std::collections::BTreeSet<PaneId> =
        views.into_iter().flat_map(|v| v.panes().into_iter().map(|p| p.id)).collect();
    candidates.iter().copied().filter(|pane| !held.contains(pane)).collect()
}

/// Checks a pane's input draft (spec §3.3): a separate record per pane, at most
/// [`MAX_CELL_TEXT_BYTES`] (a draft may be as large as a command), without NUL. One draft fits
/// one frame.
pub fn validate_draft(draft: &str) -> Result<(), EditError> {
    if draft.len() > MAX_CELL_TEXT_BYTES {
        return Err(EditError::Limit("bytes in the draft"));
    }
    if draft.contains('\0') {
        return Err(EditError::InvalidDraft);
    }
    Ok(())
}

/// Every placement of every surface across `views` (spec §2.2): a surface missing from the map
/// is unplaced. Archived views place nothing.
#[must_use]
pub fn placements<'a>(
    views: impl IntoIterator<Item = &'a View>,
) -> BTreeMap<SurfaceId, Vec<(ViewId, PaneId)>> {
    let mut map: BTreeMap<SurfaceId, Vec<(ViewId, PaneId)>> = BTreeMap::new();
    for view in views.into_iter().filter(|v| v.archived_at.is_none()) {
        for pane in view.panes() {
            map.entry(pane.surface).or_default().push((view.id, pane.id));
        }
    }
    map
}

#[cfg(test)]
mod tests;
