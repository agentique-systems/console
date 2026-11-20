//! The serving layer's state (spec §6.4 "Sync service", §4.6, §7.4, §7.6), sans I/O: what the
//! hub keeps besides the notebook to serve clients. The requests themselves are served in
//! `crate::hub` (module `serving`), on top of what `crate::seam` describes.
//!
//! * [`SyncService`] (`console_sync`): document snapshots and deltas with resume, live screens
//!   with per-client coalescing, kernel session status. The hub pulls each client's next stream
//!   message while its queue holds less than [`PUMP_BYTES`] and [`PUMP_FRAMES`], so a slow
//!   client never makes the daemon hold more than that plus what the sync service keeps for it.
//! * Input (spec §4.6): one order per kernel session, numbered here ([`InputOrder`]) so a client
//!   gets its event's place at once; one open paste per kernel session
//!   (`console_domain::input::PasteOrder`); and a bound on input on its way to a host
//!   ([`InputGate`]), because a host task's request channel is unbounded.
//! * The size authority of each kernel session's terminal ([`SizeAuthority`], spec §7.6).
//! * What a client's departure leaves to do at the next tick, which queues it behind the work
//!   already queued on the store thread (`crate::notebook::Plan`): the end of its open pastes,
//!   numbered there so that it takes its place after every event numbered before (the paste
//!   keeps refusing other input until then), and the unwatching of the runs it was the last to
//!   watch, unless somebody watches them again by then.
//! * Console's own path completions ([`paths`]): local directories only, one scan per surface.

pub mod paths;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use console_domain::ids::{KernelSessionId, RunId};
use console_domain::input::{InputEvent, PasteOrder};
use console_domain::kernel::TerminalSize;
use console_protocol::host::HOST_INPUT_WINDOW;
use console_sync::{SyncLimits, SyncService};
use tokio::time::Instant;

use crate::hub::ConnId;
use crate::notebook::HostRequest;

/// A client's queue gets stream messages while it holds less than this many bytes *(tunable)*:
/// well below the size at which the connection stops reading requests
/// (`crate::hub::Limits::reply_pause_bytes`), so a client that receives a large snapshot can
/// still send requests.
pub const PUMP_BYTES: usize = 512 * 1024;

/// A client's queue gets stream messages while it holds fewer than this many frames *(tunable)*.
pub const PUMP_FRAMES: usize = 256;

/// The longest a size authority's resize waits for the next one (spec §7.6: debounced 50 ms
/// *(tunable)*).
pub const RESIZE_DEBOUNCE: Duration = Duration::from_millis(50);

/// The most input events of one kernel session on their way to its host *(tunable)*.
pub const MAX_INPUT_EVENTS: usize = 1024;

/// The most bytes of input of one kernel session on their way to its host: the host's own input
/// window (host.md "Flow control"), which is what it can take before it has written any.
pub const MAX_INPUT_BYTES: u64 = HOST_INPUT_WINDOW;

/// Input of one kernel session that the hub handed to its host task and the task has not sent
/// to the host yet (it waits there for the host's input credit). Shared by the hub, which admits
/// events, and the host task, which sends them.
#[derive(Debug, Default)]
pub struct InputGate {
    held: Mutex<(usize, u64)>,
}

impl InputGate {
    /// Admits an event of `bytes` encoded bytes, unless the gate is full.
    #[must_use]
    pub fn enter(self: &Arc<Self>, bytes: u64) -> Option<InputTicket> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let (events, total) = *held;
        if events >= MAX_INPUT_EVENTS || total.saturating_add(bytes) > MAX_INPUT_BYTES {
            return None;
        }
        *held = (events + 1, total + bytes);
        Some(InputTicket { gate: Arc::clone(self), bytes })
    }

    /// Events and bytes held now.
    #[must_use]
    pub fn held(&self) -> (usize, u64) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One admitted event's place in its [`InputGate`]; released when dropped (the event was sent,
/// or dropped with a broken host connection).
#[derive(Debug)]
pub struct InputTicket {
    gate: Arc<InputGate>,
    bytes: u64,
}

impl Drop for InputTicket {
    fn drop(&mut self) {
        let mut held = self.gate.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.0 = held.0.saturating_sub(1);
        held.1 = held.1.saturating_sub(self.bytes);
    }
}

/// The input order of one kernel session (spec §4.6: one monotonic sequence number across all
/// clients). After a (re)connection it continues above what the host applied
/// (host.md "Resume after a daemon restart"); a number the host never got is skipped, never
/// reused.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InputOrder {
    last: u64,
}

impl InputOrder {
    /// The next number.
    pub fn assign(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    /// The host applied everything through `applied`: numbering continues above it.
    pub fn host_applied(&mut self, applied: u64) {
        self.last = self.last.max(applied);
    }
}

/// The size authority of one kernel session's terminal (spec §7.6): the client that most
/// recently claimed it (its pane got focus) or sent keyboard input to the session. Its size is
/// applied once no further change came for [`RESIZE_DEBOUNCE`]; other clients' sizes are kept
/// for when they become the authority.
#[derive(Debug, Default)]
pub struct SizeAuthority {
    authority: Option<ConnId>,
    wanted: HashMap<ConnId, TerminalSize>,
    /// The authority's size and when it is applied.
    due: Option<(TerminalSize, Instant)>,
}

impl SizeAuthority {
    /// `conn` wants `size` (clamped already); with `claim` it becomes the authority, as does
    /// the first client to ask. Returns the size in effect for this client's reply: its own
    /// when it is the authority, otherwise `applied` (or the authority's pending one).
    pub fn request(
        &mut self,
        conn: ConnId,
        size: TerminalSize,
        claim: bool,
        applied: TerminalSize,
        now: Instant,
    ) -> TerminalSize {
        self.wanted.insert(conn, size);
        if claim || self.authority.is_none() {
            self.authority = Some(conn);
        }
        if self.authority == Some(conn) {
            self.schedule(size, applied, now);
            return size;
        }
        self.due.map_or(applied, |(size, _)| size)
    }

    /// `conn` sent keyboard input to the session: it becomes the authority, and its size is
    /// applied when it differs.
    pub fn typed(&mut self, conn: ConnId, applied: TerminalSize, now: Instant) {
        if self.authority == Some(conn) {
            return;
        }
        self.authority = Some(conn);
        if let Some(size) = self.wanted.get(&conn).copied() {
            self.schedule(size, applied, now);
        }
    }

    /// `conn` left: it is no longer asked about, and no longer the authority. The size in
    /// effect stays.
    pub fn left(&mut self, conn: ConnId) {
        self.wanted.remove(&conn);
        if self.authority == Some(conn) {
            self.authority = None;
            self.due = None;
        }
    }

    fn schedule(&mut self, size: TerminalSize, applied: TerminalSize, now: Instant) {
        self.due = (size != applied).then_some((size, now + RESIZE_DEBOUNCE));
    }

    /// When the pending size is applied.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.due.map(|(_, at)| at)
    }

    /// The size to apply now, when its time has come.
    pub fn take_due(&mut self, now: Instant) -> Option<TerminalSize> {
        let (size, at) = self.due?;
        if now < at {
            return None;
        }
        self.due = None;
        Some(size)
    }
}

/// What the serving layer keeps (see the module documentation).
#[derive(Debug)]
pub struct Serving {
    /// Subscriptions and what their clients receive next.
    pub sync: SyncService<ConnId>,
    pub(crate) orders: HashMap<KernelSessionId, InputOrder>,
    pub(crate) pastes: HashMap<KernelSessionId, PasteOrder<ConnId>>,
    /// When an open paste times out (spec §4.6, client.md "Paste": 5 s).
    pub(crate) paste_deadlines: HashMap<KernelSessionId, Instant>,
    pub(crate) sizes: HashMap<KernelSessionId, SizeAuthority>,
    pub(crate) gates: HashMap<KernelSessionId, Arc<InputGate>>,
    /// Open pastes whose client left, ended at the next tick.
    pub(crate) left_pastes: Vec<(KernelSessionId, ConnId)>,
    /// Runs whose last watcher left, unwatched at their hosts at the next tick unless watched
    /// again by then.
    pub(crate) unwatched: Vec<RunId>,
    /// The surfaces whose path scan still runs.
    pub(crate) scans: paths::ScanSlots,
}

impl Default for Serving {
    fn default() -> Self {
        Self::new(SyncLimits::default())
    }
}

impl Serving {
    /// Nothing served yet.
    #[must_use]
    pub fn new(limits: SyncLimits) -> Self {
        Self {
            sync: SyncService::new(limits),
            orders: HashMap::new(),
            pastes: HashMap::new(),
            paste_deadlines: HashMap::new(),
            sizes: HashMap::new(),
            gates: HashMap::new(),
            left_pastes: Vec::new(),
            unwatched: Vec::new(),
            scans: paths::ScanSlots::default(),
        }
    }

    /// The input gate of a kernel session.
    pub fn gate(&mut self, kernel: KernelSessionId) -> Arc<InputGate> {
        Arc::clone(self.gates.entry(kernel).or_default())
    }

    /// An input event of the hub's own (the end of a paste), numbered: to be planned at once,
    /// under the same lock, so that it reaches the host in its number's place.
    pub(crate) fn own_input(
        &mut self,
        kernel: KernelSessionId,
        run: RunId,
        event: InputEvent,
    ) -> (KernelSessionId, HostRequest) {
        let seq = self.orders.entry(kernel).or_default().assign();
        (kernel, HostRequest::Input { run, seq, event, ticket: None })
    }

    /// The earliest time something is due: a resize, the end of a paste, or what a client's
    /// departure left to do (now).
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        let sizes = self.sizes.values().filter_map(SizeAuthority::deadline);
        let left = (!self.left_pastes.is_empty() || !self.unwatched.is_empty()).then(Instant::now);
        sizes.chain(self.paste_deadlines.values().copied()).chain(left).min()
    }

    /// Forgets what is kept for a kernel session that ended.
    pub fn kernel_ended(&mut self, kernel: KernelSessionId) {
        self.orders.remove(&kernel);
        self.pastes.remove(&kernel);
        self.paste_deadlines.remove(&kernel);
        self.sizes.remove(&kernel);
        self.gates.remove(&kernel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(cols: u16, rows: u16) -> TerminalSize {
        TerminalSize::new(cols, rows).unwrap()
    }

    #[test]
    fn the_size_authority_is_the_last_client_that_claimed_it_or_typed() {
        let mut sizes = SizeAuthority::default();
        let start = Instant::now();
        let applied = size(80, 24);
        // The first client to ask is the authority; its size is applied after the debounce.
        assert_eq!(sizes.request(1, size(100, 30), false, applied, start), size(100, 30));
        assert_eq!(sizes.take_due(start), None, "debounced");
        // Another client's size is kept but not applied.
        assert_eq!(sizes.request(2, size(60, 20), false, applied, start), size(100, 30));
        assert_eq!(sizes.take_due(start + RESIZE_DEBOUNCE), Some(size(100, 30)));
        let applied = size(100, 30);
        // Client 2 types: its size applies.
        sizes.typed(2, applied, start);
        assert_eq!(sizes.deadline(), Some(start + RESIZE_DEBOUNCE));
        assert_eq!(sizes.take_due(start + RESIZE_DEBOUNCE), Some(size(60, 20)));
        let applied = size(60, 20);
        // A burst of resizes from the authority: only the last one, 50 ms after it.
        for (i, cols) in [61u16, 62, 63].into_iter().enumerate() {
            let at = start + Duration::from_millis(10 * i as u64);
            sizes.request(2, size(cols, 20), false, applied, at);
        }
        let last = start + Duration::from_millis(20);
        assert_eq!(sizes.take_due(last + RESIZE_DEBOUNCE / 2), None);
        assert_eq!(sizes.take_due(last + RESIZE_DEBOUNCE), Some(size(63, 20)));
        // Claiming with focus makes client 1 the authority again.
        assert_eq!(sizes.request(1, size(100, 30), true, size(63, 20), last), size(100, 30));
        sizes.left(1);
        assert_eq!(sizes.deadline(), None, "an authority that left applies nothing");
        // Its own size again is no change.
        sizes.request(2, size(63, 20), true, size(63, 20), last);
        assert_eq!(sizes.deadline(), None);
    }

    #[test]
    fn the_input_gate_bounds_what_waits_for_a_host() {
        let gate = Arc::new(InputGate::default());
        let tickets: Vec<InputTicket> =
            (0..MAX_INPUT_EVENTS).map(|_| gate.enter(10).expect("room")).collect();
        assert!(gate.enter(10).is_none(), "too many events");
        drop(tickets);
        assert_eq!(gate.held(), (0, 0));
        let big = gate.enter(MAX_INPUT_BYTES).expect("one window");
        assert!(gate.enter(1).is_none(), "too many bytes");
        drop(big);
        assert!(gate.enter(1).is_some());
    }

    #[test]
    fn input_numbers_continue_above_what_the_host_applied() {
        let mut order = InputOrder::default();
        assert_eq!(order.assign(), 1);
        order.host_applied(40);
        assert_eq!(order.assign(), 41);
        order.host_applied(3);
        assert_eq!(order.assign(), 42, "never back");
    }
}
