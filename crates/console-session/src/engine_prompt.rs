//! The host's side of a Prompt-level kernel (spec §4.2, §4.5, §4.9; ADR-102): cmd.exe, Git
//! Bash, and a PowerShell whose Full-level kernel did not start.
//!
//! There is no channel. The shell's prompt writes the prompt markers of
//! `console_kernel::marker` into the terminal: `A` (with the status of the line before, when the
//! shell can say, and the type-ahead the prompt dropped) where the prompt starts, the directory
//! as OSC 9;9, and `B` where it ends; Git Bash also writes `C` once readline has accepted a
//! line. They carry no token, so any program can print one: every boundary they make is
//! unverified (the daemon labels the runs, spec §4.9), and a marker never does anything but
//! move these boundaries (and so let the next queued run be typed).
//!
//! **Start.** Everything before the first prompt is start-up output (spec §4.4 item 7). At the
//! first `B` the host sends `kernel_hello` at Prompt level with the directory of that prompt.
//! A launch with a fallback run that shows no prompt within the hello timeout (counted only
//! while the engine takes output) continues at Raw level as that run, like a Full-level kernel
//! (host.md "Fallback to Raw level"); without one, the host waits for the prompt.
//!
//! **Typing a run** (spec §4.2 table, brief "Submission"): only at the shell's prompt (after
//! `B`); a run submitted meanwhile waits for the next `B`. The run starts there
//! (`run_started`, with the type-ahead count of that prompt), and its text is typed through the
//! paste encoder (control characters removed, line breaks as CR): when the shell has
//! bracketed paste on, the whole text as one paste and Enter; otherwise one line and Enter at a
//! time, each at the shell's next prompt, as a user would type them. Live input that came
//! before is written right after. Text that the shell continues without a prompt (cmd's
//! `More?`, PowerShell's `>>`) leaves the run waiting for the shell until it is interrupted.
//!
//! **What is output.** The prompt (from `A` to `B`) is not output of any stream. The shell's
//! echo of a typed line is not either: with `C`, everything from the typing up to `C`. Without
//! it (cmd and PowerShell print the typed line where the prompt ended, then a line break), the
//! host compares with what it typed: blank lines after the typing are dropped, and so is the
//! first line that ends with the typed line (control characters removed, trailing blanks
//! ignored; the line may also hold the prompt, when the console redraws it). If the first other
//! line does not end with it (the shell changed the line, as cmd's Tab completion would, or
//! showed no echo), that line is output and nothing more is dropped: what the program prints is
//! never taken for the echo. A long line that the console broke into two rows is a line that
//! does not end with the typed text; its rows stay output. Bytes while the shell sits at its
//! prompt are background output (spec §4.5 rule 2).
//!
//! **End.** The prompt after the run's last line ends its output; `run_finished` follows at its
//! `B` (after the directory) with: `Interrupted` if the host interrupted the run (spec §4.4 item
//! 5: the host decides), else the status the prompt marker carries, or `Unknown` without one
//! (cmd, spec §3.4). A kernel that exits during a run ends it `Interrupted` (spec §4.5 rule 3).

use std::collections::VecDeque;
use std::time::Duration;

use console_domain::ids::RunId;
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::KernelLevel;
use console_domain::run::RunStatus;
use console_kernel::{Marker, PromptMarkers};
use console_protocol::host::{HostEvent, Submission};
use console_terminal::VtScreen;
use console_terminal::input::Paste;

use super::full::{InputFate, InterruptFate};
use super::{Action, Countdown, Echo, Engine, Mode, ProtocolError, Sink, WriteCredit};

/// Where a Prompt-level shell is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No prompt yet: start-up output.
    Starting,
    /// Between a prompt marker and its input marker: the shell draws its prompt.
    Drawing,
    /// After the input marker: the shell waits for typed text.
    AtPrompt,
    /// A line of the run was typed: the shell works on it.
    Typed,
}

/// The run handed to a Prompt-level kernel and not finished yet.
struct Run {
    id: RunId,
    /// Its text, until it is typed.
    text: Option<String>,
    /// Lines still to type, each at the shell's next prompt.
    lines: VecDeque<String>,
    /// It was typed (`run_started` sent).
    started: bool,
    /// The host interrupted it.
    interrupted: bool,
    /// Live input that came before it was typed, with its credit.
    held: Vec<(InputEvent, WriteCredit)>,
    /// The prompt after its last line came, with the status it carries.
    end: Option<Option<i32>>,
}

/// The state of a Prompt-level kernel (see the module documentation).
pub(super) struct Prompt {
    markers: PromptMarkers,
    phase: Phase,
    /// The wait for the first prompt: only for a launch with a fallback run.
    start: Option<Countdown>,
    /// `kernel_hello` went out.
    ready: bool,
    run: Option<Run>,
    /// The type-ahead the last prompt dropped, for the next run's start.
    discarded: u64,
}

impl Prompt {
    /// A shell that marks its prompt with `markers`; `start` is the wait for its first prompt,
    /// if it has one.
    pub(super) fn new(markers: PromptMarkers, start: Option<Duration>) -> Self {
        Self {
            markers,
            phase: Phase::Starting,
            start: start.map(Countdown::new),
            ready: false,
            run: None,
            discarded: 0,
        }
    }

    /// The level was reported.
    pub(super) fn is_ready(&self) -> bool {
        self.ready
    }

    /// The prompt is being drawn: a directory reported now is the shell's.
    pub(super) fn drawing(&self) -> bool {
        self.phase == Phase::Drawing
    }

    /// The typed run whose prompt has not come yet.
    pub(super) fn live_run(&self) -> Option<RunId> {
        self.run.as_ref().filter(|run| run.started && run.end.is_none()).map(|run| run.id)
    }

    /// When the wait for the first prompt ends, while it counts.
    pub(super) fn deadline(&self) -> Option<Duration> {
        self.start.as_ref().filter(|_| self.phase == Phase::Starting)?.deadline()
    }

    /// An interrupt for `run` (spec §4.4 item 5, §6.7).
    pub(super) fn interrupt(&mut self, run: RunId) -> InterruptFate {
        let Some(handed) = self.run.as_mut().filter(|handed| handed.id == run) else {
            return InterruptFate::Ignored;
        };
        if handed.end.is_some() {
            return InterruptFate::Ignored;
        }
        handed.interrupted = true;
        if handed.started {
            // No further line of it is typed.
            handed.lines.clear();
            InterruptFate::Write
        } else {
            InterruptFate::Withdraw
        }
    }

    /// Live input for `run` (the run in progress, checked by the caller).
    pub(super) fn input_for(
        &mut self,
        run: RunId,
        event: InputEvent,
        credit: WriteCredit,
    ) -> InputFate {
        match self.run.as_mut().filter(|handed| handed.id == run) {
            Some(handed) if handed.end.is_none() && handed.started => InputFate::Write(event),
            Some(handed) if handed.end.is_none() => {
                handed.held.push((event, credit));
                InputFate::Held
            }
            _ => InputFate::Dropped,
        }
    }
}

/// `text` split into the lines a user would type one by one: at `\n`, `\r\n`, or `\r`, without
/// the line breaks at its end.
fn lines_of(text: &str) -> VecDeque<String> {
    let text = text.trim_end_matches(['\r', '\n']);
    text.split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .flat_map(|line| line.split('\r'))
        .map(str::to_owned)
        .collect()
}

/// A typed line as the shell shows it: without the control characters the paste encoder
/// removes, and without trailing blanks.
fn shown(line: &str) -> String {
    let text: String = line.chars().filter(|c| !c.is_control()).collect();
    text.trim_end().to_owned()
}

/// The bytes that type `text` (one paste, bracketed when `modes` say so) and Enter.
fn typed(text: &str, modes: &console_terminal::Modes) -> Vec<u8> {
    let mut out = Vec::new();
    if !text.is_empty() {
        let part = PastePart { text: text.to_owned(), first: true, last: true };
        Paste::new().part(&part, modes, &mut out);
    }
    out.push(b'\r');
    out
}

impl<S: VtScreen> Engine<S> {
    /// The kernel was started from a Prompt-level plan (or its Full-level kernel did not start
    /// and its shell marks the prompt): the session waits for the shell's first prompt.
    pub(super) fn start_prompt(&mut self, markers: PromptMarkers) {
        let start = self.fallback_run.is_some().then_some(self.hello_timeout);
        self.mode = Mode::Prompt(Box::new(Prompt::new(markers, start)));
    }

    /// A Prompt-level marker at its position (see the module documentation). A marker of
    /// another form is removed and does nothing.
    pub(super) fn prompt_marker(&mut self, marker: Option<Marker>) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        match marker {
            Some(Marker::Prompt { exit, discarded }) => {
                prompt.discarded = discarded;
                let phase = prompt.phase;
                tracing::debug!(?phase, ?exit, discarded, "the shell's prompt starts");
                let last_line = prompt.run.as_ref().is_some_and(|run| run.lines.is_empty());
                if phase == Phase::Typed
                    && last_line
                    && let Some(run) = prompt.run.as_mut()
                {
                    run.end = Some(exit);
                }
                match phase {
                    // The start-up output, the run's output so far, or a burst of background
                    // output ends here; the prompt is not output.
                    Phase::Starting | Phase::AtPrompt | Phase::Typed => {
                        prompt.phase = Phase::Drawing;
                        if phase == Phase::Typed && last_line {
                            self.run_output_ends();
                        }
                        let events = self.finish_screen();
                        self.push_lines(events);
                        // An echo not seen by now is not coming (a line that printed nothing).
                        self.echo = Echo::None;
                        self.discard = true;
                    }
                    Phase::Drawing => {}
                }
            }
            Some(Marker::Input) => {
                if prompt.phase != Phase::Drawing {
                    tracing::debug!(phase = ?prompt.phase, "an input marker outside a prompt");
                    return;
                }
                tracing::debug!("the shell waits at its prompt");
                drop(self.finish_screen());
                self.discard = false;
                self.prompt_drawn();
            }
            Some(Marker::Execute) => {
                if prompt.phase == Phase::Typed && prompt.markers.execute && self.discard {
                    // The shell's echo of the typed line ends here: the run's output starts.
                    drop(self.finish_screen());
                    self.discard = false;
                }
            }
            _ => tracing::debug!("a kernel marker that is no boundary was removed"),
        }
    }

    /// The run's screen is no longer live (its prompt came).
    fn run_output_ends(&mut self) {
        if self.emulator.as_ref().is_some_and(|emulator| emulator.modes().alt_screen) {
            self.live.alternate = true;
        }
        self.screen_ends();
    }

    /// The input marker after a prompt: the shell waits for typed text.
    fn prompt_drawn(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        prompt.phase = Phase::AtPrompt;
        if !prompt.ready {
            prompt.ready = true;
            self.set_sink(Sink::Background);
            let cwd = self.cwd.clone();
            tracing::info!("the kernel is ready at Prompt level");
            self.push_event(&HostEvent::KernelHello { level: KernelLevel::Prompt, cwd });
            return;
        }
        let ended = prompt.run.as_ref().is_some_and(|run| run.end.is_some());
        let more = prompt.run.as_ref().is_some_and(|run| run.started && !run.lines.is_empty());
        let waiting = prompt.run.as_ref().is_some_and(|run| !run.started);
        if ended {
            self.set_sink(Sink::Background);
            self.finish_prompt_run();
        } else if more {
            // The next line of the run in progress.
            self.type_next();
        } else {
            self.set_sink(Sink::Background);
            if waiting {
                self.type_next();
            }
        }
    }

    /// Types the run's text, or its next line, at the shell's prompt (see the module
    /// documentation).
    fn type_next(&mut self) {
        let modes =
            self.emulator.as_ref().map(console_terminal::Emulator::modes).unwrap_or_default();
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if prompt.phase != Phase::AtPrompt {
            return;
        }
        let execute = prompt.markers.execute;
        let Some(run) = prompt.run.as_mut() else { return };
        let first = !run.started;
        // The type-ahead this prompt dropped came before the run (spec §4.4 item 4).
        let discarded = if first { std::mem::take(&mut prompt.discarded) } else { 0 };
        let line = match run.text.take() {
            Some(text) if modes.bracketed_paste => text.trim_end_matches(['\r', '\n']).to_owned(),
            Some(text) => {
                run.lines = lines_of(&text);
                run.lines.pop_front().unwrap_or_default()
            }
            None => match run.lines.pop_front() {
                Some(line) => line,
                None => return,
            },
        };
        run.started = true;
        prompt.phase = Phase::Typed;
        let (id, held) = (run.id, std::mem::take(&mut run.held));
        tracing::debug!(%id, first, lines_left = run.lines.len(), "a line of the run is typed");
        if first {
            // The background burst before it ends; the run's screen starts.
            self.boundary(Sink::Run(id));
            self.screen_starts();
            let (cwd, at) = (self.cwd.clone(), self.now);
            self.push_event(&HostEvent::RunStarted {
                run: id,
                at,
                cwd,
                type_ahead_discarded: discarded,
            });
        }
        // The shell's echo of the line is not output.
        if execute {
            self.discard = true;
        } else {
            let expected: VecDeque<String> =
                line.split(['\r', '\n']).map(shown).filter(|line| !line.is_empty()).collect();
            if !expected.is_empty() {
                self.echo = Echo::Waiting(expected, false);
            }
        }
        self.actions.push_back(Action::Type(typed(&line, &modes)));
        for (event, credit) in held {
            self.write_input(&event, credit);
        }
    }

    /// `submit_run` for a Prompt-level kernel: typed at the shell's prompt, now or at the next
    /// one.
    pub(super) fn submit_prompt(&mut self, run: RunId, text: &str) -> Result<(), ProtocolError> {
        let Mode::Prompt(prompt) = &mut self.mode else {
            return Err(ProtocolError::Unexpected("submit_run without a Prompt-level kernel"));
        };
        if !prompt.ready {
            return Err(ProtocolError::Unexpected("submit_run before the kernel is ready"));
        }
        match self.handed.submit(run) {
            Ok(Submission::Execute) => {}
            Ok(Submission::AlreadyHandedOver) => return Ok(()),
            Err(_) => {
                return Err(ProtocolError::Unexpected("submit_run while a run is in progress"));
            }
        }
        prompt.run = Some(Run {
            id: run,
            text: Some(text.to_owned()),
            lines: VecDeque::new(),
            started: false,
            interrupted: false,
            held: Vec::new(),
            end: None,
        });
        self.type_next();
        Ok(())
    }

    /// The run was withdrawn before it was typed: `Interrupted` without starting.
    pub(super) fn withdraw_prompt_run(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let Some(run) = prompt.run.take() else { return };
        for (_, credit) in run.held {
            self.written(credit);
        }
        self.never_started(run.id);
    }

    /// `run_finished` for the run whose prompt came (or that the kernel's exit ended).
    fn finish_prompt_run(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let Some(run) = prompt.run.take() else { return };
        let status = match (run.interrupted, run.end.flatten()) {
            (true, _) => RunStatus::Interrupted,
            (false, Some(code)) => RunStatus::from_exit_code(code),
            (false, None) => RunStatus::Unknown,
        };
        for (_, credit) in run.held {
            self.written(credit);
        }
        self.handed.finished(run.id);
        let interactive = self.live.alternate;
        let (cwd, at) = (self.cwd.clone(), self.now);
        self.push_event(&HostEvent::RunFinished { run: run.id, at, status, cwd, interactive });
    }

    /// The kernel exited: a run whose prompt has not come ends `Interrupted`, exit unknown
    /// (spec §4.5 rule 3); one that was never typed ends `Interrupted` without starting.
    pub(super) fn end_prompt_run_at_exit(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let Some(run) = prompt.run.as_mut() else { return };
        if !run.started {
            self.withdraw_prompt_run();
            return;
        }
        if run.end.is_none() {
            run.interrupted = true;
        }
        self.finish_prompt_run();
    }

    /// The wait for the first prompt (only with a fallback run): when it runs out, the session
    /// continues at Raw level (spec §4.2).
    pub(super) fn prompt_timers(&mut self, now: Duration, taking: bool) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if prompt.phase != Phase::Starting {
            return;
        }
        let Some(start) = prompt.start.as_mut() else { return };
        start.update(now, taking);
        if start.expired(now) {
            self.fall_back("no prompt from the shell in time");
        }
    }
}
