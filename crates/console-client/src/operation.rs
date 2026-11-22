//! Mutating requests that survive a lost connection (spec §7.5).
//!
//! "A request that the daemon has not acknowledged when the connection drops may or may not
//! have been applied; the client repeats it with the same operation ID." An [`Operation`] is
//! such a request together with its operation key: [`Client::perform`](crate::Client::perform)
//! sends it, and after a lost connection the caller connects again and performs the same
//! operation again. The daemon carries it out at most once and answers a repeat with the first
//! outcome.
//!
//! An operation has an operation ID of its own ([`Operation::new`]), or, for the high-rate
//! requests (`input`, `resize`, `set_pane_state`), a place in an [`OperationStream`] (client
//! protocol 2.1), so that the daemon remembers one stream instead of every request.
//!
//! Two limits keep a repeat from ever carrying the request out twice, and are checked before
//! anything is sent:
//!
//! * the daemon remembers an operation ID, and a stream after its last request, for
//!   [`IDEMPOTENCY_WINDOW`] (5 minutes) plus [`IDEMPOTENCY_MARGIN`]; an operation is repeated
//!   only while it is younger than the window minus the margin
//!   ([`ClientError::OperationExpired`]);
//! * it remembers them per daemon process; an operation is never sent to another daemon
//!   process than the first one it was sent to (another daemon instance ID, spec §7.2;
//!   [`ClientError::AnotherDaemon`]). For a sequenced operation this rule stands on its own:
//!   streams are never persisted, whatever becomes of plain operation IDs.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use console_protocol::client::{
    IDEMPOTENCY_MARGIN, IDEMPOTENCY_WINDOW, OperationId, OperationKey, SequencedId, StreamId,
    is_mutating, uses_sequence,
};
use console_protocol::common::handshake::DaemonInstanceId;
use console_protocol::common::{ErrorCode, RemoteError};

use crate::client::Request;
use crate::error::ClientError;

/// A mutating request with its operation key; see the module documentation.
#[derive(Debug)]
pub struct Operation {
    key: OperationKey,
    body: Request,
    created: Instant,
    /// The daemon process the operation was first sent to.
    daemon: Mutex<Option<DaemonInstanceId>>,
}

impl Operation {
    /// A new operation with a fresh operation ID.
    ///
    /// # Errors
    ///
    /// [`ClientError::Remote`] with `UNSUPPORTED` when `body` is not a mutating request (spec
    /// §7.5: only those carry an operation ID); nothing is sent.
    pub fn new(body: Request) -> Result<Operation, ClientError> {
        if !is_mutating(&body) {
            return Err(unsupported("only a mutating request carries an operation id"));
        }
        Ok(Operation::with_key(OperationKey::Unique(OperationId::new()), body))
    }

    fn with_key(key: OperationKey, body: Request) -> Operation {
        Operation { key, body, created: Instant::now(), daemon: Mutex::new(None) }
    }

    /// The operation key.
    #[must_use]
    pub fn key(&self) -> OperationKey {
        self.key
    }

    /// The operation ID: its own, or for a sequenced operation the one it carries to a daemon
    /// of client protocol 2.0 ([`SequencedId::as_operation_id`]).
    #[must_use]
    pub fn id(&self) -> OperationId {
        match self.key {
            OperationKey::Unique(id) => id,
            OperationKey::Sequenced(id) => id.as_operation_id(),
        }
    }

    /// The request.
    #[must_use]
    pub fn body(&self) -> &Request {
        &self.body
    }

    /// The daemon process the operation was first sent to, once it was.
    #[must_use]
    pub fn sent_to(&self) -> Option<DaemonInstanceId> {
        *self.daemon.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Checks that the operation may be sent to the daemon process `instance`, and records it
    /// as the one it goes to. An operation is repeated only while it is younger than the window
    /// minus its margin ([`IDEMPOTENCY_MARGIN`]): the daemon remembers it for the window plus the
    /// margin, so a repeat delivered late still finds it.
    pub(crate) fn claim(&self, instance: DaemonInstanceId) -> Result<(), ClientError> {
        let age = self.created.elapsed();
        if age >= IDEMPOTENCY_WINDOW - IDEMPOTENCY_MARGIN {
            return Err(ClientError::OperationExpired { age });
        }
        let mut daemon = self.daemon.lock().unwrap_or_else(PoisonError::into_inner);
        match *daemon {
            Some(first) if first != instance && !self.repeatable_in_another_daemon() => {
                Err(ClientError::AnotherDaemon)
            }
            _ => {
                *daemon = Some(instance);
                Ok(())
            }
        }
    }

    /// Whether another daemon process (another instance ID) may get this operation again. Each
    /// kind of key has its own rule, so that a change to one never relaxes the other.
    fn repeatable_in_another_daemon(&self) -> bool {
        match self.key {
            // Never: a stream lives in one daemon process's memory and is never persisted, so a
            // new process cannot know whether the request was carried out (keystrokes, Enter, a
            // paste would be typed twice). The caller starts a new stream there.
            OperationKey::Sequenced(_) => false,
            // Not today: the daemon remembers operation IDs in its process only. A daemon that
            // keeps them across restarts may allow it; only this arm changes then.
            OperationKey::Unique(_) => false,
        }
    }

    /// The same operation, created `age` ago (tests of the window); `None` when the
    /// monotonic clock does not reach back that far (a machine that started moments ago).
    #[cfg(test)]
    pub(crate) fn aged(mut self, age: std::time::Duration) -> Option<Operation> {
        self.created = Instant::now().checked_sub(age)?;
        Some(self)
    }
}

fn unsupported(why: &str) -> ClientError {
    ClientError::Remote(RemoteError::new(ErrorCode::Unsupported, why))
}

/// A stream of sequenced operations (client protocol 2.1, spec §7.5): `input`, `resize`, and
/// `set_pane_state` requests numbered 1, 2, 3, … in the order they are created. The daemon
/// remembers only the stream's last request carried out and its answer.
///
/// The rules that make a repeat safe, which the daemon enforces by refusing (`UNSUPPORTED`,
/// nothing carried out) what breaks them:
///
/// * perform the operations of one stream in the order they were created, each once it was
///   created, and one at a time: the next one only after the one before has its answer;
/// * after a lost connection, perform the operation that has no answer again before the next;
/// * a stream belongs to one daemon process: after a reconnect to another daemon instance an
///   unanswered operation is never repeated ([`ClientError::AnotherDaemon`]), and the requests
///   that follow go on a new stream; after a refused skipped counter, too.
///
/// Requests that need not be repeated go through [`Client::request`](crate::Client::request),
/// which numbers them on the connection's own stream. Several streams may be used at once, for
/// example one per pane.
#[derive(Debug)]
pub struct OperationStream {
    id: StreamId,
    next: AtomicU64,
}

impl OperationStream {
    /// A new stream; its first operation is number 1.
    #[must_use]
    pub fn new() -> Self {
        Self { id: StreamId::new(), next: AtomicU64::new(1) }
    }

    /// The stream ID.
    #[must_use]
    pub fn id(&self) -> StreamId {
        self.id
    }

    /// The stream's next operation, carrying `body`.
    ///
    /// # Errors
    ///
    /// [`ClientError::Remote`] with `UNSUPPORTED` when `body` is not `input`, `resize`, or
    /// `set_pane_state`; nothing is numbered.
    pub fn operation(&self, body: Request) -> Result<Operation, ClientError> {
        if !uses_sequence(&body) {
            return Err(unsupported("only input, resize, and pane state are sequenced"));
        }
        let counter = self.next.fetch_add(1, Ordering::Relaxed);
        let key = OperationKey::Sequenced(SequencedId { stream: self.id, counter });
        Ok(Operation::with_key(key, body))
    }
}

impl Default for OperationStream {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use console_protocol::client::pb;

    use super::*;

    fn stop() -> Request {
        Request::StopDaemon(pb::StopDaemon { force: false, hand_over: false })
    }

    #[test]
    fn only_a_mutating_request_is_an_operation() {
        let status = Operation::new(Request::DaemonStatus(pb::DaemonStatus {}));
        assert!(matches!(status, Err(ClientError::Remote(e)) if e.code == ErrorCode::Unsupported));
        let operation = Operation::new(stop()).unwrap();
        assert_eq!(operation.body(), &stop());
        assert!(matches!(operation.key(), OperationKey::Unique(id) if id == operation.id()));
        assert_ne!(operation.id(), Operation::new(stop()).unwrap().id(), "every one is new");
    }

    #[test]
    fn a_stream_numbers_its_operations_in_order() {
        let stream = OperationStream::new();
        let input = || Request::Input(pb::Input::default());
        let keys: Vec<OperationKey> =
            (0..3).map(|_| stream.operation(input()).unwrap().key()).collect();
        for (counter, key) in (1..).zip(keys) {
            assert_eq!(key, OperationKey::Sequenced(SequencedId { stream: stream.id(), counter }));
        }
        let resize = stream.operation(Request::Resize(pb::Resize::default())).unwrap();
        assert!(matches!(resize.key(), OperationKey::Sequenced(id) if id.counter == 4));
        assert!(matches!(stream.operation(stop()), Err(ClientError::Remote(_))));
        let next = stream.operation(input()).unwrap();
        assert!(matches!(next.key(), OperationKey::Sequenced(id) if id.counter == 5), "no gap");
        assert_ne!(OperationStream::new().id(), stream.id());
    }

    #[test]
    fn an_operation_goes_to_one_daemon_process_only() {
        let operation = Operation::new(stop()).unwrap();
        let (first, second) = (DaemonInstanceId::new(), DaemonInstanceId::new());
        assert_eq!(operation.sent_to(), None);
        operation.claim(first).unwrap();
        operation.claim(first).unwrap();
        assert_eq!(operation.sent_to(), Some(first));
        assert!(matches!(operation.claim(second), Err(ClientError::AnotherDaemon)));
        assert_eq!(operation.sent_to(), Some(first), "the first daemon stays recorded");
    }

    #[test]
    fn a_sequenced_operation_is_never_repeated_in_another_daemon_process() {
        // A stream lives in one daemon process's memory: another process cannot know whether
        // the keystroke was typed. This holds whatever the rule for operation IDs becomes.
        let stream = OperationStream::new();
        let operation = stream.operation(Request::Input(pb::Input::default())).unwrap();
        assert!(!operation.repeatable_in_another_daemon());
        let (first, second) = (DaemonInstanceId::new(), DaemonInstanceId::new());
        operation.claim(first).unwrap();
        operation.claim(first).unwrap();
        assert!(matches!(operation.claim(second), Err(ClientError::AnotherDaemon)));
        assert_eq!(operation.sent_to(), Some(first));
    }

    #[test]
    fn an_operation_is_repeated_only_well_inside_the_window() {
        // The daemon remembers for the window plus the margin; a client repeats only while an
        // operation is younger than the window minus the margin, so a late repeat still finds it.
        let instance = DaemonInstanceId::new();
        let limit = IDEMPOTENCY_WINDOW - IDEMPOTENCY_MARGIN;
        let aged = |age| Operation::new(stop()).unwrap().aged(age);
        let (Some(young), Some(old)) = (aged(limit - Duration::from_secs(1)), aged(limit)) else {
            println!("SKIP: the monotonic clock of this machine does not reach back 5 minutes");
            return;
        };
        young.claim(instance).unwrap();
        match old.claim(instance) {
            Err(ClientError::OperationExpired { age }) => assert!(age >= limit),
            other => panic!("expected the operation to be expired, got {other:?}"),
        }
        assert_eq!(old.sent_to(), None, "nothing was sent");
        assert_eq!(IDEMPOTENCY_MARGIN, Duration::from_secs(30));
    }
}
