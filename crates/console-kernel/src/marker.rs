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
            ["E", id, run, exit, ..] => Ok(Marker::End {
                run_id: run_id(id)?,
                token: token(run)?,
                exit: if exit.is_empty() {
                    None
                } else {
                    Some(exit.parse().map_err(|_| MessageError::BadField)?)
                },
            }),
            [] | [_, ..] => Err(MessageError::Unknown),
        }
    }

    /// The token the marker carries.
    pub fn token(&self) -> &Token {
        match self {
            Marker::Hello { token }
            | Marker::Start { token, .. }
            | Marker::Output { token, .. }
            | Marker::End { token, .. } => token,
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
            assert!(parsed.token().matches(&token));
            assert_eq!(parsed.encode(), marker.encode());
        }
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
