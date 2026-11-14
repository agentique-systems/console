//! The verified channel of a session: where `console-shell`'s session authentication meets
//! the engine's marker verifier (spec §5.4 rule 2, ADR-008 Amendment B, ADR-021 amendment on
//! losing verification).
//!
//! `console-shell` knows the secrets and the payload format ([`SessionAuth`]);
//! `console-blocks` asks a [`MarkerVerifier`] about every OSC 7711 payload and knows neither.
//! This module is the few lines between them ([`ShellAuth`], [`ShellVerifier`]), and the
//! seam through which a session gets its verifier ([`VerifierFactory`]), so that tests can
//! script one.
//!
//! What the session runtime adds, because only it knows (`console_shell` "What the caller
//! must do", item 3): that the shell has exited, and that it did not announce itself within
//! the start-up deadline.

use std::cell::RefCell;
use std::rc::Rc;

use console_blocks::engine::{
    CommandText, MarkerVerifier, RejectAll, Verification, VerificationLoss, VerifiedEvent,
    VerifiedMarker,
};
use console_domain::TerminalSessionId;
use console_shell::{
    AuthOutcome, BootstrapToken, IntegrationLevel, MarkerError, PoisonReason, SessionAuth,
    ShellKind,
};

/// Where a session's verified channel stands (spec §5.4 rule 2, ADR-008 Amendment B).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionVerification {
    /// The session has no verified channel: it was started without shell integration (an
    /// unknown program, `cmd.exe`, or the plain fallback).
    Unavailable,
    /// The shell was started with integration and has not announced itself yet.
    Pending,
    /// The shell announced itself: its markers are verified.
    Verified,
    /// **Verification ended**: the shell announced itself, was verified, and has exited.
    /// Nothing was wrong: what it reported keeps its label.
    Ended,
    /// **Verification lost**, for this reason; the session itself carries on.
    ///
    /// * `ConflictingHello`, `InvalidHello`: the `Verified` label is withdrawn from the
    ///   whole session, closed blocks included (ADR-021, amendment on losing verification).
    /// * `Revoked`: the shell never announced itself, within the start-up deadline or before
    ///   it exited. Nothing was ever verified, so no label changes.
    ///
    /// `console_shell::PoisonReason` says what each reason should tell the person.
    Lost(VerificationLoss),
}

/// The verifier of one session's verified channel: the engine's [`MarkerVerifier`], plus
/// what only the session runtime knows about the shell — that it is gone, or that it did
/// not announce itself in time.
pub trait SessionVerifier: MarkerVerifier {
    /// Where the channel stands now.
    fn state(&self) -> SessionVerification;

    /// The shell has exited, and its output has ended or settled: what arrives from now on
    /// is not the shell's. This is the end of the channel, not a loss of trust:
    /// [`state`](Self::state) goes from `Verified` to `Ended` (from `Pending` to
    /// `Lost(Revoked)`), and stays there.
    ///
    /// The engine is not told, and need not be: nothing more can be verified. Only if a
    /// payload still arrives (something else writes to a terminal that stayed open) does
    /// the verifier answer it with `Poisoned(Revoked)`; the engine then ends the shell's
    /// contexts and keeps every label (`VerificationLoss::withdraws_labels`).
    fn shell_exited(&mut self);

    /// The shell has not announced itself within the session's start-up deadline
    /// ([`SessionLimits::hello_timeout`](super::SessionLimits::hello_timeout)), so its
    /// start-up token must not stay good any longer. Called only while the state is
    /// `Pending`; afterwards it is `Lost(Revoked)`.
    fn startup_deadline_passed(&mut self);
}

impl SessionVerifier for RejectAll {
    fn state(&self) -> SessionVerification {
        SessionVerification::Unavailable
    }

    fn shell_exited(&mut self) {}

    fn startup_deadline_passed(&mut self) {}
}

/// What a [`VerifierFactory`] is told about the shell that was started with integration.
#[derive(Debug)]
pub struct IntegratedLaunch {
    /// The session.
    pub session: TerminalSessionId,
    /// The start-up token this session handed to `console_shell::plan_injection`, and so to
    /// the shell's initial environment and nowhere else. It is given away here: the session
    /// keeps no copy. Its `Debug` output is redacted.
    pub token: BootstrapToken,
    /// Process id of the program that was started. It is the shell itself only where the
    /// program is not a launcher (see [`SessionAuth::expect_pid`]).
    pub pid: u32,
    /// Which shell the program is, by its name.
    pub shell: ShellKind,
    /// What the injection plan said the shell can report.
    pub level: IntegrationLevel,
}

/// Makes the verifier of a session that was started with shell integration. One factory
/// serves every session of a daemon: [`ShellAuth`] there, a scripted one in tests.
///
/// It is called on the session's worker thread, once, right after the integrated spawn
/// succeeded and before the first output byte is parsed. Sessions that start without
/// integration (an unknown shell, or the plain fallback) never reach it: they reject every
/// payload of the verified channel.
pub trait VerifierFactory: Send + Sync + 'static {
    /// The verifier for the shell described by `launch`.
    fn verifier(&self, launch: IntegratedLaunch) -> Box<dyn SessionVerifier>;
}

/// The factory of the product: every integrated session gets a [`ShellVerifier`] over a
/// `console_shell::SessionAuth` made from its start-up token.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShellAuth;

/// Whether the process a session starts for `shell` is the shell itself, reporting the same
/// process id in its hello (the rule of [`SessionAuth::expect_pid`]): Windows PowerShell,
/// and the POSIX shells where they are started directly on a POSIX pseudoterminal. Not Git
/// for Windows' `bash.exe` (a launcher, and the shell reports an MSYS2 id), and not `pwsh`,
/// which may be a launcher.
fn hello_is_bound_to_the_started_process(shell: ShellKind) -> bool {
    match shell {
        ShellKind::WindowsPowerShell => true,
        // A fact about the host that the tests of this module must be able to see on every
        // platform, hence a run-time question.
        ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish => std::env::consts::FAMILY == "unix",
        ShellKind::Pwsh | ShellKind::Cmd | ShellKind::Unknown => false,
    }
}

impl VerifierFactory for ShellAuth {
    fn verifier(&self, launch: IntegratedLaunch) -> Box<dyn SessionVerifier> {
        let auth = SessionAuth::new(launch.token);
        let auth = if hello_is_bound_to_the_started_process(launch.shell) {
            auth.expect_pid(launch.pid)
        } else {
            auth
        };
        Box::new(ShellVerifier::new(auth))
    }
}

/// The engine's verifier over `console_shell::SessionAuth`.
pub struct ShellVerifier {
    auth: SessionAuth,
    state: SessionVerification,
}

impl std::fmt::Debug for ShellVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellVerifier").field("state", &self.state).finish_non_exhaustive()
    }
}

impl ShellVerifier {
    /// A verifier for a session whose shell was started with the token `auth` was made from.
    pub fn new(auth: SessionAuth) -> ShellVerifier {
        ShellVerifier { auth, state: SessionVerification::Pending }
    }
}

/// `console_shell`'s reason for giving up on a session as the engine names it, one to one.
fn engine_loss(reason: PoisonReason) -> VerificationLoss {
    match reason {
        PoisonReason::ConflictingHello => VerificationLoss::ConflictingHello,
        PoisonReason::InvalidHello => VerificationLoss::InvalidHello,
        PoisonReason::Revoked => VerificationLoss::Revoked,
    }
}

/// The event of a verified marker for the engine (`docs/progress/spikes/M1-15-rekey.md`
/// §2.2). `level` is the level the shell stated, read **after** the marker was accepted.
fn engine_event(
    marker: console_shell::VerifiedMarker,
    level: Option<IntegrationLevel>,
) -> VerifiedEvent {
    use console_shell::VerifiedMarker as Shell;
    match marker {
        // The process id is the `aid`; the level stays with `SessionAuth`.
        Shell::Hello { shell, version, .. } => VerifiedEvent::Hello { shell, version },
        Shell::PromptStart => VerifiedEvent::PromptStart,
        // A shell at the partial level sends no output start: its input start is the last
        // boundary before the output (ADR-021 §2, "prompt-level shells").
        Shell::InputStart => {
            VerifiedEvent::InputStart { prompt_level: level == Some(IntegrationLevel::Partial) }
        }
        Shell::OutputStart { command, truncated } => VerifiedEvent::OutputStart {
            command: command.map(|text| CommandText { text, truncated }),
        },
        Shell::CommandEnd { exit } => VerifiedEvent::CommandEnd { exit },
        Shell::Cwd(path) => VerifiedEvent::Cwd(path),
    }
}

/// **The one place** where an outcome of `console_shell::SessionAuth::accept` becomes the
/// engine's verdict (`docs/progress/spikes/M1-15-rekey.md` §2.2). `auth` is the state after
/// the call.
fn engine_verdict(outcome: AuthOutcome, auth: &SessionAuth) -> Verification {
    // The shell's process id as it stated it: the `aid` of this session's verified markers.
    let aid = || auth.shell_pid().map(|pid| pid.to_string());
    match outcome {
        AuthOutcome::Verified(marker) => Verification::Verified(VerifiedMarker {
            aid: aid(),
            event: engine_event(marker, auth.level()),
        }),
        // Authentic, with a verb of a later version: it changes nothing, and it is not a
        // forgery either (this error is only given to a sender that presented the nonce).
        AuthOutcome::Rejected(MarkerError::UnknownVerb(_)) => {
            Verification::Verified(VerifiedMarker { aid: aid(), event: VerifiedEvent::Other })
        }
        AuthOutcome::Rejected(_) => Verification::Rejected,
        AuthOutcome::Poisoned(reason) => Verification::Poisoned(engine_loss(reason)),
    }
}

impl MarkerVerifier for ShellVerifier {
    fn verify(&mut self, payload: &str) -> Verification {
        let outcome = self.auth.accept(payload.as_bytes());
        match &outcome {
            AuthOutcome::Verified(_) => self.state = SessionVerification::Verified,
            // A channel that the session ended itself stays as it ended: a payload that
            // comes after the shell's exit is answered `Revoked`, and that is not a loss.
            AuthOutcome::Poisoned(reason) => {
                if matches!(
                    self.state,
                    SessionVerification::Pending | SessionVerification::Verified
                ) {
                    self.state = SessionVerification::Lost(engine_loss(*reason));
                }
            }
            AuthOutcome::Rejected(_) => {}
        }
        engine_verdict(outcome, &self.auth)
    }
}

impl SessionVerifier for ShellVerifier {
    fn state(&self) -> SessionVerification {
        self.state
    }

    fn shell_exited(&mut self) {
        // Forgets the fingerprints of both secrets (`console_shell` "What the caller must
        // do", item 3); every later payload is answered `Poisoned(Revoked)`.
        self.auth.revoke();
        self.state = match self.state {
            SessionVerification::Verified => SessionVerification::Ended,
            SessionVerification::Pending => SessionVerification::Lost(VerificationLoss::Revoked),
            ended_or_lost => ended_or_lost,
        };
    }

    fn startup_deadline_passed(&mut self) {
        if self.state == SessionVerification::Pending {
            self.auth.revoke();
            self.state = SessionVerification::Lost(VerificationLoss::Revoked);
        }
    }
}

/// The verifier slot of an engine that is created before its shell is started.
///
/// The engine exists first, so that a session that fails to start still has a (empty)
/// document; which verifier it gets is known only after the launch (the integrated one, or
/// none after the plain fallback of ADR-008 Amendment B). Until [`set`](Self::set) is called
/// every payload is rejected. Both halves live on the worker thread.
#[derive(Clone)]
pub(crate) struct VerifierSlot(Rc<RefCell<Box<dyn SessionVerifier>>>);

impl VerifierSlot {
    pub(crate) fn new() -> VerifierSlot {
        VerifierSlot(Rc::new(RefCell::new(Box::new(RejectAll))))
    }

    /// Installs the session's verifier.
    pub(crate) fn set(&self, verifier: Box<dyn SessionVerifier>) {
        *self.0.borrow_mut() = verifier;
    }

    pub(crate) fn state(&self) -> SessionVerification {
        self.0.borrow().state()
    }

    pub(crate) fn shell_exited(&self) {
        self.0.borrow_mut().shell_exited();
    }

    pub(crate) fn startup_deadline_passed(&self) {
        self.0.borrow_mut().startup_deadline_passed();
    }
}

impl MarkerVerifier for VerifierSlot {
    fn verify(&mut self, payload: &str) -> Verification {
        // The engine calls this from `feed`; every other method runs between feeds on the
        // same thread, so the slot is never borrowed twice.
        self.0.borrow_mut().verify(payload)
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const NONCE: &str = "fedcba9876543210fedcba9876543210";
    const OTHER: &str = "00112233445566778899aabbccddeeff";

    fn verifier(shell: ShellKind, pid: u32) -> Box<dyn SessionVerifier> {
        ShellAuth.verifier(IntegratedLaunch {
            session: TerminalSessionId::new(),
            token: BootstrapToken::from_hex(TOKEN).expect("valid"),
            pid,
            shell,
            level: IntegrationLevel::Full,
        })
    }

    fn hello(secret: &str, pid: u32, level: &str, nonce: &str) -> String {
        format!("{secret};H;bash;{pid};2;{level};n={nonce}")
    }

    fn text(value: &str) -> String {
        URL_SAFE_NO_PAD.encode(value)
    }

    /// The event of a payload that must be verified, with the `aid` checked on the way.
    fn event(verifier: &mut dyn SessionVerifier, payload: &str, aid: &str) -> VerifiedEvent {
        match verifier.verify(payload) {
            Verification::Verified(marker) => {
                assert_eq!(marker.aid.as_deref(), Some(aid), "{payload}");
                marker.event
            }
            other => panic!("{payload}: {other:?}"),
        }
    }

    #[test]
    fn every_marker_maps_to_its_engine_event_with_the_shells_pid_as_aid() {
        let mut verifier = verifier(ShellKind::Pwsh, 1);
        assert_eq!(verifier.state(), SessionVerification::Pending);
        // Nothing is verified before the hello, not even under the token.
        assert_eq!(verifier.verify(&format!("{TOKEN};P")), Verification::Rejected);
        assert_eq!(verifier.verify(&format!("{NONCE};P")), Verification::Rejected);
        assert_eq!(verifier.state(), SessionVerification::Pending);

        let verifier = verifier.as_mut();
        assert_eq!(
            event(verifier, &hello(TOKEN, 777, "full", NONCE), "777"),
            VerifiedEvent::Hello { shell: "bash".to_owned(), version: "2".to_owned() }
        );
        assert_eq!(verifier.state(), SessionVerification::Verified);

        let marker = |verb: &str| format!("{NONCE};{verb}");
        assert_eq!(event(verifier, &marker("P"), "777"), VerifiedEvent::PromptStart);
        assert_eq!(
            event(verifier, &marker("I"), "777"),
            VerifiedEvent::InputStart { prompt_level: false }
        );
        let command =
            |text: &str, truncated| Some(CommandText { text: text.to_owned(), truncated });
        assert_eq!(
            event(verifier, &marker(&format!("X;{}", text("echo hi; ls"))), "777"),
            VerifiedEvent::OutputStart { command: command("echo hi; ls", false) }
        );
        assert_eq!(
            event(verifier, &marker(&format!("X;{};t", text("long"))), "777"),
            VerifiedEvent::OutputStart { command: command("long", true) }
        );
        assert_eq!(
            event(verifier, &marker("X"), "777"),
            VerifiedEvent::OutputStart { command: None }
        );
        assert_eq!(
            event(verifier, &marker("E;3"), "777"),
            VerifiedEvent::CommandEnd { exit: Some(3) }
        );
        assert_eq!(event(verifier, &marker("E;"), "777"), VerifiedEvent::CommandEnd { exit: None });
        assert_eq!(
            event(verifier, &marker(&format!("W;{}", text("C:\\src\\app"))), "777"),
            VerifiedEvent::Cwd("C:\\src\\app".to_owned())
        );
        // A verb of a later version: authentic, and it changes nothing.
        assert_eq!(event(verifier, &marker("Q;1;2"), "777"), VerifiedEvent::Other);
        // Malformed under the nonce, and anything under another secret: rejected, no more.
        assert_eq!(verifier.verify(&marker("E;not-a-number")), Verification::Rejected);
        assert_eq!(verifier.verify(&marker("W;***")), Verification::Rejected);
        assert_eq!(verifier.verify(&format!("{OTHER};P")), Verification::Rejected);
        assert_eq!(verifier.verify(&format!("{TOKEN};P")), Verification::Rejected);
        assert_eq!(verifier.verify(""), Verification::Rejected);
        assert_eq!(verifier.state(), SessionVerification::Verified);
    }

    /// The mapping the author of `SessionAuth` flagged as untested: at the partial level an
    /// input start is prompt-level, also when the level is restated under the nonce.
    #[test]
    fn an_input_start_is_prompt_level_exactly_when_the_shell_stated_the_partial_level() {
        let mut partial = verifier(ShellKind::Pwsh, 1);
        let partial = partial.as_mut();
        event(partial, &hello(TOKEN, 5, "partial", NONCE), "5");
        assert_eq!(
            event(partial, &format!("{NONCE};I"), "5"),
            VerifiedEvent::InputStart { prompt_level: true }
        );
        // The script corrects the level under the nonce: full from here on.
        event(partial, &format!("{NONCE};H;bash;5;2;full"), "5");
        assert_eq!(
            event(partial, &format!("{NONCE};I"), "5"),
            VerifiedEvent::InputStart { prompt_level: false }
        );
        // And back.
        event(partial, &format!("{NONCE};H;bash;5;2;partial"), "5");
        assert_eq!(
            event(partial, &format!("{NONCE};I"), "5"),
            VerifiedEvent::InputStart { prompt_level: true }
        );
        assert_eq!(partial.state(), SessionVerification::Verified);
    }

    #[test]
    fn a_second_hello_under_the_token_poisons_with_its_reason() {
        let mut verifier = verifier(ShellKind::Pwsh, 1);
        let verifier = verifier.as_mut();
        event(verifier, &hello(TOKEN, 9, "full", NONCE), "9");
        let conflict = Verification::Poisoned(VerificationLoss::ConflictingHello);
        assert_eq!(verifier.verify(&hello(TOKEN, 9, "full", OTHER)), conflict);
        let lost = SessionVerification::Lost(VerificationLoss::ConflictingHello);
        assert_eq!(verifier.state(), lost);
        // For good, and the first cause stays, also when the shell exits afterwards.
        assert_eq!(verifier.verify(&format!("{NONCE};P")), conflict);
        verifier.shell_exited();
        assert_eq!(verifier.verify(&format!("{NONCE};P")), conflict);
        verifier.startup_deadline_passed();
        assert_eq!(verifier.state(), lost);
    }

    #[test]
    fn a_first_hello_that_cannot_be_accepted_poisons_as_invalid() {
        for bad in [
            // A script from before the rekey, or one that spent its token: no nonce.
            format!("{TOKEN};H;bash;9;1;full"),
            format!("{TOKEN};H;bash;9;2;none"),
            // The nonce is the token itself.
            hello(TOKEN, 9, "full", TOKEN),
        ] {
            let mut verifier = verifier(ShellKind::Pwsh, 1);
            let invalid = VerificationLoss::InvalidHello;
            assert_eq!(verifier.verify(&bad), Verification::Poisoned(invalid), "{bad}");
            assert_eq!(verifier.state(), SessionVerification::Lost(invalid), "{bad}");
        }
    }

    #[test]
    fn the_hello_is_bound_to_the_started_process_where_that_is_the_shell() {
        // Windows PowerShell is the process that was started: another id is not accepted.
        let mut bound = verifier(ShellKind::WindowsPowerShell, 4242);
        let invalid = VerificationLoss::InvalidHello;
        assert_eq!(bound.verify(&hello(TOKEN, 1, "full", NONCE)), Verification::Poisoned(invalid));
        assert_eq!(bound.state(), SessionVerification::Lost(invalid));
        let mut bound = verifier(ShellKind::WindowsPowerShell, 4242);
        event(bound.as_mut(), &hello(TOKEN, 4242, "full", NONCE), "4242");

        // `pwsh` may be a launcher: the shell's own id is taken as it is stated.
        let mut unbound = verifier(ShellKind::Pwsh, 4242);
        event(unbound.as_mut(), &hello(TOKEN, 1, "full", NONCE), "1");

        // bash is the started process on a POSIX host, and behind a launcher on Windows.
        let posix = std::env::consts::FAMILY == "unix";
        assert_eq!(hello_is_bound_to_the_started_process(ShellKind::Bash), posix);
        assert_eq!(hello_is_bound_to_the_started_process(ShellKind::Zsh), posix);
        assert_eq!(hello_is_bound_to_the_started_process(ShellKind::Fish), posix);
        assert!(!hello_is_bound_to_the_started_process(ShellKind::Cmd));
        assert!(!hello_is_bound_to_the_started_process(ShellKind::Unknown));
    }

    #[test]
    fn the_exit_of_the_shell_ends_the_channel_without_withdrawing_what_was_verified() {
        let mut verifier = verifier(ShellKind::Pwsh, 1);
        let verifier = verifier.as_mut();
        event(verifier, &hello(TOKEN, 9, "full", NONCE), "9");
        verifier.shell_exited();
        assert_eq!(verifier.state(), SessionVerification::Ended);
        // Whatever arrives now is not verified, and is answered with the one reason that
        // withdraws no label, not even for a second hello under the token.
        let revoked = VerificationLoss::Revoked;
        assert!(!revoked.withdraws_labels());
        for late in [format!("{NONCE};P"), hello(TOKEN, 9, "full", OTHER), format!("{TOKEN};P")] {
            assert_eq!(verifier.verify(&late), Verification::Poisoned(revoked), "{late}");
        }
        // "Verification ended" stays what it is: it never turns into "lost".
        assert_eq!(verifier.state(), SessionVerification::Ended);
        verifier.shell_exited();
        verifier.startup_deadline_passed();
        assert_eq!(verifier.state(), SessionVerification::Ended);
    }

    #[test]
    fn a_shell_that_never_announced_itself_loses_its_token() {
        // At the start-up deadline: the token is dead, and a late hello says so to the engine.
        let mut late = verifier(ShellKind::Pwsh, 1);
        late.startup_deadline_passed();
        let revoked = SessionVerification::Lost(VerificationLoss::Revoked);
        let answer = Verification::Poisoned(VerificationLoss::Revoked);
        assert_eq!(late.state(), revoked);
        assert_eq!(late.verify(&hello(TOKEN, 9, "full", NONCE)), answer);
        assert_eq!(late.state(), revoked);

        // At the exit of a shell that never said hello.
        let mut gone = verifier(ShellKind::Pwsh, 1);
        gone.shell_exited();
        assert_eq!(gone.state(), revoked);
        assert_eq!(gone.verify(&hello(TOKEN, 9, "full", NONCE)), answer);
        assert_eq!(gone.state(), revoked);

        // The deadline means nothing once the shell has announced itself.
        let mut announced = verifier(ShellKind::Pwsh, 1);
        event(announced.as_mut(), &hello(TOKEN, 9, "full", NONCE), "9");
        announced.startup_deadline_passed();
        assert_eq!(announced.state(), SessionVerification::Verified);
        assert_eq!(
            event(announced.as_mut(), &format!("{NONCE};P"), "9"),
            VerifiedEvent::PromptStart
        );
    }

    #[test]
    fn every_reason_of_the_authenticator_has_its_engine_reason() {
        for (reason, loss) in [
            (PoisonReason::ConflictingHello, VerificationLoss::ConflictingHello),
            (PoisonReason::InvalidHello, VerificationLoss::InvalidHello),
            (PoisonReason::Revoked, VerificationLoss::Revoked),
        ] {
            assert_eq!(engine_loss(reason), loss);
        }
    }

    #[test]
    fn a_session_without_integration_has_no_verified_channel() {
        let mut none = RejectAll;
        assert_eq!(SessionVerifier::state(&none), SessionVerification::Unavailable);
        none.shell_exited();
        none.startup_deadline_passed();
        assert_eq!(none.verify(&hello(TOKEN, 9, "full", NONCE)), Verification::Rejected);
        assert_eq!(SessionVerifier::state(&none), SessionVerification::Unavailable);
    }
}
