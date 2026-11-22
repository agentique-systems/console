//! The client requests the notebook serves (spec §3.6, §3.10, §7.3): the queries, document
//! operations, kernel operations, and the workspace, view, layout, and surface operations
//! (`super::workbench`). Every other request is answered by the hub, or `UNSUPPORTED`.
//!
//! Every handler checks before it changes anything, so a refused request changes nothing.

use console_domain::batch::RunBatch;
use console_domain::document::{CellKind, Document, NewCell};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::{KernelLevel, KernelState, TerminalSize};
use console_domain::output::OutputSource;
use console_domain::run::{RunMarks, RunOrigin, RunStatus};
use console_domain::workspace::{ScrollAnchor, Surface, validate_draft};
use console_protocol::client::{
    ResolvedLink, RunCellsRequest, RunbookImport, pb, resolve_link_query, take_page,
    translate_path_query,
};
use console_protocol::common::convert::{
    ConvertError, WireId, clipboard_policy_from_wire, id, optional_id, optional_path,
};
use console_protocol::common::{ErrorCode, RemoteError, STREAM_TARGET_LEN, pb as common_pb};
use console_store::NewHistoryEntry;
use prost::Message;

use super::{Kernel, Notebook, Now, Plan, document_error};
use crate::storage::Write;

type Request = pb::client_message::Body;
type Answer = pb::server_message::Body;

/// The outcome of a request the notebook serves: the answer, and what must be durable before
/// it is sent.
pub type Served = Result<(Answer, Plan), RemoteError>;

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

fn parse<T: WireId>(field: &'static str, bytes: &[u8]) -> Result<T, RemoteError> {
    id(field, bytes).map_err(malformed)
}

/// A page of items in ID order after `after` (empty: from the start), within one frame
/// (`client::take_page`).
fn page<K: Ord + WireId + Copy, T, W: Message>(
    items: impl IntoIterator<Item = (K, T)>,
    after: &[u8],
    limit: u32,
    convert: impl Fn(T) -> Result<W, RemoteError>,
) -> Result<(Vec<W>, bool), RemoteError> {
    let after: Option<K> = optional_id("after", after).map_err(malformed)?;
    let mut wire = Vec::new();
    for (key, item) in items {
        if after.is_some_and(|after| key <= after) {
            continue;
        }
        wire.push(convert(item)?);
    }
    Ok(take_page(wire, limit as usize, STREAM_TARGET_LEN))
}

/// A requested terminal size, clamped into the bounds (spec §7.6); the default when absent.
fn size(requested: Option<&common_pb::TerminalSize>, default: TerminalSize) -> TerminalSize {
    requested.map_or(default, |size| TerminalSize::clamped(size.cols, size.rows))
}

impl Notebook {
    /// Serves `request` if the notebook serves it; `None` otherwise.
    pub fn serve(&mut self, request: &Request, now: Now) -> Option<Served> {
        let served = match request {
            Request::ListWorkspaces(list) => self.list_workspaces(list),
            Request::ListViews(list) => self.list_views(list),
            Request::ListSurfaces(list) => self.list_surfaces(list),
            Request::ListKernelSessions(list) => self.list_kernel_sessions(list),
            Request::ListProfiles(list) => self.list_profiles(list),
            Request::CreateWorkspace(create) => self.create_workspace(create),
            Request::RenameWorkspace(rename) => self.rename_workspace(rename),
            Request::DeleteWorkspace(delete) => self.delete_workspace(delete, now),
            Request::CreateView(create) => self.create_view(create),
            Request::RenameView(rename) => self.rename_view(rename),
            Request::CloseView(close) => self.close_view(close, now),
            Request::ReopenView(reopen) => self.reopen_view(reopen),
            Request::ApplyLayout(apply) => self.apply_layout(apply),
            Request::CreateSurface(create) => self.create_surface(create),
            Request::RenameSurface(rename) => self.rename_surface(rename),
            Request::DeleteSurface(delete) => self.delete_surface(delete, now),
            Request::SetPaneState(state) => self.set_pane_state(state),
            Request::InsertCell(insert) => self.insert_cell(insert),
            Request::EditCell(edit) => self.edit_cell(edit),
            Request::MoveCell(moved) => self.move_cell(moved),
            Request::DeleteCell(delete) => self.delete_cell(delete),
            Request::SubmitCommand(submit) => self.submit_command(submit, now),
            Request::RunCell(run) => self.run_cell(run, now),
            Request::InterruptRun(interrupt) => self.interrupt_run(interrupt),
            Request::CancelRun(cancel) => self.cancel_run(cancel, now),
            Request::ClearOutput(clear) => self.clear_output(clear),
            Request::StartKernel(start) => self.start_kernel_request(start, now),
            Request::RestartKernel(restart) => self.restart_kernel_request(restart, now),
            Request::EndKernel(end) => self.end_kernel_request(end, now),
            // Client protocol 2.3 (contract C-2.3).
            Request::SetRunMarks(marks) => self.set_run_marks(marks),
            Request::RunCells(batch) => self.run_cells(batch, now),
            Request::ImportRunbook(import) => self.import_runbook(import),
            Request::GetWorkspaceSettings(get) => self.get_workspace_settings(get),
            Request::SetWorkspaceSettings(set) => self.set_workspace_settings(set),
            Request::SetDefaultProfile(set) => self.set_default_profile(set),
            Request::TranslatePath(translate) => self.translate_path(translate),
            Request::ResolveLink(resolve) => self.resolve_link(resolve),
            // Typed output items arrive through CROP (host protocol 1.3), which this daemon does
            // not serve yet: a client of 2.3 gets UNSUPPORTED, and nothing changes.
            Request::FetchItem(_) | Request::FetchAsset(_) => {
                Err(RemoteError::new(ErrorCode::Unsupported, "this daemon does not serve it yet"))
            }
            _ => return None,
        };
        Some(served)
    }

    // --- queries ----------------------------------------------------------------------------

    fn list_workspaces(&self, list: &pb::ListWorkspaces) -> Served {
        let items = self.workspaces.iter().map(|(id, w)| (*id, w));
        let (workspaces, more) = page(items, &list.after, list.limit, |w| {
            common_pb::Workspace::try_from(w).map_err(internal)
        })?;
        Ok((Answer::Workspaces(pb::Workspaces { workspaces, more }), Plan::default()))
    }

    fn list_views(&self, list: &pb::ListViews) -> Served {
        let workspace: WorkspaceId = parse("workspace", &list.workspace)?;
        if !self.workspaces.contains_key(&workspace) {
            return Err(not_found("workspace"));
        }
        // ID order, like every list (client.md "Paging"); the sidebar order is the workspace's.
        let mut views: Vec<_> = self.views_of(workspace);
        views.sort_by_key(|view| view.id);
        let items = views.into_iter().map(|view| (view.id, view));
        let (views, more) =
            page(items, &list.after, list.limit, |view| Ok(common_pb::View::from(view)))?;
        Ok((Answer::Views(pb::Views { views, more }), Plan::default()))
    }

    fn list_surfaces(&self, list: &pb::ListSurfaces) -> Served {
        let items = self.surfaces.iter().map(|(id, s)| (*id, s));
        let (surfaces, more) =
            page(items, &list.after, list.limit, |s| Ok(common_pb::Surface::from(s)))?;
        Ok((Answer::Surfaces(pb::Surfaces { surfaces, more }), Plan::default()))
    }

    fn list_kernel_sessions(&self, list: &pb::ListKernelSessions) -> Served {
        let items = self.kernels.iter().map(|(id, entry)| (*id, entry.info()));
        let (kernel_sessions, more) = page(items, &list.after, list.limit, |info| {
            common_pb::KernelSessionInfo::try_from(&info).map_err(internal)
        })?;
        Ok((Answer::KernelSessions(pb::KernelSessions { kernel_sessions, more }), Plan::default()))
    }

    fn list_profiles(&self, list: &pb::ListProfiles) -> Served {
        let items = self.profiles.iter().map(|(id, p)| (*id, p));
        let (profiles, more) = page(items, &list.after, list.limit, |p| {
            common_pb::Profile::try_from(p).map_err(internal)
        })?;
        // Client 2.3: empty means none.
        let default_profile = self.default_profile.map(|p| p.to_wire()).unwrap_or_default();
        Ok((Answer::Profiles(pb::Profiles { profiles, more, default_profile }), Plan::default()))
    }

    // --- surfaces and panes -----------------------------------------------------------------

    fn create_surface(&mut self, create: &pb::CreateSurface) -> Served {
        let profile: ProfileId = parse("profile", &create.profile)?;
        if !self.profiles.contains_key(&profile) {
            return Err(not_found("profile"));
        }
        let surface =
            Surface::new(SurfaceId::new(), create.title.clone(), DocumentId::new(), profile)
                .map_err(|e| RemoteError::new(ErrorCode::Unsupported, e.to_string()))?;
        let mut plan = Plan::default();
        plan.write(Write::InsertSurface(surface.clone()));
        let document = console_domain::document::Document::new(surface.document, surface.id);
        self.documents.insert(document.id(), document);
        let answer = Answer::Surface(common_pb::Surface::from(&surface));
        self.surfaces.insert(surface.id, surface);
        Ok((answer, plan))
    }

    fn rename_surface(&mut self, rename: &pb::RenameSurface) -> Served {
        let id: SurfaceId = parse("surface", &rename.surface)?;
        if self.deleting.contains(&id) {
            return Err(busy("the surface is being deleted"));
        }
        let surface = self.surfaces.get_mut(&id).ok_or_else(|| not_found("surface"))?;
        let expected = surface.revision;
        surface.rename(rename.expected_revision, rename.title.clone()).map_err(|e| match e {
            console_domain::workspace::EditError::StaleRevision { .. } => {
                RemoteError::new(ErrorCode::StaleRevision, e.to_string())
            }
            other => RemoteError::new(ErrorCode::Unsupported, other.to_string()),
        })?;
        let mut plan = Plan::default();
        plan.write(Write::UpdateSurface(surface.clone(), expected));
        Ok((Answer::Surface(common_pb::Surface::from(&*surface)), plan))
    }

    fn set_pane_state(&mut self, state: &pb::SetPaneState) -> Served {
        let view_id: ViewId = parse("view", &state.view)?;
        let pane: PaneId = parse("pane", &state.pane)?;
        let scroll = match &state.scroll {
            None => None,
            Some(anchor) => Some(ScrollAnchor {
                cell: parse::<CellId>("scroll.cell", &anchor.cell)?,
                line: anchor.line,
            }),
        };
        if let Some(draft) = &state.draft {
            validate_draft(draft)
                .map_err(|e| RemoteError::new(ErrorCode::QuotaExceeded, e.to_string()))?;
        }
        let view = self.views.get_mut(&view_id).ok_or_else(|| not_found("view"))?;
        view.set_pane_state(pane, scroll, state.follow).map_err(|_| not_found("pane"))?;
        let stored = view
            .layout
            .as_ref()
            .and_then(|layout| layout.pane(pane))
            .cloned()
            .ok_or_else(|| not_found("pane"))?;
        let mut plan = Plan::default();
        plan.write(Write::PaneState(view_id, stored));
        if let Some(draft) = &state.draft {
            plan.write(Write::PaneDraft(pane, draft.clone()));
        }
        Ok((Answer::Done(pb::Done {}), plan))
    }

    // --- documents (spec §3.6) --------------------------------------------------------------

    fn document_id(&self, bytes: &[u8]) -> Result<DocumentId, RemoteError> {
        let document: DocumentId = parse("document", bytes)?;
        if self.documents.contains_key(&document) {
            Ok(document)
        } else {
            Err(not_found("document"))
        }
    }

    /// The answer that reports a cell after its change. Built after the change, so it never
    /// fails the request: a change that was made is always planned (an impossible miss is
    /// answered `INTERNAL`, with the change kept).
    fn cell_answer(&self, document: DocumentId, cell: CellId) -> Answer {
        match self.documents.get(&document).and_then(|doc| doc.cell(cell)) {
            Some(cell) => Answer::Cell(common_pb::Cell::from(cell)),
            None => Answer::Error(internal("the cell is gone").into()),
        }
    }

    /// The answer that reports a run after its change (see [`Notebook::cell_answer`]).
    fn run_answer(&self, document: DocumentId, run: RunId) -> Answer {
        let run = self.documents.get(&document).and_then(|doc| doc.run(run));
        match run.map(common_pb::Run::try_from) {
            Some(Ok(run)) => Answer::Run(run),
            Some(Err(error)) => Answer::Error(internal(error).into()),
            None => Answer::Error(internal("the run is gone").into()),
        }
    }

    fn insert_cell(&mut self, insert: &pb::InsertCell) -> Served {
        let document = self.document_id(&insert.document)?;
        let after: Option<CellId> = optional_id("after", &insert.after).map_err(malformed)?;
        let content = match &insert.content {
            Some(pb::insert_cell::Content::Command(text)) => NewCell::Command(text.clone()),
            Some(pb::insert_cell::Content::Markdown(text)) => NewCell::Markdown(text.clone()),
            None => return Err(malformed(ConvertError::Missing("content"))),
        };
        let cell = CellId::new();
        let mut plan = Plan::default();
        self.change_document(&mut plan, document, |doc| doc.insert_cell(cell, after, content))
            .map_err(|e| document_error(&e))?;
        Ok((self.cell_answer(document, cell), plan))
    }

    fn edit_cell(&mut self, edit: &pb::EditCell) -> Served {
        let document = self.document_id(&edit.document)?;
        let cell: CellId = parse("cell", &edit.cell)?;
        let mut plan = Plan::default();
        let text = edit.text.clone();
        self.change_document(&mut plan, document, |doc| {
            doc.edit_cell(cell, edit.expected_revision, text)
        })
        .map_err(|e| document_error(&e))?;
        Ok((self.cell_answer(document, cell), plan))
    }

    fn move_cell(&mut self, moved: &pb::MoveCell) -> Served {
        let document = self.document_id(&moved.document)?;
        let cell: CellId = parse("cell", &moved.cell)?;
        let after: Option<CellId> = optional_id("after", &moved.after).map_err(malformed)?;
        let mut plan = Plan::default();
        self.change_document(&mut plan, document, |doc| doc.move_cell(cell, after))
            .map_err(|e| document_error(&e))?;
        Ok((Answer::Done(pb::Done {}), plan))
    }

    fn delete_cell(&mut self, delete: &pb::DeleteCell) -> Served {
        let document = self.document_id(&delete.document)?;
        let cell: CellId = parse("cell", &delete.cell)?;
        if self.takes_lines(cell) {
            return Err(busy("the cell still takes output"));
        }
        let mut plan = Plan::default();
        self.change_document(&mut plan, document, |doc| {
            doc.delete_cell(cell, delete.expected_revision)
        })
        .map_err(|e| document_error(&e))?;
        Ok((Answer::Done(pb::Done {}), plan))
    }

    /// The live kernel session bound to the surface that owns `document`.
    fn live_kernel_of(&self, document: DocumentId) -> Result<KernelSessionId, RemoteError> {
        let surface = self.documents.get(&document).map(|doc| doc.surface());
        let kernel = surface.and_then(|s| self.surfaces.get(&s)).and_then(|s| s.kernel);
        kernel
            .filter(|id| self.kernel(*id).is_some_and(|k| k.session().state().is_live()))
            .ok_or_else(|| busy("the surface has no live kernel"))
    }

    /// Queues `run` on `kernel` (spec §3.6) after `change` put it into the document, records it
    /// in the history (spec §3.3), and hands it over if the kernel is idle.
    fn queue_run(
        &mut self,
        document: DocumentId,
        kernel: KernelSessionId,
        run: RunId,
        now: Now,
        change: impl FnOnce(
            &mut console_domain::document::Document,
        ) -> Result<
            console_domain::document::Delta,
            console_domain::document::DocumentError,
        >,
    ) -> Served {
        let mut plan = Plan::default();
        self.queue_one(&mut plan, document, kernel, run, now, change)?;
        self.dispatch(kernel, &mut plan);
        Ok((self.run_answer(document, run), plan))
    }

    /// Queues `run` on `kernel` after `change` put it into the document, in `plan`, and records
    /// it in the history (spec §3.3). On error nothing changed.
    fn queue_one(
        &mut self,
        plan: &mut Plan,
        document: DocumentId,
        kernel: KernelSessionId,
        run: RunId,
        now: Now,
        change: impl FnOnce(
            &mut console_domain::document::Document,
        ) -> Result<
            console_domain::document::Delta,
            console_domain::document::DocumentError,
        >,
    ) -> Result<(), RemoteError> {
        let session = self.kernel_mut_for_queue(kernel)?;
        session.submit(run).map_err(|e| busy(&e.to_string()))?;
        if let Err(error) = self.change_document(plan, document, change) {
            if let Ok(session) = self.kernel_mut_for_queue(kernel) {
                let _ = session.cancel(run);
            }
            return Err(document_error(&error));
        }
        // The change is made: what follows is planned whatever happens.
        let doc = self.documents.get(&document);
        let text = doc.and_then(|doc| doc.run(run)).map(|r| r.submitted_text.clone());
        let surface = doc.map(Document::surface);
        let (Some(text), Some(surface)) = (text, surface) else {
            tracing::error!(%run, "a queued run is gone from its document");
            return Ok(());
        };
        let cwd: Option<EnvPath> = self.kernel(kernel).and_then(|k| k.session().cwd().cloned());
        plan.write(Write::AddHistory(NewHistoryEntry {
            run,
            surface,
            workspace: self.workspace_of(surface),
            text,
            cwd,
            submitted_at: now.wall,
        }));
        Ok(())
    }

    fn kernel_mut_for_queue(
        &mut self,
        kernel: KernelSessionId,
    ) -> Result<&mut console_domain::kernel::KernelSession, RemoteError> {
        match self.kernels.get_mut(&kernel) {
            Some(super::KernelEntry::Live(live)) => Ok(live.session_mut()),
            _ => Err(busy("the surface has no live kernel")),
        }
    }

    fn submit_command(&mut self, submit: &pb::SubmitCommand, now: Now) -> Served {
        let document = self.document_id(&submit.document)?;
        let kernel = self.live_kernel_of(document)?;
        let (cell, run) = (CellId::new(), RunId::new());
        let text = submit.text.clone();
        self.queue_run(document, kernel, run, now, |doc| {
            doc.append_command(cell, run, kernel, text, RunOrigin::User)
        })
    }

    fn run_cell(&mut self, request: &pb::RunCell, now: Now) -> Served {
        let document = self.document_id(&request.document)?;
        let cell: CellId = parse("cell", &request.cell)?;
        let kernel = self.live_kernel_of(document)?;
        let run = RunId::new();
        let expected = request.expected_revision;
        self.queue_run(document, kernel, run, now, |doc| {
            doc.run_cell(cell, expected, run, kernel, RunOrigin::User)
        })
    }

    fn interrupt_run(&mut self, interrupt: &pb::InterruptRun) -> Served {
        let document = self.document_id(&interrupt.document)?;
        let run: RunId = parse("run", &interrupt.run)?;
        if self.documents.get(&document).and_then(|doc| doc.run(run)).is_none() {
            return Err(not_found("run"));
        }
        let kernel = self.executing(run).ok_or_else(|| busy("the run is not running"))?;
        if self.waits_for_host(kernel) {
            return Err(busy("the kernel's host is not reconnected yet"));
        }
        // After the work queued before it: the run's `submit_run` may still be in the queue.
        let mut plan = Plan::after_queued_work();
        plan.effect(super::Effect::Host {
            kernel,
            request: super::HostRequest::Command(console_protocol::host::HostCommand::Interrupt(
                run,
            )),
        });
        Ok((Answer::Done(pb::Done {}), plan))
    }

    fn cancel_run(&mut self, cancel: &pb::CancelRun, now: Now) -> Served {
        let document = self.document_id(&cancel.document)?;
        let run: RunId = parse("run", &cancel.run)?;
        let kernel = self
            .documents
            .get(&document)
            .and_then(|doc| doc.run(run))
            .map(|run| run.kernel_session)
            .ok_or_else(|| not_found("run"))?;
        // Checked first, changed after: nothing fails once something is changed.
        let queued =
            self.kernel(kernel).is_some_and(|k| k.session().queued().any(|queued| queued == run));
        if !queued {
            return Err(busy("the run is not queued"));
        }
        if self.may_be_handed_over(kernel, run) {
            return Err(busy(
                "a queued run may have been handed to the kernel before the daemon \
                 restarted; try again once the kernel is reconnected",
            ));
        }
        let mut plan = Plan::default();
        self.change_document(&mut plan, document, |doc| doc.remove_run(run))
            .map_err(|e| document_error(&e))?;
        if let Ok(session) = self.kernel_mut_for_queue(kernel)
            && let Err(error) = session.cancel(run)
        {
            tracing::warn!(%run, %error, "a queued run was not withdrawn");
        }
        plan.write(Write::HistoryFinished(run, RunStatus::Interrupted, now.wall));
        // A cancelled run does not stop its batch; the batch may be done.
        self.settle_batches(&mut plan);
        Ok((Answer::Done(pb::Done {}), plan))
    }

    /// `clear_output` (spec §3.10 "Clear output"): removes the lines of finished runs and of
    /// output cells that take no more lines. A run in progress is refused (`BUSY`); in a larger
    /// scope, streams that still take lines are left alone.
    fn clear_output(&mut self, clear: &pb::ClearOutput) -> Served {
        use pb::clear_output::Scope;
        let scope =
            clear.scope.as_ref().ok_or_else(|| malformed(ConvertError::Missing("scope")))?;
        let mut targets: Vec<(DocumentId, OutputSource)> = Vec::new();
        let documents_of_surfaces = |surfaces: Vec<SurfaceId>| -> Vec<DocumentId> {
            surfaces.iter().filter_map(|s| self.surfaces.get(s)).map(|s| s.document).collect()
        };
        let documents = match scope {
            Scope::Run(run) => {
                let run: RunId = parse("run", run)?;
                let (document, finished) = self
                    .documents
                    .iter()
                    .find_map(|(id, doc)| doc.run(run).map(|r| (*id, r.is_finished())))
                    .ok_or_else(|| not_found("run"))?;
                if !finished {
                    return Err(busy("the run is not finished"));
                }
                targets.push((document, OutputSource::Run(run)));
                Vec::new()
            }
            Scope::Cell(cell) => {
                let cell: CellId = parse("cell", cell)?;
                let document = self
                    .documents
                    .iter()
                    .find_map(|(id, doc)| doc.cell(cell).map(|_| *id))
                    .ok_or_else(|| not_found("cell"))?;
                targets.extend(self.cell_streams(document, cell));
                Vec::new()
            }
            Scope::Surface(surface) => {
                let surface: SurfaceId = parse("surface", surface)?;
                if !self.surfaces.contains_key(&surface) {
                    return Err(not_found("surface"));
                }
                documents_of_surfaces(vec![surface])
            }
            Scope::Workspace(workspace) => {
                let workspace: WorkspaceId = parse("workspace", workspace)?;
                if !self.workspaces.contains_key(&workspace) {
                    return Err(not_found("workspace"));
                }
                let surfaces: Vec<SurfaceId> = self
                    .views_of(workspace)
                    .iter()
                    .flat_map(|view| view.panes().into_iter().map(|pane| pane.surface))
                    .collect();
                documents_of_surfaces(surfaces)
            }
        };
        for document in documents {
            let cells: Vec<CellId> = self
                .documents
                .get(&document)
                .map(|doc| doc.cells().iter().map(|cell| cell.id).collect())
                .unwrap_or_default();
            for cell in cells {
                targets.extend(self.cell_streams(document, cell));
            }
        }
        let mut plan = Plan::default();
        for (document, source) in targets {
            let Some(doc) = self.documents.get(&document) else { continue };
            let size = match source {
                OutputSource::Run(run) => doc.run(run).map(|run| run.output),
                OutputSource::Cell(cell) => {
                    doc.cell(cell).and_then(|c| c.output()).map(|o| o.output)
                }
            };
            let Some(size) = size else { continue };
            let lines = size.first_line < size.lines;
            if !lines && doc.item_count(source) == 0 {
                continue;
            }
            // Every target was checked above (finished, or sealed); the changes already made
            // must be planned whatever happens to the next one, so a refusal skips its target.
            // The clear takes the stream's items with its lines (client 2.3), and the reason
            // is recorded (`OutputSize.removed`).
            let cleared = self
                .change_document(&mut plan, document, |doc| doc.clear_output(source, size.lines));
            match cleared {
                Ok(()) if lines => plan.write(Write::ClearOutput(source, size.lines)),
                Ok(()) => {}
                Err(error) => tracing::warn!(?source, %error, "output that cannot be cleared"),
            }
        }
        Ok((Answer::Done(pb::Done {}), plan))
    }

    /// The streams of a cell whose lines may be removed: its finished runs, or its own output
    /// once it takes no more lines.
    fn cell_streams(&self, document: DocumentId, cell: CellId) -> Vec<(DocumentId, OutputSource)> {
        let Some(doc) = self.documents.get(&document) else { return Vec::new() };
        let Some(found) = doc.cell(cell) else { return Vec::new() };
        match &found.kind {
            CellKind::Command(command) => command
                .runs
                .iter()
                .filter(|run| doc.run(**run).is_some_and(|r| r.is_finished()))
                .map(|run| (document, OutputSource::Run(*run)))
                .collect(),
            _ if found.output().is_some_and(|o| o.sealed) => {
                vec![(document, OutputSource::Cell(cell))]
            }
            _ => Vec::new(),
        }
    }

    // --- kernels (spec §3.10) ---------------------------------------------------------------

    /// The answer that reports a kernel session after its change (see
    /// [`Notebook::cell_answer`]).
    fn kernel_answer(info: &console_domain::kernel::KernelSessionInfo) -> Answer {
        match common_pb::KernelSessionInfo::try_from(info) {
            Ok(info) => Answer::KernelSession(info),
            Err(error) => Answer::Error(internal(error).into()),
        }
    }

    fn start_kernel_request(&mut self, start: &pb::StartKernel, now: Now) -> Served {
        let surface: SurfaceId = parse("surface", &start.surface)?;
        let cwd = optional_path(start.cwd.clone()).map_err(malformed)?;
        let size = size(start.size.as_ref(), self.tunables.default_size);
        let (info, plan) = self.start_kernel(surface, size, cwd, now)?;
        Ok((Self::kernel_answer(&info), plan))
    }

    fn restart_kernel_request(&mut self, restart: &pb::RestartKernel, now: Now) -> Served {
        let surface: SurfaceId = parse("surface", &restart.surface)?;
        let size = size(restart.size.as_ref(), self.tunables.default_size);
        let (info, plan) = self.restart_kernel(surface, size, now)?;
        Ok((Self::kernel_answer(&info), plan))
    }

    fn end_kernel_request(&mut self, end: &pb::EndKernel, now: Now) -> Served {
        let kernel: KernelSessionId = parse("kernel_session", &end.kernel_session)?;
        let plan = self.end_kernel(kernel, now)?;
        Ok((Answer::Done(pb::Done {}), plan))
    }

    // --- client protocol 2.3 ----------------------------------------------------------------

    /// `set_run_marks` (spec §3.4 "pin run, bookmark", §10.3): replaces a run's marks on a run of
    /// any status; a repeat of the marks it has changes nothing. The store keeps the marked run's
    /// output for retention to remove last.
    fn set_run_marks(&mut self, request: &pb::SetRunMarks) -> Served {
        let document = self.document_id(&request.document)?;
        let run: RunId = parse("run", &request.run)?;
        let marks = RunMarks { pinned: request.pinned, bookmarked: request.bookmarked };
        let doc = self.documents.get_mut(&document).ok_or_else(|| not_found("document"))?;
        let mut plan = Plan::default();
        if let Some(delta) = doc.set_run_marks(run, marks).map_err(|e| document_error(&e))? {
            self.changes.deltas.push(std::sync::Arc::new(delta.clone()));
            plan.write(Write::Delta(delta));
        }
        Ok((self.run_answer(document, run), plan))
    }

    /// `run_cells` (spec §3.6 run all, run from here, run selection; client.md "Run batches"):
    /// one run of each cell, in order, queued in one transaction or not at all, and the batch
    /// kept for its rule (`super::batches`). Checked whole on a copy of the document first, so a
    /// refused batch changes nothing.
    fn run_cells(&mut self, request: &pb::RunCells, now: Now) -> Served {
        let batch = RunCellsRequest::try_from(request).map_err(malformed)?;
        let document = self.document_id(&request.document)?;
        let kernel = self.live_kernel_of(document)?;
        let session = self.kernel(kernel).map(Kernel::session);
        let takes_runs = session.is_some_and(|session| {
            session.level() != KernelLevel::Raw
                && matches!(
                    session.state(),
                    KernelState::Starting | KernelState::Idle | KernelState::Busy(_)
                )
        });
        if !takes_runs {
            return Err(busy("the surface's kernel takes no run batch (Raw level, or ending)"));
        }
        let runs: Vec<RunId> = batch.cells.iter().map(|_| RunId::new()).collect();
        let rule = RunBatch::new(runs.clone(), batch.continue_on_failure)
            .map_err(|e| RemoteError::new(ErrorCode::Unsupported, e.to_string()))?;
        let mut trial = self.documents.get(&document).ok_or_else(|| not_found("document"))?.clone();
        for ((cell, revision), run) in batch.cells.iter().zip(&runs) {
            trial
                .run_cell(*cell, *revision, *run, kernel, RunOrigin::User)
                .map_err(|e| document_error(&e))?;
        }
        // Checked: every change below applies, one delta per cell with nothing between them.
        let mut plan = Plan::default();
        for ((cell, revision), run) in batch.cells.iter().zip(&runs) {
            let (cell, revision, run) = (*cell, *revision, *run);
            let queued = self.queue_one(&mut plan, document, kernel, run, now, |doc| {
                doc.run_cell(cell, revision, run, kernel, RunOrigin::User)
            });
            if let Err(error) = queued {
                // Not after the check above; what was queued stays planned.
                tracing::error!(%run, ?error, "a run of a checked batch was refused");
                return Ok((
                    Answer::Error(internal("a run of the batch was refused").into()),
                    plan,
                ));
            }
        }
        plan.write(Write::InsertBatch(runs.clone(), batch.continue_on_failure));
        if let Some(first) = runs.first() {
            self.batches.insert(*first, super::Batch { document, rule });
        }
        self.dispatch(kernel, &mut plan);
        let runs = runs.iter().map(|run| run.to_wire()).collect();
        Ok((Answer::RunsQueued(pb::RunsQueued { runs }), plan))
    }

    /// `import_runbook` (spec §3.7, §12.2 "Runbooks"): a notebook surface from the profile and
    /// its document with the cells in order, command cells imported, in one transaction; nothing
    /// runs and no kernel starts (spec §3.6 "No hidden replay"). The surface is placed nowhere:
    /// the client shows it with a layout transaction.
    fn import_runbook(&mut self, request: &pb::ImportRunbook) -> Served {
        let import = RunbookImport::try_from(request).map_err(malformed)?;
        if !self.profiles.contains_key(&import.profile) {
            return Err(not_found("profile"));
        }
        let surface =
            Surface::new(SurfaceId::new(), import.title, DocumentId::new(), import.profile)
                .map_err(|e| RemoteError::new(ErrorCode::Unsupported, e.to_string()))?;
        let cells = import.cells.into_iter().map(|cell| (CellId::new(), cell)).collect();
        let document = Document::import(surface.document, surface.id, cells)
            .map_err(|e| document_error(&e))?;
        let mut plan = Plan::default();
        plan.write(Write::InsertSurfaceWith(surface.clone(), Box::new(document.clone())));
        self.documents.insert(document.id(), document);
        let answer = Answer::Surface(common_pb::Surface::from(&surface));
        self.surfaces.insert(surface.id, surface);
        Ok((answer, plan))
    }

    fn known_workspace(&self, bytes: &[u8]) -> Result<WorkspaceId, RemoteError> {
        let workspace: WorkspaceId = parse("workspace", bytes)?;
        if self.workspaces.contains_key(&workspace) {
            Ok(workspace)
        } else {
            Err(not_found("workspace"))
        }
    }

    /// `get_workspace_settings` (spec §10.6, §12.2).
    fn get_workspace_settings(&self, get: &pb::GetWorkspaceSettings) -> Served {
        let workspace = self.known_workspace(&get.workspace)?;
        let settings = common_pb::WorkspaceSettings::from(&self.settings_of(workspace));
        Ok((Answer::WorkspaceSettings(settings), Plan::default()))
    }

    /// `set_workspace_settings` (spec §10.6, §12.2): the settings at their next revision. The
    /// hub applies the new clipboard setting to the kernel sessions of the surfaces the
    /// workspace shows ("Settle on a setting change", `crate::hub::clipboard`) under the same
    /// lock, before any later request.
    fn set_workspace_settings(&mut self, set: &pb::SetWorkspaceSettings) -> Served {
        let workspace = self.known_workspace(&set.workspace)?;
        let clipboard = clipboard_policy_from_wire(set.clipboard).map_err(malformed)?;
        let mut settings = self.settings_of(workspace);
        settings.set(set.expected_revision, clipboard).map_err(|e| match e {
            console_domain::workspace::EditError::StaleRevision { .. } => {
                RemoteError::new(ErrorCode::StaleRevision, e.to_string())
            }
            other => RemoteError::new(ErrorCode::Unsupported, other.to_string()),
        })?;
        let mut plan = Plan::default();
        plan.write(Write::WorkspaceSettings(settings));
        self.settings.insert(workspace, settings);
        Ok((Answer::WorkspaceSettings(common_pb::WorkspaceSettings::from(&settings)), plan))
    }

    /// `set_default_profile` (spec §10.6 "any profile can be made the default").
    fn set_default_profile(&mut self, set: &pb::SetDefaultProfile) -> Served {
        let profile: ProfileId = parse("profile", &set.profile)?;
        if !self.profiles.contains_key(&profile) {
            return Err(not_found("profile"));
        }
        let mut plan = Plan::default();
        if self.default_profile != Some(profile) {
            self.default_profile = Some(profile);
            plan.write(Write::DefaultProfile(Some(profile)));
        }
        Ok((Answer::Done(pb::Done {}), plan))
    }

    /// `translate_path` (spec §13.4): host to host is the path itself. To or from a WSL2
    /// distribution the daemon would ask a live kernel session of it (host protocol 1.3), which
    /// it does not serve yet: no kernel session can translate (`NOT_FOUND`).
    fn translate_path(&self, translate: &pb::TranslatePath) -> Served {
        let (path, to) = translate_path_query(translate).map_err(malformed)?;
        match (&path, &to) {
            (EnvPath::Host(_), ExecEnv::Host) => {
                let path = common_pb::EnvPath::try_from(&path).map_err(malformed)?;
                Ok((
                    Answer::TranslatedPath(pb::TranslatedPath { path: Some(path) }),
                    Plan::default(),
                ))
            }
            _ => Err(not_found("live kernel session of the distribution that can translate")),
        }
    }

    /// `resolve_link` (spec §12.2 "Links", §13.4): the file a `file:` URI printed in a kernel
    /// session of this machine names, resolved by its text (`console_wsl::uri`): its host empty
    /// or `localhost`, percent-decoded, a drive path on Windows. The answer is checked to be a
    /// local file of this machine before it is sent (`ResolvedLink::check_for`): never a network
    /// or device path. A WSL2 session's link is resolved inside the distribution (host protocol
    /// 1.3), which this daemon does not serve yet (`UNSUPPORTED`).
    fn resolve_link(&self, resolve: &pb::ResolveLink) -> Served {
        let (kernel, uri) = resolve_link_query(resolve).map_err(malformed)?;
        let env = match self.kernels.get(&kernel) {
            Some(super::KernelEntry::Live(live)) => live.session().info().launch.env,
            Some(super::KernelEntry::Stored(record)) => record.info.launch.env.clone(),
            None => return Err(not_found("kernel session")),
        };
        if env != ExecEnv::Host {
            return Err(RemoteError::new(
                ErrorCode::Unsupported,
                "this daemon does not resolve the links of WSL2 sessions yet",
            ));
        }
        let unsupported = |why: String| RemoteError::new(ErrorCode::Unsupported, why);
        let path = console_wsl::uri::resolve_file_uri(&uri, &env, None)
            .map_err(|e| unsupported(e.to_string()))?;
        let link = ResolvedLink { path: path.clone(), host_path: path };
        link.check_for(&env).map_err(|e| unsupported(e.to_string()))?;
        let wire = pb::ResolvedLink::try_from(&link).map_err(|e| unsupported(e.to_string()))?;
        Ok((Answer::ResolvedLink(wire), Plan::default()))
    }
}
