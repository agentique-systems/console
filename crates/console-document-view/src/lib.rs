//! The GUI-side document model, without GPUI (spec §8.2, §14.1 `console-document-view`).
//!
//! The notebook view only draws; everything it needs to decide what to draw is here and is
//! testable without a window.
//!
//! ```text
//! document snapshots and deltas ──▶ DocumentModel ──▶ HeightIndex ──▶ Viewport
//!                                                                       │
//! fetched output lines ──▶ LineCache ──▶ wrap at pane width (console-text)
//!                                                                       ▼
//!                                              Frame: visible cells, live runs, lines to fetch
//! ```
//!
//! - [`DocumentView`] ties the parts together for one surface: [`DocumentModel`] applies
//!   snapshot pages and deltas in sequence ([`SyncError::Gap`] or a new daemon instance means
//!   "subscribe again"), keeps the [`HeightIndex`] in step, owns the [`Viewport`]s of the panes
//!   that show the document, and answers [`DocumentView::frame`] with what to lay out,
//!   subscribe to, and fetch.
//! - [`LineCache`] holds fetched output lines by `(source, index)` inside a byte budget with
//!   LRU eviction (spec §10.3).
//! - [`HeightIndex`] is a sum tree over cells: scroll offset to cell and row in O(log n).
//! - [`Viewport`] is the scroll state of one pane: virtualisation, scroll anchoring, follow
//!   mode.
//! - [`collapsed_lines`] decides the head and tail shown for output beyond 2,000 lines (spec
//!   §3.4).
//! - [`diff_lines`] compares two runs' outputs line by line within stated bounds, and
//!   [`side_by_side`] pairs their lines for a side-by-side view (spec §3.6 "Compare runs").
//!
//! # Units
//!
//! Heights and offsets are integer **layout units** (`u64`) chosen by the caller, for example
//! device pixels or 1/64 pixel. They are never `f32`: 1,000,000 rows of 20 px already exceed
//! the range in which `f32` represents every integer. All arithmetic saturates at `u64::MAX`.

mod cache;
mod collapse;
mod diff;
mod height_index;
mod model;
mod ranges;
mod rows;
mod view;
mod viewport;

pub use cache::{DEFAULT_LINE_CACHE_BYTES, LineCache, LineKey, line_cost};
pub use collapse::collapsed_lines;
pub use diff::{Diff, DiffLimits, DiffOp, SideBySideRow, diff_lines, side_by_side};
pub use height_index::{
    CellEstimate, CellInfo, Cells, DEFAULT_FANOUT, HeightIndex, HeightIndexError, Hit,
    InvariantViolation, LayoutKey,
};
pub use model::{Applied, DaemonInstance, DocumentModel, SyncError, SyncState};
pub use view::{DocumentView, Frame, Layout, LineRequest, OutputRow, ViewConfig, ViewportId};
pub use viewport::{ScrollAnchor, Viewport, VisibleCell, VisibleRange};

#[cfg(test)]
pub(crate) mod testutil {
    //! Helpers shared by the unit tests.

    use console_domain::ids::CellId;

    use crate::{CellEstimate, LayoutKey};

    /// The layout key most tests use.
    pub(crate) const KEY: LayoutKey = LayoutKey { width_cols: 80, metrics: 1 };

    /// A deterministic, distinct cell ID for every `n < 2^62`.
    pub(crate) fn bid(n: u64) -> CellId {
        let mut bytes = [0u8; 16];
        bytes[6] = 0x70; // UUID version 7
        bytes[8..].copy_from_slice(&n.to_be_bytes());
        bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
        CellId::from_bytes(&bytes).expect("a well-formed UUIDv7")
    }

    /// An estimate of `lines` rows and no chrome.
    pub(crate) fn lines(lines: u64) -> CellEstimate {
        CellEstimate { rows: lines, chrome: 0 }
    }
}
