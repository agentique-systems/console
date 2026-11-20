//! The kernel channel messages (spec §4.3), version `k0`.
//!
//! One message per line, ended by LF. The first word names the message; the fields follow,
//! separated by one space. Text fields are encoded as [`crate::codec`] describes. A receiver
//! ignores fields after the ones it knows (later minor versions only append fields) and
//! ignores messages it does not know. A line is at most [`MAX_LINE`] bytes; a receiver reads
//! with a bounded reader ([`LineReader`]) and skips a longer line.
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
//! `RUN_ID` is the run's [`RunId`] in hyphenated form, `TOKEN` 32 lower-case hex digits, `REQ` a
//! decimal request number chosen by the host, `EXIT` a decimal exit status or `-` when the
//! shell cannot report one, `CAPS` a comma-separated list of the optional requests the kernel
//! answers (`complete`, `is-complete`, `add-history`, `render-prompt`) or `-`, `PID` the
//! shell's own process id, `FROM` and `TO` the names of pipe ends (decimal handle numbers).
//!
//! **Bytes.** Lines are decoded from bytes ([`ShellMessage::decode_bytes`]): every word must be
//! ASCII, and a text field may carry any byte, raw or percent-encoded (a POSIX path need not be
//! UTF-8). Its decoded bytes become text with invalid UTF-8 replaced (spec §10.3). Text that
//! contains NUL cannot be sent (no shell can hold it), and [`HostMessage::encode`] refuses it.
//!
//! **Rebind (Windows).** The handles a shell inherited stay inheritable in it, and PowerShell
//! (.NET) starts every program with handle inheritance, so every program the shell or its
//! profile starts would hold the channel. So right after the hello marker the host creates a
//! second pair of pipes, gives the shell its ends of them **not inheritable**
//! (`console_pty::Pty::hand_over`, into the process `PID` names, which must be in the session),
//! and sends `rebind` on the first channel. The kernel opens the new ends, answers `rebound` on
//! the new channel, and closes the inherited handles. The host sends nothing else until
//! `rebound`, then closes its ends of the first pipes: whatever still holds an inherited handle
//! holds a dead pipe. The first channel carries `hello` and `ready` and nothing else. POSIX
//! kernels never get `rebind`: they close their channel descriptors for every program they
//! start.

use std::io::{self, BufRead};
use std::str::FromStr;

use console_domain::ids::RunId;
use console_domain::kernel::KernelLevel;

use crate::codec::{decode_text_field_bytes, text_field};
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
        run_id: RunId,
        /// Single-use token of this run's start and end markers.
        token: Token,
        /// The command text, exactly as submitted.
        text: String,
    },
    /// Ask for completions at the cursor (spec §4.8). The cursor is given as the text before
    /// and after it, so that each shell can count positions in its own units.
    ///
    /// When the host interrupts a completion (Ctrl-C to the kernel, `docs/protocols/host.md`
    /// "Completion"), the kernel tells it that it is idle again either with a `completions`
    /// for this `req` (an empty one) or with `ready` (bash's completion functions see the
    /// Ctrl-C and return to the loop); the host takes either as the end of the completion.
    /// PowerShell cannot stop a running `TabExpansion2` (its console host stops no pipeline
    /// inside `PSConsoleHostReadLine`): there the completion runs to its end and answers late,
    /// and one that never ends needs the kernel ended.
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
        level: KernelLevel,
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
        run_id: RunId,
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

/// Checks a finished line: no NUL in any text, at most [`MAX_LINE`] bytes; adds the LF.
fn finish_line(mut line: String, texts: &[&str]) -> Result<String, MessageError> {
    if texts.iter().any(|text| text.contains('\0')) {
        return Err(MessageError::Nul);
    }
    if line.len() > MAX_LINE {
        return Err(MessageError::TooLong);
    }
    line.push('\n');
    Ok(line)
}

fn level_word(level: KernelLevel) -> &'static str {
    match level {
        KernelLevel::Full => "full",
        KernelLevel::Prompt => "prompt",
        KernelLevel::Raw => "raw",
    }
}

impl HostMessage {
    /// The message as one line, LF included. Fails for text with NUL
    /// ([`MessageError::Nul`]) and for a line longer than [`MAX_LINE`]
    /// ([`MessageError::TooLong`]): such a command cannot be submitted over the channel.
    pub fn encode(&self) -> Result<String, MessageError> {
        match self {
            HostMessage::Init { token } => finish_line(format!("init {}", token.to_hex()), &[]),
            HostMessage::Rebind { from_host, to_host } => {
                finish_line(format!("rebind {from_host} {to_host}"), &[])
            }
            HostMessage::Run { run_id, token, text } => finish_line(
                format!("run {run_id} {} {}", token.to_hex(), text_field(text)),
                &[text],
            ),
            HostMessage::Complete { req, before, after } => finish_line(
                format!("complete {req} {} {}", text_field(before), text_field(after)),
                &[before, after],
            ),
            HostMessage::IsComplete { req, text } => {
                finish_line(format!("is-complete {req} {}", text_field(text)), &[text])
            }
            HostMessage::AddHistory { text } => {
                finish_line(format!("add-history {}", text_field(text)), &[text])
            }
            HostMessage::RenderPrompt { req } => finish_line(format!("render-prompt {req}"), &[]),
        }
    }

    /// Decodes one line (with or without its LF).
    pub fn decode(line: &str) -> Result<HostMessage, MessageError> {
        Self::decode_bytes(line.as_bytes())
    }

    /// Decodes one line of bytes (with or without its LF).
    pub fn decode_bytes(line: &[u8]) -> Result<HostMessage, MessageError> {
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
    /// The message as one line, LF included (what the integration scripts write). Fails as
    /// [`HostMessage::encode`] does.
    pub fn encode(&self) -> Result<String, MessageError> {
        match self {
            ShellMessage::Hello { protocol, shell, version, level, capabilities, pid } => {
                let caps =
                    if capabilities.is_empty() { "-".into() } else { capabilities.join(",") };
                let mut line = format!(
                    "hello {protocol} {shell} {} {} {caps}",
                    text_field(version),
                    level_word(*level)
                );
                if let Some(pid) = pid {
                    line.push_str(&format!(" {pid}"));
                }
                finish_line(line, &[version])
            }
            ShellMessage::Rebound => finish_line("rebound".to_owned(), &[]),
            ShellMessage::Ready { cwd } => {
                finish_line(format!("ready {}", text_field(cwd)), &[cwd])
            }
            ShellMessage::Finished { run_id, exit, cwd } => {
                let exit = exit.map_or_else(|| "-".to_owned(), |code| code.to_string());
                finish_line(format!("finished {run_id} {exit} {}", text_field(cwd)), &[cwd])
            }
            ShellMessage::Completions { req, replaced, items } => {
                let mut line = format!("completions {req} {}", text_field(replaced));
                for item in items {
                    line.push(' ');
                    line.push_str(&text_field(item));
                }
                let mut texts: Vec<&str> = items.iter().map(String::as_str).collect();
                texts.push(replaced);
                finish_line(line, &texts)
            }
            ShellMessage::Completeness { req, state } => {
                let state = match state {
                    Completeness::Complete => "complete",
                    Completeness::Incomplete => "incomplete",
                    Completeness::Invalid => "invalid",
                    Completeness::Unknown => "unknown",
                };
                finish_line(format!("completeness {req} {state}"), &[])
            }
            ShellMessage::Prompt { req, text } => {
                finish_line(format!("prompt {req} {}", text_field(text)), &[text])
            }
        }
    }

    /// Decodes one line (with or without its LF).
    pub fn decode(line: &str) -> Result<ShellMessage, MessageError> {
        Self::decode_bytes(line.as_bytes())
    }

    /// Decodes one line of bytes (with or without its LF), as a host reads them: text fields
    /// may carry bytes that are not UTF-8 (see the module documentation).
    pub fn decode_bytes(line: &[u8]) -> Result<ShellMessage, MessageError> {
        let mut fields = Fields::new(line)?;
        let message = match fields.word()? {
            "hello" => {
                let protocol = fields.word()?.to_owned();
                let shell = fields.word()?.to_owned();
                let version = fields.text()?;
                let level = match fields.word()? {
                    "full" => KernelLevel::Full,
                    "prompt" => KernelLevel::Prompt,
                    "raw" => KernelLevel::Raw,
                    _ => return Err(MessageError::BadField),
                };
                let capabilities = match fields.word()? {
                    "-" => Vec::new(),
                    caps => caps.split(',').map(str::to_owned).collect(),
                };
                let pid = match fields.optional_word()? {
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

/// Reads LF-terminated lines of at most [`MAX_LINE`] bytes from a byte stream: the bounded
/// reader both sides of the channel use. A longer line is skipped up to its LF and reported as
/// [`MessageError::TooLong`]; the reader never holds more than one line.
#[derive(Debug)]
pub struct LineReader<R> {
    inner: R,
}

impl<R: BufRead> LineReader<R> {
    /// Reads from `inner` (wrap a pipe in `std::io::BufReader`).
    pub fn new(inner: R) -> LineReader<R> {
        LineReader { inner }
    }

    /// The next line without its LF; `Ok(None)` at the end of the stream (a last line without
    /// LF is still returned); `Ok(Some(Err(TooLong)))` for a line that was too long and has been
    /// skipped.
    pub fn next_line(&mut self) -> io::Result<Option<Result<Vec<u8>, MessageError>>> {
        let mut line = Vec::new();
        let mut too_long = false;
        loop {
            let available = self.inner.fill_buf()?;
            if available.is_empty() {
                return Ok(match (too_long, line.is_empty()) {
                    (true, _) => Some(Err(MessageError::TooLong)),
                    (false, true) => None,
                    (false, false) => Some(Ok(line)),
                });
            }
            let (chunk, found) = match available.iter().position(|&b| b == b'\n') {
                Some(at) => (&available[..at], Some(at)),
                None => (available, None),
            };
            if !too_long {
                if line.len() + chunk.len() > MAX_LINE {
                    too_long = true;
                    line = Vec::new();
                } else {
                    line.extend_from_slice(chunk);
                }
            }
            let used = found.map_or(available.len(), |at| at + 1);
            self.inner.consume(used);
            if found.is_some() {
                return Ok(Some(if too_long { Err(MessageError::TooLong) } else { Ok(line) }));
            }
        }
    }
}

/// The fields of one line.
struct Fields<'a> {
    rest: std::slice::Split<'a, u8, fn(&u8) -> bool>,
}

fn is_space(byte: &u8) -> bool {
    *byte == b' '
}

impl<'a> Fields<'a> {
    fn new(line: &'a [u8]) -> Result<Fields<'a>, MessageError> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        // A shell that writes CR LF (none should) is tolerated.
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() > MAX_LINE {
            return Err(MessageError::TooLong);
        }
        Ok(Fields { rest: line.split(is_space as fn(&u8) -> bool) })
    }

    fn word(&mut self) -> Result<&'a str, MessageError> {
        self.optional_word()?.ok_or(MessageError::MissingField)
    }

    fn optional_word(&mut self) -> Result<Option<&'a str>, MessageError> {
        match self.rest.next() {
            None => Ok(None),
            Some(word) if !word.is_empty() && word.is_ascii() => {
                // ASCII, so this cannot fail.
                std::str::from_utf8(word).map(Some).map_err(|_| MessageError::BadField)
            }
            Some(_) => Err(MessageError::BadField),
        }
    }

    fn text(&mut self) -> Result<String, MessageError> {
        self.optional_text()?.ok_or(MessageError::MissingField)
    }

    fn optional_text(&mut self) -> Result<Option<String>, MessageError> {
        self.rest.next().map(decode_text_field_bytes).transpose()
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

    fn run_id(&mut self) -> Result<RunId, MessageError> {
        let word = self.word()?;
        // Only the hyphenated form (what markers carry too), not braces or URNs.
        if word.len() != 36 {
            return Err(MessageError::BadField);
        }
        RunId::from_str(word).map_err(|_| MessageError::BadField)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn run_id() -> RunId {
        RunId::from_str("01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f").expect("run id")
    }

    #[test]
    fn host_messages_have_the_documented_wire_form() {
        let token = Token::from_hex("0123456789abcdef0123456789abcdef").expect("token");
        let run =
            HostMessage::Run { run_id: run_id(), token: token.clone(), text: "ls -la".into() };
        assert_eq!(
            run.encode().unwrap(),
            "run 01936f5a-7c4e-7d2b-9a1f-3c5e7a9b1d2f 0123456789abcdef0123456789abcdef =ls%20-la\n"
        );
        assert_eq!(
            HostMessage::Complete { req: 7, before: "git ch".into(), after: String::new() }
                .encode()
                .unwrap(),
            "complete 7 =git%20ch =\n"
        );
        assert_eq!(
            HostMessage::Init { token }.encode().unwrap(),
            "init 0123456789abcdef0123456789abcdef\n"
        );
        assert_eq!(HostMessage::RenderPrompt { req: 3 }.encode().unwrap(), "render-prompt 3\n");
        let rebind = HostMessage::Rebind { from_host: "1248".into(), to_host: "1252".into() };
        assert_eq!(rebind.encode().unwrap(), "rebind 1248 1252\n");
        assert!(matches!(
            HostMessage::decode("rebind 1248 1252"),
            Ok(HostMessage::Rebind { from_host, to_host }) if from_host == "1248" && to_host == "1252"
        ));
        assert!(HostMessage::decode("rebind 12x 4").is_err(), "names are decimal numbers");
    }

    #[test]
    fn nul_and_over_long_text_cannot_be_sent() {
        let token = Token::from_hex("0123456789abcdef0123456789abcdef").expect("token");
        let nul = HostMessage::Run { run_id: run_id(), token: token.clone(), text: "a\0b".into() };
        assert_eq!(nul.encode().unwrap_err(), MessageError::Nul);
        assert_eq!(
            HostMessage::AddHistory { text: "x\0".into() }.encode().unwrap_err(),
            MessageError::Nul
        );
        let long = HostMessage::Run { run_id: run_id(), token, text: "a".repeat(MAX_LINE) };
        assert_eq!(long.encode().unwrap_err(), MessageError::TooLong);
        // Strict encoding triples non-ASCII-safe bytes: the limit is on the encoded line.
        let near = HostMessage::AddHistory { text: " ".repeat(MAX_LINE / 3 - 10) };
        assert!(near.encode().is_ok());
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
                level: KernelLevel::Full,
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
    fn text_fields_may_carry_bytes_that_are_not_utf8() {
        // bash in a directory whose name is Latin-1: the raw byte, unencoded.
        let line = b"ready =/home/u/caf\xe9";
        assert_eq!(
            ShellMessage::decode_bytes(line),
            Ok(ShellMessage::Ready { cwd: "/home/u/caf\u{fffd}".into() })
        );
        // Words must be ASCII.
        assert_eq!(ShellMessage::decode_bytes(b"read\xff =/"), Err(MessageError::BadField));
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

    #[test]
    fn the_line_reader_is_bounded_and_skips_over_long_lines() {
        let mut input = Vec::new();
        input.extend_from_slice(b"ready =/a\n");
        input.extend_from_slice(&vec![b'x'; MAX_LINE + 5]);
        input.extend_from_slice(b"\nrebound\nlast-without-lf");
        let mut reader = LineReader::new(io::BufReader::with_capacity(4096, input.as_slice()));
        assert_eq!(reader.next_line().unwrap(), Some(Ok(b"ready =/a".to_vec())));
        assert_eq!(reader.next_line().unwrap(), Some(Err(MessageError::TooLong)));
        assert_eq!(reader.next_line().unwrap(), Some(Ok(b"rebound".to_vec())));
        assert_eq!(reader.next_line().unwrap(), Some(Ok(b"last-without-lf".to_vec())));
        assert_eq!(reader.next_line().unwrap(), None);
    }

    proptest! {
        #[test]
        fn run_round_trips(text in "[^\\x00]*", bytes in any::<[u8; 16]>()) {
            let token = Token::from_hex(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap();
            let line = HostMessage::Run { run_id: run_id(), token: token.clone(), text: text.clone() }.encode().unwrap();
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
        fn shell_messages_round_trip(cwd in "[^\\x00]*", items in proptest::collection::vec("[^\\x00]*", 0..5)) {
            for message in [
                ShellMessage::Ready { cwd: cwd.clone() },
                ShellMessage::Finished { run_id: run_id(), exit: Some(-3), cwd: cwd.clone() },
                ShellMessage::Completions { req: 9, replaced: cwd.clone(), items: items.clone() },
                ShellMessage::Prompt { req: 1, text: cwd.clone() },
            ] {
                prop_assert_eq!(ShellMessage::decode(&message.encode().unwrap()).unwrap(), message);
            }
        }

        #[test]
        fn decoding_arbitrary_bytes_never_panics(line in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = ShellMessage::decode_bytes(&line);
            let _ = HostMessage::decode_bytes(&line);
        }
    }
}
