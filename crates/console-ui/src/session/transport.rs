//! The seam between a [`SessionView`](super::SessionView) and whoever talks to the daemon
//! (spec §7.1: the GUI talks to the daemon only through the protocol).

use console_domain::BlockId;
use console_input::TerminalModes;
use console_protocol::pb;
use console_render::document::Request;

use crate::blocks::BlockAction;

/// What a [`SessionView`](super::SessionView) needs from whoever talks to the daemon
/// (spec §6.5, §7.1). A scripted fake implements it in tests; the connection worker
/// implements it for a real daemon.
///
/// # Contract
///
/// * [`send`](Self::send) never blocks.
/// * It is called on the UI thread, by a task, **when no update of the view is under way**:
///   the view queues its requests and hands them over, in order, after the update or the
///   draw that made them has returned. A transport may therefore answer at once, by calling
///   [`SessionView::receive`](super::SessionView::receive) from inside `send`; a request the
///   view makes in turn is handed over after the one in hand, never inside it.
/// * Every request is sent to the daemon once, in the order it was handed over. Input bytes
///   are never dropped and never overtake each other.
/// * A [`SessionRequest::Document`] request that has an answer is answered through
///   [`SessionView::receive`](super::SessionView::receive): see [`SessionMessage`].
/// * Dropping the view sends nothing (spec §4.5): the transport unsubscribes when it is
///   dropped itself.
pub trait SessionTransport: 'static {
    /// Takes one request for the daemon: subscribe, set window, fetch rows, input bytes,
    /// resize, or a block action.
    fn send(&mut self, request: SessionRequest);
}

/// One request of a [`SessionView`](super::SessionView) to the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionRequest {
    /// A request of the document model (spec §6.5): subscribe, move the window, fetch rows.
    /// `Subscribe` is answered with [`SessionMessage::Subscribed`], `FetchRows` with
    /// [`SessionMessage::Rows`] or [`SessionMessage::RowsFailed`].
    Document(Request),
    /// Input bytes for the session, already encoded for its current modes (spec §7.4). Mouse
    /// reports without SGR coordinates are not UTF-8: the bytes go to the daemon unchanged.
    Input(Vec<u8>),
    /// The size of the pane in cells (spec §5.5 item 6, §6.3). Never zero in either
    /// direction. Sent once per settled size.
    Resize {
        /// Columns, at least 1.
        cols: u16,
        /// Rows, at least 1.
        rows: u16,
    },
    /// The user asked for an action on a block (spec §4.6). The view performs none of them
    /// but collapsing; see [`BlockAction`] for what the receiver owes the user (a rerun is
    /// typed into the prompt and never submitted).
    Action {
        /// The block the action is for.
        block: BlockId,
        /// What was asked.
        action: BlockAction,
    },
}

/// What arrives for a [`SessionView`](super::SessionView). The owner hands the messages to
/// [`SessionView::receive`](super::SessionView::receive) **in the order the daemon sent
/// them** (contract C-1.2: a row response is valid exactly between the deltas it was sent
/// between).
#[derive(Debug, Clone, PartialEq)]
pub enum SessionMessage {
    /// A subscribe response, or one page of it.
    Subscribed(pb::DocumentSubscribeResponse),
    /// One frame of the delta stream.
    Delta(pb::DocumentDelta),
    /// The answer to a row request, together with that request.
    Rows {
        /// The request as the view sent it.
        request: pb::BlockRowsRequest,
        /// The daemon's answer.
        response: pb::BlockRowsResponse,
    },
    /// A row request got an error or no answer. Every row request is settled exactly once,
    /// with this or with [`SessionMessage::Rows`], and never after a
    /// [`SessionMessage::ConnectionReset`].
    RowsFailed(pb::BlockRowsRequest),
    /// The session's terminal modes changed (spec §5.7): later input is encoded with them.
    Modes(TerminalModes),
    /// The connection was lost or replaced. It comes before anything of the new connection;
    /// the view subscribes again with its next frame.
    ConnectionReset,
}
