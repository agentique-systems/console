//! The daemon's executor task: what the hub cannot do under its lock (spec §6.4).
//!
//! It carries out the effects the store thread hands back once their preconditions are durable
//! (`crate::storage::Done`), has the documents show output the store removed to keep its disk
//! budgets (spec §10.3), stops the daemon when the store fails, starts host tasks
//! (`crate::hosts::supervisor`), stops the daemon when a forced stop's kernels do not end in
//! time (`crate::hub::FORCED_STOP_LIMIT`), wakes the serving layer when something of it is
//! due (`crate::hub::Hub::serving_tick`: a debounced resize, the end of a paste), and detects
//! profiles on demand off the runtime thread (`crate::hub::Hub::profiles_detected`).

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::hosts::supervisor;
use crate::hub::{Order, SharedHub, StopReason, lock};
use crate::storage::Done;

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Runs until both channels are closed (the daemon is stopping).
pub async fn run(
    hub: SharedHub,
    mut done: mpsc::UnboundedReceiver<Done>,
    mut orders: mpsc::UnboundedReceiver<Order>,
) {
    let (mut done_open, mut orders_open) = (true, true);
    let mut stop_at: Option<Instant> = None;
    let mut wake_at: Option<Instant> = None;
    while done_open || orders_open {
        tokio::select! {
            report = done.recv(), if done_open => match report {
                Some(Done::Effects(effects)) => lock(&hub).execute(effects),
                Some(Done::Pruned(pruned)) => {
                    // A place in the store's queue first, outside the lock and outside this
                    // loop, which carries out the effects that free such places.
                    let hub = hub.clone();
                    tokio::spawn(async move {
                        let store = lock(&hub).store();
                        let Some(store) = store else { return };
                        let Ok(permit) = store.reserve().await else { return };
                        lock(&hub).output_pruned(&pruned, permit);
                    });
                }
                Some(Done::AssetsLost(lost)) => {
                    // As for pruned output: a place in the store's queue first.
                    let hub = hub.clone();
                    tokio::spawn(async move {
                        let store = lock(&hub).store();
                        let Some(store) = store else { return };
                        let Ok(permit) = store.reserve().await else { return };
                        lock(&hub).assets_lost(&lost, permit);
                    });
                }
                Some(Done::Failed(why)) => lock(&hub).store_failed(&why),
                None => {
                    done_open = false;
                    // The store thread ended without saying why (it panicked): unless the
                    // daemon is stopping anyway, that is a store failure.
                    let mut hub = lock(&hub);
                    if hub.stop_reason().is_none() {
                        hub.store_failed("the store thread ended");
                    }
                }
            },
            order = orders.recv(), if orders_open => match order {
                Some(Order::Host { kernel, start, requests }) => {
                    let Some(context) = lock(&hub).core().map(crate::hub::Core::context) else {
                        continue;
                    };
                    tokio::spawn(supervisor::run(hub.clone(), context, kernel, start, requests));
                }
                Some(Order::StopAt(at)) => stop_at = Some(stop_at.map_or(at, |s| s.min(at))),
                Some(Order::Wake(at)) => wake_at = Some(wake_at.map_or(at, |w| w.min(at))),
                Some(Order::DetectProfiles(detecting)) => {
                    // Off the runtime thread: detection reads files and the registry. Then a
                    // place in the store's queue, outside the lock and outside this loop.
                    let hub = hub.clone();
                    tokio::spawn(async move {
                        let detection =
                            tokio::task::spawn_blocking(console_platform::profiles::detect)
                                .await
                                .ok();
                        let store = lock(&hub).store();
                        let permit = match store {
                            Some(store) => store.reserve().await.ok(),
                            None => None,
                        };
                        lock(&hub).profiles_detected(detecting, detection.as_ref(), permit);
                    });
                }
                None => orders_open = false,
            },
            () = sleep_until(wake_at) => {
                wake_at = None;
                // A place in the store's queue first, outside the lock and outside this loop,
                // which carries out the effects that free such places.
                let hub = hub.clone();
                tokio::spawn(async move {
                    let store = lock(&hub).store();
                    let permit = match store {
                        Some(store) => store.reserve().await.ok(),
                        None => None,
                    };
                    lock(&hub).serving_tick(permit);
                });
            }
            () = sleep_until(stop_at) => {
                tracing::warn!("the kernels of a forced stop did not end in time; stopping");
                stop_at = None;
                lock(&hub).request_stop(StopReason::Requested);
            }
        }
    }
}
