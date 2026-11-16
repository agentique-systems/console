//! Mutating requests that survive a lost connection (spec §7.5).
//!
//! "A request that the daemon has not acknowledged when the connection drops may or may not
//! have been applied; the client repeats it with the same operation ID." An [`Operation`] is
//! such a request together with its operation ID: [`Client::perform`](crate::Client::perform)
//! sends it, and after a lost connection the caller connects again and performs the same
//! operation again. The daemon carries it out at most once and answers a repeat with the first
//! outcome.
//!
//! Two limits keep a repeat from ever carrying the request out twice, and are checked before
//! anything is sent:
//!
//! * the daemon remembers an operation ID for [`IDEMPOTENCY_WINDOW`] (5 minutes); an older
//!   operation is not repeated ([`ClientError::OperationExpired`]);
//! * it remembers them per daemon process; an operation is never sent to another daemon
//!   process than the first one it was sent to (another daemon instance ID, spec §7.2;
//!   [`ClientError::AnotherDaemon`]).

use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use console_protocol::client::{IDEMPOTENCY_WINDOW, OperationId, is_mutating};
use console_protocol::common::handshake::DaemonInstanceId;
use console_protocol::common::{ErrorCode, RemoteError};

use crate::client::Request;
use crate::error::ClientError;

/// A mutating request with its operation ID; see the module documentation.
#[derive(Debug)]
pub struct Operation {
    id: OperationId,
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
            return Err(ClientError::Remote(RemoteError::new(
                ErrorCode::Unsupported,
                "only a mutating request carries an operation id",
            )));
        }
        Ok(Operation {
            id: OperationId::new(),
            body,
            created: Instant::now(),
            daemon: Mutex::new(None),
        })
    }

    /// The operation ID.
    #[must_use]
    pub fn id(&self) -> OperationId {
        self.id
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
    /// as the one it goes to.
    pub(crate) fn claim(&self, instance: DaemonInstanceId) -> Result<(), ClientError> {
        let age = self.created.elapsed();
        if age >= IDEMPOTENCY_WINDOW {
            return Err(ClientError::OperationExpired { age });
        }
        let mut daemon = self.daemon.lock().unwrap_or_else(PoisonError::into_inner);
        match *daemon {
            Some(first) if first != instance => Err(ClientError::AnotherDaemon),
            _ => {
                *daemon = Some(instance);
                Ok(())
            }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use console_protocol::client::pb;

    use super::*;

    fn stop() -> Request {
        Request::StopDaemon(pb::StopDaemon { force: false })
    }

    #[test]
    fn only_a_mutating_request_is_an_operation() {
        let status = Operation::new(Request::DaemonStatus(pb::DaemonStatus {}));
        assert!(matches!(status, Err(ClientError::Remote(e)) if e.code == ErrorCode::Unsupported));
        let operation = Operation::new(stop()).unwrap();
        assert_eq!(operation.body(), &stop());
        assert_ne!(operation.id(), Operation::new(stop()).unwrap().id(), "every one is new");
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
    fn an_operation_older_than_the_daemon_remembers_is_not_repeated() {
        let instance = DaemonInstanceId::new();
        let aged = |age| Operation::new(stop()).unwrap().aged(age);
        let (Some(young), Some(old)) =
            (aged(IDEMPOTENCY_WINDOW - Duration::from_secs(1)), aged(IDEMPOTENCY_WINDOW))
        else {
            println!("SKIP: the monotonic clock of this machine does not reach back 5 minutes");
            return;
        };
        young.claim(instance).unwrap();
        match old.claim(instance) {
            Err(ClientError::OperationExpired { age }) => assert!(age >= IDEMPOTENCY_WINDOW),
            other => panic!("expected the operation to be expired, got {other:?}"),
        }
        assert_eq!(old.sent_to(), None, "nothing was sent");
    }
}
