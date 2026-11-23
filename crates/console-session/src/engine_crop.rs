//! CROP in the session engine (spec §9.1; host protocol 1.3, `docs/protocols/host.md` "Rich
//! output (1.3)"; ADR-115).
//!
//! The session host's CROP endpoint reads and validates what producers submit, then hands each
//! asset part and item to the engine ([`Engine::crop`]), which puts it in the one reliable
//! sequence with the run events and the output:
//!
//! * **Target.** An item goes to the run whose `run_started` went out and whose `run_finished`
//!   has not (spec §9.1 "the kernel session's current run"). While a run is handed to the kernel
//!   but has not started (its start marker still on its way through the pseudoterminal), an item
//!   waits for that start and then follows it; if the run ends without starting, or no run is
//!   handed, the item names no run and the daemon gives it an `Output` cell. So an item never
//!   precedes its run's `run_started` and always precedes its `run_finished`.
//! * **Only valid messages** go out (`TryFrom<&CropMessage>` encodes an invalid item as an error
//!   item and refuses an invalid part).
//! * **Never below 1.3** ([`host::supports_crop`]). While the current connection, or with none
//!   the last one, is below 1.3 (or none was made yet), the endpoint answers "unavailable"
//!   ([`CropGate::Unavailable`]) and nothing enters the sequence. While a CROP message (or a
//!   `kernel_lost`, the other message of 1.3 in the sequence) waits for an acknowledgement, only
//!   a daemon of 1.3 or later is accepted ([`Engine::hello_answered`]).
//! * **Bounded.** The endpoint hands the engine a message only while the unacknowledged
//!   messages leave room for one more frame within the 8 MB budget and no item waits for its
//!   run ([`CropGate::Wait`]); otherwise it stops reading its connections, so producers block.
//!   An item waiting for its run is not counted against the budget that decides whether the
//!   pseudoterminal is read (the run's start marker must still be read), so the budget can be
//!   exceeded by that one item, at most a frame.
//! * **The session's end.** Once the kernel has ended, the endpoint answers "unavailable"; the
//!   host closes it (the token is then worthless, spec §9.1).

use std::collections::VecDeque;

use console_domain::ids::RunId;
use console_domain::item::ItemState;
use console_domain::time::Timestamp;
use console_protocol::ProtocolVersion;
use console_protocol::host::{self, CropItem, CropMessage, HOST_UNACKED_BUDGET, HostEvent};
use console_terminal::VtScreen;

use super::{Engine, HostBody, KernelPhase};

/// Room one CROP message needs in the budget: a frame.
const CROP_ROOM: u64 = host::MIN_WINDOW;

/// Whether the CROP endpoint may hand the engine a submission now ([`Engine::crop_gate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropGate {
    /// Yes.
    Open,
    /// Not yet: the budget is full, or an item waits for its run. The endpoint stops reading.
    Wait,
    /// No: the session's daemon is below host protocol 1.3, or the session has ended. The
    /// endpoint answers the producer "unavailable" and keeps nothing.
    Unavailable,
}

/// What became of a submission ([`Engine::crop`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CropTaken {
    /// An asset part is in the sequence (an invalid one is never sent; its asset stays
    /// incomplete).
    Part,
    /// An item is in the sequence, or waits for its run, in this state as the daemon gets it.
    Item(ItemState),
    /// Nothing was kept ([`CropGate::Unavailable`]).
    Unavailable,
}

/// The engine's CROP state.
#[derive(Debug, Default)]
pub(super) struct CropState {
    /// The current daemon connection, or with none the last one, carries CROP (1.3 or later).
    carried: bool,
    /// The run whose `run_started` went out and whose `run_finished` has not.
    started: Option<RunId>,
    /// Items that wait for the run handed to the kernel to start, in order.
    waiting: VecDeque<CropItem>,
    /// The sequence numbers of the CROP messages not acknowledged yet, in order.
    unacked: VecDeque<u64>,
}

impl<S: VtScreen> Engine<S> {
    /// Whether the CROP endpoint may hand the engine a submission now (module documentation).
    #[must_use]
    pub fn crop_gate(&self) -> CropGate {
        if self.kernel == KernelPhase::Ended || !self.crop.carried {
            return CropGate::Unavailable;
        }
        let room = self.unacked_bytes.saturating_add(CROP_ROOM) <= HOST_UNACKED_BUDGET;
        if room && self.crop.waiting.is_empty() { CropGate::Open } else { CropGate::Wait }
    }

    /// Takes an asset part or an item a producer submitted at `now` (module documentation). An
    /// item's `run` is set here; whatever the caller put there is ignored.
    pub fn crop(&mut self, message: CropMessage, now: Timestamp) -> CropTaken {
        self.now = now;
        if self.crop_gate() == CropGate::Unavailable {
            return CropTaken::Unavailable;
        }
        match message {
            CropMessage::AssetPart(part) => {
                self.push_crop(&CropMessage::AssetPart(part));
                CropTaken::Part
            }
            CropMessage::Item(mut item) => {
                item.run = self.crop.started;
                let state = item.sanitized().state;
                if self.crop.started.is_none() && self.handed.in_progress().is_some() {
                    self.crop.waiting.push_back(item);
                } else {
                    self.push_crop(&CropMessage::Item(item));
                }
                CropTaken::Item(state)
            }
        }
    }

    /// Whether a daemon connection that negotiated `negotiated` may become the current one: not
    /// below 1.3 while a CROP message waits for its acknowledgement or for its run.
    pub(super) fn crop_accepts(&self, negotiated: ProtocolVersion) -> bool {
        host::supports_crop(negotiated)
            || (self.crop.unacked.is_empty() && self.crop.waiting.is_empty())
    }

    /// A daemon connection that negotiated `negotiated` became the current one.
    pub(super) fn crop_connected(&mut self, negotiated: ProtocolVersion) {
        self.crop.carried = host::supports_crop(negotiated);
    }

    /// The daemon acknowledged everything through `through_seq`.
    pub(super) fn crop_acked(&mut self, through_seq: u64) {
        while self.crop.unacked.front().is_some_and(|seq| *seq <= through_seq) {
            self.crop.unacked.pop_front();
        }
    }

    /// Before `event` goes into the sequence: items that waited for a run that ends without
    /// starting (or for a kernel that ends) go first, to an `Output` cell.
    pub(super) fn crop_before_event(&mut self, event: &HostEvent) {
        if matches!(event, HostEvent::RunFinished { .. }) || event.ends_session() {
            self.crop.started = None;
            while let Some(mut item) = self.crop.waiting.pop_front() {
                item.run = None;
                self.push_crop(&CropMessage::Item(item));
            }
        }
    }

    /// After `event` went into the sequence: a started run takes the items that waited for it.
    pub(super) fn crop_after_event(&mut self, event: &HostEvent) {
        if let HostEvent::RunStarted { run, .. } = event {
            self.crop.started = Some(*run);
            while let Some(mut item) = self.crop.waiting.pop_front() {
                item.run = Some(*run);
                self.push_crop(&CropMessage::Item(item));
            }
        }
    }

    /// Whether the current daemon connection, or with none the last one, speaks host 1.3: only
    /// then may a message of 1.3 enter the reliable sequence.
    pub(super) fn crop_carried(&self) -> bool {
        self.crop.carried
    }

    /// Puts a run event that only a daemon of 1.3 reads (`kernel_lost`) in the reliable
    /// sequence. Like a CROP message, while it waits for its acknowledgement only a daemon of
    /// 1.3 or later is accepted.
    pub(super) fn push_only_1_3(&mut self, event: &HostEvent) {
        // Items that waited for a run go first (`crop_before_event`): the event is the last
        // message in.
        self.push_event(event);
        self.crop.unacked.push_back(self.next_seq - 1);
    }

    /// Puts a CROP message in the reliable sequence, as only valid messages go out.
    fn push_crop(&mut self, message: &CropMessage) {
        match HostBody::try_from(message) {
            Ok(body) => {
                self.crop.unacked.push_back(self.next_seq);
                self.push_reliable(body);
            }
            Err(error) => tracing::debug!(%error, "an invalid asset part was not sent"),
        }
    }
}
