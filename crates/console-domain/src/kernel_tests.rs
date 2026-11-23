//! Tests for kernel sessions: sequential execution, queueing, execution numbers, Raw kernels,
//! restart, and final states (spec §3.6, §4.2, §6.6).

use std::path::PathBuf;

use proptest::prelude::*;

use super::*;

fn launch(level: KernelLevel) -> LaunchSpec {
    LaunchSpec {
        env: ExecEnv::Host,
        program: "pwsh".into(),
        args: vec!["-NoLogo".into()],
        cwd: Some(EnvPath::Host(PathBuf::from("C:\\src"))),
        env_overrides: vec![("A".into(), "1".into())],
        level,
    }
}

fn size() -> TerminalSize {
    TerminalSize::new(120, 30).unwrap()
}

fn session(level: KernelLevel) -> KernelSession {
    KernelSession::new(KernelSessionId::new(), SurfaceId::new(), launch(level), size()).unwrap()
}

/// What an event that ended the session left behind.
fn ended_with(applied: Result<Applied, KernelError>) -> Termination {
    match applied {
        Ok(Applied::Ended(termination)) => termination,
        other => panic!("expected the session to end, got {other:?}"),
    }
}

fn idle(level: KernelLevel) -> KernelSession {
    let mut k = session(level);
    assert_eq!(k.apply(KernelEvent::Hello(level)), Ok(Applied::Continued));
    k
}

#[test]
fn a_new_kernel_starts_and_becomes_idle_on_hello() {
    let mut k = session(KernelLevel::Full);
    assert_eq!(k.state(), KernelState::Starting);
    assert_eq!(k.apply(KernelEvent::Hello(KernelLevel::Full)), Ok(Applied::Continued));
    assert_eq!(k.state(), KernelState::Idle);
    assert_eq!(k.runs_started(), 0);
}

#[test]
fn runs_execute_one_at_a_time_in_submission_order() {
    // Spec §3.6: one run at a time; further submissions queue and run in order.
    let mut k = idle(KernelLevel::Full);
    let (a, b, c) = (RunId::new(), RunId::new(), RunId::new());
    k.submit(a).unwrap();
    assert_eq!(k.dispatch(), Some(a));
    k.submit(b).unwrap();
    k.submit(c).unwrap();
    assert_eq!(k.dispatch(), None, "busy: nothing else is handed to the kernel");
    assert_eq!(k.queued().collect::<Vec<_>>(), vec![b, c]);
    assert_eq!(k.run_started(a), Ok(1));
    k.run_finished(a).unwrap();
    assert_eq!(k.dispatch(), Some(b));
    assert_eq!(k.run_started(b), Ok(2));
    k.run_finished(b).unwrap();
    assert_eq!(k.dispatch(), Some(c));
    assert_eq!(k.run_started(c), Ok(3));
}

#[test]
fn submissions_queue_while_the_kernel_starts() {
    let mut k = session(KernelLevel::Full);
    let a = RunId::new();
    k.submit(a).unwrap();
    assert_eq!(k.dispatch(), None, "not before Hello");
    k.apply(KernelEvent::Hello(KernelLevel::Full)).unwrap();
    assert_eq!(k.dispatch(), Some(a));
}

#[test]
fn a_run_is_submitted_once_and_started_once() {
    let mut k = idle(KernelLevel::Full);
    let a = RunId::new();
    k.submit(a).unwrap();
    assert_eq!(k.submit(a), Err(KernelError::AlreadySubmitted(a)));
    k.dispatch();
    assert_eq!(k.submit(a), Err(KernelError::AlreadySubmitted(a)));
    assert_eq!(k.run_started(a), Ok(1));
    assert_eq!(k.run_started(a), Err(KernelError::AlreadyStarted(a)));
    let other = RunId::new();
    assert_eq!(k.run_started(other), Err(KernelError::NotExecuting(other)));
    assert_eq!(k.run_finished(other), Err(KernelError::NotExecuting(other)));
}

#[test]
fn queued_runs_can_be_cancelled_but_not_a_dispatched_one() {
    let mut k = idle(KernelLevel::Prompt);
    let (a, b) = (RunId::new(), RunId::new());
    k.submit(a).unwrap();
    k.submit(b).unwrap();
    assert_eq!(k.dispatch(), Some(a));
    assert_eq!(k.cancel(a), Err(KernelError::NotQueued(a)));
    k.cancel(b).unwrap();
    assert_eq!(k.queued().count(), 0);
}

#[test]
fn a_raw_kernel_is_one_permanent_run() {
    // Spec §6.6: a Raw-level kernel goes from Starting to a single permanent Busy run.
    let mut k = session(KernelLevel::Raw);
    let run = RunId::new();
    k.submit(run).unwrap();
    assert_eq!(k.submit(RunId::new()), Err(KernelError::WrongState(KernelState::Starting)));
    assert_eq!(k.dispatch(), Some(run));
    assert_eq!(k.state(), KernelState::Busy(run));
    assert_eq!(k.run_started(run), Ok(1));
    assert_eq!(k.submit(RunId::new()), Err(KernelError::WrongState(KernelState::Busy(run))));
    assert_eq!(k.run_finished(run), Err(KernelError::WrongLevel(KernelLevel::Raw)));
    let ended = ended_with(k.apply(KernelEvent::Exited(KernelExit::Code(0))));
    assert_eq!(ended.run_in_progress, Some(run));
    assert_eq!(k.state(), KernelState::Ended(KernelExit::Code(0)));
}

#[test]
fn a_raw_kernel_has_no_hello() {
    let mut k = session(KernelLevel::Raw);
    assert_eq!(
        k.apply(KernelEvent::Hello(KernelLevel::Raw)),
        Err(KernelError::WrongLevel(KernelLevel::Raw))
    );
    assert_eq!(k.state(), KernelState::Starting);
}

#[test]
fn a_kernel_whose_integration_does_not_come_up_falls_back_to_its_fallback_run() {
    // Spec §4.2 fallback: Starting → Hello(Raw) → the fallback run executes without a dispatch
    // (the session host started it) → the session ends. The commands queued meanwhile cannot
    // run in a Raw session: they are left behind for the daemon to withdraw.
    for requested in [KernelLevel::Full, KernelLevel::Prompt] {
        let fallback = RunId::new();
        let mut k = session(requested).with_fallback_run(fallback).unwrap();
        assert_eq!(k.fallback_run(), Some(fallback));
        let queued = RunId::new();
        k.submit(queued).unwrap();
        let left = k.apply(KernelEvent::Hello(KernelLevel::Raw)).unwrap();
        assert_eq!(left, Applied::FellBack { withdrawn: vec![queued] });
        assert_eq!((k.level(), k.state()), (KernelLevel::Raw, KernelState::Busy(fallback)));
        assert_eq!(k.queued().count(), 0);
        assert_eq!(k.dispatch(), None, "nothing to dispatch: the host started the run");
        assert_eq!(
            k.submit(RunId::new()),
            Err(KernelError::WrongState(KernelState::Busy(fallback)))
        );
        // A daemon restarted before the host reported the start recognises the run.
        let restored = KernelSession::restore(k.info(), 0, false, []).unwrap();
        assert_eq!(restored, k);
        assert_eq!(k.run_started(fallback), Ok(1));
        assert_eq!(k.run_finished(fallback), Err(KernelError::WrongLevel(KernelLevel::Raw)));
        let restored = KernelSession::restore(k.info(), 1, true, []).unwrap();
        assert_eq!(restored, k);
        let ended = ended_with(k.apply(KernelEvent::Exited(KernelExit::Code(0))));
        assert_eq!(ended, Termination { run_in_progress: Some(fallback), never_started: vec![] });
    }
}

#[test]
fn only_a_session_with_a_fallback_run_falls_back_to_raw() {
    // A session for a 1.0 host has none and never falls back this way; a Raw launch has its
    // one run instead.
    let mut k = session(KernelLevel::Full);
    assert_eq!(
        k.apply(KernelEvent::Hello(KernelLevel::Raw)),
        Err(KernelError::WrongLevel(KernelLevel::Raw))
    );
    assert_eq!(k.state(), KernelState::Starting);
    assert_eq!(
        session(KernelLevel::Raw).with_fallback_run(RunId::new()),
        Err(KernelError::WrongLevel(KernelLevel::Raw))
    );
    let mut idle = idle(KernelLevel::Full);
    assert!(idle.clone().with_fallback_run(RunId::new()).is_err(), "from creation only");
    assert_eq!(
        idle.apply(KernelEvent::Hello(KernelLevel::Raw)),
        Err(KernelError::WrongState(KernelState::Idle))
    );
}
#[test]
fn integration_may_fall_back_but_never_up() {
    // Spec §4.2: a Full kernel whose integration fails falls back to a lower level.
    let mut k = session(KernelLevel::Full);
    k.apply(KernelEvent::Hello(KernelLevel::Prompt)).unwrap();
    assert_eq!(k.level(), KernelLevel::Prompt);
    assert!(!k.level().verifies_runs());

    let mut k = session(KernelLevel::Prompt);
    assert_eq!(
        k.apply(KernelEvent::Hello(KernelLevel::Full)),
        Err(KernelError::WrongLevel(KernelLevel::Full))
    );
    assert!(KernelLevel::Full.verifies_runs());
}

#[test]
fn ending_keeps_the_executing_run_until_the_kernel_exits() {
    let mut k = idle(KernelLevel::Full);
    let (a, b) = (RunId::new(), RunId::new());
    k.submit(a).unwrap();
    k.dispatch();
    k.submit(b).unwrap();
    k.apply(KernelEvent::EndRequested).unwrap();
    assert_eq!(k.state(), KernelState::Ending(Some(a)));
    assert_eq!(k.submit(RunId::new()), Err(KernelError::WrongState(KernelState::Ending(Some(a)))));
    assert_eq!(k.dispatch(), None);
    let ended = ended_with(k.apply(KernelEvent::Exited(KernelExit::Signal(1))));
    assert_eq!(ended, Termination { run_in_progress: Some(a), never_started: vec![b] });
}

#[test]
fn losing_the_host_interrupts_the_run_and_drops_the_queue() {
    let mut k = idle(KernelLevel::Full);
    let (a, b, c) = (RunId::new(), RunId::new(), RunId::new());
    for run in [a, b, c] {
        k.submit(run).unwrap();
    }
    k.dispatch();
    let lost = ended_with(k.apply(KernelEvent::Lost(LostReason::WslStopped)));
    assert_eq!(lost.run_in_progress, Some(a));
    assert_eq!(lost.never_started, vec![b, c]);
    assert_eq!(k.queued().count(), 0);
    assert_eq!(k.state(), KernelState::Lost(LostReason::WslStopped));
}

#[test]
fn a_kernel_that_cannot_start_fails() {
    let mut k = session(KernelLevel::Full);
    let ended = k.apply(KernelEvent::SpawnFailed(FailureReason::AccessDenied));
    assert_eq!(ended, Ok(Applied::Ended(Termination::default())));
    assert_eq!(k.state(), KernelState::Failed(FailureReason::AccessDenied));
    let mut k = idle(KernelLevel::Full);
    assert!(k.apply(KernelEvent::SpawnFailed(FailureReason::Other)).is_err());
}

#[test]
fn a_raw_kernel_that_cannot_start_fails_with_its_run_unstarted() {
    // A Raw-level kernel is Busy with its one run from the start; until that run started, a
    // spawn failure is still a failure (spec §6.6 `Failed`), also after an end was requested.
    let mut k = session(KernelLevel::Raw);
    let run = RunId::new();
    k.submit(run).unwrap();
    k.dispatch();
    let failed = ended_with(k.apply(KernelEvent::SpawnFailed(FailureReason::ProgramNotFound)));
    assert_eq!(failed.run_in_progress, Some(run));
    assert_eq!(k.state(), KernelState::Failed(FailureReason::ProgramNotFound));

    let mut k = session(KernelLevel::Raw);
    k.submit(run).unwrap();
    k.dispatch();
    k.apply(KernelEvent::EndRequested).unwrap();
    assert_eq!(k.state(), KernelState::Ending(Some(run)));
    k.apply(KernelEvent::SpawnFailed(FailureReason::AccessDenied)).unwrap();
    assert_eq!(k.state(), KernelState::Failed(FailureReason::AccessDenied));

    // Once the run started, the kernel did start: no spawn failure any more.
    let mut k = session(KernelLevel::Raw);
    k.submit(run).unwrap();
    k.dispatch();
    k.run_started(run).unwrap();
    assert!(k.apply(KernelEvent::SpawnFailed(FailureReason::Other)).is_err());
}

#[test]
fn a_kernel_ended_while_starting_can_still_fail_to_start() {
    let mut k = session(KernelLevel::Full);
    k.apply(KernelEvent::EndRequested).unwrap();
    k.apply(KernelEvent::SpawnFailed(FailureReason::HostUnavailable)).unwrap();
    assert_eq!(k.state(), KernelState::Failed(FailureReason::HostUnavailable));
    let mut k = idle(KernelLevel::Full);
    k.apply(KernelEvent::EndRequested).unwrap();
    assert!(k.apply(KernelEvent::SpawnFailed(FailureReason::Other)).is_err(), "Hello arrived");
}

#[test]
fn launch_specs_are_bounded_and_their_paths_validated() {
    let mut spec = launch(KernelLevel::Full);
    spec.args = vec!["a".repeat(MAX_LAUNCH_BYTES)];
    assert_eq!(spec.validate(), Err(KernelError::InvalidLaunch("launch spec is too large")));
    let mut spec = launch(KernelLevel::Full);
    spec.cwd = Some(EnvPath::Host(PathBuf::from("C:\\a\u{7}")));
    assert_eq!(spec.validate(), Err(KernelError::InvalidPath(PathError::ControlCharacter)));
    let mut spec = launch(KernelLevel::Full);
    spec.env = ExecEnv::Wsl { distro: "bad name".into() };
    spec.cwd = None;
    assert_eq!(spec.validate(), Err(KernelError::InvalidPath(PathError::BadDistro)));
    let mut k = idle(KernelLevel::Full);
    assert_eq!(
        k.set_cwd(EnvPath::Host(PathBuf::new())),
        Err(KernelError::InvalidPath(PathError::Empty))
    );
}

#[test]
fn restart_binds_a_new_session_to_the_same_surface_and_numbers_start_again() {
    // Spec §6.6, Scenario M: new KernelSessionId, same surface, last cwd, numbers from 1.
    let mut k = idle(KernelLevel::Full);
    let run = RunId::new();
    k.submit(run).unwrap();
    k.dispatch();
    assert_eq!(k.run_started(run), Ok(1));
    let last = EnvPath::Host(PathBuf::from("C:\\src\\api"));
    k.set_cwd(last.clone()).unwrap();

    assert_eq!(k.restart(KernelSessionId::new()), Err(KernelError::WrongState(k.state())));
    k.apply(KernelEvent::Exited(KernelExit::Code(0))).unwrap();
    assert_eq!(k.restart(k.id()), Err(KernelError::ReusedId));

    let mut next = k.restart(KernelSessionId::new()).unwrap();
    assert_ne!(next.id(), k.id());
    assert_eq!(next.surface(), k.surface());
    assert_eq!(next.launch().cwd, Some(last));
    assert_eq!(next.launch().env, k.launch().env);
    assert_eq!(next.state(), KernelState::Starting);
    next.apply(KernelEvent::Hello(KernelLevel::Full)).unwrap();
    let again = RunId::new();
    next.submit(again).unwrap();
    next.dispatch();
    assert_eq!(next.run_started(again), Ok(1));
}

#[test]
fn working_directories_must_belong_to_the_kernels_environment() {
    // Spec §13.4: a WSL path is never taken for a host path.
    let mut k = idle(KernelLevel::Full);
    let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home/u".into() };
    assert_eq!(k.set_cwd(wsl.clone()), Err(KernelError::ForeignPath));
    let mut spec = launch(KernelLevel::Full);
    spec.cwd = Some(wsl);
    assert_eq!(spec.validate(), Err(KernelError::ForeignPath));
}

#[test]
fn launch_specs_are_validated() {
    let mut spec = launch(KernelLevel::Full);
    assert_eq!(spec.validate(), Ok(()));
    spec.program.clear();
    assert!(spec.validate().is_err());
    let wsl = LaunchSpec {
        env: ExecEnv::Wsl { distro: "Ubuntu".into() },
        program: String::new(),
        cwd: None,
        ..launch(KernelLevel::Full)
    };
    assert_eq!(wsl.validate(), Ok(()), "the distribution user's default shell (spec §6.10)");
    let mut spec = launch(KernelLevel::Full);
    spec.args.push("a\0b".into());
    assert!(spec.validate().is_err());
    let mut spec = launch(KernelLevel::Full);
    spec.env_overrides.push(("A=B".into(), String::new()));
    assert!(spec.validate().is_err());
    let mut spec = launch(KernelLevel::Full);
    spec.env = ExecEnv::Wsl { distro: String::new() };
    spec.cwd = None;
    assert!(spec.validate().is_err());
    let profile = Profile {
        id: ProfileId::new(),
        name: "PowerShell 7".into(),
        launch: launch(KernelLevel::Full),
    };
    assert_eq!(profile.validate(), Ok(()));
    let bad = Profile { name: "a\u{1b}]0;x".into(), ..profile };
    assert!(bad.validate().is_err());
}

#[test]
fn terminal_sizes_are_bounded_and_requests_are_clamped() {
    assert!(TerminalSize::new(80, 24).is_ok());
    assert_eq!(TerminalSize::new(19, 24), Err(KernelError::InvalidSize));
    assert_eq!(TerminalSize::new(80, 3), Err(KernelError::InvalidSize));
    assert_eq!(TerminalSize::new(MAX_TERMINAL_COLS + 1, 24), Err(KernelError::InvalidSize));
    let small = TerminalSize::clamped(0, 0);
    assert_eq!((small.cols(), small.rows()), (MIN_TERMINAL_COLS, MIN_TERMINAL_ROWS));
    let huge = TerminalSize::clamped(u32::MAX, u32::MAX);
    assert_eq!((huge.cols(), huge.rows()), (MAX_TERMINAL_COLS, MAX_TERMINAL_ROWS));
}

#[derive(Debug, Clone)]
enum Op {
    Submit,
    Cancel(usize),
    Dispatch,
    Started,
    Finished,
    Event(KernelEvent),
}

fn any_event() -> impl Strategy<Value = KernelEvent> {
    prop_oneof![
        prop_oneof![Just(KernelLevel::Full), Just(KernelLevel::Prompt), Just(KernelLevel::Raw)]
            .prop_map(KernelEvent::Hello),
        Just(KernelEvent::EndRequested),
        any::<i32>().prop_map(|c| KernelEvent::Exited(KernelExit::Code(c))),
        Just(KernelEvent::SpawnFailed(FailureReason::Other)),
        Just(KernelEvent::Lost(LostReason::HostLost)),
    ]
}

fn any_op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => Just(Op::Submit),
        1 => (0usize..4).prop_map(Op::Cancel),
        4 => Just(Op::Dispatch),
        3 => Just(Op::Started),
        3 => Just(Op::Finished),
        1 => any_event().prop_map(Op::Event),
    ]
}

proptest! {
    /// Spec §3.6 and §6.6 under any interleaving: at most one run executes, execution numbers
    /// are 1, 2, 3, … in start order, a run is never both queued and executing, and a final
    /// state never changes.
    #[test]
    fn kernel_sessions_keep_their_invariants(
        raw in any::<bool>(),
        ops in proptest::collection::vec(any_op(), 0..80),
    ) {
        let level = if raw { KernelLevel::Raw } else { KernelLevel::Full };
        let mut k = session(level);
        let mut numbers = Vec::new();
        let mut final_state = None;
        for op in ops {
            let before = k.clone();
            let result = match op {
                Op::Submit => k.submit(RunId::new()).is_ok(),
                Op::Cancel(i) => {
                    let queued = k.queued().nth(i);
                    queued.is_some_and(|run| k.cancel(run).is_ok())
                }
                Op::Dispatch => k.dispatch().is_some(),
                Op::Started => match k.state().run() {
                    Some(run) => match k.run_started(run) {
                        Ok(n) => { numbers.push(n); true }
                        Err(_) => false,
                    },
                    None => false,
                },
                Op::Finished => match k.state().run() {
                    Some(run) => k.run_finished(run).is_ok(),
                    None => false,
                },
                Op::Event(event) => k.apply(event).is_ok(),
            };
            if !result {
                prop_assert_eq!(&k, &before, "a refused operation changed the session");
            }
            if let Some(state) = final_state {
                prop_assert_eq!(k.state(), state, "a final state changed");
            }
            if k.state().is_final() {
                final_state = Some(k.state());
                prop_assert_eq!(k.queued().count(), 0);
            }
            if let Some(run) = k.state().run() {
                prop_assert!(!k.queued().any(|q| q == run));
            }
            if level == KernelLevel::Raw {
                prop_assert!(k.runs_started() <= 1);
            }
        }
        let expected: Vec<u64> = (1..=numbers.len() as u64).collect();
        prop_assert_eq!(numbers, expected);
    }

    /// Spec §10.4: at any point, the session restored from what a store keeps of it (info, runs
    /// started, whether the run in progress started, queue, fallback run) is the session itself,
    /// also after a fallback to Raw level. The one fact a store does not keep, whether a kernel
    /// that ended or is ending before its first run had sent `Hello`, is restored as "not yet"
    /// (while ending, a spawn failure is accepted).
    #[test]
    fn a_restored_session_is_the_session_it_was_stored_from(
        level in prop_oneof![Just(KernelLevel::Full), Just(KernelLevel::Prompt), Just(KernelLevel::Raw)],
        with_fallback in any::<bool>(),
        ops in proptest::collection::vec(any_op(), 0..60),
    ) {
        let mut k = session(level);
        if with_fallback && level != KernelLevel::Raw {
            k = k.with_fallback_run(RunId::new()).unwrap();
        }
        for op in ops {
            match op {
                Op::Submit => { let _ = k.submit(RunId::new()); }
                Op::Cancel(i) => {
                    let queued = k.queued().nth(i);
                    if let Some(run) = queued { let _ = k.cancel(run); }
                }
                Op::Dispatch => { let _ = k.dispatch(); }
                Op::Started => { if let Some(run) = k.state().run() { let _ = k.run_started(run); } }
                Op::Finished => { if let Some(run) = k.state().run() { let _ = k.run_finished(run); } }
                Op::Event(event) => { let _ = k.apply(event); }
            }
            let restored = KernelSession::restore(
                k.info(),
                k.runs_started(),
                k.current_started,
                k.queued().collect::<Vec<_>>(),
            );
            let unknown_hello = k.level() != KernelLevel::Raw
                && (k.state() == KernelState::Ending(None) || k.state().is_final())
                && k.runs_started() == 0;
            let expected = KernelSession { ready: k.ready && !unknown_hello, ..k.clone() };
            prop_assert_eq!(restored, Ok(expected));
        }
    }
}

#[test]
fn a_restored_session_keeps_its_state_numbers_and_queue() {
    // Spec §10.4: a daemon that restarts with its hosts alive continues where it was.
    let mut k = idle(KernelLevel::Full);
    let (a, b, c) = (RunId::new(), RunId::new(), RunId::new());
    for run in [a, b, c] {
        k.submit(run).unwrap();
    }
    assert_eq!(k.dispatch(), Some(a));
    assert_eq!(k.run_started(a), Ok(1));
    let mut restored = KernelSession::restore(k.info(), 1, true, [b, c]).unwrap();
    assert_eq!(restored, k);
    assert_eq!(restored.run_started(a), Err(KernelError::AlreadyStarted(a)));
    restored.run_finished(a).unwrap();
    assert_eq!(restored.dispatch(), Some(b));
    assert_eq!(restored.run_started(b), Ok(2), "execution numbers continue");
    // A host that is gone: the run in progress and the queue are left behind, never re-run.
    let ended = ended_with(restored.apply(KernelEvent::Lost(LostReason::SystemRestart)));
    assert_eq!(ended.run_in_progress, Some(b));
    assert_eq!(ended.never_started, vec![c]);
}

#[test]
fn restore_applies_none_of_the_rules_for_a_new_session() {
    // A launch spec that `new` would refuse today is restored as it ran; its restart is checked.
    let mut ended = session(KernelLevel::Full);
    ended.apply(KernelEvent::Exited(KernelExit::Code(0))).unwrap();
    let mut info = ended.info();
    info.launch.program = String::new();
    let restored = KernelSession::restore(info, 0, false, []).unwrap();
    assert_eq!(restored.state(), KernelState::Ended(KernelExit::Code(0)));
    assert!(matches!(restored.restart(KernelSessionId::new()), Err(KernelError::InvalidLaunch(_))));
    // A fallback level is kept.
    let mut fallen = session(KernelLevel::Full);
    fallen.apply(KernelEvent::Hello(KernelLevel::Prompt)).unwrap();
    let restored = KernelSession::restore(fallen.info(), 0, false, []).unwrap();
    assert_eq!(restored.level(), KernelLevel::Prompt);
}

#[test]
fn restore_refuses_parts_that_disagree() {
    let inconsistent = |result: Result<KernelSession, KernelError>| {
        assert!(matches!(result, Err(KernelError::Inconsistent(_))), "{result:?}");
    };
    let idle_full = idle(KernelLevel::Full);
    let run = RunId::new();

    // Levels: never above the requested one, Raw exactly when requested, none while starting.
    let mut above = session(KernelLevel::Prompt).info();
    above.state = KernelState::Idle;
    above.level = KernelLevel::Full;
    inconsistent(KernelSession::restore(above, 0, false, []));
    let mut raw_level = idle_full.info();
    raw_level.level = KernelLevel::Raw;
    inconsistent(KernelSession::restore(raw_level, 0, false, []));
    let mut not_raw = session(KernelLevel::Raw).info();
    not_raw.level = KernelLevel::Full;
    inconsistent(KernelSession::restore(not_raw, 0, false, []));
    let mut starting = session(KernelLevel::Full).info();
    starting.level = KernelLevel::Prompt;
    inconsistent(KernelSession::restore(starting.clone(), 0, false, []));
    starting.level = KernelLevel::Full;
    inconsistent(KernelSession::restore(starting, 1, false, []));

    // Queues: none after the end, no run twice, not the run in progress.
    let mut ended = idle_full.info();
    ended.state = KernelState::Ended(KernelExit::Code(0));
    inconsistent(KernelSession::restore(ended, 0, false, [run]));
    inconsistent(KernelSession::restore(idle_full.info(), 0, false, [run, run]));
    let mut busy = idle_full.info();
    busy.state = KernelState::Busy(run);
    inconsistent(KernelSession::restore(busy.clone(), 0, false, [run]));

    // A started run in progress has a number; nothing else can have started.
    inconsistent(KernelSession::restore(busy.clone(), 0, true, []));
    inconsistent(KernelSession::restore(idle_full.info(), 3, true, []));
    assert!(KernelSession::restore(busy, 3, true, []).is_ok());

    // A Raw-level kernel has its one run and nothing else.
    let raw = session(KernelLevel::Raw).info();
    let mut raw_busy = raw.clone();
    raw_busy.state = KernelState::Busy(run);
    inconsistent(KernelSession::restore(raw_busy.clone(), 0, false, [RunId::new()]));
    inconsistent(KernelSession::restore(raw_busy.clone(), 1, false, []));
    assert!(KernelSession::restore(raw_busy, 1, true, []).is_ok());
    let mut raw_idle = raw.clone();
    raw_idle.state = KernelState::Idle;
    inconsistent(KernelSession::restore(raw_idle, 0, false, []));
    inconsistent(KernelSession::restore(raw, 0, false, [RunId::new(), RunId::new()]));

    // The working directory belongs to the launch environment (spec §13.4).
    let mut foreign = idle_full.info();
    foreign.cwd = Some(EnvPath::Wsl { distro: "Ubuntu".into(), path: "/home".into() });
    inconsistent(KernelSession::restore(foreign, 0, false, []));

    // A fallback run: only for a Full or Prompt launch, never queued, and the run of a kernel
    // that fell back.
    let fallback = RunId::new();
    let mut raw_launch = session(KernelLevel::Raw).info();
    raw_launch.fallback_run = Some(fallback);
    inconsistent(KernelSession::restore(raw_launch, 0, false, []));
    let mut queued_fallback = idle_full.info();
    queued_fallback.fallback_run = Some(fallback);
    inconsistent(KernelSession::restore(queued_fallback, 0, false, [fallback]));
    let mut fell_back = idle_full.info();
    fell_back.level = KernelLevel::Raw;
    fell_back.state = KernelState::Busy(fallback);
    inconsistent(KernelSession::restore(fell_back.clone(), 0, false, []));
    fell_back.fallback_run = Some(RunId::new());
    inconsistent(KernelSession::restore(fell_back.clone(), 0, false, []));
    fell_back.fallback_run = Some(fallback);
    assert!(KernelSession::restore(fell_back, 0, false, []).is_ok());
}

#[test]
fn a_wsl_kernel_records_how_it_runs_and_keeps_it_across_a_restore() {
    // Spec §6.10: the surface shows the fallback mode; the user and shell come from the
    // distribution (untrusted, §12.1).
    let wsl_launch = LaunchSpec {
        env: ExecEnv::Wsl { distro: "Ubuntu".into() },
        program: String::new(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let mut k =
        KernelSession::new(KernelSessionId::new(), SurfaceId::new(), wsl_launch, size()).unwrap();
    assert_eq!(k.wsl(), None);
    let fallback = WslKernel { identity: None, fallback: Some(WslFallbackReason::RootUser) };
    k.set_wsl(fallback.clone()).unwrap();
    assert_eq!(k.info().wsl, Some(fallback.clone()));
    let restored = KernelSession::restore(k.info(), 0, false, []).unwrap();
    assert_eq!(restored.wsl(), Some(&fallback));
    // An identity out of bounds is dropped.
    let odd = WslIdentity { user: "a\nb".into(), shell: "/bin/bash".into() };
    assert!(!odd.is_valid());
    k.set_wsl(WslKernel { identity: Some(odd), fallback: None }).unwrap();
    assert_eq!(k.wsl(), Some(&WslKernel { identity: None, fallback: None }));
    assert!(WslIdentity { user: "dev".into(), shell: "/usr/bin/zsh".into() }.is_valid());
    assert!(!WslIdentity { user: "dev".into(), shell: "zsh".into() }.is_valid());
    // A restart is a new session: it learns again how it runs.
    let mut ended = k.clone();
    ended.apply(KernelEvent::Lost(LostReason::WslStopped)).unwrap();
    assert_eq!(ended.restart(KernelSessionId::new()).unwrap().wsl(), None);
    // Never for a kernel on the host, set or restored.
    let mut host = session(KernelLevel::Full);
    assert!(host.set_wsl(fallback.clone()).is_err());
    let mut foreign = host.info();
    foreign.wsl = Some(fallback);
    assert!(matches!(
        KernelSession::restore(foreign, 0, false, []),
        Err(KernelError::Inconsistent(_))
    ));
}
