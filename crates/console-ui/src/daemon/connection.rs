//! The GPUI entity that holds what a window knows about its daemon (spec §7.1).
//!
//! [`DaemonConnection`] is a projection of daemon state, nothing more: it owns no process, no
//! resource and no session. It starts the connection worker as a background task and keeps
//! the latest [`Projection`] the worker published. Views observe the entity and read it when
//! they render.
//!
//! ```text
//! reader threads ──events──▶ worker (background task) ──newest state──▶ DaemonConnection ──notify──▶ views
//!                                  ▲   └──messages, in order──▶ DaemonConnection ──receive──▶ SessionView
//!                                  └──commands (bounded)── DaemonTransport ◀──requests── SessionView
//! ```
//!
//! * Nothing on the main thread waits for the daemon: the worker runs on GPUI's background
//!   executor, and its results arrive as entity updates.
//! * The entity notifies its observers only when what it shows has changed, so an unchanged
//!   state costs no frame (spec §2.4 M-07).
//! * The session view gets its messages in the daemon's order: one queue, one task, in the
//!   order the worker took them off the connection's ordered stream.
//! * Dropping the entity (the window closes) drops the worker. The connection closes; the
//!   daemon, its resources and its sessions are not touched (spec §4.5).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, PoisonError};

use console_domain::{BlockId, DocumentId};
use gpui::{AppContext as _, Context, Entity, Subscription, Task, WeakEntity};

use super::link::Connector;
use super::status::DaemonStatus;
use super::terminal::{Command, Control, TerminalShown, ToView};
use super::toy::ToyState;
use super::transport::{COMMAND_QUEUE, DaemonTransport};
use super::watch;
use super::worker::{self, Channels, Projection};
use crate::blocks::BlockAction;
use crate::session::{SessionMessage, SessionView, SessionViewEvent};

/// Messages for the session view that may wait for the UI thread *(tunable)*. When they are
/// this many, the worker waits; see `Channels::to_view`.
pub const VIEW_QUEUE: usize = 1024;

/// Messages handed to the view in one update: what arrived between two frames is drawn by
/// one frame (spec §7.2 "output updates are batched per frame").
const VIEW_BATCH: usize = 256;

/// What the window's transports share with the entity, on the UI thread.
pub(crate) struct UiShared {
    /// The epoch of the last reset handed to the view; its requests carry it.
    pub(crate) epoch: Cell<u64>,
    /// Inputs the transport refused.
    pub(crate) refused: Cell<u64>,
    /// Block actions for the pane owner, in order.
    pub(crate) actions: RefCell<VecDeque<(DocumentId, BlockId, BlockAction)>>,
    /// Bytes of input in the command queue.
    pub(crate) queued_input: Arc<AtomicUsize>,
    /// Wakes the entity, which tells its observers.
    pub(crate) wake: async_channel::Sender<()>,
}

impl UiShared {
    /// Tells the entity that something it shows changed. One pending wake-up is enough.
    pub(crate) fn wake(&self) {
        let _ = self.wake.try_send(());
    }
}

/// The session view the messages go to.
struct AttachedView {
    document: DocumentId,
    view: WeakEntity<SessionView>,
    /// The view's reset requests (`SessionViewEvent::ResetConnection`).
    _events: Subscription,
}

/// What one window knows about its daemon: connection status, the toy resource, its terminal
/// session, warnings (spec §6.1, §7.1). Create it with [`DaemonConnection::new`] inside
/// `cx.new`.
pub struct DaemonConnection {
    shown: Projection,
    pub(crate) ui: Rc<UiShared>,
    commands: async_channel::Sender<Command>,
    /// Control requests that must not be lost to a full queue; see [Control].
    control: Arc<Mutex<Control>>,
    view: Option<AttachedView>,
    /// The connection worker. Dropping the task stops it and closes the connection.
    _worker: Task<()>,
    /// Carries the worker's state onto the main thread.
    _updates: Task<()>,
    /// Carries the worker's messages for the session view onto the main thread, in order.
    _messages: Task<()>,
    /// Tells observers what the transports changed.
    _wakes: Task<()>,
}

impl DaemonConnection {
    /// Starts connecting through `connector` and keeps reconnecting until the entity is
    /// dropped (spec §6.7). The status is [`DaemonStatus::Connecting`] until the worker
    /// reports something else. With a [`Connector::shell`] the window has a terminal session.
    #[must_use]
    pub fn new(connector: Box<dyn Connector>, cx: &mut Context<Self>) -> Self {
        let has_shell = connector.shell().is_some();
        let (sender, mut receiver) = watch::channel();
        let (commands, command_receiver) = async_channel::bounded(COMMAND_QUEUE);
        let (to_view, messages) = async_channel::bounded(VIEW_QUEUE);
        let (wake, wakes) = async_channel::bounded(1);
        let queued_input = Arc::new(AtomicUsize::new(0));
        let control = Arc::new(Mutex::new(Control::default()));
        let channels = Channels {
            commands: command_receiver,
            to_view,
            queued_input: Arc::clone(&queued_input),
            control: Arc::clone(&control),
        };
        let executor = cx.background_executor().clone();
        let worker = cx.background_spawn(worker::run(connector, executor, sender, channels));
        let updates = cx.spawn(async move |this, cx| {
            while let Some(projection) = receiver.next().await {
                let applied = this.update(cx, |this, cx| this.show(projection, cx));
                if applied.is_err() {
                    // The entity is gone; so is the reason to listen.
                    break;
                }
            }
        });
        let messages = cx.spawn(async move |this, cx| {
            while let Ok(first) = messages.recv().await {
                let delivered = this.update(cx, |this, cx| {
                    this.deliver(first, cx);
                    for _ in 1..VIEW_BATCH {
                        let Ok(next) = messages.try_recv() else { break };
                        this.deliver(next, cx);
                    }
                });
                if delivered.is_err() {
                    break;
                }
            }
        });
        let wakes = cx.spawn(async move |this, cx| {
            while wakes.recv().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let mut shown = Projection::connecting();
        if has_shell {
            shown.terminal = Some(TerminalShown {
                phase: super::SessionPhase::Starting,
                info: None,
                refused_inputs: 0,
            });
        }
        let ui = Rc::new(UiShared {
            epoch: Cell::new(0),
            refused: Cell::new(0),
            actions: RefCell::new(VecDeque::new()),
            queued_input,
            wake,
        });
        Self {
            shown,
            ui,
            commands,
            control,
            view: None,
            _worker: worker,
            _updates: updates,
            _messages: messages,
            _wakes: wakes,
        }
    }

    /// Takes over what the worker published. Observers are told only about a change.
    fn show(&mut self, projection: Projection, cx: &mut Context<Self>) {
        if self.shown != projection {
            self.shown = projection;
            cx.notify();
        }
    }

    /// Hands one message of the worker to the session view it is for, in the worker's order.
    fn deliver(&mut self, message: ToView, cx: &mut Context<Self>) {
        let view = |document: DocumentId| {
            self.view
                .as_ref()
                .filter(|attached| attached.document == document)
                .and_then(|attached| attached.view.upgrade())
        };
        match message {
            ToView::Reset { epoch, reset } => {
                self.ui.epoch.set(epoch);
                let attached = self.view.as_ref().and_then(|attached| attached.view.upgrade());
                if let (true, Some(view)) = (reset, attached) {
                    view.update(cx, |view, cx| view.receive(SessionMessage::ConnectionReset, cx));
                }
            }
            ToView::Message { document, message } => {
                if let Some(view) = view(document) {
                    view.update(cx, |view, cx| view.receive(message, cx));
                }
            }
            ToView::Window { document, request, response } => {
                if let Some(view) = view(document) {
                    view.update(cx, |view, cx| view.receive_window(&request, &response, cx));
                }
            }
        }
    }

    /// The transport for the session view of `document` (spec §7.1: the view talks to the
    /// daemon only through it).
    #[must_use]
    pub fn transport(&self, document: DocumentId) -> DaemonTransport {
        DaemonTransport { document, commands: self.commands.clone(), ui: Rc::clone(&self.ui) }
    }

    /// Makes `view`, which shows `document`, the one the worker's messages go to. Its
    /// requests for a new connection (`SessionViewEvent::ResetConnection`) reach the worker.
    pub fn attach_view(
        &mut self,
        document: DocumentId,
        view: &Entity<SessionView>,
        cx: &mut Context<Self>,
    ) {
        let events = cx.subscribe(view, |this, _, event, _| match event {
            SessionViewEvent::ResetConnection { reason } => {
                tracing::debug!(%reason, "the session view asks for a new connection");
                let epoch = this.ui.epoch.get();
                this.control(|control| control.resync(epoch));
            }
        });
        self.view = Some(AttachedView { document, view: view.downgrade(), _events: events });
    }

    /// Asks for a new session in place of one that is lost, could not be started, or has
    /// ended ([`TerminalShown::offers_new_session`]). Anything else is ignored.
    pub fn start_new_session(&mut self) {
        if self.terminal().is_some_and(TerminalShown::offers_new_session) {
            self.control(Control::new_session);
        }
    }

    /// Records a control request and wakes the worker. A full queue loses the wake-up, not
    /// the request: the worker takes the requests on every turn of its loop.
    fn control(&self, request: impl FnOnce(&mut Control)) {
        request(&mut self.control.lock().unwrap_or_else(PoisonError::into_inner));
        let _ = self.commands.try_send(Command::Wake);
    }

    /// The block actions the session view sent since the last call, in order, with the
    /// document of the view they came from (spec §4.6: performed by the pane owner).
    pub fn take_actions(&mut self) -> Vec<(DocumentId, BlockId, BlockAction)> {
        self.ui.actions.borrow_mut().drain(..).collect()
    }

    /// The connection status.
    #[must_use]
    pub fn status(&self) -> &DaemonStatus {
        &self.shown.status
    }

    /// The window's copy of the toy resource, once the worker has attached to one. While the
    /// connection is down this is the last state that was seen.
    #[must_use]
    pub fn toy(&self) -> Option<&ToyState> {
        self.shown.toy.as_ref()
    }

    /// Whether a subscription keeps [`toy`](Self::toy) current right now. It does not while
    /// the connection is down, nor in the moment between a new connection and the answer to
    /// its subscription.
    #[must_use]
    pub fn toy_is_live(&self) -> bool {
        self.shown.toy_live
    }

    /// A warning that should stay visible, if one applies: today only
    /// [`INSIDE_JOB_WARNING`](super::INSIDE_JOB_WARNING).
    #[must_use]
    pub fn warning(&self) -> Option<&'static str> {
        self.shown.warning
    }

    /// The window's terminal session; `None` for a window without a shell.
    #[must_use]
    pub fn terminal(&self) -> Option<&TerminalShown> {
        self.shown.terminal.as_ref()
    }

    /// Inputs that were not typed, all told: refused by the daemon, lost with their session,
    /// or refused at the queue's bound.
    #[must_use]
    pub fn refused_inputs(&self) -> u64 {
        self.shown.terminal.as_ref().map_or(0, |terminal| terminal.refused_inputs)
            + self.ui.refused.get()
    }
}
