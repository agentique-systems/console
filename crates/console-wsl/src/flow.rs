//! Per-session flow control on the host channel (spec §6.8 "per-session flow control",
//! §6.4 "for WSL2, the session host's bounded relay window").
//!
//! Every session has a window of `W` bytes ([`crate::channel::Spawn::window`]). The sender of
//! data may have at most `W` bytes outstanding, that is, sent and not yet acknowledged:
//!
//! - **Output:** the host counts the bytes of every `Output` frame against the window and
//!   **stops reading the PTY** when the window is full. The kernel's PTY buffer then fills and
//!   blocks the writing program, which is ordinary terminal flow control. The daemon returns
//!   credit with `Ack` once it has *parsed* the bytes, so a parser that falls behind (spec
//!   §6.4) slows down exactly that session and no other. No byte is ever dropped.
//! - **Input:** the same in the other direction, with `InputAck` from the host once the bytes
//!   are written to the PTY.
//!
//! [`FlowWindow`] is the sender's side, [`FlowReceiver`] the receiver's. All arithmetic is
//! checked: a peer that sends more than the window allows, or acknowledges more than was sent,
//! gets a [`FlowError`], and the state is left unchanged.

/// Default window per session and direction: 1 MiB *(tunable; not yet measured against a live
/// distribution)*.
pub const DEFAULT_FLOW_WINDOW: u32 = 1024 * 1024;

/// A violation of the flow-control rules. From the peer it is a protocol error that ends the
/// channel; locally it is a bug in the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FlowError {
    /// A window of zero bytes could never carry data.
    #[error("a flow window must be at least one byte")]
    ZeroWindow,
    /// More bytes than the window has room for.
    #[error("{len} bytes exceed the {available} bytes available in the window")]
    WindowExceeded {
        /// Bytes the sender tried to send.
        len: usize,
        /// Room left in the window.
        available: u32,
    },
    /// An acknowledgement for more bytes than are outstanding.
    #[error("acknowledged {bytes} bytes, but only {outstanding} are outstanding")]
    AckExceedsOutstanding {
        /// Bytes acknowledged.
        bytes: u64,
        /// Bytes sent and not yet acknowledged.
        outstanding: u32,
    },
}

/// The sender's side of one session's window in one direction.
///
/// Invariant: `outstanding() <= window()` at all times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowWindow {
    window: u32,
    outstanding: u32,
}

impl FlowWindow {
    /// A window of `window` bytes with nothing outstanding.
    pub fn new(window: u32) -> Result<Self, FlowError> {
        if window == 0 {
            return Err(FlowError::ZeroWindow);
        }
        Ok(Self { window, outstanding: 0 })
    }

    /// The window size in bytes.
    #[must_use]
    pub const fn window(&self) -> u32 {
        self.window
    }

    /// Bytes sent and not yet acknowledged.
    #[must_use]
    pub const fn outstanding(&self) -> u32 {
        self.outstanding
    }

    /// Bytes that may be sent now.
    #[must_use]
    pub const fn available(&self) -> u32 {
        // `outstanding <= window` is the type's invariant.
        self.window - self.outstanding
    }

    /// True when nothing may be sent: the host stops reading the PTY (spec §6.4).
    #[must_use]
    pub const fn is_blocked(&self) -> bool {
        self.available() == 0
    }

    /// How many of `want` bytes may be sent now. The host reads at most this much from the PTY.
    #[must_use]
    pub fn grant(&self, want: usize) -> usize {
        usize::try_from(self.available()).map_or(want, |available| want.min(available))
    }

    /// Records that `len` bytes were sent. An error when they do not fit the window.
    pub fn on_sent(&mut self, len: usize) -> Result<(), FlowError> {
        let available = self.available();
        match u32::try_from(len) {
            Ok(len) if len <= available => {
                self.outstanding += len;
                Ok(())
            }
            _ => Err(FlowError::WindowExceeded { len, available }),
        }
    }

    /// Records an acknowledgement from the peer. An error when it covers more than is
    /// outstanding.
    pub fn on_ack(&mut self, bytes: u32) -> Result<(), FlowError> {
        match self.outstanding.checked_sub(bytes) {
            Some(rest) => {
                self.outstanding = rest;
                Ok(())
            }
            None => Err(FlowError::AckExceedsOutstanding {
                bytes: u64::from(bytes),
                outstanding: self.outstanding,
            }),
        }
    }
}

/// The receiver's side of one session's window in one direction: it checks that the sender
/// keeps to the window and decides when to return credit.
///
/// Credit is returned in batches of at least a quarter of the window, so that a stream of small
/// frames does not cause one acknowledgement frame each. [`take_ack`](Self::take_ack) returns
/// what is left, for when the receiver goes idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowReceiver {
    /// Mirrors the sender's window: received and not yet acknowledged.
    unacked: FlowWindow,
    /// The part of `unacked` that has been processed and may be acknowledged.
    processed: u32,
}

impl FlowReceiver {
    /// The receiving side of a window of `window` bytes.
    pub fn new(window: u32) -> Result<Self, FlowError> {
        Ok(Self { unacked: FlowWindow::new(window)?, processed: 0 })
    }

    /// Bytes received and not yet acknowledged, processed or not.
    #[must_use]
    pub const fn unacked(&self) -> u32 {
        self.unacked.outstanding()
    }

    /// Records a received data frame of `len` bytes. An error means the sender ignored the
    /// window.
    pub fn on_received(&mut self, len: usize) -> Result<(), FlowError> {
        self.unacked.on_sent(len)
    }

    /// Records that `len` received bytes have been processed (parsed by the daemon, or written
    /// to the PTY by the host). Returns the credit to send to the peer now, if any.
    pub fn on_processed(&mut self, len: usize) -> Result<Option<u32>, FlowError> {
        let pending = self.unacked.outstanding() - self.processed;
        match u32::try_from(len) {
            Ok(len) if len <= pending => self.processed += len,
            _ => {
                return Err(FlowError::AckExceedsOutstanding {
                    bytes: u64::try_from(len).unwrap_or(u64::MAX),
                    outstanding: pending,
                });
            }
        }
        let threshold = (self.unacked.window() / 4).max(1);
        if self.processed >= threshold { Ok(self.take_ack()) } else { Ok(None) }
    }

    /// Returns all credit that has not been sent yet, or `None` when there is none.
    pub fn take_ack(&mut self) -> Option<u32> {
        let credit = std::mem::take(&mut self.processed);
        if credit == 0 {
            return None;
        }
        // `processed <= unacked.outstanding()` is the type's invariant, so this cannot fail;
        // if it ever did, sending no credit is the safe answer.
        self.unacked.on_ack(credit).ok().map(|()| credit)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_window_blocks_when_full_and_credit_restores_it() {
        let mut window = FlowWindow::new(100).unwrap();
        assert_eq!((window.window(), window.outstanding(), window.available()), (100, 0, 100));
        assert!(!window.is_blocked());

        assert_eq!(window.grant(60), 60);
        window.on_sent(60).unwrap();
        assert_eq!(window.grant(60), 40);
        window.on_sent(40).unwrap();
        // Full: the host stops reading the PTY.
        assert!(window.is_blocked());
        assert_eq!(window.grant(1), 0);
        assert_eq!(window.on_sent(1), Err(FlowError::WindowExceeded { len: 1, available: 0 }));
        assert_eq!(window.on_sent(0), Ok(()));

        window.on_ack(30).unwrap();
        assert_eq!((window.outstanding(), window.available()), (70, 30));
        assert!(!window.is_blocked());
        window.on_ack(70).unwrap();
        assert_eq!(window.available(), 100);
    }

    #[test]
    fn violations_are_errors_and_change_nothing() {
        assert_eq!(FlowWindow::new(0), Err(FlowError::ZeroWindow));
        assert_eq!(FlowReceiver::new(0), Err(FlowError::ZeroWindow));

        let mut window = FlowWindow::new(10).unwrap();
        window.on_sent(4).unwrap();
        let before = window.clone();
        assert_eq!(window.on_sent(7), Err(FlowError::WindowExceeded { len: 7, available: 6 }));
        assert_eq!(
            window.on_sent(usize::MAX),
            Err(FlowError::WindowExceeded { len: usize::MAX, available: 6 })
        );
        assert_eq!(
            window.on_ack(5),
            Err(FlowError::AckExceedsOutstanding { bytes: 5, outstanding: 4 })
        );
        assert_eq!(
            window.on_ack(u32::MAX),
            Err(FlowError::AckExceedsOutstanding { bytes: u64::from(u32::MAX), outstanding: 4 })
        );
        assert_eq!(window, before);

        // The largest window works at its edges.
        let mut window = FlowWindow::new(u32::MAX).unwrap();
        window.on_sent(u32::MAX as usize).unwrap();
        assert!(window.is_blocked());
        assert_eq!(window.on_sent(1), Err(FlowError::WindowExceeded { len: 1, available: 0 }));
        window.on_ack(u32::MAX).unwrap();
        assert_eq!(window.available(), u32::MAX);
    }

    #[test]
    fn the_receiver_checks_the_sender_and_batches_credit() {
        let mut receiver = FlowReceiver::new(100).unwrap();
        receiver.on_received(100).unwrap();
        // A sender that ignores the window is caught.
        assert_eq!(
            receiver.on_received(1),
            Err(FlowError::WindowExceeded { len: 1, available: 0 })
        );
        // Processing more than was received is a bug in the caller.
        assert_eq!(
            receiver.on_processed(101),
            Err(FlowError::AckExceedsOutstanding { bytes: 101, outstanding: 100 })
        );

        // Below a quarter of the window nothing is sent; at a quarter, everything processed.
        assert_eq!(receiver.on_processed(10), Ok(None));
        assert_eq!(receiver.on_processed(14), Ok(None));
        assert_eq!(receiver.on_processed(1), Ok(Some(25)));
        assert_eq!(receiver.unacked(), 75);
        assert_eq!(receiver.on_processed(5), Ok(None));
        // Going idle flushes the rest.
        assert_eq!(receiver.take_ack(), Some(5));
        assert_eq!(receiver.take_ack(), None);
        assert_eq!(receiver.unacked(), 70);
        assert_eq!(receiver.on_processed(70), Ok(Some(70)));
        assert_eq!(receiver.unacked(), 0);

        // A window too small for a quarter still makes progress.
        let mut tiny = FlowReceiver::new(1).unwrap();
        tiny.on_received(1).unwrap();
        assert_eq!(tiny.on_processed(1), Ok(Some(1)));
    }

    #[derive(Debug, Clone)]
    enum Step {
        /// The PTY has this many bytes ready; the host sends what the window grants.
        Produce(usize),
        /// One data frame arrives at the daemon.
        DeliverData,
        /// The daemon parses up to this many received bytes.
        Process(usize),
        /// One acknowledgement arrives at the host.
        DeliverAck,
        /// The daemon goes idle and flushes its credit.
        Flush,
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (0usize..5000).prop_map(Step::Produce),
            Just(Step::DeliverData),
            (0usize..5000).prop_map(Step::Process),
            Just(Step::DeliverAck),
            Just(Step::Flush),
        ]
    }

    proptest! {
        /// Required test 6. A host and a daemon that follow the rules, with frames delayed in
        /// transit in both directions: the host never exceeds the window, the daemon never sees
        /// a violation, no byte is lost, and when everything is delivered and parsed the full
        /// window is available again.
        #[test]
        fn a_session_never_exceeds_its_window(
            window in prop_oneof![1u32..=8, 1u32..=4096, Just(u32::MAX)],
            steps in proptest::collection::vec(step(), 0..200),
        ) {
            let mut sender = FlowWindow::new(window).unwrap();
            let mut receiver = FlowReceiver::new(window).unwrap();
            let mut data_in_transit: VecDeque<usize> = VecDeque::new();
            let mut acks_in_transit: VecDeque<u32> = VecDeque::new();
            let mut unprocessed = 0usize;
            let (mut produced, mut processed) = (0u64, 0u64);

            let mut all = steps;
            // Finish by draining everything.
            all.extend([Step::DeliverData, Step::Process(usize::MAX), Step::Flush, Step::DeliverAck]
                .into_iter().cycle().take(4 * 250));

            for step in all {
                match step {
                    Step::Produce(want) => {
                        let len = sender.grant(want);
                        prop_assert!(len <= want);
                        sender.on_sent(len).unwrap();
                        if len > 0 {
                            data_in_transit.push_back(len);
                            produced += len as u64;
                        }
                    }
                    Step::DeliverData => {
                        if let Some(len) = data_in_transit.pop_front() {
                            // A rule-abiding sender is never reported as a violator.
                            receiver.on_received(len).unwrap();
                            unprocessed += len;
                        }
                    }
                    Step::Process(want) => {
                        let len = want.min(unprocessed);
                        unprocessed -= len;
                        processed += len as u64;
                        if let Some(credit) = receiver.on_processed(len).unwrap() {
                            acks_in_transit.push_back(credit);
                        }
                    }
                    Step::DeliverAck => {
                        if let Some(credit) = acks_in_transit.pop_front() {
                            sender.on_ack(credit).unwrap();
                        }
                    }
                    Step::Flush => acks_in_transit.extend(receiver.take_ack()),
                }
                // The host side never exceeds the window, and nothing wraps.
                prop_assert!(sender.outstanding() <= window);
                prop_assert_eq!(sender.available(), window - sender.outstanding());
                prop_assert!(receiver.unacked() <= sender.outstanding());
                // Bytes the host still counts are exactly those not yet credited back.
                let in_transit: u64 = data_in_transit.iter().map(|len| *len as u64).sum();
                let credit_in_transit: u64 = acks_in_transit.iter().map(|c| u64::from(*c)).sum();
                prop_assert_eq!(
                    u64::from(sender.outstanding()),
                    in_transit + u64::from(receiver.unacked()) + credit_in_transit
                );
            }

            prop_assert_eq!(produced, processed);
            prop_assert_eq!(sender.outstanding(), 0);
            prop_assert_eq!(sender.available(), window);
            prop_assert_eq!(receiver.unacked(), 0);
        }

        /// Arbitrary calls with arbitrary values: every call either succeeds within the
        /// invariant or fails without changing the state. Nothing overflows or goes negative.
        #[test]
        fn arithmetic_is_checked(
            window in 1u32..,
            calls in proptest::collection::vec((any::<bool>(), prop_oneof![any::<usize>(), 0usize..64]), 0..64),
        ) {
            let mut flow = FlowWindow::new(window).unwrap();
            for (send, value) in calls {
                let before = flow.clone();
                let result = if send {
                    flow.on_sent(value)
                } else {
                    flow.on_ack(u32::try_from(value).unwrap_or(u32::MAX))
                };
                if result.is_err() {
                    prop_assert_eq!(&flow, &before);
                }
                prop_assert!(flow.outstanding() <= flow.window());
                prop_assert_eq!(u64::from(flow.available()) + u64::from(flow.outstanding()), u64::from(window));
                prop_assert!(flow.grant(value) <= value);
                prop_assert!(flow.grant(value) as u64 <= u64::from(flow.available()));
            }
        }

        /// The same for the receiving side.
        #[test]
        fn receiver_arithmetic_is_checked(
            window in 1u32..,
            calls in proptest::collection::vec((0u8..3, prop_oneof![any::<usize>(), 0usize..64]), 0..64),
        ) {
            let mut receiver = FlowReceiver::new(window).unwrap();
            let (mut received, mut credited) = (0u64, 0u64);
            for (call, value) in calls {
                let before = receiver.clone();
                match call {
                    0 => match receiver.on_received(value) {
                        Ok(()) => received += value as u64,
                        Err(_) => prop_assert_eq!(&receiver, &before),
                    },
                    1 => match receiver.on_processed(value) {
                        Ok(credit) => credited += u64::from(credit.unwrap_or(0)),
                        Err(_) => prop_assert_eq!(&receiver, &before),
                    },
                    _ => credited += u64::from(receiver.take_ack().unwrap_or(0)),
                }
                prop_assert!(receiver.unacked() <= window);
                // Credit never exceeds what was received.
                prop_assert_eq!(received - credited, u64::from(receiver.unacked()));
            }
        }
    }
}
