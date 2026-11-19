//! Unicode cell widths, grapheme clusters, and wrapping of finished output (spec §8.2).
//!
//! The spec asks for "one Unicode width and grapheme function shared with the emulator adapter,
//! so wrapped finished output and live screens agree on cell widths". This crate is that
//! function ([`cluster_cells`], [`clusters`]) and the wrapping built on it ([`Line`],
//! [`wrap`]). It depends only on `console-domain` (styles and links) and the Unicode tables;
//! it does no I/O and has no GPUI.
//!
//! - A **cluster** is an extended grapheme cluster. It occupies 0, 1, or 2 terminal cells and is
//!   never split across rows.
//! - A **logical line** is the segments of one output line joined (spec §7.4 "continues"),
//!   with style runs and link annotations carried through ([`Line::from_segments`]).
//! - **Wrapping** breaks a logical line into rows of at most `cols` cells at cluster
//!   boundaries. A wide cluster that does not fit in the last column starts the next row.

mod width;
mod wrap;

pub use width::{Cluster, cluster_cells, clusters, text_cells};
pub use wrap::{Line, LinkSpan, Row, RowSpan, StyleSpan, row_count, wrap};
