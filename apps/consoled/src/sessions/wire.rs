//! A session's state in its wire form, `pb::SessionInfo` (spec §6.2, §6.3; contract C-1.5).

use std::path::PathBuf;

use console_domain::{EnvPath, LaunchSpec};
use console_mux::session::{
    FailureReason, LaunchPath, PlainReason, SessionInfo, SessionVerification, VerificationLoss,
};
use console_protocol::convert::session_state_to_wire;
use console_protocol::pb;
use console_terminal::{Modes, MouseEncoding, MouseTracking};

/// The wire form of a session's state. `surface_id` stays empty: surfaces belong to the
/// workspace state, which the daemon does not hold yet (M3).
pub fn session_info(info: &SessionInfo, launch: &LaunchSpec) -> pb::SessionInfo {
    let (state, exit) = session_state_to_wire(info.state);
    let (verification, lost) = verification(info.verification);
    pb::SessionInfo {
        session_id: info.id.to_bytes().to_vec(),
        surface_id: Vec::new(),
        document_id: info.document.to_bytes().to_vec(),
        state: state as i32,
        exit,
        cols: u32::from(info.size.0),
        rows: u32::from(info.size.1),
        // A launch spec that came from the wire converts back without loss.
        launch: pb::LaunchSpec::try_from(launch).ok(),
        title: info.title.clone().unwrap_or_default(),
        // The path as the shell reported it, in the session's own environment (spec §6.6).
        cwd: info
            .cwd
            .as_ref()
            .and_then(|cwd| pb::EnvPath::try_from(&EnvPath::Host(PathBuf::from(&cwd.path))).ok()),
        integrated: info.verification == SessionVerification::Verified,
        modes: Some(modes(&info.modes)),
        verification: verification as i32,
        verification_lost_reason: lost as i32,
        plain_reason: plain_reason(info.launch) as i32,
        failure_reason: info.failure.map_or(pb::SessionFailureReason::Unspecified, failure) as i32,
        output_incomplete: info.output_incomplete,
        terminal_held: info.terminal_held,
        memory_limited: info.memory_limited,
    }
}

fn modes(modes: &Modes) -> pb::TerminalModes {
    let mouse = match modes.mouse_tracking {
        MouseTracking::Off => pb::MouseMode::Off,
        MouseTracking::X10 => pb::MouseMode::X10,
        MouseTracking::Click => pb::MouseMode::Normal,
        MouseTracking::Drag => pb::MouseMode::ButtonEvent,
        MouseTracking::Motion => pb::MouseMode::AnyEvent,
    };
    pb::TerminalModes {
        app_cursor: modes.app_cursor,
        app_keypad: modes.app_keypad,
        // The VT screen does not track modifyOtherKeys or win32-input-mode yet.
        modify_other_keys: 0,
        kitty_flags: u32::from(modes.kitty_keyboard),
        win32_input: false,
        bracketed_paste: modes.bracketed_paste,
        mouse: mouse as i32,
        mouse_sgr: modes.mouse_encoding == MouseEncoding::Sgr,
        focus_events: modes.focus_events,
        alt_screen: modes.alt_screen,
    }
}

fn verification(
    verification: SessionVerification,
) -> (pb::SessionVerification, pb::VerificationLostReason) {
    use pb::SessionVerification as V;
    use pb::VerificationLostReason as R;
    match verification {
        SessionVerification::Unavailable => (V::Unavailable, R::Unspecified),
        SessionVerification::Pending => (V::Pending, R::Unspecified),
        SessionVerification::Verified => (V::Verified, R::Unspecified),
        SessionVerification::Ended => (V::Ended, R::Unspecified),
        SessionVerification::Lost(loss) => (
            V::Lost,
            match loss {
                VerificationLoss::ConflictingHello => R::ConflictingHello,
                VerificationLoss::InvalidHello => R::InvalidHello,
                VerificationLoss::Revoked => R::Revoked,
            },
        ),
    }
}

fn plain_reason(launch: Option<LaunchPath>) -> pb::SessionPlainReason {
    use pb::SessionPlainReason as P;
    match launch {
        None | Some(LaunchPath::Integrated(_)) => P::Unspecified,
        Some(LaunchPath::Plain(PlainReason::NotAvailable)) => P::NotAvailable,
        Some(LaunchPath::Plain(PlainReason::NotPrepared)) => P::NotPrepared,
        Some(LaunchPath::Plain(PlainReason::AccessDenied)) => P::AccessDenied,
        Some(LaunchPath::Plain(PlainReason::Disabled)) => P::Disabled,
    }
}

fn failure(reason: FailureReason) -> pb::SessionFailureReason {
    use pb::SessionFailureReason as F;
    match reason {
        FailureReason::UnsupportedEnvironment => F::UnsupportedEnvironment,
        FailureReason::ProgramNotAbsolute => F::ProgramNotAbsolute,
        FailureReason::ProgramNotFound => F::ProgramNotFound,
        FailureReason::CwdNotFound => F::CwdNotFound,
        FailureReason::BatchScript => F::BatchScript,
        FailureReason::InvalidArgument => F::InvalidArgument,
        FailureReason::InvalidEnvironment => F::InvalidEnvironment,
        FailureReason::PtyUnavailable => F::PtyUnavailable,
        FailureReason::AccessDenied => F::AccessDenied,
        FailureReason::SpawnFailed => F::SpawnFailed,
        FailureReason::EngineUnavailable => F::EngineUnavailable,
        // A reason this build does not know yet: the state says FAILED all the same.
        _ => F::Unspecified,
    }
}

#[cfg(test)]
mod tests {
    use console_domain::{DocumentId, ExecEnv, ExitStatus, SessionState, TerminalSessionId};
    use console_mux::session::{IntegrationLevel, SessionCwd};

    use super::*;

    fn base() -> SessionInfo {
        SessionInfo {
            id: TerminalSessionId::new(),
            document: DocumentId::new(),
            state: SessionState::Running,
            failure: None,
            launch: Some(LaunchPath::Integrated(IntegrationLevel::Full)),
            pid: Some(77),
            size: (120, 40),
            title: Some("t".into()),
            cwd: Some(SessionCwd {
                path: "C:\\src".into(),
                trust: console_domain::Trust::Verified,
            }),
            modes: Modes::default(),
            verification: SessionVerification::Verified,
            output_incomplete: true,
            terminal_held: true,
            memory_limited: true,
            processes_at_end: None,
            sink_failed: false,
        }
    }

    fn launch() -> LaunchSpec {
        LaunchSpec {
            env: ExecEnv::Host,
            program: "C:\\Windows\\System32\\cmd.exe".into(),
            args: vec!["/d".into()],
            cwd: None,
            env_overrides: vec![("A".into(), "b".into())],
        }
    }

    #[test]
    fn every_field_is_mapped() {
        let info = base();
        let wire = session_info(&info, &launch());
        assert_eq!(wire.session_id, info.id.to_bytes());
        assert_eq!(wire.document_id, info.document.to_bytes());
        assert!(wire.surface_id.is_empty());
        assert_eq!(wire.state, pb::SessionState::Running as i32);
        assert_eq!(wire.exit, None);
        assert_eq!((wire.cols, wire.rows), (120, 40));
        assert_eq!(
            wire.launch.as_ref().map(|l| l.program.as_str()),
            Some("C:\\Windows\\System32\\cmd.exe")
        );
        assert_eq!(wire.launch.as_ref().map(|l| l.env_overrides.len()), Some(1));
        assert_eq!(wire.title, "t");
        assert_eq!(wire.cwd.as_ref().map(|c| c.path.as_str()), Some("C:\\src"));
        assert!(wire.integrated);
        assert_eq!(wire.verification, pb::SessionVerification::Verified as i32);
        assert_eq!(wire.verification_lost_reason, 0);
        assert_eq!(wire.plain_reason, 0);
        assert_eq!(wire.failure_reason, 0);
        assert!(wire.output_incomplete && wire.terminal_held && wire.memory_limited);
        assert!(wire.modes.is_some());
    }

    #[test]
    fn states_reasons_and_modes_are_mapped() {
        let mut info = base();
        info.state = SessionState::Exited(ExitStatus::Code(3));
        info.verification = SessionVerification::Lost(VerificationLoss::Revoked);
        info.launch = Some(LaunchPath::Plain(PlainReason::Disabled));
        info.modes.mouse_tracking = MouseTracking::Drag;
        info.modes.mouse_encoding = MouseEncoding::Sgr;
        info.modes.kitty_keyboard = 5;
        info.modes.alt_screen = true;
        let wire = session_info(&info, &launch());
        assert_eq!(wire.state, pb::SessionState::Exited as i32);
        assert_eq!(
            wire.exit,
            Some(pb::ExitStatus { status: Some(pb::exit_status::Status::Code(3)) })
        );
        assert!(!wire.integrated, "integrated only while verified");
        assert_eq!(wire.verification, pb::SessionVerification::Lost as i32);
        assert_eq!(wire.verification_lost_reason, pb::VerificationLostReason::Revoked as i32);
        assert_eq!(wire.plain_reason, pb::SessionPlainReason::Disabled as i32);
        let modes = wire.modes.unwrap();
        assert_eq!(modes.mouse, pb::MouseMode::ButtonEvent as i32);
        assert!(modes.mouse_sgr && modes.alt_screen);
        assert_eq!(modes.kitty_flags, 5);

        info.state = SessionState::Failed;
        info.failure = Some(FailureReason::ProgramNotFound);
        let wire = session_info(&info, &launch());
        assert_eq!(wire.state, pb::SessionState::Failed as i32);
        assert_eq!(wire.failure_reason, pb::SessionFailureReason::ProgramNotFound as i32);
    }
}
