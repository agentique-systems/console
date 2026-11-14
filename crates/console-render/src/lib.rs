//! Presentation models for the block timeline (spec §5.6, §7.2, §12: `console-render`).
//!
//! Everything here is pure and GPUI-free so it can be tested and benchmarked without a
//! window: the height index, viewport virtualization, scroll anchoring, and follow mode.
//! GPUI painting lives in `console-ui`.
//!
//! # Pipeline position (spec §7.2)
//!
//! ```text
//! daemon deltas (windowed) → subscription coordinator → presentation models
//!    → HeightIndex + Viewport → VisibleRange → layout → glyphs, quads, images → GPUI scene
//! ```
//!
//! The subscription coordinator applies each frame's batch of metadata deltas to a
//! [`HeightIndex`] (one per document), then calls [`Viewport::on_content_changed`] once for
//! every pane showing that document, then [`Viewport::visible`] to learn which blocks and rows
//! to lay out, and [`subscription_window`] to learn which block range to subscribe to
//! (spec §6.5). Laid-out heights flow back through [`HeightIndex::set_measured`].
//!
//! No operation used per frame touches the whole history: every lookup is O(log n) in the
//! number of blocks plus the number of visible blocks (spec §14.3 Spike B).
//!
//! # Units
//!
//! Heights and offsets are integer **layout units** (`u64`) chosen by the caller, for example
//! device pixels or 1/64 pixel. They are never `f32`: 1,000,000 rows of 20 px already exceed
//! the range in which `f32` represents every integer. All arithmetic saturates at `u64::MAX`.

mod collapse;
mod height_index;
mod viewport;

pub use collapse::collapsed_rows;
pub use height_index::{
    BlockEstimate, BlockInfo, Blocks, DEFAULT_FANOUT, HeightIndex, HeightIndexError, Hit,
    InvariantViolation, LayoutKey,
};
pub use viewport::{Viewport, VisibleBlock, VisibleRange, subscription_window};

#[cfg(test)]
pub(crate) mod testutil {
    //! Helpers shared by the unit tests.

    use console_domain::BlockId;

    use crate::{BlockEstimate, LayoutKey};

    /// The layout key most tests use.
    pub(crate) const KEY: LayoutKey = LayoutKey { width_cols: 80, metrics: 1 };

    /// A deterministic, distinct block ID for every `n < 2^62`.
    pub(crate) fn bid(n: u64) -> BlockId {
        let mut bytes = [0u8; 16];
        bytes[6] = 0x70; // UUID version 7
        bytes[8..].copy_from_slice(&n.to_be_bytes());
        bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
        BlockId::from_bytes(&bytes).expect("a well-formed UUIDv7")
    }

    /// An estimate of `lines` unwrapped lines and no chrome.
    pub(crate) fn lines(lines: u64) -> BlockEstimate {
        BlockEstimate { line_count: lines, wrapped_rows_hint: None, chrome: 0 }
    }
}
