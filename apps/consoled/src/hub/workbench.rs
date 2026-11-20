//! The hub's side of the workbench (spec §3.10; the rules are in `crate::notebook::workbench`):
//! what is due later is carried out at the serving tick ([`Hub::workbench_due`]).
//!
//! * **Surface deletions.** A surface whose kernel was live when its deletion was answered is
//!   marked as being deleted in the store; it goes once that kernel has ended and its host task
//!   is over. When such a host task ends ([`Hub::host_task_ended`]), or a session is found lost
//!   at the daemon's start ([`Hub::lost_at_start`]), the tick is asked for at once. A daemon
//!   that starts with marked surfaces whose kernels have all ended asks for it at start.
//! * **Archived views.** A closed view is deleted once it has been archived for its time (spec
//!   §3.10: 7 days *(tunable)*): the tick is asked for at the earliest such time, at the
//!   daemon's start and after every close.

use std::time::Duration;

use tokio::time::Instant;

use super::{Hub, Order};
use crate::notebook::{Now, Plan};

impl Hub {
    /// What the workbench has due at the serving tick, planned into `plan`: the deletions whose
    /// kernels have ended and the views archived for their time. Returns whether it planned
    /// anything.
    pub(super) fn workbench_due(&mut self, plan: &mut Plan, now: Now) -> bool {
        let Some(core) = self.core.as_mut() else { return false };
        let ready = core.notebook.ready_deletions();
        for surface in &ready {
            core.notebook.finish_deletion(*surface, plan);
        }
        let pruned = core.notebook.prune_archived(plan, now);
        !ready.is_empty() || pruned
    }

    /// When the workbench has something due next ([`Hub::workbench_due`]).
    pub(super) fn workbench_deadline(&self, now: Now) -> Option<Instant> {
        let notebook = self.core.as_ref()?.notebook();
        if !notebook.ready_deletions().is_empty() {
            return Some(now.mono);
        }
        let due = notebook.archive_due()?;
        Some(now.mono + Duration::from_millis(due.0.saturating_sub(now.wall.0)))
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
