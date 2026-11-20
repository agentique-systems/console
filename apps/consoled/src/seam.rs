//! What the daemon's serving layer builds on (spec §6.4 "Sync service", §7.4): document
//! subscriptions, output fetches, live screens, input, and history queries are served on top
//! of four things the daemon core provides. Everything below is reached through the shared hub
//! ([`crate::hub::SharedHub`], locked briefly, never across an `.await`) and its
//! [`crate::hub::Core`].
//!
//! 1. **Document changes, in order.** The notebook applies a change in memory and records its
//!    delta (`console_domain::document::Delta`, per document with sequence numbers `1, 2, 3, …`
//!    without gaps) and every new kernel session record. At the end of every operation, under
//!    the hub's lock, [`crate::hub::Hub`] takes them (`Notebook::take_changes`) and publishes
//!    them in one place, `Hub::publish_changes`: today to the broadcasts
//!    [`crate::hub::Core::deltas`] and [`crate::hub::Core::kernels`]. So whoever holds the lock
//!    sees every document ([`crate::notebook::Notebook::document`]) exactly at the sequence
//!    number of the last delta published, and a new subscription takes `&Document` (or its
//!    `snapshot()`) there and continues with the next delta, with nothing lost or repeated. A
//!    pull-based publisher (one that the daemon asks for the next frame of a client while that
//!    client's queue has room) is fed at `publish_changes`, synchronously and in order, in place
//!    of the broadcasts. Changes are published when applied, which may be before they are
//!    durable; a daemon that dies before the commit is another daemon instance to its clients
//!    (spec §7.2), so they start again from a snapshot.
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
//!    a run. A watch lasts as long as the host connection: requests waiting for a connection
//!    that broke are dropped, and a new connection starts with no watch. Every (re)connection
//!    is announced on [`crate::hub::Core::connected`] once the host's status is handled;
//!    the serving layer sends its watches again then.
//! 4. **Input.** [`crate::hub::Hub::host_request`] with
//!    [`crate::notebook::HostRequest::Input`]: the event reaches the host with the next number of
//!    the session's input order (spec §4.6), or comes back refused for want of credit or of a
//!    host. `HostCommand::Resize` and `HostCommand::Interrupt` go the same way.
//!    [`crate::hub::Hub::host_request`] goes straight to the host task, so it can overtake the
//!    notebook's own requests for that host that wait for a commit (a run's `submit_run` waits
//!    for the run's queued state to be durable): input for a run that was just submitted can
//!    reach the host before the run. Where order matters, use
//!    [`crate::hub::Hub::host_request_in_order`] (with a place in the store's queue reserved
//!    first), which sends the request after everything queued before it. A host task's
//!    request channel is unbounded: the notebook puts at most a few requests into it per host
//!    message or client request, but input from clients is not bounded there. The serving
//!    layer bounds input before it enters (spec §6.5: every queue is bounded, in bytes): by
//!    the host's input credit, and per client.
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
/// A session whose host runs was restored from the store when it was loaded
/// (`Notebook::restore_kernel`): a host task reconnects to its host, which resends what the
/// store does not hold yet. One that could not be restored stays recorded as live and its host
/// keeps waiting (actions on it are refused with `BUSY`).
pub async fn resume_at_start(hub: &SharedHub, registry: &Path, live: Vec<KernelSessionRecord>) {
    if live.is_empty() {
        return;
    }
    match hosts::discover(registry).await {
        Ok(found) => resume(hub, &found, live).await,
        Err(error) => {
            // Not knowing which hosts run is not knowing which sessions are lost: they wait,
            // refusing what cannot be done to them yet, and the registry is read again.
            tracing::warn!(%error, "the registry of session hosts cannot be read; the live kernel sessions wait");
            {
                let mut hub = lock(hub);
                for record in &live {
                    hub.await_host(record.info.id);
                }
            }
            let (hub, registry) = (std::sync::Arc::clone(hub), registry.to_path_buf());
            tokio::spawn(async move { retry_discovery(&hub, &registry, live).await });
        }
    }
}

/// Reads the registry again, with a growing pause, until it can be read or the daemon stops.
async fn retry_discovery(hub: &SharedHub, registry: &Path, live: Vec<KernelSessionRecord>) {
    let mut pause = DISCOVERY_RETRY_FIRST;
    loop {
        tokio::time::sleep(pause).await;
        if lock(hub).stop_reason().is_some() {
            return;
        }
        match hosts::discover(registry).await {
            Ok(found) => return resume(hub, &found, live).await,
            Err(error) => {
                tracing::warn!(%error, ?pause, "the registry of session hosts still cannot be read");
                pause = (pause * 2).min(DISCOVERY_RETRY_MAX);
            }
        }
    }
}

/// The first pause before the registry is read again *(tunable)*.
const DISCOVERY_RETRY_FIRST: std::time::Duration = std::time::Duration::from_secs(1);
/// The longest pause between two reads of the registry *(tunable)*.
const DISCOVERY_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// Reconnects to the hosts of the live sessions that are registered (`found`), and records the
/// others as lost.
async fn resume(
    hub: &SharedHub,
    found: &[console_platform::registry::Registration],
    live: Vec<KernelSessionRecord>,
) {
    let boot = tokio::task::spawn_blocking(console_platform::boot::boot_time).await;
    let boot = match boot {
        Ok(Ok(boot)) => boot.duration_since(std::time::UNIX_EPOCH).ok().map(|since| {
            console_domain::time::Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
        }),
        Ok(Err(error)) => {
            tracing::warn!(%error, "the system's boot time is not known");
            None
        }
        Err(_) => None,
    };
    for record in live {
        let id = record.info.id;
        if found.iter().any(|registration| registration.kernel_session == id) {
            let mut hub = lock(hub);
            let restored = hub.core().is_some_and(|core| core.notebook().kernel(id).is_some());
            if restored {
                tracing::info!(kernel_session = %id, "reconnecting to the host of a live kernel session");
                hub.reconnect_host(id);
            } else {
                tracing::warn!(
                    kernel_session = %id,
                    "the host of a kernel session that could not be restored runs; it is kept \
                     as recorded and cannot be ended from here"
                );
                hub.keep_unreconnected(record);
            }
            continue;
        }
        tracing::info!(kernel_session = %id, "the host of a live kernel session is gone: lost");
        let Some(store) = lock(hub).store() else { return };
        let Ok(permit) = store.reserve().await else { return };
        lock(hub).lost_at_start(record, boot, permit);
    }
}
