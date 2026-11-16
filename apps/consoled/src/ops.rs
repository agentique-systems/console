//! Operation IDs of mutating requests (spec §7.5: "Mutating requests carry an operation ID and
//! are idempotent within 5 minutes, across reconnects").
//!
//! A mutating request carries a 16-byte [`OperationId`] chosen by the client
//! (`console_protocol::client::check_request`). The daemon carries such a request out at most
//! once: the first answer it gives under an ID (a reply or a typed error) is remembered for
//! [`IDEMPOTENCY_WINDOW`], and a request that repeats the ID within that time is not carried out
//! again but gets the same answer. That is what makes "repeat it with the same operation ID"
//! safe for a client that lost its connection before the answer arrived (spec §7.5).
//!
//! An ID is bound to the kind of request it was first used with; the same ID on another kind of
//! request is malformed (`UNSUPPORTED`).
//!
//! **Bounds.** The log never holds more than [`MAX_OPERATIONS`] IDs or [`MAX_ANSWER_BYTES`]
//! bytes of remembered answers. An ID younger than the window is never forgotten to make room:
//! a request with a new ID that would need more is refused with `QUOTA_EXCEEDED` and carried
//! out nowhere, so the client may try again later. One connection holds at most a quarter of
//! either bound ([`MAX_OPERATIONS_PER_CONNECTION`], [`MAX_ANSWER_BYTES_PER_CONNECTION`]), so a
//! single client cannot lock every other client out of mutating requests. The log is the
//! daemon's, not a connection's: a client that reconnects finds its IDs (spec §7.5 "across
//! reconnects").
//!
//! The log lives as long as the daemon process. A client that reconnects to another daemon
//! process (another daemon instance ID, spec §7.2) cannot rely on it; `console-client` does not
//! repeat an operation there.

use std::collections::{HashMap, VecDeque};
use std::mem::Discriminant;
use std::time::Duration;

use console_protocol::client::{IDEMPOTENCY_WINDOW, OperationId, pb};
use console_protocol::common::{ErrorCode, RemoteError};
use prost::Message as _;
use tokio::time::Instant;

use crate::hub::ConnId;

/// What a request is: one arm of `ClientMessage.body`.
pub type Request = pb::client_message::Body;
/// What a request is answered with: one arm of `ServerMessage.body`.
pub type Answer = pb::server_message::Body;

/// The most operation IDs the log holds *(tunable)*.
pub const MAX_OPERATIONS: usize = 16 * 1024;
/// The most bytes of remembered answers the log holds *(tunable)*.
pub const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;
/// The share of [`MAX_OPERATIONS`] one connection may hold.
pub const MAX_OPERATIONS_PER_CONNECTION: usize = MAX_OPERATIONS / 4;
/// The share of [`MAX_ANSWER_BYTES`] one connection may hold.
pub const MAX_ANSWER_BYTES_PER_CONNECTION: usize = MAX_ANSWER_BYTES / 4;

/// Bytes an entry counts beyond the encoded size of its answer: the ID, the bookkeeping.
const ENTRY_OVERHEAD: usize = 64;

#[derive(Debug, Clone)]
struct Entry {
    /// The connection whose request created the ID.
    owner: ConnId,
    kind: Discriminant<Request>,
    answer: Answer,
    /// What the entry counts against the byte bounds.
    bytes: usize,
}

/// What [`OperationLog::check`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
    /// A new ID: carry the request out, then [`OperationLog::remember`] its answer.
    New,
    /// The ID was answered before: send this answer again and do nothing else.
    Repeat(Box<Answer>),
}

/// What one connection holds of the log.
#[derive(Debug, Clone, Copy, Default)]
struct Held {
    operations: usize,
    bytes: usize,
}

/// The remembered operations of one daemon process, across all its connections.
#[derive(Debug)]
pub struct OperationLog {
    window: Duration,
    entries: HashMap<OperationId, Entry>,
    /// IDs in the order they were remembered, with the time.
    order: VecDeque<(OperationId, Instant)>,
    held: HashMap<ConnId, Held>,
    bytes: usize,
}

impl Default for OperationLog {
    fn default() -> Self {
        Self::with_window(IDEMPOTENCY_WINDOW)
    }
}

impl OperationLog {
    /// A log that remembers every ID for `window`.
    #[must_use]
    pub fn with_window(window: Duration) -> Self {
        Self {
            window,
            entries: HashMap::new(),
            order: VecDeque::new(),
            held: HashMap::new(),
            bytes: 0,
        }
    }

    /// IDs remembered right now.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no ID is remembered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Bytes of answers remembered right now.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Forgets the IDs that are at least the window old.
    fn prune(&mut self, now: Instant) {
        while let Some((id, at)) = self.order.front().copied() {
            if now.saturating_duration_since(at) < self.window {
                break;
            }
            self.order.pop_front();
            if let Some(entry) = self.entries.remove(&id) {
                self.bytes -= entry.bytes;
                if let Some(held) = self.held.get_mut(&entry.owner) {
                    held.operations -= 1;
                    held.bytes -= entry.bytes;
                    if held.operations == 0 {
                        self.held.remove(&entry.owner);
                    }
                }
            }
        }
    }

    /// Looks the operation ID of a request of connection `conn` up.
    ///
    /// # Errors
    ///
    /// `UNSUPPORTED` for an ID that was used with another kind of request. `QUOTA_EXCEEDED`
    /// for a new ID when the log, or `conn`'s share of it, is full of IDs that must still be
    /// remembered; nothing is carried out then.
    pub fn check(
        &mut self,
        conn: ConnId,
        id: OperationId,
        request: &Request,
    ) -> Result<Check, RemoteError> {
        self.prune(Instant::now());
        if let Some(entry) = self.entries.get(&id) {
            return if entry.kind == std::mem::discriminant(request) {
                Ok(Check::Repeat(Box::new(entry.answer.clone())))
            } else {
                Err(RemoteError::new(
                    ErrorCode::Unsupported,
                    "the operation id was already used for another kind of request",
                ))
            };
        }
        let held = self.held.get(&conn).copied().unwrap_or_default();
        if self.entries.len() >= MAX_OPERATIONS || self.bytes >= MAX_ANSWER_BYTES {
            return Err(RemoteError::new(
                ErrorCode::QuotaExceeded,
                "too many operations in the last minutes; retry later",
            ));
        }
        if held.operations >= MAX_OPERATIONS_PER_CONNECTION
            || held.bytes >= MAX_ANSWER_BYTES_PER_CONNECTION
        {
            return Err(RemoteError::new(
                ErrorCode::QuotaExceeded,
                "this connection made too many operations in the last minutes; retry later",
            ));
        }
        Ok(Check::New)
    }

    /// Remembers the answer of a request that was carried out under a new ID. An ID that is
    /// remembered already keeps its first answer.
    pub fn remember(&mut self, conn: ConnId, id: OperationId, request: &Request, answer: &Answer) {
        if self.entries.contains_key(&id) {
            return;
        }
        let encoded = pb::ServerMessage { request_id: 0, body: Some(answer.clone()) }.encoded_len();
        let bytes = encoded + ENTRY_OVERHEAD;
        let entry = Entry {
            owner: conn,
            kind: std::mem::discriminant(request),
            answer: answer.clone(),
            bytes,
        };
        self.entries.insert(id, entry);
        self.order.push_back((id, Instant::now()));
        self.bytes += bytes;
        let held = self.held.entry(conn).or_default();
        held.operations += 1;
        held.bytes += bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u32) -> OperationId {
        let mut bytes = [0; 16];
        bytes[..4].copy_from_slice(&n.to_be_bytes());
        OperationId::from_bytes(bytes)
    }

    fn stop(force: bool) -> Request {
        Request::StopDaemon(pb::StopDaemon { force })
    }

    fn stopping() -> Answer {
        Answer::DaemonStopping(pb::DaemonStopping { ending_kernels: Vec::new() })
    }

    fn refused() -> Answer {
        Answer::Error(RemoteError::new(ErrorCode::Busy, "kernel sessions are live").into())
    }

    fn create_workspace() -> Request {
        Request::CreateWorkspace(pb::CreateWorkspace { name: "w".into(), roots: Vec::new() })
    }

    #[test]
    fn a_repeated_id_gets_the_first_answer_whatever_it_was() {
        let mut log = OperationLog::default();
        assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::New);
        log.remember(1, id(1), &stop(false), &refused());
        // The first answer was an error: a repeat gets the same error, it is not tried again.
        assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(refused())));
        // Across connections too: the client reconnected.
        assert_eq!(log.check(2, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(refused())));
        // A second `remember` under the same ID does not replace the first answer.
        log.remember(2, id(1), &stop(false), &stopping());
        assert_eq!(log.check(2, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(refused())));
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn an_id_reused_for_another_kind_of_request_is_unsupported() {
        let mut log = OperationLog::default();
        log.remember(1, id(1), &stop(true), &stopping());
        let error = log.check(1, id(1), &create_workspace()).unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        // The same kind with other arguments is the same operation: the first answer stands.
        assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(stopping())));
    }

    #[tokio::test(start_paused = true)]
    async fn ids_are_remembered_for_the_whole_window_and_then_forgotten() {
        let mut log = OperationLog::default();
        assert_eq!(IDEMPOTENCY_WINDOW, Duration::from_secs(300), "spec §7.5: 5 minutes");
        log.remember(1, id(1), &stop(false), &stopping());
        tokio::time::advance(IDEMPOTENCY_WINDOW - Duration::from_millis(1)).await;
        assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::Repeat(Box::new(stopping())));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(log.check(1, id(1), &stop(false)).unwrap(), Check::New);
        assert!(log.is_empty());
        assert_eq!(log.bytes(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_log_refuses_new_ids_and_never_forgets_a_young_one() {
        let mut log = OperationLog::default();
        for n in 0..MAX_OPERATIONS as u32 {
            // Spread over the connections, so no share is the limit.
            let conn = u64::from(n) / MAX_OPERATIONS_PER_CONNECTION as u64;
            log.remember(conn, id(n), &stop(false), &stopping());
        }
        let full = log.check(99, id(999_999), &stop(false)).unwrap_err();
        assert_eq!(full.code, ErrorCode::QuotaExceeded);
        // What is remembered is still answered.
        assert_eq!(
            log.check(99, id(0), &stop(false)).unwrap(),
            Check::Repeat(Box::new(stopping()))
        );
        // Once the window has passed, the old IDs make room.
        tokio::time::advance(IDEMPOTENCY_WINDOW).await;
        assert_eq!(log.check(99, id(999_999), &stop(false)).unwrap(), Check::New);
        assert!(log.is_empty());
    }

    #[test]
    fn one_connection_holds_at_most_its_share() {
        let mut log = OperationLog::default();
        for n in 0..MAX_OPERATIONS_PER_CONNECTION as u32 {
            assert_eq!(log.check(7, id(n), &stop(false)).unwrap(), Check::New);
            log.remember(7, id(n), &stop(false), &stopping());
        }
        let refused = log.check(7, id(999_999), &stop(false)).unwrap_err();
        assert_eq!(refused.code, ErrorCode::QuotaExceeded);
        // Another connection is not affected, and repeats still work, also from it.
        assert_eq!(log.check(8, id(999_999), &stop(false)).unwrap(), Check::New);
        assert_eq!(log.check(8, id(5), &stop(false)).unwrap(), Check::Repeat(Box::new(stopping())));
    }

    #[test]
    fn large_answers_count_against_the_byte_bounds() {
        let mut log = OperationLog::default();
        let large =
            Answer::Error(RemoteError::new(ErrorCode::Unsupported, "x".repeat(64 * 1024)).into());
        let mut n = 0;
        while log.check(3, id(n), &stop(false)).is_ok() {
            log.remember(3, id(n), &stop(false), &large);
            n += 1;
        }
        assert!(log.bytes() >= MAX_ANSWER_BYTES_PER_CONNECTION);
        assert!(log.bytes() < MAX_ANSWER_BYTES_PER_CONNECTION + 70 * 1024);
        assert!((n as usize) < MAX_OPERATIONS_PER_CONNECTION, "the bytes were the bound");
        assert_eq!(log.check(4, id(n), &stop(false)).unwrap(), Check::New);
    }
}
