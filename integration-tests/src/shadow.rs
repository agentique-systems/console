//! A client's copy of one toy resource, and the checks that make it trustworthy
//! (spec §6.5 "Reliability", §14.1 "Multiplexer").
//!
//! "Streams carry per-document sequence numbers. A reconnecting client sends its last sequence
//! number and receives the deltas since then, or a windowed snapshot if the delta log has been
//! pruned." A [`ToyShadow`] is what a client keeps across connections: the last sequence
//! number it applied and the counter's value at that point. It refuses every stream that would
//! leave it wrong: a gap, a duplicate, an event that does not follow from the previous value,
//! and a subscription answer that does not match what was asked.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use console_client::{Client, ClientError, ClientEvent, DisconnectReason};
use console_domain::ResourceId;
use console_protocol::pb;
use pb::server_frame::Body as Reply;

/// A stream the shadow cannot apply without becoming wrong.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ShadowError {
    /// An event was skipped: the stream has a gap.
    #[error("gap: expected seq {expected}, got {got}")]
    Gap {
        /// The sequence number that had to come next.
        expected: u64,
        /// The sequence number that came.
        got: u64,
    },
    /// An event at or before the last applied one arrived again.
    #[error("duplicate: seq {got} arrived after seq {applied} was applied")]
    Duplicate {
        /// The last applied sequence number.
        applied: u64,
        /// The sequence number that came.
        got: u64,
    },
    /// The event's value is not the previous value plus one (a toy counter advances by one
    /// per event).
    #[error("seq {seq} carries value {got}, but the counter was {previous} before it")]
    Value {
        /// The event's sequence number.
        seq: u64,
        /// The shadow's value before the event.
        previous: u64,
        /// The value the event carries.
        got: u64,
    },
    /// A replay was announced from another position than the one the shadow asked for.
    #[error("asked to resume after seq {asked}, but the daemon replays after seq {resume_seq}")]
    Resume {
        /// The `last_seq` that was sent.
        asked: u64,
        /// The `resume_seq` in the answer.
        resume_seq: u64,
    },
    /// The connection ended while events were still expected.
    #[error("the connection ended ({0:?}) at seq {1}")]
    Disconnected(DisconnectReason, u64),
    /// No event arrived in time.
    #[error("no event within {0:?}; the shadow is at seq {1}")]
    Timeout(Duration, u64),
    /// Something other than a toy event arrived on the stream.
    #[error("unexpected stream frame: {0}")]
    Unexpected(String),
}

/// What [`ToyShadow::subscribe`] can fail with.
#[derive(Debug, thiserror::Error)]
pub enum SubscribeError {
    /// The request failed.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The answer does not match the request.
    #[error(transparent)]
    Shadow(#[from] ShadowError),
}

/// A client's copy of one toy counter. See the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToyShadow {
    toy: ResourceId,
    seq: u64,
    value: u64,
    applied: u64,
    snapshots: u32,
}

impl ToyShadow {
    /// A shadow that has applied nothing yet: sequence number 0, value 0.
    #[must_use]
    pub fn new(toy: ResourceId) -> ToyShadow {
        Self::at(toy, 0, 0)
    }

    /// A shadow that continues from a known position, for example one that another process
    /// reported.
    #[must_use]
    pub fn at(toy: ResourceId, seq: u64, value: u64) -> ToyShadow {
        ToyShadow { toy, seq, value, applied: 0, snapshots: 0 }
    }

    /// The resource this shadow follows.
    #[must_use]
    pub fn toy(&self) -> ResourceId {
        self.toy
    }

    /// The last applied sequence number: what the next subscription sends as `last_seq`.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The counter's value at [`ToyShadow::seq`].
    #[must_use]
    pub fn value(&self) -> u64 {
        self.value
    }

    /// How many events this shadow has applied (snapshots not counted).
    #[must_use]
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// How many snapshots replaced this shadow's state.
    #[must_use]
    pub fn snapshots(&self) -> u32 {
        self.snapshots
    }

    /// Applies the daemon's answer to a subscription that sent `asked` as `last_seq`.
    ///
    /// A snapshot replaces the state. A replay must continue exactly where the shadow is.
    pub fn subscribed(
        &mut self,
        asked: u64,
        response: &pb::ToySubscribeResponse,
    ) -> Result<(), ShadowError> {
        if response.snapshot {
            self.seq = response.resume_seq;
            self.value = response.snapshot_value;
            self.snapshots += 1;
            return Ok(());
        }
        if response.resume_seq != asked || asked != self.seq {
            return Err(ShadowError::Resume { asked, resume_seq: response.resume_seq });
        }
        Ok(())
    }

    /// Subscribes `client` with this shadow's position and applies the answer. Ask for
    /// `client.events()` first: the events that follow are delivered there.
    pub fn subscribe(
        &mut self,
        client: &Client,
    ) -> Result<pb::ToySubscribeResponse, SubscribeError> {
        let asked = self.seq;
        let response = client.toy_subscribe(self.toy, asked)?;
        self.subscribed(asked, &response)?;
        Ok(response)
    }

    /// Applies one toy event. Events of other resources are ignored (`Ok(false)`).
    pub fn apply_event(&mut self, event: &pb::ToyEvent) -> Result<bool, ShadowError> {
        if event.resource_id != self.toy.to_bytes() {
            return Ok(false);
        }
        let expected = self.seq.saturating_add(1);
        if event.seq <= self.seq {
            return Err(ShadowError::Duplicate { applied: self.seq, got: event.seq });
        }
        if event.seq != expected {
            return Err(ShadowError::Gap { expected, got: event.seq });
        }
        if event.value != self.value.wrapping_add(1) {
            return Err(ShadowError::Value {
                seq: event.seq,
                previous: self.value,
                got: event.value,
            });
        }
        self.seq = event.seq;
        self.value = event.value;
        self.applied += 1;
        Ok(true)
    }

    /// Applies one item of a client's event stream. `Ok(true)` when it advanced the shadow.
    pub fn apply(&mut self, event: &ClientEvent) -> Result<bool, ShadowError> {
        match event {
            ClientEvent::Stream(body) => match &**body {
                Reply::ToyEvent(event) => self.apply_event(event),
                other => Err(ShadowError::Unexpected(format!("{other:?}"))),
            },
            ClientEvent::Disconnected(reason) => {
                Err(ShadowError::Disconnected(reason.clone(), self.seq))
            }
        }
    }

    /// Applies events until the shadow has reached `seq`, waiting at most `timeout` for each
    /// event.
    pub fn pump_until(
        &mut self,
        events: &Receiver<ClientEvent>,
        seq: u64,
        timeout: Duration,
    ) -> Result<(), ShadowError> {
        while self.seq < seq {
            self.pump_one(events, timeout)?;
        }
        Ok(())
    }

    /// Waits up to `timeout` for the next item of the stream and applies it.
    pub fn pump_one(
        &mut self,
        events: &Receiver<ClientEvent>,
        timeout: Duration,
    ) -> Result<bool, ShadowError> {
        match events.recv_timeout(timeout) {
            Ok(event) => self.apply(&event),
            Err(RecvTimeoutError::Timeout) => Err(ShadowError::Timeout(timeout, self.seq)),
            // The receiver fell too far behind and was closed by the client library.
            Err(RecvTimeoutError::Disconnected) => {
                Err(ShadowError::Disconnected(DisconnectReason::Local, self.seq))
            }
        }
    }

    /// Applies whatever arrives within `quiet`, and returns once nothing has arrived for that
    /// long. For checks of the form "and nothing else was sent".
    pub fn drain(
        &mut self,
        events: &Receiver<ClientEvent>,
        quiet: Duration,
    ) -> Result<u64, ShadowError> {
        let mut applied = 0;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match self.pump_one(events, quiet) {
                Ok(true) => applied += 1,
                Ok(false) => {}
                Err(ShadowError::Timeout(..)) => return Ok(applied),
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(ShadowError::Timeout(quiet, self.seq));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(toy: ResourceId, seq: u64, value: u64) -> pb::ToyEvent {
        pb::ToyEvent { resource_id: toy.to_bytes().to_vec(), seq, value }
    }

    fn replay(resume_seq: u64) -> pb::ToySubscribeResponse {
        pb::ToySubscribeResponse { snapshot: false, resume_seq, snapshot_value: 0 }
    }

    #[test]
    fn contiguous_events_are_applied() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::new(toy);
        for seq in 1..=5 {
            assert_eq!(shadow.apply_event(&event(toy, seq, seq)), Ok(true));
        }
        assert_eq!((shadow.seq(), shadow.value(), shadow.applied()), (5, 5, 5));
    }

    #[test]
    fn a_gap_is_refused_and_changes_nothing() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::at(toy, 3, 3);
        let before = shadow.clone();
        assert_eq!(
            shadow.apply_event(&event(toy, 5, 5)),
            Err(ShadowError::Gap { expected: 4, got: 5 })
        );
        assert_eq!(shadow, before);
    }

    #[test]
    fn a_duplicate_is_refused_and_changes_nothing() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::at(toy, 3, 3);
        let before = shadow.clone();
        for seq in [3, 2, 0] {
            assert_eq!(
                shadow.apply_event(&event(toy, seq, seq)),
                Err(ShadowError::Duplicate { applied: 3, got: seq })
            );
        }
        assert_eq!(shadow, before);
    }

    #[test]
    fn a_value_that_does_not_follow_is_refused() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::at(toy, 3, 30);
        assert_eq!(
            shadow.apply_event(&event(toy, 4, 4)),
            Err(ShadowError::Value { seq: 4, previous: 30, got: 4 })
        );
        assert_eq!(shadow.apply_event(&event(toy, 4, 31)), Ok(true));
    }

    #[test]
    fn events_of_other_resources_are_ignored() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::new(toy);
        assert_eq!(shadow.apply_event(&event(ResourceId::new(), 9, 9)), Ok(false));
        assert_eq!(shadow.seq(), 0);
    }

    #[test]
    fn a_snapshot_replaces_the_state_and_the_stream_continues_after_it() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::at(toy, 3, 3);
        let snapshot =
            pb::ToySubscribeResponse { snapshot: true, resume_seq: 2000, snapshot_value: 2000 };
        assert_eq!(shadow.subscribed(3, &snapshot), Ok(()));
        assert_eq!((shadow.seq(), shadow.value(), shadow.snapshots()), (2000, 2000, 1));
        assert_eq!(shadow.apply_event(&event(toy, 2001, 2001)), Ok(true));
        assert_eq!(
            shadow.apply_event(&event(toy, 4, 4)),
            Err(ShadowError::Duplicate { applied: 2001, got: 4 })
        );
    }

    #[test]
    fn a_replay_from_another_position_is_refused() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::at(toy, 7, 7);
        assert_eq!(shadow.subscribed(7, &replay(7)), Ok(()));
        assert_eq!(
            shadow.subscribed(7, &replay(9)),
            Err(ShadowError::Resume { asked: 7, resume_seq: 9 })
        );
        // Asking with another position than the shadow's own is a caller error, also refused.
        assert_eq!(
            shadow.subscribed(5, &replay(5)),
            Err(ShadowError::Resume { asked: 5, resume_seq: 5 })
        );
    }

    #[test]
    fn the_end_of_the_connection_and_silence_are_errors_while_pumping() {
        let toy = ResourceId::new();
        let mut shadow = ToyShadow::new(toy);
        let (sender, receiver) = std::sync::mpsc::channel();
        let stream = |seq| ClientEvent::Stream(Box::new(Reply::ToyEvent(event(toy, seq, seq))));
        sender.send(stream(1)).unwrap();
        sender.send(stream(2)).unwrap();
        assert_eq!(shadow.pump_until(&receiver, 2, Duration::from_secs(5)), Ok(()));
        assert_eq!(
            shadow.pump_until(&receiver, 3, Duration::from_millis(20)),
            Err(ShadowError::Timeout(Duration::from_millis(20), 2))
        );
        sender.send(ClientEvent::Disconnected(DisconnectReason::Remote)).unwrap();
        assert_eq!(
            shadow.pump_until(&receiver, 3, Duration::from_secs(5)),
            Err(ShadowError::Disconnected(DisconnectReason::Remote, 2))
        );
        sender.send(stream(3)).unwrap();
        sender.send(stream(4)).unwrap();
        assert_eq!(shadow.drain(&receiver, Duration::from_millis(20)), Ok(2));
    }
}
