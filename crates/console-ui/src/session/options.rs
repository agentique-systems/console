//! Options and counters of a [`SessionView`](super::SessionView).

use std::sync::Arc;

use console_domain::{ExecEnv, Timestamp};
use console_render::document::ViewLimits;
use gpui::{Font, Pixels, px};

use crate::blocks::BlockTheme;
use crate::terminal::TerminalTheme;

/// How a [`SessionView`](super::SessionView) looks and behaves. Settings are a later
/// milestone: the owner passes the values.
#[derive(Debug, Clone)]
pub struct SessionViewOptions {
    /// The terminal font. `None` takes
    /// [`default_terminal_font`](crate::terminal::default_terminal_font) (spec §7.2 "Fonts").
    pub font: Option<Font>,
    /// Font size in logical pixels.
    pub font_size: Pixels,
    /// Colours of the terminal regions.
    pub terminal_theme: Arc<TerminalTheme>,
    /// Colours of the block chrome.
    pub block_theme: BlockTheme,
    /// Where the session runs (spec §3.4). Anything but the host is shown as a tag on every
    /// command header (spec §4.2).
    pub exec_env: ExecEnv,
    /// Bounds of the document model (spec §5.6 "Budgets").
    pub limits: ViewLimits,
    /// Whether the cursor blinks while the terminal has the keyboard focus. It never blinks
    /// without the focus or with reduced motion (spec §7.5), and a cursor that does not blink
    /// asks for no frame (spec §2.4 M-07).
    pub cursor_blink: bool,
    /// The wall-clock time at which the view is created, for the running time of an active
    /// command. `None` reads the system clock once; after that the view advances it with the
    /// executor's monotonic clock, so tests on simulated time are deterministic.
    pub wall_clock: Option<Timestamp>,
}

impl Default for SessionViewOptions {
    /// The platform's terminal font at 13 px, the dark themes, a host session, the model's
    /// default limits, a blinking cursor, and the system clock.
    fn default() -> Self {
        Self {
            font: None,
            font_size: px(13.),
            terminal_theme: Arc::new(TerminalTheme::dark()),
            block_theme: BlockTheme::dark(),
            exec_env: ExecEnv::Host,
            limits: ViewLimits::default(),
            cursor_blink: true,
            wall_clock: None,
        }
    }
}

/// Counters of a [`SessionView`](super::SessionView), for tests and measurements (spec §2.4
/// M-04, M-07, M-08; §14.3 Spike B).
///
/// The `last_*` fields describe the most recent frame; the others count since the view was
/// created. Nothing here is proportional to the document: a frame at 100,000 blocks reports
/// the same `last_*` values as the same viewport at 1,000 blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SessionViewStats {
    /// Frames built: calls of the document model's `frame`, one per draw of a visible,
    /// settled pane.
    pub frames: u64,
    /// Draws of the view, including those of a hidden pane or of a size that has not
    /// settled, which build no frame.
    pub draws: u64,
    /// Requests handed to the transport, of every kind.
    pub requests_sent: u64,
    /// The [`Resize`](super::SessionRequest::Resize) requests among them.
    pub resizes_sent: u64,
    /// Bytes of input among them.
    pub input_bytes: u64,
    /// Times a paste was dropped because sanitisation left nothing of it.
    pub bells: u64,
    /// Rows the grid painter painted in the last frame: the rows inside the pane.
    pub last_rows_painted: u64,
    /// Blocks the last frame's plan listed (the viewport plus the overdraw).
    pub last_blocks_planned: u64,
    /// Block headers, error blocks and notices built and laid out in the last frame.
    pub last_chrome_built: u64,
    /// Rows converted to grid rows in the last frame; zero when every snapshot was reused.
    pub last_rows_converted: u64,
    /// Block-table entries of the document model looked at during the last frame.
    pub last_model_block_visits: u64,
    /// Height-index nodes of the document model looked at during the last frame.
    pub last_index_node_visits: u64,
    /// Rows converted to grid rows since the view was created.
    pub rows_converted: u64,
    /// Block-table entries of the document model looked at during frames since the view was
    /// created.
    pub model_block_visits: u64,
    /// Height-index nodes of the document model looked at during frames since the view was
    /// created.
    pub index_node_visits: u64,
    /// Grid snapshots built since the view was created.
    pub snapshots_built: u64,
    /// Frames of a terminal region that reused its snapshot unchanged.
    pub snapshots_reused: u64,
    /// Header and error-block contents derived from block metadata.
    pub contents_built: u64,
    /// Frames of a header or error block that reused its content (closed blocks only).
    pub contents_reused: u64,
    /// Bytes the view's own caches hold: grid snapshots and block contents of the blocks in
    /// the last frame's plan. The document model reports its own memory
    /// (`DocumentView::memory`).
    pub cache_bytes: usize,
    /// Timers armed for the document model's `next_wakeup`.
    pub wakeups_armed: u64,
}
