//! What the daemon's serving layer builds on (spec §6.4 "Sync service", §7.4): document
//! subscriptions, output fetches, live screens, input, and history queries are served on top
//! of four things the daemon core provides. Everything below is reached through the shared hub
//! ([`crate::hub::SharedHub`], locked briefly, never across an `.await`) and its
//! [`crate::hub::Core`].
//!
//! 1. **Document changes, in order.** [`crate::notebook::Notebook::feeds`]`.deltas` is a
//!    broadcast of every document delta as it is applied, per document with sequence numbers
//!    `1, 2, 3, …` without gaps (`console_domain::document::Delta`). A subscriber takes, under
//!    one lock of the hub, the snapshot of a document
//!    ([`crate::notebook::Notebook::document`]`(id).snapshot()`, at sequence `k`) and a
//!    receiver of the feed; deltas of that document with a sequence number above `k` then
//!    follow in order. A receiver that falls behind ([`crate::notebook::FEED_CAPACITY`]) gets
//!    `Lagged` and starts again from a snapshot. Changes are visible when applied, which may be
//!    before they are durable; a daemon that dies before the commit is another daemon instance
//!    to its clients (spec §7.2), so they start again from a snapshot. Kernel session records
//!    have a feed of their own (`feeds().kernels`), for `subscribe_kernel_sessions`.
//! 2. **Output lines.** [`crate::storage::StoreHandle::read`] runs a read on the store thread
//!    in order with every write queued before it: `store.read_lines(source, range)` for a
//!    run's lines or a cell's (background and startup output, `OutputSource::Cell`). A delta
//!    that reports a stream's new size is applied before the commit that publishes its lines,
//!    and a read queued after that delta sees them. The same handle serves history queries:
//!    `store.history(&HistoryQuery { .. })` (newest first, by workspace, directory, and text;
//!    `console_store::history`).
//! 3. **Live screens.** [`crate::hub::Core::screens`] is a broadcast of every screen update the
//!    hosts send (`crate::hub::ScreenItem`: kernel session and update). A host sends updates
//!    only for the run it was asked to watch: [`crate::hub::Hub::host_request`] with
//!    `HostCommand::WatchScreen { run, watch }` (the first update after a watch is a reset
//!    holding the whole screen, spec §7.4 kind 3). Coalescing per client is the serving
//!    layer's. [`crate::notebook::Notebook::executing`] names the kernel session that executes
//!    a run.
//! 4. **Input.** [`crate::hub::Hub::host_request`] with
//!    [`crate::notebook::HostRequest::Input`]: the event reaches the host with the next number of
//!    the session's input order (spec §4.6), or comes back refused for want of credit or of a
//!    host. `HostCommand::Resize` and `HostCommand::Interrupt` go the same way.
//!
//! Requests that change documents and kernels are served by the hub already (`crate::notebook`):
//! their answers are sent after their changes are durable.

use std::path::Path;

use console_store::KernelSessionRecord;

use crate::hosts;
use crate::hub::{SharedHub, lock};

/// At the daemon's start: kernel sessions the store records as live (spec §10.4 "the new
/// daemon reads the store, finds registered session hosts, and reconnects"). A session whose
/// host is not registered is lost, and its surface shows "Session ended" with *Restart kernel*.
/// A session whose host runs stays recorded as live and its host keeps waiting: reconnecting
/// rebuilds the session's state machine from its record with `KernelSession::restore`, which
/// contract C-2.1 adds.
pub async fn resume_at_start(hub: &SharedHub, registry: &Path, live: Vec<KernelSessionRecord>) {
    if live.is_empty() {
        return;
    }
    let found = match hosts::discover(registry).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(%error, "the registry of session hosts cannot be read");
            Vec::new()
        }
    };
    for record in live {
        let id = record.info.id;
        if found.iter().any(|registration| registration.kernel_session == id) {
            tracing::warn!(
                kernel_session = %id,
                "a session host from before the daemon's start runs; reconnecting to it needs \
                 KernelSession::restore (C-2.1), so it keeps waiting"
            );
            lock(hub).keep_unreconnected(record);
            continue;
        }
        tracing::info!(kernel_session = %id, "the host of a live kernel session is gone: lost");
        let Some(store) = lock(hub).store() else { return };
        let Ok(permit) = store.reserve().await else { return };
        lock(hub).lost_at_start(record, permit);
    }
}
