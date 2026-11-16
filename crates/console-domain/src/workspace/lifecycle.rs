//! Lifecycle actions that may end kernel sessions (spec §3.10, the single source of truth).
//!
//! Closing a view, deleting a workspace, or deleting a surface never ends a kernel session by
//! itself. The user chooses per affected kernel, and the rules here decide which choices are
//! allowed:
//!
//! * closing views lists the kernels that would be detached; the user may end only those;
//!   kernels also shown in another view are listed separately and never ended by the action;
//! * a surface is deleted only if its kernel has ended, or is ended in the same action.

use std::collections::BTreeSet;

use crate::ids::{KernelSessionId, SurfaceId, ViewId};
use crate::workspace::{Surface, View};

/// What closing some views would do to the surfaces they show (spec §3.10 "Close view",
/// "Delete workspace", Scenario L).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CloseImpact {
    /// Surfaces placed only in the closing views: they become unplaced, their kernels detached.
    /// The user chooses *Keep running* (default) or *End* for each live kernel.
    pub exclusive: Vec<SurfaceId>,
    /// Surfaces also placed in a view that stays open: listed separately, never ended.
    pub shared: Vec<SurfaceId>,
}

/// A lifecycle choice that the rules of spec §3.10 do not allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleError {
    /// The kernel is not the live kernel of a surface the action detaches: it belongs to a
    /// shared surface, or to no affected surface, or it is not live.
    #[error("kernel session {0} is not ended by this action")]
    NotEndable(KernelSessionId),
    /// The surface's kernel is live and the action does not end it.
    #[error("the surface's kernel session {0} is still live")]
    KernelLive(KernelSessionId),
}

/// Classifies the surfaces of the views in `closing` against the open views among `all_views`.
/// Each surface is listed once, in the closing views' visual order.
#[must_use]
pub fn close_impact<'a>(
    closing: &[&View],
    all_views: impl IntoIterator<Item = &'a View>,
) -> CloseImpact {
    let closing_ids: BTreeSet<ViewId> = closing.iter().map(|v| v.id).collect();
    let elsewhere: BTreeSet<SurfaceId> = all_views
        .into_iter()
        .filter(|v| v.archived_at.is_none() && !closing_ids.contains(&v.id))
        .flat_map(|v| v.panes().into_iter().map(|p| p.surface))
        .collect();
    let mut seen = BTreeSet::new();
    let mut impact = CloseImpact::default();
    for pane in closing.iter().flat_map(|v| v.panes()) {
        if !seen.insert(pane.surface) {
            continue;
        }
        if elsewhere.contains(&pane.surface) {
            impact.shared.push(pane.surface);
        } else {
            impact.exclusive.push(pane.surface);
        }
    }
    impact
}

impl CloseImpact {
    /// Checks the kernels the user chose to end: each must be the live kernel of an exclusive
    /// surface (`live_kernel_of` gives a surface's live kernel session, if any). A kernel the
    /// user saw in the dialog but that has since been replaced is refused as well.
    pub fn check_end(
        &self,
        end: &[KernelSessionId],
        live_kernel_of: impl Fn(SurfaceId) -> Option<KernelSessionId>,
    ) -> Result<(), LifecycleError> {
        let endable: BTreeSet<KernelSessionId> =
            self.exclusive.iter().filter_map(|s| live_kernel_of(*s)).collect();
        match end.iter().find(|k| !endable.contains(k)) {
            Some(kernel) => Err(LifecycleError::NotEndable(*kernel)),
            None => Ok(()),
        }
    }
}

/// Checks that `surface` may be deleted (spec §3.10 "Delete surface"): its kernel must have
/// ended (`live_kernel` is `None`), or be the kernel the action ends.
pub fn check_surface_deletion(
    surface: &Surface,
    live_kernel: Option<KernelSessionId>,
    end: Option<KernelSessionId>,
) -> Result<(), LifecycleError> {
    match (live_kernel, end) {
        (None, None) => Ok(()),
        (Some(live), Some(end)) if live == end && surface.kernel == Some(live) => Ok(()),
        (Some(live), _) => Err(LifecycleError::KernelLive(live)),
        (None, Some(end)) => Err(LifecycleError::NotEndable(end)),
    }
}
