//! The connection worker: one task that owns the connection to the daemon (spec §6.1, §6.5,
//! §6.7, §7.1).
//!
//! It connects, attaches to the toy resource, applies the daemon's events to its copy of the
//! resource and publishes what the window should show. When the connection ends, for whatever
//! reason, it connects again and resumes after the last event it applied, so the window never
//! shows a state the resource did not have and never misses one silently.
//!
//! # What wakes it (spec §2.4 M-07)
//!
//! Only two things: an event of the connection, and the timer between two attempts
//! ([`reconnect_delay`]). It never polls. A connected window whose resource is quiet runs no
//! code at all, and a window without a daemon wakes up once per backoff interval.
//!
//! # What it never does (spec §4.5)
//!
//! It never stops the daemon and never destroys a resource; the [`Link`] trait has no such
//! request. When the window closes, the task is dropped: the connection closes and the daemon
//! and its resources carry on.

use std::time::Instant;

use gpui::BackgroundExecutor;

use super::backoff::{INCOMPATIBLE_RETRY_DELAY, STABLE_CONNECTION, reconnect_delay};
use super::link::{ConnectError, Connector, Link, LinkError, LinkEvent};
use super::status::{DaemonStatus, INSIDE_JOB_WARNING};
use super::toy::{Applied, ToyEvent, ToyState, apply_toy_event};
use super::watch;

/// The tick period of a toy resource this window creates, in milliseconds: one event per
/// second, which is also the highest timer rate spec §2.4 M-07 allows an idle daemon.
pub const TOY_TICK_INTERVAL_MS: u32 = 1000;

/// Everything the window shows about its daemon: a projection of daemon state (spec §7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Projection {
    /// The connection status.
    pub status: DaemonStatus,
    /// The window's copy of the toy resource, once it has attached to one. It is kept while
    /// the connection is down: the next subscription resumes after its sequence number.
    pub toy: Option<ToyState>,
    /// Whether a subscription keeps [`toy`](Self::toy) current right now. False from the
    /// moment a connection ends until the next subscription is answered: in between the copy
    /// is the last state that was seen, and may belong to a resource that no longer exists.
    pub toy_live: bool,
    /// A warning that stays visible while it applies.
    pub warning: Option<&'static str>,
}

impl Projection {
    /// What a window shows before its worker has done anything.
    pub(crate) fn connecting() -> Self {
        Self {
            status: DaemonStatus::Connecting { attempt: 1 },
            toy: None,
            toy_live: false,
            warning: None,
        }
    }
}

/// How one connection ended.
enum SessionEnd {
    /// The window is gone: nobody takes what the worker publishes.
    WindowClosed,
    /// The daemon speaks no protocol version this window speaks.
    Incompatible(String),
    /// The attempt failed, or the connection was lost. `connected_at` is when the handshake
    /// completed, if it did.
    Failed { error: String, connected_at: Option<Instant> },
}

/// Runs until the window is gone (the task is dropped, or nobody takes its updates).
pub(crate) async fn run(
    mut connector: Box<dyn Connector>,
    executor: BackgroundExecutor,
    updates: watch::Sender<Projection>,
) {
    let mut shown = Projection::connecting();
    // Attempts in a row that did not lead to a connection that lasted.
    let mut failures: u32 = 0;
    loop {
        let wait = match shown.status {
            DaemonStatus::Incompatible { .. } => INCOMPATIBLE_RETRY_DELAY,
            _ => reconnect_delay(failures),
        };
        // The only timer of a window without a connection. A zero wait is no timer at all.
        executor.timer(wait).await;

        let end = session(connector.as_mut(), &executor, &mut shown, &updates).await;
        // Whatever ended the connection ended the subscription with it.
        shown.toy_live = false;
        let status = match end {
            SessionEnd::WindowClosed => return,
            SessionEnd::Incompatible(detail) => {
                // Said once when it is found, not at every later look.
                if !matches!(shown.status, DaemonStatus::Incompatible { .. }) {
                    tracing::warn!("the daemon speaks no protocol version this window speaks");
                }
                failures = failures.saturating_add(1);
                DaemonStatus::incompatible(&detail)
            }
            SessionEnd::Failed { error, connected_at } => {
                let lasted = connected_at.map(|at| executor.now().saturating_duration_since(at));
                if lasted.is_some_and(|lasted| lasted >= STABLE_CONNECTION) {
                    // The connection worked: this loss is the first failure, retried at once.
                    failures = 0;
                }
                failures = failures.saturating_add(1);
                tracing::debug!(attempt = failures, "not connected to the daemon; trying again");
                DaemonStatus::reconnecting(failures, &error)
            }
        };
        shown.status = status;
        // Publishing an unchanged projection is free: the window compares before it redraws.
        if !updates.publish(shown.clone()) {
            return;
        }
    }
}

/// One connection, from the attempt to its end.
async fn session(
    connector: &mut dyn Connector,
    executor: &BackgroundExecutor,
    shown: &mut Projection,
    updates: &watch::Sender<Projection>,
) -> SessionEnd {
    let mut link = match connector.connect().await {
        Ok(link) => link,
        Err(ConnectError::Incompatible { detail }) => return SessionEnd::Incompatible(detail),
        Err(ConnectError::Failed(error)) => {
            return SessionEnd::Failed { error, connected_at: None };
        }
    };
    let connected_at = Some(executor.now());
    let failed = |error: String| SessionEnd::Failed { error, connected_at };

    let daemon = link.daemon();
    tracing::debug!(daemon_pid = daemon.pid, "connected to the daemon");
    shown.status = DaemonStatus::connected(&daemon.version, daemon.pid);
    shown.warning = daemon.dies_with_launcher.then_some(INSIDE_JOB_WARNING);
    if !updates.publish(shown.clone()) {
        return SessionEnd::WindowClosed;
    }

    let mut toy = match attach(link.as_mut(), shown.toy).await {
        Ok(toy) => toy,
        Err(error) => return failed(format!("cannot attach to the toy resource: {error}")),
    };
    shown.toy = Some(toy);
    shown.toy_live = true;
    if !updates.publish(shown.clone()) {
        return SessionEnd::WindowClosed;
    }

    loop {
        match link.next_event().await {
            LinkEvent::Toy { resource, seq, value } if resource == toy.resource => {
                match apply_toy_event(&mut toy, &ToyEvent::Changed { seq, value }) {
                    Applied::Ok => {
                        shown.toy = Some(toy);
                        if !updates.publish(shown.clone()) {
                            return SessionEnd::WindowClosed;
                        }
                    }
                    // A replay may overlap with what is applied already.
                    Applied::Duplicate => {}
                    Applied::Gap => {
                        return failed(format!(
                            "events of the toy resource are missing after sequence number {}",
                            toy.seq
                        ));
                    }
                }
            }
            // Another resource: this window did not subscribe to it.
            LinkEvent::Toy { .. } => {}
            LinkEvent::Closed(reason) => return failed(reason),
        }
    }
}

/// Subscribes to the toy resource and returns the copy the stream continues from.
///
/// A resource the window already follows is resumed after the last event that was applied.
/// If the daemon no longer has it (a new daemon run), or the window follows none yet, the
/// first resource the daemon lists is taken, and one is created only when there is none.
async fn attach(link: &mut dyn Link, known: Option<ToyState>) -> Result<ToyState, LinkError> {
    if let Some(toy) = known {
        match subscribe(link, toy).await {
            Err(LinkError::NotFound) => tracing::debug!("the daemon no longer has the resource"),
            result => return result,
        }
    }
    let toy = match link.toy_list().await?.into_iter().next() {
        // The listed value and sequence number are a snapshot: subscribing after them asks
        // only for what happened since.
        Some(listed) => listed,
        None => ToyState::unknown(link.toy_create(TOY_TICK_INTERVAL_MS).await?),
    };
    subscribe(link, toy).await
}

/// Subscribes after `toy.seq` and applies the daemon's answer, a replay or a snapshot.
async fn subscribe(link: &mut dyn Link, mut toy: ToyState) -> Result<ToyState, LinkError> {
    let answer = link.toy_subscribe(toy.resource, toy.seq).await?;
    match apply_toy_event(&mut toy, &answer) {
        Applied::Ok | Applied::Duplicate => Ok(toy),
        Applied::Gap => Err(LinkError::Failed(format!(
            "the daemon resumes the toy resource after a later event than number {}",
            toy.seq
        ))),
    }
}
