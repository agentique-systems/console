//! A bounded queue from the connection's reader thread to one consumer (spec §6.4, §6.5).
//!
//! The reader thread must never wait for a consumer: if it did, the daemon's frames would back
//! up in the transport and the daemon would stop reading this client's requests. So
//! [`Queue::push`] never blocks. It refuses an item that does not fit, and the caller decides
//! what a consumer that fell behind is told.
//!
//! A queue ends once, with a value that says why. What was queued before the end is still
//! delivered; after it every receive call returns the end.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::client::lock;

/// Why [`Queue::push`] did not take an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushError {
    /// The queue holds as many items, or as many bytes, as it may.
    Full,
    /// The queue has ended.
    Ended,
}

#[derive(Debug)]
struct State<T, E> {
    /// Each item with its cost in bytes.
    items: VecDeque<(T, usize)>,
    bytes: usize,
    end: Option<E>,
}

/// A queue of at most `max_items` items and `max_bytes` bytes, with an end of type `E`.
#[derive(Debug)]
pub(crate) struct Queue<T, E> {
    state: Mutex<State<T, E>>,
    ready: Condvar,
    max_items: usize,
    max_bytes: usize,
}

impl<T, E: Clone> Queue<T, E> {
    pub(crate) fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(State { items: VecDeque::new(), bytes: 0, end: None }),
            ready: Condvar::new(),
            max_items,
            max_bytes,
        }
    }

    /// Appends `item`, which counts `cost` bytes against the byte bound. Never blocks.
    ///
    /// An item larger than the whole byte bound is taken when the queue is empty, so that a
    /// consumer that keeps up is never refused a message.
    pub(crate) fn push(&self, item: T, cost: usize) -> Result<(), PushError> {
        let mut state = lock(&self.state);
        if state.end.is_some() {
            return Err(PushError::Ended);
        }
        let over_bytes =
            !state.items.is_empty() && state.bytes.saturating_add(cost) > self.max_bytes;
        if state.items.len() >= self.max_items || over_bytes {
            return Err(PushError::Full);
        }
        state.bytes = state.bytes.saturating_add(cost);
        state.items.push_back((item, cost));
        drop(state);
        self.ready.notify_one();
        Ok(())
    }

    /// Ends the queue. The first end stays; queued items are still delivered before it.
    pub(crate) fn end(&self, end: E) {
        let mut state = lock(&self.state);
        if state.end.is_none() {
            state.end = Some(end);
        }
        drop(state);
        self.ready.notify_all();
    }

    fn take(state: &mut State<T, E>) -> Option<Result<T, E>> {
        if let Some((item, cost)) = state.items.pop_front() {
            state.bytes -= cost;
            return Some(Ok(item));
        }
        state.end.clone().map(Err)
    }

    /// The next item, waiting for it; the end once the queue has ended and is empty.
    pub(crate) fn recv(&self) -> Result<T, E> {
        let mut state = lock(&self.state);
        loop {
            if let Some(next) = Self::take(&mut state) {
                return next;
            }
            state = self.ready.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// The next item if one arrives within `wait`; `Ok(None)` when none did.
    pub(crate) fn recv_timeout(&self, wait: Duration) -> Result<Option<T>, E> {
        let begun = Instant::now();
        let mut state = lock(&self.state);
        loop {
            if let Some(next) = Self::take(&mut state) {
                return next.map(Some);
            }
            let Some(left) = wait.checked_sub(begun.elapsed()).filter(|left| !left.is_zero())
            else {
                return Ok(None);
            };
            state = self
                .ready
                .wait_timeout(state, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// The next item if one is queued; `Ok(None)` when the queue is empty and has not ended.
    pub(crate) fn try_recv(&self) -> Result<Option<T>, E> {
        Self::take(&mut lock(&self.state)).transpose()
    }

    /// How many items are queued.
    pub(crate) fn len(&self) -> usize {
        lock(&self.state).items.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn items_come_out_in_order_and_the_end_comes_last_and_stays() {
        let queue: Queue<u32, &str> = Queue::new(8, 1024);
        for n in 0..5 {
            queue.push(n, 1).unwrap();
        }
        queue.end("over");
        queue.end("ignored: the first end stays");
        assert_eq!(queue.push(9, 1), Err(PushError::Ended));
        for n in 0..5 {
            assert_eq!(queue.recv(), Ok(n));
        }
        assert_eq!(queue.recv(), Err("over"));
        assert_eq!(queue.try_recv(), Err("over"));
        assert_eq!(queue.recv_timeout(Duration::from_secs(5)), Err("over"));
    }

    #[test]
    fn a_full_queue_refuses_by_count_and_by_bytes_without_blocking() {
        let queue: Queue<u32, ()> = Queue::new(3, 100);
        queue.push(1, 60).unwrap();
        assert_eq!(queue.push(2, 41), Err(PushError::Full), "101 bytes");
        queue.push(2, 40).unwrap();
        queue.push(3, 0).unwrap();
        assert_eq!(queue.push(4, 0), Err(PushError::Full), "four items");
        assert_eq!(queue.len(), 3);
        // Taking an item frees its count and its bytes.
        assert_eq!(queue.try_recv(), Ok(Some(1)));
        queue.push(4, 60).unwrap();
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn an_item_larger_than_the_byte_bound_fits_into_an_empty_queue() {
        let queue: Queue<u32, ()> = Queue::new(4, 10);
        queue.push(1, 1_000).unwrap();
        assert_eq!(queue.push(2, 1), Err(PushError::Full));
        assert_eq!(queue.try_recv(), Ok(Some(1)));
        queue.push(2, 1).unwrap();
    }

    #[test]
    fn an_empty_queue_times_out_and_a_waiting_receiver_is_woken() {
        let queue: Arc<Queue<u32, ()>> = Arc::new(Queue::new(4, 10));
        assert_eq!(queue.try_recv(), Ok(None));
        assert_eq!(queue.recv_timeout(Duration::from_millis(20)), Ok(None));
        assert_eq!(queue.recv_timeout(Duration::ZERO), Ok(None));

        let waiting = Arc::clone(&queue);
        let receiver = std::thread::spawn(move || (waiting.recv(), waiting.recv()));
        std::thread::sleep(Duration::from_millis(30));
        queue.push(7, 1).unwrap();
        queue.end(());
        assert_eq!(receiver.join().unwrap(), (Ok(7), Err(())));
    }
}
