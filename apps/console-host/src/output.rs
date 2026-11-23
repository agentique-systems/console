//! The queue between a kernel's reader thread and the host's loop: the terminal's output, in
//! order, then its end (spec §5.3 "PTY reader", §6.5).
//!
//! The reader appends what each read returns to the bytes that wait, and the loop takes all of
//! them at once when it is ready for more. So the reader never waits for the loop while the
//! queue has room: it drains the terminal as fast as the terminal gives (a Linux
//! pseudoterminal gives a few hundred bytes per read under a flood, and a program writes
//! slower while its terminal's buffer is full). And the loop gets consecutive reads as one
//! piece, from which the engine makes full `output` messages instead of one message per read
//! (spec §1.5 M-08). Nothing is held back for more: bytes that arrive while the loop waits
//! wake it at once, so interactive output is not delayed.
//!
//! The queue holds at most [`OUTPUT_QUEUE_BYTES`]. Beyond that the reader waits until the loop
//! has taken them, the terminal's buffer fills, and the program's writes block in the OS (spec
//! §6.5: when the engine takes no output, because of credit or the 8 MB budget, the host stops
//! reading). The loop takes again only once it has handed the engine all of the piece it took,
//! a part per turn (the crate documentation, "Output read ahead").

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

/// The most output that waits between a kernel's reader thread and the host's loop
/// *(tunable)*: 1 MiB, sixteen of the reader's largest reads (`crate::kernel::READ_CHUNK`), so
/// that the reader goes on draining the terminal through a few milliseconds of the loop being
/// behind (a Linux pseudoterminal's writer slows down while its buffer is full; spec §1.5
/// M-08).
pub const OUTPUT_QUEUE_BYTES: usize = 16 * crate::kernel::READ_CHUNK;

/// What the loop takes from the queue, in this order.
#[derive(Debug, PartialEq, Eq)]
pub enum Output {
    /// The transport's own start-up sequences, before the program's first byte
    /// (`console_session::Engine::transport_start`).
    TransportStart(Vec<u8>),
    /// Every byte that waited, in order.
    Bytes(Vec<u8>),
    /// The output ended: no byte follows.
    End,
}

/// What waits in the queue.
#[derive(Debug, Default)]
struct State {
    transport_start: Option<Vec<u8>>,
    bytes: Vec<u8>,
    /// The reader reported the end.
    ended: bool,
    /// The loop took the end.
    end_taken: bool,
    /// The loop is gone: the reader stops.
    closed: bool,
    /// Senders that exist; once none does, the output has ended.
    senders: usize,
}

impl State {
    /// Whether the loop has something to take.
    fn has_output(&self) -> bool {
        self.transport_start.is_some() || !self.bytes.is_empty() || (self.ended && !self.end_taken)
    }
}

#[derive(Debug, Default)]
struct Queue {
    state: Mutex<State>,
    /// The reader waits here while the queue is full.
    room: Condvar,
    /// The loop waits here while the queue is empty.
    ready: Notify,
}

impl Queue {
    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding the lock, and the state stays meaningful either way.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The reader thread's end of the queue. Once every sender is dropped the output has ended,
/// as if [`OutputSender::end`] had been called.
#[derive(Debug)]
pub struct OutputSender(Arc<Queue>);

/// The loop's end of the queue. Dropping it closes the queue: the reader stops.
#[derive(Debug)]
pub struct OutputReceiver(Arc<Queue>);

/// A new, empty queue.
#[must_use]
pub fn output_queue() -> (OutputSender, OutputReceiver) {
    let queue = Arc::new(Queue::default());
    queue.state().senders = 1;
    (OutputSender(Arc::clone(&queue)), OutputReceiver(queue))
}

impl Clone for OutputSender {
    fn clone(&self) -> Self {
        self.0.state().senders += 1;
        OutputSender(Arc::clone(&self.0))
    }
}

impl Drop for OutputSender {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.senders -= 1;
        if state.senders == 0 {
            drop(state);
            self.end();
        }
    }
}

impl OutputSender {
    /// Hands over the transport's start-up sequences, before any byte. Returns `false` once
    /// the loop is gone.
    pub fn transport_start(&self, noise: Vec<u8>) -> bool {
        let mut state = self.0.state();
        if state.closed {
            return false;
        }
        let was_empty = !state.has_output();
        state.transport_start = Some(noise);
        drop(state);
        if was_empty {
            self.0.ready.notify_one();
        }
        true
    }

    /// Appends `bytes`, after every byte before them. Waits while the queue holds bytes and
    /// `bytes` would take it past [`OUTPUT_QUEUE_BYTES`]. Returns `false` once the loop is gone.
    pub fn push(&self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        let mut state = self.0.state();
        let full = |state: &State| {
            !state.closed
                && !state.bytes.is_empty()
                && state.bytes.len() + bytes.len() > OUTPUT_QUEUE_BYTES
        };
        if full(&state) {
            crate::profile::add(crate::profile::Counter::QueueFull, 1);
        }
        while full(&state) {
            state = self.0.room.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        if state.closed {
            return false;
        }
        // Only the first bytes after the loop took everything wake it: bytes added meanwhile
        // are taken with them.
        let was_empty = !state.has_output();
        state.bytes.extend_from_slice(bytes);
        drop(state);
        if was_empty {
            self.0.ready.notify_one();
        }
        true
    }

    /// The output ended, after every byte handed over.
    pub fn end(&self) {
        let mut state = self.0.state();
        if state.ended {
            return;
        }
        let was_empty = !state.has_output();
        state.ended = true;
        drop(state);
        if was_empty {
            self.0.ready.notify_one();
        }
    }
}

impl OutputReceiver {
    /// Waits until something can be taken ([`OutputReceiver::try_take`]). Returns at once if
    /// something waits already; never after the end was taken.
    pub async fn ready(&self) {
        loop {
            // A notification between the look and the wait is kept for the wait (`Notify`
            // stores one), so none is lost.
            if self.0.state().has_output() {
                return;
            }
            self.0.ready.notified().await;
        }
    }

    /// Takes what waits, one kind at a time in order: the transport's start-up sequences, then
    /// every byte that waits, then the end once no byte waits. `None` when nothing waits.
    #[must_use]
    pub fn try_take(&self) -> Option<Output> {
        let mut state = self.0.state();
        let taken = if let Some(noise) = state.transport_start.take() {
            Output::TransportStart(noise)
        } else if !state.bytes.is_empty() {
            let bytes = std::mem::take(&mut state.bytes);
            drop(state);
            self.0.room.notify_one();
            return Some(Output::Bytes(bytes));
        } else if state.ended && !state.end_taken {
            state.end_taken = true;
            Output::End
        } else {
            return None;
        };
        Some(taken)
    }
}

impl Drop for OutputReceiver {
    fn drop(&mut self) {
        self.0.state().closed = true;
        self.0.room.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    /// Consecutive reads reach the loop as one piece, in order, after the transport's start;
    /// the end comes after the last byte, once.
    #[test]
    fn reads_that_wait_are_taken_as_one_piece_in_order_then_the_end() {
        let (sender, receiver) = output_queue();
        assert_eq!(receiver.try_take(), None);
        assert!(sender.transport_start(b"noise".to_vec()));
        assert!(sender.push(b"ab"));
        assert!(sender.push(b""));
        assert!(sender.push(b"cd"));
        sender.end();
        assert_eq!(receiver.try_take(), Some(Output::TransportStart(b"noise".to_vec())));
        assert_eq!(receiver.try_take(), Some(Output::Bytes(b"abcd".to_vec())));
        assert_eq!(receiver.try_take(), Some(Output::End));
        assert_eq!(receiver.try_take(), None, "the end is taken once");
        runtime().block_on(async {
            let waited = tokio::time::timeout(Duration::from_millis(50), receiver.ready()).await;
            assert!(waited.is_err(), "nothing to wait for after the end");
        });
    }

    /// The end waits behind bytes that came before it.
    #[test]
    fn the_end_never_overtakes_bytes() {
        let (sender, receiver) = output_queue();
        assert!(sender.push(b"x"));
        sender.end();
        sender.end();
        assert_eq!(receiver.try_take(), Some(Output::Bytes(b"x".to_vec())));
        assert_eq!(receiver.try_take(), Some(Output::End));
        assert_eq!(receiver.try_take(), None);
    }

    /// Bytes pushed while the loop waits wake it at once: nothing is held back for more.
    #[test]
    fn bytes_wake_a_waiting_loop_at_once() {
        let (sender, receiver) = output_queue();
        runtime().block_on(async move {
            let reader = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                assert!(sender.push(b"prompt$ "));
            });
            tokio::time::timeout(Duration::from_secs(10), receiver.ready())
                .await
                .expect("woken by the bytes");
            assert_eq!(receiver.try_take(), Some(Output::Bytes(b"prompt$ ".to_vec())));
            reader.join().unwrap();
        });
    }

    /// A full queue holds the reader back until the loop takes the bytes: at most
    /// [`OUTPUT_QUEUE_BYTES`] wait, and nothing is lost or reordered.
    #[test]
    fn a_full_queue_holds_the_reader_back() {
        let (sender, receiver) = output_queue();
        let read = 4096usize;
        let reads = 3 * OUTPUT_QUEUE_BYTES / read;
        let reader = std::thread::spawn(move || {
            for n in 0..reads {
                let byte = u8::try_from(n % 251).unwrap();
                assert!(sender.push(&vec![byte; read]));
            }
            sender.end();
        });
        let mut received = Vec::new();
        runtime().block_on(async {
            loop {
                receiver.ready().await;
                match receiver.try_take() {
                    Some(Output::Bytes(bytes)) => {
                        assert!(bytes.len() <= OUTPUT_QUEUE_BYTES, "{}", bytes.len());
                        received.extend(bytes);
                        // A slow loop: the reader fills the queue meanwhile.
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    Some(Output::End) => break,
                    other => panic!("{other:?}"),
                }
            }
        });
        reader.join().unwrap();
        assert_eq!(received.len(), reads * read);
        for (n, piece) in received.chunks(read).enumerate() {
            let byte = u8::try_from(n % 251).unwrap();
            assert!(piece.iter().all(|b| *b == byte), "read {n} whole and in order");
        }
    }

    /// Once every sender is gone, nothing more can come: the output has ended.
    #[test]
    fn the_output_ends_when_every_sender_is_gone() {
        let (sender, receiver) = output_queue();
        let second = sender.clone();
        assert!(sender.push(b"x"));
        drop(sender);
        assert_eq!(receiver.try_take(), Some(Output::Bytes(b"x".to_vec())));
        assert_eq!(receiver.try_take(), None, "a sender is left");
        drop(second);
        assert_eq!(receiver.try_take(), Some(Output::End));
    }

    /// A reader that waits for room stops once the loop is gone.
    #[test]
    fn the_reader_stops_once_the_loop_is_gone() {
        let (sender, receiver) = output_queue();
        assert!(sender.push(&vec![0; OUTPUT_QUEUE_BYTES]));
        let reader = std::thread::spawn(move || sender.push(b"more"));
        std::thread::sleep(Duration::from_millis(20));
        drop(receiver);
        assert!(!reader.join().unwrap(), "the push fails instead of waiting forever");
    }
}
