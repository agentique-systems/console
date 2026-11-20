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
//!    them in one place, `Hub::publish_changes`, to the sync service
//!    ([`crate::serving::Serving::sync`], `console_sync`), synchronously and in order; the hub
//!    then pulls each subscriber's next stream messages while its queue has room
//!    ([`crate::hub::Hub::pump`]). So whoever holds the lock sees every document
//!    ([`crate::notebook::Notebook::document`]) exactly at the sequence number of the last
//!    delta published, and a new subscription takes `&Document` there and continues with the
//!    next delta, with nothing lost or repeated. Changes are published when applied, which may
//!    be before they are durable; a daemon that dies before the commit is another daemon
//!    instance to its clients (spec §7.2), so they start again from a snapshot.
//! 2. **Output lines.** [`crate::storage::StoreHandle::read`] runs a read on the store thread
//!    in order with every write queued before it: `store.read_lines(source, range)` for a
//!    run's lines or a cell's (background and startup output, `OutputSource::Cell`). A delta
//!    that reports a stream's new size is applied before the commit that publishes its lines,
//!    and a read queued after that delta sees them. The same handle serves history queries:
//!    `store.history(&HistoryQuery { .. })` (newest first, by workspace, directory, and text;
//!    `console_store::history`).
//! 3. **Live screens.** Every screen update a host sends goes to
//!    [`crate::hub::Hub::host_screen`] and from there to the sync service, which coalesces per
//!    client. A host sends updates only for the run it was asked to watch:
//!    `HostCommand::WatchScreen { run, watch }` (the first update after a watch is a reset
//!    holding the whole screen, spec §7.4 kind 3), while at least one client watches.
//!    [`crate::notebook::Notebook::executing`] names the kernel session that executes a run. A
//!    watch lasts as long as the host connection: requests waiting for a connection that broke
//!    are dropped, and a new connection starts with no watch. [`crate::hub::Hub::host_connected`]
//!    sends the watches again in the plan of the reconnection, and announces it on
//!    [`crate::hub::Core::connected`].
//! 4. **Input.** [`crate::notebook::HostRequest::Input`] carries the number the serving layer
//!    assigned in the session's input order (spec §4.6); the host task sends it once the host's
//!    input credit allows. [`crate::hub::Hub::host_request`] goes straight to the host task and
//!    can overtake the notebook's requests that wait for a commit (a run's `submit_run`):
//!    input, watches, and resizes therefore travel as effects of a plan behind that work
//!    (`Plan::after_queued_work`, as [`crate::hub::Hub::host_request_in_order`] does), like
//!    interrupts. A host task's request channel is unbounded: the notebook puts at most a few
//!    requests into it per host message or client request, and the serving layer bounds input
//!    before it enters (`crate::serving::InputGate`, spec §6.5).
//!
//! Requests that change documents and kernels are served by the hub already (`crate::notebook`):
//! their answers are sent after their changes are durable.

use std::path::Path;

use console_domain::ids::KernelSessionId;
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
///
/// A registered host whose session the store records as ended waits for an acknowledgement
/// that a daemon which died after storing the end never sent: it is released
/// (`hosts::release`), so that it exits, when that ends no kernel. A host whose kernel still
/// runs (a session the daemon recorded as lost), and one whose session the store does not
/// know, are left alone and logged.
pub async fn resume_at_start(hub: &SharedHub, registry: &Path, live: Vec<KernelSessionRecord>) {
    match hosts::discover(registry).await {
        Ok(found) => resume(hub, &found, live).await,
        Err(error) if live.is_empty() => {
            tracing::warn!(%error, "the registry of session hosts cannot be read");
        }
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

/// Reconnects to the hosts of the live sessions that are registered (`found`), records the
/// others as lost, and releases the registered hosts of ended sessions.
async fn resume(
    hub: &SharedHub,
    found: &[console_platform::registry::Registration],
    live: Vec<KernelSessionRecord>,
) {
    let not_live: Vec<KernelSessionId> = found
        .iter()
        .map(|registration| registration.kernel_session)
        .filter(|id| !live.iter().any(|record| record.info.id == *id))
        .collect();
    release_ended(hub, not_live).await;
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

/// Releases the hosts in `registered` whose sessions the store records as ended, each in a
/// task of its own (`hosts::release`, which ends no kernel); a host whose session the store
/// does not know is left alone.
async fn release_ended(hub: &SharedHub, registered: Vec<KernelSessionId>) {
    if registered.is_empty() {
        return;
    }
    let (Some(store), Some(context)) = ({
        let hub = lock(hub);
        (hub.store(), hub.core().map(crate::hub::Core::context))
    }) else {
        return;
    };
    let asked = registered.clone();
    let ended = store
        .read(move |store| -> Result<Vec<(KernelSessionId, bool, u64)>, String> {
            let records = store.kernel_sessions().map_err(|error| error.to_string())?;
            let mut known = Vec::new();
            for record in records.into_iter().filter(|record| asked.contains(&record.info.id)) {
                let id = record.info.id;
                let stored = store.acked_seq(id).map_err(|error| error.to_string())?;
                known.push((id, record.info.state.is_final(), stored));
            }
            Ok(known)
        })
        .await;
    let known = match ended {
        Ok(Ok(known)) => known,
        Ok(Err(error)) => {
            tracing::warn!(%error, "the kernel sessions of registered hosts cannot be read");
            return;
        }
        Err(_) => return,
    };
    for id in registered.iter().filter(|id| !known.iter().any(|(other, ..)| other == *id)) {
        tracing::warn!(
            kernel_session = %id,
            "a session host is registered for a kernel session the store does not know; it is \
             left alone"
        );
    }
    for (kernel, _, stored) in known.into_iter().filter(|(_, ended, _)| *ended) {
        let identity = context.identity.clone();
        tokio::spawn(async move {
            match hosts::release::release(kernel, &identity, stored).await {
                Ok(how) if how.let_go() => tracing::info!(
                    kernel_session = %kernel,
                    how = %how.as_str(),
                    "{}",
                    hosts::release::RELEASED
                ),
                Ok(how) => tracing::warn!(
                    kernel_session = %kernel,
                    how = %how.as_str(),
                    "{}",
                    hosts::release::LEFT_ALONE
                ),
                Err(error) => tracing::warn!(
                    kernel_session = %kernel,
                    %error,
                    "the host of an ended kernel session could not be released"
                ),
            }
        });
    }
}
