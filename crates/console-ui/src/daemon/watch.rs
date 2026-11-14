//! A one-place channel that keeps only the newest value (spec §7.2: "output updates are
//! batched per frame").
//!
//! The connection worker publishes the state the window should show; the window takes the
//! newest one when it gets to it. A window that is slow for a moment therefore skips
//! intermediate states instead of queueing them, and memory stays bounded whatever the daemon
//! sends. The receiver waits without polling (spec §2.4 M-07).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_channel::TrySendError;

/// The publishing end; see the module documentation.
pub(crate) struct Sender<T> {
    slot: Arc<Mutex<Option<T>>>,
    wake: async_channel::Sender<()>,
}

/// The receiving end; see the module documentation.
pub(crate) struct Receiver<T> {
    slot: Arc<Mutex<Option<T>>>,
    wake: async_channel::Receiver<()>,
}

/// A new channel without a value.
pub(crate) fn channel<T>() -> (Sender<T>, Receiver<T>) {
    let slot = Arc::new(Mutex::new(None));
    // One pending wake-up is enough: the receiver takes whatever is newest when it runs.
    let (wake_sender, wake_receiver) = async_channel::bounded(1);
    (Sender { slot: Arc::clone(&slot), wake: wake_sender }, Receiver { slot, wake: wake_receiver })
}

/// The slot only ever holds a whole value, so a panic while it was locked left it consistent.
fn lock<T>(slot: &Mutex<Option<T>>) -> MutexGuard<'_, Option<T>> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T> Sender<T> {
    /// Replaces the value that waits for the receiver and wakes the receiver. Returns false
    /// when the receiver is gone.
    pub(crate) fn publish(&self, value: T) -> bool {
        *lock(&self.slot) = Some(value);
        match self.wake.try_send(()) {
            // Full: a wake-up is pending already, and the receiver will find this value.
            Ok(()) | Err(TrySendError::Full(())) => true,
            Err(TrySendError::Closed(())) => false,
        }
    }
}

impl<T> Receiver<T> {
    /// The newest value that was published since the last call. Waits for one if there is
    /// none; `None` when the sender is gone and nothing is left.
    pub(crate) async fn next(&mut self) -> Option<T> {
        loop {
            if let Some(value) = lock(&self.slot).take() {
                return Some(value);
            }
            // A wake-up without a value happens when the value was taken by the call before
            // (published between its look and its wait); then this simply waits again.
            self.wake.recv().await.ok()?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    /// Polls a future once without a runtime.
    fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
        pin!(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    #[test]
    fn the_receiver_gets_the_newest_value_only() {
        let (sender, mut receiver) = channel();
        assert!(poll_once(receiver.next()).is_pending(), "nothing was published");

        assert!(sender.publish(1));
        assert!(sender.publish(2));
        assert!(sender.publish(3));
        assert_eq!(poll_once(receiver.next()), Poll::Ready(Some(3)));
        assert!(poll_once(receiver.next()).is_pending(), "a value is delivered once");

        assert!(sender.publish(4));
        assert_eq!(poll_once(receiver.next()), Poll::Ready(Some(4)));
    }

    #[test]
    fn the_last_value_survives_the_sender() {
        let (sender, mut receiver) = channel();
        assert!(sender.publish("last"));
        drop(sender);
        assert_eq!(poll_once(receiver.next()), Poll::Ready(Some("last")));
        assert_eq!(poll_once(receiver.next()), Poll::Ready(None));
        assert_eq!(poll_once(receiver.next()), Poll::Ready(None));
    }

    #[test]
    fn the_sender_learns_that_the_receiver_is_gone() {
        let (sender, receiver) = channel();
        assert!(sender.publish(1));
        drop(receiver);
        assert!(!sender.publish(2));
    }

    #[test]
    fn a_waiting_receiver_is_woken_from_another_thread() {
        let (sender, mut receiver) = channel();
        let publisher = std::thread::spawn(move || {
            for value in 0..100u32 {
                assert!(sender.publish(value));
            }
        });
        // Blocks this thread until a value arrives; no runtime, no polling loop.
        let mut last = None;
        while let Some(value) = async_channel_block_on(receiver.next()) {
            assert!(last < Some(value), "values arrive in order: {last:?} then {value}");
            last = Some(value);
        }
        publisher.join().expect("the publisher does not panic");
        assert_eq!(last, Some(99), "the newest value is never lost");
    }

    /// Runs a future to completion on this thread, parking it between polls.
    fn async_channel_block_on<F: Future>(future: F) -> F::Output {
        use std::sync::Arc;
        use std::task::Wake;

        struct Unpark(std::thread::Thread);
        impl Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::park(),
            }
        }
    }
}
