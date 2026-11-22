//! Stored forms of domain values (spec §2, §10.1).
//!
//! Entities are stored in their C-2.0 wire forms (`console.common.v1`, protobuf): one encoding
//! for the store and the protocols, validated by the contract's conversions on the way back.
//! Output sizes are left out of run and cell bodies: they are stored with the output streams.

use console_domain::clipboard::ClipboardPolicy;
use console_domain::document::{Cell, CellKind, SystemNotice};
use console_domain::output::{OutputRemoval, OutputSize};
use console_domain::run::{Run, RunMarks};
use console_protocol::common::{WireId, pb};
use prost::Message;

use crate::StoreError;

/// Decodes a stored protobuf body.
pub(crate) fn decode<M: Message + Default>(
    what: &'static str,
    bytes: &[u8],
) -> Result<M, StoreError> {
    M::decode(bytes).map_err(|err| StoreError::corrupt(what, err))
}

/// Converts a decoded wire value into its domain type, which validates it.
pub(crate) fn convert<W, T>(what: &'static str, wire: W) -> Result<T, StoreError>
where
    T: TryFrom<W>,
    T::Error: std::fmt::Display,
{
    T::try_from(wire).map_err(|err| StoreError::corrupt(what, err))
}

/// A stored 16-byte ID.
pub(crate) fn id<T: WireId>(what: &'static str, bytes: &[u8; 16]) -> Result<T, StoreError> {
    T::from_wire(bytes).map_err(|err| StoreError::corrupt(what, err))
}

/// Encodes a domain value in its wire form. The conversion fails only for a host path that is
/// not valid UTF-8.
pub(crate) fn encode<'a, T, W>(what: &'static str, value: &'a T) -> Result<Vec<u8>, StoreError>
where
    W: Message + TryFrom<&'a T>,
    <W as TryFrom<&'a T>>::Error: std::fmt::Display,
{
    W::try_from(value)
        .map(|wire| wire.encode_to_vec())
        .map_err(|err| StoreError::invalid(what, err))
}

/// `cells.kind`: 1 command, 2 Markdown, 3 output, 4 system.
pub(crate) fn cell_kind(cell: &Cell) -> i64 {
    match cell.kind {
        CellKind::Command(_) => 1,
        CellKind::Markdown { .. } => 2,
        CellKind::Output(_) => 3,
        CellKind::System(_) => 4,
    }
}

/// The output a cell holds itself, as a mutable reference.
pub(crate) fn cell_output_mut(cell: &mut Cell) -> Option<&mut OutputSize> {
    match &mut cell.kind {
        CellKind::Output(output) | CellKind::System(SystemNotice::StartupOutput(output)) => {
            Some(&mut output.output)
        }
        _ => None,
    }
}

/// A cell's body: its wire form without its output size.
pub(crate) fn cell_body(cell: &Cell) -> Vec<u8> {
    let mut stored = cell.clone();
    if let Some(size) = cell_output_mut(&mut stored) {
        *size = OutputSize::default();
    }
    pb::Cell::from(&stored).encode_to_vec()
}

/// A run's body: its wire form without its output size and its marks, which have columns of
/// their own (`runs.pinned`, `runs.bookmarked`): a finished run's body never changes.
pub(crate) fn run_body(run: &Run) -> Result<Vec<u8>, StoreError> {
    let stored = Run { output: OutputSize::default(), marks: RunMarks::default(), ..run.clone() };
    encode::<_, pb::Run>("run", &stored)
}

/// `output_streams.removed`: 1 retention, 2 the user's clear, NULL not recorded.
pub(crate) fn removal_code(removed: Option<OutputRemoval>) -> Option<i64> {
    removed.map(|removed| match removed {
        OutputRemoval::Retention => 1,
        OutputRemoval::Cleared => 2,
    })
}

/// The reason `output_streams.removed` holds; an unknown code reads as not recorded.
pub(crate) fn removal_of(code: Option<i64>) -> Option<OutputRemoval> {
    match code {
        Some(1) => Some(OutputRemoval::Retention),
        Some(2) => Some(OutputRemoval::Cleared),
        _ => None,
    }
}

/// `workspace_settings.clipboard`: 1 ask, 2 allow, 3 deny.
pub(crate) fn clipboard_code(policy: ClipboardPolicy) -> i64 {
    match policy {
        ClipboardPolicy::Ask => 1,
        ClipboardPolicy::Allow => 2,
        ClipboardPolicy::Deny => 3,
    }
}

/// The policy `workspace_settings.clipboard` holds.
pub(crate) fn clipboard_of(code: i64) -> Result<ClipboardPolicy, StoreError> {
    match code {
        1 => Ok(ClipboardPolicy::Ask),
        2 => Ok(ClipboardPolicy::Allow),
        3 => Ok(ClipboardPolicy::Deny),
        _ => Err(StoreError::corrupt("workspace settings", "unknown clipboard setting")),
    }
}

/// `runs.status`: the wire value of the status.
pub(crate) fn run_status(run: &Run) -> i64 {
    i64::from(console_protocol::common::convert::run_status_to_wire(run.status).0)
}
