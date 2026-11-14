//! Conversions between domain types and their wire forms (spec §3.4, §5.2, §6.2).
//!
//! Wire → domain conversions validate: a value this build cannot represent is an error, never
//! a silent default, except where the schema documents a default (an absent `ExecEnv` is the
//! host).

use std::path::PathBuf;

use console_domain::{
    BlockLifecycle, CommandMeta, EnvPath, ExecEnv, ExitInfo, ExitStatus, LaunchSpec, SessionState,
    Timestamp, Trust,
};

use crate::error::RemoteError;
use crate::pb;

/// A wire value that cannot be converted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    /// A host path is not valid UTF-8, so it cannot be carried in a protobuf string.
    #[error("path is not valid UTF-8 and cannot be sent")]
    NonUtf8Path,
    /// An enum field held `UNSPECIFIED` or a value this build does not know.
    #[error("field `{0}` has an unknown or unspecified value")]
    UnknownEnum(&'static str),
    /// A field combination that the schema does not allow.
    #[error("field `{0}` is inconsistent")]
    Inconsistent(&'static str),
}

impl From<ConvertError> for RemoteError {
    fn from(e: ConvertError) -> Self {
        RemoteError::invalid_request(e.to_string())
    }
}

impl From<&ExecEnv> for pb::ExecEnv {
    fn from(env: &ExecEnv) -> Self {
        match env {
            ExecEnv::Host => pb::ExecEnv { wsl_distro: String::new() },
            ExecEnv::Wsl { distro } => pb::ExecEnv { wsl_distro: distro.clone() },
        }
    }
}

impl From<pb::ExecEnv> for ExecEnv {
    fn from(env: pb::ExecEnv) -> Self {
        if env.wsl_distro.is_empty() {
            ExecEnv::Host
        } else {
            ExecEnv::Wsl { distro: env.wsl_distro }
        }
    }
}

impl TryFrom<&EnvPath> for pb::EnvPath {
    type Error = ConvertError;

    fn try_from(path: &EnvPath) -> Result<Self, Self::Error> {
        match path {
            EnvPath::Host(p) => Ok(pb::EnvPath {
                wsl_distro: String::new(),
                path: p.to_str().ok_or(ConvertError::NonUtf8Path)?.to_owned(),
            }),
            EnvPath::Wsl { distro, path } => {
                if distro.is_empty() {
                    // An empty distro name would read back as a host path.
                    return Err(ConvertError::Inconsistent("wsl_distro"));
                }
                Ok(pb::EnvPath { wsl_distro: distro.clone(), path: path.clone() })
            }
        }
    }
}

impl From<pb::EnvPath> for EnvPath {
    fn from(path: pb::EnvPath) -> Self {
        if path.wsl_distro.is_empty() {
            EnvPath::Host(PathBuf::from(path.path))
        } else {
            EnvPath::Wsl { distro: path.wsl_distro, path: path.path }
        }
    }
}

impl TryFrom<&LaunchSpec> for pb::LaunchSpec {
    type Error = ConvertError;

    fn try_from(spec: &LaunchSpec) -> Result<Self, Self::Error> {
        Ok(pb::LaunchSpec {
            env: Some((&spec.env).into()),
            program: spec.program.clone(),
            args: spec.args.clone(),
            cwd: spec.cwd.as_ref().map(pb::EnvPath::try_from).transpose()?,
            env_overrides: spec
                .env_overrides
                .iter()
                .map(|(name, value)| pb::EnvVar { name: name.clone(), value: value.clone() })
                .collect(),
        })
    }
}

impl From<pb::LaunchSpec> for LaunchSpec {
    fn from(spec: pb::LaunchSpec) -> Self {
        LaunchSpec {
            // An absent environment is the host, as documented in the schema.
            env: spec.env.map_or(ExecEnv::Host, Into::into),
            program: spec.program,
            args: spec.args,
            cwd: spec.cwd.map(Into::into),
            env_overrides: spec.env_overrides.into_iter().map(|v| (v.name, v.value)).collect(),
        }
    }
}

/// Wire form of a session state: the state enum plus the exit status for `Exited`.
#[must_use]
pub fn session_state_to_wire(state: SessionState) -> (pb::SessionState, Option<pb::ExitStatus>) {
    use pb::exit_status::Status;
    let exit = |status| Some(pb::ExitStatus { status: Some(status) });
    match state {
        SessionState::Creating => (pb::SessionState::Creating, None),
        SessionState::Failed => (pb::SessionState::Failed, None),
        SessionState::Running => (pb::SessionState::Running, None),
        SessionState::Terminating => (pb::SessionState::Terminating, None),
        SessionState::Lost => (pb::SessionState::Lost, None),
        SessionState::Exited(ExitStatus::Code(code)) => {
            (pb::SessionState::Exited, exit(Status::Code(code)))
        }
        SessionState::Exited(ExitStatus::Signaled(signal)) => {
            (pb::SessionState::Exited, exit(Status::Signal(signal)))
        }
        SessionState::Exited(ExitStatus::Unknown) => {
            (pb::SessionState::Exited, exit(Status::Unknown(true)))
        }
    }
}

/// Reads a session state from its wire form. An `EXITED` state without a status is read as
/// exit status unknown; a status on any other state is an error.
pub fn session_state_from_wire(
    state: i32,
    exit: Option<&pb::ExitStatus>,
) -> Result<SessionState, ConvertError> {
    use pb::exit_status::Status;
    let state =
        pb::SessionState::try_from(state).map_err(|_| ConvertError::UnknownEnum("state"))?;
    let simple = |s| if exit.is_some() { Err(ConvertError::Inconsistent("exit")) } else { Ok(s) };
    match state {
        pb::SessionState::Unspecified => Err(ConvertError::UnknownEnum("state")),
        pb::SessionState::Creating => simple(SessionState::Creating),
        pb::SessionState::Running => simple(SessionState::Running),
        pb::SessionState::Terminating => simple(SessionState::Terminating),
        pb::SessionState::Lost => simple(SessionState::Lost),
        pb::SessionState::Failed => simple(SessionState::Failed),
        pb::SessionState::Exited => {
            Ok(SessionState::Exited(match exit.and_then(|e| e.status.as_ref()) {
                Some(Status::Code(code)) => ExitStatus::Code(*code),
                Some(Status::Signal(signal)) => ExitStatus::Signaled(*signal),
                Some(Status::Unknown(_)) | None => ExitStatus::Unknown,
            }))
        }
    }
}

impl From<Trust> for pb::Trust {
    fn from(trust: Trust) -> Self {
        match trust {
            Trust::Verified => pb::Trust::Verified,
            Trust::Unverified => pb::Trust::Unverified,
        }
    }
}

/// Reads a trust level. Unknown or unspecified values are read as `Unverified`: trust is
/// never granted by a value this build does not understand (spec §13.2 default).
#[must_use]
pub fn trust_from_wire(trust: i32) -> Trust {
    match pb::Trust::try_from(trust) {
        Ok(pb::Trust::Verified) => Trust::Verified,
        _ => Trust::Unverified,
    }
}

impl From<BlockLifecycle> for pb::BlockLifecycle {
    fn from(lifecycle: BlockLifecycle) -> Self {
        match lifecycle {
            BlockLifecycle::Active => pb::BlockLifecycle::Active,
            BlockLifecycle::Finished => pb::BlockLifecycle::Finished,
            BlockLifecycle::Interrupted => pb::BlockLifecycle::Interrupted,
        }
    }
}

/// Reads a block lifecycle; unknown or unspecified values are an error.
pub fn lifecycle_from_wire(lifecycle: i32) -> Result<BlockLifecycle, ConvertError> {
    match pb::BlockLifecycle::try_from(lifecycle) {
        Ok(pb::BlockLifecycle::Active) => Ok(BlockLifecycle::Active),
        Ok(pb::BlockLifecycle::Finished) => Ok(BlockLifecycle::Finished),
        Ok(pb::BlockLifecycle::Interrupted) => Ok(BlockLifecycle::Interrupted),
        _ => Err(ConvertError::UnknownEnum("lifecycle")),
    }
}

impl TryFrom<&CommandMeta> for pb::CommandMeta {
    type Error = ConvertError;

    fn try_from(meta: &CommandMeta) -> Result<Self, Self::Error> {
        Ok(pb::CommandMeta {
            command: meta.command.clone(),
            cwd: meta.cwd.as_ref().map(pb::EnvPath::try_from).transpose()?,
            started_ms: meta.started_at.map(|t| t.0),
            ended_ms: meta.ended_at.map(|t| t.0),
            exit_code: match meta.exit {
                Some(ExitInfo::Code(code)) => Some(code),
                _ => None,
            },
            exit_unknown: meta.exit == Some(ExitInfo::Unknown),
        })
    }
}

impl TryFrom<pb::CommandMeta> for CommandMeta {
    type Error = ConvertError;

    fn try_from(meta: pb::CommandMeta) -> Result<Self, Self::Error> {
        let exit = match (meta.exit_code, meta.exit_unknown) {
            (Some(_), true) => return Err(ConvertError::Inconsistent("exit_unknown")),
            (Some(code), false) => Some(ExitInfo::Code(code)),
            (None, true) => Some(ExitInfo::Unknown),
            (None, false) => None,
        };
        Ok(CommandMeta {
            command: meta.command,
            cwd: meta.cwd.map(Into::into),
            started_at: meta.started_ms.map(Timestamp),
            ended_at: meta.ended_ms.map(Timestamp),
            exit,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_env_round_trips_and_absent_means_host() {
        for env in [ExecEnv::Host, ExecEnv::Wsl { distro: "Ubuntu".into() }] {
            assert_eq!(ExecEnv::from(pb::ExecEnv::from(&env)), env);
        }
        let spec: LaunchSpec = pb::LaunchSpec::default().into();
        assert_eq!(spec.env, ExecEnv::Host);
    }

    #[test]
    fn env_paths_keep_their_environment() {
        let host = EnvPath::Host(PathBuf::from("C:\\src\\app"));
        let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/mnt/c/src/app".into() };
        for path in [host, wsl] {
            let wire = pb::EnvPath::try_from(&path).unwrap();
            assert_eq!(EnvPath::from(wire), path);
        }
    }

    #[test]
    fn a_wsl_path_without_a_distro_is_refused() {
        // It would otherwise read back as a host path (spec §11.3: never confuse the two).
        let bad = EnvPath::Wsl { distro: String::new(), path: "/home/u".into() };
        assert_eq!(pb::EnvPath::try_from(&bad), Err(ConvertError::Inconsistent("wsl_distro")));
    }

    #[test]
    fn launch_spec_round_trips() {
        let spec = LaunchSpec {
            env: ExecEnv::Wsl { distro: "Debian".into() },
            program: "/usr/bin/zsh".into(),
            args: vec!["-l".into(), "-i".into()],
            cwd: Some(EnvPath::Wsl { distro: "Debian".into(), path: "/srv/app".into() }),
            env_overrides: vec![("LANG".into(), "C.UTF-8".into()), ("EMPTY".into(), String::new())],
        };
        let wire = pb::LaunchSpec::try_from(&spec).unwrap();
        assert_eq!(LaunchSpec::from(wire), spec);
    }

    #[test]
    fn every_session_state_round_trips() {
        let states = [
            SessionState::Creating,
            SessionState::Failed,
            SessionState::Running,
            SessionState::Terminating,
            SessionState::Lost,
            SessionState::Exited(ExitStatus::Code(0)),
            SessionState::Exited(ExitStatus::Code(-1073741510)),
            SessionState::Exited(ExitStatus::Signaled(9)),
            SessionState::Exited(ExitStatus::Unknown),
        ];
        for state in states {
            let (wire, exit) = session_state_to_wire(state);
            assert_eq!(session_state_from_wire(wire as i32, exit.as_ref()), Ok(state));
        }
    }

    #[test]
    fn bad_session_states_are_errors() {
        assert_eq!(session_state_from_wire(0, None), Err(ConvertError::UnknownEnum("state")));
        assert_eq!(session_state_from_wire(999, None), Err(ConvertError::UnknownEnum("state")));
        let exit = pb::ExitStatus { status: Some(pb::exit_status::Status::Code(1)) };
        assert_eq!(
            session_state_from_wire(pb::SessionState::Running as i32, Some(&exit)),
            Err(ConvertError::Inconsistent("exit"))
        );
        // EXITED with no status is still an exit; the status is unknown, not invented.
        assert_eq!(
            session_state_from_wire(pb::SessionState::Exited as i32, None),
            Ok(SessionState::Exited(ExitStatus::Unknown))
        );
    }

    #[test]
    fn unknown_trust_values_are_never_verified() {
        assert_eq!(trust_from_wire(pb::Trust::Verified as i32), Trust::Verified);
        assert_eq!(trust_from_wire(pb::Trust::Unverified as i32), Trust::Unverified);
        assert_eq!(trust_from_wire(pb::Trust::Unspecified as i32), Trust::Unverified);
        assert_eq!(trust_from_wire(77), Trust::Unverified);
        assert_eq!(pb::Trust::from(Trust::Verified), pb::Trust::Verified);
    }

    #[test]
    fn lifecycles_round_trip_and_unknown_is_an_error() {
        for lifecycle in
            [BlockLifecycle::Active, BlockLifecycle::Finished, BlockLifecycle::Interrupted]
        {
            let wire = pb::BlockLifecycle::from(lifecycle);
            assert_eq!(lifecycle_from_wire(wire as i32), Ok(lifecycle));
        }
        assert_eq!(lifecycle_from_wire(0), Err(ConvertError::UnknownEnum("lifecycle")));
        assert_eq!(lifecycle_from_wire(42), Err(ConvertError::UnknownEnum("lifecycle")));
    }

    #[test]
    fn command_meta_round_trips_without_inventing_fields() {
        let empty = CommandMeta::default();
        let wire = pb::CommandMeta::try_from(&empty).unwrap();
        assert_eq!(wire.command, None);
        assert_eq!(wire.exit_code, None);
        assert!(!wire.exit_unknown);
        assert_eq!(CommandMeta::try_from(wire), Ok(empty));

        for exit in [Some(ExitInfo::Code(0)), Some(ExitInfo::Code(101)), Some(ExitInfo::Unknown)] {
            let meta = CommandMeta {
                command: Some("cargo test".into()),
                cwd: Some(EnvPath::Host(PathBuf::from("/srv/app"))),
                started_at: Some(Timestamp(1_000)),
                ended_at: Some(Timestamp(4_000)),
                exit,
            };
            let wire = pb::CommandMeta::try_from(&meta).unwrap();
            assert_eq!(CommandMeta::try_from(wire), Ok(meta));
        }
    }

    #[test]
    fn contradictory_exit_fields_are_refused() {
        let wire = pb::CommandMeta { exit_code: Some(0), exit_unknown: true, ..Default::default() };
        assert_eq!(CommandMeta::try_from(wire), Err(ConvertError::Inconsistent("exit_unknown")));
    }

    #[test]
    fn conversion_errors_become_invalid_request() {
        let err: RemoteError = ConvertError::UnknownEnum("state").into();
        assert_eq!(err.code, pb::ErrorCode::InvalidRequest);
    }
}
