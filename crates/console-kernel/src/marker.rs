//! In-band boundary markers (spec §4.3 "In-band markers", §4.4 item 3, §4.5, §5.2).
//!
//! A marker is a Console-private OSC written by the integration into the shell's terminal
//! output, ST-terminated: `ESC ] 7711 ; PAYLOAD ESC \`. The payload is printable ASCII only
//! and short (about 100 bytes), and the scripts write each marker with one write of its own
//! after everything before it has been written: the form that Spike E part 1 found intact and
//! in place through the pinned ConPTY in every case, and the only one the in-box fallback can
//! place at all (`docs/progress/spikes/E1.md`). A scanner accepts the BEL terminator as well.
//!
//! | Marker | Payload | Written |
//! |---|---|---|
//! | hello | `H;TOKEN` | once, when the kernel loop starts; everything before it is start-up output (§4.4 item 7). `TOKEN` is the one `init` carried |
//! | start | `S;RUN_ID;TOKEN;DISCARDED` | right before the run's text executes; `DISCARDED` is the number of type-ahead bytes thrown away just before it (§4.4 item 4) |
//! | output | `O;RUN_ID;TOKEN` | optional, between start and end: the run's own output starts here. What lies between the start marker and this one is the shell's display of the accepted command line, which zsh's line editor always draws (K.md); a host shows it as the command, not as output. A run without it has its output start at the start marker |
//! | end | `E;RUN_ID;TOKEN;EXIT` | right after the run's execution; `EXIT` is the exit status as the shell reports it, empty when it cannot |
//!
//! A marker is a boundary only if its token is the one the host issued for it (single use);
//! any other OSC 7711 is not a boundary, and the scanner strips it (spec §4.3, §4.9). Markers
//! are presentation-only: none can trigger anything (§4.9).
//!
//! **Prompt level** (spec §4.2, ADR-102: cmd.exe, Git Bash, a PowerShell whose kernel did not
//! start) has no channel and no per-run token: the shell's own prompt writes these markers, and
//! every boundary they make is unverified (§4.9). Where the shell can keep a value from the
//! programs it starts (a shell variable that is not exported: bash, PowerShell), its prompt
//! markers carry a per-session `NONCE` (32 lower-case hex digits) that the integration makes at
//! start and the host learns from the first prompt; markers without it are no boundaries. cmd
//! can keep nothing from its programs (`PROMPT` is in the environment), so its markers carry
//! none.
//!
//! | Marker | Payload | Written |
//! |---|---|---|
//! | prompt | `A;EXIT;DISCARDED;NONCE` | first thing of every prompt: the command before it ended with `EXIT` (empty when the shell cannot say, cmd), and the prompt discarded `DISCARDED` bytes of type-ahead (empty or absent: none) |
//! | input | `B;NONCE` | last thing of every prompt: what the terminal shows after it is the shell's echo of typed text |
//! | execute | `C;NONCE` | optional: the shell accepted the typed line and executes it from here (bash's `PS0`); before it is the shell's echo of the line |
//!
//! `NONCE` (with its `;`) is absent for cmd.
//!
//! The production scanner, which finds markers at their exact byte position in the
//! pseudoterminal stream, belongs to `console-terminal` (§5.2); this module fixes the format.

use std::str::FromStr;

use console_domain::ids::RunId;

use crate::error::MessageError;
use crate::token::Token;

/// The Console-private OSC number.
pub const OSC_NUMBER: u32 = 7711;

/// What every marker starts with: `ESC ] 7711 ;`.
pub const INTRODUCER: &[u8] = b"\x1b]7711;";

/// The terminator the integration writes: ST (`ESC \`).
pub const TERMINATOR: &[u8] = b"\x1b\\";

/// The longest payload a scanner accepts (spec §12.2: marker payloads 4 KiB).
pub const MAX_PAYLOAD: usize = 4096;

/// One in-band marker.
#[derive(Debug, Clone)]
pub enum Marker {
    /// The kernel loop has started; what came before is start-up output.
    Hello {
        /// The token of `init`.
        token: Token,
    },
    /// The run's execution starts here.
    Start {
        /// The run's id.
        run_id: RunId,
        /// The run's token.
        token: Token,
        /// Bytes of type-ahead discarded just before (§4.4 item 4).
        discarded: u64,
    },
    /// Optional: the run's own output starts here; before it (after the start marker) is the
    /// shell's display of the accepted command line.
    Output {
        /// The run's id.
        run_id: RunId,
        /// The run's token.
        token: Token,
    },
    /// The run's execution ended here.
    End {
        /// The run's id.
        run_id: RunId,
        /// The run's token.
        token: Token,
        /// Exit status as the shell reports it, if it can.
        exit: Option<i32>,
    },
    /// Prompt level: the shell starts drawing its prompt.
    Prompt {
        /// The exit status of the command before the prompt, if the shell reports one.
        exit: Option<i32>,
        /// Bytes of type-ahead the prompt discarded.
        discarded: u64,
        /// The session's nonce, from a shell that keeps one.
        nonce: Option<Token>,
    },
    /// Prompt level: the prompt is drawn; typed text follows.
    Input {
        /// The session's nonce, from a shell that keeps one.
        nonce: Option<Token>,
    },
    /// Prompt level, optional: the typed line executes from here.
    Execute {
        /// The session's nonce, from a shell that keeps one.
        nonce: Option<Token>,
    },
}

/// `;NONCE`, or nothing without one.
fn nonce_field(nonce: Option<&Token>) -> String {
    nonce.map(|nonce| format!(";{}", nonce.to_hex())).unwrap_or_default()
}

/// An optional integer field: empty is `None`.
fn optional<T: FromStr>(field: &str) -> Result<Option<T>, MessageError> {
    if field.is_empty() {
        Ok(None)
    } else {
        field.parse().map(Some).map_err(|_| MessageError::BadField)
    }
}

impl Marker {
    /// The marker as the integration writes it, introducer and terminator included.
    pub fn encode(&self) -> Vec<u8> {
        let payload = match self {
            Marker::Hello { token } => format!("H;{}", token.to_hex()),
            Marker::Start { run_id, token, discarded } => {
                format!("S;{run_id};{};{discarded}", token.to_hex())
            }
            Marker::Output { run_id, token } => format!("O;{run_id};{}", token.to_hex()),
            Marker::End { run_id, token, exit } => {
                let exit = exit.map(|code| code.to_string()).unwrap_or_default();
                format!("E;{run_id};{};{exit}", token.to_hex())
            }
            Marker::Prompt { exit, discarded, nonce } => {
                let exit = exit.map(|code| code.to_string()).unwrap_or_default();
                format!("A;{exit};{discarded}{}", nonce_field(nonce.as_ref()))
            }
            Marker::Input { nonce } => format!("B{}", nonce_field(nonce.as_ref())),
            Marker::Execute { nonce } => format!("C{}", nonce_field(nonce.as_ref())),
        };
        [INTRODUCER, payload.as_bytes(), TERMINATOR].concat()
    }

    /// Parses the payload of an OSC 7711 (the bytes between `ESC ] 7711 ;` and the
    /// terminator). An error means the sequence is not a marker of this format: not a
    /// boundary, to be stripped.
    pub fn parse_payload(payload: &[u8]) -> Result<Marker, MessageError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(MessageError::TooLong);
        }
        if !payload.iter().all(|byte| (0x20..=0x7e).contains(byte)) {
            return Err(MessageError::BadField);
        }
        // Printable ASCII, so this cannot fail.
        let text = std::str::from_utf8(payload).map_err(|_| MessageError::BadField)?;
        let fields: Vec<&str> = text.split(';').collect();
        let token = |field: &str| Token::from_hex(field).ok_or(MessageError::BadField);
        let nonce = |field: &str| if field.is_empty() { Ok(None) } else { token(field).map(Some) };
        let run_id = |field: &str| {
            if field.len() != 36 {
                return Err(MessageError::BadField);
            }
            RunId::from_str(field).map_err(|_| MessageError::BadField)
        };
        match fields.as_slice() {
            ["H", hello] => Ok(Marker::Hello { token: token(hello)? }),
            ["S", id, run, discarded, ..] => Ok(Marker::Start {
                run_id: run_id(id)?,
                token: token(run)?,
                discarded: discarded.parse().map_err(|_| MessageError::BadField)?,
            }),
            ["O", id, run, ..] => Ok(Marker::Output { run_id: run_id(id)?, token: token(run)? }),
            ["E", id, run, exit, ..] => {
                Ok(Marker::End { run_id: run_id(id)?, token: token(run)?, exit: optional(exit)? })
            }
            ["A", rest @ ..] => {
                let field = |at: usize| rest.get(at).copied().unwrap_or("");
                Ok(Marker::Prompt {
                    exit: optional(field(0))?,
                    discarded: optional(field(1))?.unwrap_or(0),
                    nonce: nonce(field(2))?,
                })
            }
            ["B", rest @ ..] => {
                Ok(Marker::Input { nonce: nonce(rest.first().copied().unwrap_or(""))? })
            }
            ["C", rest @ ..] => {
                Ok(Marker::Execute { nonce: nonce(rest.first().copied().unwrap_or(""))? })
            }
            [] | [_, ..] => Err(MessageError::Unknown),
        }
    }

    /// The token the marker carries; `None` for a Prompt-level marker, which has none.
    pub fn token(&self) -> Option<&Token> {
        match self {
            Marker::Hello { token }
            | Marker::Start { token, .. }
            | Marker::Output { token, .. }
            | Marker::End { token, .. } => Some(token),
            Marker::Prompt { .. } | Marker::Input { .. } | Marker::Execute { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_id() -> RunId {
        RunId::from_str("01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f").expect("run id")
    }

    fn payload(marker: &Marker) -> Vec<u8> {
        let bytes = marker.encode();
        assert!(bytes.starts_with(INTRODUCER) && bytes.ends_with(TERMINATOR));
        bytes[INTRODUCER.len()..bytes.len() - TERMINATOR.len()].to_vec()
    }

    #[test]
    fn markers_are_short_printable_ascii_and_round_trip() {
        let token = Token::generate().expect("random");
        for marker in [
            Marker::Hello { token: token.clone() },
            Marker::Start { run_id: run_id(), token: token.clone(), discarded: 12 },
            Marker::Output { run_id: run_id(), token: token.clone() },
            Marker::End { run_id: run_id(), token: token.clone(), exit: Some(-1_073_741_510) },
            Marker::End { run_id: run_id(), token: token.clone(), exit: None },
        ] {
            let bytes = payload(&marker);
            assert!(bytes.len() <= 128, "{} bytes", bytes.len());
            assert!(bytes.iter().all(|b| (0x20..=0x7e).contains(b)));
            let parsed = Marker::parse_payload(&bytes).expect("parses");
            assert!(parsed.token().expect("a token").matches(&token));
            assert_eq!(parsed.encode(), marker.encode());
        }
    }

    /// Prompt-level markers have no per-run token (spec §4.9: unverified); what the shells write
    /// parses: cmd's prompt, which cannot say the exit status, count type-ahead, or keep a nonce,
    /// and bash's and PowerShell's with the session's nonce.
    #[test]
    fn prompt_level_markers_have_no_token() {
        let hex = "0123456789abcdef0123456789abcdef";
        let nonce = || Token::from_hex(hex);
        for (payload, expected) in [
            ("A;0;0".to_owned(), Marker::Prompt { exit: Some(0), discarded: 0, nonce: None }),
            (
                format!("A;130;7;{hex}"),
                Marker::Prompt { exit: Some(130), discarded: 7, nonce: nonce() },
            ),
            ("A;;".to_owned(), Marker::Prompt { exit: None, discarded: 0, nonce: None }),
            (
                "A;-1073741510".to_owned(),
                Marker::Prompt { exit: Some(-1_073_741_510), discarded: 0, nonce: None },
            ),
            ("A".to_owned(), Marker::Prompt { exit: None, discarded: 0, nonce: None }),
            ("B".to_owned(), Marker::Input { nonce: None }),
            (format!("B;{hex}"), Marker::Input { nonce: nonce() }),
            ("C".to_owned(), Marker::Execute { nonce: None }),
            (format!("C;{hex}"), Marker::Execute { nonce: nonce() }),
        ] {
            let parsed = Marker::parse_payload(payload.as_bytes()).expect(&payload);
            assert!(parsed.token().is_none(), "{payload}");
            assert_eq!(parsed.encode(), expected.encode(), "{payload}");
        }
        for bad in ["A;x", "A;0;-1", "A;0;x", "A;0;0;short", "B;short", "C;XYZ"] {
            assert!(Marker::parse_payload(bad.as_bytes()).is_err(), "{bad:?}");
        }
        // The Full kernel's own prompt text when no boundary is due is no marker of either level.        assert!(Marker::parse_payload(b"I").is_err());
    }

    #[test]
    fn the_wire_form_is_fixed() {
        let token = Token::from_hex("0123456789abcdef0123456789abcdef").expect("token");
        let end = Marker::End { run_id: run_id(), token, exit: Some(2) };
        assert_eq!(
            end.encode(),
            b"\x1b]7711;E;01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f;0123456789abcdef0123456789abcdef;2\x1b\\"
        );
    }

    #[test]
    fn anything_else_is_not_a_marker() {
        let id = "01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f";
        let token = "0123456789abcdef0123456789abcdef";
        for bad in [
            String::new(),
            "H".into(),
            format!("H;{}", token.to_uppercase()),
            format!("S;{id};{token}"),
            format!("S;{id};{token};x"),
            format!("O;{id}"),
            format!("O;{id};short"),
            format!("E;{id};short;0"),
            format!("E;{};{token};0", &id[..35]),
            format!("X;{id};{token};0"),
            format!("E;{id};{token};0\u{e9}"),
            format!("E;{id};{token};{}", "1".repeat(MAX_PAYLOAD)),
        ] {
            assert!(Marker::parse_payload(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }
}
