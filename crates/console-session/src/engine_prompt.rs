//! The host's side of a Prompt-level kernel (spec §4.2, §4.5, §4.9; ADR-102): cmd.exe, Git
//! Bash, fish (POSIX), and a PowerShell whose Full-level kernel did not start.
//!
//! There is no channel. The shell's prompt writes the prompt markers of
//! `console_kernel::marker` into the terminal: `A` where the prompt starts (with the status of
//! the line before, when the shell can say, and the type-ahead the prompt dropped), the
//! directory as OSC 9;9, and `B` where it ends; Git Bash also writes `C` once readline has
//! accepted a line. They carry no per-run token, so every boundary they make is unverified (the
//! daemon labels the runs, spec §4.9).
//!
//! **Whose prompt.** bash's and PowerShell's markers carry the session's nonce; a marker without
//! it (a program printed it, a file held it) is no boundary. cmd can keep no nonce (`PROMPT` is
//! in the environment of every program), so a cmd prompt counts only once it has *settled*: its
//! `B` is the last thing shown and the terminal stays quiet for [`PROMPT_QUIET`] (the console
//! host's own sequences, such as its cursor-position query, are not shown text; the prompt's own
//! text shown again, a repaint, leaves it the last thing shown, and so do carriage returns alone
//! after its `B`, with which fish places its cursor on the prompt's row). A cmd prompt followed by
//! other shown text is no prompt: a batch file's echoed command lines, a printed file, a
//! program's output; its rows stay output. The host learns the nonce from the first bash or
//! PowerShell prompt that settles the same way (start-up output can look like a prompt: one
//! followed by a question teaches nothing, and a later prompt marker replaces one that has not
//! settled); from then on their prompts count at their `B`. If the nonce learned was a forged
//! one (start-up output that looked like the first prompt, then a silent step), the shell's own
//! prompts carry another: when one of them settles while a typed run was never shown taken (no
//! `C` with the learned nonce, no echo) and the learned nonce was never seen on a later prompt,
//! the run ends `Unknown` and that nonce is learned instead; otherwise such a prompt changes nothing and is logged ("prompt markers with an
//! unknown nonce keep settling"). A forged cmd prompt that is the last thing shown before a program waits for
//! input without a prompt of its own (`set /p x=`), or shows one only after the quiet period,
//! does count: the gap cmd leaves.
//!
//! **Start.** Everything before the first prompt is start-up output (spec §4.4 item 7). When
//! the first prompt counts, the host sends `kernel_hello` at Prompt level with its directory. A
//! launch with a fallback run whose shell shows no prompt that counts within the hello timeout
//! (counted only while the engine takes output) continues at Raw level as that run (host.md
//! "Fallback to Raw level"); without one, the host waits for the prompt.
//!
//! **Typing a run** (spec §4.2 table): only at a prompt that counts, once the terminal has been
//! quiet for [`PROMPT_QUIET`] after it (shown text after a bash or PowerShell prompt starts the
//! wait again; after a cmd prompt it stops it until the next prompt); a run submitted
//! meanwhile waits. The run starts there (`run_started`, with the type-ahead count of that
//! prompt), and its text is typed through the paste encoder (control characters removed, line
//! breaks as CR): when the shell has bracketed paste on, the whole text as one paste and
//! Enter; otherwise one line and Enter at a time, the next one at the shell's next prompt that
//! counts, or at its continuation prompt (cmd's `More? `, PowerShell's `>> `) once that is the
//! last thing shown and the terminal is quiet. Live input that came before is written right
//! after. A resize is kept apart from bash's pastes: readline under MSYS2 handles SIGWINCH only
//! once it reads typed text, and when it handles it between the paste's `ESC` and `[200~`, it
//! takes the `ESC` alone and types `[200~` into the line. So after a resize the next paste waits
//! for the terminal to be quiet, and readline is first woken with a space and a backspace
//! ([`WAKE`], which leave the line as it was; readline redraws its prompt then); a resize while
//! bash has not taken a pasted run (no execute marker yet) is held until it has (its execute
//! marker, or the next prompt), at most [`RESIZE_HOLD_LIMIT`]. cmd and PowerShell are resized at
//! once.
//!
//! **What is output.** The prompt (from `A` to `B`) is not output of any stream: what the
//! terminal shows meanwhile is held, and dropped with the prompt when it counts; held lines are
//! output after all if `B` does not follow within [`PROMPT_DRAW_LIMIT`], or the cmd prompt does
//! not count. The shell's echo of the typed text is not output either: lines that end with a
//! typed line are dropped (the echo, also with the prompt or a continuation prompt before it),
//! and so is the start of a line that begins with one padded with blanks to the end of a row
//! (PSReadLine's redraw, which the next row's output wraps into); with `C` everything up to it. For cmd and PowerShell the run's own output starts at its
//! echo: lines before it are output of the stream before (a line typed ahead into the last
//! program that ran first). bash keeps every other line as the run's output (a syntax error).
//! Bytes while the shell sits at its prompt are background output (spec §4.5 rule 2), except
//! the prompt's last line drawn again: bash's input marker with the session's nonce while it
//! sits at its prompt says that readline redrew it (on a resize), and that row is dropped.
//!
//! **End.** A run ends at the prompt after its last line (bash and PowerShell: at its `A`; cmd:
//! once the prompt counts), and `run_finished` follows when that prompt counts, with its
//! directory: `Interrupted` if the host interrupted the run (spec §4.4 item 5: the host
//! decides), or wrote a Ctrl-C key into it and a Ctrl-C ended it (`CtrlC`: the status says so,
//! or the run ended within a second of that key with no other key after it); `Unknown` if the shell never showed
//! that it took the run (no `C` from bash, no
//! echo from cmd or PowerShell) or reports no status (cmd, spec §3.4); else the status of the
//! prompt marker. A run whose echo has not come when the shell sits quiet at its prompt ends
//! `Unknown`. A kernel that exits during a run ends it `Interrupted` (spec §4.5 rule 3).

use std::collections::VecDeque;
use std::time::Duration;

use console_domain::env::EnvPath;
use console_domain::ids::RunId;
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::{KernelLevel, TerminalSize};
use console_domain::run::RunStatus;
use console_kernel::{Marker, PromptMarkers, Token};
use console_protocol::host::{HostEvent, Submission};
use console_terminal::input::Paste;
use console_terminal::{OutputEvent, VtScreen};

use super::full::{InputFate, InterruptFate};
use super::{Action, Countdown, CtrlC, Echo, Engine, Mode, ProtocolError, Sink, WriteCredit};

/// How long the terminal must stay quiet after a prompt, or a continuation prompt, before the
/// host acts at it *(tunable)*: types, or takes a cmd prompt for the shell's.
pub const PROMPT_QUIET: Duration = Duration::from_millis(150);

/// How long the host holds what the terminal shows between a prompt marker and its input
/// marker *(tunable)*. Then it is output after all (spec §4.5: nothing is lost), and the rest
/// of the prompt, when its input marker comes, is dropped.
pub const PROMPT_DRAW_LIMIT: Duration = Duration::from_secs(2);

/// How long a resize waits for bash to take a pasted run *(tunable)*: then it is applied
/// anyway (a line bash continues, `PS2`, shows no marker until it is complete).
pub const RESIZE_HOLD_LIMIT: Duration = Duration::from_secs(2);

/// What wakes readline after a resize before a paste: a space and a backspace (Delete), which
/// leave the line as it was. readline handles SIGWINCH only once it reads typed text, and when
/// that text is the paste's `ESC`, the redraw between it and `[200~` makes readline take the
/// `ESC` alone and `[200~` as typed text.
const WAKE: &[u8] = b" \x7f";

/// Where a Prompt-level shell is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No prompt yet: start-up output.
    Starting,
    /// Between a prompt marker and its input marker: the shell draws its prompt.
    Drawing,
    /// cmd: the input marker came; the prompt counts once it has settled.
    Drawn,
    /// At a prompt that counts: the shell waits for typed text.
    AtPrompt,
    /// A line of the run was typed: the shell works on it.
    Typed,
}

/// The wait for quiet before the host acts at a prompt or continuation prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Not waiting: nothing to act on, or (cmd) text was shown after the prompt.
    Closed,
    /// Quiet since then.
    Opening(Since),
    /// Quiet long enough: the host has acted.
    Open,
}

/// When a wait started. Terminal output carries no time of the driver's monotonic clock, so a
/// wait that output starts counts from the engine's next tick (the driver ticks right after
/// it hands over output), never from an older one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Since {
    NextTick,
    At(Duration),
}

impl Since {
    /// The start time, once a tick at `now` gives one.
    fn fix(&mut self, now: Duration) {
        if *self == Since::NextTick {
            *self = Since::At(now);
        }
    }

    /// When a wait of `length` ends: at once (a tick) while the start is not known yet.
    fn deadline(self, length: Duration) -> Duration {
        match self {
            Since::NextTick => Duration::ZERO,
            Since::At(at) => at + length,
        }
    }
}

/// The run handed to a Prompt-level kernel and not finished yet.
struct Run {
    id: RunId,
    /// Its text, until it is typed.
    text: Option<String>,
    /// Lines still to type, one at a time.
    lines: VecDeque<String>,
    /// It was typed (`run_started` sent).
    started: bool,
    /// The host interrupted it.
    interrupted: bool,
    /// The Ctrl-C keys written into it.
    ctrl_c: CtrlC,
    /// Live input that came before it was typed, with its credit.
    held: Vec<(InputEvent, WriteCredit)>,
    /// It ended at a prompt, with the status that prompt's marker carries.
    end: Option<Option<i32>>,
    /// The shell showed that it took the run: its execute marker (bash), its echo (cmd,
    /// PowerShell).
    confirmed: bool,
}

/// The state of a Prompt-level kernel (see the module documentation).
pub(super) struct Prompt {
    markers: PromptMarkers,
    phase: Phase,
    /// The phase before the prompt being drawn, to go back to when it is no prompt.
    before: Phase,
    /// The wait for the first prompt: only for a launch with a fallback run.
    start: Option<Countdown>,
    /// `kernel_hello` went out.
    ready: bool,
    run: Option<Run>,
    /// The status the prompt being drawn reports.
    exit: Option<i32>,
    /// The type-ahead the last prompt dropped, for the next run's start.
    discarded: u64,
    /// The session's nonce, learned from the first prompt that settled.
    nonce: Option<Token>,
    /// Until then, the nonce of the last prompt marker.
    candidate: Option<Token>,
    /// The session's nonce was seen again on a later prompt: the shell's own, never learned
    /// again (see [`Engine::foreign_settled`]).
    proven: bool,
    /// Once it is known, the last prompt with another nonce: that nonce and, once its input
    /// marker came, since when nothing was shown (see [`Engine::foreign_settled`]).
    foreign: Option<(Token, Option<Since>)>,
    /// The directory the prompt being drawn reported.
    cwd: Option<EnvPath>,
    /// Since when the prompt is drawn, while its lines are held.
    drawn_at: Option<Since>,
    /// The shown-byte count at the prompt marker.
    drawn_from: u64,
    /// The shown-byte count at the last input marker: carriage returns alone after it are the
    /// shell placing its cursor on the prompt's row (fish), nothing shown after the prompt.
    drawn_to: u64,
    /// The last line of the last prompt's shown text: shown again (a repaint), it does not
    /// cancel a cmd prompt.
    text: Vec<u8>,
    gate: Gate,
    /// A resize held while bash has not taken the pasted run, and since when.
    held_size: Option<(TerminalSize, Since)>,
    /// bash was resized since it last read typed text: readline is woken before the next
    /// paste ([`WAKE`]).
    wake: bool,
}

impl Prompt {
    /// A shell that marks its prompt with `markers`; `start` is the wait for its first prompt,
    /// if it has one.
    pub(super) fn new(markers: PromptMarkers, start: Option<Duration>) -> Self {
        Self {
            markers,
            phase: Phase::Starting,
            before: Phase::Starting,
            start: start.map(Countdown::new),
            ready: false,
            run: None,
            exit: None,
            discarded: 0,
            nonce: None,
            candidate: None,
            proven: false,
            foreign: None,
            cwd: None,
            drawn_at: None,
            drawn_from: 0,
            drawn_to: 0,
            text: Vec::new(),
            gate: Gate::Closed,
            held_size: None,
            wake: false,
        }
    }

    /// The level was reported.
    pub(super) fn is_ready(&self) -> bool {
        self.ready
    }

    /// The prompt is being drawn: a directory reported now is the prompt's.
    pub(super) fn drawing(&self) -> bool {
        self.phase == Phase::Drawing
    }

    /// The prompt being drawn reported `cwd`; it becomes the kernel's once the prompt counts.
    pub(super) fn prompt_cwd(&mut self, cwd: EnvPath) {
        self.cwd = Some(cwd);
    }

    /// The typed run that has not ended.
    pub(super) fn live_run(&self) -> Option<RunId> {
        self.run.as_ref().filter(|run| run.started && run.end.is_none()).map(|run| run.id)
    }

    /// When the waits end, while they count: the first prompt (until `kernel_hello`), the
    /// quiet gate, the prompt's held lines.
    pub(super) fn deadlines(&self) -> Vec<Option<Duration>> {
        let start = self.start.as_ref().filter(|_| !self.ready);
        let gate = match self.gate {
            Gate::Opening(since) => Some(since.deadline(PROMPT_QUIET)),
            Gate::Closed | Gate::Open => None,
        };
        let drawn = self.drawn_at.map(|since| since.deadline(PROMPT_DRAW_LIMIT));
        let foreign = self.foreign.as_ref().and_then(|(_, since)| *since);
        let foreign = foreign.map(|since| since.deadline(PROMPT_QUIET));
        let held = self.held_size.map(|(_, since)| since.deadline(RESIZE_HOLD_LIMIT));
        vec![start.and_then(Countdown::deadline), gate, drawn, foreign, held]
    }

    /// bash has not taken the pasted run yet: it was typed and no execute marker came.
    fn paste_untaken(&self) -> bool {
        self.markers.execute
            && self.phase == Phase::Typed
            && self
                .run
                .as_ref()
                .is_some_and(|run| run.started && !run.confirmed && run.end.is_none())
    }

    /// A marker of a prompt with another nonce than the session's: kept (see
    /// [`Engine::foreign_settled`]); whether it was one.
    fn foreign_marker(&mut self, marker: Option<&Marker>) -> bool {
        let Some(known) = self.nonce.as_ref() else { return false };
        match marker {
            Some(Marker::Prompt { nonce: Some(given), .. }) if !known.matches(given) => {
                self.foreign = Some((given.clone(), None));
                true
            }
            Some(Marker::Input { nonce: Some(given) }) => match &mut self.foreign {
                Some((foreign, since @ None)) if foreign.matches(given) => {
                    *since = Some(Since::NextTick);
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Whether a marker with `nonce` is the shell's: always for a shell without a nonce (cmd);
    /// otherwise when it carries the session's nonce. Until that is known, a prompt marker
    /// (`prompt`) with a nonce makes it the candidate, replacing the one before, and an input
    /// marker must carry the candidate; the candidate becomes the session's nonce only when its
    /// prompt settles (see the module documentation).
    fn accepts(&mut self, nonce: Option<&Token>, prompt: bool) -> bool {
        if !self.markers.nonce {
            return true;
        }
        let Some(given) = nonce else { return false };
        if let Some(known) = &self.nonce {
            let matches = known.matches(given);
            self.proven |= matches && prompt;
            return matches;
        }
        if prompt {
            self.candidate = Some(given.clone());
            return true;
        }
        self.candidate.as_ref().is_some_and(|candidate| candidate.matches(given))
    }

    /// The prompt drawn counts at its input marker: the shell's nonce shows it is the shell's.
    /// Otherwise (cmd; any shell's first prompt) it counts once it has settled.
    fn trusted(&self) -> bool {
        self.markers.nonce && self.nonce.is_some()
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

    /// The account of Ctrl-C keys of the typed run.
    pub(super) fn ctrl_c(&mut self) -> Option<&mut CtrlC> {
        let run = self.run.as_mut().filter(|run| run.started && run.end.is_none())?;
        Some(&mut run.ctrl_c)
    }

    /// What an echo padded to the margin may follow on its row: the prompt's last line, the
    /// continuation prompt.
    pub(super) fn echo_anchors(&self) -> Vec<Vec<u8>> {
        let mut anchors = vec![self.text.clone()];
        if let Some(continuation) = self.markers.continuation {
            anchors.push(continuation.trim_end().as_bytes().to_vec());
        }
        anchors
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
    /// and its shell marks the prompt: `after_full`): the session waits for the shell's first
    /// prompt, for the hello timeout when the launch has a fallback run or the Full-level start
    /// was given up (without a fallback run the session then stays without a level, as the
    /// Full-level fallback does).
    pub(super) fn start_prompt(&mut self, markers: PromptMarkers, after_full: bool) {
        let wait = self.fallback_run.is_some() || after_full;
        let start = wait.then_some(self.hello_timeout);
        self.mode = Mode::Prompt(Box::new(Prompt::new(markers, start)));
    }

    /// A resize to `size` while bash has not taken a pasted run is held (see the module
    /// documentation); whether it was. A later resize replaces a held one.
    pub(super) fn prompt_holds_resize(&mut self, size: TerminalSize) -> bool {
        let Mode::Prompt(prompt) = &mut self.mode else { return false };
        if !prompt.paste_untaken() {
            return false;
        }
        let since = prompt.held_size.map_or(Since::NextTick, |(_, since)| since);
        prompt.held_size = Some((size, since));
        tracing::debug!("a resize waits until bash took the pasted run");
        true
    }

    /// The terminal was resized: bash's next paste comes after [`WAKE`], and bash at its prompt
    /// gets nothing typed until the terminal has been quiet for [`PROMPT_QUIET`] since.
    pub(super) fn prompt_resized(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if !prompt.markers.execute {
            return;
        }
        prompt.wake = true;
        if prompt.phase == Phase::AtPrompt && prompt.gate != Gate::Closed {
            prompt.gate = Gate::Opening(Since::NextTick);
        }
    }

    /// Applies a held resize once bash took the run, or (`anyway`) once the wait for it ended.
    fn release_resize(&mut self, anyway: bool) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if prompt.paste_untaken() && !anyway {
            return;
        }
        if let Some((size, _)) = prompt.held_size.take() {
            self.apply_resize(size);
        }
    }

    /// A Prompt-level marker at its position (see the module documentation). A marker of
    /// another form, or without the session's nonce, is removed and does nothing.
    pub(super) fn prompt_marker(&mut self, marker: Option<Marker>) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let accepted = match &marker {
            Some(Marker::Prompt { nonce, .. }) => prompt.accepts(nonce.as_ref(), true),
            Some(Marker::Input { nonce } | Marker::Execute { nonce }) => {
                prompt.accepts(nonce.as_ref(), false)
            }
            _ => false,
        };
        if !accepted && prompt.foreign_marker(marker.as_ref()) {
            tracing::debug!("a prompt marker with another nonce than the session's");
            if matches!(marker, Some(Marker::Prompt { .. })) {
                // What the screen shows is output; the rows from here may be that prompt's.
                let events = self.finish_screen();
                self.push_lines(events);
            }
            return;
        }
        match marker {
            Some(Marker::Prompt { exit, discarded, .. }) if accepted => {
                self.prompt_starts(exit, discarded);
            }
            Some(Marker::Input { .. }) if accepted => self.prompt_drawn(),
            Some(Marker::Execute { .. }) if accepted => self.execute_marker(),
            _ => tracing::debug!("a kernel marker that is no boundary was removed"),
        }
    }

    /// A prompt marker: the shell starts drawing its prompt.
    fn prompt_starts(&mut self, exit: Option<i32>, discarded: u64) {
        // A prompt drawn before that did not end with its input marker, or a cmd prompt that
        // has not settled, was no prompt.
        self.prompt_cancelled();
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let before = prompt.phase;
        tracing::debug!(?before, ?exit, discarded, "the shell's prompt starts");
        prompt.before = before;
        prompt.exit = exit;
        prompt.discarded = discarded;
        prompt.cwd = None;
        prompt.phase = Phase::Drawing;
        prompt.drawn_at = Some(Since::NextTick);
        prompt.drawn_from = self.shown.count;
        prompt.gate = Gate::Closed;
        let trusted = prompt.trusted();
        // What the screen shows is output of the stream before the prompt (a run's echo is
        // found here at the latest).
        let events = self.finish_screen();
        self.push_lines(events);
        if trusted {
            self.run_at_prompt();
        }
        // bash is done with the typed text (it ran it or refused it): a held resize goes now.
        self.release_resize(false);
        self.held = Some(Vec::new());
    }

    /// A prompt while a typed run has not ended (bash and PowerShell: at its prompt marker;
    /// cmd: once the prompt counts). The run ends there unless more lines are to be typed, or
    /// (cmd, PowerShell) its echo has not come yet: a line typed ahead ran first.
    fn run_at_prompt(&mut self) {
        let sink = self.sink;
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let (exit, execute) = (prompt.exit, prompt.markers.execute);
        let Some(run) = prompt.run.as_mut().filter(|run| run.started && run.end.is_none()) else {
            return;
        };
        if !execute {
            run.confirmed |= sink == Sink::Run(run.id);
        }
        let last = run.lines.is_empty() || run.interrupted;
        if last && (run.confirmed || run.interrupted || execute) {
            run.end = Some(exit);
            self.run_output_ends();
            self.set_sink(Sink::Background);
        }
    }

    /// The input marker: the prompt is drawn. A prompt with the session's nonce counts at once;
    /// cmd's, and the first prompt of any shell, once they have settled.
    fn prompt_drawn(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        prompt.drawn_to = self.shown.count;
        if prompt.phase == Phase::AtPrompt && prompt.trusted() {
            self.prompt_redrawn();
            return;
        }
        if prompt.phase != Phase::Drawing {
            tracing::debug!(phase = ?prompt.phase, "an input marker outside a prompt");
            return;
        }
        prompt.drawn_at = None;
        prompt.text = self.shown.line_since(prompt.drawn_from);
        if prompt.trusted() {
            self.prompt_counts();
        } else {
            prompt.phase = Phase::Drawn;
            prompt.gate = Gate::Opening(Since::NextTick);
        }
    }

    /// The input marker with the session's nonce while the shell sits at its prompt: the shell
    /// drew its prompt's last line again (readline does on a resize, after SIGWINCH). That row
    /// is the prompt's and no output; the rows above it (background output shown since the
    /// prompt) stay output.
    fn prompt_redrawn(&mut self) {
        let Mode::Prompt(prompt) = &self.mode else { return };
        let text = prompt.text.clone();
        let mut events = self.finish_screen();
        let last = events.iter().rposition(|event| matches!(event, OutputEvent::Line(_)));
        if let Some(at) = last
            && let OutputEvent::Line(line) = &events[at]
            && !text.is_empty()
            && line.text.trim_end().as_bytes().ends_with(&text)
        {
            tracing::debug!("the shell drew its prompt again");
            events.remove(at);
        }
        self.push_lines(events);
    }

    /// The prompt drawn is the shell's own: its rows are no output, its directory is the
    /// kernel's, `kernel_hello` goes out after the first, and a run that ended at it finishes.
    fn prompt_counts(&mut self) {
        self.held = None;
        drop(self.finish_screen());
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        tracing::debug!("the shell waits at its prompt");
        if let Some(cwd) = prompt.cwd.take() {
            self.cwd = Some(cwd);
        }
        if prompt.markers.nonce && prompt.nonce.is_none() {
            // The first prompt that settled gives the session's nonce.
            prompt.nonce = prompt.candidate.take();
        }
        let trusted = prompt.trusted();
        prompt.phase = Phase::AtPrompt;
        prompt.gate = Gate::Opening(Since::NextTick);
        if !prompt.ready {
            prompt.ready = true;
            self.set_sink(Sink::Background);
            let cwd = self.cwd.clone();
            tracing::info!("the kernel is ready at Prompt level");
            let wsl = self.wsl.clone();
            self.push_event(&HostEvent::KernelHello { level: KernelLevel::Prompt, cwd, wsl });
            return;
        }
        if !trusted {
            self.run_at_prompt();
        }
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let (started, ended) =
            prompt.run.as_ref().map_or((false, false), |run| (run.started, run.end.is_some()));
        if ended {
            self.finish_prompt_run();
        } else if !started {
            self.set_sink(Sink::Background);
        }
        // Otherwise the run in progress keeps its stream: more lines to type, or its echo to
        // come.
    }

    /// A prompt being drawn, or a cmd prompt that has not settled, is no prompt after all: what
    /// the terminal showed meanwhile is output, and the shell is where it was before.
    fn prompt_cancelled(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if !matches!(prompt.phase, Phase::Drawing | Phase::Drawn) {
            return;
        }
        tracing::debug!(phase = ?prompt.phase, "no prompt after all");
        prompt.phase = prompt.before;
        prompt.cwd = None;
        prompt.drawn_at = None;
        prompt.gate = Gate::Closed;
        self.release_held();
    }

    /// Shown text arrived (`Engine::drain`): what it means for the prompt (see the module
    /// documentation).
    pub(super) fn prompt_shown(&mut self) {
        let prompt = match &mut self.mode {
            Mode::Prompt(prompt) => prompt,
            Mode::Full(full) => {
                full.text_shown();
                return;
            }
            Mode::Unset | Mode::Raw(_) => return,
        };
        // After its input marker fish moves its cursor back over the prompt's row (erase to the
        // end of the row, a carriage return, the cursor forward): the prompt is still the last
        // thing shown.
        if matches!(prompt.phase, Phase::Drawn | Phase::AtPrompt)
            && self.shown.only_carriage_returns_since(prompt.drawn_to)
        {
            return;
        }
        if prompt.foreign.as_ref().is_some_and(|(_, since)| since.is_some()) {
            // Text after it: that prompt was no prompt.
            prompt.foreign = None;
        }
        // The prompt's own text shown again (the console host repainting it) leaves it the
        // last thing shown.
        let repaint = !prompt.text.is_empty() && self.shown.ends_with_bytes(&prompt.text);
        match prompt.phase {
            Phase::Drawn if repaint => prompt.gate = Gate::Opening(Since::NextTick),
            Phase::Drawn => self.prompt_cancelled(),
            // The nonce shows that the prompt is the shell's own: text after it (a background
            // job's output) restarts the wait. A cmd prompt with text after it may be anyone's.
            Phase::AtPrompt if prompt.trusted() || repaint => {
                prompt.gate = Gate::Opening(Since::NextTick);
            }
            Phase::AtPrompt => prompt.gate = Gate::Closed,
            Phase::Typed => {
                let more = prompt.run.as_ref().is_some_and(|run| !run.lines.is_empty());
                let continued =
                    prompt.markers.continuation.is_some_and(|text| self.shown.ends_with(text));
                prompt.gate =
                    if more && continued { Gate::Opening(Since::NextTick) } else { Gate::Closed };
            }
            Phase::Starting | Phase::Drawing => {}
        }
    }

    /// A prompt with another nonce than the session's settled. If the nonce learned was a
    /// forged one (start-up output that looked like the first prompt, then a silent step), the
    /// shell's own prompts carry another: while the nonce learned has not been seen on a later
    /// prompt, a typed run that the shell never showed it took (no execute marker with the
    /// session's nonce, no echo) ends `Unknown` there, and that prompt's nonce is the session's
    /// from now on. Otherwise nothing changes (a program printed it), and it is logged.
    fn foreign_settled(&mut self) {
        let sink = self.sink;
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let Some((nonce, _)) = prompt.foreign.take() else { return };
        let (execute, proven) = (prompt.markers.execute, prompt.proven);
        let typed = prompt.run.as_mut().filter(|run| run.started && run.end.is_none() && !proven);
        let Some(run) =
            typed.filter(|run| !run.confirmed && (execute || sink != Sink::Run(run.id)))
        else {
            tracing::warn!("prompt markers with an unknown nonce keep settling");
            return;
        };
        tracing::warn!(
            "the shell's prompts carry another nonce than the one learned: learned again"
        );
        run.end = Some(None);
        prompt.nonce = Some(nonce);
        prompt.proven = false;
        prompt.phase = Phase::AtPrompt;
        prompt.gate = Gate::Open;
        // The rows from its prompt marker are that prompt's.
        drop(self.finish_screen());
        self.run_output_ends();
        self.set_sink(Sink::Background);
        self.finish_prompt_run();
    }

    /// The execute marker (bash's `PS0`): the shell took the run; everything it showed since the
    /// typing is its echo of the text.
    fn execute_marker(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if prompt.phase != Phase::Typed || !prompt.markers.execute {
            return;
        }
        let Some(run) = prompt.run.as_mut().filter(|run| run.started && !run.confirmed) else {
            return;
        };
        run.confirmed = true;
        drop(self.finish_screen());
        self.echo = Echo::None;
        self.release_resize(false);
    }

    /// The run's screen is no longer live (its prompt came).
    fn run_output_ends(&mut self) {
        if self.emulator.as_ref().is_some_and(|emulator| emulator.modes().alt_screen) {
            self.live.alternate = true;
        }
        self.screen_ends();
    }

    /// The terminal has been quiet at a prompt: the host acts.
    fn act_at_prompt(&mut self) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        prompt.gate = Gate::Open;
        let Some(run) = prompt.run.as_mut() else { return };
        if run.end.is_some() {
            return;
        }
        if !run.started || (!run.lines.is_empty() && !run.interrupted) {
            self.type_next();
            return;
        }
        // The shell sits quiet at its prompt with everything typed read: the run's echo did
        // not come and is not coming.
        tracing::debug!("a run ends at a prompt without its echo");
        run.end = Some(None);
        self.run_output_ends();
        self.set_sink(Sink::Background);
        self.finish_prompt_run();
    }

    /// Types the run's text, or its next line (see the module documentation).
    fn type_next(&mut self) {
        let modes =
            self.emulator.as_ref().map(console_terminal::Emulator::modes).unwrap_or_default();
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if !matches!(prompt.phase, Phase::AtPrompt | Phase::Typed) {
            return;
        }
        let execute = prompt.markers.execute;
        let Some(run) = prompt.run.as_mut() else { return };
        let first = !run.started;
        if first && prompt.wake && modes.bracketed_paste {
            // readline handles a resize only once it reads typed text: first text without an
            // escape sequence, then the paste once the terminal is quiet again.
            prompt.wake = false;
            prompt.gate = Gate::Opening(Since::NextTick);
            tracing::debug!("readline is woken before the paste");
            self.actions.push_back(Action::Type(WAKE.to_vec()));
            return;
        }
        prompt.wake = false;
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
        prompt.gate = Gate::Closed;
        let (id, held) = (run.id, std::mem::take(&mut run.held));
        tracing::debug!(%id, first, lines_left = run.lines.len(), "a line of the run is typed");
        if first {
            // The background burst before it ends; the run's screen starts. bash's output is
            // the run's from here (its echo is dropped), cmd's and PowerShell's from its echo.
            self.boundary(if execute { Sink::Run(id) } else { Sink::Background });
            self.screen_starts();
            let (cwd, at) = (self.cwd.clone(), self.now);
            self.push_event(&HostEvent::RunStarted {
                run: id,
                at,
                cwd,
                type_ahead_discarded: discarded,
            });
        }
        let expected: VecDeque<String> =
            line.split(['\r', '\n']).map(shown).filter(|line| !line.is_empty()).collect();
        if !expected.is_empty() {
            if let Echo::Waiting { lines, .. } = &mut self.echo {
                // The echo of an earlier line is still on the screen.
                lines.extend(expected);
            } else {
                let attribute = (first && !execute).then_some(id);
                self.echo = Echo::Waiting { lines: expected, seen: false, attribute };
            }
        }
        self.actions.push_back(Action::Type(typed(&line, &modes)));
        for (event, credit) in held {
            self.write_input(&event, credit);
        }
    }

    /// `submit_run` for a Prompt-level kernel: typed at the shell's prompt, now or once it
    /// counts and the terminal is quiet.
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
            ctrl_c: CtrlC::default(),
            held: Vec::new(),
            end: None,
            confirmed: false,
        });
        if prompt.phase == Phase::AtPrompt && prompt.gate == Gate::Open {
            self.type_next();
        }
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

    /// `run_finished` for the run that ended (see the module documentation for its status).
    fn finish_prompt_run(&mut self) {
        let now = self.mono;
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let Some(run) = prompt.run.take() else { return };
        // A status only from a run the shell showed it took.
        let exit = run.end.flatten().filter(|_| run.confirmed);
        let status = match exit {
            _ if run.interrupted || run.ctrl_c.ended_the_run(exit, now) => RunStatus::Interrupted,
            Some(code) => RunStatus::from_exit_code(code),
            None => RunStatus::Unknown,
        };
        self.echo = Echo::None;
        for (_, credit) in run.held {
            self.written(credit);
        }
        self.handed.finished(run.id);
        let interactive = self.live.alternate;
        let (cwd, at) = (self.cwd.clone(), self.now);
        self.push_event(&HostEvent::RunFinished { run: run.id, at, status, cwd, interactive });
        self.release_resize(false);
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

    /// The waits of a Prompt-level kernel: its first prompt (with a fallback run; then Raw
    /// level, spec §4.2), the lines held while a prompt is drawn, and the quiet gate.
    pub(super) fn prompt_timers(&mut self, now: Duration, taking: bool) {
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if !prompt.ready
            && let Some(start) = prompt.start.as_mut()
        {
            start.update(now, taking);
            if start.expired(now) {
                self.fall_back("no prompt from the shell in time");
                return;
            }
        }
        if let Some(since) = prompt.drawn_at.as_mut() {
            since.fix(now);
        }
        if let Gate::Opening(since) = &mut prompt.gate {
            since.fix(now);
        }
        if let Some((_, Some(since))) = prompt.foreign.as_mut() {
            since.fix(now);
        }
        let held_too_long = prompt.held_size.as_mut().is_some_and(|(_, since)| {
            since.fix(now);
            now >= since.deadline(RESIZE_HOLD_LIMIT)
        });
        if held_too_long {
            tracing::debug!("bash took no pasted run in time: the resize goes anyway");
            self.release_resize(true);
        }
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if prompt
            .foreign
            .as_ref()
            .is_some_and(|(_, since)| since.is_some_and(|s| now >= s.deadline(PROMPT_QUIET)))
        {
            self.foreign_settled();
        }
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        if prompt.drawn_at.is_some_and(|since| now >= since.deadline(PROMPT_DRAW_LIMIT)) {
            // No input marker in time: what the terminal showed since the prompt marker (the
            // lines held and the rows on the screen) is output after all; a late input marker
            // drops only what comes after this.
            prompt.drawn_at = None;
            self.release_held();
            let events = self.finish_screen();
            self.push_lines(events);
        }
        let Mode::Prompt(prompt) = &mut self.mode else { return };
        let Gate::Opening(since) = prompt.gate else { return };
        if now < since.deadline(PROMPT_QUIET) {
            return;
        }
        match prompt.phase {
            Phase::Drawn => {
                self.prompt_counts();
                self.act_at_prompt();
            }
            Phase::AtPrompt => self.act_at_prompt(),
            Phase::Typed => {
                // A continuation prompt, quiet: the next line.
                prompt.gate = Gate::Open;
                self.type_next();
            }
            Phase::Starting | Phase::Drawing => prompt.gate = Gate::Closed,
        }
    }
}
