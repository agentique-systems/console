//! Durable operation IDs (spec §7.5 "idempotent within 5 minutes, across reconnects";
//! ADR-112 item 4).
//!
//! The answer to a mutating request carried out under an operation ID of its own is recorded
//! with the ID in the store transaction of the request's change ([`record`]), so the change and
//! the record are durable together or not at all. A daemon that starts loads the records
//! younger than [`DURABLE_WINDOW`] ([`DurableOperations::load`]), and answers a repeat of one of
//! those IDs the way the daemon before it did instead of carrying the request out again
//! ([`DurableOperations::repeat`]). The store forgets records older than the window in the
//! same transactions. Sequenced IDs (input, resize, pane state) are never recorded: a stream
//! belongs to one daemon process (client protocol 2.1), and they come at a high rate.

use std::collections::HashMap;
use std::time::Duration;

use console_domain::time::Timestamp;
use console_protocol::client::{IDEMPOTENCY_MARGIN, IDEMPOTENCY_WINDOW, OperationId, pb};
use console_protocol::common::{ErrorCode, RemoteError};
use console_store::OperationRecord;
use prost::Message as _;
use tokio::time::Instant;

use crate::ops::{Answer, Request};
use crate::storage::Write;

/// How long an operation is remembered: the idempotency window and the margin for a repeat
/// delivered late, as in memory (`crate::ops::OperationLog`).
pub const DURABLE_WINDOW: Duration =
    Duration::from_secs(IDEMPOTENCY_WINDOW.as_secs() + IDEMPOTENCY_MARGIN.as_secs());

/// The kind of a request as recorded: its field number in `ClientMessage.body`.
#[must_use]
pub fn request_kind(request: &Request) -> u32 {
    let encoded =
        pb::ClientMessage { request_id: 0, operation_id: Vec::new(), body: Some(request.clone()) }
            .encode_to_vec();
    // The only field present is the body; its key is the first varint.
    prost::encoding::decode_varint(&mut encoded.as_slice())
        .ok()
        .and_then(|key| u32::try_from(key >> 3).ok())
        .unwrap_or(0)
}

/// The write that records the answer to a request carried out under `id` at `now`, and
/// forgets what is older than the window.
#[must_use]
pub fn record(id: OperationId, request: &Request, answer: &Answer, now: Timestamp) -> Write {
    let answer = pb::ServerMessage { request_id: 0, body: Some(answer.clone()) }.encode_to_vec();
    let record =
        OperationRecord { id: id.to_bytes(), kind: request_kind(request), answer, at: now };
    Write::Operation(record, forget_before(now))
}

/// The time before which records are forgotten.
fn forget_before(now: Timestamp) -> Timestamp {
    let window = u64::try_from(DURABLE_WINDOW.as_millis()).unwrap_or(u64::MAX);
    Timestamp(now.0.saturating_sub(window))
}

/// The time from which records are loaded at `now`.
#[must_use]
pub fn load_since(now: Timestamp) -> Timestamp {
    forget_before(now)
}

impl super::Hub {
    /// Loads the operations the daemon before this one answered within the window, read from
    /// the store at start ([`load_since`]).
    pub fn load_operations(&mut self, records: Vec<OperationRecord>) {
        if let Some(core) = self.core.as_mut() {
            let now = crate::notebook::Now::current();
            core.durable = DurableOperations::load(records, now.wall, now.mono);
        }
    }
}

#[derive(Debug, Clone)]
struct Loaded {
    kind: u32,
    answer: Answer,
    expires: Instant,
}

/// The operations a daemon before this one answered within the window.
#[derive(Debug, Default)]
pub struct DurableOperations {
    loaded: HashMap<OperationId, Loaded>,
    /// When the last of them expires.
    until: Option<Instant>,
}

impl DurableOperations {
    /// The records loaded from the store at start (`now`: the wall clock and the monotonic
    /// clock at the same instant). A record whose answer cannot be read is skipped.
    #[must_use]
    pub fn load(records: Vec<OperationRecord>, wall: Timestamp, mono: Instant) -> Self {
        let mut loaded = HashMap::new();
        let mut until = None;
        for record in records {
            let age = Duration::from_millis(wall.0.saturating_sub(record.at.0));
            let Some(left) = DURABLE_WINDOW.checked_sub(age).filter(|left| !left.is_zero()) else {
                continue;
            };
            let answer = match pb::ServerMessage::decode(record.answer.as_slice()) {
                Ok(pb::ServerMessage { body: Some(answer), .. }) => answer,
                _ => {
                    tracing::warn!("a recorded operation answer cannot be read; skipped");
                    continue;
                }
            };
            let expires = mono + left;
            until = until.max(Some(expires));
            loaded.insert(
                OperationId::from_bytes(record.id),
                Loaded { kind: record.kind, answer, expires },
            );
        }
        if !loaded.is_empty() {
            tracing::info!(operations = loaded.len(), "operations of the daemon before loaded");
        }
        Self { loaded, until }
    }

    /// How many are remembered.
    #[cfg(test)]
    #[must_use]
    pub fn len(&self) -> usize {
        self.loaded.len()
    }

    /// Whether none is.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.loaded.is_empty()
    }

    /// The answer the daemon before gave under `id`, if it did within the window: `Err` when
    /// the ID was used with another kind of request.
    pub fn repeat(
        &mut self,
        id: OperationId,
        request: &Request,
        now: Instant,
    ) -> Option<Result<Answer, RemoteError>> {
        if self.until.is_some_and(|until| until <= now) {
            self.loaded.clear();
            self.until = None;
        }
        let loaded = self.loaded.get(&id)?;
        if loaded.expires <= now {
            self.loaded.remove(&id);
            return None;
        }
        Some(if loaded.kind == request_kind(request) {
            Ok(loaded.answer.clone())
        } else {
            Err(RemoteError::new(
                ErrorCode::Unsupported,
                "the operation id was already used for another kind of request",
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rename(name: &str) -> Request {
        Request::RenameSurface(pb::RenameSurface {
            surface: vec![1; 16],
            title: name.into(),
            ..Default::default()
        })
    }

    #[test]
    fn a_recorded_answer_is_given_again_within_the_window_for_the_same_kind_only() {
        let id = OperationId::new();
        let answer = Answer::Done(pb::Done {});
        let Write::Operation(record, forget) =
            record(id, &rename("a"), &answer, Timestamp(1_000_000))
        else {
            panic!("an operation record")
        };
        assert_eq!(forget, Timestamp(1_000_000 - 330_000));
        assert_ne!(record.kind, 0);
        let other =
            OperationRecord { id: [7; 16], at: Timestamp(1_000_000 - 400_000), ..record.clone() };

        // Loaded a minute later: four and a half minutes are left; the old one is gone.
        let start = Instant::now();
        let mut durable = DurableOperations::load(vec![record, other], Timestamp(1_060_000), start);
        assert_eq!(durable.len(), 1);
        assert_eq!(durable.repeat(id, &rename("b"), start), Some(Ok(answer)));
        let stop = Request::StopDaemon(pb::StopDaemon { force: false, hand_over: false });
        assert_eq!(
            durable.repeat(id, &stop, start).map(|r| r.map_err(|e| e.code)),
            Some(Err(ErrorCode::Unsupported))
        );
        assert_eq!(durable.repeat(OperationId::new(), &rename("c"), start), None);
        let later = start + Duration::from_secs(270);
        assert_eq!(durable.repeat(id, &rename("b"), later), None, "expired");
        assert!(durable.is_empty());
    }

    #[test]
    fn kinds_are_field_numbers() {
        let stop = Request::StopDaemon(pb::StopDaemon { force: true, hand_over: false });
        assert_ne!(request_kind(&rename("a")), request_kind(&stop));
        assert_eq!(request_kind(&rename("a")), request_kind(&rename("b")));
    }
}
