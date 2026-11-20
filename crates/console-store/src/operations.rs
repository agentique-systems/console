//! Operation IDs of mutating requests and their answers (spec §7.5: "idempotent within 5
//! minutes, across reconnects"), durable, so that a daemon started after a crash answers a
//! repeated operation the way the one before it did instead of carrying it out twice
//! (`docs/decisions/ADR-112-daemon-write-order.md`).
//!
//! The daemon records an operation in the transaction that makes its change durable
//! ([`Txn::remember_operation`](crate::Txn::remember_operation)), so the change and the record
//! of its operation are durable together or not at all. Records older than the idempotency
//! window are pruned ([`Txn::prune_operations`](crate::Txn::prune_operations)); a new daemon
//! loads the others ([`Store::operations`](crate::Store::operations)). The store keeps the
//! request's kind and the encoded answer as the daemon gives them and does not read them; the
//! daemon bounds how many there are and how large (`consoled::ops`).

use console_domain::time::Timestamp;
use rusqlite::{Connection, params};

use crate::StoreError;

/// One operation as the daemon answered it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRecord {
    /// The client's operation ID.
    pub id: [u8; 16],
    /// The kind of request the ID was used with: its field number in `ClientMessage.body`.
    pub kind: u32,
    /// The answer, encoded by the daemon.
    pub answer: Vec<u8>,
    /// When the operation was answered.
    pub at: Timestamp,
}

fn sql_time(at: Timestamp) -> Result<i64, StoreError> {
    i64::try_from(at.0).map_err(|_| StoreError::invalid("operation", "time out of range"))
}

/// Records an operation. An ID that is recorded already is replaced: a client may reuse an ID
/// once the daemon has forgotten it, which can be before the record is pruned here (the
/// daemon's memory and the store prune on different clocks).
pub(crate) fn remember(tx: &Connection, record: &OperationRecord) -> Result<(), StoreError> {
    if record.kind == 0 {
        return Err(StoreError::invalid("operation", "no request kind"));
    }
    let added = tx
        .prepare_cached(
            "INSERT INTO operations (id, kind, answer, at_ms) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (id) DO UPDATE SET kind = excluded.kind, answer = excluded.answer, \
             at_ms = excluded.at_ms",
        )?
        .execute(params![record.id.as_slice(), record.kind, record.answer, sql_time(record.at)?])?;
    debug_assert_eq!(added, 1);
    Ok(())
}

/// Deletes the records of operations answered before `before`. Returns how many.
pub(crate) fn prune(tx: &Connection, before: Timestamp) -> Result<u64, StoreError> {
    let deleted = tx
        .prepare_cached("DELETE FROM operations WHERE at_ms < ?1")?
        .execute(params![sql_time(before)?])?;
    Ok(deleted as u64)
}

/// The operations answered at `since` or later, oldest first.
pub(crate) fn load(
    conn: &Connection,
    since: Timestamp,
) -> Result<Vec<OperationRecord>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT id, kind, answer, at_ms FROM operations WHERE at_ms >= ?1 ORDER BY at_ms, id",
    )?;
    let rows = statement.query_map(params![sql_time(since)?], |row| {
        Ok((
            row.get::<_, Vec<u8>>(0)?,
            row.get::<_, u32>(1)?,
            row.get::<_, Vec<u8>>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        let (id, kind, answer, at) = row?;
        let id = <[u8; 16]>::try_from(id.as_slice())
            .map_err(|_| StoreError::corrupt("operation", "an operation ID is not 16 bytes"))?;
        let at = u64::try_from(at)
            .map_err(|_| StoreError::corrupt("operation", "a time before 1970"))?;
        records.push(OperationRecord { id, kind, answer, at: Timestamp(at) });
    }
    Ok(records)
}
