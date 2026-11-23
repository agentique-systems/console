//! Domain types to and from their wire forms (spec §2, §7.4).
//!
//! Wire → domain conversions validate everything the domain type promises: IDs are 16-byte
//! UUIDv7 values, enums are known values (never `UNSPECIFIED`), required fields are present, and
//! the domain's own invariants hold (text limits, run fields matching the status, valid sizes).
//! A value this build cannot represent is an error, never a silent default. Domain → wire
//! conversions fail only for a host path that is not valid UTF-8.

use std::path::PathBuf;

use console_domain::clipboard::{ClipboardPolicy, ClipboardVerdict, ClipboardWrite};
use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionSource, KernelCompletion,
};
use console_domain::document::{
    Cell, CellKind, CommandCell, DocumentChange, OutputCell, SystemNotice,
};
use console_domain::env::{EnvPath, ExecEnv};
use console_domain::history::HistoryEntry;
use console_domain::ids::{
    AssetId, CellId, DocumentId, IdError, ItemId, KernelSessionId, PaneId, ProfileId, RunId,
    SurfaceId, ViewId, WorkspaceId,
};
use console_domain::input::{
    InputEvent, Key, KeyAction, KeyEvent, Modifiers, MouseAction, MouseButton, MouseEvent,
    NamedKey, PastePart,
};
use console_domain::item::{AssetRef, ItemState, OutputItem, Provenance};
use console_domain::kernel::{
    FailureReason, KernelExit, KernelLevel, KernelSessionInfo, KernelState, LaunchSpec, LostReason,
    Profile, TerminalSize, WslFallbackReason, WslIdentity, WslKernel,
};
use console_domain::limits::sanitize_title;
use console_domain::output::{
    Color, LineKind, Link, LogicalLine, OutputRemoval, OutputSize, OutputSource, Style, StyleFlags,
    StyleRun, StyledText, Underline,
};
use console_domain::run::{Run, RunMarks, RunOrigin, RunStatus};
use console_domain::screen::{
    Cursor, CursorShape, MouseTracking, ScreenModes, ScreenRow, ScreenUpdate,
};
use console_domain::time::Timestamp;
use console_domain::workspace::{
    Axis, LayoutNode, Pane, ScrollAnchor, Surface, View, Workspace, WorkspaceSettings,
};

use super::pb;

/// A wire value that cannot be converted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    /// A required field is absent or empty.
    #[error("field `{0}` is missing")]
    Missing(&'static str),
    /// A field is not a valid identifier.
    #[error("field `{field}` is not a valid id: {error}")]
    BadId {
        /// The field.
        field: &'static str,
        /// What is wrong.
        error: IdError,
    },
    /// An enum field holds `UNSPECIFIED` or a value this build does not know.
    #[error("field `{0}` has an unknown or unspecified value")]
    UnknownEnum(&'static str),
    /// A number is outside the range of the domain type.
    #[error("field `{0}` is out of range")]
    OutOfRange(&'static str),
    /// A host path is not valid UTF-8, so it cannot be sent.
    #[error("a host path is not valid UTF-8")]
    NonUtf8Path,
    /// The value breaks an invariant of the domain type.
    #[error("field `{field}` is invalid: {reason}")]
    Invalid {
        /// The field or message.
        field: &'static str,
        /// The domain error.
        reason: String,
    },
}

type Result<T, E = ConvertError> = std::result::Result<T, E>;

fn invalid(field: &'static str, error: impl std::fmt::Display) -> ConvertError {
    ConvertError::Invalid { field, reason: error.to_string() }
}

/// An identifier newtype with a 16-byte wire form (spec §2.4).
pub trait WireId: Copy {
    /// Decodes the wire form; the value must be a UUIDv7.
    fn from_wire(bytes: &[u8]) -> Result<Self, IdError>;
    /// The wire form.
    fn to_wire(self) -> Vec<u8>;
}

macro_rules! wire_id {
    ($($id:ty),* $(,)?) => {$(
        impl WireId for $id {
            fn from_wire(bytes: &[u8]) -> Result<Self, IdError> {
                <$id>::from_bytes(bytes)
            }

            fn to_wire(self) -> Vec<u8> {
                self.to_bytes().to_vec()
            }
        }
    )*};
}

wire_id!(
    WorkspaceId,
    ViewId,
    PaneId,
    SurfaceId,
    DocumentId,
    CellId,
    RunId,
    KernelSessionId,
    AssetId,
    ProfileId,
    ItemId
);

/// A required ID field.
pub fn id<T: WireId>(field: &'static str, bytes: &[u8]) -> Result<T> {
    if bytes.is_empty() {
        return Err(ConvertError::Missing(field));
    }
    T::from_wire(bytes).map_err(|error| ConvertError::BadId { field, error })
}

/// An optional ID field: empty means `None`.
pub fn optional_id<T: WireId>(field: &'static str, bytes: &[u8]) -> Result<Option<T>> {
    if bytes.is_empty() { Ok(None) } else { id(field, bytes).map(Some) }
}

/// The wire form of an optional ID: empty for `None`.
#[must_use]
pub fn optional_id_bytes<T: WireId>(id: Option<T>) -> Vec<u8> {
    id.map(WireId::to_wire).unwrap_or_default()
}

/// A list of required IDs.
pub fn ids<T: WireId>(field: &'static str, list: &[Vec<u8>]) -> Result<Vec<T>> {
    list.iter().map(|bytes| id(field, bytes)).collect()
}

fn required<T>(field: &'static str, value: Option<T>) -> Result<T> {
    value.ok_or(ConvertError::Missing(field))
}

fn u16_field(field: &'static str, value: u32) -> Result<u16> {
    u16::try_from(value).map_err(|_| ConvertError::OutOfRange(field))
}

macro_rules! enum_map {
    ($(#[$doc:meta])* $to:ident, $from:ident, $domain:ty, $wire:ty, $field:literal, { $($d:path => $w:path),* $(,)? }) => {
        $(#[$doc])*
        #[must_use]
        pub fn $to(value: $domain) -> i32 {
            match value { $($d => $w as i32),* }
        }

        $(#[$doc])*
        pub fn $from(value: i32) -> Result<$domain> {
            match <$wire>::try_from(value) {
                $(Ok($w) => Ok($d),)*
                _ => Err(ConvertError::UnknownEnum($field)),
            }
        }
    };
}

enum_map!(/// [`KernelLevel`] on the wire.
    kernel_level_to_wire, kernel_level_from_wire, KernelLevel, pb::KernelLevel, "level", {
    KernelLevel::Full => pb::KernelLevel::Full,
    KernelLevel::Prompt => pb::KernelLevel::Prompt,
    KernelLevel::Raw => pb::KernelLevel::Raw,
});

enum_map!(/// [`FailureReason`] on the wire.
    failure_to_wire, failure_from_wire, FailureReason, pb::FailureReason, "failure", {
    FailureReason::ProgramNotFound => pb::FailureReason::ProgramNotFound,
    FailureReason::WorkingDirectoryNotFound => pb::FailureReason::WorkingDirectoryNotFound,
    FailureReason::AccessDenied => pb::FailureReason::AccessDenied,
    FailureReason::EnvironmentUnavailable => pb::FailureReason::EnvironmentUnavailable,
    FailureReason::HostUnavailable => pb::FailureReason::HostUnavailable,
    FailureReason::Other => pb::FailureReason::Other,
});

enum_map!(/// [`LostReason`] on the wire.
    lost_to_wire, lost_from_wire, LostReason, pb::LostReason, "lost", {
    LostReason::HostLost => pb::LostReason::HostLost,
    LostReason::WslStopped => pb::LostReason::WslStopped,
    LostReason::SystemRestart => pb::LostReason::SystemRestart,
    LostReason::EngineStopped => pb::LostReason::EngineStopped,
});

/// [`WslFallbackReason`] on the wire; [`WslFallbackReason::Unknown`] is `UNSPECIFIED`.
#[must_use]
pub fn wsl_fallback_reason_to_wire(reason: WslFallbackReason) -> i32 {
    let wire = match reason {
        WslFallbackReason::NotShipped => pb::WslFallbackReason::NotShipped,
        WslFallbackReason::ArchUnsupported => pb::WslFallbackReason::ArchUnsupported,
        WslFallbackReason::RootUser => pb::WslFallbackReason::RootUser,
        WslFallbackReason::CheckFailed => pb::WslFallbackReason::CheckFailed,
        WslFallbackReason::InstallFailed => pb::WslFallbackReason::InstallFailed,
        WslFallbackReason::InstallDirNotPrivate => pb::WslFallbackReason::InstallDirNotPrivate,
        WslFallbackReason::AgentFileNotPrivate => pb::WslFallbackReason::AgentFileNotPrivate,
        WslFallbackReason::ChecksumMismatch => pb::WslFallbackReason::ChecksumMismatch,
        WslFallbackReason::LaunchFailed => pb::WslFallbackReason::LaunchFailed,
        WslFallbackReason::Unknown => pb::WslFallbackReason::Unspecified,
    };
    wire as i32
}

/// [`WslFallbackReason`] read back: `UNSPECIFIED`, and a value this build does not know (a
/// later build's reason), read as [`WslFallbackReason::Unknown`], never as an error, so a new
/// reason does not make a whole hello or `KernelSessionInfo` unreadable (client.md "WSL2
/// kernels").
#[must_use]
pub fn wsl_fallback_reason_from_wire(reason: i32) -> WslFallbackReason {
    match pb::WslFallbackReason::try_from(reason) {
        Ok(pb::WslFallbackReason::NotShipped) => WslFallbackReason::NotShipped,
        Ok(pb::WslFallbackReason::ArchUnsupported) => WslFallbackReason::ArchUnsupported,
        Ok(pb::WslFallbackReason::RootUser) => WslFallbackReason::RootUser,
        Ok(pb::WslFallbackReason::CheckFailed) => WslFallbackReason::CheckFailed,
        Ok(pb::WslFallbackReason::InstallFailed) => WslFallbackReason::InstallFailed,
        Ok(pb::WslFallbackReason::InstallDirNotPrivate) => WslFallbackReason::InstallDirNotPrivate,
        Ok(pb::WslFallbackReason::AgentFileNotPrivate) => WslFallbackReason::AgentFileNotPrivate,
        Ok(pb::WslFallbackReason::ChecksumMismatch) => WslFallbackReason::ChecksumMismatch,
        Ok(pb::WslFallbackReason::LaunchFailed) => WslFallbackReason::LaunchFailed,
        Ok(pb::WslFallbackReason::Unspecified) | Err(_) => WslFallbackReason::Unknown,
    }
}

/// A WSL2 kernel's fallback mode on the wire (spec §6.10): `wsl.exe` under ConPTY, the only
/// mode there is, and why.
#[must_use]
pub fn wsl_fallback_to_wire(reason: WslFallbackReason) -> pb::WslFallback {
    pb::WslFallback {
        mode: pb::WslFallbackMode::WslExe as i32,
        reason: wsl_fallback_reason_to_wire(reason),
    }
}

/// A WSL2 kernel's fallback mode read back. The kernel runs in fallback mode whatever the
/// mode field says: `WSL_EXE` is the only mode this build knows, and an unknown or unspecified
/// mode (a later build's) reads as that fallback too; the reason as
/// [`wsl_fallback_reason_from_wire`] reads it. Never an error.
#[must_use]
pub fn wsl_fallback_from_wire(fallback: pb::WslFallback) -> WslFallbackReason {
    wsl_fallback_reason_from_wire(fallback.reason)
}

/// How a WSL2 kernel runs, as clients see it (`KernelSessionInfo.wsl`). An identity out of
/// bounds is left out ([`WslIdentity::is_valid`]).
impl From<&WslKernel> for pb::KernelWsl {
    fn from(wsl: &WslKernel) -> Self {
        let identity = wsl.identity.as_ref().filter(|identity| identity.is_valid());
        pb::KernelWsl {
            user: identity.map(|identity| identity.user.clone()).unwrap_or_default(),
            shell: identity.map(|identity| identity.shell.clone()).unwrap_or_default(),
            fallback: wsl.fallback.map(wsl_fallback_to_wire),
        }
    }
}

/// Read back: an empty user and shell is no identity; an identity out of bounds reads as none
/// (presentation only); a fallback of an unknown mode or reason reads as one of an unknown
/// reason; a fallback comes without an identity.
impl TryFrom<pb::KernelWsl> for WslKernel {
    type Error = ConvertError;

    fn try_from(wsl: pb::KernelWsl) -> Result<Self> {
        let fallback = wsl.fallback.map(wsl_fallback_from_wire);
        let identity = if wsl.user.is_empty() && wsl.shell.is_empty() {
            None
        } else {
            Some(WslIdentity { user: wsl.user, shell: wsl.shell }).filter(WslIdentity::is_valid)
        };
        if fallback.is_some() && identity.is_some() {
            return Err(ConvertError::Invalid {
                field: "wsl",
                reason: "a kernel in fallback mode has no agent identity".into(),
            });
        }
        Ok(WslKernel { identity, fallback })
    }
}

enum_map!(/// [`RunOrigin`] on the wire.
    origin_to_wire, origin_from_wire, RunOrigin, pb::RunOrigin, "origin", {
    RunOrigin::User => pb::RunOrigin::User,
    RunOrigin::Runbook => pb::RunOrigin::Runbook,
});

enum_map!(/// [`ClipboardPolicy`] on the wire (since 2.3): `UNSPECIFIED` and an unknown value are
    /// refused, never read as a weaker setting.
    clipboard_policy_to_wire, clipboard_policy_from_wire, ClipboardPolicy, pb::ClipboardPolicy,
    "clipboard", {
    ClipboardPolicy::Ask => pb::ClipboardPolicy::Ask,
    ClipboardPolicy::Allow => pb::ClipboardPolicy::Allow,
    ClipboardPolicy::Deny => pb::ClipboardPolicy::Deny,
});

/// An [`OutputRemoval`] on the wire: `UNSPECIFIED` for none.
#[must_use]
pub fn removal_to_wire(removed: Option<OutputRemoval>) -> i32 {
    let wire = match removed {
        None => pb::OutputRemoval::Unspecified,
        Some(OutputRemoval::Retention) => pb::OutputRemoval::Retention,
        Some(OutputRemoval::Cleared) => pb::OutputRemoval::Cleared,
    };
    wire as i32
}

/// An [`OutputRemoval`] from the wire: `UNSPECIFIED`, and a value of a later minor this build does
/// not know, read as `None` (the reason is unknown; it only chooses a notice).
#[must_use]
pub fn removal_from_wire(removed: i32) -> Option<OutputRemoval> {
    match pb::OutputRemoval::try_from(removed) {
        Ok(pb::OutputRemoval::Retention) => Some(OutputRemoval::Retention),
        Ok(pb::OutputRemoval::Cleared) => Some(OutputRemoval::Cleared),
        Ok(pb::OutputRemoval::Unspecified) | Err(_) => None,
    }
}

enum_map!(/// [`Axis`] on the wire.
    axis_to_wire, axis_from_wire, Axis, pb::Axis, "axis", {
    Axis::Horizontal => pb::Axis::Horizontal,
    Axis::Vertical => pb::Axis::Vertical,
});

enum_map!(/// [`Underline`] on the wire.
    underline_to_wire, underline_from_wire, Underline, pb::Underline, "underline", {
    Underline::None => pb::Underline::None,
    Underline::Single => pb::Underline::Single,
    Underline::Double => pb::Underline::Double,
    Underline::Curly => pb::Underline::Curly,
    Underline::Dotted => pb::Underline::Dotted,
    Underline::Dashed => pb::Underline::Dashed,
});

enum_map!(/// [`CursorShape`] on the wire.
    cursor_shape_to_wire, cursor_shape_from_wire, CursorShape, pb::CursorShape, "shape", {
    CursorShape::Block => pb::CursorShape::Block,
    CursorShape::Underline => pb::CursorShape::Underline,
    CursorShape::Bar => pb::CursorShape::Bar,
});

enum_map!(/// [`MouseTracking`] on the wire.
    mouse_tracking_to_wire, mouse_tracking_from_wire, MouseTracking, pb::MouseTracking, "mouse", {
    MouseTracking::Off => pb::MouseTracking::Off,
    MouseTracking::Press => pb::MouseTracking::Press,
    MouseTracking::PressRelease => pb::MouseTracking::PressRelease,
    MouseTracking::Drag => pb::MouseTracking::Drag,
    MouseTracking::Motion => pb::MouseTracking::Motion,
});

enum_map!(/// [`KeyAction`] on the wire.
    key_action_to_wire, key_action_from_wire, KeyAction, pb::KeyAction, "action", {
    KeyAction::Press => pb::KeyAction::Press,
    KeyAction::Repeat => pb::KeyAction::Repeat,
    KeyAction::Release => pb::KeyAction::Release,
});

enum_map!(/// [`MouseAction`] on the wire.
    mouse_action_to_wire, mouse_action_from_wire, MouseAction, pb::MouseAction, "action", {
    MouseAction::Press => pb::MouseAction::Press,
    MouseAction::Release => pb::MouseAction::Release,
    MouseAction::Move => pb::MouseAction::Move,
});

enum_map!(/// [`MouseButton`] on the wire.
    mouse_button_to_wire, mouse_button_from_wire, MouseButton, pb::MouseButton, "button", {
    MouseButton::Left => pb::MouseButton::Left,
    MouseButton::Middle => pb::MouseButton::Middle,
    MouseButton::Right => pb::MouseButton::Right,
    MouseButton::WheelUp => pb::MouseButton::WheelUp,
    MouseButton::WheelDown => pb::MouseButton::WheelDown,
    MouseButton::WheelLeft => pb::MouseButton::WheelLeft,
    MouseButton::WheelRight => pb::MouseButton::WheelRight,
    MouseButton::Back => pb::MouseButton::Back,
    MouseButton::Forward => pb::MouseButton::Forward,
});

macro_rules! named_key_map {
    ($($key:ident),* $(,)?) => {
        /// [`NamedKey`] on the wire; [`NamedKey::Other`] keeps its value.
        #[must_use]
        pub fn named_key_to_wire(key: NamedKey) -> i32 {
            match key {
                $(NamedKey::$key => pb::NamedKey::$key as i32,)*
                NamedKey::Other(value) => value,
            }
        }

        /// [`NamedKey`] from the wire. `UNSPECIFIED` is an error; a value this build does not
        /// know is a key of a later minor ([`NamedKey::Other`]), never an error, so that one
        /// new key cannot make an input event unreadable (common.proto, evolution rules).
        pub fn named_key_from_wire(value: i32) -> Result<NamedKey> {
            match pb::NamedKey::try_from(value) {
                $(Ok(pb::NamedKey::$key) => Ok(NamedKey::$key),)*
                Ok(pb::NamedKey::Unspecified) => Err(ConvertError::UnknownEnum("named")),
                Err(_) => Ok(NamedKey::Other(value)),
            }
        }
    };
}

named_key_map!(
    Escape,
    Enter,
    Tab,
    Backspace,
    Insert,
    Delete,
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    Keypad0,
    Keypad1,
    Keypad2,
    Keypad3,
    Keypad4,
    Keypad5,
    Keypad6,
    Keypad7,
    Keypad8,
    Keypad9,
    KeypadDecimal,
    KeypadDivide,
    KeypadMultiply,
    KeypadSubtract,
    KeypadAdd,
    KeypadEnter,
    KeypadEqual,
    KeypadSeparator,
    KeypadLeft,
    KeypadRight,
    KeypadUp,
    KeypadDown,
    KeypadPageUp,
    KeypadPageDown,
    KeypadHome,
    KeypadEnd,
    KeypadInsert,
    KeypadDelete,
    KeypadBegin,
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    SuperLeft,
    SuperRight,
    MediaPlay,
    MediaPause,
    MediaPlayPause,
    MediaReverse,
    MediaStop,
    MediaFastForward,
    MediaRewind,
    MediaTrackNext,
    MediaTrackPrevious,
    MediaRecord,
    VolumeDown,
    VolumeUp,
    VolumeMute,
);

/// Whether a named key's wire value is a key of contract C-2.0 (client 2.0 and 2.1, host 1.0
/// and 1.1): `ESCAPE` to `KEYPAD_BEGIN`. Every other key, the modifier and media keys of C-2.2
/// and the keys of later minors, travels only on a connection that negotiated client 2.2 or
/// host 1.2 or later: an earlier peer cannot decode it.
#[must_use]
pub fn is_c2_0_named_key(value: i32) -> bool {
    (pb::NamedKey::Escape as i32..=pb::NamedKey::KeypadBegin as i32).contains(&value)
}

/// Whether `event` is a key event of a named key that is not of contract C-2.0
/// ([`is_c2_0_named_key`]).
#[must_use]
pub fn needs_c2_2_keys(event: &InputEvent) -> bool {
    match event {
        InputEvent::Key(KeyEvent { key: Key::Named(named), .. }) => {
            !is_c2_0_named_key(named_key_to_wire(*named))
        }
        _ => false,
    }
}

/// [`needs_c2_2_keys`] of an event on the wire, before it is converted.
#[must_use]
pub fn wire_needs_c2_2_keys(event: &pb::InputEvent) -> bool {
    use pb::input_event::Event;
    use pb::key_event::Key as K;
    match &event.event {
        Some(Event::Key(pb::KeyEvent { key: Some(K::Named(value)), .. })) => {
            !is_c2_0_named_key(*value)
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Environments, kernels, profiles
// ---------------------------------------------------------------------------------------------

impl From<&ExecEnv> for pb::ExecEnv {
    fn from(env: &ExecEnv) -> Self {
        match env {
            ExecEnv::Host => pb::ExecEnv { wsl_distro: String::new() },
            ExecEnv::Wsl { distro } => pb::ExecEnv { wsl_distro: distro.clone() },
        }
    }
}

/// An empty distribution is the host; a named one must be valid ([`ExecEnv::validate`]).
impl TryFrom<pb::ExecEnv> for ExecEnv {
    type Error = ConvertError;

    fn try_from(env: pb::ExecEnv) -> Result<Self> {
        let env = if env.wsl_distro.is_empty() {
            ExecEnv::Host
        } else {
            ExecEnv::Wsl { distro: env.wsl_distro }
        };
        env.validate().map_err(|e| invalid("env", e))?;
        Ok(env)
    }
}

impl TryFrom<&EnvPath> for pb::EnvPath {
    type Error = ConvertError;

    fn try_from(path: &EnvPath) -> Result<Self> {
        match path {
            EnvPath::Host(p) => Ok(pb::EnvPath {
                wsl_distro: String::new(),
                path: p.to_str().ok_or(ConvertError::NonUtf8Path)?.to_owned(),
            }),
            EnvPath::Wsl { distro, .. } if distro.is_empty() => {
                Err(ConvertError::Missing("wsl_distro"))
            }
            EnvPath::Wsl { distro, path } => {
                Ok(pb::EnvPath { wsl_distro: distro.clone(), path: path.clone() })
            }
        }
    }
}

/// Paths from the wire are untrusted (spec §12.1): they are checked with
/// [`EnvPath::validate`] (length, no control characters, valid distribution, absolute WSL path).
impl TryFrom<pb::EnvPath> for EnvPath {
    type Error = ConvertError;

    fn try_from(path: pb::EnvPath) -> Result<Self> {
        let path = if path.wsl_distro.is_empty() {
            EnvPath::Host(PathBuf::from(path.path))
        } else {
            EnvPath::Wsl { distro: path.wsl_distro, path: path.path }
        };
        path.validate().map_err(|e| invalid("path", e))?;
        Ok(path)
    }
}

fn path_to_wire(path: Option<&EnvPath>) -> Result<Option<pb::EnvPath>> {
    path.map(pb::EnvPath::try_from).transpose()
}

/// An optional path field, validated.
pub fn optional_path(path: Option<pb::EnvPath>) -> Result<Option<EnvPath>> {
    path.map(EnvPath::try_from).transpose()
}

impl TryFrom<&LaunchSpec> for pb::LaunchSpec {
    type Error = ConvertError;

    fn try_from(spec: &LaunchSpec) -> Result<Self> {
        Ok(pb::LaunchSpec {
            env: Some((&spec.env).into()),
            program: spec.program.clone(),
            args: spec.args.clone(),
            cwd: path_to_wire(spec.cwd.as_ref())?,
            env_overrides: spec
                .env_overrides
                .iter()
                .map(|(name, value)| pb::EnvVar { name: name.clone(), value: value.clone() })
                .collect(),
            level: kernel_level_to_wire(spec.level),
        })
    }
}

impl TryFrom<pb::LaunchSpec> for LaunchSpec {
    type Error = ConvertError;

    fn try_from(spec: pb::LaunchSpec) -> Result<Self> {
        let launch = LaunchSpec {
            env: spec.env.map(ExecEnv::try_from).transpose()?.unwrap_or(ExecEnv::Host),
            program: spec.program,
            args: spec.args,
            cwd: optional_path(spec.cwd)?,
            env_overrides: spec.env_overrides.into_iter().map(|v| (v.name, v.value)).collect(),
            level: kernel_level_from_wire(spec.level)?,
        };
        launch.validate().map_err(|e| invalid("launch", e))?;
        Ok(launch)
    }
}

impl TryFrom<&Profile> for pb::Profile {
    type Error = ConvertError;

    fn try_from(profile: &Profile) -> Result<Self> {
        Ok(pb::Profile {
            id: profile.id.to_wire(),
            name: profile.name.clone(),
            launch: Some((&profile.launch).try_into()?),
        })
    }
}

impl TryFrom<pb::Profile> for Profile {
    type Error = ConvertError;

    fn try_from(profile: pb::Profile) -> Result<Self> {
        let profile = Profile {
            id: id("id", &profile.id)?,
            name: profile.name,
            launch: required("launch", profile.launch)?.try_into()?,
        };
        profile.validate().map_err(|e| invalid("profile", e))?;
        Ok(profile)
    }
}

impl From<TerminalSize> for pb::TerminalSize {
    fn from(size: TerminalSize) -> Self {
        pb::TerminalSize { cols: u32::from(size.cols()), rows: u32::from(size.rows()) }
    }
}

impl TryFrom<pb::TerminalSize> for TerminalSize {
    type Error = ConvertError;

    fn try_from(size: pb::TerminalSize) -> Result<Self> {
        let (cols, rows) = (u16_field("cols", size.cols)?, u16_field("rows", size.rows)?);
        TerminalSize::new(cols, rows).map_err(|e| invalid("size", e))
    }
}

impl From<KernelExit> for pb::KernelExit {
    fn from(exit: KernelExit) -> Self {
        use pb::kernel_exit::Exit;
        let exit = match exit {
            KernelExit::Code(code) => Exit::Code(code),
            KernelExit::Signal(signal) => Exit::Signal(signal),
            KernelExit::Unknown => Exit::Unknown(true),
        };
        pb::KernelExit { exit: Some(exit) }
    }
}

impl TryFrom<pb::KernelExit> for KernelExit {
    type Error = ConvertError;

    fn try_from(exit: pb::KernelExit) -> Result<Self> {
        use pb::kernel_exit::Exit;
        match required("exit", exit.exit)? {
            Exit::Code(code) => Ok(KernelExit::Code(code)),
            Exit::Signal(signal) => Ok(KernelExit::Signal(signal)),
            Exit::Unknown(true) => Ok(KernelExit::Unknown),
            Exit::Unknown(false) => {
                Err(ConvertError::Invalid { field: "exit", reason: "unknown = false".into() })
            }
        }
    }
}

impl From<KernelState> for pb::KernelState {
    fn from(state: KernelState) -> Self {
        let mut wire = pb::KernelState::default();
        let phase = match state {
            KernelState::Starting => pb::KernelPhase::Starting,
            KernelState::Idle => pb::KernelPhase::Idle,
            KernelState::Busy(run) => {
                wire.run = run.to_wire();
                pb::KernelPhase::Busy
            }
            KernelState::Ending(run) => {
                wire.run = optional_id_bytes(run);
                pb::KernelPhase::Ending
            }
            KernelState::Ended(exit) => {
                wire.exit = Some(exit.into());
                pb::KernelPhase::Ended
            }
            KernelState::Failed(reason) => {
                wire.failure = failure_to_wire(reason);
                pb::KernelPhase::Failed
            }
            KernelState::Lost(reason) => {
                wire.lost = lost_to_wire(reason);
                pb::KernelPhase::Lost
            }
        };
        wire.phase = phase as i32;
        wire
    }
}

impl TryFrom<pb::KernelState> for KernelState {
    type Error = ConvertError;

    fn try_from(state: pb::KernelState) -> Result<Self> {
        let phase = pb::KernelPhase::try_from(state.phase)
            .map_err(|_| ConvertError::UnknownEnum("phase"))?;
        let only_run = state.exit.is_none()
            && state.failure == pb::FailureReason::Unspecified as i32
            && state.lost == pb::LostReason::Unspecified as i32;
        let bare = only_run && state.run.is_empty();
        let extra = || ConvertError::Invalid {
            field: "state",
            reason: format!("fields do not match {phase:?}"),
        };
        let result = match phase {
            pb::KernelPhase::Starting if bare => KernelState::Starting,
            pb::KernelPhase::Idle if bare => KernelState::Idle,
            pb::KernelPhase::Busy if only_run => KernelState::Busy(id("run", &state.run)?),
            pb::KernelPhase::Ending if only_run => {
                KernelState::Ending(optional_id("run", &state.run)?)
            }
            pb::KernelPhase::Ended if state.run.is_empty() => {
                let exit = required("exit", state.exit)?.try_into()?;
                if state.failure != 0 || state.lost != 0 {
                    return Err(extra());
                }
                KernelState::Ended(exit)
            }
            pb::KernelPhase::Failed
                if state.run.is_empty() && state.exit.is_none() && state.lost == 0 =>
            {
                KernelState::Failed(failure_from_wire(state.failure)?)
            }
            pb::KernelPhase::Lost
                if state.run.is_empty() && state.exit.is_none() && state.failure == 0 =>
            {
                KernelState::Lost(lost_from_wire(state.lost)?)
            }
            pb::KernelPhase::Unspecified => return Err(ConvertError::UnknownEnum("phase")),
            _ => return Err(extra()),
        };
        Ok(result)
    }
}

impl TryFrom<&KernelSessionInfo> for pb::KernelSessionInfo {
    type Error = ConvertError;

    fn try_from(info: &KernelSessionInfo) -> Result<Self> {
        Ok(pb::KernelSessionInfo {
            id: info.id.to_wire(),
            surface: info.surface.to_wire(),
            launch: Some((&info.launch).try_into()?),
            level: kernel_level_to_wire(info.level),
            state: Some(info.state.into()),
            size: Some(info.size.into()),
            cwd: path_to_wire(info.cwd.as_ref())?,
            fallback_run: optional_id_bytes(info.fallback_run),
            wsl: info.wsl.as_ref().map(Into::into),
        })
    }
}

impl TryFrom<pb::KernelSessionInfo> for KernelSessionInfo {
    type Error = ConvertError;

    fn try_from(info: pb::KernelSessionInfo) -> Result<Self> {
        Ok(KernelSessionInfo {
            id: id("id", &info.id)?,
            surface: id("surface", &info.surface)?,
            launch: required("launch", info.launch)?.try_into()?,
            level: kernel_level_from_wire(info.level)?,
            state: required("state", info.state)?.try_into()?,
            size: required("size", info.size)?.try_into()?,
            cwd: optional_path(info.cwd)?,
            fallback_run: optional_id("fallback_run", &info.fallback_run)?,
            wsl: info.wsl.map(TryInto::try_into).transpose()?,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Workspaces, views, layouts, surfaces
// ---------------------------------------------------------------------------------------------

impl TryFrom<&Workspace> for pb::Workspace {
    type Error = ConvertError;

    fn try_from(ws: &Workspace) -> Result<Self> {
        Ok(pb::Workspace {
            id: ws.id.to_wire(),
            name: ws.name.clone(),
            roots: ws.roots.iter().map(pb::EnvPath::try_from).collect::<Result<_>>()?,
            views: ws.views.iter().map(|v| v.to_wire()).collect(),
            revision: ws.revision,
        })
    }
}

impl TryFrom<pb::Workspace> for Workspace {
    type Error = ConvertError;

    fn try_from(ws: pb::Workspace) -> Result<Self> {
        let mut workspace = Workspace::new(
            id("id", &ws.id)?,
            ws.name,
            ws.roots.into_iter().map(EnvPath::try_from).collect::<Result<_>>()?,
        )
        .map_err(|e| invalid("workspace", e))?;
        workspace.views = ids("views", &ws.views)?;
        workspace.revision = ws.revision;
        workspace.validate().map_err(|e| invalid("workspace", e))?;
        Ok(workspace)
    }
}

impl From<&Pane> for pb::Pane {
    fn from(pane: &Pane) -> Self {
        pb::Pane {
            id: pane.id.to_wire(),
            surface: pane.surface.to_wire(),
            scroll: pane.scroll.map(|a| pb::ScrollAnchor { cell: a.cell.to_wire(), line: a.line }),
            follow: pane.follow,
        }
    }
}

impl TryFrom<pb::Pane> for Pane {
    type Error = ConvertError;

    fn try_from(pane: pb::Pane) -> Result<Self> {
        let scroll = match pane.scroll {
            Some(a) => Some(ScrollAnchor { cell: id("scroll.cell", &a.cell)?, line: a.line }),
            None => None,
        };
        Ok(Pane {
            id: id("id", &pane.id)?,
            surface: id("surface", &pane.surface)?,
            scroll,
            follow: pane.follow,
        })
    }
}

impl From<&LayoutNode> for pb::LayoutNode {
    fn from(node: &LayoutNode) -> Self {
        use pb::layout_node::Node;
        let node = match node {
            LayoutNode::Leaf(pane) => Node::Pane(pane.into()),
            LayoutNode::Split { axis, children } => Node::Split(pb::Split {
                axis: axis_to_wire(*axis),
                children: children
                    .iter()
                    .map(|(weight, child)| pb::SplitChild {
                        weight: *weight,
                        node: Some(child.into()),
                    })
                    .collect(),
            }),
        };
        pb::LayoutNode { node: Some(node) }
    }
}

/// Converts the tree's structure; the canonical form is checked where a layout is used
/// ([`View`] construction, layout transactions).
impl TryFrom<pb::LayoutNode> for LayoutNode {
    type Error = ConvertError;

    fn try_from(node: pb::LayoutNode) -> Result<Self> {
        use pb::layout_node::Node;
        match required("node", node.node)? {
            Node::Pane(pane) => Ok(LayoutNode::Leaf(pane.try_into()?)),
            Node::Split(split) => Ok(LayoutNode::Split {
                axis: axis_from_wire(split.axis)?,
                children: split
                    .children
                    .into_iter()
                    .map(|child| Ok((child.weight, required("node", child.node)?.try_into()?)))
                    .collect::<Result<_>>()?,
            }),
        }
    }
}

impl From<&View> for pb::View {
    fn from(view: &View) -> Self {
        pb::View {
            id: view.id.to_wire(),
            workspace: view.workspace.to_wire(),
            name: view.name.clone(),
            layout: view.layout.as_ref().map(Into::into),
            revision: view.revision,
            archived_at_ms: view.archived_at.map(|t| t.0),
        }
    }
}

impl TryFrom<pb::View> for View {
    type Error = ConvertError;

    fn try_from(view: pb::View) -> Result<Self> {
        let layout = view.layout.map(LayoutNode::try_from).transpose()?;
        let mut result =
            View::new(id("id", &view.id)?, id("workspace", &view.workspace)?, view.name, layout)
                .map_err(|e| invalid("view", e))?;
        result.revision = view.revision;
        result.archived_at = view.archived_at_ms.map(Timestamp);
        Ok(result)
    }
}

impl From<&Surface> for pb::Surface {
    fn from(surface: &Surface) -> Self {
        pb::Surface {
            id: surface.id.to_wire(),
            title: surface.title.clone(),
            document: surface.document.to_wire(),
            profile: surface.profile.to_wire(),
            kernel: optional_id_bytes(surface.kernel),
            revision: surface.revision,
        }
    }
}

impl TryFrom<pb::Surface> for Surface {
    type Error = ConvertError;

    fn try_from(surface: pb::Surface) -> Result<Self> {
        let mut result = Surface::new(
            id("id", &surface.id)?,
            surface.title,
            id("document", &surface.document)?,
            id("profile", &surface.profile)?,
        )
        .map_err(|e| invalid("surface", e))?;
        result.kernel = optional_id("kernel", &surface.kernel)?;
        result.revision = surface.revision;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------------------------

impl From<OutputSize> for pb::OutputSize {
    fn from(size: OutputSize) -> Self {
        pb::OutputSize {
            lines: size.lines,
            bytes: size.bytes,
            longest_line_cells: size.longest_line_cells,
            first_line: size.first_line,
            removed: removal_to_wire(size.removed),
        }
    }
}

/// The reason of a removal reads as `None` where no line was removed: it only chooses a notice,
/// so it never makes a size invalid ([`removal_from_wire`]).
impl TryFrom<pb::OutputSize> for OutputSize {
    type Error = ConvertError;

    fn try_from(size: pb::OutputSize) -> Result<Self> {
        let removed = removal_from_wire(size.removed).filter(|_| size.first_line > 0);
        let size = OutputSize {
            lines: size.lines,
            bytes: size.bytes,
            longest_line_cells: size.longest_line_cells,
            first_line: size.first_line,
            removed,
        };
        if size.is_valid() { Ok(size) } else { Err(ConvertError::OutOfRange("first_line")) }
    }
}

fn output_size(field: &'static str, size: Option<pb::OutputSize>) -> Result<OutputSize> {
    size.map_or(Ok(OutputSize::default()), OutputSize::try_from)
        .map_err(|_| ConvertError::OutOfRange(field))
}

impl From<OutputSource> for pb::OutputSource {
    fn from(source: OutputSource) -> Self {
        use pb::output_source::Source;
        let source = match source {
            OutputSource::Run(run) => Source::Run(run.to_wire()),
            OutputSource::Cell(cell) => Source::Cell(cell.to_wire()),
        };
        pb::OutputSource { source: Some(source) }
    }
}

impl TryFrom<pb::OutputSource> for OutputSource {
    type Error = ConvertError;

    fn try_from(source: pb::OutputSource) -> Result<Self> {
        use pb::output_source::Source;
        match required("source", source.source)? {
            Source::Run(run) => Ok(OutputSource::Run(id("source.run", &run)?)),
            Source::Cell(cell) => Ok(OutputSource::Cell(id("source.cell", &cell)?)),
        }
    }
}

fn color_to_wire(color: Color) -> Option<pb::Color> {
    use pb::color::Color as C;
    match color {
        Color::Default => None,
        Color::Indexed(i) => Some(pb::Color { color: Some(C::Indexed(u32::from(i))) }),
        Color::Rgb(r, g, b) => {
            Some(pb::Color { color: Some(C::Rgb(u32::from_be_bytes([0, r, g, b]))) })
        }
    }
}

fn color_from_wire(color: Option<pb::Color>) -> Result<Color> {
    use pb::color::Color as C;
    match color.and_then(|c| c.color) {
        None => Ok(Color::Default),
        Some(C::Indexed(i)) => {
            u8::try_from(i).map(Color::Indexed).map_err(|_| ConvertError::OutOfRange("indexed"))
        }
        Some(C::Rgb(rgb)) if rgb <= 0x00FF_FFFF => {
            let [_, r, g, b] = rgb.to_be_bytes();
            Ok(Color::Rgb(r, g, b))
        }
        Some(C::Rgb(_)) => Err(ConvertError::OutOfRange("rgb")),
    }
}

fn style_to_wire(style: &Style) -> Option<pb::Style> {
    (*style != Style::default()).then(|| pb::Style {
        fg: color_to_wire(style.fg),
        bg: color_to_wire(style.bg),
        underline_color: color_to_wire(style.underline_color),
        underline: underline_to_wire(style.underline),
        flags: u32::from(style.flags.bits()),
    })
}

/// A style run on the wire: the next `len` bytes of a line's text in `style` (absent when it
/// is the default style), as `pb::Line::from(&LogicalLine)` writes each run.
#[must_use]
pub fn style_run_to_wire(len: u32, style: &Style) -> pb::StyleRun {
    pb::StyleRun { len, style: style_to_wire(style) }
}

fn style_from_wire(style: Option<pb::Style>) -> Result<Style> {
    let Some(style) = style else { return Ok(Style::default()) };
    Ok(Style {
        fg: color_from_wire(style.fg)?,
        bg: color_from_wire(style.bg)?,
        underline_color: color_from_wire(style.underline_color)?,
        underline: underline_from_wire(style.underline)?,
        flags: StyleFlags::from_bits(
            u8::try_from(style.flags).map_err(|_| ConvertError::OutOfRange("flags"))?,
        ),
    })
}

fn styles_to_wire(text: &StyledText) -> (Vec<pb::StyleRun>, Vec<pb::Link>) {
    let styles = text.styles().iter().map(|r| style_run_to_wire(r.len, &r.style)).collect();
    let links = text
        .links()
        .iter()
        .map(|l| pb::Link { start: l.start, len: l.len, uri: l.uri.clone() })
        .collect();
    (styles, links)
}

fn styled_text(
    field: &'static str,
    text: String,
    styles: Vec<pb::StyleRun>,
    links: Vec<pb::Link>,
) -> Result<StyledText> {
    let styles = styles
        .into_iter()
        .map(|r| Ok(StyleRun { len: r.len, style: style_from_wire(r.style)? }))
        .collect::<Result<Vec<_>>>()?;
    let links =
        links.into_iter().map(|l| Link { start: l.start, len: l.len, uri: l.uri }).collect();
    StyledText::new(text, styles, links).map_err(|e| invalid(field, e))
}

/// [`LineKind`] on the wire; [`LineKind::Other`] keeps its value.
#[must_use]
pub fn line_kind_to_wire(kind: LineKind) -> i32 {
    match kind {
        LineKind::Text => pb::LineKind::Text as i32,
        LineKind::Cleared => pb::LineKind::Cleared as i32,
        LineKind::Other(value) => value,
    }
}

/// [`LineKind`] from the wire. A value this build does not know is a marker of a later minor
/// ([`LineKind::Other`]): unknown kinds of lines read as markers, never as text and never as an
/// error, so one new marker cannot make a page of lines unreadable.
#[must_use]
pub fn line_kind_from_wire(kind: i32) -> LineKind {
    match pb::LineKind::try_from(kind) {
        Ok(pb::LineKind::Text) => LineKind::Text,
        Ok(pb::LineKind::Cleared) => LineKind::Cleared,
        Err(_) => LineKind::Other(kind),
    }
}

impl From<&LogicalLine> for pb::Line {
    fn from(line: &LogicalLine) -> Self {
        let (styles, links) = styles_to_wire(&line.text);
        pb::Line {
            text: line.text.text().to_owned(),
            styles,
            links,
            cells: line.cells,
            continues: line.continues,
            kind: line_kind_to_wire(line.kind),
        }
    }
}

/// A known marker line ([`LineKind::Cleared`]) must carry nothing but its kind. A line of a kind
/// this build does not know reads as that marker ([`LineKind::Other`]) without whatever else it
/// carries.
impl TryFrom<pb::Line> for LogicalLine {
    type Error = ConvertError;

    fn try_from(line: pb::Line) -> Result<Self> {
        let kind = line_kind_from_wire(line.kind);
        if let LineKind::Other(_) = kind {
            return Ok(LogicalLine { kind, ..LogicalLine::default() });
        }
        let line = LogicalLine {
            text: styled_text("line", line.text, line.styles, line.links)?,
            cells: line.cells,
            continues: line.continues,
            kind,
        };
        line.validate().map_err(|e| invalid("line", e))?;
        Ok(line)
    }
}

// ---------------------------------------------------------------------------------------------
// Documents
// ---------------------------------------------------------------------------------------------

fn output_cell_to_wire(cell: &OutputCell) -> pb::OutputCell {
    pb::OutputCell {
        kernel_session: cell.kernel_session.to_wire(),
        started_at_ms: cell.started_at.0,
        output: Some(cell.output.into()),
        sealed: cell.sealed,
    }
}

fn output_cell_from_wire(cell: pb::OutputCell) -> Result<OutputCell> {
    Ok(OutputCell {
        kernel_session: id("kernel_session", &cell.kernel_session)?,
        started_at: Timestamp(cell.started_at_ms),
        output: output_size("output", cell.output)?,
        sealed: cell.sealed,
    })
}

impl From<&Cell> for pb::Cell {
    fn from(cell: &Cell) -> Self {
        use pb::cell::Kind;
        use pb::system_cell::Notice;
        let kind = match &cell.kind {
            CellKind::Command(c) => Kind::Command(pb::CommandCell {
                text: c.text.clone(),
                draft: c.draft.clone(),
                runs: c.runs.iter().map(|r| r.to_wire()).collect(),
                imported: c.imported,
            }),
            CellKind::Markdown { source } => {
                Kind::Markdown(pb::MarkdownCell { source: source.clone() })
            }
            CellKind::Output(output) => Kind::Output(output_cell_to_wire(output)),
            CellKind::System(notice) => Kind::System(pb::SystemCell {
                notice: Some(match notice {
                    SystemNotice::KernelRestarted { kernel_session } => {
                        Notice::KernelRestarted(kernel_session.to_wire())
                    }
                    SystemNotice::SessionEnded { kernel_session, reason } => {
                        Notice::SessionEnded(pb::SessionEnded {
                            kernel_session: kernel_session.to_wire(),
                            reason: lost_to_wire(*reason),
                        })
                    }
                    SystemNotice::StartupOutput(output) => {
                        Notice::StartupOutput(output_cell_to_wire(output))
                    }
                }),
            }),
        };
        pb::Cell { id: cell.id.to_wire(), revision: cell.revision, kind: Some(kind) }
    }
}

impl TryFrom<pb::Cell> for Cell {
    type Error = ConvertError;

    fn try_from(cell: pb::Cell) -> Result<Self> {
        use pb::cell::Kind;
        use pb::system_cell::Notice;
        let kind = match required("kind", cell.kind)? {
            Kind::Command(c) => CellKind::Command(CommandCell {
                text: c.text,
                draft: c.draft,
                runs: ids("runs", &c.runs)?,
                imported: c.imported,
            }),
            Kind::Markdown(m) => CellKind::Markdown { source: m.source },
            Kind::Output(o) => CellKind::Output(output_cell_from_wire(o)?),
            Kind::System(s) => CellKind::System(match required("notice", s.notice)? {
                Notice::KernelRestarted(k) => {
                    SystemNotice::KernelRestarted { kernel_session: id("kernel_restarted", &k)? }
                }
                Notice::SessionEnded(e) => SystemNotice::SessionEnded {
                    kernel_session: id("kernel_session", &e.kernel_session)?,
                    reason: lost_from_wire(e.reason)?,
                },
                Notice::StartupOutput(o) => SystemNotice::StartupOutput(output_cell_from_wire(o)?),
            }),
        };
        let cell = Cell { id: id("id", &cell.id)?, kind, revision: cell.revision };
        cell.validate().map_err(|e| invalid("cell", e))?;
        Ok(cell)
    }
}

/// [`RunStatus`] as its wire status and exit code (non-zero only for `Failed`).
#[must_use]
pub fn run_status_to_wire(status: RunStatus) -> (i32, i32) {
    let (status, code) = match status {
        RunStatus::Queued => (pb::RunStatus::Queued, 0),
        RunStatus::Running => (pb::RunStatus::Running, 0),
        RunStatus::Succeeded => (pb::RunStatus::Succeeded, 0),
        RunStatus::Failed(code) => (pb::RunStatus::Failed, code),
        RunStatus::Interrupted => (pb::RunStatus::Interrupted, 0),
        RunStatus::Unknown => (pb::RunStatus::Unknown, 0),
    };
    (status as i32, code)
}

/// [`RunStatus`] from its wire status and exit code. An exit code is allowed only with
/// `FAILED`, and `FAILED` needs a non-zero one.
pub fn run_status_from_wire(status: i32, exit_code: i32) -> Result<RunStatus> {
    let status = match pb::RunStatus::try_from(status) {
        Ok(pb::RunStatus::Failed) if exit_code != 0 => return Ok(RunStatus::Failed(exit_code)),
        Ok(pb::RunStatus::Failed) => return Err(ConvertError::OutOfRange("exit_code")),
        Ok(pb::RunStatus::Queued) => RunStatus::Queued,
        Ok(pb::RunStatus::Running) => RunStatus::Running,
        Ok(pb::RunStatus::Succeeded) => RunStatus::Succeeded,
        Ok(pb::RunStatus::Interrupted) => RunStatus::Interrupted,
        Ok(pb::RunStatus::Unknown) => RunStatus::Unknown,
        Ok(pb::RunStatus::Unspecified) | Err(_) => return Err(ConvertError::UnknownEnum("status")),
    };
    if exit_code == 0 { Ok(status) } else { Err(ConvertError::OutOfRange("exit_code")) }
}

impl TryFrom<&Run> for pb::Run {
    type Error = ConvertError;

    fn try_from(run: &Run) -> Result<Self> {
        let (status, exit_code) = run_status_to_wire(run.status);
        Ok(pb::Run {
            id: run.id.to_wire(),
            cell: run.cell.to_wire(),
            kernel_session: run.kernel_session.to_wire(),
            execution_number: run.execution_number,
            submitted_text: run.submitted_text.clone(),
            origin: origin_to_wire(run.origin),
            verified: run.verified,
            status,
            exit_code,
            started_at_ms: run.started_at.map(|t| t.0),
            ended_at_ms: run.ended_at.map(|t| t.0),
            cwd_before: path_to_wire(run.cwd_before.as_ref())?,
            cwd_after: path_to_wire(run.cwd_after.as_ref())?,
            output: Some(run.output.into()),
            interactive: run.interactive,
            type_ahead_discarded: run.type_ahead_discarded,
            pinned: run.marks.pinned,
            bookmarked: run.marks.bookmarked,
        })
    }
}

impl TryFrom<pb::Run> for Run {
    type Error = ConvertError;

    fn try_from(run: pb::Run) -> Result<Self> {
        let run = Run {
            id: id("id", &run.id)?,
            cell: id("cell", &run.cell)?,
            kernel_session: id("kernel_session", &run.kernel_session)?,
            execution_number: run.execution_number,
            submitted_text: run.submitted_text,
            origin: origin_from_wire(run.origin)?,
            verified: run.verified,
            status: run_status_from_wire(run.status, run.exit_code)?,
            started_at: run.started_at_ms.map(Timestamp),
            ended_at: run.ended_at_ms.map(Timestamp),
            cwd_before: optional_path(run.cwd_before)?,
            cwd_after: optional_path(run.cwd_after)?,
            output: output_size("output", run.output)?,
            interactive: run.interactive,
            type_ahead_discarded: run.type_ahead_discarded,
            marks: RunMarks { pinned: run.pinned, bookmarked: run.bookmarked },
        };
        run.validate().map_err(|e| invalid("run", e))?;
        Ok(run)
    }
}

impl TryFrom<&DocumentChange> for pb::DocumentChange {
    type Error = ConvertError;

    fn try_from(change: &DocumentChange) -> Result<Self> {
        use pb::document_change::Change;
        let change = match change {
            DocumentChange::CellInserted { after, cell } => {
                Change::CellInserted(pb::CellInserted {
                    after: optional_id_bytes(*after),
                    cell: Some(cell.into()),
                })
            }
            DocumentChange::CellUpdated(cell) => Change::CellUpdated(cell.into()),
            DocumentChange::CellMoved { cell, after } => Change::CellMoved(pb::CellMoved {
                cell: cell.to_wire(),
                after: optional_id_bytes(*after),
            }),
            DocumentChange::CellDeleted(cell) => Change::CellDeleted(cell.to_wire()),
            DocumentChange::RunUpdated(run) => Change::RunUpdated(run.try_into()?),
            DocumentChange::RunRemoved(run) => Change::RunRemoved(run.to_wire()),
            DocumentChange::ItemAdded(item) => Change::ItemAdded(item.into()),
            DocumentChange::ItemRemoved(item) => Change::ItemRemoved(item.to_wire()),
        };
        Ok(pb::DocumentChange { change: Some(change) })
    }
}

impl TryFrom<pb::DocumentChange> for DocumentChange {
    type Error = ConvertError;

    fn try_from(change: pb::DocumentChange) -> Result<Self> {
        use pb::document_change::Change;
        Ok(match required("change", change.change)? {
            Change::CellInserted(c) => DocumentChange::CellInserted {
                after: optional_id("after", &c.after)?,
                cell: required("cell", c.cell)?.try_into()?,
            },
            Change::CellUpdated(cell) => DocumentChange::CellUpdated(cell.try_into()?),
            Change::CellMoved(m) => DocumentChange::CellMoved {
                cell: id("cell", &m.cell)?,
                after: optional_id("after", &m.after)?,
            },
            Change::CellDeleted(cell) => DocumentChange::CellDeleted(id("cell_deleted", &cell)?),
            Change::RunUpdated(run) => DocumentChange::RunUpdated(run.try_into()?),
            Change::RunRemoved(run) => DocumentChange::RunRemoved(id("run_removed", &run)?),
            Change::ItemAdded(item) => DocumentChange::ItemAdded(item.try_into()?),
            Change::ItemRemoved(item) => DocumentChange::ItemRemoved(id("item_removed", &item)?),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Typed output items (spec §9.1; since 2.3)
// ---------------------------------------------------------------------------------------------

impl From<&AssetRef> for pb::AssetRef {
    fn from(asset: &AssetRef) -> Self {
        pb::AssetRef {
            id: asset.id.to_wire(),
            media_type: asset.media_type.clone(),
            size: asset.size,
        }
    }
}

/// Checked ([`AssetRef::validate`]).
impl TryFrom<pb::AssetRef> for AssetRef {
    type Error = ConvertError;

    fn try_from(asset: pb::AssetRef) -> Result<Self> {
        let asset = AssetRef {
            id: id("asset.id", &asset.id)?,
            media_type: asset.media_type,
            size: asset.size,
        };
        asset.validate().map_err(|e| invalid("asset", e))?;
        Ok(asset)
    }
}

/// An [`ItemState`] as its wire state and error reason.
#[must_use]
pub fn item_state_to_wire(state: &ItemState) -> (i32, String) {
    match state {
        ItemState::Ok => (pb::ItemState::Ok as i32, String::new()),
        ItemState::Error(reason) => (pb::ItemState::Error as i32, reason.clone()),
    }
}

/// An [`ItemState`] from its wire state and error reason: a reason only with `ERROR`;
/// `UNSPECIFIED` and an unknown state are refused.
pub fn item_state_from_wire(state: i32, error: String) -> Result<ItemState> {
    match pb::ItemState::try_from(state) {
        Ok(pb::ItemState::Ok) if error.is_empty() => Ok(ItemState::Ok),
        Ok(pb::ItemState::Ok) => Err(ConvertError::Invalid {
            field: "error",
            reason: "a reason without an error".into(),
        }),
        Ok(pb::ItemState::Error) => Ok(ItemState::Error(error)),
        Ok(pb::ItemState::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum("state")),
    }
}

impl From<&OutputItem> for pb::OutputItem {
    fn from(item: &OutputItem) -> Self {
        let (state, error) = item_state_to_wire(&item.state);
        pb::OutputItem {
            id: item.id.to_wire(),
            target: Some(item.target.into()),
            kind: item.kind.clone(),
            schema_version: item.schema_version,
            fallback_preview: item.fallback_preview.clone(),
            fallback_bytes: item.fallback_bytes,
            state,
            error,
            payload_bytes: item.payload_bytes,
            assets: item.assets.iter().map(Into::into).collect(),
            provenance: Some(pb::ItemProvenance {
                kernel_session: item.provenance.kernel_session.to_wire(),
                run: optional_id_bytes(item.provenance.run),
                producer_pid: item.provenance.producer_pid,
            }),
            created_at_ms: item.created_at.0,
        }
    }
}

/// Items from the wire are untrusted (spec §12.1 "CROP producers"): checked with
/// [`OutputItem::validate`]. A list of assets longer than the bound is refused before it is
/// converted.
impl TryFrom<pb::OutputItem> for OutputItem {
    type Error = ConvertError;

    fn try_from(item: pb::OutputItem) -> Result<Self> {
        if item.assets.len() > console_domain::limits::MAX_ITEM_ASSETS {
            return Err(ConvertError::OutOfRange("assets"));
        }
        let provenance = required("provenance", item.provenance)?;
        let item = OutputItem {
            id: id("id", &item.id)?,
            target: required("target", item.target)?.try_into()?,
            kind: item.kind,
            schema_version: item.schema_version,
            fallback_preview: item.fallback_preview,
            fallback_bytes: item.fallback_bytes,
            state: item_state_from_wire(item.state, item.error)?,
            payload_bytes: item.payload_bytes,
            assets: item.assets.into_iter().map(TryInto::try_into).collect::<Result<_>>()?,
            provenance: Provenance {
                kernel_session: id("provenance.kernel_session", &provenance.kernel_session)?,
                run: optional_id("provenance.run", &provenance.run)?,
                producer_pid: provenance.producer_pid,
            },
            created_at: Timestamp(item.created_at_ms),
        };
        item.validate().map_err(|e| invalid("item", e))?;
        Ok(item)
    }
}

// ---------------------------------------------------------------------------------------------
// Workspace settings (spec §10.6, §12.2; since 2.3)
// ---------------------------------------------------------------------------------------------

impl From<&WorkspaceSettings> for pb::WorkspaceSettings {
    fn from(settings: &WorkspaceSettings) -> Self {
        pb::WorkspaceSettings {
            workspace: settings.workspace.to_wire(),
            revision: settings.revision,
            clipboard: clipboard_policy_to_wire(settings.clipboard),
        }
    }
}

impl TryFrom<pb::WorkspaceSettings> for WorkspaceSettings {
    type Error = ConvertError;

    fn try_from(settings: pb::WorkspaceSettings) -> Result<Self> {
        Ok(WorkspaceSettings {
            workspace: id("workspace", &settings.workspace)?,
            revision: settings.revision,
            clipboard: clipboard_policy_from_wire(settings.clipboard)?,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Live screens
// ---------------------------------------------------------------------------------------------

/// The wire form of a path a program reported, or `None` (unknown) when it fails
/// [`EnvPath::validate`]: program-controlled text never makes a message undecodable.
#[must_use]
pub fn reported_path(path: Option<&EnvPath>) -> Option<pb::EnvPath> {
    path.filter(|p| p.validate().is_ok()).and_then(|p| pb::EnvPath::try_from(p).ok())
}

/// Encodes a screen update as its producer sends it. The title and working directory come from
/// the program (OSC 0/2, OSC 7): the title is sanitized ([`sanitize_title`]) and an invalid path
/// is dropped, so the update always decodes.
impl From<&ScreenUpdate> for pb::ScreenUpdate {
    fn from(update: &ScreenUpdate) -> Self {
        let cursor = update.cursor;
        pb::ScreenUpdate {
            run: update.run.to_wire(),
            reset: update.reset,
            size: Some(update.size.into()),
            alternate: update.alternate,
            cursor: Some(pb::Cursor {
                col: u32::from(cursor.col),
                row: u32::from(cursor.row),
                visible: cursor.visible,
                shape: cursor_shape_to_wire(cursor.shape),
                blinking: cursor.blinking,
            }),
            modes: Some(pb::ScreenModes {
                reverse_video: update.modes.reverse_video,
                mouse: mouse_tracking_to_wire(update.modes.mouse),
                bracketed_paste: update.modes.bracketed_paste,
            }),
            title: update.title.as_deref().map(sanitize_title),
            cwd: reported_path(update.cwd.as_ref()),
            rows: update
                .rows
                .iter()
                .map(|(index, row)| {
                    let (styles, links) = styles_to_wire(&row.text);
                    pb::ScreenRow {
                        index: u32::from(*index),
                        text: row.text.text().to_owned(),
                        styles,
                        links,
                        wrapped: row.wrapped,
                    }
                })
                .collect(),
            more: update.more,
        }
    }
}

impl TryFrom<pb::ScreenUpdate> for ScreenUpdate {
    type Error = ConvertError;

    fn try_from(update: pb::ScreenUpdate) -> Result<Self> {
        let cursor = required("cursor", update.cursor)?;
        let modes = required("modes", update.modes)?;
        let update = ScreenUpdate {
            run: id("run", &update.run)?,
            reset: update.reset,
            size: required("size", update.size)?.try_into()?,
            alternate: update.alternate,
            cursor: Cursor {
                col: u16_field("cursor.col", cursor.col)?,
                row: u16_field("cursor.row", cursor.row)?,
                visible: cursor.visible,
                shape: cursor_shape_from_wire(cursor.shape)?,
                blinking: cursor.blinking,
            },
            modes: ScreenModes {
                reverse_video: modes.reverse_video,
                mouse: mouse_tracking_from_wire(modes.mouse)?,
                bracketed_paste: modes.bracketed_paste,
            },
            title: update.title,
            cwd: optional_path(update.cwd)?,
            rows: update
                .rows
                .into_iter()
                .map(|row| {
                    let text = styled_text("row", row.text, row.styles, row.links)?;
                    Ok((
                        u16_field("row.index", row.index)?,
                        ScreenRow { text, wrapped: row.wrapped },
                    ))
                })
                .collect::<Result<_>>()?,
            more: update.more,
        };
        update.validate().map_err(|e| invalid("screen", e))?;
        Ok(update)
    }
}

// ---------------------------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------------------------

impl From<&InputEvent> for pb::InputEvent {
    fn from(event: &InputEvent) -> Self {
        use pb::input_event::Event;
        let event = match event {
            InputEvent::Key(key) => {
                use pb::key_event::Key as K;
                Event::Key(pb::KeyEvent {
                    key: Some(match key.key {
                        Key::Char(c) => K::Char(u32::from(c)),
                        Key::Named(named) => K::Named(named_key_to_wire(named)),
                        Key::Function(n) => K::Function(u32::from(n)),
                    }),
                    action: key_action_to_wire(key.action),
                    modifiers: u32::from(key.modifiers.bits()),
                    text: key.text.clone(),
                    physical: key.physical.map(u32::from),
                    shifted: key.shifted.map(u32::from),
                    windows_vk: key.windows_vk.map(u32::from),
                })
            }
            InputEvent::Text(text) => Event::Text(text.clone()),
            InputEvent::Paste(part) => Event::Paste(pb::PastePart {
                text: part.text.clone(),
                first: part.first,
                last: part.last,
            }),
            InputEvent::Mouse(mouse) => Event::Mouse(pb::MouseEvent {
                action: mouse_action_to_wire(mouse.action),
                button: mouse
                    .button
                    .map_or(pb::MouseButton::Unspecified as i32, mouse_button_to_wire),
                col: u32::from(mouse.col),
                row: u32::from(mouse.row),
                modifiers: u32::from(mouse.modifiers.bits()),
            }),
            InputEvent::Focus(gained) => Event::Focus(*gained),
        };
        pb::InputEvent { event: Some(event) }
    }
}

fn modifiers_from_wire(bits: u32) -> Result<Modifiers> {
    u16::try_from(bits)
        .ok()
        .and_then(Modifiers::from_bits)
        .ok_or(ConvertError::OutOfRange("modifiers"))
}

impl TryFrom<pb::InputEvent> for InputEvent {
    type Error = ConvertError;

    fn try_from(event: pb::InputEvent) -> Result<Self> {
        use pb::input_event::Event;
        let event = match required("event", event.event)? {
            Event::Key(key) => {
                use pb::key_event::Key as K;
                let k = match required("key", key.key)? {
                    K::Char(c) => {
                        Key::Char(char::from_u32(c).ok_or(ConvertError::OutOfRange("char"))?)
                    }
                    K::Named(named) => Key::Named(named_key_from_wire(named)?),
                    K::Function(n) => Key::Function(
                        u8::try_from(n).map_err(|_| ConvertError::OutOfRange("function"))?,
                    ),
                };
                InputEvent::Key(KeyEvent {
                    key: k,
                    action: key_action_from_wire(key.action)?,
                    modifiers: modifiers_from_wire(key.modifiers)?,
                    text: key.text,
                    physical: key.physical.map(|p| u16_field("physical", p)).transpose()?,
                    shifted: key
                        .shifted
                        .map(|c| char::from_u32(c).ok_or(ConvertError::OutOfRange("shifted")))
                        .transpose()?,
                    windows_vk: key.windows_vk.map(|vk| u16_field("windows_vk", vk)).transpose()?,
                })
            }
            Event::Text(text) => InputEvent::Text(text),
            Event::Paste(part) => {
                InputEvent::Paste(PastePart { text: part.text, first: part.first, last: part.last })
            }
            Event::Mouse(mouse) => {
                let button = if mouse.button == pb::MouseButton::Unspecified as i32 {
                    None
                } else {
                    Some(mouse_button_from_wire(mouse.button)?)
                };
                InputEvent::Mouse(MouseEvent {
                    action: mouse_action_from_wire(mouse.action)?,
                    button,
                    col: u16_field("col", mouse.col)?,
                    row: u16_field("row", mouse.row)?,
                    modifiers: modifiers_from_wire(mouse.modifiers)?,
                })
            }
            Event::Focus(gained) => InputEvent::Focus(gained),
        };
        event.validate().map_err(|e| invalid("event", e))?;
        Ok(event)
    }
}

// ---------------------------------------------------------------------------------------------
// Completion and history (spec §3.3, §4.8)
// ---------------------------------------------------------------------------------------------

enum_map!(/// A [`CompletionKind`] on the wire (`UNSPECIFIED` is no kind, see
    /// [`completion_kind_to_wire`]).
    known_completion_kind_to_wire, known_completion_kind_from_wire, CompletionKind,
    pb::CompletionKind, "kind", {
    CompletionKind::Command => pb::CompletionKind::Command,
    CompletionKind::Parameter => pb::CompletionKind::Parameter,
    CompletionKind::Value => pb::CompletionKind::Value,
    CompletionKind::File => pb::CompletionKind::File,
    CompletionKind::Directory => pb::CompletionKind::Directory,
    CompletionKind::Variable => pb::CompletionKind::Variable,
    CompletionKind::Member => pb::CompletionKind::Member,
    CompletionKind::Type => pb::CompletionKind::Type,
    CompletionKind::Keyword => pb::CompletionKind::Keyword,
    CompletionKind::CommandLine => pb::CompletionKind::CommandLine,
});

/// An item's kind on the wire: `UNSPECIFIED` when the source did not say.
#[must_use]
pub fn completion_kind_to_wire(kind: Option<CompletionKind>) -> i32 {
    kind.map_or(pb::CompletionKind::Unspecified as i32, known_completion_kind_to_wire)
}

/// An item's kind from the wire: `UNSPECIFIED`, and a kind of a later minor this build does not
/// know, are `None` (the kind only chooses an icon; the item stays usable).
#[must_use]
pub fn completion_kind_from_wire(kind: i32) -> Option<CompletionKind> {
    known_completion_kind_from_wire(kind).ok()
}

enum_map!(/// [`CompletionSource`] on the wire.
    completion_source_to_wire, completion_source_from_wire, CompletionSource,
    pb::CompletionSource, "source", {
    CompletionSource::Kernel => pb::CompletionSource::Kernel,
    CompletionSource::History => pb::CompletionSource::History,
    CompletionSource::Path => pb::CompletionSource::Path,
});

enum_map!(/// [`KernelCompletion`] on the wire.
    kernel_completion_to_wire, kernel_completion_from_wire, KernelCompletion,
    pb::KernelCompletion, "kernel", {
    KernelCompletion::Answered => pb::KernelCompletion::Answered,
    KernelCompletion::Busy => pb::KernelCompletion::Busy,
    KernelCompletion::TimedOut => pb::KernelCompletion::TimedOut,
    KernelCompletion::Unavailable => pb::KernelCompletion::Unavailable,
});

impl From<&CompletionItem> for pb::CompletionItem {
    fn from(item: &CompletionItem) -> Self {
        pb::CompletionItem {
            text: item.text.clone(),
            replace_before: item.replace_before,
            replace_after: item.replace_after,
            display: item.display.clone(),
            description: item.description.clone(),
            kind: completion_kind_to_wire(item.kind),
            source: completion_source_to_wire(item.source),
        }
    }
}

/// Items from the wire are untrusted text for display (spec §12.2): checked with
/// [`CompletionItem::validate`].
impl TryFrom<pb::CompletionItem> for CompletionItem {
    type Error = ConvertError;

    fn try_from(item: pb::CompletionItem) -> Result<Self> {
        let item = CompletionItem {
            text: item.text,
            replace_before: item.replace_before,
            replace_after: item.replace_after,
            display: item.display,
            description: item.description,
            kind: completion_kind_from_wire(item.kind),
            source: completion_source_from_wire(item.source)?,
        };
        item.validate().map_err(|e| invalid("completion", e))?;
        Ok(item)
    }
}

/// Items as a producer sends them in a reply: at most
/// [`MAX_COMPLETION_ITEMS`](console_domain::limits::MAX_COMPLETION_ITEMS), and no more than fit
/// [`super::COMPLETION_ITEMS_BUDGET`] bytes, so the reply fits one frame (spec §7.2). Returns
/// the items and whether some were left out.
#[must_use]
pub fn completion_items_to_wire(items: &[CompletionItem]) -> (Vec<pb::CompletionItem>, bool) {
    crate::client::take_page(
        items.iter().map(pb::CompletionItem::from),
        console_domain::limits::MAX_COMPLETION_ITEMS,
        super::COMPLETION_ITEMS_BUDGET,
    )
}

impl TryFrom<&HistoryEntry> for pb::HistoryEntry {
    type Error = ConvertError;

    fn try_from(entry: &HistoryEntry) -> Result<Self> {
        let (status, exit_code) = run_status_to_wire(entry.status);
        Ok(pb::HistoryEntry {
            run: entry.run.to_wire(),
            text: entry.text.clone(),
            surface: entry.surface.to_wire(),
            workspace: optional_id_bytes(entry.workspace),
            cwd: path_to_wire(entry.cwd.as_ref())?,
            started_at_ms: entry.started_at.map(|t| t.0),
            status,
            exit_code,
        })
    }
}

impl TryFrom<pb::HistoryEntry> for HistoryEntry {
    type Error = ConvertError;

    fn try_from(entry: pb::HistoryEntry) -> Result<Self> {
        let entry = HistoryEntry {
            run: id("run", &entry.run)?,
            text: entry.text,
            surface: id("surface", &entry.surface)?,
            workspace: optional_id("workspace", &entry.workspace)?,
            cwd: optional_path(entry.cwd)?,
            started_at: entry.started_at_ms.map(Timestamp),
            status: run_status_from_wire(entry.status, entry.exit_code)?,
        };
        entry.validate().map_err(|e| invalid("history entry", e))?;
        Ok(entry)
    }
}

// ---------------------------------------------------------------------------------------------
// OSC 52 clipboard writes (spec §5.6, §12.2)
// ---------------------------------------------------------------------------------------------

/// A [`ClipboardVerdict`] on the wire.
#[must_use]
pub fn clipboard_verdict_to_wire(verdict: ClipboardVerdict) -> i32 {
    let wire = match verdict {
        ClipboardVerdict::Undecided => pb::ClipboardVerdict::Undecided,
        ClipboardVerdict::Allow => pb::ClipboardVerdict::Allow,
        ClipboardVerdict::Deny => pb::ClipboardVerdict::Deny,
    };
    wire as i32
}

/// A [`ClipboardVerdict`] from the wire: `UNSPECIFIED` and a value this build does not know
/// read as [`ClipboardVerdict::Undecided`], never as an allow.
#[must_use]
pub fn clipboard_verdict_from_wire(verdict: i32) -> ClipboardVerdict {
    match pb::ClipboardVerdict::try_from(verdict) {
        Ok(pb::ClipboardVerdict::Allow) => ClipboardVerdict::Allow,
        Ok(pb::ClipboardVerdict::Deny) => ClipboardVerdict::Deny,
        Ok(pb::ClipboardVerdict::Undecided | pb::ClipboardVerdict::Unspecified) | Err(_) => {
            ClipboardVerdict::Undecided
        }
    }
}

impl From<&ClipboardWrite> for pb::ClipboardWrite {
    fn from(write: &ClipboardWrite) -> Self {
        pb::ClipboardWrite {
            run: optional_id_bytes(write.run),
            clipboard: write.clipboard,
            primary: write.primary,
            text: write.text.clone(),
        }
    }
}

/// A write from the wire, checked ([`ClipboardWrite::validate`]).
impl TryFrom<pb::ClipboardWrite> for ClipboardWrite {
    type Error = ConvertError;

    fn try_from(write: pb::ClipboardWrite) -> Result<Self> {
        let write = ClipboardWrite {
            run: optional_id("run", &write.run)?,
            clipboard: write.clipboard,
            primary: write.primary,
            text: write.text,
        };
        write.validate().map_err(|e| invalid("clipboard_write", e))?;
        Ok(write)
    }
}
