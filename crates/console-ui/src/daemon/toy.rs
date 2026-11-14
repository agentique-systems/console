//! The toy resource as the GUI sees it: a pure reducer over the daemon's answers and events
//! (spec §6.5 "Reliability").
//!
//! "Streams carry per-document sequence numbers. A reconnecting client sends its last sequence
//! number and receives the deltas since then, or a windowed snapshot if the delta log has been
//! pruned." The toy counter has exactly that shape, so the code that keeps the GUI's copy of it
//! is the code that will keep documents: apply what continues the sequence, ignore what was
//! applied already, and stop at a gap instead of showing a state the daemon never had.
//!
//! This module has no I/O, no clock and no GPUI.

use console_domain::ResourceId;

/// The GUI's copy of one toy resource: a projection of daemon state (spec §7.1). The resource
/// itself belongs to the daemon and outlives every window (spec §4.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToyState {
    /// The resource this is a copy of.
    pub resource: ResourceId,
    /// The counter's value after the event numbered [`seq`](Self::seq).
    pub value: u64,
    /// The sequence number of the last event that was applied; 0 before the first one. It is
    /// what a subscription is resumed with.
    pub seq: u64,
}

impl ToyState {
    /// The copy of a resource of which nothing is known yet: a subscription with sequence
    /// number 0 asks for everything.
    #[must_use]
    pub fn unknown(resource: ResourceId) -> Self {
        Self { resource, value: 0, seq: 0 }
    }
}

/// What the daemon says about a toy resource (spec §6.5 "Reliability").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToyEvent {
    /// The answer to a subscription when the daemon's log still reaches back: the events after
    /// `resume_seq` follow as [`ToyEvent::Changed`], then the live ones.
    Replay {
        /// The sequence number the stream continues after: the one the subscription named.
        resume_seq: u64,
    },
    /// The answer to a subscription when the log no longer reaches back: the state is replaced
    /// by `value` at `resume_seq`, and the events after `resume_seq` follow.
    Snapshot {
        /// The sequence number the stream continues after.
        resume_seq: u64,
        /// The counter's value at `resume_seq`.
        value: u64,
    },
    /// One change of the counter, replayed or live. Sequence numbers start at 1 and have no
    /// gaps.
    Changed {
        /// The sequence number of this change.
        seq: u64,
        /// The counter's value after it.
        value: u64,
    },
}

/// What [`apply_toy_event`] did with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The event continued the sequence and is now part of the state.
    Ok,
    /// The event was applied before; the state is unchanged. Harmless: a replay may overlap
    /// with what a client already has.
    Duplicate,
    /// Events between the state and this one are missing; the state is unchanged. The owner
    /// must subscribe again with [`ToyState::seq`] (spec §6.5): it gets the missing events or
    /// a snapshot.
    Gap,
}

/// Applies one answer or event of the daemon to the GUI's copy of a toy resource (spec §6.5
/// "Reliability").
///
/// * [`ToyEvent::Changed`] is applied only when it is the next one in sequence. An older one
///   is a [`Applied::Duplicate`], a later one a [`Applied::Gap`]; neither changes the state.
/// * [`ToyEvent::Snapshot`] always replaces the state: the daemon decided that nothing the
///   client holds can be continued, also when the client's sequence number is ahead of the
///   daemon's (a number remembered from another daemon run).
/// * [`ToyEvent::Replay`] changes nothing: it announces the events that follow. One that
///   resumes after a later sequence number than the state has would skip events
///   ([`Applied::Gap`]); one that resumes earlier only repeats events, which are then ignored
///   one by one ([`Applied::Duplicate`]).
pub fn apply_toy_event(state: &mut ToyState, event: &ToyEvent) -> Applied {
    match *event {
        ToyEvent::Snapshot { resume_seq, value } => {
            state.seq = resume_seq;
            state.value = value;
            Applied::Ok
        }
        ToyEvent::Replay { resume_seq } => match resume_seq.cmp(&state.seq) {
            std::cmp::Ordering::Equal => Applied::Ok,
            std::cmp::Ordering::Less => Applied::Duplicate,
            std::cmp::Ordering::Greater => Applied::Gap,
        },
        ToyEvent::Changed { seq, value } => {
            if seq <= state.seq {
                Applied::Duplicate
            } else if state.seq.checked_add(1) == Some(seq) {
                state.seq = seq;
                state.value = value;
                Applied::Ok
            } else {
                Applied::Gap
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use proptest::prelude::*;

    use super::*;

    fn state(seq: u64, value: u64) -> ToyState {
        ToyState { resource: resource(), value, seq }
    }

    /// One fixed id: the reducer never looks at it.
    fn resource() -> ResourceId {
        let mut bytes = [0u8; 16];
        bytes[6] = 0x70; // UUID version 7
        bytes[8] = 0x80; // RFC 4122 variant
        ResourceId::from_bytes(&bytes).expect("a well-formed UUIDv7")
    }

    #[test]
    fn nothing_is_known_about_a_new_resource() {
        assert_eq!(ToyState::unknown(resource()), state(0, 0));
    }

    #[test]
    fn events_in_sequence_are_applied() {
        let mut toy = state(0, 0);
        for (seq, value) in [(1, 10), (2, 20), (3, 15)] {
            assert_eq!(apply_toy_event(&mut toy, &ToyEvent::Changed { seq, value }), Applied::Ok);
            assert_eq!(toy, state(seq, value));
        }
    }

    #[test]
    fn a_replay_continues_where_the_state_is() {
        let mut toy = state(7, 70);
        assert_eq!(apply_toy_event(&mut toy, &ToyEvent::Replay { resume_seq: 7 }), Applied::Ok);
        assert_eq!(toy, state(7, 70), "a replay answer changes nothing by itself");
        assert_eq!(
            apply_toy_event(&mut toy, &ToyEvent::Changed { seq: 8, value: 80 }),
            Applied::Ok
        );
        assert_eq!(toy, state(8, 80));
    }

    #[test]
    fn a_snapshot_replaces_the_state() {
        let mut toy = state(7, 70);
        let snapshot = ToyEvent::Snapshot { resume_seq: 500, value: 4242 };
        assert_eq!(apply_toy_event(&mut toy, &snapshot), Applied::Ok);
        assert_eq!(toy, state(500, 4242));
        // The stream continues after the snapshot.
        assert_eq!(
            apply_toy_event(&mut toy, &ToyEvent::Changed { seq: 501, value: 1 }),
            Applied::Ok
        );

        // A snapshot from a daemon that is behind the client (another daemon run) wins too.
        let mut ahead = state(900, 9);
        let snapshot = ToyEvent::Snapshot { resume_seq: 3, value: 33 };
        assert_eq!(apply_toy_event(&mut ahead, &snapshot), Applied::Ok);
        assert_eq!(ahead, state(3, 33));
    }

    #[test]
    fn duplicates_are_ignored() {
        let mut toy = state(5, 50);
        for seq in [0, 1, 4, 5] {
            let old = ToyEvent::Changed { seq, value: 999 };
            assert_eq!(apply_toy_event(&mut toy, &old), Applied::Duplicate, "seq {seq}");
            assert_eq!(toy, state(5, 50), "seq {seq}");
        }
        // A replay that starts earlier than needed only repeats events.
        assert_eq!(
            apply_toy_event(&mut toy, &ToyEvent::Replay { resume_seq: 2 }),
            Applied::Duplicate
        );
        assert_eq!(toy, state(5, 50));
    }

    #[test]
    fn gaps_are_detected_and_change_nothing() {
        let mut toy = state(5, 50);
        for seq in [7, 8, 1000, u64::MAX] {
            let late = ToyEvent::Changed { seq, value: 999 };
            assert_eq!(apply_toy_event(&mut toy, &late), Applied::Gap, "seq {seq}");
            assert_eq!(toy, state(5, 50), "seq {seq}");
        }
        assert_eq!(apply_toy_event(&mut toy, &ToyEvent::Replay { resume_seq: 6 }), Applied::Gap);
        assert_eq!(toy, state(5, 50));
    }

    #[test]
    fn the_last_sequence_number_cannot_overflow() {
        let mut toy = state(u64::MAX, 1);
        let event = ToyEvent::Changed { seq: u64::MAX, value: 2 };
        assert_eq!(apply_toy_event(&mut toy, &event), Applied::Duplicate);
        let mut toy = state(u64::MAX - 1, 1);
        assert_eq!(apply_toy_event(&mut toy, &event), Applied::Ok);
        assert_eq!(toy, state(u64::MAX, 2));
    }

    // --- the property: any interleaving of disconnects and resubscribes ------------------------

    /// The daemon's side of one toy resource, as `consoled` keeps it: the current state and the
    /// newest events up to a capacity, plus (for checking only) every value there ever was.
    struct ModelResource {
        capacity: usize,
        retained: VecDeque<(u64, u64)>,
        last_seq: u64,
        value: u64,
        /// `history[seq]` is the value at `seq`; index 0 is the value before any event.
        history: Vec<u64>,
    }

    impl ModelResource {
        fn new(capacity: usize) -> Self {
            Self { capacity, retained: VecDeque::new(), last_seq: 0, value: 0, history: vec![0] }
        }

        fn bump(&mut self, value: u64) -> (u64, u64) {
            self.last_seq += 1;
            self.value = value;
            self.history.push(value);
            self.retained.push_back((self.last_seq, value));
            while self.retained.len() > self.capacity {
                self.retained.pop_front();
            }
            (self.last_seq, value)
        }

        /// The answer to a subscription, and the events that are replayed after it.
        fn subscribe(&self, last_seq: u64) -> (ToyEvent, Vec<(u64, u64)>) {
            let snapshot = ToyEvent::Snapshot { resume_seq: self.last_seq, value: self.value };
            if last_seq == self.last_seq {
                return (ToyEvent::Replay { resume_seq: last_seq }, Vec::new());
            }
            if last_seq > self.last_seq {
                return (snapshot, Vec::new());
            }
            match self.retained.front() {
                Some(&(first, _)) if first <= last_seq + 1 => {
                    let replay =
                        self.retained.iter().copied().filter(|&(seq, _)| seq > last_seq).collect();
                    (ToyEvent::Replay { resume_seq: last_seq }, replay)
                }
                _ => (snapshot, Vec::new()),
            }
        }

        fn value_at(&self, seq: u64) -> u64 {
            self.history[usize::try_from(seq).expect("test sequences are small")]
        }
    }

    /// One step of a run.
    #[derive(Debug, Clone)]
    enum Step {
        /// The counter changes; a subscribed client is sent the event.
        Bump(u64),
        /// The client reads up to this many of the events it was sent.
        Deliver(usize),
        /// The connection is lost: events that were sent and not read are gone.
        Disconnect,
        /// The client subscribes (again) with the last sequence number it applied.
        Subscribe,
        /// An event the client read earlier arrives once more.
        Repeat,
        /// The transport loses the oldest event that is on its way, without a disconnect. The
        /// daemon never does that; the reducer must notice.
        Lose,
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            6 => any::<u64>().prop_map(Step::Bump),
            6 => (1usize..5).prop_map(Step::Deliver),
            2 => Just(Step::Disconnect),
            3 => Just(Step::Subscribe),
            1 => Just(Step::Repeat),
            1 => Just(Step::Lose),
        ]
    }

    /// The client: its state, what is on the way to it, and what it has applied.
    struct ModelClient {
        toy: ToyState,
        subscribed: bool,
        in_flight: VecDeque<(u64, u64)>,
        /// The last event that was applied, for `Step::Repeat`.
        last_read: Option<(u64, u64)>,
        /// Sequence numbers of the changes that were applied one by one, in order.
        applied: Vec<u64>,
        /// How many events snapshots stood for: the distance each snapshot moved the state.
        jumped: u64,
    }

    impl ModelClient {
        /// Subscribes as the connection worker does, and checks the answer.
        fn subscribe(&mut self, daemon: &ModelResource) {
            let (answer, replay) = daemon.subscribe(self.toy.seq);
            self.in_flight.clear();
            self.in_flight.extend(replay);
            self.subscribed = true;
            let before = self.toy.seq;
            assert_eq!(
                apply_toy_event(&mut self.toy, &answer),
                Applied::Ok,
                "the daemon answers for exactly the sequence number it was given"
            );
            match answer {
                // One daemon run: a snapshot never moves the state backwards.
                ToyEvent::Snapshot { .. } => self.jumped += self.toy.seq - before,
                _ => assert_eq!(self.toy.seq, before, "a replay answer changes nothing"),
            }
        }

        /// Reads one event. Returns false when the reducer found a gap; the caller then
        /// subscribes again, as the worker does.
        fn read(&mut self, daemon: &ModelResource) -> bool {
            let Some((seq, value)) = self.in_flight.pop_front() else { return true };
            let before = self.toy;
            match apply_toy_event(&mut self.toy, &ToyEvent::Changed { seq, value }) {
                Applied::Ok => {
                    assert_eq!(seq, before.seq + 1, "an applied event is the next in sequence");
                    self.applied.push(seq);
                    self.last_read = Some((seq, value));
                }
                Applied::Duplicate => assert_eq!(self.toy, before),
                Applied::Gap => {
                    assert_eq!(self.toy, before, "a gap changes nothing");
                    return false;
                }
            }
            assert_eq!(self.toy.value, daemon.value_at(self.toy.seq));
            true
        }
    }

    proptest! {
        /// Required test 1: for any interleaving of changes, disconnects and resubscribes the
        /// client's state is one the resource really had, no event is applied twice, none is
        /// skipped without a snapshot, and after a final subscription it equals the resource.
        #[test]
        fn the_state_follows_the_resource_through_disconnects(
            capacity in 0usize..6,
            steps in proptest::collection::vec(step(), 0..120),
        ) {
            let mut daemon = ModelResource::new(capacity);
            let mut client = ModelClient {
                toy: ToyState::unknown(resource()),
                subscribed: false,
                in_flight: VecDeque::new(),
                last_read: None,
                applied: Vec::new(),
                jumped: 0,
            };

            for step in steps {
                match step {
                    Step::Bump(value) => {
                        let event = daemon.bump(value);
                        if client.subscribed {
                            client.in_flight.push_back(event);
                        }
                    }
                    Step::Deliver(count) => {
                        for _ in 0..count {
                            if !client.read(&daemon) {
                                client.subscribe(&daemon);
                            }
                        }
                    }
                    Step::Disconnect => {
                        client.subscribed = false;
                        client.in_flight.clear();
                    }
                    Step::Subscribe => client.subscribe(&daemon),
                    Step::Repeat => {
                        if let Some((seq, value)) = client.last_read {
                            let before = client.toy;
                            let again = ToyEvent::Changed { seq, value };
                            prop_assert_eq!(
                                apply_toy_event(&mut client.toy, &again),
                                Applied::Duplicate
                            );
                            prop_assert_eq!(client.toy, before);
                        }
                    }
                    Step::Lose => {
                        client.in_flight.pop_front();
                    }
                }
                // Whatever happened, the client shows a state the resource really had.
                prop_assert!(client.toy.seq <= daemon.last_seq);
                prop_assert_eq!(client.toy.value, daemon.value_at(client.toy.seq));
            }

            // Reconnect once more and read everything: the copy equals the resource.
            client.subscribe(&daemon);
            while !client.in_flight.is_empty() {
                prop_assert!(client.read(&daemon), "a fresh replay has no gap");
            }
            prop_assert_eq!(client.toy.seq, daemon.last_seq);
            prop_assert_eq!(client.toy.value, daemon.value);

            // No event was applied twice, and none out of order.
            prop_assert!(client.applied.windows(2).all(|pair| pair[0] < pair[1]));
            // Every event is accounted for: applied one by one, or covered by a snapshot.
            prop_assert_eq!(client.applied.len() as u64 + client.jumped, daemon.last_seq);
        }

        /// A lost event is always noticed at the next one, and the state stays where it was.
        #[test]
        fn a_lost_event_is_reported_as_a_gap(start in 0u64..1_000, lost in 1u64..50) {
            let mut toy = ToyState { resource: resource(), value: 7, seq: start };
            let after_the_loss = ToyEvent::Changed { seq: start + 1 + lost, value: 8 };
            prop_assert_eq!(apply_toy_event(&mut toy, &after_the_loss), Applied::Gap);
            prop_assert_eq!(toy, ToyState { resource: resource(), value: 7, seq: start });
        }
    }
}
