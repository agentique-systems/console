//! The window's terminal session, as the connection worker keeps it (spec §4.1, §4.5, §6.2,
//! §6.3, §6.5, §7.1).
//!
//! [`Terminal`] is the worker's state of the one session a window shows. It is synchronous:
//! the worker hands it what happened (a connection, a stream item, an input reply, a command
//! of the view) and it makes the requests that do not wait (stream requests, input) on the
//! [`Link`] itself, and leaves what waits (creating the session, a resize) and what goes to
//! the window in a [`Step`] that the worker carries out.
//!
//! # Rules
//!
//! * **Input is never dropped silently, never reordered, never typed twice.** Every input is
//!   cut into parts of at most [`INPUT_CHUNK`] bytes, each with its own idempotency key, and
//!   kept with its key until the daemon answered it. Parts are sent in order; after a lost
//!   connection every unanswered part is sent again, in order, with the same key (the daemon
//!   types a repeated key once). Input the daemon refuses, and input for a session that is
//!   lost, is counted and shown ([`TerminalShown::refused_inputs`]).
//! * **The newest size wins.** At most one resize is under way; a size asked for meanwhile
//!   follows when it ends, and the size is sent again on every new connection (a resize is
//!   not part of the stream).
//! * **The view's connection.** Each time the session is attached on a connection, the view
//!   is reset ([`ToView::Reset`]) and subscribes again. Its document requests carry the epoch
//!   of the reset they follow; a request of an older epoch, or one made while the session is
//!   not attached, is of a connection that is gone and is not sent.
//! * **Modes on every subscribe.** Before a subscribe request of the view goes out, the view
//!   is given the session's current modes, and again whenever a session event changes them:
//!   input after them is encoded with them.
//! * **A new daemon voids everything** (`instance_id`): the session is lost; nothing is
//!   created behind the user's back. The window offers a new session ([`Command::NewSession`]).
//! * **Nothing here ends a session** (spec §4.5): [`Link`] has no such request.

use std::collections::{HashMap, VecDeque};

use console_client::{Failure, InputReply, NewSession, OperationId, SessionInfo, StreamItem, Wire};
use console_domain::{DocumentId, ExitStatus, LaunchSpec, ResourceId, SessionState};
use console_input::{MouseMode, TerminalModes};
use console_protocol::pb;
use console_render::document::Request;

use super::link::{DaemonIdentity, Link, LinkError};
use super::status::{ERROR_MAX_COLS, display_line};
use crate::session::{SessionMessage, SessionRequest};

/// The largest part an input is cut into, in bytes *(tunable)*. Far below the frame limit of
/// 4 MiB, so a large paste never fails for its size.
pub const INPUT_CHUNK: usize = 64 * 1024;

/// Input parts the worker holds until the daemon has answered them *(tunable)*. It is
/// `console_client::MAX_OUTSTANDING_INPUTS`, so the client never refuses one for backlog.
/// While this many are held the worker takes no command, the window's queue fills, and the
/// window refuses further input visibly.
pub const MAX_PENDING_INPUTS: usize = console_client::MAX_OUTSTANDING_INPUTS;

/// Bytes of input the worker holds until the daemon has answered them *(tunable)*; as
/// [`MAX_PENDING_INPUTS`].
pub const MAX_PENDING_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// The size a session is created with before its pane has a size of its own: the view sends
/// its size as soon as it has one.
pub const INITIAL_SIZE: (u16, u16) = (120, 30);

/// Session events of other sessions remembered while a session is being created: the newest
/// event of the new session may arrive before the answer that names it.
const EARLY_EVENTS: usize = 64;

/// A command of the window for the worker.
#[derive(Debug)]
pub(crate) enum Command {
    /// A request of the session view of `document`, made after the reset of `epoch`.
    View { document: DocumentId, epoch: u64, request: SessionRequest },
    /// The view of `document` is gone: end its subscription (nothing else).
    Unsubscribe { document: DocumentId },
    /// The user asked for a new session in place of one that is lost or ended.
    NewSession,
    /// The view of `epoch` gave up (its document model refused twice): connect again.
    Resync { epoch: u64 },
    /// Look at the [`Control`] requests. Carries nothing: a full queue may drop it, and the
    /// worker looks at them on every turn of its loop anyway.
    Wake,
}

/// The window's rare control requests, which must not be lost to a full command queue: they
/// are kept here, one of each kind, and the worker takes them on every turn of its loop
/// ([`Command::Wake`] only makes that turn come sooner).
#[derive(Debug, Default)]
pub(crate) struct Control {
    new_session: bool,
    resync: Option<u64>,
}

impl Control {
    /// Asks for a new session.
    pub(crate) fn new_session(&mut self) {
        self.new_session = true;
    }

    /// Asks for a new connection for the view of `epoch`.
    pub(crate) fn resync(&mut self, epoch: u64) {
        self.resync = Some(epoch);
    }

    /// The requests, as commands, in a fixed order; none are left.
    pub(crate) fn take(&mut self) -> Vec<Command> {
        let mut commands = Vec::new();
        if std::mem::take(&mut self.new_session) {
            commands.push(Command::NewSession);
        }
        if let Some(epoch) = self.resync.take() {
            commands.push(Command::Resync { epoch });
        }
        commands
    }
}

/// What the worker hands the window for its session view, in order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToView {
    /// The session is attached on a connection: the view's requests from now on carry
    /// `epoch`. With `reset`, the session was shown before (this is a new connection for it):
    /// the view is reset and subscribes again. Without, the session is new and so will be its
    /// view, which is not reset (a view of another session is left as it is).
    ///
    /// A request the view queued just before a reset is handed over after it and may carry
    /// the new epoch; it is then sent on the new connection once. That is harmless: the model
    /// ignores an answer it does not wait for, and asks again for rows it does not get.
    Reset { epoch: u64, reset: bool },
    /// A message for the view of `document`.
    Message { document: DocumentId, message: SessionMessage },
    /// The answer to a window request of the view of `document`, with its request.
    Window {
        document: DocumentId,
        request: pb::DocumentSetWindowRequest,
        response: pb::DocumentSetWindowResponse,
    },
}

/// Where the window's session is (spec §6.2), as the status line says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPhase {
    /// The session is being created.
    Starting,
    /// The session is attached on the current connection; its state is in the info.
    Attached,
    /// The connection is down, or not yet attached again: what is shown is the last known
    /// state.
    Reconnecting,
    /// The daemon no longer has the session: it was restarted, or the session is gone.
    Lost,
    /// The daemon refused to create the session; the text says why (untrusted, bounded).
    CreateFailed(String),
}

/// What the window shows about its session: a projection of daemon state (spec §7.1).
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalShown {
    /// Where the session is.
    pub phase: SessionPhase,
    /// The session as the daemon last described it; `None` before it was created.
    pub info: Option<SessionInfo>,
    /// Inputs that were not typed: the daemon refused them, or their session was lost.
    pub refused_inputs: u64,
}

impl TerminalShown {
    /// The document the session view shows, once there is one.
    #[must_use]
    pub fn document(&self) -> Option<DocumentId> {
        self.info.as_ref().and_then(|info| info.document)
    }

    /// Whether the window offers to start a new session: the session is lost, could not be
    /// created, or has ended.
    #[must_use]
    pub fn offers_new_session(&self) -> bool {
        match self.phase {
            SessionPhase::Lost | SessionPhase::CreateFailed(_) => true,
            SessionPhase::Starting | SessionPhase::Reconnecting => false,
            SessionPhase::Attached => self.info.as_ref().is_some_and(ended),
        }
    }
}

/// Whether the session has ended: its program exited, or it failed.
fn ended(info: &SessionInfo) -> bool {
    matches!(
        info.domain_state(),
        Some(SessionState::Exited(_) | SessionState::Failed | SessionState::Lost)
    )
}

/// What the worker does after [`Terminal`] took something in.
#[derive(Debug, Default)]
pub(crate) struct Step {
    /// For the window, in order.
    pub to_view: Vec<ToView>,
    /// Start creating a session with this key and request.
    pub create: Option<(OperationId, NewSession)>,
    /// Ask for this size.
    pub resize: Option<(ResourceId, u16, u16)>,
    /// End the connection and connect again, for this reason.
    pub end: Option<String>,
    /// The end is the view's request for a reset: connect again on the backoff schedule even
    /// when the connection lasted (a daemon that keeps sending what the view refuses must not
    /// cost a reconnect in a tight loop).
    pub back_off: bool,
}

/// One input part, kept until the daemon has answered it.
#[derive(Debug)]
struct PendingInput {
    key: OperationId,
    bytes: Vec<u8>,
    /// Sent on the current connection.
    sent: bool,
}

/// The worker's state of the window's session; see the module documentation.
#[derive(Debug)]
pub(crate) struct Terminal {
    shell: LaunchSpec,
    /// The daemon process the session belongs to, when it said.
    instance: Option<[u8; 16]>,
    phase: SessionPhase,
    session: Option<SessionInfo>,
    /// The key of the create request, until it is answered.
    create_key: Option<OperationId>,
    /// A create request is under way on the current connection.
    creating: bool,
    /// The newest session events of sessions not known yet, while creating.
    early: HashMap<ResourceId, SessionInfo>,
    inputs: VecDeque<PendingInput>,
    input_bytes: usize,
    /// The newest size the view asked for.
    size: Option<(u16, u16)>,
    /// The size the daemon put into effect on the current connection.
    sent_size: Option<(u16, u16)>,
    /// The size of the resize under way.
    resizing: Option<(u16, u16)>,
    refused: u64,
    /// Counts the attachments of the session; the view's requests carry it.
    epoch: u64,
    /// The epoch at which the current session was attached for the first time.
    first_epoch: u64,
    connected: bool,
    /// The session list arrived on the current connection.
    listed: bool,
    /// The session is attached on the current connection.
    attached: bool,
    step: Step,
}

impl Terminal {
    /// The state of a window that starts `shell` once it is connected.
    pub(crate) fn new(shell: LaunchSpec) -> Self {
        Self {
            shell,
            instance: None,
            phase: SessionPhase::Starting,
            session: None,
            create_key: None,
            creating: false,
            early: HashMap::new(),
            inputs: VecDeque::new(),
            input_bytes: 0,
            size: None,
            sent_size: None,
            resizing: None,
            refused: 0,
            epoch: 0,
            first_epoch: 0,
            connected: false,
            listed: false,
            attached: false,
            step: Step::default(),
        }
    }

    /// What the window shows.
    pub(crate) fn shown(&self) -> TerminalShown {
        TerminalShown {
            phase: self.phase.clone(),
            info: self.session.clone(),
            refused_inputs: self.refused,
        }
    }

    /// What the worker does next; taking it leaves an empty step.
    pub(crate) fn take_step(&mut self) -> Step {
        std::mem::take(&mut self.step)
    }

    /// Whether the worker takes the next command: not while it holds as much input as it may.
    pub(crate) fn takes_commands(&self) -> bool {
        self.inputs.len() < MAX_PENDING_INPUTS && self.input_bytes < MAX_PENDING_INPUT_BYTES
    }

    /// The current session's document, if it has one.
    fn document(&self) -> Option<DocumentId> {
        self.session.as_ref().and_then(|info| info.document)
    }

    fn end(&mut self, reason: String) {
        if self.step.end.is_none() {
            self.step.end = Some(reason);
        }
    }

    // ---- the connection ------------------------------------------------------------------

    /// A connection was made to `daemon`. The worker subscribes to the session events next.
    pub(crate) fn on_connected(&mut self, daemon: &DaemonIdentity) {
        let other_daemon =
            matches!((self.instance, daemon.instance), (Some(old), Some(new)) if old != new);
        if other_daemon {
            tracing::debug!("another daemon process serves the channel; ids and keys are void");
            if self.session.is_some() && self.phase != SessionPhase::Lost {
                self.lose();
            }
            // A key of the other daemon means nothing to this one.
            if self.create_key.is_some() {
                self.create_key = Some(OperationId::fresh());
            }
        }
        if daemon.instance.is_some() {
            self.instance = daemon.instance;
        }
        self.connected = true;
    }

    /// The connection ended. Unanswered input is sent again on the next one.
    pub(crate) fn on_disconnected(&mut self) {
        self.connected = false;
        self.listed = false;
        self.attached = false;
        self.creating = false;
        self.early.clear();
        self.sent_size = None;
        self.resizing = None;
        for input in &mut self.inputs {
            input.sent = false;
        }
        if self.phase == SessionPhase::Attached {
            self.phase = SessionPhase::Reconnecting;
        }
    }

    /// The session is gone from the daemon: nothing of it can be resumed.
    fn lose(&mut self) {
        self.phase = SessionPhase::Lost;
        self.attached = false;
        self.refuse_all_inputs();
        self.sent_size = None;
        self.resizing = None;
    }

    fn refuse_all_inputs(&mut self) {
        self.refused += self.inputs.len() as u64;
        self.inputs.clear();
        self.input_bytes = 0;
    }

    /// The session is attached on this connection: a new epoch for the view's requests (and
    /// a reset of the view when it showed the session before, `reset`), then what waited.
    fn attach(&mut self, link: &dyn Link, reset: bool) {
        self.attached = true;
        self.phase = SessionPhase::Attached;
        self.epoch += 1;
        if !reset {
            self.first_epoch = self.epoch;
        }
        self.step.to_view.push(ToView::Reset { epoch: self.epoch, reset });
        self.send_inputs(link);
        self.resize_if_needed();
    }

    fn start_create(&mut self) {
        let key = *self.create_key.get_or_insert_with(OperationId::fresh);
        let (cols, rows) = self.size.unwrap_or(INITIAL_SIZE);
        let request =
            NewSession { launch: self.shell.clone(), cols, rows, disable_shell_integration: false };
        self.creating = true;
        self.step.create = Some((key, request));
    }

    // ---- the stream ----------------------------------------------------------------------

    /// One item of the ordered stream.
    pub(crate) fn on_stream(&mut self, item: StreamItem, link: &dyn Link) {
        let document = self.document();
        let ours = |bytes: &[u8]| document.is_some_and(|document| document.to_bytes() == bytes);
        let message = |message| document.map(|document| ToView::Message { document, message });
        match item {
            StreamItem::Sessions(list) => self.on_sessions(list, link),
            StreamItem::SessionsFailed(failure) => {
                self.end(format!("the daemon did not list its sessions: {failure}"));
            }
            StreamItem::Session(info) => self.on_session_event(*info),
            StreamItem::Subscribed { request, page } if ours(&request.document_id) => {
                self.step.to_view.extend(message(SessionMessage::Subscribed(page)));
            }
            StreamItem::SubscribeFailed { request, failure } if ours(&request.document_id) => {
                self.end(format!("the session's document could not be subscribed: {failure}"));
            }
            StreamItem::Delta(delta) if ours(&delta.document_id) => {
                self.step.to_view.extend(message(SessionMessage::Delta(delta)));
            }
            StreamItem::Rows { request, response } if ours(&request.document_id) => {
                self.step.to_view.extend(message(SessionMessage::Rows { request, response }));
            }
            StreamItem::RowsFailed { request, failure } if ours(&request.document_id) => {
                tracing::debug!(%failure, "a row request failed");
                self.step.to_view.extend(message(SessionMessage::RowsFailed(request)));
            }
            StreamItem::Window { request, response } if ours(&request.document_id) => {
                if let Some(document) = document {
                    self.step.to_view.push(ToView::Window { document, request, response });
                }
            }
            StreamItem::WindowFailed { failure, .. } => {
                tracing::debug!(%failure, "a window request failed");
            }
            // Another document, an unsubscribe answer, or an item of a newer client library.
            _ => {}
        }
    }

    /// The answer to the session subscription: every session the daemon has.
    fn on_sessions(&mut self, list: Vec<SessionInfo>, link: &dyn Link) {
        self.listed = true;
        match (&self.session, &self.phase) {
            (Some(_), SessionPhase::Lost) | (None, SessionPhase::CreateFailed(_)) => {}
            (Some(known), _) => {
                let id = known.session;
                match list.into_iter().find(|info| info.session == id) {
                    Some(info) => {
                        self.set_info(info);
                        self.attach(link, true);
                    }
                    None => self.lose(),
                }
            }
            (None, _) => {
                if !self.creating {
                    self.start_create();
                }
            }
        }
    }

    /// A session's description changed.
    fn on_session_event(&mut self, info: SessionInfo) {
        match &self.session {
            Some(known) if known.session == info.session => self.set_info(info),
            Some(_) => {}
            None if self.creating
                && (self.early.len() < EARLY_EVENTS || self.early.contains_key(&info.session)) =>
            {
                self.early.insert(info.session, info);
            }
            None => {}
        }
    }

    /// Takes the newest description of the session; tells the view when its modes changed.
    fn set_info(&mut self, info: SessionInfo) {
        let changed = self.session.as_ref().is_none_or(|old| old.modes != info.modes);
        self.session = Some(info);
        if changed && self.attached {
            self.send_modes();
        }
    }

    fn send_modes(&mut self) {
        let (Some(document), Some(info)) = (self.document(), &self.session) else { return };
        let modes = input_modes(info.modes.as_ref());
        self.step.to_view.push(ToView::Message { document, message: SessionMessage::Modes(modes) });
    }

    /// The answer to the create request.
    pub(crate) fn on_created(&mut self, result: Result<SessionInfo, LinkError>, link: &dyn Link) {
        self.creating = false;
        match result {
            Ok(info) => {
                self.create_key = None;
                // The newest event is the truth; the answer may be older (console-client).
                let info = self.early.remove(&info.session).unwrap_or(info);
                self.early.clear();
                self.session = Some(info);
                self.attach(link, false);
                self.send_modes();
            }
            Err(error @ (LinkError::Refused(_) | LinkError::NotFound)) => {
                let why = match error {
                    LinkError::Refused(why) => why,
                    other => other.to_string(),
                };
                self.create_key = None;
                self.early.clear();
                self.phase = SessionPhase::CreateFailed(display_line(&why, ERROR_MAX_COLS));
                self.refuse_all_inputs();
            }
            Err(error) => {
                // Not answered: the same key is sent again on the next connection.
                self.end(format!("the session could not be created: {error}"));
            }
        }
    }

    // ---- commands ------------------------------------------------------------------------

    /// One command of the window.
    pub(crate) fn on_command(&mut self, command: Command, link: &dyn Link) {
        match command {
            Command::View { document, epoch, request } => match request {
                SessionRequest::Input(bytes) => self.take_input(document, &bytes, link),
                SessionRequest::Resize { cols, rows } => {
                    if self.document() == Some(document) && cols > 0 && rows > 0 {
                        self.size = Some((cols, rows));
                        self.resize_if_needed();
                    }
                }
                SessionRequest::Document(request) => {
                    self.document_request(document, epoch, &request, link);
                }
                // Actions are the pane owner's; the transport does not send them here.
                SessionRequest::Action { .. } => {}
            },
            Command::Unsubscribe { document } => {
                if self.connected
                    && let Err(error) = link.document_unsubscribe(document)
                {
                    self.end(format!("cannot unsubscribe: {error}"));
                }
            }
            Command::NewSession => self.new_session(),
            Command::Wake => {}
            Command::Resync { epoch } => {
                if self.current_epoch(epoch) && self.attached {
                    self.end("the session view could not follow the daemon".to_owned());
                    self.step.back_off = true;
                }
            }
        }
    }

    /// Whether a request of the view stamped with `epoch` belongs to the current connection.
    ///
    /// It does when it carries the current epoch. It does too while the session is still on
    /// its first attachment and the stamp is older than that: the view of a new session may
    /// be made before the window has learnt the new epoch (the projection that names the
    /// session and the reset that carries the epoch travel on two queues, in either order).
    /// Its document did not exist before, so no request for it can be of a connection that
    /// is gone. After a reconnect only the current epoch counts.
    fn current_epoch(&self, epoch: u64) -> bool {
        epoch == self.epoch || (self.epoch == self.first_epoch && epoch < self.first_epoch)
    }

    fn document_request(
        &mut self,
        document: DocumentId,
        epoch: u64,
        request: &Request,
        link: &dyn Link,
    ) {
        if !(self.connected && self.attached && self.current_epoch(epoch))
            || self.document() != Some(document)
        {
            tracing::debug!("a request of a connection that is gone was not sent");
            return;
        }
        if matches!(request, Request::Subscribe(_)) {
            self.send_modes();
        }
        if let Err(error) = link.document(request) {
            self.end(format!("a request of the session view failed: {error}"));
        }
    }

    fn new_session(&mut self) {
        let offered = self.shown().offers_new_session();
        if !offered {
            return;
        }
        self.refuse_all_inputs();
        self.session = None;
        self.phase = SessionPhase::Starting;
        self.attached = false;
        self.create_key = Some(OperationId::fresh());
        self.sent_size = None;
        self.resizing = None;
        if self.connected && self.listed && !self.creating {
            self.start_create();
        }
    }

    // ---- input ---------------------------------------------------------------------------

    fn take_input(&mut self, document: DocumentId, bytes: &[u8], link: &dyn Link) {
        let open = matches!(self.phase, SessionPhase::Attached | SessionPhase::Reconnecting);
        if !open || self.document() != Some(document) {
            self.refused += 1;
            return;
        }
        for part in bytes.chunks(INPUT_CHUNK) {
            self.inputs.push_back(PendingInput {
                key: OperationId::fresh(),
                bytes: part.to_vec(),
                sent: false,
            });
            self.input_bytes += part.len();
        }
        self.send_inputs(link);
    }

    /// Sends the inputs that are not sent yet, in order, while the connection takes them.
    fn send_inputs(&mut self, link: &dyn Link) {
        let Some(session) = self.session.as_ref().map(|info| info.session) else { return };
        if !(self.connected && self.attached) {
            return;
        }
        let mut failed = None;
        for input in self.inputs.iter_mut().filter(|input| !input.sent) {
            match link.send_input(input.key, session, &input.bytes) {
                Ok(()) => input.sent = true,
                // Sent again when a reply has made room.
                Err(LinkError::Backlog) => break,
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = failed {
            self.end(format!("input could not be sent: {error}"));
        }
    }

    /// The daemon's answer to one input part.
    pub(crate) fn on_input_reply(&mut self, reply: InputReply, link: &dyn Link) {
        let Some(at) = self.inputs.iter().position(|input| input.key == reply.key) else {
            return;
        };
        match reply.result {
            Ok(_) => self.remove_input(at),
            // Nobody knows whether it was typed. Sending it again now would put it behind
            // later input: connect again, and send everything unanswered in order.
            Err(Failure::Timeout(_)) => {
                self.end("the daemon did not answer an input in time".to_owned());
                return;
            }
            Err(failure) => {
                tracing::debug!(%failure, "the daemon refused an input");
                self.remove_input(at);
                self.refused += 1;
            }
        }
        self.send_inputs(link);
    }

    fn remove_input(&mut self, at: usize) {
        if let Some(input) = self.inputs.remove(at) {
            self.input_bytes -= input.bytes.len();
        }
    }

    // ---- size ----------------------------------------------------------------------------

    fn resize_if_needed(&mut self) {
        let (Some(size), Some(info)) = (self.size, &self.session) else { return };
        if !(self.connected && self.attached) || self.resizing.is_some() {
            return;
        }
        if self.sent_size != Some(size) {
            self.resizing = Some(size);
            self.step.resize = Some((info.session, size.0, size.1));
        }
    }

    /// A resize ended.
    pub(crate) fn on_resized(&mut self, result: Result<(), LinkError>) {
        let asked = self.resizing.take();
        match result {
            Ok(()) => self.sent_size = asked,
            // The connection is ending; the size is sent again on the next one.
            Err(LinkError::Failed(error)) => tracing::debug!(%error, "a resize failed"),
            // The daemon keeps its own size (spec §6.3 size authority); not asked again.
            Err(error) => {
                tracing::debug!(%error, "the daemon refused a resize");
                self.sent_size = asked;
            }
        }
        self.resize_if_needed();
    }
}

/// The input encoder's modes from the wire's (spec §5.7). A mouse mode this build does not
/// know reports nothing; `option_as_meta` is a user setting and keeps its default.
#[must_use]
pub fn input_modes(modes: Option<&pb::TerminalModes>) -> TerminalModes {
    let Some(modes) = modes else { return TerminalModes::default() };
    let mouse = match pb::MouseMode::try_from(modes.mouse) {
        Ok(pb::MouseMode::X10) => MouseMode::X10,
        Ok(pb::MouseMode::Normal) => MouseMode::Normal,
        Ok(pb::MouseMode::ButtonEvent) => MouseMode::ButtonEvent,
        Ok(pb::MouseMode::AnyEvent) => MouseMode::AnyEvent,
        Ok(pb::MouseMode::Off) | Err(_) => MouseMode::Off,
    };
    TerminalModes {
        app_cursor: modes.app_cursor,
        app_keypad: modes.app_keypad,
        modify_other_keys: u8::try_from(modes.modify_other_keys.min(2)).unwrap_or(2),
        kitty_flags: u8::try_from(modes.kitty_flags & u32::from(console_input::kitty_flags::ALL))
            .unwrap_or(0),
        win32_input: modes.win32_input,
        bracketed_paste: modes.bracketed_paste,
        mouse,
        mouse_sgr: modes.mouse_sgr,
        focus_events: modes.focus_events,
        ..TerminalModes::default()
    }
}

// ---- the status line ------------------------------------------------------------------------

/// What the window says when the system refused the integrated launch and the shell was
/// started without integration (ADR-008 Amendment B: "says so in the session's status").
pub const ACCESS_DENIED_NOTICE: &str = "shell integration was refused by the system (access \
    denied, possibly by security software); the shell runs without it";

/// The text of the session status line (spec §4.1, §7.5: text, never colour alone): the
/// session's state, its shell integration, its flags, and refused input.
#[must_use]
pub fn session_label(shown: &TerminalShown) -> String {
    let mut parts: Vec<String> = Vec::new();
    let state = match &shown.phase {
        SessionPhase::Starting => "Session: starting".to_owned(),
        SessionPhase::Reconnecting => "Session: reconnecting".to_owned(),
        SessionPhase::Lost => {
            "Session: lost (the daemon no longer has it); start a new one".to_owned()
        }
        SessionPhase::CreateFailed(why) => {
            format!("Session: could not be started: {}", display_line(why, ERROR_MAX_COLS))
        }
        SessionPhase::Attached => match shown.info.as_ref() {
            Some(info) => state_text(info),
            None => "Session: starting".to_owned(),
        },
    };
    parts.push(state);
    if let Some(info) = &shown.info
        && shown.phase != SessionPhase::Lost
    {
        parts.extend(integration_text(info));
        if info.output_incomplete {
            parts.push("output incomplete".to_owned());
        }
        if info.memory_limited {
            parts.push("memory limit reached, output paused".to_owned());
        }
        if info.terminal_held {
            parts.push("a program still holds the terminal".to_owned());
        }
    }
    if shown.refused_inputs > 0 {
        let noun = if shown.refused_inputs == 1 { "input" } else { "inputs" };
        parts.push(format!("{} {noun} not typed", shown.refused_inputs));
    }
    parts.join("; ")
}

/// The session's state (spec §6.2).
fn state_text(info: &SessionInfo) -> String {
    match info.domain_state() {
        Some(SessionState::Creating) | None => "Session: starting".to_owned(),
        Some(SessionState::Running) => "Session: running".to_owned(),
        Some(SessionState::Terminating) => "Session: ending".to_owned(),
        Some(SessionState::Lost) => "Session: lost".to_owned(),
        Some(SessionState::Exited(ExitStatus::Code(code))) => {
            format!("Session: exited with code {code}")
        }
        Some(SessionState::Exited(ExitStatus::Signaled(signal))) => {
            format!("Session: ended by signal {signal}")
        }
        Some(SessionState::Exited(_)) => "Session: exited (status unknown)".to_owned(),
        Some(SessionState::Failed) => format!("Session: failed: {}", failure_text(info)),
    }
}

/// Why a session failed, in words (never text of the launch spec).
fn failure_text(info: &SessionInfo) -> &'static str {
    use pb::SessionFailureReason as Reason;
    match info.failure_reason {
        Wire::Known(Reason::UnsupportedEnvironment) => "the environment is not supported",
        Wire::Known(Reason::ProgramNotAbsolute) => "the program path is not absolute",
        Wire::Known(Reason::ProgramNotFound) => "the program was not found",
        Wire::Known(Reason::CwdNotFound) => "the working directory was not found",
        Wire::Known(Reason::BatchScript) => "batch scripts cannot be started directly",
        Wire::Known(Reason::InvalidArgument) => "an argument is invalid",
        Wire::Known(Reason::InvalidEnvironment) => "the environment is invalid",
        Wire::Known(Reason::PtyUnavailable) => "no terminal device is available",
        Wire::Known(Reason::AccessDenied) => "the system refused to start the program",
        Wire::Known(Reason::SpawnFailed) => "the program could not be started",
        Wire::Known(Reason::EngineUnavailable) => "the terminal engine is unavailable",
        Wire::Known(Reason::LimitReached) => "the daemon runs as many sessions as it may",
        Wire::Known(Reason::Unspecified) | Wire::Unknown(_) => "reason unknown",
    }
}

/// The session's shell integration (spec §5.4 rule 2; ADR-008 Amendment B).
fn integration_text(info: &SessionInfo) -> Option<String> {
    use pb::SessionPlainReason as Plain;
    use pb::SessionVerification as Verification;
    use pb::VerificationLostReason as LostReason;
    let text = match info.verification {
        Wire::Known(Verification::Verified) => "shell integration verified",
        Wire::Known(Verification::Pending) => {
            "shell integration unverified (waiting for the shell)"
        }
        Wire::Known(Verification::Ended) => "shell integration ended with the shell",
        Wire::Known(Verification::Lost) => match info.verification_lost_reason {
            Wire::Known(LostReason::Revoked) => "shell integration did not start",
            Wire::Known(LostReason::ConflictingHello) => {
                "shell integration unverified (a second sender announced itself)"
            }
            Wire::Known(LostReason::InvalidHello) => {
                "shell integration unverified (an invalid announcement)"
            }
            _ => "shell integration unverified",
        },
        Wire::Known(Verification::Unavailable) => match info.plain_reason {
            Wire::Known(Plain::AccessDenied) => ACCESS_DENIED_NOTICE,
            Wire::Known(Plain::NotAvailable) => "no shell integration for this shell",
            Wire::Known(Plain::NotPrepared) => "shell integration could not be prepared",
            Wire::Known(Plain::Disabled) => "shell integration off",
            _ => "no shell integration",
        },
        Wire::Known(Verification::Unspecified) | Wire::Unknown(_) => return None,
    };
    // An access-denied fallback is said whatever else is said (ADR-008 Amendment B).
    if info.plain_reason == Wire::Known(Plain::AccessDenied) && text != ACCESS_DENIED_NOTICE {
        return Some(format!("{text}; {ACCESS_DENIED_NOTICE}"));
    }
    Some(text.to_owned())
}
