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
//!
//! **The workbench stream** (client 2.3 `subscribe_workbench`; client.md "The workbench
//! stream"). Every change of a workspace, view, surface, profile, workspace settings, or the
//! default profile is a store write of the plan that makes it (`crate::storage::Write`), so the
//! plan is where its event comes from: [`Hub::submit`] puts one effect after each commit that
//! holds such writes ([`workbench_changes`]), and that effect numbers the events and queues them
//! for the subscribers once the commit is durable ("one change, after it is committed"). The
//! events of a commit therefore come in the order of the commits. A subscriber is sent events in
//! order as its queue has room (`Hub::pump`), so the reply to the request that made a change
//! usually follows its events but can come before them while the stream is held back: a client
//! applies records by their revisions, never by the order of events and replies. The last
//! [`client::WORKBENCH_EVENTS_KEPT`] events are kept for subscribers that resume, at most
//! [`WORKBENCH_EVENT_BYTES_KEPT`] of them *(tunable)*; a subscriber that fell behind the events
//! kept gets `unsubscribed` (`OVERRUN`) and subscribes again. Numbers count from 1 per daemon
//! instance.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use console_protocol::client::{self, WorkbenchChange, WorkbenchEvent, pb};
use prost::Message as _;
use tokio::time::Instant;

use super::{ConnId, Hub, Order};
use crate::notebook::{Effect, Now, Plan};
use crate::ops::Answer;
use crate::storage::{Commit, Write};

/// The change of the workbench a store write makes, if it makes one (see the module
/// documentation). Pane state (scroll anchor, follow mode, draft) is not a change of a record.
fn workbench_change(write: &Write) -> Option<WorkbenchChange> {
    Some(match write {
        Write::Profile(profile) => WorkbenchChange::Profile(profile.clone()),
        Write::InsertWorkspace(workspace) | Write::UpdateWorkspace(workspace, _) => {
            WorkbenchChange::Workspace(workspace.clone())
        }
        Write::DeleteWorkspace(workspace, _) => WorkbenchChange::WorkspaceDeleted(*workspace),
        Write::InsertView(view) | Write::UpdateView(view, _) => WorkbenchChange::View(view.clone()),
        Write::DeleteView(view, _) => WorkbenchChange::ViewDeleted(*view),
        Write::InsertSurface(surface)
        | Write::UpdateSurface(surface, _)
        | Write::InsertSurfaceWith(surface, _) => WorkbenchChange::Surface(surface.clone()),
        Write::DeleteSurface(surface, _) => WorkbenchChange::SurfaceDeleted(*surface),
        Write::WorkspaceSettings(settings) => WorkbenchChange::Settings(*settings),
        Write::DefaultProfile(profile) => WorkbenchChange::DefaultProfile(*profile),
        _ => return None,
    })
}

/// The workbench changes of a commit, in the order of its writes.
pub(super) fn workbench_changes(commit: &Commit) -> Vec<WorkbenchChange> {
    commit.writes.iter().filter_map(workbench_change).collect()
}

/// Whether a commit changes which workspaces show a surface, or a workspace's settings: the
/// clipboard setting of a kernel session may change with it (client.md "Workspace settings").
pub(super) fn changes_placement(commit: &Commit) -> bool {
    commit.writes.iter().any(|write| {
        matches!(
            write,
            Write::UpdateView(..)
                | Write::InsertView(_)
                | Write::DeleteView(..)
                | Write::DeleteWorkspace(..)
                | Write::WorkspaceSettings(_)
        )
    })
}

/// The most bytes of encoded events the workbench stream keeps for subscribers that resume, as
/// well as at most [`client::WORKBENCH_EVENTS_KEPT`] events *(tunable)*: a record may be large
/// (a workspace of 16 roots of 32 KiB), and 4,096 of them would hold gigabytes.
pub const WORKBENCH_EVENT_BYTES_KEPT: usize = 16 * 1024 * 1024;

/// The workbench stream's events and subscribers (see the module documentation).
#[derive(Debug)]
pub struct WorkbenchStream {
    /// The last events, oldest first: at most `max_events`, and at most `max_bytes` encoded.
    events: VecDeque<pb::WorkbenchEvent>,
    /// The encoded bytes of `events`.
    bytes: usize,
    /// The number of the last event; 0 before the first.
    last: u64,
    /// Per subscriber, the number of the next event to send it.
    subscribers: BTreeMap<ConnId, u64>,
    max_events: usize,
    max_bytes: usize,
}

impl Default for WorkbenchStream {
    fn default() -> Self {
        Self::with_limits(client::WORKBENCH_EVENTS_KEPT, WORKBENCH_EVENT_BYTES_KEPT)
    }
}

impl WorkbenchStream {
    /// A stream that keeps at most `max_events` events of at most `max_bytes` encoded.
    pub(super) fn with_limits(max_events: usize, max_bytes: usize) -> Self {
        Self {
            events: VecDeque::new(),
            bytes: 0,
            last: 0,
            subscribers: BTreeMap::new(),
            max_events,
            max_bytes,
        }
    }

    /// The encoded bytes of the events kept (tests).
    #[cfg(test)]
    pub(super) fn kept_bytes(&self) -> usize {
        self.bytes
    }

    /// The number of the oldest event kept (`last + 1` while none is kept).
    pub(super) fn oldest(&self) -> u64 {
        self.last + 1 - self.events.len() as u64
    }

    /// Numbers `change` as the next event and keeps it. Returns whether anyone is subscribed.
    /// A change whose record cannot be encoded (a defect) is logged and takes no number.
    pub(super) fn publish(&mut self, change: WorkbenchChange) -> bool {
        let event = WorkbenchEvent { seq: self.last + 1, change };
        match pb::WorkbenchEvent::try_from(&event) {
            Ok(wire) => {
                self.last = event.seq;
                let len = wire.encoded_len();
                while !self.events.is_empty()
                    && (self.events.len() >= self.max_events
                        || self.bytes.saturating_add(len) > self.max_bytes)
                {
                    if let Some(old) = self.events.pop_front() {
                        self.bytes = self.bytes.saturating_sub(old.encoded_len());
                    }
                }
                self.bytes = self.bytes.saturating_add(len);
                self.events.push_back(wire);
            }
            Err(error) => tracing::error!(%error, "a workbench change cannot be sent"),
        }
        !self.subscribers.is_empty()
    }

    /// Subscribes `conn` (again): with `resume_after` the events after it follow if they are
    /// all kept; otherwise those after the last one so far, and the client lists everything.
    pub(super) fn subscribe(
        &mut self,
        conn: ConnId,
        resume_after: Option<u64>,
    ) -> pb::WorkbenchSubscribed {
        let resumed =
            resume_after.filter(|after| *after <= self.last && *after + 1 >= self.oldest());
        let seq = resumed.unwrap_or(self.last);
        self.subscribers.insert(conn, seq + 1);
        pb::WorkbenchSubscribed { resumed: resumed.is_some(), seq }
    }

    /// Ends the subscription of `conn`.
    pub(super) fn unsubscribe(&mut self, conn: ConnId) {
        self.subscribers.remove(&conn);
    }

    /// The next stream message for `conn`: its next event, or `unsubscribed` (`OVERRUN`) when
    /// that event is no longer kept (the subscription ends then).
    pub(super) fn next(&mut self, conn: ConnId) -> Option<Answer> {
        let next = *self.subscribers.get(&conn)?;
        if next > self.last {
            return None;
        }
        let Some(index) = next.checked_sub(self.oldest()) else {
            self.subscribers.remove(&conn);
            return Some(Answer::Unsubscribed(pb::Unsubscribed {
                target: Some(pb::unsubscribed::Target::Workbench(true)),
                reason: pb::UnsubscribedReason::Overrun as i32,
            }));
        };
        let event = self.events.get(usize::try_from(index).ok()?)?.clone();
        self.subscribers.insert(conn, next + 1);
        Some(Answer::WorkbenchEvent(event))
    }

    /// The subscribers.
    pub(super) fn subscribers(&self) -> impl Iterator<Item = ConnId> + '_ {
        self.subscribers.keys().copied()
    }
}

impl Hub {
    /// Puts the workbench events of each commit of `plan` right after it (see the module
    /// documentation), and applies a changed clipboard setting at once, under this lock, when a
    /// commit changes which workspaces show a surface or a workspace's settings.
    pub(super) fn announce_workbench(&mut self, plan: &mut Plan) {
        let mut placement = false;
        plan.after_commits(|commit| {
            placement |= changes_placement(commit);
            let changes = workbench_changes(commit);
            (!changes.is_empty()).then_some(Effect::Workbench(changes))
        });
        if placement {
            self.reapply_clipboard_policies();
        }
    }

    /// The workbench changes of a durable commit: numbered, kept, and sent to the subscribers.
    pub(super) fn workbench_committed(&mut self, changes: Vec<WorkbenchChange>) {
        let Some(core) = self.core.as_mut() else { return };
        let mut any = false;
        for change in changes {
            any |= core.workbench.publish(change);
        }
        if any {
            let subscribers: Vec<ConnId> = core.workbench.subscribers().collect();
            for conn in subscribers {
                self.pump(conn);
            }
        }
    }

    /// `subscribe_workbench` (client 2.3).
    pub(super) fn subscribe_workbench(
        &mut self,
        conn: ConnId,
        subscribe: &pb::SubscribeWorkbench,
    ) -> Option<Answer> {
        let core = self.core.as_mut()?;
        Some(Answer::WorkbenchSubscribed(core.workbench.subscribe(conn, subscribe.resume_after)))
    }

    /// `unsubscribe_workbench` (client 2.3), and the end of a client's subscription when it
    /// leaves.
    pub(super) fn unsubscribe_workbench(&mut self, conn: ConnId) {
        if let Some(core) = self.core.as_mut() {
            core.workbench.unsubscribe(conn);
        }
    }

    /// The next workbench message for `conn`, for `Hub::pump`.
    pub(super) fn next_workbench(&mut self, conn: ConnId) -> Option<Answer> {
        self.core.as_mut()?.workbench.next(conn)
    }
}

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
