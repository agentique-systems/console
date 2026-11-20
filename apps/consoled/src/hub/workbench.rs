//! The hub's side of the workbench (spec §3.10; the rules are in `crate::notebook::workbench`).
//!
//! * **Delete surface.** Its answer means what it says: `done` is sent once the deletion is
//!   durable. A surface whose kernel was live goes only once that kernel has ended and its host
//!   task is over, which takes up to the two steps of spec §6.7. Until then the request waits:
//!   its client is a [`Waiter`], and a repeat of it, or another deletion of the same surface,
//!   waits too. When the host task of such a kernel ends ([`Hub::host_task_ended`]), the serving
//!   tick is asked for at once; the tick ([`Hub::workbench_due`]) deletes the surface and answers
//!   every waiter, remembering each operation ID with the answer: in memory, and durably in the
//!   deletion's own transaction (ADR-112), so that a repeat after a daemon crash before the
//!   deletion carries it out again, and one after it gets `done`.
//! * **Every request is answered** (spec §7.5): one that has waited [`DELETION_WAIT`] for a
//!   kernel that has not ended (a host that does not exit) is answered `BUSY`, and its operation
//!   ID is not remembered. The deletion stays pending: the surface goes once its kernel has
//!   ended, and a later `delete_surface` waits for it again.
//! * **Archived views.** A closed view is deleted once it has been archived for its time (spec
//!   §3.10: 7 days *(tunable)*): the serving tick is asked for at the earliest such time, at the
//!   daemon's start and after every close, and deletes what is due.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use console_domain::ids::SurfaceId;
use console_protocol::client::{OperationKey, pb};
use console_protocol::common::{ErrorCode, RemoteError};
use tokio::time::Instant;

use super::{ConnId, Hub, Next, Order, Outcome, durable, message};
use crate::notebook::workbench::SurfaceDeletion;
use crate::notebook::{Effect, Now, Plan};
use crate::ops::{Answer, Request};
use crate::outlet::Outlet;

/// A client waiting for the deletion of a surface (see the module documentation).
#[derive(Debug)]
pub(crate) struct Waiter {
    conn: ConnId,
    request_id: u64,
    key: Option<OperationKey>,
    request: Request,
    /// The client's queue when it asked; a client that has left gets nothing.
    outlet: Option<Arc<Outlet>>,
    /// When it is answered `BUSY` if the deletion is not done by then.
    until: Instant,
}

/// The deletions that wait for their kernels' end, with who waits for each.
pub(crate) type Waiting = HashMap<SurfaceId, Vec<Waiter>>;

/// The most requests that wait for one deletion *(tunable)*: repeats of one request, and the
/// deletions of the same surface by other clients. Beyond it a request is answered `BUSY`.
const MAX_WAITERS: usize = 64;

/// How long a `delete_surface` waits for its kernel's end before it is answered `BUSY`
/// *(tunable)*: the two steps of ending a kernel (spec §6.7, 5 s each) and a margin for its host
/// to exit, within a client's request timeout.
pub const DELETION_WAIT: Duration = Duration::from_secs(20);

fn busy(why: &str) -> Answer {
    Answer::Error(RemoteError::new(ErrorCode::Busy, why).into())
}

impl Hub {
    /// `delete_surface` (spec §3.10 "Delete surface"): answered now when the surface goes in
    /// this request's plan, else once it has gone (see the module documentation).
    pub(super) fn delete_surface(
        &mut self,
        conn: ConnId,
        request_id: u64,
        key: Option<OperationKey>,
        request: &Request,
        delete: &pb::DeleteSurface,
    ) -> Outcome {
        let outlet = self.clients.get(&conn).cloned();
        let Some(core) = self.core.as_mut() else {
            let error = super::unsupported("this daemon does not serve the request");
            return Outcome::Now(Answer::Error(error.into()), Next::Continue);
        };
        let now = Now::current();
        match core.notebook.delete_surface(delete, now) {
            Err(error) => Outcome::Now(Answer::Error(error.into()), Next::Continue),
            Ok(SurfaceDeletion { plan, done: true, .. }) => {
                Outcome::Planned(Answer::Done(pb::Done {}), plan)
            }
            Ok(SurfaceDeletion { surface, plan, done: false }) => {
                let waiting = core.waiting.entry(surface).or_default();
                if waiting.len() >= MAX_WAITERS {
                    // Only a request that joins a deletion gets here: its plan is empty.
                    let answer = busy("too many requests wait for this deletion; try again later");
                    return Outcome::Now(answer, Next::Continue);
                }
                let until = now.mono + DELETION_WAIT;
                let request = request.clone();
                waiting.push(Waiter { conn, request_id, key, request, outlet, until });
                let _ = core.orders.send(Order::Wake(until));
                Outcome::Later(plan)
            }
        }
    }

    /// What the workbench has due at the serving tick, planned into `plan`: the deletions whose
    /// kernels have ended, each answered to its waiters; the requests that waited too long; and
    /// the views archived for their time. Returns whether it planned anything.
    pub(super) fn workbench_due(&mut self, plan: &mut Plan, now: Now) -> bool {
        let Hub { core, operations, .. } = self;
        let Some(core) = core.as_mut() else { return false };
        let mut any = false;
        for surface in core.notebook.ready_deletions() {
            any = true;
            core.notebook.finish_deletion(surface, plan);
            let waiters = core.waiting.remove(&surface).unwrap_or_default();
            let answer = Answer::Done(pb::Done {});
            // Every operation ID in the deletion's own commit, then the answers. A repeat that
            // waited carries the same ID: it is recorded once.
            let mut recorded = HashSet::new();
            for waiter in &waiters {
                let Some(key) = waiter.key else { continue };
                operations.remember(waiter.conn, key, &waiter.request, &answer);
                if let OperationKey::Unique(id) = key
                    && recorded.insert(id)
                {
                    plan.write(durable::record(id, &waiter.request, &answer, now.wall));
                }
            }
            for waiter in waiters {
                if let Some(outlet) = waiter.outlet {
                    plan.effect(Effect::Reply {
                        outlet,
                        frame: message(waiter.request_id, answer.clone()),
                    });
                }
            }
        }
        for waiters in core.waiting.values_mut() {
            let (late, waiting): (Vec<Waiter>, Vec<Waiter>) =
                std::mem::take(waiters).into_iter().partition(|waiter| waiter.until <= now.mono);
            *waiters = waiting;
            for waiter in late {
                tracing::warn!("a surface deletion waits for a kernel that has not ended");
                let answer = busy(
                    "the surface's kernel has not ended yet; the surface is deleted once it has",
                );
                if let Some(outlet) = waiter.outlet {
                    plan.effect(Effect::Reply {
                        outlet,
                        frame: message(waiter.request_id, answer),
                    });
                    any = true;
                }
            }
        }
        core.waiting.retain(|_, waiters| !waiters.is_empty());
        any |= core.notebook.prune_archived(plan, now);
        any
    }

    /// When the workbench has something due next ([`Hub::workbench_due`]).
    pub(super) fn workbench_deadline(&self, now: Now) -> Option<Instant> {
        let core = self.core.as_ref()?;
        if !core.notebook.ready_deletions().is_empty() {
            return Some(now.mono);
        }
        let archive = core
            .notebook
            .archive_due()
            .map(|due| now.mono + Duration::from_millis(due.0.saturating_sub(now.wall.0)));
        let waiting = core.waiting.values().flatten().map(|waiter| waiter.until).min();
        match (archive, waiting) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Asks for the serving tick when the workbench has something due
    /// ([`Hub::workbench_deadline`]). The executor keeps the earliest time it was asked for.
    pub(super) fn arm_workbench(&self) {
        let Some(core) = &self.core else { return };
        if let Some(at) = self.workbench_deadline(Now::current()) {
            let _ = core.orders.send(Order::Wake(at));
        }
    }
}

#[cfg(test)]
#[path = "workbench_tests.rs"]
mod tests;
