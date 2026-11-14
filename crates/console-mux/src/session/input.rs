//! Ordered input: one bounded queue per session, one writer thread, and the size authority
//! (spec §6.3, §6.4).
//!
//! Every client's input goes into one queue under one lock; the lock is where the session's
//! single order is made: the sequence number is taken and the chunk is appended in the same
//! critical section, so queue order is sequence order, and the writer thread takes chunks
//! from the front one at a time and writes each completely before it looks again. Two
//! chunks can therefore never interleave, and each client's own order is the order of its
//! calls.
//!
//! Terminal replies (the engine's answers to queries such as `CSI 6n`) wait in a slot of
//! their own. The writer looks at that slot first, every time: a reply waits for at most the
//! one chunk that is being written, never for the queue, and it is written between chunks,
//! never inside one.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use super::types::{ClientId, InputSeq, SessionError};

/// The input side of one session; see the module documentation.
#[derive(Debug)]
pub(crate) struct InputQueue {
    state: Mutex<State>,
    /// Wakes the writer thread.
    wake: Condvar,
    /// [`SessionLimits::input_queue_bytes`](super::SessionLimits::input_queue_bytes).
    capacity: usize,
    /// [`SessionLimits::reply_queue_bytes`](super::SessionLimits::reply_queue_bytes).
    reply_capacity: usize,
    /// Reply bytes handed over and not yet written. Read by the worker without the lock.
    reply_bytes: AtomicUsize,
}

#[derive(Debug, Default)]
struct State {
    chunks: VecDeque<Vec<u8>>,
    /// Bytes accepted and not yet written, the chunk being written included.
    queued_bytes: usize,
    /// Sequence number of the last accepted input.
    last_seq: u64,
    replies: Vec<u8>,
    /// Input is refused: the session has ended, or the terminal no longer takes input.
    refusing: bool,
    /// The writer thread must end.
    closed: bool,
    /// The writer thread is inside a write to the terminal.
    writing: bool,
    /// The client that focused the session most recently.
    focused: Option<ClientId>,
    /// The client whose resizes apply (spec §6.3).
    authority: Option<ClientId>,
    written: u64,
    reply_bytes_written: u64,
    wakeups: u64,
}

/// Counters of an [`InputQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InputCounters {
    pub accepted: u64,
    pub written: u64,
    pub queued_bytes: usize,
    pub reply_bytes: usize,
    pub reply_bytes_written: u64,
    pub wakeups: u64,
}

/// What the writer thread does next.
enum Job {
    Replies(Vec<u8>),
    Input(Vec<u8>),
}

impl InputQueue {
    pub(crate) fn new(capacity: usize, reply_capacity: usize) -> InputQueue {
        InputQueue {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            capacity,
            reply_capacity,
            reply_bytes: AtomicUsize::new(0),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Every critical section leaves the state consistent, so a poisoned lock is usable.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Accepts one input and gives it the next sequence number, or refuses it (spec §6.3,
    /// §6.4). Never blocks and never drops: a refused input was not queued at all.
    ///
    /// `refused` is the error for a session that takes no input any more.
    pub(crate) fn push(
        &self,
        client: ClientId,
        bytes: Vec<u8>,
        refused: impl FnOnce() -> SessionError,
    ) -> Result<InputSeq, SessionError> {
        let mut state = self.state();
        if state.refusing {
            return Err(refused());
        }
        if bytes.len() > self.capacity {
            return Err(SessionError::InputTooLarge { len: bytes.len(), capacity: self.capacity });
        }
        if state.queued_bytes + bytes.len() > self.capacity {
            return Err(SessionError::InputQueueFull {
                queued: state.queued_bytes,
                capacity: self.capacity,
            });
        }
        state.last_seq += 1;
        let seq = InputSeq(state.last_seq);
        state.queued_bytes += bytes.len();
        // Typing makes the focused client the size authority (spec §6.3).
        if state.focused.is_none_or(|focused| focused == client) {
            state.authority = Some(client);
        }
        tracing::trace!(seq = seq.0, len = bytes.len(), "input accepted");
        state.chunks.push_back(bytes);
        drop(state);
        self.wake.notify_one();
        Ok(seq)
    }

    /// Hands terminal replies to the writer. They are written before any queued input.
    pub(crate) fn push_replies(&self, replies: &[u8]) {
        if replies.is_empty() {
            return;
        }
        let mut state = self.state();
        if state.refusing {
            // Nobody is left to read an answer.
            return;
        }
        state.replies.extend_from_slice(replies);
        self.reply_bytes.fetch_add(replies.len(), Ordering::SeqCst);
        drop(state);
        self.wake.notify_one();
    }

    /// Whether more replies wait than the session allows: the worker then stops parsing until
    /// the writer has caught up (the program must read its input first).
    pub(crate) fn replies_over_limit(&self) -> bool {
        self.reply_bytes.load(Ordering::SeqCst) > self.reply_capacity
    }

    /// `client` focused the session (spec §6.3).
    pub(crate) fn focus(&self, client: ClientId) {
        self.state().focused = Some(client);
    }

    /// `client` is gone: it no longer holds the focus or the size authority.
    pub(crate) fn detach(&self, client: ClientId) {
        let mut state = self.state();
        if state.focused == Some(client) {
            state.focused = None;
        }
        if state.authority == Some(client) {
            state.authority = None;
        }
    }

    /// Whether a resize from `client` applies (spec §6.3 "Size authority"): the client that
    /// most recently typed while it had the focus. Until somebody has typed, the client that
    /// focused last; until somebody has focused, anybody.
    pub(crate) fn may_resize(&self, client: ClientId) -> bool {
        let state = self.state();
        match state.authority {
            Some(authority) => authority == client,
            None => state.focused.is_none_or(|focused| focused == client),
        }
    }

    /// Refuses input from now on and forgets what was not written: the terminal is gone.
    fn refuse(&self, state: &mut State) {
        state.refusing = true;
        state.chunks.clear();
        state.queued_bytes = 0;
        state.replies.clear();
        self.reply_bytes.store(0, Ordering::SeqCst);
    }

    /// Ends the input side: input is refused, unwritten input is forgotten, and the writer
    /// thread returns as soon as it is not inside a write. Returns whether it is inside one
    /// right now (it then returns when the terminal takes or refuses the bytes).
    pub(crate) fn close(&self) -> bool {
        let mut state = self.state();
        self.refuse(&mut state);
        state.closed = true;
        let writing = state.writing;
        drop(state);
        self.wake.notify_all();
        writing
    }

    pub(crate) fn counters(&self) -> InputCounters {
        let state = self.state();
        InputCounters {
            accepted: state.last_seq,
            written: state.written,
            queued_bytes: state.queued_bytes,
            reply_bytes: self.reply_bytes.load(Ordering::SeqCst),
            reply_bytes_written: state.reply_bytes_written,
            wakeups: state.wakeups,
        }
    }

    /// The writer thread: blocks until there is something to write, writes replies first,
    /// then one input chunk, completely, and looks again. It ends when the queue is
    /// [`close`](Self::close)d or the terminal refuses a write.
    ///
    /// `caught_up` is called (without any lock held) after replies that were over the limit
    /// have been written, and when the terminal is gone: both are things the worker waits
    /// for.
    pub(crate) fn run_writer(&self, mut writer: Box<dyn Write + Send>, caught_up: &dyn Fn()) {
        loop {
            let job = {
                let mut state = self.state();
                loop {
                    if state.closed {
                        return;
                    }
                    if !state.replies.is_empty() {
                        state.writing = true;
                        break Job::Replies(std::mem::take(&mut state.replies));
                    }
                    if let Some(chunk) = state.chunks.pop_front() {
                        state.writing = true;
                        break Job::Input(chunk);
                    }
                    state = self.wake.wait(state).unwrap_or_else(PoisonError::into_inner);
                    state.wakeups += 1;
                }
            };
            let (bytes, is_reply) = match &job {
                Job::Replies(bytes) => (bytes, true),
                Job::Input(bytes) => (bytes, false),
            };
            let written = writer.write_all(bytes).and_then(|()| writer.flush());
            let mut state = self.state();
            let mut tell_worker = false;
            if is_reply {
                // `refuse` may have reset the counter meanwhile; never go below zero.
                let before = self
                    .reply_bytes
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |pending| {
                        Some(pending.saturating_sub(bytes.len()))
                    })
                    .unwrap_or(0);
                tell_worker = before > self.reply_capacity;
                if written.is_ok() {
                    state.reply_bytes_written += bytes.len() as u64;
                }
            } else {
                state.queued_bytes = state.queued_bytes.saturating_sub(bytes.len());
                if written.is_ok() {
                    state.written += 1;
                }
            }
            state.writing = false;
            if let Err(error) = &written {
                // Expected when the session ends; the kind says nothing about the content.
                tracing::debug!(kind = ?error.kind(), "pty input closed");
                self.refuse(&mut state);
                tell_worker = true;
            }
            drop(state);
            if tell_worker {
                caught_up();
            }
            if written.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use console_domain::SessionState;

    use super::*;

    fn refused() -> SessionError {
        SessionError::NotRunning { state: SessionState::Lost }
    }

    #[test]
    fn inputs_get_consecutive_sequence_numbers_from_one() {
        let queue = InputQueue::new(100, 100);
        for expected in 1..=5 {
            let seq = queue.push(ClientId(expected % 2), vec![b'x'; 3], refused).expect("room");
            assert_eq!(seq, InputSeq(expected));
        }
        let counters = queue.counters();
        assert_eq!((counters.accepted, counters.queued_bytes), (5, 15));
    }

    #[test]
    fn a_full_queue_refuses_and_keeps_what_it_has() {
        let queue = InputQueue::new(10, 100);
        assert_eq!(queue.push(ClientId(1), vec![0; 6], refused).expect("fits"), InputSeq(1));
        match queue.push(ClientId(2), vec![0; 5], refused) {
            Err(SessionError::InputQueueFull { queued: 6, capacity: 10 }) => {}
            other => panic!("{other:?}"),
        }
        match queue.push(ClientId(2), vec![0; 11], refused) {
            Err(SessionError::InputTooLarge { len: 11, capacity: 10 }) => {}
            other => panic!("{other:?}"),
        }
        // A refusal takes no sequence number and removes nothing.
        assert_eq!(queue.push(ClientId(2), vec![0; 4], refused).expect("fits"), InputSeq(2));
        assert_eq!(queue.counters().queued_bytes, 10);
    }

    #[test]
    fn a_closed_queue_refuses_input_and_forgets_replies() {
        let queue = InputQueue::new(10, 10);
        queue.push(ClientId(1), vec![1], refused).expect("fits");
        queue.push_replies(b"\x1b[1;1R");
        queue.close();
        assert!(matches!(
            queue.push(ClientId(1), vec![1], refused),
            Err(SessionError::NotRunning { .. })
        ));
        queue.push_replies(b"\x1b[1;1R");
        let counters = queue.counters();
        assert_eq!((counters.queued_bytes, counters.reply_bytes), (0, 0));
    }

    #[test]
    fn the_writer_writes_replies_before_queued_input_and_whole_chunks() {
        let queue = Arc::new(InputQueue::new(100, 100));
        queue.push(ClientId(1), b"one ".to_vec(), refused).expect("fits");
        queue.push(ClientId(2), b"two ".to_vec(), refused).expect("fits");
        queue.push_replies(b"<R1>");
        queue.push_replies(b"<R2>");

        /// Accepts three bytes per call, then closes the queue it writes for once it has
        /// seen everything, so that `run_writer` returns.
        struct Sink(Arc<InputQueue>, Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let n = buf.len().min(3);
                let mut seen = self.1.lock().expect("no panic");
                seen.extend_from_slice(&buf[..n]);
                if seen.len() == 16 {
                    self.0.close();
                }
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        queue.run_writer(Box::new(Sink(Arc::clone(&queue), Arc::clone(&seen))), &|| {});
        assert_eq!(seen.lock().expect("no panic").as_slice(), b"<R1><R2>one two ");
        assert_eq!(queue.counters().written, 2);
    }

    #[test]
    fn a_failed_write_ends_the_writer_and_refuses_input() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let queue = InputQueue::new(100, 100);
        queue.push(ClientId(1), b"x".to_vec(), refused).expect("fits");
        queue.push(ClientId(1), b"y".to_vec(), refused).expect("fits");
        let told = std::cell::Cell::new(0);
        queue.run_writer(Box::new(Broken), &|| told.set(told.get() + 1));
        assert_eq!(told.get(), 1, "the worker is told that the terminal is gone");
        assert!(queue.push(ClientId(1), b"z".to_vec(), refused).is_err());
        assert_eq!(queue.counters().queued_bytes, 0);
    }

    #[test]
    fn the_worker_is_told_when_replies_over_the_limit_were_written() {
        let queue = Arc::new(InputQueue::new(100, 4));
        queue.push_replies(b"12345678");
        assert!(queue.replies_over_limit());
        let told = std::cell::Cell::new(0);
        // Being told is also what ends this test's writer.
        let caught_up = || {
            told.set(told.get() + 1);
            assert!(!queue.replies_over_limit(), "told only after the replies were written");
            queue.close();
        };
        queue.run_writer(Box::new(std::io::sink()), &caught_up);
        assert_eq!(told.get(), 1);
        assert_eq!(queue.counters().reply_bytes_written, 8);
    }

    #[test]
    fn size_authority_follows_focus_and_typing() {
        let (a, b, c) = (ClientId(1), ClientId(2), ClientId(3));
        let queue = InputQueue::new(100, 100);
        // Nobody focused, nobody typed: anybody may resize.
        assert!(queue.may_resize(a) && queue.may_resize(b));
        // Focus alone decides while nobody has typed.
        queue.focus(a);
        assert!(queue.may_resize(a) && !queue.may_resize(b));
        // Typing with the focus makes the authority.
        queue.push(a, vec![1], refused).expect("fits");
        assert!(queue.may_resize(a));
        // Another client focusing does not take it; typing without the focus does not either.
        queue.focus(b);
        assert!(queue.may_resize(a) && !queue.may_resize(b));
        queue.push(c, vec![1], refused).expect("fits");
        assert!(queue.may_resize(a) && !queue.may_resize(c));
        // Focused and typed: now it is b.
        queue.push(b, vec![1], refused).expect("fits");
        assert!(queue.may_resize(b) && !queue.may_resize(a));
        // The authority leaves: the focused client decides again, then anybody.
        queue.focus(a);
        queue.detach(b);
        assert!(queue.may_resize(a) && !queue.may_resize(c));
        queue.detach(a);
        assert!(queue.may_resize(c));
    }
}
