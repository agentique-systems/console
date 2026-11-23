//! Rich output in the window (spec §9.1–§9.5, F-028, F-029): the typed results a program
//! attached to its run with CROP (`console show`), and the rendered view of a finished run whose
//! whole output is JSON, CSV/TSV, or Markdown.
//!
//! | Part | What it is |
//! |---|---|
//! | [`table`] | a `console.table` item or recognized table: columns, sorting, tab-separated copy |
//! | [`image`] | an image's format from its bytes, decoding within the quotas of spec §9.5, the per-session budget |
//! | [`text`] | an item's text and fallback text as rows |
//! | [`recognize`] | which finished output is JSON, CSV/TSV, or Markdown (spec §9.3) |
//! | [`store`] | what a pane holds of items and recognized output, and the work they need off the window's thread |
//! | [`find`] | find in the items' fallback texts |
//! | [`view`] | the elements: tables as grids, images, Markdown and text rows, error items, the switch |
//!
//! # Rules
//!
//! * **Everything an item carries is untrusted** (spec §12.1 "CROP producers"): tables, images,
//!   Markdown, and fallback text. Console renders each kind with its own trusted renderer; no
//!   producer supplies UI code (spec §9.1). Text is shown as text, never interpreted; Markdown
//!   has no raw HTML, no images, and links that open only on a click (spec §12.2).
//! * **Decoding is bounded and never on the window's thread**: an item's content is read, an
//!   image decoded, a table sorted, output recognized, all on a background thread, within the
//!   bounds of each reader.
//! * **Unknown or broken shows the fallback text** (spec §9.1): an error item, a kind or schema
//!   version this window does not know, a payload it cannot read, and an image that is refused
//!   or gone show their fallback text and why, and never stop the window.
//! * **Find and copy** (spec §9.1 "fallback_text is used for search, export, accessibility"):
//!   find in the window searches the items' whole fallback texts; a table copies as
//!   tab-separated text.

pub mod find;
pub mod image;
pub mod recognize;
pub mod store;
pub mod table;
pub mod text;
pub mod view;

pub use store::{Block, Done, Job, RichLayout, RichStore, TableKey};
pub use view::{
    ItemPainter, RichAction, RichGlobal, RichHandler, item_id, item_part_id, rendered_view_id,
    view_switch_id,
};
