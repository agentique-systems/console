//! [`DaemonTransport`]: the [`SessionTransport`] of a session view over the window's connection
//! to the daemon (spec §6.3, §6.5, §7.1).
//!
//! It runs on the UI thread and never blocks: every request goes into the bounded command
//! queue of the connection worker with `try_send`.
//!
//! # The overflow rule
//!
//! The queue holds [`COMMAND_QUEUE`] commands. **Input may fill only [`INPUT_SLOTS`] of them,
//! and only [`QUEUED_INPUT_BYTES`] bytes**, an input counting with all its parts of
//! [`INPUT_CHUNK`] bytes (a paste is taken whole or refused whole); the rest is kept for the
//! requests of the document model, of which the model has only a bounded number under way
//! (one subscription, its row fetches and window requests).
//! Input beyond that is **refused, visibly**: it is not sent, the window's refusal count rises
//! and the status line says how many inputs were not typed. Input is never dropped without
//! that, and input that was taken is never reordered. A document request that finds no room
//! (which the model's own bounds rule out unless the worker is gone) is logged and not sent;
//! the view's next reset subscribes again.
//!
//! Block actions are the pane owner's (spec §4.6): they go to the window, not to the daemon.
//! Dropping the transport (its view is gone) ends the view's subscription and nothing else
//! (spec §4.5).

use std::rc::Rc;
use std::sync::atomic::Ordering;

use console_domain::DocumentId;

use super::connection::UiShared;
use super::terminal::{Command, INPUT_CHUNK};
use crate::session::{SessionRequest, SessionTransport};

/// Commands the queue from the window to the connection worker holds *(tunable)*.
pub const COMMAND_QUEUE: usize = 512;

/// Commands of [`COMMAND_QUEUE`] that input may take *(tunable)*; the rest is kept for the
/// requests of the document model.
pub const INPUT_SLOTS: usize = 448;

/// Bytes of input the queue holds *(tunable)*: also the largest paste that is typed.
pub const QUEUED_INPUT_BYTES: usize = 8 * 1024 * 1024;

/// Block actions waiting for the window *(tunable)*; one click is one action.
pub const PENDING_ACTIONS: usize = 64;

/// The transport of the session view of `document`; see the module documentation. Made by
/// [`DaemonConnection::transport`](super::DaemonConnection::transport).
pub struct DaemonTransport {
    pub(super) document: DocumentId,
    pub(super) commands: async_channel::Sender<Command>,
    pub(super) ui: Rc<UiShared>,
}

impl DaemonTransport {
    fn refuse_input(&self) {
        self.ui.refused.set(self.ui.refused.get() + 1);
        self.ui.wake();
    }

    /// Takes one input whole or refuses it whole: it is cut into parts of at most
    /// [`INPUT_CHUNK`] bytes, and all parts must fit the input slots and bytes that are left.
    /// A paste larger than the budget is never typed in part.
    fn send_input(&self, bytes: Vec<u8>) {
        let len = bytes.len();
        let parts = len.div_ceil(INPUT_CHUNK).max(1);
        let queued = self.ui.queued_input.load(Ordering::SeqCst);
        let fits = self.commands.len().saturating_add(parts) <= INPUT_SLOTS
            && queued.saturating_add(len) <= QUEUED_INPUT_BYTES;
        if !fits {
            tracing::debug!(bytes = len, "input refused: the queue to the daemon is full");
            self.refuse_input();
            return;
        }
        let epoch = self.ui.epoch.get();
        let chunks: Vec<Vec<u8>> = if bytes.len() <= INPUT_CHUNK {
            vec![bytes]
        } else {
            bytes.chunks(INPUT_CHUNK).map(<[u8]>::to_vec).collect()
        };
        for part in chunks {
            let part_len = part.len();
            self.ui.queued_input.fetch_add(part_len, Ordering::SeqCst);
            let request = SessionRequest::Input(part);
            let command = Command::View { document: self.document, epoch, request };
            // The room was checked above and only the worker takes from the queue meanwhile,
            // so this fails only when the window is closing (the worker is gone).
            if self.commands.try_send(command).is_err() {
                let _ =
                    self.ui.queued_input.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        Some(left.saturating_sub(part_len))
                    });
                return;
            }
        }
    }
}

impl SessionTransport for DaemonTransport {
    fn send(&mut self, request: SessionRequest) {
        match request {
            SessionRequest::Input(bytes) => self.send_input(bytes),
            SessionRequest::Action { block, action } => {
                let mut actions = self.ui.actions.borrow_mut();
                if actions.len() < PENDING_ACTIONS {
                    actions.push_back((self.document, block, action));
                    drop(actions);
                    self.ui.wake();
                } else {
                    tracing::debug!("a block action was dropped: too many are waiting");
                }
            }
            request => {
                let command =
                    Command::View { document: self.document, epoch: self.ui.epoch.get(), request };
                if let Err(error) = self.commands.try_send(command)
                    && error.is_full()
                {
                    tracing::warn!("a request of the session view was not sent: queue full");
                }
            }
        }
    }
}

impl Drop for DaemonTransport {
    fn drop(&mut self) {
        // Ends the subscription only; the session is the daemon's (spec §4.5).
        let _ = self.commands.try_send(Command::Unsubscribe { document: self.document });
    }
}
