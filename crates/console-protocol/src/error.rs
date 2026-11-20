//! Typed wire errors (spec §6.5 "Errors").

use console_domain::IdError;

use crate::handshake::{MAX_HANDSHAKE_LIST_LEN, MAX_HANDSHAKE_STRING_LEN};
use crate::pb;
use crate::version::ProtocolVersion;

/// What a daemon speaks. An `INCOMPATIBLE_VERSION` error carries it, so that a client can say
/// which side is older without reading the message (spec §6.7 "Version skew"; contract C-1.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonVersions {
    /// One entry per protocol major the daemon serves.
    pub supported: Vec<ProtocolVersion>,
    /// The daemon's own version string (for display only).
    pub version: String,
}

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
    /// Only with [`pb::ErrorCode::IncompatibleVersion`]: what the daemon speaks. Boxed so that
    /// every other error stays small.
    pub daemon: Option<Box<DaemonVersions>>,
}

impl RemoteError {
    /// Creates an error with the given code and message.
    pub fn new(code: pb::ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), daemon: None }
    }

    /// The daemon's refusal of a `Hello` with which it has no protocol major in common
    /// (spec §6.7), carrying what the daemon speaks.
    pub fn incompatible_version(
        message: impl Into<String>,
        daemon_supported: &[ProtocolVersion],
        daemon_version: &str,
    ) -> Self {
        Self {
            code: pb::ErrorCode::IncompatibleVersion,
            message: message.into(),
            daemon: Some(Box::new(DaemonVersions {
                supported: daemon_supported.to_vec(),
                version: daemon_version.to_owned(),
            })),
        }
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
        // The versions are read only where the contract puts them, and within the handshake's
        // bounds: this is the one frame a client reads from a daemon of another build.
        let carries_versions = code == pb::ErrorCode::IncompatibleVersion
            && (!e.daemon_supported.is_empty() || !e.daemon_version.is_empty());
        let daemon = carries_versions.then(|| {
            let mut version = e.daemon_version;
            let mut end = version.len().min(MAX_HANDSHAKE_STRING_LEN);
            while !version.is_char_boundary(end) {
                end -= 1;
            }
            version.truncate(end);
            Box::new(DaemonVersions {
                supported: e
                    .daemon_supported
                    .into_iter()
                    .take(MAX_HANDSHAKE_LIST_LEN)
                    .map(Into::into)
                    .collect(),
                version,
            })
        });
        Self { code, message: e.message, daemon }
    }
}

impl From<RemoteError> for pb::Error {
    fn from(e: RemoteError) -> Self {
        let (daemon_supported, daemon_version) = match e.daemon {
            Some(daemon) => {
                (daemon.supported.into_iter().map(Into::into).collect(), daemon.version)
            }
            None => (Vec::new(), String::new()),
        };
        pb::Error { code: e.code as i32, message: e.message, daemon_supported, daemon_version }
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
        let wire =
            pb::Error { code: 9_999, message: "from the future".into(), ..Default::default() };
        let err = RemoteError::from(wire);
        assert_eq!(err.code, pb::ErrorCode::Unspecified);
        assert_eq!(err.message, "from the future");
    }

    #[test]
    fn an_incompatible_version_error_carries_what_the_daemon_speaks() {
        let supported = [ProtocolVersion::new(2, 3), ProtocolVersion::new(1, 7)];
        let err = RemoteError::incompatible_version("no common major", &supported, "9.1.0");
        let wire: pb::Error = err.clone().into();
        assert_eq!(wire.code, pb::ErrorCode::IncompatibleVersion as i32);
        assert_eq!(wire.daemon_version, "9.1.0");
        assert_eq!(wire.daemon_supported.len(), 2);
        assert_eq!(RemoteError::from(wire), err);
        let daemon = err.daemon.expect("the versions");
        assert_eq!(daemon.supported, supported);
    }

    #[test]
    fn an_error_from_a_daemon_that_sends_no_versions_has_none() {
        // A daemon older than contract C-1.5.
        let wire: pb::Error =
            RemoteError::new(pb::ErrorCode::IncompatibleVersion, "no common major").into();
        assert!(wire.daemon_supported.is_empty() && wire.daemon_version.is_empty());
        assert_eq!(RemoteError::from(wire).daemon, None);
    }

    #[test]
    fn versions_are_read_only_from_an_incompatible_version_error_and_within_bounds() {
        let versions = vec![pb::ProtocolVersion { major: 1, minor: 0 }; 500];
        let other = pb::Error {
            code: pb::ErrorCode::NotFound as i32,
            message: "x".into(),
            daemon_supported: versions.clone(),
            daemon_version: "1.0.0".into(),
        };
        assert_eq!(RemoteError::from(other).daemon, None);

        // 127 bytes of ASCII, then two-byte characters across the limit of 128.
        let long = format!("{}{}", "v".repeat(MAX_HANDSHAKE_STRING_LEN - 1), "\u{e9}".repeat(40));
        let hostile = pb::Error {
            code: pb::ErrorCode::IncompatibleVersion as i32,
            message: "x".into(),
            daemon_supported: versions,
            daemon_version: long,
        };
        let daemon = RemoteError::from(hostile).daemon.expect("the versions");
        assert_eq!(daemon.supported.len(), MAX_HANDSHAKE_LIST_LEN);
        assert_eq!(daemon.version.len(), MAX_HANDSHAKE_STRING_LEN - 1);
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
            console_domain::DocumentId::from_bytes(&[1, 2, 3]).unwrap_err().into();
        assert_eq!(err.code, pb::ErrorCode::InvalidRequest);
    }
}
