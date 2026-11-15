//! The kernel channel messages (spec §4.3), version `k0`.
//!
//! One message per line, ended by LF. The first word names the message; the fields follow,
//! separated by one space. Text fields are encoded as [`crate::codec`] describes. A receiver
//! ignores fields after the ones it knows (later minor versions only append fields) and
//! ignores messages it does not know.
//!
//! | Direction | Line | Spec §4.3 |
//! |---|---|---|
//! | host → shell | `init TOKEN` | — (see [`HostMessage::Init`]) |
//! | host → shell | `rebind FROM TO` | — (see [`HostMessage::Rebind`]; Windows) |
//! | host → shell | `run RUN_ID TOKEN =TEXT` | `Run { run_id, token, text }` |
//! | host → shell | `complete REQ =BEFORE =AFTER` | `Complete { req, text, cursor }` |
//! | host → shell | `is-complete REQ =TEXT` | `IsComplete { req, text }` |
//! | host → shell | `add-history =TEXT` | `AddHistory { text }` |
//! | host → shell | `render-prompt REQ` | `RenderPrompt { req }` |
//! | shell → host | `hello k0 SHELL =VERSION LEVEL CAPS PID` | `Hello { shell, version, level, capabilities }` |
//! | shell → host | `rebound` | — (on the new channel; see [`ShellMessage::Rebound`]) |
//! | shell → host | `ready =CWD` | `Ready { cwd, env_delta }` |
//! | shell → host | `finished RUN_ID EXIT =CWD` | `Finished { run_id, exit, cwd, env_delta }` |
//! | shell → host | `completions REQ =REPLACED =ITEM…` | `Completions` |
//! | shell → host | `completeness REQ STATE` | `Completeness` |
//! | shell → host | `prompt REQ =TEXT` | `Prompt` |
//!
//! `RUN_ID` is the run's UUID in hyphenated form, `TOKEN` 32 lower-case hex digits, `REQ` a
//! decimal request number chosen by the host, `EXIT` a decimal exit status or `-` when the
//! shell cannot report one, `CAPS` a comma-separated list of the optional requests the kernel
//! answers (`complete`, `is-complete`, `add-history`, `render-prompt`) or `-`, `PID` the
//! shell's own process id, `FROM` and `TO` the names of pipe ends (decimal handle numbers).
//!
//! **Rebind (Windows).** The handles a shell inherited stay inheritable in it, and PowerShell
//! (.NET) starts every program with handle inheritance, so every program the shell or its
//! profile starts would hold the channel. So right after `hello` the host creates a second pair
//! of pipes, gives the shell its ends of them **not inheritable** (`console_pty::Pty::hand_over`,
//! into the process `PID` names, which must be in the session), and sends `rebind` on the first
//! channel. The kernel opens the new ends, answers `rebound` on the new channel, and closes the
//! inherited handles. The host sends nothing else until `rebound`, then closes its ends of the
//! first pipes: whatever still holds an inherited handle holds a dead pipe. POSIX kernels never
//! get `rebind`: they close their channel descriptors for every program they start.

use uuid::Uuid;

use crate::codec::{decode_text_field, text_field};
use crate::error::MessageError;
use crate::token::Token;

/// The longest line either side accepts, LF excluded: 1 MiB *(tunable)*. A longer command text
/// cannot be submitted over the channel.
pub const MAX_LINE: usize = 1024 * 1024;

/// The protocol word in `hello`.
pub const PROTOCOL: &str = "k0";

/// A message from the session host to the integration inside the shell.
#[derive(Debug, Clone)]
pub enum HostMessage {
    /// The first message, written as soon as the shell has been started: the single-use token
    /// that the integration puts into the in-band hello marker. With it the host finds the end
    /// of the start-up output at its exact byte position (spec §4.4 item 7), which the `Hello`
    /// message on the channel alone cannot give: the channel and the terminal are two streams.
    Init {
        /// Token of the hello marker.
        token: Token,
    },
    /// Windows: move to a new pair of pipes whose ends the host has just placed into the shell
    /// process as non-inheritable handles (see the module documentation).
    Rebind {
        /// Name of the new read end of the pipe the host writes into.
        from_host: String,
        /// Name of the new write end of the pipe the host reads from.
        to_host: String,
    },
    /// Execute `text` as the user typed it (spec §4.4).
    Run {
        /// The run's id.
        run_id: Uuid,
        /// Single-use token of this run's start and end markers.
        token: Token,
        /// The command text, exactly as submitted.
        text: String,
    },
    /// Ask for completions at the cursor (spec §4.8). The cursor is given as the text before
    /// and after it, so that each shell can count positions in its own units.
    Complete {
        /// Request number.
        req: u64,
        /// Text before the cursor.
        before: String,
        /// Text after the cursor.
        after: String,
    },
    /// Ask whether `text` is a complete command (spec §4.3, P1).
    IsComplete {
        /// Request number.
        req: u64,
        /// The text.
        text: String,
    },
    /// Add `text` to the shell's own history without running it (spec §4.8).
    AddHistory {
        /// The text.
        text: String,
    },
    /// Evaluate the user's own prompt (spec §3.3, P1).
    RenderPrompt {
        /// Request number.
        req: u64,
    },
}

/// The level the integration reached, as `hello` reports it (spec §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// The kernel loop is installed.
    Full,
    /// Only prompt boundaries.
    Prompt,
}

/// The answer to `is-complete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completeness {
    /// The text parses as a complete command.
    Complete,
    /// The text is a prefix of a command (an open quote, block, or continuation).
    Incomplete,
    /// The text has an error that more text cannot fix.
    Invalid,
    /// The kernel cannot tell.
    Unknown,
}

/// A message from the integration inside the shell to the session host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellMessage {
    /// The integration is running (spec §4.3).
    Hello {
        /// Protocol version word; [`PROTOCOL`] for this one.
        protocol: String,
        /// Shell name (`pwsh`, `powershell`, `bash`, `zsh`, `fish`).
        shell: String,
        /// Shell version as the shell reports it.
        version: String,
        /// The level reached.
        level: Level,
        /// The optional requests the kernel answers.
        capabilities: Vec<String>,
        /// The shell's own process id (a launcher may stand between it and the process the
        /// host started); the target of `rebind` on Windows.
        pid: Option<u32>,
    },
    /// The kernel has moved to the pipes `rebind` named; sent on the new channel.
    Rebound,
    /// Idle and waiting for the next `run` (spec §4.3).
    Ready {
        /// Working directory in the shell's own path syntax.
        cwd: String,
    },
    /// A run ended (spec §4.3; the in-band end marker is authoritative for the position).
    Finished {
        /// The run's id.
        run_id: Uuid,
        /// Exit status as the shell reports it, if it can.
        exit: Option<i32>,
        /// Working directory after the run.
        cwd: String,
    },
    /// Completions for request `req`: every item replaces `replaced`, the end of the text
    /// before the cursor.
    Completions {
        /// Request number.
        req: u64,
        /// The text before the cursor that each item replaces.
        replaced: String,
        /// The candidates, in the shell's order.
        items: Vec<String>,
    },
    /// The answer to `is-complete`.
    Completeness {
        /// Request number.
        req: u64,
        /// The answer.
        state: Completeness,
    },
    /// The user's prompt, evaluated by the shell.
    Prompt {
        /// Request number.
        req: u64,
        /// The prompt text (may contain styles as VT sequences).
        text: String,
    },
}

impl HostMessage {
    /// The message as one line, LF included.
    pub fn encode(&self) -> String {
        let mut line = match self {
            HostMessage::Init { token } => format!("init {}", token.to_hex()),
            HostMessage::Rebind { from_host, to_host } => format!("rebind {from_host} {to_host}"),
            HostMessage::Run { run_id, token, text } => {
                format!("run {} {} {}", run_id.as_hyphenated(), token.to_hex(), text_field(text))
            }
            HostMessage::Complete { req, before, after } => {
                format!("complete {req} {} {}", text_field(before), text_field(after))
            }
            HostMessage::IsComplete { req, text } => {
                format!("is-complete {req} {}", text_field(text))
            }
            HostMessage::AddHistory { text } => format!("add-history {}", text_field(text)),
            HostMessage::RenderPrompt { req } => format!("render-prompt {req}"),
        };
        line.push('\n');
        line
    }

    /// Decodes one line (with or without its LF).
    pub fn decode(line: &str) -> Result<HostMessage, MessageError> {
        let mut fields = Fields::new(line)?;
        let message = match fields.word()? {
            "init" => HostMessage::Init { token: fields.token()? },
            "rebind" => HostMessage::Rebind { from_host: fields.name()?, to_host: fields.name()? },
            "run" => HostMessage::Run {
                run_id: fields.run_id()?,
                token: fields.token()?,
                text: fields.text()?,
            },
            "complete" => HostMessage::Complete {
                req: fields.number()?,
                before: fields.text()?,
                after: fields.text()?,
            },
            "is-complete" => {
                HostMessage::IsComplete { req: fields.number()?, text: fields.text()? }
            }
            "add-history" => HostMessage::AddHistory { text: fields.text()? },
            "render-prompt" => HostMessage::RenderPrompt { req: fields.number()? },
            _ => return Err(MessageError::Unknown),
        };
        Ok(message)
    }
}

impl ShellMessage {
    /// The message as one line, LF included (what the integration scripts write).
    pub fn encode(&self) -> String {
        let mut line = match self {
            ShellMessage::Hello { protocol, shell, version, level, capabilities, pid } => {
                let level = match level {
                    Level::Full => "full",
                    Level::Prompt => "prompt",
                };
                let caps =
                    if capabilities.is_empty() { "-".into() } else { capabilities.join(",") };
                let mut line =
                    format!("hello {protocol} {shell} {} {level} {caps}", text_field(version));
                if let Some(pid) = pid {
                    line.push_str(&format!(" {pid}"));
                }
                line
            }
            ShellMessage::Rebound => "rebound".to_owned(),
            ShellMessage::Ready { cwd } => format!("ready {}", text_field(cwd)),
            ShellMessage::Finished { run_id, exit, cwd } => {
                let exit = exit.map_or_else(|| "-".to_owned(), |code| code.to_string());
                format!("finished {} {exit} {}", run_id.as_hyphenated(), text_field(cwd))
            }
            ShellMessage::Completions { req, replaced, items } => {
                let mut line = format!("completions {req} {}", text_field(replaced));
                for item in items {
                    line.push(' ');
                    line.push_str(&text_field(item));
                }
                line
            }
            ShellMessage::Completeness { req, state } => {
                let state = match state {
                    Completeness::Complete => "complete",
                    Completeness::Incomplete => "incomplete",
                    Completeness::Invalid => "invalid",
                    Completeness::Unknown => "unknown",
                };
                format!("completeness {req} {state}")
            }
            ShellMessage::Prompt { req, text } => format!("prompt {req} {}", text_field(text)),
        };
        line.push('\n');
        line
    }

    /// Decodes one line (with or without its LF).
    pub fn decode(line: &str) -> Result<ShellMessage, MessageError> {
        let mut fields = Fields::new(line)?;
        let message = match fields.word()? {
            "hello" => {
                let protocol = fields.word()?.to_owned();
                let shell = fields.word()?.to_owned();
                let version = fields.text()?;
                let level = match fields.word()? {
                    "full" => Level::Full,
                    "prompt" => Level::Prompt,
                    _ => return Err(MessageError::BadField),
                };
                let capabilities = match fields.word()? {
                    "-" => Vec::new(),
                    caps => caps.split(',').map(str::to_owned).collect(),
                };
                let pid = match fields.rest.next() {
                    None => None,
                    Some(word) => Some(word.parse().map_err(|_| MessageError::BadField)?),
                };
                ShellMessage::Hello { protocol, shell, version, level, capabilities, pid }
            }
            "rebound" => ShellMessage::Rebound,
            "ready" => ShellMessage::Ready { cwd: fields.text()? },
            "finished" => ShellMessage::Finished {
                run_id: fields.run_id()?,
                exit: match fields.word()? {
                    "-" => None,
                    code => Some(code.parse().map_err(|_| MessageError::BadField)?),
                },
                cwd: fields.text()?,
            },
            "completions" => {
                let req = fields.number()?;
                let replaced = fields.text()?;
                let mut items = Vec::new();
                while let Some(item) = fields.optional_text()? {
                    items.push(item);
                }
                ShellMessage::Completions { req, replaced, items }
            }
            "completeness" => ShellMessage::Completeness {
                req: fields.number()?,
                state: match fields.word()? {
                    "complete" => Completeness::Complete,
                    "incomplete" => Completeness::Incomplete,
                    "invalid" => Completeness::Invalid,
                    "unknown" => Completeness::Unknown,
                    _ => return Err(MessageError::BadField),
                },
            },
            "prompt" => ShellMessage::Prompt { req: fields.number()?, text: fields.text()? },
            _ => return Err(MessageError::Unknown),
        };
        Ok(message)
    }
}

/// The fields of one line.
struct Fields<'a> {
    rest: std::str::Split<'a, char>,
}

impl<'a> Fields<'a> {
    fn new(line: &'a str) -> Result<Fields<'a>, MessageError> {
        let line = line.strip_suffix('\n').unwrap_or(line);
        // A shell that writes CR LF (none should) is tolerated.
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.len() > MAX_LINE {
            return Err(MessageError::TooLong);
        }
        Ok(Fields { rest: line.split(' ') })
    }

    fn word(&mut self) -> Result<&'a str, MessageError> {
        match self.rest.next() {
            Some(word) if !word.is_empty() => Ok(word),
            Some(_) => Err(MessageError::BadField),
            None => Err(MessageError::MissingField),
        }
    }

    fn text(&mut self) -> Result<String, MessageError> {
        self.optional_text()?.ok_or(MessageError::MissingField)
    }

    fn optional_text(&mut self) -> Result<Option<String>, MessageError> {
        self.rest.next().map(decode_text_field).transpose()
    }

    fn number(&mut self) -> Result<u64, MessageError> {
        self.word()?.parse().map_err(|_| MessageError::BadField)
    }

    /// The name of a pipe end: a decimal number.
    fn name(&mut self) -> Result<String, MessageError> {
        let word = self.word()?;
        if word.bytes().all(|b| b.is_ascii_digit()) && word.len() <= 20 {
            Ok(word.to_owned())
        } else {
            Err(MessageError::BadField)
        }
    }

    fn token(&mut self) -> Result<Token, MessageError> {
        Token::from_hex(self.word()?).ok_or(MessageError::BadField)
    }

    fn run_id(&mut self) -> Result<Uuid, MessageError> {
        let word = self.word()?;
        // Only the hyphenated form (what markers carry too), not braces or URNs.
        if word.len() != 36 {
            return Err(MessageError::BadField);
        }
        Uuid::parse_str(word).map_err(|_| MessageError::BadField)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn run_id() -> Uuid {
        Uuid::parse_str("01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f").expect("uuid")
    }

    #[test]
    fn host_messages_have_the_documented_wire_form() {
        let token = Token::from_hex("0123456789abcdef0123456789abcdef").expect("token");
        let run =
            HostMessage::Run { run_id: run_id(), token: token.clone(), text: "ls -la".into() };
        assert_eq!(
            run.encode(),
            "run 01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f 0123456789abcdef0123456789abcdef =ls%20-la\n"
        );
        assert_eq!(
            HostMessage::Complete { req: 7, before: "git ch".into(), after: String::new() }
                .encode(),
            "complete 7 =git%20ch =\n"
        );
        assert_eq!(HostMessage::Init { token }.encode(), "init 0123456789abcdef0123456789abcdef\n");
        assert_eq!(HostMessage::RenderPrompt { req: 3 }.encode(), "render-prompt 3\n");
        let rebind = HostMessage::Rebind { from_host: "1248".into(), to_host: "1252".into() };
        assert_eq!(rebind.encode(), "rebind 1248 1252\n");
        assert!(matches!(
            HostMessage::decode("rebind 1248 1252"),
            Ok(HostMessage::Rebind { from_host, to_host }) if from_host == "1248" && to_host == "1252"
        ));
        assert!(HostMessage::decode("rebind 12x 4").is_err(), "names are decimal numbers");
    }

    #[test]
    fn shell_messages_decode_from_what_scripts_write() {
        // Minimal encodings, as the scripts produce them.
        assert_eq!(
            ShellMessage::decode(
                "hello k0 bash =5.2.15(1)-release full complete,add-history 4242\n"
            ),
            Ok(ShellMessage::Hello {
                protocol: "k0".into(),
                shell: "bash".into(),
                version: "5.2.15(1)-release".into(),
                level: Level::Full,
                capabilities: vec!["complete".into(), "add-history".into()],
                pid: Some(4242),
            })
        );
        assert!(matches!(
            ShellMessage::decode("hello k0 fish =3.7 full -"),
            Ok(ShellMessage::Hello { pid: None, .. })
        ));
        assert_eq!(ShellMessage::decode("rebound"), Ok(ShellMessage::Rebound));
        assert_eq!(
            ShellMessage::decode("ready =C:\\Program%20Files"),
            Ok(ShellMessage::Ready { cwd: "C:\\Program Files".into() })
        );
        assert_eq!(
            ShellMessage::decode("finished 01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f -1073741510 =/tmp"),
            Ok(ShellMessage::Finished {
                run_id: run_id(),
                exit: Some(-1_073_741_510),
                cwd: "/tmp".into()
            })
        );
        assert_eq!(
            ShellMessage::decode("finished 01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f - =/tmp"),
            Ok(ShellMessage::Finished { run_id: run_id(), exit: None, cwd: "/tmp".into() })
        );
        assert_eq!(
            ShellMessage::decode("completions 4 =Get-Chi =Get-ChildItem =Get-ChildItem2"),
            Ok(ShellMessage::Completions {
                req: 4,
                replaced: "Get-Chi".into(),
                items: vec!["Get-ChildItem".into(), "Get-ChildItem2".into()],
            })
        );
        assert_eq!(
            ShellMessage::decode("completions 4 ="),
            Ok(ShellMessage::Completions { req: 4, replaced: String::new(), items: Vec::new() })
        );
    }

    #[test]
    fn later_fields_are_ignored_and_unknown_messages_are_errors() {
        assert_eq!(
            ShellMessage::decode("ready =/tmp extra-field-of-a-later-version"),
            Ok(ShellMessage::Ready { cwd: "/tmp".into() })
        );
        assert_eq!(ShellMessage::decode("bye"), Err(MessageError::Unknown));
        assert_eq!(ShellMessage::decode(""), Err(MessageError::BadField));
        assert_eq!(ShellMessage::decode("ready"), Err(MessageError::MissingField));
        assert_eq!(ShellMessage::decode("ready /tmp"), Err(MessageError::NotText));
        assert_eq!(ShellMessage::decode("finished not-a-uuid 0 =/"), Err(MessageError::BadField));
        let long = format!("ready ={}", "a".repeat(MAX_LINE));
        assert_eq!(ShellMessage::decode(&long), Err(MessageError::TooLong));
    }

    proptest! {
        #[test]
        fn run_round_trips(text in "\\PC*", bytes in any::<[u8; 16]>()) {
            let token = Token::from_hex(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap();
            let line = HostMessage::Run { run_id: run_id(), token: token.clone(), text: text.clone() }.encode();
            prop_assert!(line.is_ascii() && line.ends_with('\n') && line.matches('\n').count() == 1);
            match HostMessage::decode(&line).unwrap() {
                HostMessage::Run { run_id: id, token: t, text: decoded } => {
                    prop_assert_eq!(id, run_id());
                    prop_assert!(t.matches(&token));
                    prop_assert_eq!(decoded, text);
                }
                other => prop_assert!(false, "{other:?}"),
            }
        }

        #[test]
        fn shell_messages_round_trip(cwd in "\\PC*", items in proptest::collection::vec("\\PC*", 0..5)) {
            for message in [
                ShellMessage::Ready { cwd: cwd.clone() },
                ShellMessage::Finished { run_id: run_id(), exit: Some(-3), cwd: cwd.clone() },
                ShellMessage::Completions { req: 9, replaced: cwd.clone(), items: items.clone() },
                ShellMessage::Prompt { req: 1, text: cwd.clone() },
            ] {
                prop_assert_eq!(ShellMessage::decode(&message.encode()).unwrap(), message);
            }
        }

        #[test]
        fn decoding_arbitrary_lines_never_panics(line in "\\PC*") {
            let _ = ShellMessage::decode(&line);
            let _ = HostMessage::decode(&line);
        }
    }
}
