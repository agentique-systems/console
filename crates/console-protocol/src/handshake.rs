//! Connection handshake (spec §6.5 "Handshake").
//!
//! The first frame on every connection is a `ClientFrame` carrying [`pb::Hello`]. The
//! daemon answers with [`pb::HelloAck`], or with an error and closes the connection. No
//! other request is valid before the handshake completes.

use crate::error::RemoteError;
use crate::pb;
use crate::version::{NegotiationError, ProtocolVersion, negotiate};

/// Longest accepted version or capability string, in bytes.
pub const MAX_HANDSHAKE_STRING_LEN: usize = 128;
/// Most capabilities or version offers accepted in one handshake message.
pub const MAX_HANDSHAKE_LIST_LEN: usize = 64;

/// Why a handshake was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HandshakeError {
    /// The peers share no protocol major.
    #[error(transparent)]
    Incompatible(#[from] NegotiationError),
    /// The client did not say what kind of client it is, or sent an unknown kind.
    #[error("client kind {0} is missing or unknown")]
    UnknownClientKind(i32),
    /// A string or list in the message exceeded the handshake limits.
    #[error("handshake field `{0}` exceeds its size limit")]
    FieldTooLarge(&'static str),
    /// The daemon acknowledged a version the client never offered.
    #[error("daemon acknowledged protocol {acknowledged}, which was not offered")]
    UnofferedVersion {
        /// Version in the `HelloAck`.
        acknowledged: ProtocolVersion,
    },
    /// The acknowledgement carried no negotiated version.
    #[error("daemon acknowledgement is missing the negotiated version")]
    MissingVersion,
    /// The acknowledgement's daemon instance id is neither absent nor 16 bytes long.
    #[error("daemon acknowledgement carries an instance id of {0} bytes")]
    BadInstanceId(usize),
}

impl From<HandshakeError> for RemoteError {
    fn from(e: HandshakeError) -> Self {
        let code = match e {
            HandshakeError::Incompatible(_) => pb::ErrorCode::IncompatibleVersion,
            _ => pb::ErrorCode::InvalidRequest,
        };
        RemoteError::new(code, e.to_string())
    }
}

/// Daemon side: the error a refused `Hello` is answered with. When the two sides have no
/// protocol major in common it carries what the daemon speaks (contract C-1.5), so that the
/// client can say which side is older.
#[must_use]
pub fn refusal(
    error: &HandshakeError,
    daemon_supported: &[ProtocolVersion],
    daemon_version: &str,
) -> RemoteError {
    match error {
        HandshakeError::Incompatible(_) => {
            RemoteError::incompatible_version(error.to_string(), daemon_supported, daemon_version)
        }
        _ => RemoteError::invalid_request(error.to_string()),
    }
}

/// The length of [`pb::HelloAck::daemon_instance_id`] (contract C-1.5).
pub const DAEMON_INSTANCE_ID_LEN: usize = 16;

/// A `Hello` the daemon has validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedHello {
    /// The version both sides will speak on this connection.
    pub negotiated: ProtocolVersion,
    /// What kind of client connected.
    pub client_kind: pb::ClientKind,
    /// The client's own version string (for diagnostics only).
    pub client_version: String,
    /// Capabilities the client announced.
    pub capabilities: Vec<String>,
}

/// Builds the client's opening message.
#[must_use]
pub fn hello(
    client_kind: pb::ClientKind,
    client_version: &str,
    supported: &[ProtocolVersion],
    capabilities: &[&str],
) -> pb::Hello {
    pb::Hello {
        supported: supported.iter().copied().map(Into::into).collect(),
        client_kind: client_kind as i32,
        client_version: client_version.to_owned(),
        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
    }
}

fn check_strings(field: &'static str, values: &[String]) -> Result<(), HandshakeError> {
    if values.len() > MAX_HANDSHAKE_LIST_LEN
        || values.iter().any(|v| v.len() > MAX_HANDSHAKE_STRING_LEN)
    {
        return Err(HandshakeError::FieldTooLarge(field));
    }
    Ok(())
}

/// Daemon side: validates a client's `Hello` against the versions this daemon serves.
pub fn accept_hello(
    hello: &pb::Hello,
    daemon_supported: &[ProtocolVersion],
) -> Result<AcceptedHello, HandshakeError> {
    if hello.supported.len() > MAX_HANDSHAKE_LIST_LEN {
        return Err(HandshakeError::FieldTooLarge("supported"));
    }
    if hello.client_version.len() > MAX_HANDSHAKE_STRING_LEN {
        return Err(HandshakeError::FieldTooLarge("client_version"));
    }
    check_strings("capabilities", &hello.capabilities)?;

    let client_kind = match pb::ClientKind::try_from(hello.client_kind) {
        Ok(kind) if kind != pb::ClientKind::Unspecified => kind,
        _ => return Err(HandshakeError::UnknownClientKind(hello.client_kind)),
    };
    let offered: Vec<ProtocolVersion> = hello.supported.iter().copied().map(Into::into).collect();
    let negotiated = negotiate(daemon_supported, &offered)?;
    Ok(AcceptedHello {
        negotiated,
        client_kind,
        client_version: hello.client_version.clone(),
        capabilities: hello.capabilities.clone(),
    })
}

/// Builds the daemon's acknowledgement for an accepted `Hello`.
///
/// `daemon_instance_id` is left empty here: the daemon sets it to the 16 random bytes it chose
/// when its process started (contract C-1.5). An empty id means "a daemon that does not say".
#[must_use]
pub fn hello_ack(
    accepted: &AcceptedHello,
    daemon_version: &str,
    capabilities: &[&str],
    channel: &crate::Channel,
    daemon_pid: u32,
) -> pb::HelloAck {
    pb::HelloAck {
        negotiated: Some(accepted.negotiated.into()),
        daemon_version: daemon_version.to_owned(),
        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        channel: channel.as_str().to_owned(),
        daemon_pid,
        daemon_instance_id: Vec::new(),
    }
}

/// Client side: checks that the daemon's acknowledgement names a version the client
/// actually offered, and returns it.
pub fn check_ack(
    ack: &pb::HelloAck,
    offered: &[ProtocolVersion],
) -> Result<ProtocolVersion, HandshakeError> {
    check_strings("capabilities", &ack.capabilities)?;
    if ack.daemon_version.len() > MAX_HANDSHAKE_STRING_LEN {
        return Err(HandshakeError::FieldTooLarge("daemon_version"));
    }
    let id_len = ack.daemon_instance_id.len();
    if id_len != 0 && id_len != DAEMON_INSTANCE_ID_LEN {
        return Err(HandshakeError::BadInstanceId(id_len));
    }
    let acknowledged: ProtocolVersion =
        ack.negotiated.map(Into::into).ok_or(HandshakeError::MissingVersion)?;
    let offered_minor =
        offered.iter().filter(|v| v.major == acknowledged.major).map(|v| v.minor).max();
    match offered_minor {
        Some(minor) if acknowledged.minor <= minor => Ok(acknowledged),
        _ => Err(HandshakeError::UnofferedVersion { acknowledged }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::{CLIENT_SUPPORTED, CURRENT, DAEMON_SUPPORTED};
    use crate::{Channel, capability};

    const fn v(major: u32, minor: u32) -> ProtocolVersion {
        ProtocolVersion::new(major, minor)
    }

    #[test]
    fn current_client_and_daemon_complete_the_handshake() {
        let hello = hello(pb::ClientKind::Gui, "0.1.0", CLIENT_SUPPORTED, &[capability::TOY]);
        let accepted = accept_hello(&hello, DAEMON_SUPPORTED).unwrap();
        assert_eq!(accepted.negotiated, CURRENT);
        assert_eq!(accepted.client_kind, pb::ClientKind::Gui);
        assert_eq!(accepted.capabilities, vec![capability::TOY.to_owned()]);

        let ack = hello_ack(&accepted, "0.1.0", &[capability::TOY], &Channel::dev(), 4242);
        assert_eq!(ack.channel, "dev");
        assert_eq!(ack.daemon_pid, 4242);
        assert_eq!(check_ack(&ack, CLIENT_SUPPORTED), Ok(CURRENT));
    }

    #[test]
    fn newer_gui_falls_back_to_an_older_daemons_major() {
        // Spec §6.7: the GUI supports the current and the previous protocol major.
        let hello = hello(pb::ClientKind::Gui, "2.0.0", &[v(2, 1), v(1, 6)], &[]);
        let accepted = accept_hello(&hello, &[v(1, 4)]).unwrap();
        assert_eq!(accepted.negotiated, v(1, 4));
    }

    #[test]
    fn incompatible_majors_are_refused_with_a_typed_error() {
        let hello = hello(pb::ClientKind::Cli, "9.0.0", &[v(9, 0)], &[]);
        let err = accept_hello(&hello, DAEMON_SUPPORTED).unwrap_err();
        assert!(matches!(err, HandshakeError::Incompatible(_)));
        assert_eq!(RemoteError::from(err).code, pb::ErrorCode::IncompatibleVersion);
    }

    #[test]
    fn missing_or_unknown_client_kind_is_refused() {
        let mut hello = hello(pb::ClientKind::Gui, "0.1.0", CLIENT_SUPPORTED, &[]);
        hello.client_kind = pb::ClientKind::Unspecified as i32;
        assert_eq!(
            accept_hello(&hello, DAEMON_SUPPORTED),
            Err(HandshakeError::UnknownClientKind(0))
        );
        hello.client_kind = 77;
        let err = accept_hello(&hello, DAEMON_SUPPORTED).unwrap_err();
        assert_eq!(err, HandshakeError::UnknownClientKind(77));
        assert_eq!(RemoteError::from(err).code, pb::ErrorCode::InvalidRequest);
    }

    #[test]
    fn oversized_handshake_fields_are_refused() {
        let long = "x".repeat(MAX_HANDSHAKE_STRING_LEN + 1);
        let h = hello(pb::ClientKind::Gui, &long, CLIENT_SUPPORTED, &[]);
        assert_eq!(
            accept_hello(&h, DAEMON_SUPPORTED),
            Err(HandshakeError::FieldTooLarge("client_version"))
        );

        let h = hello(pb::ClientKind::Gui, "0.1.0", CLIENT_SUPPORTED, &[&long]);
        assert_eq!(
            accept_hello(&h, DAEMON_SUPPORTED),
            Err(HandshakeError::FieldTooLarge("capabilities"))
        );

        let many = vec!["c"; MAX_HANDSHAKE_LIST_LEN + 1];
        let h = hello(pb::ClientKind::Gui, "0.1.0", CLIENT_SUPPORTED, &many);
        assert_eq!(
            accept_hello(&h, DAEMON_SUPPORTED),
            Err(HandshakeError::FieldTooLarge("capabilities"))
        );

        let offers = vec![v(1, 0); MAX_HANDSHAKE_LIST_LEN + 1];
        let h = hello(pb::ClientKind::Gui, "0.1.0", &offers, &[]);
        assert_eq!(
            accept_hello(&h, DAEMON_SUPPORTED),
            Err(HandshakeError::FieldTooLarge("supported"))
        );
    }

    #[test]
    fn client_rejects_an_ack_for_a_version_it_did_not_offer() {
        let accepted = AcceptedHello {
            negotiated: v(2, 0),
            client_kind: pb::ClientKind::Gui,
            client_version: String::new(),
            capabilities: Vec::new(),
        };
        let ack = hello_ack(&accepted, "x", &[], &Channel::stable(), 1);
        assert_eq!(
            check_ack(&ack, &[v(1, 3)]),
            Err(HandshakeError::UnofferedVersion { acknowledged: v(2, 0) })
        );

        // Same major but a higher minor than offered is also not something we offered.
        let accepted = AcceptedHello { negotiated: v(1, 9), ..accepted };
        let ack = hello_ack(&accepted, "x", &[], &Channel::stable(), 1);
        assert!(check_ack(&ack, &[v(1, 3)]).is_err());
    }

    #[test]
    fn client_rejects_an_ack_without_a_version() {
        let ack = pb::HelloAck::default();
        assert_eq!(check_ack(&ack, CLIENT_SUPPORTED), Err(HandshakeError::MissingVersion));
    }

    fn current_ack() -> pb::HelloAck {
        let hello = hello(pb::ClientKind::Gui, "0.1.0", CLIENT_SUPPORTED, &[]);
        let accepted = accept_hello(&hello, DAEMON_SUPPORTED).unwrap();
        hello_ack(&accepted, "0.1.0", &[], &Channel::dev(), 1)
    }

    #[test]
    fn an_instance_id_is_absent_or_sixteen_bytes() {
        // Contract C-1.5. A daemon that does not say (an older one) is accepted.
        let mut ack = current_ack();
        assert!(ack.daemon_instance_id.is_empty());
        assert_eq!(check_ack(&ack, CLIENT_SUPPORTED), Ok(CURRENT));

        ack.daemon_instance_id = vec![7; DAEMON_INSTANCE_ID_LEN];
        assert_eq!(check_ack(&ack, CLIENT_SUPPORTED), Ok(CURRENT));

        for len in [1, 15, 17, 4096] {
            ack.daemon_instance_id = vec![7; len];
            assert_eq!(check_ack(&ack, CLIENT_SUPPORTED), Err(HandshakeError::BadInstanceId(len)));
        }
    }

    #[test]
    fn a_refusal_for_incompatible_majors_says_what_the_daemon_speaks() {
        let hello = hello(pb::ClientKind::Gui, "9.0.0", &[v(9, 0)], &[]);
        let error = accept_hello(&hello, DAEMON_SUPPORTED).unwrap_err();
        let refused = refusal(&error, DAEMON_SUPPORTED, "0.1.0");
        assert_eq!(refused.code, pb::ErrorCode::IncompatibleVersion);
        let daemon = refused.daemon.expect("the daemon's versions");
        assert_eq!(daemon.supported, DAEMON_SUPPORTED);
        assert_eq!(daemon.version, "0.1.0");

        // Any other refusal says nothing about versions.
        let other = refusal(&HandshakeError::UnknownClientKind(0), DAEMON_SUPPORTED, "0.1.0");
        assert_eq!(other.code, pb::ErrorCode::InvalidRequest);
        assert_eq!(other.daemon, None);
    }
}
