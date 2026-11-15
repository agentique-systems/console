//! From scanner markers to segmentation markers (spec §5.4, §8.1; ADR-008, ADR-021).
//!
//! The marker scanner hands over complete, size-limited, control-free sequences. This module
//! decides what each of them means:
//!
//! | Sequence | Meaning | Trust |
//! |---|---|---|
//! | OSC 133 `A`, `N` | prompt start | unverified |
//! | OSC 133 `B`, `I` | input start; with the option `level=prompt` a prompt-level shell (ADR-021 §2, ADR-008 Amendment A) | unverified |
//! | OSC 133 `C` | output start | unverified |
//! | OSC 133 `D[;code][;err=code]` | command end | unverified |
//! | OSC 7 `file://host/path` | working directory | unverified |
//! | OSC 9 `9;path` | working directory (ConEmu, Windows Terminal) | unverified |
//! | OSC 9 `4;state[;percent]` | progress report | — |
//! | OSC 9 other text, OSC 777 `notify;title;body` | notification | — |
//! | OSC 7711 | whatever the [`MarkerVerifier`] says | verified |
//!
//! The option `aid=…` of an OSC 133 marker names the emitting shell (spec §5.4 rule 3).

use crate::input::{MarkerKind, ShellMarker};
use console_terminal::Osc133Kind;

/// Checks payloads of the Console-private OSC 7711 (ADR-008, Amendment B).
///
/// The engine knows neither the bootstrap token, nor the nonce, nor the payload format:
/// `console-shell` owns them, and with them the state "token unused, nonce learned,
/// poisoned". The daemon passes an implementation to
/// [`crate::engine::SessionEngine::new`]. Every OSC 7711 payload, the hello included, goes
/// to the verifier and nowhere else: the engine never stores, logs, or exposes it.
pub trait MarkerVerifier {
    /// Checks `payload`, the text after `7711;`, and decodes it. The verifier is stateful
    /// (the hello rekeys it), hence `&mut self`.
    fn verify(&mut self, payload: &str) -> Verification;
}

/// What a [`MarkerVerifier`] makes of one OSC 7711 payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verification {
    /// Authenticated: the marker takes effect on the verified channel.
    Verified(VerifiedMarker),
    /// Not authenticated, or malformed: the sequence is ignored with a diagnostic and never
    /// downgraded to an unverified marker (ADR-008 §4).
    Rejected,
    /// The verifier gave up on the session: nothing more is verified. The engine stops
    /// asking; what else happens depends on the reason, see [`VerificationLoss`] and
    /// "Verification lost" in the `engine` documentation.
    Poisoned(VerificationLoss),
}

/// Why a verifier gave up on the session (ADR-008 Amendment B), so that the user can be
/// told. The values are those of `console-shell`'s authenticator, one to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VerificationLoss {
    /// A second hello was authenticated by the bootstrap token: two senders hold it, and
    /// the verifier cannot tell the shell from the other one.
    ConflictingHello,
    /// A hello authenticated by the bootstrap token was malformed (a shell that could not
    /// make a nonce sends one and goes on with the open channel).
    InvalidHello,
    /// The session host withdrew the authenticator: the shell exited, or it never
    /// announced itself. Nothing was wrong with what was verified until then.
    Revoked,
}

impl VerificationLoss {
    /// Whether what was labelled verified before loses the label (ADR-021, amendment
    /// "losing verification withdraws it from the whole session"): yes for the two hello
    /// reasons, which put in doubt who sent the earlier markers; no for
    /// [`Revoked`](Self::Revoked), where the session was trusted until verification ended.
    #[must_use]
    pub fn withdraws_labels(self) -> bool {
        match self {
            Self::ConflictingHello | Self::InvalidHello => true,
            Self::Revoked => false,
        }
    }
}

impl<F> MarkerVerifier for F
where
    F: FnMut(&str) -> Verification,
{
    fn verify(&mut self, payload: &str) -> Verification {
        self(payload)
    }
}

/// A [`MarkerVerifier`] for sessions without injected integration: it accepts nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct RejectAll;

impl MarkerVerifier for RejectAll {
    fn verify(&mut self, _payload: &str) -> Verification {
        Verification::Rejected
    }
}

/// An OSC 7711 payload that the verifier authenticated (ADR-008).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedMarker {
    /// The emitting shell, normally its PID (spec §5.4 rule 3).
    pub aid: Option<String>,
    /// What the shell reported.
    pub event: VerifiedEvent,
}

/// The verbs of the verified channel (ADR-008 §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedEvent {
    /// `H`: integration is active in this shell.
    Hello {
        /// Shell name, for display.
        shell: String,
        /// Version of the integration script.
        version: String,
    },
    /// `P`: a prompt starts.
    PromptStart,
    /// `I`: the prompt text ended and input starts.
    InputStart {
        /// The shell cannot report an output start (ADR-021 §2).
        prompt_level: bool,
    },
    /// `X`: the line was accepted and output starts.
    OutputStart {
        /// The accepted command line, if the shell sent it.
        command: Option<CommandText>,
    },
    /// `E`: the command ended.
    CommandEnd {
        /// The exit code, if the shell sent one (spec §5.4 rule 6: never inferred).
        exit: Option<i32>,
    },
    /// `W`: the shell's working directory, decoded.
    Cwd(String),
    /// An authentic sequence with a verb this version does not know. It changes nothing
    /// (ADR-008: forward compatibility).
    Other,
}

/// A command line from the verified channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandText {
    /// The text as the shell accepted it.
    pub text: String,
    /// The shell cut the text short (ADR-008: long command lines are sent truncated).
    pub truncated: bool,
}

/// Value of the `key=value` option `key` in the `;`-separated `params`.
fn option<'a>(params: &'a str, key: &str) -> Option<&'a str> {
    params.split(';').find_map(|field| {
        let (name, value) = field.split_once('=')?;
        (name == key).then_some(value)
    })
}

/// The option of an input start that declares a prompt-level shell (ADR-021 §2): ADR-008
/// Amendment A gives cmd.exe's markers `aid=cmd` and `level=prompt`, and `console-shell`'s
/// cmd `PROMPT` sends exactly that. No other spelling is accepted.
const PROMPT_LEVEL: (&str, &str) = ("level", "prompt");

/// Maps an OSC 133 marker to a segmentation marker. `None` for kinds segmentation has no use
/// for (`L`, `P`, and unknown letters).
pub(crate) fn open_marker(kind: Osc133Kind, params: &str) -> Option<ShellMarker> {
    let kind = match kind {
        Osc133Kind::PromptStart | Osc133Kind::Other('N') => MarkerKind::PromptStart,
        Osc133Kind::InputStart | Osc133Kind::Other('I') => MarkerKind::InputStart {
            prompt_level: option(params, PROMPT_LEVEL.0) == Some(PROMPT_LEVEL.1),
        },
        Osc133Kind::OutputStart => MarkerKind::OutputStart,
        Osc133Kind::CommandEnd => {
            // `err=` takes precedence over the positional code.
            let positional = params.split(';').next().and_then(|code| code.parse().ok());
            let exit = option(params, "err").and_then(|code| code.parse().ok()).or(positional);
            MarkerKind::CommandEnd { exit }
        }
        Osc133Kind::Other(_) => return None,
    };
    let aid = option(params, "aid").filter(|aid| !aid.is_empty()).map(str::to_owned);
    Some(ShellMarker { kind, aid, verified: false })
}

/// Maps a verified payload to segmentation markers, in the order they apply.
pub(crate) fn verified_markers(marker: VerifiedMarker) -> (Vec<ShellMarker>, Option<Hello>) {
    let VerifiedMarker { aid, event } = marker;
    let make = |kind| ShellMarker { kind, aid: aid.clone(), verified: true };
    let mut hello = None;
    let markers = match event {
        VerifiedEvent::Hello { shell, version } => {
            hello = Some(Hello { shell, version });
            Vec::new()
        }
        VerifiedEvent::PromptStart => vec![make(MarkerKind::PromptStart)],
        VerifiedEvent::InputStart { prompt_level } => {
            vec![make(MarkerKind::InputStart { prompt_level })]
        }
        VerifiedEvent::OutputStart { command: Some(command) } => vec![
            // The text first: it waits at the prompt for the command block.
            make(MarkerKind::CommandLine { text: command.text, truncated: command.truncated }),
            make(MarkerKind::OutputStart),
        ],
        VerifiedEvent::OutputStart { command: None } => vec![make(MarkerKind::OutputStart)],
        VerifiedEvent::CommandEnd { exit } => vec![make(MarkerKind::CommandEnd { exit })],
        VerifiedEvent::Cwd(path) => vec![make(MarkerKind::Cwd(path))],
        VerifiedEvent::Other => Vec::new(),
    };
    (markers, hello)
}

/// The fields of a verified `H` sequence.
pub(crate) struct Hello {
    pub shell: String,
    pub version: String,
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decodes the path of an OSC 7 `file://host/path` URI: percent-escapes are resolved, and the
/// slash before a Windows drive letter (`/C:/Users`) is removed. `None` for anything else.
pub(crate) fn decode_osc7(uri: &str) -> Option<String> {
    let scheme = uri.get(..7)?;
    if !scheme.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &uri[7..];
    let path = &rest[rest.find('/')?..];
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut pos = 0;
    while pos < bytes.len() {
        let escape = (bytes[pos] == b'%')
            .then(|| Some(hex(*bytes.get(pos + 1)?)? << 4 | hex(*bytes.get(pos + 2)?)?))
            .flatten();
        match escape {
            Some(byte) => {
                decoded.push(byte);
                pos += 3;
            }
            None => {
                decoded.push(bytes[pos]);
                pos += 1;
            }
        }
    }
    let mut path = String::from_utf8_lossy(&decoded).into_owned();
    if let [b'/', drive, b':', rest @ ..] = path.as_bytes()
        && drive.is_ascii_alphabetic()
        && matches!(rest.first(), None | Some(b'/' | b'\\'))
    {
        path.remove(0);
    }
    Some(path)
}

/// What an OSC 9 payload asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Osc9<'a> {
    /// `9;path`: the working directory.
    Cwd(&'a str),
    /// `4;state[;percent]`: progress.
    Progress { state: u8, percent: Option<u8> },
    /// Free text: a notification.
    Notify(&'a str),
    /// Another ConEmu sub-command (`1` to `12`), or a malformed one. Not supported.
    Unsupported,
}

/// Tells the ConEmu sub-commands of OSC 9 from a notification text.
pub(crate) fn parse_osc9(payload: &str) -> Osc9<'_> {
    let (command, rest) = match payload.split_once(';') {
        Some((command, rest)) => (command, Some(rest)),
        None => (payload, None),
    };
    let number = (command.len() <= 2).then(|| command.parse::<u8>().ok()).flatten();
    match (number, rest) {
        (Some(9), Some(path)) => {
            let path = path.strip_prefix('"').and_then(|p| p.strip_suffix('"')).unwrap_or(path);
            if path.is_empty() { Osc9::Unsupported } else { Osc9::Cwd(path) }
        }
        (Some(4), Some(rest)) => {
            let mut fields = rest.split(';');
            match fields.next().and_then(|state| state.parse::<u8>().ok()) {
                Some(state @ 0..=4) => {
                    let percent = fields.next().and_then(|p| p.parse::<u8>().ok());
                    Osc9::Progress { state, percent: percent.map(|p| p.min(100)) }
                }
                _ => Osc9::Unsupported,
            }
        }
        (Some(1..=12), _) => Osc9::Unsupported,
        _ if payload.is_empty() => Osc9::Unsupported,
        _ => Osc9::Notify(payload),
    }
}

/// Title and body of an OSC 777 `notify;title;body` payload.
pub(crate) fn parse_osc777(payload: &str) -> Option<(Option<&str>, &str)> {
    let rest = payload.strip_prefix("notify;")?;
    match rest.split_once(';') {
        Some((title, body)) => Some(((!title.is_empty()).then_some(title), body)),
        None => Some((None, rest)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_133_kinds_map_to_segmentation_markers() {
        let marker = |kind, params| open_marker(kind, params).map(|m| (m.kind, m.aid));
        assert_eq!(
            marker(Osc133Kind::PromptStart, "aid=42"),
            Some((MarkerKind::PromptStart, Some("42".to_owned())))
        );
        assert_eq!(marker(Osc133Kind::Other('N'), ""), Some((MarkerKind::PromptStart, None)));
        assert_eq!(
            marker(Osc133Kind::InputStart, ""),
            Some((MarkerKind::InputStart { prompt_level: false }, None))
        );
        assert_eq!(
            marker(Osc133Kind::InputStart, "level=prompt;aid="),
            Some((MarkerKind::InputStart { prompt_level: true }, None))
        );
        for (params, aid) in [
            ("aid=cmd;level=prompt", Some("cmd")),
            ("level=prompt;aid=cmd", Some("cmd")),
            ("level=prompt", None),
        ] {
            assert_eq!(
                marker(Osc133Kind::InputStart, params),
                Some((MarkerKind::InputStart { prompt_level: true }, aid.map(str::to_owned))),
                "{params:?}"
            );
        }
        // Other spellings, the undocumented `pl=1` among them, declare nothing (ADR-008
        // Amendment A is the contract).
        for params in ["pl=1", "aid=cmd;pl=1", "level=Prompt", "level=", "level", "xlevel=prompt"] {
            assert_eq!(
                open_marker(Osc133Kind::InputStart, params).map(|m| m.kind),
                Some(MarkerKind::InputStart { prompt_level: false }),
                "{params:?}"
            );
        }
        assert_eq!(marker(Osc133Kind::OutputStart, ""), Some((MarkerKind::OutputStart, None)));
        for (params, exit) in [
            ("", None),
            ("0", Some(0)),
            ("-3;aid=7", Some(-3)),
            ("aid=7", None),
            ("1;err=127", Some(127)),
            ("1;err=oops", Some(1)),
            ("99999999999", None),
        ] {
            assert_eq!(
                open_marker(Osc133Kind::CommandEnd, params).map(|m| m.kind),
                Some(MarkerKind::CommandEnd { exit }),
                "{params:?}"
            );
        }
        assert_eq!(marker(Osc133Kind::Other('L'), ""), None);
        assert!(open_marker(Osc133Kind::PromptStart, "").is_some_and(|m| !m.verified));
    }

    #[test]
    fn osc_7_uris_decode_to_paths() {
        for (uri, path) in [
            ("file://host/home/me", Some("/home/me")),
            ("file:///tmp/a%20b", Some("/tmp/a b")),
            ("FILE://h/x%2Fy%zz%4", Some("/x/y%zz%4")),
            ("file://host/C:/Users/me", Some("C:/Users/me")),
            ("file:///c:", Some("c:")),
            ("file:///C:foo", Some("/C:foo")),
            ("file:///caf%C3%A9", Some("/café")),
            ("file://host", None),
            ("https://host/x", None),
            ("/plain/path", None),
            ("", None),
        ] {
            assert_eq!(decode_osc7(uri).as_deref(), path, "{uri:?}");
        }
    }

    #[test]
    fn osc_9_sub_commands_are_told_from_notifications() {
        assert_eq!(parse_osc9("9;C:\\src"), Osc9::Cwd("C:\\src"));
        assert_eq!(parse_osc9("9;\"C:\\my dir\""), Osc9::Cwd("C:\\my dir"));
        assert_eq!(parse_osc9("9;"), Osc9::Unsupported);
        assert_eq!(parse_osc9("4;1;50"), Osc9::Progress { state: 1, percent: Some(50) });
        assert_eq!(parse_osc9("4;0"), Osc9::Progress { state: 0, percent: None });
        assert_eq!(parse_osc9("4;3;250"), Osc9::Progress { state: 3, percent: Some(100) });
        assert_eq!(parse_osc9("4;9;1"), Osc9::Unsupported);
        assert_eq!(parse_osc9("7;cmd.exe"), Osc9::Unsupported, "ConEmu's run-process command");
        assert_eq!(parse_osc9("12"), Osc9::Unsupported);
        assert_eq!(parse_osc9(""), Osc9::Unsupported);
        assert_eq!(parse_osc9("Build finished"), Osc9::Notify("Build finished"));
        assert_eq!(parse_osc9("13 files; done"), Osc9::Notify("13 files; done"));
        assert_eq!(parse_osc9("100;x"), Osc9::Notify("100;x"));
    }

    #[test]
    fn osc_777_notifications() {
        assert_eq!(
            parse_osc777("notify;Build;done; really"),
            Some((Some("Build"), "done; really"))
        );
        assert_eq!(parse_osc777("notify;only"), Some((None, "only")));
        assert_eq!(parse_osc777("notify;;body"), Some((None, "body")));
        assert_eq!(parse_osc777("precmd"), None);
    }

    #[test]
    fn a_verified_output_start_carries_its_command_line_first() {
        let (markers, hello) = verified_markers(VerifiedMarker {
            aid: Some("9".to_owned()),
            event: VerifiedEvent::OutputStart {
                command: Some(CommandText { text: "ls".to_owned(), truncated: true }),
            },
        });
        assert!(hello.is_none());
        let kinds: Vec<_> = markers.iter().map(|m| m.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                MarkerKind::CommandLine { text: "ls".to_owned(), truncated: true },
                MarkerKind::OutputStart
            ]
        );
        assert!(markers.iter().all(|m| m.verified && m.aid.as_deref() == Some("9")));
        let (markers, hello) = verified_markers(VerifiedMarker {
            aid: None,
            event: VerifiedEvent::Hello { shell: "bash".to_owned(), version: "1".to_owned() },
        });
        assert!(markers.is_empty() && hello.is_some());
    }
}
