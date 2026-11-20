//! VT state adapter (spec §12: `console-terminal`).
//!
//! Hides the selected VT library (ADR-103) behind Console's own types so it can be
//! replaced. UI crates never see VT-library internals (spec §12).
//!
//! The crate has five parts, all sans-I/O:
//!
//! * [`MarkerScanner`] splits a PTY byte stream into plain VT bytes and markers (OSC 133,
//!   OSC 7, the Console-private OSC 7711, APC) at their exact byte positions (spec §5.3, §5.4).
//! * [`Emulator`] is the adapter a session host uses (spec v2.0 §5.2, §5.3, §7.4, §12.2): run
//!   output as logical lines, clear markers, live-screen updates with changed rows, replies
//!   filtered by the query policy of spec §12.2 (the table is in `replies.rs`). It works over any
//!   [`VtScreen`].
//! * [`VtScreen`] is the seam to the emulator library, libghostty-vt through Console's own
//!   binding ([`GhosttyScreen`]; the library is built by `cargo xtask vt`). [`DefaultScreen`]
//!   names it.
//! * [`input`] is the key encoder: key, text, mouse, focus, and paste events into the bytes a
//!   program reads, with the emulator's current [`Modes`] (spec §5.5, ADR-105).
//! * [`graphics`] is the policy for kitty graphics commands the scanner takes out (spec §9.4,
//!   §12.2): file-based media rejected, the rest discarded while rendering is off.
//!
//! A session wires them together like this (the block controller of spec §5.3 decides which
//! screen is active; that logic lives in `console-blocks`):
//!
//! ```
//! use console_terminal::{Chunk, DefaultScreen, MarkerScanner, ScreenOptions, VtScreen};
//!
//! let mut scanner = MarkerScanner::default();
//! let mut screen = DefaultScreen::new(80, 24, ScreenOptions::default())?;
//! let mut markers = Vec::new();
//! for chunk in scanner.feed(b"\x1b]133;C\x07hello\r\n\x1b[6n") {
//!     match chunk {
//!         // Short input: `feed_all`. A daemon uses the loop shown at `VtScreen::feed`.
//!         Chunk::Vt(bytes) => screen.feed_all(bytes),
//!         Chunk::Marker(marker) => markers.push(marker),
//!     }
//! }
//! assert_eq!(markers.len(), 1);
//! assert_eq!(screen.row(0).text, "hello");
//! assert_eq!(screen.take_replies(), b"\x1b[2;1R"); // written back to the PTY by the caller
//! # Ok::<(), console_terminal::ScreenError>(())
//! ```

// Only the libghostty-vt binding uses `unsafe` (FFI); everything else stays safe code.
#![deny(unsafe_code)]

mod emulator;
#[allow(unsafe_code, reason = "FFI binding to the libghostty-vt C ABI")]
mod ghostty;
pub mod graphics;
pub mod input;
mod parse;
mod replies;
mod scanner;
mod screen;

#[cfg(test)]
mod conformance;

pub use crate::emulator::{
    Emulator, MAX_LINE_BYTES, MAX_OSC_BYTES, OutputEvent, OutputLine, ScreenUpdate,
};
pub use crate::ghostty::{GhosttyScreen, LibraryMemory};
pub use crate::parse::ParserDialect;
pub use crate::scanner::{
    CONSOLE_OSC, Chunk, Feed, Marker, MarkerScanner, MarkerSource, Osc133Kind, SCAN_OVERHEAD,
    ScanLimits, Tail,
};
pub use crate::screen::{
    Attrs, Color, CursorShape, CursorState, FEED_PIECE, MAX_COLS, MAX_PENDING_BYTES,
    MAX_PENDING_ROWS, MAX_ROWS, MIN_COLS, MIN_ROWS, Modes, MouseEncoding, MouseTracking, Row,
    ScreenError, ScreenOptions, Scrolled, Style, StyleRun, VtScreen,
};

/// The VT backend Console builds on (ADR-103).
pub type DefaultScreen = GhosttyScreen;

/// The emulator adapter over [`DefaultScreen`] (spec §5.7).
pub type DefaultEmulator = Emulator<DefaultScreen>;
