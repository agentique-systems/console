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
//! There is deliberately no request here that stops the daemon or ends a kernel: the GUI owns
//! nothing (spec §2.2 "Clients own no state that matters", §3.10).

use std::future::Future;
use std::pin::Pin;

use console_domain::completion::{CompletionRequest, Completions};
use console_domain::document::{Delta, Snapshot};
use console_domain::history::{HistoryEntry, HistoryQuery};
use console_domain::ids::{CellId, DocumentId, KernelSessionId, PaneId, RunId, SurfaceId, ViewId};
use console_domain::input::InputEvent;
use console_domain::kernel::{KernelSessionInfo, TerminalSize};
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::screen::ScreenUpdate;
use console_domain::workspace::{ScrollAnchor, Surface};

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

/// Where the surface this window shows is placed (spec §2.2: workspace → view → pane →
/// surface). The link finds it after each connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The view the pane belongs to.
    pub view: ViewId,
    /// The pane.
    pub pane: PaneId,
    /// The surface the pane shows.
    pub surface: Surface,
    /// The pane's input draft as the daemon keeps it (`get_pane_draft`, spec §3.3); empty when
    /// it has none.
    pub draft: String,
    /// The pane's recorded scroll anchor (spec §2.1 "Pane", §8.2).
    pub scroll: Option<ScrollAnchor>,
    /// The pane's recorded follow mode (spec §8.2).
    pub follow: bool,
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
    /// A document operation (run again, interrupt).
    Document,
    /// A command submitted from the input editor.
    Submit,
    /// Input for this run.
    Input(RunId),
    /// Saving the pane's draft.
    PaneState,
    /// The completion request with this id.
    Complete(u64),
    /// The history query with this id.
    History(u64),
}

/// What the daemon said, as domain values (spec §7.3, §7.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonEvent {
    /// Where the surface this window shows is placed; `None` when the daemon has no view with
    /// a pane yet. The first event of every connection.
    Placement(Option<Placement>),
    /// A kernel session the daemon holds, or a change of one (spec §6.6).
    Kernel(KernelSessionInfo),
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
    /// A request failed; `error` is the daemon's text (untrusted, shown only bounded).
    Failed {
        /// What was asked for.
        request: RequestKind,
        /// Why it failed.
        error: String,
    },
}

/// What the window asks of the daemon (spec §7.3). Every request names its target by ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonRequest {
    /// Subscribe to a document's metadata; with `resume_after`, only the deltas after that
    /// sequence number (same daemon instance only, spec §7.2).
    SubscribeDocument {
        /// The document.
        document: DocumentId,
        /// The last sequence number applied, from the same daemon instance.
        resume_after: Option<u64>,
    },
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
}
