//! Stable identifiers (spec §2.4).
//!
//! Every entity ID is an opaque UUIDv7 wrapped in its own newtype, so a `PaneId` can never
//! be passed where a `SurfaceId` is expected. Names are never keys. A fresh ID is never equal
//! to an earlier one, so an ID is never reused.

use std::fmt;
use std::str::FromStr;

use uuid::Uuid;

/// Error returned when a value is not a valid Console identifier.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    /// The byte slice was not exactly 16 bytes long.
    #[error("identifier must be 16 bytes, got {0}")]
    WrongLength(usize),
    /// The text was not a UUID.
    #[error("identifier is not a UUID: {0}")]
    Malformed(String),
    /// The UUID was well-formed but not version 7 (spec §2.4 requires UUIDv7).
    #[error("identifier is not a UUIDv7 (version {0})")]
    NotV7(usize),
}

fn check_v7(uuid: Uuid) -> Result<Uuid, IdError> {
    match uuid.get_version_num() {
        7 => Ok(uuid),
        other => Err(IdError::NotV7(other)),
    }
}

macro_rules! id_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Uuid);

        impl $name {
            /// Creates a fresh, time-ordered identifier (UUIDv7, spec §2.4).
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing UUID. Fails unless it is a UUIDv7.
            pub fn from_uuid(uuid: Uuid) -> Result<Self, IdError> {
                check_v7(uuid).map(Self)
            }

            /// Decodes the 16-byte wire form used in protocol messages and the store.
            pub fn from_bytes(bytes: &[u8]) -> Result<Self, IdError> {
                let array: [u8; 16] =
                    bytes.try_into().map_err(|_| IdError::WrongLength(bytes.len()))?;
                Self::from_uuid(Uuid::from_bytes(array))
            }

            /// The 16-byte wire form (big-endian UUID bytes; sorts like the ID itself).
            #[must_use]
            pub fn to_bytes(self) -> [u8; 16] {
                self.0.into_bytes()
            }

            /// The underlying UUID.
            #[must_use]
            pub fn as_uuid(self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0.as_hyphenated(), f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.0.as_hyphenated())
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let uuid = Uuid::parse_str(s).map_err(|e| IdError::Malformed(e.to_string()))?;
                Self::from_uuid(uuid)
            }
        }
    };
}

id_type!(
    /// Identifies a workspace (spec §3.1).
    WorkspaceId
);
id_type!(
    /// Identifies a view: a named, persistent layout of panes (spec §3.1).
    ViewId
);
id_type!(
    /// Identifies a pane: a leaf of a view's layout tree. A pane is not a process (spec §3.1).
    PaneId
);
id_type!(
    /// Identifies a surface: a persistent, typed working object (spec §3.1).
    SurfaceId
);
id_type!(
    /// Identifies a daemon-managed resource. Never reused, even after a restart (spec §6.2).
    ResourceId
);
id_type!(
    /// Identifies a surface's content document (spec §5.1).
    DocumentId
);
id_type!(
    /// Identifies a block inside a content document (spec §5.2).
    BlockId
);

/// A terminal session is the v1 resource kind; its ID is a [`ResourceId`] (spec §3.3).
pub type TerminalSessionId = ResourceId;

id_type!(
    /// Identifies a cell of a document (spec §2.1 "Cell", §2.4).
    CellId
);
id_type!(
    /// Identifies a run: one execution of a command cell (spec §2.1 "Run", §2.4).
    RunId
);
id_type!(
    /// Identifies a kernel session. Never reused: a restarted kernel is a new kernel session
    /// with a new ID bound to the same surface (spec §2.1, §2.4, §6.6).
    KernelSessionId
);
id_type!(
    /// Identifies an asset: an image or a rich-output binary, stored content-addressed
    /// (spec §2.4, §10.1).
    AssetId
);
id_type!(
    /// Identifies a profile: a named, reusable launch spec (spec §2.1 "Profile", §2.5).
    ProfileId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ids_are_uuid_v7_and_unique() {
        let a = SurfaceId::new();
        let b = SurfaceId::new();
        assert_ne!(a, b);
        assert_eq!(a.as_uuid().get_version_num(), 7);
        assert_eq!(b.as_uuid().get_version_num(), 7);
    }

    #[test]
    fn ids_created_later_sort_later() {
        // UUIDv7 is time-ordered (spec §3.3: index locality). The uuid crate guarantees
        // monotonic ordering within one process for `now_v7`.
        let ids: Vec<BlockId> = (0..64).map(|_| BlockId::new()).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
    }

    #[test]
    fn bytes_round_trip_and_preserve_order() {
        let a = ResourceId::new();
        let b = ResourceId::new();
        assert_eq!(ResourceId::from_bytes(&a.to_bytes()), Ok(a));
        assert_eq!(a.cmp(&b), a.to_bytes().cmp(&b.to_bytes()));
    }

    #[test]
    fn text_round_trips() {
        let id = WorkspaceId::new();
        assert_eq!(id.to_string().parse::<WorkspaceId>(), Ok(id));
    }

    #[test]
    fn rejects_wrong_length() {
        assert_eq!(PaneId::from_bytes(&[]), Err(IdError::WrongLength(0)));
        assert_eq!(PaneId::from_bytes(&[0u8; 15]), Err(IdError::WrongLength(15)));
        assert_eq!(PaneId::from_bytes(&[0u8; 17]), Err(IdError::WrongLength(17)));
    }

    #[test]
    fn rejects_non_v7_uuids() {
        assert_eq!(ViewId::from_bytes(&[0u8; 16]), Err(IdError::NotV7(0)));
        let v4 = "c5a1a2f0-9d1c-4a8e-9a53-0d6f0f4f2d11";
        assert_eq!(v4.parse::<ViewId>(), Err(IdError::NotV7(4)));
    }

    #[test]
    fn rejects_malformed_text() {
        assert!(matches!("not-a-uuid".parse::<DocumentId>(), Err(IdError::Malformed(_))));
    }

    #[test]
    fn notebook_ids_are_distinct_uuid_v7_newtypes() {
        // Spec §2.4: every ID is a UUIDv7 in its own newtype; a fresh ID is never reused.
        let cell = CellId::new();
        let run = RunId::new();
        let kernel = KernelSessionId::new();
        let asset = AssetId::new();
        let profile = ProfileId::new();
        for uuid in [cell.as_uuid(), run.as_uuid(), kernel.as_uuid(), asset.as_uuid()] {
            assert_eq!(uuid.get_version_num(), 7);
        }
        assert_eq!(profile.as_uuid().get_version_num(), 7);
        assert_ne!(KernelSessionId::new(), kernel);
        assert_eq!(RunId::from_bytes(&run.to_bytes()), Ok(run));
        assert_eq!(format!("{kernel:?}"), format!("KernelSessionId({kernel})"));
    }

    #[test]
    fn debug_names_the_type() {
        let id = SurfaceId::new();
        assert_eq!(format!("{id:?}"), format!("SurfaceId({id})"));
    }
}
