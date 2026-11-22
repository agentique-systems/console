//! Workspaces, views, layouts, and surfaces as clients change them (spec §2.1, §2.2, §3.9,
//! §7.3), and the lifecycle rules of the actions that may end kernels (spec §3.10, the single
//! source of truth).
//!
//! * Every request is checked before anything changes, applied in memory, and planned as one
//!   change of the store, so a refused request changes nothing. Workspaces, views, and surfaces
//!   carry revisions: an edit based on another revision is `STALE_REVISION` (spec §3.9). A
//!   layout transaction (`apply_layout`) replaces the view's whole tree, which must be in
//!   canonical form, and each of its panes must show a surface that exists. Pane state is
//!   outside the revision (`set_pane_state`, `super::requests`).
//! * **No layout operation starts, suspends, or ends a kernel session** (spec §3.9). Closing a
//!   pane is a layout transaction: a surface whose last pane goes is unplaced, its kernel
//!   detached, and nothing ends (spec §2.2).
//! * **One commit per action.** An action that ends kernels writes every kernel's end and its own
//!   change in one transaction (the operation ID joins it, ADR-112); the hosts are told after
//!   it. Every check comes first: once something changes, nothing is refused.
//! * **Close view, delete workspace** (spec §3.10): the action ends exactly the kernels listed in
//!   `end_kernels`, each of which must be the live kernel of a surface that the action leaves
//!   shown in no open view (`PERMISSION_DENIED` otherwise, and nothing changes). Which kernels
//!   those are is `console_domain::workspace::lifecycle::close_impact` over the open views the
//!   action closes, the same function a client's dialog uses with the results of
//!   `list_workspaces`, `list_views`, `list_surfaces`, and `list_kernel_sessions`. Every other
//!   kernel keeps running, detached when its surface is placed nowhere any more. A closed view
//!   is archived for [`super::Tunables::view_archive`] (7 days), reopenable until then, and then
//!   deleted ([`Notebook::prune_archived`]).
//! * **Delete surface** (spec §3.10): its kernel must have ended, or be named, and is then ended.
//!   Every pane that shows the surface leaves its view at once, in any view, open or closed (a
//!   pane always shows a surface that exists, spec §2.2), and the surface is marked as being
//!   deleted in the store, so that the deletion is durable when it is answered. The surface goes
//!   once every kernel session of it has ended and its host task is over
//!   ([`Notebook::ready_deletions`]; after a daemon restart too): with its document, runs,
//!   output, and history. Until then it takes no new kernel, no pane, and no new title.

use std::collections::BTreeSet;

use console_domain::ids::{KernelSessionId, PaneId, SurfaceId, ViewId, WorkspaceId};
use console_domain::time::Timestamp;
use console_domain::workspace::lifecycle::{CloseImpact, LifecycleError, check_surface_deletion};
use console_domain::workspace::{EditError, LayoutError, LayoutNode, View, Workspace};
use console_protocol::client::pb;
use console_protocol::common::convert::{ConvertError, id, optional_id};
use console_protocol::common::{ErrorCode, RemoteError, pb as common_pb};

use super::kernels::PreparedEnd;
use super::requests::Served;
use super::{Effect, KernelEntry, Notebook, Now, Plan};
use crate::storage::Write;

type Answer = pb::server_message::Body;

fn malformed(error: ConvertError) -> RemoteError {
    RemoteError::new(ErrorCode::Unsupported, error.to_string())
}

fn not_found(what: &str) -> RemoteError {
    RemoteError::new(ErrorCode::NotFound, format!("no such {what}"))
}

fn busy(why: &str) -> RemoteError {
    RemoteError::new(ErrorCode::Busy, why)
}

fn internal(error: impl std::fmt::Display) -> RemoteError {
    RemoteError::new(ErrorCode::Internal, error.to_string())
}

fn parse<T: console_protocol::common::WireId>(
    field: &'static str,
    bytes: &[u8],
) -> Result<T, RemoteError> {
    id(field, bytes).map_err(malformed)
}

/// The typed error of a workspace, view, or surface edit that was refused (spec §7.3).
fn edit_error(error: &EditError) -> RemoteError {
    let code = match error {
        EditError::StaleRevision { .. } => ErrorCode::StaleRevision,
        EditError::Limit(_) => ErrorCode::QuotaExceeded,
        EditError::InvalidName
        | EditError::InvalidPath(_)
        | EditError::InvalidDraft
        | EditError::Layout(_)
        | EditError::Binding(_) => ErrorCode::Unsupported,
    };
    RemoteError::new(code, error.to_string())
}

fn check_revision(expected: u64, actual: u64) -> Result<(), RemoteError> {
    if expected == actual {
        Ok(())
    } else {
        Err(edit_error(&EditError::StaleRevision { expected, actual }))
    }
}

fn lifecycle_error(error: LifecycleError) -> RemoteError {
    match error {
        LifecycleError::NotEndable(_) => {
            RemoteError::new(ErrorCode::PermissionDenied, error.to_string())
        }
        LifecycleError::KernelLive(_) => RemoteError::new(
            ErrorCode::Busy,
            "the surface's kernel session is live: end it first, or name it to end it",
        ),
    }
}

/// A layout as a client sent it; the canonical form is checked where it is used.
fn layout_of(node: Option<&common_pb::LayoutNode>) -> Result<Option<LayoutNode>, RemoteError> {
    node.cloned().map(LayoutNode::try_from).transpose().map_err(malformed)
}

/// Removes every pane that shows `surface`; the last pane leaves the view empty.
fn remove_surface(layout: &mut Option<LayoutNode>, surface: SurfaceId) -> Result<(), LayoutError> {
    let panes: Vec<PaneId> = layout
        .as_ref()
        .map(|node| node.panes().into_iter().filter(|p| p.surface == surface).map(|p| p.id))
        .into_iter()
        .flatten()
        .collect();
    for pane in panes {
        let Some(node) = layout.as_mut() else { break };
        match node.remove(pane) {
            Ok(_) => {}
            Err(LayoutError::LastPane) => *layout = None,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// `plan` with `effects` after everything planned in it.
fn with_effects(mut plan: Plan, effects: Vec<Effect>) -> Plan {
    for effect in effects {
        plan.effect(effect);
    }
    plan
}

impl Notebook {
    // --- workspaces -----------------------------------------------------------------------------

    pub(super) fn create_workspace(&mut self, create: &pb::CreateWorkspace) -> Served {
        let roots = create
            .roots
            .iter()
            .cloned()
            .map(console_domain::env::EnvPath::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(malformed)?;
        let workspace = Workspace::new(WorkspaceId::new(), create.name.clone(), roots)
            .map_err(|e| edit_error(&e))?;
        let answer = common_pb::Workspace::try_from(&workspace).map_err(internal)?;
        let mut plan = Plan::default();
        plan.write(Write::InsertWorkspace(workspace.clone()));
        self.workspaces.insert(workspace.id, workspace);
        Ok((Answer::Workspace(answer), plan))
    }

    pub(super) fn rename_workspace(&mut self, rename: &pb::RenameWorkspace) -> Served {
        let id: WorkspaceId = parse("workspace", &rename.workspace)?;
        let current = self.workspaces.get(&id).ok_or_else(|| not_found("workspace"))?;
        let mut workspace = current.clone();
        let expected = workspace.revision;
        workspace
            .rename(rename.expected_revision, rename.name.clone())
            .map_err(|e| edit_error(&e))?;
        let answer = common_pb::Workspace::try_from(&workspace).map_err(internal)?;
        let mut plan = Plan::default();
        plan.write(Write::UpdateWorkspace(workspace.clone(), expected));
        self.workspaces.insert(id, workspace);
        Ok((Answer::Workspace(answer), plan))
    }

    /// `delete_workspace` (spec §3.10 "Delete workspace": as closing all its views). The
    /// workspace and its views, open and closed, go; surfaces are not part of a workspace and
    /// stay, unplaced when no other view shows them (spec §2.2).
    pub(super) fn delete_workspace(&mut self, delete: &pb::DeleteWorkspace, now: Now) -> Served {
        let id: WorkspaceId = parse("workspace", &delete.workspace)?;
        let workspace = self.workspaces.get(&id).ok_or_else(|| not_found("workspace"))?;
        check_revision(delete.expected_revision, workspace.revision)?;
        let closing: Vec<&View> =
            self.views_of(id).into_iter().filter(|view| view.archived_at.is_none()).collect();
        let impact =
            console_domain::workspace::lifecycle::close_impact(&closing, self.views.values());
        let ends = self.lifecycle_ends(&impact, &delete.end_kernels)?;
        // Checked: nothing below is refused. One commit holds every kernel's end and the
        // workspace's deletion (the operation ID joins it); the hosts are told after it.
        let mut plan = Plan::default();
        let mut effects = Vec::new();
        self.carry_out_ends(ends, &mut plan, &mut effects, now);
        if let Some(workspace) = self.workspaces.remove(&id) {
            for view in &workspace.views {
                self.views.remove(view);
            }
            plan.write(Write::DeleteWorkspace(id, workspace.revision));
        }
        Ok((Answer::Done(pb::Done {}), with_effects(plan, effects)))
    }

    // --- views ----------------------------------------------------------------------------------

    /// `create_view`: appends a view to the workspace's sidebar order (the workspace's revision
    /// goes up). Creating a view never starts a kernel (spec §2.1).
    pub(super) fn create_view(&mut self, create: &pb::CreateView) -> Served {
        let workspace_id: WorkspaceId = parse("workspace", &create.workspace)?;
        let layout = layout_of(create.layout.as_ref())?;
        let current = self.workspaces.get(&workspace_id).ok_or_else(|| not_found("workspace"))?;
        let view = View::new(ViewId::new(), workspace_id, create.name.clone(), layout)
            .map_err(|e| edit_error(&e))?;
        self.check_panes(view.layout.as_ref())?;
        let mut workspace = current.clone();
        let expected = workspace.revision;
        workspace.add_view(view.id).map_err(|e| edit_error(&e))?;
        let mut plan = Plan::default();
        // The view's row first: the workspace's stored views must be the ones it lists.
        plan.write(Write::InsertView(view.clone()));
        plan.write(Write::UpdateWorkspace(workspace.clone(), expected));
        let answer = Answer::View(common_pb::View::from(&view));
        self.workspaces.insert(workspace_id, workspace);
        self.views.insert(view.id, view);
        Ok((answer, plan))
    }

    pub(super) fn rename_view(&mut self, rename: &pb::RenameView) -> Served {
        let id: ViewId = parse("view", &rename.view)?;
        let mut view = self.views.get(&id).ok_or_else(|| not_found("view"))?.clone();
        let expected = view.revision;
        view.rename(rename.expected_revision, rename.name.clone()).map_err(|e| edit_error(&e))?;
        Ok(self.store_view(view, expected, Plan::default()))
    }

    /// `close_view` (spec §3.10 "Close view"): archives the view and ends the kernels listed in
    /// `end_kernels` (see the module documentation). `BUSY` for a view that is closed already.
    pub(super) fn close_view(&mut self, close: &pb::CloseView, now: Now) -> Served {
        let id: ViewId = parse("view", &close.view)?;
        let view = self.views.get(&id).ok_or_else(|| not_found("view"))?;
        check_revision(close.expected_revision, view.revision)?;
        if view.archived_at.is_some() {
            return Err(busy("the view is closed already"));
        }
        let impact =
            console_domain::workspace::lifecycle::close_impact(&[view], self.views.values());
        let ends = self.lifecycle_ends(&impact, &close.end_kernels)?;
        let mut view = view.clone();
        let expected = view.revision;
        view.archive(expected, now.wall).map_err(|e| edit_error(&e))?;
        // Checked: nothing below is refused. One commit holds every kernel's end and the view's
        // change (the operation ID joins it); the hosts are told after it.
        let mut plan = Plan::default();
        let mut effects = Vec::new();
        self.carry_out_ends(ends, &mut plan, &mut effects, now);
        let (answer, plan) = self.store_view(view, expected, plan);
        Ok((answer, with_effects(plan, effects)))
    }

    /// `reopen_view` (spec §3.10: the undo of a close): the view, its panes, and their drafts
    /// as they were. `BUSY` for a view that is open; `NOT_FOUND` once it was deleted after its
    /// archive time.
    pub(super) fn reopen_view(&mut self, reopen: &pb::ReopenView) -> Served {
        let id: ViewId = parse("view", &reopen.view)?;
        let mut view = self.views.get(&id).ok_or_else(|| not_found("view"))?.clone();
        check_revision(reopen.expected_revision, view.revision)?;
        if view.archived_at.is_none() {
            return Err(busy("the view is open"));
        }
        let expected = view.revision;
        view.reopen(expected).map_err(|e| edit_error(&e))?;
        Ok(self.store_view(view, expected, Plan::default()))
    }

    /// `apply_layout` (spec §3.9): one layout transaction. Never starts, suspends, or ends a
    /// kernel session; a pane that goes may leave its surface unplaced.
    pub(super) fn apply_layout(&mut self, apply: &pb::ApplyLayout) -> Served {
        let id: ViewId = parse("view", &apply.view)?;
        let layout = layout_of(apply.layout.as_ref())?;
        let mut view = self.views.get(&id).ok_or_else(|| not_found("view"))?.clone();
        check_revision(apply.expected_revision, view.revision)?;
        if let Some(layout) = &layout {
            layout.validate().map_err(|e| edit_error(&EditError::Layout(e)))?;
        }
        self.check_panes(layout.as_ref())?;
        let expected = view.revision;
        view.apply_layout(expected, layout).map_err(|e| edit_error(&e))?;
        Ok(self.store_view(view, expected, Plan::default()))
    }

    /// Plans a changed view at `expected`, last in `plan`, and answers it.
    fn store_view(&mut self, view: View, expected: u64, mut plan: Plan) -> (Answer, Plan) {
        let answer = Answer::View(common_pb::View::from(&view));
        plan.write_with_last_commit(Write::UpdateView(view.clone(), expected));
        self.views.insert(view.id, view);
        (answer, plan)
    }

    /// Every pane of `layout` shows a surface that exists and is not being deleted (a surface
    /// being deleted is placed nowhere any more).
    fn check_panes(&self, layout: Option<&LayoutNode>) -> Result<(), RemoteError> {
        for pane in layout.map(LayoutNode::panes).unwrap_or_default() {
            if !self.surfaces.contains_key(&pane.surface) {
                return Err(not_found("surface"));
            }
            if self.deleting.contains(&pane.surface) {
                return Err(busy("a pane shows a surface that is being deleted"));
            }
        }
        Ok(())
    }

    // --- lifecycle rules (spec §3.10) -----------------------------------------------------------

    /// The live kernel session of `surface`: the one bound to it, while it is live.
    #[must_use]
    pub fn live_kernel_of_surface(&self, surface: SurfaceId) -> Option<KernelSessionId> {
        let kernel = self.surfaces.get(&surface)?.kernel?;
        self.kernels.get(&kernel).is_some_and(KernelEntry::is_live).then_some(kernel)
    }

    /// The ends of the kernels a close or a deletion of views ends, prepared: each listed one
    /// must be the live kernel of a surface `impact` leaves shown nowhere (`PERMISSION_DENIED`),
    /// and one this daemon can end now (`BUSY`: its host is not reconnected since the daemon's
    /// start). Nothing changes here; carrying the ends out cannot fail.
    fn lifecycle_ends(
        &self,
        impact: &CloseImpact,
        listed: &[Vec<u8>],
    ) -> Result<Vec<PreparedEnd>, RemoteError> {
        let mut ends = BTreeSet::new();
        for bytes in listed {
            let kernel = parse::<KernelSessionId>("end_kernels", bytes)?;
            // A restart's successor that waits stands for the kernel it replaces.
            ends.insert(self.restarting_from(kernel).unwrap_or(kernel));
        }
        let ends: Vec<KernelSessionId> = ends.into_iter().collect();
        impact
            .check_end(&ends, |surface| self.live_kernel_of_surface(surface))
            .map_err(lifecycle_error)?;
        self.prepare_ends(&ends)
    }

    /// The surface a kernel session belongs to.
    fn surface_of_kernel(&self, kernel: KernelSessionId) -> Option<SurfaceId> {
        match self.kernels.get(&kernel)? {
            KernelEntry::Live(live) => Some(live.session().surface()),
            KernelEntry::Stored(record) => Some(record.info.surface),
        }
    }

    // --- surfaces -------------------------------------------------------------------------------

    /// Whether `surface` is being deleted: it waits for its kernel's end.
    #[must_use]
    pub fn is_deleting(&self, surface: SurfaceId) -> bool {
        self.deleting.contains(&surface)
    }

    /// `delete_surface` (spec §3.10 "Delete surface"). Its kernel must have ended, or be named in
    /// `end_kernel` (`BUSY` otherwise; `PERMISSION_DENIED` for a kernel session of another
    /// surface); a named live kernel is ended. In one commit: the kernel's end, every pane that
    /// shows the surface leaving its view (open or closed, each at a new revision), and the
    /// surface's deletion, or, while a kernel of it is still live, its mark as being deleted
    /// ([`Notebook::ready_deletions`] carries it out later, also after a daemon restart). The
    /// answer, `done`, follows that commit. A surface that is being deleted already is answered
    /// `done` at once.
    pub(super) fn delete_surface(&mut self, delete: &pb::DeleteSurface, now: Now) -> Served {
        let done = Answer::Done(pb::Done {});
        let id: SurfaceId = parse("surface", &delete.surface)?;
        let end: Option<KernelSessionId> =
            optional_id("end_kernel", &delete.end_kernel).map_err(malformed)?;
        // A restart's successor that waits stands for the kernel it replaces.
        let end = end.map(|kernel| self.restarting_from(kernel).unwrap_or(kernel));
        let surface = self.surfaces.get(&id).ok_or_else(|| not_found("surface"))?;
        check_revision(delete.expected_revision, surface.revision)?;
        if let Some(end) = end
            && self.surface_of_kernel(end) != Some(id)
        {
            return Err(RemoteError::new(
                ErrorCode::PermissionDenied,
                "the kernel session to end is not one of this surface's",
            ));
        }
        if self.deleting.contains(&id) {
            // Answered after the work queued before it: the first deletion's commit.
            return Ok((done, Plan::after_queued_work()));
        }
        let live = self.live_kernel_of_surface(id);
        // A kernel of this surface that has ended already needs no end.
        let ending = end.filter(|end| Some(*end) == live);
        check_surface_deletion(surface, live, ending).map_err(lifecycle_error)?;
        let ends = self.prepare_ends(ending.as_slice())?;
        let views = self.without_panes_of(id).map_err(internal)?;
        // Checked and computed: nothing below is refused.
        let mut plan = Plan::default();
        let mut effects = Vec::new();
        self.carry_out_ends(ends, &mut plan, &mut effects, now);
        self.store_views(views, &mut plan);
        self.deleting.insert(id);
        if self.deletable(id) {
            self.finish_deletion(id, &mut plan);
        } else {
            plan.write(Write::SurfaceDeleting(id));
        }
        Ok((done, with_effects(plan, effects)))
    }

    /// Every view that shows `surface`, open or closed, as it is without the panes that show it:
    /// one layout transaction per view, at a new revision (a pane always shows a surface that
    /// exists, spec §2.2), each with the revision it is based on. Computed on copies: nothing
    /// changes here.
    fn without_panes_of(&self, surface: SurfaceId) -> Result<Vec<(View, u64)>, EditError> {
        let mut changed = Vec::new();
        for view in self.views.values() {
            if !view.layout.as_ref().is_some_and(|layout| layout.contains_surface(surface)) {
                continue;
            }
            let mut view = view.clone();
            let expected = view.revision;
            view.edit_layout(expected, |layout| remove_surface(layout, surface))?;
            changed.push((view, expected));
        }
        Ok(changed)
    }

    /// Plans and keeps views computed by [`Notebook::without_panes_of`].
    fn store_views(&mut self, views: Vec<(View, u64)>, plan: &mut Plan) {
        for (view, expected) in views {
            plan.write(Write::UpdateView(view.clone(), expected));
            self.views.insert(view.id, view);
        }
    }

    /// Whether nothing of `surface` is live: every kernel session of it has ended and its host
    /// task is over (its entry keeps only its record, `Notebook::host_task_ended`), so no host
    /// message for it can follow.
    fn deletable(&self, surface: SurfaceId) -> bool {
        self.kernels.values().all(|entry| match entry {
            KernelEntry::Stored(record) => {
                record.info.surface != surface || record.info.state.is_final()
            }
            KernelEntry::Live(kernel) => kernel.session().surface() != surface,
        })
    }

    /// The surfaces being deleted that can go now ([`Notebook::finish_deletion`]).
    #[must_use]
    pub fn ready_deletions(&self) -> Vec<SurfaceId> {
        self.deleting.iter().copied().filter(|surface| self.deletable(*surface)).collect()
    }

    /// Deletes a surface whose kernels have ended (spec §3.10 "Delete surface"): with its
    /// document, runs, output, kernel session records, history, and its mark as being deleted.
    /// Its panes left their views when the deletion was asked for; any that shows it still goes
    /// first. Its document's subscribers are told (`unsubscribed`, `DELETED`).
    pub fn finish_deletion(&mut self, id: SurfaceId, plan: &mut Plan) {
        self.deleting.remove(&id);
        let views = match self.without_panes_of(id) {
            Ok(views) => views,
            Err(error) => {
                // Removing panes from a canonical tree cannot fail. Should it, the store would
                // refuse the deletion: it is left to the next start, which tries again.
                tracing::error!(%error, "a surface still shown in a view is not deleted");
                return;
            }
        };
        let Some(surface) = self.surfaces.remove(&id) else { return };
        self.store_views(views, plan);
        plan.write(Write::DeleteSurface(id, surface.revision));
        self.documents.remove(&surface.document);
        self.batches.retain(|_, batch| batch.document != surface.document);
        let removed: Vec<KernelSessionId> = self
            .kernels
            .iter()
            .filter(|(_, entry)| match entry {
                KernelEntry::Live(kernel) => kernel.session().surface() == id,
                KernelEntry::Stored(record) => record.info.surface == id,
            })
            .map(|(kernel, _)| *kernel)
            .collect();
        for kernel in &removed {
            self.kernels.remove(kernel);
        }
        self.changes.deleted_documents.push(surface.document);
        // Its kernel sessions leave the kernel session subscription (client 2.3).
        self.changes.removed_kernels.extend(removed);
    }
    // --- archived views (spec §3.10: 7 days *(tunable)*) ----------------------------------------

    fn archive_ms(&self) -> u64 {
        u64::try_from(self.tunables.view_archive.as_millis()).unwrap_or(u64::MAX)
    }

    /// When the earliest closed view has been archived for [`super::Tunables::view_archive`].
    #[must_use]
    pub fn archive_due(&self) -> Option<Timestamp> {
        let keep = self.archive_ms();
        self.views
            .values()
            .filter_map(|view| view.archived_at)
            .map(|at| Timestamp(at.0.saturating_add(keep)))
            .min()
    }

    /// Deletes the views closed at least [`super::Tunables::view_archive`] before `now`, with
    /// their panes and the drafts no other view holds (spec §3.10). Returns whether it planned
    /// anything.
    pub fn prune_archived(&mut self, plan: &mut Plan, now: Now) -> bool {
        let keep = self.archive_ms();
        let due: Vec<ViewId> = self
            .views
            .values()
            .filter(|view| {
                view.archived_at.is_some_and(|at| at.0.saturating_add(keep) <= now.wall.0)
            })
            .map(|view| view.id)
            .collect();
        for id in &due {
            let Some(view) = self.views.remove(id) else { continue };
            // The view's row first: the workspace's stored views must be the ones it lists.
            plan.write(Write::DeleteView(view.id, view.revision));
            if let Some(workspace) = self.workspaces.get_mut(&view.workspace) {
                let expected = workspace.revision;
                workspace.views.retain(|listed| *listed != view.id);
                workspace.revision += 1;
                plan.write(Write::UpdateWorkspace(workspace.clone(), expected));
            }
            tracing::info!(view = %view.id, "a view archived for its time is deleted");
        }
        !due.is_empty()
    }
}

#[cfg(test)]
#[path = "workbench_tests.rs"]
mod tests;
