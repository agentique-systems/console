//! The GPUI entity that holds what a window knows about its daemon (spec §2.2 "Clients own no
//! state that matters").
//!
//! [`DaemonConnection`] is a projection of daemon state, nothing more: it owns no process and
//! nothing of the daemon's. It starts the connection worker as a background task and keeps the
//! latest status the worker published. Views observe the entity and read it when they render.
//!
//! ```text
//! worker (background task) ──newest status──▶ DaemonConnection ──notify──▶ views
//!                          ──messages, in order──────────────────────────▶ the root view
//! ```
//!
//! * Nothing on the main thread waits for the daemon: the worker runs on GPUI's background
//!   executor, and its results arrive as entity updates.
//! * The entity notifies its observers only when the status has changed, so an unchanged
//!   state costs no frame (spec §1.5 M-09).
//! * What the daemon says ([`ConnectionMessage`]) goes to one consumer, the window's root view,
//!   which takes the receiving end once ([`DaemonConnection::take_messages`]) and hands each
//!   message to the workbench or to the notebook panes it concerns.
//! * Dropping the entity (the window closes) drops the worker. The connection closes; the
//!   daemon is not touched (spec §3.10).

use gpui::{AppContext as _, Context, Task};

use super::link::Connector;
use super::status::DaemonStatus;
use super::watch;
use super::worker::{self, ConnectionMessage, MESSAGE_QUEUE};

/// What one window knows about its daemon: the connection status (spec §3.1). Create it with
/// [`DaemonConnection::new`] inside `cx.new`.
pub struct DaemonConnection {
    status: DaemonStatus,
    /// The receiving end of the worker's messages, until the notebook takes it.
    messages: Option<async_channel::Receiver<ConnectionMessage>>,
    /// The connection worker. Dropping the task stops it and closes the connection.
    _worker: Task<()>,
    /// Carries the worker's status onto the main thread.
    _updates: Task<()>,
}

impl DaemonConnection {
    /// Starts connecting through `connector` and keeps reconnecting until the entity is
    /// dropped (spec §6.8). The status is [`DaemonStatus::Connecting`] until the worker reports
    /// something else.
    #[must_use]
    pub fn new(connector: Box<dyn Connector>, cx: &mut Context<Self>) -> Self {
        let (sender, mut receiver) = watch::channel();
        let (message_sender, messages) = async_channel::bounded(MESSAGE_QUEUE);
        let executor = cx.background_executor().clone();
        let worker = cx.background_spawn(worker::run(connector, executor, sender, message_sender));
        let updates = cx.spawn(async move |this, cx| {
            while let Some(status) = receiver.next().await {
                if this.update(cx, |this, cx| this.show(status, cx)).is_err() {
                    // The entity is gone; so is the reason to listen.
                    break;
                }
            }
        });
        Self {
            status: DaemonStatus::Connecting { attempt: 1 },
            messages: Some(messages),
            _worker: worker,
            _updates: updates,
        }
    }

    /// Takes over what the worker published. Observers are told only about a change.
    fn show(&mut self, status: DaemonStatus, cx: &mut Context<Self>) {
        if self.status != status {
            self.status = status;
            cx.notify();
        }
    }

    /// The connection status.
    #[must_use]
    pub fn status(&self) -> &DaemonStatus {
        &self.status
    }

    /// The receiving end of what the worker says about the connection, in order: the first
    /// caller gets it, later callers `None`. The worker waits while it is full, so its consumer
    /// must keep reading it.
    pub fn take_messages(&mut self) -> Option<async_channel::Receiver<ConnectionMessage>> {
        self.messages.take()
    }
}
