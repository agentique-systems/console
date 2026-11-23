//! The hub's side of the kernel manager: what the host tasks (`crate::hosts::supervisor`), the
//! first run, and the daemon's start hand it. Each call that changes something takes the place
//! in the store's queue its caller reserved first, and plans through the notebook
//! (`crate::notebook`).

use console_domain::ids::KernelSessionId;
use console_platform::profiles::Detection;
use console_protocol::host::{HostEvent, HostStatus};
use console_store::KernelSessionRecord;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::Hub;
use crate::hosts::Start;
use crate::notebook::{Effect, HostFailure, HostRequest, Now, Plan};
use crate::storage::Permit;

impl Hub {
    pub(super) fn plan_with(
        &mut self,
        permit: Permit,
        plan: impl FnOnce(&mut crate::notebook::Notebook, Now) -> Plan,
    ) {
        let Some(core) = self.core.as_mut() else { return };
        let plan = plan(&mut core.notebook, Now::current());
        self.submit(plan, Some(permit));
        self.after_kernel_change();
    }

    /// The last host message of `kernel` the notebook handled: where its host connection
    /// resumes.
    #[must_use]
    pub fn stored_seq(&self, kernel: KernelSessionId) -> u64 {
        self.core.as_ref().map_or(0, |core| core.notebook.stored_seq(kernel))
    }

    /// The host task connected to the host of `kernel` (which negotiated `negotiated`) and read
    /// its status. Input numbering continues above what the host applied, and the screens
    /// clients watch are watched again in the same plan, after the notebook's own requests (a
    /// reconnect drops the requests of the broken connection, and a host sends no screen
    /// before `watch_screen`, host.md "Resume after a daemon restart"). The connection is
    /// announced on [`super::Core::connected`].
    pub fn host_connected(
        &mut self,
        kernel: KernelSessionId,
        status: &HostStatus,
        negotiated: console_protocol::ProtocolVersion,
        permit: Permit,
    ) {
        self.host_applied_input(kernel, status.last_input_seq);
        let watches = self.watches_of(kernel);
        self.plan_with(permit, |notebook, now| {
            notebook.uploads_reconnected(kernel, now);
            let mut plan = notebook.host_connected(kernel, status, negotiated, now);
            for watch in watches {
                plan.effect(watch);
            }
            plan
        });
        if let Some(core) = &self.core {
            let _ = core.connected.send(kernel);
        }
    }

    /// One reliable message of the host of `kernel`.
    pub fn host_event(
        &mut self,
        kernel: KernelSessionId,
        seq: u64,
        event: HostEvent,
        credit: u64,
        permit: Permit,
    ) {
        self.plan_with(permit, |notebook, now| {
            notebook.host_event(kernel, seq, event, credit, now)
        });
    }

    /// The store removed output to keep its disk budgets (spec §10.3): the documents say so.
    pub fn output_pruned(&mut self, pruned: &[console_store::Pruned], permit: Permit) {
        self.plan_with(permit, |notebook, _| notebook.output_pruned(pruned));
    }

    /// The store gave up CROP assets (`crate::storage::Done::AssetsLost`): the book ends their
    /// uploads and the items that name them become error items.
    pub fn assets_lost(&mut self, lost: &[console_domain::ids::AssetId], permit: Permit) {
        self.plan_with(permit, |notebook, _| notebook.assets_lost(lost));
    }

    /// When the host task of `kernel` has to call [`Hub::host_tick`] next.
    #[must_use]
    pub fn host_deadline(&self, kernel: KernelSessionId) -> Option<Instant> {
        self.core.as_ref().and_then(|core| core.notebook.deadline(kernel))
    }

    /// Time passed for `kernel`: flushes and escalation steps that are due.
    pub fn host_tick(&mut self, kernel: KernelSessionId, permit: Permit) {
        self.plan_with(permit, |notebook, now| notebook.tick(kernel, now));
    }

    /// The host of `kernel` could not be used.
    pub fn host_failed(&mut self, kernel: KernelSessionId, failure: HostFailure, permit: Permit) {
        self.plan_with(permit, |notebook, now| notebook.host_failed(kernel, failure, now));
    }

    /// The connection to the host of `kernel` broke: everything handled is made durable, then
    /// `done` is told.
    pub fn host_disconnected(
        &mut self,
        kernel: KernelSessionId,
        done: oneshot::Sender<()>,
        permit: Permit,
    ) {
        self.plan_with(permit, |notebook, now| {
            let mut plan = notebook.host_disconnected(kernel, now);
            plan.effect(Effect::Notify(done));
            plan
        });
    }

    /// The host of `kernel` closed its connection after the end of its session.
    pub fn host_closed(&mut self, kernel: KernelSessionId) {
        if let Some(core) = self.core.as_mut() {
            core.notebook.host_closed(kernel);
        }
    }

    /// The host task of `kernel` ended. A surface deletion that waited for it is carried out
    /// at the next serving tick, asked for now (`super::workbench`).
    pub fn host_task_ended(&mut self, kernel: KernelSessionId) {
        if let Some(core) = self.core.as_mut() {
            core.hosts.remove(&kernel);
            core.notebook.host_task_ended(kernel);
        }
        self.arm_workbench();
        self.after_kernel_change();
    }

    /// Whether the store holds no workspace yet (spec Scenario A).
    #[must_use]
    pub fn needs_first_run(&self) -> bool {
        self.core.as_ref().is_some_and(|core| core.notebook.needs_first_run())
    }

    /// The first run, with the profiles detected on this machine (`crate::notebook::first_run`).
    pub fn first_run(&mut self, detection: &Detection, permit: Permit) {
        self.plan_with(permit, |notebook, now| notebook.first_run(detection, now));
    }

    /// A kernel session the store records as live whose host is not registered: it is lost
    /// (spec §10.4), with the system's restart when `boot` is after its start.
    pub fn lost_at_start(
        &mut self,
        record: KernelSessionRecord,
        boot: Option<console_domain::time::Timestamp>,
        permit: Permit,
    ) {
        self.plan_with(permit, |notebook, now| notebook.lost_at_start(record, boot, now));
        // A surface deletion that waited for this session goes at the next tick.
        self.arm_workbench();
    }

    /// Starts the host task that reconnects to the running host of a kernel session restored
    /// from the store (spec §10.4).
    pub fn reconnect_host(&mut self, kernel: KernelSessionId) {
        if let Some(core) = self.core.as_mut() {
            core.notebook.reconnecting(kernel);
        }
        self.start_host(kernel, Start::Reconnect);
        self.after_kernel_change();
    }

    /// A live kernel session restored at the daemon's start waits until the registry of
    /// session hosts can be read (`crate::seam::resume_at_start`).
    pub fn await_host(&mut self, kernel: KernelSessionId) {
        if let Some(core) = self.core.as_mut() {
            core.notebook.await_host(kernel);
        }
    }

    /// Keeps a live kernel session from the store whose host runs but is not reconnected
    /// (`crate::seam::resume_at_start`): it stays live, so its surface starts no second kernel.
    pub fn keep_unreconnected(&mut self, record: KernelSessionRecord) {
        if let Some(core) = self.core.as_mut() {
            core.notebook.keep_stored(record);
        }
        self.after_kernel_change();
    }

    /// Like [`Hub::host_request`], but after everything queued on the store thread before it:
    /// it never overtakes the notebook's requests for that host that wait for a commit (a
    /// run's `submit_run`).
    pub fn host_request_in_order(
        &mut self,
        kernel: KernelSessionId,
        request: HostRequest,
        permit: Permit,
    ) {
        let mut plan = Plan::after_queued_work();
        plan.effect(Effect::Host { kernel, request });
        self.submit(plan, Some(permit));
    }

    /// The kernel sessions whose host task runs.
    #[must_use]
    pub fn host_tasks(&self) -> Vec<KernelSessionId> {
        self.core.as_ref().map(|core| core.hosts.keys().copied().collect()).unwrap_or_default()
    }

    /// Sends a request to the host task of `kernel` (the serving layer's input, screen watches,
    /// and resizes, `crate::seam`). `false` when the kernel session has no host task.
    pub fn host_request(&mut self, kernel: KernelSessionId, request: HostRequest) -> bool {
        self.core
            .as_ref()
            .and_then(|core| core.hosts.get(&kernel))
            .is_some_and(|host| host.send(request).is_ok())
    }
}
