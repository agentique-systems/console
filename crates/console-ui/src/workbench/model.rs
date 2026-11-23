//! The window's workbench, without a window (spec §2.2, §3.1, §3.9, §3.10, §10.4).
//!
//! [`Workbench`] is a projection of what the daemon lists ([`WorkbenchState`]) and of the kernel
//! sessions it reports, plus the window's own state: which view is shown, which pane has the
//! focus in each view, which pane is maximized, which workspaces are collapsed in the sidebar,
//! and each view's undo history (spec §2.2 "Focus, hover, selection … live in the GUI").
//!
//! Every user action is a method that returns the [`DaemonRequest`]s it takes. Nothing here
//! performs I/O or reads a clock, so every rule is tested without a window.
//!
//! # Layout transactions (spec §3.9)
//!
//! A change of a view's layout is a [`LayoutOp`]. It is applied to the window's copy at once, so
//! the window answers immediately, and sent as one revisioned `apply_layout` with the whole new
//! tree. While one transaction is in flight, later changes wait and go together in the next
//! one. A transaction refused for a stale revision is retried once: the link lists the
//! workbench again after every refusal, and the waiting operations are applied to the layout
//! that listing brings and sent with its revision. If that one is refused too, or anything else
//! goes wrong, the operations are dropped and the window shows the daemon's layout. No layout
//! operation starts or ends a kernel session.
//!
//! # Lifecycle (spec §3.10)
//!
//! Which kernels an action would detach is decided with the same function the daemon uses
//! (`console_domain::workspace::lifecycle::close_impact`) on the views the daemon listed. The
//! window's dialog lists them; the daemon ends exactly the kernels the user chose.
//!
//! # Views made elsewhere
//!
//! The daemon's workbench stream (client protocol 2.3) says what changed. The window shows a
//! new view another program made only when that program opened a runbook: a view it did not know,
//! whose one pane shows a notebook that was itself new on the stream just before
//! (`console runbook open` imports a notebook, then makes its view; [`Workbench::changed`]),
//! and of several windows of one GUI only the one that was active last, never because another
//! window of the GUI made the view ([`Workbench::changed_with`]). Views other clients make
//! otherwise only appear in the sidebar. The view the window was started to show is shown once
//! listed ([`Workbench::follow`]). A runbook the window opens (spec §3.7) gets a view of its own
//! in the shown view's workspace, and is shown.
//!
//! # Windows (F-032)
//!
//! Every window has its own workbench, over its own connection. A notebook moved to a new
//! window, or shown in a new one as well, gets a view of its own, which a new window shows
//! ([`Workbench::move_to_new_window`], [`Workbench::show_in_new_window`],
//! [`Workbench::take_windows_to_open`]).

use std::collections::{BTreeMap, BTreeSet};

use console_domain::clipboard::ClipboardPolicy;
use console_domain::document::NewCell;
use console_domain::ids::{
    CellId, DocumentId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId, ViewId, WorkspaceId,
};
use console_domain::kernel::{KernelSessionInfo, KernelState, Profile};
use console_domain::workspace::lifecycle::close_impact;
use console_domain::workspace::{
    Edge, LayoutHistory, LayoutNode, Pane, Surface, View, Workspace, WorkspaceSettings,
};
use console_protocol::client::WorkbenchChange;
use console_protocol::common::ErrorCode;

use super::layout::{self, Direction, LayoutOp};
use crate::daemon::{
    DaemonRequest, Placement, RequestError, WorkbenchOp, WorkbenchReply, WorkbenchState,
    display_line,
};
use crate::notebook::kernel_label;

/// Columns of a daemon's error text a notice shows.
const ERROR_MAX_COLS: usize = 160;

/// The name of the view a new workspace gets.
pub const FIRST_VIEW_NAME: &str = "Main";

/// A view as the window holds it: the daemon's view and the changes not yet confirmed.
#[derive(Debug, Clone)]
struct ViewState {
    /// The view as the daemon said it last.
    confirmed: View,
    /// Changes made in the window that the daemon has not confirmed, in order.
    ops: Vec<LayoutOp>,
    /// The transaction in flight.
    in_flight: Option<InFlight>,
    /// A transaction was refused for a stale revision: the next listing retries it.
    retry: bool,
}

#[derive(Debug, Clone, Copy)]
struct InFlight {
    /// The request's id.
    id: u64,
    /// How many of [`ViewState::ops`] it carries.
    ops: usize,
    /// It is the retry after a stale revision.
    retried: bool,
}

/// What an operation in flight was for, to finish it when its answer comes.
#[derive(Debug, Clone)]
enum Pending {
    /// A layout transaction of this view.
    Layout(ViewId),
    /// A new notebook: once the surface exists, it is placed and its kernel started.
    NewNotebook {
        view: ViewId,
        /// The pane to split; `None`: the view is empty.
        target: Option<PaneId>,
        edge: Edge,
    },
    /// A new workspace: its first view is created next, and shown.
    CreateWorkspace,
    /// A new view, shown once it exists.
    CreateView,
    /// A reopened view, shown once it is open.
    ReopenView,
    /// A restart of this surface's kernel: a second one is not sent while it is in flight.
    RestartKernel(SurfaceId),
    /// A runbook's surface: once it exists it gets a view of its own in `workspace`, titled
    /// `title`, which is shown.
    OpenRunbook { workspace: Option<WorkspaceId>, title: String },
    /// A workspace's settings, for the clipboard setting's dialog.
    Settings,
    /// A new clipboard setting of the workspace called `name`.
    SetSettings { name: String },
    /// A run batch of `document`: its runs, or its refusal, go to the pane that watches it.
    RunCells { document: DocumentId },
    /// A view of its own for a notebook, shown in a new window once it exists; with `from`, the
    /// pane it came from is closed then (the notebook moved).
    WindowView { from: Option<(ViewId, PaneId)> },
    /// Anything else; `what` names it in a notice when it fails.
    Other { what: &'static str },
}

/// A kernel as a lifecycle dialog lists it (spec §3.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelRow {
    /// The surface it serves.
    pub surface: SurfaceId,
    /// The kernel session.
    pub kernel: KernelSessionId,
    /// How the dialog names it: the surface's title and the kernel, bounded.
    pub label: String,
    /// A run is in progress.
    pub busy: bool,
}

/// What a close or delete would do to kernels (spec §3.10, Scenario L).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Impact {
    /// Live kernels of surfaces that would be shown nowhere: the user chooses *Keep running*
    /// (the default) or *End* for each.
    pub exclusive: Vec<KernelRow>,
    /// Live kernels of surfaces still shown in another view: listed, never ended.
    pub shared: Vec<KernelRow>,
}

/// What the window does after a pane was closed (spec §3.10 "Close pane"): a notice with *Undo*
/// and, when the surface is now shown nowhere and its kernel is live, *End kernel*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedPane {
    /// The view.
    pub view: ViewId,
    /// The surface the pane showed.
    pub surface: SurfaceId,
    /// Its title, bounded.
    pub title: String,
    /// The kernel the notice offers to end: live, and its surface unplaced.
    pub detached: Option<KernelSessionId>,
}

/// One entry of the sidebar, in the order the sidebar shows them (spec §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidebarItem {
    /// A workspace: expands or collapses.
    Workspace(WorkspaceId),
    /// An open view: shows it.
    View(ViewId),
    /// The "Recently closed" heading of a workspace with closed views.
    Closed(WorkspaceId),
    /// A closed view: reopens it.
    ClosedView(ViewId),
    /// "New workspace".
    NewWorkspace,
    /// "New notebook": lists the profiles.
    NewNotebook,
}

/// The window's workbench; see the module documentation.
#[derive(Debug)]
pub struct Workbench {
    workspaces: Vec<Workspace>,
    views: BTreeMap<ViewId, ViewState>,
    surfaces: BTreeMap<SurfaceId, Surface>,
    profiles: Vec<Profile>,
    kernels: BTreeMap<KernelSessionId, KernelSessionInfo>,
    /// What is shown came from the window's cache; no daemon has confirmed it yet.
    from_cache: bool,
    connected: bool,
    active: Option<ViewId>,
    focused: BTreeMap<ViewId, PaneId>,
    maximized: BTreeMap<ViewId, PaneId>,
    collapsed: BTreeSet<WorkspaceId>,
    show_closed: BTreeSet<WorkspaceId>,
    histories: BTreeMap<ViewId, LayoutHistory>,
    pending: BTreeMap<u64, Pending>,
    next_id: u64,
    notices: Vec<String>,
    /// Changes the cache would want written.
    revision: u64,
    /// A view to show once the daemon lists it (see the module documentation).
    follow: Option<ViewId>,
    /// A workspace's settings the daemon sent for the clipboard setting's dialog.
    settings: Option<WorkspaceSettings>,
    /// Notebooks the workbench stream announced as new while this window was connected, the
    /// latest [`FRESH_SURFACES`] of them: a new view showing one of them is a runbook another
    /// program opened.
    fresh: Vec<SurfaceId>,
    /// Run batches answered since the last call of [`Workbench::take_batch_answers`].
    batches: Vec<(DocumentId, Option<Vec<RunId>>)>,
    /// Views to show in new windows, since the last call of
    /// [`Workbench::take_windows_to_open`].
    windows_to_open: Vec<ViewId>,
    /// Notebooks this window created, since the last call of [`Workbench::take_created`].
    created: Vec<SurfaceId>,
}

/// How many new notebooks [`Workbench::changed`] remembers.
const FRESH_SURFACES: usize = 16;

impl Default for Workbench {
    fn default() -> Self {
        Self::new()
    }
}

impl Workbench {
    /// An empty workbench: nothing listed, nothing shown.
    #[must_use]
    pub fn new() -> Self {
        Self {
            workspaces: Vec::new(),
            views: BTreeMap::new(),
            surfaces: BTreeMap::new(),
            profiles: Vec::new(),
            kernels: BTreeMap::new(),
            from_cache: false,
            connected: false,
            active: None,
            focused: BTreeMap::new(),
            maximized: BTreeMap::new(),
            collapsed: BTreeSet::new(),
            show_closed: BTreeSet::new(),
            histories: BTreeMap::new(),
            pending: BTreeMap::new(),
            next_id: 1,
            notices: Vec::new(),
            revision: 0,
            follow: None,
            settings: None,
            fresh: Vec::new(),
            batches: Vec::new(),
            windows_to_open: Vec::new(),
            created: Vec::new(),
        }
    }

    // ---- the connection and what the daemon says ------------------------------------------

    /// A connection is open. Nothing is asked: the link lists the workbench by itself.
    pub fn connected(&mut self) {
        self.connected = true;
    }

    /// The connection ended: operations in flight are lost (spec §7.5: the window asks again
    /// on the next connection, which lists everything afresh).
    pub fn disconnected(&mut self) {
        self.connected = false;
        // A batch whose answer is lost is not watched any longer; its runs, if the daemon
        // queued them, show in their cells.
        for pending in std::mem::take(&mut self.pending).into_values() {
            if let Pending::RunCells { document } = pending {
                self.batches.push((document, None));
            }
        }
        for state in self.views.values_mut() {
            state.in_flight = None;
            state.retry = false;
            state.ops.clear();
        }
    }

    /// Whether a connection is open.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    /// Whether what is shown came from the window's cache and no daemon has confirmed it yet
    /// (spec §10.4 "shows the last layout immediately from its own cache, then reconciles").
    #[must_use]
    pub fn from_cache(&self) -> bool {
        self.from_cache
    }

    /// Takes over what the window cached when it last ran: shown until a daemon lists the
    /// workbench.
    pub fn restore_cached(&mut self, state: WorkbenchState, selection: Selection) {
        if self.connected || !self.workspaces.is_empty() {
            return;
        }
        self.replace(state);
        self.from_cache = true;
        self.active = selection.active;
        self.focused = selection.focused;
        self.maximized = selection.maximized;
        self.collapsed = selection.collapsed;
        self.reconcile_selection();
    }

    /// The daemon listed the workbench: it replaces what was shown; the window's own state
    /// stays where it still fits. A layout transaction that waited for this listing is sent
    /// again (spec §3.9).
    pub fn apply_listing(&mut self, state: WorkbenchState) -> Vec<DaemonRequest> {
        self.from_cache = false;
        self.replace(state);
        self.reconcile_selection();
        let retry: Vec<ViewId> =
            self.views.iter().filter(|(_, state)| state.retry).map(|(id, _)| *id).collect();
        let mut requests = Vec::new();
        for view in retry {
            if let Some(state) = self.views.get_mut(&view) {
                state.retry = false;
            }
            requests.extend(self.flush(view, true));
        }
        requests
    }

    fn replace(&mut self, state: WorkbenchState) {
        let WorkbenchState { workspaces, views, surfaces, profiles } = state;
        self.workspaces = workspaces;
        self.surfaces = surfaces.into_iter().map(|surface| (surface.id, surface)).collect();
        self.profiles = profiles;
        let mut kept = BTreeMap::new();
        for view in views {
            let state = match self.views.remove(&view.id) {
                Some(mut state) => {
                    // A listing never takes back a newer answer of this window's own.
                    if view.revision >= state.confirmed.revision
                        || state.confirmed.archived_at != view.archived_at
                    {
                        state.confirmed = view;
                    }
                    state
                }
                None => {
                    ViewState { confirmed: view, ops: Vec::new(), in_flight: None, retry: false }
                }
            };
            kept.insert(state.confirmed.id, state);
        }
        self.views = kept;
        self.histories.retain(|view, _| self.views.contains_key(view));
        self.revision += 1;
    }

    /// Keeps the shown view, the focused panes, and the maximized panes where they still fit.
    fn reconcile_selection(&mut self) {
        let open = |state: &ViewState| state.confirmed.archived_at.is_none();
        if let Some(view) = self.follow
            && self.views.get(&view).is_some_and(open)
        {
            self.active = Some(view);
            self.follow = None;
        }
        if self.active.is_none_or(|view| !self.views.get(&view).is_some_and(open)) {
            self.active = self
                .workspaces
                .iter()
                .flat_map(|workspace| workspace.views.iter())
                .find(|view| self.views.get(view).is_some_and(open))
                .copied();
        }
        let layouts: BTreeMap<ViewId, Option<LayoutNode>> =
            self.views.keys().map(|view| (*view, self.layout(*view))).collect();
        let holds = |view: &ViewId, pane: &PaneId| {
            layouts.get(view).and_then(Option::as_ref).is_some_and(|l| l.pane(*pane).is_some())
        };
        self.focused.retain(|view, pane| holds(view, pane));
        self.maximized.retain(|view, pane| holds(view, pane));
        for (view, layout) in &layouts {
            if let Some(layout) = layout
                && !self.focused.contains_key(view)
                && let Some(first) = layout.panes().first()
            {
                self.focused.insert(*view, first.id);
            }
            if layout.as_ref().is_none_or(|l| l.pane_count() < 2) {
                self.maximized.remove(view);
            }
        }
        let known: BTreeSet<WorkspaceId> = self.workspaces.iter().map(|w| w.id).collect();
        self.collapsed.retain(|workspace| known.contains(workspace));
        self.show_closed.retain(|workspace| known.contains(workspace));
        self.revision += 1;
    }

    /// A kernel session the daemon holds, or a change of one.
    pub fn kernel_changed(&mut self, info: KernelSessionInfo) {
        self.kernels.insert(info.id, info);
    }

    /// The answer to the workbench request `id`.
    pub fn answered(
        &mut self,
        id: u64,
        result: Result<WorkbenchReply, RequestError>,
    ) -> Vec<DaemonRequest> {
        let Some(pending) = self.pending.remove(&id) else { return Vec::new() };
        let mut requests = Vec::new();
        match (pending, result) {
            (Pending::Layout(view), result) => {
                requests.extend(self.layout_answered(view, id, result))
            }
            (Pending::NewNotebook { view, target, edge }, Ok(WorkbenchReply::Surface(surface))) => {
                let surface_id = surface.id;
                self.surfaces.insert(surface_id, surface);
                self.created.push(surface_id);
                requests.extend(self.place_new_surface(view, target, edge, surface_id));
                requests.push(self.op(
                    WorkbenchOp::StartKernel { surface: surface_id, size: None },
                    Pending::Other { what: "The new notebook's kernel could not be started" },
                ));
            }
            (Pending::CreateWorkspace, Ok(WorkbenchReply::Workspace(workspace))) => {
                let workspace_id = workspace.id;
                self.upsert_workspace(workspace);
                requests.push(self.op(
                    WorkbenchOp::CreateView {
                        workspace: workspace_id,
                        name: FIRST_VIEW_NAME.to_owned(),
                        layout: None,
                    },
                    Pending::CreateView,
                ));
            }
            (Pending::CreateView | Pending::ReopenView, Ok(WorkbenchReply::View(view))) => {
                let view_id = view.id;
                self.upsert_view(view);
                self.active = Some(view_id);
                self.reconcile_selection();
            }
            (Pending::OpenRunbook { workspace, title }, Ok(WorkbenchReply::Surface(surface))) => {
                let surface_id = surface.id;
                self.surfaces.insert(surface_id, surface);
                self.created.push(surface_id);
                let workspace = workspace
                    .filter(|id| self.workspaces.iter().any(|w| w.id == *id))
                    .or_else(|| self.workspaces.first().map(|w| w.id));
                match workspace {
                    Some(workspace) => requests.push(self.op(
                        WorkbenchOp::CreateView {
                            workspace,
                            name: title,
                            layout: Some(LayoutNode::single(Pane::new(surface_id))),
                        },
                        Pending::CreateView,
                    )),
                    None => self.notices.push(
                        "The runbook is open, but there is no workspace to show it in: create \
                         one in the sidebar."
                            .to_owned(),
                    ),
                }
            }
            (Pending::Settings, Ok(WorkbenchReply::Settings(settings))) => {
                self.settings = Some(settings);
            }
            (Pending::RunCells { document }, Ok(WorkbenchReply::Runs(runs))) => {
                self.batches.push((document, Some(runs)));
            }
            // The notebook's own view exists: a new window shows it; a moved notebook leaves
            // the pane it came from (a layout transaction there; nothing ends).
            (Pending::WindowView { from }, Ok(WorkbenchReply::View(view))) => {
                let view_id = view.id;
                self.upsert_view(view);
                if let Some((from, pane)) = from {
                    requests.extend(self.change(from, LayoutOp::Remove { pane }, true));
                }
                self.windows_to_open.push(view_id);
                self.reconcile_selection();
            }
            (Pending::RunCells { document }, Err(error)) => {
                self.notice_error("The commands did not run", &error);
                self.batches.push((document, None));
            }
            (Pending::SetSettings { name }, Ok(WorkbenchReply::Settings(settings))) => {
                let policy = match settings.clipboard {
                    ClipboardPolicy::Ask => "ask once per kernel session",
                    ClipboardPolicy::Allow => "allowed without asking",
                    ClipboardPolicy::Deny => "never allowed",
                };
                let name = display_line(&name, 60);
                self.notices.push(format!("Clipboard writes in \u{201c}{name}\u{201d}: {policy}."));
            }
            (_, Ok(reply)) => self.take_reply(reply),
            (pending, Err(error)) => {
                let what = match pending {
                    Pending::NewNotebook { .. } => "The notebook could not be created",
                    Pending::CreateWorkspace => "The workspace could not be created",
                    Pending::CreateView => "The view could not be created",
                    Pending::ReopenView => "The view could not be reopened",
                    Pending::RestartKernel(_) => "The kernel could not be restarted",
                    Pending::OpenRunbook { .. } => "The runbook could not be opened",
                    Pending::Settings => "The workspace's settings could not be read",
                    Pending::SetSettings { .. } => "The clipboard setting could not be changed",
                    Pending::RunCells { .. } => "The commands did not run",
                    Pending::WindowView { from: Some(_) } => {
                        "The notebook could not be moved to a new window"
                    }
                    Pending::WindowView { from: None } => {
                        "The notebook could not be shown in a new window"
                    }
                    Pending::Other { what } => what,
                    Pending::Layout(_) => "The layout could not be changed",
                };
                self.notice_error(what, &error);
            }
        }
        requests
    }

    /// A reply that only brings an entity up to date.
    fn take_reply(&mut self, reply: WorkbenchReply) {
        match reply {
            WorkbenchReply::Workspace(workspace) => self.upsert_workspace(workspace),
            WorkbenchReply::View(view) => self.upsert_view(view),
            WorkbenchReply::Surface(surface) => {
                self.surfaces.insert(surface.id, surface);
            }
            WorkbenchReply::Kernel(info) => self.kernel_changed(*info),
            WorkbenchReply::Settings(_) | WorkbenchReply::Runs(_) | WorkbenchReply::Done => {}
        }
        self.reconcile_selection();
    }

    fn upsert_workspace(&mut self, workspace: Workspace) {
        match self.workspaces.iter_mut().find(|w| w.id == workspace.id) {
            Some(slot) => *slot = workspace,
            None => self.workspaces.push(workspace),
        }
        self.revision += 1;
    }

    fn upsert_view(&mut self, view: View) {
        if let Some(workspace) = self.workspaces.iter_mut().find(|w| w.id == view.workspace)
            && !workspace.views.contains(&view.id)
        {
            workspace.views.push(view.id);
        }
        match self.views.get_mut(&view.id) {
            Some(state) if view.revision >= state.confirmed.revision => state.confirmed = view,
            Some(_) => {}
            None => {
                let id = view.id;
                self.views.insert(
                    id,
                    ViewState { confirmed: view, ops: Vec::new(), in_flight: None, retry: false },
                );
            }
        }
        self.revision += 1;
    }

    fn notice_error(&mut self, what: &str, error: &RequestError) {
        let why = display_line(&error.message, ERROR_MAX_COLS);
        self.notices.push(format!("{what}: {why}"));
    }

    /// Notices for the user since the last call (failures, refusals), in order.
    pub fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    /// Shows `view` once the daemon lists it (the view a window was started to show, `console
    /// runbook open`), at once if it is listed.
    pub fn follow(&mut self, view: ViewId) {
        self.follow = Some(view);
        self.reconcile_selection();
    }

    /// What the daemon's workbench stream said changed (client protocol 2.3), and what to ask
    /// next: [`Workbench::changed_with`] for a window that follows every runbook another
    /// program opens.
    pub fn changed(&mut self, change: WorkbenchChange) -> Vec<DaemonRequest> {
        self.changed_with(change, |_| true)
    }

    /// What the daemon's workbench stream said changed (client protocol 2.3), and what to ask
    /// next. A view this window did not know is shown once listed when it is a runbook another
    /// program opened (see the module documentation) and `follows` says this window shows that
    /// notebook: not when another window of this GUI made it, which shows it itself (spec §2.2:
    /// a window shows what it asked for), and in one window of several only. A view or a
    /// surface it knows is brought up to date in place, unless a layout transaction of the
    /// window's own is on its way: its answer brings the view. Other changes list the
    /// workbench again.
    pub fn changed_with(
        &mut self,
        change: WorkbenchChange,
        follows: impl Fn(SurfaceId) -> bool,
    ) -> Vec<DaemonRequest> {
        match change {
            WorkbenchChange::View(view) => {
                let Some(state) = self.views.get(&view.id) else {
                    let panes = view.panes();
                    let opened = view.archived_at.is_none()
                        && panes.len() == 1
                        && panes.iter().all(|pane| {
                            self.fresh.contains(&pane.surface) && follows(pane.surface)
                        });
                    if opened {
                        self.follow = Some(view.id);
                    }
                    return vec![DaemonRequest::Refresh];
                };
                if state.in_flight.is_none() && state.ops.is_empty() && !state.retry {
                    self.upsert_view(view);
                    self.reconcile_selection();
                }
                Vec::new()
            }
            WorkbenchChange::Surface(surface) => {
                if !self.surfaces.contains_key(&surface.id) {
                    if self.fresh.len() == FRESH_SURFACES {
                        self.fresh.remove(0);
                    }
                    self.fresh.push(surface.id);
                }
                let newer =
                    self.surfaces.get(&surface.id).is_none_or(|s| s.revision < surface.revision);
                if newer {
                    self.surfaces.insert(surface.id, surface);
                    self.revision += 1;
                }
                Vec::new()
            }
            WorkbenchChange::Settings(_) | WorkbenchChange::DefaultProfile(_) => Vec::new(),
            WorkbenchChange::Workspace(_)
            | WorkbenchChange::WorkspaceDeleted(_)
            | WorkbenchChange::ViewDeleted(_)
            | WorkbenchChange::SurfaceDeleted(_)
            | WorkbenchChange::Profile(_)
            | WorkbenchChange::ProfileDeleted(_) => vec![DaemonRequest::Refresh],
        }
    }

    /// Opens a runbook the window parsed (spec §3.7): a new surface from `profile` with
    /// `cells` (imported, without runs; no kernel starts, nothing runs), then a view of its own
    /// named `title` in the shown view's workspace, which is shown.
    pub fn open_runbook(
        &mut self,
        title: String,
        profile: ProfileId,
        cells: Vec<NewCell>,
    ) -> Vec<DaemonRequest> {
        let workspace = self.active_workspace();
        vec![self.op(
            WorkbenchOp::ImportRunbook { title: title.clone(), profile, cells },
            Pending::OpenRunbook { workspace, title },
        )]
    }

    /// Runs the confirmed batch `cells` of `surface`'s document (spec §3.6): its kernel is
    /// started first when it has none, then the batch is queued, in that order.
    pub fn run_cells(
        &mut self,
        surface: SurfaceId,
        document: DocumentId,
        cells: Vec<(CellId, u64)>,
    ) -> Vec<DaemonRequest> {
        if cells.is_empty() {
            return Vec::new();
        }
        let mut requests = Vec::new();
        if self.live_kernel(surface).is_none() {
            requests.push(self.op(
                WorkbenchOp::StartKernel { surface, size: None },
                Pending::Other { what: "The notebook's kernel could not be started" },
            ));
        }
        requests.push(
            self.op(WorkbenchOp::RunCells { document, cells }, Pending::RunCells { document }),
        );
        requests
    }

    /// The run batches the daemon answered since the last call: each document with the runs
    /// it queued, in the order of the cells, or `None` when it refused the batch (the notice
    /// says why). The pane that watches the batch learns how to follow it, or that it ended.
    pub fn take_batch_answers(&mut self) -> Vec<(DocumentId, Option<Vec<RunId>>)> {
        std::mem::take(&mut self.batches)
    }

    /// Asks for the shown view's workspace's settings, for the clipboard setting's dialog
    /// ([`Workbench::take_settings`]).
    pub fn ask_settings(&mut self) -> Vec<DaemonRequest> {
        let Some(workspace) = self.active_workspace() else { return Vec::new() };
        vec![self.op(WorkbenchOp::GetWorkspaceSettings { workspace }, Pending::Settings)]
    }

    /// The settings the daemon sent for the clipboard setting's dialog, once.
    pub fn take_settings(&mut self) -> Option<WorkspaceSettings> {
        self.settings.take()
    }

    /// Changes a workspace's clipboard setting (spec §12.2), at the revision of `settings`.
    pub fn set_clipboard(
        &mut self,
        settings: WorkspaceSettings,
        clipboard: ClipboardPolicy,
    ) -> Vec<DaemonRequest> {
        let name = self
            .workspaces
            .iter()
            .find(|w| w.id == settings.workspace)
            .map_or_else(String::new, |w| w.name.clone());
        vec![self.op(
            WorkbenchOp::SetWorkspaceSettings {
                workspace: settings.workspace,
                revision: settings.revision,
                clipboard,
            },
            Pending::SetSettings { name },
        )]
    }

    // ---- requests ------------------------------------------------------------------------

    /// A workbench request for `op`, remembered as `pending`.
    fn op(&mut self, op: WorkbenchOp, pending: Pending) -> DaemonRequest {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, pending);
        DaemonRequest::Workbench { id, op }
    }

    // ---- what is shown -------------------------------------------------------------------

    /// The workspaces, in the daemon's order.
    #[must_use]
    pub fn workspaces(&self) -> &[Workspace] {
        &self.workspaces
    }

    /// The view `view` as the daemon said it last.
    #[must_use]
    pub fn view(&self, view: ViewId) -> Option<&View> {
        self.views.get(&view).map(|state| &state.confirmed)
    }

    /// The open views of `workspace`, in the sidebar's order.
    #[must_use]
    pub fn open_views(&self, workspace: WorkspaceId) -> Vec<&View> {
        let Some(workspace) = self.workspaces.iter().find(|w| w.id == workspace) else {
            return Vec::new();
        };
        workspace
            .views
            .iter()
            .filter_map(|view| self.view(*view))
            .filter(|view| view.archived_at.is_none())
            .collect()
    }

    /// The closed (archived) views of `workspace`, most recently closed first (spec §3.10:
    /// reopenable for 7 days).
    #[must_use]
    pub fn closed_views(&self, workspace: WorkspaceId) -> Vec<&View> {
        let mut closed: Vec<&View> = self
            .views
            .values()
            .map(|state| &state.confirmed)
            .filter(|view| view.workspace == workspace && view.archived_at.is_some())
            .collect();
        closed.sort_by_key(|view| std::cmp::Reverse(view.archived_at));
        closed
    }

    /// The surface `surface`.
    #[must_use]
    pub fn surface(&self, surface: SurfaceId) -> Option<&Surface> {
        self.surfaces.get(&surface)
    }

    /// The profiles a notebook can be created from (spec §10.6).
    #[must_use]
    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    /// The live kernel session of `surface`, if it has one (spec §2.2: at most one).
    #[must_use]
    pub fn live_kernel(&self, surface: SurfaceId) -> Option<&KernelSessionInfo> {
        self.kernels.values().rev().find(|info| info.surface == surface && info.state.is_live())
    }

    /// The kernel session `surface` shows: its live one, else the most recent one.
    #[must_use]
    pub fn kernel_of(&self, surface: SurfaceId) -> Option<&KernelSessionInfo> {
        self.live_kernel(surface)
            .or_else(|| self.kernels.values().rev().find(|info| info.surface == surface))
    }

    /// Every kernel session of `surface` the daemon announced, oldest first.
    pub fn kernels_of(&self, surface: SurfaceId) -> impl Iterator<Item = &KernelSessionInfo> {
        self.kernels.values().filter(move |info| info.surface == surface)
    }

    /// The view the window shows.
    #[must_use]
    pub fn active_view(&self) -> Option<ViewId> {
        self.active
    }

    /// The workspace of the view the window shows.
    #[must_use]
    pub fn active_workspace(&self) -> Option<WorkspaceId> {
        self.active.and_then(|view| self.view(view)).map(|view| view.workspace)
    }

    /// The layout of `view` as the window shows it: the daemon's, with the window's changes that
    /// are not confirmed yet.
    #[must_use]
    pub fn layout(&self, view: ViewId) -> Option<LayoutNode> {
        let state = self.views.get(&view)?;
        state.ops.iter().fold(state.confirmed.layout.clone(), |layout, op| {
            layout::apply(layout.clone(), op).unwrap_or(layout)
        })
    }

    /// Where pane `pane` of `view` is, for its notebook pane (spec §2.2); `None` when the view
    /// does not hold it or its surface is not known.
    #[must_use]
    pub fn placement(&self, view: ViewId, pane: PaneId) -> Option<Placement> {
        let layout = self.layout(view)?;
        let leaf = layout.pane(pane)?;
        let surface = self.surfaces.get(&leaf.surface)?.clone();
        Some(Placement { view, pane, surface, scroll: leaf.scroll, follow: leaf.follow })
    }

    /// The focused pane of `view`.
    #[must_use]
    pub fn focused_pane(&self, view: ViewId) -> Option<PaneId> {
        self.focused.get(&view).copied()
    }

    /// The pane of `view` shown alone, if one is maximized.
    #[must_use]
    pub fn maximized_pane(&self, view: ViewId) -> Option<PaneId> {
        self.maximized.get(&view).copied()
    }

    /// Whether `workspace` is collapsed in the sidebar.
    #[must_use]
    pub fn is_collapsed(&self, workspace: WorkspaceId) -> bool {
        self.collapsed.contains(&workspace)
    }

    /// Whether the closed views of `workspace` are listed in the sidebar.
    #[must_use]
    pub fn shows_closed(&self, workspace: WorkspaceId) -> bool {
        self.show_closed.contains(&workspace)
    }

    /// Counts changes of what the window would cache; it grows with every change.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// What the window caches (spec §10.4): the daemon's workbench as listed, and the window's
    /// own selection.
    #[must_use]
    pub fn snapshot(&self) -> (WorkbenchState, Selection) {
        let state = WorkbenchState {
            workspaces: self.workspaces.clone(),
            views: self.views.values().map(|state| state.confirmed.clone()).collect(),
            surfaces: self.surfaces.values().cloned().collect(),
            profiles: self.profiles.clone(),
        };
        (state, self.selection())
    }

    /// The window's own selection (spec §2.2, §10.4): what the window cache keeps of it.
    #[must_use]
    pub fn selection(&self) -> Selection {
        Selection {
            active: self.active,
            focused: self.focused.clone(),
            maximized: self.maximized.clone(),
            collapsed: self.collapsed.clone(),
        }
    }

    /// The sidebar's entries in order (spec §3.1): each workspace, then (unless it is collapsed)
    /// its open views and, when it has closed ones, "Recently closed" with them when listed;
    /// then "New workspace" and "New notebook".
    #[must_use]
    pub fn sidebar_items(&self) -> Vec<SidebarItem> {
        let mut items = Vec::new();
        for workspace in &self.workspaces {
            items.push(SidebarItem::Workspace(workspace.id));
            if self.is_collapsed(workspace.id) {
                continue;
            }
            items.extend(self.open_views(workspace.id).iter().map(|v| SidebarItem::View(v.id)));
            let closed = self.closed_views(workspace.id);
            if !closed.is_empty() {
                items.push(SidebarItem::Closed(workspace.id));
                if self.shows_closed(workspace.id) {
                    items.extend(closed.iter().map(|view| SidebarItem::ClosedView(view.id)));
                }
            }
        }
        items.push(SidebarItem::NewWorkspace);
        items.push(SidebarItem::NewNotebook);
        items
    }

    /// Live kernels and how many of them are detached (their surface is shown in no open view,
    /// spec §2.2), for the status bar.
    #[must_use]
    pub fn kernel_counts(&self) -> (usize, usize) {
        let open: Vec<&View> = self.open_confirmed().collect();
        let placed = console_domain::workspace::placements(open);
        let live: Vec<&KernelSessionInfo> =
            self.kernels.values().filter(|info| info.state.is_live()).collect();
        let detached = live.iter().filter(|info| !placed.contains_key(&info.surface)).count();
        (live.len(), detached)
    }

    fn open_confirmed(&self) -> impl Iterator<Item = &View> {
        self.views.values().map(|state| &state.confirmed).filter(|view| view.archived_at.is_none())
    }

    // ---- the window's own selection ------------------------------------------------------

    /// Shows `view` (spec §2.1: selecting a view never starts a process).
    pub fn activate(&mut self, view: ViewId) {
        if self.view(view).is_some_and(|v| v.archived_at.is_none()) && self.active != Some(view) {
            self.active = Some(view);
            self.revision += 1;
        }
    }

    /// Gives `pane` of `view` the focus.
    pub fn set_focused(&mut self, view: ViewId, pane: PaneId) {
        if self.layout(view).is_some_and(|l| l.pane(pane).is_some())
            && self.focused.get(&view) != Some(&pane)
        {
            self.focused.insert(view, pane);
            self.revision += 1;
        }
    }

    /// The pane next to the focused one in `direction`, which becomes the focused one.
    pub fn focus_towards(&mut self, view: ViewId, direction: Direction) -> Option<PaneId> {
        let layout = self.layout(view)?;
        if self.maximized.contains_key(&view) {
            return None;
        }
        let from = self.focused_pane(view)?;
        let to = layout::neighbour(&layout, from, direction)?;
        self.set_focused(view, to);
        Some(to)
    }

    /// The pane after (or before) the focused one in visual order, wrapping around.
    pub fn focus_next(&mut self, view: ViewId, forward: bool) -> Option<PaneId> {
        let layout = self.layout(view)?;
        let panes: Vec<PaneId> = layout.panes().iter().map(|p| p.id).collect();
        let at = self.focused_pane(view).and_then(|f| panes.iter().position(|p| *p == f))?;
        let next =
            if forward { (at + 1) % panes.len() } else { (at + panes.len() - 1) % panes.len() };
        let pane = panes[next];
        self.set_focused(view, pane);
        Some(pane)
    }

    /// Shows the focused pane of `view` alone, or every pane again (spec §3.9
    /// "maximize/restore"). A one-pane view has nothing to maximize.
    pub fn toggle_maximize(&mut self, view: ViewId, pane: PaneId) {
        if self.maximized.remove(&view).is_some() {
            self.revision += 1;
            return;
        }
        if self.layout(view).is_some_and(|l| l.pane_count() > 1 && l.pane(pane).is_some()) {
            self.maximized.insert(view, pane);
            self.focused.insert(view, pane);
            self.revision += 1;
        }
    }

    /// Expands or collapses a workspace in the sidebar.
    pub fn toggle_collapsed(&mut self, workspace: WorkspaceId) {
        if !self.collapsed.remove(&workspace) {
            self.collapsed.insert(workspace);
        }
        self.revision += 1;
    }

    /// Lists or hides the closed views of a workspace in the sidebar.
    pub fn toggle_closed(&mut self, workspace: WorkspaceId) {
        if !self.show_closed.remove(&workspace) {
            self.show_closed.insert(workspace);
        }
    }

    // ---- layout changes (spec §3.9) ------------------------------------------------------

    /// Makes one layout change in `view`: applied to the window's copy at once, recorded for
    /// undo (unless it is an undo or redo itself), and sent when no transaction is in flight.
    /// An operation that does not fit the layout changes nothing.
    fn change(&mut self, view: ViewId, op: LayoutOp, record: bool) -> Vec<DaemonRequest> {
        if !self.connected {
            // Layouts are the daemon's (spec §2.2): nothing is changed that it cannot confirm.
            self.notices
                .push("Not connected to the daemon: the layout cannot be changed now.".to_owned());
            return Vec::new();
        }
        let Some(before) = self.views.get(&view).map(|_| self.layout(view)) else {
            return Vec::new();
        };
        if layout::apply(before.clone(), &op).is_err() {
            return Vec::new();
        }
        if record {
            self.histories.entry(view).or_default().record(before);
        }
        if let Some(state) = self.views.get_mut(&view) {
            state.ops.push(op);
        }
        self.reconcile_selection();
        self.flush(view, false)
    }

    /// Sends the view's waiting changes as one transaction, unless one is in flight.
    fn flush(&mut self, view: ViewId, retried: bool) -> Vec<DaemonRequest> {
        if !self.connected {
            return Vec::new();
        }
        let Some(state) = self.views.get(&view) else { return Vec::new() };
        if state.in_flight.is_some() || state.ops.is_empty() {
            return Vec::new();
        }
        // The waiting operations on the daemon's layout; one that no longer fits is dropped.
        let mut layout = state.confirmed.layout.clone();
        let mut ops = Vec::new();
        for op in &state.ops {
            if let Ok(next) = layout::apply(layout.clone(), op) {
                layout = next;
                ops.push(op.clone());
            }
        }
        let revision = state.confirmed.revision;
        let count = ops.len();
        let request =
            self.op(WorkbenchOp::ApplyLayout { view, revision, layout }, Pending::Layout(view));
        let DaemonRequest::Workbench { id, .. } = &request else { return Vec::new() };
        let id = *id;
        if let Some(state) = self.views.get_mut(&view) {
            state.ops = ops;
            state.in_flight = Some(InFlight { id, ops: count, retried });
        }
        vec![request]
    }

    fn layout_answered(
        &mut self,
        view: ViewId,
        id: u64,
        result: Result<WorkbenchReply, RequestError>,
    ) -> Vec<DaemonRequest> {
        let Some(state) = self.views.get_mut(&view) else { return Vec::new() };
        let Some(in_flight) = state.in_flight.filter(|flight| flight.id == id) else {
            return Vec::new();
        };
        state.in_flight = None;
        match result {
            Ok(WorkbenchReply::View(confirmed)) => {
                let carried = in_flight.ops.min(state.ops.len());
                state.ops.drain(..carried);
                state.confirmed = confirmed;
                self.reconcile_selection();
                self.flush(view, false)
            }
            Err(error) if error.code == Some(ErrorCode::StaleRevision) && !in_flight.retried => {
                // The link lists the workbench after every refusal; that listing retries it.
                state.retry = true;
                Vec::new()
            }
            Err(error) => {
                state.ops.clear();
                self.reconcile_selection();
                let what = if error.code == Some(ErrorCode::StaleRevision) {
                    "The view was changed elsewhere; the layout change was not made"
                } else {
                    "The layout could not be changed"
                };
                self.notice_error(what, &error);
                Vec::new()
            }
            Ok(_) => {
                state.ops.clear();
                self.reconcile_selection();
                Vec::new()
            }
        }
    }

    /// Closes `pane` of `view` (spec §3.10 "Close pane"): a layout transaction; the surface may
    /// become unplaced and its kernel detached, and nothing ends.
    pub fn close_pane(
        &mut self,
        view: ViewId,
        pane: PaneId,
    ) -> (Vec<DaemonRequest>, Option<ClosedPane>) {
        let Some(surface) = self.layout(view).and_then(|l| l.pane(pane).map(|p| p.surface)) else {
            return (Vec::new(), None);
        };
        let requests = self.change(view, LayoutOp::Remove { pane }, true);
        if self.layout(view).is_some_and(|l| l.pane(pane).is_some()) {
            return (requests, None);
        }
        let views: Vec<ViewId> = self.views.keys().copied().collect();
        let placed_elsewhere = views.into_iter().any(|other| {
            self.view(other).is_some_and(|v| v.archived_at.is_none())
                && self.layout(other).is_some_and(|l| l.contains_surface(surface))
        });
        let detached =
            (!placed_elsewhere).then(|| self.live_kernel(surface).map(|info| info.id)).flatten();
        let title = self.surface(surface).map(|s| display_line(&s.title, 60)).unwrap_or_default();
        (requests, Some(ClosedPane { view, surface, title, detached }))
    }

    /// Shows the surface of `pane` of `view` in `target` as well (spec §3.9 "move a surface to
    /// another … view": closing the pane here afterwards completes the move, and the pane's
    /// draft stays with the pane it belongs to). The new pane goes to the right of the target's
    /// last pane, or fills an empty view. The surface's kernel is not touched.
    pub fn show_in_view(
        &mut self,
        view: ViewId,
        pane: PaneId,
        target: ViewId,
        area: (f32, f32),
        min: (f32, f32),
    ) -> Vec<DaemonRequest> {
        let Some(surface) = self.layout(view).and_then(|l| l.pane(pane).map(|p| p.surface)) else {
            return Vec::new();
        };
        if target == view || self.view(target).is_none_or(|v| v.archived_at.is_some()) {
            return Vec::new();
        }
        let new = Pane::new(surface);
        let layout = self.layout(target);
        let op = match layout.as_ref().and_then(|l| l.panes().last().map(|p| p.id)) {
            Some(last) => {
                if layout
                    .as_ref()
                    .is_some_and(|l| !layout::can_split(l, last, Edge::Right, area, min))
                {
                    self.notices.push(
                        "There is no room for another pane in that view: a pane needs at least \
                         20 columns and 4 rows."
                            .to_owned(),
                    );
                    return Vec::new();
                }
                LayoutOp::Split { target: last, edge: Edge::Right, pane: new }
            }
            None => LayoutOp::Restore(Some(LayoutNode::single(new))),
        };
        self.change(target, op, true)
    }

    /// Moves the notebook of `pane` of `view` to a new window (spec §3.9 "move a surface to
    /// another … window", F-032): a view of its own in the same workspace, named after the
    /// notebook, is created; once it exists the pane here is closed (a layout transaction) and
    /// a new window shows that view ([`Workbench::take_windows_to_open`]). The notebook's kernel
    /// is not touched.
    pub fn move_to_new_window(&mut self, view: ViewId, pane: PaneId) -> Vec<DaemonRequest> {
        self.window_view(view, pane, true)
    }

    /// Shows the notebook of `pane` of `view` in a new window as well (F-032): a view of its own
    /// in the same workspace, which a new window shows once it exists. The pane here stays.
    pub fn show_in_new_window(&mut self, view: ViewId, pane: PaneId) -> Vec<DaemonRequest> {
        self.window_view(view, pane, false)
    }

    fn window_view(&mut self, view: ViewId, pane: PaneId, moved: bool) -> Vec<DaemonRequest> {
        if !self.connected {
            self.notices.push("Not connected to the daemon: no view can be made now.".to_owned());
            return Vec::new();
        }
        let Some(workspace) = self.view(view).map(|v| v.workspace) else { return Vec::new() };
        let Some(surface) = self.layout(view).and_then(|l| l.pane(pane).map(|p| p.surface)) else {
            return Vec::new();
        };
        let name = self
            .surface(surface)
            .map_or_else(|| "Notebook".to_owned(), |s| s.title.chars().take(200).collect());
        vec![self.op(
            WorkbenchOp::CreateView {
                workspace,
                name,
                layout: Some(LayoutNode::single(Pane::new(surface))),
            },
            Pending::WindowView { from: moved.then_some((view, pane)) },
        )]
    }

    /// The views to show in new windows since the last call, in order.
    pub fn take_windows_to_open(&mut self) -> Vec<ViewId> {
        std::mem::take(&mut self.windows_to_open)
    }

    /// The notebooks this window created since the last call (new notebooks, runbooks).
    pub fn take_created(&mut self) -> Vec<SurfaceId> {
        std::mem::take(&mut self.created)
    }

    /// Swaps the focused pane of `view` with its neighbour in `direction` (spec §3.9 "swap";
    /// "move a surface to another pane"). The focus stays with the moved surface.
    pub fn swap_towards(&mut self, view: ViewId, direction: Direction) -> Vec<DaemonRequest> {
        let (Some(layout), Some(pane)) = (self.layout(view), self.focused_pane(view)) else {
            return Vec::new();
        };
        let Some(other) = layout::neighbour(&layout, pane, direction) else { return Vec::new() };
        self.change(view, LayoutOp::Swap { a: pane, b: other }, true)
    }

    /// Moves a divider by keyboard for the focused pane of `view` (spec §3.9 "resize"); `area`
    /// is the view's size and `min` a pane's smallest size, in pixels.
    pub fn resize_towards(
        &mut self,
        view: ViewId,
        direction: Direction,
        area: (f32, f32),
        min: (f32, f32),
    ) -> Vec<DaemonRequest> {
        let (Some(layout), Some(pane)) = (self.layout(view), self.focused_pane(view)) else {
            return Vec::new();
        };
        match layout::resize(&layout, pane, direction, area, min) {
            Some(op) => self.change(view, op, true),
            None => Vec::new(),
        }
    }

    /// New weights for the split named by `children` (a divider was dragged, spec §3.9).
    pub fn set_weights(
        &mut self,
        view: ViewId,
        children: Vec<PaneId>,
        weights: Vec<f32>,
    ) -> Vec<DaemonRequest> {
        self.change(view, LayoutOp::SetWeights { children, weights }, true)
    }

    /// Undoes the last layout change of `view` (spec §3.9, per view, 100 steps): the layout
    /// before it is applied as a new transaction.
    pub fn undo(&mut self, view: ViewId) -> Vec<DaemonRequest> {
        let current = self.layout(view);
        let Some(previous) = self.histories.entry(view).or_default().undo(current) else {
            return Vec::new();
        };
        self.change(view, LayoutOp::Restore(previous), false)
    }

    /// Redoes the last undone layout change of `view`.
    pub fn redo(&mut self, view: ViewId) -> Vec<DaemonRequest> {
        let current = self.layout(view);
        let Some(next) = self.histories.entry(view).or_default().redo(current) else {
            return Vec::new();
        };
        self.change(view, LayoutOp::Restore(next), false)
    }

    // ---- notebooks -----------------------------------------------------------------------

    /// The profile a new notebook gets when none is chosen: that of the focused pane's surface,
    /// else the first profile (the daemon lists the default first on Windows, spec §10.6).
    #[must_use]
    pub fn default_profile(&self, view: Option<ViewId>) -> Option<ProfileId> {
        let focused = view.and_then(|view| {
            let pane = self.focused_pane(view)?;
            let surface = self.layout(view)?.pane(pane)?.surface;
            self.surface(surface).map(|surface| surface.profile)
        });
        focused
            .filter(|profile| self.profiles.iter().any(|p| p.id == *profile))
            .or_else(|| self.profiles.first().map(|profile| profile.id))
    }

    /// A new notebook from `profile` in `view` (spec §3.1 "New notebook"): a surface is created,
    /// then placed at `edge` of the focused pane (or fills an empty view), then its kernel is
    /// started. `area` and `min` keep the split above the minimum pane size; a pane too small
    /// to split gives a notice instead.
    pub fn new_notebook(
        &mut self,
        view: ViewId,
        profile: ProfileId,
        edge: Edge,
        area: (f32, f32),
        min: (f32, f32),
    ) -> Vec<DaemonRequest> {
        if !self.connected || self.view(view).is_none() {
            return Vec::new();
        }
        let target = self
            .focused_pane(view)
            .filter(|pane| self.layout(view).is_some_and(|layout| layout.pane(*pane).is_some()));
        if let (Some(layout), Some(pane)) = (self.layout(view), target)
            && !layout::can_split(&layout, pane, edge, area, min)
        {
            self.notices.push(
                "There is no room for another pane here: a pane needs at least 20 columns and \
                 4 rows."
                    .to_owned(),
            );
            return Vec::new();
        }
        let title = self
            .profiles
            .iter()
            .find(|p| p.id == profile)
            .map_or_else(|| "Notebook".to_owned(), |p| p.name.clone());
        vec![self.op(
            WorkbenchOp::CreateSurface { profile, title },
            Pending::NewNotebook { view, target, edge },
        )]
    }

    /// Places a surface that was just created: split at `edge` of `target`, or alone in an
    /// empty view. The new pane gets the focus.
    fn place_new_surface(
        &mut self,
        view: ViewId,
        target: Option<PaneId>,
        edge: Edge,
        surface: SurfaceId,
    ) -> Vec<DaemonRequest> {
        let pane = Pane::new(surface);
        let pane_id = pane.id;
        let layout = self.layout(view);
        let op = match (layout, target) {
            (Some(layout), Some(target)) if layout.pane(target).is_some() => {
                LayoutOp::Split { target, edge, pane }
            }
            (Some(layout), _) => match layout.panes().last().map(|p| p.id) {
                Some(last) => LayoutOp::Split { target: last, edge, pane },
                None => LayoutOp::Restore(Some(LayoutNode::single(pane))),
            },
            (None, _) => LayoutOp::Restore(Some(LayoutNode::single(pane))),
        };
        let requests = self.change(view, op, true);
        self.set_focused(view, pane_id);
        self.maximized.remove(&view);
        requests
    }

    // ---- lifecycle (spec §3.10) ----------------------------------------------------------

    /// The kernel session `kernel`, if the daemon reported it.
    #[must_use]
    pub fn kernel_session(&self, kernel: KernelSessionId) -> Option<&KernelSessionInfo> {
        self.kernels.get(&kernel)
    }

    /// The live kernel of `surface` as a dialog lists it; `None` when it has none.
    #[must_use]
    pub fn kernel_row(&self, surface: SurfaceId) -> Option<KernelRow> {
        let info = self.live_kernel(surface)?;
        let title = self.surface(surface).map_or("Notebook", |s| s.title.as_str());
        let label = format!("{} · {}", display_line(title, 60), kernel_label(info));
        Some(KernelRow {
            surface,
            kernel: info.id,
            label,
            busy: matches!(info.state, KernelState::Busy(_)),
        })
    }

    fn impact_of(&self, closing: &[ViewId]) -> Impact {
        let views: Vec<&View> = closing
            .iter()
            .filter_map(|view| self.view(*view))
            .filter(|view| view.archived_at.is_none())
            .collect();
        let impact = close_impact(&views, self.views.values().map(|state| &state.confirmed));
        Impact {
            exclusive: impact.exclusive.iter().filter_map(|s| self.kernel_row(*s)).collect(),
            shared: impact.shared.iter().filter_map(|s| self.kernel_row(*s)).collect(),
        }
    }

    /// What closing `view` would do to kernels (spec §3.10 "Close view", Scenario L).
    #[must_use]
    pub fn close_view_impact(&self, view: ViewId) -> Impact {
        self.impact_of(&[view])
    }

    /// What deleting `workspace` would do to kernels: as closing all its views, aggregated.
    #[must_use]
    pub fn delete_workspace_impact(&self, workspace: WorkspaceId) -> Impact {
        let views: Vec<ViewId> = self.open_views(workspace).iter().map(|view| view.id).collect();
        self.impact_of(&views)
    }

    /// Closes `view`, ending exactly `end` (spec §3.10).
    pub fn close_view(&mut self, view: ViewId, end: Vec<KernelSessionId>) -> Vec<DaemonRequest> {
        let Some(revision) = self.view(view).map(|v| v.revision) else { return Vec::new() };
        vec![self.op(
            WorkbenchOp::CloseView { view, revision, end_kernels: end },
            Pending::Other { what: "The view could not be closed" },
        )]
    }

    /// Reopens a closed view; it is shown once it is open again.
    pub fn reopen_view(&mut self, view: ViewId) -> Vec<DaemonRequest> {
        let Some(revision) = self.view(view).map(|v| v.revision) else { return Vec::new() };
        vec![self.op(WorkbenchOp::ReopenView { view, revision }, Pending::ReopenView)]
    }

    /// Deletes `workspace` and its views, ending exactly `end` (spec §3.10).
    pub fn delete_workspace(
        &mut self,
        workspace: WorkspaceId,
        end: Vec<KernelSessionId>,
    ) -> Vec<DaemonRequest> {
        let Some(revision) = self.workspaces.iter().find(|w| w.id == workspace).map(|w| w.revision)
        else {
            return Vec::new();
        };
        vec![self.op(
            WorkbenchOp::DeleteWorkspace { workspace, revision, end_kernels: end },
            Pending::Other { what: "The workspace could not be deleted" },
        )]
    }

    /// Creates a workspace named `name`, with a first view, and shows it.
    pub fn create_workspace(&mut self, name: String) -> Vec<DaemonRequest> {
        vec![self.op(WorkbenchOp::CreateWorkspace { name }, Pending::CreateWorkspace)]
    }

    /// Creates an empty view named `name` in `workspace`, and shows it.
    pub fn create_view(&mut self, workspace: WorkspaceId, name: String) -> Vec<DaemonRequest> {
        vec![
            self.op(WorkbenchOp::CreateView { workspace, name, layout: None }, Pending::CreateView),
        ]
    }

    /// Renames a workspace.
    pub fn rename_workspace(&mut self, workspace: WorkspaceId, name: String) -> Vec<DaemonRequest> {
        let Some(revision) = self.workspaces.iter().find(|w| w.id == workspace).map(|w| w.revision)
        else {
            return Vec::new();
        };
        vec![self.op(
            WorkbenchOp::RenameWorkspace { workspace, revision, name },
            Pending::Other { what: "The workspace could not be renamed" },
        )]
    }

    /// Renames a view.
    pub fn rename_view(&mut self, view: ViewId, name: String) -> Vec<DaemonRequest> {
        let Some(revision) = self.view(view).map(|v| v.revision) else { return Vec::new() };
        vec![self.op(
            WorkbenchOp::RenameView { view, revision, name },
            Pending::Other { what: "The view could not be renamed" },
        )]
    }

    /// Deletes `surface` with its document and history, ending its live kernel with it (the
    /// dialog said so, spec §3.10 "Delete surface").
    pub fn delete_surface(&mut self, surface: SurfaceId) -> Vec<DaemonRequest> {
        let Some(revision) = self.surface(surface).map(|s| s.revision) else { return Vec::new() };
        let end_kernel = self.live_kernel(surface).map(|info| info.id);
        vec![self.op(
            WorkbenchOp::DeleteSurface { surface, revision, end_kernel },
            Pending::Other { what: "The notebook could not be deleted" },
        )]
    }

    /// Ends a kernel session (spec §3.10 "End kernel").
    pub fn end_kernel(&mut self, kernel: KernelSessionId) -> Vec<DaemonRequest> {
        vec![self.op(
            WorkbenchOp::EndKernel { kernel },
            Pending::Other { what: "The kernel could not be ended" },
        )]
    }

    /// Restarts the kernel of `surface` (spec §3.10 "Restart kernel"); the daemon adds the
    /// "Kernel restarted" cell.
    pub fn restart_kernel(&mut self, surface: SurfaceId) -> Vec<DaemonRequest> {
        // One restart at a time: a second one while the first is in flight would only end
        // the kernel session the first is starting.
        if self.pending.values().any(|p| matches!(p, Pending::RestartKernel(s) if *s == surface)) {
            return Vec::new();
        }
        vec![self.op(
            WorkbenchOp::RestartKernel { surface, size: None },
            Pending::RestartKernel(surface),
        )]
    }
}

/// The window's own selection, as it is cached (spec §10.4, F-015): which view is shown, the
/// focused and maximized pane of each view, and the collapsed workspaces.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selection {
    /// The view the window shows.
    pub active: Option<ViewId>,
    /// The focused pane of each view.
    pub focused: BTreeMap<ViewId, PaneId>,
    /// The maximized pane of each view.
    pub maximized: BTreeMap<ViewId, PaneId>,
    /// The workspaces collapsed in the sidebar.
    pub collapsed: BTreeSet<WorkspaceId>,
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
