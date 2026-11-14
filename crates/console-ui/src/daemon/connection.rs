//! The GPUI entity that holds what a window knows about its daemon (spec §7.1).
//!
//! [`DaemonConnection`] is a projection of daemon state, nothing more: it owns no process and
//! no resource. It starts the connection worker as a background task and keeps the latest
//! [`Projection`] the worker published. Views observe the entity and read it when they render.
//!
//! ```text
//! reader thread ──events──▶ worker (background task) ──newest state──▶ DaemonConnection ──notify──▶ views
//! ```
//!
//! * Nothing on the main thread waits for the daemon: the worker runs on GPUI's background
//!   executor, and its results arrive as an entity update.
//! * The entity notifies its observers only when what it shows has changed, so an unchanged
//!   state costs no frame (spec §2.4 M-07).
//! * Dropping the entity (the window closes) drops the worker. The connection closes; the
//!   daemon and its resources are not touched (spec §4.5).

use gpui::{AppContext as _, Context, Task};

use super::link::Connector;
use super::status::DaemonStatus;
use super::toy::ToyState;
use super::watch;
use super::worker::{self, Projection};

/// What one window knows about its daemon: connection status, the toy resource, warnings
/// (spec §6.1, §7.1). Create it with [`DaemonConnection::new`] inside `cx.new`.
pub struct DaemonConnection {
    shown: Projection,
    /// The connection worker. Dropping the task stops it and closes the connection.
    _worker: Task<()>,
    /// Carries the worker's updates onto the main thread.
    _updates: Task<()>,
}

impl DaemonConnection {
    /// Starts connecting through `connector` and keeps reconnecting until the entity is
    /// dropped (spec §6.7). The status is [`DaemonStatus::Connecting`] until the worker
    /// reports something else.
    #[must_use]
    pub fn new(connector: Box<dyn Connector>, cx: &mut Context<Self>) -> Self {
        let (sender, mut receiver) = watch::channel();
        let executor = cx.background_executor().clone();
        let worker = cx.background_spawn(worker::run(connector, executor, sender));
        let updates = cx.spawn(async move |this, cx| {
            while let Some(projection) = receiver.next().await {
                let applied = this.update(cx, |this, cx| this.show(projection, cx));
                if applied.is_err() {
                    // The entity is gone; so is the reason to listen.
                    break;
                }
            }
        });
        Self { shown: Projection::connecting(), _worker: worker, _updates: updates }
    }

    /// Takes over what the worker published. Observers are told only about a change.
    fn show(&mut self, projection: Projection, cx: &mut Context<Self>) {
        if self.shown != projection {
            self.shown = projection;
            cx.notify();
        }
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
}
