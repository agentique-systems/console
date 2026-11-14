//! Controller-side state of the verified channel: one hello under the bootstrap token, then
//! markers under the nonce that hello announced (spec §5.4 rule 2, ADR-008 Amendment B).

use std::fmt;

use crate::inject::IntegrationLevel;
use crate::marker::{self, Hello, MarkerError, Parts, VerifiedMarker};
use crate::token::{BootstrapToken, Fingerprint, HEX_LEN, is_secret_hex};

/// Where a session's verified channel stands (ADR-008 Amendment B).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthState {
    /// No hello has been accepted. Nothing is verified.
    Unused,
    /// One hello was accepted; markers under the nonce it announced are verified.
    Verified,
    /// Trust is withdrawn for the rest of the session, for the reason
    /// [`SessionAuth::poison_reason`] gives. Nothing is verified again, and what the session
    /// labelled `Verified` before is withdrawn with it (ADR-021, amendment on losing
    /// verification).
    Poisoned,
}

/// Why a session's verified channel is no longer trusted (ADR-008 Amendment B). The first
/// cause stays: a session that is poisoned keeps its reason whatever arrives later.
///
/// What each reason should tell the person at the session:
///
/// * [`PoisonReason::ConflictingHello`]: "Two senders announced themselves as this
///   session's shell. One of them is a program that got hold of the session's start-up
///   token (for example one that the shell's own start-up files launched); Console cannot
///   tell which is the shell, so it trusts neither." This is the reason that points at
///   something in the session imitating the shell. It deserves a visible notice.
/// * [`PoisonReason::InvalidHello`]: "The shell integration announced itself in a way this
///   version of Console does not accept." Usually harmless: an integration script from an
///   older version is still installed, or the shell had no secure random source and said so
///   (the script then goes on without verification). A status line, not an alarm; the same
///   reason is also what a damaged or deliberately malformed announcement gives.
/// * [`PoisonReason::Revoked`]: "Console ended verification itself": the shell has exited,
///   or it did not announce itself within the start-up time Console allows. Informational.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PoisonReason {
    /// A hello under the bootstrap token arrived after a valid one had been accepted: two
    /// senders hold the token (Amendment B, rule 3).
    ConflictingHello,
    /// The first hello under the bootstrap token could not be accepted: malformed fields, no
    /// nonce (a script from before the rekey, or one that had no cryptographic random source
    /// and spent the token on purpose), a nonce that is malformed, all zero or the token
    /// itself, or a process id other than the one the controller bound.
    InvalidHello,
    /// The controller called [`SessionAuth::revoke`].
    Revoked,
}

/// What [`SessionAuth::accept`] made of one OSC 7711 payload.
///
/// `Debug` shows no text that came from the session: a command line and a working directory
/// appear as their lengths (see [`VerifiedMarker`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    /// The payload carried the secret that has authority at this point. The marker is
    /// verified (spec §5.4 rule 2).
    Verified(VerifiedMarker),
    /// The payload is ignored: it is not authentic, or it is authentic and malformed. It is
    /// never downgraded to an unverified marker (ADR-008 decision 4). The state did not change.
    Rejected(MarkerError),
    /// The session is poisoned, by this payload or before it, for this reason: see
    /// [`AuthState::Poisoned`]. The payload is ignored, like every later one.
    Poisoned(PoisonReason),
}

/// Controller-side state of one session's verified channel (ADR-008 Amendment B).
///
/// A shell is started with a [`BootstrapToken`] (N0) in its environment. Whatever ran before
/// the injected script may have inherited it, so it is worth exactly one thing: the script
/// makes the session nonce (N1) inside the shell and announces it in a **hello**,
/// authenticated by N0:
///
/// ```text
/// ESC ] 7711 ; <N0> ; H ; <shell> ; <pid> ; <version> ; <level> ; n=<N1> ST
/// ```
///
/// `<N0>` and `<N1>` are 32 lowercase hex digits, `<level>` is `full` or `partial`, and
/// `n=<N1>` is the fifth argument. Every later marker is `7711 ; <N1> ; <verb> …`.
///
/// # State table
///
/// | State | Payload | Outcome | Next state |
/// |---|---|---|---|
/// | `Unused` | hello under N0 that is acceptable | `Verified(Hello)` | `Verified` |
/// | `Unused` | hello under N0 that is not acceptable | `Poisoned(InvalidHello)` | `Poisoned` |
/// | `Unused` | anything else, including N0 with another verb | `Rejected` | `Unused` |
/// | `Verified` | marker under N1 | `Verified(marker)`, or `Rejected` when malformed | `Verified` |
/// | `Verified` | any hello under N0 | `Poisoned(ConflictingHello)` | `Poisoned` |
/// | `Verified` | anything else, including N0 with another verb | `Rejected` | `Verified` |
/// | `Poisoned` | anything | `Poisoned`, with the reason of the first cause | `Poisoned` |
/// | any | [`SessionAuth::revoke`] | — | `Poisoned` (`Revoked`, unless poisoned already) |
///
/// A hello is **acceptable** when its fields are well-formed, N1 is 32 lowercase hex digits,
/// not all zero and not N0, and its process id is the expected one if the controller bound
/// one ([`SessionAuth::expect_pid`]).
///
/// A script that cannot make a nonce (no cryptographic random source) **spends the token on
/// purpose**: it sends `7711 ; <N0> ; H ; <shell> ; <pid> ; <version> ; none`, a hello without
/// `n=`. That is a hello which is not acceptable, so the token is dead from then on and
/// nobody who inherited it can use it; the script goes on reporting on the open channel.
///
/// # A hello under N0 is final (the token is burnt by the first one, whatever it says)
///
/// A hello that presents N0 and cannot be accepted poisons the session; it does not leave
/// the token usable for a later attempt. The alternative would keep the session available
/// after a damaged hello, and would open this: whenever the genuine hello is refused (a
/// script defect, a nonce the controller does not like, a process id it did not expect), the
/// token stays good, and another holder of N0 can send the only acceptable hello and be the
/// verified sender from then on, silently. Burning costs nothing an attacker could not
/// already take: a holder of N0 can always deny verification by sending a second hello.
///
/// # What a hello proves, and what it does not
///
/// It proves that the sender holds N0. It does not prove that the sender is the shell: the
/// process id in a hello is a claim, and a program that the shell started can look up its
/// parent's id and claim it. [`SessionAuth::expect_pid`] therefore stops only a sender that
/// does not state the id of the process Console started; it is a consistency check, not
/// authentication. What the design does guarantee:
///
/// * Once the genuine script has said hello, N0 is spent. Whoever else holds it can at most
///   poison the session, which is visible, and never forge a verified marker.
/// * A holder of N0 that says hello **first** is the verified sender only until the genuine
///   hello arrives, which poisons the session. On [`AuthOutcome::Poisoned`] the caller must
///   therefore also withdraw the `Verified` label from what this session produced so far.
/// * If the genuine script **never** says hello (it cannot run, or the shell's start-up never
///   reaches it), a holder of N0 can send the only hello. The scripts say hello as early as
///   their shell allows to keep that window short, and the controller should call
///   [`SessionAuth::revoke`] when it knows that no genuine hello can come any more: the shell
///   process has exited, or a start-up deadline of its own has passed.
///
/// # No oracle
///
/// Both secrets are compared in constant time, as fingerprints: this type never holds N0 or
/// N1 themselves. The fingerprint of N0 is kept while the session is `Unused` and
/// `Verified`, because it is what recognises a second hello, and is dropped with the
/// fingerprint of N1 when the session is poisoned.
///
/// For a payload whose first field has no authority, the outcome depends on the payload's
/// shape alone; in particular N0 with a verb other than `H` gets the same
/// [`MarkerError::NonceMismatch`] as a random value. The two outcomes that do depend on N0,
/// accepting a hello and poisoning, are the protocol itself. A specific parse error is
/// returned only to a sender that has presented N1.
///
/// The work per payload is bounded: payloads beyond
/// [`MAX_PAYLOAD_LEN`](crate::MAX_PAYLOAD_LEN) are refused unread, and at most two
/// fingerprints of 32 bytes are computed. No input makes it panic.
///
/// # For the adapter to the session engine
///
/// This crate and the session engine (`console-blocks`) do not depend on each other. Where
/// they meet, the engine's verifier (`verify(&mut self, payload: &str)` with the outcomes
/// verified, rejected and poisoned) is a few lines around [`SessionAuth::accept`], called
/// with `payload.as_bytes()`:
///
/// | From `accept` | For the engine |
/// |---|---|
/// | [`AuthOutcome::Verified`] | verified, with `aid` = [`SessionAuth::shell_pid`] as decimal text (read after the call) and the event below |
/// | `Rejected(`[`MarkerError::UnknownVerb`]`)` | verified, event "other": authentic, a verb of a later version, changes nothing |
/// | any other [`AuthOutcome::Rejected`] | rejected |
/// | [`AuthOutcome::Poisoned`] | poisoned, with the same reason ([`PoisonReason`] has the engine's three) |
///
/// | [`VerifiedMarker`] | Event |
/// |---|---|
/// | `Hello { shell, pid, version, level }` | hello with `shell` and `version`; `pid` is the `aid`; `level` is kept by this type ([`SessionAuth::level`]) |
/// | `PromptStart` | prompt start |
/// | `InputStart` | input start, prompt-level exactly when [`SessionAuth::level`] is [`IntegrationLevel::Partial`] (no output start will follow) |
/// | `OutputStart { command, truncated }` | output start; the command text with its `truncated` flag when `command` is `Some`, no text otherwise |
/// | `CommandEnd { exit }` | command end with the same `exit` |
/// | `Cwd(path)` | working directory, already decoded |
pub struct SessionAuth {
    state: State,
    expected_pid: Option<u32>,
}

enum State {
    Unused {
        token: Fingerprint,
    },
    Verified {
        token: Fingerprint,
        nonce: Fingerprint,
        shell_pid: u32,
        level: IntegrationLevel,
    },
    /// Holds no fingerprint any more: nothing is compared in this state.
    Poisoned(PoisonReason),
}

impl SessionAuth {
    /// The state for a session that is about to be started with `token` in its environment.
    /// The token is consumed: only its fingerprint is kept.
    pub fn new(token: BootstrapToken) -> SessionAuth {
        SessionAuth { state: State::Unused { token: token.fingerprint() }, expected_pid: None }
    }

    /// Binds the hello to a process: a hello under the token whose process id is not `pid`
    /// poisons the session instead of being accepted.
    ///
    /// Call it only when the process Console starts **is** the shell that runs the script and
    /// reports the same id: Windows PowerShell, a `pwsh.exe` that is not a launcher, and
    /// POSIX shells started directly on a POSIX PTY (also inside WSL2, by the session host
    /// there). Do not call it for Git for Windows' `bin\bash.exe` (a launcher, and the shell
    /// reports an MSYS2 process id), for a `pwsh` installed as a .NET tool (a launcher), or
    /// for anything started through another program. There the hello cannot be bound, and
    /// the session is as safe as the table above says without this check.
    ///
    /// See the type's documentation for what this check does not prove.
    pub fn expect_pid(mut self, pid: u32) -> SessionAuth {
        self.expected_pid = Some(pid);
        self
    }

    /// Feeds one OSC 7711 payload: the bytes between `7711;` and the terminator.
    ///
    /// Constant-time comparisons, bounded work, no panics; see the state table on the type.
    pub fn accept(&mut self, payload: &[u8]) -> AuthOutcome {
        if let State::Poisoned(reason) = self.state {
            return AuthOutcome::Poisoned(reason);
        }
        let parts = match marker::split(payload) {
            Ok(parts) => parts,
            Err(error) => return AuthOutcome::Rejected(error),
        };
        // A field of another length is neither secret; the length is not one.
        let presented = (parts.secret.len() == HEX_LEN).then(|| Fingerprint::of(parts.secret));
        let presents = |secret: &Fingerprint| {
            presented.as_ref().is_some_and(|presented| presented.matches(secret))
        };
        match &self.state {
            State::Unused { token } => {
                let is_token = presents(token);
                if !(is_token && parts.is_hello()) {
                    return AuthOutcome::Rejected(parts.unauthenticated());
                }
                match acceptable_hello(&parts, token, self.expected_pid) {
                    Some((hello, nonce)) => {
                        let (token, shell_pid, level) = (token.clone(), hello.pid, hello.level);
                        self.state = State::Verified { token, nonce, shell_pid, level };
                        AuthOutcome::Verified(hello.marker)
                    }
                    None => self.poison(PoisonReason::InvalidHello),
                }
            }
            State::Verified { token, nonce, .. } => {
                let (is_token, is_nonce) = (presents(token), presents(nonce));
                if is_nonce {
                    return match parts.marker() {
                        Ok(marker) => {
                            // A hello under the nonce restates the level; nothing else of it
                            // is taken over (the process id of the first hello stays).
                            if let (
                                VerifiedMarker::Hello { level: stated, .. },
                                State::Verified { level, .. },
                            ) = (&marker, &mut self.state)
                            {
                                *level = *stated;
                            }
                            AuthOutcome::Verified(marker)
                        }
                        Err(error) => AuthOutcome::Rejected(error),
                    };
                }
                if is_token && parts.is_hello() {
                    // A second sender holds the token: the controller cannot tell which of
                    // the two is the shell, so it trusts neither (Amendment B, rule 3).
                    return self.poison(PoisonReason::ConflictingHello);
                }
                AuthOutcome::Rejected(parts.unauthenticated())
            }
            State::Poisoned(reason) => AuthOutcome::Poisoned(*reason),
        }
    }

    /// Where the session stands.
    pub fn state(&self) -> AuthState {
        match self.state {
            State::Unused { .. } => AuthState::Unused,
            State::Verified { .. } => AuthState::Verified,
            State::Poisoned(_) => AuthState::Poisoned,
        }
    }

    /// Why the session is [`AuthState::Poisoned`]: the first cause.
    pub fn poison_reason(&self) -> Option<PoisonReason> {
        match self.state {
            State::Poisoned(reason) => Some(reason),
            State::Unused { .. } | State::Verified { .. } => None,
        }
    }

    /// The process id the accepted hello stated, while the session is [`AuthState::Verified`].
    /// It is the shell's id as the shell sees it, and the `aid` of this session's verified
    /// markers (spec §5.4 rule 3). It is a claim of the sender, see the type's documentation.
    pub fn shell_pid(&self) -> Option<u32> {
        match self.state {
            State::Verified { shell_pid, .. } => Some(shell_pid),
            State::Unused { .. } | State::Poisoned(_) => None,
        }
    }

    /// What the shell said it can report, while the session is [`AuthState::Verified`]: the
    /// level of the accepted hello, or of the last hello restated under the nonce.
    /// [`IntegrationLevel::Partial`] means that no output start (`X`) will follow an input
    /// start: prompts, exit codes and the directory only.
    pub fn level(&self) -> Option<IntegrationLevel> {
        match self.state {
            State::Verified { level, .. } => Some(level),
            State::Unused { .. } | State::Poisoned(_) => None,
        }
    }

    /// Withdraws trust for good, on evidence of the controller's own: every later payload is
    /// [`AuthOutcome::Poisoned`], whatever the state was. The reason is
    /// [`PoisonReason::Revoked`], unless the session was poisoned already (the first cause
    /// stays).
    ///
    /// For the cases the payloads cannot show: the shell process has exited (what still
    /// writes to the session is not the shell), no hello arrived within the time the
    /// controller allows for a start-up (an unused token must not stay good for ever), or
    /// the process id of the accepted hello turned out not to belong to the session.
    pub fn revoke(&mut self) {
        if !matches!(self.state, State::Poisoned(_)) {
            self.state = State::Poisoned(PoisonReason::Revoked);
        }
    }

    fn poison(&mut self, reason: PoisonReason) -> AuthOutcome {
        self.state = State::Poisoned(reason);
        AuthOutcome::Poisoned(reason)
    }
}

/// A hello that may open the session, with the fingerprint of the nonce it announces;
/// `None` for one that may not (see "acceptable" on [`SessionAuth`]).
fn acceptable_hello<'a>(
    parts: &Parts<'a>,
    token: &Fingerprint,
    expected_pid: Option<u32>,
) -> Option<(Hello<'a>, Fingerprint)> {
    let hello = parts.hello().ok()?;
    let nonce = hello.rekey.filter(|nonce| is_secret_hex(nonce))?;
    if nonce.iter().all(|&digit| digit == b'0') {
        return None;
    }
    let nonce = Fingerprint::of(nonce);
    if nonce.matches(token) {
        return None;
    }
    if expected_pid.is_some_and(|expected| expected != hello.pid) {
        return None;
    }
    Some((hello, nonce))
}

impl fmt::Debug for SessionAuth {
    /// Shows the state and never a fingerprint.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionAuth")
            .field("state", &self.state())
            .field("expected_pid", &self.expected_pid)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const N0: &str = "0123456789abcdef0123456789abcdef";
    const N1: &str = "aa11bb22cc33dd44ee55ff6600778899";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";
    const ZERO: &str = "00000000000000000000000000000000";
    const INVALID: AuthOutcome = AuthOutcome::Poisoned(PoisonReason::InvalidHello);
    const CONFLICT: AuthOutcome = AuthOutcome::Poisoned(PoisonReason::ConflictingHello);

    fn auth() -> SessionAuth {
        SessionAuth::new(BootstrapToken::from_hex(N0).expect("valid"))
    }

    fn hello_payload(token: &str, pid: u32, nonce: &str) -> String {
        format!("{token};H;bash;{pid};2;full;n={nonce}")
    }

    fn hello_marker(pid: u32) -> VerifiedMarker {
        VerifiedMarker::Hello {
            shell: "bash".into(),
            pid,
            version: "2".into(),
            level: IntegrationLevel::Full,
        }
    }

    /// A session whose genuine hello has been accepted.
    fn verified() -> SessionAuth {
        let mut auth = auth();
        assert_eq!(
            auth.accept(hello_payload(N0, 41, N1).as_bytes()),
            AuthOutcome::Verified(hello_marker(41))
        );
        auth
    }

    fn rejected(error: MarkerError) -> AuthOutcome {
        AuthOutcome::Rejected(error)
    }

    #[test]
    fn unused_accepts_one_well_formed_hello_and_then_only_the_announced_nonce() {
        let mut auth = auth();
        assert_eq!(auth.state(), AuthState::Unused);
        assert_eq!((auth.shell_pid(), auth.level()), (None, None));
        assert_eq!(
            auth.accept(hello_payload(N0, 41, N1).as_bytes()),
            AuthOutcome::Verified(hello_marker(41))
        );
        assert_eq!(auth.state(), AuthState::Verified);
        assert_eq!(auth.shell_pid(), Some(41));
        assert_eq!(auth.level(), Some(IntegrationLevel::Full));

        assert_eq!(
            auth.accept(format!("{N1};P").as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::PromptStart)
        );
        assert_eq!(
            auth.accept(format!("{N1};E;7").as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::CommandEnd { exit: Some(7) })
        );
        assert_eq!(auth.state(), AuthState::Verified);
    }

    #[test]
    fn a_partial_hello_is_accepted_with_its_level() {
        let mut auth = auth();
        let outcome = auth.accept(format!("{N0};H;pwsh;9;2;partial;n={N1};future").as_bytes());
        assert_eq!(
            outcome,
            AuthOutcome::Verified(VerifiedMarker::Hello {
                shell: "pwsh".into(),
                pid: 9,
                version: "2".into(),
                level: IntegrationLevel::Partial,
            })
        );
        assert_eq!(auth.level(), Some(IntegrationLevel::Partial));
        assert_eq!(auth.shell_pid(), Some(9));
    }

    /// `Unused`: nothing but a hello under N0 is accepted, and nothing else changes the state.
    #[test]
    fn unused_rejects_every_other_payload_and_stays_unused() {
        let mut auth = auth();
        let mismatch = rejected(MarkerError::NonceMismatch);
        for payload in [
            // N0 authenticates a hello and nothing else.
            format!("{N0};P"),
            format!("{N0};I"),
            format!("{N0};E;0"),
            format!("{N0};X;bHM"),
            format!("{N0};W;L3RtcA"),
            format!("{N0};Z"),
            format!("{N0};"),
            format!("{N0};h;bash;1;2;full;n={N1}"),
            // The nonce the script is going to announce carries no authority yet.
            format!("{N1};P"),
            // Other values, with every verb, hello included.
            format!("{OTHER};P"),
            hello_payload(OTHER, 41, N1),
            hello_payload(N1, 41, N1),
            hello_payload(&N0.to_ascii_uppercase(), 41, N1),
            hello_payload(&N0[..31], 41, N1),
            hello_payload(&format!("{N0}0"), 41, N1),
            "P;x".to_owned(),
        ] {
            assert_eq!(auth.accept(payload.as_bytes()), mismatch, "{payload}");
            assert_eq!(auth.state(), AuthState::Unused, "{payload}");
        }
        for payload in ["", ";", ";P", "P", N0, N1, OTHER] {
            assert_eq!(
                auth.accept(payload.as_bytes()),
                rejected(MarkerError::MissingNonce),
                "{payload:?}"
            );
            assert_eq!(auth.state(), AuthState::Unused);
        }
        // The token is still good for the genuine hello.
        assert_eq!(
            auth.accept(hello_payload(N0, 41, N1).as_bytes()),
            AuthOutcome::Verified(hello_marker(41))
        );
    }

    /// The token-burn decision: a hello under N0 that cannot be accepted poisons the session.
    /// It does not leave the token usable for a second attempt.
    #[test]
    fn a_first_hello_that_is_not_acceptable_burns_the_token() {
        let long = "a".repeat(33);
        let cases = [
            ("N1 equals N0", hello_payload(N0, 41, N0)),
            ("N1 all zero", hello_payload(N0, 41, ZERO)),
            ("N1 too short", hello_payload(N0, 41, &N1[..31])),
            ("N1 too long", hello_payload(N0, 41, &format!("{N1}0"))),
            ("N1 upper case", hello_payload(N0, 41, &N1.to_ascii_uppercase())),
            ("N1 not hex", hello_payload(N0, 41, "g0000000000000000000000000000001")),
            ("N1 empty", hello_payload(N0, 41, "")),
            ("N1 with a space", hello_payload(N0, 41, " a11bb22cc33dd44ee55ff660077889")),
            ("no n= argument (a script from before the rekey)", format!("{N0};H;bash;41;1;full")),
            ("no level before n=", format!("{N0};H;bash;41;2;n={N1}")),
            ("n= not the fifth argument", format!("{N0};H;bash;41;2;full;x;n={N1}")),
            ("N= in capitals", format!("{N0};H;bash;41;2;full;N={N1}")),
            ("no arguments", format!("{N0};H")),
            ("no pid", format!("{N0};H;bash;;2;full;n={N1}")),
            ("pid not a number", format!("{N0};H;bash;x;2;full;n={N1}")),
            ("pid out of range", format!("{N0};H;bash;4294967296;2;full;n={N1}")),
            ("bad shell name", format!("{N0};H;ba sh;41;2;full;n={N1}")),
            ("shell name too long", format!("{N0};H;{long};41;2;full;n={N1}")),
            ("bad level", format!("{N0};H;bash;41;2;none;n={N1}")),
            // What a script sends that has no cryptographic random source: it spends the
            // token on purpose, so that nobody who inherited it can use it.
            ("a script that cannot rekey", format!("{N0};H;bash;41;2;none")),
        ];
        for (what, payload) in cases {
            let mut auth = auth();
            assert_eq!(auth.accept(payload.as_bytes()), INVALID, "{what}");
            assert_eq!(auth.state(), AuthState::Poisoned, "{what}");
            assert_eq!(auth.poison_reason(), Some(PoisonReason::InvalidHello), "{what}");
            assert_eq!((auth.shell_pid(), auth.level()), (None, None));
            // The genuine hello after it is not accepted, and neither is its nonce. The
            // reason stays the first one: this is not a conflict between two valid senders.
            assert_eq!(auth.accept(hello_payload(N0, 41, N1).as_bytes()), INVALID, "{what}");
            assert_eq!(auth.accept(format!("{N1};P").as_bytes()), INVALID, "{what}");
        }
    }

    /// `Verified`: a second hello under N0 poisons, well-formed or not, whatever it announces.
    #[test]
    fn a_second_hello_under_the_token_poisons_the_session() {
        for (what, payload) in [
            ("a replay of the genuine hello", hello_payload(N0, 41, N1)),
            ("another nonce", hello_payload(N0, 41, OTHER)),
            ("another pid", hello_payload(N0, 7, OTHER)),
            ("malformed", format!("{N0};H")),
            ("from before the rekey", format!("{N0};H;bash;41;1;full")),
            ("N1 equals N0", hello_payload(N0, 41, N0)),
            ("a script that cannot rekey", format!("{N0};H;bash;41;2;none")),
        ] {
            let mut auth = verified();
            assert_eq!(auth.poison_reason(), None);
            assert_eq!(auth.accept(payload.as_bytes()), CONFLICT, "{what}");
            assert_eq!(auth.state(), AuthState::Poisoned, "{what}");
            assert_eq!(auth.poison_reason(), Some(PoisonReason::ConflictingHello), "{what}");
            assert_eq!(auth.shell_pid(), None);
        }
    }

    /// `Poisoned`: every payload, for ever, with the reason of the first cause.
    #[test]
    fn every_payload_after_poisoning_is_poisoned() {
        let mut auth = verified();
        assert_eq!(auth.accept(hello_payload(N0, 7, OTHER).as_bytes()), CONFLICT);
        let oversized = format!("{N1};X;{}", "A".repeat(crate::MAX_PAYLOAD_LEN));
        for payload in [
            format!("{N1};P"),
            format!("{N1};E;0"),
            format!("{OTHER};P"),
            format!("{N0};P"),
            hello_payload(N0, 41, N1),
            hello_payload(N0, 7, OTHER),
            // The nonce the second sender announced gains nothing either.
            format!("{OTHER};E;0"),
            String::new(),
            "P".to_owned(),
            oversized,
        ] {
            for _ in 0..3 {
                assert_eq!(auth.accept(payload.as_bytes()), CONFLICT, "{payload}");
                assert_eq!(auth.state(), AuthState::Poisoned);
            }
        }
        // Revoking afterwards does not change the reason either.
        auth.revoke();
        assert_eq!(auth.poison_reason(), Some(PoisonReason::ConflictingHello));
    }

    /// `Verified`: N0 with a verb other than `H` carries no authority, changes nothing, and
    /// gets exactly the answer a random value gets (no oracle).
    #[test]
    fn the_token_authenticates_no_marker_and_is_not_told_from_a_wrong_nonce() {
        let mut auth = verified();
        for tail in ["P", "I", "E;0", "X;bHM", "W;L3RtcA", "Z", "", "h", "HH", "X;!!!"] {
            let with_token = auth.accept(format!("{N0};{tail}").as_bytes());
            let with_other = auth.accept(format!("{OTHER};{tail}").as_bytes());
            assert_eq!(with_token, rejected(MarkerError::NonceMismatch), "{tail:?}");
            assert_eq!(with_token, with_other, "{tail:?}");
            assert_eq!(auth.state(), AuthState::Verified, "{tail:?}");
        }
        // Without a verb: a lone field, whichever value it is.
        assert_eq!(auth.accept(N0.as_bytes()), rejected(MarkerError::MissingNonce));
        assert_eq!(auth.accept(OTHER.as_bytes()), rejected(MarkerError::MissingNonce));
        // The session still works.
        assert_eq!(
            auth.accept(format!("{N1};P").as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::PromptStart)
        );
    }

    /// `Verified`: only N1 is the nonce. One digit off, a prefix, an extension, another case
    /// and the values around it are all a mismatch.
    #[test]
    fn only_the_exact_nonce_verifies() {
        let mut auth = verified();
        let mut candidates = vec![
            N1[..31].to_owned(),
            format!("{N1}0"),
            N1.to_ascii_uppercase(),
            ZERO.to_owned(),
            OTHER.to_owned(),
            format!(" {}", &N1[1..]),
        ];
        for index in 0..N1.len() {
            let mut digits = N1.as_bytes().to_vec();
            digits[index] = if digits[index] == b'0' { b'1' } else { b'0' };
            candidates.push(String::from_utf8(digits).expect("ASCII"));
        }
        for candidate in candidates {
            assert_eq!(
                auth.accept(format!("{candidate};P").as_bytes()),
                rejected(MarkerError::NonceMismatch),
                "{candidate}"
            );
        }
        assert_eq!(auth.state(), AuthState::Verified);
    }

    /// `Verified`: a hello under N1 restates the hello (a script uses it to correct the
    /// level). It is an ordinary marker: it never changes the nonce and never poisons.
    #[test]
    fn a_hello_under_the_nonce_is_an_ordinary_marker() {
        let mut auth = verified();
        assert_eq!(
            auth.accept(format!("{N1};H;bash;41;2;partial").as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::Hello {
                shell: "bash".into(),
                pid: 41,
                version: "2".into(),
                level: IntegrationLevel::Partial,
            })
        );
        assert_eq!(auth.level(), Some(IntegrationLevel::Partial), "the level is corrected");
        // An attempt to change the nonce or the process id this way changes neither.
        assert!(matches!(
            auth.accept(hello_payload(N1, 77, OTHER).as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::Hello { .. })
        ));
        assert_eq!(auth.level(), Some(IntegrationLevel::Full));
        assert_eq!(
            auth.accept(format!("{OTHER};P").as_bytes()),
            rejected(MarkerError::NonceMismatch)
        );
        assert_eq!(
            auth.accept(format!("{N1};P").as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::PromptStart)
        );
        assert_eq!(auth.state(), AuthState::Verified);
        assert_eq!(auth.shell_pid(), Some(41), "the pid of the first hello stays");
    }

    /// `Verified`: an authentic payload that does not parse is rejected with its reason and
    /// changes nothing (unknown verbs are ignored, ADR-008 decision 2).
    #[test]
    fn authentic_but_malformed_markers_are_rejected_with_their_reason() {
        let mut auth = verified();
        for (tail, error) in [
            ("Z", MarkerError::UnknownVerb("Z".into())),
            ("", MarkerError::UnknownVerb(String::new())),
            ("W", MarkerError::MissingArgument { verb: 'W' }),
            ("E;x", MarkerError::MalformedArgument { verb: 'E' }),
            ("X;!!!", MarkerError::InvalidBase64 { verb: 'X' }),
            ("H;bash", MarkerError::MalformedArgument { verb: 'H' }),
        ] {
            assert_eq!(auth.accept(format!("{N1};{tail}").as_bytes()), rejected(error), "{tail:?}");
            assert_eq!(auth.state(), AuthState::Verified);
        }
        assert_eq!(auth.accept(N1.as_bytes()), rejected(MarkerError::UnknownVerb(String::new())));
    }

    /// Spec §5.4 rule 5: the size limit comes before everything else and says nothing about
    /// the secret in front.
    #[test]
    fn oversized_payloads_are_rejected_unread_in_every_live_state() {
        let filler = "A".repeat(crate::MAX_PAYLOAD_LEN);
        for mut auth in [auth(), verified()] {
            let before = auth.state();
            for secret in [N0, N1, OTHER] {
                for verb in ["H", "X"] {
                    let payload = format!("{secret};{verb};{filler}");
                    assert_eq!(
                        auth.accept(payload.as_bytes()),
                        rejected(MarkerError::Oversized { len: payload.len() })
                    );
                    assert_eq!(auth.state(), before);
                }
            }
        }
    }

    /// The process id of a hello, when the controller bound one.
    #[test]
    fn a_bound_process_id_must_be_the_one_in_the_hello() {
        let mut bound = auth().expect_pid(41);
        assert_eq!(
            bound.accept(hello_payload(N0, 41, N1).as_bytes()),
            AuthOutcome::Verified(hello_marker(41))
        );
        assert_eq!(bound.shell_pid(), Some(41));

        // A holder of the token that states another process id is not the shell Console
        // started. Its hello is final like every hello under the token: poisoned.
        let mut bound = auth().expect_pid(41);
        assert_eq!(bound.accept(hello_payload(N0, 42, OTHER).as_bytes()), INVALID);
        assert_eq!(bound.accept(hello_payload(N0, 41, N1).as_bytes()), INVALID);
        assert_eq!(bound.accept(format!("{OTHER};P").as_bytes()), INVALID);

        // Without a binding the id is taken as stated.
        let mut unbound = auth();
        assert_eq!(
            unbound.accept(hello_payload(N0, 42, N1).as_bytes()),
            AuthOutcome::Verified(hello_marker(42))
        );
        assert_eq!(unbound.shell_pid(), Some(42));
    }

    /// What the binding does not prove, pinned so that nobody takes it for authentication:
    /// a sender that knows the expected id and holds the token is accepted when it is first.
    /// The genuine hello then poisons the session.
    #[test]
    fn a_first_sender_that_states_the_expected_pid_is_accepted_until_the_genuine_hello() {
        let mut auth = auth().expect_pid(41);
        assert!(matches!(
            auth.accept(hello_payload(N0, 41, OTHER).as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::Hello { .. })
        ));
        assert_eq!(
            auth.accept(format!("{OTHER};P").as_bytes()),
            AuthOutcome::Verified(VerifiedMarker::PromptStart)
        );
        assert_eq!(auth.accept(hello_payload(N0, 41, N1).as_bytes()), CONFLICT);
        assert_eq!(auth.accept(format!("{OTHER};P").as_bytes()), CONFLICT);
        assert_eq!(auth.accept(format!("{N1};P").as_bytes()), CONFLICT);
    }

    #[test]
    fn revoke_ends_trust_from_every_state() {
        let revoked = AuthOutcome::Poisoned(PoisonReason::Revoked);
        let mut unused = auth();
        unused.revoke();
        assert_eq!(unused.state(), AuthState::Poisoned);
        assert_eq!(unused.poison_reason(), Some(PoisonReason::Revoked));
        // A hello that arrives after the start-up deadline finds a dead token. The reason
        // stays "revoked": the late hello is not what ended trust.
        assert_eq!(unused.accept(hello_payload(N0, 41, N1).as_bytes()), revoked);
        assert_eq!(unused.accept(format!("{N1};P").as_bytes()), revoked);

        let mut live = verified();
        live.revoke();
        assert_eq!(live.state(), AuthState::Poisoned);
        assert_eq!((live.shell_pid(), live.level()), (None, None));
        assert_eq!(live.accept(format!("{N1};P").as_bytes()), revoked);
        assert_eq!(live.accept(hello_payload(N0, 7, OTHER).as_bytes()), revoked);
        live.revoke();
        assert_eq!(live.poison_reason(), Some(PoisonReason::Revoked));
    }

    /// `Debug` of an outcome shows no text that came from the session: a caller that logs an
    /// outcome cannot log a command line or a directory by accident.
    #[test]
    fn debug_of_an_outcome_shows_lengths_and_no_session_text() {
        let mut auth = verified();
        let command = auth.accept(format!("{N1};X;cm0gLXJmIH4vc2VjcmV0;t").as_bytes());
        let cwd = auth.accept(format!("{N1};W;L2hvbWUvbWUvc2VjcmV0").as_bytes());
        assert!(matches!(
            &command,
            AuthOutcome::Verified(VerifiedMarker::OutputStart { command: Some(text), truncated: true })
                if text == "rm -rf ~/secret"
        ));
        assert_eq!(cwd, AuthOutcome::Verified(VerifiedMarker::Cwd("/home/me/secret".into())));
        let shown = format!("{command:?} {cwd:?} {command:#?} {cwd:#?}");
        for text in ["secret", "rm -rf", "/home", "cm0g", "L2hv"] {
            assert!(!shown.contains(text), "{text} in {shown}");
        }
        assert!(shown.contains("15 bytes") && shown.contains("OutputStart"), "{shown}");
        assert!(shown.contains("Cwd") && shown.contains("truncated: true"), "{shown}");
        // What is not session text stays readable.
        let end = auth.accept(format!("{N1};E;7").as_bytes());
        assert_eq!(format!("{end:?}"), "Verified(CommandEnd { exit: Some(7) })");
        let poisoned = auth.accept(hello_payload(N0, 1, OTHER).as_bytes());
        assert_eq!(format!("{poisoned:?}"), "Poisoned(ConflictingHello)");
    }

    #[test]
    fn debug_shows_the_state_and_no_secret() {
        let auth = verified();
        let shown = format!("{auth:?} {:?}", self::auth());
        assert!(shown.contains("Verified") && shown.contains("Unused"), "{shown}");
        for secret in [N0, N1] {
            assert!(!shown.contains(secret) && !shown.contains(&secret[..8]), "{shown}");
        }
    }

    /// Outcomes never carry text from a payload that had no authority.
    #[test]
    fn rejections_never_show_payload_text() {
        let mut auth = verified();
        for secret in [N0, OTHER] {
            let outcome = auth.accept(format!("{secret};X;cm0gLXJmIC8").as_bytes());
            let shown = format!("{outcome:?}");
            assert!(!shown.contains("cm0g") && !shown.contains(secret), "{shown}");
        }
    }

    // -----------------------------------------------------------------------------------
    // Property test: arbitrary sequences of payloads against a model written without
    // fingerprints.
    // -----------------------------------------------------------------------------------

    /// The state table again, with plain string comparison and none of the parser's code for
    /// the decisions about authority.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Model {
        Unused,
        Verified { nonce: Vec<u8> },
        Poisoned(PoisonReason),
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Expected {
        VerifiedHello,
        UnderNonce,
        Rejected,
        Poisoned(PoisonReason),
    }

    fn good_nonce(nonce: &[u8]) -> bool {
        nonce.len() == 32
            && nonce.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
            && nonce != ZERO.as_bytes()
            && nonce != N0.as_bytes()
    }

    /// The announced nonce of a hello payload whose other fields are well-formed.
    fn model_hello(fields: &[&[u8]]) -> Option<Vec<u8>> {
        let name = |field: &[u8]| {
            !field.is_empty()
                && field.len() <= 32
                && field.iter().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(b))
        };
        let [_, _, shell, pid, version, level, nonce, ..] = fields else { return None };
        let pid = std::str::from_utf8(pid).ok()?;
        let well_formed = name(shell)
            && name(version)
            && !pid.is_empty()
            && pid.bytes().all(|b| b.is_ascii_digit())
            && pid.parse::<u32>().is_ok()
            && (level == b"full" || level == b"partial");
        let nonce = nonce.strip_prefix(b"n=")?;
        (well_formed && good_nonce(nonce)).then(|| nonce.to_vec())
    }

    impl Model {
        fn step(&mut self, payload: &[u8]) -> Expected {
            if let Model::Poisoned(reason) = self {
                return Expected::Poisoned(*reason);
            }
            if payload.len() > crate::MAX_PAYLOAD_LEN {
                return Expected::Rejected;
            }
            let fields: Vec<&[u8]> = payload.split(|&b| b == b';').collect();
            let under_token = fields[0] == N0.as_bytes() && fields.get(1) == Some(&&b"H"[..]);
            match self.clone() {
                Model::Unused if under_token => match model_hello(&fields) {
                    Some(nonce) => {
                        *self = Model::Verified { nonce };
                        Expected::VerifiedHello
                    }
                    None => {
                        *self = Model::Poisoned(PoisonReason::InvalidHello);
                        Expected::Poisoned(PoisonReason::InvalidHello)
                    }
                },
                Model::Verified { nonce } if fields[0] == nonce => Expected::UnderNonce,
                Model::Verified { .. } if under_token => {
                    *self = Model::Poisoned(PoisonReason::ConflictingHello);
                    Expected::Poisoned(PoisonReason::ConflictingHello)
                }
                _ => Expected::Rejected,
            }
        }
    }

    fn arb_secret() -> impl Strategy<Value = String> {
        prop_oneof![
            4 => Just(N0.to_owned()),
            4 => Just(N1.to_owned()),
            2 => Just(OTHER.to_owned()),
            1 => Just(ZERO.to_owned()),
            1 => "[0-9a-f]{32}",
            1 => "[0-9a-fA-F]{0,34}",
        ]
    }

    fn arb_payload() -> impl Strategy<Value = Vec<u8>> {
        let tail = prop_oneof![
            Just("P".to_owned()),
            Just("I".to_owned()),
            Just("E;0".to_owned()),
            Just("X;bHM".to_owned()),
            Just("W;L3RtcA".to_owned()),
            Just("Z;1".to_owned()),
            Just("H".to_owned()),
            Just("H;bash;41;2;full".to_owned()),
            Just("H;bash;41;1".to_owned()),
            Just("H;bash;41;2;none".to_owned()),
            arb_secret().prop_map(|nonce| format!("H;bash;41;2;full;n={nonce}")),
            arb_secret().prop_map(|nonce| format!("H;pwsh;7;2;partial;n={nonce};later")),
            arb_secret().prop_map(|nonce| format!("H;bash;x;2;full;n={nonce}")),
        ];
        prop_oneof![
            8 => (arb_secret(), tail).prop_map(|(secret, tail)| format!("{secret};{tail}").into_bytes()),
            1 => arb_secret().prop_map(String::into_bytes),
            2 => proptest::collection::vec(any::<u8>(), 0..200),
            1 => (arb_secret(), proptest::collection::vec(any::<u8>(), 0..200)).prop_map(
                |(secret, tail)| {
                    let mut payload = format!("{secret};").into_bytes();
                    payload.extend_from_slice(&tail);
                    payload
                }
            ),
            1 => arb_secret().prop_map(|secret| {
                format!("{secret};X;{}", "A".repeat(crate::MAX_PAYLOAD_LEN)).into_bytes()
            }),
        ]
    }

    proptest! {
        /// No panic; the outcomes follow the state table; nothing is verified without a
        /// prior acceptable hello under the token; nothing is verified after poisoning.
        #[test]
        fn arbitrary_payload_sequences_follow_the_state_table(
            payloads in proptest::collection::vec(arb_payload(), 0..40),
        ) {
            let mut auth = auth();
            let mut model = Model::Unused;
            let mut hello_seen = false;
            let mut poisoned = None;
            for payload in &payloads {
                let expected = model.step(payload);
                let outcome = auth.accept(payload);
                let shown = String::from_utf8_lossy(payload).into_owned();
                match (&expected, &outcome) {
                    (Expected::VerifiedHello, AuthOutcome::Verified(VerifiedMarker::Hello { .. })) => {
                        prop_assert!(!hello_seen, "two hellos under the token accepted: {shown}");
                        hello_seen = true;
                    }
                    // Under the nonce: verified, or authentic and malformed.
                    (Expected::UnderNonce, AuthOutcome::Verified(_) | AuthOutcome::Rejected(_)) => {}
                    (Expected::Rejected, AuthOutcome::Rejected(error)) => {
                        prop_assert!(
                            matches!(
                                error,
                                MarkerError::NonceMismatch
                                    | MarkerError::MissingNonce
                                    | MarkerError::Oversized { .. }
                            ),
                            "a payload without authority got {error:?}: {shown}"
                        );
                    }
                    (Expected::Poisoned(wanted), AuthOutcome::Poisoned(reason)) if wanted == reason => {
                        // The reason is the first cause, and it never changes.
                        prop_assert_eq!(*poisoned.get_or_insert(*reason), *reason);
                        // A conflict needs a valid hello before it; an invalid hello has none.
                        prop_assert_eq!(hello_seen, *reason == PoisonReason::ConflictingHello);
                    }
                    _ => prop_assert!(false, "expected {expected:?}, got {outcome:?} for {shown}"),
                }
                if matches!(outcome, AuthOutcome::Verified(_)) {
                    prop_assert!(hello_seen, "verified without a hello: {shown}");
                    prop_assert!(poisoned.is_none(), "verified after poisoning: {shown}");
                }
                if let Some(reason) = poisoned {
                    prop_assert_eq!(&outcome, &AuthOutcome::Poisoned(reason));
                    prop_assert_eq!(auth.state(), AuthState::Poisoned);
                }
                prop_assert_eq!(auth.poison_reason(), poisoned);
                let state = match model {
                    Model::Unused => AuthState::Unused,
                    Model::Verified { .. } => AuthState::Verified,
                    Model::Poisoned(_) => AuthState::Poisoned,
                };
                prop_assert_eq!(auth.state(), state);
            }
        }

        /// Bytes that were never near a secret: no panic, nothing verified, nothing poisoned.
        #[test]
        fn arbitrary_bytes_never_verify_and_never_poison(
            payloads in proptest::collection::vec(
                proptest::collection::vec(any::<u8>(), 0..5000),
                0..8,
            ),
        ) {
            for mut auth in [auth(), verified()] {
                let before = auth.state();
                for payload in &payloads {
                    prop_assume!(!payload.starts_with(N0.as_bytes()));
                    prop_assume!(!payload.starts_with(N1.as_bytes()));
                    let outcome = auth.accept(payload);
                    prop_assert!(matches!(outcome, AuthOutcome::Rejected(_)), "{outcome:?}");
                    prop_assert_eq!(auth.state(), before);
                }
            }
        }
    }
}
