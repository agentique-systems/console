//! The seam between the connection worker and the IPC client (spec §7.1–§7.4).
//!
//! The worker in [`super::worker`] only knows these types. In the application they are
//! implemented over `console-client` ([`super::ClientConnector`]); in headless tests a scripted
//! fake plays the daemon, so connecting, reconnecting, backing off, and the notebook's
//! document, output, and live screens are tested without a daemon, a pipe or a window.
//!
//! What crosses the seam is domain values, not wire messages: [`DaemonEvent`]s from the daemon
//! and [`DaemonRequest`]s to it. The link translates both to and from the client protocol
//! (`console-protocol`), so the notebook never sees an encoding.
//!
//! # The workbench (spec §3.9, §3.10)
//!
//! The link lists the whole workbench ([`WorkbenchState`]) when a connection opens, when the
//! window asks ([`DaemonRequest::Refresh`]), and after every workbench operation
//! ([`DaemonRequest::Workbench`]) except a layout transaction, a rename, a run batch, or a
//! settings request that succeeded, whose answer carries what changed. A daemon of client
//! protocol 2.3 also streams what other clients change ([`DaemonEvent::WorkbenchChanged`]): a
//! view `console runbook open` made, for example.
//!
//! Nothing ends a kernel unless the user chose it: the only requests here that end one are
//! [`WorkbenchOp::EndKernel`], [`WorkbenchOp::RestartKernel`], and the kernels a user named in a
//! lifecycle dialog ([`WorkbenchOp::CloseView`], [`WorkbenchOp::DeleteWorkspace`],
//! [`WorkbenchOp::DeleteSurface`]). Closing a window, dropping an entity, or losing the
//! connection sends none of them (spec §3.10 invariant). No request stops the daemon.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use console_domain::clipboard::{ClipboardPolicy, ClipboardRequest};
use console_domain::completion::{CompletionRequest, Completions};
use console_domain::document::{Delta, NewCell, Snapshot};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::{HistoryEntry, HistoryQuery};
use console_domain::ids::{
    AssetId, CellId, DocumentId, ItemId, KernelSessionId, PaneId, ProfileId, RunId, SurfaceId,
    ViewId, WorkspaceId,
};
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelSessionInfo, Profile, TerminalSize};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::RunMarks;
use console_domain::screen::ScreenUpdate;
use console_domain::search::{SearchPage, SearchRequest};
use console_domain::workspace::{
    LayoutNode, ScrollAnchor, Surface, View, Workspace, WorkspaceSettings,
};
use console_protocol::client::{
    ClipboardSettled, ItemContent, LastInput, ResolvedLink, WorkbenchChange,
};
use console_protocol::common::ErrorCode;

use crate::rich::image::ImageRefusal;
use crate::rich::store::Cancel;

/// A boxed future, as an object-safe trait method returns it.
pub type LinkFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Makes connections to the daemon (spec §6.8 "Start and discovery", §7.2).
///
/// The worker owns one connector for as long as its window exists and asks it for a new
/// connection whenever the previous one has ended.
pub trait Connector: Send + 'static {
    /// Connects to the daemon and completes the handshake, starting the daemon first if this
    /// connector is allowed to. Dropping the future abandons the attempt.
    fn connect(&mut self) -> LinkFuture<'_, Result<Connected, ConnectError>>;
}

/// One connection to the daemon after the handshake (spec §7.2).
///
/// Dropping it closes the connection. That ends nothing in the daemon (spec §3.10 invariant,
/// §7.5).
pub struct Connected {
    /// The daemon at the other end, as it described itself in the handshake.
    pub daemon: DaemonIdentity,
    /// What the daemon says on this connection.
    pub link: Box<dyn Link>,
    /// Where requests for this connection go. Their outcomes come back as [`DaemonEvent`]s on
    /// `link`. The connection ignores what is still queued when it ends.
    pub requests: async_channel::Sender<DaemonRequest>,
}

/// An open connection.
pub trait Link: Send {
    /// The next thing the daemon said, in the order it said it; `Err` with the reason as text
    /// once the connection has ended. Waits without polling.
    fn next(&mut self) -> LinkFuture<'_, Result<DaemonEvent, String>>;
}

/// The daemon a [`Link`] is connected to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonIdentity {
    /// The daemon's version string. Untrusted text: shown only through
    /// [`display_line`](super::display_line).
    pub version: String,
    /// The value the daemon process chose when it started (spec §7.2). Another value than on
    /// the previous connection is another daemon process: every sequence number the window
    /// held is void.
    pub instance: [u8; 16],
}

/// Why [`Connector::connect`] produced no connection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectError {
    /// A daemon answered, but the two sides share no protocol version (spec §6.8 "Version
    /// skew", §7.2). Trying again soon cannot help.
    #[error("{detail}")]
    Incompatible {
        /// Which side is older, as far as that is known, and the versions involved.
        detail: String,
    },
    /// Anything else: no daemon, the daemon could not be started, the handshake failed. Worth
    /// another attempt.
    #[error("{0}")]
    Failed(String),
}

/// Where the surface a notebook pane shows is placed (spec §2.2: workspace → view → pane →
/// surface), as the window's workbench gives it to the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The view the pane belongs to.
    pub view: ViewId,
    /// The pane.
    pub pane: PaneId,
    /// The surface the pane shows.
    pub surface: Surface,
    /// The pane's recorded scroll anchor (spec §2.1 "Pane", §8.2).
    pub scroll: Option<ScrollAnchor>,
    /// The pane's recorded follow mode (spec §8.2).
    pub follow: bool,
}

/// The workbench as the daemon lists it (spec §2.2, §7.3 "Queries"): every workspace, every
/// view of each (closed ones included), every surface, and every profile, each in the daemon's
/// order. Kernel sessions arrive by subscription ([`DaemonEvent::Kernel`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkbenchState {
    /// The workspaces.
    pub workspaces: Vec<Workspace>,
    /// The views of every workspace, open and closed.
    pub views: Vec<View>,
    /// The surfaces.
    pub surfaces: Vec<Surface>,
    /// The profiles a notebook can be created from (spec §10.6).
    pub profiles: Vec<Profile>,
}

/// One workspace, view, layout, surface, or kernel operation (spec §3.9, §3.10, §7.3). Each
/// names its target by ID and carries the revision it is based on where the daemon checks one.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkbenchOp {
    /// Create a workspace.
    CreateWorkspace {
        /// Its name.
        name: String,
    },
    /// Rename a workspace.
    RenameWorkspace {
        /// The workspace.
        workspace: WorkspaceId,
        /// Its revision.
        revision: u64,
        /// The new name.
        name: String,
    },
    /// Delete a workspace and its views, ending exactly `end_kernels` (spec §3.10).
    DeleteWorkspace {
        /// The workspace.
        workspace: WorkspaceId,
        /// Its revision.
        revision: u64,
        /// The kernels the user chose to end.
        end_kernels: Vec<KernelSessionId>,
    },
    /// Append a view to a workspace.
    CreateView {
        /// The workspace.
        workspace: WorkspaceId,
        /// The view's name.
        name: String,
        /// Its layout; `None` for a view without panes.
        layout: Option<LayoutNode>,
    },
    /// Rename a view.
    RenameView {
        /// The view.
        view: ViewId,
        /// Its revision.
        revision: u64,
        /// The new name.
        name: String,
    },
    /// Close (archive) a view, ending exactly `end_kernels` (spec §3.10).
    CloseView {
        /// The view.
        view: ViewId,
        /// Its revision.
        revision: u64,
        /// The kernels the user chose to end.
        end_kernels: Vec<KernelSessionId>,
    },
    /// Reopen a closed view.
    ReopenView {
        /// The view.
        view: ViewId,
        /// Its revision.
        revision: u64,
    },
    /// One layout transaction (spec §3.9).
    ApplyLayout {
        /// The view.
        view: ViewId,
        /// The revision the new layout is based on.
        revision: u64,
        /// The whole new layout, in canonical form; `None` leaves the view without panes.
        layout: Option<LayoutNode>,
    },
    /// Create a notebook surface from a profile. Starts no kernel.
    CreateSurface {
        /// The profile.
        profile: ProfileId,
        /// The surface's title.
        title: String,
    },
    /// Delete a surface with its document and history (spec §3.10, always confirmed).
    DeleteSurface {
        /// The surface.
        surface: SurfaceId,
        /// Its revision.
        revision: u64,
        /// Its live kernel, which the user chose to end with it.
        end_kernel: Option<KernelSessionId>,
    },
    /// Start a kernel session on a surface without a live one.
    StartKernel {
        /// The surface.
        surface: SurfaceId,
        /// The terminal size; `None`: the daemon's default.
        size: Option<TerminalSize>,
    },
    /// End the surface's kernel and start a new kernel session on it (spec §3.10).
    RestartKernel {
        /// The surface.
        surface: SurfaceId,
        /// The terminal size; `None`: the daemon's default.
        size: Option<TerminalSize>,
    },
    /// End a kernel session (spec §3.10 "End kernel").
    EndKernel {
        /// The kernel session.
        kernel: KernelSessionId,
    },
    /// Open a runbook the window parsed (`import_runbook`, spec §3.7): a new notebook surface
    /// whose command cells are imported and have no runs. Starts no kernel; runs nothing.
    ImportRunbook {
        /// The surface's title.
        title: String,
        /// The profile its kernel will start from.
        profile: ProfileId,
        /// The cells, in order.
        cells: Vec<NewCell>,
    },
    /// Run all, from here, or a selection (`run_cells`, spec §3.6): one run of each cell, in
    /// order, each at the revision the user confirmed; the rest is withdrawn at the first
    /// failure. Carried in order after a [`WorkbenchOp::StartKernel`] sent before it.
    RunCells {
        /// The document.
        document: DocumentId,
        /// Each cell with the revision the confirmation showed.
        cells: Vec<(CellId, u64)>,
    },
    /// Read a workspace's settings (`get_workspace_settings`, spec §10.6).
    GetWorkspaceSettings {
        /// The workspace.
        workspace: WorkspaceId,
    },
    /// Replace a workspace's clipboard setting at the settings' revision
    /// (`set_workspace_settings`, spec §12.2).
    SetWorkspaceSettings {
        /// The workspace.
        workspace: WorkspaceId,
        /// The settings' own revision.
        revision: u64,
        /// The new clipboard setting.
        clipboard: ClipboardPolicy,
    },
}

impl WorkbenchOp {
    /// Whether the window lists the workbench again after the operation's answer (see the
    /// module documentation): every operation except a layout transaction, a rename, a run
    /// batch, or a settings request that succeeded.
    #[must_use]
    pub fn refreshes_after(&self, succeeded: bool) -> bool {
        !(succeeded
            && matches!(
                self,
                Self::ApplyLayout { .. }
                    | Self::RenameView { .. }
                    | Self::RenameWorkspace { .. }
                    | Self::RunCells { .. }
                    | Self::GetWorkspaceSettings { .. }
                    | Self::SetWorkspaceSettings { .. }
            ))
    }
}

/// What a successful [`WorkbenchOp`] answered.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkbenchReply {
    /// The workspace as it is now.
    Workspace(Workspace),
    /// The view as it is now.
    View(View),
    /// The surface as it is now.
    Surface(Surface),
    /// The kernel session that was started.
    Kernel(Box<KernelSessionInfo>),
    /// A workspace's settings.
    Settings(WorkspaceSettings),
    /// The runs a batch queued, in the order of its cells.
    Runs(Vec<RunId>),
    /// Done; nothing to return.
    Done,
}

/// Why a request failed: the daemon's typed error code, if it answered with one, and its text
/// (untrusted: shown only through [`display_line`](super::display_line)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestError {
    /// The daemon's error code (spec §7.3); `None` when the connection or the decoding failed.
    pub code: Option<ErrorCode>,
    /// What happened.
    pub message: String,
}

/// Lines of one output stream, as a fetch returned them (spec §7.4 kind 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLines {
    /// The stream.
    pub source: OutputSource,
    /// The index of `lines[0]`.
    pub first_line: u64,
    /// The lines, in order; immutable once appended.
    pub lines: Vec<LogicalLine>,
    /// The stream's size when the daemon answered.
    pub size: OutputSize,
}

/// What a failed request was for, as a [`DaemonEvent::Failed`] names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// The subscription to this document.
    SubscribeDocument(DocumentId),
    /// The subscription to this run's live screen.
    SubscribeScreen(RunId),
    /// A fetch of a stream's lines.
    Fetch {
        /// The stream.
        source: OutputSource,
        /// The first line that was asked for.
        first_line: u64,
    },
    /// A document operation (insert, edit, move, delete, run again, interrupt, cancel, clear).
    Document,
    /// A command submitted from the input editor to this document.
    Submit(DocumentId),
    /// Input for this run.
    Input(RunId),
    /// Saving the pane's draft.
    PaneState,
    /// The completion request with this id.
    Complete(u64),
    /// The history query with this id.
    History(u64),
    /// The search page with this id.
    Search(u64),
    /// Listing the workbench.
    Workbench,
    /// Reading this pane's draft.
    PaneDraft(PaneId),
    /// Fetching this typed output item's content (`fetch_item`).
    Item(ItemId),
}

/// What the daemon said, as domain values (spec §7.3, §7.4).
#[derive(Debug, Clone, PartialEq)]
pub enum DaemonEvent {
    /// The workbench as the daemon lists it: the first event of every connection, and the
    /// answer to [`DaemonRequest::Refresh`] and to most [`DaemonRequest::Workbench`] operations.
    Workbench(Box<WorkbenchState>),
    /// The answer to [`DaemonRequest::Workbench`] with this id.
    Answered {
        /// The request's id.
        id: u64,
        /// What the daemon answered.
        result: Result<WorkbenchReply, RequestError>,
    },
    /// The answer to [`DaemonRequest::GetPaneDraft`]: the pane's draft, empty when it has none.
    PaneDraft {
        /// The view.
        view: ViewId,
        /// The pane.
        pane: PaneId,
        /// The draft.
        draft: String,
    },
    /// A kernel session the daemon holds, or a change of one (spec §6.6).
    Kernel(KernelSessionInfo),
    /// The last typing (keyboard input) the daemon accepted for a kernel session, and whether
    /// it came on this window's connection (client protocol 2.3, spec §4.6 "a pane shows an
    /// indicator when another client typed into the session in the last 10 s"). It follows the
    /// session's [`DaemonEvent::Kernel`].
    LastInput {
        /// The kernel session.
        kernel: KernelSessionId,
        /// When, and whether this window sent it.
        input: LastInput,
    },
    /// A whole document: after subscribing, or when the deltas since `resume_after` were not
    /// kept (spec §7.4 kind 1).
    Snapshot(Snapshot),
    /// The next document delta.
    Delta(Delta),
    /// The daemon ended the document subscription; the window subscribes again
    /// (`client.md`: deleted, or the client fell behind its bounded queue).
    DocumentEnded(DocumentId),
    /// A change of a live screen (spec §7.4 kind 3).
    Screen(ScreenUpdate),
    /// The daemon ended a live-screen subscription: the run finished, or this window fell
    /// behind (then it subscribes again while the run runs).
    ScreenEnded(RunId),
    /// Lines that were fetched.
    Lines(OutputLines),
    /// The answer to [`DaemonRequest::Complete`] (C-2.1 `completions`).
    Completions {
        /// The request's id.
        id: u64,
        /// The items.
        completions: Completions,
    },
    /// The answer to [`DaemonRequest::QueryHistory`] (C-2.1 `history`).
    History {
        /// The request's id.
        id: u64,
        /// The entries, newest first.
        entries: Vec<HistoryEntry>,
        /// Older entries exist.
        more: bool,
    },
    /// The answer to [`DaemonRequest::Search`] (C-2.2 `search_results`), checked as far as it
    /// can be without its request.
    SearchResults {
        /// The request's id.
        id: u64,
        /// The page.
        page: SearchPage,
    },
    /// The daemon answered [`DaemonRequest::Search`] with `BUSY`: a newer search of the same
    /// scope came on this connection while the page waited (client.md "Search"). Not a failure:
    /// the page may be asked for again.
    SearchBusy {
        /// The request's id.
        id: u64,
    },
    /// The answer to [`DaemonRequest::TranslatePath`]: the path, or the daemon's reason
    /// (untrusted text, shown only bounded).
    PathTranslated {
        /// The request's id.
        id: u64,
        /// The path in the environment asked for.
        result: Result<EnvPath, String>,
    },
    /// The answer to [`DaemonRequest::ResolveLink`]: where the file opens (checked to be a
    /// local file, `ResolvedLink::validate`), or the daemon's reason.
    LinkResolved {
        /// The request's id.
        id: u64,
        /// The file.
        result: Result<ResolvedLink, String>,
    },
    /// A request failed; `error` is the daemon's text (untrusted, shown only bounded).
    Failed {
        /// What was asked for.
        request: RequestKind,
        /// Why it failed.
        error: String,
    },
    /// A program asked to write the clipboard (OSC 52, client protocol 2.2): write it, or with
    /// `ask` ask the user (`crate::clipboard`).
    Clipboard(ClipboardRequest),
    /// The question about a kernel session's clipboard writes was answered (by any client).
    ClipboardSettled(ClipboardSettled),
    /// The answer to [`DaemonRequest::FetchItem`]: a typed output item's payload and whole
    /// fallback text (spec §9.1; untrusted).
    ItemContent(ItemContent),
    /// The answer to [`DaemonRequest::FetchImage`]: an image item's asset, whole, or why it is
    /// not shown (refused from its header, or not available).
    Image {
        /// The item.
        item: ItemId,
        /// The asset's bytes (untrusted), or why not.
        bytes: Result<Arc<Vec<u8>>, ImageRefusal>,
    },
    /// The answer to [`DaemonRequest::FetchText`]: a finished run's whole output as text, or
    /// `None` when it could not be fetched whole within the bound.
    Text {
        /// The stream.
        source: OutputSource,
        /// Its text (untrusted output).
        text: Option<String>,
    },
    /// A [`DaemonRequest::FetchItem`], [`DaemonRequest::FetchImage`], or
    /// [`DaemonRequest::FetchText`] the link had no room for (too many wait): not a failure;
    /// the pane asks again after its retry delay.
    NoRoom(Box<DaemonRequest>),
    /// A workspace, view, surface, profile, or setting changed (client protocol 2.3's
    /// workbench stream): by another client, or by this window.
    WorkbenchChanged(Box<WorkbenchChange>),
    /// The daemon ended the workbench stream (this window fell behind): the window subscribes
    /// again after the last event it was given, if any ([`DaemonRequest::SubscribeWorkbench`]).
    WorkbenchEnded(Option<u64>),
}

/// What the window asks of the daemon (spec §7.3). Every request names its target by ID.
#[derive(Debug, Clone, PartialEq)]
pub enum DaemonRequest {
    /// List the workbench again: answered with [`DaemonEvent::Workbench`].
    Refresh,
    /// Subscribe to the workbench stream again after the event `resume_after` (client.md "The
    /// workbench stream"); answered with [`DaemonEvent::Workbench`] when the daemon no longer
    /// keeps the events after it.
    SubscribeWorkbench {
        /// The last event applied, from this connection's daemon.
        resume_after: Option<u64>,
    },
    /// A workspace, view, layout, surface, or kernel operation: answered with
    /// [`DaemonEvent::Answered`] carrying `id`, then (see [`WorkbenchOp::refreshes_after`]) with
    /// [`DaemonEvent::Workbench`].
    Workbench {
        /// Names the answer.
        id: u64,
        /// The operation.
        op: WorkbenchOp,
    },
    /// Read a pane's draft: answered with [`DaemonEvent::PaneDraft`].
    GetPaneDraft {
        /// The view.
        view: ViewId,
        /// The pane.
        pane: PaneId,
    },
    /// Subscribe to a document's metadata; with `resume_after`, only the deltas after that
    /// sequence number (same daemon instance only, spec §7.2).
    SubscribeDocument {
        /// The document.
        document: DocumentId,
        /// The last sequence number applied, from the same daemon instance.
        resume_after: Option<u64>,
    },
    /// End a document subscription: no pane shows the document any more.
    UnsubscribeDocument(DocumentId),
    /// Subscribe to a running run's live screen.
    SubscribeScreen(RunId),
    /// End a live-screen subscription.
    UnsubscribeScreen(RunId),
    /// Fetch lines `[first_line, first_line + max_lines)` of an output stream, or fewer.
    Fetch {
        /// The stream.
        source: OutputSource,
        /// The first line wanted.
        first_line: u64,
        /// At most this many lines.
        max_lines: u32,
    },
    /// Run a command cell again, in the kernel's current state (spec §3.6).
    RunAgain {
        /// The document.
        document: DocumentId,
        /// The cell.
        cell: CellId,
        /// The cell's revision the request is based on.
        revision: u64,
    },
    /// Interrupt a running run (spec §3.10 "Interrupt").
    Interrupt {
        /// The document.
        document: DocumentId,
        /// The run.
        run: RunId,
    },
    /// Insert a command cell without runs or a Markdown cell after `after` (`None`: at the
    /// start) (`insert_cell`, spec §3.6 "Insert anywhere", §3.7).
    InsertCell {
        /// The document.
        document: DocumentId,
        /// The cell it follows.
        after: Option<CellId>,
        /// What it holds.
        content: NewCell,
    },
    /// Edit a cell at `revision` (`edit_cell`): a command cell's text before its first run, its
    /// draft afterwards (spec §3.6 "Edit and run"); a Markdown cell's source (spec §3.7).
    EditCell {
        /// The document.
        document: DocumentId,
        /// The cell.
        cell: CellId,
        /// The cell's revision the edit is based on.
        revision: u64,
        /// The new text.
        text: String,
    },
    /// Edit a command cell at `revision` and run it (spec §3.6 "Edit and run"): `edit_cell`,
    /// then `run_cell` at the revision the edit answered with, so that the run takes exactly
    /// this text.
    EditAndRun {
        /// The document.
        document: DocumentId,
        /// The cell.
        cell: CellId,
        /// The cell's revision the edit is based on.
        revision: u64,
        /// The text to run.
        text: String,
    },
    /// Move a cell after `after` (`None`: to the start) (`move_cell`, spec §3.6: moving never
    /// changes or re-executes a run).
    MoveCell {
        /// The document.
        document: DocumentId,
        /// The cell.
        cell: CellId,
        /// The cell it follows afterwards.
        after: Option<CellId>,
    },
    /// Delete a cell at `revision`, with its runs (`delete_cell`, spec §3.4).
    DeleteCell {
        /// The document.
        document: DocumentId,
        /// The cell.
        cell: CellId,
        /// The cell's revision the deletion is based on.
        revision: u64,
    },
    /// Withdraw a queued run (`cancel_run`, spec §3.6).
    CancelRun {
        /// The document.
        document: DocumentId,
        /// The run.
        run: RunId,
    },
    /// Delete the output of one finished run (`clear_output`, spec §3.10 "Clear output").
    ClearRunOutput(RunId),
    /// Pin or bookmark a run, or take the marks off (`set_run_marks`, spec §3.4, §10.3).
    SetRunMarks {
        /// The document.
        document: DocumentId,
        /// The run.
        run: RunId,
        /// Its marks from now on.
        marks: RunMarks,
    },
    /// Append a command cell with this text and run it; the daemon queues it while another
    /// run is in progress (`submit_command`, spec §3.3, §3.6).
    Submit {
        /// The document.
        document: DocumentId,
        /// Exactly the text the user submitted.
        text: String,
    },
    /// An input event for a running run, in order (`input`, spec §4.6, §5.5).
    Input {
        /// The run.
        run: RunId,
        /// The event.
        event: InputEvent,
    },
    /// Persist the pane's state (`set_pane_state`, spec §2.1 "Pane", §3.3, §8.2).
    SetPaneState {
        /// The view.
        view: ViewId,
        /// The pane.
        pane: PaneId,
        /// The scroll anchor; `None` at the end of the document.
        scroll: Option<ScrollAnchor>,
        /// Follow mode.
        follow: bool,
        /// The input draft when it changed (empty clears it); `None` keeps the stored one.
        draft: Option<String>,
    },
    /// This window's terminal size for a kernel session (`resize`, spec §7.6); with `claim`,
    /// this window becomes the size authority (its live cell got the keyboard focus).
    Resize {
        /// The kernel session.
        kernel: KernelSessionId,
        /// The size that fits this window's pane.
        size: TerminalSize,
        /// Claim the size authority.
        claim: bool,
    },
    /// Complete the text around the editor's caret (`complete`, C-2.1, spec §4.8).
    Complete {
        /// Names the answer ([`DaemonEvent::Completions`]).
        id: u64,
        /// The surface whose kernel completes.
        surface: SurfaceId,
        /// The text before and after the caret.
        request: CompletionRequest,
    },
    /// A page of Console's command history (`query_history`, C-2.1, spec §3.3).
    QueryHistory {
        /// Names the answer ([`DaemonEvent::History`]).
        id: u64,
        /// The filters.
        query: HistoryQuery,
        /// The page after the entry of this run; `None` for the first page.
        after: Option<RunId>,
        /// Most entries wanted.
        limit: u32,
    },
    /// The user's answer to the question about a kernel session's clipboard writes
    /// (`decide_clipboard`, C-2.2, spec §12.2). What is written follows from the daemon's
    /// [`DaemonEvent::ClipboardSettled`], never from this answer's reply.
    DecideClipboard {
        /// The kernel session.
        kernel: KernelSessionId,
        /// Allow its writes for the kernel session; `false` denies them.
        allow: bool,
    },
    /// One page of a search of output (`search`, C-2.2, spec §3.8, F-019).
    Search {
        /// Names the answer ([`DaemonEvent::SearchResults`]).
        id: u64,
        /// The scope, the text, and where the page continues.
        request: SearchRequest,
    },
    /// A typed output item's content (`fetch_item`, client 2.3, spec §9.1): answered with
    /// [`DaemonEvent::ItemContent`].
    FetchItem(ItemId),
    /// An image item's asset, whole (`fetch_asset` in parts, spec §9.5): its first part is
    /// checked before the rest is fetched ([`crate::rich::image::check_header`]). Answered
    /// with [`DaemonEvent::Image`].
    FetchImage {
        /// The item.
        item: ItemId,
        /// Its asset.
        asset: AssetId,
        /// The asset's size, as its descriptor says (at most 100 MB).
        size: u64,
        /// Set once the pane that asked no longer wants it: the fetch stops between parts.
        cancel: Cancel,
    },
    /// Lines `first_line..end` of a finished run's output as one text, fetched in pages and
    /// joined as a copy joins them, outside the window's line cache, to recognize it (spec
    /// §9.3); at most [`crate::rich::recognize::MAX_RECOGNIZED_BYTES`]. Answered with
    /// [`DaemonEvent::Text`].
    FetchText {
        /// The stream.
        source: OutputSource,
        /// Its first line kept.
        first_line: u64,
        /// The end of its lines.
        end: u64,
        /// Set once the pane that asked no longer wants it: the fetch stops between pages.
        cancel: Cancel,
    },
    /// The same file in another execution environment (`translate_path`, client 2.3, spec
    /// §13.4: a file dropped on a WSL2 surface), translated inside the distribution. Answered
    /// with [`DaemonEvent::PathTranslated`].
    TranslatePath {
        /// Names the answer.
        id: u64,
        /// An absolute path.
        path: EnvPath,
        /// The environment wanted.
        to: ExecEnv,
    },
    /// The file a `file:` URI printed in a kernel session names (`resolve_link`, client 2.3,
    /// spec §13.4). Answered with [`DaemonEvent::LinkResolved`].
    ResolveLink {
        /// Names the answer.
        id: u64,
        /// The kernel session that printed it.
        kernel: KernelSessionId,
        /// The URI.
        uri: String,
    },
}
