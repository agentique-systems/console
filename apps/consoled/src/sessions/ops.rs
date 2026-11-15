//! Idempotency keys of mutating requests (spec §6.5 "Reliability"; the rule on
//! `ClientFrame.operation_id`, contract C-1.5).
//!
//! A key is a 16-byte value chosen by the client. The outcome of a request that carried one
//! and **succeeded** is remembered; a request that repeats the key is not carried out again
//! and gets the remembered reply. A request that was refused changed nothing and is not
//! remembered: a retry with the same key tries again.
//!
//! What is remembered, and for how long: every key for at least [`MIN_AGE`], and the
//! [`MIN_KEYS`] most recent keys for longer, until newer keys push them out. The log never
//! holds more than [`MAX_KEYS`] keys; a request with a new key that would need more (more
//! than about 270 keyed requests a second, for a minute) is refused with `QUOTA_EXCEEDED`
//! rather than forgetting a key too early. So that one client cannot take the whole table
//! (and lock every other client out of keyed requests for a minute), a connection holds at
//! most [`MAX_KEYS_PER_CONNECTION`] of the keys; beyond that its new keys are refused, and
//! nobody else's.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use console_domain::TerminalSessionId;
use console_protocol::RemoteError;
use console_protocol::pb;
use tokio::time::Instant;

/// How long every key is remembered at least (C-1.5: "at least 60 seconds each").
pub const MIN_AGE: Duration = Duration::from_secs(60);
/// How many of the most recent keys are remembered beyond [`MIN_AGE`] (C-1.5: "at least the
/// 1,024 most recent keys").
pub const MIN_KEYS: usize = 1024;
/// The most keys the log holds (about 100 bytes each).
pub const MAX_KEYS: usize = 16 * 1024;
/// The most keys of [`MAX_KEYS`] that the requests of one connection may hold.
pub const MAX_KEYS_PER_CONNECTION: usize = 4 * 1024;

/// The length of a key.
pub const KEY_LEN: usize = 16;

/// The kinds of request a key applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    /// `SessionCreate`.
    Create,
    /// `SessionInput`.
    Input,
    /// `SessionTerminate`.
    Terminate,
}

/// What a request with a key did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The session that was created.
    Created(TerminalSessionId),
    /// The input's place in the session's order.
    Input(u64),
    /// The termination was requested.
    Terminated,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    /// The connection whose request created the key.
    owner: u64,
    kind: OpKind,
    /// The session the request named; `None` for a create.
    session: Option<TerminalSessionId>,
    outcome: Outcome,
}

/// The remembered keys of one daemon process, across all its connections.
#[derive(Debug, Default)]
pub struct OperationLog {
    entries: HashMap<[u8; KEY_LEN], Entry>,
    /// Keys in the order they were remembered, with the time.
    order: VecDeque<([u8; KEY_LEN], Instant)>,
    /// Keys held per connection.
    held: HashMap<u64, usize>,
}

/// What [`OperationLog::check`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// The request carries no key: carry it out, remember nothing.
    NoKey,
    /// A new key: carry the request out, then [`OperationLog::remember`] the outcome.
    New([u8; KEY_LEN]),
    /// The key was seen with this outcome: answer with it, do nothing.
    Repeat(Outcome),
}

impl OperationLog {
    /// Keys remembered right now.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no key is remembered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Forgets the keys that are older than [`MIN_AGE`] and not among the [`MIN_KEYS`] most
    /// recent ones.
    fn prune(&mut self, now: Instant) {
        while self.order.len() > MIN_KEYS {
            let Some((key, at)) = self.order.front().copied() else { break };
            if now.saturating_duration_since(at) < MIN_AGE {
                break;
            }
            self.order.pop_front();
            if let Some(entry) = self.entries.remove(&key)
                && let Some(held) = self.held.get_mut(&entry.owner)
            {
                *held -= 1;
                if *held == 0 {
                    self.held.remove(&entry.owner);
                }
            }
        }
    }

    /// Looks a request's key up (C-1.5).
    ///
    /// # Errors
    ///
    /// `INVALID_REQUEST` for a key that is neither empty nor 16 bytes, and for a key that was
    /// used with another kind of request or another session. `QUOTA_EXCEEDED` for a new key
    /// when the log is full of keys that must still be remembered, or when `conn` holds its
    /// share of them already.
    pub fn check(
        &mut self,
        conn: u64,
        key: &[u8],
        kind: OpKind,
        session: Option<TerminalSessionId>,
    ) -> Result<Check, RemoteError> {
        if key.is_empty() {
            return Ok(Check::NoKey);
        }
        let Ok(key) = <[u8; KEY_LEN]>::try_from(key) else {
            return Err(RemoteError::invalid_request(format!(
                "operation_id must be empty or {KEY_LEN} bytes, not {}",
                key.len()
            )));
        };
        self.prune(Instant::now());
        match self.entries.get(&key) {
            Some(entry) if entry.kind == kind && entry.session == session => {
                Ok(Check::Repeat(entry.outcome))
            }
            Some(_) => Err(RemoteError::invalid_request(
                "operation_id was already used for another request",
            )),
            None if self.entries.len() >= MAX_KEYS => Err(RemoteError::new(
                pb::ErrorCode::QuotaExceeded,
                "too many operation ids in the last minute; retry later",
            )),
            None if self.held.get(&conn).copied().unwrap_or(0) >= MAX_KEYS_PER_CONNECTION => {
                Err(RemoteError::new(
                    pb::ErrorCode::QuotaExceeded,
                    "this connection used too many operation ids in the last minute; retry later",
                ))
            }
            None => Ok(Check::New(key)),
        }
    }

    /// Remembers the outcome of a request that was carried out with a new key.
    pub fn remember(
        &mut self,
        conn: u64,
        key: [u8; KEY_LEN],
        kind: OpKind,
        session: Option<TerminalSessionId>,
        outcome: Outcome,
    ) {
        if self.entries.insert(key, Entry { owner: conn, kind, session, outcome }).is_none() {
            self.order.push_back((key, Instant::now()));
            *self.held.entry(conn).or_default() += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u32) -> [u8; KEY_LEN] {
        let mut key = [0; KEY_LEN];
        key[..4].copy_from_slice(&n.to_be_bytes());
        key
    }

    #[test]
    fn a_repeated_key_gets_the_remembered_outcome() {
        let mut log = OperationLog::default();
        let session = TerminalSessionId::new();
        assert_eq!(log.check(1, &[], OpKind::Input, Some(session)).unwrap(), Check::NoKey);
        let Check::New(k) = log.check(1, &key(1), OpKind::Input, Some(session)).unwrap() else {
            panic!("a new key")
        };
        log.remember(1, k, OpKind::Input, Some(session), Outcome::Input(9));
        assert_eq!(
            log.check(1, &key(1), OpKind::Input, Some(session)).unwrap(),
            Check::Repeat(Outcome::Input(9))
        );
    }

    #[test]
    fn a_key_reused_for_another_request_or_of_another_length_is_invalid() {
        let mut log = OperationLog::default();
        let (a, b) = (TerminalSessionId::new(), TerminalSessionId::new());
        log.remember(1, key(1), OpKind::Input, Some(a), Outcome::Input(1));
        let invalid = |result: Result<Check, RemoteError>| {
            assert_eq!(result.unwrap_err().code, pb::ErrorCode::InvalidRequest);
        };
        invalid(log.check(1, &key(1), OpKind::Input, Some(b)));
        invalid(log.check(1, &key(1), OpKind::Terminate, Some(a)));
        invalid(log.check(1, &key(1), OpKind::Create, None));
        invalid(log.check(1, &[1; 15], OpKind::Create, None));
        invalid(log.check(1, &[1; 17], OpKind::Create, None));
    }

    #[tokio::test(start_paused = true)]
    async fn keys_expire_after_a_minute_once_more_recent_ones_exist() {
        let mut log = OperationLog::default();
        let session = TerminalSessionId::new();
        log.remember(1, key(0), OpKind::Terminate, Some(session), Outcome::Terminated);
        // Alone, the oldest key stays however old it is.
        tokio::time::advance(MIN_AGE * 10).await;
        let repeat = Check::Repeat(Outcome::Terminated);
        assert_eq!(log.check(1, &key(0), OpKind::Terminate, Some(session)).unwrap(), repeat);
        // With MIN_KEYS newer keys it is forgotten once it is older than MIN_AGE.
        for n in 1..=MIN_KEYS as u32 {
            log.remember(1, key(n), OpKind::Terminate, Some(session), Outcome::Terminated);
        }
        assert_eq!(
            log.check(1, &key(0), OpKind::Terminate, Some(session)).unwrap(),
            Check::New(key(0))
        );
        assert_eq!(log.len(), MIN_KEYS);
        // Young keys are never forgotten, however many there are: the log refuses instead.
        for n in 0..MAX_KEYS as u32 {
            let conn = 10 + u64::from(n) / MAX_KEYS_PER_CONNECTION as u64;
            log.remember(conn, key(100_000 + n), OpKind::Create, None, Outcome::Terminated);
        }
        let full = log.check(1, &key(999_999), OpKind::Create, None).unwrap_err();
        assert_eq!(full.code, pb::ErrorCode::QuotaExceeded);
        assert_eq!(
            log.check(1, &key(100_000), OpKind::Create, None).unwrap(),
            Check::Repeat(Outcome::Terminated)
        );
        // A minute later the old ones make room again.
        tokio::time::advance(MIN_AGE).await;
        assert_eq!(
            log.check(1, &key(999_999), OpKind::Create, None).unwrap(),
            Check::New(key(999_999))
        );
        assert_eq!(log.len(), MIN_KEYS);
    }

    /// Review finding 7: one connection cannot take the table from the others.
    #[tokio::test(start_paused = true)]
    async fn one_connection_holds_at_most_its_share_of_the_keys() {
        let mut log = OperationLog::default();
        for n in 0..MAX_KEYS_PER_CONNECTION as u32 {
            let Check::New(k) = log.check(7, &key(n), OpKind::Create, None).unwrap() else {
                panic!("a new key")
            };
            log.remember(7, k, OpKind::Create, None, Outcome::Terminated);
        }
        let refused = log.check(7, &key(999_999), OpKind::Create, None).unwrap_err();
        assert_eq!(refused.code, pb::ErrorCode::QuotaExceeded);
        // Another connection is not affected, and repeats of the client's keys still work,
        // also from its next connection.
        assert_eq!(
            log.check(8, &key(999_999), OpKind::Create, None).unwrap(),
            Check::New(key(999_999))
        );
        assert_eq!(
            log.check(9, &key(5), OpKind::Create, None).unwrap(),
            Check::Repeat(Outcome::Terminated)
        );
        // A minute later its old keys make room.
        for n in 0..MIN_KEYS as u32 {
            log.remember(8, key(500_000 + n), OpKind::Create, None, Outcome::Terminated);
        }
        tokio::time::advance(MIN_AGE).await;
        for n in 0..MIN_KEYS as u32 {
            log.remember(8, key(600_000 + n), OpKind::Create, None, Outcome::Terminated);
        }
        assert_eq!(
            log.check(7, &key(999_998), OpKind::Create, None).unwrap(),
            Check::New(key(999_998))
        );
    }
}
