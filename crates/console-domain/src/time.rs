//! Points in time (spec §2.5 `Timestamp`).

/// Milliseconds since the Unix epoch, UTC.
///
/// The domain crate never reads a clock: callers supply every timestamp, so all domain logic
/// is deterministic and testable (spec §14.3 "sans-I/O").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(pub u64);
