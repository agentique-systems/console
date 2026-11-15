//! What an item of the ordered stream costs in memory once decoded (spec §6.5 back-pressure).
//!
//! The bound of the ordered stream ([`STREAM_QUEUE_BYTES`](crate::STREAM_QUEUE_BYTES)) counts
//! this estimate, not the size of the frame on the wire. A repeated field of empty entries
//! takes two bytes per entry on the wire but a whole element (a `Row` is dozens of bytes, a
//! `DocumentOp` hundreds) once decoded, so wire bytes alone would let a frame of empty
//! entries hold many times the bound.
//!
//! The estimate is the frame's wire size (which covers the contents of strings and byte
//! fields) plus, for every repeated field at every depth, its element array at the capacity
//! the decoder gave it, plus a fixed amount for the item itself and the copy of its request.
//! An item whose estimate alone exceeds the bound is dropped and counted (a reply becomes its
//! `Oversized` failure), so the stream never holds more than the bound.
//!
//! # What one frame can cost before it is measured
//!
//! The reader thread decodes a frame (at most 4 MiB, the codec's limit) before anything here
//! looks at it. Every entry of a repeated message or string field takes at least two bytes on
//! the wire, the decoder's arrays hold at most twice the entries they were given, and the
//! largest element a daemon can send is a session description (352 bytes on a 64-bit
//! target). So one frame of `n` bytes decodes to at most `n * (1 + 352)` bytes: about
//! 1.4 GiB for a 4 MiB frame of empty session descriptions, held by the reader thread until
//! the frame is measured and dropped. A daemon that sends such frames is hostile or broken;
//! bounding this needs a count of entries before decoding (see the M1-24 report).

use console_protocol::pb;
use pb::document_op::Op;

use crate::session::SessionInfo;
use crate::stream::StreamItem;

/// What a stream item costs beside its frame and its arrays: the item itself and the heap of
/// the copy of its request (a few ids and a window).
pub(crate) const ITEM_OVERHEAD: usize = size_of::<StreamItem>() + 256;

fn array<T>(items: &Vec<T>) -> usize {
    items.capacity().saturating_mul(size_of::<T>())
}

fn sum<T>(items: &[T], cost: impl Fn(&T) -> usize) -> usize {
    items.iter().fold(0, |total, item| total.saturating_add(cost(item)))
}

fn rows(rows: &Vec<pb::Row>) -> usize {
    array(rows).saturating_add(sum(rows, |row| array(&row.runs)))
}

fn alt_screen(alt: &pb::AltScreenDelta) -> usize {
    rows(&alt.changed_rows)
}

fn op(op: &pb::DocumentOp) -> usize {
    match &op.op {
        Some(Op::Rows(delta)) => rows(&delta.rows),
        Some(Op::AltScreen(alt)) => alt_screen(alt),
        _ => 0,
    }
}

fn session(info: &SessionInfo) -> usize {
    info.launch
        .as_ref()
        .map_or(0, |launch| array(&launch.args).saturating_add(array(&launch.env_overrides)))
}

/// The arrays of the decoded message an item holds.
fn arrays(item: &StreamItem) -> usize {
    match item {
        StreamItem::Sessions(list) => array(list).saturating_add(sum(list, session)),
        StreamItem::Session(info) => size_of::<SessionInfo>().saturating_add(session(info)),
        StreamItem::Subscribed { page, .. } => {
            array(&page.blocks).saturating_add(page.alt_screen.as_ref().map_or(0, alt_screen))
        }
        StreamItem::Delta(delta) => array(&delta.ops).saturating_add(sum(&delta.ops, op)),
        StreamItem::Rows { response, .. } => rows(&response.rows),
        StreamItem::SessionsFailed(_)
        | StreamItem::SubscribeFailed { .. }
        | StreamItem::RowsFailed { .. }
        | StreamItem::Window { .. }
        | StreamItem::WindowFailed { .. }
        | StreamItem::Unsubscribed { .. }
        | StreamItem::UnsubscribeFailed { .. } => 0,
    }
}

/// The estimated memory of `item`, decoded from a frame of `wire` bytes (0 for an item that
/// carries no frame).
pub(crate) fn item(item: &StreamItem, wire: usize) -> usize {
    wire.saturating_add(ITEM_OVERHEAD).saturating_add(arrays(item))
}

#[cfg(test)]
mod tests {
    use console_domain::DocumentId;

    use super::*;

    /// The bound stated in the module documentation: no element of a repeated field a daemon
    /// sends is larger than a session description, 352 bytes on a 64-bit target.
    #[test]
    fn no_repeated_element_is_larger_than_the_documented_bound() {
        let sizes = [
            ("SessionInfo", size_of::<pb::SessionInfo>()),
            ("EnvVar", size_of::<pb::EnvVar>()),
            ("String", size_of::<String>()),
            ("BlockInfo", size_of::<pb::BlockInfo>()),
            ("Row", size_of::<pb::Row>()),
            ("StyleRun", size_of::<pb::StyleRun>()),
            ("DocumentOp", size_of::<pb::DocumentOp>()),
        ];
        // A 32-bit target has smaller elements still.
        for (name, size) in sizes {
            assert!(size <= 352, "{name} is {size} bytes: update the bound in cost.rs");
        }
    }

    /// A frame of empty entries costs what it decodes to, not what it takes on the wire.
    #[test]
    fn empty_entries_are_counted_at_their_decoded_size() {
        const ROWS: usize = 100_000;
        let delta = pb::DocumentDelta {
            document_id: DocumentId::new().to_bytes().to_vec(),
            seq: 1,
            ops: vec![pb::DocumentOp {
                op: Some(Op::Rows(pb::RowsDelta {
                    rows: vec![pb::Row::default(); ROWS],
                    ..Default::default()
                })),
            }],
        };
        let wire = prost::Message::encoded_len(&delta);
        assert!(wire < 3 * ROWS, "two bytes per empty row on the wire: {wire}");
        let cost = item(&StreamItem::Delta(delta), wire);
        assert!(cost >= ROWS * size_of::<pb::Row>(), "{cost}");
        assert!(cost >= 10 * wire, "a row decodes to far more than its two bytes: {cost}");
    }

    #[test]
    fn nested_arrays_are_counted_at_every_depth() {
        let row = pb::Row { runs: vec![pb::StyleRun::default(); 10], ..Default::default() };
        let response = pb::BlockRowsResponse { rows: vec![row; 3], ..Default::default() };
        let rows_item = StreamItem::Rows { request: Default::default(), response };
        let expected = 3 * size_of::<pb::Row>() + 30 * size_of::<pb::StyleRun>();
        assert_eq!(item(&rows_item, 0), ITEM_OVERHEAD + expected);

        let page = pb::DocumentSubscribeResponse {
            blocks: vec![pb::BlockInfo::default(); 4],
            alt_screen: Some(pb::AltScreenDelta {
                changed_rows: vec![pb::Row::default(); 2],
                ..Default::default()
            }),
            ..Default::default()
        };
        let page_item = StreamItem::Subscribed { request: Default::default(), page };
        let expected = 4 * size_of::<pb::BlockInfo>() + 2 * size_of::<pb::Row>();
        assert_eq!(item(&page_item, 7), 7 + ITEM_OVERHEAD + expected);
    }
}
