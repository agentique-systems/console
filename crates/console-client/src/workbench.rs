//! Typed requests for workspaces, views, layouts, surfaces, and the kernel lifecycle (spec §3.9,
//! §3.10, §7.3): each one builds its request, sends it with [`Client::request`], and decodes the
//! reply into the domain's types, checked.
//!
//! Lists are read whole: every page, in the daemon's order (ID order), at most [`MAX_PAGES`]
//! pages, so a daemon that says `more` for ever cannot keep a caller in a loop.
//!
//! A layout transaction is checked before it is sent
//! (`console_protocol::client::apply_layout_request`): a layout outside the canonical form, or
//! too large or too deep to decode, is refused here as `UNSUPPORTED`, as the daemon would.

use console_domain::ids::{KernelSessionId, PaneId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::{KernelSessionInfo, Profile, TerminalSize};
use console_domain::workspace::{LayoutNode, Surface, View, Workspace};
use console_protocol::client::{Reply, apply_layout_request, pb};
use console_protocol::common::convert::optional_id_bytes;
use console_protocol::common::{ConvertError, ErrorCode, RemoteError, WireId, pb as common_pb};

use crate::client::{Answer, Client, Request};
use crate::error::ClientError;

/// Pages of one list read at most *(tunable)*.
pub const MAX_PAGES: usize = 64;

fn unexpected(expected: Reply) -> ClientError {
    ClientError::UnexpectedReply { expected }
}

fn done(answer: Answer) -> Result<(), ClientError> {
    match answer {
        Answer::Done(_) => Ok(()),
        _ => Err(unexpected(Reply::Done)),
    }
}

fn workspace(answer: Answer) -> Result<Workspace, ClientError> {
    match answer {
        Answer::Workspace(workspace) => {
            Workspace::try_from(workspace).map_err(ClientError::Malformed)
        }
        _ => Err(unexpected(Reply::Workspace)),
    }
}

fn view(answer: Answer) -> Result<View, ClientError> {
    match answer {
        Answer::View(view) => View::try_from(view).map_err(ClientError::Malformed),
        _ => Err(unexpected(Reply::View)),
    }
}

fn surface(answer: Answer) -> Result<Surface, ClientError> {
    match answer {
        Answer::Surface(surface) => Surface::try_from(surface).map_err(ClientError::Malformed),
        _ => Err(unexpected(Reply::Surface)),
    }
}

fn kernel_session(answer: Answer) -> Result<KernelSessionInfo, ClientError> {
    match answer {
        Answer::KernelSession(info) => {
            KernelSessionInfo::try_from(info).map_err(ClientError::Malformed)
        }
        _ => Err(unexpected(Reply::KernelSession)),
    }
}

fn wire_ids<T: WireId>(ids: &[T]) -> Vec<Vec<u8>> {
    ids.iter().map(|id| id.to_wire()).collect()
}

/// Every item of a paged list (client.md "Paging"): `page(after)` sends one request and returns
/// its items and whether more follow; `after` is the wire ID of the last item received.
fn all_pages<T>(
    mut page: impl FnMut(Vec<u8>) -> Result<(Vec<T>, bool), ClientError>,
    wire_id: impl Fn(&T) -> &[u8],
) -> Result<Vec<T>, ClientError> {
    let mut items = Vec::new();
    let mut after = Vec::new();
    for _ in 0..MAX_PAGES {
        let (mut got, more) = page(after.clone())?;
        let last = got.last().map(|item| wire_id(item).to_vec());
        items.append(&mut got);
        match last {
            Some(last) if more => after = last,
            _ => return Ok(items),
        }
    }
    Ok(items)
}

/// Decodes every item, or fails with the first that does not decode.
fn decode_all<W, T>(items: Vec<W>) -> Result<Vec<T>, ClientError>
where
    T: TryFrom<W, Error = ConvertError>,
{
    items.into_iter().map(T::try_from).collect::<Result<_, _>>().map_err(ClientError::Malformed)
}

impl Client {
    // --- queries (spec §7.3) --------------------------------------------------------------------

    /// Every workspace, in the daemon's order.
    pub fn list_workspaces(&self) -> Result<Vec<Workspace>, ClientError> {
        let wire = all_pages(
            |after| match self
                .request(Request::ListWorkspaces(pb::ListWorkspaces { after, limit: 0 }))?
            {
                Answer::Workspaces(page) => Ok((page.workspaces, page.more)),
                _ => Err(unexpected(Reply::Workspaces)),
            },
            |workspace: &common_pb::Workspace| &workspace.id,
        )?;
        decode_all(wire)
    }

    /// Every view of `workspace`, closed (archived) ones included.
    pub fn list_views(&self, workspace: WorkspaceId) -> Result<Vec<View>, ClientError> {
        let wire = all_pages(
            |after| {
                let request = pb::ListViews { workspace: workspace.to_wire(), after, limit: 0 };
                match self.request(Request::ListViews(request))? {
                    Answer::Views(page) => Ok((page.views, page.more)),
                    _ => Err(unexpected(Reply::Views)),
                }
            },
            |view: &common_pb::View| &view.id,
        )?;
        decode_all(wire)
    }

    /// Every surface.
    pub fn list_surfaces(&self) -> Result<Vec<Surface>, ClientError> {
        let wire = all_pages(
            |after| match self
                .request(Request::ListSurfaces(pb::ListSurfaces { after, limit: 0 }))?
            {
                Answer::Surfaces(page) => Ok((page.surfaces, page.more)),
                _ => Err(unexpected(Reply::Surfaces)),
            },
            |surface: &common_pb::Surface| &surface.id,
        )?;
        decode_all(wire)
    }

    /// Every kernel session the daemon holds, detached ones included (spec §3.1).
    pub fn list_kernel_sessions(&self) -> Result<Vec<KernelSessionInfo>, ClientError> {
        let wire = all_pages(
            |after| {
                let request = pb::ListKernelSessions { after, limit: 0 };
                match self.request(Request::ListKernelSessions(request))? {
                    Answer::KernelSessions(page) => Ok((page.kernel_sessions, page.more)),
                    _ => Err(unexpected(Reply::KernelSessions)),
                }
            },
            |info: &common_pb::KernelSessionInfo| &info.id,
        )?;
        decode_all(wire)
    }

    /// Every profile (spec §10.6), in the daemon's order.
    pub fn list_profiles(&self) -> Result<Vec<Profile>, ClientError> {
        let wire = all_pages(
            |after| match self
                .request(Request::ListProfiles(pb::ListProfiles { after, limit: 0 }))?
            {
                Answer::Profiles(page) => Ok((page.profiles, page.more)),
                _ => Err(unexpected(Reply::Profiles)),
            },
            |profile: &common_pb::Profile| &profile.id,
        )?;
        decode_all(wire)
    }

    /// A pane's input draft (spec §3.3); empty when it has none.
    pub fn get_pane_draft(&self, view: ViewId, pane: PaneId) -> Result<String, ClientError> {
        let request = pb::GetPaneDraft { view: view.to_wire(), pane: pane.to_wire() };
        match self.request(Request::GetPaneDraft(request))? {
            Answer::PaneDraft(draft) => Ok(draft.draft),
            _ => Err(unexpected(Reply::PaneDraft)),
        }
    }

    // --- workspaces (spec §2.1, §3.10) ---------------------------------------------------------

    /// Creates a workspace without views or roots.
    pub fn create_workspace(&self, name: &str) -> Result<Workspace, ClientError> {
        let request = pb::CreateWorkspace { name: name.to_owned(), roots: Vec::new() };
        workspace(self.request(Request::CreateWorkspace(request))?)
    }

    /// Renames a workspace at `revision` (`STALE_REVISION` for another one).
    pub fn rename_workspace(
        &self,
        workspace_id: WorkspaceId,
        revision: u64,
        name: &str,
    ) -> Result<Workspace, ClientError> {
        let request = pb::RenameWorkspace {
            workspace: workspace_id.to_wire(),
            expected_revision: revision,
            name: name.to_owned(),
        };
        workspace(self.request(Request::RenameWorkspace(request))?)
    }

    /// Deletes a workspace and its views (spec §3.10 "Delete workspace"), ending exactly
    /// `end_kernels`: each must be the live kernel of a surface the deletion leaves shown in no
    /// open view (`PERMISSION_DENIED` otherwise, and nothing changes).
    pub fn delete_workspace(
        &self,
        workspace_id: WorkspaceId,
        revision: u64,
        end_kernels: &[KernelSessionId],
    ) -> Result<(), ClientError> {
        let request = pb::DeleteWorkspace {
            workspace: workspace_id.to_wire(),
            expected_revision: revision,
            end_kernels: wire_ids(end_kernels),
        };
        done(self.request(Request::DeleteWorkspace(request))?)
    }

    // --- views and layouts (spec §3.9, §3.10) --------------------------------------------------

    /// Appends a view with `layout` (checked first) to the workspace. Starts no kernel.
    pub fn create_view(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        layout: Option<&LayoutNode>,
    ) -> Result<View, ClientError> {
        if let Some(layout) = layout {
            layout.validate().map_err(|error| refused(&error.to_string()))?;
        }
        let request = pb::CreateView {
            workspace: workspace_id.to_wire(),
            name: name.to_owned(),
            layout: layout.map(Into::into),
        };
        view(self.request(Request::CreateView(request))?)
    }

    /// Renames a view at `revision`.
    pub fn rename_view(
        &self,
        view_id: ViewId,
        revision: u64,
        name: &str,
    ) -> Result<View, ClientError> {
        let request = pb::RenameView {
            view: view_id.to_wire(),
            expected_revision: revision,
            name: name.to_owned(),
        };
        view(self.request(Request::RenameView(request))?)
    }

    /// Closes (archives) a view (spec §3.10 "Close view"), ending exactly `end_kernels` (as for
    /// [`Client::delete_workspace`]). The closed view, reopenable for 7 days.
    pub fn close_view(
        &self,
        view_id: ViewId,
        revision: u64,
        end_kernels: &[KernelSessionId],
    ) -> Result<View, ClientError> {
        let request = pb::CloseView {
            view: view_id.to_wire(),
            expected_revision: revision,
            end_kernels: wire_ids(end_kernels),
        };
        view(self.request(Request::CloseView(request))?)
    }

    /// Reopens a closed view: its panes and their drafts are as they were.
    pub fn reopen_view(&self, view_id: ViewId, revision: u64) -> Result<View, ClientError> {
        let request = pb::ReopenView { view: view_id.to_wire(), expected_revision: revision };
        view(self.request(Request::ReopenView(request))?)
    }

    /// One layout transaction (spec §3.9): replaces the view's layout at `revision`; `None`
    /// leaves it without panes. The layout is checked first and refused here (`UNSUPPORTED`) when
    /// the daemon would refuse it. `STALE_REVISION` for another revision: refresh and retry
    /// once. Never starts, suspends, or ends a kernel session.
    pub fn apply_layout(
        &self,
        view_id: ViewId,
        revision: u64,
        layout: Option<&LayoutNode>,
    ) -> Result<View, ClientError> {
        let request = apply_layout_request(view_id, revision, layout)
            .map_err(|error| refused(&error.to_string()))?;
        view(self.request(Request::ApplyLayout(request))?)
    }

    // --- surfaces (spec §2.1, §3.10) ------------------------------------------------------------

    /// Creates a notebook surface and its empty document from `profile`. Starts no kernel.
    pub fn create_surface(&self, profile: ProfileId, title: &str) -> Result<Surface, ClientError> {
        let request = pb::CreateSurface { profile: profile.to_wire(), title: title.to_owned() };
        surface(self.request(Request::CreateSurface(request))?)
    }

    /// Deletes a surface with its document and history (spec §3.10 "Delete surface"). Its
    /// kernel must have ended, or be `end_kernel`, which is ended (`BUSY` otherwise). The answer
    /// comes once the surface is gone, with every pane that showed it.
    pub fn delete_surface(
        &self,
        surface_id: SurfaceId,
        revision: u64,
        end_kernel: Option<KernelSessionId>,
    ) -> Result<(), ClientError> {
        let request = pb::DeleteSurface {
            surface: surface_id.to_wire(),
            expected_revision: revision,
            end_kernel: optional_id_bytes(end_kernel),
        };
        done(self.request(Request::DeleteSurface(request))?)
    }

    // --- the kernel lifecycle (spec §3.10, §6.6) ------------------------------------------------

    /// Starts a kernel session on a surface without a live one, from its profile's launch spec,
    /// at `size` (`None`: the daemon's default).
    pub fn start_kernel(
        &self,
        surface_id: SurfaceId,
        size: Option<TerminalSize>,
    ) -> Result<KernelSessionInfo, ClientError> {
        let request = pb::StartKernel {
            surface: surface_id.to_wire(),
            size: size.map(Into::into),
            cwd: None,
        };
        kernel_session(self.request(Request::StartKernel(request))?)
    }

    /// Ends the surface's live kernel, if any, and starts a new kernel session on the same
    /// surface (spec §3.10 "Restart kernel"); the daemon adds the "Kernel restarted" cell.
    pub fn restart_kernel(
        &self,
        surface_id: SurfaceId,
        size: Option<TerminalSize>,
    ) -> Result<KernelSessionInfo, ClientError> {
        let request =
            pb::RestartKernel { surface: surface_id.to_wire(), size: size.map(Into::into) };
        kernel_session(self.request(Request::RestartKernel(request))?)
    }

    /// Ends a kernel session: gracefully, then forced (spec §3.10 "End kernel", §6.7).
    pub fn end_kernel(&self, kernel: KernelSessionId) -> Result<(), ClientError> {
        let request = pb::EndKernel { kernel_session: kernel.to_wire() };
        done(self.request(Request::EndKernel(request))?)
    }
}

/// A request refused on this side, before anything was sent: the daemon would refuse it too.
fn refused(why: &str) -> ClientError {
    ClientError::Remote(RemoteError::new(ErrorCode::Unsupported, format!("invalid layout: {why}")))
}

#[cfg(test)]
#[path = "workbench_tests.rs"]
mod tests;
