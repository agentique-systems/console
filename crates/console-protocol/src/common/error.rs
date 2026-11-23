//! Typed errors (spec §7.3 "Errors", §7.5 "every request gets exactly one answer: a reply or a
//! typed error").
//!
//! The codes are exactly the eight of spec §7.3. A malformed request (a missing field, an
//! invalid ID, an unknown enum value) is answered with [`ErrorCode::Unsupported`]: the daemon
//! does not support the request as sent.

use console_domain::document::DocumentError;
use console_domain::input::PasteRefusal;
use console_domain::kernel::KernelError;
use console_domain::workspace::lifecycle::LifecycleError;
use console_domain::workspace::{EditError, LayoutError};

use super::convert::ConvertError;
use super::handshake::{MAX_HANDSHAKE_LIST_LEN, MAX_HANDSHAKE_STRING_LEN};
use super::pb;
use crate::version::ProtocolVersion;

/// The error codes of spec §7.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// An edit carried a revision that is not the current one (spec §3.9).
    StaleRevision,
    /// An addressed entity does not exist.
    NotFound,
    /// Refused by policy (spec §3.10 lifecycle rules).
    PermissionDenied,
    /// A budget or limit would be exceeded (spec §10.3).
    QuotaExceeded,
    /// The request, a field, or a value is not supported, or the request is malformed.
    Unsupported,
    /// No protocol major in common (handshake only).
    IncompatibleVersion,
    /// The target's current state does not allow the request.
    Busy,
    /// An unexpected failure on the answering side. Also what a code this build does not know
    /// decodes as.
    Internal,
}

impl ErrorCode {
    fn to_wire(self) -> pb::ErrorCode {
        match self {
            ErrorCode::StaleRevision => pb::ErrorCode::StaleRevision,
            ErrorCode::NotFound => pb::ErrorCode::NotFound,
            ErrorCode::PermissionDenied => pb::ErrorCode::PermissionDenied,
            ErrorCode::QuotaExceeded => pb::ErrorCode::QuotaExceeded,
            ErrorCode::Unsupported => pb::ErrorCode::Unsupported,
            ErrorCode::IncompatibleVersion => pb::ErrorCode::IncompatibleVersion,
            ErrorCode::Busy => pb::ErrorCode::Busy,
            ErrorCode::Internal => pb::ErrorCode::Internal,
        }
    }

    fn from_wire(code: i32) -> Self {
        match pb::ErrorCode::try_from(code) {
            Ok(pb::ErrorCode::StaleRevision) => ErrorCode::StaleRevision,
            Ok(pb::ErrorCode::NotFound) => ErrorCode::NotFound,
            Ok(pb::ErrorCode::PermissionDenied) => ErrorCode::PermissionDenied,
            Ok(pb::ErrorCode::QuotaExceeded) => ErrorCode::QuotaExceeded,
            Ok(pb::ErrorCode::Unsupported) => ErrorCode::Unsupported,
            Ok(pb::ErrorCode::IncompatibleVersion) => ErrorCode::IncompatibleVersion,
            Ok(pb::ErrorCode::Busy) => ErrorCode::Busy,
            Ok(pb::ErrorCode::Internal | pb::ErrorCode::Unspecified) | Err(_) => {
                ErrorCode::Internal
            }
        }
    }
}

/// Why a request was refused, where the code alone does not let a client act on it (client
/// protocol 2.3; client.md "Errors").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorReason {
    /// With [`ErrorCode::Busy`] for an `input`: another client's paste is open on the kernel
    /// session (client.md "Paste"). Nothing was carried out; the same input is taken once the
    /// paste ends, within a few seconds.
    PasteOpen,
}

impl ErrorReason {
    fn to_wire(self) -> pb::ErrorReason {
        match self {
            ErrorReason::PasteOpen => pb::ErrorReason::PasteOpen,
        }
    }

    /// An unknown value reads as none: a reason only decides whether to try again.
    fn from_wire(reason: i32) -> Option<Self> {
        match pb::ErrorReason::try_from(reason) {
            Ok(pb::ErrorReason::PasteOpen) => Some(ErrorReason::PasteOpen),
            Ok(pb::ErrorReason::Unspecified) | Err(_) => None,
        }
    }
}

/// What a daemon speaks, carried by an `IncompatibleVersion` error so that a client can say
/// which side is older (spec §6.8 "Version skew").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonVersions {
    /// One entry per protocol major the daemon serves.
    pub supported: Vec<ProtocolVersion>,
    /// The daemon's own version string, for display.
    pub version: String,
}

/// An error answered by the peer, or about to be sent.
///
/// The message is human-readable detail. It never contains terminal output, command text, or
/// secrets (spec §12.2).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct RemoteError {
    /// The error class.
    pub code: ErrorCode,
    /// Human-readable detail.
    pub message: String,
    /// Only with [`ErrorCode::IncompatibleVersion`]: what the daemon speaks.
    pub daemon: Option<Box<DaemonVersions>>,
    /// A machine-readable reason, for the refusals that have one (since 2.3).
    pub reason: Option<ErrorReason>,
}

impl RemoteError {
    /// An error with a code and a message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), daemon: None, reason: None }
    }

    /// This error with `reason`. A sender gives it only on a connection of 2.3 or later.
    #[must_use]
    pub fn with_reason(self, reason: ErrorReason) -> Self {
        Self { reason: Some(reason), ..self }
    }

    /// The refusal of a `Hello` with no protocol major in common, carrying what the daemon
    /// speaks.
    pub fn incompatible_version(
        message: impl Into<String>,
        daemon_supported: &[ProtocolVersion],
        daemon_version: &str,
    ) -> Self {
        Self {
            code: ErrorCode::IncompatibleVersion,
            message: message.into(),
            daemon: Some(Box::new(DaemonVersions {
                supported: daemon_supported.to_vec(),
                version: daemon_version.to_owned(),
            })),
            reason: None,
        }
    }
}

impl From<RemoteError> for pb::Error {
    fn from(e: RemoteError) -> Self {
        let (daemon_supported, daemon_version) = match e.daemon {
            Some(d) => (d.supported.into_iter().map(Into::into).collect(), d.version),
            None => (Vec::new(), String::new()),
        };
        pb::Error {
            code: e.code.to_wire() as i32,
            message: e.message,
            daemon_supported,
            daemon_version,
            reason: e.reason.map_or(pb::ErrorReason::Unspecified, ErrorReason::to_wire) as i32,
        }
    }
}

impl From<pb::Error> for RemoteError {
    fn from(e: pb::Error) -> Self {
        let code = ErrorCode::from_wire(e.code);
        // Versions are read only where they belong, and within the handshake bounds: this can
        // be the one frame a client reads from a daemon of another build.
        let carries = code == ErrorCode::IncompatibleVersion
            && (!e.daemon_supported.is_empty() || !e.daemon_version.is_empty());
        let daemon = carries.then(|| {
            let mut version = e.daemon_version;
            let mut end = version.len().min(MAX_HANDSHAKE_STRING_LEN);
            while !version.is_char_boundary(end) {
                end -= 1;
            }
            version.truncate(end);
            let supported = e
                .daemon_supported
                .into_iter()
                .take(MAX_HANDSHAKE_LIST_LEN)
                .map(Into::into)
                .collect();
            Box::new(DaemonVersions { supported, version })
        });
        Self { code, message: e.message, daemon, reason: ErrorReason::from_wire(e.reason) }
    }
}

impl From<ConvertError> for RemoteError {
    fn from(e: ConvertError) -> Self {
        RemoteError::new(ErrorCode::Unsupported, e.to_string())
    }
}

impl From<DocumentError> for RemoteError {
    fn from(e: DocumentError) -> Self {
        let code = match &e {
            DocumentError::StaleRevision { .. } => ErrorCode::StaleRevision,
            DocumentError::CellNotFound(_)
            | DocumentError::RunNotFound(_)
            | DocumentError::ItemNotFound(_) => ErrorCode::NotFound,
            DocumentError::WrongRunStatus { .. }
            | DocumentError::ExecutionOrder(_)
            | DocumentError::FinishedRun(_)
            | DocumentError::OutputChange(_) => ErrorCode::Busy,
            DocumentError::TooManyRuns(_)
            | DocumentError::TooManyItems(_)
            | DocumentError::TooManyCells => ErrorCode::QuotaExceeded,
            DocumentError::WrongCellKind(_)
            | DocumentError::InvalidRun { .. }
            | DocumentError::InvalidCell { .. }
            | DocumentError::InvalidItem { .. } => ErrorCode::Unsupported,
            DocumentError::DuplicateCell(_)
            | DocumentError::DuplicateRun(_)
            | DocumentError::DuplicateItem(_)
            | DocumentError::WrongDocument
            | DocumentError::OutOfSequence { .. }
            | DocumentError::Inconsistent(_) => ErrorCode::Internal,
        };
        RemoteError::new(code, e.to_string())
    }
}

impl From<KernelError> for RemoteError {
    fn from(e: KernelError) -> Self {
        let code = match e {
            KernelError::InvalidLaunch(_)
            | KernelError::InvalidSize
            | KernelError::ForeignPath
            | KernelError::InvalidPath(_) => ErrorCode::Unsupported,
            KernelError::WrongState(_)
            | KernelError::WrongLevel(_)
            | KernelError::AlreadySubmitted(_)
            | KernelError::NotQueued(_)
            | KernelError::NotExecuting(_) => ErrorCode::Busy,
            KernelError::AlreadyStarted(_)
            | KernelError::ReusedId
            | KernelError::Inconsistent(_) => ErrorCode::Internal,
        };
        RemoteError::new(code, e.to_string())
    }
}

impl From<EditError> for RemoteError {
    fn from(e: EditError) -> Self {
        let code = match &e {
            EditError::StaleRevision { .. } => ErrorCode::StaleRevision,
            EditError::Layout(LayoutError::PaneNotFound(_)) => ErrorCode::NotFound,
            EditError::InvalidName
            | EditError::InvalidPath(_)
            | EditError::InvalidDraft
            | EditError::Layout(_) => ErrorCode::Unsupported,
            EditError::Limit(_) => ErrorCode::QuotaExceeded,
            EditError::Binding(_) => ErrorCode::Busy,
        };
        RemoteError::new(code, e.to_string())
    }
}

/// A paste keeps other input waiting (`BUSY`); a part out of order is `UNSUPPORTED`.
impl From<PasteRefusal> for RemoteError {
    fn from(e: PasteRefusal) -> Self {
        let code = match e {
            PasteRefusal::PasteOpen => ErrorCode::Busy,
            PasteRefusal::OutOfOrder => ErrorCode::Unsupported,
        };
        RemoteError::new(code, e.to_string())
    }
}

impl From<LifecycleError> for RemoteError {
    fn from(e: LifecycleError) -> Self {
        let code = match e {
            LifecycleError::NotEndable(_) => ErrorCode::PermissionDenied,
            LifecycleError::KernelLive(_) => ErrorCode::Busy,
        };
        RemoteError::new(code, e.to_string())
    }
}
