//! The daemon's executor task: what the hub cannot do under its lock (spec §6.4).
//!
//! It carries out the effects the store thread hands back once their preconditions are durable
//! (`crate::storage::Done`), stops the daemon when the store fails, starts host tasks
//! (`crate::hosts::supervisor`), and stops the daemon when a forced stop's kernels do not end
//! in time (`crate::hub::FORCED_STOP_LIMIT`).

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
    while done_open || orders_open {
        tokio::select! {
            report = done.recv(), if done_open => match report {
                Some(Done::Effects(effects)) => lock(&hub).execute(effects),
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
                None => orders_open = false,
            },
            () = sleep_until(stop_at) => {
                tracing::warn!("the kernels of a forced stop did not end in time; stopping");
                stop_at = None;
                lock(&hub).request_stop(StopReason::Requested);
            }
        }
    }
}
