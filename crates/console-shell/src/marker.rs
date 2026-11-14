//! Parser for the verified channel, OSC 7711 (spec §5.4 rules 2, 5 and 6; ADR-008 decision 2).

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::inject::IntegrationLevel;
use crate::nonce::Nonce;

/// The OSC number of the verified channel (ADR-008 decision 3).
pub const VERIFIED_OSC: u16 = 7711;

/// Largest payload [`parse_verified`] accepts, in bytes (spec §5.4 rule 5: 4 KiB, tunable).
/// The scripts cut a command line after 3000 bytes so that a marker always fits.
pub const MAX_PAYLOAD_LEN: usize = 4096;

/// Longest shell name and integration version accepted in a hello.
const MAX_NAME_LEN: usize = 32;

/// One verified marker from an OSC 7711 payload (ADR-008 decision 2).
///
/// Text fields are valid UTF-8 with control characters removed (spec §5.4 rule 5). Nothing
/// here is inferred: a field the shell did not send is `None` (spec §5.4 rule 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedMarker {
    /// `H`: integration is active; sent once per shell start.
    Hello {
        /// Shell name as the script reports it: `bash`, `zsh`, `fish`, `pwsh`, `powershell`.
        shell: String,
        /// The shell's process id **as the shell sees it**. It identifies the shell on this
        /// channel (the `aid` of spec §5.4 rule 3). Under MSYS2 and Cygwin it is not the
        /// Windows process id.
        pid: u32,
        /// Version of the script that is running (compare with `INTEGRATION_VERSION`).
        version: String,
        /// [`IntegrationLevel::Full`], or [`IntegrationLevel::Partial`] when the shell cannot
        /// report command lines (PowerShell without PSReadLine, bash older than 4.4 with a
        /// user `DEBUG` trap). A hello without this argument means `Full`.
        level: IntegrationLevel,
    },
    /// `P`: a prompt starts (OSC 133 `A`).
    PromptStart,
    /// `I`: the prompt has been drawn and input starts (OSC 133 `B`).
    InputStart,
    /// `X`: a command line was accepted and its output starts (OSC 133 `C`).
    OutputStart {
        /// The accepted command line, or `None` when the shell could not know it for certain
        /// (for example bash with `HISTCONTROL=ignorespace` and a line history did not
        /// record). Line feeds and tabs are kept; every other control character is removed.
        command: Option<String>,
        /// The script cut the command line to fit the payload limit.
        truncated: bool,
    },
    /// `E`: the command ended (OSC 133 `D`).
    CommandEnd {
        /// The exit code, or `None` when the shell produced none (PowerShell after a line
        /// that executed nothing).
        exit: Option<i32>,
    },
    /// `W`: the shell's working directory in the shell's own path syntax (`C:\Users\x` for
    /// PowerShell, `/c/Users/x` for Git Bash, `/home/x` for POSIX shells).
    Cwd(String),
}

/// Why an OSC 7711 payload is not a verified marker. No variant carries data from a payload
/// whose nonce did not match.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MarkerError {
    /// The payload is longer than [`MAX_PAYLOAD_LEN`] (spec §5.4 rule 5).
    #[error("payload of {len} bytes exceeds the {MAX_PAYLOAD_LEN}-byte limit")]
    Oversized {
        /// Length of the rejected payload.
        len: usize,
    },
    /// The payload has no nonce field.
    #[error("no nonce")]
    MissingNonce,
    /// The nonce is not this session's: the sequence is unverified data and is ignored
    /// (ADR-008 decision 4).
    #[error("nonce mismatch")]
    NonceMismatch,
    /// The nonce is right but the verb is not one this version knows (possibly empty). Ignore
    /// it: newer scripts may send verbs an older Console does not know (ADR-008 decision 2).
    #[error("unknown verb {0:?}")]
    UnknownVerb(String),
    /// A required argument is absent.
    #[error("verb {verb} lacks an argument")]
    MissingArgument {
        /// The verb that was being parsed.
        verb: char,
    },
    /// An argument is not what the verb takes (a process id that is no number, …).
    #[error("verb {verb} has a malformed argument")]
    MalformedArgument {
        /// The verb that was being parsed.
        verb: char,
    },
    /// A text argument is not unpadded base64url.
    #[error("verb {verb} has an argument that is not base64url")]
    InvalidBase64 {
        /// The verb that was being parsed.
        verb: char,
    },
    /// A text argument does not decode to UTF-8 (spec §5.4 rule 5).
    #[error("verb {verb} has an argument that is not UTF-8")]
    InvalidUtf8 {
        /// The verb that was being parsed.
        verb: char,
    },
}

/// Parses one OSC 7711 payload: the bytes between `7711;` and the terminator (`ST` or `BEL`).
///
/// The nonce is compared in constant time. A wrong nonce is [`MarkerError::NonceMismatch`]
/// and carries no data: the caller drops the sequence (ADR-008 decision 4). Arguments beyond
/// those a verb takes are ignored, so that later versions can add some.
pub fn parse_verified(payload: &[u8], expected: &Nonce) -> Result<VerifiedMarker, MarkerError> {
    if payload.len() > MAX_PAYLOAD_LEN {
        return Err(MarkerError::Oversized { len: payload.len() });
    }
    let mut fields = payload.split(|&byte| byte == b';');
    let nonce = fields.next().unwrap_or_default();
    let verb = fields.next();
    if nonce.is_empty() {
        return Err(MarkerError::MissingNonce);
    }
    if !expected.matches(nonce) {
        // A lone field that is not the nonce is a marker without one (`P`); anything else
        // carries a nonce of some other session, or a forged one.
        return Err(if verb.is_none() {
            MarkerError::MissingNonce
        } else {
            MarkerError::NonceMismatch
        });
    }
    let verb = verb.unwrap_or_default();
    let mut args = fields;
    match verb {
        b"P" => Ok(VerifiedMarker::PromptStart),
        b"I" => Ok(VerifiedMarker::InputStart),
        b"H" => {
            let shell = name(args.next(), 'H')?;
            let pid = std::str::from_utf8(args.next().unwrap_or_default())
                .ok()
                .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|digits| digits.parse::<u32>().ok())
                .ok_or(MarkerError::MalformedArgument { verb: 'H' })?;
            let version = name(args.next(), 'H')?;
            let level = match args.next() {
                None | Some(b"full") => IntegrationLevel::Full,
                Some(b"partial") => IntegrationLevel::Partial,
                Some(_) => return Err(MarkerError::MalformedArgument { verb: 'H' }),
            };
            Ok(VerifiedMarker::Hello { shell, pid, version, level })
        }
        b"X" => {
            let text = args.next().unwrap_or_default();
            let truncated = matches!(args.next(), Some(b"t") | Some(b"\xe2\x80\xa6"));
            let command = if text.is_empty() {
                None
            } else {
                Some(strip_controls(&decode(text, 'X', truncated)?, true))
            };
            Ok(VerifiedMarker::OutputStart { command, truncated })
        }
        b"E" => {
            let exit = match args.next().unwrap_or_default() {
                b"" => None,
                code => Some(exit_code(code).ok_or(MarkerError::MalformedArgument { verb: 'E' })?),
            };
            Ok(VerifiedMarker::CommandEnd { exit })
        }
        b"W" => {
            let text = args.next().unwrap_or_default();
            if text.is_empty() {
                return Err(MarkerError::MissingArgument { verb: 'W' });
            }
            let cwd = strip_controls(&decode(text, 'W', false)?, false);
            if cwd.is_empty() {
                return Err(MarkerError::MalformedArgument { verb: 'W' });
            }
            Ok(VerifiedMarker::Cwd(cwd))
        }
        other => Err(MarkerError::UnknownVerb(
            other
                .iter()
                .take(16)
                .map(|&b| if b.is_ascii_graphic() { char::from(b) } else { '?' })
                .collect(),
        )),
    }
}

/// Builds the payload [`parse_verified`] reads back: `<nonce>;<verb>[;args]`. Wrap it as
/// `ESC ] 7711 ; <payload> ESC \` to get the sequence a script emits. For tests and tools:
/// the daemon never emits markers. Text is not cut here, so a very long command line gives
/// a payload beyond [`MAX_PAYLOAD_LEN`], which the parser rejects.
pub fn encode_verified(marker: &VerifiedMarker, nonce: &Nonce) -> String {
    let nonce = nonce.as_hex();
    match marker {
        VerifiedMarker::Hello { shell, pid, version, level } => {
            let level = match level {
                IntegrationLevel::Partial => "partial",
                IntegrationLevel::Full | IntegrationLevel::None => "full",
            };
            format!("{nonce};H;{shell};{pid};{version};{level}")
        }
        VerifiedMarker::PromptStart => format!("{nonce};P"),
        VerifiedMarker::InputStart => format!("{nonce};I"),
        VerifiedMarker::OutputStart { command, truncated } => {
            let flag = if *truncated { ";t" } else { "" };
            match command {
                Some(command) => format!("{nonce};X;{}{flag}", URL_SAFE_NO_PAD.encode(command)),
                None => format!("{nonce};X;{flag}"),
            }
        }
        VerifiedMarker::CommandEnd { exit: Some(code) } => format!("{nonce};E;{code}"),
        VerifiedMarker::CommandEnd { exit: None } => format!("{nonce};E;"),
        VerifiedMarker::Cwd(cwd) => format!("{nonce};W;{}", URL_SAFE_NO_PAD.encode(cwd)),
    }
}

/// A shell name or version: 1 to 32 characters of `[A-Za-z0-9._-]`.
fn name(field: Option<&[u8]>, verb: char) -> Result<String, MarkerError> {
    let field = field.ok_or(MarkerError::MissingArgument { verb })?;
    let valid = !field.is_empty()
        && field.len() <= MAX_NAME_LEN
        && field.iter().all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(MarkerError::MalformedArgument { verb });
    }
    Ok(field.iter().map(|&b| char::from(b)).collect())
}

/// An exit code in decimal. Shells report it as a signed 32-bit number (PowerShell) or as an
/// unsigned one (a Windows status such as 3221225786); both name the same 32 bits.
fn exit_code(field: &[u8]) -> Option<i32> {
    let text = std::str::from_utf8(field).ok()?;
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || digits.len() > 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = text.parse::<i64>().ok()?;
    i32::try_from(value).ok().or_else(|| u32::try_from(value).ok().map(|bits| bits as i32))
}

/// Decodes a base64url text argument to UTF-8. A script that cuts a command line may cut
/// inside a character: with `truncated`, an incomplete character at the very end is dropped.
fn decode(field: &[u8], verb: char, truncated: bool) -> Result<String, MarkerError> {
    let bytes = URL_SAFE_NO_PAD.decode(field).map_err(|_| MarkerError::InvalidBase64 { verb })?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            let utf8 = error.utf8_error();
            if !truncated || utf8.error_len().is_some() {
                return Err(MarkerError::InvalidUtf8 { verb });
            }
            let valid = utf8.valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            // The prefix up to `valid_up_to` is valid UTF-8 by definition.
            String::from_utf8(bytes).map_err(|_| MarkerError::InvalidUtf8 { verb })
        }
    }
}

/// Removes control characters (C0, DEL, C1) before the text is used (spec §5.4 rule 5).
/// With `keep_layout`, line feeds and tabs stay: a command line may span lines, and without
/// them `a<LF>b` would read `ab`. A carriage return is always removed, so CR LF becomes LF.
fn strip_controls(text: &str, keep_layout: bool) -> String {
    text.chars().filter(|&c| !c.is_control() || (keep_layout && matches!(c, '\n' | '\t'))).collect()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    fn nonce() -> Nonce {
        Nonce::from_hex(HEX).expect("valid")
    }

    fn parse(tail: &str) -> Result<VerifiedMarker, MarkerError> {
        parse_verified(format!("{HEX};{tail}").as_bytes(), &nonce())
    }

    fn b64(text: impl AsRef<[u8]>) -> String {
        URL_SAFE_NO_PAD.encode(text)
    }

    fn output(command: &str) -> VerifiedMarker {
        VerifiedMarker::OutputStart { command: Some(command.to_owned()), truncated: false }
    }

    #[test]
    fn every_verb() {
        assert_eq!(
            parse("H;pwsh;1234;1;full"),
            Ok(VerifiedMarker::Hello {
                shell: "pwsh".into(),
                pid: 1234,
                version: "1".into(),
                level: IntegrationLevel::Full,
            })
        );
        assert_eq!(
            parse("H;bash;7;1.2-rc_1;partial"),
            Ok(VerifiedMarker::Hello {
                shell: "bash".into(),
                pid: 7,
                version: "1.2-rc_1".into(),
                level: IntegrationLevel::Partial,
            })
        );
        // The three-argument hello of ADR-008 means full integration.
        assert_eq!(
            parse("H;zsh;4294967295;1"),
            Ok(VerifiedMarker::Hello {
                shell: "zsh".into(),
                pid: u32::MAX,
                version: "1".into(),
                level: IntegrationLevel::Full,
            })
        );
        assert_eq!(parse("P"), Ok(VerifiedMarker::PromptStart));
        assert_eq!(parse("I"), Ok(VerifiedMarker::InputStart));
        assert_eq!(parse(&format!("X;{}", b64("echo hi"))), Ok(output("echo hi")));
        assert_eq!(
            parse(&format!("X;{};t", b64("echo hi"))),
            Ok(VerifiedMarker::OutputStart { command: Some("echo hi".into()), truncated: true })
        );
        assert_eq!(
            parse(&format!("X;{};\u{2026}", b64("echo hi"))),
            Ok(VerifiedMarker::OutputStart { command: Some("echo hi".into()), truncated: true })
        );
        assert_eq!(parse("E;0"), Ok(VerifiedMarker::CommandEnd { exit: Some(0) }));
        assert_eq!(parse("E;130"), Ok(VerifiedMarker::CommandEnd { exit: Some(130) }));
        assert_eq!(parse("E;-1"), Ok(VerifiedMarker::CommandEnd { exit: Some(-1) }));
        assert_eq!(parse("E;"), Ok(VerifiedMarker::CommandEnd { exit: None }));
        assert_eq!(parse("E"), Ok(VerifiedMarker::CommandEnd { exit: None }));
        assert_eq!(
            parse(&format!("W;{}", b64(r"C:\Users\é"))),
            Ok(VerifiedMarker::Cwd(r"C:\Users\é".into()))
        );
        assert_eq!(
            parse(&format!("W;{}", b64("/c/Users/日本"))),
            Ok(VerifiedMarker::Cwd("/c/Users/日本".into()))
        );
    }

    /// Spec §5.4 rule 6: a command line that was not sent is not claimed.
    #[test]
    fn output_start_without_a_command_line_claims_none() {
        let unknown = VerifiedMarker::OutputStart { command: None, truncated: false };
        assert_eq!(parse("X"), Ok(unknown.clone()));
        assert_eq!(parse("X;"), Ok(unknown));
    }

    #[test]
    fn arguments_beyond_those_a_verb_takes_are_ignored() {
        assert_eq!(parse("P;future"), Ok(VerifiedMarker::PromptStart));
        assert_eq!(parse("E;3;future;more"), Ok(VerifiedMarker::CommandEnd { exit: Some(3) }));
        assert_eq!(
            parse(&format!("X;{};t;future", b64("ls"))),
            Ok(VerifiedMarker::OutputStart { command: Some("ls".into()), truncated: true })
        );
        assert_eq!(
            parse(&format!("X;{};future", b64("ls"))),
            Ok(VerifiedMarker::OutputStart { command: Some("ls".into()), truncated: false })
        );
    }

    #[test]
    fn exit_codes_cover_32_bits_signed_or_unsigned() {
        assert_eq!(parse("E;2147483647"), Ok(VerifiedMarker::CommandEnd { exit: Some(i32::MAX) }));
        assert_eq!(parse("E;-2147483648"), Ok(VerifiedMarker::CommandEnd { exit: Some(i32::MIN) }));
        // STATUS_CONTROL_C_EXIT, as an unsigned and as a signed number.
        let ctrl_c = Ok(VerifiedMarker::CommandEnd { exit: Some(-1_073_741_510) });
        assert_eq!(parse("E;3221225786"), ctrl_c);
        assert_eq!(parse("E;-1073741510"), ctrl_c);
        assert_eq!(parse("E;4294967295"), Ok(VerifiedMarker::CommandEnd { exit: Some(-1) }));
        for bad in
            ["4294967296", "-2147483649", "1x", "+1", "0x10", " 1", "-", "99999999999", "1.0"]
        {
            assert_eq!(
                parse(&format!("E;{bad}")),
                Err(MarkerError::MalformedArgument { verb: 'E' }),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn wrong_nonce_is_a_mismatch_whatever_follows() {
        let nonce = nonce();
        for tail in ["P", "E;0", "H;bash;1;1", "X;!!!", "nonsense", ""] {
            assert_eq!(
                parse_verified(format!("{OTHER};{tail}").as_bytes(), &nonce),
                Err(MarkerError::NonceMismatch),
                "{tail:?}"
            );
        }
        // One digit off, a prefix, an extension, and another case are all wrong.
        for candidate in [
            "0123456789abcdef0123456789abcdee",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789ABCDEF",
        ] {
            assert_eq!(
                parse_verified(format!("{candidate};P").as_bytes(), &nonce),
                Err(MarkerError::NonceMismatch),
                "{candidate}"
            );
        }
    }

    #[test]
    fn missing_nonce() {
        let nonce = nonce();
        for payload in ["", ";", ";P", ";E;0", "P", "E", "X"] {
            assert_eq!(
                parse_verified(payload.as_bytes(), &nonce),
                Err(MarkerError::MissingNonce),
                "{payload:?}"
            );
        }
        // A verb followed by arguments but no nonce: the verb sits where the nonce belongs.
        assert_eq!(parse_verified(b"E;0", &nonce), Err(MarkerError::NonceMismatch));
    }

    #[test]
    fn unknown_verbs_are_an_error_variant_the_caller_ignores() {
        assert_eq!(parse("Z"), Err(MarkerError::UnknownVerb("Z".into())));
        assert_eq!(parse("Q;1;2"), Err(MarkerError::UnknownVerb("Q".into())));
        assert_eq!(parse("p"), Err(MarkerError::UnknownVerb("p".into())));
        assert_eq!(parse("PP"), Err(MarkerError::UnknownVerb("PP".into())));
        assert_eq!(parse(""), Err(MarkerError::UnknownVerb(String::new())));
        // The nonce alone, without even a separator.
        assert_eq!(
            parse_verified(HEX.as_bytes(), &nonce()),
            Err(MarkerError::UnknownVerb(String::new()))
        );
        // The verb is shortened and made printable before it is reported.
        assert_eq!(
            parse("\u{1b}[31mABCDEFGHIJKLMNOPQRSTUVWXYZ"),
            Err(MarkerError::UnknownVerb("?[31mABCDEFGHIJK".into()))
        );
    }

    #[test]
    fn malformed_base64() {
        for bad in ["!!!!", "ZWNobw==", "ZWNo bw", "ZWNobyBoaQ+/", "Z", "ZW=", "é"] {
            assert_eq!(
                parse(&format!("X;{bad}")),
                Err(MarkerError::InvalidBase64 { verb: 'X' }),
                "{bad:?}"
            );
            assert_eq!(
                parse(&format!("W;{bad}")),
                Err(MarkerError::InvalidBase64 { verb: 'W' }),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn text_must_be_utf8() {
        assert_eq!(
            parse(&format!("X;{}", b64(b"echo \xff"))),
            Err(MarkerError::InvalidUtf8 { verb: 'X' })
        );
        assert_eq!(
            parse(&format!("W;{}", b64(b"/tmp/\xc3"))),
            Err(MarkerError::InvalidUtf8 { verb: 'W' })
        );
        // A cut inside a character is fine when the script says it cut…
        assert_eq!(
            parse(&format!("X;{};t", b64(b"echo \xe6\x97"))),
            Ok(VerifiedMarker::OutputStart { command: Some("echo ".into()), truncated: true })
        );
        // …but not without the flag, and never for bytes that are wrong in the middle.
        assert_eq!(
            parse(&format!("X;{}", b64(b"echo \xe6\x97"))),
            Err(MarkerError::InvalidUtf8 { verb: 'X' })
        );
        assert_eq!(
            parse(&format!("X;{};t", b64(b"echo \xff tail"))),
            Err(MarkerError::InvalidUtf8 { verb: 'X' })
        );
    }

    #[test]
    fn oversized_payloads_are_rejected_before_anything_else() {
        let nonce = nonce();
        let filler = "A".repeat(MAX_PAYLOAD_LEN);
        let payload = format!("{HEX};X;{filler}");
        assert_eq!(
            parse_verified(payload.as_bytes(), &nonce),
            Err(MarkerError::Oversized { len: payload.len() })
        );
        // Also with a wrong nonce: the size check tells nothing about the nonce.
        let payload = format!("{OTHER};X;{filler}");
        assert_eq!(
            parse_verified(payload.as_bytes(), &nonce),
            Err(MarkerError::Oversized { len: payload.len() })
        );
        // Exactly at the limit is accepted.
        let text = "a".repeat(3000);
        let head = format!("{HEX};X;{}", b64(&text));
        assert!(head.len() < MAX_PAYLOAD_LEN);
        let padded = format!("{head};{}", "x".repeat(MAX_PAYLOAD_LEN - head.len() - 1));
        assert_eq!(padded.len(), MAX_PAYLOAD_LEN);
        assert_eq!(parse_verified(padded.as_bytes(), &nonce), Ok(output(&text)));
        let over = format!("{padded}x");
        assert_eq!(
            parse_verified(over.as_bytes(), &nonce),
            Err(MarkerError::Oversized { len: MAX_PAYLOAD_LEN + 1 })
        );
    }

    /// Spec §5.4 rule 5: control characters are stripped before the text is used.
    #[test]
    fn control_characters_are_stripped() {
        let hostile = "echo \u{1b}]0;title\u{07}\u{1b}[2Jhi\u{0}\u{7f}\u{9b}31m\u{85}";
        assert_eq!(parse(&format!("X;{}", b64(hostile))), Ok(output("echo ]0;title[2Jhi31m")));
        // A command line may span lines: line feeds and tabs are layout, not control.
        assert_eq!(
            parse(&format!("X;{}", b64("for i in 1 2; do\r\n\techo $i\ndone\r"))),
            Ok(output("for i in 1 2; do\n\techo $i\ndone"))
        );
        // A directory keeps none of them.
        assert_eq!(
            parse(&format!("W;{}", b64("/tmp/a\nb\tc\u{1b}[0m"))),
            Ok(VerifiedMarker::Cwd("/tmp/abc[0m".into()))
        );
        assert_eq!(
            parse(&format!("W;{}", b64("\n\u{1b}"))),
            Err(MarkerError::MalformedArgument { verb: 'W' })
        );
    }

    #[test]
    fn hello_arguments_are_checked() {
        for bad in [
            "H",
            "H;",
            "H;bash",
            "H;bash;",
            "H;bash;12",
            "H;bash;12;",
            "H;bash;x;1",
            "H;bash;-1;1",
            "H;bash;+1;1",
            "H;bash;4294967296;1",
            "H;ba sh;1;1",
            "H;bash;1;1;",
            "H;bash;1;1;none",
            "H;bash;1;1;FULL",
            "H;aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa;1;1",
            "H;bash;1;\u{1b}[31m",
        ] {
            assert!(
                matches!(
                    parse(bad),
                    Err(MarkerError::MalformedArgument { verb: 'H' }
                        | MarkerError::MissingArgument { verb: 'H' })
                ),
                "{bad:?} gave {:?}",
                parse(bad)
            );
        }
    }

    #[test]
    fn cwd_needs_an_argument() {
        assert_eq!(parse("W"), Err(MarkerError::MissingArgument { verb: 'W' }));
        assert_eq!(parse("W;"), Err(MarkerError::MissingArgument { verb: 'W' }));
    }

    #[test]
    fn errors_never_show_payload_text_for_a_wrong_nonce() {
        let secret = b64("rm -rf /");
        let error = parse_verified(format!("{OTHER};X;{secret}").as_bytes(), &nonce())
            .expect_err("wrong nonce");
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains(&secret) && !shown.contains(OTHER), "{shown}");
    }

    fn arb_marker() -> impl Strategy<Value = VerifiedMarker> {
        let name = "[A-Za-z0-9._-]{1,32}";
        prop_oneof![
            (name, any::<u32>(), name, any::<bool>()).prop_map(|(shell, pid, version, full)| {
                VerifiedMarker::Hello {
                    shell,
                    pid,
                    version,
                    level: if full { IntegrationLevel::Full } else { IntegrationLevel::Partial },
                }
            }),
            Just(VerifiedMarker::PromptStart),
            Just(VerifiedMarker::InputStart),
            (proptest::option::of(".{1,200}"), any::<bool>()).prop_map(|(command, truncated)| {
                VerifiedMarker::OutputStart { command, truncated }
            }),
            proptest::option::of(any::<i32>()).prop_map(|exit| VerifiedMarker::CommandEnd { exit }),
            ".{1,200}".prop_map(VerifiedMarker::Cwd),
        ]
    }

    /// What the parser returns for an encoded marker: the same marker with control characters
    /// removed from its text.
    fn cleaned(marker: VerifiedMarker) -> Option<VerifiedMarker> {
        Some(match marker {
            VerifiedMarker::OutputStart { command, truncated } => VerifiedMarker::OutputStart {
                command: command.map(|text| strip_controls(&text, true)),
                truncated,
            },
            VerifiedMarker::Cwd(cwd) => {
                let cwd = strip_controls(&cwd, false);
                if cwd.is_empty() {
                    return None;
                }
                VerifiedMarker::Cwd(cwd)
            }
            other => other,
        })
    }

    fn has_no_control(text: &str, keep_layout: bool) -> bool {
        text.chars().all(|c| !c.is_control() || (keep_layout && matches!(c, '\n' | '\t')))
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic_and_never_verify(payload in proptest::collection::vec(any::<u8>(), 0..5000)) {
            let nonce = nonce();
            let result = parse_verified(&payload, &nonce);
            let authentic = payload.starts_with(HEX.as_bytes())
                && matches!(payload.get(HEX.len()), None | Some(b';'));
            if !authentic {
                prop_assert!(
                    matches!(
                        result,
                        Err(MarkerError::NonceMismatch
                            | MarkerError::MissingNonce
                            | MarkerError::Oversized { .. })
                    ),
                    "{result:?}"
                );
            }
        }

        #[test]
        fn no_marker_without_the_right_nonce(
            wrong in "[0-9a-f]{0,40}",
            tail in proptest::collection::vec(any::<u8>(), 0..300),
            verb in prop_oneof![Just("P"), Just("I"), Just("E;0"), Just("X;bHM"), Just("W;L3RtcA"), Just("H;bash;1;1;full")],
        ) {
            prop_assume!(wrong != HEX);
            let nonce = nonce();
            let mut payload = format!("{wrong};{verb}").into_bytes();
            payload.extend_from_slice(&tail);
            let result = parse_verified(&payload, &nonce);
            prop_assert!(
                matches!(result, Err(MarkerError::NonceMismatch | MarkerError::MissingNonce)),
                "{result:?}"
            );
        }

        #[test]
        fn right_nonce_with_arbitrary_tail_never_panics_and_yields_clean_text(
            tail in proptest::collection::vec(any::<u8>(), 0..600),
        ) {
            let nonce = nonce();
            let mut payload = format!("{HEX};").into_bytes();
            payload.extend_from_slice(&tail);
            match parse_verified(&payload, &nonce) {
                Ok(VerifiedMarker::OutputStart { command: Some(command), .. }) => {
                    prop_assert!(has_no_control(&command, true));
                }
                Ok(VerifiedMarker::Cwd(cwd)) => {
                    prop_assert!(!cwd.is_empty() && has_no_control(&cwd, false));
                }
                Ok(VerifiedMarker::Hello { shell, version, .. }) => {
                    prop_assert!(has_no_control(&shell, false) && has_no_control(&version, false));
                }
                Ok(_) | Err(_) => {}
            }
        }

        #[test]
        fn encoded_text_with_arbitrary_characters_comes_back_clean(
            text in proptest::collection::vec(any::<char>(), 1..300),
            truncated in any::<bool>(),
        ) {
            let text: String = text.into_iter().collect();
            let nonce = nonce();
            let marker = VerifiedMarker::OutputStart { command: Some(text.clone()), truncated };
            let parsed = parse_verified(encode_verified(&marker, &nonce).as_bytes(), &nonce);
            prop_assert_eq!(
                parsed,
                Ok(VerifiedMarker::OutputStart {
                    command: Some(strip_controls(&text, true)),
                    truncated,
                })
            );
        }

        #[test]
        fn encode_then_parse_round_trips(marker in arb_marker()) {
            let nonce = nonce();
            let payload = encode_verified(&marker, &nonce);
            let parsed = parse_verified(payload.as_bytes(), &nonce);
            match cleaned(marker) {
                Some(expected) => prop_assert_eq!(parsed, Ok(expected)),
                None => prop_assert_eq!(parsed, Err(MarkerError::MalformedArgument { verb: 'W' })),
            }
        }
    }
}
