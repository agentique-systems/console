//! The Console Rich Output Protocol, version 1 (spec §9.1, §9.2, §9.5, §12.2; ADR-115).
//!
//! A local program attaches typed results (tables, images, Markdown, text) to the run it belongs
//! to by connecting to its kernel session's CROP endpoint (`CONSOLE_CROP_ENDPOINT`), proving it
//! holds the session's token (`CONSOLE_CROP_TOKEN`), and submitting JSON messages of at most
//! 1 MB, with larger binaries uploaded as assets of at most 100 MB first. Everything a producer
//! sends is untrusted (spec §12.1 "CROP producers"): this crate reads it within its bounds,
//! checks it, and turns whatever does not pass into an error item that keeps the producer's
//! fallback text (spec §9.1 "Unknown kinds or versions render as an error item showing the
//! fallback text").
//!
//! One library for every reader and writer of CROP (M3 plan decision 8): the session host that
//! serves the endpoint and validates first, the daemon that validates again, `console show` (the
//! reference producer, spec §9.2), and the GUI's views of the kinds it renders.
//!
//! * [`wire`]: the endpoint's framing and the messages on it, both ways.
//! * [`message`]: an item message and its validation per kind and schema version, to the
//!   canonical payload the daemon stores ([`message::check`]).
//! * [`table`]: the `console.table` payload, and the CSV, TSV, and JSON readers `console show`
//!   turns files into tables with.
//! * [`image`]: recognising an image's format and size from its first bytes.
//! * [`salvage`]: the fallback text of a message that is not valid JSON or too large to read.
//! * [`producer`]: a blocking producer over any byte stream (`console show`, tests).
//!
//! The crate is pure: no I/O of its own, no runtime, no GPUI. Nothing here panics on any input;
//! the property tests feed every reader random and malformed bytes.

pub mod image;
pub mod message;
pub mod producer;
pub mod salvage;
pub mod table;
pub mod wire;

/// The protocol version a message names in its `crop` field.
pub const CROP_VERSION: u64 = 1;

/// The schema version of every kind of CROP v1.
pub const SCHEMA_VERSION: u32 = 1;

/// The environment variable that names a kernel session's CROP endpoint (spec §9.1): a named
/// pipe on Windows, a Unix socket on POSIX, a socket inside the distribution for WSL2. Opaque to
/// producers; not a secret (ADR-115).
pub const ENDPOINT_VARIABLE: &str = "CONSOLE_CROP_ENDPOINT";

/// The environment variable that holds a kernel session's CROP token (spec §9.1): the guard of
/// the endpoint against the user's programs outside the session (ADR-115).
pub const TOKEN_VARIABLE: &str = "CONSOLE_CROP_TOKEN";

/// Length of a token as the environment holds it: 32 random bytes as lower-case hex digits.
pub const TOKEN_HEX_LEN: usize = 64;

/// A table (`console.table`): columns and rows of cells ([`table::Table`]).
pub const KIND_TABLE: &str = "console.table";

/// An image (`console.image`): one asset of an image format ([`image::MEDIA_TYPES`]).
pub const KIND_IMAGE: &str = "console.image";

/// Markdown (`console.markdown`), rendered without raw HTML or remote images (spec §12.2).
pub const KIND_MARKDOWN: &str = "console.markdown";

/// Plain text (`console.text`).
pub const KIND_TEXT: &str = "console.text";

/// The kinds of CROP v1 (spec §9.1).
pub const KINDS: [&str; 4] = [KIND_TABLE, KIND_IMAGE, KIND_MARKDOWN, KIND_TEXT];
