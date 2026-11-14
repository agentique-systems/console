//! The toy resource's bounded event log (spec §6.5 "Reliability", §14.1 "Multiplexer").
//!
//! "Streams carry per-document sequence numbers. A reconnecting client sends its last sequence
//! number and receives the deltas since then, or a windowed snapshot if the delta log has been
//! pruned." The toy counter exercises exactly that shape before real documents exist: every
//! change of the counter is one [`Event`] with the next sequence number, the log keeps the
//! newest events up to a fixed capacity, and [`EventLog::resume`] answers a reconnecting
//! subscriber with the missed events or with a snapshot.
//!
//! This module is pure: no I/O, no clock, no runtime.

use std::collections::VecDeque;

/// One change of a toy counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    /// Strictly increasing per resource, starting at 1, with no gaps.
    pub seq: u64,
    /// The counter's value after this event.
    pub value: u64,
}

/// What a subscriber that has applied everything up to some sequence number needs next
/// (spec §6.5 "Reliability").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resume {
    /// The log still reaches back: these events, in order, bring the subscriber up to date.
    /// Empty when it already is.
    Replay(Vec<Event>),
    /// The log no longer reaches back (or the subscriber claims a sequence number that was
    /// never issued): the subscriber replaces its state with `value` at `resume_seq`.
    Snapshot {
        /// The sequence number the stream continues after.
        resume_seq: u64,
        /// The counter's value at `resume_seq`.
        value: u64,
    },
}

/// A counter's current state plus its newest events, at most `capacity` of them.
///
/// Invariant: the retained events are contiguous and end at [`EventLog::last_seq`]. Events are
/// only ever removed from the old end.
#[derive(Debug, Clone)]
pub struct EventLog {
    capacity: usize,
    events: VecDeque<Event>,
    last_seq: u64,
    value: u64,
}

impl EventLog {
    /// An empty log for a counter at 0 that retains at most `capacity` events.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self::with_value(capacity, 0)
    }

    /// An empty log for a counter that starts at `value`.
    #[must_use]
    pub fn with_value(capacity: usize, value: u64) -> Self {
        Self { capacity, events: VecDeque::new(), last_seq: 0, value }
    }

    /// The sequence number of the newest event; 0 before the first one.
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// The counter's current value.
    #[must_use]
    pub fn value(&self) -> u64 {
        self.value
    }

    /// How many events are retained.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether no event is retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Records that the counter changed to `value` and returns the new event. The oldest
    /// retained event is dropped when the log is full.
    pub fn append(&mut self, value: u64) -> Event {
        // A u64 sequence number cannot wrap in practice (one event per nanosecond lasts 584
        // years); saturating keeps the arithmetic panic-free regardless.
        self.last_seq = self.last_seq.saturating_add(1);
        self.value = value;
        let event = Event { seq: self.last_seq, value };
        self.events.push_back(event);
        self.prune(self.capacity);
        event
    }

    /// Drops the oldest events until at most `keep` remain.
    pub fn prune(&mut self, keep: usize) {
        while self.events.len() > keep {
            self.events.pop_front();
        }
    }

    /// A snapshot of the current state.
    #[must_use]
    pub fn snapshot(&self) -> Resume {
        Resume::Snapshot { resume_seq: self.last_seq, value: self.value }
    }

    /// What a subscriber that has applied every event up to and including `last_seq` (0 = none)
    /// must receive to be current. A replay is preferred whenever the log allows it.
    #[must_use]
    pub fn resume(&self, last_seq: u64) -> Resume {
        if last_seq == self.last_seq {
            return Resume::Replay(Vec::new());
        }
        if last_seq > self.last_seq {
            // A sequence number that was never issued, for example one remembered from another
            // daemon run. Nothing the subscriber holds can be trusted.
            return self.snapshot();
        }
        // `last_seq < self.last_seq`, so the addition cannot overflow.
        let first_needed = last_seq + 1;
        match self.events.front() {
            Some(first) if first.seq <= first_needed => {
                // The difference is smaller than the number of retained events.
                let skip = usize::try_from(first_needed - first.seq).unwrap_or(usize::MAX);
                Resume::Replay(self.events.iter().skip(skip).copied().collect())
            }
            _ => self.snapshot(),
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn sequence_numbers_start_at_one_and_have_no_gaps() {
        let mut log = EventLog::new(4);
        assert_eq!((log.last_seq(), log.value()), (0, 0));
        for i in 1..=10u64 {
            assert_eq!(log.append(i * 7), Event { seq: i, value: i * 7 });
        }
        assert_eq!((log.last_seq(), log.value(), log.len()), (10, 70, 4));
    }

    #[test]
    fn resume_replays_exactly_the_missed_events() {
        let mut log = EventLog::new(8);
        for value in [10, 20, 30, 40, 50] {
            log.append(value);
        }
        assert_eq!(log.resume(5), Resume::Replay(Vec::new()));
        assert_eq!(
            log.resume(3),
            Resume::Replay(vec![Event { seq: 4, value: 40 }, Event { seq: 5, value: 50 }])
        );
        let Resume::Replay(all) = log.resume(0) else { panic!("expected a replay") };
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn resume_answers_with_a_snapshot_when_the_log_was_pruned() {
        let mut log = EventLog::new(3);
        for value in 1..=10 {
            log.append(value * 100);
        }
        // Retained: 8, 9, 10. A subscriber at 7 needs 8.., which is still there.
        assert!(matches!(log.resume(7), Resume::Replay(events) if events.len() == 3));
        // A subscriber at 6 needs event 7, which is gone.
        assert_eq!(log.resume(6), Resume::Snapshot { resume_seq: 10, value: 1000 });
        assert_eq!(log.resume(0), Resume::Snapshot { resume_seq: 10, value: 1000 });
    }

    #[test]
    fn a_sequence_number_from_the_future_gets_a_snapshot() {
        let mut log = EventLog::with_value(4, 500);
        log.append(501);
        assert_eq!(log.resume(2), Resume::Snapshot { resume_seq: 1, value: 501 });
        assert_eq!(log.resume(u64::MAX), Resume::Snapshot { resume_seq: 1, value: 501 });
    }

    #[test]
    fn a_log_without_capacity_always_snapshots_a_stale_subscriber() {
        let mut log = EventLog::new(0);
        log.append(9);
        assert!(log.is_empty());
        assert_eq!(log.resume(1), Resume::Replay(Vec::new()));
        assert_eq!(log.resume(0), Resume::Snapshot { resume_seq: 1, value: 9 });
    }

    /// One step of the model.
    #[derive(Debug, Clone)]
    enum Op {
        /// The counter changes to this value; connected subscribers receive the event live.
        Bump(u64),
        /// The log is pruned to at most this many events.
        Truncate(usize),
        /// Subscriber `0` loses its connection and misses every event from now on.
        Disconnect(usize),
        /// Subscriber `0` reconnects with the last sequence number it applied.
        Reconnect(usize),
        /// A subscriber appears that has applied the true history up to `min(1, last_seq)`
        /// scaled into the issued range (an honest but arbitrary position), or that claims a
        /// sequence number beyond anything issued.
        SubscribeAt { subscriber: usize, position: u64, beyond: bool },
    }

    fn op() -> impl Strategy<Value = Op> {
        const SUBSCRIBERS: usize = 3;
        prop_oneof![
            6 => any::<u64>().prop_map(Op::Bump),
            1 => (0usize..12).prop_map(Op::Truncate),
            1 => (0..SUBSCRIBERS).prop_map(Op::Disconnect),
            2 => (0..SUBSCRIBERS).prop_map(Op::Reconnect),
            2 => (0..SUBSCRIBERS, any::<u64>(), any::<bool>()).prop_map(
                |(subscriber, position, beyond)| Op::SubscribeAt { subscriber, position, beyond }
            ),
        ]
    }

    /// What one client holds.
    #[derive(Debug, Clone, Copy, Default)]
    struct Subscriber {
        connected: bool,
        seq: u64,
        value: u64,
    }

    impl Subscriber {
        /// Applies a live or replayed event. A gap or a duplicate is a failure.
        fn apply(&mut self, event: Event) -> Result<(), TestCaseError> {
            prop_assert_eq!(event.seq, self.seq + 1, "gap or duplicate in the event stream");
            self.seq = event.seq;
            self.value = event.value;
            Ok(())
        }

        /// Subscribes with `self.seq` as the last applied sequence number.
        fn subscribe(&mut self, log: &EventLog, history: &[u64]) -> Result<(), TestCaseError> {
            let claimed = self.seq;
            match log.resume(claimed) {
                Resume::Replay(events) => {
                    // Exactly the true history after the claimed position, in order.
                    let expected: Vec<Event> = (claimed + 1..=log.last_seq())
                        .map(|seq| Event { seq, value: history[seq as usize] })
                        .collect();
                    prop_assert_eq!(&events, &expected);
                    for event in events {
                        self.apply(event)?;
                    }
                }
                Resume::Snapshot { resume_seq, value } => {
                    // Only when a replay is impossible.
                    let oldest = log.last_seq() - log.len() as u64 + 1;
                    let reaches_back = claimed <= log.last_seq() && oldest <= claimed + 1;
                    prop_assert!(!reaches_back, "snapshot although the log reaches back");
                    self.seq = resume_seq;
                    self.value = value;
                }
            }
            self.connected = true;
            prop_assert_eq!((self.seq, self.value), (log.last_seq(), log.value()));
            Ok(())
        }
    }

    proptest! {
        /// Reconnect delta correctness (spec §14.1 "Multiplexer"): whatever happens to the
        /// counter, the log, and the connections, a subscriber that follows the protocol
        /// ends up with exactly the counter's current sequence number and value.
        #[test]
        fn a_subscriber_always_reconstructs_the_current_value(
            capacity in 0usize..10,
            initial in any::<u64>(),
            ops in proptest::collection::vec(op(), 1..120),
        ) {
            let mut log = EventLog::with_value(capacity, initial);
            // `history[seq]` is the counter's value after event `seq`; index 0 is the start.
            let mut history = vec![initial];
            let mut subscribers = [Subscriber { value: initial, ..Subscriber::default() }; 3];

            for op in ops {
                match op {
                    Op::Bump(value) => {
                        let event = log.append(value);
                        prop_assert_eq!(event.seq, history.len() as u64);
                        history.push(value);
                        for subscriber in subscribers.iter_mut().filter(|s| s.connected) {
                            subscriber.apply(event)?;
                        }
                    }
                    Op::Truncate(keep) => log.prune(keep),
                    Op::Disconnect(i) => subscribers[i].connected = false,
                    Op::Reconnect(i) => subscribers[i].subscribe(&log, &history)?,
                    Op::SubscribeAt { subscriber, position, beyond } => {
                        let s = &mut subscribers[subscriber];
                        if beyond {
                            // A number that was never issued, with a value to match.
                            s.seq = log.last_seq().saturating_add(1 + position % 5);
                            s.value = position;
                        } else {
                            s.seq = position % (log.last_seq() + 1);
                            s.value = history[s.seq as usize];
                        }
                        s.subscribe(&log, &history)?;
                    }
                }
                prop_assert!(log.len() <= capacity);
                prop_assert_eq!(log.last_seq(), history.len() as u64 - 1);
                prop_assert_eq!(log.value(), history[history.len() - 1]);
                for subscriber in subscribers.iter().filter(|s| s.connected) {
                    prop_assert_eq!((subscriber.seq, subscriber.value), (log.last_seq(), log.value()));
                }
            }
        }
    }
}
