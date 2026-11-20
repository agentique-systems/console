//! The connection worker: one task that owns the connection to the daemon (spec §6.8, §7.2,
//! §7.5).
//!
//! It connects (the connector starts the daemon if it is absent and allowed to), publishes what
//! the window should show, passes what the daemon says on to the window in order, and after the
//! connection ends connects again on the backoff schedule.
//!
//! # The loop
//!
//! 1. Wait for the backoff timer ([`reconnect_delay`]); connect.
//! 2. Connected: publish the status, hand the connection's request queue to the window, then
//!    pass every [`DaemonEvent`] on until the connection ends. Never poll.
//! 3. Not connected, or the connection ended: tell the window, count the failure and publish
//!    why.
//! 4. Go to 1.
//!
//! # What wakes it (spec §1.5 M-09)
//!
//! Only the backoff timer, a message from the daemon, and the end of a connection. A connected
//! window whose daemon says nothing runs no code at all, and a window without a daemon wakes up
//! once per backoff interval.
//!
//! # Backpressure (spec §6.5, §10.3)
//!
//! Messages go to the window through a bounded queue. When the window does not keep up, the
//! worker waits, the connection's own bounded queue fills, and the daemon ends the subscriptions
//! of this client, which subscribes again (`docs/protocols/client.md`). Nothing grows without
//! bound.
//!
//! # What it never does (spec §3.10)
//!
//! It never stops the daemon and never ends anything in it on its own: it only carries the
//! window's requests. When the window closes, the task is dropped: the connection closes and
//! the daemon carries on.

use gpui::BackgroundExecutor;

use super::backoff::{INCOMPATIBLE_RETRY_DELAY, STABLE_CONNECTION, reconnect_delay};
use super::link::{ConnectError, Connected, Connector, DaemonEvent, DaemonRequest};
use super::status::DaemonStatus;
use super::watch;

/// Messages the worker queues for the window at most, before it waits for the window.
pub(crate) const MESSAGE_QUEUE: usize = 256;

/// What the worker tells the window about the connection, in order.
#[derive(Debug)]
pub enum ConnectionMessage {
    /// A connection is open. Requests for it go to `requests` until [`Disconnected`].
    ///
    /// [`Disconnected`]: ConnectionMessage::Disconnected
    Connected {
        /// The daemon process's instance ID (spec §7.2); another one than before voids every
        /// sequence number the window held.
        instance: [u8; 16],
        /// Where requests for this connection go.
        requests: async_channel::Sender<DaemonRequest>,
    },
    /// Something the daemon said on the open connection.
    Event(Box<DaemonEvent>),
    /// The connection ended. Requests sent since are lost; the window asks again on the next
    /// connection.
    Disconnected,
}

/// Runs until the window is gone (the task is dropped, or nobody takes its updates).
pub(crate) async fn run(
    mut connector: Box<dyn Connector>,
    executor: BackgroundExecutor,
    updates: watch::Sender<DaemonStatus>,
    messages: async_channel::Sender<ConnectionMessage>,
) {
    let mut status = DaemonStatus::Connecting { attempt: 1 };
    // Attempts in a row that did not lead to a connection that lasted.
    let mut failures: u32 = 0;
    loop {
        let wait = match status {
            DaemonStatus::Incompatible { .. } => INCOMPATIBLE_RETRY_DELAY,
            _ => reconnect_delay(failures),
        };
        // The only timer of a window without a connection. A zero wait is no timer at all.
        executor.timer(wait).await;

        status = match connector.connect().await {
            Ok(Connected { daemon, mut link, requests }) => {
                let connected_at = executor.now();
                tracing::debug!("connected to the daemon");
                if !updates.publish(DaemonStatus::connected(&daemon.version)) {
                    return;
                }
                let opened = ConnectionMessage::Connected { instance: daemon.instance, requests };
                if messages.send(opened).await.is_err() {
                    return;
                }
                let reason = loop {
                    match link.next().await {
                        Ok(event) => {
                            if messages
                                .send(ConnectionMessage::Event(Box::new(event)))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                        Err(reason) => break reason,
                    }
                };
                drop(link);
                if messages.send(ConnectionMessage::Disconnected).await.is_err() {
                    return;
                }
                let lasted = executor.now().saturating_duration_since(connected_at);
                if lasted >= STABLE_CONNECTION {
                    // The connection worked: this loss is the first failure, retried at once.
                    failures = 0;
                }
                failures = failures.saturating_add(1);
                DaemonStatus::reconnecting(failures, &reason)
            }
            Err(ConnectError::Incompatible { detail }) => {
                // Said once when it is found, not at every later look.
                if !matches!(status, DaemonStatus::Incompatible { .. }) {
                    tracing::warn!("the daemon speaks no protocol version this window speaks");
                }
                failures = failures.saturating_add(1);
                DaemonStatus::incompatible(&detail)
            }
            Err(ConnectError::Failed(error)) => {
                failures = failures.saturating_add(1);
                tracing::debug!(attempt = failures, "not connected to the daemon; trying again");
                DaemonStatus::reconnecting(failures, &error)
            }
        };
        // Publishing an unchanged status is free: the window compares before it redraws.
        if !updates.publish(status.clone()) {
            return;
        }
    }
}
