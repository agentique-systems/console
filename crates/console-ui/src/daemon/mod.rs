//! The GUI as a client of the daemon (spec §6.1, §6.5, §6.7, §7.1).
//!
//! A window is a *projection* of daemon state. This module keeps that projection current: it
//! connects (starting the daemon if it is absent), follows one daemon-owned toy resource and
//! the window's terminal session, and after losing the connection reconnects by itself and
//! resumes without a gap.
//!
//! | Session part | What it is |
//! |---|---|
//! | [`DaemonTransport`] | the session view's transport: a bounded queue to the worker; the overflow rule |
//! | `terminal.rs` | the worker's state of the session: create or attach, input keys and resend, size, lost |
//! | [`TerminalShown`], [`session_label`] | what the window shows about the session, as text |
//!
//! | Part | What it is |
//! |---|---|
//! | [`apply_toy_event`], [`ToyState`] | the pure reducer: replay, snapshot, duplicates, gaps |
//! | [`reconnect_delay`] | when to try again: at once, then doubling up to a cap |
//! | [`Connector`], [`Link`] | the seam to the IPC client; a scripted fake in tests |
//! | [`ClientConnector`] | the real connector, over `console-client`; rations daemon starts |
//! | [`DaemonConnection`] | the GPUI entity views observe; it runs the connection worker |
//! | [`DaemonStatus`], [`display_line`] | the status and its text; daemon strings are sanitised |
//!
//! # Rules this module keeps
//!
//! * **The GUI owns nothing** (spec §4.5, §6.1). Closing a window drops the worker and with it
//!   the connection. No request that stops the daemon or destroys a resource exists in
//!   [`Link`], so no code path here can send one.
//! * **Nothing blocks the main thread.** The worker is a background task; the blocking client
//!   library runs on helper threads; results reach a view as an entity update.
//! * **Nothing polls** (spec §2.4 M-07). The worker is woken by an event of the connection or
//!   by the backoff timer, the view by a change of what it shows. A connected window with a
//!   quiet resource requests no frame.
//! * **No gap, no duplicate** (spec §6.5 "Reliability"). Every event is applied through
//!   [`apply_toy_event`]; a gap, a closed event stream, a failed request and a lost connection
//!   all lead to the same thing: connect again and subscribe after the last applied event.
//! * **Daemon strings are data** (spec §13.2): see [`display_line`].
//!
//! # Attaching another view to the same connection
//!
//! The worker owns the [`Link`]; nothing else talks to the daemon. A view that needs more of
//! the daemon extends three places, in this order: a request and an event in [`Link`] and
//! [`LinkEvent`], the worker's loop, and the projection the worker publishes, which
//! [`DaemonConnection`] hands to its observers. The terminal session is the example: its
//! requests come from the view through [`DaemonTransport`] and a bounded command queue; the
//! worker waits for "the next event, the next command, or the end of a request under way",
//! without polling; the view's messages go back through one ordered queue, which
//! [`DaemonConnection`] hands to the view (`SessionView::receive`, window answers to
//! `SessionView::receive_window`), and the view's `SessionViewEvent::ResetConnection` comes
//! back to the worker as a reconnect on the backoff schedule.
//!
//! Nothing in this module is platform-specific.

mod autostart;
mod backoff;
mod client;
mod connection;
mod link;
mod status;
mod terminal;
#[cfg(test)]
mod tests;
mod toy;
mod transport;
mod watch;
mod worker;

pub use autostart::{MAX_STARTS, START_GRACE, START_WAIT, START_WINDOW};
pub use backoff::{
    INCOMPATIBLE_RETRY_DELAY, RECONNECT_DELAY_CAP, RECONNECT_DELAY_STEP, STABLE_CONNECTION,
    reconnect_delay,
};
pub use client::{ClientConnector, DaemonStart, default_shell, set_default_shell};
pub use connection::{DaemonConnection, VIEW_QUEUE};
pub use link::{
    ConnectError, Connected, Connector, DaemonIdentity, Link, LinkError, LinkEvent, LinkEvents,
    LinkFuture,
};
pub use status::{
    DETAIL_MAX_COLS, DaemonStatus, ERROR_MAX_COLS, INSIDE_JOB_WARNING, VERSION_MAX_COLS,
    display_line, toy_label,
};
pub use terminal::{
    ACCESS_DENIED_NOTICE, INITIAL_SIZE, INPUT_CHUNK, MAX_PENDING_INPUT_BYTES, MAX_PENDING_INPUTS,
    SessionPhase, TerminalShown, input_modes, session_label,
};
pub use toy::{Applied, ToyEvent, ToyState, apply_toy_event};
pub use transport::{
    COMMAND_QUEUE, DaemonTransport, INPUT_SLOTS, PENDING_ACTIONS, QUEUED_INPUT_BYTES,
};
pub use worker::TOY_TICK_INTERVAL_MS;
