//! The GUI as a client of the daemon (spec §2.2, §6.8, §7).
//!
//! A window is a *projection* of daemon state. This module keeps that projection current: it
//! connects (starting the daemon if it is absent), shows the state of the connection, and
//! after losing the connection reconnects by itself.
//!
//! | Part | What it is |
//! |---|---|
//! | [`reconnect_delay`] | when to try again: at once, then doubling up to a cap |
//! | [`Connector`], [`Link`] | the seam to the IPC client; a scripted fake in tests |
//! | [`ClientConnector`] | the real connector, over `console-client`; rations daemon starts |
//! | [`DaemonConnection`] | the GPUI entity views observe; it runs the connection worker |
//! | [`DaemonStatus`], [`display_line`] | the status and its text; daemon strings are sanitised |
//!
//! # Rules this module keeps
//!
//! * **The GUI owns nothing** (spec §2.2 "Clients own no state that matters", §3.10). Closing a
//!   window drops the worker and with it the connection. No request that stops the daemon or
//!   ends anything in it exists in [`Link`], so no code path here can send one.
//! * **Nothing blocks the main thread.** The worker is a background task; the blocking client
//!   library runs on helper threads; results reach a view as an entity update.
//! * **Nothing polls** (spec §1.5 M-09). The worker is woken by the end of the connection or by
//!   the backoff timer, the view by a change of what it shows. A connected window requests no
//!   frame.
//! * **Daemon strings are data** (spec §12.1): see [`display_line`].
//!
//! Nothing in this module is platform-specific.

mod autostart;
mod backoff;
mod client;
mod connection;
mod link;
mod status;
mod watch;
mod worker;

pub use autostart::{MAX_STARTS, START_GRACE, START_WAIT, START_WINDOW};
pub use backoff::{
    INCOMPATIBLE_RETRY_DELAY, RECONNECT_DELAY_CAP, RECONNECT_DELAY_STEP, STABLE_CONNECTION,
    reconnect_delay,
};
pub use client::{ClientConnector, DaemonStart};
pub use connection::DaemonConnection;
pub use link::{ConnectError, Connected, Connector, DaemonIdentity, Link, LinkFuture};
pub use status::{DETAIL_MAX_COLS, DaemonStatus, ERROR_MAX_COLS, VERSION_MAX_COLS, display_line};
