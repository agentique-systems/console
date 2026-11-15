//! The context of one row: the live session, the shell's dialect and integration level, the
//! checks that failed, and the facts for the result document.

use console_blocks::SegPhase;
use console_domain::{BlockId, BlockKind, BlockLifecycle, ExitInfo, Trust};
use console_integration_tests::spike::fixture::Live;
use console_integration_tests::spike::shells::{Machine, Shell};
use console_integration_tests::spike::view::{BlockView, DocView};

/// How a shell's command lines are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// bash, zsh.
    Posix,
    /// PowerShell 7 and Windows PowerShell 5.1.
    PowerShell,
    /// cmd.exe.
    Cmd,
    /// fish.
    Fish,
}

impl Dialect {
    pub fn of(shell: Shell) -> Dialect {
        match shell {
            Shell::Pwsh | Shell::WindowsPowerShell => Dialect::PowerShell,
            Shell::Cmd => Dialect::Cmd,
            Shell::Fish => Dialect::Fish,
            Shell::Bash | Shell::Zsh => Dialect::Posix,
        }
    }
}

/// What the session can report (spec §5.4 table; ADR-021 §2 for prompt level).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Prompt, input, output, end, command line, exit code, all on the verified channel.
    Full,
    /// cmd: prompt boundaries and cwd, unverified; command blocks open at the input start.
    Prompt,
    /// No integration.
    Plain,
}

/// A command that was typed and has ended.
pub struct Ran {
    /// Its command block.
    pub id: BlockId,
    /// The document once the next prompt was there, with rows.
    pub doc: DocView,
}

/// A fatal step: a wait that ran out of the row's time.
pub type Step<T = ()> = Result<T, String>;

pub struct Ctx {
    pub live: Live,
    pub shell: Shell,
    pub dialect: Dialect,
    pub level: Level,
    pub machine: Machine,
    pub build: String,
    pub failures: Vec<String>,
    pub facts: Vec<(String, String)>,
}

impl Ctx {
    /// Records a failed check; the row goes on so that the evidence shows every failure.
    pub fn check(&mut self, ok: bool, what: impl FnOnce() -> String) {
        if !ok {
            self.failures.push(what());
        }
    }

    /// A fact for the result document's notes.
    pub fn note(&mut self, key: &str, value: impl Into<String>) {
        self.facts.push((format!("note.{key}"), value.into()));
    }

    /// A fact for the document's tables; a later value for the same key replaces the earlier.
    pub fn fact(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        match self.facts.iter_mut().find(|(name, _)| name == key) {
            Some(fact) => fact.1 = value,
            None => self.facts.push((key.to_owned(), value)),
        }
    }

    /// The trust the shell's boundaries and fields must carry (spec §5.4 rule 2).
    pub fn trust(&self) -> Trust {
        if self.level == Level::Full { Trust::Verified } else { Trust::Unverified }
    }

    /// Whether the shell waits for the next command, with more prompts than `before`.
    pub fn is_ready(&self, doc: &DocView, before: usize) -> bool {
        if doc.seg.alt_screen || doc.prompts() <= before {
            return false;
        }
        match self.level {
            Level::Full => doc.seg.phase == SegPhase::Input,
            // ADR-021 §2: the input start closes the prompt and opens the command block.
            Level::Prompt => {
                let top: Vec<&BlockView> = doc.top_level().collect();
                top.len() >= 2
                    && top[top.len() - 1].kind == BlockKind::Command
                    && !top[top.len() - 1].is_closed()
                    && top[top.len() - 2].kind == BlockKind::Prompt
            }
            Level::Plain => true,
        }
    }

    /// Waits for the first prompt of the session.
    pub fn wait_first_prompt(&self) -> Step<DocView> {
        self.live
            .wait_doc("the first prompt", false, |doc| self.is_ready(doc, 0).then(|| doc.clone()))
            .map_err(|error| error.to_string())
    }

    /// Types `input` (which ends with Enter) and waits for the next prompt. Returns the block
    /// of the command: for a fully integrated shell the first command block that opened after
    /// the input; for a prompt-level shell the command block that was open when it was typed.
    pub fn run_input(&mut self, input: &str) -> Step<Ran> {
        let before = self.live.doc(false).map_err(|error| error.to_string())?;
        let prompts = before.prompts();
        let commands = before.commands().len();
        let open = match self.level {
            Level::Prompt => {
                let last = before.commands().last().map(|block| (block.id, block.is_closed()));
                match last {
                    Some((id, false)) => Some(id),
                    _ => return Err("no open command block to type into (prompt level)".into()),
                }
            }
            _ => None,
        };
        self.live.send(input.as_bytes()).map_err(|error| error.to_string())?;
        let what = format!("the next prompt after {:?}", input.trim_end());
        let id = self
            .live
            .wait_doc(&what, false, |doc| {
                if !self.is_ready(doc, prompts) {
                    return None;
                }
                let id = open.or_else(|| doc.commands().get(commands).map(|block| block.id))?;
                doc.get(id).filter(|block| block.is_closed()).map(|block| block.id)
            })
            .map_err(|error| {
                // Say what is missing: the next prompt, or the command block of the line.
                self.live.extend(std::time::Duration::from_secs(5));
                match self.live.doc(false) {
                    Ok(doc) if self.is_ready(&doc, prompts) => format!(
                        "{error}: the next prompt is there, but the typed line has no closed \
                         command block ({} command blocks before, {} now)",
                        commands,
                        doc.commands().len()
                    ),
                    _ => error.to_string(),
                }
            })?;
        let doc = self.live.doc(true).map_err(|error| error.to_string())?;
        Ok(Ran { id, doc })
    }

    /// Types `line` and Enter, and waits for the next prompt.
    pub fn run(&mut self, line: &str) -> Step<Ran> {
        self.run_input(&format!("{line}\r"))
    }

    /// The common checks of a command block that a test typed as `line` and that ended with
    /// `exit` (spec §5.4 table, rule 2, rule 6; ADR-021 §2).
    pub fn check_command(&mut self, ran: &Ran, line: Option<&str>, exit: Option<i32>) {
        let Some(block) = ran.doc.get(ran.id).cloned() else {
            self.failures.push(format!("the command block of {line:?} is not in the document"));
            return;
        };
        let trust = self.trust();
        let shown = line.unwrap_or("<command>");
        self.check(block.lifecycle == BlockLifecycle::Finished, || {
            format!("{shown}: lifecycle {:?}, expected Finished", block.lifecycle)
        });
        self.check(block.trust == trust, || {
            format!("{shown}: block trust {:?}, expected {trust:?}", block.trust)
        });
        match self.level {
            Level::Full => {
                if let Some(line) = line {
                    let text = block.text.as_ref().map(|text| (text.value.as_str(), text.trust));
                    self.check(text == Some((line, Trust::Verified)), || {
                        format!("{shown}: command text {text:?}, expected the typed line, Verified")
                    });
                }
                if let Some(code) = exit {
                    let got = block.exit.as_ref().map(|exit| (exit.value, exit.trust));
                    self.check(got == Some((ExitInfo::Code(code), Trust::Verified)), || {
                        format!("{shown}: exit {got:?}, expected Code({code}) Verified")
                    });
                }
            }
            Level::Prompt => {
                self.check(block.text.is_none(), || {
                    format!(
                        "{shown}: command text {:?} although cmd reports none (rule 6)",
                        block.text
                    )
                });
                let got = block.exit.as_ref().map(|exit| (exit.value, exit.trust));
                self.check(got == Some((ExitInfo::Unknown, Trust::Unverified)), || {
                    format!("{shown}: exit {got:?}, expected Unknown, Unverified (ADR-021 §2)")
                });
            }
            Level::Plain => {}
        }
    }

    /// The trimmed, non-blank rows of a command's output, without the echo of the typed line
    /// that a prompt-level shell's output region holds (ADR-021 consequences).
    pub fn output(&self, doc: &DocView, id: BlockId, typed: &[&str]) -> Vec<String> {
        let mut rows = Vec::new();
        for block in doc.descendants(id) {
            for row in &block.rows {
                let text = row.text.trim();
                if text.is_empty() {
                    continue;
                }
                if self.level == Level::Prompt && echo_of(text, typed) {
                    continue;
                }
                rows.push(text.to_owned());
            }
        }
        rows
    }
}

/// Whether `row` is the echo of one of the typed lines (cmd shows them in the output, after
/// the prompt or after `More?`).
fn echo_of(row: &str, typed: &[&str]) -> bool {
    typed.iter().any(|line| {
        let line = line.trim();
        !line.is_empty() && (row == line || row.ends_with(line) || row.starts_with("More?"))
    })
}

/// Every block whose trimmed row equals `text`, with the count.
pub fn rows_equal<'a>(doc: &'a DocView, text: &str) -> Vec<&'a BlockView> {
    doc.rows_where(|row| row.trim() == text).into_iter().map(|(block, _)| block).collect()
}

/// Whether `block` is `ancestor` or below it.
pub fn within(doc: &DocView, block: BlockId, ancestor: BlockId) -> bool {
    block == ancestor || doc.descendants(ancestor).iter().any(|below| below.id == block)
}
