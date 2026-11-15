//! The thread-safe handle of a session (spec §6.2, §6.3, §4.5).

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use console_domain::TerminalSessionId;

use super::engine::EngineAccess;
use super::types::{ClientId, InputSeq, SessionError, SessionInfo, SessionSink, SessionStats};
use super::worker::{EngineCall, PendingResize, Shared};

/// The result of a [`SessionHandle::call`], when the session's worker has run it.
#[derive(Debug)]
pub struct EngineReply<R> {
    result: Receiver<Result<R, SessionError>>,
}

impl<R> EngineReply<R> {
    /// Waits up to `timeout` for the call to have run on the session's worker.
    ///
    /// * `Ok(value)`: what the closure returned.
    /// * [`SessionError::EngineCallPanicked`]: the closure panicked. The session carries on.
    /// * [`SessionError::Removed`]: the session was removed before the call ran.
    /// * [`SessionError::Timeout`]: not yet; wait again.
    pub fn wait(&self, timeout: Duration) -> Result<R, SessionError> {
        match self.result.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(SessionError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(SessionError::Removed),
        }
    }
}

/// A session, as seen from any thread. Cheap to clone; every method returns at once: a
/// request is checked, queued for the session's own threads, and the outcome arrives through
/// the session's [`SessionSink`](super::SessionSink).
///
/// **A handle is not the session** (spec §4.5 invariant): dropping the last one changes
/// nothing. A session ends when its program exits, when [`terminate`](Self::terminate) is
/// called, or when its runtime shuts down; it is forgotten only by [`remove`](Self::remove).
#[derive(Clone)]
pub struct SessionHandle {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle").field("id", &self.shared.id).finish()
    }
}

impl SessionHandle {
    pub(crate) fn new(shared: Arc<Shared>) -> SessionHandle {
        SessionHandle { shared }
    }

    /// The session's id.
    pub fn id(&self) -> TerminalSessionId {
        self.shared.id
    }

    /// Queues `bytes` as one input of `client` and returns its place in the session's single
    /// input order (spec §6.3). The bytes of one call reach the PTY contiguously; calls of
    /// one client reach it in the order they were made.
    ///
    /// Refused, with nothing queued and nothing dropped, when the queue has no room
    /// ([`SessionError::InputQueueFull`]; try again), when the input can never fit
    /// ([`SessionError::InputTooLarge`]), and when the session takes no input any more
    /// ([`SessionError::NotRunning`]). Input for a session that is still `Creating` is
    /// accepted and written once the program runs.
    pub fn input(&self, client: ClientId, bytes: Vec<u8>) -> Result<InputSeq, SessionError> {
        if self.shared.inbox().removed {
            return Err(SessionError::Removed);
        }
        self.shared
            .input
            .push(client, bytes, || SessionError::NotRunning { state: self.shared.info().state })
    }

    /// Asks for a terminal size (spec §6.3). Only the size authority's request applies
    /// ([`SessionError::NotSizeAuthority`] otherwise); it is clamped
    /// ([`SessionLimits::clamp_size`](super::SessionLimits::clamp_size)) and debounced: the
    /// last request within [`resize_debounce`](super::SessionLimits::resize_debounce) of the
    /// first one wins, and one resize is applied, to the PTY and then to the engine.
    pub fn resize(&self, client: ClientId, cols: u16, rows: u16) -> Result<(), SessionError> {
        let state = self.shared.info().state;
        if state.is_terminal() {
            return Err(SessionError::NotRunning { state });
        }
        if !self.shared.input.may_resize(client) {
            return Err(SessionError::NotSizeAuthority);
        }
        let size = self.shared.limits.clamp_size((cols, rows));
        let mut inbox = self.shared.inbox();
        if inbox.removed {
            return Err(SessionError::Removed);
        }
        let due = match inbox.resize {
            Some(pending) => pending.due,
            None => Instant::now() + self.shared.limits.resize_debounce,
        };
        inbox.resize = Some(PendingResize { size, due });
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// `client` focused the session. The client that types while it has the focus becomes
    /// the size authority (spec §6.3).
    pub fn focus(&self, client: ClientId) {
        self.shared.input.focus(client);
    }

    /// `client` is gone (its connection closed): it no longer has the focus or the size
    /// authority. The session itself is not affected (spec §4.5).
    pub fn detach(&self, client: ClientId) {
        self.shared.input.detach(client);
    }

    /// Ends the session's processes (spec §4.5 "Terminate session", §6.6). Without `force`:
    /// the graceful end, followed by the forced one if the session has not ended after
    /// [`terminate_grace`](super::SessionLimits::terminate_grace). With `force`: the forced
    /// end at once, also for a session that is already terminating. The session becomes
    /// `Terminating`, then `Exited` when its output has been read to the end.
    pub fn terminate(&self, force: bool) -> Result<(), SessionError> {
        let state = self.shared.info().state;
        if state.is_terminal() {
            return Err(SessionError::NotRunning { state });
        }
        let mut inbox = self.shared.inbox();
        if inbox.removed {
            return Err(SessionError::Removed);
        }
        inbox.terminate = Some(force || inbox.terminate.unwrap_or(false));
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Runs `call` on the session's worker thread with the engine: subscribing, fetching
    /// rows, evicting. Calls run in the order they were made, between parse turns. The
    /// engine stays readable after the session has exited or failed, until it is removed.
    ///
    /// A call that is still waiting when the session is removed is dropped without being
    /// run; a caller that waits for a result sees its channel close. A call that panics is
    /// caught (the session carries on untouched); [`call`](Self::call) reports that as a
    /// typed error.
    pub fn with_engine(&self, call: EngineCall) -> Result<(), SessionError> {
        let mut inbox = self.shared.inbox();
        if inbox.removed {
            return Err(SessionError::Removed);
        }
        if inbox.calls.len() >= self.shared.limits.max_engine_calls {
            return Err(SessionError::Busy);
        }
        inbox.calls.push_back(call);
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Like [`with_engine`](Self::with_engine), with a typed result: the closure's value, or
    /// the error that says why there is none. A closure that panics does not end the session
    /// and does not disturb it: the panic is caught on the worker, counted
    /// ([`SessionStats::engine_call_panics`]), logged once without content, and reported here
    /// as [`SessionError::EngineCallPanicked`].
    pub fn call<R: Send + 'static>(
        &self,
        call: impl FnOnce(&mut dyn EngineAccess) -> R + Send + 'static,
    ) -> Result<EngineReply<R>, SessionError> {
        let (sender, result) = sync_channel(1);
        self.with_engine(Box::new(move |engine| {
            match catch_unwind(AssertUnwindSafe(|| call(engine))) {
                Ok(value) => {
                    let _ = sender.send(Ok(value));
                }
                Err(panic) => {
                    let _ = sender.send(Err(SessionError::EngineCallPanicked));
                    // The worker counts and logs it like any other panic of a call.
                    resume_unwind(panic);
                }
            }
        }))?;
        Ok(EngineReply { result })
    }

    /// Puts `sink` in the place of the session's sink. The new sink first gets one
    /// [`SessionSink::on_attach`] call with the engine and the current state (the full
    /// resynchronisation), then everything from there on. This is how a session whose sink
    /// panicked ([`SessionInfo::sink_failed`]) is given a working one again; the old sink is
    /// dropped on the worker.
    pub fn attach_sink(&self, sink: Box<dyn SessionSink>) -> Result<(), SessionError> {
        let mut inbox = self.shared.inbox();
        if inbox.removed {
            return Err(SessionError::Removed);
        }
        inbox.new_sink = Some(sink);
        drop(inbox);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// How many processes the session's containment holds right now, where the platform can
    /// count them (`console_pty::Pty::process_count`): on Windows the processes in the
    /// session's Job Object, so more than one means that the shell has something running
    /// (spec §4.5: "confirm if a foreground process other than the shell is running").
    /// `None` when the session holds no pseudoterminal, and where nothing can be counted.
    pub fn process_count(&self) -> Option<u32> {
        let pty = self.shared.pty().clone()?;
        pty.process_count().ok().flatten()
    }

    /// The session's current state. After a removal: the last one.
    pub fn info(&self) -> SessionInfo {
        self.shared.info().clone()
    }

    /// The session's counters.
    pub fn stats(&self) -> SessionStats {
        let input = self.shared.input.counters();
        let inbox = self.shared.inbox();
        SessionStats {
            bytes_read: inbox.bytes_read,
            bytes_parsed: inbox.bytes_parsed,
            unparsed_bytes: inbox.unparsed,
            unparsed_peak: inbox.unparsed_peak,
            reader_pauses: inbox.reader_pauses,
            reader_paused: inbox.reader_paused,
            parse_turns: inbox.parse_turns,
            work_units: inbox.work_units,
            max_turn_work: inbox.max_turn_work,
            memory_bytes: inbox.memory_bytes,
            engine_call_panics: inbox.engine_call_panics,
            slow_sink_calls: inbox.slow_sink_calls,
            inputs_accepted: input.accepted,
            inputs_written: input.written,
            input_queued_bytes: input.queued_bytes,
            reply_queued_bytes: input.reply_bytes,
            reply_bytes_written: input.reply_bytes_written,
            worker_wakeups: inbox.worker_wakeups,
            reader_wakeups: inbox.reader_wakeups,
            writer_wakeups: input.wakeups,
        }
    }

    /// Forgets a session that has no process any more (`Exited`, `Failed`, or `Lost`): its
    /// engine and history are dropped and its worker thread ends (spec §4.5 "Remove surface
    /// requires its resource to be exited"). A session that still runs is refused with
    /// [`SessionError::StillRunning`]. Removing twice is not an error.
    pub fn remove(&self) -> Result<(), SessionError> {
        if !self.shared.info().state.is_terminal() {
            return Err(SessionError::StillRunning);
        }
        self.shared.inbox().remove = true;
        self.shared.wake.notify_one();
        Ok(())
    }
}
