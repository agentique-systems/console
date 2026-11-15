//! Tests of sessions, documents and input (spec §6.3, §6.5; contract C-1.5).
//!
//! * [`routing`] drives the router directly, frame by frame, without a transport: the
//!   ordering rule, the bounds, and frames no daemon should send.
//! * [`wire`] drives a [`Client`](crate::Client) against the scripted daemon of
//!   [`crate::fake`] over the real endpoint.

mod routing;
mod wire;

use crate::stream::StreamItem;

/// A short name for an item, so that orders can be compared at a glance. Rows and window
/// requests are told apart by `first_row` and `cols`, which the tests choose.
pub(super) fn label(item: &StreamItem) -> String {
    match item {
        StreamItem::Sessions(list) => format!("L{}", list.len()),
        StreamItem::SessionsFailed(_) => "LF".to_owned(),
        StreamItem::Session(info) => format!("E{}", info.cols),
        StreamItem::Subscribed { page, .. } => format!("P{}", page.page),
        StreamItem::SubscribeFailed { request, .. } => format!("F{}", request.cols),
        StreamItem::Delta(delta) => format!("D{}", delta.seq),
        StreamItem::Rows { request, .. } => format!("R{}", request.first_row),
        StreamItem::RowsFailed { request, .. } => format!("F{}", request.first_row),
        StreamItem::Window { request, .. } => format!("W{}", request.cols),
        StreamItem::WindowFailed { request, .. } => format!("F{}", request.cols),
        StreamItem::Unsubscribed { .. } => "U".to_owned(),
        StreamItem::UnsubscribeFailed { .. } => "UF".to_owned(),
    }
}

pub(super) fn labels(items: &[StreamItem]) -> Vec<String> {
    items.iter().map(label).collect()
}
