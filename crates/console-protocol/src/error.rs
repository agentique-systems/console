//! Typed wire errors (spec §6.5 "Errors").

use console_domain::IdError;

use crate::pb;

/// An error reported by the peer, or one this side is about to send.
///
/// The message is human-readable detail. It MUST NOT contain terminal output or secrets.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct RemoteError {
    /// Machine-readable error class.
    pub code: pb::ErrorCode,
    /// Human-readable detail.
    pub message: String,
}

impl RemoteError {
    /// Creates an error with the given code and message.
    pub fn new(code: pb::ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    /// The request was malformed or not valid in the connection's current state.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(pb::ErrorCode::InvalidRequest, message)
    }

    /// The addressed entity does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(pb::ErrorCode::NotFound, message)
    }

    /// The request is understood but this daemon does not support it.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(pb::ErrorCode::Unsupported, message)
    }

    /// The request is refused by policy.
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(pb::ErrorCode::PermissionDenied, message)
    }

    /// An unexpected daemon-side failure.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(pb::ErrorCode::Internal, message)
    }
}

impl From<pb::Error> for RemoteError {
    fn from(e: pb::Error) -> Self {
        // An error code added by a newer minor decodes as UNSPECIFIED (open enums).
        let code = pb::ErrorCode::try_from(e.code).unwrap_or(pb::ErrorCode::Unspecified);
        Self { code, message: e.message }
    }
}

impl From<RemoteError> for pb::Error {
    fn from(e: RemoteError) -> Self {
        pb::Error { code: e.code as i32, message: e.message }
    }
}

impl From<IdError> for RemoteError {
    fn from(e: IdError) -> Self {
        Self::invalid_request(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_the_wire_type() {
        let err = RemoteError::not_found("no such resource");
        let wire: pb::Error = err.clone().into();
        assert_eq!(wire.code, pb::ErrorCode::NotFound as i32);
        assert_eq!(RemoteError::from(wire), err);
    }

    #[test]
    fn unknown_codes_from_a_newer_peer_decode_as_unspecified() {
        let wire = pb::Error { code: 9_999, message: "from the future".into() };
        let err = RemoteError::from(wire);
        assert_eq!(err.code, pb::ErrorCode::Unspecified);
        assert_eq!(err.message, "from the future");
    }

    #[test]
    fn spec_error_codes_exist() {
        // Spec §6.5 names these six; the numbers are part of the wire contract.
        assert_eq!(pb::ErrorCode::StaleRevision as i32, 1);
        assert_eq!(pb::ErrorCode::NotFound as i32, 2);
        assert_eq!(pb::ErrorCode::PermissionDenied as i32, 3);
        assert_eq!(pb::ErrorCode::QuotaExceeded as i32, 4);
        assert_eq!(pb::ErrorCode::Unsupported as i32, 5);
        assert_eq!(pb::ErrorCode::Internal as i32, 6);
    }

    #[test]
    fn bad_ids_become_invalid_request() {
        let err: RemoteError =
            console_domain::ResourceId::from_bytes(&[1, 2, 3]).unwrap_err().into();
        assert_eq!(err.code, pb::ErrorCode::InvalidRequest);
    }
}
